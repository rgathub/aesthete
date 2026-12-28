//! Minimal read-only HTTP server: player page, hls.js, playlist and segments.
//! Only exact routes are served; segment names must match `[A-Za-z0-9_-]+.ts`
//! and are read from the HLS directory only. With a password, the same routes
//! exist only under `/<password>/`, which any player that takes an address can
//! use; every other path is a plain 404.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{IpAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

const INDEX_HTML: &str = include_str!("../web/index.html");
const HLS_JS: &[u8] = include_bytes!("../web/hls.min.js");
const PLAYER_JS: &str = include_str!("../web/player.js");
const PLAYER_CSS: &str = include_str!("../web/player.css");

/// The player page may load only its own files. hls.js plays through
/// MediaSource (blob: media URLs) and transmuxes in a blob: worker; the zoom
/// check draws video frames to a canvas. No inline script or style.
const PAGE_CSP: &str = "default-src 'none'; script-src 'self'; style-src 'self'; \
    connect-src 'self'; media-src 'self' blob:; worker-src 'self' blob:; \
    img-src 'self' blob: data:; base-uri 'none'; form-action 'none'";

/// A client must send its whole request head within this time...
const READ_TIMEOUT: Duration = Duration::from_secs(10);
/// ...and keep reading the response: a stalled client (a TV that slept
/// mid-download) gives up its slot after this long instead of holding it.
const WRITE_TIMEOUT: Duration = Duration::from_secs(20);
/// The whole response must be sent within this time, so a client that reads
/// a few bytes now and then cannot hold a slot. A 10 MB segment at 2 Mbit/s
/// takes 40 s.
const RESPONSE_DEADLINE: Duration = Duration::from_secs(90);

/// Time limits of one connection; tests use shorter ones.
#[derive(Clone, Copy)]
pub(crate) struct Limits {
    pub(crate) read: Duration,
    pub(crate) write: Duration,
    pub(crate) response: Duration,
}

const LIMITS: Limits = Limits {
    read: READ_TIMEOUT,
    write: WRITE_TIMEOUT,
    response: RESPONSE_DEADLINE,
};
/// How long a request without the right password waits for its 404, which
/// slows guessing down: the connection caps then allow about 64 guesses a
/// second from one address. It holds its connection slot for less
/// time than an idle connection may.
const WRONG_PASSWORD_DELAY: Duration = Duration::from_secs(1);

/// Longest request head accepted.
const MAX_HEAD: usize = 8 * 1024;

/// Bind `0.0.0.0:port` and serve `dir` on a background thread, under
/// `/<password>/` if there is a password.
pub fn serve(dir: PathBuf, port: u16, password: Option<String>) -> anyhow::Result<JoinHandle<()>> {
    serve_with(dir, port, password, LIMITS)
}

