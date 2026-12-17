//! H.264 encoder selection (NVENC, VA-API, OpenH264) and the shared video
//! encoder setup used by both the selection test encode and the HLS sink.

use std::ffi::CString;
use std::path::Path;
use std::ptr;

use anyhow::{Context as _, anyhow, bail};
use ffmpeg::ffi;
use ffmpeg::{Dictionary, Packet, Rational, codec, encoder, filter, format, frame};
use ffmpeg_next as ffmpeg;

use crate::config::{Config, EncoderChoice};

pub const VAAPI: &str = "h264_vaapi";
pub const NVENC: &str = "h264_nvenc";
pub const SOFTWARE: &str = "libopenh264";

/// The encoder picked at start-up.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Chosen {
    /// `h264_vaapi`, `h264_nvenc` or `libopenh264`.
    pub name: &'static str,
    /// VA-API render node path or NVENC GPU index; `None` for software (and
    /// for NVENC with no `GPU` set, meaning "any").
    pub device: Option<String>,
    /// VA-API only: open with `low_power=1` (VAEntrypointEncSliceLP). Many
    /// Intel drivers expose only the low-power H.264 entrypoint.
    pub low_power: bool,
}

/// Pick an encoder: integrated GPUs (VA-API) first, then dedicated ones
/// (NVENC, then other VA-API render nodes), then OpenH264. Every candidate
/// must pass a 1-frame test encode.
pub fn choose(cfg: &Config) -> anyhow::Result<Chosen> {
    ffmpeg::init()?;
    match cfg.encoder {
        EncoderChoice::Software => try_candidate(software(), cfg),
        EncoderChoice::Vaapi => {
            let mut last = None;
            for c in order_candidates(vaapi_candidates(cfg)?, None) {
                match try_candidate(c, cfg) {
                    Ok(c) => return Ok(c),
                    Err(e) => last = Some(e),
                }
            }
            Err(last.unwrap_or_else(|| {
                anyhow!("ENCODER=vaapi: no VA-API render node found in /dev/dri")
            }))
        }
        EncoderChoice::Nvenc => try_candidate(nvenc_candidate(cfg)?, cfg),
        EncoderChoice::Auto => {
            let nvenc = nvenc_candidate(cfg)
                .inspect_err(|e| log::info!("encoder: NVENC not considered: {e:#}"))
                .ok();
            let vaapi = vaapi_candidates(cfg)
                .inspect_err(|e| log::info!("encoder: VA-API not considered: {e:#}"))
                .unwrap_or_default();
            let mut cands = order_candidates(vaapi, nvenc);
            cands.push(software());
            for c in cands {
                match try_candidate(c, cfg) {
                    Ok(c) => return Ok(c),
                    Err(e) => log::warn!("encoder: {e:#}; trying next"),
                }
            }
            bail!("no usable H.264 encoder (NVENC, VA-API and OpenH264 all failed)")
        }
    }
}

fn software() -> Chosen {
    Chosen {
        name: SOFTWARE,
        device: None,
        low_power: false,
    }
}

fn describe(c: &Chosen) -> String {
    let lp = if c.low_power { " (low_power)" } else { "" };
    match &c.device {
        Some(d) => format!("{} on {d}{lp}", c.name),
        None => format!("{}{lp}", c.name),
    }
}

fn try_candidate(c: Chosen, cfg: &Config) -> anyhow::Result<Chosen> {
    with_low_power_retry(c, |c| {
        log::info!("encoder: found {}, test encoding", describe(c));
        test_encode(c, cfg).with_context(|| format!("{} failed its test encode", describe(c)))
    })
    .inspect(|c| log::info!("encoder: using {}", describe(c)))
}

/// Run `test` on `c`; for VA-API, if that fails, retry the same device with
/// `low_power` set. The returned `Chosen` records the mode that worked, so
/// the sink opens the encoder exactly as the test encode did.
fn with_low_power_retry(
    c: Chosen,
    mut test: impl FnMut(&Chosen) -> anyhow::Result<()>,
) -> anyhow::Result<Chosen> {
    match test(&c) {
        Ok(()) => Ok(c),
        Err(e) if c.name == VAAPI && !c.low_power => {
            log::info!("encoder: {e:#}; retrying with low_power=1");
            let lp = Chosen {
                low_power: true,
                ..c
            };
            test(&lp)
                .map(|()| lp)
                .map_err(|e2| e2.context(format!("{e:#}")))
        }
        Err(e) => Err(e),
    }
}

