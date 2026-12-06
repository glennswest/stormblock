//! The serving engine's code is never read from a volume it serves (#805).
//!
//! On a stormcos node, `adopt-ublk` is started from the node's root, and that
//! root is a ublk volume this same engine serves. `mlockall` (adopt's first
//! step) keeps the pages it has resident, but it does not stop the kernel
//! from reading the file again: pvetest1 (14.16, 2026-12-06 05:04Z) had two
//! engine workers in D state in `filemap_fault`, waiting on a page-cache folio
//! whose read was queued on `/dev/ublkb2`, a volume this engine serves. One of
//! them was running an export delete that held the extent map, the slab
//! registry and the volume manager. The ublk read needed the extent map, so
//! nothing moved again: 1669 reads unanswered, the API and the apiserver
//! gone, 39+ minutes until a power cut. (Collapsing read-only file text into a
//! huge page re-reads a file's pages under a locked folio, for example.)
//!
//! So a serving engine runs from memory no volume backs. Before the tokio
//! runtime starts (one thread), [`exec_from_memory`] copies the binary into
//! a sealed memfd and re-executes itself from it, with the same arguments and
//! the same pid, so its supervisor sees no change. A memfd is shmem: its
//! pages are faulted from RAM, never from a block device. The binary is
//! static (musl), so nothing else is mapped from a file. After the start,
//! [`report`] says where the code runs from, and names any file mapping still
//! on a ublk device.
//!
//! Best effort: if the copy or the exec fails, the engine runs from its file
//! as before and says why. `STORMBLOCK_EXEC_FROM_FILE=1` keeps the file.

use std::sync::OnceLock;

/// In the re-executed engine's environment only (taken out again before
/// anything starts, so no child inherits it): the path it was copied from.
const ENV_FROM: &str = "STORMBLOCK_EXE_FROM";
/// The bytes copied.
const ENV_BYTES: &str = "STORMBLOCK_EXE_BYTES";
/// `1`: run from the file, as before #805.
pub const ENV_OPT_OUT: &str = "STORMBLOCK_EXEC_FROM_FILE";

/// Whether these arguments start a serving engine: `adopt-ublk` or
/// `boot-local` (a node's), or no subcommand at all (the daemon; its
/// arguments are all flags).
pub fn serves(args: &[String]) -> bool {
    let rest = args.get(1..).unwrap_or(&[]);
    if rest.iter().any(|a| a == "adopt-ublk" || a == "boot-local") {
        return true;
    }
    match rest.first() {
        None => true,
        // `--help`/`--version` print and leave.
        Some(a) if a == "-h" || a == "--help" || a == "-V" || a == "--version" => false,
        Some(a) => a.starts_with('-') && !rest.iter().any(|a| !a.starts_with('-') && is_subcommand_word(a)),
    }
}

/// A word clap would take as a subcommand after the daemon's flags: plain
/// lowercase with dashes (a flag's value is a path, an address, a number).
fn is_subcommand_word(a: &str) -> bool {
    !a.is_empty() && a.chars().all(|c| c.is_ascii_lowercase() || c == '-') && !a.starts_with('-') && a.len() > 2
}

/// Where the code runs from, as said once the engine is up.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Image {
    /// A sealed memfd copied from `from` (`bytes`).
    Memory { from: String, bytes: u64 },
    /// Already on memory-backed storage (tmpfs, ramfs: the initramfs).
    InMemoryFs { path: String },
    /// Its file, and why.
    File { path: String, why: String },
}

impl Image {
    /// Short form for health: `memory`, `memory-fs` or `file`.
    pub fn kind(&self) -> &'static str {
        match self {
            Image::Memory { .. } => "memory",
            Image::InMemoryFs { .. } => "memory-fs",
            Image::File { .. } => "file",
        }
    }
}

static IMAGE: OnceLock<Image> = OnceLock::new();

/// What [`report`] found, for health: `None` in a tool, or before it ran.
pub fn image() -> Option<&'static Image> {
    IMAGE.get()
}

#[cfg(target_os = "linux")]
fn on_memory_fs(path: &str) -> bool {
    const TMPFS_MAGIC: i64 = 0x0102_1994;
    const RAMFS_MAGIC: i64 = 0x8584_58f6_u32 as i64;
    let Ok(c) = std::ffi::CString::new(path) else { return false };
    // SAFETY: a zeroed statfs is a valid out-parameter; the path is a C string.
    let mut st: libc::statfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statfs(c.as_ptr(), &mut st) } != 0 {
        return false;
    }
    // Its type differs by libc and target.
    #[allow(clippy::unnecessary_cast)]
    let t = st.f_type as i64;
    t == TMPFS_MAGIC || t == RAMFS_MAGIC
}

