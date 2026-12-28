use std::path::PathBuf;
use std::time::Duration;

use clap::{Parser, ValueEnum};

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
#[value(rename_all = "lower")]
pub enum SortMode {
    Name,
    Mtime,
    None,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
#[value(rename_all = "lower")]
pub enum EncoderChoice {
    Auto,
    Vaapi,
    Nvenc,
    Software,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Config {
    pub media: PathBuf,
    pub delay: Duration,
    pub shuffle: bool,
    pub recursive: bool,
    pub sort: SortMode,
    pub encoder: EncoderChoice,
    pub gpu: Option<String>,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub caption: Option<String>,
    pub port: u16,
    pub hls_dir: PathBuf,
    pub mute: bool,
    pub password: Option<Password>,
}

/// The show's password. It is part of the stream's address, so it may hold
/// only characters that need no escaping there. Its `Debug` form hides it:
/// the settings are logged at start-up.
#[derive(Clone, PartialEq, Eq)]
pub struct Password(String);

impl Password {
    const MIN: usize = 8;
    const MAX: usize = 128;

    /// The error never repeats the value, as it ends up in the log.
    fn new(s: String) -> anyhow::Result<Self> {
        let allowed = |b: u8| b.is_ascii_alphanumeric() || b == b'_' || b == b'-';
        anyhow::ensure!(
            (Self::MIN..=Self::MAX).contains(&s.len()) && s.bytes().all(allowed),
            "--password must be {} to {} characters, using only A-Z, a-z, 0-9, '_' and '-'",
            Self::MIN,
            Self::MAX
        );
        Ok(Self(s))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Debug for Password {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("<hidden>")
    }
}

/// Where live segments go unless `HLS_DIR` says otherwise: Docker's
/// RAM-backed `/dev/shm`, present in every container.
pub const DEFAULT_HLS_DIR: &str = "/dev/shm/hls";

/// Where the running server notes its real segment folder, so the
/// `--healthcheck` probe (started by Docker without the server's flags)
/// checks the right place even when `--hls-dir` was used.
pub const HLS_DIR_NOTE: &str = "/tmp/aesthete-hls-dir";

/// The folder the healthcheck should watch: the running server's note if
/// there is one, else `HLS_DIR`, else the default.
pub fn healthcheck_dir(note: &std::path::Path) -> PathBuf {
    std::fs::read_to_string(note)
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(hls_dir_from_env)
}

pub fn hls_dir_from_env() -> PathBuf {
    std::env::var_os("HLS_DIR")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(DEFAULT_HLS_DIR))
}

/// Raw command-line / environment form; validated into [`Config`].
#[derive(Parser, Debug)]
#[command(name = "aesthete", version, about = "Headless HLS slideshow server")]
struct Args {
    /// Folder of pictures and videos to show
    #[arg(long, env = "MEDIA", default_value = "/media")]
    media: PathBuf,
    /// Seconds each picture is shown (at least 1)
    #[arg(long, env = "DELAY", default_value_t = 10, value_parser = clap::value_parser!(u64).range(1..))]
    delay: u64,
    /// Shuffle the show order (0 or 1)
    #[arg(long, env = "SHUFFLE", default_value = "0", action = clap::ArgAction::Set, value_parser = parse_bool)]
    shuffle: bool,
    /// Scan sub-folders (0 or 1)
    #[arg(long, env = "RECURSIVE", default_value = "1", action = clap::ArgAction::Set, value_parser = parse_bool)]
    recursive: bool,
    /// Order when not shuffling
    #[arg(long, env = "SORT", value_enum, default_value = "name")]
    sort: SortMode,
    /// Video encoder
    #[arg(long, env = "ENCODER", value_enum, default_value = "auto")]
    encoder: EncoderChoice,
    /// GPU to use (index or device path)
    #[arg(long, env = "GPU")]
    gpu: Option<String>,
    /// Output size, WIDTHxHEIGHT (both even)
    #[arg(long, env = "RESOLUTION", default_value = "1920x1080", value_parser = parse_resolution)]
    resolution: (u32, u32),
    /// Output frame rate
    #[arg(long, env = "FPS", default_value_t = 30, value_parser = clap::value_parser!(u32).range(1..=240))]
    fps: u32,
    /// Caption template (%f %n %u %l %w %h %%)
    #[arg(long, env = "CAPTION")]
    caption: Option<String>,
    /// HTTP port
    #[arg(long, env = "PORT", default_value_t = 8080, value_parser = clap::value_parser!(u16).range(1..))]
    port: u16,
    /// Folder for the live segments (default: RAM, /dev/shm/hls)
    #[arg(long, env = "HLS_DIR", default_value = DEFAULT_HLS_DIR)]
    hls_dir: PathBuf,
    /// Replace all sound with silence (0 or 1); the stream keeps its audio track
    #[arg(long, env = "MUTE", default_value = "0", action = clap::ArgAction::Set, value_parser = parse_bool)]
    mute: bool,
    /// Serve the show only under /<password>/ (8 to 128 of A-Z a-z 0-9 _ -)
    // Checked in `Config::parse_from`: clap's own errors would print the value.
    #[arg(
        long,
        env = "PASSWORD",
        hide_env_values = true,
        allow_hyphen_values = true
    )]
    password: Option<String>,
}

