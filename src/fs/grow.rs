//! A mounted filesystem grown to its device, online (#655).
//!
//! A volume grown through its object (`spec.sizeBytes`) is a bigger device;
//! the filesystem on it is grown by whoever mounts it. When the engine can
//! see the mount (in any mount namespace, reached through `/proc/<pid>/root`,
//! #690), it grows an ext4 itself, as `resize2fs` does on a mounted one: the kernel's
//! `EXT4_IOC_RESIZE_FS` with the new block count. Anything else is said, and
//! left to the service that mounts it (an XFS: `xfs_growfs`).

/// `_IOW('f', 16, __u64)`.
#[cfg(target_os = "linux")]
const EXT4_IOC_RESIZE_FS: libc::c_ulong = 0x4008_6610;

/// The new block count for `bytes` of device at `block` bytes a block.
pub fn blocks_for(bytes: u64, block: u64) -> u64 {
    bytes.checked_div(block).unwrap_or(0)
}

/// What a filesystem's `f_type` says it is (`statfs(2)`'s magic numbers).
pub fn kind_of_magic(magic: u64) -> &'static str {
    match magic {
        0xEF53 => "ext4",
        0x5846_5342 => "xfs",
        0x9123_683E => "btrfs",
        0x0102_1994 => "tmpfs",
        _ => "another filesystem",
    }
}

/// What a mounted filesystem is, and how much of its device it takes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Extent {
    pub kind: &'static str,
    /// The device's bytes it spans, its own metadata included (which `statfs`
    /// leaves out).
    pub bytes: u64,
}

/// An ext4's length on its device, from its superblock (the 1024 bytes at
/// 1024): blocks (`s_blocks_count_lo`, and `_hi` with the 64bit feature) of
/// `1024 << s_log_block_size`.
pub fn ext4_bytes(sb: &[u8; 1024]) -> Option<u64> {
    let u32_at = |o: usize| u32::from_le_bytes([sb[o], sb[o + 1], sb[o + 2], sb[o + 3]]);
    if u16::from_le_bytes([sb[0x38], sb[0x39]]) != 0xEF53 || u32_at(0x18) > 6 {
        return None;
    }
    let hi = if u32_at(0x60) & 0x80 != 0 { u64::from(u32_at(0x150)) << 32 } else { 0 };
    (hi | u64::from(u32_at(0x4))).checked_mul(1024 << u32_at(0x18))
}

/// The filesystem mounted at `reach`, on `device`. An ext4's superblock is
/// read through the page cache it keeps it in, so a resize a moment ago is
/// seen; an XFS is asked (`XFS_IOC_FSGEOMETRY_V1`). Blocking.
#[cfg(target_os = "linux")]
pub fn extent_of(reach: &str, device: &str) -> Option<Extent> {
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::FileExt;
    /// `_IOR('X', 100, struct xfs_fsop_geom_v1)`.
    const XFS_IOC_FSGEOMETRY_V1: libc::c_ulong = 0x8070_5864;
    let dir = std::fs::File::open(reach).ok()?;
    // SAFETY: statfs fills the struct it is given.
    let mut fs: libc::statfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstatfs(dir.as_raw_fd(), &mut fs) } != 0 {
        return None;
    }
    let kind = kind_of_magic(fs.f_type as u64);
    let known = match kind {
        "ext4" => {
            let mut sb = [0u8; 1024];
            std::fs::File::open(device).and_then(|d| d.read_exact_at(&mut sb, 1024)).ok().and_then(|()| ext4_bytes(&sb))
        }
        "xfs" => {
            // blocksize first, datablocks after eight u32s.
            let mut g = [0u64; 14];
            // SAFETY: the ioctl fills the 112 bytes of a v1 geometry.
            (unsafe { libc::ioctl(dir.as_raw_fd(), XFS_IOC_FSGEOMETRY_V1 as _, g.as_mut_ptr()) } == 0)
                .then(|| u64::from(g[0] as u32) * g[4])
        }
        _ => None,
    };
    let said = fs.f_blocks as u64 * fs.f_bsize as u64;
    Some(Extent { kind, bytes: known.unwrap_or(said) })
}

