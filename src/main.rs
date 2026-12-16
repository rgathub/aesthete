mod caption;
mod config;
#[allow(dead_code)]
mod encoder;
mod scanner;
#[allow(dead_code)]
mod sink;
#[allow(dead_code)]
mod source;

use std::ffi::CStr;

use config::Config;

fn main() -> anyhow::Result<()> {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).init();
    let config = Config::parse_from(std::env::args_os())?;
    log::info!("config: {config:?}");
    ffmpeg_next::init()?;
    // SAFETY: av_version_info returns a pointer to a static NUL-terminated string.
    let version = unsafe { CStr::from_ptr(ffmpeg_next::ffi::av_version_info()) }.to_string_lossy();
    println!("FFmpeg {}", version.trim_start_matches('n'));
    Ok(())
}
