//! Per-item sources: decode a picture or video with FFmpeg and yield
//! fixed-size yuv420p frames at the output rate plus 48 kHz stereo audio
//! (planar f32, 1024-sample chunks). Timestamps on the produced frames are
//! meaningless; the sink owns them.

use std::collections::VecDeque;
use std::ffi::CStr;
use std::path::Path;

use anyhow::{Context as _, bail};
use ffmpeg_next as ffmpeg;
use ffmpeg::{ChannelLayout, Rational, codec, filter, format, frame, media};

use crate::config::Config;
use crate::scanner::{Item, Kind};

pub const FONT: &str = "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf";
const RATE: usize = 48_000;
const CHUNK: usize = 1024;
/// Upper bound on decoded frames kept for an animated picture.
const MAX_PICTURE_FRAMES: usize = 600;

pub enum Chunk {
    Video(frame::Video),
    Audio(frame::Audio),
}

pub trait Source {
    fn next(&mut self) -> anyhow::Result<Option<Chunk>>;
    fn source_size(&self) -> Option<(u32, u32)>;
}

/// Open `item` for playing. `caption` is the already-formatted text to draw
/// bottom-left, if any.
pub fn open(item: &Item, cfg: &Config, caption: Option<String>) -> anyhow::Result<Box<dyn Source>> {
    ffmpeg::init()?;
    let res: anyhow::Result<Box<dyn Source>> = match item.kind {
        Kind::Picture => PictureSource::open(&item.path, cfg, caption.as_deref()).map(|s| Box::new(s) as _),
        Kind::Video => VideoSource::open(&item.path, cfg, caption.as_deref()).map(|s| Box::new(s) as _),
    };
    res.with_context(|| format!("opening {}", item.path.display()))
}

/// A black slide with `text` centred, shown for `secs` seconds.
pub fn placeholder(cfg: &Config, text: &str, secs: u32) -> Box<dyn Source> {
    let frames = (secs * cfg.fps) as usize;
    let slide = render_placeholder(cfg, text).unwrap_or_else(|e| {
        log::warn!("placeholder text could not be drawn: {e:#}");
        black_frame(cfg.width, cfg.height)
    });
    Box::new(FramesSource::new(vec![(slide, 0.0)], frames, cfg.fps, None))
}

// ---------------------------------------------------------------- audio

fn silence(n: usize) -> frame::Audio {
    let mut a = frame::Audio::new(format::Sample::F32(format::sample::Type::Planar), n, ChannelLayout::STEREO);
    a.set_rate(RATE as u32);
    for c in 0..2 {
        a.plane_mut::<f32>(c)[..n].fill(0.0);
    }
    a
}

/// Releases audio chunks in step with the video frames emitted, so each
/// item's audio never runs ahead of its video; fills silence where the
/// file has no (or too little) audio and drops audio beyond the video end.
struct AudioGate {
    fps: usize,
    pending: VecDeque<frame::Audio>,
    emitted: usize,
}

impl AudioGate {
    fn new(fps: u32) -> Self {
        AudioGate { fps: fps as usize, pending: VecDeque::new(), emitted: 0 }
    }

    /// Chunks to emit after `frames` video frames. With `real_audio_done`
    /// unset, waits for decoded audio instead of inventing silence.
    fn release(&mut self, frames: usize, real_audio_done: bool, out: &mut VecDeque<Chunk>) {
        let target = frames * RATE / self.fps;
        while self.emitted + CHUNK <= target {
            let a = match self.pending.pop_front() {
                Some(a) => a,
                None if real_audio_done => silence(CHUNK),
                None => break,
            };
            self.emitted += CHUNK;
            out.push_back(Chunk::Audio(a));
        }
    }
}

// ---------------------------------------------------------------- filters

