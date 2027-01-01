//! A raw block device: SAS, SATA or NVMe, opened `O_DIRECT` (#140).
//!
//! **Every drive is opened this way — the installed disk included.** The
//! owner's direction on #140: "we will get rid of the file/block copies …
//! I don't want any file IO." `FileDevice` is for tests and development;
//! a block device goes through here (see `drive::open_path`).
//!
//! The I/O itself is [`DirectIo`](super::direct::DirectIo): an io_uring on a
//! thread of its own with many requests in flight, or `pread`/`pwrite` on the
//! blocking pool where io_uring is not available. What was here before held a
//! lock across `submit_and_wait` on the async runtime's own thread — one
//! request at a time per drive, and a worker blocked for each.
//!
//! `O_DIRECT` is a contract with the kernel: the offset, the length **and the
//! buffer address** must be multiples of the logical block, or the request is
//! `EINVAL`. This device keeps the whole contract, so a caller does not have
//! to: every request goes through a page-aligned [`DmaBuf`], and one that is
//! not whole logical blocks is widened to them — a read reads the span and
//! copies out; a write reads the edge blocks, patches them and writes the
//! span back, under a lock so two such writes cannot interleave on a block.
//! (The buffer half was found the hard way: every ext4 template format on a
//! 4 KiB-sector appliance failed at the first inode-table zeroing, a
//! `vec![0u8; 1 << 20]` at a whole-block offset — mkfs.ext4.rs#5.)

use std::os::unix::io::RawFd;

use async_trait::async_trait;

use super::direct::DirectIo;
use super::dma::DmaBuf;
use super::{BlockDevice, DeviceId, DriveError, DriveResult, DriveType, SmartData};

/// A raw block device, `O_DIRECT`.
pub struct SasDevice {
    fd: RawFd,
    io: DirectIo,
    id: DeviceId,
    capacity: std::sync::atomic::AtomicU64,
    /// Opened as a regular file (tests): its size is the file's (#318).
    regular_file: bool,
    block_size: u32,
    device_type: DriveType,
    /// The kernel will pass a discard to this disk (`queue/discard_max_bytes`
    /// above 0): every SSD that trims, and a drive-managed SMR HDD that
    /// takes TRIM (#401), which then knows its zones are empty. A
    /// conventional HDD advertises none.
    discards: bool,
    /// The drive takes FUA writes itself (`queue/fua` = 1, #409): NVMe, and a
    /// SATA or SAS drive the kernel lets FUA through. Without it a FUA write
    /// is a write and this device's own flush, which joins the flushes of
    /// every other caller (group commit) instead of the kernel's flush per
    /// request that `RWF_DSYNC` turns into on such a drive.
    fua: bool,
    /// The kernel's `queue/optimal_io_size` (#682): stormraid's set says its
    /// full stripe there. 0 when the kernel says none, or a partition does
    /// not start on it.
    write_grid: u32,
    /// Held across a read-modify-write, so two partial-block writes to the
    /// same block cannot each keep the other's bytes out.
    rmw: tokio::sync::Mutex<()>,
    /// One cache flush for every caller that asked before it began (#269):
    /// a node's slabs are partitions over this one device.
    flushes: super::flushgate::FlushGate,
}

impl SasDevice {
    /// Open a block device at `path` for reading and writing.
    pub async fn open(path: &str) -> DriveResult<Self> {
        Self::open_with(path, false, None).await
    }

    /// Open a block device read-only — for anything that inspects. The
    /// kernel refuses writes, so an inspection cannot change what it looks
    /// at even by mistake.
    pub async fn open_read_only(path: &str) -> DriveResult<Self> {
        Self::open_with(path, true, None).await
    }

    /// Open a **regular file** `O_DIRECT` with an explicit logical block size
    /// — the same engine and the same contract as a drive, for tests, where
    /// a block device cannot be had without root.
    pub async fn open_file_direct(path: &str, block_size: u32) -> DriveResult<Self> {
        Self::open_with(path, false, Some(block_size)).await
    }

