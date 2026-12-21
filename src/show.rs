//! The show loop: scan, order, play each item into the sink paced to wall
//! time, skip failures, rescan at the end of every pass.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use ffmpeg_next::{ChannelLayout, format, frame};

use crate::caption::format_caption;
use crate::scanner::{Item, order, scan};
use crate::sink::SAMPLE_RATE;
use crate::source::{self, Chunk, Source, placeholder};

use crate::config::Config;
use crate::sink::Sink;

pub trait Clock {
    fn now(&self) -> Instant;
    fn sleep_until(&self, t: Instant);
}

pub struct RealClock;

impl Clock for RealClock {
    fn now(&self) -> Instant {
        Instant::now()
    }
    fn sleep_until(&self, t: Instant) {
        let now = Instant::now();
        if t > now {
            std::thread::sleep(t - now);
        }
    }
}

/// What happened, reported to the observer (tests, later the watchdog).
#[derive(Debug)]
#[allow(dead_code)] // paths are read by tests and later the watchdog
pub enum Event<'a> {
    /// About to open an item.
    Start(&'a Path),
    /// An item played to its end.
    Played(&'a Path),
    /// An item failed to open or decode and was skipped; the text is the
    /// logged reason (it names the path).
    Skipped(&'a Path, String),
    /// The folder held nothing; a placeholder was shown.
    Placeholder,
    /// A full pass over the list ended; a rescan follows.
    PassEnd,
}

/// Play the show forever.
pub fn run(cfg: Config, sink: Sink, clock: impl Clock) -> anyhow::Result<()> {
    run_with(&cfg, sink, &clock, &mut |_| true).map(|_| ())
}

/// Play until `observe` returns false; returns the sink so it can be
/// finished.
pub fn run_with(
    cfg: &Config,
    sink: Sink,
    clock: &dyn Clock,
    observe: &mut dyn FnMut(Event) -> bool,
) -> anyhow::Result<Sink> {
    run_inner(cfg, sink, clock, observe, &source::open)
}

type Opener<'o> = dyn Fn(
        &Item,
        &Config,
        &dyn Fn(Option<(u32, u32)>) -> Option<String>,
    ) -> anyhow::Result<Box<dyn Source>>
    + 'o;

fn run_inner(
    cfg: &Config,
    sink: Sink,
    clock: &dyn Clock,
    observe: &mut dyn FnMut(Event) -> bool,
    open: &Opener,
) -> anyhow::Result<Sink> {
    let mut show = Show::new(cfg, sink, clock);
    let mut scanner = Scanner::start(cfg);
    let mut last: Option<PathBuf> = None;
    loop {
        let mut items = loop {
            if let Some(items) = scanner.wait(SCAN_WAIT) {
                break items;
            }
            // A slow scan (big library, network share): keep the stream
            // alive instead of stalling it.
            log::info!("still scanning {}", cfg.media.display());
            let mut src = placeholder(cfg, "Scanning media…", 1);
            show.play(src.as_mut())?;
            show.align_audio()?;
        };
        if items.is_empty() {
            log::warn!(
                "no media found in {}; showing placeholder for {} s",
                cfg.media.display(),
                EMPTY_RESCAN_SECS
            );
            if !observe(Event::Placeholder) {
                return Ok(show.sink);
            }
            let mut src = placeholder(cfg, "No media found", EMPTY_RESCAN_SECS);
            show.play(src.as_mut())?;
            show.align_audio()?;
            scanner = Scanner::start(cfg);
            continue;
        }
        avoid_repeat(&mut items, last.as_deref(), cfg.shuffle);
        // Scan for the next pass while this one plays.
        scanner = Scanner::start(cfg);
        log::info!("starting a pass over {} items", items.len());
        let pass_start = show.video_frames;
        let count = items.len();
        for (i, item) in items.iter().enumerate() {
            if !observe(Event::Start(&item.path)) {
                return Ok(show.sink);
            }
            let caption = |size: Option<(u32, u32)>| {
                cfg.caption
                    .as_deref()
                    .map(|fmt| format_caption(fmt, item, i + 1, count, size))
            };
            let result = open(item, cfg, &caption).and_then(|mut src| show.play(src.as_mut()));
            show.align_audio()?;
            let ev = match result {
                Ok(()) => {
                    last = Some(item.path.clone());
                    Event::Played(&item.path)
                }
                Err(e) if e.downcast_ref::<SinkFailed>().is_some() => return Err(e),
                Err(e) => {
                    let msg = format!("skipping {}: {e:#}", item.path.display());
                    log::warn!("{msg}");
                    Event::Skipped(&item.path, msg)
                }
            };
            if !observe(ev) {
                return Ok(show.sink);
            }
        }
        if !observe(Event::PassEnd) {
            return Ok(show.sink);
        }
        if show.video_frames == pass_start {
            // Nothing played: keep the stream alive and pace the retry
            // instead of rescanning in a hot loop.
            log::warn!(
                "no playable media in {}; retrying in {} s",
                cfg.media.display(),
                EMPTY_RESCAN_SECS
            );
            if !observe(Event::Placeholder) {
                return Ok(show.sink);
            }
            let mut src = placeholder(cfg, "No playable media", EMPTY_RESCAN_SECS);
            show.play(src.as_mut())?;
            show.align_audio()?;
            // The scan started with this pass is older than the wait.
            scanner = Scanner::start(cfg);
        }
    }
}

/// How long the show waits for a scan before showing a 1 s "Scanning"
/// slide; well inside the one segment of lead the output has.
const SCAN_WAIT: Duration = Duration::from_millis(500);

/// One scan-and-order running on its own thread, so a slow walk of a big
/// or networked library never stalls the stream.
struct Scanner {
    rx: mpsc::Receiver<Vec<Item>>,
    done: Option<Vec<Item>>,
}

impl Scanner {
    fn start(cfg: &Config) -> Self {
        let (tx, rx) = mpsc::channel();
        let cfg = cfg.clone();
        std::thread::spawn(move || {
            let items = order(scan(&cfg), &cfg, &mut rand::rng());
            let _ = tx.send(items); // dropped if a newer scan replaced this one
        });
        Scanner { rx, done: None }
    }

    /// The scan's result, waiting up to `limit` for it.
    fn wait(&mut self, limit: Duration) -> Option<Vec<Item>> {
        if self.done.is_none() {
            match self.rx.recv_timeout(limit) {
                Ok(items) => self.done = Some(items),
                Err(mpsc::RecvTimeoutError::Timeout) => return None,
                // The scan thread panicked: treat it as an empty folder.
                Err(mpsc::RecvTimeoutError::Disconnected) => self.done = Some(Vec::new()),
            }
        }
        self.done.take()
    }
}

/// With shuffle on, keep the item that just played from playing again
/// first in the next pass.
fn avoid_repeat(items: &mut [Item], last: Option<&Path>, shuffle: bool) {
    if shuffle && items.len() > 1 && last.is_some_and(|l| items[0].path == l) {
        let n = items.len();
        items.swap(0, n - 1);
    }
}

const EMPTY_RESCAN_SECS: u32 = 60;
/// One HLS segment: the output may run this far ahead of wall time.
const SEGMENT: Duration = Duration::from_secs(2);
const CHUNK: usize = 1024;
/// About 1 s of 1024-sample chunks held while audio runs ahead.
const MAX_QUEUED_CHUNKS: usize = 47;

struct Show<'a> {
    cfg: &'a Config,
    sink: Sink,
    clock: &'a dyn Clock,
    start: Instant,
    /// Global counts across all items: these keep the stream continuous.
    video_frames: u64,
    audio_samples: u64,
    /// Silence samples written (padding), for tests and logs.
    silence_samples: u64,
    /// Source audio that arrived ahead of its video, released as video
    /// catches up.
    queue: VecDeque<frame::Audio>,
}

