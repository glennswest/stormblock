//! ext4 — creating, checking and re-identifying filesystems on a thin volume.
//!
//! The on-disk format itself lives in [`mkfs_ext4`], a from-scratch async
//! reimplementation of `mke2fs` and `e2fsck` written against the e2fsprogs
//! source. This module is the seam between it and the engine:
//!
//! - [`VolumeDevice`] adapts a stormblock `BlockDevice` to the one that crate
//!   formats through, so a volume is formatted **in place** — no loopback, no
//!   `/dev` node, no `mkfs.ext4` subprocess, and no network round trip.
//! - [`format`] lays down a blank filesystem for a template.
//! - [`check`] runs a real fsck, which is what a seal guard needs: a
//!   superblock that merely *says* it is clean is not evidence that it is.
//! - [`stamp_uuid`] gives a copy-on-write clone its own identity.
//!
//! # Why identity is cheap here
//!
//! The default profile carries `metadata_csum`, which seeds every checksum —
//! group descriptors, bitmaps, inodes, directory blocks — from the filesystem
//! UUID. Changing the UUID would invalidate all of them, which is why it also
//! carries `metadata_csum_seed`: the seed is then stored in `s_checksum_seed`
//! and a new UUID leaves every other checksum alone. Stamping a clone stays
//! one superblock write (stormblockmk#12).
//!
//! Filesystems that predate that (an externally formatted template, say) are
//! given a seed derived from their current UUID before the stamp, which is
//! what `tune2fs -U` does for the same reason.

use std::sync::Arc;

use uuid::Uuid;

use mkfs_ext4::features::{CompatFeatures, IncompatFeatures, RoCompatFeatures};
use mkfs_ext4::fs::Filesystem;
use mkfs_ext4::fsck::{self, FsckOptions, Severity};
use mkfs_ext4::params::Params;
use mkfs_ext4::structs::superblock::state;
use mkfs_ext4::{Error as Ext4Error, Superblock, SUPERBLOCK_LEN, SUPERBLOCK_OFFSET};

use crate::drive::BlockDevice;

pub use mkfs_ext4::params::Profile as FsProfile;

// ---------------------------------------------------------------------------
// The device seam
// ---------------------------------------------------------------------------

/// A stormblock volume, as something a filesystem can be written onto.
///
/// The formatter fans out across block groups and calls `write_at` from many
/// tasks at once; thin volumes serialise only where a mapping changes, so
/// disjoint ranges proceed concurrently, which is exactly the contract.
pub struct VolumeDevice {
    dev: Arc<dyn BlockDevice>,
    /// Trust that unwritten regions read back as zeros, and satisfy
    /// `write_zeroes` by discarding instead of writing.
    thin: bool,
}

impl VolumeDevice {
    /// Wrap a volume whose unwritten extents read as zeros — a freshly
    /// created thin volume. Zeroing is then a discard, which is what keeps a
    /// template's allocation in kilobytes rather than the tens of megabytes
    /// its inode tables describe.
    pub fn thin(dev: Arc<dyn BlockDevice>) -> Self {
        VolumeDevice { dev, thin: true }
    }

    /// Wrap a device that may hold old data, so zeroing writes real zeros.
    pub fn opaque(dev: Arc<dyn BlockDevice>) -> Self {
        VolumeDevice { dev, thin: false }
    }

    fn io(offset: u64, e: crate::drive::DriveError) -> Ext4Error {
        Self::io_op("io", offset, 0, e)
    }

    /// The same, naming the operation and its length.
    ///
    /// "device I/O failed at offset 45056" says nothing about whether the
    /// device refused a read, a write or a discard, and the three have
    /// different causes. An afternoon went into guessing which one produced an
    /// `EINVAL` here; the error should have said.
    fn io_op(op: &str, offset: u64, len: u64, e: crate::drive::DriveError) -> Ext4Error {
        tracing::warn!(op, offset, len, error = %e, "device refused an operation");
        Ext4Error::Io {
            offset,
            source: std::io::Error::other(format!("{op} of {len} bytes: {e}")),
        }
    }
}

#[async_trait::async_trait]
impl mkfs_ext4::BlockDevice for VolumeDevice {
    fn size(&self) -> u64 {
        self.dev.capacity_bytes()
    }

    /// The volume's logical sector, which the formatter takes as the floor for
    /// the filesystem's block size.
    ///
    /// Without this the size classes decide alone: a 256 MiB volume gets 1 KiB
    /// blocks, which `e2fsck` is perfectly happy with and the kernel refuses to
    /// mount on a 4 KiB-sector LUN — `EXT4-fs (sdb): bad block size 1024`.
    fn logical_sector_size(&self) -> u32 {
        self.dev.block_size().max(512)
    }

    async fn read_at(&self, offset: u64, buf: &mut [u8]) -> mkfs_ext4::Result<()> {
        let mut done = 0usize;
        while done < buf.len() {
            let end = buf.len();
            // Thin volumes return short reads at extent boundaries.
            let n = self
                .dev
                .read(offset + done as u64, &mut buf[done..end])
                .await
                .map_err(|e| Self::io_op("read", offset + done as u64, (end - done) as u64, e))?;
            if n == 0 {
                return Err(Ext4Error::Io {
                    offset: offset + done as u64,
                    source: std::io::Error::from(std::io::ErrorKind::UnexpectedEof),
                });
            }
            done += n;
        }
        Ok(())
    }

    async fn write_at(&self, offset: u64, buf: &[u8]) -> mkfs_ext4::Result<()> {
        let mut done = 0usize;
        while done < buf.len() {
            let n = self
                .dev
                .write(offset + done as u64, &buf[done..])
                .await
                .map_err(|e| Self::io_op("write", offset + done as u64, (buf.len() - done) as u64, e))?;
            if n == 0 {
                return Err(Ext4Error::Io {
                    offset: offset + done as u64,
                    source: std::io::Error::from(std::io::ErrorKind::WriteZero),
                });
            }
            done += n;
        }
        Ok(())
    }

    async fn flush(&self) -> mkfs_ext4::Result<()> {
        self.dev.flush().await.map_err(|e| Self::io(0, e))
    }

    /// On a thin volume, zeroing a range is discarding it: an extent nobody
    /// maps reads back as zeros and costs nothing. Only whole slots can be
    /// released, so the unaligned edges are still written.
    async fn write_zeroes(&self, offset: u64, len: u64) -> mkfs_ext4::Result<()> {
        if !self.thin || len == 0 {
            return default_write_zeroes(self, offset, len).await;
        }
        let gran = self.dev.discard_granularity().max(1) as u64;
        let first = offset.div_ceil(gran) * gran;
        let last = (offset + len) / gran * gran;
        if last <= first {
            return default_write_zeroes(self, offset, len).await;
        }
        default_write_zeroes(self, offset, first - offset).await?;
        self.dev
            .discard(first, last - first)
            .await
            .map_err(|e| Self::io_op("discard", first, last - first, e))?;
        default_write_zeroes(self, last, offset + len - last).await
    }
}