fn nvenc_candidate(cfg: &Config) -> anyhow::Result<Chosen> {
    if encoder::find_by_name(NVENC).is_none() {
        bail!("{NVENC} is not built into this FFmpeg");
    }
    let device = match &cfg.gpu {
        Some(g) if g.chars().all(|c| c.is_ascii_digit()) => Some(g.clone()),
        Some(g) if cfg.encoder == EncoderChoice::Nvenc => {
            bail!("GPU={g}: NVENC needs a GPU index such as 0")
        }
        Some(g) => bail!("GPU={g} is not an NVENC index"),
        None => None,
    };
    Ok(Chosen {
        name: NVENC,
        device,
        low_power: false,
    })
}

/// Whether a GPU is built into the CPU or is a separate card.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GpuKind {
    Integrated,
    Dedicated,
}

/// What sysfs says about one render node.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
struct NodeInfo {
    /// PCI vendor id (0x8086 Intel, 0x1002 AMD).
    vendor: Option<u16>,
    /// PCI address such as `0000:00:02.0`.
    pci: Option<String>,
    /// AMD only: dedicated video memory in bytes.
    vram: Option<u64>,
}

const INTEL: u16 = 0x8086;
const AMD: u16 = 0x1002;
/// AMD graphics with at most this much video memory are treated as
/// integrated (APUs get a small slice of system memory; cards have more).
const APU_VRAM_MAX: u64 = 2 * 1024 * 1024 * 1024;

/// Intel integrated graphics always sit at 00:02.0 on the CPU's own bus;
/// Intel Arc cards sit elsewhere. AMD: see [`APU_VRAM_MAX`]. Anything else,
/// or anything unreadable, counts as dedicated.
fn classify(info: &NodeInfo) -> GpuKind {
    match info.vendor {
        Some(INTEL) if info.pci.as_deref().is_some_and(|p| p.ends_with(":00:02.0")) => {
            GpuKind::Integrated
        }
        Some(AMD) if info.vram.is_some_and(|v| v <= APU_VRAM_MAX) => GpuKind::Integrated,
        _ => GpuKind::Dedicated,
    }
}

/// Read `<sys>/class/drm/<node>/device/…` for a render node.
fn node_info(sys: &Path, node: &str) -> NodeInfo {
    let dev = sys.join("class/drm").join(node).join("device");
    let read = |f: &str| std::fs::read_to_string(dev.join(f)).ok();
    NodeInfo {
        vendor: read("vendor")
            .and_then(|v| u16::from_str_radix(v.trim().trim_start_matches("0x"), 16).ok()),
        pci: std::fs::canonicalize(&dev)
            .ok()
            .and_then(|p| p.file_name().map(|n| n.to_string_lossy().into_owned())),
        vram: read("mem_info_vram_total").and_then(|v| v.trim().parse().ok()),
    }
}

fn vendor_name(v: Option<u16>) -> &'static str {
    match v {
        Some(INTEL) => "Intel",
        Some(AMD) => "AMD",
        Some(_) => "other vendor",
        None => "unknown vendor",
    }
}

/// Try order: integrated VA-API nodes, then NVENC, then dedicated VA-API
/// nodes; each group keeps its input order.
fn order_candidates(vaapi: Vec<(Chosen, GpuKind)>, nvenc: Option<Chosen>) -> Vec<Chosen> {
    let (integrated, dedicated): (Vec<_>, Vec<_>) = vaapi
        .into_iter()
        .partition(|(_, k)| *k == GpuKind::Integrated);
    integrated
        .into_iter()
        .map(|(c, _)| c)
        .chain(nvenc)
        .chain(dedicated.into_iter().map(|(c, _)| c))
        .collect()
}

