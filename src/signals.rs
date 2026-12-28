//! Prompt exit when Docker asks the container to stop.

use std::mem::MaybeUninit;

/// Exit with code 0 on SIGTERM (`docker stop`) or SIGINT (Ctrl+C).
///
/// The server is process 1 in its container, where the kernel ignores signals
/// that have no handler, so without this `docker stop` waits out its timeout
/// and then kills the process.
///
/// Call it before any other thread starts: threads inherit the blocked
/// signals, which leaves them all to the thread that waits here.
pub fn exit_on_stop() -> anyhow::Result<()> {
    let mut set = MaybeUninit::<libc::sigset_t>::uninit();
    // SAFETY: sigemptyset initialises `set` before anything reads it, and the
    // old mask is not wanted, so its pointer may be null.
    let (set, rc) = unsafe {
        libc::sigemptyset(set.as_mut_ptr());
        libc::sigaddset(set.as_mut_ptr(), libc::SIGTERM);
        libc::sigaddset(set.as_mut_ptr(), libc::SIGINT);
        let set = set.assume_init();
        let rc = libc::pthread_sigmask(libc::SIG_BLOCK, &set, std::ptr::null_mut());
        (set, rc)
    };
    if rc != 0 {
        let e = std::io::Error::from_raw_os_error(rc);
        anyhow::bail!("cannot block the stop signals: {e}");
    }
    std::thread::Builder::new()
        .name("signals".into())
        .spawn(move || {
            let mut signal = 0;
            // SAFETY: `set` is initialised and `signal` is writable.
            let rc = unsafe { libc::sigwait(&set, &mut signal) };
            if rc == 0 {
                log::info!("received signal {signal}; stopping");
            } else {
                let e = std::io::Error::from_raw_os_error(rc);
                log::error!("cannot wait for the stop signals: {e}; stopping");
            }
            // The playlist is left without an end marker, so that players carry
            // on after a restart. `_exit` skips the exit handlers of the GPU
            // libraries, which other threads are still using.
            // SAFETY: `_exit` only ends the process.
            unsafe { libc::_exit(if rc == 0 { 0 } else { 1 }) }
        })?;
    Ok(())
}