    async fn open_with(path: &str, read_only: bool, file_block: Option<u32>) -> DriveResult<Self> {
        let path = path.to_string();
        let (fd, capacity, block_size) = tokio::task::spawn_blocking({
            let path = path.clone();
            move || -> DriveResult<(RawFd, u64, u32)> {
                use nix::fcntl::{open, OFlag};
                use nix::sys::stat::Mode;

                let rw = if read_only { OFlag::O_RDONLY } else { OFlag::O_RDWR };
                let fd = open(path.as_str(), rw | OFlag::O_DIRECT | OFlag::O_CLOEXEC, Mode::empty())
                    .map_err(|e| DriveError::Io(e.into()))?;
                let sizes = match file_block {
                    Some(bs) => std::fs::metadata(&path)
                        .map(|m| (m.len(), bs))
                        .map_err(DriveError::Io),
                    None => ioctl_blkgetsize64(fd).and_then(|c| Ok((c, ioctl_blksszget(fd)?))),
                };
                match sizes {
                    Ok((capacity, block_size)) => Ok((fd, capacity, block_size)),
                    Err(e) => {
                        unsafe { libc::close(fd) };
                        Err(e)
                    }
                }
            }
        })
        .await
        .map_err(|e| DriveError::Other(e.into()))??;

        // Who the drive is: serial, model, WWN; a partition is its disk (#136).
        let (serial, model) = read_device_identity(&path);
        let known = super::identity::of(&path);
        let id = DeviceId {
            wwn: known.as_ref().map(|i| i.wwn.clone()).unwrap_or_default(),
            // The same drive, the same id, at every open (#65).
            uuid: super::identity::lasting_uuid(&path),
            serial: known
                .as_ref()
                .map(|i| i.serial.clone())
                .filter(|s| !s.is_empty())
                .unwrap_or(serial),
            model: known.as_ref().map(|i| i.model.clone()).filter(|m| !m.is_empty()).unwrap_or(model),
            path: path.clone(),
        };
        let device_type = detect_drive_type(&path);
        let discards = file_block.is_none() && queue_value(&path, "discard_max_bytes").is_some_and(|v| v > 0);
        let fua = file_block.is_none() && queue_value(&path, "fua") == Some(1);
        let write_grid = if file_block.is_none() { write_grid_of(&path, block_size) } else { 0 };
        // A zoned or drive-managed SMR disk is said once (#282).
        if file_block.is_none() && !read_only {
            super::identity::note_recording(&path);
        }
        let io = DirectIo::new(fd);
        tracing::debug!(%path, engine = io.engine_name(), block_size, "block device opened O_DIRECT");

        Ok(SasDevice {
            fd,
            io,
            id,
            capacity: std::sync::atomic::AtomicU64::new(capacity),
            regular_file: file_block.is_some(),
            block_size,
            device_type,
            discards,
            fua,
            write_grid,
            rmw: tokio::sync::Mutex::new(()),
            flushes: Default::default(),
        })
    }

    /// Which engine carries this device's I/O: `io_uring` or `blocking`.
    pub fn engine(&self) -> &'static str {
        self.io.engine_name()
    }

    /// The whole logical blocks covering `[offset, offset + len)`.
    fn span(&self, offset: u64, len: usize) -> (u64, usize) {
        let bs = u64::from(self.block_size.max(1));
        let start = offset / bs * bs;
        let end = (offset + len as u64).div_ceil(bs) * bs;
        (start, (end - start) as usize)
    }

    fn check_range(&self, offset: u64, len: usize) -> DriveResult<()> {
        let capacity = self.capacity_bytes();
        if offset + len as u64 > capacity {
            return Err(DriveError::OutOfRange { offset, len: len as u64, capacity });
        }
        Ok(())
    }
}

#[async_trait]
impl BlockDevice for SasDevice {
    fn id(&self) -> &DeviceId {
        &self.id
    }

    fn direct_fd(&self) -> Option<(RawFd, u64)> {
        Some((self.fd, 0))
    }

    fn capacity_bytes(&self) -> u64 {
        self.capacity.load(std::sync::atomic::Ordering::SeqCst)
    }

    async fn refresh_capacity(&self) -> DriveResult<u64> {
        let size = if self.regular_file {
            std::fs::metadata(&self.id.path).map_err(DriveError::Io)?.len()
        } else {
            ioctl_blkgetsize64(self.fd)?
        };
        self.capacity.store(size, std::sync::atomic::Ordering::SeqCst);
        Ok(size)
    }

    fn block_size(&self) -> u32 {
        self.block_size
    }

