//! ublk (userspace block device) server — exports a BlockDevice via io_uring URING_CMD.
//!
//! Linux 6.0+ only. Uses the kernel's ublk driver (`ublk_drv` module) to create
//! `/dev/ublkbN` block devices. All communication happens through io_uring
//! `IORING_OP_URING_CMD` — no TCP, no protocol parsing, just direct kernel↔userspace I/O.
//!
//! Lower overhead than NBD: no TCP stack, no protocol framing, just io_uring
//! command descriptors directly to/from the kernel block layer.
//!
//! Requires: `modprobe ublk_drv` on the host.

use std::fs::OpenOptions;
use std::os::unix::io::{AsRawFd, RawFd};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU64, Ordering};

/// Wrapper around a raw pointer to make it `Send`.
/// Safety: the mmap'd descriptor memory is valid for the lifetime of the worker
/// and is not accessed from other threads for the same queue.
struct SendPtr(*const UblkIoDesc);
unsafe impl Send for SendPtr {}

use io_uring::{IoUring, opcode, types, squeue};

use super::{BlockDevice, DriveError, DriveResult};

// ---------------------------------------------------------------------------
// ublk control commands — ioctl-encoded (_IOWR('u', nr, ublksrv_ctrl_cmd))
//
// Modern kernels (6.1+) use ioctl-encoded cmd_op values for uring_cmd.
// Encoding: (3 << 30) | (sizeof_ctrl_cmd << 16) | ('u' << 8) | nr
// sizeof(ublksrv_ctrl_cmd) = 32, so base = 0xC0207500
// ---------------------------------------------------------------------------
/// Encode a control command number the way the kernel does:
/// `_IOWR('u', nr, struct ublksrv_ctrl_cmd)`, with `sizeof(...) == 32`.
///
/// Derived rather than written out, so a command added later cannot be off by a
/// digit; the test below pins the results against the hex an strace shows.
const fn ublk_ctrl_cmd(nr: u32) -> u32 {
    (3 << 30) | ((std::mem::size_of::<UblkCtrlCmd>() as u32) << 16) | (0x75 << 8) | nr
}

/// The same, for the one control command the kernel declares as `_IOR` rather
/// than `_IOWR`.
///
/// The direction bits are part of the value the kernel dispatches on, so a
/// read-only command encoded as read-write does not reach its handler at all —
/// it comes back as an error, which for a *feature query* looks exactly like a
/// kernel that has no such feature. That is how `UBLK_F_UPDATE_SIZE` was
/// quietly never negotiated on a kernel that offers it.
const fn ublk_ctrl_cmd_read(nr: u32) -> u32 {
    (2 << 30) | ((std::mem::size_of::<UblkCtrlCmd>() as u32) << 16) | (0x75 << 8) | nr
}

/// Read the device's own record of itself into a `UblkCtrlDevInfo` at `addr`.
/// `_IOR`, like `GET_FEATURES`.
///
/// What a server adopting an existing device has to ask before it can serve
/// it: the queue count and depth are fixed at creation, and a recovering
/// server that guesses them differently fails `END_USER_RECOVERY` — or worse,
/// starts with fewer queues than the kernel is holding requests on.
const UBLK_U_CMD_GET_DEV_INFO: u32 = ublk_ctrl_cmd_read(0x02);
const UBLK_U_CMD_ADD_DEV: u32 = ublk_ctrl_cmd(0x04);
const UBLK_U_CMD_DEL_DEV: u32 = ublk_ctrl_cmd(0x05);
const UBLK_U_CMD_START_DEV: u32 = ublk_ctrl_cmd(0x06);
const UBLK_U_CMD_STOP_DEV: u32 = ublk_ctrl_cmd(0x07);
const UBLK_U_CMD_SET_PARAMS: u32 = ublk_ctrl_cmd(0x08);
/// Reports the kernel's `UBLK_F_*` feature mask into a `__u64` at `addr`.
/// `_IOR`, unlike every other control command here.
const UBLK_U_CMD_GET_FEATURES: u32 = ublk_ctrl_cmd_read(0x13);
/// Tell the kernel a new server is taking over a device whose old server has
/// gone. The device stays; its queues are reset to await fresh `FETCH_REQ`s.
const UBLK_U_CMD_START_USER_RECOVERY: u32 = ublk_ctrl_cmd(0x10);
/// Finish the takeover. The new server's pid goes in `cmd->data[0]`, exactly
/// as `START_DEV` carries it for a device being created.
const UBLK_U_CMD_END_USER_RECOVERY: u32 = ublk_ctrl_cmd(0x11);
/// Resize a live device. New size is in **sectors**, in `cmd->data[0]`.
const UBLK_U_CMD_UPDATE_SIZE: u32 = ublk_ctrl_cmd(0x15);

// ---------------------------------------------------------------------------
// ublk I/O commands — ioctl-encoded (_IOWR('u', nr, ublksrv_io_cmd))
// sizeof(ublksrv_io_cmd) = 16, so base = 0xC0107500
// ---------------------------------------------------------------------------
const UBLK_U_IO_FETCH_REQ: u32 = 0xC010_7520;
const UBLK_U_IO_COMMIT_AND_FETCH_REQ: u32 = 0xC010_7521;

// ---------------------------------------------------------------------------
// ublk I/O operations (in UblkIoDesc.op_flags bits 0-7)
// ---------------------------------------------------------------------------
const UBLK_IO_OP_READ: u8 = 0;
const UBLK_IO_OP_WRITE: u8 = 1;
const UBLK_IO_OP_FLUSH: u8 = 2;
const UBLK_IO_OP_DISCARD: u8 = 3;
const UBLK_IO_OP_WRITE_ZEROES: u8 = 5;

// ---------------------------------------------------------------------------
// ublk parameter types
// ---------------------------------------------------------------------------
const UBLK_PARAM_TYPE_BASIC: u32 = 1 << 0;
const UBLK_PARAM_TYPE_DISCARD: u32 = 1 << 1;
/// `UBLK_ATTR_VOLATILE_CACHE` (include/uapi/linux/ublk_cmd.h): this device
/// has a write cache, so the block layer must send FLUSH, and turn FUA into
/// write-plus-flush, for anything to be durable.
const UBLK_ATTR_VOLATILE_CACHE: u32 = 1 << 2;
/// `UBLK_ATTR_FUA`: the device takes FUA writes (#409). Without it the block
/// layer turns each one (a journal's commit block, an O_DSYNC write) into a
/// write and a whole-device FLUSH after it.
const UBLK_ATTR_FUA: u32 = 1 << 3;
/// `UBLK_IO_F_FUA` in a descriptor's `op_flags`: this write is FUA.
const UBLK_IO_F_FUA: u32 = 1 << 13;

// ---------------------------------------------------------------------------
// ublk feature flags
// ---------------------------------------------------------------------------
const UBLK_F_URING_CMD_COMP_IN_TASK: u64 = 1 << 1;
const UBLK_F_CMD_IOCTL_ENCODE: u64 = 1 << 6;
/// The device may be resized in place with `UBLK_U_CMD_UPDATE_SIZE`.
///
/// Negotiated at ADD_DEV, and only when the running kernel reports it — a flag
/// the kernel does not know makes ADD_DEV fail outright, so a node on an older
/// kernel must ask for the device without it and lose only the resize (#19).
const UBLK_F_UPDATE_SIZE: u64 = 1 << 10;
/// Batch I/O (#505, Linux 7.0): PREP/FETCH/COMMIT_IO_CMDS in place of a
/// command per request. Exclusive with PER_IO_DAEMON (the kernel drops it).
const UBLK_F_BATCH_IO: u64 = 1 << 15;
/// Each (queue, tag) may have a daemon task of its own (#505): a queue's tags
/// served by several threads. 7.2 grants it on every device unasked; batch
/// I/O drops it.
const UBLK_F_PER_IO_DAEMON: u64 = 1 << 13;
/// The kernel registers each request's pages in the queue ring's buffer table
/// before delivering it (#505, step 2). The server can then never reach the
/// data through a mapped buffer: READ_FIXED/WRITE_FIXED on that ring, or...
const UBLK_F_AUTO_BUF_REG: u64 = 1 << 11;
/// ...`pread`/`pwrite` of `/dev/ublkcN` at the request's position. Both on one
/// device, chosen per request: the driver gates each on its own flag.
const UBLK_F_USER_COPY: u64 = 1 << 7;
/// A registration failed and the request was delivered anyway (we pass
/// `UBLK_AUTO_BUF_REG_FALLBACK`): no buffer, so it takes the copy path.
const UBLK_IO_F_NEED_REG_BUF: u32 = 1 << 17;
/// `UBLK_AUTO_BUF_REG_FALLBACK`, as `struct ublk_auto_buf_reg.flags`.
const UBLK_AUTO_BUF_REG_FALLBACK: u64 = 1;

/// What FETCH_REQ and COMMIT_AND_FETCH_REQ carry in the **SQE's** `addr` under
/// auto buffer registration (`ublk_auto_buf_reg_to_sqe_addr`): the index to
/// register the tag's next request at, here the tag, and the flags.
/// `ublksrv_io_cmd.addr` itself stays 0, or the kernel refuses the command.
const fn auto_reg_addr(tag: u16) -> u64 {
    tag as u64 | (UBLK_AUTO_BUF_REG_FALLBACK << 16)
}

/// Where a request's data is in `/dev/ublkcN` (`ublk_user_copy`): the fixed
/// base (`UBLKSRV_IO_BUF_OFFSET`), the queue above bit 41, the tag above bit 25.
const fn user_copy_pos(queue: u16, tag: u16) -> u64 {
    0x8000_0000 + ((queue as u64) << 41) + ((tag as u64) << 25)
}

/// Whether a device created now asks for zero copy (#505, step 2). As batch
/// I/O: the mode is fixed at creation and a successor must serve it, so a
/// device handed to another process (recoverable, #189) asks only with
/// `STORMBLOCK_UBLK_ZERO_COPY=always`; `=0` never asks.
fn wants_zero_copy(recoverable: bool) -> bool {
    match std::env::var("STORMBLOCK_UBLK_ZERO_COPY").as_deref() {
        Ok("0") | Ok("off") => false,
        Ok("always") => true,
        _ => !recoverable,
    }
}

/// Requests served in place, on the copy path of a zero-copy device, and
/// planned in place but gone round again on the copy path (#505).
static IN_PLACE: AtomicU64 = AtomicU64::new(0);
static COPIED: AtomicU64 = AtomicU64::new(0);
static IN_PLACE_RETRIED: AtomicU64 = AtomicU64::new(0);

/// Threads serving one queue when the device allows a daemon per tag and
/// does not use batch I/O (#505): `STORMBLOCK_UBLK_QUEUE_THREADS`, 1–8,
/// default 1 (one thread a queue, as before).
fn threads_per_queue(dev_flags: u64, depth: u16) -> u16 {
    if dev_flags & UBLK_F_PER_IO_DAEMON == 0 || dev_flags & UBLK_F_BATCH_IO != 0 {
        return 1;
    }
    std::env::var("STORMBLOCK_UBLK_QUEUE_THREADS")
        .ok()
        .and_then(|v| v.trim().parse::<u16>().ok())
        .unwrap_or(1)
        .clamp(1, 8)
        .min(depth.max(1))
}

/// Whether a device created now asks for batch I/O (#505). A device in batch
/// mode can only be served in batch mode, so one that is handed to another
/// process (recoverable: the initramfs engine's, taken over by a successor
/// that may be an older build, #189) asks for it only with
/// `STORMBLOCK_UBLK_BATCH=always`; `=0` never asks.
fn wants_batch(recoverable: bool) -> bool {
    match std::env::var("STORMBLOCK_UBLK_BATCH").as_deref() {
        Ok("0") | Ok("off") => false,
        Ok("always") => true,
        _ => !recoverable,
    }
}
/// The device outlives its server: if this process goes, the block device
/// stays and another process may adopt it.
///
/// **Asked for at ADD_DEV and nowhere else.** A device created without it can
/// never be recovered, so the decision belongs to whoever creates the device
/// — which on a booting node is the initramfs, minutes before the process
/// that will want to adopt it even exists.
const UBLK_F_USER_RECOVERY: u64 = 1 << 3;
/// With recovery: I/O outstanding when the old server went is **reissued** to
/// the new one rather than failed.
///
/// The difference between a root filesystem that pauses across a handover and
/// one that sees EIO in the middle of it.
const UBLK_F_USER_RECOVERY_REISSUE: u64 = 1 << 4;

/// Device states, as the kernel reports them in `ublksrv_ctrl_dev_info.state`.
///
/// Only QUIESCED is used here, and only because it is the gate on adoption:
/// the kernel moves a device LIVE -> QUIESCED once it has noticed the server
/// is gone and stopped the queues, and refuses START_USER_RECOVERY until then.
#[allow(dead_code)]
const UBLK_S_DEV_DEAD: u16 = 0;
#[allow(dead_code)]
const UBLK_S_DEV_LIVE: u16 = 1;
const UBLK_S_DEV_QUIESCED: u16 = 2;

/// `UBLK_MAX_QUEUE_DEPTH` (include/uapi/linux/ublk_cmd.h).
const UBLK_MAX_QUEUE_DEPTH: usize = 4096;

/// Where one queue's descriptor area ends and the next begins in the char
/// device's mmap space: the kernel's `ublk_max_cmd_buf_size()`.
fn queue_cmd_buf_stride(page_size: usize) -> usize {
    (UBLK_MAX_QUEUE_DEPTH * std::mem::size_of::<UblkIoDesc>()).div_ceil(page_size) * page_size
}

/// Default max I/O buffer size (512 KB).
const DEFAULT_MAX_IO_BYTES: u32 = 512 * 1024;

/// Default I/O queue depth: what a device has in flight, over all its queues.
const DEFAULT_QUEUE_DEPTH: u16 = 128;
/// No queue shallower than this.
const MIN_QUEUE_DEPTH: u16 = 32;
/// At most this many queues by default.
const MAX_DEFAULT_QUEUES: u16 = 4;

/// The hardware queues a new device gets (#409): one per CPU, up to
/// [`MAX_DEFAULT_QUEUES`], or `STORMBLOCK_UBLK_QUEUES` (1–16). Each queue is
/// a ring and a thread of its own, so a submitting CPU hands its request to
/// its own queue instead of every CPU feeding one ring; the requests are
/// served on the engine's runtime either way (#264). An adopted device keeps
/// the count it was created with.
/// The queues a device over `device` gets: `STORMBLOCK_UBLK_QUEUES` when
/// set; one over a rotating disk; else [`default_queues`] (#409). Measured
/// in a guest: on RAM-backed disks 4 queues took ext4 commits from 8.9–10.8k
/// to 11.9–12.4k a second; on an 8 ms disk they cost 15 % (170 → 140–146),
/// the flushes of a group commit arriving spread over four rings.
fn queues_for(device: &dyn BlockDevice) -> u16 {
    if std::env::var("STORMBLOCK_UBLK_QUEUES").is_ok() {
        return default_queues();
    }
    if device.rotational() {
        1
    } else {
        default_queues()
    }
}

/// File descriptors one export holds besides its queues (#522): the
/// `/dev/ublk-control` file and its ring, `/dev/ublkcN`, and the runtime it
/// is served on (epoll and its waker), with room for what comes and goes (a
/// sysfs read, the control file reopened for a stop). Measured in a guest
/// (`ci-fd-boot-verify.sh`): an API attach at four queues holds 15.
pub const EXPORT_FIXED_FDS: u64 = 8;

/// The file descriptors a device over `device` will hold while it is
/// served (#522): [`EXPORT_FIXED_FDS`], and an io_uring and an eventfd per
/// queue thread. Counted before the device is created, so per-queue threads
/// (`STORMBLOCK_UBLK_QUEUE_THREADS`) are counted as asked, the most it can
/// take.
pub fn fds_for(device: &dyn BlockDevice) -> u64 {
    let queues = queues_for(device) as u64;
    let threads = std::env::var("STORMBLOCK_UBLK_QUEUE_THREADS")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .unwrap_or(1)
        .clamp(1, 8);
    EXPORT_FIXED_FDS + 2 * queues * threads
}

/// `STORMBLOCK_FUA_BY_FLUSH=1`: no FUA declared to the kernel (#409).
/// Read-ahead on a device this engine creates, in KiB, unless
/// `STORMBLOCK_UBLK_READ_AHEAD_KB` says otherwise (0 leaves the kernel's 128).
///
/// A major fault reads this much around the page (#484). On a disk one seek
/// costs more than the megabyte after it: a real exec's 52 faults at 128 KiB
/// are 22 at 1 MiB, and it takes half the time under boot load; 4 MiB is slower
/// than 1 MiB on a quiet disk (ci-boot-pagein-verify.sh). Set in sysfs and not
/// through `io_opt`, which mkfs tools read as a RAID stripe.
const DEFAULT_READ_AHEAD_KB: u32 = 1024;

fn read_ahead_kb(env: Option<&str>) -> u32 {
    env.and_then(|v| v.trim().parse().ok()).unwrap_or(DEFAULT_READ_AHEAD_KB)
}