fn parse_bool(s: &str) -> Result<bool, String> {
    match s.to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Ok(true),
        "0" | "false" | "no" | "off" | "" => Ok(false),
        _ => Err(format!("expected 0 or 1, got '{s}'")),
    }
}

fn parse_resolution(s: &str) -> Result<(u32, u32), String> {
    let bad = || format!("expected WIDTHxHEIGHT such as 1920x1080, got '{s}'");
    let (w, h) = s.split_once(['x', 'X']).ok_or_else(bad)?;
    let w: u32 = w.parse().map_err(|_| bad())?;
    let h: u32 = h.parse().map_err(|_| bad())?;
    if w == 0 || h == 0 {
        return Err(bad());
    }
    if !w.is_multiple_of(2) || !h.is_multiple_of(2) {
        return Err(format!(
            "width and height must be even for yuv420p, got {w}x{h}"
        ));
    }
    Ok((w, h))
}

impl Config {
    pub fn parse_from<I>(args: I) -> anyhow::Result<Config>
    where
        I: IntoIterator,
        I::Item: Into<std::ffi::OsString> + Clone,
    {
        let a = Args::try_parse_from(args).map_err(|e| {
            use clap::error::ErrorKind::{DisplayHelp, DisplayVersion};
            if matches!(e.kind(), DisplayHelp | DisplayVersion) {
                e.exit(); // prints to stdout, exit code 0
            }
            anyhow::anyhow!("{}", e.render())
        })?;
        Ok(Config {
            media: a.media,
            delay: Duration::from_secs(a.delay),
            shuffle: a.shuffle,
            recursive: a.recursive,
            sort: a.sort,
            encoder: a.encoder,
            gpu: a.gpu.filter(|g| !g.is_empty()),
            width: a.resolution.0,
            height: a.resolution.1,
            fps: a.fps,
            caption: a.caption.filter(|c| !c.is_empty()),
            port: a.port,
            hls_dir: a.hls_dir,
            mute: a.mute,
            password: a
                .password
                .filter(|p| !p.is_empty())
                .map(Password::new)
                .transpose()?,
        })
    }
}

/// Test support shared by every module whose tests touch the process
/// environment or call [`Config::parse_from`] (which reads env vars).
#[cfg(test)]
pub(crate) mod test_support {
    use std::sync::{Mutex, MutexGuard};

    static ENV_LOCK: Mutex<()> = Mutex::new(());
    const VARS: [&str; 14] = [
        "MEDIA",
        "DELAY",
        "SHUFFLE",
        "RECURSIVE",
        "SORT",
        "ENCODER",
        "GPU",
        "RESOLUTION",
        "FPS",
        "CAPTION",
        "PORT",
        "HLS_DIR",
        "MUTE",
        "PASSWORD",
    ];