/// Re-execute this process from a sealed memfd copy of its binary, when it
/// starts a serving engine from a file. Call first thing in `main`, before
/// any thread exists. Returns only when it does not re-execute (a tool, the
/// opt-out, already in memory, or a failure, which is said by [`report`]).
pub fn exec_from_memory() {
    #[cfg(target_os = "linux")]
    {
        // The re-executed engine: what it was copied from, and the variables
        // out of the environment before any thread or child exists.
        if let Some(from) = std::env::var_os(ENV_FROM) {
            let bytes = std::env::var(ENV_BYTES).ok().and_then(|b| b.parse().ok()).unwrap_or(0);
            // First in `main`, with one thread: nothing reads the
            // environment concurrently.
            std::env::remove_var(ENV_FROM);
            std::env::remove_var(ENV_BYTES);
            let _ = IMAGE.set(Image::Memory { from: from.to_string_lossy().into_owned(), bytes });
            return;
        }
        let args: Vec<String> = std::env::args().collect();
        if !serves(&args) {
            return;
        }
        let Ok(exe) = std::fs::read_link("/proc/self/exe") else { return };
        let path = exe.to_string_lossy().into_owned();
        if path.starts_with("/memfd:") || on_memory_fs("/proc/self/exe") {
            let _ = IMAGE.set(Image::InMemoryFs { path });
            return;
        }
        if std::env::var(ENV_OPT_OUT).is_ok_and(|v| v == "1") {
            let _ = IMAGE.set(Image::File { path, why: format!("{ENV_OPT_OUT}=1") });
            return;
        }
        // Returns only on failure.
        let why = match reexec(&path) {
            Err(e) => e.to_string(),
            Ok(()) => "not re-executed".into(),
        };
        let _ = IMAGE.set(Image::File { path, why });
    }
}

#[cfg(target_os = "linux")]
fn reexec(path: &str) -> std::io::Result<()> {
    use std::ffi::CString;
    use std::io::{Error, ErrorKind};
    use std::os::fd::{AsRawFd, FromRawFd};
    const MFD_EXEC: libc::c_uint = 0x0010;
    let name = CString::new("stormblock").unwrap();
    let flags = libc::MFD_CLOEXEC | libc::MFD_ALLOW_SEALING;
    // SAFETY: memfd_create takes a C string and flags.
    let mut fd = unsafe { libc::memfd_create(name.as_ptr(), flags | MFD_EXEC) };
    if fd < 0 {
        // MFD_EXEC is 6.3+; an older kernel refuses the flag, and its memfds
        // are executable anyway.
        fd = unsafe { libc::memfd_create(name.as_ptr(), flags) };
    }
    if fd < 0 {
        return Err(Error::other(format!("memfd_create: {}", Error::last_os_error())));
    }
    // SAFETY: fd was just created and is owned here.
    let mut mem = unsafe { std::fs::File::from_raw_fd(fd) };
    let mut src = std::fs::File::open("/proc/self/exe").map_err(|e| Error::other(format!("open {path}: {e}")))?;
    let bytes = std::io::copy(&mut src, &mut mem).map_err(|e| Error::other(format!("copy {path}: {e}")))?;
    let want = src.metadata().map(|m| m.len()).unwrap_or(bytes);
    if bytes != want || bytes == 0 {
        return Err(Error::new(ErrorKind::UnexpectedEof, format!("copied {bytes} of {want} bytes of {path}")));
    }
    drop(src);
    let seals = libc::F_SEAL_SEAL | libc::F_SEAL_SHRINK | libc::F_SEAL_GROW | libc::F_SEAL_WRITE;
    // SAFETY: fcntl on a memfd we own.
    if unsafe { libc::fcntl(mem.as_raw_fd(), libc::F_ADD_SEALS, seals) } != 0 {
        return Err(Error::other(format!("sealing the copy: {}", Error::last_os_error())));
    }
    let argv: Vec<CString> = std::env::args_os()
        .map(|a| CString::new(std::os::unix::ffi::OsStrExt::as_bytes(a.as_os_str())).unwrap_or_default())
        .collect();
    let envp: Vec<CString> = std::env::vars_os()
        .map(|(k, v)| {
            let mut b = std::os::unix::ffi::OsStrExt::as_bytes(k.as_os_str()).to_vec();
            b.push(b'=');
            b.extend_from_slice(std::os::unix::ffi::OsStrExt::as_bytes(v.as_os_str()));
            CString::new(b).unwrap_or_default()
        })
        .chain([CString::new(format!("{ENV_FROM}={path}")), CString::new(format!("{ENV_BYTES}={bytes}"))].into_iter().flatten())
        .collect();
    let mut argp: Vec<*const libc::c_char> = argv.iter().map(|a| a.as_ptr()).collect();
    argp.push(std::ptr::null());
    let mut envpp: Vec<*const libc::c_char> = envp.iter().map(|e| e.as_ptr()).collect();
    envpp.push(std::ptr::null());
    // SAFETY: argv/envp are NUL-terminated arrays of C strings that live
    // until the call; fexecve returns only on failure.
    unsafe { libc::fexecve(mem.as_raw_fd(), argp.as_ptr(), envpp.as_ptr()) };
    Err(Error::other(format!("fexecve: {}", Error::last_os_error())))
}

