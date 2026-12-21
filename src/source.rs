//! Per-item sources: decode a picture or video with FFmpeg and yield
//! fixed-size yuv420p frames at the output rate plus 48 kHz stereo audio
//! (planar f32, 1024-sample chunks). Timestamps on the produced frames are
//! meaningless; the sink owns them.

use std::collections::VecDeque;
use std::ffi::CStr;
use std::path::Path;

use anyhow::{Context as _, bail};
use ffmpeg::{ChannelLayout, Rational, codec, filter, format, frame, media};
use ffmpeg_next as ffmpeg;
use ffmpeg_next::Rescale;

use crate::config::Config;
use crate::scanner::{Item, Kind};

pub const FONT: &str = "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf";
const RATE: usize = 48_000;
const CHUNK: usize = 1024;
/// Upper bound on the output-size frames kept for an animated picture.
const MAX_PICTURE_BYTES: usize = 256 << 20;
/// Largest picture decoded, in pixels: 100 MP covers 48 MP phone photos and
/// big panoramas; larger files are skipped instead of exhausting memory.
const MAX_PICTURE_PIXELS: i64 = 100_000_000;
/// Most tiles accepted in one HEIF grid (phones use under 100).
const MAX_GRID_TILES: usize = 1024;

pub enum Chunk {
    Video(frame::Video),
    Audio(frame::Audio),
}

pub trait Source {
    fn next(&mut self) -> anyhow::Result<Option<Chunk>>;
    #[allow(dead_code)] // read by tests; captions take the size from the item
    fn source_size(&self) -> Option<(u32, u32)>;
}

/// Open `item` for playing. `caption` is called once, after probing, with
/// the displayed source size (if known); the text it returns is drawn
/// bottom-left. Pass `&|_| None` for no caption.
pub fn open(
    item: &Item,
    cfg: &Config,
    caption: &dyn Fn(Option<(u32, u32)>) -> Option<String>,
) -> anyhow::Result<Box<dyn Source>> {
    ffmpeg::init()?;
    let res: anyhow::Result<Box<dyn Source>> = match item.kind {
        Kind::Picture => PictureSource::open(&item.path, cfg, caption, MAX_PICTURE_BYTES)
            .map(|s| Box::new(s) as _),
        Kind::Video => VideoSource::open(&item.path, cfg, caption).map(|s| Box::new(s) as _),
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
    let mut a = frame::Audio::new(
        format::Sample::F32(format::sample::Type::Planar),
        n,
        ChannelLayout::STEREO,
    );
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
        AudioGate {
            fps: fps as usize,
            pending: VecDeque::new(),
            emitted: 0,
        }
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
            (
                if m[3] > 0 {
                    "transpose=cclock_flip"
                } else {
                    "transpose=clock"
                },
                true,
            )
        } else if (theta - 180.0).abs() < 1.0 {
            match (m[0] < 0, m[4] < 0) {
                (true, true) => ("hflip,vflip", false),
                (true, false) => ("hflip", false),
                (false, true) => ("vflip", false),
                (false, false) => ("", false),
            }
        } else if (theta - 270.0).abs() < 1.0 {
            (
                if m[3] < 0 {
                    "transpose=clock_flip"
                } else {
                    "transpose=cclock"
                },
                true,
            )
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
    f.side_data(frame::side_data::Type::DisplayMatrix)
        .and_then(|sd| matrix_from_bytes(sd.data()))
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
        if sd.is_null() || (*sd).data.is_null() {
            return None;
        }
        matrix_from_bytes(std::slice::from_raw_parts((*sd).data, (*sd).size))
    }
}

/// The EXIF orientation tag of a picture file, for formats FFmpeg does not
/// report rotation for: JPEG, TIFF/DNG, PNG (eXIf) and WebP (EXIF chunk).
/// Reads only the first 256 KB unless the format keeps metadata after the
/// pixels (PNG, WebP), and never more than 64 MB.
fn file_orientation(path: &Path) -> Option<u16> {
    use std::io::Read;
    const HEAD: u64 = 256 * 1024;
    const MAX: u64 = 64 * 1024 * 1024;
    let mut file = std::fs::File::open(path).ok()?;
    let mut data = Vec::new();
    (&mut file).take(HEAD).read_to_end(&mut data).ok()?;
    if let Some(o) = exif_orientation(&data) {
        return Some(o);
    }
    let tail_metadata = data.starts_with(b"\x89PNG") || (data.get(8..12) == Some(b"WEBP"));
    if tail_metadata && data.len() as u64 == HEAD {
        file.take(MAX - HEAD).read_to_end(&mut data).ok()?;
        return exif_orientation(&data);
    }
    None
}