fn set_read_ahead(id: u32) {
    let kb = read_ahead_kb(std::env::var("STORMBLOCK_UBLK_READ_AHEAD_KB").ok().as_deref());
    if kb == 0 {
        return;
    }
    let path = format!("/sys/block/ublkb{id}/queue/read_ahead_kb");
    if let Err(e) = std::fs::write(&path, kb.to_string()) {
        // A device without it still serves; only its faults cost more.
        tracing::warn!("ublk: read-ahead of {kb} KiB not set on {path}: {e}");
    }
}

fn fua_by_flush() -> bool {
    std::env::var("STORMBLOCK_FUA_BY_FLUSH").is_ok_and(|v| v == "1")
}

pub fn default_queues() -> u16 {
    if let Some(n) = std::env::var("STORMBLOCK_UBLK_QUEUES").ok().and_then(|v| v.trim().parse::<u16>().ok()) {
        return n.clamp(1, 16);
    }
    let cpus = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1);
    (cpus.min(MAX_DEFAULT_QUEUES as usize) as u16).max(1)
}

/// The depth of each of `queues` queues: [`DEFAULT_QUEUE_DEPTH`] shared out,
/// at least [`MIN_QUEUE_DEPTH`]. Each tag holds a buffer of the largest
/// request, so depth is memory as well as concurrency.
pub fn depth_per_queue(queues: u16) -> u16 {
    (DEFAULT_QUEUE_DEPTH / queues.max(1)).max(MIN_QUEUE_DEPTH)
}

// ===========================================================================
// Kernel ABI structures — must match include/uapi/linux/ublk_cmd.h exactly.
// ===========================================================================

/// Device info exchanged during ADD_DEV / GET_DEV_INFO.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
struct UblkCtrlDevInfo {
    nr_hw_queues: u16,
    queue_depth: u16,
    state: u16,
    _pad0: u16,
    max_io_buf_bytes: u32,
    dev_id: u32,
    ublksrv_pid: i32,
    _pad1: u32,
    flags: u64,
    ublksrv_flags: u64,
    owner_uid: u32,
    owner_gid: u32,
    _reserved1: u64,
    _reserved2: u64,
}

impl Default for UblkCtrlDevInfo {
    fn default() -> Self {
        // Safety: all-zeros is valid for this struct.
        unsafe { std::mem::zeroed() }
    }
}

/// Control command payload — must match kernel `ublksrv_ctrl_cmd` exactly.
/// Placed in the 80-byte SQE cmd area (remaining bytes zeroed).
///
/// Kernel layout (include/uapi/linux/ublk_cmd.h):
///   __u32 dev_id;        // offset 0
///   __u16 queue_id;      // offset 4
///   __u16 len;           // offset 6 — buffer size
///   __u64 addr;          // offset 8 — user-space pointer
///   __u64 data[1];       // offset 16 — inline data
///   __u16 dev_path_len;  // offset 24
///   __u16 pad;           // offset 26
///   __u32 reserved;      // offset 28
/// Total: 32 bytes
#[repr(C)]
#[derive(Debug, Clone, Copy)]
struct UblkCtrlCmd {
    dev_id: u32,        // offset 0
    queue_id: u16,      // offset 4
    len: u16,           // offset 6
    addr: u64,          // offset 8
    data: u64,          // offset 16
    dev_path_len: u16,  // offset 24
    _pad: u16,          // offset 26
    _reserved: u32,     // offset 28
}

impl UblkCtrlCmd {
    fn new(dev_id: u32) -> Self {
        Self {
            dev_id,
            queue_id: 0xFFFF, // -1: required by kernel for non-queue-specific cmds
            len: 0,
            addr: 0,
            data: 0,
            dev_path_len: 0,
            _pad: 0,
            _reserved: 0,
        }
    }

    fn as_bytes(&self) -> &[u8] {
        unsafe {
            std::slice::from_raw_parts(
                self as *const Self as *const u8,
                std::mem::size_of::<Self>(),
            )
        }
    }
}

/// Basic device parameters.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
struct UblkParamBasic {
    attrs: u32,
    logical_bs_shift: u8,
    physical_bs_shift: u8,
    io_opt_shift: u8,
    io_min_shift: u8,
    max_sectors: u32,
    chunk_sectors: u32,
    dev_sectors: u64,
    virt_boundary_mask: u64,
}

/// Discard parameters.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
struct UblkParamDiscard {
    discard_alignment: u32,
    discard_granularity: u32,
    max_discard_sectors: u32,
    max_write_zeroes_sectors: u32,
    max_discard_segments: u16,
    _reserved0: u16,
    _reserved1: u32,
}

/// Combined parameters envelope (basic + discard).
#[repr(C)]
#[derive(Debug, Clone, Copy)]
struct UblkParams {
    len: u32,
    types: u32,
    basic: UblkParamBasic,
    discard: UblkParamDiscard,
}

/// I/O command payload (in SQE cmd area for `/dev/ublkcN`).
#[repr(C)]
#[derive(Debug, Clone, Copy)]
struct UblkIoCmd {
    q_id: u16,
    tag: u16,
    result: i32,
    addr: u64,
}

impl UblkIoCmd {
    fn as_bytes(&self) -> &[u8] {
        unsafe {
            std::slice::from_raw_parts(
                self as *const Self as *const u8,
                std::mem::size_of::<Self>(),
            )
        }
    }
}

/// I/O descriptor (read-only, from mmap'd shared buffer).
#[repr(C)]
#[derive(Debug, Clone, Copy)]
struct UblkIoDesc {
    op_flags: u32,
    nr_sectors: u32,
    start_sector: u64,
    addr: u64,
}

// ===========================================================================
// Public API
// ===========================================================================

/// ublk server — exports any `Arc<dyn BlockDevice>` as `/dev/ublkbN`.
///
/// All communication with the kernel uses io_uring URING_CMD. Each I/O queue
/// runs on its own OS thread with a dedicated io_uring ring.
pub struct UblkServer {
    device: Arc<dyn BlockDevice>,
    dev_id: AtomicI32,
    requested_dev_id: Option<u32>,
    nr_queues: u16,
    queue_depth: u16,
    /// Another process stopped or deleted this device (#299): its teardown
    /// sends no STOP_DEV/DEL_DEV, since the id may be another device's by then.
    taken: Arc<AtomicBool>,
    running: Arc<AtomicBool>,
    /// Set once START_DEV (or END_USER_RECOVERY) has returned: the block
    /// device is live. Before that, `/dev/ublkb<id>` may still be the node of
    /// a device of the same number being deleted, and opening it gives ENXIO
    /// (#493).
    live: AtomicBool,
    /// Whether the kernel took `UBLK_F_UPDATE_SIZE` at ADD_DEV. Set during
    /// `run()`; until then no resize is possible.
    resizable: Arc<AtomicBool>,
    /// The capacity the kernel currently believes in, in 512-byte sectors.
    /// This is what a resize moves, and what makes a repeat resize a no-op.
    dev_sectors: Arc<AtomicU64>,
    /// Ask the kernel to let another process adopt this device later.
    ///
    /// Only meaningful when creating one: the flag is fixed at ADD_DEV, so a
    /// device made without it can never be handed over.
    recoverable: bool,
    /// Adopt the device that already exists at this id rather than creating
    /// one. See [`UblkServer::adopting`].
    adopt: Option<u32>,
    /// Stop and delete the device when the server is told to stop, even
    /// though it is recoverable (#866): a detach is the end of the device;
    /// only a hand-over lets it go for the next engine.
    for_good: AtomicBool,
    /// Made by an attach, by this engine or its predecessor (#866): losing
    /// it is one volume's loss, not the node's. See [`Self::is_boot`].
    attached: bool,
}

impl UblkServer {
    /// Create a new ublk server for the given block device.
    pub fn new(device: Arc<dyn BlockDevice>) -> Self {
        let queues = queues_for(&*device);
        UblkServer {
            device,
            dev_id: AtomicI32::new(-1),
            live: AtomicBool::new(false),
            requested_dev_id: None,
            nr_queues: queues,
            queue_depth: depth_per_queue(queues),
            running: Arc::new(AtomicBool::new(false)),
            taken: Arc::new(AtomicBool::new(false)),
            resizable: Arc::new(AtomicBool::new(false)),
            dev_sectors: Arc::new(AtomicU64::new(0)),
            recoverable: false,
            adopt: None,
            for_good: AtomicBool::new(false),
            attached: false,
        }
    }

    /// The device is an attached one, not one the node booted from (#866).
    pub fn attached(mut self) -> Self {
        self.attached = true;
        self
    }

    /// Whether the node itself stands on this device (#299): one made to be
    /// handed over, or taken over, that no attach made. Its loss fails the
    /// node; an attached device's is reported and can be attached again.
    fn is_boot(&self) -> bool {
        !self.attached && (self.recoverable || self.adopt.is_some())
    }

    /// When told to stop, stop and delete the device rather than let it go
    /// for recovery (#866). A recoverable device made by an attach is still
    /// the attach's: its detach takes it down, as before it was recoverable,
    /// and only an engine handing over leaves it for its successor. Set
    /// before the stop is signalled.
    pub fn stop_for_good(&self) {
        self.for_good.store(true, Ordering::SeqCst);
    }

    /// Request a specific device ID (e.g., 0 for `/dev/ublkb0`).
    /// If an orphaned device exists at this ID, it will be deleted first.
    pub fn with_dev_id(mut self, id: u32) -> Self {
        self.requested_dev_id = Some(id);
        self
    }

    /// Create the device so that another process can adopt it later.
    ///
    /// The decision has to be made *here*, by whoever creates the device,
    /// because `UBLK_F_USER_RECOVERY` is fixed at ADD_DEV. On a booting node
    /// that is the initramfs — a process whose own binary is deleted by
    /// `switch_root` and which therefore cannot be restarted, ever. Without
    /// this flag the engine serving root is unrepeatable: if it dies the node
    /// is gone until it reboots, and no code path anywhere could recover it.
    ///
    /// Ignored, with a note, on a kernel that does not offer the flag: an
    /// unknown flag fails ADD_DEV outright, and losing the handover is better
    /// than losing the device (#19 taught this the expensive way).
    pub fn recoverable(mut self, yes: bool) -> Self {
        self.recoverable = yes;
        self
    }

    /// Serve a device that already exists, whose previous server has gone.
    ///
    /// The block device never disappears across this — that is the point. A
    /// filesystem mounted on it stays mounted, and with
    /// `UBLK_F_USER_RECOVERY_REISSUE` the I/O that was in flight when the old
    /// server went is handed to this one rather than failed.
    ///
    /// The device must have been created [`recoverable`](Self::recoverable).
    pub fn adopting(mut self, dev_id: u32) -> Self {
        self.adopt = Some(dev_id);
        self
    }

    /// Set the number of I/O queues (default: [`default_queues`]), each
    /// at [`depth_per_queue`].
    pub fn with_queues(mut self, nr_queues: u16) -> Self {
        self.nr_queues = nr_queues.max(1);
        self.queue_depth = depth_per_queue(self.nr_queues);
        self
    }

    /// Set the queue depth (default: 128).
    pub fn with_queue_depth(mut self, depth: u16) -> Self {
        self.queue_depth = depth.max(1);
        self
    }

    /// The id the kernel assigned, once it has. `None` until then.
    ///
    /// A caller that needs the path must wait for this rather than assume a
    /// number: guessing one is how an export took `/dev/ublkb0` from the
    /// filesystem that was already on it.
    pub fn dev_id(&self) -> Option<u32> {
        match self.dev_id.load(Ordering::Relaxed) {
            id if id >= 0 => Some(id as u32),
            _ => None,
        }
    }

    /// Whether the device has gone live (START_DEV or END_USER_RECOVERY
    /// returned). Its node can be opened from then on.
    pub fn is_live(&self) -> bool {
        self.live.load(Ordering::Acquire)
    }

    /// Block device path (e.g., `/dev/ublkb0`). Valid after `run()` starts.
    pub fn dev_path(&self) -> String {
        let id = self.dev_id.load(Ordering::Relaxed);
        format!("/dev/ublkb{}", id)
    }

    /// Whether this device can be resized in place — i.e. the kernel took
    /// `UBLK_F_UPDATE_SIZE` when the device was added.
    pub fn resizable(&self) -> bool {
        self.resizable.load(Ordering::Relaxed)
    }

    /// Why this device could not be told a new size, before anything is
    /// changed for it (#883): `None` when it can.
    pub fn cannot_resize(&self) -> Option<String> {
        let id = self.dev_id.load(Ordering::Relaxed);
        if id < 0 {
            return Some("its ublk device is not running".into());
        }
        if !self.resizable() {
            return Some(format!("/dev/ublkb{id} was created without UBLK_F_UPDATE_SIZE (kernel too old): its size is fixed until it is made again"));
        }
        if is_lost(&format!("/dev/ublkb{id}")) {
            return Some(format!("/dev/ublkb{id} was taken away by another process (#299)"));
        }
        None
    }

    /// The size the kernel gives this device now, in bytes.
    pub fn kernel_bytes(&self) -> u64 {
        let id = self.dev_id.load(Ordering::Relaxed);
        u32::try_from(id).ok().and_then(kernel_sectors).unwrap_or_else(|| self.dev_sectors.load(Ordering::Relaxed)) * 512
    }

    /// Tell the kernel the device is bigger now (#19).
    ///
    /// Without this a volume resize stops at the engine: `virtual_size` moves,
    /// the ublk device keeps the capacity it was given at `SET_PARAMS`, and
    /// `xfs_growfs` finds nothing to grow into — the resize is invisible to
    /// everything above stormblock.
    ///
    /// **No quiesce.** `UPDATE_SIZE` is an independent control command and
    /// there is no consistency point to capture, so I/O keeps flowing
    /// throughout. Stalling a live `/var` to make it bigger would turn a
    /// routine day-2 operation into an outage.
    ///
    /// Growth only. The kernel would accept a smaller size, but a filesystem
    /// above it generally cannot, and the volume layer refuses the shrink
    /// before this is ever reached.
    pub fn update_size(&self, new_capacity_bytes: u64) -> DriveResult<()> {
        let dev_id = self.dev_id.load(Ordering::Relaxed);
        if dev_id < 0 {
            return Err(DriveError::Other(anyhow::anyhow!(
                "ublk device is not running — nothing to resize"
            )));
        }
        if !self.resizable() {
            return Err(DriveError::Other(anyhow::anyhow!(
                "ublk device {dev_id} was created without UBLK_F_UPDATE_SIZE (kernel too old) \
                 — the volume grew but /dev/ublkb{dev_id} cannot follow"
            )));
        }
        if new_capacity_bytes % 512 != 0 {
            return Err(DriveError::Other(anyhow::anyhow!(
                "ublk size must be a whole number of 512-byte sectors, got {new_capacity_bytes}"
            )));
        }
        let sectors = new_capacity_bytes / 512;
        let current = self.dev_sectors.load(Ordering::Relaxed);
        if sectors == current {
            return Ok(());
        }
        if sectors < current {
            return Err(DriveError::Other(anyhow::anyhow!(
                "refusing to shrink ublk device {dev_id} from {current} to {sectors} sectors: \
                 a mounted filesystem cannot follow a device that got smaller"
            )));
        }

        let ctrl_file = OpenOptions::new()
            .read(true)
            .write(true)
            .open("/dev/ublk-control")
            .map_err(|e| {
                DriveError::Other(anyhow::anyhow!("failed to open /dev/ublk-control: {e}"))
            })?;
        let mut ring: IoUring<squeue::Entry128> = IoUring::builder()
            .build(8)
            .map_err(|e| DriveError::Other(anyhow::anyhow!("io_uring create failed: {e}")))?;

        submit_ctrl_cmd(
            &mut ring,
            ctrl_file.as_raw_fd(),
            UBLK_U_CMD_UPDATE_SIZE,
            dev_id as u32,
            0,
            0,
            // The new size rides in cmd->data[0], in sectors.
            sectors,
        )?;

        self.dev_sectors.store(sectors, Ordering::Relaxed);
        tracing::info!(
            "ublk device {dev_id} resized: {current} -> {sectors} sectors ({new_capacity_bytes} bytes)"
        );
        Ok(())
    }