/// The file mappings of this process on a ublk device: `(path, device)`.
#[cfg(target_os = "linux")]
fn ublk_file_maps(maps: &str) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = Vec::new();
    for l in maps.lines() {
        // address perms offset dev inode path
        let f: Vec<&str> = l.split_whitespace().collect();
        if f.len() < 6 || f[4] == "0" {
            continue;
        }
        let path = f[5..].join(" ");
        if !path.starts_with('/') {
            continue;
        }
        let Some((maj, min)) = f[3].split_once(':') else { continue };
        let (Ok(maj), Ok(min)) = (u32::from_str_radix(maj, 16), u32::from_str_radix(min, 16)) else { continue };
        let dev = block_name(maj, min);
        if dev.starts_with("ublkb") && !out.iter().any(|(p, _)| *p == path) {
            out.push((path, format!("/dev/{dev}")));
        }
    }
    out
}

#[cfg(target_os = "linux")]
fn block_name(maj: u32, min: u32) -> String {
    std::fs::read_link(format!("/sys/dev/block/{maj}:{min}"))
        .ok()
        .and_then(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()))
        .unwrap_or_default()
}

/// Say where this serving engine's code runs from, once logging is up, and
/// keep it for health. A file mapping on a ublk device is a WARN: a fault on
/// it may wait on this engine's own I/O (#805).
pub fn report() {
    #[cfg(target_os = "linux")]
    {
        let Some(image) = IMAGE.get() else {
            let exe = std::fs::read_link("/proc/self/exe").map(|p| p.to_string_lossy().into_owned()).unwrap_or_default();
            tracing::warn!("engine: its code runs from {exe}: exec_from_memory did not run in this binary (#805)");
            return;
        };
        match image {
            Image::Memory { from, bytes } => tracing::info!(
                "engine: its code runs from memory, {} MiB copied from {from} into a sealed memfd: no page of it is read from a volume it serves (#805)",
                bytes >> 20
            ),
            Image::InMemoryFs { path } => tracing::info!("engine: its code runs from {path}, on memory-backed storage (#805)"),
            Image::File { path, why } => tracing::warn!(
                "engine: its code runs from its file {path} ({why}): a page of it read again from a volume this engine serves would wait on this engine (#805)"
            ),
        }
        let maps = std::fs::read_to_string("/proc/self/maps").unwrap_or_default();
        let on_ublk = ublk_file_maps(&maps);
        if !on_ublk.is_empty() {
            tracing::warn!(
                "engine: file mappings on ublk devices: {} — a page fault on one may wait on this engine's own I/O (#805)",
                on_ublk.iter().map(|(p, d)| format!("{p} on {d}")).collect::<Vec<_>>().join(", ")
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn a(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn only_a_serving_engine_is_reexecuted() {
        assert!(serves(&a(&["stormblock", "adopt-ublk", "--api", "0.0.0.0:9090"])));
        assert!(serves(&a(&["stormblock", "boot-local", "--slab", "/dev/sda"])));
        assert!(serves(&a(&["stormblock"])), "the daemon");
        assert!(serves(&a(&["stormblock", "--config", "/etc/stormblock/stormblock.toml"])), "the daemon with flags");
        assert!(!serves(&a(&["stormblock", "logcast", "--follow", "x=y"])));
        assert!(!serves(&a(&["stormblock", "slab", "volumes", "/dev/sda"])));
        assert!(!serves(&a(&["stormblock", "--help"])));
        assert!(!serves(&a(&["stormblock", "--config", "/x.toml", "image", "build"])), "a tool after flags");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_mapping_on_a_device_with_no_block_name_is_not_ublk() {
        let maps = "\
55d0c0000000-55d0c0100000 r-xp 00000000 fd:00 1234 /usr/sbin/stormblock
7f0000000000-7f0000001000 rw-p 00000000 00:00 0 [heap]
7f0000002000-7f0000003000 r--p 00000000 00:01 77 /memfd:stormblock (deleted)
";
        // fd:00 on a build VM is not a ublk device; anonymous and memfd
        // mappings are never counted.
        let got = ublk_file_maps(maps);
        assert!(got.iter().all(|(_, d)| d.starts_with("/dev/ublkb")), "{got:?}");
        assert!(!got.iter().any(|(p, _)| p.contains("memfd") || p.contains("heap")), "{got:?}");
    }
}