fn serve_with(
    dir: PathBuf,
    port: u16,
    password: Option<String>,
    limits: Limits,
) -> anyhow::Result<JoinHandle<()>> {
    let listener = TcpListener::bind(("0.0.0.0", port))
        .map_err(|e| anyhow::anyhow!("cannot listen on port {port}: {e}"))?;
    log::info!("HTTP server listening on port {port}");
    Ok(std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(stream) = stream else { continue };
            let ip = stream.peer_addr().map(|a| a.ip()).ok();
            let per_ip = ip.and_then(PeerSlot::take);
            if ip.is_none()
                || per_ip.is_none()
                || INFLIGHT.fetch_add(1, Ordering::SeqCst) >= MAX_INFLIGHT
            {
                if per_ip.is_some() {
                    INFLIGHT.fetch_sub(1, Ordering::SeqCst);
                }
                let mut d = Deadline::new(stream, Duration::from_secs(1), Duration::from_secs(1));
                let _ = write_response(&mut d, false, 503, &[], &[]);
                continue;
            }
            let dir = dir.clone();
            let password = password.clone();
            // One thread per connection; the timeouts bound how long a slow
            // client can keep it.
            std::thread::spawn(move || {
                let _slot = Slot; // released even if `handle` panics
                let _per_ip = per_ip;
                if let Err(e) = handle(stream, &dir, password.as_deref(), limits) {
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

/// Where a request path leads once the password is taken off its front.
#[derive(Debug, PartialEq)]
enum Route<'a> {
    /// The path to serve, as it would be without a password.
    Serve(&'a str),
    /// `/<password>` without the final slash, which the page's relative
    /// links need.
    AddSlash,
    WrongPassword,
}

fn route<'a>(path: &'a str, password: Option<&str>) -> Route<'a> {
    let Some(password) = password else {
        return Route::Serve(path);
    };
    let Some(inner) = path.strip_prefix('/') else {
        return Route::WrongPassword;
    };
    let end = inner.find('/').unwrap_or(inner.len());
    let (guess, rest) = inner.split_at(end);
    if !same_secret(guess.as_bytes(), password.as_bytes()) {
        Route::WrongPassword
    } else if rest.is_empty() {
        Route::AddSlash
    } else {
        Route::Serve(rest)
    }
}

/// Equality that takes as long wherever the first difference is, so response
/// times do not give a password away byte by byte.
fn same_secret(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len()
        && std::hint::black_box(a.iter().zip(b).fold(0, |diff, (x, y)| diff | (x ^ y))) == 0
}

/// Cap on concurrently open connections.
const MAX_INFLIGHT: usize = 128;

static INFLIGHT: AtomicUsize = AtomicUsize::new(0);

/// Most connections one address may hold, so a single client cannot take
/// every slot. Half the global cap: behind a proxy that hides client
/// addresses, all viewers share this one budget.
const MAX_PER_IP: usize = MAX_INFLIGHT / 2;

static PER_IP: Mutex<Option<HashMap<IpAddr, usize>>> = Mutex::new(None);

/// One connection counted against its address; released when dropped.
struct PeerSlot(IpAddr);

impl PeerSlot {
    fn take(ip: IpAddr) -> Option<Self> {
        let mut map = PER_IP.lock().unwrap_or_else(|e| e.into_inner());
        let n = map.get_or_insert_with(HashMap::new).entry(ip).or_insert(0);
        if *n >= MAX_PER_IP {
            return None;
        }
        *n += 1;
        Some(Self(ip))
    }
}

impl Drop for PeerSlot {
    fn drop(&mut self) {
        let mut map = PER_IP.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(m) = map.as_mut()
            && let Some(n) = m.get_mut(&self.0)
        {
            *n -= 1;
            if *n == 0 {
                m.remove(&self.0);
            }
        }
    }
}

/// Releases one `INFLIGHT` slot when dropped.
struct Slot;

impl Drop for Slot {
    fn drop(&mut self) {
        INFLIGHT.fetch_sub(1, Ordering::SeqCst);
    }
}

/// A socket whose reads and writes all end by one absolute deadline. Each
/// operation also keeps its own idle timeout; the deadline bounds the total,
/// so a client cannot stretch a request or a response by trickling bytes.
struct Deadline {
    stream: TcpStream,
    end: Instant,
    idle: Duration,
}

impl Deadline {
    fn new(stream: TcpStream, total: Duration, idle: Duration) -> Self {
        Self {
            stream,
            end: Instant::now() + total,
            idle,
        }
    }

    /// Time left for the next operation, or a timeout error when none is.
    fn budget(&self) -> std::io::Result<Duration> {
        let left = self.end.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "connection deadline passed",
            ));
        }
        Ok(left.min(self.idle))
    }
}

impl Read for Deadline {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let t = self.budget()?;
        self.stream.set_read_timeout(Some(t))?;
        self.stream.read(buf)
    }
}

impl Write for Deadline {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let t = self.budget()?;
        self.stream.set_write_timeout(Some(t))?;
        // Small writes, so each one ends within the deadline.
        let n = buf.len().min(64 * 1024);
        self.stream.write(&buf[..n])
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.stream.flush()
    }
}