/// VA-API render nodes to try, each with its kind: `GPU` (an index N →
/// renderD(128+N), or a path), else every `/dev/dri/renderD*` in name order.
fn vaapi_candidates(cfg: &Config) -> anyhow::Result<Vec<(Chosen, GpuKind)>> {
    if encoder::find_by_name(VAAPI).is_none() {
        bail!("{VAAPI} is not built into this FFmpeg");
    }
    let paths = match &cfg.gpu {
        Some(g) if g.chars().all(|c| c.is_ascii_digit()) => {
            let n: u32 = g.parse().with_context(|| format!("GPU={g}"))?;
            vec![format!("/dev/dri/renderD{}", 128 + n)]
        }
        Some(g) => vec![g.clone()],
        None => {
            let mut v: Vec<String> = std::fs::read_dir("/dev/dri")
                .map(|rd| {
                    rd.filter_map(|e| e.ok())
                        .map(|e| e.path())
                        .filter(|p| {
                            p.file_name()
                                .and_then(|n| n.to_str())
                                .is_some_and(|n| n.starts_with("renderD"))
                        })
                        .map(|p| p.to_string_lossy().into_owned())
                        .collect()
                })
                .unwrap_or_default();
            v.sort();
            v
        }
    };
    for p in &paths {
        if cfg.gpu.is_some() && !Path::new(p).exists() {
            bail!("VA-API device {p} does not exist");
        }
    }
    Ok(paths
        .into_iter()
        .map(|p| {
            let node = Path::new(&p)
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            let info = node_info(Path::new("/sys"), &node);
            let kind = classify(&info);
            log::info!(
                "encoder: GPU {p}: {}, {} ({})",
                vendor_name(info.vendor),
                match kind {
                    GpuKind::Integrated => "integrated",
                    GpuKind::Dedicated => "dedicated",
                },
                info.pci.as_deref().unwrap_or("no PCI address")
            );
            let c = Chosen {
                name: VAAPI,
                device: Some(p),
                low_power: false,
            };
            (c, kind)
        })
        .collect())
}

#[cfg(test)]
mod order_tests {
    use super::*;

    fn intel(pci: &str) -> NodeInfo {
        NodeInfo {
            vendor: Some(INTEL),
            pci: Some(pci.into()),
            vram: None,
        }
    }

    fn amd(vram_gb: u64) -> NodeInfo {
        NodeInfo {
            vendor: Some(AMD),
            pci: Some("0000:05:00.0".into()),
            vram: Some(vram_gb << 30),
        }
    }

    fn node(n: u32) -> Chosen {
        Chosen {
            name: VAAPI,
            device: Some(format!("/dev/dri/renderD{n}")),
            low_power: false,
        }
    }

    fn nvenc() -> Chosen {
        Chosen {
            name: NVENC,
            device: None,
            low_power: false,
        }
    }

    #[test]
    fn intel_on_cpu_bus_is_integrated_arc_is_dedicated() {
        assert_eq!(classify(&intel("0000:00:02.0")), GpuKind::Integrated);
        assert_eq!(classify(&intel("0000:03:00.0")), GpuKind::Dedicated);
    }

    #[test]
    fn amd_by_video_memory() {
        assert_eq!(classify(&amd(1)), GpuKind::Integrated);
        assert_eq!(classify(&amd(2)), GpuKind::Integrated);
        assert_eq!(classify(&amd(8)), GpuKind::Dedicated);
        let no_vram = NodeInfo {
            vram: None,
            ..amd(1)
        };
        assert_eq!(classify(&no_vram), GpuKind::Dedicated);
    }

    #[test]
    fn unknown_or_unreadable_is_dedicated() {
        assert_eq!(classify(&NodeInfo::default()), GpuKind::Dedicated);
        let other = NodeInfo {
            vendor: Some(0x10de),
            ..intel("0000:00:02.0")
        };
        assert_eq!(classify(&other), GpuKind::Dedicated);
    }

    #[test]
    fn integrated_then_nvenc_then_dedicated() {
        let v = vec![
            (node(128), GpuKind::Dedicated),
            (node(129), GpuKind::Integrated),
            (node(130), GpuKind::Dedicated),
        ];
        let order: Vec<_> = order_candidates(v, Some(nvenc()))
            .into_iter()
            .map(|c| describe(&c))
            .collect();
        assert_eq!(
            order,
            [
                "h264_vaapi on /dev/dri/renderD129",
                "h264_nvenc",
                "h264_vaapi on /dev/dri/renderD128",
                "h264_vaapi on /dev/dri/renderD130",
            ]
        );
    }

