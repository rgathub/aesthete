//! The single long-lived encoder + `hls` muxer. The sink owns all
//! timestamps: video PTS counts frames in 1/fps, audio PTS counts samples in
//! 1/48000. Callers never set timestamps.

use std::path::Path;

use anyhow::{Context as _, bail};
use ffmpeg::{ChannelLayout, Dictionary, Packet, Rational, codec, encoder, format, frame};
use ffmpeg_next as ffmpeg;

use crate::config::Config;
use crate::encoder::{Chosen, VideoEncoder};

pub const SAMPLE_RATE: u32 = 48_000;
const AAC_FRAME: usize = 1024;

pub struct Sink {
    out: format::context::Output,
    video: VideoEncoder,
    audio: encoder::audio::Encoder,
    v_tb: Rational,
    a_tb: Rational,
    v_pts: i64,
    a_pts: i64,
    gop: i64,
    width: u32,
    height: u32,
    /// Pending planar samples (left, right) not yet a full AAC frame.
    pending: [Vec<f32>; 2],
}

impl Sink {
    /// Open the encoders and the HLS muxer writing `dir/live.m3u8` and
    /// `dir/live<N>.ts`.
    pub fn open(dir: &Path, cfg: &Config, enc: &Chosen) -> anyhow::Result<Sink> {
        ffmpeg::init()?;
        let playlist = dir.join("live.m3u8");
        let mut out = format::output_as(&playlist, "hls")
            .with_context(|| format!("creating HLS output {}", playlist.display()))?;

        let video = VideoEncoder::open(enc, cfg.width, cfg.height, cfg.fps, false)?;
        let v_tb = video.time_base();
        {
            let mut st = out.add_stream(ffmpeg::encoder::find_by_name(enc.name))?;
            st.set_parameters(video.codec_context());
            st.set_time_base(v_tb);
        }

        let aac = ffmpeg::encoder::find(codec::Id::AAC).context("AAC encoder missing")?;
        let mut a = codec::context::Context::new_with_codec(aac)
            .encoder()
            .audio()?;
        a.set_rate(SAMPLE_RATE as i32);
        a.set_channel_layout(ChannelLayout::STEREO);
        a.set_format(format::Sample::F32(format::sample::Type::Planar));
        a.set_bit_rate(128_000);
        a.set_time_base(Rational::new(1, SAMPLE_RATE as i32));
        let audio = a.open_as(aac)?;
        let a_tb = Rational::new(1, SAMPLE_RATE as i32);
        {
            let mut st = out.add_stream(aac)?;
            st.set_parameters(&audio);
            st.set_time_base(a_tb);
        }

        let mut opts = Dictionary::new();
        opts.set("hls_time", "2");
        opts.set("hls_list_size", "6");
        opts.set(
            "hls_flags",
            // discont_start: a restarted process begins its timestamps at 0
            // again while the sequence continues; the discontinuity tag tells
            // players already watching to expect the jump instead of stalling.
            "delete_segments+independent_segments+temp_file+discont_start",
        );
        opts.set("hls_segment_type", "mpegts");
        // Start the media sequence (and segment numbers) at the Unix time in
        // seconds, so a restarted process always continues above the old
        // sequence: with 2 s segments the old run advanced at most one
        // number per 2 s, slower than the clock. Names stay `live<digits>.ts`.
        opts.set("hls_start_number_source", "epoch");
        opts.set(
            "hls_segment_filename",
            &dir.join("live%d.ts").to_string_lossy(),
        );
        out.write_header_with(opts).context("writing HLS header")?;

        Ok(Sink {
            out,
            video,
            audio,
            v_tb,
            a_tb,
            v_pts: 0,
            a_pts: 0,
            gop: cfg.fps as i64 * 2,
            width: cfg.width,
            height: cfg.height,
            pending: [Vec::new(), Vec::new()],
        })
    }

    /// Encode one yuv420p frame of the output size. Every `fps*2`-th frame
    /// is forced to an IDR so each 2 s segment starts with one.
    pub fn write_video(&mut self, f: &frame::Video) -> anyhow::Result<()> {
        if f.format() != format::Pixel::YUV420P
            || (f.width(), f.height()) != (self.width, self.height)
        {
            bail!(
                "sink expects yuv420p {}x{}, got {:?} {}x{}",
                self.width,
                self.height,
                f.format(),
                f.width(),
                f.height()
            );
        }
        let key = self.v_pts % self.gop == 0;
        let pts = self.v_pts;
        self.v_pts += 1;
        let mut pkts = Vec::new();
        self.video.encode(f, pts, key, |p| pkts.push(p))?;
        self.mux_video(pkts)
    }

