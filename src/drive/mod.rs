//! Drive layer — unified BlockDevice trait over kernel block devices (NVMe, SAS, SATA: O_DIRECT, io_uring),
//! fabric initiators (NVMe/TCP, iSCSI) and files (tests and development). No userspace NVMe driver (#167).

#[cfg(target_os = "linux")]
#[cfg(target_os = "linux")]
pub mod sas;
pub mod backing;
#[cfg(target_os = "linux")]
pub mod crashdev;
pub mod direct;
pub mod dma;
pub mod emulated;
pub mod erase;
pub mod filedev;
pub mod freemap;
pub mod flushgate;
pub mod identity;
pub mod mpt;
pub mod nvme_admin;
pub mod scsi;
pub mod ses;
pub mod rows;
pub mod read_test;
pub mod designation;
pub mod handover;
pub mod httpdev;
pub mod isodev;
pub mod member;
pub mod partition;
pub mod ridethrough;
pub mod discover;
// The initiators reuse the *target's* PDU parsers rather than carrying a
// second copy of RFC 7143 / the NVMe-TCP spec, so each exists exactly
// where its target does.
#[cfg(feature = "iscsi")]
pub mod iscsi_dev;
pub mod nvmeof_dev;
pub mod slab;
pub mod slab_registry;
pub mod slottable;
pub mod sums;
pub mod uevent;
#[cfg(target_os = "linux")]
pub mod ublk;
#[cfg(target_os = "linux")]
pub mod ublk_batch;
#[cfg(target_os = "linux")]
pub mod ringsetup;
pub mod uring_channel;
pub mod uring_server;
#[cfg(target_os = "linux")]
pub mod vhost_user_blk;

use std::fmt;

use async_trait::async_trait;
use serde::{Serialize, Deserialize};
use uuid::Uuid;

// Re-export the DMA buffer type
pub use dma::DmaBuf;

/// Unique identifier for a physical drive.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct DeviceId {
    pub uuid: Uuid,
    pub serial: String,
    pub model: String,
    pub path: String,
    /// World-wide name (SCSI NAA / NVMe EUI-64/NGUID) when the drive has
    /// one — with `serial`, the identity stormdrive knows a drive by, and
    /// the one that survives the drive moving to another bay or host (#136).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub wwn: String,
}

impl fmt::Display for DeviceId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}", self.model, self.serial)
    }
}

/// Type of physical drive.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum DriveType {
    NVMe,
    SasSsd,
    SasHdd,
    File,  // loopback / MikroTik / dev testing
    Iscsi, // remote iSCSI target
    /// Remote NVMe-TCP namespace attached as a drive — the cross-node
    /// RAID-leg transport (#73).
    NvmeTcp,
    /// A drive that reports any capacity and stores only what is written,
    /// for scale tests (#208): never media.
    Emulated,
}

impl fmt::Display for DriveType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            DriveType::NVMe => write!(f, "NVMe"),
            DriveType::SasSsd => write!(f, "SAS-SSD"),
            DriveType::SasHdd => write!(f, "SAS-HDD"),
            DriveType::File => write!(f, "File"),
            DriveType::Iscsi => write!(f, "iSCSI"),
            DriveType::NvmeTcp => write!(f, "NVMe-TCP"),
            DriveType::Emulated => write!(f, "Emulated"),
        }
    }
}

/// Errors from the drive layer.
#[derive(Debug)]
pub enum DriveError {
    Io(std::io::Error),
    NotAligned { offset: u64, block_size: u32 },
    OutOfRange { offset: u64, len: u64, capacity: u64 },
    BufferTooSmall { need: usize, have: usize },
    /// The backing store has nowhere to put the write: a thin volume whose
    /// slabs are full, or — the case that reads as a hardware fault if it is
    /// not named — a volume whose placement role has no slab at all on this
    /// node. Distinct from `Io` because a target has an honest status for it
    /// (NVMe "Capacity Exceeded", SCSI "space allocation failed"), and
    /// answering with a media error sends the operator to the wrong layer
    /// (#92).
    NoSpace(String),
    /// The write was refused by policy, not by hardware: a sealed volume, or
    /// one whose access is read-only. Targets answer "write protected", so an
    /// initiator can tell a setting from a fault.
    ReadOnly(String),
    /// The drive answered, and `blocks` of the 4 KiB blocks it returned do
    /// not match their checksums (#869), the first at `offset` on the slab's
    /// device. The block is bad, not the drive: another copy or the parity
    /// says what it should be.
    Checksum { offset: u64, blocks: u64 },
    DeviceNotReady,
    Other(anyhow::Error),
}