impl<'a> Show<'a> {
    fn new(cfg: &'a Config, sink: Sink, clock: &'a dyn Clock) -> Self {
        Show {
            cfg,
            sink,
            clock,
            start: clock.now(),
            video_frames: 0,
            audio_samples: 0,
            silence_samples: 0,
            queue: VecDeque::new(),
        }
    }

    /// Audio samples that cover the video written so far (rounded up).
    fn audio_needed(&self) -> u64 {
        (self.video_frames * SAMPLE_RATE as u64).div_ceil(self.cfg.fps as u64)
    }

    /// Pump one source into the sink. Sink errors are fatal; source errors
    /// are returned for the caller to log and skip (the counters keep the
    /// stream continuous whatever was written).
    fn play(&mut self, src: &mut dyn Source) -> anyhow::Result<()> {
        while let Some(chunk) = src.next()? {
            match chunk {
                Chunk::Video(f) => {
                    self.pace();
                    self.release_queued().map_err(fatal)?;
                    // Pad only when there is no real audio waiting: keep
                    // audio within one chunk behind the video.
                    while self.queue.is_empty()
                        && self.audio_samples + CHUNK as u64 <= self.audio_needed()
                    {
                        self.write_silence().map_err(fatal)?;
                    }
                    self.sink.write_video(&f).map_err(fatal)?;
                    self.video_frames += 1;
                }
                Chunk::Audio(a) => {
                    if !self.queue.is_empty()
                        || self.audio_samples >= self.audio_needed() + CHUNK as u64
                    {
                        // Ahead of the video: hold it until video catches up.
                        self.queue.push_back(a);
                        if self.queue.len() > MAX_QUEUED_CHUNKS {
                            self.queue.pop_front();
                            log::warn!("audio more than 1 s ahead of video; dropping a chunk");
                        }
                    } else {
                        self.write_source_audio(&a).map_err(fatal)?;
                    }
                }
            }
        }
        Ok(())
    }