/// Write real zeros, in chunks.
async fn default_write_zeroes(
    dev: &VolumeDevice,
    offset: u64,
    len: u64,
) -> mkfs_ext4::Result<()> {
    use mkfs_ext4::BlockDevice as _;
    const CHUNK: usize = 1 << 20;
    if len == 0 {
        return Ok(());
    }
    let zeroes = vec![0u8; CHUNK.min(len as usize)];
    let mut written = 0u64;
    while written < len {
        let n = ((len - written) as usize).min(zeroes.len());
        dev.write_at(offset + written, &zeroes[..n]).await?;
        written += n as u64;
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Formatting
// ---------------------------------------------------------------------------

/// How to lay down a filesystem.
///
/// The knobs are `mke2fs`'s, because that is the vocabulary every consumer
/// already speaks — a profile plus an `-O` feature list.
#[derive(Debug, Clone)]
pub struct Ext4Params {
    /// ext2, ext3 or ext4. **ext4 by default**, which is what `mke2fs -t ext4`
    /// and RouterOS's own `format-drive` produce: journal, extents,
    /// `flex_bg`, `64bit`, `metadata_csum` and `metadata_csum_seed`.
    pub profile: FsProfile,
    /// Volume label (16 bytes on disk, truncated).
    pub label: String,
    /// Filesystem UUID. Templates get one here; clones get a fresh one at
    /// clone time via [`stamp_uuid`].
    pub uuid: Uuid,
    /// Directory hash seed. `None` lets the formatter choose a random seed.
    pub hash_seed: Option<Uuid>,
    /// Fixed creation time in Unix seconds. `None` uses the current time.
    pub mkfs_time: Option<u64>,
    /// Lay down a journal. `None` follows the profile — ext4 and ext3 have
    /// one, ext2 does not.
    ///
    /// Turning it off is a real choice for a consumer that cannot replay one:
    /// a journal that ever goes dirty on RouterOS leaves the filesystem
    /// read-only for good, while a Linux host or VM wants the crash
    /// consistency.
    pub journal: Option<bool>,
    /// A `mke2fs -O`-style list applied over the profile, e.g. `"^64bit"` or
    /// `"^metadata_csum,^flex_bg"`.
    pub features: Option<String>,
    /// One inode per this many bytes (`mke2fs -i`). `None` uses the default
    /// for the filesystem size.
    pub bytes_per_inode: Option<u32>,
    /// Percentage of blocks reserved for root.
    pub reserved_percent: f64,
    /// Filesystem block size. `None` lets the formatter decide: the size
    /// classes as `mke2fs` computes them, with the volume's logical sector as
    /// the floor (see [`VolumeDevice::logical_sector_size`]).
    pub block_size: Option<u32>,
    /// Trust that the target reads back as zeros, so zeroing is a discard.
    /// True for a freshly created thin volume.
    pub assume_blank: bool,
}

impl Default for Ext4Params {
    fn default() -> Self {
        Ext4Params {
            profile: FsProfile::Ext4,
            label: String::new(),
            uuid: Uuid::new_v4(),
            hash_seed: None,
            mkfs_time: None,
            journal: None,
            features: None,
            bytes_per_inode: None,
            reserved_percent: 5.0,
            block_size: None,
            assume_blank: true,
        }
    }
}

impl Ext4Params {
    fn build(&self) -> Params {
        let mut p = Params::new(self.profile)
            .label(self.label.clone())
            .uuid(*self.uuid.as_bytes())
            .reserved_percent(self.reserved_percent);
        if let Some(spec) = &self.features {
            p = p.features(spec.clone());
        }
        if let Some(ratio) = self.bytes_per_inode {
            p = p.inode_ratio(ratio);
        }
        if let Some(bs) = self.block_size {
            p = p.block_size(bs);
        }
        if let Some(secs) = self.mkfs_time {
            p = p.mkfs_time(secs);
        }
        if let Some(seed) = self.hash_seed {
            p.hash_seed = Some(*seed.as_bytes());
        }
        if self.journal == Some(false) {
            p = p.no_journal();
        }
        p
    }
}

/// What a format produced.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ext4Report {
    pub block_size: u32,
    pub blocks: u64,
    pub inodes: u32,
    pub free_blocks: u64,
    pub group_count: u32,
    pub journal_blocks: u32,
    pub uuid: Uuid,
    pub label: String,
}

/// Volumes this size and under get no journal unless one is asked for.
///
/// 8 MiB is exactly where `mkfs-ext4`'s size class starts adding its 4 MB
/// journal, and it is the one size at which doing so makes a volume hold
/// *less* than a smaller one: 3.3 MB usable against 6.4 MB at 7 MB. Measured
/// in `tests/small_volumes.rs`.
///
/// Below 8 MiB this changes nothing any more — `mkfs-ext4` v2.0.4 declines the
/// journal there itself, and clears the feature with it (mkfs.ext4.rs#3).
/// The rule exists for the cliff at 8 MiB alone.
pub const JOURNAL_FLOOR_BYTES: u64 = 8 * 1024 * 1024;

/// Write a blank filesystem over the whole device.
pub async fn format(dev: &Arc<dyn BlockDevice>, params: &Ext4Params) -> anyhow::Result<Ext4Report> {
    let target = if params.assume_blank {
        VolumeDevice::thin(dev.clone())
    } else {
        VolumeDevice::opaque(dev.clone())
    };

    // At the floor, the default journal is worse than none: measured in
    // `tests/small_volumes.rs`, an 8 MB volume with the default 4 MB journal
    // has 3.3 MB usable, while a 7 MB one with no journal has 6.4 MB — the
    // larger volume holds less. `mkfs-ext4` turns the journal on from 2048
    // blocks up, which lands exactly on the wrong side of that. Above the
    // floor it amortises (32% at 16 MB, 13% at 64 MB) and is kept, because a
    // consumer with no clean unmount needs it.
    //
    // Only when the caller has not decided: an explicit `journal` is obeyed.
    let mut params = params.clone();
    if params.journal.is_none() && dev.capacity_bytes() <= JOURNAL_FLOOR_BYTES {
        params.journal = Some(false);
    }
    let params = &params;

    let report = mkfs_ext4::format::format(&target, &params.build())
        .await
        .map_err(|e| anyhow::anyhow!("formatting {}: {e}", params.profile.name()))?;

    tracing::info!(
        profile = params.profile.name(),
        blocks = report.blocks_count,
        inodes = report.inodes_count,
        groups = report.group_count,
        journal = report.journal_blocks,
        label = %params.label,
        "filesystem written"
    );

    Ok(Ext4Report {
        block_size: report.block_size,
        blocks: report.blocks_count,
        inodes: report.inodes_count,
        free_blocks: report.free_blocks_count,
        group_count: report.group_count,
        journal_blocks: report.journal_blocks,
        uuid: Uuid::from_bytes(report.uuid),
        label: report.label,
    })
}

// ---------------------------------------------------------------------------
// Reading
// ---------------------------------------------------------------------------

/// What the engine reads off a superblock.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ext4Layout {
    pub block_size: u64,
    pub blocks_count: u64,
    pub inodes_count: u32,
    pub group_count: u64,
    pub state: u16,
    pub uuid: Uuid,
    pub label: String,
    pub has_journal: bool,
    pub needs_recovery: bool,
    pub metadata_csum: bool,
    pub csum_seed: bool,
    pub sixty_four_bit: bool,
    /// Cleanly unmounted, nothing pending.
    pub clean: bool,
}

impl Ext4Layout {
    pub fn size_bytes(&self) -> u64 {
        self.blocks_count * self.block_size
    }

    /// The `mke2fs -t` name this filesystem would answer to.
    pub fn profile_name(&self) -> &'static str {
        if self.metadata_csum || self.sixty_four_bit {
            "ext4"
        } else if self.has_journal {
            "ext3"
        } else {
            "ext2"
        }
    }
}

fn layout_of(sb: &Superblock) -> Ext4Layout {
    let has_journal = sb.feature_compat.contains(CompatFeatures::HAS_JOURNAL);
    let needs_recovery = sb.feature_incompat.contains(IncompatFeatures::RECOVER);
    let st = sb.state;
    Ext4Layout {
        block_size: sb.block_size() as u64,
        blocks_count: sb.blocks_count,
        inodes_count: sb.inodes_count,
        group_count: sb.group_count() as u64,
        state: st,
        uuid: Uuid::from_bytes(sb.uuid),
        label: sb.label(),
        has_journal,
        needs_recovery,
        metadata_csum: sb
            .feature_ro_compat
            .contains(RoCompatFeatures::METADATA_CSUM),
        csum_seed: sb.feature_incompat.contains(IncompatFeatures::CSUM_SEED),
        sixty_four_bit: sb
            .feature_incompat
            .contains(IncompatFeatures::SIXTY_FOUR_BIT),
        clean: st & state::VALID_FS != 0
            && st & state::ERROR_FS == 0
            && st & state::ORPHAN_FS == 0
            && !needs_recovery,
    }
}