    /// Queue 48 kHz stereo samples (planar or packed f32); full 1024-sample
    /// AAC frames are encoded as they become available.
    pub fn write_audio(&mut self, f: &frame::Audio) -> anyhow::Result<()> {
        if f.rate() != SAMPLE_RATE || f.channels() != 2 {
            bail!(
                "sink expects 48000 Hz stereo audio, got {} Hz x{}",
                f.rate(),
                f.channels()
            );
        }
        let n = f.samples();
        match f.format() {
            format::Sample::F32(format::sample::Type::Planar) => {
                for (c, buf) in self.pending.iter_mut().enumerate() {
                    buf.extend_from_slice(&f.plane::<f32>(c)[..n]);
                }
            }
            format::Sample::F32(format::sample::Type::Packed) => {
                let d: &[f32] = bytemuck_f32(f.data(0), n * 2);
                for i in 0..n {
                    self.pending[0].push(d[2 * i]);
                    self.pending[1].push(d[2 * i + 1]);
                }
            }
            other => bail!("sink expects f32 audio, got {other:?}"),
        }
        while self.pending[0].len() >= AAC_FRAME {
            self.encode_audio_chunk(AAC_FRAME)?;
        }
        Ok(())
    }

    fn encode_audio_chunk(&mut self, n: usize) -> anyhow::Result<()> {
        let mut af = frame::Audio::new(
            format::Sample::F32(format::sample::Type::Planar),
            n,
            ChannelLayout::STEREO,
        );
        af.set_rate(SAMPLE_RATE);
        for (c, buf) in self.pending.iter_mut().enumerate() {
            let src: Vec<f32> = buf.drain(..n).collect();
            af.plane_mut::<f32>(c)[..n].copy_from_slice(&src);
        }
        af.set_pts(Some(self.a_pts));
        self.a_pts += n as i64;
        self.audio.send_frame(&af)?;
        self.drain_audio()
    }

    fn drain_audio(&mut self) -> anyhow::Result<()> {
        loop {
            let mut p = Packet::empty();
            match self.audio.receive_packet(&mut p) {
                Ok(()) => {
                    if p.duration() <= 0 {
                        p.set_duration(AAC_FRAME as i64); // in 1/48000
                    }
                    p.set_stream(1);
                    p.rescale_ts(self.a_tb, self.out.stream(1).unwrap().time_base());
                    p.write_interleaved(&mut self.out)?;
                }
                Err(ffmpeg::Error::Other {
                    errno: ffmpeg::ffi::EAGAIN,
                })
                | Err(ffmpeg::Error::Eof) => return Ok(()),
                Err(e) => return Err(e.into()),
            }
        }
    }

    fn mux_video(&mut self, pkts: Vec<Packet>) -> anyhow::Result<()> {
        let tb = self.out.stream(0).unwrap().time_base();
        for mut p in pkts {
            p.set_stream(0);
            p.rescale_ts(self.v_tb, tb);
            p.write_interleaved(&mut self.out)?;
        }
        Ok(())
    }

    /// Flush encoders and write the playlist trailer.
    #[allow(dead_code)] // used by tests; the server never stops cleanly
    pub fn finish(mut self) -> anyhow::Result<()> {
        let mut pkts = Vec::new();
        self.video.finish(|p| pkts.push(p))?;
        self.mux_video(pkts)?;
        if !self.pending[0].is_empty() {
            let n = self.pending[0].len();
            self.encode_audio_chunk(n)?;
        }
        self.audio.send_eof()?;
        self.drain_audio()?;
        self.out.write_trailer()?;
        Ok(())
    }
}