    fn write_source_audio(&mut self, a: &frame::Audio) -> anyhow::Result<()> {
        if self.cfg.mute {
            self.sink.write_audio(&silenced(a))?;
        } else {
            self.sink.write_audio(a)?;
        }
        self.audio_samples += a.samples() as u64;
        Ok(())
    }

    /// Write queued audio while it stays within one chunk ahead of video.
    fn release_queued(&mut self) -> anyhow::Result<()> {
        while self.audio_samples < self.audio_needed() + CHUNK as u64 {
            let Some(a) = self.queue.pop_front() else {
                break;
            };
            self.write_source_audio(&a)?;
        }
        Ok(())
    }

    /// At an item boundary: release held audio that still fits, drop the
    /// rest (it belongs past the item's last frame), then pad silence so
    /// audio covers all video.
    fn align_audio(&mut self) -> anyhow::Result<()> {
        self.release_queued()?;
        if !self.queue.is_empty() {
            log::debug!(
                "dropping {} audio chunks past the end of the item",
                self.queue.len()
            );
            self.queue.clear();
        }
        while self.audio_samples < self.audio_needed() {
            self.write_silence()?;
        }
        Ok(())
    }

    fn write_silence(&mut self) -> anyhow::Result<()> {
        self.sink.write_audio(&silence_chunk())?;
        self.audio_samples += CHUNK as u64;
        self.silence_samples += CHUNK as u64;
        Ok(())
    }

    /// Sleep so the output never runs ahead of wall time by more than one
    /// segment. After a slow decode the output is behind; no sleep then, so
    /// it catches up.
    fn pace(&self) {
        let out = Duration::from_secs_f64(self.video_frames as f64 / self.cfg.fps as f64);
        if out > SEGMENT {
            let t = self.start + (out - SEGMENT);
            if t > self.clock.now() {
                self.clock.sleep_until(t);
            }
        }
    }
}

fn silence_chunk() -> frame::Audio {
    let mut a = frame::Audio::new(
        format::Sample::F32(format::sample::Type::Planar),
        CHUNK,
        ChannelLayout::STEREO,
    );
    a.set_rate(SAMPLE_RATE);
    for c in 0..2 {
        a.plane_mut::<f32>(c)[..CHUNK].fill(0.0);
    }
    a
}