/// Read and parse the primary superblock.
pub async fn read_layout(dev: &Arc<dyn BlockDevice>) -> anyhow::Result<Ext4Layout> {
    let target = VolumeDevice::opaque(dev.clone());
    let sb = read_superblock(&target).await?;
    Ok(layout_of(&sb))
}

async fn read_superblock(target: &VolumeDevice) -> anyhow::Result<Superblock> {
    use mkfs_ext4::BlockDevice as _;
    let mut buf = vec![0u8; SUPERBLOCK_LEN];
    target
        .read_at(SUPERBLOCK_OFFSET, &mut buf)
        .await
        .map_err(|e| anyhow::anyhow!("reading superblock: {e}"))?;
    let sb = Superblock::decode(&buf)
        .map_err(|e| anyhow::anyhow!("no usable filesystem on this volume: {e}"))?;
    Ok(sb)
}

// ---------------------------------------------------------------------------
// The seal guard
// ---------------------------------------------------------------------------

/// Why a filesystem must not be sealed as a template.
///
/// A sealed template is the ancestor of every clone that follows, so this
/// checks the filesystem itself rather than taking the superblock's word for
/// it. A template that seals dirty does not fail at seal time — it fails
/// later, inside a container, as `Read-only file system`
/// (stormblock-registry#10).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SealBlocker {
    /// `VALID_FS` clear — never cleanly unmounted.
    NotCleanlyUnmounted,
    /// `ERROR_FS` set — the kernel recorded an error against this filesystem.
    ErrorFlagSet,
    /// `RECOVER` set — a journal replay is pending, which a consumer that
    /// cannot replay one mounts read-only.
    RecoveryPending,
    /// `ORPHAN_FS` set — orphan inode cleanup is pending.
    OrphanCleanupPending,
    /// fsck found something structurally wrong.
    FsckProblem { code: &'static str, message: String },
}

impl std::fmt::Display for SealBlocker {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SealBlocker::NotCleanlyUnmounted => {
                write!(f, "filesystem was never cleanly unmounted (VALID_FS clear)")
            }
            SealBlocker::ErrorFlagSet => {
                write!(f, "filesystem has errors recorded (ERROR_FS set)")
            }
            SealBlocker::RecoveryPending => write!(
                f,
                "journal replay is pending (RECOVER set) — a consumer that cannot replay mounts read-only"
            ),
            SealBlocker::OrphanCleanupPending => {
                write!(f, "orphan inode cleanup is pending (ORPHAN_FS set)")
            }
            SealBlocker::FsckProblem { code, message } => write!(f, "fsck: {code}: {message}"),
        }
    }
}

/// Superblock flags plus a full fsck pass. Empty means sealable.
///
/// The fsck is the part that earns its keep: `VALID_FS` is a claim the last
/// writer made about itself, while a check walks the inodes, bitmaps and
/// directory tree and compares them against what the counters say.
pub async fn seal_blockers(dev: &Arc<dyn BlockDevice>) -> anyhow::Result<Vec<SealBlocker>> {
    let target = VolumeDevice::opaque(dev.clone());
    let sb = read_superblock(&target).await?;
    let layout = layout_of(&sb);

    let mut out = Vec::new();
    if layout.state & state::VALID_FS == 0 {
        out.push(SealBlocker::NotCleanlyUnmounted);
    }
    if layout.state & state::ERROR_FS != 0 {
        out.push(SealBlocker::ErrorFlagSet);
    }
    if layout.needs_recovery {
        out.push(SealBlocker::RecoveryPending);
    }
    if layout.state & state::ORPHAN_FS != 0 {
        out.push(SealBlocker::OrphanCleanupPending);
    }

    // `force` so the check runs even on a filesystem that calls itself clean:
    // "clean" is the claim under examination.
    let report = fsck::check(
        VolumeDevice::opaque(dev.clone()),
        &FsckOptions {
            repair: false,
            force: true,
            preen: false,
        },
    )
    .await
    .map_err(|e| anyhow::anyhow!("checking the filesystem: {e}"))?;
    for p in report.problems.iter().filter(|p| p.severity > Severity::Info) {
        out.push(SealBlocker::FsckProblem {
            code: p.code,
            message: p.message.clone(),
        });
    }

    Ok(out)
}

/// Run a check over a volume, reporting what it found.
pub async fn check(dev: &Arc<dyn BlockDevice>) -> anyhow::Result<fsck::FsckReport> {
    fsck::check(
        VolumeDevice::opaque(dev.clone()),
        &FsckOptions {
            repair: false,
            force: true,
            preen: false,
        },
    )
    .await
    .map_err(|e| anyhow::anyhow!("checking the filesystem: {e}"))
}

/// What a mount does before anything reads the metadata, done to a copy:
/// the journal replayed, the orphans released and the superblock's free
/// counts summed from the group descriptors.
#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct Replayed {
    /// Transactions replayed from the journal (0: it needed none).
    pub transactions: u32,
    /// Blocks written to their home locations by the replay.
    pub blocks: u64,
    /// Orphan inodes released, as a mount releases them.
    pub orphans: usize,
    /// What the replay could not do, as the check would say it.
    pub errors: Vec<String>,
    /// The superblock's free counts were taken from the group descriptors,
    /// as a mount takes them.
    pub summary_counted: bool,
}

/// Check a **copy** of a filesystem as the kernel would find it at its next
/// mount: the journal replayed, the orphans released and the superblock's
/// free counts taken from the group descriptors first, then the
/// read-only check (`e2fsck -fn` after a mount and unmount).
///
/// `dev` is written to, so it must be the caller's own copy: a point-in-time
/// snapshot of a mounted volume (#496). Read without the replay, a mounted
/// filesystem's home locations come from different transactions (the
/// journal holds the newer copies), and the check reports bitmaps, counts and
/// checksums that no mount would ever see.
pub async fn check_replayed(
    dev: &Arc<dyn BlockDevice>,
) -> anyhow::Result<(fsck::FsckReport, Replayed)> {
    use mkfs_ext4::recovery::{self, Journal};
    let mut fs = Filesystem::open(VolumeDevice::opaque(dev.clone()))
        .await
        .map_err(|e| anyhow::anyhow!("opening the filesystem: {e}"))?;
    let mut done = Replayed::default();
    let sb = fs.superblock().clone();
    if sb.feature_compat.contains(CompatFeatures::HAS_JOURNAL)
        && sb.feature_incompat.contains(IncompatFeatures::RECOVER)
    {
        // A journal that cannot be replayed is left for the check to report
        // (`journal-unreplayable`), as it would be on the volume itself.
        if let Ok(mut journal) = Journal::open(&fs)
            .await
            .map_err(|e| anyhow::anyhow!("reading the journal: {e}"))?
        {
            let r = recovery::recover(&fs, &mut journal)
                .await
                .map_err(|e| anyhow::anyhow!("replaying the journal: {e}"))?;
            fs.reload().await.map_err(|e| anyhow::anyhow!("rereading after the replay: {e}"))?;
            let sb = fs.superblock_mut();
            sb.feature_incompat.remove(IncompatFeatures::RECOVER);
            if !r.errors.is_empty() {
                sb.state &= !state::VALID_FS;
            }
            if r.errno != 0 {
                sb.state |= state::ERROR_FS;
            }
            fs.flush_superblock().await.map_err(|e| anyhow::anyhow!("{e}"))?;
            done.transactions = r.transaction_count();
            done.blocks = r.blocks_replayed;
            done.errors = r.errors;
        }
    }
    if mkfs_ext4::orphan::has_orphans(fs.superblock()) {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs() as u32)
            .unwrap_or(0);
        let released = mkfs_ext4::orphan::release_orphans(&mut fs, now)
            .await
            .map_err(|e| anyhow::anyhow!("releasing orphans: {e}"))?;
        done.orphans = released.released.len();
        done.errors.extend(released.errors);
    }
    // The superblock's free counts are a summary the kernel keeps in memory
    // and writes back lazily; a mount sums the group descriptors' counts
    // instead (ext4_fill_super), so a mounted filesystem's on-disk summary
    // is stale by design. Taken as a mount takes it: the descriptors' counts
    // are still checked against the bitmaps.
    let (blocks, inodes) = fs.group_descs().iter().fold((0u64, 0u64), |(b, i), g| {
        (b + u64::from(g.free_blocks_count), i + u64::from(g.free_inodes_count))
    });
    let sb = fs.superblock_mut();
    if sb.free_blocks_count != blocks || u64::from(sb.free_inodes_count) != inodes {
        sb.free_blocks_count = blocks;
        sb.free_inodes_count = inodes as u32;
        fs.flush_superblock().await.map_err(|e| anyhow::anyhow!("{e}"))?;
        done.summary_counted = true;
    }
    let report = fsck::check_opened(
        &mut fs,
        &FsckOptions {
            repair: false,
            force: true,
            preen: false,
        },
    )
    .await
    .map_err(|e| anyhow::anyhow!("checking the filesystem: {e}"))?;
    Ok((report, done))
}