    #[test]
    fn without_nvenc_order_is_integrated_then_dedicated() {
        let v = vec![
            (node(128), GpuKind::Dedicated),
            (node(129), GpuKind::Integrated),
        ];
        let order: Vec<_> = order_candidates(v, None)
            .into_iter()
            .map(|c| c.device.unwrap())
            .collect();
        assert_eq!(order, ["/dev/dri/renderD129", "/dev/dri/renderD128"]);
    }

    #[test]
    fn node_info_reads_sysfs() {
        let sys = tempfile::tempdir().unwrap();
        let pci = sys.path().join("devices/pci0000:00/0000:00:02.0");
        std::fs::create_dir_all(&pci).unwrap();
        std::fs::write(pci.join("vendor"), "0x8086\n").unwrap();
        let drm = sys.path().join("class/drm/renderD128");
        std::fs::create_dir_all(&drm).unwrap();
        std::os::unix::fs::symlink(&pci, drm.join("device")).unwrap();
        let info = node_info(sys.path(), "renderD128");
        assert_eq!(info, intel("0000:00:02.0"));
        assert_eq!(classify(&info), GpuKind::Integrated);
        assert_eq!(node_info(sys.path(), "renderD999"), NodeInfo::default());
    }
}

/// Encode one grey frame at the output size and rate (so a device that
/// cannot handle that size fails here and falls back); writes no files.
fn test_encode(c: &Chosen, cfg: &Config) -> anyhow::Result<()> {
    let mut v = VideoEncoder::open(c, cfg.width, cfg.height, cfg.fps, false)?;
    let f = grey_frame(cfg.width, cfg.height);
    let mut n = 0;
    v.encode(&f, 0, true, |_| n += 1)?;
    v.finish(|_| n += 1)?;
    if n == 0 {
        bail!("encoder produced no packet");
    }
    Ok(())
}

/// A mid-grey yuv420p frame.
pub fn grey_frame(w: u32, h: u32) -> frame::Video {
    let mut f = frame::Video::new(format::Pixel::YUV420P, w, h);
    for p in 0..3 {
        f.data_mut(p).fill(128);
    }
    f
}

/// Owned reference to an FFmpeg hardware device context.
struct HwDevice(*mut ffi::AVBufferRef);

impl Drop for HwDevice {
    fn drop(&mut self) {
        // SAFETY: self.0 is a reference we own (from av_hwdevice_ctx_create).
        unsafe { ffi::av_buffer_unref(&mut self.0) }
    }
}

/// An opened H.264 encoder that takes yuv420p frames. For VA-API the frames
/// pass through a `format=nv12,hwupload` graph first.
pub struct VideoEncoder {
    enc: encoder::video::Encoder,
    /// Rewrites the SPS level to 4.1 (OpenH264 ignores the requested level
    /// and picks the lowest that fits, 4.0 at 1080p30).
    level_fix: Option<LevelFix>,
    upload: Option<filter::Graph>,
    // Dropped after `upload` and `enc` (field order), which hold references.
    _hw: Option<HwDevice>,
}

