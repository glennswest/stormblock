//! A mounted filesystem held still while its volume is snapshotted (#877).
//!
//! What a container wrote is in the kernel's page cache until it is written
//! out, so a snapshot of the volume alone misses it. `FIFREEZE` writes it all
//! out, empties the journal and holds new writes until `FITHAW`. A kernel
//! without it gets `syncfs`: everything written before the call is in the
//! snapshot, and the journal is replayed there.

/// `_IOWR('X', 119, int)` and `_IOWR('X', 120, int)`.
#[cfg(target_os = "linux")]
const FIFREEZE: libc::c_ulong = 0xC004_5877;
#[cfg(target_os = "linux")]
const FITHAW: libc::c_ulong = 0xC004_5878;

/// How a mounted filesystem was held for its snapshot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Held {
    Frozen,
    Synced,
}

/// A frozen filesystem, let go when dropped.
#[derive(Debug)]
pub struct Still {
    #[cfg(target_os = "linux")]
    dir: std::fs::File,
    pub held: Held,
}

/// Freeze the filesystem `path` is on, or write it out where the kernel
/// cannot freeze. Blocks until its dirty pages are written: never on a
/// runtime thread, the volume under it is served by this process.
#[cfg(target_os = "linux")]
pub fn still(path: &str) -> Result<Still, String> {
    use std::os::fd::AsRawFd;
    let dir = std::fs::File::open(path).map_err(|e| format!("{path}: {e}"))?;
    let zero: libc::c_int = 0;
    // SAFETY: both ioctls take an int they do not use.
    if unsafe { libc::ioctl(dir.as_raw_fd(), FIFREEZE as _, &zero) } == 0 {
        return Ok(Still { dir, held: Held::Frozen });
    }
    let e = std::io::Error::last_os_error();
    if !matches!(e.raw_os_error(), Some(libc::ENOTTY | libc::EOPNOTSUPP | libc::ENOSYS | libc::EINVAL)) {
        return Err(format!("{path}: FIFREEZE: {e}"));
    }
    // SAFETY: a descriptor this function holds.
    if unsafe { libc::syncfs(dir.as_raw_fd()) } != 0 {
        return Err(format!("{path}: syncfs: {}", std::io::Error::last_os_error()));
    }
    Ok(Still { dir, held: Held::Synced })
}

#[cfg(not(target_os = "linux"))]
pub fn still(path: &str) -> Result<Still, String> {
    Err(format!("{path}: a mounted filesystem is frozen on Linux only"))
}

#[cfg(target_os = "linux")]
impl Drop for Still {
    fn drop(&mut self) {
        use std::os::fd::AsRawFd;
        if self.held != Held::Frozen {
            return;
        }
        let zero: libc::c_int = 0;
        // SAFETY: as FIFREEZE.
        if unsafe { libc::ioctl(self.dir.as_raw_fd(), FITHAW as _, &zero) } != 0 {
            tracing::error!("a filesystem frozen for a snapshot did not thaw: {}", std::io::Error::last_os_error());
        }
    }
}
