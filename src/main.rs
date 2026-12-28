mod caption;
mod config;
mod encoder;
mod exif;
mod scanner;
mod server;
mod show;
mod signals;
mod sink;
mod source;
mod storage;
mod watchdog;

use std::ffi::CStr;
use std::path::{Path, PathBuf};
use std::time::Duration;

use config::Config;

fn main() -> anyhow::Result<()> {
    // Docker HEALTHCHECK probe: healthy while the playlist is being rewritten.
    if std::env::args_os()
        .nth(1)
        .is_some_and(|a| a == "--healthcheck")
    {
        let dir = config::healthcheck_dir(Path::new(config::HLS_DIR_NOTE));
        let fresh = watchdog::is_fresh(&dir.join("live.m3u8"), STALE_AFTER);
        std::process::exit(if fresh { 0 } else { 1 });
    }
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).init();
    signals::exit_on_stop()?;
    let config = Config::parse_from(std::env::args_os())?;
    log::info!("config: {config:?}");
    ffmpeg_next::init()?;
    // libav is chatty at INFO (a line per segment); keep warnings and errors.
    ffmpeg_next::util::log::set_level(ffmpeg_next::util::log::Level::Warning);
    // SAFETY: av_version_info returns a pointer to a static NUL-terminated string.
    let version = unsafe { CStr::from_ptr(ffmpeg_next::ffi::av_version_info()) }.to_string_lossy();
    log::info!("FFmpeg {}", version.trim_start_matches('n'));

    let enc = encoder::choose(&config)?;
    let dir = hls_dir(&config.hls_dir)?;
    if let Err(e) = std::fs::write(config::HLS_DIR_NOTE, dir.to_string_lossy().as_bytes()) {
        log::warn!("cannot note the segment folder for the healthcheck: {e}");
    }
    let sink = sink::Sink::open(&dir, &config, &enc)?;
    let password = config.password.as_ref().map(|p| p.as_str().to_string());
    server::serve(dir.clone(), config.port, password)?;
    watchdog::spawn(dir, STALE_AFTER);
    show::run(config, sink, show::RealClock)
}

/// Create the HLS output directory, log where it lives, and return its path.
fn hls_dir(dir: &Path) -> anyhow::Result<PathBuf> {
    std::fs::create_dir_all(dir)
        .map_err(|e| anyhow::anyhow!("creating segment folder {}: {e}", dir.display()))?;
    match storage::probe(dir) {
        Ok(space) => match storage::describe(dir, space) {
            (true, msg) => log::warn!("{msg}"),
            (false, msg) => log::info!("{msg}"),
        },
        Err(e) => log::warn!(
            "segments: {} (could not check free space: {e})",
            dir.display()
        ),
    }
    Ok(dir.to_path_buf())
}

/// No new segment (watchdog) or playlist update (healthcheck) for this long
/// means the stream is stuck.
const STALE_AFTER: Duration = Duration::from_secs(30);
