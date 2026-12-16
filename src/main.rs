mod caption;
mod config;
mod encoder;
mod scanner;
mod server;
mod show;
mod sink;
#[allow(dead_code)]
mod source;

use std::ffi::CStr;
use std::path::PathBuf;

use config::Config;

fn main() -> anyhow::Result<()> {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).init();
    let config = Config::parse_from(std::env::args_os())?;
    log::info!("config: {config:?}");
    ffmpeg_next::init()?;
    // SAFETY: av_version_info returns a pointer to a static NUL-terminated string.
    let version = unsafe { CStr::from_ptr(ffmpeg_next::ffi::av_version_info()) }.to_string_lossy();
    log::info!("FFmpeg {}", version.trim_start_matches('n'));

    let enc = encoder::choose(&config)?;
    let dir = hls_dir()?;
    let sink = sink::Sink::open(&dir, &config, &enc)?;
    server::serve(dir.clone(), config.port)?;
    // Hooks for later tasks: the HTTP server serves `dir`, the watchdog
    // watches its newest segment.
    show::run(config, sink, show::RealClock)
}

/// Create the HLS output directory and return its path.
fn hls_dir() -> anyhow::Result<PathBuf> {
    let dir = PathBuf::from(HLS_DIR);
    std::fs::create_dir_all(&dir)?;
    Ok(dir)
}

const HLS_DIR: &str = "/tmp/hls";