impl VideoEncoder {
    /// `global_header` is unused for MPEG-TS and kept false by callers today.
    pub fn open(c: &Chosen, w: u32, h: u32, fps: u32, global_header: bool) -> anyhow::Result<Self> {
        let codec =
            encoder::find_by_name(c.name).ok_or_else(|| anyhow!("{} not available", c.name))?;
        let mut ctx = codec::context::Context::new_with_codec(codec)
            .encoder()
            .video()?;
        ctx.set_width(w);
        ctx.set_height(h);
        ctx.set_time_base(Rational::new(1, fps as i32));
        ctx.set_frame_rate(Some(Rational::new(fps as i32, 1)));
        ctx.set_gop(fps * 2);
        ctx.set_max_b_frames(0);
        ctx.set_bit_rate(6_000_000);
        ctx.set_flags(
            codec::Flags::CLOSED_GOP
                | if global_header {
                    codec::Flags::GLOBAL_HEADER
                } else {
                    codec::Flags::empty()
                },
        );
        // SAFETY: ctx is a valid, not yet opened codec context.
        unsafe {
            let p = ctx.as_mut_ptr();
            (*p).profile = ffi::AV_PROFILE_H264_HIGH;
            (*p).level = 41;
        }
        let mut opts = Dictionary::new();
        let mut hw = None;
        let mut upload = None;
        match c.name {
            VAAPI => {
                let dev = c.device.as_deref().unwrap_or("/dev/dri/renderD128");
                let hwdev = create_vaapi_device(dev)?;
                let (graph, frames) = build_upload(&hwdev, w, h, fps)?;
                ctx.set_format(format::Pixel::VAAPI);
                // SAFETY: frames is a valid hw frames ref owned by the graph's
                // sink; av_buffer_ref gives the codec context its own ref,
                // which avcodec_free_context releases.
                unsafe {
                    (*ctx.as_mut_ptr()).hw_frames_ctx = ffi::av_buffer_ref(frames);
                }
                opts.set("profile", "high");
                opts.set("level", "4.1");
                if c.low_power {
                    opts.set("low_power", "1");
                }
                hw = Some(hwdev);
                upload = Some(graph);
            }
            NVENC => {
                ctx.set_format(format::Pixel::YUV420P);
                opts.set("profile", "high");
                opts.set("level", "4.1");
                opts.set("forced-idr", "1");
                opts.set("preset", "p4");
                if let Some(g) = &c.device {
                    opts.set("gpu", g);
                }
            }
            _ => {
                ctx.set_format(format::Pixel::YUV420P);
                opts.set("bf", "0");
            }
        }
        let enc = ctx
            .open_with(opts)
            .with_context(|| format!("opening {}", describe(c)))?;
        let level_fix = if c.name == VAAPI || c.name == NVENC {
            None
        } else {
            Some(LevelFix::new(&enc)?)
        };
        Ok(VideoEncoder {
            enc,
            level_fix,
            upload,
            _hw: hw,
        })
    }

    pub fn time_base(&self) -> Rational {
        self.enc.time_base()
    }

    pub fn codec_context(&self) -> &encoder::video::Encoder {
        &self.enc
    }

    /// Encode `f` (yuv420p) at `pts` (in 1/fps), forcing an IDR if `key`.
    /// Every produced packet goes to `out`.
    pub fn encode(
        &mut self,
        f: &frame::Video,
        pts: i64,
        key: bool,
        mut out: impl FnMut(Packet),
    ) -> anyhow::Result<()> {
        let mut f = f.clone();
        f.set_pts(Some(pts));
        f.set_kind(if key {
            ffmpeg::picture::Type::I
        } else {
            ffmpeg::picture::Type::None
        });
        match &mut self.upload {
            None => self.enc.send_frame(&f)?,
            Some(g) => {
                g.get("in").unwrap().source().add(&f)?;
                let mut hwf = frame::Video::empty();
                while g.get("out").unwrap().sink().frame(&mut hwf).is_ok() {
                    hwf.set_kind(f.kind());
                    self.enc.send_frame(&hwf)?;
                }
            }
        }
        self.drain(&mut out)
    }

    pub fn finish(&mut self, mut out: impl FnMut(Packet)) -> anyhow::Result<()> {
        self.enc.send_eof()?;
        self.drain(&mut out)
    }

    fn drain(&mut self, out: &mut impl FnMut(Packet)) -> anyhow::Result<()> {
        loop {
            let mut p = Packet::empty();
            match self.enc.receive_packet(&mut p) {
                Ok(()) => {
                    // One frame in the 1/fps time base; the muxer needs it.
                    if p.duration() <= 0 {
                        p.set_duration(1);
                    }
                    match &mut self.level_fix {
                        None => out(p),
                        Some(b) => b.filter(p, out)?,
                    }
                }
                Err(ffmpeg::Error::Other { errno: ffi::EAGAIN }) | Err(ffmpeg::Error::Eof) => {
                    return Ok(());
                }
                Err(e) => return Err(e.into()),
            }
        }
    }
}

/// libavcodec's bitstream-filter API; ffmpeg-sys-next does not bind bsf.h.
/// Layout of `AVBSFContext` as in FFmpeg 7.1 `libavcodec/bsf.h` (public
/// fields, unchanged since FFmpeg 4.0).
mod bsf {
    use super::ffi::{AVClass, AVCodecParameters, AVPacket, AVRational};
    use std::os::raw::{c_char, c_int, c_void};

