//! The show loop: scan, order, play each item into the sink paced to wall
//! time, skip failures, rescan at the end of every pass.

use std::path::Path;
use std::time::{Duration, Instant};

use ffmpeg_next::{ChannelLayout, format, frame};

use crate::caption::format_caption;
use crate::scanner::{order, scan};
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
    /// An item failed to open or decode and was skipped.
    Skipped(&'a Path),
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
    let mut show = Show { cfg, sink, clock, start: clock.now(), video_frames: 0, audio_samples: 0 };
    let mut rng = rand::rng();
    loop {
        let items = order(scan(cfg), cfg, &mut rng);
        if items.is_empty() {
            log::warn!("no media found in {}; showing placeholder for {} s", cfg.media.display(), EMPTY_RESCAN_SECS);
            if !observe(Event::Placeholder) {
                return Ok(show.sink);
            }
            let mut src = placeholder(cfg, "No media found", EMPTY_RESCAN_SECS);
            show.play(src.as_mut())?;
            show.align_audio()?;
            continue;
        }
        log::info!("starting a pass over {} items", items.len());
        let count = items.len();
        for (i, item) in items.iter().enumerate() {
            if !observe(Event::Start(&item.path)) {
                return Ok(show.sink);
            }
            let caption = |size: Option<(u32, u32)>| {
                cfg.caption.as_deref().map(|fmt| format_caption(fmt, item, i + 1, count, size))
            };
            let result = source::open(item, cfg, &caption).and_then(|mut src| show.play(src.as_mut()));
            show.align_audio()?;
            let ev = match result {
                Ok(()) => Event::Played(&item.path),
                Err(e) if e.downcast_ref::<SinkFailed>().is_some() => return Err(e),
                Err(e) => {
                    log::warn!("skipping {}: {e:#}", item.path.display());
                    Event::Skipped(&item.path)
                }
            };
            if !observe(ev) {
                return Ok(show.sink);
            }
        }
        if !observe(Event::PassEnd) {
            return Ok(show.sink);
        }
    }
}

const EMPTY_RESCAN_SECS: u32 = 60;
/// One HLS segment: the output may run this far ahead of wall time.
const SEGMENT: Duration = Duration::from_secs(2);
const CHUNK: usize = 1024;

struct Show<'a> {
    cfg: &'a Config,
    sink: Sink,
    clock: &'a dyn Clock,
    start: Instant,
    /// Global counts across all items: these keep the stream continuous.
    video_frames: u64,
    audio_samples: u64,
}