/// What a check found that a mount would not put right, in words.
pub fn faults(report: &fsck::FsckReport) -> Vec<String> {
    report.problems.iter().filter(|p| p.severity > Severity::Info).map(|p| format!("{}: {}", p.code, p.message)).collect()
}

/// Check and correct what can be corrected.
///
/// RouterOS has no fsck and cannot cleanly unmount a network disk, so the
/// engine is the only place a volume it left dirty can be repaired.
pub async fn repair(dev: &Arc<dyn BlockDevice>) -> anyhow::Result<fsck::FsckReport> {
    fsck::check(VolumeDevice::opaque(dev.clone()), &FsckOptions::repair())
        .await
        .map_err(|e| anyhow::anyhow!("repairing the filesystem: {e}"))
}

/// What [`mend_orphan_file`] found in a filesystem's orphan file.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OrphanMend {
    /// Blocks the orphan file has.
    pub blocks: u64,
    /// Logical blocks rewritten, in order.
    pub rewritten: Vec<u64>,
    /// How many of those read as all zeros (as an extent that lost its mapping
    /// reads, #451): the repair overwrites the evidence, so it is said here.
    pub zeroed: u64,
    /// The first one's block on the device, to place it against the extents.
    pub first_physical: Option<u64>,
    /// Logical blocks of its size with nothing mapped (only a new orphan file
    /// would answer those, which is not built here).
    pub unmapped: u64,
}

/// Rewrite every orphan file block a mount would refuse (#532): the kernel
/// reads each at mount (`ext4_init_orphan_info`), and a wrong magic or checksum
/// in any of them fails the mount. A block rewritten comes back empty, as
/// `e2fsck` leaves it: what it held cannot be trusted, and the most an entry
/// could have been is an inode to release, which a later check finds anyway.
///
/// mkfs-ext4's fsck does not read these blocks unless there are orphans to
/// release, so it calls such a filesystem clean (mkfs.ext4.rs, filed from #532).
/// This goes when a release of that crate does it.
pub async fn mend_orphan_file(dev: &Arc<dyn BlockDevice>) -> anyhow::Result<OrphanMend> {
    use mkfs_ext4::bytes::{get_u32, put_u32};
    use mkfs_ext4::csum::crc32c;
    use mkfs_ext4::format::{ORPHAN_BLOCK_MAGIC, ORPHAN_TAIL_LEN};
    use mkfs_ext4::BlockDevice as _;

    let fs = Filesystem::open(VolumeDevice::opaque(dev.clone()))
        .await
        .map_err(|e| anyhow::anyhow!("opening the filesystem: {e}"))?;
    let sb = fs.superblock();
    let mut out = OrphanMend::default();
    if !sb.feature_compat.contains(CompatFeatures::ORPHAN_FILE) || sb.orphan_file_inum == 0 {
        return Ok(out);
    }
    let inum = sb.orphan_file_inum;
    let inode = fs.read_inode(inum).await.map_err(|e| anyhow::anyhow!("reading orphan file inode {inum}: {e}"))?;
    let mut blocks = std::collections::BTreeMap::new();
    fs.walk_blocks(&inode, |b| {
        if let Some(logical) = b.logical {
            blocks.insert(logical, b.physical);
        }
    })
    .await
    .map_err(|e| anyhow::anyhow!("walking the orphan file: {e}"))?;

    let block_size = u64::from(fs.block_size());
    let tail = block_size as usize - ORPHAN_TAIL_LEN;
    let slots = tail / 4 * 4;
    let csum = |physical: u64, buf: &[u8]| {
        let mut crc = crc32c(fs.csum_seed(), &inum.to_le_bytes());
        crc = crc32c(crc, &inode.generation.to_le_bytes());
        crc = crc32c(crc, &physical.to_le_bytes());
        crc32c(crc, &buf[..slots])
    };
    out.blocks = blocks.len() as u64;
    out.unmapped = (inode.size / block_size).saturating_sub(out.blocks);
    for (logical, physical) in blocks {
        let buf = fs.read_block(physical).await.map_err(|e| anyhow::anyhow!("reading orphan file block {logical}: {e}"))?;
        let good = get_u32(&buf, tail) == ORPHAN_BLOCK_MAGIC
            && (!fs.has_metadata_csum() || get_u32(&buf, tail + 4) == csum(physical, &buf));
        if good {
            continue;
        }
        let mut fresh = vec![0u8; block_size as usize];
        put_u32(&mut fresh, tail, ORPHAN_BLOCK_MAGIC);
        if fs.has_metadata_csum() {
            let crc = csum(physical, &fresh);
            put_u32(&mut fresh, tail + 4, crc);
        }
        fs.write_block(physical, &fresh).await.map_err(|e| anyhow::anyhow!("rewriting orphan file block {logical}: {e}"))?;
        out.rewritten.push(logical);
        out.zeroed += u64::from(buf.iter().all(|b| *b == 0));
        out.first_physical.get_or_insert(physical);
    }
    if !out.rewritten.is_empty() {
        fs.device().flush().await.map_err(|e| anyhow::anyhow!("flushing the orphan file: {e}"))?;
    }
    Ok(out)
}

/// What [`repair_refused`] did.
#[derive(Debug, Default)]
pub struct RefusedRepair {
    pub orphan: OrphanMend,
    /// What the repair passes corrected, as they said it.
    pub fixed: Vec<String>,
    /// What is still wrong: empty means a mount should take it now.
    pub left: Vec<String>,
}

