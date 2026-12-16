//! Minimal read-only HTTP server: player page, hls.js, playlist and segments.
//! Only exact routes are served; segment names must match `[A-Za-z0-9_-]+.ts`
//! and are read from the HLS directory only.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread::JoinHandle;

use tiny_http::{Header, Method, Request, Response, Server, StatusCode};

const INDEX_HTML: &str = include_str!("../web/index.html");
const HLS_JS: &[u8] = include_bytes!("../web/hls.min.js");

/// Bind `0.0.0.0:port` and serve `dir` on a background thread.
pub fn serve(dir: PathBuf, port: u16) -> anyhow::Result<JoinHandle<()>> {
    let server = Server::http(("0.0.0.0", port))
        .map_err(|e| anyhow::anyhow!("cannot listen on port {port}: {e}"))?;
    log::info!("HTTP server listening on port {port}");
    Ok(std::thread::spawn(move || {
        for request in server.incoming_requests() {
            if INFLIGHT.fetch_add(1, Ordering::SeqCst) >= MAX_INFLIGHT {
                INFLIGHT.fetch_sub(1, Ordering::SeqCst);
                let _ = request.respond(Response::empty(StatusCode(503)));
                continue;
            }
            let dir = dir.clone();
            // One thread per request so a slow client cannot block the rest.
            std::thread::spawn(move || {
                let _slot = Slot; // released even if `handle` panics
                handle(request, &dir);
            });
        }
    }))
}

fn header(name: &str, value: &str) -> Header {
    Header::from_bytes(name.as_bytes(), value.as_bytes()).expect("static header")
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

/// Cap on concurrently handled requests; tiny_http exposes no socket timeouts,
/// so this bounds the threads a stalled client can pin.
const MAX_INFLIGHT: usize = 128;

static INFLIGHT: AtomicUsize = AtomicUsize::new(0);

/// Releases one `INFLIGHT` slot when dropped.
struct Slot;

impl Drop for Slot {
    fn drop(&mut self) {
        INFLIGHT.fetch_sub(1, Ordering::SeqCst);
    }
}

fn handle(request: Request, dir: &Path) {
    let head = matches!(request.method(), Method::Head);
    if !head && !matches!(request.method(), Method::Get) {
        let r = Response::empty(StatusCode(405)).with_header(header("Allow", "GET, HEAD"));
        let _ = request.respond(r);
        return;
    }
    let url = request.url().to_string();
    let path = url.split('?').next().unwrap_or("");

    // tiny_http drops the body of HEAD responses but keeps Content-Length.
    let result = match path {
        "/" => respond(
            request,
            "text/html; charset=utf-8",
            INDEX_HTML.as_bytes().to_vec(),
            "no-cache",
        ),
        "/hls.min.js" => respond_static(request, "application/javascript", HLS_JS),
        "/live.m3u8" => respond_file(
            request,
            &dir.join("live.m3u8"),
            "application/vnd.apple.mpegurl",
        ),
        p => match p.strip_prefix('/') {
            Some(name) if is_segment_name(name) => {
                respond_file(request, &dir.join(name), "video/mp2t")
            }
            _ => request.respond(Response::empty(StatusCode(404))),
        },
    };
    if let Err(e) = result {
        log::debug!("response to {url} failed: {e}");
    }
}

fn respond(request: Request, ctype: &str, body: Vec<u8>, cache: &str) -> std::io::Result<()> {
    request.respond(
        Response::from_data(body)
            .with_header(header("Content-Type", ctype))
            .with_header(header("Cache-Control", cache)),
    )
}

/// Serve a static slice without copying it per request.
fn respond_static(request: Request, ctype: &str, body: &'static [u8]) -> std::io::Result<()> {
    request.respond(Response::new(
        StatusCode(200),
        vec![
            header("Content-Type", ctype),
            header("Cache-Control", "public, max-age=86400"),
        ],
        body,
        Some(body.len()),
        None,
    ))
}

/// Read the file fully (the muxer may rewrite it) and respond with those bytes.
fn respond_file(request: Request, path: &Path, ctype: &str) -> std::io::Result<()> {
    match std::fs::read(path) {
        Ok(data) => respond(request, ctype, data, "no-cache"),
        Err(_) => request.respond(Response::empty(StatusCode(404))),
    }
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
    fn other_methods_405() {
        let (_d, p) = start();
        for m in ["POST", "PUT", "DELETE"] {
            let (st, _, _) = req(p, m, "/live.m3u8");
            assert!(st.contains("405"), "{m}: {st}");
        }
    }
}