    /// Run the ublk server until the shutdown signal fires.
    ///
    /// Creates the kernel block device, starts I/O worker threads, and blocks
    /// until `shutdown` receives a value. On return, the block device is removed.
    pub async fn run(
        &self,
        mut shutdown: tokio::sync::watch::Receiver<bool>,
    ) -> DriveResult<()> {
        let capacity = self.device.capacity_bytes();
        let block_size = self.device.block_size();
        let nr_queues = self.nr_queues;
        let queue_depth = self.queue_depth;

        // --- Open /dev/ublk-control ---
        let ctrl_file = OpenOptions::new()
            .read(true)
            .write(true)
            .open("/dev/ublk-control")
            .map_err(|e| DriveError::Other(anyhow::anyhow!(
                "failed to open /dev/ublk-control: {e} (is ublk_drv loaded?)"
            )))?;
        let ctrl_fd = ctrl_file.as_raw_fd();

        // Create control io_uring ring (Entry128 needed for UringCmd80)
        let mut ctrl_ring: IoUring<squeue::Entry128> = IoUring::builder()
            .build(32)
            .map_err(|e| DriveError::Other(anyhow::anyhow!(
                "io_uring create failed: {e}"
            )))?;

        // --- Either adopt an existing device, or create one ---
        //
        // Adoption is the same server doing the same job, minus the two steps
        // that belong to creation: the device is already there and its
        // parameters are already set. What it must not do is guess the
        // geometry — the queue count and depth are fixed at creation, and a
        // server that comes back with different ones leaves the kernel holding
        // requests on queues nobody is fetching from.
        let (assigned_id, nr_queues, queue_depth, capacity, dev_flags) = if let Some(id) = self.adopt {
            let mut info = UblkCtrlDevInfo::default();
            submit_ctrl_cmd(
                &mut ctrl_ring,
                ctrl_fd,
                UBLK_U_CMD_GET_DEV_INFO,
                id,
                &mut info as *mut UblkCtrlDevInfo as u64,
                std::mem::size_of::<UblkCtrlDevInfo>() as u32,
                0,
            )
            .map_err(|e| {
                DriveError::Other(anyhow::anyhow!(
                    "ublk: cannot read /dev/ublkb{id} to adopt it: {e}"
                ))
            })?;

            note_used(id, Some(info.flags));
            if info.flags & UBLK_F_USER_RECOVERY == 0 {
                note_used(id, None);
                return Err(DriveError::Other(anyhow::anyhow!(
                    "ublk: /dev/ublkb{id} was created without UBLK_F_USER_RECOVERY and \
                     cannot be adopted — the flag is fixed at creation, so whoever made \
                     this device had to ask for it"
                )));
            }

            // Wait for the kernel to quiesce the device before asking to
            // recover it.
            //
            // The old server standing down is not the same event as the device
            // being ready to hand over. The kernel notices the server's
            // io_uring context is gone, stops the queues and only then moves
            // the device LIVE -> QUIESCED; START_USER_RECOVERY before that
            // returns EBUSY. The two are milliseconds apart and the race is
            // reliably lost, because the adopting server asks the instant the
            // old one exits — which read as "is the previous server really
            // gone?" when it was gone and the kernel had not caught up.
            //
            // So poll the state rather than the process. Bounded, because a
            // device that never quiesces is a real failure and waiting forever
            // for it would hold the boot.
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
            loop {
                let mut cur = UblkCtrlDevInfo::default();
                submit_ctrl_cmd(
                    &mut ctrl_ring,
                    ctrl_fd,
                    UBLK_U_CMD_GET_DEV_INFO,
                    id,
                    &mut cur as *mut UblkCtrlDevInfo as u64,
                    std::mem::size_of::<UblkCtrlDevInfo>() as u32,
                    0,
                )
                .map_err(|e| {
                    DriveError::Other(anyhow::anyhow!(
                        "ublk: cannot read /dev/ublkb{id} while waiting to adopt it: {e}"
                    ))
                })?;

                if cur.state == UBLK_S_DEV_QUIESCED {
                    break;
                }
                if std::time::Instant::now() >= deadline {
                    return Err(DriveError::Other(anyhow::anyhow!(
                        "ublk: /dev/ublkb{id} never quiesced (state {}, wanted {}): the \
                         previous server has stood down but the kernel still holds the \
                         device — it may still have I/O in flight",
                        cur.state,
                        UBLK_S_DEV_QUIESCED
                    )));
                }
                std::thread::sleep(std::time::Duration::from_millis(50));
            }

            submit_ctrl_cmd(
                &mut ctrl_ring, ctrl_fd, UBLK_U_CMD_START_USER_RECOVERY, id, 0, 0, 0,
            )
            .map_err(|e| {
                DriveError::Other(anyhow::anyhow!(
                    "ublk: /dev/ublkb{id} would not begin recovery: {e} (is the previous \
                     server really gone?)"
                ))
            })?;

            self.dev_id.store(id as i32, Ordering::Relaxed);
            self.resizable
                .store(info.flags & UBLK_F_UPDATE_SIZE != 0, Ordering::Relaxed);
            // Geometry comes from the kernel; capacity comes from the volume
            // this server was handed. The device's parameters were set when it
            // was created and are not touched here — an adopting server serves
            // the same device, it does not redefine it.
            tracing::info!(
                "ublk: adopting /dev/ublkb{id} — {} queue(s), depth {}, serving {} bytes",
                info.nr_hw_queues, info.queue_depth, capacity
            );
            (id, info.nr_hw_queues, info.queue_depth, capacity, info.flags)
        } else {
            let req_id = self.requested_dev_id.unwrap_or(u32::MAX);

            // Clean up orphaned device at the requested ID (ignore errors)
            if req_id != u32::MAX {
                let _ = submit_ctrl_cmd(
                    &mut ctrl_ring, ctrl_fd, UBLK_U_CMD_STOP_DEV, req_id, 0, 0, 0,
                );
                let _ = submit_ctrl_cmd(
                    &mut ctrl_ring, ctrl_fd, UBLK_U_CMD_DEL_DEV, req_id, 0, 0, 0,
                );
            }

            // Ask the kernel what it supports before asking it for anything. A
            // flag an older kernel does not know fails ADD_DEV outright, so an
            // unsupported UBLK_F_UPDATE_SIZE must cost the resize and not the
            // device (#19).
            let kernel_features = query_features(&mut ctrl_ring, ctrl_fd).unwrap_or(0);
            note_offered(kernel_features);
            let resizable = kernel_features & UBLK_F_UPDATE_SIZE != 0;
            let mut flags = UBLK_F_URING_CMD_COMP_IN_TASK | UBLK_F_CMD_IOCTL_ENCODE;
            if resizable {
                flags |= UBLK_F_UPDATE_SIZE;
            } else {
                tracing::info!(
                    "ublk: this kernel does not offer UBLK_F_UPDATE_SIZE — the device \
                     will not follow a volume resize"
                );
            }
            if kernel_features & UBLK_F_BATCH_IO != 0 && wants_batch(self.recoverable) {
                flags |= UBLK_F_BATCH_IO;
            }
            // Only for a device that can plan a request in place: for anything
            // else it would be a pread/pwrite per request and nothing gained.
            if kernel_features & UBLK_F_AUTO_BUF_REG != 0
                && kernel_features & UBLK_F_USER_COPY != 0
                && self.device.plans_in_place()
                && wants_zero_copy(self.recoverable)
            {
                flags |= UBLK_F_AUTO_BUF_REG | UBLK_F_USER_COPY;
            }
            if self.recoverable {
                if kernel_features & UBLK_F_USER_RECOVERY != 0 {
                    flags |= UBLK_F_USER_RECOVERY;
                    // Reissue rather than fail: what was in flight when the old
                    // server went is handed to the new one. On a root
                    // filesystem the difference is a pause versus an EIO.
                    if kernel_features & UBLK_F_USER_RECOVERY_REISSUE != 0 {
                        flags |= UBLK_F_USER_RECOVERY_REISSUE;
                    }
                } else {
                    tracing::warn!(
                        "ublk: this kernel does not offer UBLK_F_USER_RECOVERY — this \
                         device cannot be handed to another process, so whatever serves \
                         it cannot be restarted"
                    );
                }
            }

            let mut dev_info = UblkCtrlDevInfo {
                nr_hw_queues: nr_queues,
                queue_depth,
                max_io_buf_bytes: DEFAULT_MAX_IO_BYTES,
                dev_id: req_id,
                ublksrv_pid: std::process::id() as i32,
                flags,
                ..Default::default()
            };

            submit_ctrl_cmd(
                &mut ctrl_ring,
                ctrl_fd,
                UBLK_U_CMD_ADD_DEV,
                req_id,
                &mut dev_info as *mut UblkCtrlDevInfo as u64,
                std::mem::size_of::<UblkCtrlDevInfo>() as u32,
                0,
            )?;

            let assigned_id = dev_info.dev_id;
            self.dev_id.store(assigned_id as i32, Ordering::Relaxed);
            note_used(assigned_id, Some(dev_info.flags));
            tracing::info!("ublk: /dev/ublkb{assigned_id} uses {} (#505)", feature_names(dev_info.flags).join(", "));
            // What the kernel echoed back, not what was asked for.
            self.resizable
                .store(dev_info.flags & UBLK_F_UPDATE_SIZE != 0, Ordering::Relaxed);
            tracing::info!(
                "ublk device created: dev_id={}{}",
                assigned_id,
                if dev_info.flags & UBLK_F_USER_RECOVERY != 0 {
                    " (recoverable)"
                } else {
                    ""
                }
            );
            (assigned_id, nr_queues, queue_depth, capacity, dev_info.flags)
        };
        // Served in batch mode exactly when the device was made so (#505).
        let batch = dev_flags & UBLK_F_BATCH_IO != 0;
        // And zero copy (#505): both flags, or it is not a device this serves
        // that way. No other process makes one with only one of them here.
        let zero_copy = dev_flags & UBLK_F_AUTO_BUF_REG != 0 && dev_flags & UBLK_F_USER_COPY != 0;

        // --- SET_PARAMS ---
        //
        // Creation only. An adopted device already has its parameters, and
        // setting them again on a live device would be redefining something a
        // mounted filesystem is currently using.
        let sectors = capacity / 512;
        // An adopted device is the size its last server left it, which is not
        // the volume's when a grow never reached it (#883): taken for the
        // volume's, a later grow to that size told the kernel nothing.
        let known = self.adopt.and_then(kernel_sectors).unwrap_or(sectors);
        self.dev_sectors.store(known, Ordering::Relaxed);
        if known < sectors {
            tracing::warn!(
                "ublk: /dev/ublkb{assigned_id} is {} bytes and its volume {capacity}: a grow did not reach it (#883)",
                known * 512
            );
        }
        if self.adopt.is_none() {
        let bs_shift = block_size.trailing_zeros() as u8;
        // A volume presented at 512 is 512e (#228): its storage is 4096-byte
        // blocks underneath, and saying so keeps a filesystem's own I/O whole
        // blocks rather than read-modify-writes.
        let phys_shift = bs_shift.max(12);
        let max_sectors = DEFAULT_MAX_IO_BYTES / 512;

        let mut params = UblkParams {
            len: std::mem::size_of::<UblkParams>() as u32,
            types: UBLK_PARAM_TYPE_BASIC | UBLK_PARAM_TYPE_DISCARD,
            basic: UblkParamBasic {
                // **The cache is real, so say so.** Slab I/O goes through the
                // page cache (`FileDevice` does not use O_DIRECT) onto drives
                // whose own write cache is on. Declared write-through, the
                // kernel never sent FLUSH: an `fsync` in a guest filesystem
                // returned with nothing on the media, and `UBLK_IO_OP_FLUSH`
                // (which does `sync_all` on every slab the volume touches) was
                // never reached. The first node whose data survived a reboot
                // came back with fastetcd's redb "DB corrupted ... All roots
                // are corrupted" (#118). The flag is fixed at creation, so an
                // adopted device keeps what its creator declared.
                // FUA declared unless asked to measure without it: then the
                // kernel sends a write and FLUSHes, as before #409.
                attrs: if fua_by_flush() { UBLK_ATTR_VOLATILE_CACHE } else { UBLK_ATTR_VOLATILE_CACHE | UBLK_ATTR_FUA },
                logical_bs_shift: bs_shift,
                physical_bs_shift: phys_shift,
                io_opt_shift: 12, // 4096
                io_min_shift: phys_shift,
                max_sectors,
                chunk_sectors: 0,
                dev_sectors: sectors,
                virt_boundary_mask: 0,
            },
            discard: UblkParamDiscard {
                discard_alignment: 0,
                discard_granularity: block_size,
                max_discard_sectors: max_sectors,
                max_write_zeroes_sectors: max_sectors,
                max_discard_segments: 1,
                _reserved0: 0,
                _reserved1: 0,
            },
        };

        submit_ctrl_cmd(
            &mut ctrl_ring,
            ctrl_fd,
            UBLK_U_CMD_SET_PARAMS,
            assigned_id,
            &mut params as *mut UblkParams as u64,
            std::mem::size_of::<UblkParams>() as u32,
            0,
        )?;

        tracing::info!(
            "ublk params: capacity={}B, block_size={}B, sectors={}",
            capacity, block_size, sectors,
        );
        }

        // --- Open /dev/ublkcN ---
        // In containers, devtmpfs may not auto-create the char device node.
        // If it doesn't exist, read major:minor from sysfs and mknod it.
        let char_path = format!("/dev/ublkc{}", assigned_id);
        let char_file = {
            // First try: direct open (works on hosts with devtmpfs)
            let mut retries = 10u32;
            let opened = loop {
                match OpenOptions::new().read(true).write(true).open(&char_path) {
                    Ok(f) => break Some(f),
                    Err(_) if retries > 0 => {
                        retries -= 1;
                        std::thread::sleep(std::time::Duration::from_millis(100));
                    }
                    Err(_) => break None,
                }
            };

            match opened {
                Some(f) => f,
                None => {
                    // Fallback: create device node from sysfs major:minor
                    let sysfs = format!("/sys/class/ublk-char/ublkc{}/dev", assigned_id);
                    let dev_str = std::fs::read_to_string(&sysfs).map_err(|e| {
                        DriveError::Other(anyhow::anyhow!(
                            "{char_path} missing and sysfs {sysfs} unreadable: {e}"
                        ))
                    })?;
                    let parts: Vec<&str> = dev_str.trim().split(':').collect();
                    if parts.len() != 2 {
                        return Err(DriveError::Other(anyhow::anyhow!(
                            "bad sysfs dev format: {dev_str:?}"
                        )));
                    }
                    let major: u32 = parts[0].parse().map_err(|_| {
                        DriveError::Other(anyhow::anyhow!("bad major: {}", parts[0]))
                    })?;
                    let minor: u32 = parts[1].parse().map_err(|_| {
                        DriveError::Other(anyhow::anyhow!("bad minor: {}", parts[1]))
                    })?;

                    let c_path = std::ffi::CString::new(char_path.clone())
                        .map_err(|e| DriveError::Other(e.into()))?;
                    let dev = libc::makedev(major, minor);
                    let rc = unsafe {
                        libc::mknod(c_path.as_ptr(), libc::S_IFCHR | 0o666, dev)
                    };
                    if rc != 0 {
                        return Err(DriveError::Other(anyhow::anyhow!(
                            "mknod {} ({}:{}) failed: {}",
                            char_path, major, minor,
                            std::io::Error::last_os_error(),
                        )));
                    }
                    tracing::info!("mknod {} ({}:{})", char_path, major, minor);

                    OpenOptions::new().read(true).write(true).open(&char_path)
                        .map_err(|e| DriveError::Other(anyhow::anyhow!(
                            "failed to open {} after mknod: {e}", char_path
                        )))?
                }
            }
        };
        let char_fd = char_file.as_raw_fd();
        // The char device for the tasks of the copy path (#505): a task may
        // outlive the bounded wait at a stop, and must never read or write an
        // fd number since reused.
        let user_copy = if zero_copy {
            Some(Arc::new(char_file.try_clone().map_err(|e| {
                DriveError::Other(anyhow::anyhow!("{char_path}: a second handle for user copy: {e}"))
            })?))
        } else {
            None
        };

        let page_size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) } as libc::off_t;
        let desc_buf_size = queue_depth as usize * std::mem::size_of::<UblkIoDesc>();

        let mut desc_ptrs: Vec<*const UblkIoDesc> = Vec::with_capacity(nr_queues as usize);
        // Each queue's descriptors at its own offset: the kernel's
        // `ublk_max_cmd_buf_size()`, room for the deepest queue a device may
        // have, rounded to a page (#409). Queue q at q × that. At q × a page,
        // as this was, every queue past the first mapped queue 0's
        // descriptors — unseen while every device had one queue.
        let cmd_buf_stride = queue_cmd_buf_stride(page_size as usize) as libc::off_t;
        for q in 0..nr_queues {
            let mmap_offset = q as libc::off_t * cmd_buf_stride;
            let ptr = unsafe {
                libc::mmap(
                    std::ptr::null_mut(),
                    desc_buf_size,
                    libc::PROT_READ,
                    libc::MAP_SHARED | libc::MAP_POPULATE,
                    char_fd,
                    mmap_offset,
                )
            };
            if ptr == libc::MAP_FAILED {
                return Err(DriveError::Other(anyhow::anyhow!(
                    "mmap ublk queue {} descriptors failed: {}",
                    q, std::io::Error::last_os_error(),
                )));
            }
            desc_ptrs.push(ptr as *const UblkIoDesc);
        }

        // --- Spawn per-queue I/O worker threads ---
        // Workers must submit FETCH_REQ before START_DEV (kernel checks
        // nr_queues_ready == nr_hw_queues). Use a barrier for sync.
        let per_queue = threads_per_queue(dev_flags, queue_depth);
        if per_queue > 1 {
            tracing::info!("ublk: /dev/ublkb{assigned_id}: {per_queue} threads a queue, the tags split between them (PER_IO_DAEMON, #505)");
        }
        let startup_barrier = Arc::new(std::sync::Barrier::new(nr_queues as usize * per_queue as usize + 1));
        self.running.store(true, Ordering::SeqCst);

        let mut workers = Vec::with_capacity(nr_queues as usize * per_queue as usize);
        for q in 0..nr_queues {
          let track = QueueTrack::new(assigned_id, q, self.device.id().path.clone(), queue_depth);
          for part in 0..per_queue {
            // This thread's tags: an equal share of the queue's.
            let tags = (queue_depth as u32 * part as u32 / per_queue as u32) as u16
                ..(queue_depth as u32 * (part as u32 + 1) / per_queue as u32) as u16;
            let device = self.device.clone();
            let running = self.running.clone();
            let taken = self.taken.clone();
            let raw_char_fd = char_fd;
            let desc_base = SendPtr(desc_ptrs[q as usize]);
            let depth = queue_depth;
            let max_io = DEFAULT_MAX_IO_BYTES as usize;
            let rt_handle = tokio::runtime::Handle::current();
            let barrier = startup_barrier.clone();
            let track = track.clone();
            let user_copy = user_copy.clone();

            let handle = std::thread::Builder::new()
                .name(if per_queue > 1 { format!("ublk-q{q}.{part}") } else { format!("ublk-q{}", q) })
                .spawn(move || {
                    let desc_base = desc_base;
                    queue_worker(
                        q, raw_char_fd, desc_base.0, depth, max_io,
                        device, running, rt_handle, barrier, track, batch, tags, taken, user_copy,
                    );
                })
                .map_err(|e| DriveError::Other(anyhow::anyhow!(
                    "failed to spawn ublk queue {} worker: {e}", q
                )))?;

            workers.push(handle);
          }
        }

        // Only the workers and their tasks hold it from here: DEL_DEV waits
        // for every handle on the char device.
        drop(user_copy);

        // Wait for all workers to submit their initial FETCH_REQs
        startup_barrier.wait();

        // --- The device goes live (all queues now registered with kernel) ---
        //
        // Creating: START_DEV. Adopting: END_USER_RECOVERY. Both carry the
        // server's pid in data[0], and both mean the same thing to the kernel
        // — there is a server here now, hand it the queues.
        let (go_live, what) = if self.adopt.is_some() {
            (UBLK_U_CMD_END_USER_RECOVERY, "recovered")
        } else {
            (UBLK_U_CMD_START_DEV, "started")
        };
        submit_ctrl_cmd(
            &mut ctrl_ring, ctrl_fd, go_live,
            assigned_id, 0, 0,
            std::process::id() as u64,
        )?;
        tracing::debug!("ublk: /dev/ublkb{assigned_id} {what}");
        // Served from here; a boot device is the node's (#299).
        note_serving(assigned_id, self.is_boot());
        // mknod /dev/ublkbN block device if not present (container workaround)
        let blk_path = format!("/dev/ublkb{}", assigned_id);
        if !std::path::Path::new(&blk_path).exists() {
            let sysfs = format!("/sys/block/ublkb{}/dev", assigned_id);
            if let Ok(dev_str) = std::fs::read_to_string(&sysfs) {
                let parts: Vec<&str> = dev_str.trim().split(':').collect();
                if let (Some(Ok(maj)), Some(Ok(min))) = (
                    parts.first().map(|s| s.parse::<u32>()),
                    parts.get(1).map(|s| s.parse::<u32>()),
                ) {
                    let c_path = std::ffi::CString::new(blk_path.clone()).unwrap();
                    let dev = libc::makedev(maj, min);
                    if unsafe { libc::mknod(c_path.as_ptr(), libc::S_IFBLK | 0o666, dev) } == 0 {
                        tracing::info!("mknod {} ({}:{})", blk_path, maj, min);
                    }
                }
            }
        }
        // Before anything can mount it: a filesystem's files take the value
        // when they are opened. An adopted device keeps what it was given.
        if self.adopt.is_none() {
            set_read_ahead(assigned_id);
        }
        self.live.store(true, Ordering::Release);
        tracing::info!("ublk device started: {}", blk_path);

        // --- Wait for shutdown signal ---
        //
        // Or for the device to be taken away by another process (#299): its
        // DEL_DEV waits until this server lets go of /dev/ublkcN, so the
        // server lets go at once (sending no STOP_DEV/DEL_DEV of its own).
        loop {
            tokio::select! {
                _ = shutdown.changed() => break,
                _ = tokio::time::sleep(std::time::Duration::from_millis(200)) => {
                    if self.taken.load(Ordering::SeqCst) {
                        tracing::warn!("ublk: /dev/ublkb{assigned_id} was taken away: letting go of it (#299)");
                        break;
                    }
                }
            }
        }

        // A recoverable device is **let go of**, not stopped.
        //
        // STOP_DEV tears the device down: the kernel shuts the block device,
        // and every filesystem mounted on it takes write errors on the way
        // out —
        //
        //     EXT4-fs (ublkb4): shut down requested (2)
        //     I/O error, dev ublkb4, sector 120 op 0x1:(WRITE)
        //     JBD2: I/O error when updating journal superblock
        //
        // — after which there is nothing left to recover and no successor can
        // adopt anything. That is right for a server that is finished with a
        // device and wrong for one being handed over, and asking for
        // UBLK_F_USER_RECOVERY at creation is precisely the statement that
        // this device outlives its server. So honour it: close the queues,
        // release the char device, and leave. The kernel sees the server go,
        // quiesces the device, and holds it for whoever comes next.
        //
        // The filesystems stay mounted throughout. They pause while the device
        // is quiesced and resume when recovery completes, which is the whole
        // point of a handover — a node whose root is on one of these cannot
        // unmount it to be polite.
        // Adopted devices too: this server inherited a device that was created
        // recoverable, and handing it on is the same act as handing it over
        // was. A node upgrades its engine by doing this repeatedly.
        let recoverable = (self.recoverable || self.adopt.is_some()) && !self.for_good.load(Ordering::SeqCst);
        // Whatever ends now is this engine's own doing (#299).
        note_stopping(assigned_id);
        if recoverable {
            tracing::info!(
                "ublk: releasing /dev/ublkb{assigned_id} for recovery (not stopping it)"
            );
            self.running.store(false, Ordering::SeqCst);
        } else {
            tracing::info!("ublk server shutting down");
            // --- STOP_DEV, with the queues still being served ---
            //
            // STOP_DEV tears the disk down, and tearing it down writes back
            // the device's dirty pages first — through this server. The
            // workers used to be told to stop *before* this, so those writes
            // were never answered: STOP_DEV never returned, the device stayed
            // with writes in flight, and every `sync` on the node hung behind
            // it (R230, 2026-09-24: `inflight 0 6`, an engine thread in
            // `submit_bio_wait`). So the workers keep serving until the kernel
            // has aborted their queues, which is what STOP_DEV returning
            // means, and are only then told to go.
            // Not a device another process took away (#299): its id may be
            // another device's by now.
            if !self.taken.load(Ordering::SeqCst) {
                let _ = submit_ctrl_cmd(
                    &mut ctrl_ring, ctrl_fd, UBLK_U_CMD_STOP_DEV, assigned_id, 0, 0, 0,
                );
            }
            self.running.store(false, Ordering::SeqCst);
        }

        // Wait for all workers to exit, with this runtime still running: a
        // worker waits for its requests' tasks, and on the one thread a node's
        // export runs on (#522) they run only when this yields. A blocking
        // join here held them all back: every handover with a request in
        // flight on any device waited out the worker's 5 s (#538).
        join_workers(workers).await;

        // Release every reference to /dev/ublkcN BEFORE DEL_DEV: the kernel's
        // synchronous DEL_DEV blocks until the char device is fully released
        // (mmaps and fds), so issuing it while we still hold them deadlocks
        // the shutdown.
        //
        // For a recoverable device this release *is* the handover: dropping
        // the last reference is what tells the kernel the server has gone.
        for desc_ptr in &desc_ptrs {
            unsafe {
                libc::munmap(*desc_ptr as *mut libc::c_void, desc_buf_size);
            }
        }
        drop(char_file);
        note_used(assigned_id, None);

        if recoverable {
            tracing::info!("ublk device /dev/ublkb{assigned_id} released");
            return Ok(());
        }

        // --- DEL_DEV ---
        if self.taken.load(Ordering::SeqCst) {
            tracing::info!("ublk: /dev/ublkb{assigned_id} was taken away by another process; not deleting that id (#299)");
            return Ok(());
        }
        let _ = submit_ctrl_cmd(
            &mut ctrl_ring, ctrl_fd, UBLK_U_CMD_DEL_DEV, assigned_id, 0, 0, 0,
        );

        tracing::info!("ublk device /dev/ublkb{} removed", assigned_id);
        // ctrl_file dropped here, closing its fd
        Ok(())
    }
}