/// Repair a filesystem a mount refused (#532), as `e2fsck -fy` would. Only for
/// that: a repair writes, and a filesystem the kernel mounts is left to it.
/// The journal is replayed first (the repair's first step), since it may hold
/// newer copies of the orphan file's blocks.
pub async fn repair_refused(dev: &Arc<dyn BlockDevice>) -> anyhow::Result<RefusedRepair> {
    let mut out = RefusedRepair::default();
    let mut take_fixes = |r: &fsck::FsckReport| {
        out.fixed.extend(r.problems.iter().filter(|p| p.fixed).map(|p| format!("{}: {}", p.code, p.message)));
    };
    take_fixes(&repair(dev).await?);
    let orphan = mend_orphan_file(dev).await?;
    if !orphan.rewritten.is_empty() {
        // Anything the first pass could not do past a bad orphan block.
        take_fixes(&repair(dev).await?);
    }
    out.orphan = orphan;
    let last = check(dev).await?;
    out.left = last
        .problems
        .iter()
        .filter(|p| p.severity > Severity::Info)
        .map(|p| format!("{}: {}", p.code, p.message))
        .collect();
    if out.orphan.unmapped > 0 {
        out.left.push(format!("orphan-file-hole: {} block(s) of the orphan file are not mapped", out.orphan.unmapped));
    }
    Ok(out)
}

/// One problem a check found, with the paths of the inodes it names.
#[derive(Debug, Clone)]
pub struct Finding {
    /// The pass that found it.
    pub pass: u8,
    /// The check's stable short identifier (`inode-csum`, `dir-entry-type`, …).
    pub code: &'static str,
    /// What is wrong, as the check said it.
    pub message: String,
    /// Each inode the message names, with the paths that reach it (empty
    /// when no directory entry does: an orphan, or a tree too broken to walk).
    pub inodes: Vec<(u32, Vec<String>)>,
}

impl std::fmt::Display for Finding {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "pass {} {}: {}", self.pass, self.code, self.message)?;
        for (ino, paths) in &self.inodes {
            match paths.as_slice() {
                [] => write!(f, " [inode {ino}: no path reaches it]")?,
                [one] => write!(f, " [inode {ino} = {one}]")?,
                [first, rest @ ..] => {
                    write!(f, " [inode {ino} = {first} and {} more link(s)]", rest.len())?
                }
            }
        }
        Ok(())
    }
}

/// What a failed check found, in a form a person can act on (#86): every
/// problem with the paths of the inodes it names, and a count per code.
#[derive(Debug, Clone, Default)]
pub struct Explained {
    pub findings: Vec<Finding>,
    /// `(code, count)`, most frequent first.
    pub by_code: Vec<(&'static str, usize)>,
    /// Why the paths could not be looked up, when they could not.
    pub walk_error: Option<String>,
}

impl Explained {
    /// `code ×n, code ×n`, for a one-line summary.
    pub fn summary(&self) -> String {
        self.by_code
            .iter()
            .map(|(c, n)| format!("{c} \u{d7}{n}"))
            .collect::<Vec<_>>()
            .join(", ")
    }
}

/// The inode numbers a check's message names: `inode N`, `directory N`.
/// Messages are sentences, so this reads the number after either word.
pub fn inodes_named(message: &str) -> Vec<u32> {
    let mut out = Vec::new();
    let words: Vec<&str> = message.split_whitespace().collect();
    for w in words.windows(2) {
        if w[0] == "inode" || w[0] == "directory" {
            let digits: String = w[1].chars().take_while(|c| c.is_ascii_digit()).collect();
            if let Ok(n) = digits.parse::<u32>() {
                if !out.contains(&n) {
                    out.push(n);
                }
            }
        }
    }
    out
}

/// Explain a check: the problems that make it unclean (notes are not),
/// with the paths of the inodes each names. The tree is walked once, and
/// only when some problem names an inode; a walk that fails leaves the
/// findings without paths and says why.
pub async fn explain(dev: &Arc<dyn BlockDevice>, report: &fsck::FsckReport) -> Explained {
    let problems: Vec<&fsck::Problem> = report.problems.iter().filter(|p| !p.is_note()).collect();
    let mut wanted: std::collections::HashMap<u32, Vec<String>> = std::collections::HashMap::new();
    for p in &problems {
        for ino in inodes_named(&p.message) {
            wanted.entry(ino).or_default();
        }
    }
    let walk_error = if wanted.is_empty() { None } else { paths_of(dev, &mut wanted).await.err() };

    let mut counts: Vec<(&'static str, usize)> = Vec::new();
    let findings = problems
        .iter()
        .map(|p| {
            match counts.iter_mut().find(|(c, _)| *c == p.code) {
                Some((_, n)) => *n += 1,
                None => counts.push((p.code, 1)),
            }
            Finding {
                pass: p.pass,
                code: p.code,
                message: p.message.clone(),
                inodes: inodes_named(&p.message)
                    .into_iter()
                    .map(|i| (i, wanted.get(&i).cloned().unwrap_or_default()))
                    .collect(),
            }
        })
        .collect();
    counts.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(b.0)));
    Explained { findings, by_code: counts, walk_error }
}

/// Fill `wanted` with every path that reaches each of its inodes. The root
/// is inode 2 and has no entry of its own, so it is named `/`.
async fn paths_of(
    dev: &Arc<dyn BlockDevice>,
    wanted: &mut std::collections::HashMap<u32, Vec<String>>,
) -> Result<(), String> {
    if let Some(p) = wanted.get_mut(&2) {
        p.push("/".into());
    }
    let vol = fio_ext4::Volume::open(VolumeDevice::opaque(dev.clone()))
        .await
        .map_err(|e| format!("opening the filesystem to name the inodes: {e}"))?;
    let mut dirs = vec!["/".to_string()];
    let mut seen = std::collections::HashSet::new();
    seen.insert(2u32);
    let mut unread = Vec::new();
    while let Some(dir) = dirs.pop() {
        let entries = match vol.read_dir(&dir).await {
            Ok(e) => e,
            // A directory that cannot be read is often what the check is
            // about; keep walking the rest and say which.
            Err(e) => {
                unread.push(format!("{dir}: {e}"));
                continue;
            }
        };
        for e in entries {
            if e.name == "." || e.name == ".." {
                continue;
            }
            let path = if dir == "/" { format!("/{}", e.name) } else { format!("{dir}/{}", e.name) };
            if let Some(p) = wanted.get_mut(&e.inode) {
                p.push(path.clone());
            }
            if e.is_dir && seen.insert(e.inode) {
                dirs.push(path);
            }
        }
    }
    if unread.is_empty() {
        Ok(())
    } else {
        Err(format!("could not read {} directory(ies): {}", unread.len(), unread.join("; ")))
    }
}

// ---------------------------------------------------------------------------
// Identity
// ---------------------------------------------------------------------------

/// Give a filesystem a new UUID.
///
/// This is the piece that can only live in the engine: every consumer clones
/// *through* it, so a UUID stamped anywhere else leaves the clones that
/// consumer never touches sharing identity (stormblockmk#12).
///
/// With `metadata_csum_seed` — which the ext4 profile sets — the checksum seed
/// is stored in the superblock, so a new UUID invalidates nothing and this is
/// a single superblock write. On a filesystem that has `metadata_csum` without
/// the seed, the current UUID's seed is pinned into `s_checksum_seed` first
/// (what `tune2fs -U` does), so the existing checksums stay valid.
pub async fn stamp_uuid(
    dev: &Arc<dyn BlockDevice>,
    uuid: Uuid,
    backups: bool,
) -> anyhow::Result<Ext4Layout> {
    stamp_uuid_with(dev, uuid, backups, true).await
}

/// [`stamp_uuid`] with no flush of its own, for a caller whose next step
/// makes the volume durable before anything names it: a mint, whose persist
/// flushes the slab before the records that make the clone exist are written
/// (#269). On a spinning disk the stamp's own flush was two more cache
/// flushes per claim.
pub async fn stamp_uuid_unflushed(
    dev: &Arc<dyn BlockDevice>,
    uuid: Uuid,
    backups: bool,
) -> anyhow::Result<Ext4Layout> {
    stamp_uuid_with(dev, uuid, backups, false).await
}