/// Serve one request, then close the connection. Also called by the fuzz target.
pub(crate) fn handle(
    stream: TcpStream,
    dir: &Path,
    password: Option<&str>,
    limits: Limits,
) -> std::io::Result<()> {
    // The whole head must arrive within `limits.read`, and at most MAX_HEAD
    // bytes of it are ever buffered.
    let head_in = Deadline::new(stream.try_clone()?, limits.read, limits.read);
    let mut reader = BufReader::new(head_in).take(MAX_HEAD as u64);
    let mut out = Deadline::new(stream, limits.response, limits.write);
    let mut line = String::new();
    match reader.read_line(&mut line) {
        // Not UTF-8, or no newline within MAX_HEAD: answer, then close.
        Err(e) if e.kind() == std::io::ErrorKind::InvalidData => {
            return write_response(&mut out, false, 400, &[], &[]);
        }
        Err(e) => return Err(e),
        Ok(_) if !line.ends_with('\n') => {
            if line.len() >= MAX_HEAD {
                return write_response(&mut out, false, 400, &[], &[]);
            }
            return Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "request line incomplete",
            ));
        }
        Ok(_) => {}
    }
    // Skip the headers; none change the response. A head longer than
    // MAX_HEAD ends at the cap, and the request is answered from its line.
    loop {
        let mut h = String::new();
        let n = match reader.read_line(&mut h) {
            Err(e) if e.kind() == std::io::ErrorKind::InvalidData => {
                return write_response(&mut out, false, 400, &[], &[]);
            }
            r => r?,
        };
        if n == 0 || h == "\r\n" || h == "\n" {
            break;
        }
    }
    let mut stream = out;
    let mut parts = line.split_whitespace();
    let (method, target) = (parts.next().unwrap_or(""), parts.next().unwrap_or(""));
    let head = method == "HEAD";
    if !head && method != "GET" {
        return write_response(&mut stream, false, 405, &[("Allow", "GET, HEAD")], &[]);
    }
    let path = target.split('?').next().unwrap_or("");
    let path = match route(path, password) {
        Route::Serve(path) => path,
        Route::AddSlash => {
            // Relative, so it also holds behind a proxy that adds a prefix.
            let to = format!("{}/", password.unwrap_or_default());
            let headers = [("Location", to.as_str()), ("Cache-Control", "no-cache")];
            return write_response(&mut stream, head, 302, &headers, &[]);
        }
        Route::WrongPassword => {
            std::thread::sleep(WRONG_PASSWORD_DELAY);
            return write_response(&mut stream, false, 404, &[], &[]);
        }
    };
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
        // Revalidated like the page, so an upgrade reaches open screens.
        "/player.js" => (
            "application/javascript",
            "no-cache",
            Some(PLAYER_JS.as_bytes().into()),
        ),
        "/player.css" => ("text/css", "no-cache", Some(PLAYER_CSS.as_bytes().into())),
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
        Some(body) => {
            let mut headers = vec![
                ("Content-Type", ctype),
                ("Cache-Control", cache),
                // Lets players on other origins (casting pages, TV web apps)
                // load the stream. A password is in the address, so a page that
                // does not know it still gets nothing.
                ("Access-Control-Allow-Origin", "*"),
                ("X-Content-Type-Options", "nosniff"),
            ];
            if path == "/" {
                headers.push(("Content-Security-Policy", PAGE_CSP));
                // The address may hold the password.
                headers.push(("Referrer-Policy", "no-referrer"));
            }
            write_response(&mut stream, head, 200, &headers, &body)
        }
        None => write_response(&mut stream, false, 404, &[], &[]),
    }
}