/// The runtime every initiator connection (NVMe/TCP, iSCSI) is made on
/// (#628, #613).
///
/// A socket belongs to the reactor of the runtime it was made in, and is
/// driven only while that runtime lives. Connections are made lazily, by
/// whatever operation finds none, and a node's engine runs every ublk export
/// on a runtime of its own (#522): a connection made by one export's request
/// was shared by all 81, and when the exports stopped one by one at a
/// handover, the first runtime to go took the connection with it. Every
/// other export's in-flight read, and the volume records written after, then
/// failed with "A Tokio 1.x context was found, but it is being shutdown":
/// the slab marked failed for a volume, the records not written (forge1
/// 12.86/12.87). Made here, on one runtime that is never dropped (a static
/// lives until the process exits), a connection outlives any caller's
/// runtime; the callers still poll it from their own.
pub fn io_runtime() -> &'static tokio::runtime::Runtime {
    static RT: std::sync::OnceLock<tokio::runtime::Runtime> = std::sync::OnceLock::new();
    RT.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .thread_name("initiator-io")
            .enable_all()
            .build()
            .expect("the initiators' I/O runtime")
    })
}

/// Tokio's word for an I/O resource whose runtime is gone or going (#628):
/// "A Tokio 1.x context was found, but it is being shutdown." Tokio gives it
/// no kind of its own (`Other`), so it is told by its text.
pub fn is_runtime_shutdown(e: &std::io::Error) -> bool {
    e.to_string().contains("context was found, but it is being shutdown")
}

impl DriveError {
    /// The process (a runtime of it) is stopping: never the storage's fault,
    /// never a leg failure, never a path down (#628).
    pub fn is_runtime_shutdown(&self) -> bool {
        matches!(self, DriveError::Io(e) if is_runtime_shutdown(e))
    }

    /// The network (or a remote device) did not answer: a timeout, a refused,
    /// reset or dropped connection (#359). Worth another attempt on a new
    /// connection; never a reason to stop trusting the media.
    pub fn is_transport(&self) -> bool {
        matches!(self, DriveError::Io(e) if crate::retry::classify_io(e) == crate::retry::Class::Transient)
    }

    /// Whether this is a reason to stop trusting the storage underneath.
    ///
    /// Marking a leg failed is sticky and it is written into the volume's
    /// record, so it has to mean the media and not the request. `EINVAL` is
    /// the device refusing an I/O it was never going to accept — an offset,
    /// a length or a buffer address that is not a multiple of the block size
    /// under `O_DIRECT`. The same read issued correctly succeeds, so taking
    /// the volume offline for it turns a caller's mistake into an outage
    /// that survives a restart. Same reasoning as #92: answer at the layer
    /// the fault is actually in.
    pub fn is_media_failure(&self) -> bool {
        if self.is_runtime_shutdown() {
            return false;
        }
        match self {
            // A timeout or a dropped connection is the network, not the
            // media (#359): the same I/O on a new connection succeeds.
            DriveError::Io(e) if self.is_transport() => {
                let _ = e;
                false
            }
            DriveError::Io(e) => !matches!(
                e.kind(),
                std::io::ErrorKind::InvalidInput | std::io::ErrorKind::InvalidData
            ),
            DriveError::NotAligned { .. }
            | DriveError::OutOfRange { .. }
            | DriveError::BufferTooSmall { .. }
            | DriveError::NoSpace(_)
            | DriveError::ReadOnly(_)
            | DriveError::Checksum { .. } => false,
            _ => true,
        }
    }
}