/// Orientation from a whole or partial picture file's bytes.
fn exif_orientation(data: &[u8]) -> Option<u16> {
    // EXIF payloads in PNG/WebP sometimes keep the JPEG "Exif\0\0" prefix.
    let tiff = |b: &[u8]| tiff_orientation(b.strip_prefix(b"Exif\0\0").unwrap_or(b));
    match data.get(..4)? {
        [0xFF, 0xD8, ..] => jpeg_exif_orientation(data),
        b"II*\0" | b"MM\0*" => tiff_orientation(data),
        [0x89, b'P', b'N', b'G'] => {
            // Chunks: length (BE u32), type, data, CRC.
            let mut i = 8;
            while i + 8 <= data.len() {
                let len = u32::from_be_bytes(data[i..i + 4].try_into().ok()?) as usize;
                let kind = &data[i + 4..i + 8];
                let body = data.get(i + 8..(i + 8).checked_add(len)?)?;
                if kind == b"eXIf" {
                    return tiff(body);
                }
                if kind == b"IEND" {
                    return None;
                }
                i += 12 + len;
            }
            None
        }
        b"RIFF" if data.get(8..12) == Some(b"WEBP") => {
            // Chunks: FourCC, length (LE u32), data padded to even length.
            let mut i = 12;
            while i + 8 <= data.len() {
                let len = u32::from_le_bytes(data[i + 4..i + 8].try_into().ok()?) as usize;
                let body = data.get(i + 8..(i + 8).checked_add(len)?)?;
                if &data[i..i + 4] == b"EXIF" {
                    return tiff(body);
                }
                i += 8 + len + (len & 1);
            }
            None
        }
        _ => None,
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
        Some(if be {
            u16::from_be_bytes(b)
        } else {
            u16::from_le_bytes(b)
        })
    };
    let u32_at = |o: usize| -> Option<u32> {
        let b = [*t.get(o)?, *t.get(o + 1)?, *t.get(o + 2)?, *t.get(o + 3)?];
        Some(if be {
            u32::from_be_bytes(b)
        } else {
            u32::from_le_bytes(b)
        })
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
    let sar = if sar.numerator() <= 0 || sar.denominator() <= 0 {
        Rational::new(1, 1)
    } else {
        sar
    };
    let tb = if tb.numerator() <= 0 || tb.denominator() <= 0 {
        Rational::new(1, 25)
    } else {
        tb
    };
    let args = format!(
        "video_size={}x{}:pix_fmt={}:time_base={}/{}:pixel_aspect={}/{}:colorspace={}:range={}:chroma_location={}",
        f.width(),
        f.height(),
        ffmpeg::ffi::AVPixelFormat::from(f.format()) as i32,
        tb.numerator(),
        tb.denominator(),
        sar.numerator(),
        sar.denominator(),
        // SAFETY: plain field reads of a valid frame.
        unsafe { (*f.as_ptr()).colorspace as i32 },
        unsafe { (*f.as_ptr()).color_range as i32 },
        // FFmpeg 8+ compares this too and warns when a frame differs.
        unsafe { (*f.as_ptr()).chroma_location as i32 }
    );
    g.add(
        &filter::find("buffer").context("buffer filter")?,
        "in",
        &args,
    )?;
    g.add(
        &filter::find("buffersink").context("buffersink filter")?,
        "out",
        "",
    )?;
    g.output("in", 0)?
        .input("out", 0)?
        .parse(chain)
        .with_context(|| format!("filter graph {chain}"))?;
    g.validate()?;
    Ok(g)
}

/// The fit-to-output chain: orientation, scale keeping aspect, black pad,
/// optional fps, yuv420p, optional caption.
fn fit_chain(cfg: &Config, o: Orientation, fps: Option<f64>, caption: Option<&str>) -> String {
    let (w, h) = (cfg.width, cfg.height);
    let mut parts: Vec<String> = Vec::new();
    // Make pixels square first: DVD/DV/HDV video stores 16:9 pictures in
    // narrower frames (e.g. 720x576 at SAR 64/45), and the fit below works
    // on stored pixels, so without this they come out squeezed.
    parts.push("scale=trunc(iw*sar/2)*2:ih,setsar=1".into());
    if !o.filters.is_empty() {
        parts.push(o.filters.to_string());
    }
    parts.push(format!(
        "scale={w}:{h}:force_original_aspect_ratio=decrease:force_divisible_by=2"
    ));
    parts.push("format=yuv420p".into());
    parts.push(format!("pad={w}:{h}:(ow-iw)/2:(oh-ih)/2:black"));
    parts.push("setsar=1".into());
    if let Some(start) = fps {
        parts.push(format!("fps={}:start_time={start}", cfg.fps));
    }
    if let Some(t) = caption.filter(|t| !t.is_empty()) {
        parts.push(drawtext_caption(cfg, t));
    }
    parts.join(",")
}

fn drain_video_sink(
    g: &mut filter::Graph,
    mut each: impl FnMut(frame::Video),
) -> anyhow::Result<bool> {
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
    let mut g = video_graph(
        &f,
        Rational::new(1, cfg.fps as i32),
        &drawtext_centred(cfg, text),
    )?;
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
    fn new(
        frames: Vec<(frame::Video, f64)>,
        total: usize,
        fps: u32,
        size: Option<(u32, u32)>,
    ) -> Self {
        let mut starts = Vec::with_capacity(frames.len());
        let mut t = 0.0;
        for (_, d) in &frames {
            starts.push(t);
            t += d;
        }
        FramesSource {
            frames,
            starts,
            cycle: t,
            total,
            shown: 0,
            fps,
            gate: AudioGate::new(fps),
            out: VecDeque::new(),
            size,
        }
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

/// Fits decoded picture frames to the output one at a time, so only
/// output-size frames are kept.
struct Fitter {
    tb: Rational,
    chain: String,
    graph: Option<(filter::Graph, (u32, u32, format::Pixel))>,
    n: i64,
}

impl Fitter {
    fn fit(&mut self, mut f: frame::Video) -> anyhow::Result<Option<frame::Video>> {
        let shape = (f.width(), f.height(), f.format());
        // Frames of an animation may differ in size or format: rebuild then.
        if self.graph.as_ref().is_none_or(|(_, s)| *s != shape) {
            self.graph = Some((video_graph(&f, self.tb, &self.chain)?, shape));
        }
        let g = &mut self.graph.as_mut().unwrap().0;
        f.set_pts(Some(self.n));
        self.n += 1;
        g.get("in").unwrap().source().add(&f)?;
        let mut got = None;
        drain_video_sink(g, |o| got = Some(o))?;
        Ok(got)
    }
}

impl PictureSource {
    /// One already-decoded picture (an assembled HEIF grid), fitted and held
    /// for the delay.
    fn single(
        full: frame::Video,
        matrix: Option<[i32; 9]>,
        cfg: &Config,
        caption: &dyn Fn(Option<(u32, u32)>) -> Option<String>,
    ) -> anyhow::Result<FramesSource> {
        let orient = matrix
            .map(|m| Orientation::from_matrix(&m))
            .unwrap_or_default();
        let size = Some(orient.display_size(full.width(), full.height()));
        let text = caption(size);
        let mut fitter = Fitter {
            tb: Rational::new(1, 25),
            chain: fit_chain(cfg, orient, None, text.as_deref()),
            graph: None,
            n: 0,
        };
        let mut frames = Vec::new();
        if let Some(o) = fitter.fit(full)? {
            frames.push((o, 0.0));
        }
        if let Some((mut g, _)) = fitter.graph.take() {
            g.get("in").unwrap().source().flush()?;
            drain_video_sink(&mut g, |o| frames.push((o, 0.0)))?;
        }
        frames.truncate(1);
        if frames.is_empty() {
            bail!("picture decoded to no frames");
        }
        let total = (cfg.delay.as_secs_f64() * cfg.fps as f64).round() as usize;
        Ok(FramesSource::new(frames, total.max(1), cfg.fps, size))
    }

    /// Decode, fit and keep frames until their durations cover the delay or
    /// they would exceed `max_bytes`; what was kept is looped.
    fn open(
        path: &Path,
        cfg: &Config,
        caption: &dyn Fn(Option<(u32, u32)>) -> Option<String>,
        max_bytes: usize,
    ) -> anyhow::Result<FramesSource> {
        let mut ictx = format::input(&path)?;
        if let Some((full, matrix)) = tile_grid_picture(&mut ictx)? {
            return Self::single(full, matrix, cfg, caption);
        }
        let st = ictx
            .streams()
            .best(media::Type::Video)
            .context("no picture stream")?;
        let idx = st.index();
        let tb = st.time_base();
        let st_matrix = stream_matrix(&st);
        let mut ctx = codec::context::Context::from_parameters(st.parameters())?;
        // Refuse pictures too big to decode safely (a 20000x20000 PNG needs
        // over 1.5 GB): first from the header, and FFmpeg checks again
        // before allocating in case the header had no size.
        // SAFETY: plain field reads/writes on a context not yet opened.
        let (w, h) = unsafe { ((*ctx.as_ptr()).width as i64, (*ctx.as_ptr()).height as i64) };
        if w * h > MAX_PICTURE_PIXELS {
            bail!("picture of {w}x{h} is too large (limit {MAX_PICTURE_PIXELS} pixels)");
        }
        unsafe { (*ctx.as_mut_ptr()).max_pixels = MAX_PICTURE_PIXELS };
        let mut dec = ctx.decoder().video()?;
        let secs = |ts: i64| ts as f64 * tb.numerator() as f64 / tb.denominator().max(1) as f64;
        let delay = cfg.delay.as_secs_f64();
        let frame_bytes = (cfg.width as usize * cfg.height as usize * 3)
            .div_ceil(2)
            .max(1);
        let max_frames = (max_bytes / frame_bytes).max(1);

        let mut fitter: Option<Fitter> = None;
        let mut size = None;
        // The decoded frame waiting for its duration (known from the next pts).
        let mut pending: Option<frame::Video> = None;
        let mut frames: Vec<(frame::Video, f64)> = Vec::new();
        let mut covered = 0.0;
        let mut full = false;

        let accept = |f: frame::Video,
                      next_pts: Option<i64>,
                      fitter: &mut Option<Fitter>,
                      size: &mut Option<(u32, u32)>,
                      frames: &mut Vec<(frame::Video, f64)>,
                      covered: &mut f64|
         -> anyhow::Result<()> {
            if fitter.is_none() {
                let orient = match frame_matrix(&f).or(st_matrix) {
                    Some(m) => Orientation::from_matrix(&m),
                    None => file_orientation(path)
                        .map(Orientation::from_exif)
                        .unwrap_or_default(),
                };
                *size = Some(orient.display_size(f.width(), f.height()));
                let text = caption(*size);
                let chain = fit_chain(cfg, orient, None, text.as_deref());
                *fitter = Some(Fitter {
                    tb,
                    chain,
                    graph: None,
                    n: 0,
                });
            }
            let pts = f.timestamp().or(f.pts());
            let d = match (pts, next_pts) {
                (Some(a), Some(b)) if b > a => secs(b - a),
                _ => {
                    // SAFETY: reading a plain field of a valid frame.
                    let own = unsafe { (*f.as_ptr()).duration };
                    if own > 0 { secs(own) } else { 0.0 }
                }
            };
            if let Some(o) = fitter.as_mut().unwrap().fit(f)? {
                *covered += d;
                frames.push((o, d));
            }
            Ok(())
        };

        let handle = |f: frame::Video,
                      pending: &mut Option<frame::Video>,
                      fitter: &mut Option<Fitter>,
                      size: &mut Option<(u32, u32)>,
                      frames: &mut Vec<(frame::Video, f64)>,
                      covered: &mut f64|
         -> anyhow::Result<bool> {
            if let Some(prev) = pending.take() {
                let next = f.timestamp().or(f.pts());
                accept(prev, next, fitter, size, frames, covered)?;
            }
            *pending = Some(f);
            Ok(frames.len() >= max_frames || (!frames.is_empty() && *covered >= delay))
        };

        'read: for (s, pkt) in ictx.packets() {
            if s.index() != idx {
                continue;
            }
            dec.send_packet(&pkt).context("decoding picture")?;
            loop {
                let mut f = frame::Video::empty();
                match dec.receive_frame(&mut f) {
                    Ok(()) => {
                        if handle(
                            f,
                            &mut pending,
                            &mut fitter,
                            &mut size,
                            &mut frames,
                            &mut covered,
                        )? {
                            full = true;
                            break 'read;
                        }
                    }
                    Err(e) if is_again(&e) || matches!(e, ffmpeg::Error::Eof) => break,
                    Err(e) => return Err(e).context("decoding picture"),
                }
            }
        }
        if !full {
            dec.send_eof()?;
            loop {
                let mut f = frame::Video::empty();
                match dec.receive_frame(&mut f) {
                    Ok(()) => {
                        if handle(
                            f,
                            &mut pending,
                            &mut fitter,
                            &mut size,
                            &mut frames,
                            &mut covered,
                        )? {
                            full = true;
                            break;
                        }
                    }
                    Err(e) if is_again(&e) || matches!(e, ffmpeg::Error::Eof) => break,
                    Err(e) => return Err(e).context("decoding picture"),
                }
            }
        }
        if !full && let Some(last) = pending.take() {
            accept(
                last,
                None,
                &mut fitter,
                &mut size,
                &mut frames,
                &mut covered,
            )?;
        }
        if frames.is_empty() {
            // A filter may hold the frame until EOF.
            if let Some(Fitter {
                graph: Some((mut g, _)),
                ..
            }) = fitter
            {
                g.get("in").unwrap().source().flush()?;
                drain_video_sink(&mut g, |o| frames.push((o, 0.0)))?;
            }
        }
        if frames.is_empty() {
            bail!("picture decoded to no frames");
        }
        if frames.len() > 1 {
            let known: Vec<f64> = frames.iter().map(|f| f.1).filter(|d| *d > 0.0).collect();
            let mean = if known.is_empty() {
                0.1
            } else {
                known.iter().sum::<f64>() / known.len() as f64
            };
            for f in frames.iter_mut().filter(|f| f.1 <= 0.0) {
                f.1 = mean;
            }
        }
        let total = (delay * cfg.fps as f64).round() as usize;
        Ok(FramesSource::new(frames, total.max(1), cfg.fps, size))
    }
}

// ---------------------------------------------------------------- HEIF grids

/// HEIF/HEIC photos (every iPhone photo) store the picture as a grid of
/// separately coded tiles, which FFmpeg exposes as a tile-grid stream
/// group. Decode every tile and assemble the cropped picture as yuv420p,
/// with the first tile's display matrix (rotation) if it has one. `None`
/// when the file has no tile grid.
/// Limits of a HEIF tile grid, checked before any tile is decoded: at most
/// MAX_GRID_TILES tiles, and all tiles together no more pixels than one
/// picture may have. Sizes are the tiles' header sizes.
fn check_grid_tiles(count: usize, sizes: &[(i64, i64)]) -> anyhow::Result<()> {
    if count > MAX_GRID_TILES {
        bail!("HEIF grid of {count} tiles is too many (limit {MAX_GRID_TILES})");
    }
    let total = sizes.iter().fold(0i64, |t, &(w, h)| {
        t.saturating_add(w.max(0).saturating_mul(h.max(0)))
    });
    if total > MAX_PICTURE_PIXELS {
        bail!("HEIF tiles total {total} pixels (limit {MAX_PICTURE_PIXELS})");
    }
    Ok(())
}

fn tile_grid_picture(
    ictx: &mut format::context::Input,
) -> anyhow::Result<Option<(frame::Video, Option<[i32; 9]>)>> {
    use ffmpeg::ffi;
    struct Grid {
        tiles: Vec<(usize, i32, i32)>, // stream index, x, y on the canvas
        crop: (i32, i32, i32, i32),    // x, y, width, height
    }
    // SAFETY: the format context and its stream groups are valid while
    // `ictx` lives; counts bound every array read.
    let grid = unsafe {
        let fc = ictx.as_ptr();
        let mut found = None;
        for g in 0..(*fc).nb_stream_groups as usize {
            let sg = *(*fc).stream_groups.add(g);
            if (*sg).type_ != ffi::AVStreamGroupParamsType::AV_STREAM_GROUP_PARAMS_TILE_GRID {
                continue;
            }
            let tg = (*sg).params.tile_grid;
            let mut tiles = Vec::new();
            for t in 0..(*tg).nb_tiles as usize {
                let off = *(*tg).offsets.add(t);
                if off.idx >= (*sg).nb_streams {
                    continue;
                }
                let st = *(*sg).streams.add(off.idx as usize);
                tiles.push(((*st).index as usize, off.horizontal, off.vertical));
            }
            found = Some(Grid {
                tiles,
                crop: (
                    (*tg).horizontal_offset,
                    (*tg).vertical_offset,
                    (*tg).width,
                    (*tg).height,
                ),
            });
            break;
        }
        found
    };
    let Some(grid) = grid else { return Ok(None) };
    let (cx, cy, cw, ch) = grid.crop;
    if cw <= 0 || ch <= 0 || grid.tiles.is_empty() {
        bail!("empty HEIF tile grid");
    }
    if cw as i64 * ch as i64 > MAX_PICTURE_PIXELS {
        bail!("HEIF grid of {cw}x{ch} is too large");
    }
    let matrix = ictx
        .stream(grid.tiles[0].0)
        .and_then(|st| stream_matrix(&st));
    let mut decoders = std::collections::HashMap::new();
    let mut ctxs = Vec::with_capacity(grid.tiles.len().min(MAX_GRID_TILES + 1));
    let mut sizes = Vec::with_capacity(ctxs.capacity());
    for &(i, x, y) in grid.tiles.iter().take(MAX_GRID_TILES + 1) {
        let st = ictx.stream(i).context("missing tile stream")?;
        let ctx = codec::context::Context::from_parameters(st.parameters())?;
        // SAFETY: plain field reads on a context not yet opened.
        sizes.push(unsafe { ((*ctx.as_ptr()).width as i64, (*ctx.as_ptr()).height as i64) });
        ctxs.push((i, x, y, st.time_base(), ctx));
    }
    check_grid_tiles(grid.tiles.len(), &sizes)?;
    for (i, x, y, tb, mut ctx) in ctxs {
        // Same per-picture limit for each tile, enforced again by FFmpeg
        // before it allocates, in case the stream header had no size.
        // SAFETY: plain field write on a context not yet opened.
        unsafe { (*ctx.as_mut_ptr()).max_pixels = MAX_PICTURE_PIXELS };
        let dec = ctx.decoder().video()?;
        decoders.insert(i, (dec, x, y, tb));
    }
    let mut canvas = black_frame(cw as u32, ch as u32);
    let mut placed = std::collections::HashSet::new();
    for (s, pkt) in ictx.packets() {
        let i = s.index();
        let Some((dec, x, y, tb)) = decoders.get_mut(&i) else {
            continue;
        };
        dec.send_packet(&pkt).context("decoding picture tile")?;
        let mut f = frame::Video::empty();
        if dec.receive_frame(&mut f).is_ok() && placed.insert(i) {
            // Place each tile as it decodes, so only one is held at a time.
            blit(&mut canvas, &to_yuv420p(f, *tb)?, *x - cx, *y - cy);
        }
    }
    for (i, (dec, x, y, tb)) in decoders.iter_mut() {
        if placed.contains(i) {
            continue;
        }
        dec.send_eof()?;
        let mut f = frame::Video::empty();
        if dec.receive_frame(&mut f).is_ok() && placed.insert(*i) {
            blit(&mut canvas, &to_yuv420p(f, *tb)?, *x - cx, *y - cy);
        }
    }
    if placed.is_empty() {
        bail!("no HEIF tile decoded");
    }
    if placed.len() < grid.tiles.len() {
        log::debug!(
            "{} of {} HEIF tiles decoded",
            placed.len(),
            grid.tiles.len()
        );
    }
    canvas.set_pts(Some(0));
    Ok(Some((canvas, matrix)))
}

/// `f` as 8-bit yuv420p (tiles may be 10-bit or full-range).
fn to_yuv420p(f: frame::Video, tb: Rational) -> anyhow::Result<frame::Video> {
    if f.format() == format::Pixel::YUV420P {
        return Ok(f);
    }
    let mut f = f;
    f.set_pts(Some(0));
    let mut g = video_graph(&f, tb, "scale=out_range=tv,format=yuv420p")?;
    g.get("in").unwrap().source().add(&f)?;
    g.get("in").unwrap().source().flush()?;
    let mut out = None;
    drain_video_sink(&mut g, |o| out = Some(o))?;
    out.context("converting a picture tile")
}

/// Copy yuv420p `src` into yuv420p `dst` with its top-left at (x, y),
/// clipped to `dst`.
fn blit(dst: &mut frame::Video, src: &frame::Video, x: i32, y: i32) {
    for p in 0..3 {
        let sh = if p == 0 { 0 } else { 1 };
        let (dx, dy) = (x >> sh, y >> sh);
        let (sw, shh) = (
            (src.width() as i32 + sh) >> sh,
            (src.height() as i32 + sh) >> sh,
        );
        let (dw, dh) = (
            (dst.width() as i32 + sh) >> sh,
            (dst.height() as i32 + sh) >> sh,
        );
        let x0 = dx.max(0);
        let x1 = (dx + sw).min(dw);
        if x1 <= x0 {
            continue;
        }
        let (ss, ds) = (src.stride(p), dst.stride(p));
        for row in dy.max(0)..(dy + shh).min(dh) {
            let sr = (row - dy) as usize * ss + (x0 - dx) as usize;
            let dr = row as usize * ds + x0 as usize;
            let n = (x1 - x0) as usize;
            let line = src.data(p)[sr..sr + n].to_vec();
            dst.data_mut(p)[dr..dr + n].copy_from_slice(&line);
        }
    }
}

// ---------------------------------------------------------------- videos

struct AudioIn {
    idx: usize,
    tb: Rational,
    dec: ffmpeg::decoder::Audio,
    graph: Option<filter::Graph>,
    /// Rate, sample format and layout the graph was built for.
    shape: Option<AudioShape>,
    /// Whether the backlog cap already dropped audio in this item.
    dropped: bool,
}

type AudioShape = (u32, i32, String);

fn audio_shape(f: &frame::Audio) -> AudioShape {
    (
        f.rate(),
        ffmpeg::ffi::AVSampleFormat::from(f.format()) as i32,
        layout_name(f),
    )
}

/// Decoded audio held while waiting for video: about 10 s. More than that
/// means the file's audio runs far ahead of (or past) its video; the oldest
/// is dropped so memory stays bounded.
const MAX_PENDING_CHUNKS: usize = 10 * RATE / CHUNK;

struct VideoSource {
    ictx: format::context::Input,
    v_idx: usize,
    v_tb: Rational,
    vdec: ffmpeg::decoder::Video,
    vgraph: Option<filter::Graph>,
    chain_cfg: (Config, Option<String>),
    start: f64,
    st_matrix: Option<[i32; 9]>,
    audio: Option<AudioIn>,
    gate: AudioGate,
    frames: usize,
    out: VecDeque<Chunk>,
    done: bool,
    size: Option<(u32, u32)>,
}

impl VideoSource {
    fn open(
        path: &Path,
        cfg: &Config,
        caption: &dyn Fn(Option<(u32, u32)>) -> Option<String>,
    ) -> anyhow::Result<VideoSource> {
        let ictx = format::input(&path)?;
        let vst = ictx
            .streams()
            .best(media::Type::Video)
            .context("no video stream")?;
        let v_idx = vst.index();
        let v_tb = vst.time_base();
        let st_matrix = stream_matrix(&vst);
        let mut vctx = codec::context::Context::from_parameters(vst.parameters())?;
        // The same frame size limit as pictures (8K video is 33 MP): refuse
        // from the header, and FFmpeg checks again before allocating.
        // SAFETY: plain field reads/writes on a context not yet opened.
        let (w, h) = unsafe {
            (
                (*vctx.as_ptr()).width as i64,
                (*vctx.as_ptr()).height as i64,
            )
        };
        if w * h > MAX_PICTURE_PIXELS {
            bail!("video of {w}x{h} is too large (limit {MAX_PICTURE_PIXELS} pixels)");
        }
        unsafe { (*vctx.as_mut_ptr()).max_pixels = MAX_PICTURE_PIXELS };
        let vdec = vctx.decoder().video()?;
        let audio = match ictx.streams().best(media::Type::Audio) {
            Some(ast) => {
                let idx = ast.index();
                match codec::context::Context::from_parameters(ast.parameters())
                    .and_then(|c| c.decoder().audio())
                {
                    Ok(dec) => Some(AudioIn {
                        idx,
                        tb: ast.time_base(),
                        dec,
                        graph: None,
                        shape: None,
                        dropped: false,
                    }),
                    Err(e) => {
                        log::warn!(
                            "{}: audio not decodable ({e}); using silence",
                            path.display()
                        );
                        None
                    }
                }
            }
            None => None,
        };
        let o = st_matrix
            .map(|m| Orientation::from_matrix(&m))
            .unwrap_or_default();
        let size = (vdec.width() > 0).then(|| o.display_size(vdec.width(), vdec.height()));
        let text = caption(size);
        // Both fps and aresample align to the file start, keeping late or
        // early-starting streams in sync within the item.
        // SAFETY: plain field read of an open input context.
        let start = match unsafe { (*ictx.as_ptr()).start_time } {
            t if t == ffmpeg::ffi::AV_NOPTS_VALUE || t < 0 => 0.0,
            t => t as f64 / ffmpeg::ffi::AV_TIME_BASE as f64,
        };
        Ok(VideoSource {
            start,
            ictx,
            v_idx,
            v_tb,
            vdec,
            vgraph: None,
            chain_cfg: (cfg.clone(), text),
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
            let o = frame_matrix(&f)
                .or(self.st_matrix)
                .map(|m| Orientation::from_matrix(&m))
                .unwrap_or_default();
            self.size = Some(o.display_size(f.width(), f.height()));
            let (cfg, cap) = &self.chain_cfg;
            let chain = fit_chain(cfg, o, Some(self.start), cap.as_deref());
            self.vgraph = Some(video_graph(&f, self.v_tb, &chain)?);
        }
        let ts = f.timestamp().or(f.pts());
        f.set_pts(ts);
        self.vgraph
            .as_mut()
            .unwrap()
            .get("in")
            .unwrap()
            .source()
            .add(&f)?;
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
        let Some(a) = self.audio.as_mut() else {
            return Ok(());
        };
        if let (Some(f), Some(shape)) = (f, a.shape.as_ref())
            && *shape != audio_shape(f)
        {
            // The sound format changed mid-file (5.1 to stereo at an ad
            // break, joined clips): finish the old graph, then build a new
            // one starting at this frame's time.
            log::debug!("audio format changed; rebuilding the audio filter");
            self.filter_audio(None)?;
            let a = self.audio.as_mut().unwrap();
            a.graph = None;
            a.shape = None;
            let ts = f.timestamp().or(f.pts()).unwrap_or(0);
            let first = Rational::new(1, RATE as i32);
            let first_pts = ts.rescale(a.tb, first);
            a.graph = Some(audio_graph(f, a.tb, first_pts)?);
            a.shape = Some(audio_shape(f));
        }
        let a = self.audio.as_mut().unwrap();
        if a.graph.is_none() {
            let Some(f) = f else { return Ok(()) };
            a.graph = Some(audio_graph(
                f,
                a.tb,
                (self.start * RATE as f64).round() as i64,
            )?);
            a.shape = Some(audio_shape(f));
        }
        let g = a.graph.as_mut().unwrap();
        match f {
            Some(f) => {
                let mut f = f.clone();
                let ts = f.timestamp().or(f.pts());
                f.set_pts(ts);
                g.get("in").unwrap().source().add(&f)?
            }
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
        let over = self.gate.pending.len().saturating_sub(MAX_PENDING_CHUNKS);
        if over > 0 {
            let a = self.audio.as_mut().unwrap();
            if !a.dropped {
                log::warn!("audio runs more than 10 s ahead of video; dropping the excess");
                a.dropped = true;
            }
            self.gate.pending.drain(..over);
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
            let Some(a) = self.audio.as_mut() else {
                return Ok(());
            };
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
                    self.audio
                        .as_mut()
                        .unwrap()
                        .dec
                        .send_packet(&pkt)
                        .context("decoding audio")?;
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

/// A channel layout as FFmpeg names it ("stereo", "5.1(side)", "3c").
fn layout_name(f: &frame::Audio) -> String {
    let mut buf = [0 as std::ffi::c_char; 128];
    // SAFETY: ch_layout of a decoded frame is valid; buf is large enough and
    // NUL-terminated by av_channel_layout_describe.
    unsafe {
        let r = ffmpeg::ffi::av_channel_layout_describe(
            &(*f.as_ptr()).ch_layout,
            buf.as_mut_ptr(),
            buf.len(),
        );
        if r < 0 {
            format!("{}c", f.channels())
        } else {
            CStr::from_ptr(buf.as_ptr()).to_string_lossy().into_owned()
        }
    }
}

/// `first_pts` is where the item's audio should start, in 1/48000 s.
fn audio_graph(f: &frame::Audio, tb: Rational, first_pts: i64) -> anyhow::Result<filter::Graph> {
    let tb = if tb.numerator() <= 0 || tb.denominator() <= 0 {
        Rational::new(1, f.rate() as i32)
    } else {
        tb
    };
    let layout = layout_name(f);
    let args = format!(
        "time_base={}/{}:sample_rate={}:sample_fmt={}:channel_layout={}",
        tb.numerator(),
        tb.denominator(),
        f.rate(),
        ffmpeg::ffi::AVSampleFormat::from(f.format()) as i32,
        layout
    );
    let mut g = filter::Graph::new();
    g.add(
        &filter::find("abuffer").context("abuffer filter")?,
        "in",
        &args,
    )?;
    g.add(
        &filter::find("abuffersink").context("abuffersink filter")?,
        "out",
        "",
    )?;
    g.output("in", 0)?
        .input("out", 0)?
        .parse(&format!(
            "aresample=48000:async=1:first_pts={first_pts},aformat=sample_fmts=fltp:sample_rates=48000:channel_layouts=stereo"
        ))?;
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

    /// Runs one solid white frame of `w`x`h` at `sar` through the fit chain
    /// and returns the output frame.
    fn fit_one(w: u32, h: u32, sar: (i32, i32)) -> frame::Video {
        ffmpeg::init().unwrap();
        let c = cfg(1);
        let mut f = frame::Video::new(format::Pixel::YUV420P, w, h);
        f.data_mut(0).fill(235);
        f.data_mut(1).fill(128);
        f.data_mut(2).fill(128);
        // SAFETY: plain field write on a frame we own.
        unsafe {
            (*f.as_mut_ptr()).sample_aspect_ratio = ffmpeg::ffi::AVRational {
                num: sar.0,
                den: sar.1,
            };
        }
        f.set_pts(Some(0));
        let o = Orientation::from_exif(1);
        let mut g = video_graph(&f, Rational::new(1, 25), &fit_chain(&c, o, None, None)).unwrap();
        g.get("in").unwrap().source().add(&f).unwrap();
        g.get("in").unwrap().source().flush().unwrap();
        let mut out = None;
        drain_video_sink(&mut g, |v| out = Some(v)).unwrap();
        out.unwrap()
    }

    fn luma(f: &frame::Video, x: usize, y: usize) -> u8 {
        f.data(0)[y * f.stride(0) + x]
    }

    #[test]
    fn huge_picture_is_skipped_not_decoded() {
        // A 12000x9000 PNG (108 MP) is over the limit; it is refused from its
        // header, before 160+ MB of pixels are decoded.
        let dir = tempfile::tempdir().unwrap();
        let path = p(dir.path(), "huge.png");
        ff(&[
            "-f",
            "lavfi",
            "-i",
            "color=black:s=12000x9000",
            "-frames:v",
            "1",
            &path,
        ]);
        let e = open(&item(&path, Kind::Picture), &cfg(1), &|_| None)
            .err()
            .expect("huge picture refused");
        assert!(format!("{e:#}").contains("too large"), "{e:#}");
    }

    #[test]
    fn grid_with_too_many_tiles_is_refused() {
        let sizes = vec![(16, 16); MAX_GRID_TILES + 1];
        let err = check_grid_tiles(sizes.len(), &sizes).unwrap_err();
        assert!(err.to_string().contains("too many"), "{err}");
        // The count alone decides, even when the header sizes are tiny.
        assert!(check_grid_tiles(1_000_000, &[]).is_err());
    }

    #[test]
    fn grid_tiles_over_the_pixel_limit_are_refused() {
        // Two tiles that each pass the per-picture limit but not together.
        let half = MAX_PICTURE_PIXELS / 2 + 1;
        assert!(check_grid_tiles(2, &[(half, 1), (half, 1)]).is_err());
        // Overflowing sizes saturate instead of wrapping to a small total.
        assert!(check_grid_tiles(1, &[(i64::MAX, i64::MAX)]).is_err());
        assert!(check_grid_tiles(2, &[(i64::MAX, 2), (i64::MAX, 2)]).is_err());
    }

    #[test]
    fn ordinary_grids_pass() {
        // A 48 MP phone photo: 8x6 tiles of 512x512 fit easily.
        assert!(check_grid_tiles(48, &vec![(512, 512); 48]).is_ok());
        // Negative header sizes count as zero, not as a reduction.
        assert!(check_grid_tiles(2, &[(-5, 10), (100, 100)]).is_ok());
    }

    #[test]
    fn heic_tile_grid_is_assembled() {
        // testdata/grid.heic: 1024x512, left half black, right half white,
        // stored as a 4x2 grid of 256x256 HEVC tiles (made with libheif's
        // heif-enc --cut-tiles 256, as iPhones store photos).
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/testdata/grid.heic");
        let d = drain(open(&item(path, Kind::Picture), &cfg(1), &|_| None).unwrap()).unwrap();
        let f = &d.video[0];
        let mid = (H / 2) as usize;
        assert!(luma(f, 10, mid) < 60, "left half is black");
        assert!(
            luma(f, (W - 10) as usize, mid) > 180,
            "right half is white: whole grid shown"
        );
        // 2:1 in a 16:9 frame: bars above and below, none at the sides.
        assert!(
            luma(f, (W - 10) as usize, 2) < 40,
            "letterboxed, not cropped"
        );
    }

    #[test]
    fn heic_tile_size_comes_from_the_bitstream() {
        // check_grid_tiles sees the sizes FFmpeg reports for each tile. Those
        // come from the HEVC bitstream, not the container's ispe box, so a
        // file cannot hide large tiles (or fake huge ones) by lying there:
        // grid.heic with its tile ispe rewritten to 8000x8000 still decodes
        // as 256x256 tiles into the same picture.
        let src = concat!(env!("CARGO_MANIFEST_DIR"), "/testdata/grid.heic");
        let mut d = std::fs::read(src).unwrap();
        let at = d
            .windows(16)
            .position(|w| &w[..4] == b"ispe" && w[8..16] == [0, 0, 1, 0, 0, 0, 1, 0])
            .expect("tile ispe box");
        d[at + 8..at + 16].copy_from_slice(&[0, 0, 0x1f, 0x40, 0, 0, 0x1f, 0x40]);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("lying.heic");
        std::fs::write(&path, &d).unwrap();
        let mut ictx = format::input(&path).unwrap();
        for st in ictx.streams() {
            let ctx = codec::context::Context::from_parameters(st.parameters()).unwrap();
            // SAFETY: plain field reads on a context not yet opened.
            let (w, h) = unsafe { ((*ctx.as_ptr()).width, (*ctx.as_ptr()).height) };
            assert_eq!((w, h), (256, 256), "stream {}", st.index());
        }
        assert!(tile_grid_picture(&mut ictx).unwrap().is_some());
    }

    #[test]
    fn non_square_pixels_are_shown_at_their_real_shape() {
        // 720x576 at SAR 64/45 is a 16:9 picture: it must fill a 16:9 output.
        let out = fit_one(720, 576, (64, 45));
        assert_eq!((out.width(), out.height()), (W, H));
        assert!(
            luma(&out, 2, (H / 2) as usize) > 200,
            "no side bars for 16:9"
        );
        // The same frame with square pixels is 5:4 and gets side bars.
        let out = fit_one(720, 576, (1, 1));
        assert!(luma(&out, 2, (H / 2) as usize) < 40, "5:4 has side bars");
    }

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
            hls_dir: PathBuf::from("/dev/shm/hls"),
            mute: false,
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
        Item {
            path: PathBuf::from(path),
            kind,
        }
    }

    struct Drained {
        video: Vec<ffmpeg::frame::Video>,
        audio_samples: usize,
    }

    /// Drain a source, checking the per-chunk invariants of the contract.
    fn drain(mut s: Box<dyn Source>) -> anyhow::Result<Drained> {
        let mut d = Drained {
            video: Vec::new(),
            audio_samples: 0,
        };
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
                    assert_eq!(
                        a.format(),
                        format::Sample::F32(format::sample::Type::Planar)
                    );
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
        ff(&[
            "-f",
            "lavfi",
            "-i",
            "testsrc2=s=108x192:r=10:d=1",
            "-c:v",
            "mpeg4",
            "-q:v",
            "2",
            &path,
        ]);
        let d = drain(open(&item(&path, Kind::Video), &cfg(5), &|_| None).unwrap()).unwrap();
        assert!(
            (9..=11).contains(&d.video.len()),
            "frames: {}",
            d.video.len()
        );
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
        ff(&[
            "-f",
            "lavfi",
            "-i",
            "testsrc2=s=160x90:r=25:d=2",
            "-c:v",
            "mpeg4",
            &path,
        ]);
        let d = drain(open(&item(&path, Kind::Video), &cfg(5), &|_| None).unwrap()).unwrap();
        assert!(
            (19..=21).contains(&d.video.len()),
            "frames: {}",
            d.video.len()
        );
        let want = d.video.len() * ONE_FRAME;
        assert!(
            d.audio_samples.abs_diff(want) <= ONE_FRAME,
            "audio {} vs {want}",
            d.audio_samples
        );
    }

    #[test]
    fn audio_format_change_mid_file_keeps_playing() {
        let dir = tempfile::tempdir().unwrap();
        let (a, b, out) = (
            p(dir.path(), "a.ts"),
            p(dir.path(), "b.ts"),
            p(dir.path(), "ab.ts"),
        );
        for (path, rate, ch, off) in [(&a, "44100", "1", "0"), (&b, "48000", "2", "2")] {
            ff(&[
                "-f",
                "lavfi",
                "-i",
                "testsrc2=s=160x90:r=30:d=2",
                "-f",
                "lavfi",
                "-i",
                &format!("sine=f=440:r={rate}:d=2"),
                "-ac",
                ch,
                "-c:v",
                "mpeg4",
                "-c:a",
                "mp2",
                "-output_ts_offset",
                off,
                "-f",
                "mpegts",
                path,
            ]);
        }
        // Byte-joined transport streams: the second half switches from mono
        // 44.1 kHz to stereo 48 kHz without a new file header.
        let mut joined = std::fs::read(&a).unwrap();
        joined.extend(std::fs::read(&b).unwrap());
        std::fs::write(&out, joined).unwrap();
        let d = drain(open(&item(&out, Kind::Video), &cfg(5), &|_| None).unwrap()).unwrap();
        let frames = 4 * FPS as usize; // two 2 s halves
        assert!(
            d.video.len() + 2 >= frames,
            "both halves played: {} of {frames} frames",
            d.video.len()
        );
        let want = d.video.len() * ONE_FRAME;
        assert!(
            d.audio_samples.abs_diff(want) <= ONE_FRAME,
            "audio {} vs {want}",
            d.audio_samples
        );
    }

    #[test]
    fn video_with_audio_is_resampled_and_aligned() {
        let dir = tempfile::tempdir().unwrap();
        let path = p(dir.path(), "av.mkv");
        ff(&[
            "-f",
            "lavfi",
            "-i",
            "testsrc2=s=160x90:r=30:d=2",
            "-f",
            "lavfi",
            "-i",
            "sine=f=440:r=44100:d=2",
            "-ac",
            "1",
            "-c:v",
            "mpeg4",
            "-c:a",
            "pcm_s16le",
            &path,
        ]);
        let d = drain(open(&item(&path, Kind::Video), &cfg(5), &|_| None).unwrap()).unwrap();
        assert!(
            (19..=21).contains(&d.video.len()),
            "frames: {}",
            d.video.len()
        );
        let want = d.video.len() * ONE_FRAME;
        assert!(
            d.audio_samples.abs_diff(want) <= ONE_FRAME,
            "audio {} vs {want}",
            d.audio_samples
        );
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

    /// A little-endian TIFF header with one IFD entry: orientation = `o`.
    fn tiff_with_orientation(o: u16) -> Vec<u8> {
        let mut t = b"II*\0".to_vec();
        t.extend(8u32.to_le_bytes()); // IFD at 8
        t.extend(1u16.to_le_bytes()); // one entry
        t.extend(0x0112u16.to_le_bytes()); // Orientation
        t.extend(3u16.to_le_bytes()); // SHORT
        t.extend(1u32.to_le_bytes()); // count
        t.extend(o.to_le_bytes());
        t.extend([0, 0]);
        t.extend(0u32.to_le_bytes()); // no next IFD
        t
    }

    #[test]
    fn orientation_read_from_tiff_png_and_webp() {
        let tiff = tiff_with_orientation(6);
        assert_eq!(exif_orientation(&tiff), Some(6), "TIFF/DNG");

        let chunk = |kind: &[u8], body: &[u8]| {
            let mut c = (body.len() as u32).to_be_bytes().to_vec();
            c.extend(kind);
            c.extend(body);
            c.extend([0, 0, 0, 0]); // CRC (not checked)
            c
        };
        let mut png = b"\x89PNG\r\n\x1a\n".to_vec();
        png.extend(chunk(b"IHDR", &[0; 13]));
        png.extend(chunk(b"IDAT", &[0; 5]));
        png.extend(chunk(b"eXIf", &tiff));
        png.extend(chunk(b"IEND", &[]));
        assert_eq!(exif_orientation(&png), Some(6), "PNG eXIf after the pixels");

        let mut exif = b"Exif\0\0".to_vec();
        exif.extend(tiff_with_orientation(8));
        let mut body = b"WEBP".to_vec();
        for (fourcc, data) in [(&b"VP8 "[..], &[0u8; 3][..]), (b"EXIF", &exif[..])] {
            body.extend(fourcc);
            body.extend((data.len() as u32).to_le_bytes());
            body.extend(data);
            if data.len() % 2 == 1 {
                body.push(0);
            }
        }
        let mut webp = b"RIFF".to_vec();
        webp.extend((body.len() as u32).to_le_bytes());
        webp.extend(body);
        assert_eq!(
            exif_orientation(&webp),
            Some(8),
            "WebP EXIF, odd chunk padded"
        );

        // Truncated or bogus input never panics.
        for n in 0..png.len() {
            let _ = exif_orientation(&png[..n]);
        }
        for n in 0..webp.len() {
            let _ = exif_orientation(&webp[..n]);
        }
        assert_eq!(exif_orientation(b"GIF89a"), None);
    }

    #[test]
    fn jpeg_exif_orientation_6_is_upright() {
        let dir = tempfile::tempdir().unwrap();
        let raw = p(dir.path(), "raw.jpg");
        // Stored 64x32: red top-left quarter, green elsewhere.
        ff(&[
            "-f",
            "lavfi",
            "-i",
            "color=green:s=64x32",
            "-vf",
            "drawbox=x=0:y=0:w=32:h=16:color=red:t=fill",
            "-frames:v",
            "1",
            "-update",
            "1",
            &raw,
        ]);
        let rotated = p(dir.path(), "rotated.jpg");
        std::fs::write(
            &rotated,
            add_exif_orientation(&std::fs::read(&raw).unwrap(), 6),
        )
        .unwrap();
        let s = open(&item(&rotated, Kind::Picture), &cfg(1), &|_| None).unwrap();
        assert_eq!(s.source_size(), Some((32, 64)));
        let d = drain(s).unwrap();
        let f = &d.video[0];
        // Displayed 32x64 -> scaled 90x180 at x=115..205. Rotating 90 deg
        // clockwise moves the stored top-left (red) to the displayed top-right.
        assert!(
            v_at(f, 190, 40) > 180,
            "top-right not red: V={}",
            v_at(f, 190, 40)
        );
        assert!(
            v_at(f, 130, 40) < 100,
            "top-left not green: V={}",
            v_at(f, 130, 40)
        );
        assert!(
            v_at(f, 190, 140) < 100,
            "bottom-right not green: V={}",
            v_at(f, 190, 140)
        );
    }

    #[test]
    fn picture_fills_delay_with_silence() {
        let dir = tempfile::tempdir().unwrap();
        let path = p(dir.path(), "still.png");
        ff(&[
            "-f",
            "lavfi",
            "-i",
            "testsrc2=s=200x100",
            "-frames:v",
            "1",
            "-update",
            "1",
            &path,
        ]);
        let d = drain(open(&item(&path, Kind::Picture), &cfg(2), &|_| None).unwrap()).unwrap();
        assert_eq!(d.video.len(), 2 * FPS as usize);
        assert!(
            d.audio_samples.abs_diff(2 * 48_000) <= ONE_FRAME,
            "audio {}",
            d.audio_samples
        );
    }

    #[test]
    fn gif_animation_loops_to_fill_delay() {
        let dir = tempfile::tempdir().unwrap();
        let path = p(dir.path(), "anim.gif");
        ff(&[
            "-f",
            "lavfi",
            "-i",
            "testsrc2=s=64x64:r=3",
            "-frames:v",
            "3",
            &path,
        ]);
        let d = drain(open(&item(&path, Kind::Picture), &cfg(2), &|_| None).unwrap()).unwrap();
        assert_eq!(d.video.len(), 2 * FPS as usize);
        // 3 fps animation at 10 fps output: frames 0 and 4 show different GIF frames.
        assert_ne!(
            d.video[0].data(0),
            d.video[4].data(0),
            "animation not playing"
        );
    }

    #[test]
    fn webp_animation_plays() {
        // Animated WebP decodes since FFmpeg 8; it must animate like a GIF.
        let dir = tempfile::tempdir().unwrap();
        let path = p(dir.path(), "anim.webp");
        ff(&[
            "-f",
            "lavfi",
            "-i",
            "testsrc2=s=64x64:r=3",
            "-frames:v",
            "3",
            "-c:v",
            "libwebp_anim",
            "-loop",
            "0",
            &path,
        ]);
        let d = drain(open(&item(&path, Kind::Picture), &cfg(2), &|_| None).unwrap()).unwrap();
        assert_eq!(d.video.len(), 2 * FPS as usize);
        assert_ne!(
            d.video[0].data(0),
            d.video[4].data(0),
            "WebP animation not playing"
        );
    }

    /// Drain until the end or the first error, keeping what came before.
    fn drain_partial(mut s: Box<dyn Source>) -> (usize, anyhow::Result<()>) {
        let mut n = 0;
        loop {
            match s.next() {
                Ok(Some(Chunk::Video(f))) => {
                    assert_eq!(
                        (f.width(), f.height(), f.format()),
                        (W, H, format::Pixel::YUV420P)
                    );
                    n += 1;
                }
                Ok(Some(Chunk::Audio(a))) => assert_eq!(a.samples(), 1024),
                Ok(None) => return (n, Ok(())),
                Err(e) => return (n, Err(e)),
            }
        }
    }

    #[test]
    fn truncated_mp4_without_index_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let path = p(dir.path(), "full.mp4");
        ff(&[
            "-f",
            "lavfi",
            "-i",
            "testsrc2=s=160x90:r=10:d=2",
            "-c:v",
            "mpeg4",
            &path,
        ]);
        let bytes = std::fs::read(&path).unwrap();
        let cut = p(dir.path(), "cut.mp4");
        std::fs::write(&cut, &bytes[..bytes.len() * 2 / 5]).unwrap();
        let r = open(&item(&cut, Kind::Video), &cfg(5), &|_| None).and_then(drain);
        assert!(r.is_err(), "truncated mp4 accepted");
    }

    #[test]
    fn video_cut_mid_stream_fails_or_ends_after_good_frames() {
        let dir = tempfile::tempdir().unwrap();
        let path = p(dir.path(), "full.mkv");
        ff(&[
            "-f",
            "lavfi",
            "-i",
            "testsrc2=s=160x90:r=10:d=4",
            "-c:v",
            "mpeg4",
            "-g",
            "5",
            &path,
        ]);
        let bytes = std::fs::read(&path).unwrap();
        // Keep the header and the first packets, then garbage, then cut.
        let keep = bytes.len() / 2;
        let mut cut = bytes[..keep].to_vec();
        cut.extend(std::iter::repeat_n(0xA5u8, 4096));
        let path2 = p(dir.path(), "cut.mkv");
        std::fs::write(&path2, &cut).unwrap();
        let (n, r) = drain_partial(open(&item(&path2, Kind::Video), &cfg(5), &|_| None).unwrap());
        assert!(n > 0, "no frames before the damage");
        // Either an error, or a clean end well short of the full 40 frames.
        assert!(
            r.is_err() || n < 35,
            "damage not noticed: {n} frames, {r:?}"
        );
    }

    #[test]
    fn tiny_video_is_scaled_up() {
        let dir = tempfile::tempdir().unwrap();
        let path = p(dir.path(), "tiny.mkv");
        ff(&[
            "-f",
            "lavfi",
            "-i",
            "color=red:s=2x2:r=10:d=1",
            "-c:v",
            "ffv1",
            &path,
        ]);
        let s = open(&item(&path, Kind::Video), &cfg(5), &|_| None).unwrap();
        assert_eq!(s.source_size(), Some((2, 2)));
        let d = drain(s).unwrap();
        assert!((9..=11).contains(&d.video.len()));
        let f = &d.video[0];
        assert!(v_at(f, 160, 90) > 180, "centre not red");
        assert!(y_at(f, 10, 90) <= 20, "side bar not black");
    }

    #[test]
    fn rotated_video_is_upright() {
        let dir = tempfile::tempdir().unwrap();
        let raw = p(dir.path(), "raw.mp4");
        // Stored 64x32: left half red, right half green.
        ff(&[
            "-f",
            "lavfi",
            "-i",
            "color=green:s=64x32:r=10:d=1",
            "-vf",
            "drawbox=x=0:y=0:w=32:h=32:color=red:t=fill",
            "-c:v",
            "mpeg4",
            "-q:v",
            "2",
            &raw,
        ]);
        let rot = p(dir.path(), "rot.mp4");
        // display_rotation 90 = rotate 90 degrees counter-clockwise for display.
        ff(&["-display_rotation", "90", "-i", &raw, "-c", "copy", &rot]);
        let s = open(&item(&rot, Kind::Video), &cfg(5), &|_| None).unwrap();
        assert_eq!(s.source_size(), Some((32, 64)));
        let d = drain(s).unwrap();
        let f = &d.video[d.video.len() / 2];
        // Counter-clockwise: the stored left (red) ends up at the bottom.
        assert!(
            v_at(f, 160, 150) > 180,
            "bottom not red: {}",
            v_at(f, 160, 150)
        );
        assert!(
            v_at(f, 160, 30) < 100,
            "top not green: {}",
            v_at(f, 160, 30)
        );
    }

    #[test]
    fn variable_frame_rate_video_is_resampled_to_output_fps() {
        let dir = tempfile::tempdir().unwrap();
        let path = p(dir.path(), "vfr.mkv");
        // All of the first second, then every 3rd frame: irregular timestamps.
        ff(&[
            "-f",
            "lavfi",
            "-i",
            "testsrc2=s=160x90:r=30:d=2",
            "-vf",
            "select='lt(n\\,30)+not(mod(n\\,3))'",
            "-fps_mode",
            "vfr",
            "-c:v",
            "mpeg4",
            &path,
        ]);
        let d = drain(open(&item(&path, Kind::Video), &cfg(5), &|_| None).unwrap()).unwrap();
        assert!(
            (18..=21).contains(&d.video.len()),
            "frames: {}",
            d.video.len()
        );
        let want = d.video.len() * ONE_FRAME;
        assert!(d.audio_samples.abs_diff(want) <= ONE_FRAME);
    }

    #[test]
    fn late_starting_audio_is_delayed_not_shifted() {
        let dir = tempfile::tempdir().unwrap();
        let path = p(dir.path(), "late.mkv");
        // Audio starts 1 s into a 2 s video.
        ff(&[
            "-f",
            "lavfi",
            "-i",
            "testsrc2=s=160x90:r=10:d=2",
            "-f",
            "lavfi",
            "-i",
            "sine=f=440:r=48000:d=1",
            "-af",
            "adelay=1000:all=1",
            "-c:v",
            "mpeg4",
            "-c:a",
            "pcm_s16le",
            &path,
        ]);
        let mut s = open(&item(&path, Kind::Video), &cfg(5), &|_| None).unwrap();
        let mut samples: Vec<f32> = Vec::new();
        while let Some(c) = s.next().unwrap() {
            if let Chunk::Audio(a) = c {
                samples.extend_from_slice(&a.plane::<f32>(0)[..a.samples()]);
            }
        }
        let loud = |r: std::ops::Range<usize>| samples[r].iter().any(|v| v.abs() > 0.05);
        assert!(!loud(0..40_000), "audio started early");
        assert!(loud(52_000..90_000), "audio missing after 1 s");
    }

    #[test]
    fn large_animation_memory_is_bounded() {
        let dir = tempfile::tempdir().unwrap();
        let path = p(dir.path(), "big.gif");
        ff(&[
            "-f",
            "lavfi",
            "-i",
            "testsrc2=s=640x360:r=10",
            "-frames:v",
            "40",
            &path,
        ]);
        let it = PathBuf::from(&path);
        // Delay bound: 1 s at 10 fps animation -> about 10 frames kept.
        let s = PictureSource::open(&it, &cfg(1), &|_| None, MAX_PICTURE_BYTES).unwrap();
        assert!(
            s.frames.len() <= 11,
            "kept {} frames for a 1 s delay",
            s.frames.len()
        );
        // Byte bound: room for 5 output frames.
        let budget = 5 * (W * H * 3 / 2) as usize;
        let s = PictureSource::open(&it, &cfg(10), &|_| None, budget).unwrap();
        assert_eq!(s.frames.len(), 5);
        assert!(
            s.frames
                .iter()
                .all(|(f, _)| (f.width(), f.height()) == (W, H))
        );
        let d = drain(Box::new(s)).unwrap();
        assert_eq!(
            d.video.len(),
            10 * FPS as usize,
            "kept frames not looped to fill the delay"
        );
    }

    #[test]
    fn garbage_picture_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let path = p(dir.path(), "junk.jpg");
        std::fs::write(&path, b"\xFF\xD8\xFF\xE0 not really a jpeg at all").unwrap();
        let r = open(&item(&path, Kind::Picture), &cfg(1), &|_| None).and_then(drain);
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
        ff(&[
            "-f",
            "lavfi",
            "-i",
            "color=gray:s=320x180",
            "-frames:v",
            "1",
            "-update",
            "1",
            &path,
        ]);
        let it = item(&path, Kind::Picture);
        let plain = drain(open(&it, &cfg(1), &|_| None).unwrap()).unwrap();
        let nasty = "Hi: it's 100% %{pts} \\ [x],y;z 'q'".to_string();
        let seen = std::cell::Cell::new(None);
        let cap_fn = |size| {
            seen.set(size);
            Some(nasty.clone())
        };
        let cap = drain(open(&it, &cfg(1), &cap_fn).unwrap()).unwrap();
        assert_eq!(
            seen.get(),
            Some((320, 180)),
            "caption not given the source size"
        );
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
        let lit = (0..H as usize)
            .flat_map(|y| (0..W as usize).map(move |x| (x, y)))
            .filter(|&(x, y)| y_at(f, x, y) > 100)
            .count();
        assert!(lit > 50, "no text drawn");
    }

    #[test]
    fn filter_values_are_quoted_and_escaped() {
        assert_eq!(escape_filter_value("plain"), r"\'plain\'");
        assert_eq!(escape_filter_value("a'b"), r"\'a\'\\\'\'b\'");
        assert_eq!(escape_filter_value(r"a\b"), r"\'a\\b\'");
        assert_eq!(escape_filter_value("a,b;c[d]"), r"\'a\,b\;c\[d\]\'");
        // Safe inside the quotes; `%` is left alone because drawtext runs
        // with expansion=none.
        assert_eq!(escape_filter_value("a:b%c"), r"\'a:b%c\'");
    }

    fn tiff_le(orientation: u16) -> Vec<u8> {
        let mut t = b"II*\0".to_vec();
        t.extend_from_slice(&8u32.to_le_bytes());
        t.extend_from_slice(&1u16.to_le_bytes());
        t.extend_from_slice(&0x0112u16.to_le_bytes());
        t.extend_from_slice(&3u16.to_le_bytes());
        t.extend_from_slice(&1u32.to_le_bytes());
        t.extend_from_slice(&orientation.to_le_bytes());
        t.extend_from_slice(&[0, 0]);
        t
    }

    #[test]
    fn tiff_orientation_reads_both_byte_orders() {
        assert_eq!(tiff_orientation(&tiff_le(6)), Some(6));
        let mut be = b"MM\0*".to_vec();
        be.extend_from_slice(&8u32.to_be_bytes());
        be.extend_from_slice(&1u16.to_be_bytes());
        be.extend_from_slice(&0x0112u16.to_be_bytes());
        be.extend_from_slice(&3u16.to_be_bytes());
        be.extend_from_slice(&1u32.to_be_bytes());
        be.extend_from_slice(&6u16.to_be_bytes());
        be.extend_from_slice(&[0, 0]);
        assert_eq!(tiff_orientation(&be), Some(6));
        assert_eq!(exif_orientation(&be), Some(6));
        // Out-of-range values come back as stored; from_exif ignores them.
        assert_eq!(tiff_orientation(&tiff_le(0)), Some(0));
        assert_eq!(tiff_orientation(&tiff_le(9)), Some(9));
    }

    #[test]
    fn malformed_tiff_gives_none_without_panicking() {
        assert_eq!(tiff_orientation(b""), None);
        assert_eq!(tiff_orientation(b"XX*\0\x08\0\0\0"), None);
        // IFD offset past the end.
        assert_eq!(tiff_orientation(b"II*\0\xff\xff\0\0"), None);
        // Zero entries.
        assert_eq!(tiff_orientation(b"II*\0\x08\0\0\0\0\0"), None);
        // Entry cut short.
        assert_eq!(tiff_orientation(&tiff_le(6)[..18]), None);
        assert_eq!(exif_orientation(b"II*"), None);
    }

    #[test]
    fn malformed_jpeg_app1_gives_none_without_panicking() {
        let mut ok = vec![0xFF, 0xD8, 0xFF, 0xE1];
        let tiff = tiff_le(6);
        ok.extend_from_slice(&((2 + 6 + tiff.len()) as u16).to_be_bytes());
        ok.extend_from_slice(b"Exif\0\0");
        ok.extend_from_slice(&tiff);
        assert_eq!(jpeg_exif_orientation(&ok), Some(6));
        // APP1 length claims more than the data holds.
        assert_eq!(jpeg_exif_orientation(&ok[..ok.len() - 4]), None);
        // Segment lengths below 2.
        assert_eq!(jpeg_exif_orientation(&[0xFF, 0xD8, 0xFF, 0xE1, 0, 0]), None);
        assert_eq!(jpeg_exif_orientation(&[0xFF, 0xD8, 0xFF, 0xE1, 0, 1]), None);
        assert_eq!(jpeg_exif_orientation(&[0xFF, 0xD8]), None);
        assert_eq!(jpeg_exif_orientation(&[0xFF, 0xD8, 0xFF, 0xDA, 0, 2]), None);
        assert_eq!(jpeg_exif_orientation(b"not a jpeg"), None);
    }

    #[test]
    fn exif_orientations_map_to_filters() {
        let expect = [
            (1, "", false),
            (2, "hflip", false),
            (3, "hflip,vflip", false),
            (4, "vflip", false),
            (5, "transpose=cclock_flip", true),
            (6, "transpose=clock", true),
            (7, "transpose=clock_flip", true),
            (8, "transpose=cclock", true),
            (0, "", false),
            (9, "", false),
            (u16::MAX, "", false),
        ];
        for (o, filters, swaps) in expect {
            assert_eq!(
                Orientation::from_exif(o),
                Orientation { filters, swaps },
                "{o}"
            );
        }
        assert_eq!(Orientation::from_exif(6).display_size(4, 3), (3, 4));
        assert_eq!(Orientation::from_exif(3).display_size(4, 3), (4, 3));
    }

    #[test]
    fn audio_gate_releases_in_step_with_video() {
        ffmpeg::init().unwrap();
        let mut g = AudioGate::new(10);
        let mut out = VecDeque::new();
        // No audio decoded yet and more may come: wait.
        g.release(10, false, &mut out);
        assert!(out.is_empty());
        // Audio finished: fill 1 s of video with whole silent chunks.
        g.release(10, true, &mut out);
        assert_eq!(out.len(), RATE / CHUNK);
        // Never ahead of the video: 2 s in total.
        g.release(20, true, &mut out);
        assert_eq!(out.len(), 2 * RATE / CHUNK);
        g.release(20, true, &mut out);
        assert_eq!(out.len(), 2 * RATE / CHUNK);
    }
}