    fn write_grid(&self) -> u32 {
        self.write_grid
    }

    fn optimal_io_size(&self) -> u32 {
        4096
    }

    fn device_type(&self) -> DriveType {
        self.device_type
    }

    async fn read(&self, offset: u64, buf: &mut [u8]) -> DriveResult<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        self.check_range(offset, buf.len())?;
        let (start, len) = self.span(offset, buf.len());
        let got = self.io.read(start, len).await?;
        let skew = (offset - start) as usize;
        buf.copy_from_slice(&got[skew..skew + buf.len()]);
        Ok(buf.len())
    }

    async fn write(&self, offset: u64, buf: &[u8]) -> DriveResult<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        self.check_range(offset, buf.len())?;
        let (start, len) = self.span(offset, buf.len());
        if start == offset && len == buf.len() {
            let mut out = DmaBuf::alloc(len);
            out[..len].copy_from_slice(buf);
            self.io.write(start, out, len).await?;
            return Ok(buf.len());
        }
        // Not whole blocks: read the span, patch it, write it back — under
        // the lock, so another partial write to these blocks waits its turn.
        let _one = self.rmw.lock().await;
        let mut span = self.io.read(start, len).await?;
        let skew = (offset - start) as usize;
        span[skew..skew + buf.len()].copy_from_slice(buf);
        self.io.write(start, span, len).await?;
        Ok(buf.len())
    }

    async fn flush(&self) -> DriveResult<()> {
        self.flushes.flush(&self.id.path, || self.io.sync()).await
    }

    /// One write durable on its own (#409): on a drive with FUA,
    /// `RWF_DSYNC`, a FUA write, so a commit record waits for itself and not
    /// for every other volume's writes in the drive's cache; on one without,
    /// a write and the group-committed flush.
    async fn write_fua(&self, offset: u64, buf: &[u8]) -> DriveResult<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        if !self.fua {
            // No FUA at the drive: measured on a delay disk with none, an
            // `RWF_DSYNC` per write (the kernel's flush each) was slower than
            // a write and the group-committed flush (#409).
            let n = self.write(offset, buf).await?;
            self.flush().await?;
            return Ok(n);
        }
        self.check_range(offset, buf.len())?;
        let (start, len) = self.span(offset, buf.len());
        if start == offset && len == buf.len() {
            let mut out = DmaBuf::alloc(len);
            out[..len].copy_from_slice(buf);
            self.io.write_dsync(start, out, len).await?;
            return Ok(buf.len());
        }
        let _one = self.rmw.lock().await;
        let mut span = self.io.read(start, len).await?;
        let skew = (offset - start) as usize;
        span[skew..skew + buf.len()].copy_from_slice(buf);
        self.io.write_dsync(start, span, len).await?;
        Ok(buf.len())
    }

    /// The drive's own zeroing (#173): `BLKZEROOUT` on a block device (WRITE
    /// ZEROES / WRITE SAME where the drive has it), a punched hole on an
    /// O_DIRECT file; zeros written only where neither works.
    async fn write_zeroes(&self, offset: u64, len: u64) -> DriveResult<()> {
        if len == 0 {
            return Ok(());
        }
        let unit = self.block_size as u64;
        let block = {
            let mut st: libc::stat = unsafe { std::mem::zeroed() };
            let rc = unsafe { libc::fstat(self.fd, &mut st) };
            rc == 0 && (st.st_mode & libc::S_IFMT) == libc::S_IFBLK
        };
        super::zero_range_fast(self, self.fd, block, unit, offset, len).await
    }

    async fn discard(&self, offset: u64, len: u64) -> DriveResult<()> {
        // A hint: nothing for a disk the kernel would not pass it to (a
        // conventional HDD, a file). An SMR HDD that takes TRIM gets it.
        if !self.discards {
            return Ok(());
        }
        let fd = self.fd;
        tokio::task::spawn_blocking(move || {
            ioctl_blkdiscard(fd, offset, len)
        })
        .await
        .map_err(|e| DriveError::Other(e.into()))?
    }

    fn smart_status(&self) -> DriveResult<SmartData> {
        read_smart_sysfs(&self.id.path)
    }
}

impl Drop for SasDevice {
    fn drop(&mut self) {
        // The engine works on a duplicate of this fd and finishes what it has
        // in flight on it; this one is ours to close.
        unsafe { libc::close(self.fd); }
    }
}