impl fmt::Display for DriveError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            DriveError::Io(e) => write!(f, "I/O error: {e}"),
            DriveError::NotAligned { offset, block_size } => {
                write!(f, "offset {offset} not aligned to block size {block_size}")
            }
            DriveError::OutOfRange { offset, len, capacity } => {
                write!(f, "range [{offset}..{}] exceeds capacity {capacity}", u128::from(*offset) + u128::from(*len))
            }
            DriveError::BufferTooSmall { need, have } => {
                write!(f, "buffer too small: need {need}, have {have}")
            }
            DriveError::NoSpace(what) => write!(f, "no space: {what}"),
            DriveError::ReadOnly(why) => write!(f, "read-only: {why}"),
            DriveError::Checksum { offset, blocks } => {
                write!(f, "checksum mismatch: {blocks} block(s) read wrong, the first at {offset}")
            }
            DriveError::DeviceNotReady => write!(f, "device not ready"),
            DriveError::Other(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for DriveError {}

impl From<std::io::Error> for DriveError {
    fn from(e: std::io::Error) -> Self {
        DriveError::Io(e)
    }
}

pub type DriveResult<T> = Result<T, DriveError>;

/// SMART health data (placeholder — will be expanded per drive type).
#[derive(Debug, Clone, Default, Serialize)]
pub struct SmartData {
    pub temperature_celsius: Option<u16>,
    pub power_on_hours: Option<u64>,
    pub media_errors: u64,
    pub available_spare_pct: Option<u8>,
    pub healthy: bool,
}

/// Unified interface for all physical drive types.
///
/// Implemented by SasDevice (any kernel block device, O_DIRECT through io_uring),
/// the NVMe/TCP and iSCSI initiators, PartitionDevice, and FileDevice (tests).
/// The RAID engine and volume manager only interact with this trait.
/// Zeros written as zeros, a megabyte at a time: what a device that cannot
/// do better does, and what one that can falls back to.
pub async fn write_zeroes_by_writing<D: BlockDevice + ?Sized>(dev: &D, offset: u64, len: u64) -> DriveResult<()> {
    const CHUNK: u64 = 1 << 20;
    let zeros = vec![0u8; CHUNK.min(len).max(1) as usize];
    let mut done = 0u64;
    while done < len {
        let n = (len - done).min(zeros.len() as u64) as usize;
        write_exact(dev, offset + done, &zeros[..n]).await?;
        done += n as u64;
    }
    Ok(())
}

/// One complete device write. A short success leaves an incomplete image or
/// copied extent and must not be treated as a published full transfer.
pub async fn write_exact<D: BlockDevice + ?Sized>(dev: &D, offset: u64, buf: &[u8]) -> DriveResult<()> {
    let n = dev.write(offset, buf).await?;
    if n != buf.len() {
        return Err(DriveError::Other(anyhow::anyhow!(
            "short write at {offset}: wrote {n} of {} bytes", buf.len()
        )));
    }
    Ok(())
}

/// A full integrity read from the backing device, bypassing content caches.
pub async fn read_exact_uncached<D: BlockDevice + ?Sized>(dev: &D, offset: u64, buf: &mut [u8]) -> DriveResult<()> {
    let n = dev.read_uncached(offset, buf).await?;
    if n != buf.len() {
        return Err(DriveError::Other(anyhow::anyhow!(
            "short read at {offset}: read {n} of {} bytes", buf.len()
        )));
    }
    Ok(())
}

/// Zeros without moving them (#173): `BLKZEROOUT` on a block device (the
/// drive's WRITE ZEROES / WRITE SAME where it has one, the kernel's own
/// zeroing where it does not), a punched hole in a regular file. `Ok(false)`
/// when neither applies; the caller writes zeros then. Only the part of the
/// range on whole `unit`s is done here; the caller zeroes the edges.
#[cfg(target_os = "linux")]
pub(crate) async fn zero_out_fd(fd: std::os::unix::io::RawFd, block_device: bool, offset: u64, len: u64) -> DriveResult<bool> {
    let r = tokio::task::spawn_blocking(move || -> std::io::Result<()> {
        let rc = if block_device {
            let range: [u64; 2] = [offset, len];
            // BLKZEROOUT = _IO(0x12, 127)
            unsafe { libc::ioctl(fd, 0x127F, &range) }
        } else {
            unsafe {
                libc::fallocate(
                    fd,
                    libc::FALLOC_FL_PUNCH_HOLE | libc::FALLOC_FL_KEEP_SIZE,
                    offset as libc::off_t,
                    len as libc::off_t,
                )
            }
        };
        if rc == 0 { Ok(()) } else { Err(std::io::Error::last_os_error()) }
    })
    .await
    .map_err(|e| DriveError::Other(e.into()))?;
    Ok(r.is_ok())
}

/// [`zero_out_fd`] on the whole `unit`s of a range, the edges written: the
/// range reads back as zeros either way.
#[cfg(target_os = "linux")]
pub(crate) async fn zero_range_fast<D: BlockDevice + ?Sized>(
    dev: &D,
    fd: std::os::unix::io::RawFd,
    block_device: bool,
    unit: u64,
    offset: u64,
    len: u64,
) -> DriveResult<()> {
    let unit = unit.max(512);
    let start = offset.div_ceil(unit) * unit;
    let end = (offset + len) / unit * unit;
    if end <= start {
        return write_zeroes_by_writing(dev, offset, len).await;
    }
    if !zero_out_fd(fd, block_device, start, end - start).await? {
        return write_zeroes_by_writing(dev, offset, len).await;
    }
    if start > offset {
        write_zeroes_by_writing(dev, offset, start - offset).await?;
    }
    if offset + len > end {
        write_zeroes_by_writing(dev, end, offset + len - end).await?;
    }
    Ok(())
}

/// A request that can go straight to the drive without the engine seeing its
/// data (#505): see [`BlockDevice::plan_in_place`].
pub struct InPlace {
    /// The device the slot is on. Kept so its file descriptor stays open.
    pub device: std::sync::Arc<dyn BlockDevice>,
    /// Where on [`device`](Self::device) the request lands.
    pub offset: u64,
    /// What must stay held until the I/O has landed, whichever way it ends.
    /// Dropped before the request is answered.
    pub hold: Box<dyn std::any::Any + Send>,
}

#[async_trait]
pub trait BlockDevice: Send + Sync {
    /// Device identity.
    fn id(&self) -> &DeviceId;

    /// The identity of the **drive** this device is on — for a partition,
    /// its disk's (#136). What a failure domain and a drive label key on:
    /// two slabs on one spindle fail together whatever their offsets.
    fn drive_id(&self) -> DeviceId {
        self.id().clone()
    }

    /// Where this device's byte 0 is on the drive [`drive_id`](Self::drive_id)
    /// names: 0 for a drive, a partition's start for a partition (#176).
    fn drive_offset(&self) -> u64 {
        0
    }

    /// For a device reached over a fabric (NVMe/TCP): its path MTU and the
    /// transfer one command carries (#407). `None` for a local device.
    fn fabric_path(&self) -> Option<nvmeof_dev::FabricPath> {
        None
    }

    /// For a device reached over NVMe/TCP: each path, the local interface it
    /// leaves by and what it has carried (#90, #450). Empty for a local device.
    fn fabric_paths(&self) -> Vec<nvmeof_dev::PathStats> {
        Vec::new()
    }

    /// Total capacity in bytes.
    fn capacity_bytes(&self) -> u64;

    /// Ask the device its size again and take it (#318): a leg grown under a
    /// running RAID head. A device whose size cannot change answers what it
    /// has.
    async fn refresh_capacity(&self) -> DriveResult<u64> {
        Ok(self.capacity_bytes())
    }

    /// Logical block size (512 or 4096).
    fn block_size(&self) -> u32;

    /// Optimal I/O size for alignment (typically 4096).
    fn optimal_io_size(&self) -> u32;

    /// The write grid, bytes (#682): a parity set's full stripe, written
    /// whole and aligned to it with no read-modify-write. 0: none (a plain
    /// drive, a mirror). Reported to NVMe initiators as NPWG/NOWS; never the
    /// physical block (`optimal_io_size` stays that, for iSCSI's LBPPBE).
    fn write_grid(&self) -> u32 {
        0
    }

    /// Smallest span, in bytes, that `discard` can actually reclaim.
    ///
    /// Targets advertise this so initiators align their discards to something
    /// that frees space — a thin volume reclaims a whole slab slot at a time,
    /// so a smaller discard is silently a no-op. Defaults to the block size
    /// for devices where every block is independently reclaimable.
    fn discard_granularity(&self) -> u32 {
        self.block_size()
    }

    /// Physical drive type.
    fn device_type(&self) -> DriveType;

    /// Read `buf.len()` bytes from `offset` into `buf`.
    /// `offset` must be aligned to `block_size()`.
    async fn read(&self, offset: u64, buf: &mut [u8]) -> DriveResult<usize>;

    /// Read for an integrity check, bypassing an in-memory content cache when
    /// the device has one. Plain drives have no such cache and use `read`.
    async fn read_uncached(&self, offset: u64, buf: &mut [u8]) -> DriveResult<usize> {
        self.read(offset, buf).await
    }

    /// Write `buf.len()` bytes from `buf` to `offset`.
    /// `offset` must be aligned to `block_size()`.
    async fn write(&self, offset: u64, buf: &[u8]) -> DriveResult<usize>;

    /// Flush any cached writes to stable storage.
    async fn flush(&self) -> DriveResult<()>;

    /// Write `buf` at `offset`, durable when it returns: a FUA write (#409).
    /// The default writes and then flushes the whole device; a device that
    /// can make one write durable on its own overrides it (an O_DIRECT drive
    /// with `RWF_DSYNC`; a thin volume whose slot is already on disk). Not a
    /// flush: writes before it that were not FUA are not covered.
    async fn write_fua(&self, offset: u64, buf: &[u8]) -> DriveResult<usize> {
        let n = self.write(offset, buf).await?;
        self.flush().await?;
        Ok(n)
    }

    /// Discard (TRIM/UNMAP) a range. No-op on HDDs.
    async fn discard(&self, offset: u64, len: u64) -> DriveResult<()>;

    /// Make `len` bytes at `offset` read back as zeros. The default writes
    /// zeros; a device that can do better (a thin volume skipping what it
    /// never mapped) overrides it. Unlike `discard`, this is a promise.
    async fn write_zeroes(&self, offset: u64, len: u64) -> DriveResult<()> {
        write_zeroes_by_writing(self, offset, len).await
    }

    /// Whether what is under this device is a rotating disk (#409): a ublk
    /// device over it gets one queue, where more spread a group commit's
    /// flushes and cost commits (measured on an 8 ms disk). A thin volume
    /// answers for the slabs it is placed on.
    fn rotational(&self) -> bool {
        self.device_type() == DriveType::SasHdd
    }

    /// The file descriptor a request may go straight to, and where this
    /// device's byte 0 is on it (#505): an `O_DIRECT` drive, through its
    /// partition and its ride-through. `None` for anything that must see the
    /// data or the error itself, and while a drive is being ridden through.
    fn direct_fd(&self) -> Option<(std::os::fd::RawFd, u64)> {
        None
    }

    /// Whether this device can plan requests [`in place`](InPlace) (#505),
    /// which makes it worth a ublk device with auto buffer registration.
    fn plans_in_place(&self) -> bool {
        false
    }

    /// A request that can go straight to one place on one device (#505), with
    /// everything that keeps it safe held until the plan is dropped. Never
    /// waits: `None` for anything else or anything busy, and the request takes
    /// the ordinary path.
    fn plan_in_place(&self, _write: bool, _offset: u64, _len: usize) -> Option<InPlace> {
        None
    }

    /// Query SMART health data. Returns None if not supported.
    fn smart_status(&self) -> DriveResult<SmartData> {
        Ok(SmartData { healthy: true, ..Default::default() })
    }

    /// Total media error count.
    fn media_errors(&self) -> u64 {
        0
    }
}

/// Open drives from a list of device paths.
///
/// On Linux, paths like `/dev/sdX` are opened via io_uring (SasDevice).
/// Paths to regular files (or anything else) use the tokio FileDevice fallback.
pub async fn open_drives(paths: &[String]) -> Vec<(String, DriveResult<Box<dyn BlockDevice>>)> {
    let mut results = Vec::with_capacity(paths.len());
    for path in paths {
        let result = open_one_drive(path).await;
        results.push((path.clone(), result));
    }
    results
}

pub async fn open_one_drive(path: &str) -> DriveResult<Box<dyn BlockDevice>> {
    open_one_drive_with_secret(path, Default::default()).await
}

/// [`open_one_drive`], with the DH-HMAC-CHAP secret an `nvme-tcp://` drive
/// answers with when its target asks (#213), and the TLS PSK it opens its
/// connections with (#822). A key is never part of the
/// path: a path is logged, listed and persisted. It is kept with the open
/// device, so a reconnect answers with it too. A secret for anything that is
/// not an `nvme-tcp://` URI is refused rather than ignored.
pub async fn open_one_drive_with_secret(
    path: &str,
    keys: nvmeof_dev::FabricKeys,
) -> DriveResult<Box<dyn BlockDevice>> {
    if !keys.is_empty() && !path.starts_with("nvme-tcp://") {
        return Err(DriveError::Other(anyhow::anyhow!(
            "a DH-HMAC-CHAP secret or a TLS key is for an nvme-tcp:// drive, and {path:?} is not one"
        )));
    }
    // An emulated drive for scale tests (#208): any capacity, nothing stored
    // but what is written; one name is one drive for the process.
    if let Some(spec) = emulated::EmulatedSpec::parse(path) {
        return Ok(Box::new(emulated::open(&spec?)?));
    }
    // A volume on a stormdist release ISO (#442): the flavour's composed
    // disk read off the attached media, every chunk checked by its hash.
    if let Some(spec) = isodev::IsoSpec::parse(path) {
        let spec = spec.map_err(|e| DriveError::Other(anyhow::anyhow!(e)))?;
        return Ok(Box::new(isodev::IsoDevice::open(&spec).await?));
    }
    // Fabric URIs first — a remote namespace attached as a drive
    // (stormblock#73). The same string works everywhere a device path
    // does: config `[[drives]]`, POST /api/v1/drives, RAID members.
    if let Some(mut spec) = nvmeof_dev::NvmeTcpSpec::parse(path) {
        (spec.dhchap, spec.tls) = (keys.dhchap, keys.tls);
        let dev = nvmeof_dev::NvmeofDevice::connect(&spec).await?;
        return Ok(Box::new(dev));
    }
    #[cfg(feature = "iscsi")]
    if let Some((portal, port, iqn)) = parse_iscsi_uri(path) {
        let dev = iscsi_dev::IscsiDevice::connect(&portal, port, &iqn).await?;
        return Ok(Box::new(dev));
    }
    if path.contains("://") {
        return Err(DriveError::Other(anyhow::anyhow!(
            "unsupported drive URI {path:?} (this build understands: {})",
            supported_uri_schemes()
        )));
    }

    // A partition by its name (#894); a device that is not there is an error,
    // never a file made under /dev.
    let path = member::resolve(path).await?;
    let path = path.as_str();

    // A block device is a block device (#140): O_DIRECT, never a file.
    if is_block_device(path) {
        #[cfg(target_os = "linux")]
        // A controller reset on this drive's HBA is ridden through (#391).
        return Ok(ridethrough::wrap_box(Box::new(sas::SasDevice::open(path).await?)));
    }

    // A regular file: tests and development only.
    let dev = filedev::FileDevice::open(path).await?;
    Ok(Box::new(dev))
}

/// Is `path` a block device node?
pub fn is_block_device(path: &str) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::FileTypeExt;
        std::fs::metadata(path).map(|m| m.file_type().is_block_device()).unwrap_or(false)
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        false
    }
}