async fn stamp_uuid_with(
    dev: &Arc<dyn BlockDevice>,
    uuid: Uuid,
    backups: bool,
    flush: bool,
) -> anyhow::Result<Ext4Layout> {
    let target = VolumeDevice::opaque(dev.clone());
    let mut fs = Filesystem::open(target)
        .await
        .map_err(|e| anyhow::anyhow!("opening the filesystem to stamp its UUID: {e}"))?;

    let old = fs.superblock().uuid;
    let has_csum = fs
        .superblock()
        .feature_ro_compat
        .contains(RoCompatFeatures::METADATA_CSUM);
    let has_seed = fs
        .superblock()
        .feature_incompat
        .contains(IncompatFeatures::CSUM_SEED);

    if has_csum && !has_seed {
        // Pin the seed the existing checksums were computed with, then declare
        // it, so changing the UUID below leaves every one of them valid.
        let seed = mkfs_ext4::csum::seed_from_uuid(&old);
        let sb = fs.superblock_mut();
        sb.checksum_seed = seed;
        sb.feature_incompat |= IncompatFeatures::CSUM_SEED;
    }

    fs.superblock_mut().uuid = *uuid.as_bytes();
    fs.flush_superblock()
        .await
        .map_err(|e| anyhow::anyhow!("writing the stamped superblock: {e}"))?;

    if backups {
        write_backup_superblocks(&fs)
            .await
            .map_err(|e| anyhow::anyhow!("writing stamped backup superblocks: {e}"))?;
    }

    let layout = layout_of(fs.superblock());
    drop(fs);
    if flush {
        dev.flush()
            .await
            .map_err(|e| anyhow::anyhow!("flushing after stamp: {e}"))?;
    }
    Ok(layout)
}

/// Copy the primary superblock out to every backup that carries one.
///
/// Each backup names its own group in `s_block_group_nr`, which is how a
/// recovery tool tells a backup from the primary.
async fn write_backup_superblocks(
    fs: &Filesystem<VolumeDevice>,
) -> mkfs_ext4::Result<()> {
    use mkfs_ext4::BlockDevice as _;
    let sb = fs.superblock();
    let block_size = sb.block_size() as u64;
    let blocks_per_group = sb.blocks_per_group as u64;
    let first_data_block = sb.first_data_block as u64;

    for group in 1..sb.group_count() {
        if !fs.group_has_super(group) {
            continue;
        }
        let mut copy = sb.clone();
        copy.block_group_nr = group as u16;
        let at = (first_data_block + group as u64 * blocks_per_group) * block_size;
        fs.device().write_at(at, &copy.encode()).await?;
    }
    Ok(())
}