/// A copy of `a` with every sample zeroed (silence in the float formats
/// the show uses), same length and timing, for `MUTE=1`.
fn silenced(a: &frame::Audio) -> frame::Audio {
    let mut s = a.clone();
    if s.format() == format::Sample::F32(format::sample::Type::Planar) {
        // `data_mut` only sizes plane 0 for planar audio; go per channel.
        for c in 0..s.planes() {
            s.plane_mut::<f32>(c).fill(0.0);
        }
    } else {
        for p in 0..s.planes() {
            s.data_mut(p).fill(0);
        }
    }
    s
}

/// Marks sink failures so they are not mistaken for a bad item.
fn fatal(e: anyhow::Error) -> anyhow::Error {
    e.context(SinkFailed)
}

#[derive(Debug)]
struct SinkFailed;

impl std::fmt::Display for SinkFailed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("sink failed")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{EncoderChoice, SortMode};
    use crate::encoder::Chosen;
    use ffmpeg_next as ffmpeg;
    use std::cell::Cell;
    use std::collections::BTreeSet;
    use std::path::PathBuf;
    use std::process::Command;

    const W: u32 = 320;
    const H: u32 = 180;
    const FPS: u32 = 10;

    fn cfg(media: &Path) -> Config {
        Config {
            media: media.to_path_buf(),
            delay: Duration::from_secs(1),
            shuffle: false,
            recursive: true,
            sort: SortMode::Name,
            encoder: EncoderChoice::Software,
            gpu: None,
            width: W,
            height: H,
            fps: FPS,
            caption: Some("%n %u/%l".into()),
            port: 8080,
            hls_dir: PathBuf::from("/dev/shm/hls"),
            mute: false,
        }
    }

    struct FakeClock {
        start: Instant,
        t: Cell<Instant>,
    }

    impl FakeClock {
        fn new() -> Self {
            let now = Instant::now();
            FakeClock {
                start: now,
                t: Cell::new(now),
            }
        }
        fn elapsed(&self) -> Duration {
            self.t.get() - self.start
        }
    }

    impl Clock for FakeClock {
        fn now(&self) -> Instant {
            self.t.get()
        }
        fn sleep_until(&self, t: Instant) {
            if t > self.t.get() {
                self.t.set(t);
            }
        }
    }

    fn ff(args: &[&str]) {
        let st = Command::new("/opt/ffmpeg/bin/ffmpeg")
            .args(["-y", "-hide_banner", "-v", "error"])
            .args(args)
            .status()
            .expect("running ffmpeg");
        assert!(st.success(), "ffmpeg {args:?} failed");
    }

    fn png(path: &Path) {
        ff(&[
            "-f",
            "lavfi",
            "-i",
            "color=c=red:s=64x48",
            "-frames:v",
            "1",
            &path.to_string_lossy(),
        ]);
    }

    /// Completed segments named in the playlist, copied into `keep` before
    /// the muxer deletes them.
    fn keep_segments(hls: &Path, keep: &Path, kept: &mut BTreeSet<u32>) {
        let Ok(m3u8) = std::fs::read_to_string(hls.join("live.m3u8")) else {
            return;
        };
        for name in m3u8.lines().filter(|l| l.ends_with(".ts")) {
            let n: u32 = name
                .trim_start_matches("live")
                .trim_end_matches(".ts")
                .parse()
                .unwrap();
            if kept.insert(n) {
                std::fs::copy(hls.join(name), keep.join(name)).unwrap();
            }
        }
    }

    struct Outcome {
        played: Vec<PathBuf>,
        skipped: Vec<PathBuf>,
        messages: Vec<String>,
        keep: tempfile::TempDir,
        kept: BTreeSet<u32>,
    }

    /// Run the show until `stop` says so, recording events and keeping
    /// every segment.
    fn run_show(
        c: &Config,
        clock: &FakeClock,
        stop: impl FnMut(&Event, &Outcome) -> bool,
    ) -> Outcome {
        run_show_with(c, clock, stop, &source::open)
    }

    fn run_show_with(
        c: &Config,
        clock: &FakeClock,
        mut stop: impl FnMut(&Event, &Outcome) -> bool,
        open: &Opener,
    ) -> Outcome {
        let hls = tempfile::tempdir().unwrap();
        let keep = tempfile::tempdir().unwrap();
        let sink = Sink::open(
            hls.path(),
            c,
            &Chosen {
                name: "libopenh264",
                device: None,
                low_power: false,
            },
        )
        .unwrap();
        let mut o = Outcome {
            played: vec![],
            skipped: vec![],
            messages: vec![],
            keep,
            kept: BTreeSet::new(),
        };
        let keep_path = o.keep.path().to_path_buf();
        let sink = run_inner(
            c,
            sink,
            clock,
            &mut |ev| {
                keep_segments(hls.path(), &keep_path, &mut o.kept);
                match &ev {
                    Event::Played(p) => o.played.push(p.to_path_buf()),
                    Event::Skipped(p, msg) => {
                        o.skipped.push(p.to_path_buf());
                        o.messages.push(msg.clone());
                    }
                    _ => {}
                }
                !stop(&ev, &o)
            },
            open,
        )
        .unwrap();
        sink.finish().unwrap();
        keep_segments(hls.path(), &keep_path, &mut o.kept);
        o
    }

    /// (pts, duration) in 1/90000 for video and audio, per segment.
    fn read_pts(o: &Outcome) -> Vec<(Vec<i64>, Vec<i64>)> {
        let mut out = Vec::new();
        for n in &o.kept {
            let mut ictx =
                ffmpeg::format::input(&o.keep.path().join(format!("live{n}.ts"))).unwrap();
            let kinds: Vec<_> = ictx.streams().map(|s| s.parameters().id()).collect();
            let (mut v, mut a) = (Vec::new(), Vec::new());
            for (st, p) in ictx.packets() {
                assert_eq!(st.time_base(), ffmpeg::Rational::new(1, 90000));
                let pts = p.pts().expect("packet without pts");
                match kinds[st.index()] {
                    ffmpeg::codec::Id::H264 => v.push(pts),
                    ffmpeg::codec::Id::AAC => a.push(pts),
                    other => panic!("unexpected stream {other:?}"),
                }
            }
            out.push((v, a));
        }
        out
    }

    /// Video PTS step exactly 1/fps, audio gap-free, A/V within one AAC
    /// chunk at every segment boundary. Returns the video frame count.
    fn check_continuous(o: &Outcome, fps: u32) -> usize {
        let segs = read_pts(o);
        let v_step = 90000 / fps as i64;
        let a_step = 1024 * 90000 / 48000;
        let (mut last_v, mut last_a) = (None::<i64>, None::<i64>);
        let mut frames = 0;
        for (i, (v, a)) in segs.iter().enumerate() {
            for &p in v {
                if let Some(l) = last_v {
                    assert_eq!(p - l, v_step, "video PTS step in segment {i}");
                }
                last_v = Some(p);
                frames += 1;
            }
            for &p in a {
                if let Some(l) = last_a {
                    assert_eq!(p - l, a_step, "audio PTS gap in segment {i}");
                }
                last_a = Some(p);
            }
            if i + 1 < segs.len() {
                let v_end = last_v.unwrap() + v_step;
                let a_end = last_a.unwrap() + a_step;
                assert!(
                    (a_end - v_end).abs() <= a_step + 90,
                    "A/V apart by {} ticks at segment {i}",
                    a_end - v_end
                );
            }
        }
        frames
    }

    #[test]
    fn timestamps_continuous_over_many_items() {
        let media = tempfile::tempdir().unwrap();
        let fix = tempfile::tempdir().unwrap();
        let pic = fix.path().join("p.png");
        png(&pic);
        let vid_a = fix.path().join("a.mkv");
        ff(&[
            "-f",
            "lavfi",
            "-i",
            "testsrc=s=64x48:r=10:d=1",
            "-f",
            "lavfi",
            "-i",
            "sine=f=440:r=44100:d=1",
            "-c:v",
            "mpeg4",
            "-c:a",
            "pcm_s16le",
            &vid_a.to_string_lossy(),
        ]);
        // Audio ends half-way through the video.
        let vid_short = fix.path().join("s.mkv");
        ff(&[
            "-f",
            "lavfi",
            "-i",
            "testsrc=s=64x48:r=25:d=1",
            "-f",
            "lavfi",
            "-i",
            "sine=f=440:r=48000:d=0.5",
            "-c:v",
            "mpeg4",
            "-c:a",
            "pcm_s16le",
            &vid_short.to_string_lossy(),
        ]);
        let vid_silent = fix.path().join("n.mkv");
        ff(&[
            "-f",
            "lavfi",
            "-i",
            "testsrc=s=64x48:r=30:d=1",
            "-c:v",
            "mpeg4",
            &vid_silent.to_string_lossy(),
        ]);
        let fixtures = [
            (&pic, "png"),
            (&vid_a, "mkv"),
            (&vid_short, "mkv"),
            (&vid_silent, "mkv"),
        ];
        for i in 0..200 {
            let (src, ext) = fixtures[i % fixtures.len()];
            std::fs::copy(src, media.path().join(format!("item{i:03}.{ext}"))).unwrap();
        }
        let c = cfg(media.path());
        let clock = FakeClock::new();
        let o = run_show(&c, &clock, |ev, _| matches!(ev, Event::PassEnd));
        assert_eq!(o.played.len(), 200, "skipped: {:?}", o.skipped);

        let frames = check_continuous(&o, FPS);
        assert_eq!(frames, 200 * FPS as usize);

        // Pacing: never more than one segment ahead of the clock.
        let out = Duration::from_secs(200);
        let el = clock.elapsed();
        assert!(
            el <= out && el + SEGMENT + Duration::from_millis(200) >= out,
            "elapsed {el:?}"
        );
    }

    #[test]
    fn corrupt_item_is_skipped() {
        let media = tempfile::tempdir().unwrap();
        png(&media.path().join("a.png"));
        std::fs::write(media.path().join("b.jpg"), b"not a jpeg at all").unwrap();
        png(&media.path().join("c.png"));
        let c = cfg(media.path());
        let o = run_show(&c, &FakeClock::new(), |ev, _| matches!(ev, Event::PassEnd));
        assert_eq!(
            o.played,
            [media.path().join("a.png"), media.path().join("c.png")]
        );
        assert_eq!(o.skipped, [media.path().join("b.jpg")]);
        let b = media.path().join("b.jpg").display().to_string();
        assert!(
            o.messages[0].starts_with(&format!("skipping {b}:")),
            "{:?}",
            o.messages
        );
    }

    #[test]
    fn file_deleted_after_scan_is_skipped() {
        let media = tempfile::tempdir().unwrap();
        for n in ["a", "b", "c"] {
            png(&media.path().join(format!("{n}.png")));
        }
        let c = cfg(media.path());
        let b = media.path().join("b.png");
        let o = run_show(&c, &FakeClock::new(), |ev, _| {
            if let Event::Start(p) = ev
                && p.ends_with("a.png")
            {
                std::fs::remove_file(&b).unwrap();
            }
            matches!(ev, Event::PassEnd)
        });
        assert_eq!(
            o.played,
            [media.path().join("a.png"), media.path().join("c.png")]
        );
        assert_eq!(o.skipped, std::slice::from_ref(&b));
        assert!(o.messages[0].contains(&*b.to_string_lossy()));
    }

    #[test]
    fn shuffle_never_repeats_the_last_item_first() {
        let item = |n: &str| Item {
            path: PathBuf::from(n),
            kind: crate::scanner::Kind::Picture,
        };
        let mut v = vec![item("a"), item("b"), item("c")];
        avoid_repeat(&mut v, Some(Path::new("a")), true);
        assert_ne!(v[0].path, Path::new("a"));
        assert_eq!(v.len(), 3);
        let mut v = vec![item("a"), item("b")];
        avoid_repeat(&mut v, Some(Path::new("a")), false);
        assert_eq!(v[0].path, Path::new("a"), "sorted order is left alone");
        let mut v = vec![item("a")];
        avoid_repeat(&mut v, Some(Path::new("a")), true);
        assert_eq!(v[0].path, Path::new("a"), "nothing to swap with");
    }

    #[test]
    fn slow_scan_keeps_waiting_without_a_result() {
        let (tx, rx) = mpsc::channel();
        let mut s = Scanner { rx, done: None };
        assert!(s.wait(Duration::from_millis(10)).is_none());
        tx.send(vec![]).unwrap();
        assert_eq!(s.wait(Duration::from_millis(10)), Some(vec![]));
        drop(tx);
        let (tx2, rx2) = mpsc::channel::<Vec<Item>>();
        drop(tx2);
        let mut s = Scanner {
            rx: rx2,
            done: None,
        };
        assert_eq!(
            s.wait(Duration::from_millis(10)),
            Some(vec![]),
            "dead scan = empty"
        );
    }

    #[test]
    fn empty_folder_shows_placeholder_then_rescans() {
        let media = tempfile::tempdir().unwrap();
        let c = cfg(media.path());
        let clock = FakeClock::new();
        let mut placeholders = 0;
        let o = run_show(&c, &clock, |ev, o| {
            if let Event::Placeholder = ev {
                placeholders += 1;
                png(&media.path().join("new.png"));
            }
            !o.played.is_empty()
        });
        assert_eq!(placeholders, 1);
        assert_eq!(o.played, [media.path().join("new.png")]);
        // 60 s of placeholder, then the new picture: the paced clock shows
        // the placeholder really took its 60 s of output.
        let el = clock.elapsed();
        assert!(
            el >= Duration::from_secs(58) && el <= Duration::from_secs(61),
            "{el:?}"
        );
    }

    /// Yields `frames` grey frames, each followed by enough audio, then
    /// fails (if `fail`) or ends. `audio_first` sends `audio_first` chunks
    /// before any video.
    struct FakeSource {
        frames: usize,
        audio_first: usize,
        fail: bool,
        sent_v: usize,
        sent_a: usize,
    }

    impl Source for FakeSource {
        fn next(&mut self) -> anyhow::Result<Option<Chunk>> {
            if self.sent_a < self.audio_first {
                self.sent_a += 1;
                return Ok(Some(Chunk::Audio(silence_chunk())));
            }
            if self.sent_v < self.frames {
                self.sent_v += 1;
                return Ok(Some(Chunk::Video(crate::encoder::grey_frame(W, H))));
            }
            if self.fail {
                anyhow::bail!("decode error mid-item");
            }
            Ok(None)
        }
        fn source_size(&self) -> Option<(u32, u32)> {
            None
        }
    }

    #[test]
    fn mid_item_error_is_skipped_and_stream_continues() {
        let media = tempfile::tempdir().unwrap();
        for n in ["a", "b", "c"] {
            png(&media.path().join(format!("{n}.png")));
        }
        let c = cfg(media.path());
        let open =
            |item: &Item, cfg: &Config, cap: &dyn Fn(Option<(u32, u32)>) -> Option<String>| {
                if item.path.ends_with("b.png") {
                    Ok(Box::new(FakeSource {
                        frames: 5,
                        audio_first: 0,
                        fail: true,
                        sent_v: 0,
                        sent_a: 0,
                    }) as Box<dyn Source>)
                } else {
                    source::open(item, cfg, cap)
                }
            };
        let o = run_show_with(
            &c,
            &FakeClock::new(),
            |ev, _| matches!(ev, Event::PassEnd),
            &open,
        );
        assert_eq!(
            o.played,
            [media.path().join("a.png"), media.path().join("c.png")]
        );
        assert_eq!(o.skipped, [media.path().join("b.png")]);
        assert!(
            o.messages[0].contains("b.png") && o.messages[0].contains("mid-item"),
            "{:?}",
            o.messages
        );
        assert_eq!(check_continuous(&o, FPS), 25);
    }

    #[test]
    fn silenced_keeps_length_and_zeroes_samples() {
        let mut a = silence_chunk();
        for c in 0..2 {
            a.plane_mut::<f32>(c)[..CHUNK].fill(0.5);
        }
        let s = silenced(&a);
        assert_eq!((s.samples(), s.rate(), s.planes()), (CHUNK, SAMPLE_RATE, 2));
        for c in 0..2 {
            assert!(s.plane::<f32>(c)[..CHUNK].iter().all(|&x| x == 0.0));
        }
        // The original is untouched.
        assert_eq!(a.plane::<f32>(0)[0], 0.5);
    }

    #[test]
    fn early_audio_is_kept_not_dropped() {
        let media = tempfile::tempdir().unwrap();
        let hls = tempfile::tempdir().unwrap();
        let c = cfg(media.path());
        let clock = FakeClock::new();
        let sink = Sink::open(
            hls.path(),
            &c,
            &Chosen {
                name: "libopenh264",
                device: None,
                low_power: false,
            },
        )
        .unwrap();
        let mut show = Show::new(&c, sink, &clock);
        // 40 chunks (0.85 s) arrive before the 10 frames (1 s) they belong to.
        let mut src = FakeSource {
            frames: 10,
            audio_first: 40,
            fail: false,
            sent_v: 0,
            sent_a: 0,
        };
        show.play(&mut src).unwrap();
        show.align_audio().unwrap();
        assert_eq!(
            show.audio_samples - show.silence_samples,
            40 * 1024,
            "source audio lost"
        );
        assert!(show.audio_samples >= 48_000 && show.audio_samples < 48_000 + 1024);
        show.sink.finish().unwrap();
    }

    #[test]
    fn all_items_failing_paces_retries_with_placeholder() {
        let media = tempfile::tempdir().unwrap();
        std::fs::write(media.path().join("x.jpg"), b"junk").unwrap();
        std::fs::write(media.path().join("y.jpg"), b"junk").unwrap();
        let c = cfg(media.path());
        let clock = FakeClock::new();
        let (mut opens, mut placeholders) = (0, 0);
        run_show(&c, &clock, |ev, _| {
            match ev {
                Event::Start(_) => opens += 1,
                Event::Placeholder => placeholders += 1,
                _ => {}
            }
            assert!(
                opens <= 2 * (placeholders + 1),
                "busy loop: {opens} opens, {placeholders} placeholders"
            );
            clock.elapsed() >= Duration::from_secs(150)
        });
        assert!(placeholders >= 2, "{placeholders}");
        let per_min = opens as f64 / (clock.elapsed().as_secs_f64() / 60.0);
        assert!(per_min <= 2.5, "{opens} opens in {:?}", clock.elapsed());
    }

    #[test]
    fn timestamps_continuous_at_25_fps() {
        let media = tempfile::tempdir().unwrap();
        for i in 0..8 {
            png(&media.path().join(format!("p{i}.png")));
        }
        let c = Config {
            fps: 25,
            ..cfg(media.path())
        };
        let o = run_show(&c, &FakeClock::new(), |ev, _| matches!(ev, Event::PassEnd));
        assert_eq!(check_continuous(&o, 25), 8 * 25);
    }

    #[test]
    fn avoid_repeat_edge_cases() {
        let items = |ns: &[&str]| -> Vec<Item> {
            ns.iter()
                .map(|n| Item {
                    path: PathBuf::from(n),
                    kind: crate::scanner::Kind::Picture,
                })
                .collect()
        };
        let names = |v: &[Item]| -> Vec<PathBuf> { v.iter().map(|i| i.path.clone()).collect() };

        let mut one = items(&["a"]);
        avoid_repeat(&mut one, Some(Path::new("a")), true);
        assert_eq!(names(&one), names(&items(&["a"])));

        let mut v = items(&["a", "b", "c"]);
        avoid_repeat(&mut v, None, true);
        assert_eq!(names(&v), names(&items(&["a", "b", "c"])));
        avoid_repeat(&mut v, Some(Path::new("z")), true);
        assert_eq!(names(&v), names(&items(&["a", "b", "c"])));
        avoid_repeat(&mut v, Some(Path::new("b")), true);
        assert_eq!(names(&v), names(&items(&["a", "b", "c"])));
        // Without shuffle the order is the user's: leave it.
        avoid_repeat(&mut v, Some(Path::new("a")), false);
        assert_eq!(names(&v), names(&items(&["a", "b", "c"])));
        avoid_repeat(&mut v, Some(Path::new("a")), true);
        assert_eq!(names(&v), names(&items(&["c", "b", "a"])));
    }
}