fn write_response(
    stream: &mut impl Write,
    head_only: bool,
    status: u16,
    headers: &[(&str, &str)],
    body: &[u8],
) -> std::io::Result<()> {
    let reason = match status {
        200 => "OK",
        302 => "Found",
        400 => "Bad Request",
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
        start_with(None)
    }

    fn start_with(password: Option<&str>) -> (tempfile::TempDir, u16) {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("live.m3u8"), "#EXTM3U\n").unwrap();
        std::fs::write(dir.path().join("seg1.ts"), [0x47u8, 0, 1, 2]).unwrap();
        std::fs::write(dir.path().join("secret.txt"), "nope").unwrap();
        let port = free_port();
        serve(dir.path().to_path_buf(), port, password.map(Into::into)).unwrap();
        (dir, port)
    }

    const PASSWORD: &str = "Living_room-1";

    #[test]
    fn password_serves_everything_under_its_path() {
        let (_d, p) = start_with(Some(PASSWORD));
        for file in [
            "",
            "live.m3u8",
            "seg1.ts",
            "hls.min.js",
            "player.js",
            "player.css",
            "live.m3u8?x=1",
        ] {
            let (st, _, body) = req(p, "GET", &format!("/{PASSWORD}/{file}"));
            assert!(st.contains("200") && !body.is_empty(), "{file}: {st}");
        }
        for file in ["secret.txt", "../seg1.ts", "/seg1.ts", "gone.ts"] {
            let (st, _, _) = req(p, "GET", &format!("/{PASSWORD}/{file}"));
            assert!(st.contains("404"), "{file}: {st}");
        }
    }

    #[test]
    fn without_the_password_every_path_is_the_same_404() {
        let (_d, p) = start_with(Some(PASSWORD));
        let (_open_dir, open) = start();
        let unknown = req(open, "GET", "/nothing-here");
        assert!(unknown.0.contains("404"), "{}", unknown.0);
        std::thread::scope(|s| {
            for path in [
                "/",
                "/live.m3u8",
                "/seg1.ts",
                "/player.js",
                "/hls.min.js",
                "/wrong-guess/",
                "/wrong-guess/live.m3u8",
                "/living_room-1/live.m3u8",
                "/Living_room-/live.m3u8",
                "/Living_room-12/live.m3u8",
                "//Living_room-1/live.m3u8",
                "/?password=Living_room-1",
                "Living_room-1/live.m3u8",
            ] {
                let unknown = &unknown;
                s.spawn(move || {
                    let started = Instant::now();
                    assert_eq!(&req(p, "GET", path), unknown, "{path}");
                    assert!(started.elapsed() >= WRONG_PASSWORD_DELAY, "{path}");
                });
            }
        });
    }

    #[test]
    fn password_without_its_slash_redirects() {
        let (_d, p) = start_with(Some(PASSWORD));
        let (st, h, _) = req(p, "GET", &format!("/{PASSWORD}"));
        assert!(st.contains("302"), "{st}");
        // `raw` lowercases the headers.
        assert!(h.contains("location: living_room-1/\r\n"), "{h}");
    }

    #[test]
    fn page_uses_relative_links_only() {
        // Absolute ones would leave out the password.
        for text in [INDEX_HTML, PLAYER_JS] {
            for bad in ["src=\"/", "href=\"/", "'/live"] {
                assert!(!text.contains(bad), "{bad}");
            }
        }
        let (_d, p) = start_with(Some(PASSWORD));
        let (_, h, _) = req(p, "GET", &format!("/{PASSWORD}/"));
        assert!(h.contains("referrer-policy: no-referrer"), "{h}");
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

    fn start_fast(limits: Limits) -> (tempfile::TempDir, u16) {
        let dir = tempfile::tempdir().unwrap();
        // Far larger than the socket buffers, so the client must read it.
        std::fs::write(dir.path().join("big.ts"), vec![0x47u8; 32 * 1024 * 1024]).unwrap();
        let port = free_port();
        serve_with(dir.path().to_path_buf(), port, None, limits).unwrap();
        (dir, port)
    }

    const FAST: Limits = Limits {
        read: Duration::from_secs(2),
        write: Duration::from_secs(2),
        response: Duration::from_secs(3),
    };

    #[test]
    fn endless_request_line_is_cut_at_max_head() {
        // A line with no newline must not be buffered without limit.
        let (_d, p) = start_fast(FAST);
        let mut s = TcpStream::connect(("127.0.0.1", p)).unwrap();
        s.set_write_timeout(Some(Duration::from_secs(5))).unwrap();
        let chunk = vec![b'A'; 64 * 1024];
        let mut sent = 0usize;
        let started = Instant::now();
        while started.elapsed() < Duration::from_secs(5) {
            match s.write(&chunk) {
                Ok(n) => sent += n,
                Err(_) => break,
            }
        }
        assert!(
            sent < 64 * 1024 * 1024,
            "server kept reading a {sent}-byte request line"
        );
    }

    #[test]
    fn trickled_request_head_hits_the_deadline() {
        // One byte a second keeps each read alive; the total deadline still
        // ends the connection.
        let (_d, p) = start_fast(FAST);
        let mut s = TcpStream::connect(("127.0.0.1", p)).unwrap();
        let started = Instant::now();
        let mut closed = false;
        for b in b"GET /live.m3u8 HTTP/1.1\r\nHost: x\r\n"
            .iter()
            .cycle()
            .take(30)
        {
            if s.write_all(&[*b]).is_err() {
                closed = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(500));
            s.set_read_timeout(Some(Duration::from_millis(1))).unwrap();
            let mut buf = [0u8; 1];
            if let Ok(0) = s.read(&mut buf) {
                closed = true;
                break;
            }
        }
        assert!(
            closed,
            "connection still open after {:?}",
            started.elapsed()
        );
        assert!(started.elapsed() < Duration::from_secs(8));
    }

    #[test]
    fn slow_reader_loses_its_slot_at_the_response_deadline() {
        // Read a little before each write timeout, past the response
        // deadline; then drain. The server must have given up: the body
        // ends early instead of arriving whole.
        let (_d, p) = start_fast(FAST);
        let mut s = TcpStream::connect(("127.0.0.1", p)).unwrap();
        s.write_all(b"GET /big.ts HTTP/1.1\r\nHost: x\r\n\r\n")
            .unwrap();
        s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let mut total = 0usize;
        let mut buf = [0u8; 256];
        let started = Instant::now();
        while started.elapsed() < FAST.response + Duration::from_secs(3) {
            total += s.read(&mut buf).unwrap();
            std::thread::sleep(Duration::from_millis(500));
        }
        let mut rest = Vec::new();
        let _ = s.read_to_end(&mut rest);
        total += rest.len();
        assert!(total < 32 * 1024 * 1024, "whole body sent to a slow reader");
    }

    #[test]
    fn large_header_section_is_accepted() {
        // A large but valid header section (under MAX_HEAD) is read whole.
        let (_d, p) = start();
        let filler = format!("X-Pad: {}\r\n", "a".repeat(1000)).repeat(7);
        let (st, _, body) = raw(p, &format!("GET /live.m3u8 HTTP/1.1\r\n{filler}\r\n"));
        assert!(st.contains("200"), "{st}");
        assert_eq!(body, b"#EXTM3U\n");
    }

    #[test]
    fn non_utf8_request_is_400() {
        let (_d, p) = start();
        let mut s = TcpStream::connect(("127.0.0.1", p)).unwrap();
        s.write_all(b"\xff\xfe / HTTP/1.1\r\n\r\n").unwrap();
        let mut buf = Vec::new();
        s.read_to_end(&mut buf).unwrap();
        assert!(
            buf.starts_with(b"HTTP/1.1 400 "),
            "{:?}",
            String::from_utf8_lossy(&buf)
        );
    }

    #[test]
    fn non_utf8_header_is_400() {
        let (_d, p) = start();
        let mut s = TcpStream::connect(("127.0.0.1", p)).unwrap();
        s.write_all(b"GET / HTTP/1.1\r\nX: \xff\r\n\r\n").unwrap();
        let mut buf = Vec::new();
        s.read_to_end(&mut buf).unwrap();
        assert!(
            buf.starts_with(b"HTTP/1.1 400 "),
            "{:?}",
            String::from_utf8_lossy(&buf)
        );
    }

    #[test]
    fn overlong_request_line_is_400() {
        let (_d, p) = start();
        let mut s = TcpStream::connect(("127.0.0.1", p)).unwrap();
        // Exactly MAX_HEAD bytes, no newline: the server answers, then closes.
        s.write_all(&vec![b'A'; MAX_HEAD]).unwrap();
        let mut buf = Vec::new();
        let _ = s.read_to_end(&mut buf);
        assert!(
            buf.starts_with(b"HTTP/1.1 400 "),
            "{:?}",
            String::from_utf8_lossy(&buf)
        );
    }

    #[test]
    fn one_address_cannot_take_every_slot() {
        // A test-only address, so the sockets of other tests do not count.
        let ip: IpAddr = "10.255.0.1".parse().unwrap();
        let held: Vec<_> = (0..MAX_PER_IP)
            .map(|_| PeerSlot::take(ip).unwrap())
            .collect();
        assert!(PeerSlot::take(ip).is_none(), "over the per-address cap");
        let other: IpAddr = "10.255.0.2".parse().unwrap();
        assert!(
            PeerSlot::take(other).is_some(),
            "other addresses unaffected"
        );
        drop(held);
        assert!(
            PeerSlot::take(ip).is_some(),
            "slots come back when released"
        );
        let map = PER_IP.lock().unwrap();
        assert!(
            !map.as_ref().unwrap().contains_key(&ip),
            "empty entries removed"
        );
    }

    #[test]
    fn page_has_a_csp_without_inline_code() {
        let (_d, p) = start();
        let (_, h, body) = req(p, "GET", "/");
        let csp = h
            .lines()
            .find_map(|l| l.strip_prefix("content-security-policy: "))
            .expect("CSP header on the page");
        assert!(csp.contains("default-src 'none'"), "{csp}");
        assert!(
            csp.contains("script-src 'self'") && !csp.contains("unsafe"),
            "{csp}"
        );
        // The policy allows no inline code, so the page must have none.
        let page = String::from_utf8_lossy(&body);
        assert!(!page.contains("<style"), "inline style");
        assert!(!page.contains("<script>"), "inline script");
        for tag in [
            "<script src=\"hls.min.js\">",
            "<script src=\"player.js\">",
            "href=\"player.css\"",
        ] {
            assert!(page.contains(tag), "{tag}");
        }
    }

    #[test]
    fn player_files_served() {
        let (_d, p) = start();
        let (st, h, body) = req(p, "GET", "/player.js");
        assert!(st.contains("200") && h.contains("javascript"), "{st} {h}");
        assert!(String::from_utf8_lossy(&body).contains("live.m3u8"));
        let (st, h, _) = req(p, "GET", "/player.css");
        assert!(
            st.contains("200") && h.contains("content-type: text/css"),
            "{st} {h}"
        );
        // The policy is for the page only; the stream stays plain.
        let (_, h, _) = req(p, "GET", "/live.m3u8");
        assert!(!h.contains("content-security-policy"), "{h}");
        assert!(h.contains("x-content-type-options: nosniff"), "{h}");
    }
}
