//! Liveness checks: the in-process watchdog and the `--healthcheck` probe.

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

/// Exit the process with code 1 when no new segment appears in `dir` for
/// `limit`; Docker's restart policy then brings the server back.
pub fn spawn(dir: PathBuf, limit: Duration) {
    spawn_with(dir, limit, move || {
        log::error!("watchdog: no new HLS segment for {limit:?}; exiting");
        std::process::exit(1);
    });
}

/// Like [`spawn`], but calls `on_stale` (once) instead of exiting.
fn spawn_with<F: FnOnce() + Send + 'static>(dir: PathBuf, limit: Duration, on_stale: F) {
    let poll = (limit / 4).clamp(Duration::from_millis(100), Duration::from_secs(1));
    std::thread::spawn(move || {
        // Until the first segment, measure from start-up.
        let started = SystemTime::now();
        loop {
            std::thread::sleep(poll);
            let newest = newest_segment(&dir).unwrap_or(started).max(started);
            let age = SystemTime::now().duration_since(newest).unwrap_or_default();
            if age >= limit {
                on_stale();
                return;
            }
        }
    });
}

/// Modification time of the newest `*.ts` file in `dir`.
fn newest_segment(dir: &Path) -> Option<SystemTime> {
    std::fs::read_dir(dir)
        .ok()?
        .filter_map(Result::ok)
        .filter(|e| e.path().extension().is_some_and(|x| x == "ts"))
        .filter_map(|e| e.metadata().ok()?.modified().ok())
        .max()
}

/// True when `path` exists and was modified less than `max_age` ago.
pub fn is_fresh(path: &Path, max_age: Duration) -> bool {
    std::fs::metadata(path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| {
            SystemTime::now()
                .duration_since(t)
                .ok()
                .or(Some(Duration::ZERO))
        })
        .is_some_and(|age| age < max_age)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;
    use std::time::Instant;

    #[test]
    fn no_segments_trips_within_two_seconds() {
        let d = tempfile::tempdir().unwrap();
        let (tx, rx) = mpsc::channel();
        let start = Instant::now();
        spawn_with(d.path().to_path_buf(), Duration::from_secs(1), move || {
            let _ = tx.send(());
        });
        rx.recv_timeout(Duration::from_secs(2))
            .expect("watchdog did not trip");
        assert!(start.elapsed() >= Duration::from_secs(1));
    }

    #[test]
    fn fresh_segments_keep_it_quiet() {
        let d = tempfile::tempdir().unwrap();
        let dir = d.path().to_path_buf();
        let (tx, rx) = mpsc::channel();
        spawn_with(dir.clone(), Duration::from_secs(1), move || {
            let _ = tx.send(());
        });
        for i in 0..10 {
            std::fs::write(dir.join(format!("live{i}.ts")), b"x").unwrap();
            std::thread::sleep(Duration::from_millis(250));
        }
        assert!(
            rx.try_recv().is_err(),
            "tripped while segments were arriving"
        );
    }

    #[test]
    fn healthcheck_freshness() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("live.m3u8");
        assert!(
            !is_fresh(&p, Duration::from_secs(30)),
            "missing file is not fresh"
        );
        std::fs::write(&p, b"#EXTM3U").unwrap();
        assert!(is_fresh(&p, Duration::from_secs(30)));
        std::thread::sleep(Duration::from_millis(1100));
        assert!(!is_fresh(&p, Duration::from_secs(1)));
    }
}