    #[repr(C)]
    pub struct AVBSFContext {
        pub av_class: *const AVClass,
        pub filter: *const c_void,
        pub priv_data: *mut c_void,
        pub par_in: *mut AVCodecParameters,
        pub par_out: *mut AVCodecParameters,
        pub time_base_in: AVRational,
        pub time_base_out: AVRational,
    }

    unsafe extern "C" {
        pub fn av_bsf_list_parse_str(s: *const c_char, ctx: *mut *mut AVBSFContext) -> c_int;
        pub fn av_bsf_init(ctx: *mut AVBSFContext) -> c_int;
        pub fn av_bsf_send_packet(ctx: *mut AVBSFContext, pkt: *mut AVPacket) -> c_int;
        pub fn av_bsf_receive_packet(ctx: *mut AVBSFContext, pkt: *mut AVPacket) -> c_int;
        pub fn av_bsf_free(ctx: *mut *mut AVBSFContext);
    }
}

/// `h264_metadata=level=4.1` bitstream filter.
struct LevelFix(*mut bsf::AVBSFContext);

// SAFETY: the context is owned exclusively and used from one thread at a time.
unsafe impl Send for LevelFix {}

impl LevelFix {
    fn new(enc: &encoder::video::Encoder) -> anyhow::Result<Self> {
        let spec = CString::new("h264_metadata=level=4.1")?;
        // SAFETY: standard av_bsf_* lifecycle; every pointer is checked, and
        // the context is freed by Drop (also when init fails).
        unsafe {
            let mut ctx = ptr::null_mut();
            if bsf::av_bsf_list_parse_str(spec.as_ptr(), &mut ctx) < 0 || ctx.is_null() {
                bail!("bitstream filter h264_metadata not available");
            }
            let me = LevelFix(ctx);
            if ffi::avcodec_parameters_from_context((*ctx).par_in, enc.as_ptr()) < 0 {
                bail!("avcodec_parameters_from_context failed");
            }
            (*ctx).time_base_in = (*enc.as_ptr()).time_base;
            if bsf::av_bsf_init(ctx) < 0 {
                bail!("h264_metadata: init failed");
            }
            Ok(me)
        }
    }

    fn filter(&mut self, mut p: Packet, out: &mut impl FnMut(Packet)) -> anyhow::Result<()> {
        use ffmpeg::packet::Mut as _;
        // SAFETY: self.0 is an initialised bsf; the packet pointers are valid
        // and av_bsf_send_packet takes ownership of p's data (leaving it blank).
        unsafe {
            let r = bsf::av_bsf_send_packet(self.0, p.as_mut_ptr());
            if r < 0 {
                return Err(ffmpeg::Error::from(r).into());
            }
            loop {
                let mut q = Packet::empty();
                let r = bsf::av_bsf_receive_packet(self.0, q.as_mut_ptr());
                if r == ffi::AVERROR(ffi::EAGAIN) || r == ffi::AVERROR_EOF {
                    return Ok(());
                }
                if r < 0 {
                    return Err(ffmpeg::Error::from(r).into());
                }
                out(q);
            }
        }
    }
}

impl Drop for LevelFix {
    fn drop(&mut self) {
        // SAFETY: self.0 came from av_bsf_alloc and is freed once here.
        unsafe { bsf::av_bsf_free(&mut self.0) }
    }
}

fn create_vaapi_device(dev: &str) -> anyhow::Result<HwDevice> {
    if !Path::new(dev).exists() {
        bail!("VA-API device {dev} does not exist");
    }
    let cdev = CString::new(dev)?;
    let mut r: *mut ffi::AVBufferRef = ptr::null_mut();
    // SAFETY: out-pointer and NUL-terminated device string are valid; on
    // success we own the returned reference (released by HwDevice::drop).
    let ret = unsafe {
        ffi::av_hwdevice_ctx_create(
            &mut r,
            ffi::AVHWDeviceType::AV_HWDEVICE_TYPE_VAAPI,
            cdev.as_ptr(),
            ptr::null_mut(),
            0,
        )
    };
    if ret < 0 {
        bail!(
            "cannot open VA-API device {dev}: {}",
            ffmpeg::Error::from(ret)
        );
    }
    Ok(HwDevice(r))
}