fn bytemuck_f32(b: &[u8], n: usize) -> &[f32] {
    assert!(b.len() >= n * 4 && b.as_ptr().align_offset(4) == 0);
    // SAFETY: length and alignment checked above; any bit pattern is a valid f32.
    unsafe { std::slice::from_raw_parts(b.as_ptr() as *const f32, n) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::EncoderChoice;
    use crate::config::test_support::with_env;
    use crate::encoder::{self, grey_frame};

    fn cfg(env: &[(&str, &str)]) -> Config {
        with_env(env, || Config::parse_from(["aesthete"]).unwrap())
    }

    fn silence(n: usize) -> frame::Audio {
        let mut a = frame::Audio::new(
            format::Sample::F32(format::sample::Type::Planar),
            n,
            ChannelLayout::STEREO,
        );
        a.set_rate(SAMPLE_RATE);
        for c in 0..2 {
            a.plane_mut::<f32>(c)[..n].fill(0.0);
        }
        a
    }

    fn run_sink(enc: &Chosen) -> tempfile::TempDir {
        let c = cfg(&[]);
        let dir = tempfile::tempdir().unwrap();
        let mut s = Sink::open(dir.path(), &c, enc).unwrap();
        let f = grey_frame(c.width, c.height);
        for _ in 0..150 {
            s.write_video(&f).unwrap();
            s.write_audio(&silence(1600)).unwrap(); // 48000 / 30
        }
        s.finish().unwrap();
        dir
    }

    fn check_output(dir: &Path) {
        let m3u8 = std::fs::read_to_string(dir.join("live.m3u8")).unwrap();
        let segs: Vec<&str> = m3u8.lines().filter(|l| l.ends_with(".ts")).collect();
        assert!(segs.len() >= 2, "playlist:\n{m3u8}");
        let ictx = format::input(&dir.join(segs[0])).unwrap();
        let mut saw_v = false;
        let mut saw_a = false;
        for st in ictx.streams() {
            let p = st.parameters();
            // SAFETY: reading plain fields of valid codec parameters.
            let (prof, level, w, h, rate, ch) = unsafe {
                let p = &*p.as_ptr();
                (
                    p.profile,
                    p.level,
                    p.width,
                    p.height,
                    p.sample_rate,
                    p.ch_layout.nb_channels,
                )
            };
            match p.id() {
                codec::Id::H264 => {
                    assert_eq!(prof, ffmpeg::ffi::AV_PROFILE_H264_HIGH);
                    assert_eq!(level, 41, "H.264 level");
                    assert_eq!((w, h), (1920, 1080));
                    saw_v = true;
                }
                codec::Id::AAC => {
                    assert_eq!((rate, ch), (48000, 2));
                    saw_a = true;
                }
                other => panic!("unexpected stream {other:?}"),
            }
        }
        assert!(saw_v && saw_a);
        let mut ictx = format::input(&dir.join(segs[0])).unwrap();
        for (st, p) in ictx.packets() {
            assert!(
                p.duration() > 0,
                "stream {} packet without duration",
                st.index()
            );
        }
    }

    #[test]
    fn software_sink_writes_playlist() {
        let c = cfg(&[("ENCODER", "software")]);
        let enc = encoder::choose(&c).unwrap();
        assert_eq!(enc.name, "libopenh264");
        let dir = run_sink(&enc);
        check_output(dir.path());
        let m3u8 = std::fs::read_to_string(dir.path().join("live.m3u8")).unwrap();
        assert!(
            m3u8.contains("#EXT-X-DISCONTINUITY"),
            "a new run is marked as a discontinuity:\n{m3u8}"
        );
    }

    fn media_sequence(dir: &Path) -> u64 {
        let m3u8 = std::fs::read_to_string(dir.join("live.m3u8")).unwrap();
        m3u8.lines()
            .find_map(|l| l.strip_prefix("#EXT-X-MEDIA-SEQUENCE:"))
            .unwrap_or_else(|| panic!("no media sequence:\n{m3u8}"))
            .trim()
            .parse()
            .unwrap()
    }

    #[test]
    fn media_sequence_is_epoch_based_and_grows_across_restarts() {
        let enc = encoder::choose(&cfg(&[("ENCODER", "software")])).unwrap();
        let a = run_sink(&enc);
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let seq_a = media_sequence(a.path());
        assert!(seq_a > 1_600_000_000 && seq_a <= now, "sequence {seq_a}");
        for l in std::fs::read_to_string(a.path().join("live.m3u8"))
            .unwrap()
            .lines()
            .filter(|l| l.ends_with(".ts"))
        {
            let digits = l.strip_prefix("live").and_then(|r| r.strip_suffix(".ts"));
            assert!(
                digits.is_some_and(|d| !d.is_empty() && d.bytes().all(|b| b.is_ascii_digit())),
                "segment name {l}"
            );
        }
        std::thread::sleep(std::time::Duration::from_millis(1100));
        let b = run_sink(&enc);
        let seq_b = media_sequence(b.path());
        assert!(seq_b > seq_a, "{seq_b} <= {seq_a}");
    }

    #[test]
    fn wrong_size_frame_is_rejected() {
        let c = cfg(&[("RESOLUTION", "320x240")]);
        let dir = tempfile::tempdir().unwrap();
        let mut s = Sink::open(
            dir.path(),
            &c,
            &Chosen {
                name: "libopenh264",
                device: None,
                low_power: false,
            },
        )
        .unwrap();
        let err = s.write_video(&grey_frame(64, 64)).unwrap_err().to_string();
        assert!(err.contains("320x240"), "{err}");
    }

    #[test]
    fn choose_falls_back() {
        if Path::new("/dev/dri").exists() || Path::new("/dev/nvidia0").exists() {
            eprintln!("skipping auto half: GPU devices present");
        } else {
            let auto = encoder::choose(&cfg(&[("ENCODER", "auto")])).unwrap();
            assert_eq!(
                auto,
                Chosen {
                    name: "libopenh264",
                    device: None,
                    low_power: false,
                }
            );
        }
        let c = cfg(&[("ENCODER", "vaapi"), ("GPU", "/dev/dri/renderD999")]);
        assert_eq!(c.encoder, EncoderChoice::Vaapi);
        let err = format!("{:#}", encoder::choose(&c).unwrap_err());
        assert!(err.contains("/dev/dri/renderD999"), "{err}");
    }

    #[test]
    #[ignore = "needs a VA-API GPU (run with --ignored on a hardware host)"]
    fn vaapi_sink_works() {
        let enc = encoder::choose(&cfg(&[("ENCODER", "vaapi")])).unwrap();
        check_output(run_sink(&enc).path());
    }

    #[test]
    #[ignore = "needs an NVIDIA GPU (run with --ignored on a hardware host)"]
    fn nvenc_sink_works() {
        let enc = encoder::choose(&cfg(&[("ENCODER", "nvenc")])).unwrap();
        check_output(run_sink(&enc).path());
    }
}
