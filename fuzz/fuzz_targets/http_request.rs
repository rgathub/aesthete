//! Sends arbitrary bytes to the HTTP server as one connection. It must never
//! panic, must answer with a well-formed response or none, and must never
//! serve a file from outside the segment folder. The two `long_` seeds are over
//! the server's 8 KB limit, which also lets the fuzzer make inputs that long.
#![no_main]

use std::io::{Read, Write};
use std::net::{Shutdown, TcpStream};
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::OnceLock;
use std::sync::mpsc::{Sender, channel};
use std::time::Duration;

#[allow(dead_code)]
#[path = "../../src/server.rs"]
mod server;

const SECRET: &[u8] = b"outside the segment folder";
const LIMITS: server::Limits = server::Limits {
    read: Duration::from_secs(5),
    write: Duration::from_secs(5),
    response: Duration::from_secs(5),
};

/// A segment folder with a playlist and a segment, next to files that must
/// not be served.
fn segments() -> &'static PathBuf {
    static DIR: OnceLock<PathBuf> = OnceLock::new();
    DIR.get_or_init(|| {
        let root = tempfile::tempdir().unwrap().keep();
        let dir = root.join("hls");
        std::fs::create_dir(&dir).unwrap();
        std::fs::write(dir.join("live.m3u8"), "#EXTM3U\n").unwrap();
        std::fs::write(dir.join("a.ts"), "segment").unwrap();
        std::fs::write(dir.join("b"), SECRET).unwrap();
        std::fs::write(root.join("a.ts"), SECRET).unwrap();
        std::fs::write(root.join("live.m3u8"), SECRET).unwrap();
        dir
    })
}

/// The thread that handles every connection. One thread per input would leave
/// threads still exiting when libFuzzer looks for leaks, and grow its memory.
fn handler() -> &'static Sender<TcpStream> {
    static HANDLER: OnceLock<Sender<TcpStream>> = OnceLock::new();
    HANDLER.get_or_init(|| {
        let (sender, connections) = channel();
        std::thread::spawn(move || {
            for stream in connections {
                let _ = server::handle(stream, segments(), None, LIMITS);
            }
        });
        sender
    })
}

libfuzzer_sys::fuzz_target!(|data: &[u8]| {
    // A socket pair instead of loopback TCP, which would run out of ports.
    let (mut client, server) = UnixStream::pair().unwrap();
    let server = TcpStream::from(OwnedFd::from(server));
    let mut response = Vec::new();
    handler().send(server).expect("the handler thread is gone");
    // The server stops reading at its limit, so a write may fail.
    let _ = client.write_all(data);
    let _ = client.shutdown(Shutdown::Write);
    let _ = client.read_to_end(&mut response);
    if response.is_empty() {
        return;
    }
    let end = response
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .expect("response head has no end");
    let head = std::str::from_utf8(&response[..end]).expect("response head is not text");
    assert!(head.starts_with("HTTP/1.1 "), "bad status line: {head}");
    let body = &response[end + 4..];
    assert!(
        !body.windows(SECRET.len()).any(|w| w == SECRET),
        "served a file from outside the segment folder"
    );
});