/// `buffer → format=nv12,hwupload → buffersink`; returns the graph and the
/// sink's hw frames context (borrowed from the graph).
fn build_upload(
    dev: &HwDevice,
    w: u32,
    h: u32,
    fps: u32,
) -> anyhow::Result<(filter::Graph, *mut ffi::AVBufferRef)> {
    let mut g = filter::Graph::new();
    let args = format!(
        "video_size={w}x{h}:pix_fmt={}:time_base=1/{fps}:pixel_aspect=1/1",
        ffi::AVPixelFormat::AV_PIX_FMT_YUV420P as i32
    );
    g.add(&filter::find("buffer").unwrap(), "in", &args)?;
    g.add(&filter::find("format").unwrap(), "nv12", "pix_fmts=nv12")?;
    g.add(&filter::find("buffersink").unwrap(), "out", "")?;
    // hwupload needs its device before it is initialised, and FFmpeg 8+
    // initialises filters while parsing a chain: so create it by hand, set
    // the device, then initialise and link it.
    // SAFETY: the filter is allocated in and owned by the graph; it gets its
    // own reference to the device (freed with the graph); links connect
    // filters of this graph by valid pad indices.
    unsafe {
        let gp = g.as_mut_ptr();
        let up = ffi::avfilter_graph_alloc_filter(
            gp,
            ffi::avfilter_get_by_name(c"hwupload".as_ptr()),
            c"up".as_ptr(),
        );
        if up.is_null() {
            bail!("cannot create the hwupload filter");
        }
        (*up).hw_device_ctx = ffi::av_buffer_ref(dev.0);
        let r = ffi::avfilter_init_str(up, ptr::null());
        if r < 0 {
            bail!("initialising hwupload: {}", ffmpeg::Error::from(r));
        }
        let mut ctx = |name: &str| g.get(name).unwrap().as_mut_ptr();
        let (src, fmt, out) = (ctx("in"), ctx("nv12"), ctx("out"));
        for (a, b) in [(src, fmt), (fmt, up), (up, out)] {
            let r = ffi::avfilter_link(a, 0, b, 0);
            if r < 0 {
                bail!("linking the upload graph: {}", ffmpeg::Error::from(r));
            }
        }
    }
    g.validate()?;
    // SAFETY: "out" is a configured buffersink; the returned ref is borrowed.
    let frames =
        unsafe { ffi::av_buffersink_get_hw_frames_ctx(g.get("out").unwrap().as_mut_ptr()) };
    if frames.is_null() {
        bail!("hwupload produced no hardware frames context");
    }
    Ok((g, frames))
}

#[cfg(test)]
mod low_power_tests {
    use super::*;

    fn vaapi() -> Chosen {
        Chosen {
            name: VAAPI,
            device: Some("/dev/dri/renderD128".into()),
            low_power: false,
        }
    }

    #[test]
    fn vaapi_retries_with_low_power() {
        let mut tried = Vec::new();
        let c = with_low_power_retry(vaapi(), |c| {
            tried.push(c.low_power);
            if c.low_power {
                Ok(())
            } else {
                bail!("no usable encoding entrypoint")
            }
        })
        .unwrap();
        assert_eq!(tried, [false, true]);
        assert!(c.low_power);
        assert_eq!(c.device.as_deref(), Some("/dev/dri/renderD128"));
        assert!(describe(&c).contains("low_power"));
    }

    #[test]
    fn vaapi_normal_mode_wins_first() {
        let mut calls = 0;
        let c = with_low_power_retry(vaapi(), |_| {
            calls += 1;
            Ok(())
        })
        .unwrap();
        assert_eq!(calls, 1);
        assert!(!c.low_power);
    }

    #[test]
    fn vaapi_both_modes_fail_reports_both() {
        let err = with_low_power_retry(vaapi(), |c| {
            if c.low_power {
                bail!("lp failed")
            } else {
                bail!("normal failed")
            }
        })
        .unwrap_err();
        let s = format!("{err:#}");
        assert!(
            s.contains("lp failed") && s.contains("normal failed"),
            "{s}"
        );
    }

    #[test]
    fn non_vaapi_is_not_retried() {
        let mut calls = 0;
        let r = with_low_power_retry(software(), |_| {
            calls += 1;
            bail!("nope")
        });
        assert!(r.is_err());
        assert_eq!(calls, 1);
    }
}
