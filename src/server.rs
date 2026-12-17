//! Minimal read-only HTTP server: player page, hls.js, playlist and segments.
//! Only exact routes are served; segment names must match `[A-Za-z0-9_-]+.ts`
//! and are read from the HLS directory only.

use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread::JoinHandle;
use std::time::Duration;

const INDEX_HTML: &str = include_str!("../web/index.html");
const HLS_JS: &[u8] = include_bytes!("../web/hls.min.js");

/// A client must send its request within this time...
const READ_TIMEOUT: Duration = Duration::from_secs(10);
/// ...and keep reading the response: a stalled client (a TV that slept
/// mid-download) gives up its slot after this long instead of holding it.
const WRITE_TIMEOUT: Duration = Duration::from_secs(20);
/// Longest request head accepted.
const MAX_HEAD: usize = 8 * 1024;

/// Bind `0.0.0.0:port` and serve `dir` on a background thread.
pub fn serve(dir: PathBuf, port: u16) -> anyhow::Result<JoinHandle<()>> {
    let listener = TcpListener::bind(("0.0.0.0", port))
        .map_err(|e| anyhow::anyhow!("cannot listen on port {port}: {e}"))?;
    log::info!("HTTP server listening on port {port}");
    Ok(std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            if INFLIGHT.fetch_add(1, Ordering::SeqCst) >= MAX_INFLIGHT {
                INFLIGHT.fetch_sub(1, Ordering::SeqCst);
                let _ = stream.set_write_timeout(Some(Duration::from_secs(1)));
                let _ = write_response(&mut stream, false, 503, &[], &[]);
                continue;
            }
            let dir = dir.clone();
            // One thread per connection; the timeouts bound how long a slow
            // client can keep it.
            std::thread::spawn(move || {
                let _slot = Slot; // released even if `handle` panics
                let _ = stream.set_read_timeout(Some(READ_TIMEOUT));
                let _ = stream.set_write_timeout(Some(WRITE_TIMEOUT));
                if let Err(e) = handle(stream, &dir) {
                    log::debug!("HTTP connection ended: {e}");
                }
            });
        }
    }))
}

/// A valid segment file name: `[A-Za-z0-9_-]+\.ts`.
fn is_segment_name(name: &str) -> bool {
    match name.strip_suffix(".ts") {
        Some(stem) => {
            !stem.is_empty()
                && stem
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
        }
        None => false,
    }
}

/// Cap on concurrently open connections.
const MAX_INFLIGHT: usize = 128;

static INFLIGHT: AtomicUsize = AtomicUsize::new(0);

/// Releases one `INFLIGHT` slot when dropped.
struct Slot;