// ===========================================================================
// Control command submission
// ===========================================================================

/// Submit a control command on `/dev/ublk-control` and wait for the CQE.
/// The ublk features this kernel offers and the ones the engine's devices
/// use (#505), for the log and health.
#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct FeatureReport {
    /// What `GET_FEATURES` answered, by name; absent until a device was made.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub offered: Option<Vec<&'static str>>,
    /// What the devices served now were created with (an adopted device's
    /// flags are its creator's), by name, the union across devices.
    pub used: Vec<&'static str>,
    /// io_uring rings built with SINGLE_ISSUER + DEFER_TASKRUN, and plain.
    pub rings_tuned: u64,
    pub rings_plain: u64,
    /// On zero-copy devices: requests that went straight to the drive, took
    /// the copy path, and were planned in place but had to go round again on
    /// the copy path (an error, a short count: #505).
    pub in_place: u64,
    pub copied: u64,
    pub in_place_retried: u64,
}

/// `UBLK_F_*` bits by name (7.2's uapi).
const FEATURE_NAMES: [(u64, &str); 20] = [
    (1 << 0, "SUPPORT_ZERO_COPY"),
    (1 << 1, "URING_CMD_COMP_IN_TASK"),
    (1 << 2, "NEED_GET_DATA"),
    (1 << 3, "USER_RECOVERY"),
    (1 << 4, "USER_RECOVERY_REISSUE"),
    (1 << 5, "UNPRIVILEGED_DEV"),
    (1 << 6, "CMD_IOCTL_ENCODE"),
    (1 << 7, "USER_COPY"),
    (1 << 8, "ZONED"),
    (1 << 9, "USER_RECOVERY_FAIL_IO"),
    (1 << 10, "UPDATE_SIZE"),
    (1 << 11, "AUTO_BUF_REG"),
    (1 << 12, "QUIESCE"),
    (1 << 13, "PER_IO_DAEMON"),
    (1 << 14, "BUF_REG_OFF_DAEMON"),
    (1 << 15, "BATCH_IO"),
    (1 << 16, "INTEGRITY"),
    (1 << 17, "SAFE_STOP_DEV"),
    (1 << 18, "NO_AUTO_PART_SCAN"),
    (1 << 19, "SHMEM_ZC"),
];

/// A `UBLK_F_*` mask by name; bits this build does not know as `bit<N>`.
pub fn feature_names(mask: u64) -> Vec<&'static str> {
    let mut out: Vec<&'static str> = FEATURE_NAMES.iter().filter(|(b, _)| mask & b != 0).map(|(_, n)| *n).collect();
    let known: u64 = FEATURE_NAMES.iter().map(|(b, _)| b).sum();
    if mask & !known != 0 {
        out.push("unknown bits");
    }
    out
}

static OFFERED: std::sync::Mutex<Option<u64>> = std::sync::Mutex::new(None);
static USED: std::sync::Mutex<Option<std::collections::HashMap<u32, u64>>> = std::sync::Mutex::new(None);

/// Record what the kernel offered (once a device asked).
fn note_offered(mask: u64) {
    let mut o = OFFERED.lock().unwrap_or_else(|e| e.into_inner());
    if *o != Some(mask) {
        tracing::info!("ublk: this kernel offers {} (#505)", feature_names(mask).join(", "));
    }
    *o = Some(mask);
}

/// Record a device's flags while it is served; `None` when it goes.
fn note_used(dev_id: u32, flags: Option<u64>) {
    let mut u = USED.lock().unwrap_or_else(|e| e.into_inner());
    let m = u.get_or_insert_with(std::collections::HashMap::new);
    match flags {
        Some(f) => {
            m.insert(dev_id, f);
        }
        None => {
            m.remove(&dev_id);
        }
    }
}

/// What is offered and used now (#505).
pub fn feature_report() -> FeatureReport {
    let offered = OFFERED.lock().unwrap_or_else(|e| e.into_inner()).map(feature_names);
    let used_mask = USED
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
        .map(|m| m.values().fold(0u64, |a, f| a | f))
        .unwrap_or(0);
    let (rings_tuned, rings_plain) = crate::drive::ringsetup::counts();
    FeatureReport {
        offered,
        used: feature_names(used_mask),
        rings_tuned,
        rings_plain,
        in_place: IN_PLACE.load(Ordering::Relaxed),
        copied: COPIED.load(Ordering::Relaxed),
        in_place_retried: IN_PLACE_RETRIED.load(Ordering::Relaxed),
    }
}