/// Open storage by path, the one way (#140): a fabric URI is attached, a
/// block device is opened `O_DIRECT` as the drive it is ([`sas::SasDevice`]),
/// and only a regular file — an image, a test's scratch disk — is a
/// [`filedev::FileDevice`]. The owner's direction: "I don't want any file
/// IO" for real storage; every slab on the installed disk goes through here.
///
/// `read_only` opens for inspection: the kernel refuses writes. A file that
/// does not exist is an error, never created — use [`filedev::FileDevice`]
/// directly to make an image.
pub async fn open_path(path: &str, read_only: bool) -> DriveResult<std::sync::Arc<dyn BlockDevice>> {
    if path.contains("://") {
        if read_only {
            tracing::debug!("{path}: a fabric device is opened as it is served");
        }
        return open_one_drive(path).await.map(std::sync::Arc::from);
    }
    open_device(&member::resolve(path).await?, read_only).await
}

/// [`open_path`] for a device or a file, by its own path.
pub(crate) async fn open_device(path: &str, read_only: bool) -> DriveResult<std::sync::Arc<dyn BlockDevice>> {
    if is_block_device(path) {
        #[cfg(target_os = "linux")]
        {
            let dev: std::sync::Arc<dyn BlockDevice> = if read_only {
                std::sync::Arc::new(sas::SasDevice::open_read_only(path).await?)
            } else {
                std::sync::Arc::new(sas::SasDevice::open(path).await?)
            };
            // A controller reset on this drive's HBA is ridden through, not
            // passed up as EIO (#391).
            return Ok(ridethrough::RideThrough::wrap(dev));
        }
    }
    if !std::path::Path::new(path).exists() {
        return Err(DriveError::Io(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            format!("{path} does not exist"),
        )));
    }
    let dev = if read_only {
        filedev::FileDevice::open_read_only(path).await?
    } else {
        filedev::FileDevice::open(path).await?
    };
    Ok(std::sync::Arc::new(dev))
}