#[cfg(not(target_os = "linux"))]
pub fn extent_of(_reach: &str, _device: &str) -> Option<Extent> {
    None
}

/// Grow the ext4 mounted at `mountpoint` (as its namespace shows it) to
/// `device_bytes`, opened through `reach` (#690: `/proc/<pid>/root` and the
/// mount point, so a mount in a service's own namespace is the one grown,
/// never a path that means something else here). Said in words.
#[cfg(target_os = "linux")]
pub fn grow_mounted(reach: &str, mountpoint: &str, device_bytes: u64) -> Result<String, String> {
    use std::os::fd::AsRawFd;
    let dir = std::fs::File::open(reach).map_err(|e| format!("{mountpoint}: {e}"))?;
    // SAFETY: statfs fills the struct it is given.
    let mut fs: libc::statfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstatfs(dir.as_raw_fd(), &mut fs) } != 0 {
        return Err(format!("{mountpoint}: statfs: {}", std::io::Error::last_os_error()));
    }
    let kind = kind_of_magic(fs.f_type as u64);
    if kind != "ext4" {
        return Err(format!("{kind} at {mountpoint}: grown by the service that mounts it (an XFS: xfs_growfs {mountpoint})"));
    }
    // SAFETY: statvfs fills the struct it is given.
    let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstatvfs(dir.as_raw_fd(), &mut st) } != 0 {
        return Err(format!("{mountpoint}: statvfs: {}", std::io::Error::last_os_error()));
    }
    let block = st.f_bsize as u64;
    let before = st.f_blocks as u64;
    let want = blocks_for(device_bytes, block);
    if want <= before {
        return Ok(format!("ext4 at {mountpoint} already {before} blocks of {block}"));
    }
    let n: u64 = want;
    // SAFETY: the ioctl reads one u64.
    if unsafe { libc::ioctl(dir.as_raw_fd(), EXT4_IOC_RESIZE_FS as _, &n) } != 0 {
        return Err(format!("ext4 at {mountpoint}: EXT4_IOC_RESIZE_FS to {want} blocks: {}", std::io::Error::last_os_error()));
    }
    Ok(format!("ext4 at {mountpoint} grown online from {before} to {want} blocks of {block}"))
}

#[cfg(not(target_os = "linux"))]
pub fn grow_mounted(_reach: &str, mountpoint: &str, _device_bytes: u64) -> Result<String, String> {
    Err(format!("{mountpoint}: grown by the service that mounts it"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_filesystem_told_by_its_magic() {
        assert_eq!(kind_of_magic(0xEF53), "ext4");
        assert_eq!(kind_of_magic(0x5846_5342), "xfs");
        assert_eq!(kind_of_magic(7), "another filesystem");
        assert_eq!(blocks_for(4 << 30, 4096), 1 << 20);
        assert_eq!(blocks_for(1, 0), 0);
    }

    #[test]
    fn an_ext4s_length_is_its_superblocks() {
        let mut sb = [0u8; 1024];
        assert_eq!(ext4_bytes(&sb), None, "no magic");
        sb[0x38..0x3a].copy_from_slice(&0xEF53u16.to_le_bytes());
        sb[0x18..0x1c].copy_from_slice(&2u32.to_le_bytes());
        sb[0x4..0x8].copy_from_slice(&131_072u32.to_le_bytes());
        sb[0x150..0x154].copy_from_slice(&1u32.to_le_bytes());
        assert_eq!(ext4_bytes(&sb), Some(512 << 20), "the high half only with the 64bit feature");
        sb[0x60..0x64].copy_from_slice(&0x80u32.to_le_bytes());
        assert_eq!(ext4_bytes(&sb), Some((512 << 20) + (16 << 40)));
        sb[0x18] = 60;
        assert_eq!(ext4_bytes(&sb), None, "no such block size");
    }
}