/// Give a filesystem a new label.
pub async fn stamp_label(dev: &Arc<dyn BlockDevice>, label: &str) -> anyhow::Result<()> {
    let target = VolumeDevice::opaque(dev.clone());
    let mut fs = Filesystem::open(target)
        .await
        .map_err(|e| anyhow::anyhow!("opening the filesystem to set its label: {e}"))?;
    let sb = fs.superblock_mut();
    sb.volume_name = [0u8; 16];
    let bytes = label.as_bytes();
    let n = bytes.len().min(16);
    sb.volume_name[..n].copy_from_slice(&bytes[..n]);
    fs.flush_superblock()
        .await
        .map_err(|e| anyhow::anyhow!("writing the labelled superblock: {e}"))?;
    drop(fs);
    dev.flush()
        .await
        .map_err(|e| anyhow::anyhow!("flushing after label stamp: {e}"))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::MetadataExt;

    use super::*;
    use crate::drive::filedev::FileDevice;

    async fn scratch(name: &str, size: u64) -> (Arc<dyn BlockDevice>, String) {
        let dir = std::env::temp_dir().join("stormblock-ext4-test");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(format!("{name}-{}.img", Uuid::new_v4().simple()));
        let p = path.to_str().unwrap().to_string();
        let dev = FileDevice::open_with_capacity(&p, size).await.unwrap();
        (Arc::new(dev), p)
    }

    #[test]
    fn the_inodes_a_message_names_are_read_out_of_it() {
        assert_eq!(inodes_named("inode 12 checksum does not match its contents"), vec![12]);
        assert_eq!(
            inodes_named("directory 2 entry 'etc' has file type 1 but inode 13 is type 2"),
            vec![2, 13]
        );
        assert_eq!(inodes_named("inode 7, inode 7 again"), vec![7]);
        assert!(inodes_named("block bitmap differences: +1234").is_empty());
    }

    /// #86: a failed check names its entries — the path of each inode a
    /// problem names, every link to it, and a count per code.
    #[tokio::test]
    async fn a_failed_check_names_the_paths_of_the_inodes_it_found_wrong() {
        let (dev, path) = scratch("explain", 64 * 1024 * 1024).await;
        format(&dev, &Ext4Params::default()).await.unwrap();
        let (a, b) = {
            let mut vol = fio_ext4::Volume::open(VolumeDevice::opaque(dev.clone())).await.unwrap();
            vol.mkdir_all("/etc/selinux").await.unwrap();
            let a = vol.write("/etc/selinux/config", b"SELINUX=enforcing\n").await.unwrap();
            vol.link("/etc/selinux/config", "/etc/selinux.conf").await.unwrap();
            let b = vol.write("/etc/hostname", b"anvil\n").await.unwrap();
            vol.flush().await.unwrap();
            (a, b)
        };
        let problem = |code: &'static str, message: String| fsck::Problem {
            pass: 1,
            code,
            severity: Severity::Serious,
            message,
            fixed: false,
        };
        let report = fsck::FsckReport {
            problems: vec![
                problem("inode-csum", format!("inode {a} checksum does not match its contents")),
                problem("inode-csum", format!("inode {b} checksum does not match its contents")),
                problem("dir-entry-type", format!("directory 2 entry 'x' points at inode {b}")),
                problem("inode-csum", "inode 4000 checksum does not match its contents".into()),
            ],
            ..Default::default()
        };
        let ex = explain(&dev, &report).await;
        assert!(ex.walk_error.is_none(), "{:?}", ex.walk_error);
        assert_eq!(ex.findings.len(), 4);
        let mut links = ex.findings[0].inodes[0].1.clone();
        links.sort();
        assert_eq!(links, vec!["/etc/selinux.conf", "/etc/selinux/config"]);
        assert_eq!(ex.findings[1].inodes, vec![(b, vec!["/etc/hostname".to_string()])]);
        assert_eq!(ex.findings[2].inodes[0], (2, vec!["/".to_string()]));
        assert_eq!(ex.findings[3].inodes, vec![(4000, vec![])]);
        assert_eq!(ex.by_code, vec![("inode-csum", 3), ("dir-entry-type", 1)]);
        let line = ex.findings[1].to_string();
        assert!(line.contains("pass 1 inode-csum") && line.contains("= /etc/hostname"), "{line}");
        assert!(ex.findings[3].to_string().contains("no path reaches it"));
        assert_eq!(ex.summary(), "inode-csum \u{d7}3, dir-entry-type \u{d7}1");
        let _ = std::fs::remove_file(path);
    }

    /// A POSIX ACL as `setfacl` hands it to the kernel (and tar records it):
    /// version 2, then (tag u16, perm u16, id u32) entries.
    fn posix_acl(entries: &[(u16, u16, u32)]) -> Vec<u8> {
        let mut v = 2u32.to_le_bytes().to_vec();
        for (tag, perm, id) in entries {
            v.extend_from_slice(&tag.to_le_bytes());
            v.extend_from_slice(&perm.to_le_bytes());
            v.extend_from_slice(&id.to_le_bytes());
        }
        v
    }

    /// #86's case: a root tar carrying SELinux labels and POSIX ACLs (what
    /// `tar --xattrs` of a Fedora root records), built the way `stormblock
    /// golden` builds one: unpacked, then checked.
    ///
    /// Every entry whose xattrs spill into a block read `i-blocks-wrong`
    /// until mkfs-ext4 v4.1.2 counted an inode's xattr block (mkfs.ext4.rs#25,
    /// #293), though e2fsck 1.47.3 found the image clean. The ACLs' on-disk
    /// encoding is still fio.ext4.rs#14 (the checker does not decode them).
    #[tokio::test]
    async fn a_tar_with_selinux_labels_and_acls_unpacks_and_checks_clean() {
        use fio_ext4::tar::{EntryKind, Header, Writer};
        let (dev, path) = scratch("xattrs", 128 * 1024 * 1024).await;
        let params = Ext4Params {
            journal: Some(false),
            reserved_percent: 0.0,
            ..Default::default()
        };
        format(&dev, &params).await.unwrap();

        let label = |t: &str| ("security.selinux".to_string(), format!("system_u:object_r:{t}:s0\0").into_bytes());
        // user::rwx, user:1000:r-x, group::r-x, mask::r-x, other::r-x
        let acl = posix_acl(&[(0x01, 7, u32::MAX), (0x02, 5, 1000), (0x04, 5, u32::MAX), (0x10, 5, u32::MAX), (0x20, 5, u32::MAX)]);
        let mut w = Writer::new(Vec::new());
        let dir = |p: &str, x: Vec<(String, Vec<u8>)>| Header { xattrs: x, ..Header::directory(p) };
        let dirs = [
            dir("etc", vec![label("etc_t")]),
            dir("var", vec![label("var_t")]),
            dir("var/log", vec![label("var_log_t")]),
            dir(
                "var/log/journal",
                vec![
                    label("var_log_t"),
                    ("system.posix_acl_access".into(), acl.clone()),
                    ("system.posix_acl_default".into(), acl.clone()),
                ],
            ),
        ];
        for d in &dirs {
            w.append(d, b"").await.unwrap();
        }
        for i in 0..40 {
            let body = format!("file {i}\n");
            let mut h = Header::file(format!("etc/f{i}.conf"), body.len() as u64);
            h.xattrs = vec![label("etc_t")];
            if i % 4 == 0 {
                h.xattrs.push(("system.posix_acl_access".into(), acl.clone()));
            }
            if i % 5 == 0 {
                h.xattrs.push(("security.capability".into(), vec![1, 0, 0, 2, 0x20, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]));
            }
            w.append(&h, body.as_bytes()).await.unwrap();
        }
        let link = Header { kind: EntryKind::Symlink, link: "../etc".into(), xattrs: vec![label("etc_t")], ..Header::file("var/etc", 0) };
        w.append(&link, b"").await.unwrap();
        w.finish().await.unwrap();
        let archive = w.into_inner();

        crate::serve::tarfs::unpack(
            &dev,
            std::io::Cursor::new(archive),
            "/",
            crate::serve::tarfs::parse_compression(None).unwrap(),
            false,
        )
        .await
        .unwrap();
        let report = check(&dev).await.unwrap();
        let ex = explain(&dev, &report).await;
        let lines: Vec<String> = ex.findings.iter().map(|f| f.to_string()).collect();
        assert!(report.is_clean(), "{}: {lines:#?}", ex.summary());
        let _ = std::fs::remove_file(path);
    }

    #[tokio::test]
    async fn ext4_is_the_default_and_it_checks_clean() {
        let (dev, path) = scratch("default", 256 * 1024 * 1024).await;
        let params = Ext4Params {
            label: "storm".to_string(),
            ..Default::default()
        };
        let report = format(&dev, &params).await.unwrap();
        // Block size follows mke2fs's size classes rather than being fixed —
        // 1 KiB blocks under 512 MiB — so the filesystem is measured in bytes.
        assert_eq!(report.blocks * report.block_size as u64, 256 * 1024 * 1024);
        assert_eq!(report.label, "storm");

        let l = read_layout(&dev).await.unwrap();
        assert_eq!(l.profile_name(), "ext4");
        assert_eq!(l.uuid, params.uuid);
        assert!(l.clean);
        // The RouterOS-native shape: what its own format-drive produces (#39).
        assert!(l.has_journal, "ext4 carries a journal");
        assert!(l.metadata_csum, "ext4 carries metadata_csum");
        assert!(l.sixty_four_bit, "ext4 carries 64bit");
        assert!(l.csum_seed, "and the seed that keeps a UUID stamp cheap");
        assert!(!l.needs_recovery);

        // A real check, not the superblock's opinion of itself.
        let fsck = check(&dev).await.unwrap();
        assert!(fsck.is_clean(), "fresh filesystem: {:?}", fsck.problems);
        assert!(seal_blockers(&dev).await.unwrap().is_empty());

        let _ = std::fs::remove_file(path);
    }

    /// The kernel refuses a filesystem whose blocks are smaller than the
    /// device's sectors, and a 256 MiB volume is exactly the size class that
    /// would otherwise pick 1 KiB blocks. Passed e2fsck, failed to mount:
    /// `EXT4-fs (sdb): bad block size 1024`.
    #[tokio::test]
    async fn blocks_are_never_smaller_than_the_volume_sectors() {
        let (dev, path) = scratch("sectors", 256 * 1024 * 1024).await;
        let sector = dev.block_size();
        let report = format(&dev, &Ext4Params::default()).await.unwrap();
        assert!(
            report.block_size >= sector,
            "{}-byte blocks on a {sector}-byte-sector volume will not mount",
            report.block_size
        );
        assert_eq!(report.blocks * report.block_size as u64, 256 * 1024 * 1024);
        assert!(check(&dev).await.unwrap().is_clean());
        let _ = std::fs::remove_file(path);
    }

    #[tokio::test]
    async fn journal_and_features_are_per_filesystem_choices() {
        // The RouterOS shape: no journal it cannot replay, and none of the
        // features that came later.
        let (dev, path) = scratch("nojournal", 256 * 1024 * 1024).await;
        let params = Ext4Params {
            journal: Some(false),
            features: Some("^64bit,^metadata_csum,^flex_bg".to_string()),
            ..Default::default()
        };
        format(&dev, &params).await.unwrap();
        let l = read_layout(&dev).await.unwrap();
        assert!(!l.has_journal);
        assert!(!l.metadata_csum);
        assert!(!l.sixty_four_bit);
        assert!(l.clean);
        assert!(check(&dev).await.unwrap().is_clean());
        let _ = std::fs::remove_file(path);

        // ext2 and ext3 are the same formatter with different features.
        for (profile, journal) in [(FsProfile::Ext2, false), (FsProfile::Ext3, true)] {
            let (dev, path) = scratch(profile.name(), 64 * 1024 * 1024).await;
            format(
                &dev,
                &Ext4Params {
                    profile,
                    ..Default::default()
                },
            )
            .await
            .unwrap();
            let l = read_layout(&dev).await.unwrap();
            assert_eq!(l.has_journal, journal, "{}", profile.name());
            assert!(check(&dev).await.unwrap().is_clean(), "{}", profile.name());
            let _ = std::fs::remove_file(path);
        }
    }

    #[tokio::test]
    async fn stamping_a_uuid_leaves_every_checksum_valid() {
        let (dev, path) = scratch("stamp", 256 * 1024 * 1024).await;
        let params = Ext4Params {
            label: "golden".to_string(),
            ..Default::default()
        };
        format(&dev, &params).await.unwrap();

        let fresh = Uuid::new_v4();
        let after = stamp_uuid(&dev, fresh, true).await.unwrap();
        assert_eq!(after.uuid, fresh);

        let l = read_layout(&dev).await.unwrap();
        assert_eq!(l.uuid, fresh);
        assert_eq!(l.label, "golden", "a UUID stamp must not disturb the label");
        assert!(l.clean);

        // The point of the seed: metadata_csum is on, the UUID changed, and
        // fsck still finds every checksum correct.
        assert!(l.metadata_csum);
        let fsck = check(&dev).await.unwrap();
        assert!(
            fsck.is_clean(),
            "checksums invalidated by the stamp: {:?}",
            fsck.problems
        );

        let _ = std::fs::remove_file(path);
    }

    /// A filesystem formatted without the seed still has to be re-identifiable
    /// — the seed gets pinned from its current UUID first.
    #[tokio::test]
    async fn stamping_pins_a_seed_when_the_filesystem_lacks_one() {
        let (dev, path) = scratch("noseed", 256 * 1024 * 1024).await;
        format(
            &dev,
            &Ext4Params {
                features: Some("^metadata_csum_seed".to_string()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let before = read_layout(&dev).await.unwrap();
        assert!(before.metadata_csum && !before.csum_seed);

        let fresh = Uuid::new_v4();
        stamp_uuid(&dev, fresh, false).await.unwrap();

        let after = read_layout(&dev).await.unwrap();
        assert_eq!(after.uuid, fresh);
        assert!(after.csum_seed, "the seed must be pinned, not left to drift");
        let fsck = check(&dev).await.unwrap();
        assert!(fsck.is_clean(), "{:?}", fsck.problems);

        let _ = std::fs::remove_file(path);
    }

    /// stormblock-registry#10: the guard has to catch a filesystem a consumer
    /// would end up mounting read-only.
    #[tokio::test]
    async fn seal_guard_catches_a_dirty_superblock() {
        let (dev, path) = scratch("dirty", 128 * 1024 * 1024).await;
        format(&dev, &Ext4Params::default()).await.unwrap();
        assert!(seal_blockers(&dev).await.unwrap().is_empty());

        // What an unclean unmount leaves behind.
        {
            let target = VolumeDevice::opaque(dev.clone());
            let mut fs = Filesystem::open(target).await.unwrap();
            let sb = fs.superblock_mut();
            sb.state = state::VALID_FS | state::ERROR_FS;
            sb.feature_incompat |= IncompatFeatures::RECOVER;
            fs.flush_superblock().await.unwrap();
        }

        let blockers = seal_blockers(&dev).await.unwrap();
        assert!(blockers.contains(&SealBlocker::ErrorFlagSet), "{blockers:?}");
        assert!(blockers.contains(&SealBlocker::RecoveryPending), "{blockers:?}");
        assert!(!read_layout(&dev).await.unwrap().clean);

        let _ = std::fs::remove_file(path);
    }

    /// A blank thin volume must not pay for the metadata it merely describes.
    #[tokio::test]
    async fn formatting_a_blank_volume_stays_sparse() {
        let (dev, path) = scratch("sparse", 1024 * 1024 * 1024).await;
        format(&dev, &Ext4Params::default()).await.unwrap();
        let used = std::fs::metadata(&path).map(|m| m.blocks() * 512).unwrap_or(u64::MAX);
        assert!(
            used < 128 * 1024 * 1024,
            "a 1 GiB filesystem materialised {used} bytes"
        );
        let _ = std::fs::remove_file(path);
    }

    /// The orphan file's physical blocks, as a test reaches them.
    async fn orphan_blocks(dev: &Arc<dyn BlockDevice>) -> Vec<u64> {
        let fs = Filesystem::open(VolumeDevice::opaque(dev.clone())).await.unwrap();
        let inode = fs.read_inode(fs.superblock().orphan_file_inum).await.unwrap();
        let mut blocks = std::collections::BTreeMap::new();
        fs.walk_blocks(&inode, |b| {
            if let Some(l) = b.logical {
                blocks.insert(l, b.physical);
            }
        })
        .await
        .unwrap();
        blocks.into_values().collect()
    }

    /// #532: an orphan file block of zeros, which the kernel refuses to mount
    /// and mkfs-ext4's check calls clean, is rewritten; a block that is right
    /// is not touched, and a second run finds nothing.
    #[tokio::test]
    async fn an_orphan_file_a_mount_refuses_is_mended_and_nothing_else_is_written() {
        let (dev, path) = scratch("orphan", 64 * 1024 * 1024).await;
        format(&dev, &Ext4Params::default()).await.unwrap();
        let blocks = orphan_blocks(&dev).await;
        assert_eq!(blocks.len(), 32, "a 64 MiB ext4 has 32 orphan file blocks");

        let untouched = mend_orphan_file(&dev).await.unwrap();
        assert_eq!(untouched.blocks, 32);
        assert!(untouched.rewritten.is_empty(), "a good orphan file is left alone: {untouched:?}");

        let bs = 4096usize;
        let image_before = std::fs::read(&path).unwrap();
        // Blocks 0 and 5 zeroed; block 9's slots flipped under its checksum.
        for (l, off, byte) in [(0usize, 0usize, 0u8), (5, 0, 0)] {
            let at = blocks[l] as usize * bs;
            use std::os::unix::fs::FileExt;
            let f = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
            f.write_all_at(&vec![byte; bs], (at + off) as u64).unwrap();
            f.sync_all().unwrap();
        }
        {
            use std::os::unix::fs::FileExt;
            let f = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
            f.write_all_at(&[0xAB], blocks[9] * bs as u64).unwrap();
            f.sync_all().unwrap();
        }
        let fresh: Arc<dyn BlockDevice> = Arc::new(FileDevice::open(&path).await.unwrap());
        assert!(
            check(&fresh).await.unwrap().problems.iter().all(|p| p.severity <= Severity::Info),
            "mkfs-ext4's check does not see this: remove the stopgap when it does"
        );

        let mended = mend_orphan_file(&fresh).await.unwrap();
        assert_eq!(mended.rewritten, vec![0, 5, 9]);
        assert_eq!(mended.zeroed, 2, "blocks 0 and 5 read as zeros, block 9 did not");
        assert_eq!(mended.first_physical, Some(blocks[0]));
        assert!(mend_orphan_file(&fresh).await.unwrap().rewritten.is_empty(), "a second run finds nothing");
        // Byte for byte what the format wrote: every block's checksum right.
        assert_eq!(std::fs::read(&path).unwrap(), image_before);
        let _ = std::fs::remove_file(path);
    }

    /// #532: the whole repair, on a filesystem carrying the kernel's own error
    /// mark from the failed mount: nothing left, the error flag gone.
    #[tokio::test]
    async fn a_refused_filesystem_is_repaired_and_says_what_is_left() {
        let (dev, path) = scratch("refused", 64 * 1024 * 1024).await;
        format(&dev, &Ext4Params::default()).await.unwrap();
        let blocks = orphan_blocks(&dev).await;
        {
            let mut fs = Filesystem::open(VolumeDevice::opaque(dev.clone())).await.unwrap();
            fs.superblock_mut().state |= state::ERROR_FS;
            fs.flush_superblock().await.unwrap();
            fs.write_block(blocks[0], &[0u8; 4096]).await.unwrap();
        }
        let done = repair_refused(&dev).await.unwrap();
        assert_eq!(done.orphan.rewritten, vec![0]);
        assert!(done.left.is_empty(), "{:?}", done.left);
        let layout = read_layout(&dev).await.unwrap();
        assert_eq!(layout.state & state::ERROR_FS, 0, "the kernel's mark of the failed mount is cleared");
        assert!(seal_blockers(&dev).await.unwrap().is_empty());
        let _ = std::fs::remove_file(path);
    }

    #[tokio::test]
    async fn nonsense_is_reported_rather_than_parsed() {
        let (dev, path) = scratch("blank", 64 * 1024 * 1024).await;
        assert!(read_layout(&dev).await.is_err(), "zeros are not a filesystem");
        assert!(seal_blockers(&dev).await.is_err());
        let _ = std::fs::remove_file(path);
    }
}