/// Escape `s` as one filter option value inside a filtergraph description
/// (two levels: option quoting, then graph-description escaping).
fn escape_filter_value(s: &str) -> String {
    let lvl1 = format!("'{}'", s.replace('\'', "'\\''"));
    let mut out = String::with_capacity(lvl1.len() * 2);
    for c in lvl1.chars() {
        if matches!(c, '\\' | '\'' | '[' | ']' | ',' | ';') {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

fn drawtext_caption(cfg: &Config, text: &str) -> String {
    let size = (cfg.height / 27).max(8);
    let margin = (cfg.height / 40).max(2);
    format!(
        "drawtext=fontfile={FONT}:expansion=none:text={}:fontcolor=white:fontsize={size}:\
         borderw={}:bordercolor=black:x={margin}:y=h-th-{margin}",
        escape_filter_value(text),
        (size / 16).max(1)
    )
}

fn drawtext_centred(cfg: &Config, text: &str) -> String {
    let size = (cfg.height / 18).max(8);
    format!(
        "drawtext=fontfile={FONT}:expansion=none:text={}:fontcolor=white:fontsize={size}:\
         x=(w-tw)/2:y=(h-th)/2",
        escape_filter_value(text)
    )
}

/// Filters applying an orientation (as in the ffmpeg CLI's autorotate).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
struct Orientation {
    filters: &'static str,
    swaps: bool,
}

impl Orientation {
    fn from_exif(o: u16) -> Self {
        let (filters, swaps) = match o {
            2 => ("hflip", false),
            3 => ("hflip,vflip", false),
            4 => ("vflip", false),
            5 => ("transpose=cclock_flip", true),
            6 => ("transpose=clock", true),
            7 => ("transpose=clock_flip", true),
            8 => ("transpose=cclock", true),
            _ => ("", false),
        };
        Orientation { filters, swaps }
    }

    /// From a 3x3 display matrix (`AV_FRAME_DATA_DISPLAYMATRIX` layout).
    fn from_matrix(m: &[i32; 9]) -> Self {
        // SAFETY: m points at 9 valid i32 values.
        let rot = unsafe { ffmpeg::ffi::av_display_rotation_get(m.as_ptr()) };
        let mut theta = -rot.round();
        theta -= 360.0 * (theta / 360.0 + 0.9 / 360.0).floor();
        let (filters, swaps) = if (theta - 90.0).abs() < 1.0 {
            (if m[3] > 0 { "transpose=cclock_flip" } else { "transpose=clock" }, true)
        } else if (theta - 180.0).abs() < 1.0 {
            match (m[0] < 0, m[4] < 0) {
                (true, true) => ("hflip,vflip", false),
                (true, false) => ("hflip", false),
                (false, true) => ("vflip", false),
                (false, false) => ("", false),
            }
        } else if (theta - 270.0).abs() < 1.0 {
            (if m[3] < 0 { "transpose=clock_flip" } else { "transpose=cclock" }, true)
        } else if theta.abs() < 1.0 && m[4] < 0 {
            ("vflip", false)
        } else {
            ("", false)
        };
        Orientation { filters, swaps }
    }

    fn display_size(&self, w: u32, h: u32) -> (u32, u32) {
        if self.swaps { (h, w) } else { (w, h) }
    }
}

fn matrix_from_bytes(b: &[u8]) -> Option<[i32; 9]> {
    if b.len() < 36 {
        return None;
    }
    let mut m = [0i32; 9];
    for (i, v) in m.iter_mut().enumerate() {
        *v = i32::from_ne_bytes(b[i * 4..i * 4 + 4].try_into().ok()?);
    }
    Some(m)
}

fn frame_matrix(f: &frame::Video) -> Option<[i32; 9]> {
    f.side_data(frame::side_data::Type::DisplayMatrix).and_then(|sd| matrix_from_bytes(sd.data()))
}

fn stream_matrix(st: &format::stream::Stream) -> Option<[i32; 9]> {
    // SAFETY: codecpar is valid for the life of the stream; the side data
    // array has nb_coded_side_data entries.
    unsafe {
        let par = st.parameters().as_ptr();
        let sd = ffmpeg::ffi::av_packet_side_data_get(
            (*par).coded_side_data,
            (*par).nb_coded_side_data,
            ffmpeg::ffi::AVPacketSideDataType::AV_PKT_DATA_DISPLAYMATRIX,
        );
        if sd.is_null() {
            return None;
        }
        matrix_from_bytes(std::slice::from_raw_parts((*sd).data, (*sd).size))
    }
}

/// Orientation tag (0x0112) of a JPEG's EXIF block, if any.
fn jpeg_exif_orientation(data: &[u8]) -> Option<u16> {
    if data.get(..2)? != [0xFF, 0xD8] {
        return None;
    }
    let mut i = 2;
    while i + 4 <= data.len() && data[i] == 0xFF {
        let marker = data[i + 1];
        if marker == 0xDA || marker == 0xD9 {
            return None;
        }
        let len = u16::from_be_bytes([data[i + 2], data[i + 3]]) as usize;
        let seg = data.get(i + 4..i + 2 + len)?;
        if marker == 0xE1 && seg.starts_with(b"Exif\0\0") {
            return tiff_orientation(&seg[6..]);
        }
        i += 2 + len;
    }
    None
}

fn tiff_orientation(t: &[u8]) -> Option<u16> {
    let be = match t.get(..2)? {
        b"MM" => true,
        b"II" => false,
        _ => return None,
    };
    let u16_at = |o: usize| -> Option<u16> {
        let b = [*t.get(o)?, *t.get(o + 1)?];
        Some(if be { u16::from_be_bytes(b) } else { u16::from_le_bytes(b) })
    };
    let u32_at = |o: usize| -> Option<u32> {
        let b = [*t.get(o)?, *t.get(o + 1)?, *t.get(o + 2)?, *t.get(o + 3)?];
        Some(if be { u32::from_be_bytes(b) } else { u32::from_le_bytes(b) })
    };
    let ifd = u32_at(4)? as usize;
    let n = u16_at(ifd)? as usize;
    for k in 0..n {
        let e = ifd + 2 + k * 12;
        if u16_at(e)? == 0x0112 {
            return u16_at(e + 8);
        }
    }
    None
}

fn is_again(e: &ffmpeg::Error) -> bool {
    matches!(e, ffmpeg::Error::Other { errno } if *errno == ffmpeg::ffi::EAGAIN)
}

/// buffer -> `chain` -> buffersink, for frames shaped like `f`.
fn video_graph(f: &frame::Video, tb: Rational, chain: &str) -> anyhow::Result<filter::Graph> {
    let mut g = filter::Graph::new();
    let sar = f.aspect_ratio();
    let sar = if sar.numerator() <= 0 || sar.denominator() <= 0 { Rational::new(1, 1) } else { sar };
    let tb = if tb.numerator() <= 0 || tb.denominator() <= 0 { Rational::new(1, 25) } else { tb };
    let args = format!(
        "video_size={}x{}:pix_fmt={}:time_base={}/{}:pixel_aspect={}/{}",
        f.width(),
        f.height(),
        ffmpeg::ffi::AVPixelFormat::from(f.format()) as i32,
        tb.numerator(),
        tb.denominator(),
        sar.numerator(),
        sar.denominator()
    );
    g.add(&filter::find("buffer").context("buffer filter")?, "in", &args)?;
    g.add(&filter::find("buffersink").context("buffersink filter")?, "out", "")?;
    g.output("in", 0)?.input("out", 0)?.parse(chain).with_context(|| format!("filter graph {chain}"))?;
    g.validate()?;
    Ok(g)
}

/// The fit-to-output chain: orientation, scale keeping aspect, black pad,
/// optional fps, yuv420p, optional caption.
fn fit_chain(cfg: &Config, o: Orientation, fps: bool, caption: Option<&str>) -> String {
    let (w, h) = (cfg.width, cfg.height);
    let mut parts: Vec<String> = Vec::new();
    if !o.filters.is_empty() {
        parts.push(o.filters.to_string());
    }
    parts.push(format!("scale={w}:{h}:force_original_aspect_ratio=decrease:force_divisible_by=2"));
    parts.push("format=yuv420p".into());
    parts.push(format!("pad={w}:{h}:(ow-iw)/2:(oh-ih)/2:black"));
    parts.push("setsar=1".into());
    if fps {
        parts.push(format!("fps={}", cfg.fps));
    }
    if let Some(t) = caption.filter(|t| !t.is_empty()) {
        parts.push(drawtext_caption(cfg, t));
    }
    parts.join(",")
}

fn drain_video_sink(g: &mut filter::Graph, mut each: impl FnMut(frame::Video)) -> anyhow::Result<bool> {
    loop {
        let mut f = frame::Video::empty();
        match g.get("out").unwrap().sink().frame(&mut f) {
            Ok(()) => each(f),
            Err(ffmpeg::Error::Eof) => return Ok(true),
            Err(e) if is_again(&e) => return Ok(false),
            Err(e) => return Err(e.into()),
        }
    }
}

fn black_frame(w: u32, h: u32) -> frame::Video {
    let mut f = frame::Video::new(format::Pixel::YUV420P, w, h);
    f.data_mut(0).fill(16);
    f.data_mut(1).fill(128);
    f.data_mut(2).fill(128);
    f
}

fn render_placeholder(cfg: &Config, text: &str) -> anyhow::Result<frame::Video> {
    ffmpeg::init()?;
    let mut f = black_frame(cfg.width, cfg.height);
    f.set_pts(Some(0));
    let mut g = video_graph(&f, Rational::new(1, cfg.fps as i32), &drawtext_centred(cfg, text))?;
    g.get("in").unwrap().source().add(&f)?;
    g.get("in").unwrap().source().flush()?;
    let mut out = None;
    drain_video_sink(&mut g, |f| out = out.take().or(Some(f)))?;
    out.context("drawtext produced no frame")
}

// ---------------------------------------------------------------- pictures

/// Repeats a fixed set of frames (a still, or an animation with per-frame
/// durations in seconds, looped) for `total` output frames, with silence.
struct FramesSource {
    frames: Vec<(frame::Video, f64)>,
    starts: Vec<f64>,
    cycle: f64,
    total: usize,
    shown: usize,
    fps: u32,
    gate: AudioGate,
    out: VecDeque<Chunk>,
    size: Option<(u32, u32)>,
}

impl FramesSource {
    fn new(frames: Vec<(frame::Video, f64)>, total: usize, fps: u32, size: Option<(u32, u32)>) -> Self {
        let mut starts = Vec::with_capacity(frames.len());
        let mut t = 0.0;
        for (_, d) in &frames {
            starts.push(t);
            t += d;
        }
        FramesSource { frames, starts, cycle: t, total, shown: 0, fps, gate: AudioGate::new(fps), out: VecDeque::new(), size }
    }

    fn frame_at(&self, i: usize) -> &frame::Video {
        if self.frames.len() == 1 || self.cycle <= 0.0 {
            return &self.frames[0].0;
        }
        let t = (i as f64 / self.fps as f64) % self.cycle;
        let k = self.starts.partition_point(|&s| s <= t).saturating_sub(1);
        &self.frames[k].0
    }
}

impl Source for FramesSource {
    fn next(&mut self) -> anyhow::Result<Option<Chunk>> {
        if let Some(c) = self.out.pop_front() {
            return Ok(Some(c));
        }
        if self.shown >= self.total {
            return Ok(None);
        }
        let f = self.frame_at(self.shown).clone();
        self.shown += 1;
        self.gate.release(self.shown, true, &mut self.out);
        Ok(Some(Chunk::Video(f)))
    }

    fn source_size(&self) -> Option<(u32, u32)> {
        self.size
    }
}

struct PictureSource;

impl PictureSource {
    fn open(path: &Path, cfg: &Config, caption: Option<&str>) -> anyhow::Result<FramesSource> {
        let mut ictx = format::input(&path)?;
        let st = ictx.streams().best(media::Type::Video).context("no picture stream")?;
        let idx = st.index();
        let tb = st.time_base();
        let st_matrix = stream_matrix(&st);
        let mut dec = codec::context::Context::from_parameters(st.parameters())?.decoder().video()?;

        let mut decoded: Vec<frame::Video> = Vec::new();
        let receive = |dec: &mut ffmpeg::decoder::Video, decoded: &mut Vec<frame::Video>| -> anyhow::Result<()> {
            loop {
                let mut f = frame::Video::empty();
                match dec.receive_frame(&mut f) {
                    Ok(()) => {
                        if decoded.len() < MAX_PICTURE_FRAMES {
                            decoded.push(f);
                        }
                    }
                    Err(ffmpeg::Error::Eof) => return Ok(()),
                    Err(e) if is_again(&e) => return Ok(()),
                    Err(e) => return Err(e.into()),
                }
            }
        };
        for (s, pkt) in ictx.packets() {
            if s.index() != idx {
                continue;
            }
            dec.send_packet(&pkt).context("decoding picture")?;
            receive(&mut dec, &mut decoded)?;
            if decoded.len() >= MAX_PICTURE_FRAMES {
                break;
            }
        }
        dec.send_eof()?;
        receive(&mut dec, &mut decoded)?;
        let first = decoded.first().context("picture decoded to no frames")?;

        let orient = match frame_matrix(first).or(st_matrix) {
            Some(m) => Orientation::from_matrix(&m),
            None => std::fs::read(path)
                .ok()
                .and_then(|d| jpeg_exif_orientation(&d))
                .map(Orientation::from_exif)
                .unwrap_or_default(),
        };
        let size = Some(orient.display_size(first.width(), first.height()));

        // Per-frame durations (seconds) from timestamps; last from its own
        // duration field, else the mean, else 0.1 s.
        let secs = |ts: i64| ts as f64 * tb.numerator() as f64 / tb.denominator().max(1) as f64;
        let pts: Vec<Option<i64>> = decoded.iter().map(|f| f.timestamp().or(f.pts())).collect();
        let mut durs = Vec::with_capacity(decoded.len());
        for k in 0..decoded.len() {
            let d = match (pts[k], pts.get(k + 1).copied().flatten()) {
                (Some(a), Some(b)) if b > a => secs(b - a),
                _ => {
                    // SAFETY: reading a plain field of a valid frame.
                    let own = unsafe { (*decoded[k].as_ptr()).duration };
                    if own > 0 { secs(own) } else { 0.0 }
                }
            };
            durs.push(d);
        }
        if decoded.len() > 1 {
            let known: Vec<f64> = durs.iter().copied().filter(|d| *d > 0.0).collect();
            let mean = if known.is_empty() { 0.1 } else { known.iter().sum::<f64>() / known.len() as f64 };
            for d in durs.iter_mut().filter(|d| **d <= 0.0) {
                *d = mean;
            }
        }

        // Each frame through its own fit chain (frames of an animation may
        // differ in size or format; this keeps the graph trivially correct).
        let chain = fit_chain(cfg, orient, false, caption);
        let mut frames = Vec::with_capacity(decoded.len());
        let mut graph: Option<(filter::Graph, (u32, u32, format::Pixel))> = None;
        for (mut f, d) in decoded.into_iter().zip(durs) {
            let shape = (f.width(), f.height(), f.format());
            if graph.as_ref().is_none_or(|(_, s)| *s != shape) {
                graph = Some((video_graph(&f, tb, &chain)?, shape));
            }
            let g = &mut graph.as_mut().unwrap().0;
            f.set_pts(Some(frames.len() as i64));
            g.get("in").unwrap().source().add(&f)?;
            let mut got = None;
            drain_video_sink(g, |o| got = Some(o))?;
            if let Some(o) = got {
                frames.push((o, d));
            }
        }
        if frames.is_empty() {
            // A filter may hold the frame until EOF.
            if let Some((mut g, _)) = graph {
                g.get("in").unwrap().source().flush()?;
                let mut got = None;
                drain_video_sink(&mut g, |o| got = Some(o))?;
                if let Some(o) = got {
                    frames.push((o, 0.0));
                }
            }
        }
        if frames.is_empty() {
            bail!("picture produced no frames");
        }
        let total = (cfg.delay.as_secs_f64() * cfg.fps as f64).round() as usize;
        Ok(FramesSource::new(frames, total.max(1), cfg.fps, size))
    }
}

// ---------------------------------------------------------------- videos

struct AudioIn {
    idx: usize,
    dec: ffmpeg::decoder::Audio,
    graph: Option<filter::Graph>,
}

struct VideoSource {
    ictx: format::context::Input,
    v_idx: usize,
    v_tb: Rational,
    vdec: ffmpeg::decoder::Video,
    vgraph: Option<filter::Graph>,
    chain_cfg: (Config, Option<String>),
    st_matrix: Option<[i32; 9]>,
    audio: Option<AudioIn>,
    gate: AudioGate,
    frames: usize,
    out: VecDeque<Chunk>,
    done: bool,
    size: Option<(u32, u32)>,
}

impl VideoSource {
    fn open(path: &Path, cfg: &Config, caption: Option<&str>) -> anyhow::Result<VideoSource> {
        let ictx = format::input(&path)?;
        let vst = ictx.streams().best(media::Type::Video).context("no video stream")?;
        let v_idx = vst.index();
        let v_tb = vst.time_base();
        let st_matrix = stream_matrix(&vst);
        let vdec = codec::context::Context::from_parameters(vst.parameters())?.decoder().video()?;
        let audio = match ictx.streams().best(media::Type::Audio) {
            Some(ast) => {
                let idx = ast.index();
                match codec::context::Context::from_parameters(ast.parameters()).and_then(|c| c.decoder().audio()) {
                    Ok(dec) => Some(AudioIn { idx, dec, graph: None }),
                    Err(e) => {
                        log::warn!("{}: audio not decodable ({e}); using silence", path.display());
                        None
                    }
                }
            }
            None => None,
        };
        let o = st_matrix.map(|m| Orientation::from_matrix(&m)).unwrap_or_default();
        let size = (vdec.width() > 0).then(|| o.display_size(vdec.width(), vdec.height()));
        Ok(VideoSource {
            ictx,
            v_idx,
            v_tb,
            vdec,
            vgraph: None,
            chain_cfg: (cfg.clone(), caption.map(str::to_owned)),
            st_matrix,
            audio,
            gate: AudioGate::new(cfg.fps),
            frames: 0,
            out: VecDeque::new(),
            done: false,
            size,
        })
    }

    fn filter_video(&mut self, mut f: frame::Video) -> anyhow::Result<()> {
        if self.vgraph.is_none() {
            let o = frame_matrix(&f).or(self.st_matrix).map(|m| Orientation::from_matrix(&m)).unwrap_or_default();
            self.size = Some(o.display_size(f.width(), f.height()));
            let (cfg, cap) = &self.chain_cfg;
            let chain = fit_chain(cfg, o, true, cap.as_deref());
            self.vgraph = Some(video_graph(&f, self.v_tb, &chain)?);
        }
        let ts = f.timestamp().or(f.pts());
        f.set_pts(ts);
        self.vgraph.as_mut().unwrap().get("in").unwrap().source().add(&f)?;
        self.pull_video()
    }

    fn pull_video(&mut self) -> anyhow::Result<()> {
        let mut got = Vec::new();
        if let Some(g) = self.vgraph.as_mut() {
            drain_video_sink(g, |o| got.push(o))?;
        }
        for o in got {
            self.frames += 1;
            self.out.push_back(Chunk::Video(o));
            let done = self.audio.is_none();
            self.gate.release(self.frames, done, &mut self.out);
        }
        Ok(())
    }

    fn filter_audio(&mut self, f: Option<&frame::Audio>) -> anyhow::Result<()> {
        let Some(a) = self.audio.as_mut() else { return Ok(()) };
        if a.graph.is_none() {
            let Some(f) = f else { return Ok(()) };
            a.graph = Some(audio_graph(f)?);
        }
        let g = a.graph.as_mut().unwrap();
        match f {
            Some(f) => g.get("in").unwrap().source().add(f)?,
            None => g.get("in").unwrap().source().flush()?,
        }
        loop {
            let mut o = frame::Audio::empty();
            match g.get("out").unwrap().sink().frame(&mut o) {
                Ok(()) => {
                    let n = o.samples();
                    if n == CHUNK {
                        self.gate.pending.push_back(o);
                    } else if n > 0 {
                        // Short final frame: pad with zeros to a full chunk.
                        let mut p = silence(CHUNK);
                        for c in 0..2 {
                            p.plane_mut::<f32>(c)[..n].copy_from_slice(&o.plane::<f32>(c)[..n]);
                        }
                        self.gate.pending.push_back(p);
                    }
                }
                Err(ffmpeg::Error::Eof) => break,
                Err(e) if is_again(&e) => break,
                Err(e) => return Err(e.into()),
            }
        }
        Ok(())
    }

    fn receive_video(&mut self) -> anyhow::Result<()> {
        loop {
            let mut f = frame::Video::empty();
            match self.vdec.receive_frame(&mut f) {
                Ok(()) => self.filter_video(f)?,
                Err(ffmpeg::Error::Eof) => return Ok(()),
                Err(e) if is_again(&e) => return Ok(()),
                Err(e) => return Err(e).context("decoding video"),
            }
        }
    }

    fn receive_audio(&mut self) -> anyhow::Result<()> {
        loop {
            let Some(a) = self.audio.as_mut() else { return Ok(()) };
            let mut f = frame::Audio::empty();
            match a.dec.receive_frame(&mut f) {
                Ok(()) => self.filter_audio(Some(&f))?,
                Err(ffmpeg::Error::Eof) => return Ok(()),
                Err(e) if is_again(&e) => return Ok(()),
                Err(e) => return Err(e).context("decoding audio"),
            }
        }
    }

    /// Read and process one packet; at end of file flush everything.
    fn pump(&mut self) -> anyhow::Result<()> {
        let mut pkt = ffmpeg::Packet::empty();
        match pkt.read(&mut self.ictx) {
            Ok(()) => {
                let s = pkt.stream();
                if s == self.v_idx {
                    self.vdec.send_packet(&pkt).context("decoding video")?;
                    self.receive_video()?;
                } else if self.audio.as_ref().is_some_and(|a| a.idx == s) {
                    self.audio.as_mut().unwrap().dec.send_packet(&pkt).context("decoding audio")?;
                    self.receive_audio()?;
                    self.gate.release(self.frames, false, &mut self.out);
                }
                Ok(())
            }
            Err(ffmpeg::Error::Eof) => self.finish(),
            Err(e) => Err(e).context("reading packet"),
        }
    }

    fn finish(&mut self) -> anyhow::Result<()> {
        self.vdec.send_eof()?;
        self.receive_video()?;
        if let Some(g) = self.vgraph.as_mut() {
            g.get("in").unwrap().source().flush()?;
        }
        if let Some(a) = self.audio.as_mut() {
            a.dec.send_eof()?;
        }
        self.receive_audio()?;
        self.filter_audio(None)?;
        self.pull_video()?;
        if self.frames == 0 {
            bail!("video decoded to no frames");
        }
        // Audio up to the end of the last frame; extra decoded audio is dropped.
        self.gate.release(self.frames, true, &mut self.out);
        self.gate.pending.clear();
        self.done = true;
        Ok(())
    }
}

fn audio_graph(f: &frame::Audio) -> anyhow::Result<filter::Graph> {
    let mut buf = [0 as std::ffi::c_char; 128];
    // SAFETY: ch_layout of a decoded frame is valid; buf is large enough and
    // NUL-terminated by av_channel_layout_describe.
    let layout = unsafe {
        let r = ffmpeg::ffi::av_channel_layout_describe(&(*f.as_ptr()).ch_layout, buf.as_mut_ptr(), buf.len());
        if r < 0 { format!("{}c", f.channels()) } else { CStr::from_ptr(buf.as_ptr()).to_string_lossy().into_owned() }
    };
    let args = format!(
        "time_base=1/{}:sample_rate={}:sample_fmt={}:channel_layout={}",
        f.rate(),
        f.rate(),
        ffmpeg::ffi::AVSampleFormat::from(f.format()) as i32,
        layout
    );
    let mut g = filter::Graph::new();
    g.add(&filter::find("abuffer").context("abuffer filter")?, "in", &args)?;
    g.add(&filter::find("abuffersink").context("abuffersink filter")?, "out", "")?;
    g.output("in", 0)?
        .input("out", 0)?
        .parse("aresample=48000,aformat=sample_fmts=fltp:sample_rates=48000:channel_layouts=stereo")?;
    g.validate()?;
    g.get("out").unwrap().sink().set_frame_size(CHUNK as u32);
    Ok(g)
}

impl Source for VideoSource {
    fn next(&mut self) -> anyhow::Result<Option<Chunk>> {
        loop {
            if let Some(c) = self.out.pop_front() {
                return Ok(Some(c));
            }
            if self.done {
                return Ok(None);
            }
            self.pump()?;
        }
    }

    fn source_size(&self) -> Option<(u32, u32)> {
        self.size
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{EncoderChoice, SortMode};
    use crate::scanner::Kind;
    use ffmpeg::format;
    use std::path::{Path, PathBuf};
    use std::process::Command;
    use std::time::Duration;

    const W: u32 = 320;
    const H: u32 = 180;
    const FPS: u32 = 10;

    fn cfg(delay: u64) -> Config {
        Config {
            media: PathBuf::from("/media"),
            delay: Duration::from_secs(delay),
            shuffle: false,
            recursive: true,
            sort: SortMode::Name,
            encoder: EncoderChoice::Software,
            gpu: None,
            width: W,
            height: H,
            fps: FPS,
            caption: None,
            port: 8080,
        }
    }

    /// Run the FFmpeg CLI to write a fixture (tests only).
    fn ff(args: &[&str]) {
        let st = Command::new("/opt/ffmpeg/bin/ffmpeg")
            .args(["-y", "-hide_banner", "-v", "error"])
            .args(args)
            .status()
            .expect("running ffmpeg");
        assert!(st.success(), "ffmpeg {args:?} failed");
    }

    fn p(dir: &Path, name: &str) -> String {
        dir.join(name).to_string_lossy().into_owned()
    }

    fn item(path: &str, kind: Kind) -> Item {
        Item { path: PathBuf::from(path), kind }
    }

    struct Drained {
        video: Vec<ffmpeg::frame::Video>,
        audio_samples: usize,
    }

    /// Drain a source, checking the per-chunk invariants of the contract.
    fn drain(mut s: Box<dyn Source>) -> anyhow::Result<Drained> {
        let mut d = Drained { video: Vec::new(), audio_samples: 0 };
        while let Some(c) = s.next()? {
            match c {
                Chunk::Video(f) => {
                    assert_eq!((f.width(), f.height()), (W, H));
                    assert_eq!(f.format(), format::Pixel::YUV420P);
                    d.video.push(f);
                }
                Chunk::Audio(a) => {
                    assert_eq!(a.rate(), 48_000);
                    assert_eq!(a.channels(), 2);
                    assert_eq!(a.samples(), 1024);
                    assert_eq!(a.format(), format::Sample::F32(format::sample::Type::Planar));
                    d.audio_samples += a.samples();
                }
            }
            assert!(d.video.len() < 100_000, "runaway source");
        }
        Ok(d)
    }

    fn y_at(f: &ffmpeg::frame::Video, x: usize, y: usize) -> u8 {
        f.data(0)[y * f.stride(0) + x]
    }

    fn v_at(f: &ffmpeg::frame::Video, x: usize, y: usize) -> u8 {
        f.data(2)[(y / 2) * f.stride(2) + x / 2]
    }

    const ONE_FRAME: usize = 48_000 / FPS as usize;

    #[test]
    fn portrait_video_is_pillarboxed() {
        let dir = tempfile::tempdir().unwrap();
        let path = p(dir.path(), "portrait.mp4");
        ff(&["-f", "lavfi", "-i", "testsrc2=s=108x192:r=10:d=1", "-c:v", "mpeg4", "-q:v", "2", &path]);
        let d = drain(open(&item(&path, Kind::Video), &cfg(5), None).unwrap()).unwrap();
        assert!((9..=11).contains(&d.video.len()), "frames: {}", d.video.len());
        let f = &d.video[d.video.len() / 2];
        // Side bars black (limited-range Y=16), the picture itself is not.
        for x in [2usize, 60, 260, 317] {
            assert!(y_at(f, x, 90) <= 20, "bar at x={x}: {}", y_at(f, x, 90));
        }
        let centre: u32 = (60..120).map(|y| y_at(f, 160, y) as u32).sum();
        assert!(centre > 60 * 30, "centre looks black");
    }

    #[test]
    fn video_without_audio_gets_matching_silence() {
        let dir = tempfile::tempdir().unwrap();
        let path = p(dir.path(), "silent.mkv");
        ff(&["-f", "lavfi", "-i", "testsrc2=s=160x90:r=25:d=2", "-c:v", "mpeg4", &path]);
        let d = drain(open(&item(&path, Kind::Video), &cfg(5), None).unwrap()).unwrap();
        assert!((19..=21).contains(&d.video.len()), "frames: {}", d.video.len());
        let want = d.video.len() * ONE_FRAME;
        assert!(d.audio_samples.abs_diff(want) <= ONE_FRAME, "audio {} vs {want}", d.audio_samples);
    }

    #[test]
    fn video_with_audio_is_resampled_and_aligned() {
        let dir = tempfile::tempdir().unwrap();
        let path = p(dir.path(), "av.mkv");
        ff(&[
            "-f", "lavfi", "-i", "testsrc2=s=160x90:r=30:d=2", "-f", "lavfi", "-i",
            "sine=f=440:r=44100:d=2", "-ac", "1", "-c:v", "mpeg4", "-c:a", "pcm_s16le", &path,
        ]);
        let d = drain(open(&item(&path, Kind::Video), &cfg(5), None).unwrap()).unwrap();
        assert!((19..=21).contains(&d.video.len()), "frames: {}", d.video.len());
        let want = d.video.len() * ONE_FRAME;
        assert!(d.audio_samples.abs_diff(want) <= ONE_FRAME, "audio {} vs {want}", d.audio_samples);
    }

    /// Insert an EXIF APP1 segment carrying `orientation` right after SOI.
    fn add_exif_orientation(jpeg: &[u8], orientation: u16) -> Vec<u8> {
        let mut tiff = b"MM\x00\x2a\x00\x00\x00\x08".to_vec();
        tiff.extend_from_slice(&[0, 1, 0x01, 0x12, 0, 3, 0, 0, 0, 1]);
        tiff.extend_from_slice(&orientation.to_be_bytes());
        tiff.extend_from_slice(&[0, 0, 0, 0, 0, 0]);
        let mut payload = b"Exif\x00\x00".to_vec();
        payload.extend_from_slice(&tiff);
        let mut out = jpeg[..2].to_vec();
        out.extend_from_slice(&[0xFF, 0xE1]);
        out.extend_from_slice(&((payload.len() + 2) as u16).to_be_bytes());
        out.extend_from_slice(&payload);
        out.extend_from_slice(&jpeg[2..]);
        out
    }

    #[test]
    fn jpeg_exif_orientation_6_is_upright() {
        let dir = tempfile::tempdir().unwrap();
        let raw = p(dir.path(), "raw.jpg");
        // Stored 64x32: red top-left quarter, green elsewhere.
        ff(&[
            "-f", "lavfi", "-i", "color=green:s=64x32", "-vf",
            "drawbox=x=0:y=0:w=32:h=16:color=red:t=fill", "-frames:v", "1", "-update", "1", &raw,
        ]);
        let rotated = p(dir.path(), "rotated.jpg");
        std::fs::write(&rotated, add_exif_orientation(&std::fs::read(&raw).unwrap(), 6)).unwrap();
        let s = open(&item(&rotated, Kind::Picture), &cfg(1), None).unwrap();
        assert_eq!(s.source_size(), Some((32, 64)));
        let d = drain(s).unwrap();
        let f = &d.video[0];
        // Displayed 32x64 -> scaled 90x180 at x=115..205. Rotating 90 deg
        // clockwise moves the stored top-left (red) to the displayed top-right.
        assert!(v_at(f, 190, 40) > 180, "top-right not red: V={}", v_at(f, 190, 40));
        assert!(v_at(f, 130, 40) < 100, "top-left not green: V={}", v_at(f, 130, 40));
        assert!(v_at(f, 190, 140) < 100, "bottom-right not green: V={}", v_at(f, 190, 140));
    }

    #[test]
    fn picture_fills_delay_with_silence() {
        let dir = tempfile::tempdir().unwrap();
        let path = p(dir.path(), "still.png");
        ff(&["-f", "lavfi", "-i", "testsrc2=s=200x100", "-frames:v", "1", "-update", "1", &path]);
        let d = drain(open(&item(&path, Kind::Picture), &cfg(2), None).unwrap()).unwrap();
        assert_eq!(d.video.len(), 2 * FPS as usize);
        assert!(d.audio_samples.abs_diff(2 * 48_000) <= ONE_FRAME, "audio {}", d.audio_samples);
    }

    #[test]
    fn gif_animation_loops_to_fill_delay() {
        let dir = tempfile::tempdir().unwrap();
        let path = p(dir.path(), "anim.gif");
        ff(&["-f", "lavfi", "-i", "testsrc2=s=64x64:r=3", "-frames:v", "3", &path]);
        let d = drain(open(&item(&path, Kind::Picture), &cfg(2), None).unwrap()).unwrap();
        assert_eq!(d.video.len(), 2 * FPS as usize);
        // 3 fps animation at 10 fps output: frames 0 and 4 show different GIF frames.
        assert_ne!(d.video[0].data(0), d.video[4].data(0), "animation not playing");
    }

    #[test]
    fn truncated_video_is_an_error_not_a_panic() {
        let dir = tempfile::tempdir().unwrap();
        let path = p(dir.path(), "full.mp4");
        ff(&["-f", "lavfi", "-i", "testsrc2=s=160x90:r=10:d=2", "-c:v", "mpeg4", &path]);
        let bytes = std::fs::read(&path).unwrap();
        let cut = p(dir.path(), "cut.mp4");
        std::fs::write(&cut, &bytes[..bytes.len() * 2 / 5]).unwrap();
        let r = open(&item(&cut, Kind::Video), &cfg(5), None).and_then(drain);
        assert!(r.is_err(), "truncated mp4 accepted");
    }

    #[test]
    fn garbage_picture_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let path = p(dir.path(), "junk.jpg");
        std::fs::write(&path, b"\xFF\xD8\xFF\xE0 not really a jpeg at all").unwrap();
        let r = open(&item(&path, Kind::Picture), &cfg(1), None).and_then(drain);
        assert!(r.is_err(), "garbage jpeg accepted");
    }

    fn bottom_differs(a: &ffmpeg::frame::Video, b: &ffmpeg::frame::Video) -> (bool, bool) {
        let rows = |lo: usize, hi: usize| {
            (lo..hi).any(|y| (0..W as usize).any(|x| y_at(a, x, y) != y_at(b, x, y)))
        };
        let h = H as usize;
        (rows(h - h / 10, h), rows(0, h / 2))
    }

    #[test]
    fn caption_is_drawn_bottom_left() {
        let dir = tempfile::tempdir().unwrap();
        let path = p(dir.path(), "cap.png");
        ff(&["-f", "lavfi", "-i", "color=gray:s=320x180", "-frames:v", "1", "-update", "1", &path]);
        let it = item(&path, Kind::Picture);
        let plain = drain(open(&it, &cfg(1), None).unwrap()).unwrap();
        let nasty = "Hi: it's 100% %{pts} \\ [x],y;z 'q'".to_string();
        let cap = drain(open(&it, &cfg(1), Some(nasty)).unwrap()).unwrap();
        let (bottom, top) = bottom_differs(&plain.video[0], &cap.video[0]);
        assert!(bottom, "caption not visible in bottom 10%");
        assert!(!top, "caption leaked into the top half");
    }

    #[test]
    fn placeholder_shows_text_for_secs() {
        let d = drain(placeholder(&cfg(10), "No media found", 2)).unwrap();
        assert_eq!(d.video.len(), 2 * FPS as usize);
        assert!(d.audio_samples.abs_diff(2 * 48_000) <= ONE_FRAME);
        let f = &d.video[0];
        let lit = (0..H as usize).flat_map(|y| (0..W as usize).map(move |x| (x, y)))
            .filter(|&(x, y)| y_at(f, x, y) > 100)
            .count();
        assert!(lit > 50, "no text drawn");
    }
}