/// `opt` as a grid when it is more than one block, a whole number of them,
/// fits a u32, and `start` (bytes) sits on it; else 0.
pub fn grid_if_aligned(opt: u64, block_size: u32, start: u64) -> u32 {
    let bs = u64::from(block_size.max(1));
    if opt <= bs || opt % bs != 0 || opt > u64::from(u32::MAX) || start % opt != 0 {
        return 0;
    }
    opt as u32
}

fn supported_uri_schemes() -> &'static str {
    #[cfg(feature = "iscsi")]
    return "nvme-tcp://host:port/nqn?nsid=N, iscsi://host:port/iqn, emulated://name?size=1P, stormdist://<iso>?flavour=F&key=FILE";
    #[cfg(not(feature = "iscsi"))]
    return "nvme-tcp://host:port/nqn?nsid=N, emulated://name?size=1P, stormdist://<iso>?flavour=F&key=FILE";
}

/// Parse `iscsi://host:port/iqn` into (host, port, iqn).
#[cfg(feature = "iscsi")]
fn parse_iscsi_uri(uri: &str) -> Option<(String, u16, String)> {
    let rest = uri.strip_prefix("iscsi://")?;
    let (addr, iqn) = rest.split_once('/')?;
    let (host, port) = addr.split_once(':')?;
    if host.is_empty() || iqn.is_empty() {
        return None;
    }
    Some((host.to_string(), port.parse().ok()?, iqn.to_string()))
}

#[cfg(all(test, feature = "iscsi"))]
mod uri_tests {
    use super::*;

    #[test]
    fn iscsi_uri_parses() {
        let (h, p, iqn) = parse_iscsi_uri("iscsi://10.0.0.1:3260/iqn.2024.io.stormblock:v1").unwrap();
        assert_eq!(h, "10.0.0.1");
        assert_eq!(p, 3260);
        assert_eq!(iqn, "iqn.2024.io.stormblock:v1");
        assert!(parse_iscsi_uri("iscsi://noport/iqn").is_none());
        assert!(parse_iscsi_uri("nvme-tcp://h:4420/nqn").is_none());
    }

    /// #628: a runtime stopping under an I/O is neither the media nor the
    /// network, and never a reason to mark a leg failed.
    #[test]
    fn a_runtime_stopping_is_not_a_drive_failure() {
        let e = DriveError::Io(std::io::Error::other("A Tokio 1.x context was found, but it is being shutdown."));
        assert!(e.is_runtime_shutdown());
        assert!(!e.is_media_failure());
        assert!(!e.is_transport());
        let media = DriveError::Io(std::io::Error::other("I/O error"));
        assert!(!media.is_runtime_shutdown());
        assert!(media.is_media_failure());
    }
}