// --- ioctl helpers ---

fn ioctl_blkgetsize64(fd: RawFd) -> DriveResult<u64> {
    let mut size: u64 = 0;
    // BLKGETSIZE64 = 0x80081272
    let ret = unsafe { libc::ioctl(fd, 0x80081272u64 as libc::Ioctl, &mut size) };
    if ret < 0 {
        return Err(DriveError::Io(std::io::Error::last_os_error()));
    }
    Ok(size)
}

fn ioctl_blksszget(fd: RawFd) -> DriveResult<u32> {
    let mut size: libc::c_int = 0;
    // BLKSSZGET = 0x1268
    let ret = unsafe { libc::ioctl(fd, 0x1268u64 as libc::Ioctl, &mut size) };
    if ret < 0 {
        return Err(DriveError::Io(std::io::Error::last_os_error()));
    }
    Ok(size as u32)
}

fn ioctl_blkdiscard(fd: RawFd, offset: u64, len: u64) -> DriveResult<()> {
    let range: [u64; 2] = [offset, len];
    // BLKDISCARD = 0x1277
    let ret = unsafe { libc::ioctl(fd, 0x1277u64 as libc::Ioctl, &range) };
    if ret < 0 {
        return Err(DriveError::Io(std::io::Error::last_os_error()));
    }
    Ok(())
}

/// Try to read serial number and model from sysfs for a block device path.
fn read_device_identity(path: &str) -> (String, String) {
    // /dev/sda -> /sys/block/sda/device/{serial,model}
    let devname = path.rsplit('/').next().unwrap_or("");
    let serial = std::fs::read_to_string(format!("/sys/block/{devname}/device/serial"))
        .unwrap_or_default()
        .trim()
        .to_string();
    let model = std::fs::read_to_string(format!("/sys/block/{devname}/device/model"))
        .unwrap_or_default()
        .trim()
        .to_string();
    (
        if serial.is_empty() { "unknown".to_string() } else { serial },
        if model.is_empty() { "unknown".to_string() } else { model },
    )
}

/// Read SMART health data from sysfs for a SAS/SATA block device.
fn read_smart_sysfs(path: &str) -> DriveResult<SmartData> {
    // A partition has no `device` of its own: its disk's (#894; a failing
    // disk's partition read as healthy).
    let disk = super::identity::disk_of(path).unwrap_or_else(|| path.rsplit('/').next().unwrap_or("").to_string());
    let devname = disk.as_str();
    let sysfs_base = format!("/sys/block/{devname}/device");

    // Read SCSI device state — sysfs exposes "running" for healthy devices.
    let state = std::fs::read_to_string(format!("{sysfs_base}/state"))
        .unwrap_or_default()
        .trim()
        .to_string();
    let healthy = state.is_empty() || state == "running";

    // Read I/O error count from /sys/block/<dev>/stat (field 10 is io_ticks, field 9 is I/O errors
    // on some kernels). More reliably, read /sys/block/<dev>/device/ioerr_cnt if available.
    let media_errors = std::fs::read_to_string(format!("{sysfs_base}/ioerr_cnt"))
        .ok()
        .and_then(|s| s.trim().parse::<u64>().ok())
        .unwrap_or(0);

    // Try reading hwmon temperature (some SCSI/SATA drives expose this).
    let temperature_celsius = read_hwmon_temp(devname);

    Ok(SmartData {
        temperature_celsius,
        power_on_hours: None,
        media_errors,
        available_spare_pct: None,
        healthy,
    })
}

/// Try to read drive temperature from hwmon sysfs entries.
fn read_hwmon_temp(devname: &str) -> Option<u16> {
    let hwmon_dir = format!("/sys/block/{devname}/device/hwmon");
    let entries = std::fs::read_dir(&hwmon_dir).ok()?;
    for entry in entries.flatten() {
        let temp_path = entry.path().join("temp1_input");
        if let Ok(val) = std::fs::read_to_string(&temp_path) {
            // hwmon temp is in millidegrees Celsius
            if let Ok(millideg) = val.trim().parse::<u64>() {
                return Some((millideg / 1000) as u16);
            }
        }
    }
    None
}

