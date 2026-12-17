//! Where the live segments are stored, and whether there is room.

use std::path::Path;

/// The stream keeps about 7 segments of 1-3 MB; below this, warn.
pub const MIN_FREE: u64 = 32 * 1024 * 1024;

/// Filesystem facts about the segment folder.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Space {
    /// RAM-backed (tmpfs, such as /dev/shm).
    pub in_ram: bool,
    /// Bytes free for an unprivileged user.
    pub free: u64,
}

/// Read the filesystem type and free space of `dir`.
pub fn probe(dir: &Path) -> std::io::Result<Space> {
    use std::os::unix::ffi::OsStrExt;
    let c = std::ffi::CString::new(dir.as_os_str().as_bytes())
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidInput, e))?;
    let mut st: libc::statfs = unsafe { std::mem::zeroed() };
    // SAFETY: `c` is a valid NUL-terminated path and `st` a writable statfs.
    if unsafe { libc::statfs(c.as_ptr(), &mut st) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    const TMPFS_MAGIC: i64 = 0x0102_1994;
    Ok(Space {
        in_ram: st.f_type as i64 == TMPFS_MAGIC,
        free: (st.f_bavail as u64).saturating_mul(st.f_bsize as u64),
    })
}

/// The start-up log line for `space`, and whether it is a warning.
pub fn describe(dir: &Path, space: Space) -> (bool, String) {
    let mb = space.free / (1024 * 1024);
    let place = if space.in_ram { "RAM" } else { "disk" };
    let mut msg = format!("segments: {} ({place}, {mb} MB free)", dir.display());
    let warn = space.free < MIN_FREE;
    if warn {
        msg.push_str(if space.in_ram {
            "; too little room, add --shm-size=128m to the container"
        } else {
            "; too little room for the stream"
        });
    }
    (warn, msg)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dev_shm_is_ram() {
        let s = probe(Path::new("/dev/shm")).unwrap();
        assert!(s.in_ram);
        assert!(s.free > 0);
    }

    #[test]
    fn plain_folder_is_not_ram() {
        let d = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
        assert!(!probe(d.path()).unwrap().in_ram);
    }

    #[test]
    fn describe_reports_place_and_warns_when_small() {
        let dir = Path::new("/dev/shm/hls");
        let (warn, msg) = describe(
            dir,
            Space {
                in_ram: true,
                free: 64 << 20,
            },
        );
        assert!(!warn);
        assert_eq!(msg, "segments: /dev/shm/hls (RAM, 64 MB free)");
        let (warn, msg) = describe(
            dir,
            Space {
                in_ram: true,
                free: 8 << 20,
            },
        );
        assert!(warn);
        assert!(msg.contains("--shm-size"), "{msg}");
        let (warn, msg) = describe(
            Path::new("/tmp/hls"),
            Space {
                in_ram: false,
                free: 1 << 30,
            },
        );
        assert!(!warn);
        assert_eq!(msg, "segments: /tmp/hls (disk, 1024 MB free)");
    }
}
