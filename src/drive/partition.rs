//! A partition, as a `BlockDevice`.
//!
//! A window onto another device: reads and writes are clamped to the window
//! and offset by its start. That is what lets anything that formats a device —
//! a slab, a filesystem — be pointed at one partition of an image without
//! knowing it is inside one, and it is how an image is assembled out of the
//! same code paths that run against a real disk.

use std::sync::Arc;

use async_trait::async_trait;

use super::{BlockDevice, DeviceId, DriveError, DriveResult, DriveType, SmartData};

pub struct PartitionDevice {
    inner: Arc<dyn BlockDevice>,
    id: DeviceId,
    start: u64,
    len: u64,
    /// The block size this window presents, when it is not the inner
    /// device's. See [`PartitionDevice::with_block_size`].
    block_size: Option<u32>,
}

impl PartitionDevice {
    /// `start` and `len` are byte offsets into `inner`, and both must be
    /// block-aligned — a partition that begins mid-block could not be written
    /// without a read-modify-write of a neighbour's bytes.
    pub fn new(inner: Arc<dyn BlockDevice>, start: u64, len: u64) -> DriveResult<Self> {
        let bs = inner.block_size() as u64;
        if start % bs != 0 {
            return Err(DriveError::NotAligned { offset: start, block_size: bs as u32 });
        }
        if len % bs != 0 {
            return Err(DriveError::NotAligned { offset: len, block_size: bs as u32 });
        }
        if start + len > inner.capacity_bytes() {
            return Err(DriveError::OutOfRange {
                offset: start,
                len,
                capacity: inner.capacity_bytes(),
            });
        }
        Ok(PartitionDevice::new_unchecked(inner, start, len))
    }

    /// A window that presents `block_size` rather than the inner device's.
    ///
    /// For what formats a filesystem in the *medium's* sector size, when the
    /// device underneath reports something else: a `FileDevice` on a
    /// 512-byte drive says 4096 (its preferred I/O size), and a FAT laid at
    /// 4096 on a drive firmware reads at 512 is one firmware cannot mount
    /// (#123). Only for inner devices that take any offset — a file, not an
    /// `O_DIRECT` path.
    pub fn with_block_size(
        inner: Arc<dyn BlockDevice>,
        start: u64,
        len: u64,
        block_size: u32,
    ) -> DriveResult<Self> {
        let bs = block_size as u64;
        if bs == 0 || start % bs != 0 {
            return Err(DriveError::NotAligned { offset: start, block_size });
        }
        if len % bs != 0 {
            return Err(DriveError::NotAligned { offset: len, block_size });
        }
        if start + len > inner.capacity_bytes() {
            return Err(DriveError::OutOfRange { offset: start, len, capacity: inner.capacity_bytes() });
        }
        let mut p = PartitionDevice::new_unchecked(inner, start, len);
        p.block_size = Some(block_size);
        Ok(p)
    }

    fn new_unchecked(inner: Arc<dyn BlockDevice>, start: u64, len: u64) -> Self {
        let parent = inner.id().clone();
        let id = DeviceId {
            wwn: String::new(),
            // Its disk and where on it: the same every open (#65).
            uuid: super::identity::uuid_of_key(&format!("{}@{start}", parent.uuid)),
            serial: format!("{}+{}", parent.serial, start),
            model: parent.model.clone(),
            path: format!("{}@{}", parent.path, start),
        };
        PartitionDevice { inner, id, start, len, block_size: None }
    }

    pub fn start(&self) -> u64 {
        self.start
    }

    fn check(&self, offset: u64, len: u64) -> DriveResult<()> {
        if offset + len > self.len {
            return Err(DriveError::OutOfRange { offset, len, capacity: self.len });
        }
        Ok(())
    }
}

#[async_trait]
impl BlockDevice for PartitionDevice {
    fn id(&self) -> &DeviceId {
        &self.id
    }

    fn drive_id(&self) -> DeviceId {
        self.inner.drive_id()
    }

    fn drive_offset(&self) -> u64 {
        self.inner.drive_offset() + self.start
    }

    fn direct_fd(&self) -> Option<(std::os::fd::RawFd, u64)> {
        self.inner.direct_fd().map(|(fd, at)| (fd, at + self.start))
    }

    fn fabric_path(&self) -> Option<super::nvmeof_dev::FabricPath> {
        self.inner.fabric_path()
    }

    fn fabric_paths(&self) -> Vec<super::nvmeof_dev::PathStats> {
        self.inner.fabric_paths()
    }

    fn capacity_bytes(&self) -> u64 {
        self.len
    }

    fn block_size(&self) -> u32 {
        self.block_size.unwrap_or_else(|| self.inner.block_size())
    }

    fn optimal_io_size(&self) -> u32 {
        self.inner.optimal_io_size()
    }

    /// The disk's grid, when this partition starts on it (#682).
    fn write_grid(&self) -> u32 {
        let g = self.inner.write_grid();
        if g > 0 && self.start % u64::from(g) == 0 { g } else { 0 }
    }

    fn discard_granularity(&self) -> u32 {
        self.inner.discard_granularity()
    }

    fn device_type(&self) -> DriveType {
        self.inner.device_type()
    }