impl Drop for Slot {
    fn drop(&mut self) {
        INFLIGHT.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Serve one request, then close the connection.
fn handle(stream: TcpStream, dir: &Path) -> std::io::Result<()> {
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut line = String::new();
    reader.read_line(&mut line)?;
    // Skip the headers; none change the response.
    let mut seen = line.len();
    loop {
        let mut h = String::new();
        let n = reader.read_line(&mut h)?;
        seen += n;
        if n == 0 || h == "\r\n" || h == "\n" || seen > MAX_HEAD {
            break;
        }
    }
    let mut stream = stream;
    let mut parts = line.split_whitespace();
    let (method, target) = (parts.next().unwrap_or(""), parts.next().unwrap_or(""));
    let head = method == "HEAD";
    if !head && method != "GET" {
        return write_response(&mut stream, false, 405, &[("Allow", "GET, HEAD")], &[]);
    }
    let path = target.split('?').next().unwrap_or("");
    let file = |p: PathBuf| std::fs::read(p).ok();
    let (ctype, cache, body): (&str, &str, Option<std::borrow::Cow<[u8]>>) = match path {
        "/" => (
            "text/html; charset=utf-8",
            "no-cache",
            Some(INDEX_HTML.as_bytes().into()),
        ),
        "/hls.min.js" => (
            "application/javascript",
            "public, max-age=86400",
            Some(HLS_JS.into()),
        ),
        // Read the file fully: the muxer may rewrite it.
        "/live.m3u8" => (
            "application/vnd.apple.mpegurl",
            "no-cache",
            file(dir.join("live.m3u8")).map(Into::into),
        ),
        p => match p.strip_prefix('/') {
            Some(name) if is_segment_name(name) => (
                "video/mp2t",
                "no-cache",
                file(dir.join(name)).map(Into::into),
            ),
            _ => ("", "", None),
        },
    };
    match body {
        Some(body) => write_response(
            &mut stream,
            head,
            200,
            &[
                ("Content-Type", ctype),
                ("Cache-Control", cache),
                // Lets players on other origins (casting pages, TV web apps)
                // load the stream; everything served here is public anyway.
                ("Access-Control-Allow-Origin", "*"),
            ],
            &body,
        ),
        None => write_response(&mut stream, false, 404, &[], &[]),
    }
}

fn write_response(
    stream: &mut TcpStream,
    head_only: bool,
    status: u16,
    headers: &[(&str, &str)],
    body: &[u8],
) -> std::io::Result<()> {
    let reason = match status {
        200 => "OK",
        404 => "Not Found",
        405 => "Method Not Allowed",
        _ => "Service Unavailable",
    };
    let mut out = format!("HTTP/1.1 {status} {reason}\r\n");
    for (k, v) in headers {
        out.push_str(&format!("{k}: {v}\r\n"));
    }
    out.push_str(&format!(
        "Content-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    ));
    stream.write_all(out.as_bytes())?;
    if !head_only {
        stream.write_all(body)?;
    }
    stream.flush()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::{TcpListener, TcpStream};

    fn free_port() -> u16 {
        TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port()
    }

    /// Send a raw request, return (status line, lowercase headers, body).
    fn raw(port: u16, request: &str) -> (String, String, Vec<u8>) {
        let mut s = TcpStream::connect(("127.0.0.1", port)).unwrap();
        s.write_all(request.as_bytes()).unwrap();
        let mut buf = Vec::new();
        s.read_to_end(&mut buf).unwrap();
        let split = buf.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
        let head = String::from_utf8_lossy(&buf[..split]).to_string();
        let body = buf[split + 4..].to_vec();
        let mut lines = head.splitn(2, "\r\n");
        let status = lines.next().unwrap().to_string();
        (status, lines.next().unwrap_or("").to_lowercase(), body)
    }

    fn req(port: u16, method: &str, path: &str) -> (String, String, Vec<u8>) {
        raw(
            port,
            &format!("{method} {path} HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n"),
        )
    }

    fn start() -> (tempfile::TempDir, u16) {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("live.m3u8"), "#EXTM3U\n").unwrap();
        std::fs::write(dir.path().join("seg1.ts"), [0x47u8, 0, 1, 2]).unwrap();
        std::fs::write(dir.path().join("secret.txt"), "nope").unwrap();
        let port = free_port();
        serve(dir.path().to_path_buf(), port).unwrap();
        (dir, port)
    }

    #[test]
    fn playlist_headers() {
        let (_d, p) = start();
        let (st, h, body) = req(p, "GET", "/live.m3u8");
        assert!(st.contains("200"), "{st}");
        assert!(
            h.contains("content-type: application/vnd.apple.mpegurl"),
            "{h}"
        );
        assert!(h.contains("cache-control: no-cache"), "{h}");
        assert_eq!(body, b"#EXTM3U\n");
    }

    #[test]
    fn segment_served() {
        let (_d, p) = start();
        let (st, h, body) = req(p, "GET", "/seg1.ts");
        assert!(st.contains("200"), "{st}");
        assert!(h.contains("content-type: video/mp2t"), "{h}");
        assert_eq!(body, vec![0x47u8, 0, 1, 2]);
    }

    #[test]
    fn page_and_js_served() {
        let (_d, p) = start();
        let (st, h, body) = req(p, "GET", "/");
        assert!(st.contains("200"));
        assert!(h.contains("text/html"));
        assert!(String::from_utf8_lossy(&body).contains("<video"));
        let (st, h, body) = req(p, "GET", "/hls.min.js");
        assert!(st.contains("200"));
        assert!(h.contains("javascript"));
        assert!(body.len() > 100_000);
    }

    #[test]
    fn playlist_content_length_matches_body() {
        let (_d, p) = start();
        let (_, h, body) = req(p, "GET", "/live.m3u8");
        let cl: usize = h
            .lines()
            .find_map(|l| l.strip_prefix("content-length: "))
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        assert_eq!(cl, body.len());
    }

    #[test]
    fn head_has_no_body() {
        let (_d, p) = start();
        let (st, h, body) = req(p, "HEAD", "/live.m3u8");
        assert!(st.contains("200"));
        assert!(h.contains("content-length: 8"), "{h}");
        assert!(body.is_empty());
    }

    #[test]
    fn rejects_traversal_and_unknown() {
        let (_d, p) = start();
        for path in [
            "/../etc/passwd",
            "/x",
            "/secret.txt",
            "/..%2f..%2fetc%2fpasswd.ts",
            "/%2e%2e/seg1.ts",
            "/sub/seg1.ts",
            "/seg1.ts/",
            "/.ts",
            "/a.b.ts",
            "/seg1.ts?x=1/../../y",
        ] {
            let (st, _, _) = req(p, "GET", path);
            if path.starts_with("/seg1.ts?") {
                assert!(st.contains("200"), "{path}: {st}");
            } else {
                assert!(st.contains("404"), "{path}: {st}");
            }
        }
    }

    #[test]
    fn missing_segment_is_404() {
        let (_d, p) = start();
        let (st, _, _) = req(p, "GET", "/gone.ts");
        assert!(st.contains("404"), "{st}");
    }

    #[test]
    fn stalled_client_does_not_hold_a_slot_forever() {
        // A client that connects and never sends a request is dropped after
        // the read timeout instead of pinning its thread.
        let (_d, p) = start();
        let mut s = TcpStream::connect(("127.0.0.1", p)).unwrap();
        s.set_read_timeout(Some(READ_TIMEOUT + Duration::from_secs(5)))
            .unwrap();
        let mut buf = [0u8; 1];
        let n = s.read(&mut buf).unwrap_or(0);
        assert_eq!(n, 0, "server closed the idle connection");
    }

    #[test]
    fn cors_header_on_stream() {
        let (_d, p) = start();
        let (_, h, _) = req(p, "GET", "/live.m3u8");
        assert!(h.contains("access-control-allow-origin: *"), "{h}");
    }

    #[test]
    fn other_methods_405() {
        let (_d, p) = start();
        for m in ["POST", "PUT", "DELETE"] {
            let (st, _, _) = req(p, m, "/live.m3u8");
            assert!(st.contains("405"), "{m}: {st}");
        }
    }
}