/// Ask the kernel for its `UBLK_F_*` feature mask.
///
/// Older kernels do not implement `GET_FEATURES` at all; that is not an error
/// here, it just means no optional feature can be negotiated.
/// Who is serving `/dev/ublkbN`, according to the kernel.
///
/// `None` if there is no such device; `Some(0)` if it exists with no server,
/// which is what an orphan looks like after its server died.
///
/// The kernel's own record, written at `ADD_DEV`. It is the only trustworthy
/// answer to "who has to stand down before I can take this over" — a pid file
/// would be a guess about a process that may already have been replaced.
/// Wait until every device is serving again, or say which are not.
///
/// A thread that has not exited is a thread that reached its I/O loop; it is
/// not a device the kernel will accept reads on. Recovery finishes when
/// END_USER_RECOVERY brings the device back to LIVE, and until then a read of
/// a filesystem on it fails — which is how an engine that had just adopted six
/// devices could not create a directory on one of them, and died with EIO on
/// the filesystem it was serving itself.
///
/// Returns the ids that never came back, empty meaning all of them did.
pub fn wait_live(dev_ids: &[u32], timeout: std::time::Duration) -> DriveResult<Vec<u32>> {
    let deadline = std::time::Instant::now() + timeout;
    loop {
        let mut pending = Vec::new();
        for &id in dev_ids {
            if dev_state(id)? != Some(UBLK_S_DEV_LIVE) {
                pending.push(id);
            }
        }
        if pending.is_empty() || std::time::Instant::now() >= deadline {
            return Ok(pending);
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
}

/// Wait until every device of `dev_ids` that still exists is quiesced, its
/// server gone and its I/O held: what an adopter can take. The ones that are
/// not within `timeout`.
pub fn wait_quiesced(dev_ids: &[u32], timeout: std::time::Duration) -> DriveResult<Vec<u32>> {
    let deadline = std::time::Instant::now() + timeout;
    loop {
        let mut pending = Vec::new();
        for &id in dev_ids {
            if !matches!(dev_state(id)?, Some(UBLK_S_DEV_QUIESCED) | None) {
                pending.push(id);
            }
        }
        if pending.is_empty() || std::time::Instant::now() >= deadline {
            return Ok(pending);
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
}

/// The device's state, or `None` if there is no such device.
pub fn dev_state(dev_id: u32) -> DriveResult<Option<u16>> {
    let ctrl = OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/ublk-control")
        .map_err(|e| {
            DriveError::Other(anyhow::anyhow!(
                "cannot open /dev/ublk-control: {e} (is ublk_drv loaded?)"
            ))
        })?;
    let mut ring: IoUring<squeue::Entry128> = IoUring::builder()
        .build(8)
        .map_err(|e| DriveError::Other(anyhow::anyhow!("io_uring create failed: {e}")))?;
    let mut info = UblkCtrlDevInfo::default();
    match submit_ctrl_cmd(
        &mut ring,
        ctrl.as_raw_fd(),
        UBLK_U_CMD_GET_DEV_INFO,
        dev_id,
        &mut info as *mut UblkCtrlDevInfo as u64,
        std::mem::size_of::<UblkCtrlDevInfo>() as u32,
        0,
    ) {
        Ok(_) => Ok(Some(info.state)),
        Err(_) => Ok(None),
    }
}

pub fn server_pid(dev_id: u32) -> DriveResult<Option<i32>> {
    let ctrl = OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/ublk-control")
        .map_err(|e| {
            DriveError::Other(anyhow::anyhow!(
                "cannot open /dev/ublk-control: {e} (is ublk_drv loaded?)"
            ))
        })?;
    let mut ring: IoUring<squeue::Entry128> = IoUring::builder()
        .build(8)
        .map_err(|e| DriveError::Other(anyhow::anyhow!("io_uring create failed: {e}")))?;
    let mut info = UblkCtrlDevInfo::default();
    match submit_ctrl_cmd(
        &mut ring,
        ctrl.as_raw_fd(),
        UBLK_U_CMD_GET_DEV_INFO,
        dev_id,
        &mut info as *mut UblkCtrlDevInfo as u64,
        std::mem::size_of::<UblkCtrlDevInfo>() as u32,
        0,
    ) {
        Ok(_) => Ok(Some(info.ublksrv_pid)),
        // No such device is an answer, not a failure.
        Err(_) => Ok(None),
    }
}

/// The ids among `wanted` that are in `live` (#605): a device someone else
/// already made — the node-data set /init serves at a fixed id — which a
/// fresh export of the same id would collide with.
pub fn clashes(wanted: &[u32], live: &[u32]) -> Vec<u32> {
    let mut c: Vec<u32> = wanted.iter().copied().filter(|w| live.contains(w)).collect();
    c.sort_unstable();
    c.dedup();
    c
}

/// Ask whoever is serving these devices to stand down, and wait until it has.
///
/// **This is the handover, not a hunt.** The kernel will not run two servers
/// for one device, so a takeover begins by ending the one in place — and the
/// kernel is asked who that is rather than guessed at. `SIGTERM` first,
/// because the outgoing server has a slab to flush; `SIGKILL` only if it will
/// not leave, because a device held by a half-dead server is worse than one
/// whose server was shot.
///
/// Several devices usually share a server — the initramfs engine serves four
/// from one process — so the pids are collected and asked once.
/// Every ublk device the kernel currently has, by id.
///
/// Read from sysfs, because the kernel is the only party that knows: a device
/// outlives the process that created it, which is the whole basis of the
/// handover.
pub fn devices() -> DriveResult<Vec<u32>> {
    let mut ids = Vec::new();
    let dir = match std::fs::read_dir("/sys/class/ublk-char") {
        Ok(d) => d,
        // No ublk driver loaded, or no devices: not an error, just none.
        Err(_) => return Ok(ids),
    };
    for entry in dir.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if let Some(n) = name.strip_prefix("ublkc") {
            if let Ok(id) = n.parse::<u32>() {
                ids.push(id);
            }
        }
    }
    ids.sort_unstable();
    Ok(ids)
}

/// Stop and delete a device: what `ublk del -n <id>` does (#135). For a
/// device nobody serves, which nothing else will ever take down: a test's,
/// whose server died. Never a node's own: a quiesced device with no server is
/// the handover's gap, and the next engine adopts it.
pub fn remove(dev_id: u32) -> DriveResult<()> {
    note_stopping(dev_id);
    let ctrl = OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/ublk-control")
        .map_err(|e| DriveError::Other(anyhow::anyhow!("cannot open /dev/ublk-control: {e} (is ublk_drv loaded?)")))?;
    let mut ring: IoUring<squeue::Entry128> = IoUring::builder()
        .build(8)
        .map_err(|e| DriveError::Other(anyhow::anyhow!("io_uring create failed: {e}")))?;
    // STOP first: DEL waits for a started device to stop. A device that was
    // never started (or is stopped) refuses STOP, which is fine.
    let _ = submit_ctrl_cmd(&mut ring, ctrl.as_raw_fd(), UBLK_U_CMD_STOP_DEV, dev_id, 0, 0, 0);
    submit_ctrl_cmd(&mut ring, ctrl.as_raw_fd(), UBLK_U_CMD_DEL_DEV, dev_id, 0, 0, 0)
        .map(|_| ())
        .map_err(|e| DriveError::Other(anyhow::anyhow!("deleting /dev/ublkb{dev_id}: {e}")))
}

/// Remove the devices among `ids` whose server is gone (#763), and say
/// which: in the initramfs, a device on an id this boot wants with no live
/// server is an engine of this boot that stopped (a fallback's predecessor,
/// whose devices were released for recovery) and that nothing will adopt.
/// One a live process serves (#605: the node-data set) is never touched.
/// Returns the ids removed and those still live.
pub fn clear_orphans(ids: &[u32]) -> (Vec<u32>, Vec<u32>) {
    let dead: Vec<u32> = orphans().unwrap_or_default().into_iter().map(|(id, _)| id).collect();
    let mut removed = Vec::new();
    let mut live = Vec::new();
    for &id in ids {
        if !dead.contains(&id) {
            live.push(id);
            continue;
        }
        match remove(id) {
            Ok(()) => removed.push(id),
            Err(e) => {
                tracing::warn!("/dev/ublkb{id}: its server is gone and it would not be removed: {e}");
                live.push(id);
            }
        }
    }
    (removed, live)
}

/// Devices whose server process is gone (#135): `(id, the pid it had)`. A
/// report only; whether to remove one is the caller's (see [`remove`]).
pub fn orphans() -> DriveResult<Vec<(u32, i32)>> {
    let mut out = Vec::new();
    for id in devices()? {
        let pid = server_pid(id)?.unwrap_or(-1);
        if pid <= 0 || !std::path::Path::new(&format!("/proc/{pid}")).exists() {
            out.push((id, pid));
        }
    }
    Ok(out)
}

/// Devices served by the same processes as `dev_ids`, but not in that list.
///
/// Standing a server down stops **every** device it serves, not the ones the
/// caller happened to name. Anything here is a device that would be left with
/// no server at all — its filesystem stays mounted and every I/O to it returns
/// EIO, at a moment when the node has no way to recover it.
pub fn also_served_by(dev_ids: &[u32]) -> DriveResult<Vec<u32>> {
    let mut pids: Vec<i32> = Vec::new();
    for &id in dev_ids {
        if let Some(pid) = server_pid(id)? {
            if pid > 0 && pid != std::process::id() as i32 && !pids.contains(&pid) {
                pids.push(pid);
            }
        }
    }
    if pids.is_empty() {
        return Ok(Vec::new());
    }
    let mut orphans = Vec::new();
    for id in devices()? {
        if dev_ids.contains(&id) {
            continue;
        }
        if let Some(pid) = server_pid(id)? {
            if pids.contains(&pid) {
                orphans.push(id);
            }
        }
    }
    Ok(orphans)
}

pub fn stand_down(dev_ids: &[u32], grace: std::time::Duration) -> DriveResult<Vec<i32>> {
    let mut pids: Vec<i32> = Vec::new();
    for &id in dev_ids {
        if let Some(pid) = server_pid(id)? {
            // Zero is an already-orphaned device; ourselves would be the
            // handover ending itself.
            //
            // And never pid 1. A ublk server is never init, so a device
            // reporting init as its server is reporting something stale or
            // wrong — and SIGTERM to init is not a signal, it is a shutdown
            // request. On this node that means PID 1 begins powering the
            // machine off in the middle of a storage handover, which presents
            // as "Kernel panic - Attempted to kill init" at the exact moment
            // the devices change hands, with nothing in any log to say why.
            if pid == 1 {
                tracing::error!(
                    "ublk: /dev/ublkb{id} names pid 1 as its server, which cannot be true \
                     — not signalling it. The handover will wait for this device instead \
                     of shutting the node down."
                );
                continue;
            }
            if pid > 0 && pid != std::process::id() as i32 && !pids.contains(&pid) {
                pids.push(pid);
            }
        }
    }
    if pids.is_empty() {
        return Ok(pids);
    }

    for &pid in &pids {
        tracing::info!("ublk: asking server {pid} to stand down");
        // SAFETY: kill on a pid the kernel just reported.
        unsafe { libc::kill(pid, libc::SIGTERM) };
    }

    // Wait for the *devices*, not for the process.
    //
    // What adoption needs is every device quiesced, and the kernel says so
    // directly. Whether the old server has finished exiting afterwards is its
    // own business: a process that has released every char device is holding
    // nothing, and waiting for it to tidy up is waiting for nothing.
    //
    // That distinction was fifteen seconds of a thirty-nine second boot. The
    // incumbent released all seven devices in under seven seconds and then sat
    // there; stand_down burned its entire grace on the pid, killed it, and
    // recovery itself took 0.6s. The node was waiting on a formality.
    let deadline = std::time::Instant::now() + grace;
    let mut killed = false;
    loop {
        let pending: Vec<u32> = dev_ids
            .iter()
            .copied()
            .filter(|&id| !matches!(dev_state(id), Ok(Some(UBLK_S_DEV_QUIESCED)) | Ok(None)))
            .collect();
        if pending.is_empty() {
            tracing::info!("ublk: {} device(s) quiesced and ready to adopt", dev_ids.len());
            return Ok(pids);
        }

        if std::time::Instant::now() >= deadline {
            // SAFETY: signal 0 asks whether it is there without touching it.
            let alive: Vec<i32> = pids
                .iter()
                .copied()
                .filter(|&p| unsafe { libc::kill(p, 0) == 0 })
                .collect();
            if !killed && !alive.is_empty() {
                // Only now, and only because a device is still not quiesced —
                // which is the one thing that actually blocks the handover.
                for pid in alive {
                    tracing::warn!(
                        "ublk: {} device(s) still not quiesced and server {pid} is still \
                         running; killing it",
                        pending.len()
                    );
                    // SAFETY: as above.
                    unsafe { libc::kill(pid, libc::SIGKILL) };
                }
                killed = true;
                // A short second chance: SIGKILL closes the char devices, and
                // the kernel quiesces on that.
                std::thread::sleep(std::time::Duration::from_millis(500));
                continue;
            }
            tracing::warn!(
                "ublk: {} device(s) never quiesced: {}",
                pending.len(),
                pending.iter().map(|d| format!("/dev/ublkb{d}")).collect::<Vec<_>>().join(", ")
            );
            return Ok(pids);
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
}

/// Wait for the servers `stand_down` signalled to be gone (#171).
///
/// A handover reads the slabs only after this: the incumbent flushes and
/// writes its records and slot-table entries on its way out, and anything it
/// allocated after a successor had read the slabs would be missing from the
/// successor's map — its slots looking free, to be handed out again. ublk
/// recovery holds the devices' I/O meanwhile, so waiting costs latency, never
/// data. A zombie has exited (its parent reaps it on its own time). After
/// `grace` a server still running is killed: everything it acknowledged is
/// already on the media, and the successor reconciles the rest.
pub fn wait_exited(pids: &[i32], grace: std::time::Duration) {
    let gone = |pid: i32| -> bool {
        match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
            Err(_) => true,
            // `pid (comm) S ...` — the state follows the last ')'.
            Ok(stat) => stat.rsplit_once(')').and_then(|(_, r)| r.trim_start().chars().next()) == Some('Z'),
        }
    };
    let started = std::time::Instant::now();
    let mut killed = false;
    loop {
        let alive: Vec<i32> = pids.iter().copied().filter(|&p| !gone(p)).collect();
        if alive.is_empty() {
            if !pids.is_empty() {
                tracing::info!(
                    "ublk: the previous server has exited ({:.1}s); reading the slabs",
                    started.elapsed().as_secs_f64()
                );
            }
            return;
        }
        if started.elapsed() >= grace {
            if killed {
                tracing::warn!("ublk: server(s) {alive:?} still present after SIGKILL; reading the slabs anyway");
                return;
            }
            for pid in &alive {
                tracing::warn!("ublk: server {pid} has not exited after {}s; killing it", grace.as_secs());
                // SAFETY: a pid the kernel named as a device's server.
                unsafe { libc::kill(*pid, libc::SIGKILL) };
            }
            killed = true;
            std::thread::sleep(std::time::Duration::from_secs(2));
            continue;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
}

fn query_features(
    ring: &mut IoUring<squeue::Entry128>,
    ctrl_fd: RawFd,
) -> DriveResult<u64> {
    let mut features: u64 = 0;
    submit_ctrl_cmd(
        ring,
        ctrl_fd,
        UBLK_U_CMD_GET_FEATURES,
        u32::MAX,
        &mut features as *mut u64 as u64,
        std::mem::size_of::<u64>() as u32,
        0,
    )?;
    Ok(features)
}

fn submit_ctrl_cmd(
    ring: &mut IoUring<squeue::Entry128>,
    ctrl_fd: RawFd,
    cmd_op: u32,
    dev_id: u32,
    addr: u64,
    len: u32,
    data: u64,
) -> DriveResult<i32> {
    let mut ctrl_cmd = UblkCtrlCmd::new(dev_id);
    ctrl_cmd.addr = addr;
    ctrl_cmd.len = len as u16;
    ctrl_cmd.data = data;

    // Copy struct bytes into the 80-byte cmd payload (zero-padded)
    let mut cmd_bytes = [0u8; 80];
    let src = ctrl_cmd.as_bytes();
    cmd_bytes[..src.len()].copy_from_slice(src);

    let sqe = opcode::UringCmd80::new(types::Fd(ctrl_fd), cmd_op)
        .cmd(cmd_bytes)
        .build();

    unsafe {
        ring.submission()
            .push(&sqe)
            .map_err(|_| DriveError::Other(anyhow::anyhow!("ublk ctrl SQ full")))?;
    }

    ring.submit_and_wait(1)
        .map_err(|e| DriveError::Other(anyhow::anyhow!("ublk ctrl submit: {e}")))?;

    let cqe = ring.completion().next()
        .ok_or_else(|| DriveError::Other(anyhow::anyhow!("ublk ctrl: no CQE")))?;

    let result = cqe.result();
    if result < 0 {
        return Err(DriveError::Other(anyhow::anyhow!(
            "ublk ctrl cmd {:#x} failed: {}",
            cmd_op,
            std::io::Error::from_raw_os_error(-result),
        )));
    }

    Ok(result)
}

// ===========================================================================
// Per-queue I/O worker (runs on a dedicated OS thread)
// ===========================================================================

/// `user_data` of the eventfd read that says requests have finished.
const WAKE: u64 = u64::MAX;
/// Batch I/O's commands (#505): the PREP, the multishot fetch, and each
/// COMMIT_IO_CMDS (this bit and a sequence number). A tag's own CQE carries
/// the tag, under 4096.
const BATCH_PREP: u64 = u64::MAX - 1;
const BATCH_FETCH: u64 = u64::MAX - 2;
const BATCH_COMMIT: u64 = 1 << 62;
/// A request's own I/O in place (#505): this bit and the tag.
const IN_PLACE_IO: u64 = 1 << 61;

/// Requests a device has been given and not yet answered, by tag (#337).
///
/// fastetcd on server3 (11.91) saw its fdatasync not return for 70 minutes
/// while every other volume and `/api/v1/health` were fine, and nothing in
/// the engine could say whether a FLUSH on its device was outstanding. Each
/// queue keeps, per tag, when its request was taken (0 = none) and its op:
/// two stores per request. [`stuck`] lists those older than a bound, for
/// health and the watchdog.
pub struct QueueTrack {
    dev_id: u32,
    queue: u16,
    device: String,
    since_ms: Vec<std::sync::atomic::AtomicU64>,
    op: Vec<std::sync::atomic::AtomicU8>,
}

/// One request a device has not answered.
#[derive(Debug, Clone, serde::Serialize)]
pub struct Stuck {
    pub device: String,
    pub ublk: String,
    pub queue: u16,
    pub tag: u16,
    pub op: &'static str,
    pub secs: f64,
}

static TRACKS: std::sync::LazyLock<std::sync::Mutex<Vec<std::sync::Weak<QueueTrack>>>> =
    std::sync::LazyLock::new(Default::default);

fn track_now_ms() -> u64 {
    static BASE: std::sync::LazyLock<std::time::Instant> = std::sync::LazyLock::new(std::time::Instant::now);
    // Offset so 0 never means "now" and an age can be made up (tests'
    // `backdate`) without going below it.
    BASE.elapsed().as_millis() as u64 + 1_000_000_000
}

impl QueueTrack {
    #[doc(hidden)]
    pub fn new(dev_id: u32, queue: u16, device: String, depth: u16) -> Arc<Self> {
        let t = Arc::new(QueueTrack {
            dev_id,
            queue,
            device,
            since_ms: (0..depth).map(|_| Default::default()).collect(),
            op: (0..depth).map(|_| Default::default()).collect(),
        });
        let mut all = TRACKS.lock().unwrap_or_else(|e| e.into_inner());
        all.retain(|w| w.strong_count() > 0);
        all.push(Arc::downgrade(&t));
        t
    }

    #[doc(hidden)]
    pub fn begin(&self, tag: u16, op: u8) {
        self.op[tag as usize].store(op, Ordering::Relaxed);
        self.since_ms[tag as usize].store(track_now_ms(), Ordering::Release);
    }

    #[doc(hidden)]
    pub fn end(&self, tag: u16) {
        self.since_ms[tag as usize].store(0, Ordering::Release);
    }

    /// Makes `tag`'s request look `secs` old (tests).
    #[doc(hidden)]
    pub fn backdate(&self, tag: u16, secs: u64) {
        let at = self.since_ms[tag as usize].load(Ordering::Acquire);
        self.since_ms[tag as usize].store(at.saturating_sub(secs * 1000).max(1), Ordering::Release);
    }
}

fn op_name(op: u8) -> &'static str {
    match op {
        UBLK_IO_OP_READ => "read",
        UBLK_IO_OP_WRITE => "write",
        UBLK_IO_OP_FLUSH => "flush",
        UBLK_IO_OP_DISCARD => "discard",
        UBLK_IO_OP_WRITE_ZEROES => "write-zeroes",
        _ => "other",
    }
}

// ---------------------------------------------------------------------------
// Devices taken away from under the engine (#299)
// ---------------------------------------------------------------------------

/// A device this engine served that someone else stopped or deleted (#299):
/// any process with CAP_SYS_ADMIN and `/dev/ublk-control` may send STOP_DEV
/// or DEL_DEV for any id, and the serving process has no veto. stormraid's
/// test did it to pvetest1's root (11.82): ext4 on it gave EIO from then on,
/// and nothing said why.
#[derive(Debug, Clone, serde::Serialize)]
pub struct Lost {
    pub ublk: String,
    /// The volume behind it (`volume:<id>`).
    pub device: String,
    /// Where it was mounted, when it was.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mount: Option<String>,
    /// `deleted` (its char device was gone when it was noticed) or
    /// `stopped`; a delete stops the device first, so it is most often
    /// noticed as `stopped`.
    pub how: &'static str,
    /// Unix seconds.
    pub since: u64,
    /// A boot device (the root, the node's mounted volumes): a mounted
    /// filesystem cannot be given a new device, so the node has failed.
    pub boot: bool,
}

static LOST: std::sync::Mutex<Vec<Lost>> = std::sync::Mutex::new(Vec::new());
static STOPPING: std::sync::Mutex<Vec<u32>> = std::sync::Mutex::new(Vec::new());
static BOOT_DEVICES: std::sync::Mutex<Vec<u32>> = std::sync::Mutex::new(Vec::new());

/// The engine is stopping this device itself: its aborts are not a loss.
fn note_stopping(dev_id: u32) {
    let mut s = STOPPING.lock().unwrap_or_else(|e| e.into_inner());
    if !s.contains(&dev_id) {
        s.push(dev_id);
    }
}

fn is_stopping(dev_id: u32) -> bool {
    STOPPING.lock().unwrap_or_else(|e| e.into_inner()).contains(&dev_id)
}

/// A device served now: whether it is a boot device, and no longer lost
/// (its id served again).
fn note_serving(dev_id: u32, boot: bool) {
    STOPPING.lock().unwrap_or_else(|e| e.into_inner()).retain(|d| *d != dev_id);
    LOST.lock().unwrap_or_else(|e| e.into_inner()).retain(|l| l.ublk != format!("/dev/ublkb{dev_id}"));
    let mut b = BOOT_DEVICES.lock().unwrap_or_else(|e| e.into_inner());
    b.retain(|d| *d != dev_id);
    if boot {
        b.push(dev_id);
    }
}

/// Where `dev` is mounted, from the mount table.
fn mount_of(dev: &str) -> Option<String> {
    let m = std::fs::read_to_string("/proc/self/mounts").ok()?;
    m.lines().find_map(|l| {
        let mut f = l.split_whitespace();
        (f.next() == Some(dev)).then(|| f.next().map(str::to_string)).flatten()
    })
}

/// A queue's commands came back aborted while the engine was not stopping
/// the device: someone else stopped or deleted it. Said once a device, at
/// ERROR (and FATAL on the console for a boot device), kept for health.
fn note_lost(dev_id: u32, device: &str) {
    let ublk = format!("/dev/ublkb{dev_id}");
    let mut l = LOST.lock().unwrap_or_else(|e| e.into_inner());
    if l.iter().any(|x| x.ublk == ublk) {
        return;
    }
    let how = if std::path::Path::new(&format!("/sys/class/ublk-char/ublkc{dev_id}")).exists() { "stopped" } else { "deleted" };
    let boot = BOOT_DEVICES.lock().unwrap_or_else(|e| e.into_inner()).contains(&dev_id);
    let mount = mount_of(&ublk);
    let since = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    tracing::error!(
        "ublk: {ublk} ({device}{}) was {how} by another process, not by this engine (#299): every read and \
         write on it now fails{}",
        mount.as_deref().map(|m| format!(", mounted on {m}")).unwrap_or_default(),
        if boot { "; it is one of this node's boot devices, which cannot be given back to a mounted filesystem: the node has failed and must be reinstalled or rebooted" } else { "; a new attach makes a new device" }
    );
    if boot {
        eprintln!(
            "FATAL: {ublk} ({device}{}) was {how} by another process (#299): this node's storage under it is gone; reboot or reinstall the node",
            mount.as_deref().map(|m| format!(", {m}")).unwrap_or_default()
        );
    }
    l.push(Lost { ublk, device: device.to_string(), mount, how, since, boot });
}

/// Devices taken away from under the engine (#299).
pub fn lost() -> Vec<Lost> {
    LOST.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

/// Forget a lost device (#299): its volume has a new device now.
pub fn forget_lost(device_path: &str) {
    LOST.lock().unwrap_or_else(|e| e.into_inner()).retain(|l| l.ublk != device_path);
}

/// The size of `/dev/ublkb{id}` as the kernel has it, in 512-byte sectors.
fn kernel_sectors(id: u32) -> Option<u64> {
    std::fs::read_to_string(format!("/sys/block/ublkb{id}/size")).ok()?.trim().parse().ok()
}

/// Whether `device_path` (`/dev/ublkbN`) is one of them.
pub fn is_lost(device_path: &str) -> bool {
    LOST.lock().unwrap_or_else(|e| e.into_inner()).iter().any(|l| l.ublk == device_path)
}

/// Every request a ublk device has held for `older_than` or more, oldest
/// first.
pub fn stuck(older_than: std::time::Duration) -> Vec<Stuck> {
    let now = track_now_ms();
    let bound = older_than.as_millis() as u64;
    let all: Vec<Arc<QueueTrack>> = {
        let all = TRACKS.lock().unwrap_or_else(|e| e.into_inner());
        all.iter().filter_map(|w| w.upgrade()).collect()
    };
    let mut out = Vec::new();
    for t in all {
        for (tag, since) in t.since_ms.iter().enumerate() {
            let since = since.load(Ordering::Acquire);
            if since == 0 || now.saturating_sub(since) < bound {
                continue;
            }
            out.push(Stuck {
                device: t.device.clone(),
                ublk: format!("/dev/ublkb{}", t.dev_id),
                queue: t.queue,
                tag: tag as u16,
                op: op_name(t.op[tag].load(Ordering::Relaxed)),
                secs: now.saturating_sub(since) as f64 / 1000.0,
            });
        }
    }
    out.sort_by(|a, b| b.secs.total_cmp(&a.secs));
    out
}

/// A request served: its result, and the tag's buffer back.
struct Done {
    tag: u16,
    result: i32,
    /// `None` for a request served in place: its buffer never left.
    buf: Option<Vec<u8>>,
}

/// A request on its way to the drive in place (#505): the I/O is in the
/// queue's ring, and what keeps it safe is held until its completion.
struct InPlaceIo {
    _plan: crate::drive::InPlace,
    op: u8,
    offset: u64,
    length: usize,
}

/// The copy path of a zero-copy device: `/dev/ublkcN` holds the request's data.
#[derive(Clone)]
struct UserCopy {
    char_dev: Arc<std::fs::File>,
    queue: u16,
}

/// [`serve`], with the data brought in from the kernel for a write and handed
/// to it after a read when the device is in user-copy mode (#505).
#[allow(clippy::too_many_arguments)]
async fn serve_request(
    device: &dyn BlockDevice,
    user_copy: Option<&UserCopy>,
    tag: u16,
    op: u8,
    fua: bool,
    offset: u64,
    length: usize,
    mut buf: Vec<u8>,
) -> (i32, Vec<u8>) {
    use std::os::unix::fs::FileExt;
    let Some(uc) = user_copy else {
        return serve(device, op, fua, offset, length, buf).await;
    };
    let pos = user_copy_pos(uc.queue, tag);
    if matches!(op, UBLK_IO_OP_READ | UBLK_IO_OP_WRITE) {
        COPIED.fetch_add(1, Ordering::Relaxed);
    }
    if op == UBLK_IO_OP_WRITE {
        if let Err(e) = uc.char_dev.read_exact_at(&mut buf[..length], pos) {
            tracing::error!("ublk write @{offset}+{length}: the data from the kernel: {e}");
            return (-(libc::EIO), buf);
        }
    }
    let (result, buf) = serve(device, op, fua, offset, length, buf).await;
    if op == UBLK_IO_OP_READ && result >= 0 {
        if let Err(e) = uc.char_dev.write_all_at(&buf[..length], pos) {
            tracing::error!("ublk read @{offset}+{length}: the data to the kernel: {e}");
            return (-(libc::EIO), buf);
        }
    }
    (result, buf)
}

/// The request's I/O in the queue's ring, on the buffer the kernel registered
/// at its tag (`addr` is an offset into that buffer: 0, the whole request).
fn in_place_sqe(fd: RawFd, write: bool, length: usize, tag: u16, at: u64) -> squeue::Entry128 {
    let sqe = if write {
        opcode::WriteFixed::new(types::Fd(fd), std::ptr::null(), length as u32, tag).offset(at).build()
    } else {
        opcode::ReadFixed::new(types::Fd(fd), std::ptr::null_mut(), length as u32, tag).offset(at).build()
    };
    sqe.user_data(IN_PLACE_IO | tag as u64).into()
}

/// Where requests served on the runtime hand their results back to the queue
/// thread (#264). Only that thread may issue the queue's io_uring commands,
/// so a task never commits its own request: it posts here and wakes the
/// thread through the eventfd, whose read is armed in the queue's ring.
struct Completions {
    list: std::sync::Mutex<Vec<Done>>,
    /// Held by every task as well as the thread, so the fd is never closed
    /// (and its number reused) while a late task may still write to it.
    efd: std::os::fd::OwnedFd,
    in_flight: std::sync::atomic::AtomicUsize,
}

impl Completions {
    fn post(&self, done: Done) {
        use std::os::fd::AsRawFd;
        self.list.lock().unwrap().push(done);
        let one = 1u64.to_ne_bytes();
        // An eventfd write fails only when the counter would overflow, and
        // then it already says "wake".
        unsafe { libc::write(self.efd.as_raw_fd(), one.as_ptr().cast(), 8) };
        self.in_flight.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Serve one request on the device. The buffer comes back with the result:
/// for a read it carries the data the kernel copies out at commit.
async fn serve(
    device: &dyn BlockDevice,
    op: u8,
    fua: bool,
    offset: u64,
    length: usize,
    mut buf: Vec<u8>,
) -> (i32, Vec<u8>) {
    let result = match op {
        UBLK_IO_OP_READ => match device.read(offset, &mut buf[..length]).await {
            Ok(_) => length as i32,
            Err(e) => {
                tracing::error!("ublk read @{}+{}: {e}", offset, length);
                -(libc::EIO)
            }
        },
        // A FUA write is durable when answered (#409): the device makes this
        // write durable, not everything before it.
        UBLK_IO_OP_WRITE if fua => match device.write_fua(offset, &buf[..length]).await {
            Ok(_) => length as i32,
            Err(e) => {
                tracing::error!("ublk write (FUA) @{}+{}: {e}", offset, length);
                -(libc::EIO)
            }
        },
        UBLK_IO_OP_WRITE => match device.write(offset, &buf[..length]).await {
            Ok(_) => length as i32,
            Err(e) => {
                tracing::error!("ublk write @{}+{}: {e}", offset, length);
                -(libc::EIO)
            }
        },
        UBLK_IO_OP_FLUSH => match device.flush().await {
            Ok(()) => 0,
            Err(e) => {
                tracing::error!("ublk flush: {e}");
                -(libc::EIO)
            }
        },
        UBLK_IO_OP_DISCARD => match device.discard(offset, length as u64).await {
            Ok(()) => 0,
            Err(e) => {
                tracing::error!("ublk discard @{}+{}: {e}", offset, length);
                -(libc::EIO)
            }
        },
        // A promise, not a hint (#171): the range must read back as zeros,
        // and a failure is reported, never swallowed. This used to be a
        // discard, which reclaims whole slots only and so left any partial
        // range as it was, and answered success even when it failed.
        UBLK_IO_OP_WRITE_ZEROES => match device.write_zeroes(offset, length as u64).await {
            Ok(()) => 0,
            Err(e) => {
                tracing::error!("ublk write-zeroes @{}+{}: {e}", offset, length);
                -(libc::EIO)
            }
        },
        _ => {
            tracing::warn!("ublk: unknown op {op}");
            -(libc::ENOTSUP)
        }
    };
    (result, buf)
}

/// Queue COMMIT_AND_FETCH_REQ for a tag: complete it and take the next.
fn push_commit(
    ring: &mut IoUring<squeue::Entry128>,
    char_fd: RawFd,
    queue_id: u16,
    tag: u16,
    result: i32,
    buf: &[u8],
    zero_copy: bool,
) {
    let addr = if zero_copy { 0 } else { buf.as_ptr() as u64 };
    let io_cmd = UblkIoCmd { q_id: queue_id, tag, result, addr };
    let mut cmd_bytes = [0u8; 80];
    let src = io_cmd.as_bytes();
    cmd_bytes[..src.len()].copy_from_slice(src);
    let sqe = opcode::UringCmd80::new(types::Fd(char_fd), UBLK_U_IO_COMMIT_AND_FETCH_REQ)
        .cmd(cmd_bytes)
        .addr(zero_copy.then(|| auto_reg_addr(tag)))
        .build()
        .user_data(tag as u64);
    unsafe {
        if ring.submission().push(&sqe).is_err() {
            tracing::error!("ublk queue {}: SQ full on commit", queue_id);
        }
    }
}

/// Arm the read on the completions eventfd.
fn arm_wake(ring: &mut IoUring<squeue::Entry128>, efd: RawFd, wake_buf: *mut u8) -> bool {
    let sqe = opcode::Read::new(types::Fd(efd), wake_buf, 8).build().user_data(WAKE);
    unsafe { ring.submission().push(&sqe.into()).is_ok() }
}

/// I/O worker loop for a single ublk queue.
///
/// Runs on its own OS thread with a dedicated io_uring ring, and **serves
/// every request the kernel hands it at once** (#264): each runs as a task on
/// the runtime, and the thread commits it when it finishes. It used to
/// `block_on` each request before looking at the next, so a device that
/// advertised a queue depth of 128 was served at depth one, and every FLUSH —
/// a drive-cache flush, tens of milliseconds on a spinning disk — stalled
/// every read and write on the volume behind it.
///
/// Ordering is the block layer's, as for any device with a queue: a FLUSH is
/// sent only once the writes it must cover have completed, and a filesystem
/// waits for a write's completion before anything that depends on it.
///
/// `STORMBLOCK_UBLK_SERIAL=1` restores one request at a time, for measuring
/// the difference; nothing else should set it.
#[allow(clippy::too_many_arguments)]
fn queue_worker(
    queue_id: u16,
    char_fd: RawFd,
    desc_base: *const UblkIoDesc,
    queue_depth: u16,
    max_io_bytes: usize,
    device: Arc<dyn BlockDevice>,
    running: Arc<AtomicBool>,
    rt_handle: tokio::runtime::Handle,
    startup_barrier: Arc<std::sync::Barrier>,
    track: Arc<QueueTrack>,
    batch: bool,
    tags: std::ops::Range<u16>,
    taken: Arc<AtomicBool>,
    char_dev: Option<Arc<std::fs::File>>,
) {
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    let zero_copy = char_dev.is_some();
    let user_copy = char_dev.map(|char_dev| UserCopy { char_dev, queue: queue_id });

    let serial = std::env::var("STORMBLOCK_UBLK_SERIAL").is_ok_and(|v| v == "1");

    // Room for a commit per tag and the wake read at once.
    let entries = (queue_depth as u32 + 1).next_power_of_two();
    // Built here, on the worker that submits to it (#505: SINGLE_ISSUER +
    // DEFER_TASKRUN when the kernel takes them).
    let mut ring: IoUring<squeue::Entry128> = match crate::drive::ringsetup::build(entries) {
        Ok((r, _)) => r,
        Err(e) => {
            tracing::error!("ublk queue {}: io_uring create failed: {e}", queue_id);
            startup_barrier.wait(); // unblock main even on failure
            return;
        }
    };

    // The table the kernel registers requests in, an index a tag (#505). With
    // no table every registration fails, which delivers each request with
    // NEED_REG_BUF: the copy path, and slower, not wrong.
    if zero_copy {
        if let Err(e) = ring.submitter().register_buffers_sparse(queue_depth as u32) {
            tracing::warn!("ublk queue {queue_id}: no buffer table, every request copied (#505): {e}");
        }
    }

    let efd = unsafe { libc::eventfd(0, libc::EFD_CLOEXEC) };
    if efd < 0 {
        tracing::error!(
            "ublk queue {}: eventfd failed: {}",
            queue_id, std::io::Error::last_os_error()
        );
        startup_barrier.wait();
        return;
    }
    let completions = Arc::new(Completions {
        list: std::sync::Mutex::new(Vec::new()),
        efd: unsafe { OwnedFd::from_raw_fd(efd) },
        in_flight: std::sync::atomic::AtomicUsize::new(0),
    });
    // The kernel writes into this when the eventfd is read. Leaked, eight
    // bytes per queue: an armed read can outlive the ring's drop by a moment
    // (the kernel cancels it asynchronously), and must never land in memory
    // that has been handed to something else.
    let wake_buf: *mut u8 = Box::leak(Box::new([0u8; 8])).as_mut_ptr();

    // Pre-allocate I/O buffers (one per tag). A tag's buffer moves into the
    // task serving it and comes back with the result; its heap allocation,
    // the address the kernel was given, never changes.
    // Indexed by tag; only this thread's tags have one (#505: a queue's tags
    // may be split between threads).
    let mut bufs: Vec<Vec<u8>> = (0..queue_depth)
        .map(|t| if tags.contains(&t) { vec![0u8; max_io_bytes] } else { Vec::new() })
        .collect();

    // Batch I/O (#505): every tag prepared with its buffer in one command
    // (answered before the device can start), the fetch buffer ring, and one
    // multishot fetch. COMMIT_IO_CMDS buffers live until their completion.
    let mut fetch: Option<crate::drive::ublk_batch::FetchRing> = None;
    let mut commits: std::collections::HashMap<u64, Vec<u8>> = std::collections::HashMap::new();
    let mut commit_seq: u64 = 0;
    if batch {
        use crate::drive::ublk_batch as b;
        let mut prep = Vec::with_capacity(queue_depth as usize * b::ELEM_BYTES);
        for tag in 0..queue_depth {
            if zero_copy {
                b::put_elem_auto(&mut prep, tag, 0);
            } else {
                b::put_elem(&mut prep, tag, 0, bufs[tag as usize].as_ptr() as u64);
            }
        }
        let sqe = if zero_copy {
            b::elems_auto_sqe(char_fd, b::UBLK_U_IO_PREP_IO_CMDS, queue_id, &prep, BATCH_PREP)
        } else {
            b::elems_sqe(char_fd, b::UBLK_U_IO_PREP_IO_CMDS, queue_id, &prep, BATCH_PREP)
        };
        let prepared = unsafe { ring.submission().push(&sqe).is_ok() }
            && ring.submit_and_wait(1).is_ok()
            && ring.completion().any(|c| c.user_data() == BATCH_PREP && c.result() == 0);
        drop(prep);
        if !prepared {
            tracing::error!("ublk queue {}: PREP_IO_CMDS failed (batch I/O)", queue_id);
            startup_barrier.wait();
            return;
        }
        let mut fr = match b::FetchRing::register(&ring, queue_id, queue_depth) {
            Ok(f) => f,
            Err(e) => {
                tracing::error!("ublk queue {}: the fetch buffer ring: {e}", queue_id);
                startup_barrier.wait();
                return;
            }
        };
        fr.provide();
        let sqe = b::fetch_sqe(char_fd, queue_id, fr.buf.len(), queue_id, BATCH_FETCH);
        if unsafe { ring.submission().push(&sqe).is_err() } {
            tracing::error!("ublk queue {}: SQ full on the batch fetch", queue_id);
            startup_barrier.wait();
            return;
        }
        fetch = Some(fr);
    } else {
        // Submit initial FETCH_REQ for this thread's tags — registers them with the kernel
        for tag in tags.clone() {
            if submit_io_fetch(&mut ring, char_fd, queue_id, tag, &bufs[tag as usize], zero_copy).is_err() {
                tracing::error!("ublk queue {}: initial FETCH_REQ failed for tag {}", queue_id, tag);
                startup_barrier.wait();
                return;
            }
        }
    }
    if !arm_wake(&mut ring, completions.efd.as_raw_fd(), wake_buf) {
        tracing::error!("ublk queue {}: could not arm the completion eventfd", queue_id);
        startup_barrier.wait();
        return;
    }

    if let Err(e) = ring.submit() {
        tracing::error!("ublk queue {}: initial submit failed: {e}", queue_id);
        startup_barrier.wait();
        return;
    }

    // Signal main thread: this queue's FETCH_REQs are submitted
    startup_barrier.wait();

    // I/O loop (START_DEV has been called by main thread after barrier)
    //
    // Bounded wait, not an indefinite one.
    //
    // `submit_and_wait(1)` sleeps until the kernel has something to say. On a
    // busy device that is the right thing and costs nothing; on an *idle* one
    // it means the worker never looks at `running` again, and a shutdown is
    // noticed only when some I/O happens to arrive. During a handover that is
    // the difference between releasing a device and never releasing it: six
    // devices with traffic stood down in seconds, the seventh — a
    // freshly-mounted, idle volume — never did, so the process could not exit,
    // and the successor spent its entire fifteen-second grace waiting before
    // killing it.
    //
    // A tenth of a second bounds how long a shutdown can go unnoticed. Ten
    // wakeups a second on a queue that is doing nothing is not a cost worth
    // measuring against a storage handover that hangs.
    let idle_wait = types::Timespec::new().sec(0).nsec(100_000_000);
    let wait_args = types::SubmitArgs::new().timespec(&idle_wait);
    // The device taken away by another process (#299): nothing more comes.
    let mut lost_here = false;
    // Requests on their way to the drive in place (#505), by tag.
    let mut in_place: Vec<Option<InPlaceIo>> = (0..queue_depth).map(|_| None).collect();
    // Whether the completion eventfd's read is on the ring (#752): a re-arm
    // the SQ had no room for is tried again each time round, and answers
    // waiting in the list are taken on a timed-out wait too, so a lost wake
    // delays a commit by the wait, never for ever.
    let mut wake_armed = true;
    while running.load(Ordering::Relaxed) {
        if lost_here {
            break;
        }
        if !wake_armed {
            wake_armed = arm_wake(&mut ring, completions.efd.as_raw_fd(), wake_buf);
        }
        let mut timed_out = false;
        match ring.submitter().submit_with_args(1, &wait_args) {
            Ok(_) => {}
            // The wait expired with nothing to do: go round, which is where
            // `running` is looked at, unless answers wait to be committed.
            Err(ref e) if e.raw_os_error() == Some(libc::ETIME) => {
                if !running.load(Ordering::Relaxed) {
                    break;
                }
                if completions.list.lock().unwrap().is_empty() {
                    continue;
                }
                timed_out = true;
            }
            Err(ref e) if e.raw_os_error() == Some(libc::EINTR) => continue,
            Err(e) => {
                if running.load(Ordering::Relaxed) {
                    tracing::error!("ublk queue {}: submit_and_wait: {e}", queue_id);
                }
                break;
            }
        }

        // Collect completions first (avoids double mutable borrow of ring)
        let cqes: Vec<(u64, i32, bool)> = ring.completion()
            .map(|cqe| (cqe.user_data(), cqe.result(), io_uring::cqueue::more(cqe.flags())))
            .collect();

        // Requests to serve this round: a tag's own CQE (FETCH/COMMIT_AND_
        // FETCH), or every tag a batch fetch wrote (#505).
        let mut arrived: Vec<u16> = Vec::new();
        // In place, and failed or cut short: the same request by the copy
        // path, which rides through a drive's reset, fails a leg or answers
        // the error, and finds the extent wherever it is by now (#505).
        let mut again: Vec<u16> = Vec::new();
        let mut done_now: Vec<Done> = Vec::new();
        for (user_data, res, more) in cqes {
            if user_data == WAKE {
                if res < 0 && res != -libc::EINTR && res != -libc::EAGAIN {
                    tracing::warn!("ublk queue {}: completion eventfd read: {}", queue_id, res);
                }
                done_now.extend(std::mem::take(&mut *completions.list.lock().unwrap()));
                wake_armed = arm_wake(&mut ring, completions.efd.as_raw_fd(), wake_buf);
                if !wake_armed {
                    tracing::error!("ublk queue {}: SQ full re-arming the eventfd; tried again each wait (#752)", queue_id);
                }
                continue;
            }
            if user_data == BATCH_FETCH {
                let Some(fr) = fetch.as_mut() else { continue };
                if res > 0 {
                    arrived.extend(fr.take(res as usize));
                }
                if res < 0 && res != -libc::ENOBUFS {
                    if res == -(libc::ENODEV) && running.load(Ordering::Relaxed) && !is_stopping(track.dev_id) {
                        note_lost(track.dev_id, &track.device);
                        taken.store(true, Ordering::SeqCst);
                        lost_here = true;
                    } else if res != -(libc::ENODEV) && running.load(Ordering::Relaxed) {
                        tracing::warn!("ublk queue {}: batch fetch ended: {}", queue_id, res);
                    }
                    continue;
                }
                if !more || res == -libc::ENOBUFS {
                    // The buffer back, and a fetch again.
                    fr.provide();
                    let sqe = crate::drive::ublk_batch::fetch_sqe(char_fd, queue_id, fr.buf.len(), queue_id, BATCH_FETCH);
                    if unsafe { ring.submission().push(&sqe).is_err() } {
                        tracing::error!("ublk queue {}: SQ full re-arming the batch fetch", queue_id);
                    }
                }
                continue;
            }
            if user_data & BATCH_COMMIT != 0 {
                let elems = commits.remove(&user_data);
                let sent = elems.as_ref().map(|e| e.len()).unwrap_or(0);
                if res < 0 {
                    if res != -(libc::ENODEV) {
                        tracing::warn!("ublk queue {}: COMMIT_IO_CMDS failed: {}", queue_id, res);
                    }
                } else if (res as usize) < sent {
                    // Partly taken: what was not is sent again.
                    if let Some(e) = elems {
                        let rest = e[res as usize..].to_vec();
                        commit_seq += 1;
                        let ud = BATCH_COMMIT | commit_seq;
                        let sqe = if zero_copy {
                            crate::drive::ublk_batch::elems_auto_sqe(
                                char_fd, crate::drive::ublk_batch::UBLK_U_IO_COMMIT_IO_CMDS, queue_id, &rest, ud)
                        } else {
                            crate::drive::ublk_batch::elems_sqe(
                                char_fd, crate::drive::ublk_batch::UBLK_U_IO_COMMIT_IO_CMDS, queue_id, &rest, ud)
                        };
                        commits.insert(ud, rest);
                        if unsafe { ring.submission().push(&sqe).is_err() } {
                            tracing::error!("ublk queue {}: SQ full re-sending a commit", queue_id);
                        }
                    }
                }
                continue;
            }
            if user_data & IN_PLACE_IO != 0 {
                let tag = user_data as u16;
                // Everything it held goes before the request is answered: the
                // write counts as completed before its FLUSH can be sent (#338).
                let Some(io) = in_place[tag as usize].take() else { continue };
                if res >= 0 && res as usize == io.length {
                    let length = io.length as i32;
                    drop(io);
                    IN_PLACE.fetch_add(1, Ordering::Relaxed);
                    track.end(tag);
                    done_now.push(Done { tag, result: length, buf: None });
                } else {
                    tracing::debug!(
                        "ublk queue {queue_id} tag {tag}: op {} @{}+{} in place gave {res}: by the copy path",
                        io.op, io.offset, io.length
                    );
                    drop(io);
                    IN_PLACE_RETRIED.fetch_add(1, Ordering::Relaxed);
                    again.push(tag);
                }
                continue;
            }
            let tag = user_data as u16;
            // Negative = device stopping or error
            if res < 0 {
                // Aborted while this engine was not stopping it: taken away
                // by another process (#299).
                if res == -(libc::ENODEV) && running.load(Ordering::Relaxed) && !is_stopping(track.dev_id) {
                    note_lost(track.dev_id, &track.device);
                    taken.store(true, Ordering::SeqCst);
                    lost_here = true;
                } else if res != -(libc::ENODEV) {
                    tracing::warn!(
                        "ublk queue {} tag {}: CQE error {}",
                        queue_id, tag, res,
                    );
                }
                continue;
            }
            arrived.push(tag);
        }

        let first_again = arrived.len();
        arrived.append(&mut again);
        for (nth, tag) in arrived.into_iter().enumerate() {
            // Read the I/O descriptor for this tag
            let desc = unsafe { &*desc_base.add(tag as usize) };
            let op = (desc.op_flags & 0xFF) as u8;
            let fua = desc.op_flags & UBLK_IO_F_FUA != 0;
            let offset = desc.start_sector * 512;
            let length = desc.nr_sectors as usize * 512;
            track.begin(tag, op);

            // In place when it can be, decided here and now (#505). A FUA
            // write is left to `write_fua`, which decides per drive.
            if zero_copy
                && !serial
                && nth < first_again
                && desc.op_flags & UBLK_IO_F_NEED_REG_BUF == 0
                && (op == UBLK_IO_OP_READ || (op == UBLK_IO_OP_WRITE && !fua))
            {
                let write = op == UBLK_IO_OP_WRITE;
                if let Some(plan) = device.plan_in_place(write, offset, length) {
                    if let Some((fd, base)) = plan.device.direct_fd() {
                        let sqe = in_place_sqe(fd, write, length, tag, base + plan.offset);
                        if unsafe { ring.submission().push(&sqe).is_ok() } {
                            in_place[tag as usize] = Some(InPlaceIo { _plan: plan, op, offset, length });
                            continue;
                        }
                    }
                }
            }

            let buf = std::mem::take(&mut bufs[tag as usize]);
            if serial {
                let (result, buf) = rt_handle.block_on(serve_request(&*device, user_copy.as_ref(), tag, op, fua, offset, length, buf));
                track.end(tag);
                done_now.push(Done { tag, result, buf: Some(buf) });
                continue;
            }
            completions.in_flight.fetch_add(1, Ordering::SeqCst);
            let device = device.clone();
            let completions = completions.clone();
            let track = track.clone();
            let user_copy = user_copy.clone();
            rt_handle.spawn(async move {
                let (result, buf) = serve_request(&*device, user_copy.as_ref(), tag, op, fua, offset, length, buf).await;
                track.end(tag);
                completions.post(Done { tag, result, buf: Some(buf) });
            });
        }

        // A wait that timed out with answers in the list: their wake was
        // lost (#752). Take them here; the wake, when it comes, finds none.
        if timed_out {
            done_now.extend(std::mem::take(&mut *completions.list.lock().unwrap()));
        }

        // Answer what finished: one COMMIT_IO_CMDS for all of it (#505), or a
        // COMMIT_AND_FETCH_REQ each.
        if !done_now.is_empty() {
            if batch {
                let mut elems = Vec::with_capacity(done_now.len() * crate::drive::ublk_batch::ELEM_BYTES);
                for d in done_now {
                    if let Some(b) = d.buf {
                        bufs[d.tag as usize] = b;
                    }
                    if zero_copy {
                        crate::drive::ublk_batch::put_elem_auto(&mut elems, d.tag, d.result);
                    } else {
                        crate::drive::ublk_batch::put_elem(&mut elems, d.tag, d.result, bufs[d.tag as usize].as_ptr() as u64);
                    }
                }
                commit_seq += 1;
                let ud = BATCH_COMMIT | commit_seq;
                let sqe = if zero_copy {
                    crate::drive::ublk_batch::elems_auto_sqe(
                        char_fd, crate::drive::ublk_batch::UBLK_U_IO_COMMIT_IO_CMDS, queue_id, &elems, ud)
                } else {
                    crate::drive::ublk_batch::elems_sqe(
                        char_fd, crate::drive::ublk_batch::UBLK_U_IO_COMMIT_IO_CMDS, queue_id, &elems, ud)
                };
                commits.insert(ud, elems);
                if unsafe { ring.submission().push(&sqe).is_err() } {
                    tracing::error!("ublk queue {}: SQ full on the batch commit", queue_id);
                }
            } else {
                for d in done_now {
                    if let Some(b) = d.buf {
                        bufs[d.tag as usize] = b;
                    }
                    push_commit(&mut ring, char_fd, queue_id, d.tag, d.result, &bufs[d.tag as usize], zero_copy);
                }
            }
        }
    }

    // A stand-down must not leave requests running on the device behind it:
    // a successor restores the slabs once this process has gone (#171), and a
    // write still landing then would be one it never saw. Bounded, inside the
    // stop budget (#105).
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    // The same for I/O in place (#505), whose completions only this ring has.
    // Nothing is answered: as with a task's, the kernel fails or reissues them.
    while in_place.iter().any(Option::is_some) && std::time::Instant::now() < deadline {
        let brief = types::Timespec::new().sec(0).nsec(10_000_000);
        let args = types::SubmitArgs::new().timespec(&brief);
        if let Err(e) = ring.submitter().submit_with_args(1, &args) {
            if !matches!(e.raw_os_error(), Some(libc::ETIME) | Some(libc::EINTR)) {
                tracing::warn!("ublk queue {queue_id}: waiting for I/O in place: {e}");
                break;
            }
        }
        for cqe in ring.completion() {
            // The batch commands' user_data has the bit above it set too.
            if cqe.user_data() & IN_PLACE_IO != 0 && cqe.user_data() & BATCH_COMMIT == 0 {
                in_place[cqe.user_data() as u16 as usize] = None;
            }
        }
    }
    if in_place.iter().any(Option::is_some) {
        tracing::warn!("ublk queue {queue_id}: I/O in place still running at exit");
    }
    while completions.in_flight.load(Ordering::SeqCst) > 0 {
        if std::time::Instant::now() >= deadline {
            tracing::warn!(
                "ublk queue {}: {} request(s) still running at exit",
                queue_id, completions.in_flight.load(Ordering::SeqCst)
            );
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(1));
    }

    tracing::info!("ublk queue {} worker exiting", queue_id);
}

/// Threads joined without holding up the runtime that awaits this.
async fn join_workers(workers: Vec<std::thread::JoinHandle<()>>) {
    for w in workers {
        while !w.is_finished() {
            tokio::time::sleep(std::time::Duration::from_millis(1)).await;
        }
        let _ = w.join();
    }
}

/// Submit a FETCH_REQ for one tag.
fn submit_io_fetch(
    ring: &mut IoUring<squeue::Entry128>,
    char_fd: RawFd,
    queue_id: u16,
    tag: u16,
    buf: &[u8],
    zero_copy: bool,
) -> DriveResult<()> {
    let io_cmd = UblkIoCmd {
        q_id: queue_id,
        tag,
        result: 0,
        addr: if zero_copy { 0 } else { buf.as_ptr() as u64 },
    };

    let mut cmd_bytes = [0u8; 80];
    let src = io_cmd.as_bytes();
    cmd_bytes[..src.len()].copy_from_slice(src);

    let sqe = opcode::UringCmd80::new(types::Fd(char_fd), UBLK_U_IO_FETCH_REQ)
        .cmd(cmd_bytes)
        .addr(zero_copy.then(|| auto_reg_addr(tag)))
        .build()
        .user_data(tag as u64);

    unsafe {
        ring.submission()
            .push(&sqe)
            .map_err(|_| DriveError::Other(anyhow::anyhow!("ublk SQ full")))?;
    }
    Ok(())
}

// ===========================================================================
// Tests
// ===========================================================================

#[cfg(test)]
mod tests {
    /// 12.84 on pvetest3 (#605): the set at 64, the engine's 81 exports 0..80.
    #[test]
    fn an_export_on_a_live_id_is_named() {
        let wanted: Vec<u32> = (0..81).collect();
        assert_eq!(super::clashes(&wanted, &[64]), vec![64]);
        assert!(super::clashes(&wanted, &[65535]).is_empty());
        assert!(super::clashes(&[], &[0, 1]).is_empty());
    }

    /// A worker waiting for a task on the runtime that waits for the worker
    /// (#538): on one thread a blocking join is the 5 s of every handover.
    #[test]
    fn workers_are_joined_with_their_requests_still_running() {
        use std::sync::atomic::AtomicBool;
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let answered = Arc::new(AtomicBool::new(false));
        let saw = Arc::new(AtomicBool::new(false));
        let (a, s) = (answered.clone(), saw.clone());
        let worker = std::thread::spawn(move || {
            let until = std::time::Instant::now() + std::time::Duration::from_secs(2);
            while !a.load(Ordering::SeqCst) && std::time::Instant::now() < until {
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
            s.store(a.load(Ordering::SeqCst), Ordering::SeqCst);
        });
        let t0 = std::time::Instant::now();
        rt.block_on(async {
            tokio::spawn(async move {
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
                answered.store(true, Ordering::SeqCst);
            });
            join_workers(vec![worker]).await;
        });
        assert!(saw.load(Ordering::SeqCst), "the request's task never ran while the worker was joined");
        assert!(t0.elapsed() < std::time::Duration::from_secs(1), "{:?}", t0.elapsed());
    }

    #[test]
    fn read_ahead_is_a_megabyte_unless_asked() {
        assert_eq!(read_ahead_kb(None), 1024);
        assert_eq!(read_ahead_kb(Some(" 4096\n")), 4096);
        assert_eq!(read_ahead_kb(Some("0")), 0);
        assert_eq!(read_ahead_kb(Some("a lot")), 1024);
    }

    use super::*;

    #[test]
    fn zero_copy_addresses_match_the_uapi() {
        // `ublk_auto_buf_reg_to_sqe_addr`: index, flags at bit 16, all else 0.
        assert_eq!(auto_reg_addr(0), 1 << 16);
        assert_eq!(auto_reg_addr(127), 127 | 1 << 16);
        // `ublk_pos_to_hwq`/`_tag`: UBLK_IO_BUF_BITS 25, UBLK_TAG_BITS 16.
        assert_eq!(user_copy_pos(0, 0), 0x8000_0000);
        assert_eq!(user_copy_pos(3, 5) - 0x8000_0000, (3u64 << 41) | (5u64 << 25));
        // A request's bytes stay below the next tag: max_io_buf_bytes fits.
        assert!((DEFAULT_MAX_IO_BYTES as u64) < 1 << 25);
    }

    #[test]
    fn a_recoverable_device_asks_for_zero_copy_only_when_told_to() {
        assert!(wants_zero_copy(false));
        assert!(!wants_zero_copy(true));
    }

    #[test]
    fn a_fixed_io_names_its_tags_buffer_and_the_drive() {
        let sqe = in_place_sqe(9, true, 8192, 7, 4096);
        let raw: [u8; 128] = unsafe { std::mem::transmute(sqe) };
        assert_eq!(raw[0], 5, "IORING_OP_WRITE_FIXED");
        assert_eq!(i32::from_ne_bytes(raw[4..8].try_into().unwrap()), 9, "fd");
        assert_eq!(u64::from_ne_bytes(raw[8..16].try_into().unwrap()), 4096, "offset");
        assert_eq!(u64::from_ne_bytes(raw[16..24].try_into().unwrap()), 0, "addr: the buffer's start");
        assert_eq!(u32::from_ne_bytes(raw[24..28].try_into().unwrap()), 8192, "len");
        assert_eq!(u16::from_ne_bytes(raw[40..42].try_into().unwrap()), 7, "buf_index");
        assert_eq!(u64::from_ne_bytes(raw[32..40].try_into().unwrap()), IN_PLACE_IO | 7);
        let sqe = in_place_sqe(9, false, 512, 0, 0);
        let raw: [u8; 128] = unsafe { std::mem::transmute(sqe) };
        assert_eq!(raw[0], 4, "IORING_OP_READ_FIXED");
    }

    /// #337: a request a device has not answered is listed with its op and
    /// age, oldest first; an answered one, or a dropped device, is not.
    /// #299: a device taken away is listed once, a boot device as such; its
    /// id served again, or its volume attached anew, it is forgotten; one the
    /// engine is stopping itself is not a loss (the worker checks).
    #[test]
    fn a_device_taken_away_is_listed_once_until_it_is_served_again() {
        note_serving(9299, true);
        note_serving(9300, false);
        note_lost(9299, "volume:root");
        note_lost(9299, "volume:root");
        note_lost(9300, "volume:pvc");
        let l = lost();
        let root: Vec<_> = l.iter().filter(|x| x.ublk == "/dev/ublkb9299").collect();
        assert_eq!(root.len(), 1, "once");
        assert!(root[0].boot && root[0].how == "deleted", "{:?}", root[0]);
        assert!(l.iter().any(|x| x.ublk == "/dev/ublkb9300" && !x.boot));
        assert!(is_lost("/dev/ublkb9300"));
        forget_lost("/dev/ublkb9300");
        assert!(!is_lost("/dev/ublkb9300"));
        note_serving(9299, false);
        assert!(!is_lost("/dev/ublkb9299"), "served again");
        note_stopping(9301);
        assert!(is_stopping(9301));
        note_serving(9301, false);
        assert!(!is_stopping(9301));
    }

    #[test]
    fn feature_masks_read_by_name() {
        assert_eq!(feature_names(0), Vec::<&str>::new());
        assert_eq!(feature_names((1 << 15) | (1 << 10)), vec!["UPDATE_SIZE", "BATCH_IO"]);
        assert_eq!(feature_names(1 << 40), vec!["unknown bits"]);
        assert_eq!(feature_names(1 << 19), vec!["SHMEM_ZC"]);
    }

    #[test]
    fn an_unanswered_request_is_listed_until_it_is_answered() {
        let t = QueueTrack::new(9337, 1, "volume:fastetcd".into(), 4);
        t.begin(2, UBLK_IO_OP_FLUSH);
        std::thread::sleep(std::time::Duration::from_millis(30));
        t.begin(0, UBLK_IO_OP_WRITE);
        let mine = |v: Vec<Stuck>| v.into_iter().filter(|s| s.ublk == "/dev/ublkb9337").collect::<Vec<_>>();
        let all = mine(stuck(std::time::Duration::ZERO));
        assert_eq!(all.len(), 2);
        assert_eq!((all[0].op, all[0].tag, all[0].queue), ("flush", 2, 1), "oldest first");
        assert_eq!(all[0].device, "volume:fastetcd");
        let old = mine(stuck(std::time::Duration::from_millis(25)));
        assert_eq!(old.len(), 1, "only the flush is that old: {old:?}");
        t.end(2);
        t.end(0);
        assert!(mine(stuck(std::time::Duration::ZERO)).is_empty(), "answered");
        t.begin(1, UBLK_IO_OP_READ);
        drop(t);
        assert!(mine(stuck(std::time::Duration::ZERO)).is_empty(), "a device gone is not listed");
    }

    /// #409: the FUA attribute and descriptor flag as the kernel headers
    /// define them, when the build host has the headers (a wrong bit would
    /// either be ignored or declare something else).
    #[test]
    fn fua_bits_match_the_kernel_header() {
        assert_eq!(UBLK_ATTR_FUA, 1 << 3);
        assert_eq!(UBLK_IO_F_FUA, 1 << 13);
        let Ok(h) = std::fs::read_to_string("/usr/include/linux/ublk_cmd.h") else {
            eprintln!("no /usr/include/linux/ublk_cmd.h here: the constants are checked against the values only");
            return;
        };
        let shift = |name: &str| -> Option<u32> {
            let line = h.lines().find(|l| l.split_whitespace().nth(1) == Some(name) && l.trim_start().starts_with("#define"))?;
            let rest = line.split_whitespace().skip(2).collect::<String>();
            rest.split("<<").nth(1)?.trim_end_matches(')').trim().parse().ok()
        };
        if let Some(n) = shift("UBLK_ATTR_FUA") {
            assert_eq!(1u32 << n, UBLK_ATTR_FUA, "UBLK_ATTR_FUA");
        }
        if let Some(n) = shift("UBLK_IO_F_FUA") {
            assert_eq!(1u32 << n, UBLK_IO_F_FUA, "UBLK_IO_F_FUA");
        }
    }

    /// #409: queue q's descriptors are at q × the kernel's max command
    /// buffer (4096 descriptors of 24 bytes = 24 pages), not q × a page.
    #[test]
    fn each_queue_maps_its_own_descriptors() {
        assert_eq!(queue_cmd_buf_stride(4096), 98_304);
        assert_eq!(queue_cmd_buf_stride(65_536), 131_072);
    }

    #[test]
    fn queues_default_to_the_cpus_and_share_the_depth() {
        assert_eq!(depth_per_queue(1), 128);
        assert_eq!(depth_per_queue(4), 32);
        assert_eq!(depth_per_queue(16), 32, "never shallower than 32");
        let q = default_queues();
        assert!((1..=MAX_DEFAULT_QUEUES).contains(&q) || std::env::var("STORMBLOCK_UBLK_QUEUES").is_ok());
    }

    #[test]
    fn ublk_abi_struct_sizes() {
        assert_eq!(std::mem::size_of::<UblkCtrlDevInfo>(), 64);
        assert_eq!(std::mem::size_of::<UblkCtrlCmd>(), 32);
        assert_eq!(std::mem::size_of::<UblkIoCmd>(), 16);
        assert_eq!(std::mem::size_of::<UblkIoDesc>(), 24);
        assert_eq!(std::mem::size_of::<UblkParamBasic>(), 32);
        assert_eq!(std::mem::size_of::<UblkParamDiscard>(), 24);
        assert_eq!(std::mem::size_of::<UblkParams>(), 64);
    }

    /// The derived command numbers against the hex an strace shows, so the
    /// encoder and the kernel's ABI cannot drift apart unnoticed (#19).
    #[test]
    fn ctrl_command_numbers_match_the_ioctl_encoding() {
        assert_eq!(UBLK_U_CMD_ADD_DEV, 0xC020_7504);
        assert_eq!(UBLK_U_CMD_DEL_DEV, 0xC020_7505);
        assert_eq!(UBLK_U_CMD_START_DEV, 0xC020_7506);
        assert_eq!(UBLK_U_CMD_STOP_DEV, 0xC020_7507);
        assert_eq!(UBLK_U_CMD_SET_PARAMS, 0xC020_7508);
        // _IOR, not _IOWR: 0x8… rather than 0xC…, and the difference is the
        // whole command as far as the kernel's dispatch is concerned.
        assert_eq!(UBLK_U_CMD_GET_FEATURES, 0x8020_7513);
        assert_ne!(UBLK_U_CMD_GET_FEATURES, ublk_ctrl_cmd(0x13));
        assert_eq!(UBLK_U_CMD_UPDATE_SIZE, 0xC020_7515);
        // And the flag the resize is negotiated with.
        assert_eq!(UBLK_F_UPDATE_SIZE, 1 << 10);

        // Handover. START/END are _IOWR like the rest; GET_DEV_INFO is _IOR,
        // and encoding it as _IOWR would not reach the kernel's handler at all
        // — the same mistake that kept UBLK_F_UPDATE_SIZE from ever being
        // negotiated, which is why it is asserted rather than assumed.
        assert_eq!(UBLK_U_CMD_START_USER_RECOVERY, 0xC020_7510);
        assert_eq!(UBLK_U_CMD_END_USER_RECOVERY, 0xC020_7511);
        assert_eq!(UBLK_U_CMD_GET_DEV_INFO, 0x8020_7502);
        assert_ne!(UBLK_U_CMD_GET_DEV_INFO, ublk_ctrl_cmd(0x02));
        assert_eq!(UBLK_F_USER_RECOVERY, 1 << 3);
        assert_eq!(UBLK_F_USER_RECOVERY_REISSUE, 1 << 4);
    }

    /// The two options are independent and neither is on by default.
    ///
    /// `recoverable` belongs to whoever *creates* a device and is fixed at
    /// that moment; `adopting` belongs to whoever takes one over. A server
    /// asked to do both is creating nothing, so adoption wins.
    #[test]
    fn recovery_is_opt_in_at_both_ends() {
        use crate::drive::filedev::FileDevice;

        let dir = std::env::temp_dir().join("stormblock-ublk-opts");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(format!("d-{}.bin", uuid::Uuid::new_v4().simple()));
        let p = path.to_str().unwrap().to_string();
        let dev = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async { FileDevice::open_with_capacity(&p, 1 << 20).await.unwrap() });
        let dev: Arc<dyn BlockDevice> = Arc::new(dev);

        let plain = UblkServer::new(dev.clone());
        assert!(!plain.recoverable, "a device is not recoverable unless asked");
        assert!(plain.adopt.is_none());

        let made = UblkServer::new(dev.clone()).recoverable(true).with_dev_id(0);
        assert!(made.recoverable);
        assert!(made.adopt.is_none(), "creating, not adopting");

        let taken = UblkServer::new(dev.clone()).adopting(7);
        assert_eq!(taken.adopt, Some(7));
        assert!(!taken.recoverable, "adoption does not create anything");

        // Only a device the node booted from fails the node when it is lost
        // (#299); an attached one does not, recoverable or taken over (#866).
        assert!(!plain.is_boot());
        assert!(made.is_boot());
        assert!(taken.is_boot());
        assert!(!UblkServer::new(dev.clone()).recoverable(true).attached().is_boot());
        assert!(!UblkServer::new(dev).adopting(7).attached().is_boot());

        let _ = std::fs::remove_file(&p);
    }

    #[test]
    fn ublk_ctrl_cmd_layout() {
        let cmd = UblkCtrlCmd::new(42);
        assert_eq!(cmd.dev_id, 42);
        assert_eq!(cmd.queue_id, 0xFFFF); // -1 required by kernel
        assert_eq!(cmd.addr, 0);
        assert_eq!(cmd.len, 0);
        let bytes = cmd.as_bytes();
        assert_eq!(bytes.len(), 32);
        // dev_id at offset 0, little-endian
        assert_eq!(bytes[0], 42);
        assert_eq!(bytes[1], 0);
        // queue_id at offset 4, should be 0xFFFF
        assert_eq!(bytes[4], 0xFF);
        assert_eq!(bytes[5], 0xFF);
        // len at offset 6
        assert_eq!(bytes[6], 0);
        // addr at offset 8
        assert_eq!(bytes[8], 0);
    }

    #[test]
    fn ublk_io_cmd_layout() {
        let cmd = UblkIoCmd {
            q_id: 0,
            tag: 7,
            result: 0,
            addr: 0xDEAD_BEEF,
        };
        let bytes = cmd.as_bytes();
        assert_eq!(bytes.len(), 16);
        // tag at offset 2 (after q_id u16), little-endian
        assert_eq!(bytes[2], 7);
        assert_eq!(bytes[3], 0);
    }
}