    fn rotational(&self) -> bool {
        self.inner.rotational()
    }

    async fn read(&self, offset: u64, buf: &mut [u8]) -> DriveResult<usize> {
        self.check(offset, buf.len() as u64)?;
        self.inner.read(self.start + offset, buf).await
    }

    async fn read_uncached(&self, offset: u64, buf: &mut [u8]) -> DriveResult<usize> {
        self.check(offset, buf.len() as u64)?;
        self.inner.read_uncached(self.start + offset, buf).await
    }

    async fn write(&self, offset: u64, buf: &[u8]) -> DriveResult<usize> {
        self.check(offset, buf.len() as u64)?;
        self.inner.write(self.start + offset, buf).await
    }

    async fn write_fua(&self, offset: u64, buf: &[u8]) -> DriveResult<usize> {
        self.check(offset, buf.len() as u64)?;
        self.inner.write_fua(self.start + offset, buf).await
    }

    async fn flush(&self) -> DriveResult<()> {
        self.inner.flush().await
    }

    async fn discard(&self, offset: u64, len: u64) -> DriveResult<()> {
        self.check(offset, len)?;
        self.inner.discard(self.start + offset, len).await
    }

    /// The drive's own zeroing, at the partition's offset (#173).
    async fn write_zeroes(&self, offset: u64, len: u64) -> DriveResult<()> {
        self.check(offset, len)?;
        self.inner.write_zeroes(self.start + offset, len).await
    }

    fn smart_status(&self) -> DriveResult<SmartData> {
        self.inner.smart_status()
    }

    fn media_errors(&self) -> u64 {
        self.inner.media_errors()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::drive::filedev::FileDevice;

    async fn dev(dir: &tempfile::TempDir, len: u64) -> Arc<dyn BlockDevice> {
        let p = dir.path().join("disk.img");
        Arc::new(
            FileDevice::open_with_capacity(p.to_str().unwrap(), len)
                .await
                .unwrap(),
        )
    }

    #[tokio::test]
    async fn a_window_reads_and_writes_only_its_own_bytes() {
        let dir = tempfile::TempDir::new().unwrap();
        let disk = dev(&dir, 1024 * 1024).await;
        let part = PartitionDevice::new(disk.clone(), 8192, 8192).unwrap();

        part.write(0, &[0xAB; 4096]).await.unwrap();
        part.flush().await.unwrap();

        // It landed at the window's start, and nowhere else.
        let mut before = [0u8; 4096];
        disk.read(4096, &mut before).await.unwrap();
        assert!(before.iter().all(|&b| b == 0), "wrote before the window");
        let mut at = [0u8; 4096];
        disk.read(8192, &mut at).await.unwrap();
        assert!(at.iter().all(|&b| b == 0xAB));
    }

    #[tokio::test]
    async fn integrity_reads_reach_the_backing_through_both_wrappers() {
        let name = format!("uncached-{}", uuid::Uuid::new_v4().simple());
        let spec = crate::drive::emulated::EmulatedSpec::parse(&format!(
            "emulated://{name}?size=1M&volatile=1"
        )).unwrap().unwrap();
        let drive: Arc<dyn BlockDevice> = Arc::new(crate::drive::emulated::open(&spec).unwrap());
        drive.write(4096, &[1; 4096]).await.unwrap();
        drive.flush().await.unwrap();
        let retry: Arc<dyn BlockDevice> = Arc::new(crate::drive::ridethrough::RideThrough::new(
            drive.clone(), std::time::Duration::from_secs(1),
        ));
        let part = PartitionDevice::new(retry, 4096, 8192).unwrap();
        part.write(0, &[2; 4096]).await.unwrap();
        let mut ordinary = [0u8; 4096];
        part.read(0, &mut ordinary).await.unwrap();
        assert_eq!(ordinary, [2; 4096]);
        let mut physical = [0u8; 4096];
        part.read_uncached(0, &mut physical).await.unwrap();
        assert_eq!(physical, [2; 4096], "integrity read must see pending device writes through both wrappers");
        assert!(part.read_uncached(8192, &mut physical).await.is_err());
        part.flush().await.unwrap();
        part.read_uncached(0, &mut physical).await.unwrap();
        assert_eq!(physical, [2; 4096]);
    }

    #[tokio::test]
    async fn a_window_cannot_be_read_or_written_past_its_end() {
        let dir = tempfile::TempDir::new().unwrap();
        let disk = dev(&dir, 1024 * 1024).await;
        let part = PartitionDevice::new(disk, 8192, 8192).unwrap();
        assert_eq!(part.capacity_bytes(), 8192);
        assert!(part.write(4096, &[0u8; 8192]).await.is_err());
        assert!(part.read(8192, &mut [0u8; 512]).await.is_err());
    }

    #[tokio::test]
    async fn an_unaligned_window_is_refused() {
        let dir = tempfile::TempDir::new().unwrap();
        let disk = dev(&dir, 1024 * 1024).await;
        assert!(PartitionDevice::new(disk.clone(), 100, 8192).is_err());
        assert!(PartitionDevice::new(disk, 8192, 100).is_err());
    }
}