/// A number from the block queue of `path`'s disk (`/sys/class/block/<name>/
/// queue/<what>`; a partition's is its disk's). `None` without one.
fn queue_value(path: &str, what: &str) -> Option<u64> {
    let real = std::fs::canonicalize(path).ok()?;
    let name = real.file_name()?.to_str()?.to_string();
    let base = std::path::Path::new("/sys/class/block").join(&name);
    let at = |dir: &std::path::Path| std::fs::read_to_string(dir.join("queue").join(what)).ok();
    let text = at(&base).or_else(|| at(std::fs::canonicalize(&base).ok()?.parent()?))?;
    text.trim().parse().ok()
}

/// The grid a block device's writes are best cut on (#682): its queue's
/// `optimal_io_size`, when it is a whole number of blocks above one block,
/// and a partition starts on it (`start`, in 512-byte sectors).
fn write_grid_of(path: &str, block_size: u32) -> u32 {
    let opt = queue_value(path, "optimal_io_size").unwrap_or(0);
    let start = std::fs::canonicalize(path)
        .ok()
        .and_then(|r| r.file_name().map(|n| n.to_string_lossy().into_owned()))
        .and_then(|n| std::fs::read_to_string(std::path::Path::new("/sys/class/block").join(n).join("start")).ok())
        .and_then(|s| s.trim().parse::<u64>().ok())
        .unwrap_or(0);
    super::grid_if_aligned(opt, block_size, start * 512)
}

/// Detect if a block device is SSD or HDD via the rotational flag. A
/// partition has no `queue/` of its own: its disk's is read (#409; every
/// slab on a partition of an SSD read as an HDD).
fn detect_drive_type(path: &str) -> DriveType {
    match queue_value(path, "rotational") {
        Some(0) => DriveType::SasSsd,
        _ => DriveType::SasHdd,
    }
}

#[cfg(test)]
mod direct_tests {
    //! The engine and the O_DIRECT contract, on regular files opened
    //! O_DIRECT — a block device cannot be had without root on the build
    //! box, and a file on a real filesystem keeps the same contract (#140).
    use std::sync::Arc;

    use super::*;
    use crate::drive::direct::DirectIo;

    async fn file(dir: &tempfile::TempDir, len: u64) -> String {
        let p = dir.path().join("direct.img").to_string_lossy().to_string();
        let f = std::fs::File::create(&p).unwrap();
        f.set_len(len).unwrap();
        p
    }

    fn pattern(n: usize, seed: u8) -> Vec<u8> {
        (0..n).map(|i| (i as u8).wrapping_mul(31).wrapping_add(seed)).collect()
    }

    #[tokio::test]
    async fn whole_blocks_round_trip_through_the_ring() {
        let dir = tempfile::tempdir().unwrap();
        let dev = SasDevice::open_file_direct(&file(&dir, 8 << 20).await, 4096).await.unwrap();
        println!("engine: {}", dev.engine());
        let data = pattern(1 << 20, 7);
        // A plain Vec: not page-aligned, which O_DIRECT refuses on its own.
        assert_eq!(dev.write(4096, &data).await.unwrap(), data.len());
        dev.flush().await.unwrap();
        let mut back = vec![0u8; data.len()];
        assert_eq!(dev.read(4096, &mut back).await.unwrap(), data.len());
        assert_eq!(back, data);
    }

    /// A request that is not whole blocks is widened by the device; the
    /// bytes around it are left exactly as they were.
    #[tokio::test]
    async fn partial_blocks_are_read_modify_written() {
        let dir = tempfile::tempdir().unwrap();
        let dev = SasDevice::open_file_direct(&file(&dir, 1 << 20).await, 4096).await.unwrap();
        let base = pattern(3 * 4096, 1);
        dev.write(0, &base).await.unwrap();
        let patch = pattern(5000, 99);
        assert_eq!(dev.write(1000, &patch).await.unwrap(), 5000, "spans a block boundary");
        let mut all = vec![0u8; 3 * 4096];
        dev.read(0, &mut all).await.unwrap();
        let mut want = base.clone();
        want[1000..6000].copy_from_slice(&patch);
        assert_eq!(all, want);
        let mut small = vec![0u8; 7];
        dev.read(4093, &mut small).await.unwrap();
        assert_eq!(small, want[4093..4100].to_vec(), "a read across a boundary");
        assert!(dev.write((1 << 20) - 10, &[1u8; 20]).await.is_err(), "past the end is refused");
    }

