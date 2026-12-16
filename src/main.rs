use std::ffi::CStr;

fn main() -> anyhow::Result<()> {
    ffmpeg_next::init()?;
    // SAFETY: av_version_info returns a pointer to a static NUL-terminated string.
    let version = unsafe { CStr::from_ptr(ffmpeg_next::ffi::av_version_info()) }.to_string_lossy();
    println!("FFmpeg {}", version.trim_start_matches('n'));
    Ok(())
}