impl Show<'_> {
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
                    // Keep audio within one chunk behind the video.
                    while self.audio_samples + CHUNK as u64 <= self.audio_needed() {
                        self.write_silence().map_err(fatal)?;
                    }
                    self.sink.write_video(&f).map_err(fatal)?;
                    self.video_frames += 1;
                }
                Chunk::Audio(a) => {
                    // Never let audio run more than one chunk ahead.
                    if self.audio_samples >= self.audio_needed() + CHUNK as u64 {
                        continue;
                    }
                    self.sink.write_audio(&a).map_err(fatal)?;
                    self.audio_samples += a.samples() as u64;
                }
            }
        }
        Ok(())
    }

    /// At an item boundary: pad silence so audio covers all video.
    fn align_audio(&mut self) -> anyhow::Result<()> {
        while self.audio_samples < self.audio_needed() {
            self.write_silence()?;
        }
        Ok(())
    }

    fn write_silence(&mut self) -> anyhow::Result<()> {
        let mut a = frame::Audio::new(format::Sample::F32(format::sample::Type::Planar), CHUNK, ChannelLayout::STEREO);
        a.set_rate(SAMPLE_RATE);
        for c in 0..2 {
            a.plane_mut::<f32>(c)[..CHUNK].fill(0.0);
        }
        self.sink.write_audio(&a)?;
        self.audio_samples += CHUNK as u64;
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
        }
    }

    struct FakeClock {
        start: Instant,
        t: Cell<Instant>,
    }

    impl FakeClock {
        fn new() -> Self {
            let now = Instant::now();
            FakeClock { start: now, t: Cell::new(now) }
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
        ff(&["-f", "lavfi", "-i", "color=c=red:s=64x48", "-frames:v", "1", &path.to_string_lossy()]);
    }

    /// Completed segments named in the playlist, copied into `keep` before
    /// the muxer deletes them.
    fn keep_segments(hls: &Path, keep: &Path, kept: &mut BTreeSet<u32>) {
        let Ok(m3u8) = std::fs::read_to_string(hls.join("live.m3u8")) else { return };
        for name in m3u8.lines().filter(|l| l.ends_with(".ts")) {
            let n: u32 = name.trim_start_matches("live").trim_end_matches(".ts").parse().unwrap();
            if kept.insert(n) {
                std::fs::copy(hls.join(name), keep.join(name)).unwrap();
            }
        }
    }

    struct Outcome {
        played: Vec<PathBuf>,
        skipped: Vec<PathBuf>,
        keep: tempfile::TempDir,
        kept: BTreeSet<u32>,
    }

    /// Run the show until `stop` says so, recording events and keeping
    /// every segment.
    fn run_show(
        c: &Config,
        clock: &FakeClock,
        mut stop: impl FnMut(&Event, &Outcome) -> bool,
    ) -> Outcome {
        let hls = tempfile::tempdir().unwrap();
        let keep = tempfile::tempdir().unwrap();
        let sink = Sink::open(hls.path(), c, &Chosen { name: "libopenh264", device: None }).unwrap();
        let mut o = Outcome { played: vec![], skipped: vec![], keep, kept: BTreeSet::new() };
        let keep_path = o.keep.path().to_path_buf();
        let sink = run_with(c, sink, clock, &mut |ev| {
            keep_segments(hls.path(), &keep_path, &mut o.kept);
            match &ev {
                Event::Played(p) => o.played.push(p.to_path_buf()),
                Event::Skipped(p) => o.skipped.push(p.to_path_buf()),
                _ => {}
            }
            !stop(&ev, &o)
        })
        .unwrap();
        sink.finish().unwrap();
        keep_segments(hls.path(), &keep_path, &mut o.kept);
        o
    }

    /// (pts, duration) in 1/90000 for video and audio, per segment.
    fn read_pts(o: &Outcome) -> Vec<(Vec<i64>, Vec<i64>)> {
        let mut out = Vec::new();
        for n in &o.kept {
            let mut ictx = ffmpeg::format::input(&o.keep.path().join(format!("live{n}.ts"))).unwrap();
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

    #[test]
    fn timestamps_continuous_over_many_items() {
        let media = tempfile::tempdir().unwrap();
        let fix = tempfile::tempdir().unwrap();
        let pic = fix.path().join("p.png");
        png(&pic);
        let vid_a = fix.path().join("a.mkv");
        ff(&[
            "-f", "lavfi", "-i", "testsrc=s=64x48:r=10:d=1", "-f", "lavfi", "-i", "sine=f=440:r=44100:d=1",
            "-c:v", "mpeg4", "-c:a", "pcm_s16le", &vid_a.to_string_lossy(),
        ]);
        // Audio ends half-way through the video.
        let vid_short = fix.path().join("s.mkv");
        ff(&[
            "-f", "lavfi", "-i", "testsrc=s=64x48:r=25:d=1", "-f", "lavfi", "-i", "sine=f=440:r=48000:d=0.5",
            "-c:v", "mpeg4", "-c:a", "pcm_s16le", &vid_short.to_string_lossy(),
        ]);
        let vid_silent = fix.path().join("n.mkv");
        ff(&["-f", "lavfi", "-i", "testsrc=s=64x48:r=30:d=1", "-c:v", "mpeg4", &vid_silent.to_string_lossy()]);
        let fixtures = [(&pic, "png"), (&vid_a, "mkv"), (&vid_short, "mkv"), (&vid_silent, "mkv")];
        for i in 0..200 {
            let (src, ext) = fixtures[i % fixtures.len()];
            std::fs::copy(src, media.path().join(format!("item{i:03}.{ext}"))).unwrap();
        }
        let c = cfg(media.path());
        let clock = FakeClock::new();
        let o = run_show(&c, &clock, |ev, _| matches!(ev, Event::PassEnd));
        assert_eq!(o.played.len(), 200, "skipped: {:?}", o.skipped);

        let segs = read_pts(&o);
        let v_step = 90000 / FPS as i64;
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
                assert!((a_end - v_end).abs() < 4500, "A/V apart by {} ticks at segment {i}", a_end - v_end);
            }
        }
        assert_eq!(frames, 200 * FPS as usize);

        // Pacing: never more than one segment ahead of the clock.
        let out = Duration::from_secs(200);
        let el = clock.elapsed();
        assert!(el <= out && el + SEGMENT + Duration::from_millis(200) >= out, "elapsed {el:?}");
    }

    #[test]
    fn corrupt_item_is_skipped() {
        let media = tempfile::tempdir().unwrap();
        png(&media.path().join("a.png"));
        std::fs::write(media.path().join("b.jpg"), b"not a jpeg at all").unwrap();
        png(&media.path().join("c.png"));
        let c = cfg(media.path());
        let o = run_show(&c, &FakeClock::new(), |ev, _| matches!(ev, Event::PassEnd));
        assert_eq!(o.played, [media.path().join("a.png"), media.path().join("c.png")]);
        assert_eq!(o.skipped, [media.path().join("b.jpg")]);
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
            if let Event::Start(p) = ev {
                if p.ends_with("a.png") {
                    std::fs::remove_file(&b).unwrap();
                }
            }
            matches!(ev, Event::PassEnd)
        });
        assert_eq!(o.played, [media.path().join("a.png"), media.path().join("c.png")]);
        assert_eq!(o.skipped, [b]);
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
        assert!(el >= Duration::from_secs(58) && el <= Duration::from_secs(61), "{el:?}");
    }
}