    /// Holds the global env lock and clears all aesthete variables on entry
    /// and exit (also when the test panics).
    struct EnvGuard(#[allow(dead_code)] MutexGuard<'static, ()>);

    fn clear() {
        // SAFETY: only called while ENV_LOCK is held.
        unsafe {
            for v in VARS {
                std::env::remove_var(v);
            }
        }
    }

    impl EnvGuard {
        fn take() -> Self {
            let g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            clear();
            EnvGuard(g)
        }
    }

    impl Drop for EnvGuard {
        fn drop(&mut self) {
            clear();
        }
    }

    /// Run `f` with exactly the given aesthete env vars set (all others
    /// cleared), serialised against every other caller.
    pub(crate) fn with_env<T>(set: &[(&str, &str)], f: impl FnOnce() -> T) -> T {
        let _g = EnvGuard::take();
        // SAFETY: serialised by ENV_LOCK, held by `_g`.
        unsafe {
            for (k, v) in set {
                std::env::set_var(k, v);
            }
        }
        f()
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::with_env;
    use super::*;

    fn parse(args: &[&str]) -> anyhow::Result<Config> {
        let mut v = vec!["aesthete"];
        v.extend_from_slice(args);
        Config::parse_from(v)
    }

    #[test]
    fn defaults_match_global_constraints() {
        let c = with_env(&[], || parse(&[]).unwrap());
        assert_eq!(c.media, PathBuf::from("/media"));
        assert_eq!(c.delay, Duration::from_secs(10));
        assert!(!c.shuffle);
        assert!(c.recursive);
        assert_eq!(c.sort, SortMode::Name);
        assert_eq!(c.encoder, EncoderChoice::Auto);
        assert_eq!(c.gpu, None);
        assert_eq!((c.width, c.height), (1920, 1080));
        assert_eq!(c.hls_dir, PathBuf::from("/dev/shm/hls"));
        assert!(!c.mute);
        assert_eq!(c.fps, 30);
        assert_eq!(c.caption, None);
        assert_eq!(c.port, 8080);
        assert_eq!(c.password, None);
    }

    #[test]
    fn resolution_flag() {
        let c = with_env(&[], || parse(&["--resolution", "1280x720"]).unwrap());
        assert_eq!((c.width, c.height), (1280, 720));
    }

    #[test]
    fn bad_resolution_env_names_the_flag() {
        let e = with_env(&[("RESOLUTION", "4k")], || parse(&[]).unwrap_err());
        assert!(e.to_string().contains("--resolution"), "{e}");
    }

    #[test]
    fn odd_width_rejected() {
        let e = with_env(&[], || parse(&["--resolution", "1281x720"]).unwrap_err());
        assert!(e.to_string().contains("even"), "{e}");
    }

    #[test]
    fn odd_height_rejected() {
        assert!(with_env(&[], || parse(&["--resolution", "1280x721"])).is_err());
    }

    #[test]
    fn zero_delay_rejected() {
        let e = with_env(&[("DELAY", "0")], || parse(&[]).unwrap_err());
        assert!(e.to_string().contains("--delay"), "{e}");
    }

    #[test]
    fn shuffle_env() {
        let c = with_env(&[("SHUFFLE", "1")], || parse(&[]).unwrap());
        assert!(c.shuffle);
    }

    #[test]
    fn recursive_off_and_enums_from_flags() {
        let c = with_env(&[], || {
            parse(&[
                "--recursive",
                "0",
                "--sort",
                "mtime",
                "--encoder",
                "nvenc",
                "--gpu",
                "1",
                "--caption",
                "%n",
                "--port",
                "9000",
                "--fps",
                "25",
                "--media",
                "/x",
                "--delay",
                "3",
            ])
            .unwrap()
        });
        assert!(!c.recursive);
        assert_eq!(c.sort, SortMode::Mtime);
        assert_eq!(c.encoder, EncoderChoice::Nvenc);
        assert_eq!(c.gpu.as_deref(), Some("1"));
        assert_eq!(c.caption.as_deref(), Some("%n"));
        assert_eq!((c.port, c.fps, c.delay), (9000, 25, Duration::from_secs(3)));
        assert_eq!(c.media, PathBuf::from("/x"));
    }

    #[test]
    fn invalid_choices_rejected() {
        assert!(with_env(&[], || parse(&["--sort", "random"])).is_err());
        assert!(with_env(&[], || parse(&["--encoder", "x264"])).is_err());
        assert!(with_env(&[], || parse(&["--fps", "0"])).is_err());
    }

    #[test]
    fn mute_from_env_or_flag() {
        assert!(with_env(&[("MUTE", "1")], || parse(&[]).unwrap()).mute);
        assert!(with_env(&[], || parse(&["--mute", "1"]).unwrap()).mute);
        assert!(with_env(&[("MUTE", "2")], || parse(&[])).is_err());
    }

    #[test]
    fn password_from_env_or_flag() {
        let get = |c: Config| c.password.map(|p| p.as_str().to_string());
        let c = with_env(&[("PASSWORD", "Living_room-1")], || parse(&[]).unwrap());
        assert_eq!(get(c).as_deref(), Some("Living_room-1"));
        let c = with_env(&[], || parse(&["--password", "12345678"]).unwrap());
        assert_eq!(get(c).as_deref(), Some("12345678"));
        let c = with_env(&[("PASSWORD", "")], || parse(&[]).unwrap());
        assert_eq!(get(c), None, "empty means unset");
    }

    #[test]
    fn bad_password_rejected_without_repeating_it() {
        let long = "a".repeat(129);
        for p in [
            "short",
            "has space",
            "with/slash",
            "pässword1",
            "dots.dots",
            &long,
        ] {
            let e = with_env(&[("PASSWORD", p)], || parse(&[]).unwrap_err());
            let e = format!("{e:?}");
            assert!(e.contains("--password") && !e.contains(p), "{e}");
        }
    }

    #[test]
    fn password_flag_may_start_with_hyphens() {
        // Otherwise clap takes it for an unknown option and prints it.
        for p in ["-Secret123", "--Secret123"] {
            let c = with_env(&[], || parse(&["--password", p]).unwrap());
            assert_eq!(c.password.unwrap().as_str(), p);
        }
    }

    #[test]
    fn password_hidden_in_the_logged_config() {
        let c = with_env(&[("PASSWORD", "Living_room-1")], || parse(&[]).unwrap());
        let logged = format!("{c:?}");
        assert!(logged.contains("password: Some(<hidden>)"), "{logged}");
        assert!(!logged.contains("Living_room-1"), "{logged}");
    }

    #[test]
    fn hls_dir_from_env_or_flag() {
        let c = with_env(&[("HLS_DIR", "/tmp/hls")], || parse(&[]).unwrap());
        assert_eq!(c.hls_dir, PathBuf::from("/tmp/hls"));
        let c = with_env(&[], || parse(&["--hls-dir", "/data/hls"]).unwrap());
        assert_eq!(c.hls_dir, PathBuf::from("/data/hls"));
    }

    #[test]
    fn healthcheck_prefers_the_servers_note() {
        let d = tempfile::tempdir().unwrap();
        let note = d.path().join("note");
        with_env(&[("HLS_DIR", "/tmp/hls")], || {
            assert_eq!(
                healthcheck_dir(&note),
                PathBuf::from("/tmp/hls"),
                "no note: env"
            );
            std::fs::write(&note, "/data/hls\n").unwrap();
            assert_eq!(
                healthcheck_dir(&note),
                PathBuf::from("/data/hls"),
                "note wins"
            );
        });
    }

    #[test]
    fn healthcheck_dir_follows_env() {
        with_env(&[], || {
            assert_eq!(hls_dir_from_env(), PathBuf::from("/dev/shm/hls"))
        });
        with_env(&[("HLS_DIR", "")], || {
            assert_eq!(hls_dir_from_env(), PathBuf::from("/dev/shm/hls"))
        });
        with_env(&[("HLS_DIR", "/tmp/hls")], || {
            assert_eq!(hls_dir_from_env(), PathBuf::from("/tmp/hls"))
        });
    }

    #[test]
    fn bool_spellings() {
        for s in ["1", "true", "TRUE", "Yes", "on"] {
            assert_eq!(parse_bool(s), Ok(true), "{s}");
        }
        for s in ["0", "false", "No", "OFF", ""] {
            assert_eq!(parse_bool(s), Ok(false), "{s}");
        }
        for s in ["2", "y", "n", "enable", " 1"] {
            assert!(parse_bool(s).is_err(), "{s}");
        }
    }

    #[test]
    fn fps_must_be_1_to_240() {
        assert!(with_env(&[], || parse(&["--fps", "0"])).is_err());
        assert!(with_env(&[], || parse(&["--fps", "241"])).is_err());
        assert_eq!(with_env(&[], || parse(&["--fps", "1"]).unwrap()).fps, 1);
        assert_eq!(with_env(&[], || parse(&["--fps", "240"]).unwrap()).fps, 240);
        assert!(with_env(&[("FPS", "241")], || parse(&[])).is_err());
    }
}