    /// Many requests at once, both engines: whole blocks in parallel, and
    /// partial writes into one block from many callers, none of which may
    /// undo another's.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn many_requests_in_flight_on_both_engines() {
        for blocking in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let path = file(&dir, 4 << 20).await;
            let mut dev = SasDevice::open_file_direct(&path, 4096).await.unwrap();
            if blocking {
                dev.io = DirectIo::blocking(dev.fd);
            }
            let dev = Arc::new(dev);
            let mut tasks = Vec::new();
            for i in 0..128u64 {
                let d = dev.clone();
                tasks.push(tokio::spawn(async move {
                    d.write(i * 8192, &pattern(8192, i as u8)).await.unwrap();
                }));
            }
            // Sixty-four callers, each patching its own 64 bytes of block 600.
            for i in 0..64u64 {
                let d = dev.clone();
                tasks.push(tokio::spawn(async move {
                    d.write(600 * 4096 + i * 64, &[i as u8 + 1; 64]).await.unwrap();
                }));
            }
            for t in tasks {
                t.await.unwrap();
            }
            for i in 0..128u64 {
                let mut back = vec![0u8; 8192];
                dev.read(i * 8192, &mut back).await.unwrap();
                assert_eq!(back, pattern(8192, i as u8), "block {i} ({})", dev.engine());
            }
            let mut blk = vec![0u8; 4096];
            dev.read(600 * 4096, &mut blk).await.unwrap();
            for i in 0..64usize {
                assert!(blk[i * 64..i * 64 + 64].iter().all(|b| *b == i as u8 + 1), "caller {i} lost ({})", dev.engine());
            }
        }
    }

    /// A caller that gives up mid-request must not take the device with it:
    /// the buffer belongs to the operation, not to the future.
    #[tokio::test]
    async fn a_dropped_request_leaves_the_device_working() {
        let dir = tempfile::tempdir().unwrap();
        let dev = Arc::new(SasDevice::open_file_direct(&file(&dir, 64 << 20).await, 4096).await.unwrap());
        for _ in 0..16 {
            let d = dev.clone();
            let t = tokio::spawn(async move {
                let mut buf = vec![0u8; 32 << 20];
                let _ = d.read(0, &mut buf).await;
            });
            tokio::task::yield_now().await;
            t.abort();
        }
        dev.write(0, &[5u8; 4096]).await.unwrap();
        let mut back = [0u8; 4096];
        dev.read(0, &mut back).await.unwrap();
        assert!(back.iter().all(|b| *b == 5));
    }

    /// A slab formats, takes data and reopens on a block device the way it
    /// did on a FileDevice — so a slab laid through FileDevice is adopted as
    /// it is, with nothing moved (#140).
    #[tokio::test]
    async fn a_slab_laid_through_a_file_reopens_o_direct_with_its_data() {
        use crate::drive::slab::Slab;
        use crate::placement::topology::StorageTier;
        let dir = tempfile::tempdir().unwrap();
        let path = file(&dir, 32 << 20).await;
        let vol = crate::volume::extent::VolumeId(uuid::Uuid::new_v4());
        let slot = {
            let fdev = crate::drive::filedev::FileDevice::open(&path).await.unwrap();
            let mut slab = Slab::format(Arc::new(fdev), 1 << 20, StorageTier::Hot).await.unwrap();
            let slot = slab.allocate(vol, 3).await.unwrap();
            slab.write_slot(slot, 0, &pattern(1 << 20, 42)).await.unwrap();
            slot
        };
        let dev = SasDevice::open_file_direct(&path, 4096).await.unwrap();
        let slab = Slab::open(Arc::new(dev)).await.unwrap();
        assert_eq!(slab.find_slot(vol, 3).await, Some(slot));
        let mut back = vec![0u8; 1 << 20];
        slab.read_slot(slot, 0, &mut back).await.unwrap();
        assert_eq!(back, pattern(1 << 20, 42));
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::drive::slab::Slab;
    use crate::drive::slab_registry::SlabRegistry;
    use crate::fs::ext4::{check, format, Ext4Params};
    use crate::placement::topology::StorageTier;
    use crate::volume::gem::GlobalExtentMap;
    use crate::volume::thin::{PlacementPolicy, ThinVolume, ThinVolumeHandle};

    /// The device these tests need: a block device with a 4096-byte logical
    /// block, which a regular file cannot stand in for. On the build box:
    ///
    ///     truncate -s 256M /build/images/align.img
    ///     losetup -b 4096 --show -f /build/images/align.img   # -> /dev/loopN
    ///     STORMBLOCK_4K_LOOP=/dev/loopN cargo test sas -- --ignored
    fn loop_device() -> Option<String> {
        std::env::var("STORMBLOCK_4K_LOOP").ok()
    }

    /// The exact failure from the appliance: a buffer from `vec!` is not
    /// page-aligned, and O_DIRECT refuses it whatever the offset and length.
    /// The drive owns the O_DIRECT contract, so it bounces the buffer, and
    /// the write — and the read back into another `Vec` — succeed.
    #[tokio::test]
    #[ignore = "needs STORMBLOCK_4K_LOOP, a block device with 4096-byte sectors"]
    async fn a_malloc_buffer_is_written_through_o_direct() {
        let Some(path) = loop_device() else { return };
        let dev = SasDevice::open(&path).await.unwrap();
        assert_eq!(dev.block_size(), 4096, "{path} is not a 4 KiB-sector device");

        let pattern: Vec<u8> = (0..(1usize << 20)).map(|i| (i % 251) as u8).collect();
        // Whatever malloc did, the drive must cope; and if malloc happened to
        // hand back a page-aligned buffer this run, it proves nothing, so
        // take an offset copy that certainly is not.
        let skewed = &pattern[16..(1 << 20) - 4096 + 16];
        assert_ne!(skewed.as_ptr() as usize % 4096, 0);
        assert_eq!(dev.write(4096, skewed).await.unwrap(), skewed.len());

        let mut back = vec![0u8; skewed.len() + 16];
        let back = &mut back[16..];
        assert_ne!(back.as_ptr() as usize % 4096, 0);
        assert_eq!(dev.read(4096, back).await.unwrap(), skewed.len());
        assert_eq!(back, skewed);

        // A request that is not whole blocks is widened by the device
        // (#140): read the edges, patch, write back.
        assert_eq!(dev.write(4096 + 100, &pattern[..1024]).await.unwrap(), 1024);
        let mut round = vec![0u8; 1024];
        dev.read(4096 + 100, &mut round).await.unwrap();
        assert_eq!(round, &pattern[..1024]);
    }

    /// The whole provisioning path: a slab on the 4 KiB drive, a thin volume
    /// on the slab, an ext4 template formatted onto it through the
    /// `BlockDevice` seam, and the result checked clean. This is what the
    /// appliance does for every PVC blank, and what failed at offset 45056.
    #[tokio::test]
    #[ignore = "needs STORMBLOCK_4K_LOOP, a block device with 4096-byte sectors"]
    async fn an_ext4_template_formats_on_a_thin_volume_over_a_4k_drive() {
        let Some(path) = loop_device() else { return };
        let dev = SasDevice::open(&path).await.unwrap();
        assert_eq!(dev.block_size(), 4096);

        let backing: Arc<dyn BlockDevice> = Arc::new(dev);
        let slab = Slab::format(backing, 1 << 20, StorageTier::Hot).await.unwrap();
        let mut registry = SlabRegistry::new();
        registry.add(slab);
        let registry = Arc::new(crate::lockwatch::TrackedRwLock::new(registry));
        let gem = Arc::new(crate::lockwatch::TrackedRwLock::new(GlobalExtentMap::new()));
        let vol = ThinVolume::new("blank-ext4-64M".to_string(), 64 << 20, 1 << 20);
        let handle: Arc<dyn BlockDevice> = Arc::new(ThinVolumeHandle::new(
            vol,
            gem,
            registry,
            PlacementPolicy::default(),
        ));
        assert_eq!(handle.block_size(), 4096);

        let report = format(&handle, &Ext4Params::default())
            .await
            .expect("formatting a 64M template on a thin volume over a 4 KiB drive");
        assert_eq!(report.block_size, 4096);

        let fsck = check(&handle).await.unwrap();
        assert!(fsck.is_clean(), "{:?}", fsck.problems);
    }
}
