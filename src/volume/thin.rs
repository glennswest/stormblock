//! Thin volume — virtual size, on-demand extent allocation via slabs.
//!
//! `ThinVolume` implements `BlockDevice`, so target protocols see volumes
//! as plain block devices. Physical storage is allocated on first write
//! (allocate-on-write) from slab slots via the Global Extent Map (GEM).
//!
//! Redundancy lives here too, per volume: a mirrored volume writes every
//! extent to `copies` legs on distinct failure domains and reads from any;
//! a parity volume keeps stripes of `data` extents with P (and Q) legs and
//! updates them read-modify-write under a per-stripe lock. A slab a write
//! fails on goes into the volume's **failed set** — skipped for reads and
//! writes, reported as degraded — until `resync` rebuilds what was on it.

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

use super::extent::VolumeId;
use super::fence;
use super::gem::{parity_vext, ExtentLocation, GlobalExtentMap, Leg, ParityGroup};
use super::metadata::Access;
use super::redundancy::{Redundancy, RedundancyPolicy};
use super::stripe;
use crate::drive::slab::{SlabId, SlabRole};
use crate::drive::slab_registry::SlabRegistry;
use crate::drive::{BlockDevice, DeviceId, DriveError, DriveResult, DriveType, InPlace, SmartData};
use crate::placement::domain::FailureDomain;
use crate::placement::topology::StorageTier;

// Shared-leg resync can alter several volume maps at once. A seal must not
// persist any one of those maps while the rewrite is in flight. Acquired
// after the volume's own snap gate in both paths to preserve lock order.
pub(crate) fn shared_map_seal_gate() -> &'static tokio::sync::RwLock<()> {
    static GATE: std::sync::OnceLock<tokio::sync::RwLock<()>> = std::sync::OnceLock::new();
    GATE.get_or_init(|| tokio::sync::RwLock::new(()))
}

/// A physical extent with reference counting for COW snapshots.
/// Legacy type — kept for metadata V1 compatibility.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PhysicalExtent {
    pub array_id: crate::raid::RaidArrayId,
    pub offset: u64,
    pub length: u64,
    pub ref_count: u32,
}

/// Volume purpose — how the volume will be used.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum VolumePurpose {
    #[default]
    Partition,
    StormFS,
    ObjectStore,
    KeyValue,
    Boot,
}

impl fmt::Display for VolumePurpose {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            VolumePurpose::Partition => write!(f, "partition"),
            VolumePurpose::StormFS => write!(f, "stormfs"),
            VolumePurpose::ObjectStore => write!(f, "objstore"),
            VolumePurpose::KeyValue => write!(f, "kv"),
            VolumePurpose::Boot => write!(f, "boot"),
        }
    }
}

/// Placement policy for a volume — controls which slab tiers are preferred.
#[derive(Debug, Clone)]
pub struct PlacementPolicy {
    pub preferred_tier: StorageTier,
    pub tier_fallback: Vec<StorageTier>,
    /// Which half of the node's mutable storage this volume lives in.
    ///
    /// A hard boundary, and the only one that survives an install: a
    /// `System` volume never allocates in a data slab and a `Data` volume
    /// never allocates in a system slab, so replacing the goldens cannot
    /// take a copy-on-write extent of the node's identity with it (#88).
    /// Tier is a preference with a fallback chain; this is not.
    pub role: SlabRole,
    /// Every extent on this one slab, and nowhere else (#150): a volume
    /// carved on an array *is* that array's storage. Tier, role and the
    /// dedicated flag do not apply to a pinned volume's own slab; it is
    /// refused rather than spilled when the slab is full.
    pub pinned: Option<SlabId>,
    /// Where a single-copy volume's extents go (#153): on one drive while it
    /// has room (`Affine`, the default), or each on the emptiest
    /// (`Spread`). A redundant volume spreads whatever this says.
    pub layout: Layout,
}

/// A single-copy volume's layout (#153, the owner's C).
///
/// `Affine` keeps a `redundancy: none` volume on the drive its extents
/// went to, spilling to the next emptiest only when that one is full, so
/// it is lost with one drive, as "no redundancy" leads people to expect,
/// not with any of the pool's. `Spread` puts each new extent on the
/// emptiest slab, for a scratch volume that wants the pool's bandwidth
/// and knows what it risks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Layout {
    #[default]
    Affine,
    Spread,
}

impl Layout {
    pub fn parse(s: &str) -> Result<Self, String> {
        match s.trim().to_ascii_lowercase().as_str() {
            "affine" => Ok(Layout::Affine),
            "spread" => Ok(Layout::Spread),
            other => Err(format!(
                "placement {other:?}: affine (one drive while it has room) or spread"
            )),
        }
    }
    pub fn as_str(self) -> &'static str {
        match self {
            Layout::Affine => "affine",
            Layout::Spread => "spread",
        }
    }
}

impl PlacementPolicy {
    /// Prefer `tier`, falling back through every other tier, hottest first
    /// (#151): a tier is a preference, never a refusal. `fast` is in no
    /// chain but its own (#672): a volume that asks for it spills to the
    /// shared tiers when it is full, and nothing else ever reaches it.
    pub fn preferring(tier: StorageTier) -> Self {
        let fallback = StorageTier::SHARED
            .into_iter()
            .filter(|t| *t != tier)
            .collect();
        PlacementPolicy {
            preferred_tier: tier,
            tier_fallback: fallback,
            ..Default::default()
        }
    }
}

impl Default for PlacementPolicy {
    fn default() -> Self {
        PlacementPolicy {
            preferred_tier: StorageTier::Hot,
            tier_fallback: vec![StorageTier::Warm, StorageTier::Cool, StorageTier::Cold],
            role: SlabRole::System,
            pinned: None,
            layout: Layout::Affine,
        }
    }
}

pub mod heal;
pub mod scrub;

/// Reads and writes of volumes, as their consumers issue them (#269). A
/// background mover (the flow-over) compares this between its moves to know
/// whether anything else wants the disk; its own copies go to the slabs
/// directly and are not counted.
pub static FOREGROUND_IO: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Volume manager errors.
#[derive(Debug)]
pub enum VolumeError {
    NoSpace,
    VolumeNotFound(VolumeId),
    InvalidSize(String),
    Drive(DriveError),
    AllocatorError(String),
    /// A shrink was asked for without saying so explicitly (#19).
    ShrinkRefused {
        current: u64,
        requested: u64,
    },
    /// The node cannot place the legs a policy asks for on distinct domains.
    InsufficientDomains {
        policy: String,
        needed: usize,
        available: usize,
    },
    /// A policy change that would need the data re-striped, not re-copied.
    RestripeRequired {
        from: String,
        to: String,
    },
    /// The volume is sealed: it is what clones are taken from, and nothing
    /// writes to it (#76).
    Sealed(VolumeId),
    /// The volume's access is read-only right now. Unlike sealing this is a
    /// setting, and an operator can put it back.
    ReadOnly(VolumeId),
    /// Something serves the volume as a device right now; it is not deleted
    /// under it (#267).
    InUse {
        id: VolumeId,
        by: Vec<String>,
    },
    /// Another long operation (a resync, a restripe) is running on the
    /// volume (#364): one at a time per volume.
    Busy(String),
    /// The volume is secret (#74): it is never copied or exposed.
    Secret {
        id: VolumeId,
        what: String,
    },
    /// Erasure coding is off on this node (#159).
    ErasureCodingOff(String),
}

impl fmt::Display for VolumeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            VolumeError::NoSpace => write!(f, "no free slots available"),
            VolumeError::VolumeNotFound(id) => write!(f, "volume {id} not found"),
            VolumeError::InvalidSize(msg) => write!(f, "invalid size: {msg}"),
            VolumeError::Drive(e) => write!(f, "drive error: {e}"),
            VolumeError::AllocatorError(msg) => write!(f, "allocator error: {msg}"),
            VolumeError::ShrinkRefused { current, requested } => write!(
                f,
                "refusing to shrink from {current} to {requested} bytes: a filesystem on this \
                 volume generally cannot follow, and the extents past the new end are freed \
                 immediately — use the explicit shrink path if that is really what you want"
            ),
            VolumeError::InsufficientDomains { policy, needed, available } => write!(
                f,
                "redundancy {policy} needs {needed} distinct failure domains with free space; \
                 this node has {available}"
            ),
            VolumeError::RestripeRequired { from, to } => write!(
                f,
                "changing redundancy from {from} to {to} would re-stripe the data; only \
                 none/mirror to mirror is applied in place (resync after setting it)"
            ),
            VolumeError::Sealed(id) => write!(
                f,
                "volume {id} is sealed: it is what clones are taken from, and it takes no writes"
            ),
            VolumeError::ReadOnly(id) => write!(
                f,
                "volume {id} is read-only: set its access to rw to write to it"
            ),
            VolumeError::InUse { id, by } => write!(
                f,
                "volume {id} is in use by {}: detach it first",
                by.join(", ")
            ),
            VolumeError::Busy(why) => write!(f, "{why}; try again when it has finished"),
            VolumeError::ErasureCodingOff(p) => write!(
                f,
                "{p} is erasure coded, and erasure coding is off on this node: it is turned on only once \
                 every release a node could roll back to refuses erasure-coded volumes (#159); \
                 [redundancy] erasure_coding = true turns it on"
            ),
            VolumeError::Secret { id, what } => write!(
                f,
                "volume {id} is secret: no {what}. A secret volume is attached as a local ublk device by one consumer, and never cloned, snapshotted, composed, copied or exported (#74)"
            ),
        }
    }
}

impl std::error::Error for VolumeError {}

impl From<DriveError> for VolumeError {
    fn from(e: DriveError) -> Self {
        VolumeError::Drive(e)
    }
}

impl From<VolumeError> for DriveError {
    fn from(e: VolumeError) -> Self {
        DriveError::Other(anyhow::anyhow!("{e}"))
    }
}

/// Whole fresh slots one write takes and writes at once (#776).
const FRESH_RUN: usize = 8;

/// A thin-provisioned volume backed by slabs via the Global Extent Map.
///
/// Virtual blocks are mapped to slab slots on demand. Implements `BlockDevice`
/// for use by target protocols (NVMe-oF, iSCSI). Storage is allocated from
/// any slab in the registry according to the placement policy.
pub struct ThinVolume {
    pub(crate) id: VolumeId,
    pub(crate) name: String,
    pub(crate) virtual_size: u64,
    pub(crate) slot_size: u64,
    #[allow(dead_code)]
    pub(crate) purpose: VolumePurpose,
    pub(crate) device_id: DeviceId,
}

impl ThinVolume {
    pub fn new(name: String, virtual_size: u64, slot_size: u64) -> Self {
        let id = VolumeId::new();
        let device_id = DeviceId {
            wwn: String::new(),
            uuid: id.0,
            serial: format!("vol-{}", &id.0.simple().to_string()[..8]),
            model: "ThinVolume".to_string(),
            path: format!("volume:{id}"),
        };

        ThinVolume {
            id,
            name,
            virtual_size,
            slot_size,
            purpose: VolumePurpose::Partition,
            device_id,
        }
    }

    /// Restore a volume from persisted config (recovery path).
    pub fn restore(id: VolumeId, name: String, virtual_size: u64, slot_size: u64) -> Self {
        let device_id = DeviceId {
            wwn: String::new(),
            uuid: id.0,
            serial: format!("vol-{}", &id.0.simple().to_string()[..8]),
            model: "ThinVolume".to_string(),
            path: format!("volume:{id}"),
        };

        ThinVolume {
            id,
            name,
            virtual_size,
            slot_size,
            purpose: VolumePurpose::Partition,
            device_id,
        }
    }

    pub fn id(&self) -> VolumeId {
        self.id
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn virtual_size(&self) -> u64 {
        self.virtual_size
    }

    pub fn slot_size(&self) -> u64 {
        self.slot_size
    }
}

/// Whether a volume's data is all there, all protected, or neither.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum HealthState {
    /// Every leg the policy asks for is present on a trusted slab.
    Healthy,
    /// Something is missing but everything is still readable.
    Degraded,
    /// At least one extent cannot be read from what is left.
    Failed,
}

impl fmt::Display for HealthState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            HealthState::Healthy => write!(f, "healthy"),
            HealthState::Degraded => write!(f, "degraded"),
            HealthState::Failed => write!(f, "failed"),
        }
    }
}

/// What `health` found.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VolumeHealth {
    pub state: HealthState,
    pub redundancy: String,
    pub extents: usize,
    /// Legs the policy asks for across all extents (and parity legs).
    pub legs_expected: usize,
    /// Legs not present on a trusted slab.
    pub legs_missing: usize,
    /// Extents (or stripes) that cannot be read from what remains.
    pub unreadable: usize,
    /// Slabs this volume has stopped trusting.
    pub failed_slabs: Vec<SlabId>,
    /// How many more member losses the least protected extent (or stripe)
    /// can take before data is lost: `copies - 1` (or the parity count) when
    /// healthy, 0 when one more loss would make something unreadable. What a
    /// rebuild queue orders by (#146). 0 as well for an unreplicated volume.
    #[serde(default)]
    pub margin: usize,
}

/// What a `resync` did.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ResyncReport {
    /// Legs rebuilt onto a fresh domain (data and parity).
    pub legs_rebuilt: usize,
    /// Legs added because the policy asks for more copies than existed.
    pub legs_added: usize,
    /// Legs dropped because the policy asks for fewer.
    pub legs_dropped: usize,
    /// Parity legs recomputed and rewritten (`verify`).
    pub parity_verified: usize,
    /// Extents or stripes that could not be recovered.
    pub unrecoverable: usize,
    /// Slabs no longer in the failed set.
    pub slabs_cleared: Vec<SlabId>,
    pub errors: Vec<String>,
    /// Extents (mirror) or stripes (parity) that needed looking at.
    #[serde(default)]
    pub units_considered: usize,
    /// Bytes written to rebuilt legs.
    #[serde(default)]
    pub bytes_copied: u64,
    /// Slots rebuilt or dropped, not yet freed: every map that stopped
    /// naming them has to be durable first. [`ThinVolumeHandle::resync`]
    /// frees them itself; [`ThinVolumeHandle::resync_with`] leaves them here.
    #[serde(skip)]
    pub owed: Vec<Leg>,
}

/// A checkpoint during a long resync: handed the slots rebuilt legs have
/// replaced so far, it makes the map durable and then frees them.
pub type ResyncCheckpoint =
    Arc<dyn Fn(Vec<Leg>) -> futures_util::future::BoxFuture<'static, ()> + Send + Sync>;

/// How a resync runs (#146).
#[derive(Clone)]
pub struct ResyncOptions {
    /// Also recompute and rewrite every stripe's parity.
    pub verify: bool,
    /// Extents (or stripes) of this volume rebuilt at once.
    pub in_flight: usize,
    /// Byte budget shared with every other rebuild on the node.
    pub throttle: Option<Arc<super::throttle::Throttle>>,
    /// Set to stop between extents; what was rebuilt stays rebuilt.
    pub cancel: Option<Arc<std::sync::atomic::AtomicBool>>,
    pub checkpoint: Option<ResyncCheckpoint>,
    /// Owed slots that trigger a checkpoint.
    pub checkpoint_every: usize,
}

impl Default for ResyncOptions {
    fn default() -> Self {
        ResyncOptions {
            verify: false,
            in_flight: 1,
            throttle: None,
            cancel: None,
            checkpoint: None,
            checkpoint_every: 4096,
        }
    }
}

/// A rebuilt leg of a shared extent (or parity group), written and waiting
/// to be published in one sweep of every map that names the old slot.
#[derive(Debug, Clone, Copy)]
struct Deferred {
    /// What to redo if it stopped being shared: the extent, or the stripe.
    unit: u64,
    /// The extent, or the stripe for a parity leg.
    vext: u64,
    parity: bool,
    /// The leg replaced; `None` for a copy added beside `beside`.
    old: Option<Leg>,
    beside: Leg,
    new: Leg,
    /// The share count the new slot was given when it was copied: the
    /// maps that shared the extent then. Set again at publication to the
    /// maps that name it, a clone made in between being one more (#760).
    shares: u32,
}

/// Deferred legs published under one guard of the extent map (#866): a
/// sweep of every map each (rewrite, add, count), so a slice holds the map
/// for three sweeps, never one a leg.
const PUBLISH_SLICE: usize = 256;

/// What one extent or stripe of a resync did.
#[derive(Debug, Default)]
struct UnitOutcome {
    rebuilt: usize,
    added: usize,
    dropped: usize,
    verified: usize,
    unrecoverable: usize,
    bytes: u64,
    errors: Vec<String>,
    owed: Vec<Leg>,
    deferred: Vec<Deferred>,
}

/// Number of lock shards for extents/stripes of one volume.
const SHARDS: usize = 64;

/// `ThinVolume` wrapped with shared GEM and SlabRegistry references.
///
/// The handle owns Arc references to the GEM and registry, allowing
/// lock-free reads and serialized writes. Implements `BlockDevice`.
/// What relocating one extent turned out to be.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Relocated {
    /// It was shared, so the destination got a copy and the original stayed.
    Copied,
    /// Nothing else referenced it, so the original was freed: a move.
    Moved,
    /// Already on the destination.
    AlreadyThere,
    /// Nothing is mapped there; a sparse volume has holes and they cost nothing
    /// to leave alone.
    Unmapped,
}

/// A FUA write in progress on this task (#409): set by
/// [`ThinVolumeHandle::write_fua`], read where a leg is written.
struct FuaWrite {
    /// The write took a slot or touched one whose entry is not on the
    /// device yet: it is made durable with the volume's flush.
    needs_flush: std::sync::atomic::AtomicBool,
}

tokio::task_local! {
    static FUA_WRITE: FuaWrite;
}

/// FUA writes served, and how many of them needed the volume's flush (#409).
pub static FUA_WRITES: AtomicU64 = AtomicU64::new(0);
pub static FUA_FLUSHED: AtomicU64 = AtomicU64::new(0);

/// `STORMBLOCK_FUA_BY_FLUSH=1`: every FUA write is a write and a flush, as
/// before #409, for measuring the difference.
fn fua_disabled() -> bool {
    std::env::var("STORMBLOCK_FUA_BY_FLUSH").is_ok_and(|v| v == "1")
}

pub struct ThinVolumeHandle {
    inner: tokio::sync::Mutex<ThinVolume>,
    /// The volume's name, readable without the volume lock (#491): a write
    /// that allocates holds that lock across its I/O, and a listing that
    /// asked for the name there waited behind the busiest volume's writes
    /// with the volume manager held. Kept in step by [`Self::set_name`].
    name_now: std::sync::RwLock<String>,
    device_id: DeviceId,
    virtual_size: AtomicU64,
    id: VolumeId,
    slot_size: u64,
    gem: Arc<crate::lockwatch::TrackedRwLock<GlobalExtentMap>>,
    registry: Arc<crate::lockwatch::TrackedRwLock<SlabRegistry>>,
    placement: PlacementPolicy,
    redundancy: std::sync::RwLock<RedundancyPolicy>,
    /// Slabs a write (or read) has failed on. Persisted with the volume.
    failed: std::sync::RwLock<HashSet<SlabId>>,
    /// Blocks written again after a read error, by slab (#869).
    read_errors: std::sync::Mutex<HashMap<SlabId, u32>>,
    /// Per-extent (mirror) or per-stripe (parity) locks, sharded. Only a
    /// redundant volume takes these on the write path.
    shards: Vec<tokio::sync::Mutex<()>>,
    /// Stripes with a read-modify-write since the last flush (parity only).
    stripe_log: std::sync::RwLock<super::stripelog::StripeLog>,
    /// Sealed: refuses writes, discards and shrinks (#76).
    sealed: std::sync::atomic::AtomicBool,
    /// Set when the volume's scheme is one this engine does not read
    /// (#159): every I/O, resync and rebuild of it is refused, with this.
    refused: std::sync::OnceLock<String>,
    /// The slab an affine single-copy volume's next extent goes to (#153).
    affinity: std::sync::Mutex<Option<SlabId>>,
    /// The sha256 of every byte, once computed for this seal (#271): a
    /// sealed volume takes no writes, so it cannot go stale; a change of the
    /// sealed flag either way forgets it, and a deleted volume's handle goes.
    digest: std::sync::Mutex<Option<(String, u64)>>,
    /// Moves on every change of the sealed flag: a digest is kept only for
    /// the seal it was read under.
    seal_epoch: std::sync::atomic::AtomicU64,
    /// Read-only: the same refusal, from a setting rather than from what the
    /// volume is. A sealed volume is read-only whatever this says; a clone
    /// moves between the two over its life.
    read_only: std::sync::atomic::AtomicBool,
    /// The logical block size the volume is presented at (#228): 4096 unless
    /// the volume says otherwise. Firmware reads boot media at 512; the
    /// kernel reads everything else at 4096. See [`Lba`].
    lba: std::sync::atomic::AtomicU32,
    /// When this volume was last used, for the map cache (#158).
    last_use: AtomicU64,
    /// The last health computed, answered again while the map is out of
    /// memory and nothing it is on has changed (#158).
    last_health: std::sync::Mutex<Option<VolumeHealth>>,
    /// Writes, discards and write-zeroes finished on this volume (#338),
    /// counted when they return — success, error or dropped. Starts at 1,
    /// so a handle's first flush is always a full one.
    completed: Arc<AtomicU64>,
    /// The `completed` a successful flush started from: everything finished
    /// before it is durable. A flush that finds `completed` no further has
    /// nothing to make durable and touches no device.
    synced: AtomicU64,
    /// Held shared by every write and discard from the moment it looks at
    /// an extent's share count until its data has landed; a snapshot takes
    /// it exclusively while it shares the volume's slots (#367). A writer
    /// that saw a count of one and wrote in place after a snapshot shared
    /// the slot changed the snapshot underneath it.
    snap_gate: Arc<tokio::sync::RwLock<()>>,
    /// A live mirror to a peer's namespace (#295), and the gate every write
    /// and discard holds shared while it looks at it: setting or dropping
    /// the mirror takes it exclusively, so no write that began without the
    /// mirror is still landing once the copy starts, nor one with it once
    /// it is dropped.
    mirror: std::sync::RwLock<Option<Arc<super::mirror::LiveMirror>>>,
    mirror_gate: Arc<tokio::sync::RwLock<()>>,
    /// The last [`BlockDevice::write_grid`] answer (#682).
    grid: std::sync::atomic::AtomicU32,
}

/// Counts one write, discard or write-zeroes as finished when it returns,
/// however it returns (#338).
struct Finished<'a>(&'a AtomicU64);

impl Drop for Finished<'_> {
    fn drop(&mut self) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }
}

/// What an in-place request holds until it has landed (#505): dropped before
/// the request is answered, so a write is `completed` before its FLUSH can be
/// sent (#338), and a move, a snapshot or a mirror's start waits for it.
struct InPlaceHold {
    _mirror: Option<tokio::sync::OwnedRwLockReadGuard<()>>,
    _snap: Option<tokio::sync::OwnedRwLockReadGuard<()>>,
    _fence: fence::Held,
    _took: crate::fglat::Timer,
    finished: Option<Arc<AtomicU64>>,
}

impl Drop for InPlaceHold {
    fn drop(&mut self) {
        if let Some(c) = &self.finished {
            c.fetch_add(1, Ordering::SeqCst);
        }
    }
}

/// A clock for least-recently-used order: a counter, not a time.
pub fn next_use() -> u64 {
    static USE: AtomicU64 = AtomicU64::new(1);
    USE.fetch_add(1, Ordering::Relaxed)
}

/// The logical block sizes a volume can be presented at (#228).
///
/// Two, deliberately. 4096 is what every volume has always been, and what
/// the slabs underneath are laid out in. 512 is what a UEFI firmware's FAT
/// driver and the GPT it reads before it are dependable at: a 4096-byte ESP
/// is `NOT_FOUND` to AMI Aptio 4 and to OVMF's boot manager on a virtio
/// disk. A volume at 512 is 512e underneath — its slots are still whole
/// 4096-byte multiples, and a sub-4K write is a read-modify-write.
pub struct Lba;

impl Lba {
    pub const DEFAULT: u32 = 4096;
    pub const BOOT: u32 = 512;

    /// Whether `bs` is a size a volume may be presented at.
    pub fn valid(bs: u32) -> bool {
        bs == Self::DEFAULT || bs == Self::BOOT
    }

    /// The size to present a finished disk at, recorded at `bs`: 512 when
    /// what is on it is a GPT laid at 512 (#890). Whoever writes a disk image
    /// into a plain volume leaves it at 4096, where its GPT header is not at
    /// LBA 1 and neither firmware nor a kernel finds a partition.
    pub fn authored(bs: u32, fs: Option<&super::metadata::FsInfo>) -> u32 {
        match fs {
            Some(f) if f.kind == "gpt" && f.features.as_deref() == Some("lba=512") => Self::BOOT,
            _ => bs,
        }
    }
}

/// One grid for a volume over slabs of `slot_size` (#682): each slab's
/// device grid (0: none) with where its slots start. The least common
/// multiple of the grids of the slabs whose slots start on their grid, when
/// a slot is a whole number of it; else 0. A slab with no grid asks nothing.
pub fn grid_over(slot_size: u64, slabs: impl Iterator<Item = (u32, u64)>) -> u32 {
    fn gcd(a: u64, b: u64) -> u64 {
        if b == 0 {
            a
        } else {
            gcd(b, a % b)
        }
    }
    let mut l = 0u64;
    for (g, data_offset) in slabs {
        let g = u64::from(g);
        if g == 0 || data_offset % g != 0 {
            continue;
        }
        l = if l == 0 { g } else { l / gcd(l, g) * g };
        if l > slot_size {
            return 0;
        }
    }
    if l == 0 || slot_size % l != 0 || l > u64::from(u32::MAX) {
        0
    } else {
        l as u32
    }
}

impl ThinVolumeHandle {
    pub fn new(
        vol: ThinVolume,
        gem: Arc<crate::lockwatch::TrackedRwLock<GlobalExtentMap>>,
        registry: Arc<crate::lockwatch::TrackedRwLock<SlabRegistry>>,
        placement: PlacementPolicy,
    ) -> Self {
        Self::with_redundancy(vol, gem, registry, placement, RedundancyPolicy::none())
    }

    pub fn with_redundancy(
        vol: ThinVolume,
        gem: Arc<crate::lockwatch::TrackedRwLock<GlobalExtentMap>>,
        registry: Arc<crate::lockwatch::TrackedRwLock<SlabRegistry>>,
        placement: PlacementPolicy,
        redundancy: RedundancyPolicy,
    ) -> Self {
        let device_id = vol.device_id.clone();
        let virtual_size = AtomicU64::new(vol.virtual_size);
        let id = vol.id;
        let slot_size = vol.slot_size;
        let name_now = std::sync::RwLock::new(vol.name.clone());
        ThinVolumeHandle {
            inner: tokio::sync::Mutex::new(vol),
            name_now,
            device_id,
            virtual_size,
            id,
            slot_size,
            gem,
            registry,
            placement,
            redundancy: std::sync::RwLock::new(redundancy),
            failed: std::sync::RwLock::new(HashSet::new()),
            read_errors: Default::default(),
            shards: (0..SHARDS).map(|_| tokio::sync::Mutex::new(())).collect(),
            stripe_log: std::sync::RwLock::new(super::stripelog::StripeLog::none()),
            sealed: std::sync::atomic::AtomicBool::new(false),
            refused: std::sync::OnceLock::new(),
            affinity: std::sync::Mutex::new(None),
            digest: std::sync::Mutex::new(None),
            seal_epoch: std::sync::atomic::AtomicU64::new(0),
            read_only: std::sync::atomic::AtomicBool::new(false),
            lba: std::sync::atomic::AtomicU32::new(Lba::DEFAULT),
            last_use: AtomicU64::new(next_use()),
            last_health: std::sync::Mutex::new(None),
            completed: Arc::new(AtomicU64::new(1)),
            synced: AtomicU64::new(0),
            snap_gate: Arc::new(tokio::sync::RwLock::new(())),
            mirror: std::sync::RwLock::new(None),
            mirror_gate: Arc::new(tokio::sync::RwLock::new(())),
            grid: std::sync::atomic::AtomicU32::new(0),
        }
    }

    /// The bytes one extent of this volume covers.
    pub fn extent_bytes(&self) -> u64 {
        self.slot_size
    }

    /// The live mirror, if one is set (#295).
    pub fn live_mirror(&self) -> Option<Arc<super::mirror::LiveMirror>> {
        self.mirror
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Set a live mirror (#295) once every write in flight has landed, and
    /// return the extents mapped now, for its copy. Refused when one is set.
    pub async fn start_mirror(
        &self,
        m: Arc<super::mirror::LiveMirror>,
    ) -> Result<Vec<u64>, String> {
        self.resident().await.map_err(|e| e.to_string())?;
        let _w = self.mirror_gate.write().await;
        {
            let mut slot = self.mirror.write().unwrap_or_else(|e| e.into_inner());
            if let Some(old) = slot.as_ref() {
                return Err(format!(
                    "a mirror to {} is set; stop it first",
                    old.target()
                ));
            }
            *slot = Some(m);
        }
        let n = self.capacity_bytes().div_ceil(self.slot_size);
        Ok(self.gem.read().await.mapped_in(self.id, 0..n))
    }

    /// Drop the live mirror (#295) once every write in flight has landed
    /// on both: the switch-over, or the abort. T flushed when still good.
    pub async fn stop_mirror(
        &self,
    ) -> Option<(Arc<super::mirror::LiveMirror>, Result<(), DriveError>)> {
        let _w = self.mirror_gate.write().await;
        let m = self
            .mirror
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .take()?;
        let r = m.stop().await;
        Some((m, r))
    }

    /// The logical block size this volume is presented at (#228).
    pub fn lba(&self) -> u32 {
        self.lba.load(Ordering::Relaxed)
    }

    /// Present the volume at another logical block size. Takes effect for
    /// whoever attaches next: an initiator already attached keeps the size
    /// it was told, so callers change it only on a volume nothing serves.
    /// A size that is not one of [`Lba`]'s is ignored and reported false.
    pub fn set_lba(&self, bs: u32) -> bool {
        if !Lba::valid(bs) {
            return false;
        }
        self.lba.store(bs, Ordering::Relaxed);
        true
    }

    /// Which half of the node's mutable storage this volume allocates from.
    pub fn placement_role(&self) -> SlabRole {
        self.placement.role
    }

    /// The tier this volume's new extents go to first (#151).
    pub fn preferred_tier(&self) -> StorageTier {
        self.placement.preferred_tier
    }

    /// The slab every extent of this volume lives on, when it is pinned (#150).
    pub fn pinned_slab(&self) -> Option<SlabId> {
        self.placement.pinned
    }

    /// The layout asked for at creation (#153).
    pub fn layout(&self) -> Layout {
        self.placement.layout
    }

    /// Whether new extents keep to one drive: a single-copy, unpinned,
    /// affine volume (#153). A redundant volume spreads on purpose (#146).
    pub fn affine(&self) -> bool {
        self.placement.layout == Layout::Affine
            && self.placement.pinned.is_none()
            && self.redundancy().is_none()
    }

    /// Where the next extent goes, for an affine volume.
    pub fn affinity(&self) -> Option<SlabId> {
        *self.affinity.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Keep new extents on `slab` (the one most of the volume is on, at a
    /// restart).
    pub fn set_affinity(&self, slab: Option<SlabId>) {
        *self.affinity.lock().unwrap_or_else(|e| e.into_inner()) = slab;
    }

    pub fn is_sealed(&self) -> bool {
        self.sealed.load(Ordering::Relaxed)
    }

    /// Seal (or unseal) the volume. Sealing is a state, not a snapshot: the
    /// volume itself becomes what clones are taken from.
    pub fn set_sealed(&self, sealed: bool) {
        let mut d = self.digest.lock().unwrap_or_else(|e| e.into_inner());
        self.sealed.store(sealed, Ordering::Relaxed);
        self.seal_epoch.fetch_add(1, Ordering::SeqCst);
        *d = None;
    }

    /// Which seal this is: read before a digest, handed back to
    /// [`cache_digest`](Self::cache_digest).
    pub fn seal_epoch(&self) -> u64 {
        self.seal_epoch.load(Ordering::SeqCst)
    }

    /// The digest computed for this seal, if one was (#271): `(sha256 hex,
    /// bytes)`.
    pub fn cached_digest(&self) -> Option<(String, u64)> {
        self.digest
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Keep a digest read under seal `epoch`; refused (`false`) unless the
    /// volume is sealed now and has not been unsealed and resealed since.
    pub fn cache_digest(&self, sha256: String, bytes: u64, epoch: u64) -> bool {
        let mut d = self.digest.lock().unwrap_or_else(|e| e.into_inner());
        if !self.is_sealed() || self.seal_epoch() != epoch {
            return false;
        }
        *d = Some((sha256, bytes));
        true
    }

    /// The access setting, which is not the whole answer: ask [`writable`]
    /// for whether a write would be taken.
    ///
    /// [`writable`]: ThinVolumeHandle::writable
    pub fn access(&self) -> Access {
        if self.read_only.load(Ordering::Relaxed) {
            Access::ReadOnly
        } else {
            Access::ReadWrite
        }
    }

    /// Set the access mode. Takes effect on the next write; nothing in
    /// flight is cancelled, and a sealed volume stays read-only either way.
    pub fn set_access(&self, access: Access) {
        self.read_only
            .store(access.is_read_only(), Ordering::Relaxed);
    }

    /// Whether a write would be taken right now: both gates open.
    pub fn writable(&self) -> bool {
        !self.is_sealed() && !self.read_only.load(Ordering::Relaxed)
    }

    /// Refuse a write, naming which gate closed it — sealing and read-only
    /// are different facts and an operator undoes them differently.
    /// Keep every write and discard of this volume out until the guard is
    /// dropped, after those already looking at an extent have landed: what
    /// a snapshot holds while it shares the volume's slots (#367).
    pub async fn hold_writes(&self) -> tokio::sync::OwnedRwLockWriteGuard<()> {
        self.snap_gate.clone().write_owned().await
    }

    /// Keep the seal generation stable while a placement copy is prepared
    /// and its replacement mapping is published.
    pub(crate) async fn hold_seal_stable(&self) -> tokio::sync::OwnedRwLockReadGuard<()> {
        self.snap_gate.clone().read_owned().await
    }

    /// Drain both ordinary and mirrored writes before a seal. Writers take
    /// the mirror gate before the snapshot gate; a mirror copy can continue
    /// after the inner write has released the snapshot gate.
    pub async fn hold_seal_writes(
        &self,
    ) -> (
        tokio::sync::OwnedRwLockWriteGuard<()>,
        tokio::sync::OwnedRwLockWriteGuard<()>,
        tokio::sync::RwLockWriteGuard<'static, ()>,
    ) {
        let mirror = self.mirror_gate.clone().write_owned().await;
        let snapshot = self.snap_gate.clone().write_owned().await;
        // A shared leg can be rewritten by a resync running on another
        // volume. Its local snapshot gate cannot protect this volume's seal.
        let shared = shared_map_seal_gate().write().await;
        (mirror, snapshot, shared)
    }

    /// Refuse this volume from now on (#159): its scheme is one this engine
    /// does not read, so nothing it does with it could be right.
    pub fn refuse(&self, why: String) {
        let _ = self.refused.set(why);
    }

    /// Why this volume is refused, when it is.
    pub fn refused(&self) -> Option<&str> {
        self.refused.get().map(String::as_str)
    }

    fn refuse_if_unknown_scheme(&self) -> DriveResult<()> {
        match self.refused.get() {
            Some(why) => Err(DriveError::Other(anyhow::anyhow!("{why}"))),
            None => Ok(()),
        }
    }

    fn refuse_if_sealed(&self) -> DriveResult<()> {
        if self.is_sealed() {
            return Err(DriveError::ReadOnly(
                VolumeError::Sealed(self.id).to_string(),
            ));
        }
        if self.read_only.load(Ordering::Relaxed) {
            return Err(DriveError::ReadOnly(
                VolumeError::ReadOnly(self.id).to_string(),
            ));
        }
        Ok(())
    }

    /// Plan a request in place (#505), whether or not the device under it has
    /// a file descriptor: [`BlockDevice::plan_in_place`] asks for one, a test
    /// on a device that models a power cut does not.
    ///
    /// Decided on the ublk queue's own thread, so it never waits: whatever is
    /// held by someone else sends the request the ordinary way, as does
    /// everything that ordinary path does more than one device I/O or a look at
    /// the data for: a parity stripe, a mirror's legs, a range across extents,
    /// a hole, a failed leg. A write also needs a slot this volume alone owns
    /// (else copy-on-write), whose entry is on the device (else the next flush
    /// publishes it, #171), on a slab not being emptied (else relocate, #239)
    /// and no live mirror (#295). A FUA write is not planned: `write_fua`
    /// decides per drive, and a commit record is small enough to copy.
    pub fn plan_in_place_on(
        &self,
        write: bool,
        offset: u64,
        len: usize,
        need_fd: bool,
    ) -> Option<InPlace> {
        if self.refused.get().is_some() || len == 0 {
            return None;
        }
        // This path bypasses BlockDevice::{read,write}, so it must enforce
        // the same advertised boundary before handing out a direct I/O plan.
        self.check_range(offset, u64::try_from(len).ok()?).ok()?;
        if write && !self.writable() {
            return None;
        }
        let bs = u64::from(self.block_size());
        if offset % bs != 0 || len as u64 % bs != 0 || !self.redundancy().is_none() {
            return None;
        }
        let vext = offset / self.slot_size;
        let off_in_slot = offset % self.slot_size;
        if off_in_slot + len as u64 > self.slot_size {
            return None;
        }
        // In `write`'s order: the mirror's gate, then the snapshot's (#367),
        // and only then a look at the volume again (#487).
        let (mirror, snap) = if write {
            let m = self.mirror_gate.clone().try_read_owned().ok()?;
            if self.live_mirror().is_some_and(|l| l.is_live()) {
                return None;
            }
            let s = self.snap_gate.clone().try_read_owned().ok()?;
            if self.refused.get().is_some() || !self.writable() {
                return None;
            }
            (Some(m), Some(s))
        } else {
            (None, None)
        };
        let usable = |loc: &ExtentLocation| {
            loc.leg_count() == 1
                && (!write || loc.ref_count == 1)
                && !self.is_failed(loc.primary().slab_id)
        };
        // As `fenced_lookup`: the map read again with the fence held, since a
        // move in between frees the slot first found (#239).
        let found = {
            let gem = self.gem.try_read().ok()?;
            if gem.is_cold(&self.id) {
                return None;
            }
            gem.lookup(self.id, vext)?
        };
        if !usable(&found) {
            return None;
        }
        let leg = found.primary();
        let held = fence::try_hold([leg])?;
        {
            let gem = self.gem.try_read().ok()?;
            let again = gem.lookup(self.id, vext)?;
            if !usable(&again) || again.primary() != leg {
                return None;
            }
        }
        let (device, at) = {
            let reg = self.registry.try_read().ok()?;
            if write && (reg.is_quarantined(&leg.slab_id) && !fence::relocate_off()) {
                return None;
            }
            let slab = reg.get(&leg.slab_id)?;
            if write && slab.is_unpublished(leg.slot_idx) {
                return None;
            }
            slab.slot_device_and_offset(leg.slot_idx, off_in_slot)
                .ok()?
        };
        if need_fd && device.direct_fd().is_none() {
            return None;
        }
        // The drive's own block may be larger than the volume's (a 512 volume
        // on a 4Kn drive): that needs the read-modify-write below.
        let dbs = u64::from(device.block_size());
        if at % dbs != 0 || len as u64 % dbs != 0 {
            return None;
        }
        self.last_use.store(next_use(), Ordering::Relaxed);
        FOREGROUND_IO.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        if !write {
            crate::flowhot::note(&found);
        }
        let hold = InPlaceHold {
            _mirror: mirror,
            _snap: snap,
            _fence: held,
            _took: crate::fglat::Timer::new(crate::fglat::Class::Io),
            finished: write.then(|| self.completed.clone()),
        };
        Some(InPlace {
            device,
            offset: at,
            hold: Box::new(hold),
        })
    }

    /// Keep this volume's dirty-stripe log under `dir`. Returns what a
    /// previous run left dirty, which the caller should verify.
    pub fn use_stripe_log(&self, dir: &std::path::Path) -> Vec<u64> {
        let log = super::stripelog::StripeLog::at(dir, self.id.0);
        let left = log.load();
        *self.stripe_log.write().unwrap() = log;
        left
    }

    pub fn dirty_stripes(&self) -> Vec<u64> {
        self.stripe_log.read().unwrap().dirty()
    }

    /// Set the policy without the transition check — for a restripe that
    /// has already rebuilt the placement to match.
    pub fn force_redundancy(&self, policy: RedundancyPolicy) {
        *self.redundancy.write().unwrap() = policy;
    }

    /// Recompute and rewrite the parity of the given stripes — what a restart
    /// does with the stripes the log says were mid-write.
    pub async fn verify_stripes(&self, stripes: &[u64]) -> ResyncReport {
        if let Some(why) = self.refused() {
            return ResyncReport {
                errors: vec![why.to_string()],
                ..Default::default()
            };
        }
        let _seal = self.snap_gate.read().await;
        if self.is_sealed() {
            return ResyncReport {
                errors: vec![
                    "sealed volume: dirty parity must be inspected without rewriting it".into(),
                ],
                ..Default::default()
            };
        }
        if let Err(e) = self.resident().await {
            tracing::error!("{e}");
        }
        let mut report = ResyncReport::default();
        let policy = self.redundancy();
        let Redundancy::Parity { data, parity } = policy.scheme else {
            return report;
        };
        let width = data as usize;
        for &stripe in stripes {
            let _s = self.shard(stripe).lock().await;
            let _f = self.fenced_stripe(stripe, width).await;
            let members = match self.assemble_stripe_with_cache(stripe, width, false).await {
                Ok(m) => m,
                Err(e) => {
                    report.unrecoverable += 1;
                    report.errors.push(format!("stripe {stripe}: {e}"));
                    continue;
                }
            };
            let group = {
                let gem = self.gem.read().await;
                gem.lookup_parity(self.id, stripe).cloned()
            };
            let Some(g) = group else { continue };
            if g.ref_count > 1 {
                // A dirty shared parity leg may also belong to a sealed
                // golden. Give this writable volume its own corrected group
                // instead of changing bytes the golden still names.
                match self
                    .cow_parity_group(stripe, width, parity, &policy, Some(&g), &members)
                    .await
                {
                    Ok(()) => report.parity_verified += g.legs.len(),
                    Err(e) => report
                        .errors
                        .push(format!("stripe {stripe} shared parity: {e}")),
                }
                continue;
            }
            let refs: Vec<Option<&[u8]>> = members.iter().map(|m| Some(m.as_slice())).collect();
            let want = stripe::compute_parity(&refs, self.slot_size as usize, parity);
            for (i, leg) in g.legs.iter().enumerate() {
                if self.is_failed(leg.slab_id) {
                    continue;
                }
                match self.write_leg(*leg, 0, &want[i]).await {
                    Ok(()) => report.parity_verified += 1,
                    Err(e) => report
                        .errors
                        .push(format!("stripe {stripe} parity {i}: {e}")),
                }
            }
        }
        if report.errors.is_empty() && report.unrecoverable == 0 {
            let _ = self.stripe_log.read().unwrap().clear();
        }
        report
    }

    // ── Policy and trust ───────────────────────────────────────────────

    pub fn redundancy(&self) -> RedundancyPolicy {
        self.redundancy.read().unwrap().clone()
    }

    /// Change the policy. Only `none`/`mirror` → `mirror` is accepted here:
    /// it is applied by the next `resync`, which adds or drops legs. Going
    /// to or from parity would re-stripe every extent, which is a move, not
    /// a setting.
    pub fn set_redundancy(&self, policy: RedundancyPolicy) -> Result<(), VolumeError> {
        self.check_transition(&policy)?;
        *self.redundancy.write().unwrap() = policy;
        Ok(())
    }

    /// Whether `set_redundancy` would accept this policy.
    pub fn check_transition(&self, policy: &RedundancyPolicy) -> Result<(), VolumeError> {
        let current = self.redundancy();
        let ok = match (current.scheme, policy.scheme) {
            (
                Redundancy::None | Redundancy::Mirror { .. },
                Redundancy::None | Redundancy::Mirror { .. },
            ) => true,
            (a, b) => a == b,
        };
        if ok {
            Ok(())
        } else {
            Err(VolumeError::RestripeRequired {
                from: current.spelling(),
                to: policy.spelling(),
            })
        }
    }

    pub fn failed_slabs(&self) -> Vec<SlabId> {
        let f = self.failed.read().unwrap();
        let mut v: Vec<SlabId> = f.iter().copied().collect();
        v.sort_by_key(|s| s.0);
        v
    }

    pub fn set_failed_slabs(&self, slabs: impl IntoIterator<Item = SlabId>) {
        *self.failed.write().unwrap() = slabs.into_iter().collect();
    }

    pub fn is_failed(&self, slab: SlabId) -> bool {
        self.failed.read().unwrap().contains(&slab)
    }

    /// Stop trusting a slab for this volume. Idempotent; logs the first time.
    #[track_caller]
    fn mark_failed(&self, slab: SlabId, why: &DriveError) {
        let at = std::panic::Location::caller();
        // The process stopping under the read (#628: a runtime dropped with
        // reads in flight): the storage said nothing. Marking it would be
        // written into the volume's record and survive the restart.
        if why.is_runtime_shutdown() {
            tracing::warn!(
                volume = %self.id, slab = %slab, at = %format!("{}:{}", at.file(), at.line()),
                "the I/O failed because this process is stopping, not the leg: not marked failed: {why}"
            );
            return;
        }
        if let DriveError::Checksum { .. } = why {
            // A block, not the drive (#869): healed where there is another
            // copy, and an error to its reader where there is not.
            tracing::warn!(volume = %self.id, slab = %slab, "bad data under a leg: {why}");
            return;
        }
        // A transport error (the network, after the device's own retries) is
        // never sticky on the only copy (#359): marking it would leave a
        // single-copy volume unreadable after one blip, its reads skipping
        // the one leg it has. On a redundant volume a leg the network keeps
        // failing is degraded as before, and a resync takes over.
        if why.is_transport() && self.redundancy().is_none() {
            tracing::warn!(
                volume = %self.id, slab = %slab, at = %format!("{}:{}", at.file(), at.line()),
                "the only copy's slab did not answer (transport): the I/O failed, the leg is not marked failed: {why}"
            );
            return;
        }
        if !why.is_media_failure() && !why.is_transport() {
            // The request was refused, not the storage. Marking here would
            // persist, and every later read of this volume would report a
            // leg that is perfectly readable as gone.
            tracing::warn!(
                volume = %self.id, slab = %slab, at = %format!("{}:{}", at.file(), at.line()),
                "read refused by the device, not counted as a leg failure: {why}"
            );
            return;
        }
        if self.failed.write().unwrap().insert(slab) {
            tracing::warn!(volume = %self.id, slab = %slab, "leg failed, slab marked failed for this volume: {why}");
        }
    }

    fn shard(&self, key: u64) -> &tokio::sync::Mutex<()> {
        &self.shards[(key % SHARDS as u64) as usize]
    }

    /// The extent's location, with a shared fence on its slots (#239).
    ///
    /// The map is read again once the fence is held: a move that ran in
    /// between has pointed the map at the copy, and the slot first found may
    /// already be freed. Hold the returned guard until the I/O on those slots
    /// is done. Never call it holding the map or the registry.
    async fn fenced_lookup(&self, vext: u64) -> (Option<ExtentLocation>, Option<fence::Held>) {
        let mut loc = { self.gem.read().await.lookup(self.id, vext) };
        loop {
            let Some(found) = &loc else {
                return (None, None);
            };
            let held = fence::hold(found.legs()).await;
            let again = { self.gem.read().await.lookup(self.id, vext) };
            match &again {
                Some(a) if a.legs().eq(found.legs()) => return (again, Some(held)),
                _ => loc = again,
            }
        }
    }

    /// A shared fence on every slot of a parity stripe, its members and its
    /// parity legs (#240), taken the way [`fenced_lookup`](Self::fenced_lookup)
    /// takes one extent's: the map is read again once the fence is held, and
    /// again until it names the same slots. Held for a whole read-modify-
    /// write, so a drain cannot move a member or a parity leg under it.
    ///
    /// Taken after the stripe lock and never while holding the map or the
    /// registry, and never twice in one operation: tokio's RwLock queues a
    /// reader behind a waiting move, so a second hold of a slot already held
    /// would wait for itself.
    async fn fenced_stripe(&self, stripe: u64, width: usize) -> fence::Held {
        let legs = |gem: &GlobalExtentMap| -> Vec<Leg> {
            let mut v: Vec<Leg> = (stripe * width as u64..(stripe + 1) * width as u64)
                .filter_map(|x| gem.lookup(self.id, x))
                .flat_map(|l| l.legs().collect::<Vec<_>>())
                .collect();
            if let Some(g) = gem.lookup_parity(self.id, stripe) {
                v.extend(g.legs.iter().copied());
            }
            v.sort_by_key(|l| (l.slab_id.0, l.slot_idx));
            v
        };
        let mut found = legs(&*self.gem.read().await);
        loop {
            let held = fence::hold(found.iter().copied()).await;
            let again = legs(&*self.gem.read().await);
            if again == found {
                return held;
            }
            found = again;
        }
    }

    /// Read part of one member of a parity stripe (#240): the stripe fenced,
    /// the member's own slot first; when that cannot be read, the stripe
    /// lock, the fence again and a reconstruction.
    async fn read_parity_member(
        &self,
        vext: u64,
        off: u64,
        buf: &mut [u8],
        width: usize,
        use_cache: bool,
    ) -> DriveResult<()> {
        let stripe = vext / width as u64;
        {
            let _held = self.fenced_stripe(stripe, width).await;
            let loc = { self.gem.read().await.lookup(self.id, vext) };
            let Some(loc) = loc else {
                buf.fill(0);
                return Ok(());
            };
            for leg in self.usable_legs(&loc, vext) {
                match self.read_leg_with_cache(leg, off, buf, use_cache).await {
                    Ok(()) => return Ok(()),
                    Err(e) => {
                        tracing::warn!(vext, slab = %leg.slab_id, slot = leg.slot_idx, error = %e, "leg read failed");
                        // One to heal is healed below, by the assembly.
                        if !self.is_healable(&e) {
                            self.mark_failed(leg.slab_id, &e);
                        }
                    }
                }
            }
        }
        // Lock order: the stripe lock before the fence, so the fence above
        // is let go first.
        let _s = self.shard(stripe).lock().await;
        let _held = self.fenced_stripe(stripe, width).await;
        let members = self
            .assemble_stripe_with_cache(stripe, width, use_cache)
            .await?;
        let i = (vext % width as u64) as usize;
        buf.copy_from_slice(&members[i][off as usize..off as usize + buf.len()]);
        Ok(())
    }

    /// Lock key for an extent under the current policy: the stripe for a
    /// parity volume, the extent itself otherwise.
    fn lock_key(&self, vext: u64, policy: &RedundancyPolicy) -> u64 {
        match policy.scheme {
            Redundancy::Parity { data, .. } => vext / data as u64,
            _ => vext,
        }
    }

    // ── Sizing ─────────────────────────────────────────────────────────

    /// Resize the volume.
    ///
    /// Growing is instant — allocate-on-write handles new space.
    /// Shrinking frees slab slots beyond the new boundary.
    pub async fn resize(&self, new_size: u64) -> Result<(), VolumeError> {
        self.resident().await.map_err(VolumeError::Drive)?;
        if new_size == 0 {
            return Err(VolumeError::InvalidSize("size must be > 0".to_string()));
        }

        // Seal holds this gate while publishing the sealed record. A resize
        // queued behind it must check the seal after the gate, just as a
        // queued write does: growth changes the bytes covered by the digest.
        let _gate = self.snap_gate.write().await;
        let current = self.virtual_size.load(Ordering::Relaxed);
        if new_size == current {
            return Ok(());
        }
        if self.is_sealed() {
            return Err(VolumeError::Sealed(self.id));
        }

        let mut vol = self.inner.lock().await;

        if new_size < current {
            // Shrink: free slots beyond new boundary
            let max_vext_idx = new_size.div_ceil(self.slot_size);
            let to_remove: Vec<u64> = {
                let gem = self.gem.read().await;
                gem.volume_extents(&self.id)
                    .map(|iter| {
                        iter.filter(|(idx, _)| *idx >= max_vext_idx)
                            .map(|(idx, _)| idx)
                            .collect()
                    })
                    .unwrap_or_default()
            };
            for vext_idx in to_remove {
                if let Err(e) = self.release_extent(vext_idx).await {
                    tracing::warn!(volume = %self.id, extent = vext_idx, "shrink could not release extent: {e}");
                }
            }
        }

        vol.virtual_size = new_size;
        self.virtual_size.store(new_size, Ordering::Relaxed);
        Ok(())
    }

    pub fn volume_id(&self) -> VolumeId {
        self.id
    }

    pub async fn name(&self) -> String {
        self.name_now
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Rename (#219): the record and the copy readers see (#491).
    pub async fn set_name(&self, name: &str) {
        let mut vol = self.inner.lock().await;
        vol.name = name.to_string();
        *self.name_now.write().unwrap_or_else(|e| e.into_inner()) = name.to_string();
    }

    /// Bytes of data mapped (one slot per extent, whatever the policy).
    /// Bytes this volume alone holds — what freeing it would give back.
    ///
    /// Counted from extents it is the only holder of, not from extents it
    /// maps. A copy-on-write clone maps all of its parent's on the day it is
    /// made and owns none, so counting mapped extents reported a fresh clone
    /// of an 11 GB golden as 11 GB of disk.
    pub async fn allocated(&self) -> u64 {
        self.space_usage().await.0
    }

    /// Exclusive, shared and physical bytes from one volume-local copy.
    /// The global map lock covers only the copy; counting extents happens
    /// after it is released, including for the API publisher (#793).
    pub async fn space_usage(&self) -> (u64, u64, u64) {
        let map = {
            let gem = self.gem.read().await;
            if let Some(c) = gem.cold(&self.id) {
                return (
                    c.exclusive as u64 * self.slot_size,
                    c.shared as u64 * self.slot_size,
                    c.exclusive_legs as u64 * self.slot_size,
                );
            }
            gem.get_volume_map(&self.id).cloned()
        };
        map.map(|m| {
            (
                m.exclusive() as u64 * self.slot_size,
                m.shared() as u64 * self.slot_size,
                m.exclusive_legs() as u64 * self.slot_size,
            )
        })
        .unwrap_or((0, 0, 0))
    }

    /// Exclusive bytes when a caller already has an extent-map guard.
    pub fn allocated_in(&self, gem: &GlobalExtentMap) -> u64 {
        if let Some(c) = gem.cold(&self.id) {
            return c.exclusive as u64 * self.slot_size;
        }
        gem.get_volume_map(&self.id)
            .map(|m| m.exclusive() as u64 * self.slot_size)
            .unwrap_or(0)
    }

    /// Bytes this volume reads through but does not own — its parent's, still
    /// shared. Real on the drive, not this volume's to free.
    pub async fn shared(&self) -> u64 {
        self.space_usage().await.1
    }

    /// Every extent this volume maps, owned or shared — its addressable
    /// content, which is what a filesystem inside it sees.
    pub async fn mapped(&self) -> u64 {
        let gem = self.gem.read().await;
        if let Some(c) = gem.cold(&self.id) {
            return c.extents as u64 * self.slot_size;
        }
        gem.get_volume_map(&self.id)
            .map(|m| m.len() as u64 * self.slot_size)
            .unwrap_or(0)
    }

    /// Bytes of physical slots this volume references, legs and parity
    /// included — what the policy actually costs.
    pub async fn physical(&self) -> u64 {
        self.space_usage().await.2
    }

    pub async fn extent_count(&self) -> usize {
        let gem = self.gem.read().await;
        if let Some(c) = gem.cold(&self.id) {
            return c.extents;
        }
        gem.get_volume_map(&self.id).map(|m| m.len()).unwrap_or(0)
    }

    /// The size of this volume's extents: the slot size of every slab it
    /// allocates from (#156).
    pub fn extent_size(&self) -> u64 {
        self.slot_size
    }

    /// Load this volume's map if it is not in memory (#158 stage C), and
    /// count the use for the cache's least-recently-used order. Every entry
    /// point that reads or changes the map calls this first.
    pub async fn resident(&self) -> DriveResult<()> {
        self.last_use.store(next_use(), Ordering::Relaxed);
        super::gem::ensure_resident(&self.gem, self.id)
            .await
            .map_err(|e| {
                DriveError::Other(anyhow::anyhow!(
                    "volume {}: loading its extent map: {e}",
                    self.id.0
                ))
            })
    }

    /// When this volume was last used, in [`next_use`] ticks.
    pub fn last_use(&self) -> u64 {
        self.last_use.load(Ordering::Relaxed)
    }

    /// Access the inner ThinVolume.
    pub async fn lock(&self) -> tokio::sync::MutexGuard<'_, ThinVolume> {
        self.inner.lock().await
    }

    /// Get the shared GEM reference.
    pub fn gem(&self) -> &Arc<crate::lockwatch::TrackedRwLock<GlobalExtentMap>> {
        &self.gem
    }

    /// Get the shared SlabRegistry reference.
    pub fn registry(&self) -> &Arc<crate::lockwatch::TrackedRwLock<SlabRegistry>> {
        &self.registry
    }

    // ── Allocation ─────────────────────────────────────────────────────

    /// The domains of the slabs this volume has stopped trusting. Kept off
    /// at the `drive` rung — that drive, any partition of it — and never at
    /// the policy's rung: one failed drive in a shelf does not make the other
    /// 159 unusable for a `mirror@shelf` leg (#146).
    fn failed_domains(&self, registry: &SlabRegistry) -> Vec<FailureDomain> {
        self.failed
            .read()
            .unwrap()
            .iter()
            .map(|s| registry.domain_of(s))
            .collect()
    }

    /// Allocate one slot for `(volume, vext_tag)` on a slab whose domain at
    /// `rung` differs from every one in `apart_from`, preferred tier first.
    /// The slot is reserved until the caller records or gives it back.
    async fn allocate_apart(
        &self,
        registry: &mut SlabRegistry,
        vext_tag: u64,
        apart_from: &[FailureDomain],
        rung: &str,
        generation: u64,
    ) -> DriveResult<Leg> {
        self.allocate_apart_as(registry, (self.id, vext_tag), apart_from, rung, generation)
            .await
    }

    /// [`allocate_apart`](Self::allocate_apart), the slot recorded as
    /// `owner`'s (#760): a leg added to a shared extent is the shared slot's
    /// owner's, never the map's that asked for it (#370's rule for moves).
    /// Recorded as a clone's, it was the clone's once the clone wrote there
    /// or was deleted, while the golden still mapped it.
    async fn allocate_apart_as(
        &self,
        registry: &mut SlabRegistry,
        owner: (VolumeId, u64),
        apart_from: &[FailureDomain],
        rung: &str,
        generation: u64,
    ) -> DriveResult<Leg> {
        let (owner_id, vext_tag) = owner;
        if let Some(pin) = self.placement.pinned {
            if self.is_failed(pin) {
                return Err(DriveError::Other(anyhow::anyhow!(
                    "volume {} is pinned to slab {}, which it has stopped trusting",
                    self.id,
                    pin.0
                )));
            }
            if registry.allocatable_pinned(&pin).is_none() {
                return Err(DriveError::NoSpace(format!(
                    "slab {} this volume is pinned to is full, quarantined or not attached",
                    pin.0
                )));
            }
            let slab = registry.get_mut(&pin).expect("checked above");
            let slot_idx = slab
                .allocate_deferred(owner_id, vext_tag, generation)
                .await?;
            registry.reserve(pin, slot_idx);
            return Ok(Leg::new(pin, slot_idx));
        }
        let failed_drives = self.failed_domains(registry);
        // A placement target (#426): `to` names the slabs, whatever their
        // tier; `except` takes slabs out of the ordinary choice.
        let target = super::target::of(&self.id);
        if let Some(to) = target.as_ref().and_then(|t| t.to.clone()) {
            let except = target
                .as_ref()
                .map(|t| t.except.clone())
                .unwrap_or_default();
            let mut cands: Vec<(SlabId, u64)> = to
                .iter()
                .filter(|id| !except.contains(id))
                .filter(|id| registry.takes(id, self.placement.role, self.slot_size))
                .filter(|id| {
                    !self.is_failed(**id) && !registry.collides(id, &failed_drives, "drive")
                })
                .filter(|id| !registry.collides(id, apart_from, rung))
                .filter_map(|id| registry.get(id).map(|s| (*id, s.free_slots())))
                .collect();
            cands.sort_by_key(|c| std::cmp::Reverse(c.1));
            let mut not_space: Option<DriveError> = None;
            for (slab_id, _) in cands {
                let Some(slab) = registry.get_mut(&slab_id) else {
                    continue;
                };
                match slab.allocate_deferred(owner_id, vext_tag, generation).await {
                    Ok(slot_idx) => {
                        registry.reserve(slab_id, slot_idx);
                        return Ok(Leg::new(slab_id, slot_idx));
                    }
                    Err(DriveError::NoSpace(_)) => continue,
                    Err(e) => {
                        tracing::warn!(volume = %self.id, slab = %slab_id, "allocation failed (not space): {e}");
                        not_space = Some(e);
                    }
                }
            }
            if let Some(e) = not_space {
                return Err(e);
            }
            return Err(DriveError::NoSpace(format!(
                "volume {} is placed {} (#426) and no slab of it has room apart from {} domain(s) at rung '{rung}'",
                self.id,
                target.as_ref().map(|t| t.describe()).unwrap_or_default(),
                apart_from.len()
            )));
        }
        let mut tiers = vec![self.placement.preferred_tier];
        tiers.extend(self.placement.tier_fallback.iter().copied());
        // A slab that failed to allocate for a reason that is not space (a
        // table page that did not read, a device that timed out): said, and
        // returned if nothing else allocates, never reported as a full pool
        // (#359: a flush timeout read as "capacity exceeded").
        let mut not_space: Option<DriveError> = None;
        for tier in tiers {
            // A slab that is full or collides is skipped by the registry; one
            // that then fails to allocate (a race), or that sits on a drive
            // this volume has stopped trusting, is tried past — by id.
            let mut tried: Vec<SlabId> = Vec::new();
            while let Some(slab_id) = registry.best_slab_for_tier_apart_from_except(
                tier,
                apart_from,
                rung,
                self.placement.role,
                self.slot_size,
                &tried,
            ) {
                if self.is_failed(slab_id)
                    || registry.collides(&slab_id, &failed_drives, "drive")
                    || target.as_ref().is_some_and(|t| !t.allows(&slab_id))
                {
                    tried.push(slab_id);
                    continue;
                }
                let Some(slab) = registry.get_mut(&slab_id) else {
                    tried.push(slab_id);
                    continue;
                };
                match slab.allocate_deferred(owner_id, vext_tag, generation).await {
                    Ok(slot_idx) => {
                        registry.reserve(slab_id, slot_idx);
                        return Ok(Leg::new(slab_id, slot_idx));
                    }
                    Err(e) => {
                        if !matches!(e, DriveError::NoSpace(_)) {
                            tracing::warn!(volume = %self.id, slab = %slab_id, "allocation failed (not space): {e}");
                            not_space = Some(e);
                        }
                        tried.push(slab_id);
                        continue;
                    }
                }
            }
        }
        if let Some(e) = not_space {
            return Err(e);
        }
        Err(DriveError::NoSpace(format!(
            "no {} slab apart from {} domain(s) at rung '{rung}'",
            self.placement.role,
            apart_from.len()
        )))
    }

    /// Allocate a slot from the best available slab according to placement
    /// policy — the unreplicated path, kept lock-light.
    async fn allocate_slot(
        &self,
        registry: &mut SlabRegistry,
        vext_idx: u64,
        generation: u64,
    ) -> DriveResult<(SlabId, u64)> {
        // Affine (#153): the volume's own slab while it takes the extent.
        if self.affine() {
            if let Some(a) = self.affinity() {
                // An opt-in tier's slab (#672) holds only a volume that asked
                // for that tier, and such a volume keeps to it only there: a
                // spill while it was full is no reason to stay off it.
                let opt_in_ok = registry
                    .get(&a)
                    .is_some_and(|s| s.tier().opt_in() == self.placement.preferred_tier.opt_in());
                let allowed = opt_in_ok && super::target::of(&self.id).is_none_or(|t| t.allows(&a));
                if allowed
                    && !self.is_failed(a)
                    && registry.takes(&a, self.placement.role, self.slot_size)
                {
                    if let Some(slab) = registry.get_mut(&a) {
                        if let Ok(slot_idx) =
                            slab.allocate_deferred(self.id, vext_idx, generation).await
                        {
                            registry.reserve(a, slot_idx);
                            return Ok((a, slot_idx));
                        }
                    }
                }
            }
        }
        let leg = self
            .allocate_apart(registry, vext_idx, &[], "drive", generation)
            .await?;
        // The first extent, or a spill once the slab was full: from here on
        // the volume keeps to where this one went.
        if self.affine() {
            self.set_affinity(Some(leg.slab_id));
        }
        Ok((leg.slab_id, leg.slot_idx))
    }

    /// Allocate `copies` legs for one extent on distinct domains.
    async fn allocate_legs(
        &self,
        registry: &mut SlabRegistry,
        vext_idx: u64,
        policy: &RedundancyPolicy,
        generation: u64,
    ) -> DriveResult<Vec<Leg>> {
        let copies = policy.scheme.copies();
        let mut taken: Vec<FailureDomain> = Vec::new();
        let mut legs = Vec::with_capacity(copies);
        for _ in 0..copies {
            match self
                .allocate_apart(registry, vext_idx, &taken, &policy.spread, generation)
                .await
            {
                Ok(leg) => {
                    taken.push(registry.domain_of(&leg.slab_id));
                    legs.push(leg);
                }
                Err(e) => {
                    for l in &legs {
                        if let Some(s) = registry.get_mut(&l.slab_id) {
                            let _ = s.free(l.slot_idx).await;
                        }
                        registry.commit(l.slab_id, l.slot_idx);
                    }
                    // Still out of space, whatever the policy asked for: the
                    // kind survives the wrapping so the target can say so.
                    let msg = format!(
                        "cannot place {copies} legs on distinct '{}' domains: {e}",
                        policy.spread
                    );
                    return Err(match e {
                        DriveError::NoSpace(_) => DriveError::NoSpace(msg),
                        _ => DriveError::Other(anyhow::anyhow!(msg)),
                    });
                }
            }
        }
        Ok(legs)
    }

    async fn give_back(&self, legs: &[Leg]) {
        let mut reg = self.registry.write().await;
        for l in legs {
            if let Some(s) = reg.get_mut(&l.slab_id) {
                let _ = s.free(l.slot_idx).await;
            }
            reg.commit(l.slab_id, l.slot_idx);
        }
    }

    /// The slot table's owner of the first of `legs` it records as owned
    /// (#760): who a leg added beside them belongs to.
    async fn leg_owner(&self, legs: &[Leg]) -> Option<(VolumeId, u64)> {
        let reg = self.registry.read().await;
        for l in legs {
            if let Some(s) = reg.get(&l.slab_id) {
                if let Some(o) = s.owner(l.slot_idx).await {
                    return Some(o);
                }
            }
        }
        None
    }

    async fn commit_legs(&self, legs: &[Leg]) {
        let mut reg = self.registry.write().await;
        for l in legs {
            reg.commit(l.slab_id, l.slot_idx);
        }
    }

    // ── Leg I/O ────────────────────────────────────────────────────────

    async fn leg_io(&self, leg: Leg, off_in_slot: u64) -> DriveResult<(Arc<dyn BlockDevice>, u64)> {
        let reg = self.registry.read().await;
        let slab = reg.get(&leg.slab_id).ok_or_else(|| {
            DriveError::Other(anyhow::anyhow!("slab {} not attached", leg.slab_id.0))
        })?;
        slab.slot_device_and_offset(leg.slot_idx, off_in_slot)
    }

    async fn read_leg(&self, leg: Leg, off: u64, buf: &mut [u8]) -> DriveResult<()> {
        self.read_leg_with_cache(leg, off, buf, true).await
    }

    /// Integrity reads must bypass caches in every device layer, including
    /// the device under this volume's slab.
    async fn read_leg_with_cache(
        &self,
        leg: Leg,
        off: u64,
        buf: &mut [u8],
        use_cache: bool,
    ) -> DriveResult<()> {
        let (dev, phys) = self.leg_io(leg, off).await?;
        let n = if use_cache {
            dev.read(phys, buf).await?
        } else {
            dev.read_uncached(phys, buf).await?
        };
        if n != buf.len() {
            return Err(DriveError::Other(anyhow::anyhow!(
                "short read: {n} of {} bytes from slab {} slot {}",
                buf.len(),
                leg.slab_id.0,
                leg.slot_idx
            )));
        }
        Ok(())
    }

    /// [`read_leg`](Self::read_leg) through the read cache (#673): each
    /// 64 KiB chunk the range falls in served from RAM, or read whole and
    /// kept unless the slot was written or taken again meanwhile.
    async fn read_leg_cached(&self, leg: Leg, off: u64, buf: &mut [u8]) -> DriveResult<()> {
        use crate::volume::read_cache::{self, CHUNK};
        let rc = read_cache::global();
        if !rc.enabled() {
            return self.read_leg(leg, off, buf).await;
        }
        let mut done = 0usize;
        while done < buf.len() {
            let pos = off + done as u64;
            let chunk = pos / CHUNK;
            let start = chunk * CHUNK;
            let clen = CHUNK.min(self.slot_size.saturating_sub(start)) as usize;
            let within = (pos - start) as usize;
            if clen <= within {
                // Past the slot: the plain read refuses it as before.
                return self.read_leg(leg, off, buf).await;
            }
            let n = (clen - within).min(buf.len() - done);
            let data = match rc.get(leg.slab_id, leg.slot_idx, chunk as u32) {
                Some(d) => {
                    rc.hit(n as u64);
                    d
                }
                None => {
                    let gen = rc.generation(leg.slab_id, leg.slot_idx);
                    // Read ahead in the slot (#579): the chunks after this
                    // one that are not held, to the slot's end, in one read.
                    let chunks_in_slot = self.slot_size.div_ceil(CHUNK);
                    let most = (read_cache::READ_AHEAD / CHUNK).max(1);
                    let mut last = chunk;
                    while last + 1 < chunks_in_slot
                        && last + 1 - chunk < most
                        && !rc.holds(leg.slab_id, leg.slot_idx, (last + 1) as u32)
                    {
                        last += 1;
                    }
                    let end = ((last + 1) * CHUNK).min(self.slot_size);
                    let mut v = vec![0u8; (end - start) as usize];
                    self.read_leg(leg, start, &mut v).await?;
                    let mut first: Option<Arc<[u8]>> = None;
                    for (i, c) in v.chunks(CHUNK as usize).enumerate() {
                        let d: Arc<[u8]> = c.into();
                        rc.put(
                            leg.slab_id,
                            leg.slot_idx,
                            (chunk + i as u64) as u32,
                            d.clone(),
                            gen,
                        );
                        if i == 0 {
                            first = Some(d);
                        }
                    }
                    rc.miss();
                    first.expect("a read of at least this chunk")
                }
            };
            buf[done..done + n].copy_from_slice(&data[within..within + n]);
            done += n;
        }
        Ok(())
    }

    async fn write_leg(&self, leg: Leg, off: u64, buf: &[u8]) -> DriveResult<()> {
        // What the read cache holds of this slot goes, before and after (a
        // read in flight across the write keeps nothing, #673).
        let rc = crate::volume::read_cache::global();
        rc.forget(leg.slab_id, leg.slot_idx);
        let r = self.write_leg_uncached(leg, off, buf).await;
        rc.forget(leg.slab_id, leg.slot_idx);
        r
    }

    async fn write_leg_uncached(&self, leg: Leg, off: u64, buf: &[u8]) -> DriveResult<()> {
        let (dev, phys) = self.leg_io(leg, off).await?;
        // Inside a FUA write (#409): a slot already on the device takes the
        // write durable on its own; one whose entry is not published yet
        // cannot be, and the FUA write ends with this volume's flush.
        let fua = if FUA_WRITE.try_with(|_| ()).is_ok() {
            let published = self
                .registry
                .read()
                .await
                .get(&leg.slab_id)
                .map(|s| !s.is_unpublished(leg.slot_idx))
                .unwrap_or(false);
            if !published {
                FUA_WRITE.with(|f| f.needs_flush.store(true, Ordering::SeqCst));
            }
            published
        } else {
            false
        };
        let n = if fua {
            dev.write_fua(phys, buf).await?
        } else {
            dev.write(phys, buf).await?
        };
        if n != buf.len() {
            return Err(DriveError::Other(anyhow::anyhow!(
                "short write: {n} of {} bytes into slab {} slot {}",
                buf.len(),
                leg.slab_id.0,
                leg.slot_idx
            )));
        }
        // A newly allocated slot's entry may be published once its data is
        // written (#171); a no-op for a slot already on the device.
        if let Some(slab) = self.registry.read().await.get(&leg.slab_id) {
            slab.confirm(leg.slot_idx);
        }
        Ok(())
    }

    /// A fresh slot's first write (#171): the data, and zeros everywhere else
    /// in the slot, so what this volume never wrote reads as zero, not as the
    /// slot's previous tenant. The zeros go through the device's own zeroing
    /// (#173): a punched hole or `BLKZEROOUT`, not a megabyte written per
    /// extent, which made formatting a large blank about six times slower.
    /// Data and zeros are both covered by the next flush, and the slot's
    /// entry is published after it, as before.
    async fn write_fresh(&self, leg: Leg, off_in_slot: u64, buf: &[u8]) -> DriveResult<()> {
        let rc = crate::volume::read_cache::global();
        rc.forget(leg.slab_id, leg.slot_idx);
        let r = self.write_fresh_uncached(leg, off_in_slot, buf).await;
        rc.forget(leg.slab_id, leg.slot_idx);
        r
    }

    async fn write_fresh_uncached(
        &self,
        leg: Leg,
        off_in_slot: u64,
        buf: &[u8],
    ) -> DriveResult<()> {
        // A slot just taken: its entry is published by a flush (#409).
        let _ = FUA_WRITE.try_with(|f| f.needs_flush.store(true, Ordering::SeqCst));
        let (dev, phys) = self.leg_io(leg, 0).await?;
        let end = off_in_slot + buf.len() as u64;
        // `STORMBLOCK_ZERO_BY_WRITING=1`: zeros written, as before #173, for
        // measuring the difference.
        let by_writing = zero_by_writing();
        let zero = |at: u64, len: u64| {
            let dev = dev.clone();
            async move {
                if by_writing {
                    crate::drive::write_zeroes_by_writing(&*dev, at, len).await
                } else {
                    dev.write_zeroes(at, len).await
                }
            }
        };
        if off_in_slot > 0 {
            zero(phys, off_in_slot).await?;
        }
        let n = dev.write(phys + off_in_slot, buf).await?;
        if n != buf.len() {
            return Err(DriveError::Other(anyhow::anyhow!(
                "short write: {n} of {} bytes into slab {} slot {}",
                buf.len(),
                leg.slab_id.0,
                leg.slot_idx
            )));
        }
        if end < self.slot_size {
            zero(phys + end, self.slot_size - end).await?;
        }
        if let Some(slab) = self.registry.read().await.get(&leg.slab_id) {
            slab.confirm(leg.slot_idx);
        }
        Ok(())
    }

    /// The legs of a location that are worth trying, preferred one first:
    /// not on a failed slab, rotated by extent so mirrors share the reads.
    fn usable_legs(&self, loc: &ExtentLocation, vext: u64) -> Vec<Leg> {
        let mut legs: Vec<Leg> = loc.legs().filter(|l| !self.is_failed(l.slab_id)).collect();
        if legs.len() > 1 {
            let start = (vext % legs.len() as u64) as usize;
            legs.rotate_left(start);
        }
        legs
    }

    /// Read a range of an extent from whichever leg answers. `true`: a leg
    /// before it had a bad block, for the caller to heal once it has let the
    /// extent's fence go (#869).
    async fn read_extent(
        &self,
        vext: u64,
        loc: &ExtentLocation,
        off: u64,
        buf: &mut [u8],
        use_cache: bool,
    ) -> DriveResult<bool> {
        let mut last: Option<DriveError> = None;
        let mut heal = false;
        // Ordinary reads of sealed or shared extents use the slot cache;
        // integrity reads take the underlying leg (#828).
        let cache = use_cache && (self.is_sealed() || loc.ref_count > 1);
        for leg in self.usable_legs(loc, vext) {
            let r = if cache {
                self.read_leg_cached(leg, off, buf).await
            } else {
                self.read_leg_with_cache(leg, off, buf, use_cache).await
            };
            match r {
                Ok(()) => return Ok(heal),
                Err(e) => {
                    tracing::warn!(
                        vext, off, len = buf.len(), slab = %leg.slab_id,
                        slot = leg.slot_idx, error = %e,
                        "leg read failed"
                    );
                    if self.is_healable(&e) {
                        heal = true;
                    } else {
                        self.mark_failed(leg.slab_id, &e);
                    }
                    last = Some(e);
                }
            }
        }
        let policy = self.redundancy();
        if let Redundancy::Parity { data, .. } = policy.scheme {
            let stripe = vext / data as u64;
            let _s = self.shard(stripe).lock().await;
            let members = self
                .assemble_stripe_with_cache(stripe, data as usize, use_cache)
                .await?;
            let i = (vext % data as u64) as usize;
            let src = &members[i][off as usize..off as usize + buf.len()];
            buf.copy_from_slice(src);
            return Ok(false);
        }
        Err(last.unwrap_or_else(|| {
            DriveError::Other(anyhow::anyhow!(
                "extent {vext} of volume {} has no readable leg",
                self.id
            ))
        }))
    }

    /// Write a range to every usable leg. Succeeds if at least one leg took
    /// it; a leg that did not is marked failed so nothing reads it again.
    async fn write_legs(
        &self,
        vext: u64,
        loc: &ExtentLocation,
        off: u64,
        buf: &[u8],
    ) -> DriveResult<()> {
        let legs = self.usable_legs(loc, vext);
        if legs.is_empty() {
            return Err(DriveError::Other(anyhow::anyhow!(
                "extent {vext} of volume {} has no usable leg",
                self.id
            )));
        }
        let results =
            futures_util::future::join_all(legs.iter().map(|l| self.write_leg(*l, off, buf))).await;
        let mut ok = 0usize;
        let mut last: Option<DriveError> = None;
        for (leg, r) in legs.iter().zip(results) {
            match r {
                Ok(()) => ok += 1,
                Err(e) => {
                    self.mark_failed(leg.slab_id, &e);
                    last = Some(e);
                }
            }
        }
        if ok == 0 {
            return Err(last.unwrap());
        }
        Ok(())
    }

    /// Read a whole slot's worth of an extent, or `None` if no leg answers.
    async fn read_full(&self, vext: u64, loc: &ExtentLocation) -> Option<Vec<u8>> {
        self.read_full_with_cache(vext, loc, true).await
    }

    async fn read_full_with_cache(
        &self,
        vext: u64,
        loc: &ExtentLocation,
        use_cache: bool,
    ) -> Option<Vec<u8>> {
        let mut data = vec![0u8; self.slot_size as usize];
        for leg in self.usable_legs(loc, vext) {
            match self.read_leg_with_cache(leg, 0, &mut data, use_cache).await {
                Ok(()) => return Some(data),
                Err(e) => self.mark_failed(leg.slab_id, &e),
            }
        }
        None
    }

    // ── Unreplicated and mirrored write paths ──────────────────────────

    /// Allocate a new slot and write data (allocate-on-write path).
    async fn allocate_and_write(
        &self,
        vext_idx: u64,
        off_in_slot: u64,
        buf: &[u8],
        policy: &RedundancyPolicy,
    ) -> DriveResult<()> {
        if policy.is_none() {
            let (slab_id, slot_idx) = {
                let mut reg = self.registry.write().await;
                self.allocate_slot(&mut reg, vext_idx, 1).await?
            };
            let leg = Leg::new(slab_id, slot_idx);
            // The whole slot, zero-filled around the write (#171): what this
            // volume never wrote must read as zero, not as the slot's previous
            // tenant — a freed slot is discarded, and discard does not zero
            // on most SSDs and does nothing on an HDD.
            if let Err(e) = self.write_fresh(leg, off_in_slot, buf).await {
                self.give_back(&[leg]).await;
                return Err(e);
            }
            // Mapped once the data is there, so no reader sees the slot before
            // it holds this volume's bytes.
            {
                let mut gem = self.gem.write().await;
                gem.insert(self.id, vext_idx, ExtentLocation::new(slab_id, slot_idx));
            }
            // Mapped now, so the collector can see it is owned.
            self.registry.write().await.commit(slab_id, slot_idx);
            return Ok(());
        }

        // Mirrored: every leg gets the whole slot, zero-filled around the
        // write, so the legs are identical from the first byte and what was
        // never written reads as zero from any of them.
        let legs = {
            let mut reg = self.registry.write().await;
            self.allocate_legs(&mut reg, vext_idx, policy, 1).await?
        };
        let results = futures_util::future::join_all(
            legs.iter().map(|l| self.write_fresh(*l, off_in_slot, buf)),
        )
        .await;
        let mut good = Vec::new();
        let mut bad = Vec::new();
        for (leg, r) in legs.iter().zip(results) {
            match r {
                Ok(()) => good.push(*leg),
                Err(e) => {
                    self.mark_failed(leg.slab_id, &e);
                    bad.push(*leg);
                }
            }
        }
        if good.is_empty() {
            self.give_back(&legs).await;
            return Err(DriveError::Other(anyhow::anyhow!(
                "no leg of extent {vext_idx} could be written"
            )));
        }
        self.give_back(&bad).await;
        {
            let mut gem = self.gem.write().await;
            gem.insert(
                self.id,
                vext_idx,
                ExtentLocation::with_legs(good[0], good[1..].to_vec()),
            );
        }
        self.commit_legs(&good).await;
        Ok(())
    }

    /// Write into an extent this volume already owns exclusively.
    /// Whether any leg of this extent is on a quarantined slab: one being
    /// emptied — the appliance's per-boot clone a flow-over is moving off
    /// (#239), or a drive being drained.
    ///
    /// A write there must not land in place. The slab is on its way out, and
    /// for a flow-over it is a clone the next boot does not attach: it claims
    /// a fresh, pristine one and resumes from that. A write left in place is
    /// lost at the next boot, while the same node's copy-on-writes, which
    /// already land on the local disk, are kept — so a filesystem comes back
    /// with a directory that names an inode its inode table never got. The
    /// write goes through copy-on-write instead: the slot is copied onto a
    /// slab that is staying, with the write on top, and the old one is freed.
    /// It is also one less extent for the flow-over to move.
    async fn on_leaving_slab(&self, loc: &ExtentLocation) -> bool {
        if fence::relocate_off() {
            return false;
        }
        let reg = self.registry.read().await;
        loc.legs().any(|l| reg.is_quarantined(&l.slab_id))
    }

    async fn write_in_place(
        &self,
        vext_idx: u64,
        loc: &ExtentLocation,
        off_in_slot: u64,
        buf: &[u8],
    ) -> DriveResult<()> {
        self.write_legs(vext_idx, loc, off_in_slot, buf).await
    }

    /// Move one extent onto `dest`, taking nobody else's copy with it.
    ///
    /// `PlacementEngine::migrate_leg` relocates a slot and rewrites **every**
    /// map that named it, which is right for draining a failing drive and
    /// exactly wrong for tiering: demoting last month's image would drag the
    /// slots it shares with this month's onto the slow drive, and the current
    /// image with them.
    ///
    /// So this is copy-on-write with the same data. One path covers both cases,
    /// and the difference falls out of the reference count:
    ///
    /// * **shared** — the copy lands on `dest`, this volume points at it, and
    ///   the original stays where it is for whoever else still names it.
    /// * **exclusive** — the same copy, and dropping the last reference frees
    ///   the original. That is a move, and the fast tier gets the space back.
    ///
    /// Which is the whole demotion rule: the old image ends up on the slow
    /// tier, and what it no longer shares with the new one stops occupying the
    /// fast one.
    pub async fn relocate_extent(&self, vext_idx: u64, dest: SlabId) -> DriveResult<Relocated> {
        self.resident().await?;
        // Retiering may replace the only mapped leg of a sealed volume. Keep
        // the seal stable and copy the device's current bytes, never a cached
        // slot image that could predate a physical change.
        let _seal = self.snap_gate.read().await;
        let loc = {
            let gem = self.gem.read().await;
            gem.lookup(self.id, vext_idx)
        };
        let Some(loc) = loc else {
            return Ok(Relocated::Unmapped);
        };
        if loc.legs().all(|l| l.slab_id == dest) {
            return Ok(Relocated::AlreadyThere);
        }
        // A mirrored extent has a leg per domain and moving one of them is a
        // resync decision, not a tiering one. Refuse rather than quietly
        // relocate a single leg and leave the policy half-applied.
        if loc.legs().count() > 1 {
            return Err(DriveError::Other(anyhow::anyhow!(
                "extent {vext_idx} of volume {} has {} legs; tiering a replicated \
                 volume is a resync, not a copy",
                self.id,
                loc.legs().count()
            )));
        }

        let shared = loc.ref_count > 1;
        let data = self
            .read_full_with_cache(vext_idx, &loc, false)
            .await
            .ok_or_else(|| {
                DriveError::Other(anyhow::anyhow!(
                    "extent {vext_idx} of volume {} could not be read, so it is not \
                 going to be relocated",
                    self.id
                ))
            })?;

        // Allocate on the destination specifically — this is a placement
        // decision the caller has already made, not one to re-derive here.
        let new = {
            let mut reg = self.registry.write().await;
            let generation = loc.generation + 1;
            let slab = reg.get_mut(&dest).ok_or_else(|| {
                DriveError::Other(anyhow::anyhow!(
                    "destination slab {} is not attached",
                    dest.0
                ))
            })?;
            let slot = slab
                .allocate_deferred(self.id, vext_idx, generation)
                .await?;
            reg.reserve(dest, slot);
            Leg::new(dest, slot)
        };

        if let Err(e) = self.write_leg(new, 0, &data).await {
            self.give_back(&[new]).await;
            return Err(e);
        }

        {
            let mut gem = self.gem.write().await;
            let mut fresh = ExtentLocation::new(new.slab_id, new.slot_idx);
            fresh.generation = loc.generation + 1;
            gem.insert(self.id, vext_idx, fresh);
        }
        self.commit_legs(&[new]).await;

        // Let go of the original. Shared, it stays for the other holder;
        // exclusive, this was the last reference and the slot is freed.
        self.prefetch(loc.legs()).await;
        let (synced, fins) = {
            let mut reg = self.registry.write().await;
            self.release_held(&mut reg, loc.legs(), "relocate").await
        };
        self.finish_frees(fins).await;
        self.sync_refs(&synced).await;

        Ok(if shared {
            Relocated::Copied
        } else {
            Relocated::Moved
        })
    }

    /// COW: copy old slot data to new slot(s), write new data, update GEM,
    /// dec_ref old.
    async fn cow_write(
        &self,
        vext_idx: u64,
        off_in_slot: u64,
        buf: &[u8],
        old_loc: &ExtentLocation,
        policy: &RedundancyPolicy,
    ) -> DriveResult<()> {
        // Read old slot data. A short copy here is silent data loss: the
        // tail of the slot the clone inherited would read back as whatever
        // the new slot already held. Refusing the write keeps the old
        // mapping, which still has the data.
        let mut data = self.read_full(vext_idx, old_loc).await.ok_or_else(|| {
            DriveError::Other(anyhow::anyhow!(
                "copy-on-write could not read extent {vext_idx} from any leg"
            ))
        })?;
        data[off_in_slot as usize..off_in_slot as usize + buf.len()].copy_from_slice(buf);

        // Allocate new slot(s)
        let generation = old_loc.generation + 1;
        let legs = {
            let mut reg = self.registry.write().await;
            if policy.is_none() {
                let (s, i) = self.allocate_slot(&mut reg, vext_idx, generation).await?;
                vec![Leg::new(s, i)]
            } else {
                self.allocate_legs(&mut reg, vext_idx, policy, generation)
                    .await?
            }
        };

        // Write old data with the new overlaid.
        //
        // Failing here leaves the slot allocated but never mapped — a genuine
        // orphan. Drop the reservation on the way out so the collector is
        // free to reclaim it, rather than pinning it for the process lifetime.
        let results =
            futures_util::future::join_all(legs.iter().map(|l| self.write_leg(*l, 0, &data))).await;
        let mut good = Vec::new();
        let mut bad = Vec::new();
        for (leg, r) in legs.iter().zip(results) {
            match r {
                Ok(()) => good.push(*leg),
                Err(e) => {
                    if !policy.is_none() {
                        self.mark_failed(leg.slab_id, &e);
                    }
                    bad.push((*leg, e));
                }
            }
        }
        if good.is_empty() {
            self.give_back(&legs).await;
            return Err(bad.into_iter().next().unwrap().1);
        }
        let bad: Vec<Leg> = bad.into_iter().map(|(l, _)| l).collect();
        self.give_back(&bad).await;

        // Update GEM
        {
            let mut gem = self.gem.write().await;
            let mut loc = ExtentLocation::with_legs(good[0], good[1..].to_vec());
            loc.generation = old_loc.generation + 1;
            gem.insert(self.id, vext_idx, loc);
        }

        // Dec ref on old slot(s)
        self.prefetch(old_loc.legs()).await;
        let (synced, fins) = {
            let mut reg = self.registry.write().await;
            // The new slots are mapped now, so they no longer need protecting.
            for l in &good {
                reg.commit(l.slab_id, l.slot_idx);
            }
            self.release_held(&mut reg, old_loc.legs(), "copy-on-write")
                .await
        };
        self.finish_frees(fins).await;
        self.sync_refs(&synced).await;

        Ok(())
    }

    /// After slots' share counts moved on disk, make the owning maps agree —
    /// so a source whose last clone diverged writes in place again rather
    /// than copying for nobody. Takes the GEM lock; the caller must not hold
    /// the registry.
    /// Read the slot table pages of `legs` into their slabs' caches, with
    /// no lock held (#155): the share-count change that follows, under the
    /// registry lock, then finds them there instead of reading the device
    /// while every volume's I/O waits (#269).
    async fn prefetch(&self, legs: impl IntoIterator<Item = Leg>) {
        let mut by_slab: HashMap<SlabId, Vec<u64>> = HashMap::new();
        for l in legs {
            by_slab.entry(l.slab_id).or_default().push(l.slot_idx);
        }
        let tables: Vec<_> = {
            let reg = self.registry.read().await;
            by_slab
                .into_iter()
                .filter_map(|(s, idx)| reg.get(&s).map(|slab| (slab.table(), idx)))
                .collect()
        };
        for (t, idx) in tables {
            t.prefetch(idx).await;
        }
    }

    /// Let each of `legs` go by one share with the registry held, writing
    /// and discarding nothing (#793): the counts and states change in
    /// memory, and what the device must be told comes back as finishers for
    /// [`finish_frees`](Self::finish_frees) once the registry is let go.
    /// pvetest3 (2026-12-04): a copy-on-write's last share freed its slot
    /// with a table write and a DISCARD under the registry's write lock, and
    /// every volume's I/O, fsck, list and health waited on it 2.6 s. The
    /// shares and owners after are returned for [`sync_refs`](Self::sync_refs).
    async fn release_held(
        &self,
        reg: &mut SlabRegistry,
        legs: impl IntoIterator<Item = Leg>,
        what: &str,
    ) -> (
        Vec<(Leg, u32, Option<(VolumeId, u64)>)>,
        Vec<crate::drive::slab::FreeFinisher>,
    ) {
        let mut synced = Vec::new();
        let mut fins = Vec::new();
        for leg in legs {
            let Some(slab) = reg.get_mut(&leg.slab_id) else {
                continue;
            };
            match slab.dec_ref_batch_deferred(&[leg.slot_idx], None).await {
                Ok((out, fin)) => {
                    if !fin.is_empty() {
                        fins.push(fin);
                    }
                    if out.rejected.is_empty() {
                        synced.push((
                            leg,
                            slab.shares(leg.slot_idx).await,
                            slab.owner(leg.slot_idx).await,
                        ));
                    } else {
                        tracing::warn!(volume = %self.id, slot = leg.slot_idx, "{what} could not release the extent: {:?}", out.rejected);
                    }
                }
                Err(e) => {
                    tracing::warn!(volume = %self.id, slot = leg.slot_idx, "{what} could not release the extent: {e}")
                }
            }
        }
        (synced, fins)
    }

    /// What [`release_held`](Self::release_held) left for the device, with
    /// no lock held: the freed entries written, the slots discarded and
    /// made reusable. A failed write keeps them out of every free map until
    /// the next start recounts.
    async fn finish_frees(&self, fins: Vec<crate::drive::slab::FreeFinisher>) {
        for fin in fins {
            let slab = fin.slab();
            if let Err(e) = fin.finish().await {
                tracing::warn!(volume = %self.id, slab = %slab, "freed slots not written: {e}; they are reused after the next start's recount");
            }
        }
    }

    async fn sync_refs(&self, counts: &[(Leg, u32, Option<(VolumeId, u64)>)]) {
        if counts.is_empty() {
            return;
        }
        let mut gem = self.gem.write().await;
        for (leg, count, owner) in counts {
            if *count == 0 {
                continue;
            }
            // The owner the slot table records (#155); its map is updated
            // only while it still names this leg.
            if let Some((vol, tagged)) = owner {
                gem.set_owner_ref(*vol, *tagged, *leg, *count);
            }
        }
    }

    /// Unmap an extent and release every slot it referenced. For a parity
    /// volume the stripe's parity is updated first. Caller holds whatever
    /// lock makes the mapping stable.
    async fn release_extent(&self, vext_idx: u64) -> DriveResult<()> {
        let policy = self.redundancy();
        if let Redundancy::Parity { data, parity } = policy.scheme {
            return self
                .release_parity_member(vext_idx, data as usize, parity, &policy)
                .await;
        }
        let (loc, _held) = self.fenced_lookup(vext_idx).await;
        let Some(loc) = loc else { return Ok(()) };
        {
            let mut gem = self.gem.write().await;
            gem.remove(self.id, vext_idx);
        }
        self.prefetch(loc.legs()).await;
        // The mapping is already gone, so a failure here strands the slot
        // with no owner: release_held says so.
        let (_, fins) = {
            let mut reg = self.registry.write().await;
            self.release_held(&mut reg, loc.legs(), "discard").await
        };
        self.finish_frees(fins).await;
        Ok(())
    }

    // ── Parity volumes ─────────────────────────────────────────────────

    /// Domains of every slot the stripe already uses (data members and
    /// parity legs) plus the volume's failed slabs.
    async fn stripe_domains(
        &self,
        stripe: u64,
        width: usize,
        except: Option<u64>,
    ) -> Vec<FailureDomain> {
        let gem = self.gem.read().await;
        let reg = self.registry.read().await;
        // Only the members that are still there hold a domain: the one being
        // replaced is where its replacement may well belong (in a stripe as
        // wide as the domains, the only place it can go).
        let live = |leg: &Leg| reg.get(&leg.slab_id).is_some() && !self.is_failed(leg.slab_id);
        let mut taken = Vec::new();
        for vext in stripe * width as u64..(stripe + 1) * width as u64 {
            if Some(vext) == except {
                continue;
            }
            if let Some(loc) = gem.lookup(self.id, vext) {
                for leg in loc.legs().filter(|l| live(l)) {
                    taken.push(reg.domain_of(&leg.slab_id));
                }
            }
        }
        if let Some(g) = gem.lookup_parity(self.id, stripe) {
            for leg in g.legs.iter().filter(|l| live(l)) {
                taken.push(reg.domain_of(&leg.slab_id));
            }
        }
        taken
    }

    /// Every member of a stripe as a full slot, reconstructing what cannot
    /// be read. Unallocated members are zeros.
    async fn assemble_stripe(&self, stripe: u64, width: usize) -> DriveResult<Vec<Vec<u8>>> {
        self.assemble_stripe_with_cache(stripe, width, true).await
    }

    async fn assemble_stripe_with_cache(
        &self,
        stripe: u64,
        width: usize,
        use_cache: bool,
    ) -> DriveResult<Vec<Vec<u8>>> {
        let (locs, group) = {
            let gem = self.gem.read().await;
            let locs: Vec<Option<ExtentLocation>> = (stripe * width as u64
                ..(stripe + 1) * width as u64)
                .map(|v| gem.lookup(self.id, v))
                .collect();
            (locs, gem.lookup_parity(self.id, stripe).cloned())
        };
        let mut members: Vec<Option<Vec<u8>>> = Vec::with_capacity(width);
        let mut healed = false;
        for (i, loc) in locs.iter().enumerate() {
            let Some(loc) = loc else {
                members.push(Some(vec![0u8; self.slot_size as usize]));
                continue;
            };
            let mut got = None;
            for leg in self.usable_legs(loc, stripe * width as u64 + i as u64) {
                let mut data = vec![0u8; self.slot_size as usize];
                let mut r = self.read_leg_with_cache(leg, 0, &mut data, use_cache).await;
                if r.as_ref().is_err_and(|e| self.is_healable(e)) {
                    // A bad block, put right from the rest of the stripe
                    // (#869): every caller holds its lock and its fence.
                    if !healed {
                        self.heal_stripe_locked(stripe, width).await;
                        healed = true;
                    }
                    if self.is_failed(leg.slab_id) {
                        continue;
                    }
                    r = self.read_leg_with_cache(leg, 0, &mut data, false).await;
                }
                match r {
                    Ok(()) => {
                        got = Some(data);
                        break;
                    }
                    // Still bad: the parity does not give back what its
                    // checksum says, so it is not to be believed here either.
                    Err(e @ DriveError::Checksum { .. }) => return Err(e),
                    Err(e) => self.mark_failed(leg.slab_id, &e),
                }
            }
            members.push(got);
        }
        if members.iter().all(|m| m.is_some()) {
            return Ok(members.into_iter().map(|m| m.unwrap()).collect());
        }
        // Every leg that reads, by its index: P, Q, or a Cauchy row (#159).
        let mut legs: Vec<Option<Vec<u8>>> = Vec::new();
        if let Some(g) = &group {
            for leg in g.legs.iter() {
                if self.is_failed(leg.slab_id) {
                    legs.push(None);
                    continue;
                }
                let mut buf = vec![0u8; self.slot_size as usize];
                match self.read_leg_with_cache(*leg, 0, &mut buf, use_cache).await {
                    Ok(()) => legs.push(Some(buf)),
                    Err(e) => {
                        self.mark_failed(leg.slab_id, &e);
                        legs.push(None);
                    }
                }
            }
        }
        let refs: Vec<Option<&[u8]>> = legs.iter().map(|l| l.as_deref()).collect();
        let parity = group.as_ref().map(|g| g.legs.len() as u8).unwrap_or(1);
        stripe::reconstruct_legs(&mut members, &refs, parity, self.slot_size as usize).map_err(
            |e| {
                DriveError::Other(anyhow::anyhow!(
                    "stripe {stripe} of volume {} is unrecoverable: {e}",
                    self.id
                ))
            },
        )?;
        Ok(members.into_iter().map(|m| m.unwrap()).collect())
    }

    /// Write the parity legs of a stripe from scratch, to `legs`.
    async fn write_parity_full(
        &self,
        members: &[Vec<u8>],
        parity: u8,
        legs: &[Leg],
    ) -> DriveResult<()> {
        let refs: Vec<Option<&[u8]>> = members.iter().map(|m| Some(m.as_slice())).collect();
        let bufs = stripe::compute_parity(&refs, self.slot_size as usize, parity);
        for (leg, buf) in legs.iter().zip(bufs.iter()) {
            self.write_leg(*leg, 0, buf).await?;
        }
        Ok(())
    }

    /// Give a stripe a parity group of its own: allocate legs apart from the
    /// members, compute from the current members, record it. Replaces (and
    /// releases) a shared group.
    async fn cow_parity_group(
        &self,
        stripe: u64,
        width: usize,
        parity: u8,
        policy: &RedundancyPolicy,
        old: Option<&ParityGroup>,
        members: &[Vec<u8>],
    ) -> DriveResult<()> {
        let taken = self.stripe_domains(stripe, width, None).await;
        let generation = old.map(|o| o.generation + 1).unwrap_or(1);
        let mut legs = Vec::with_capacity(parity as usize);
        {
            let mut reg = self.registry.write().await;
            let mut taken = taken;
            for i in 0..parity {
                match self
                    .allocate_apart(
                        &mut reg,
                        parity_vext(i, stripe),
                        &taken,
                        &policy.spread,
                        generation,
                    )
                    .await
                {
                    Ok(leg) => {
                        taken.push(reg.domain_of(&leg.slab_id));
                        legs.push(leg);
                    }
                    Err(e) => {
                        for l in &legs {
                            if let Some(s) = reg.get_mut(&l.slab_id) {
                                let _ = s.free(l.slot_idx).await;
                            }
                            reg.commit(l.slab_id, l.slot_idx);
                        }
                        return Err(DriveError::Other(anyhow::anyhow!(
                            "cannot place parity for stripe {stripe} apart from its members: {e}"
                        )));
                    }
                }
            }
        }
        if let Err(e) = self.write_parity_full(members, parity, &legs).await {
            self.give_back(&legs).await;
            return Err(e);
        }
        {
            let mut gem = self.gem.write().await;
            let mut g = ParityGroup::new(legs.clone(), width as u8);
            g.generation = generation;
            gem.insert_parity(self.id, stripe, g);
        }
        let (synced, fins) = {
            let mut reg = self.registry.write().await;
            for l in &legs {
                reg.commit(l.slab_id, l.slot_idx);
            }
            match old {
                Some(old) => {
                    self.release_held(&mut reg, old.legs.iter().copied(), "shared parity")
                        .await
                }
                None => (Vec::new(), Vec::new()),
            }
        };
        self.finish_frees(fins).await;
        self.sync_refs(&synced).await;
        Ok(())
    }

    /// Fold a member's change into the stripe's parity in place.
    async fn update_parity(
        &self,
        group: &ParityGroup,
        member_idx: usize,
        off: u64,
        delta: &[u8],
    ) -> DriveResult<bool> {
        let mut wrote = 0usize;
        let mut skipped = false;
        let parity = group.legs.len() as u8;
        for (i, leg) in group.legs.iter().enumerate() {
            if self.is_failed(leg.slab_id) {
                continue;
            }
            let mut cur = vec![0u8; delta.len()];
            let r = async {
                self.read_leg(*leg, off, &mut cur).await?;
                // P, Q, or the leg's Cauchy row (#159).
                stripe::apply_delta_leg(&mut cur, parity, i, member_idx, delta);
                self.write_leg(*leg, off, &cur).await
            }
            .await;
            match r {
                Ok(()) => wrote += 1,
                // Some of its blocks are bad (#869). The rest must follow the
                // data, or they would be wrong with a good checksum; the bad
                // ones stay bad, and are computed again.
                Err(DriveError::Checksum { .. }) => {
                    match self.update_parity_by_block(*leg, parity, i, member_idx, off, delta).await {
                        Ok(()) => {
                            wrote += 1;
                            skipped = true;
                        }
                        Err(e) => self.mark_failed(leg.slab_id, &e),
                    }
                }
                Err(e) => self.mark_failed(leg.slab_id, &e),
            }
        }
        if wrote == 0 && !group.legs.is_empty() {
            tracing::warn!(volume = %self.id, "stripe parity could not be updated on any leg — stripe is unprotected until resync");
        }
        Ok(skipped)
    }

    /// [`update_parity`](Self::update_parity) of one leg, a block at a time,
    /// passing over the blocks whose checksum does not match.
    async fn update_parity_by_block(
        &self,
        leg: Leg,
        parity: u8,
        leg_idx: usize,
        member_idx: usize,
        off: u64,
        delta: &[u8],
    ) -> DriveResult<()> {
        const BLOCK: u64 = crate::drive::sums::BLOCK;
        let end = off + delta.len() as u64;
        let mut at = off;
        while at < end {
            let next = ((at / BLOCK + 1) * BLOCK).min(end);
            let part = &delta[(at - off) as usize..(next - off) as usize];
            let mut cur = vec![0u8; part.len()];
            match self.read_leg_with_cache(leg, at, &mut cur, false).await {
                Ok(()) => {
                    stripe::apply_delta_leg(&mut cur, parity, leg_idx, member_idx, part);
                    self.write_leg(leg, at, &cur).await?;
                }
                Err(DriveError::Checksum { .. }) => {}
                Err(e) => return Err(e),
            }
            at = next;
        }
        Ok(())
    }

    /// Mark `stripe` dirty in the stripe log before its data or parity
    /// changes (#708, finding 07322d3af07a). A mark that cannot be made
    /// durable is an I/O error, and nothing of the stripe is touched.
    fn mark_stripe(&self, stripe: u64) -> DriveResult<()> {
        self.stripe_log.read().unwrap().mark(stripe).map_err(|e| {
            tracing::warn!(volume = %self.id, stripe, "dirty-stripe log could not be written: {e}; the stripe is not written");
            DriveError::Io(std::io::Error::new(e.kind(), format!("stripe {stripe}: its dirty mark could not be made durable: {e}")))
        })
    }

    /// The whole write path of a parity volume for one extent range, under
    /// the stripe lock.
    async fn write_parity_member(
        &self,
        vext: u64,
        off: u64,
        buf: &[u8],
        data: u8,
        parity: u8,
        policy: &RedundancyPolicy,
    ) -> DriveResult<()> {
        let width = data as usize;
        let stripe = vext / data as u64;
        let member_idx = (vext % data as u64) as usize;
        let _s = self.shard(stripe).lock().await;
        // Every slot of the stripe fenced for the whole read-modify-write
        // (#240): a drain moving a member or a parity leg waits for it.
        let _f = self.fenced_stripe(stripe, width).await;

        // The write hole, bounded: say which stripe is mid-write before it
        // is, so a restart verifies this one and not the whole volume. No
        // durable mark, no write (#708): a stripe changed with no mark could
        // be left half-written by a power cut and trusted by the recovery.
        self.mark_stripe(stripe)?;

        let (loc, group) = {
            let gem = self.gem.read().await;
            (
                gem.lookup(self.id, vext),
                gem.lookup_parity(self.id, stripe).cloned(),
            )
        };

        // 1. The data member: old content over the written range, new slot
        //    when unmapped, shared, or unreadable in place.
        let range = off as usize..off as usize + buf.len();
        let (old_range, new_loc): (Vec<u8>, Option<ExtentLocation>) = match &loc {
            None => (vec![0u8; buf.len()], None),
            Some(l) if l.ref_count == 1 => {
                let mut old = vec![0u8; buf.len()];
                let leg = self.usable_legs(l, vext).into_iter().next();
                let read_ok = match leg {
                    Some(leg) => {
                        let mut r = self.read_leg(leg, off, &mut old).await;
                        if r.as_ref().is_err_and(|e| self.is_healable(e)) {
                            self.heal_stripe_locked(stripe, width).await;
                            if !self.is_failed(leg.slab_id) {
                                r = self.read_leg_with_cache(leg, off, &mut old, false).await;
                            }
                        }
                        match r {
                            Ok(()) => true,
                            Err(e) => {
                                self.mark_failed(leg.slab_id, &e);
                                false
                            }
                        }
                    }
                    None => false,
                };
                if read_ok {
                    (old, None)
                } else {
                    // Rebuild the member on the way through: reconstruct the
                    // full old slot, then write it whole to a fresh leg.
                    let members = self.assemble_stripe(stripe, width).await?;
                    let full = members[member_idx].clone();
                    let old = full[range.clone()].to_vec();
                    (
                        old,
                        Some(
                            self.replace_member_slot(
                                vext,
                                stripe,
                                width,
                                policy,
                                l,
                                full,
                                Some((off, buf)),
                            )
                            .await?,
                        ),
                    )
                }
            }
            Some(l) => {
                // Shared with a clone: copy on write.
                let mut full = self.read_full(vext, l).await;
                if full.is_none() {
                    let members = self.assemble_stripe(stripe, width).await?;
                    full = Some(members[member_idx].clone());
                }
                let full = full.unwrap();
                let old = full[range.clone()].to_vec();
                (
                    old,
                    Some(
                        self.replace_member_slot(
                            vext,
                            stripe,
                            width,
                            policy,
                            l,
                            full,
                            Some((off, buf)),
                        )
                        .await?,
                    ),
                )
            }
        };

        match (&loc, &new_loc) {
            (Some(l), None) => self.write_legs(vext, l, off, buf).await?,
            (None, None) => {
                // First write: a fresh slot, zero-filled around the data.
                let taken = self.stripe_domains(stripe, width, Some(vext)).await;
                let leg = {
                    let mut reg = self.registry.write().await;
                    self.allocate_apart(&mut reg, vext, &taken, &policy.spread, 1).await.map_err(|e| {
                        DriveError::Other(anyhow::anyhow!(
                            "cannot place member {member_idx} of stripe {stripe} apart from the stripe: {e}"
                        ))
                    })?
                };
                if let Err(e) = self.write_fresh(leg, range.start as u64, buf).await {
                    self.give_back(&[leg]).await;
                    return Err(e);
                }
                {
                    let mut gem = self.gem.write().await;
                    gem.insert(
                        self.id,
                        vext,
                        ExtentLocation::new(leg.slab_id, leg.slot_idx),
                    );
                }
                self.commit_legs(&[leg]).await;
            }
            _ => {} // replace_member_slot already wrote the data
        }

        // 2. The parity: a delta into a group this volume owns, or a fresh
        //    group when there is none or it is shared.
        let mut delta = old_range;
        stripe::xor_into(&mut delta, buf);
        match group {
            Some(g) if g.ref_count == 1 => {
                if self.update_parity(&g, member_idx, off, &delta).await? {
                    self.heal_stripe_locked(stripe, width).await;
                }
                Ok(())
            }
            other => {
                let members = self.assemble_stripe(stripe, width).await?;
                self.cow_parity_group(stripe, width, parity, policy, other.as_ref(), &members)
                    .await
            }
        }
    }

    /// Put a member's full content into a fresh slot apart from the stripe,
    /// optionally with a range overlaid, and point the map at it (replacing
    /// the old location, whose slots are released).
    #[allow(clippy::too_many_arguments)]
    async fn replace_member_slot(
        &self,
        vext: u64,
        stripe: u64,
        width: usize,
        policy: &RedundancyPolicy,
        old: &ExtentLocation,
        mut full: Vec<u8>,
        overlay: Option<(u64, &[u8])>,
    ) -> DriveResult<ExtentLocation> {
        if let Some((off, buf)) = overlay {
            full[off as usize..off as usize + buf.len()].copy_from_slice(buf);
        }
        let taken = self.stripe_domains(stripe, width, Some(vext)).await;
        let leg = {
            let mut reg = self.registry.write().await;
            self.allocate_apart(&mut reg, vext, &taken, &policy.spread, old.generation + 1)
                .await?
        };
        if let Err(e) = self.write_leg(leg, 0, &full).await {
            self.give_back(&[leg]).await;
            return Err(e);
        }
        let mut loc = ExtentLocation::new(leg.slab_id, leg.slot_idx);
        loc.generation = old.generation + 1;
        {
            let mut gem = self.gem.write().await;
            gem.insert(self.id, vext, loc.clone());
        }
        self.prefetch(old.legs()).await;
        let (synced, fins) = {
            let mut reg = self.registry.write().await;
            reg.commit(leg.slab_id, leg.slot_idx);
            self.release_held(&mut reg, old.legs(), "replaced member")
                .await
        };
        self.finish_frees(fins).await;
        self.sync_refs(&synced).await;
        Ok(loc)
    }

    /// Unmap one member of a parity volume, keeping the stripe's parity true.
    async fn release_parity_member(
        &self,
        vext: u64,
        width: usize,
        parity: u8,
        policy: &RedundancyPolicy,
    ) -> DriveResult<()> {
        let stripe = vext / width as u64;
        let member_idx = (vext % width as u64) as usize;
        let _s = self.shard(stripe).lock().await;
        let _f = self.fenced_stripe(stripe, width).await;
        let (loc, group) = {
            let gem = self.gem.read().await;
            (
                gem.lookup(self.id, vext),
                gem.lookup_parity(self.id, stripe).cloned(),
            )
        };
        let Some(loc) = loc else { return Ok(()) };
        // Its parity changes below: marked first, as a write's is (#708).
        self.mark_stripe(stripe)?;

        // The member's content is the delta back to zero.
        let members = self.assemble_stripe(stripe, width).await?;
        let old = members[member_idx].clone();

        {
            let mut gem = self.gem.write().await;
            gem.remove(self.id, vext);
        }
        self.prefetch(loc.legs()).await;
        let (_, fins) = {
            let mut reg = self.registry.write().await;
            self.release_held(&mut reg, loc.legs(), "discard").await
        };
        self.finish_frees(fins).await;

        let any_left = {
            let gem = self.gem.read().await;
            (stripe * width as u64..(stripe + 1) * width as u64)
                .any(|v| gem.lookup(self.id, v).is_some())
        };
        match group {
            None => Ok(()),
            Some(g) if !any_left => {
                {
                    let mut gem = self.gem.write().await;
                    gem.remove_parity(self.id, stripe);
                }
                let (_, fins) = {
                    let mut reg = self.registry.write().await;
                    self.release_held(&mut reg, g.legs.iter().copied(), "an empty stripe's parity")
                        .await
                };
                self.finish_frees(fins).await;
                Ok(())
            }
            // A bad parity block passed over stays bad by its checksum, and is
            // computed again when it is next read (#869).
            Some(g) if g.ref_count == 1 => self.update_parity(&g, member_idx, 0, &old).await.map(|_| ()),
            Some(g) => {
                let mut members = members;
                members[member_idx] = vec![0u8; self.slot_size as usize];
                self.cow_parity_group(stripe, width, parity, policy, Some(&g), &members)
                    .await
            }
        }
    }

    // ── Health and resync ──────────────────────────────────────────────

    /// What the policy asks for versus what is on trusted slabs.
    pub async fn health(&self) -> VolumeHealth {
        // A map out of memory has not changed since it left: what it said
        // then holds while every slab it is on is still here and trusted
        // (#158). A listing asks this of every volume.
        {
            let gem = self.gem.read().await;
            if let Some(c) = gem.cold(&self.id) {
                let reg = self.registry.read().await;
                if c.slabs
                    .iter()
                    .all(|s| reg.get(s).is_some() && !self.is_failed(*s))
                {
                    let cached = self
                        .last_health
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .clone();
                    if let Some(h) = cached.filter(|h| h.failed_slabs == self.failed_slabs()) {
                        return h;
                    }
                }
            }
        }
        let h = self.health_resident().await;
        *self.last_health.lock().unwrap_or_else(|e| e.into_inner()) = Some(h.clone());
        h
    }

    async fn health_resident(&self) -> VolumeHealth {
        if let Err(e) = self.resident().await {
            tracing::error!("{e}");
        }
        let policy = self.redundancy();
        let map = {
            let gem = self.gem.read().await;
            gem.get_volume_map(&self.id).cloned()
        };
        let slab_ids: std::collections::HashSet<_> = map
            .as_ref()
            .map(|m| m.all_legs().map(|leg| leg.slab_id).collect())
            .unwrap_or_default();
        let present_slabs: std::collections::HashSet<_> = {
            let reg = self.registry.read().await;
            slab_ids
                .into_iter()
                .filter(|id| reg.get(id).is_some() && !self.is_failed(*id))
                .collect()
        };
        let present = |leg: &Leg| present_slabs.contains(&leg.slab_id);
        let mut h = VolumeHealth {
            state: HealthState::Healthy,
            redundancy: policy.spelling(),
            extents: 0,
            legs_expected: 0,
            legs_missing: 0,
            unreadable: 0,
            failed_slabs: self.failed_slabs(),
            margin: 0,
        };
        let Some(map) = map.as_ref() else { return h };
        h.extents = map.extents.len();
        match policy.scheme {
            Redundancy::Parity { data, parity } => {
                let mut margin = parity as usize;
                let mut stripes: HashMap<u64, usize> = HashMap::new();
                for (vext, loc) in &map.extents {
                    h.legs_expected += 1;
                    if !loc.legs().any(|l| present(&l)) {
                        h.legs_missing += 1;
                        *stripes.entry(vext / data as u64).or_default() += 1;
                    }
                }
                for (stripe, g) in &map.parity {
                    h.legs_expected += parity as usize;
                    let missing_parity = parity as usize
                        - g.legs
                            .iter()
                            .filter(|l| present(l))
                            .count()
                            .min(parity as usize);
                    h.legs_missing += missing_parity;
                    let missing_data = stripes.get(stripe).copied().unwrap_or(0);
                    if missing_data > parity as usize - missing_parity {
                        h.unreadable += 1;
                    }
                    margin =
                        margin.min((parity as usize).saturating_sub(missing_parity + missing_data));
                }
                // Stripes with missing data and no group at all.
                for (stripe, missing_data) in &stripes {
                    if !map.parity.contains_key(stripe) && *missing_data > 0 {
                        h.unreadable += 1;
                    }
                }
                // A stripe with no group has no parity to lose.
                if map
                    .extents
                    .keys()
                    .any(|v| !map.parity.contains_key(&(v / data as u64)))
                {
                    margin = 0;
                }
                h.margin = margin;
            }
            _ => {
                let copies = policy.scheme.copies();
                let mut margin = copies.saturating_sub(1);
                for loc in map.extents.values() {
                    h.legs_expected += copies;
                    let ok = loc.legs().filter(|l| present(l)).count();
                    margin = margin.min(ok.saturating_sub(1));
                    if ok == 0 {
                        h.unreadable += 1;
                    }
                    h.legs_missing += copies.saturating_sub(ok);
                }
                h.margin = margin;
            }
        }
        h.state = if h.unreadable > 0 {
            HealthState::Failed
        } else if h.legs_missing > 0 {
            HealthState::Degraded
        } else {
            HealthState::Healthy
        };
        h
    }

    /// Rebuild every leg that is missing or on a failed slab onto a fresh
    /// domain, bring the leg count to what the policy asks, and clear the
    /// failed set of slabs nothing references any more. `verify` also
    /// recomputes and rewrites every stripe's parity.
    ///
    /// The slots rebuilt legs replace are freed at the end: callers that
    /// persist the map in between use [`Self::resync_with`] and free them
    /// after the map is durable.
    pub async fn resync(&self, verify: bool) -> ResyncReport {
        if let Err(e) = self.resident().await {
            tracing::error!("{e}");
        }
        let mut report = self
            .resync_with(&ResyncOptions {
                verify,
                ..Default::default()
            })
            .await;
        let owed = std::mem::take(&mut report.owed);
        self.release_slots(&owed).await;
        report
    }

    /// Free slots this volume no longer names — the owed half of a resync,
    /// once the map that stopped naming them is durable.
    pub async fn release_slots(&self, legs: &[Leg]) {
        if let Err(e) = self.resident().await {
            tracing::error!("{e}");
        }
        if legs.is_empty() {
            return;
        }
        let mut reg = self.registry.write().await;
        for l in legs {
            if let Some(s) = reg.get_mut(&l.slab_id) {
                let _ = s.free(l.slot_idx).await;
            }
        }
    }

    /// [`Self::resync`] with the knobs a background rebuild needs (#146):
    /// several extents at once, a throttle shared with other rebuilds, a
    /// cancel flag, and a checkpoint that is handed the replaced slots as
    /// they pile up. What is left owed at the end is in `report.owed`.
    ///
    /// Every rebuilt leg of an extent nobody else shares is published under
    /// that extent's lock, so a write can never land between the copy and
    /// the publish and leave the new leg stale. A shared extent is never
    /// written in place, so its legs are published together at the end, in
    /// one sweep of every map that names them.
    pub async fn resync_with(&self, opts: &ResyncOptions) -> ResyncReport {
        if let Some(why) = self.refused() {
            return ResyncReport {
                errors: vec![why.to_string()],
                ..Default::default()
            };
        }
        if let Err(e) = self.resident().await {
            tracing::error!("{e}");
        }
        // A rebuilt leg is rewritten in every map that names it (a golden's
        // clones): every map in memory while it runs (#158).
        let _pin = match super::gem::pin_resident(&self.gem).await {
            Ok(p) => Some(p),
            Err(e) => {
                tracing::error!(
                    "volume {}: loading extent maps for a resync: {e}",
                    self.id.0
                );
                None
            }
        };
        let policy = self.redundancy();
        let mut report = ResyncReport::default();
        match policy.scheme {
            Redundancy::Parity { data, parity } => {
                self.resync_parity(&policy, data as usize, parity, opts, &mut report)
                    .await
            }
            _ => self.resync_mirror(&policy, opts, &mut report).await,
        }

        // A failed slab that no longer carries anything of ours is forgiven.
        let still_used: HashSet<SlabId> = {
            let gem = self.gem.read().await;
            gem.get_volume_map(&self.id)
                .map(|m| m.all_legs().map(|l| l.slab_id).collect())
                .unwrap_or_default()
        };
        let mut failed = self.failed.write().unwrap();
        let cleared: Vec<SlabId> = failed
            .iter()
            .filter(|s| !still_used.contains(s))
            .copied()
            .collect();
        for s in &cleared {
            failed.remove(s);
        }
        report.slabs_cleared = cleared;
        report
    }

    fn cancelled(opts: &ResyncOptions) -> bool {
        opts.cancel
            .as_ref()
            .map(|c| c.load(Ordering::Relaxed))
            .unwrap_or(false)
    }

    /// Fold one unit's outcome into the report, handing owed slots to the
    /// checkpoint once enough have piled up.
    async fn absorb(
        &self,
        report: &mut ResyncReport,
        deferred: &mut Vec<Deferred>,
        out: UnitOutcome,
        opts: &ResyncOptions,
    ) {
        report.legs_rebuilt += out.rebuilt;
        report.legs_added += out.added;
        report.legs_dropped += out.dropped;
        report.parity_verified += out.verified;
        report.unrecoverable += out.unrecoverable;
        report.bytes_copied += out.bytes;
        if report.errors.len() < 64 {
            report.errors.extend(out.errors);
        }
        report.owed.extend(out.owed);
        deferred.extend(out.deferred);
        if let Some(cp) = &opts.checkpoint {
            if report.owed.len() >= opts.checkpoint_every.max(1) {
                cp(std::mem::take(&mut report.owed)).await;
            }
        }
    }

    /// Slabs attached right now, read once rather than per extent.
    async fn attached_slabs(&self) -> HashSet<SlabId> {
        self.registry
            .read()
            .await
            .iter()
            .map(|(id, _)| *id)
            .collect()
    }

    async fn resync_mirror(
        &self,
        policy: &RedundancyPolicy,
        opts: &ResyncOptions,
        report: &mut ResyncReport,
    ) {
        use futures_util::stream::StreamExt;
        let copies = policy.scheme.copies();
        // Only the extents that need something: a leg off a trusted slab, or
        // a leg count the policy disagrees with. Each is re-read under its
        // lock, so an extent that changes after this pass is judged fresh.
        let attached = self.attached_slabs().await;
        let todo: Vec<u64> = {
            let gem = self.gem.read().await;
            gem.volume_extents(&self.id)
                .map(|it| {
                    it.filter(|(_, l)| {
                        l.leg_count() != copies
                            || l.legs().any(|leg| {
                                !attached.contains(&leg.slab_id) || self.is_failed(leg.slab_id)
                            })
                    })
                    .map(|(v, _)| v)
                    .collect()
                })
                .unwrap_or_default()
        };
        report.units_considered += todo.len();
        let mut deferred: Vec<Deferred> = Vec::new();
        {
            let mut outs = futures_util::stream::iter(todo)
                .map(|vext| self.mirror_extent(vext, copies, policy, opts))
                .buffer_unordered(opts.in_flight.max(1));
            while let Some(out) = outs.next().await {
                self.absorb(report, &mut deferred, out, opts).await;
            }
        }

        // Shared extents: one sweep over every map, then anything that
        // stopped being shared meanwhile is done again, under its lock.
        let redo = self.publish_deferred(deferred, report).await;
        for vext in redo {
            let out = self.mirror_extent(vext, copies, policy, opts).await;
            let mut none = Vec::new();
            self.absorb(report, &mut none, out, opts).await;
            // Shared again already — leave it for the next resync.
            for d in none {
                self.give_back(&[d.new]).await;
            }
        }
    }

    /// One extent of a mirrored (or unreplicated) volume, under its lock.
    async fn mirror_extent(
        &self,
        vext: u64,
        copies: usize,
        policy: &RedundancyPolicy,
        opts: &ResyncOptions,
    ) -> UnitOutcome {
        let mut out = UnitOutcome::default();
        if Self::cancelled(opts) {
            return out;
        }
        // Paid before the lock: a rebuild waiting for its budget must not
        // hold the extent away from the writes it is yielding to.
        if let Some(t) = &opts.throttle {
            t.take(self.slot_size).await;
        }
        // Seal must see either the old placement or the fully published
        // replacement when it flushes and persists the volume record.
        let _seal = self.snap_gate.read().await;
        let _e = self.shard(vext).lock().await;
        let (loc, _held) = self.fenced_lookup(vext).await;
        let Some(loc) = loc else {
            return out;
        };
        let (healthy, missing): (Vec<Leg>, Vec<Leg>) = {
            let reg = self.registry.read().await;
            loc.legs()
                .partition(|l| reg.get(&l.slab_id).is_some() && !self.is_failed(l.slab_id))
        };
        if healthy.is_empty() {
            out.unrecoverable += 1;
            out.errors.push(format!("extent {vext}: no readable leg"));
            return out;
        }
        let want_new = copies.saturating_sub(healthy.len());
        if want_new == 0 {
            // Surplus legs beyond the policy — drop from the tail.
            let mut extra: Vec<Leg> = missing.clone();
            let mut hs = healthy.clone();
            while hs.len() > copies {
                extra.push(hs.pop().unwrap());
            }
            if !extra.is_empty() {
                // Keep the extent's shard and slot fences until the global
                // rewrite is published. Otherwise a writer can COW or reuse
                // an extra slot before drop_leg_everywhere visits it.
                let _shared = shared_map_seal_gate().read().await;
                let mut gem = self.gem.write().await;
                let mut removed = Vec::new();
                for leg in extra {
                    if gem.drop_leg_everywhere(leg) > 0 {
                        out.dropped += 1;
                        removed.push(leg);
                    }
                }
                // `free` retires the entire slot. A map that still needs
                // it as its only leg keeps ownership after this drop.
                let named = gem.count_naming(&removed.iter().copied().collect());
                out.owed
                    .extend(removed.into_iter().filter(|leg| !named.contains_key(leg)));
            }
            return out;
        }
        let mut data = vec![0u8; self.slot_size as usize];
        let mut got = false;
        for leg in &healthy {
            // A replacement can be published in every map sharing this leg,
            // including a sealed golden even when this handle is a writable
            // clone. Rebuild only from the device's current bytes.
            if self
                .read_leg_with_cache(*leg, 0, &mut data, false)
                .await
                .is_ok()
            {
                got = true;
                break;
            }
        }
        if !got {
            out.unrecoverable += 1;
            out.errors
                .push(format!("extent {vext}: every leg failed to read"));
            return out;
        }
        let mut taken: Vec<FailureDomain> = {
            let reg = self.registry.read().await;
            healthy.iter().map(|l| reg.domain_of(&l.slab_id)).collect()
        };
        let exclusive = loc.ref_count <= 1;
        // Shared (a golden and its clones): the new legs are the owner's of
        // the slot they copy (#760), whichever sharer is resynced.
        let owner = if exclusive {
            (self.id, vext)
        } else {
            self.leg_owner(&healthy).await.unwrap_or((self.id, vext))
        };
        let mut old_iter = missing.into_iter();
        for _ in 0..want_new {
            let new = {
                let mut reg = self.registry.write().await;
                match self
                    .allocate_apart_as(&mut reg, owner, &taken, &policy.spread, loc.generation)
                    .await
                {
                    Ok(l) => {
                        taken.push(reg.domain_of(&l.slab_id));
                        l
                    }
                    Err(e) => {
                        out.errors.push(format!("extent {vext}: {e}"));
                        break;
                    }
                }
            };
            if let Err(e) = self.write_leg(new, 0, &data).await {
                self.give_back(&[new]).await;
                out.errors
                    .push(format!("extent {vext}: rebuilt leg failed to write: {e}"));
                self.mark_failed(new.slab_id, &e);
                continue;
            }
            out.bytes += self.slot_size;
            // This leg is still unpublished: set its share count in memory,
            // then let commit_legs write the table after all global guards.
            if let Err(e) = self.carry_rebuilt_shares(new, loc.ref_count).await {
                self.give_back(&[new]).await;
                out.errors
                    .push(format!("extent {vext}: rebuilt share count: {e}"));
                continue;
            }
            let old = old_iter.next();
            if !exclusive {
                out.deferred.push(Deferred {
                    unit: vext,
                    vext,
                    parity: false,
                    old,
                    beside: healthy[0],
                    new,
                    shares: loc.ref_count.max(1),
                });
                continue;
            }
            // Ours alone: publish now, while the lock keeps writes out.
            let published = {
                let mut gem = self.gem.write().await;
                match old {
                    Some(o) => gem.replace_leg(self.id, vext, o, new),
                    None => gem.add_leg(self.id, vext, new),
                }
            };
            if !published {
                self.give_back(&[new]).await;
                continue;
            }
            self.commit_legs(&[new]).await;
            match old {
                Some(o) => {
                    out.owed.push(o);
                    out.rebuilt += 1;
                }
                None => out.added += 1,
            }
        }
        // Extras still missing but not replaced (allocation failed) stay
        // listed; the volume remains degraded and says so.
        out
    }

    async fn carry_rebuilt_shares(&self, leg: Leg, shares: u32) -> DriveResult<()> {
        if shares <= 1 {
            return Ok(());
        }
        let mut reg = self.registry.write().await;
        let slab = reg.get_mut(&leg.slab_id).ok_or_else(|| {
            DriveError::Other(anyhow::anyhow!(
                "destination slab {} left during rebuild",
                leg.slab_id.0
            ))
        })?;
        slab.carry_shares_pending(leg.slot_idx, shares)
    }

    /// Publish rebuilt legs of shared extents in one sweep of every map.
    /// Checked under the map lock: a location that is still shared cannot
    /// have been written in place, so the copy is current. One that became
    /// ours alone meanwhile may have been, so its new leg is given back and
    /// its extent (or stripe) is returned to be done again.
    async fn publish_deferred(
        &self,
        deferred: Vec<Deferred>,
        report: &mut ResyncReport,
    ) -> Vec<u64> {
        if deferred.is_empty() {
            return Vec::new();
        }
        // This sweep publishes shared replacement legs after their per-unit
        // locks were released. Keep seal from persisting halfway through it.
        let _seal = self.snap_gate.read().await;
        let _shared = shared_map_seal_gate().read().await;
        let mut moves: HashMap<Leg, Leg> = HashMap::new();
        let mut adds: Vec<(Leg, Leg)> = Vec::new();
        let mut back: Vec<Leg> = Vec::new();
        let mut redo: Vec<u64> = Vec::new();
        let mut raised: HashMap<Leg, u32> = HashMap::new();
        // The exact count each still-unpublished new slot needs after the
        // map rewrite. It may be above or below the count at allocation.
        let mut adjusted: Vec<(Leg, u32)> = Vec::new();
        // In slices, the extent map let go between them (#866): one guard
        // for every deferred leg held forge1's map 342 s after a hand-over
        // (12,930 legs), with every ublk flush and API call behind it. Each
        // slice is judged and published whole under its own guard, so a
        // slice is as atomic as the whole sweep was; nothing here does I/O.
        let mut deferred = deferred.into_iter().peekable();
        while deferred.peek().is_some() {
            let slice: Vec<Deferred> = deferred.by_ref().take(PUBLISH_SLICE).collect();
            let mut slice_moves: HashMap<Leg, Leg> = HashMap::new();
            let mut slice_adds: Vec<(Leg, Leg)> = Vec::new();
            let mut gem = self.gem.write().await;
            for d in slice {
                raised.insert(d.new, d.shares);
                let still_shared = if d.parity {
                    gem.lookup_parity(self.id, d.vext).map(|g| {
                        g.ref_count > 1 && d.old.map(|o| g.legs.contains(&o)).unwrap_or(false)
                    })
                } else {
                    gem.lookup(self.id, d.vext).map(|l| {
                        l.ref_count > 1
                            && match d.old {
                                Some(o) => l.legs().any(|x| x == o),
                                None => {
                                    l.legs().any(|x| x == d.beside) && !l.legs().any(|x| x == d.new)
                                }
                            }
                    })
                };
                match still_shared {
                    Some(true) => match d.old {
                        Some(o) => {
                            slice_moves.insert(o, d.new);
                        }
                        None => slice_adds.push((d.beside, d.new)),
                    },
                    Some(false) => {
                        back.push(d.new);
                        redo.push(d.unit);
                    }
                    // Gone (discarded, or moved by a write's copy-on-write):
                    // whoever still names the old slot rebuilds it itself.
                    None => back.push(d.new),
                }
            }
            gem.rewrite_legs(&slice_moves);
            // One sweep for the slice's adds, never one a leg (#866).
            gem.add_legs_beside(&slice_adds);
            // The count a new slot got is the sharers when it was copied; a
            // clone taken since shares it too (#760: pvetest3's root, cloned
            // while the system legs were laid). Counted now, under the lock
            // that published it, and the slot set to that.
            let new_legs: HashSet<Leg> = slice_moves
                .values()
                .copied()
                .chain(slice_adds.iter().map(|(_, n)| *n))
                .collect();
            let named = gem.count_naming(&new_legs);
            drop(gem);
            for leg in &new_legs {
                let want = named.get(leg).copied().unwrap_or(0);
                let had = raised.get(leg).copied().unwrap_or(1);
                if want > 0 && want != had {
                    adjusted.push((*leg, want));
                }
            }
            moves.extend(slice_moves);
            adds.extend(slice_adds);
            // Whoever queued behind the guard goes before the next slice.
            tokio::task::yield_now().await;
        }
        let published: Vec<Leg> = moves
            .values()
            .copied()
            .chain(adds.iter().map(|(_, n)| *n))
            .collect();
        if !adjusted.is_empty() {
            let mut reg = self.registry.write().await;
            for (leg, want) in &adjusted {
                let Some(s) = reg.get_mut(&leg.slab_id) else {
                    continue;
                };
                if let Err(e) = s.set_pending_shares(leg.slot_idx, *want) {
                    tracing::warn!(volume = %self.id, slab = %leg.slab_id, slot = leg.slot_idx, "a new leg's share count not set to its maps: {e}");
                }
            }
            tracing::info!(volume = %self.id, legs = adjusted.len(), "resync: new legs' share counts set to the maps that name them (#760)");
        }
        self.commit_legs(&published).await;
        self.give_back(&back).await;
        report.legs_rebuilt += moves.len();
        report.legs_added += adds.len();
        report.owed.extend(moves.keys().copied());
        redo.sort_unstable();
        redo.dedup();
        redo
    }

    async fn resync_parity(
        &self,
        policy: &RedundancyPolicy,
        width: usize,
        parity: u8,
        opts: &ResyncOptions,
        report: &mut ResyncReport,
    ) {
        use futures_util::stream::StreamExt;
        let attached = self.attached_slabs().await;
        let map = {
            let gem = self.gem.read().await;
            gem.get_volume_map(&self.id).cloned()
        };
        let stripes: Vec<u64> = {
            let Some(map) = map.as_ref() else { return };
            let bad = |l: &Leg| !attached.contains(&l.slab_id) || self.is_failed(l.slab_id);
            let mut s: HashSet<u64> = HashSet::new();
            let mut all: HashSet<u64> = HashSet::new();
            for (v, loc) in &map.extents {
                all.insert(v / width as u64);
                if loc.legs().any(|l| bad(&l)) {
                    s.insert(v / width as u64);
                }
            }
            for (st, g) in &map.parity {
                if g.legs.iter().any(bad)
                    || g.legs.len() < parity as usize
                    || g.data_width == 0
                    || opts.verify
                {
                    s.insert(*st);
                }
            }
            // Members with no group at all.
            for st in &all {
                if !map.parity.contains_key(st) {
                    s.insert(*st);
                }
            }
            if opts.verify {
                s.extend(all);
            }
            let mut v: Vec<u64> = s.into_iter().collect();
            v.sort_unstable();
            v
        };
        report.units_considered += stripes.len();
        let mut deferred: Vec<Deferred> = Vec::new();
        {
            let mut outs = futures_util::stream::iter(stripes)
                .map(|stripe| self.parity_stripe(stripe, width, parity, policy, opts))
                .buffer_unordered(opts.in_flight.max(1));
            while let Some(out) = outs.next().await {
                self.absorb(report, &mut deferred, out, opts).await;
            }
        }
        let redo = self.publish_deferred(deferred, report).await;
        for stripe in redo {
            let out = self
                .parity_stripe(stripe, width, parity, policy, opts)
                .await;
            let mut none = Vec::new();
            self.absorb(report, &mut none, out, opts).await;
            for d in none {
                self.give_back(&[d.new]).await;
            }
        }
    }

    /// One stripe of a parity volume, under its lock.
    async fn parity_stripe(
        &self,
        stripe: u64,
        width: usize,
        parity: u8,
        policy: &RedundancyPolicy,
        opts: &ResyncOptions,
    ) -> UnitOutcome {
        let mut out = UnitOutcome::default();
        if Self::cancelled(opts) {
            return out;
        }
        if let Some(t) = &opts.throttle {
            t.take(self.slot_size * width as u64).await;
        }
        let _seal = self.snap_gate.read().await;
        let _s = self.shard(stripe).lock().await;
        let _f = self.fenced_stripe(stripe, width).await;
        // A clone may share these members with a sealed volume; a rebuilt
        // member or parity leg must reflect current device bytes in both.
        let members = match self.assemble_stripe_with_cache(stripe, width, false).await {
            Ok(m) => m,
            Err(e) => {
                out.unrecoverable += 1;
                out.errors.push(format!("stripe {stripe}: {e}"));
                return out;
            }
        };
        // Data legs on missing/failed slabs: rewrite onto fresh ones.
        for (i, member) in members.iter().enumerate() {
            let vext = stripe * width as u64 + i as u64;
            let loc = {
                let gem = self.gem.read().await;
                gem.lookup(self.id, vext)
            };
            let Some(loc) = loc else { continue };
            let usable = {
                let reg = self.registry.read().await;
                loc.legs()
                    .any(|l| reg.get(&l.slab_id).is_some() && !self.is_failed(l.slab_id))
            };
            if usable {
                continue;
            }
            let taken = self.stripe_domains(stripe, width, Some(vext)).await;
            let new = {
                let mut reg = self.registry.write().await;
                match self
                    .allocate_apart(&mut reg, vext, &taken, &policy.spread, loc.generation)
                    .await
                {
                    Ok(l) => l,
                    Err(e) => {
                        out.errors.push(format!("stripe {stripe} member {i}: {e}"));
                        continue;
                    }
                }
            };
            if let Err(e) = self.write_leg(new, 0, member).await {
                self.give_back(&[new]).await;
                out.errors.push(format!("stripe {stripe} member {i}: {e}"));
                continue;
            }
            out.bytes += self.slot_size;
            if loc.ref_count > 1 {
                if let Err(e) = self.carry_rebuilt_shares(new, loc.ref_count).await {
                    self.give_back(&[new]).await;
                    out.errors.push(format!(
                        "stripe {stripe} member {i}: rebuilt share count: {e}"
                    ));
                    continue;
                }
                out.deferred.push(Deferred {
                    unit: stripe,
                    vext,
                    parity: false,
                    old: Some(loc.primary()),
                    beside: loc.primary(),
                    new,
                    shares: loc.ref_count.max(1),
                });
                continue;
            }
            let ok = {
                self.gem
                    .write()
                    .await
                    .replace_leg(self.id, vext, loc.primary(), new)
            };
            if ok {
                self.commit_legs(&[new]).await;
                out.owed.push(loc.primary());
                out.rebuilt += 1;
            } else {
                self.give_back(&[new]).await;
            }
        }
        // Parity legs: rebuild the missing, verify the rest if asked.
        let group = {
            let gem = self.gem.read().await;
            gem.lookup_parity(self.id, stripe).cloned()
        };
        let refs: Vec<Option<&[u8]>> = members.iter().map(|m| Some(m.as_slice())).collect();
        let want = stripe::compute_parity(&refs, self.slot_size as usize, parity);
        match group {
            None => {
                // Members exist with no group at all: make one.
                let any = {
                    let gem = self.gem.read().await;
                    (stripe * width as u64..(stripe + 1) * width as u64)
                        .any(|v| gem.lookup(self.id, v).is_some())
                };
                if any {
                    if let Err(e) = self
                        .cow_parity_group(stripe, width, parity, policy, None, &members)
                        .await
                    {
                        out.errors
                            .push(format!("stripe {stripe}: parity could not be created: {e}"));
                    } else {
                        out.rebuilt += parity as usize;
                    }
                }
            }
            Some(g) => {
                if opts.verify && !self.is_sealed() && g.ref_count > 1 {
                    // Verification is a repair. A shared parity leg can
                    // belong to a sealed volume, so repair this volume's
                    // private copy and leave the shared physical leg alone.
                    match self
                        .cow_parity_group(stripe, width, parity, policy, Some(&g), &members)
                        .await
                    {
                        Ok(()) => out.verified += g.legs.len(),
                        Err(e) => out
                            .errors
                            .push(format!("stripe {stripe} shared parity: {e}")),
                    }
                    return out;
                }
                // A shared group's new parity legs are its owner's (#760).
                let owner_vol: Option<VolumeId> = if g.ref_count > 1 {
                    let present: Vec<Leg> = {
                        let reg = self.registry.read().await;
                        g.legs
                            .iter()
                            .copied()
                            .filter(|l| reg.get(&l.slab_id).is_some())
                            .collect()
                    };
                    self.leg_owner(&present).await.map(|(v, _)| v)
                } else {
                    None
                };
                for (i, leg) in g.legs.iter().enumerate() {
                    let present = {
                        let reg = self.registry.read().await;
                        reg.get(&leg.slab_id).is_some() && !self.is_failed(leg.slab_id)
                    };
                    if present {
                        if opts.verify && self.is_sealed() {
                            out.errors.push(format!("stripe {stripe} parity {i}: sealed volume; verification cannot rewrite parity"));
                        } else if opts.verify {
                            match self.write_leg(*leg, 0, &want[i]).await {
                                Ok(()) => out.verified += 1,
                                Err(e) => {
                                    out.errors.push(format!("stripe {stripe} parity {i}: {e}"))
                                }
                            }
                        }
                        continue;
                    }
                    let taken = self.stripe_domains(stripe, width, None).await;
                    let new = {
                        let mut reg = self.registry.write().await;
                        let owner = (owner_vol.unwrap_or(self.id), parity_vext(i as u8, stripe));
                        match self
                            .allocate_apart_as(
                                &mut reg,
                                owner,
                                &taken,
                                &policy.spread,
                                g.generation,
                            )
                            .await
                        {
                            Ok(l) => l,
                            Err(e) => {
                                out.errors.push(format!("stripe {stripe} parity {i}: {e}"));
                                continue;
                            }
                        }
                    };
                    if let Err(e) = self.write_leg(new, 0, &want[i]).await {
                        self.give_back(&[new]).await;
                        out.errors.push(format!("stripe {stripe} parity {i}: {e}"));
                        continue;
                    }
                    out.bytes += self.slot_size;
                    if g.ref_count > 1 {
                        if let Err(e) = self.carry_rebuilt_shares(new, g.ref_count).await {
                            self.give_back(&[new]).await;
                            out.errors.push(format!(
                                "stripe {stripe} parity {i}: rebuilt share count: {e}"
                            ));
                            continue;
                        }
                        out.deferred.push(Deferred {
                            unit: stripe,
                            vext: stripe,
                            parity: true,
                            old: Some(*leg),
                            beside: *leg,
                            new,
                            shares: g.ref_count.max(1),
                        });
                        continue;
                    }
                    let ok = {
                        self.gem
                            .write()
                            .await
                            .replace_parity_leg(self.id, stripe, *leg, new)
                    };
                    if ok {
                        self.commit_legs(&[new]).await;
                        out.owed.push(*leg);
                        out.rebuilt += 1;
                    } else {
                        self.give_back(&[new]).await;
                    }
                }
                // A group rebuilt from slot tables carries no width;
                // it has one now.
                if g.data_width == 0 {
                    let mut gem = self.gem.write().await;
                    if let Some(mut ng) = gem.lookup_parity(self.id, stripe).cloned() {
                        ng.data_width = width as u8;
                        gem.restore_parity(self.id, stripe, ng);
                    }
                }
            }
        }
        out
    }

    /// Whole blocks only, which is what everything below this expects.
    async fn write_blocks(
        &self,
        offset: u64,
        buf: &[u8],
        visible: (u64, u64),
    ) -> DriveResult<usize> {
        self.refuse_if_sealed()?;
        // No snapshot shares a slot between this write's look at its count
        // and its data landing (#367).
        let _gate = self.snap_gate.read().await;
        // A seal may have taken the exclusive gate while this write waited.
        self.refuse_if_sealed()?;
        // Resize takes the exclusive gate. Recheck after acquiring it so a
        // write queued behind a shrink cannot allocate beyond the new end.
        self.check_range(visible.0, visible.1)?;
        // Nor a delete takes this volume's references meanwhile (#487): one
        // that held the gate before it refused the volume.
        self.refuse_if_unknown_scheme()?;
        let buf_len = buf.len() as u64;
        let mut bytes_written = 0u64;
        let mut pos = offset;
        let policy = self.redundancy();

        while bytes_written < buf_len {
            let vext_idx = pos / self.slot_size;
            let off_in_slot = pos % self.slot_size;
            let remaining_in_slot = self.slot_size - off_in_slot;
            let remaining_in_buf = buf_len - bytes_written;
            let to_write = remaining_in_slot.min(remaining_in_buf) as usize;

            let buf_start = bytes_written as usize;
            let buf_end = buf_start + to_write;
            let chunk = &buf[buf_start..buf_end];

            if let Redundancy::Parity { data, parity } = policy.scheme {
                self.write_parity_member(vext_idx, off_in_slot, chunk, data, parity, &policy)
                    .await?;
                bytes_written += to_write as u64;
                pos += to_write as u64;
                continue;
            }

            // Whole slots this volume has not mapped yet, several in a row
            // (#776): taken and written together, the slots' writes at once.
            if policy.is_none() && off_in_slot == 0 && remaining_in_buf >= 2 * self.slot_size {
                let k = (remaining_in_buf / self.slot_size).min(FRESH_RUN as u64);
                if let Some(n) = self
                    .write_fresh_run(
                        vext_idx,
                        k,
                        &buf[buf_start..buf_start + (k * self.slot_size) as usize],
                    )
                    .await?
                {
                    bytes_written += n;
                    pos += n;
                    continue;
                }
            }

            // A mirrored extent is serialised per extent so a resync copying
            // it cannot miss a write; an unreplicated one keeps the lock-free
            // steady state.
            let _shard = if policy.is_none() {
                None
            } else {
                Some(self.shard(self.lock_key(vext_idx, &policy)).lock().await)
            };

            // Look up existing extent in GEM, its slots fenced against a
            // move until the write has landed (#239).
            let (location, held) = self.fenced_lookup(vext_idx).await;

            match location {
                // Exclusively owned: write straight through, no serialisation —
                // unless the slot is on a slab being emptied (below).
                Some(loc) if loc.ref_count == 1 && !self.on_leaving_slab(&loc).await => {
                    self.write_in_place(vext_idx, &loc, off_in_slot, chunk)
                        .await?;
                }
                // Shared, or not yet mapped — the mapping is about to change,
                // so serialise per volume and re-read it under the lock. The
                // fence goes first: the volume lock is taken before it.
                _ => {
                    drop(held);
                    let _vol = self.inner.lock().await;
                    let (fresh, _held) = self.fenced_lookup(vext_idx).await;
                    match fresh {
                        // Shared, or owned and on a slab being emptied: the
                        // write goes to a fresh slot with the old data under it.
                        Some(loc) if loc.ref_count > 1 => {
                            self.cow_write(vext_idx, off_in_slot, chunk, &loc, &policy)
                                .await?;
                        }
                        Some(loc) if self.on_leaving_slab(&loc).await => {
                            match self
                                .cow_write(vext_idx, off_in_slot, chunk, &loc, &policy)
                                .await
                            {
                                // Nowhere else to put it: a slab quarantined
                                // for its health with no other of its role.
                                // In place beats refusing the write.
                                Err(DriveError::NoSpace(why)) => {
                                    tracing::warn!(volume = %self.id, extent = vext_idx,
                                        "no room off a slab being emptied ({why}) — writing in place");
                                    self.write_in_place(vext_idx, &loc, off_in_slot, chunk)
                                        .await?;
                                }
                                r => r?,
                            }
                        }
                        Some(loc) => {
                            // Another writer allocated it, or the sharer went
                            // away, while we waited for the lock.
                            self.write_in_place(vext_idx, &loc, off_in_slot, chunk)
                                .await?;
                        }
                        None => {
                            self.allocate_and_write(vext_idx, off_in_slot, chunk, &policy)
                                .await?;
                        }
                    }
                }
            }

            bytes_written += to_write as u64;
            pos += to_write as u64;
        }

        Ok(bytes_written as usize)
    }

    /// `k` whole slots from extent `first`, none mapped yet, unreplicated:
    /// allocated and written together under the volume's lock, their writes
    /// at once, and mapped once all have landed (#776). One extent at a time
    /// a fresh volume's writes went to the drives at queue depth 1: forge1's
    /// replication wrote ~7 MB/s onto four HDDs, an 8 MiB range as eight
    /// 1 MiB writes one after another, its writes in flight queued on this
    /// lock. Answers `None`, having done nothing, when any of them is mapped:
    /// the extent-at-a-time path takes the range.
    ///
    /// The same rules as [`allocate_and_write`](Self::allocate_and_write):
    /// a slot is mapped only once its data is there, and a failed write gives
    /// every slot of the run back, none mapped.
    async fn write_fresh_run(&self, first: u64, k: u64, buf: &[u8]) -> DriveResult<Option<u64>> {
        let unmapped =
            |gem: &GlobalExtentMap| (first..first + k).all(|v| gem.lookup(self.id, v).is_none());
        if !unmapped(&*self.gem.read().await) {
            return Ok(None);
        }
        let _vol = self.inner.lock().await;
        if !unmapped(&*self.gem.read().await) {
            return Ok(None);
        }
        let mut legs = Vec::with_capacity(k as usize);
        {
            let mut reg = self.registry.write().await;
            for v in first..first + k {
                match self.allocate_slot(&mut reg, v, 1).await {
                    Ok((slab_id, slot_idx)) => legs.push(Leg::new(slab_id, slot_idx)),
                    Err(e) => {
                        drop(reg);
                        self.give_back(&legs).await;
                        return Err(e);
                    }
                }
            }
        }
        let slot = self.slot_size as usize;
        let results = futures_util::future::join_all(
            legs.iter()
                .enumerate()
                .map(|(i, leg)| self.write_fresh(*leg, 0, &buf[i * slot..(i + 1) * slot])),
        )
        .await;
        if let Some(e) = results.into_iter().find_map(Result::err) {
            self.give_back(&legs).await;
            return Err(e);
        }
        {
            let mut gem = self.gem.write().await;
            for (i, leg) in legs.iter().enumerate() {
                gem.insert(
                    self.id,
                    first + i as u64,
                    ExtentLocation::new(leg.slab_id, leg.slot_idx),
                );
            }
        }
        {
            let mut reg = self.registry.write().await;
            for leg in &legs {
                reg.commit(leg.slab_id, leg.slot_idx);
            }
        }
        Ok(Some(k * self.slot_size))
    }

    /// A short write, padded out to the blocks it lands in.
    ///
    /// This device reports a 4096-byte block, so it owes its callers
    /// 4096-byte behaviour: whatever is underneath must only ever see whole
    /// blocks. Without this a sub-block write reached the syscall unchanged
    /// and came back `EINVAL`, which surfaced as "formatting ext4: device I/O
    /// failed at offset 45056" and blocked every blank template — and with
    /// them every PVC, and every golden that has to be built into a volume.
    ///
    /// It is not a corner case. ext4 puts its superblock at byte 1024 and its
    /// group descriptors are smaller than a block, so *every* mkfs issues
    /// short writes. The kernel's block layer does exactly this, for exactly
    /// this reason: a filesystem is not wrong to write 1 KiB, and a device
    /// advertising 4 KiB is wrong to pass it on.
    ///
    /// **It is not the expensive read it looks like.** `read` answers an
    /// unmapped extent with zeros and no device I/O at all, so on a volume
    /// being formatted for the first time — every extent unmapped — this is a
    /// `memset` and one block-aligned write. Padding with zeros and reading
    /// first are the same operation there.
    ///
    /// **And it cannot leak.** The read only becomes real once the extent is
    /// allocated, and a slot is zero-filled across its whole length on first
    /// write, so the bytes around a short write are this volume's zeros and
    /// never a previous tenant's data. Skipping the read and padding with
    /// zeros unconditionally is what would be unsafe: it would erase the rest
    /// of a block this volume had already written.
    async fn write_padded_to_block(&self, offset: u64, buf: &[u8]) -> DriveResult<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        let bs = u64::from(self.block_size());
        let first = offset - (offset % bs);
        let span_end = (offset + buf.len() as u64).div_ceil(bs) * bs;

        let mut block = vec![0u8; (span_end - first) as usize];
        // The final block may straddle a non-block-aligned virtual end. The
        // caller's byte range was checked; padding is internal device I/O.
        let read = self.read_blocks(first, &mut block, true).await?;
        if read != block.len() {
            return Err(DriveError::Other(anyhow::anyhow!(
                "short padded read at {first}: read {read} of {} bytes",
                block.len()
            )));
        }

        let at = (offset - first) as usize;
        block[at..at + buf.len()].copy_from_slice(buf);
        let written = self
            .write_blocks(first, &block, (offset, buf.len() as u64))
            .await?;
        if written != block.len() {
            return Err(DriveError::Other(anyhow::anyhow!(
                "short padded write at {first}: wrote {written} of {} bytes",
                block.len()
            )));
        }

        // The caller's length, not the padded one. A caller told it wrote 4096
        // when it supplied 1024 will treat three kilobytes of padding as data
        // it produced.
        Ok(buf.len())
    }

    /// Whole blocks only, which is what everything below this expects.
    async fn read_blocks(
        &self,
        offset: u64,
        buf: &mut [u8],
        use_cache: bool,
    ) -> DriveResult<usize> {
        let buf_len = buf.len() as u64;
        let mut bytes_read = 0u64;
        let mut pos = offset;

        while bytes_read < buf_len {
            let vext_idx = pos / self.slot_size;
            let off_in_slot = pos % self.slot_size;
            let remaining_in_slot = self.slot_size - off_in_slot;
            let remaining_in_buf = buf_len - bytes_read;
            let to_read = remaining_in_slot.min(remaining_in_buf) as usize;

            let buf_start = bytes_read as usize;
            let buf_end = buf_start + to_read;

            // A parity member: the whole stripe fenced (#240).
            if let Redundancy::Parity { data, .. } = self.redundancy().scheme {
                self.read_parity_member(
                    vext_idx,
                    off_in_slot,
                    &mut buf[buf_start..buf_end],
                    data as usize,
                    use_cache,
                )
                .await?;
                bytes_read += to_read as u64;
                pos += to_read as u64;
                continue;
            }

            // Look up extent in GEM, its slots fenced against a move (#239)
            let (location, held) = self.fenced_lookup(vext_idx).await;

            match location {
                Some(loc) => {
                    // Still read from the appliance: moved first (#411).
                    crate::flowhot::note(&loc);
                    let part = &mut buf[buf_start..buf_end];
                    let r = self.read_extent(vext_idx, &loc, off_in_slot, part, use_cache).await;
                    drop(held);
                    let heal = match &r {
                        Ok(heal) => *heal,
                        Err(e) => self.is_healable(e),
                    };
                    if heal {
                        // The extent's lock is taken before its fence, so
                        // the fence is let go first (#869).
                        self.heal_extent(vext_idx).await;
                    }
                    if let Err(e) = r {
                        if !heal {
                            return Err(e);
                        }
                        // Every leg had a bad block, not the same one.
                        let (location, _held) = self.fenced_lookup(vext_idx).await;
                        match location {
                            Some(loc) => {
                                self.read_extent(vext_idx, &loc, off_in_slot, part, use_cache).await?;
                            }
                            None => part.fill(0),
                        }
                    }
                }
                None => {
                    // Unallocated — return zeros
                    buf[buf_start..buf_end].fill(0);
                }
            }

            bytes_read += to_read as u64;
            pos += to_read as u64;
        }

        Ok(bytes_read as usize)
    }

    /// A short read, widened to the blocks it lands in.
    ///
    /// The mirror of `write_padded_to_block`, and needed for the same reason:
    /// this device reports a 4096-byte block, so nothing beneath it may be
    /// asked for less. Padding only the writes left `mkfs` reading its own
    /// 1024-byte superblock back and the device refusing it —
    ///
    /// ```text
    /// read refused by the device, not counted as a leg failure:
    ///   I/O error: Invalid argument (os error 22)
    /// ```
    ///
    /// — which is the same `EINVAL`, one direction over, and it kept every
    /// blank template failing after the writes were fixed.
    ///
    /// Cheap for the same reason: an unmapped extent is answered with zeros
    /// and no device I/O, so widening a read on a volume being formatted costs
    /// a slightly larger `memset` and nothing else.
    async fn read_padded_to_block(
        &self,
        offset: u64,
        buf: &mut [u8],
        use_cache: bool,
    ) -> DriveResult<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        let bs = u64::from(self.block_size());
        let first = offset - (offset % bs);
        let span_end = (offset + buf.len() as u64).div_ceil(bs) * bs;

        let mut block = vec![0u8; (span_end - first) as usize];
        self.read_blocks(first, &mut block, use_cache).await?;

        let at = (offset - first) as usize;
        buf.copy_from_slice(&block[at..at + buf.len()]);

        // The caller's length. It asked for this many bytes and it has them;
        // the widening is this layer's business, not the caller's.
        Ok(buf.len())
    }

    /// Check the advertised byte range before any I/O or map mutation. The
    /// subtraction form also rejects offset + len overflow.
    fn check_range(&self, offset: u64, len: u64) -> DriveResult<()> {
        let capacity = self.capacity_bytes();
        if offset > capacity || len > capacity - offset {
            return Err(DriveError::OutOfRange {
                offset,
                len,
                capacity,
            });
        }
        Ok(())
    }

    async fn read_with_cache(
        &self,
        offset: u64,
        buf: &mut [u8],
        use_cache: bool,
    ) -> DriveResult<usize> {
        self.check_range(offset, buf.len() as u64)?;
        self.refuse_if_unknown_scheme()?;
        self.resident().await?;
        FOREGROUND_IO.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let _took = crate::fglat::Timer::new(crate::fglat::Class::Io);
        let bs = u64::from(self.block_size());
        if offset % bs == 0 && (buf.len() as u64) % bs == 0 {
            self.read_blocks(offset, buf, use_cache).await
        } else {
            self.read_padded_to_block(offset, buf, use_cache).await
        }
    }
}

#[async_trait]
impl BlockDevice for ThinVolumeHandle {
    fn id(&self) -> &DeviceId {
        &self.device_id
    }

    fn capacity_bytes(&self) -> u64 {
        self.virtual_size.load(Ordering::Relaxed)
    }

    fn block_size(&self) -> u32 {
        self.lba()
    }

    /// 4096 whatever the logical size: a 512 volume is 512e (#228), and an
    /// initiator that honours this keeps its I/O whole slots' multiples.
    fn optimal_io_size(&self) -> u32 {
        4096
    }

    /// The grid of the slabs it is written to (#682): a write cut on it is
    /// whole stripes of the parity set under every slab. Read from the
    /// registry when it is free (an Identify never waits on it), else the
    /// last answer. A volume with parity of its own has its own stripe: none.
    fn write_grid(&self) -> u32 {
        if self
            .redundancy
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .scheme
            .is_parity()
        {
            return 0;
        }
        if let Ok(reg) = self.registry.try_read() {
            let g = grid_over(
                self.slot_size,
                reg.iter()
                    .map(|(_, s)| (s.device().write_grid(), s.data_offset())),
            );
            self.grid.store(g, Ordering::Relaxed);
        }
        self.grid.load(Ordering::Relaxed)
    }

    /// Space comes back a whole slab slot at a time — `discard` only frees
    /// fully-covered slots, so a smaller discard reclaims nothing (#25).
    fn discard_granularity(&self) -> u32 {
        self.slot_size.min(u32::MAX as u64) as u32
    }

    fn device_type(&self) -> DriveType {
        DriveType::File
    }

    fn plans_in_place(&self) -> bool {
        true
    }

    fn plan_in_place(&self, write: bool, offset: u64, len: usize) -> Option<InPlace> {
        self.plan_in_place_on(write, offset, len, true)
    }

    /// Any slab of the half this volume is placed in is on a rotating disk
    /// (#409). Asked when a ublk device is made for it; a busy registry
    /// answers no (the default queues).
    fn rotational(&self) -> bool {
        let role = self.placement_role();
        let pinned = self.pinned_slab();
        match self.registry.try_read() {
            Ok(reg) => reg
                .iter()
                .filter(|(id, s)| match pinned {
                    Some(p) => **id == p,
                    None => s.role() == role,
                })
                .any(|(_, s)| s.device().rotational()),
            Err(_) => false,
        }
    }

    async fn read(&self, offset: u64, buf: &mut [u8]) -> DriveResult<usize> {
        self.read_with_cache(offset, buf, true).await
    }

    async fn read_uncached(&self, offset: u64, buf: &mut [u8]) -> DriveResult<usize> {
        self.read_with_cache(offset, buf, false).await
    }

    /// Write, taking the per-volume lock only when the mapping must change.
    ///
    /// A steady-state write lands on an extent this volume already owns
    /// exclusively, which needs no serialisation — holding the volume lock for
    /// the whole call (as this used to) meant every write to a volume queued
    /// behind every other, no matter which extent it touched.
    ///
    /// Allocation and COW do change the mapping, so those re-check the extent
    /// under the lock before acting: two writers can both observe "unmapped"
    /// before either allocates, and without the re-check the second would
    /// allocate a duplicate slot and discard the first writer's data.
    ///
    /// A parity volume is serialised per stripe instead: its read-modify-
    /// write of parity is the thing that must not interleave, and two
    /// writers in different stripes never touch the same parity slot.
    async fn write(&self, offset: u64, buf: &[u8]) -> DriveResult<usize> {
        self.check_range(offset, buf.len() as u64)?;
        self.refuse_if_unknown_scheme()?;
        self.resident().await?;
        self.refuse_if_sealed()?;
        let _finished = Finished(&self.completed);
        FOREGROUND_IO.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let _took = crate::fglat::Timer::new(crate::fglat::Class::Io);
        // A live mirror (#295): the extents locked across both copies.
        let _gate = self.mirror_gate.read().await;
        let mirror = self.live_mirror().filter(|m| m.is_live());
        let _locks = match &mirror {
            Some(m) => m.lock_range(offset, buf.len() as u64).await,
            None => Vec::new(),
        };
        let bs = u64::from(self.block_size());
        let n = if offset % bs == 0 && (buf.len() as u64) % bs == 0 {
            self.write_blocks(offset, buf, (offset, buf.len() as u64))
                .await?
        } else {
            self.write_padded_to_block(offset, buf).await?
        };
        if let Some(m) = &mirror {
            m.write(offset, &buf[..n]).await;
        }
        Ok(n)
    }

    /// A write durable when it returns, without the volume's flush when it
    /// can be (#409, fastetcd#142): every leg it lands on is a slot already
    /// on the device, so each leg's write goes to the drive as FUA and
    /// nothing else on the slab waits for it, nor it for them. A write that
    /// takes a slot (a first write, a copy-on-write) or touches parity is
    /// written and then made durable with this volume's flush, as a FLUSH
    /// would.
    async fn write_fua(&self, offset: u64, buf: &[u8]) -> DriveResult<usize> {
        if self.redundancy().scheme.is_parity() || fua_disabled() {
            let n = self.write(offset, buf).await?;
            self.flush().await?;
            return Ok(n);
        }
        let scope = FuaWrite {
            needs_flush: std::sync::atomic::AtomicBool::new(false),
        };
        let (n, scope) = FUA_WRITE
            .scope(scope, async {
                let n = self.write(offset, buf).await;
                (n, FUA_WRITE.with(|f| f.needs_flush.load(Ordering::SeqCst)))
            })
            .await;
        let n = n?;
        if scope {
            self.flush().await?;
        }
        FUA_WRITES.fetch_add(1, Ordering::Relaxed);
        if scope {
            FUA_FLUSHED.fetch_add(1, Ordering::Relaxed);
        }
        Ok(n)
    }

    async fn flush(&self) -> DriveResult<()> {
        self.refuse_if_unknown_scheme()?;
        self.resident().await?;
        let _took = crate::fglat::Timer::new(crate::fglat::Class::Flush);
        // Nothing finished since a successful flush began: nothing to make
        // durable, so no device is flushed (#338). A FLUSH covers the writes
        // completed before it was issued, and every one of those bumped
        // `completed` before it completed; one still in flight is not owed
        // and bumps it when it lands, so the next flush is a full one. A
        // fresh clone's ext4 mount sent its FLUSHes through a device-wide
        // sync, queued behind other volumes' (553–878 ms, stormpump#107).
        let start = self.completed.load(Ordering::SeqCst);
        if self.synced.load(Ordering::SeqCst) >= start {
            return Ok(());
        }
        // Collect unique slab IDs for this volume, then flush their devices
        let map = {
            let gem = self.gem.read().await;
            gem.get_volume_map(&self.id).cloned()
        };
        let slab_ids: Vec<SlabId> = {
            map.as_ref()
                .map(|m| {
                    m.all_legs()
                        .map(|l| l.slab_id)
                        .collect::<HashSet<_>>()
                        .into_iter()
                        .collect()
                })
                .unwrap_or_default()
        };

        // A redundant volume treats a leg whose slab will not flush as it
        // treats one that will not take a write: lost, for this volume (#308).
        // A drive can die between writes, and a flush may be the first I/O to
        // reach it — on a shelf of 160 drives the writes before it usually
        // land elsewhere. The flush then answers for what is left, and fails
        // only when something is no longer readable from it.
        let redundant = !self.redundancy().is_none();
        let mut lost: Option<DriveError> = None;
        for slab_id in slab_ids {
            if self.is_failed(slab_id) {
                continue;
            }
            // Data first, then the entries of slots allocated since the last
            // flush, then flushed again (#171) — with no registry lock held
            // across a flush (#269).
            if let Err(e) = crate::drive::slab::sync_registered(&self.registry, slab_id).await {
                if !redundant || !(e.is_media_failure() || e.is_transport()) {
                    return Err(e);
                }
                tracing::warn!(volume = %self.id, slab = %slab_id, "flush failed on a leg: {e}");
                self.mark_failed(slab_id, &e);
                lost = Some(e);
            }
        }
        if let Some(e) = lost {
            let h = self.health_resident().await;
            *self.last_health.lock().unwrap_or_else(|p| p.into_inner()) = Some(h.clone());
            if h.unreadable > 0 {
                return Err(e);
            }
            tracing::warn!(
                volume = %self.id, failed_slabs = ?h.failed_slabs,
                "flushed on the surviving legs; the volume is {}", h.state
            );
        }
        // Everything written so far is on the media, parity included: no
        // stripe is mid-write from the consumer's point of view.
        if let Err(e) = self.stripe_log.read().unwrap().clear() {
            tracing::warn!(volume = %self.id, "dirty-stripe log could not be cleared: {e}");
        }
        self.synced.fetch_max(start, Ordering::SeqCst);
        if let Some(m) = self.live_mirror() {
            m.flush().await;
        }
        Ok(())
    }

    async fn discard(&self, offset: u64, len: u64) -> DriveResult<()> {
        self.check_range(offset, len)?;
        self.refuse_if_unknown_scheme()?;
        self.resident().await?;
        self.refuse_if_sealed()?;
        let _finished = Finished(&self.completed);
        // Only discard full slots, and only ones this volume holds alone.
        // Unmapping a shared extent is not durable until the volume record
        // is rewritten, so after a power cut the record would map it again
        // and the discarded range would read the blank's data (#171). A
        // discard is a hint; keeping a shared extent costs nothing, since
        // the slot is held by the other sharer anyway. Only mapped extents
        // are visited: an unmapped one has nothing to release (#300).
        let first = offset.div_ceil(self.slot_size);
        let last = (offset + len) / self.slot_size;
        if last <= first {
            return Ok(());
        }
        // A live mirror (#295): what this discard unmaps reads zeros on the
        // target too, under the same extent locks as a write, taken first as
        // a write takes them (before the snapshot gate and the volume lock).
        let _mgate = self.mirror_gate.read().await;
        let mirror = self.live_mirror().filter(|m| m.is_live());
        let _locks = match &mirror {
            Some(m) => {
                m.lock_range(first * self.slot_size, (last - first) * self.slot_size)
                    .await
            }
            None => Vec::new(),
        };
        // As a write: no snapshot shares a slot between the share check
        // below and its release (#367).
        let _gate = self.snap_gate.read().await;
        self.check_range(offset, len)?;
        self.refuse_if_sealed()?;
        self.refuse_if_unknown_scheme()?;
        let policy = self.redundancy();
        // An unreplicated volume serialises against its own allocations with
        // the volume lock; a redundant one uses the extent/stripe shards,
        // which the write path takes *before* the volume lock — so taking
        // the volume lock here would invert the order.
        let _vol = if policy.is_none() {
            Some(self.inner.lock().await)
        } else {
            None
        };
        let mapped = self.gem.read().await.mapped_in(self.id, first..last);
        let released = self.discard_mapped(mapped.clone(), &policy).await;
        if let Some(m) = &mirror {
            let still: HashSet<u64> = self
                .gem
                .read()
                .await
                .mapped_in(self.id, first..last)
                .into_iter()
                .collect();
            let cap = self.capacity_bytes();
            for x in mapped.into_iter().filter(|x| !still.contains(x)) {
                let at = x * self.slot_size;
                m.zero(at, self.slot_size.min(cap.saturating_sub(at))).await;
            }
        }
        released
    }

    /// Make a range read back as zeros (#171). An extent that is not mapped
    /// already reads as zero and is left unmapped — a filesystem zeroing its
    /// inode tables must not allocate them. A mapped one is written with
    /// zeros through the ordinary path (copy-on-write if it is shared), so
    /// the zeros are as durable as any other write once flushed.
    async fn write_zeroes(&self, offset: u64, len: u64) -> DriveResult<()> {
        self.check_range(offset, len)?;
        self.refuse_if_unknown_scheme()?;
        self.resident().await?;
        self.refuse_if_sealed()?;
        let _finished = Finished(&self.completed);
        if len == 0 {
            return Ok(());
        }
        let end = offset + len;
        // Only the mapped extents are visited (#300): the rest read as zero.
        let mapped = self.gem.read().await.mapped_in(
            self.id,
            offset / self.slot_size..(end - 1) / self.slot_size + 1,
        );
        let zeros = vec![0u8; self.slot_size as usize];
        for vext_idx in mapped {
            let pos = (vext_idx * self.slot_size).max(offset);
            let n = ((vext_idx + 1) * self.slot_size).min(end) - pos;
            let written = self.write(pos, &zeros[..n as usize]).await?;
            if written != n as usize {
                return Err(DriveError::Other(anyhow::anyhow!(
                    "short zero write at {pos}: wrote {written} of {n} bytes"
                )));
            }
        }
        Ok(())
    }

    fn smart_status(&self) -> DriveResult<SmartData> {
        Ok(SmartData {
            healthy: true,
            ..Default::default()
        })
    }
}

impl ThinVolumeHandle {
    /// The release half of a discard: each mapped extent this volume holds
    /// alone is let go.
    async fn discard_mapped(&self, mapped: Vec<u64>, policy: &RedundancyPolicy) -> DriveResult<()> {
        for vext_idx in mapped {
            let shared = {
                let gem = self.gem.read().await;
                gem.lookup(self.id, vext_idx)
                    .is_some_and(|l| l.ref_count > 1)
            };
            if shared {
                continue;
            }
            let _shard = if policy.is_none() || policy.scheme.is_parity() {
                None
            } else {
                Some(self.shard(vext_idx).lock().await)
            };
            self.release_extent(vext_idx).await?;
        }

        Ok(())
    }
}

/// `STORMBLOCK_ZERO_BY_WRITING=1` (#173): a fresh slot's zeros written as
/// zeros, the way it was before, to measure the difference.
fn zero_by_writing() -> bool {
    static V: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *V.get_or_init(|| std::env::var("STORMBLOCK_ZERO_BY_WRITING").is_ok_and(|v| v.trim() == "1"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::drive::filedev::FileDevice;
    use crate::drive::slab::Slab;
    use crate::raid::{RaidArray, RaidLevel};

    struct ShortTransfers {
        inner: Arc<dyn BlockDevice>,
        mode: std::sync::atomic::AtomicU8,
    }

    #[async_trait::async_trait]
    impl BlockDevice for ShortTransfers {
        fn id(&self) -> &crate::drive::DeviceId {
            self.inner.id()
        }
        fn capacity_bytes(&self) -> u64 {
            self.inner.capacity_bytes()
        }
        fn block_size(&self) -> u32 {
            self.inner.block_size()
        }
        fn optimal_io_size(&self) -> u32 {
            self.inner.optimal_io_size()
        }
        fn device_type(&self) -> crate::drive::DriveType {
            self.inner.device_type()
        }
        async fn read(&self, offset: u64, buf: &mut [u8]) -> DriveResult<usize> {
            let n = self.inner.read(offset, buf).await?;
            Ok(if self.mode.load(Ordering::Relaxed) == 1 {
                n - 1
            } else {
                n
            })
        }
        async fn write(&self, offset: u64, buf: &[u8]) -> DriveResult<usize> {
            if self.mode.load(Ordering::Relaxed) == 2 {
                self.inner.write(offset, &buf[..buf.len() / 2]).await
            } else {
                self.inner.write(offset, buf).await
            }
        }
        async fn flush(&self) -> DriveResult<()> {
            self.inner.flush().await
        }
        async fn discard(&self, offset: u64, len: u64) -> DriveResult<()> {
            self.inner.discard(offset, len).await
        }
    }

    #[tokio::test]
    async fn padded_write_and_zeroing_reject_short_device_transfers() {
        let dir = tempfile::tempdir().unwrap();
        let inner: Arc<dyn BlockDevice> = Arc::new(
            FileDevice::open_with_capacity(dir.path().join("thin.bin").to_str().unwrap(), 16 << 20)
                .await
                .unwrap(),
        );
        let short = Arc::new(ShortTransfers {
            inner,
            mode: std::sync::atomic::AtomicU8::new(0),
        });
        let slab = Slab::format(short.clone(), 1 << 20, StorageTier::Hot)
            .await
            .unwrap();
        let mut slabs = SlabRegistry::new();
        slabs.add(slab);
        let registry = Arc::new(crate::lockwatch::TrackedRwLock::new(slabs));
        let gem = Arc::new(crate::lockwatch::TrackedRwLock::new(GlobalExtentMap::new()));
        let volume = ThinVolume::new("short-transfers".into(), 2 << 20, 1 << 20);
        let handle = ThinVolumeHandle::new(
            volume,
            gem.clone(),
            registry.clone(),
            PlacementPolicy::default(),
        );
        // A failed short read marks this handle's only leg unusable. Test the
        // write failure on an independent mapped extent instead.
        let zero_handle = ThinVolumeHandle::new(
            ThinVolume::new("short-zeroing".into(), 2 << 20, 1 << 20),
            gem,
            registry,
            PlacementPolicy::default(),
        );
        handle.write(0, &[0x5a; 4096]).await.unwrap();
        zero_handle.write(0, &[0x5a; 4096]).await.unwrap();

        short.mode.store(1, Ordering::Relaxed);
        let err = handle
            .write(1, &[0x33; 512])
            .await
            .expect_err("short read must fail padded write");
        assert!(err.to_string().contains("short read"), "{err}");

        short.mode.store(2, Ordering::Relaxed);
        let err = zero_handle
            .write_zeroes(0, 4096)
            .await
            .expect_err("short write must fail zeroing");
        assert!(err.to_string().contains("short write"), "{err}");
    }

    async fn setup_test_volume(slot_size: u64) -> (Arc<ThinVolumeHandle>, Vec<String>) {
        let test_id = uuid::Uuid::new_v4().simple().to_string();
        let dir = std::env::temp_dir().join("stormblock-volume-test");
        std::fs::create_dir_all(&dir).unwrap();

        // Create 2 file devices for RAID 1
        let mut devices: Vec<Arc<dyn BlockDevice>> = Vec::new();
        let mut paths = Vec::new();
        for i in 0..2 {
            let path = dir.join(format!("{test_id}-member-{i}.bin"));
            let path_str = path.to_str().unwrap().to_string();
            let _ = std::fs::remove_file(&path);
            let dev = FileDevice::open_with_capacity(&path_str, 64 * 1024 * 1024)
                .await
                .unwrap();
            devices.push(Arc::new(dev));
            paths.push(path_str);
        }

        let array = RaidArray::create(RaidLevel::Raid1, devices, None)
            .await
            .unwrap();
        let backing: Arc<dyn BlockDevice> = Arc::new(array);

        // Format a slab on the RAID array
        let slab = Slab::format(backing, slot_size, StorageTier::Hot)
            .await
            .unwrap();

        let mut registry = SlabRegistry::new();
        registry.add(slab);
        let registry = Arc::new(crate::lockwatch::TrackedRwLock::new(registry));
        let gem = Arc::new(crate::lockwatch::TrackedRwLock::new(GlobalExtentMap::new()));

        let vol = ThinVolume::new("test-vol".to_string(), 128 * 1024 * 1024, slot_size);
        let handle = Arc::new(ThinVolumeHandle::new(
            vol,
            gem,
            registry,
            PlacementPolicy::default(),
        ));

        (handle, paths)
    }

    fn cleanup(paths: &[String]) {
        for p in paths {
            let _ = std::fs::remove_file(p);
        }
    }

    #[tokio::test]
    async fn sealed_download_does_not_read_while_deletion_holds_gate() {
        let (handle, paths) = setup_test_volume(4096).await;
        handle.write(0, &[0x5a; 4096]).await.unwrap();
        handle.set_sealed(true);
        let deleting = handle.hold_writes().await;
        let mut headers = axum::http::HeaderMap::new();
        headers.insert(axum::http::header::RANGE, "bytes=0-4095".parse().unwrap());
        let response = crate::mgmt::api::releases::serve_device(
            handle.clone(),
            &headers,
            "sealed test".into(),
            "sealed.img".into(),
        );
        let mut download =
            tokio::spawn(async move { axum::body::to_bytes(response.into_body(), 4096).await });
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(200), &mut download)
                .await
                .is_err(),
            "download read through the deletion gate"
        );
        handle.refuse("volume deleted".into());
        drop(deleting);
        assert!(
            download.await.unwrap().is_err(),
            "deleted volume was served"
        );
        cleanup(&paths);
    }

    /// #628: a read that failed because this process's runtime is stopping
    /// marks no leg failed; a media error still does.
    #[tokio::test]
    async fn a_runtime_stopping_marks_no_leg_failed() {
        let (handle, paths) = setup_test_volume(1024 * 1024).await;
        let slab = SlabId::new();
        let stopping = DriveError::Io(std::io::Error::other(
            "A Tokio 1.x context was found, but it is being shutdown.",
        ));
        handle.mark_failed(slab, &stopping);
        assert!(
            !handle.is_failed(slab),
            "a runtime stopping is not a leg failure"
        );
        let media = DriveError::Io(std::io::Error::other("medium error"));
        handle.mark_failed(slab, &media);
        assert!(handle.is_failed(slab), "a media error still marks the leg");
        cleanup(&paths);
    }

    #[tokio::test]
    async fn write_allocates_and_read_returns_data() {
        let (handle, paths) = setup_test_volume(4096).await;

        let data = vec![0xAB_u8; 4096];
        let written = handle.write(0, &data).await.unwrap();
        assert_eq!(written, 4096);

        let mut buf = vec![0u8; 4096];
        let read = handle.read(0, &mut buf).await.unwrap();
        assert_eq!(read, 4096);
        assert_eq!(buf, data);

        assert_eq!(handle.extent_count().await, 1);
        assert!(handle.allocated().await > 0);

        cleanup(&paths);
    }

    #[tokio::test]
    async fn a_sub_block_write_is_padded_and_reads_back_exactly() {
        // ext4 writes its superblock at byte 1024. Before this, that reached
        // the syscall as a 1024-byte request and came back EINVAL, which is
        // what blocked every blank template — and with them every PVC.
        let (handle, paths) = setup_test_volume(65536).await;

        let n = handle.write(1024, &[0xC3; 1024]).await.unwrap();
        assert_eq!(n, 1024, "the caller wrote 1024 and must be told 1024");

        let mut back = vec![0xFF_u8; 4096];
        handle.read(0, &mut back).await.unwrap();
        assert!(
            back[..1024].iter().all(|&b| b == 0),
            "padding before must be zeros"
        );
        assert!(
            back[1024..2048].iter().all(|&b| b == 0xC3),
            "the data must survive"
        );
        assert!(
            back[2048..].iter().all(|&b| b == 0),
            "padding after must be zeros"
        );

        cleanup(&paths);
    }

    #[tokio::test]
    async fn padding_a_short_write_does_not_erase_the_rest_of_the_block() {
        // Why this reads before writing. Padding with zeros unconditionally
        // would wipe neighbouring bytes this volume had already written — the
        // same block, a different part of it.
        let (handle, paths) = setup_test_volume(65536).await;

        handle.write(0, &[0xAA; 4096]).await.unwrap();
        handle.write(1024, &[0x55; 512]).await.unwrap();

        let mut back = vec![0_u8; 4096];
        handle.read(0, &mut back).await.unwrap();
        assert!(
            back[..1024].iter().all(|&b| b == 0xAA),
            "bytes before must survive"
        );
        assert!(
            back[1024..1536].iter().all(|&b| b == 0x55),
            "the short write must land"
        );
        assert!(
            back[1536..].iter().all(|&b| b == 0xAA),
            "bytes after must survive"
        );

        cleanup(&paths);
    }

    #[tokio::test]
    async fn an_unaligned_span_crossing_a_block_boundary_is_written_whole() {
        let (handle, paths) = setup_test_volume(65536).await;

        let n = handle.write(4000, &[0x7E; 200]).await.unwrap();
        assert_eq!(n, 200);

        let mut back = vec![0_u8; 8192];
        handle.read(0, &mut back).await.unwrap();
        assert!(back[..4000].iter().all(|&b| b == 0));
        assert!(back[4000..4200].iter().all(|&b| b == 0x7E));
        assert!(back[4200..].iter().all(|&b| b == 0));

        cleanup(&paths);
    }

    #[tokio::test]
    async fn a_sub_block_read_is_widened_and_returns_exactly_what_was_asked() {
        // mkfs reads its 1024-byte superblock back. Padding only writes left
        // that read going down as 1024 bytes and coming back EINVAL, which
        // kept every blank template failing after the writes were fixed.
        let (handle, paths) = setup_test_volume(65536).await;
        handle.write(0, &[0x9D; 4096]).await.unwrap();

        let mut buf = vec![0_u8; 1024];
        let n = handle.read(1024, &mut buf).await.unwrap();
        assert_eq!(n, 1024, "the caller asked for 1024 and must be told 1024");
        assert!(buf.iter().all(|&b| b == 0x9D));

        cleanup(&paths);
    }

    #[tokio::test]
    async fn read_unallocated_returns_zeros() {
        let (handle, paths) = setup_test_volume(4096).await;

        let mut buf = vec![0xFF_u8; 4096];
        let read = handle.read(0, &mut buf).await.unwrap();
        assert_eq!(read, 4096);
        assert!(buf.iter().all(|&b| b == 0));

        cleanup(&paths);
    }

    #[tokio::test]
    async fn write_at_different_extents() {
        let (handle, paths) = setup_test_volume(4096).await;

        let data_a = vec![0xAA_u8; 4096];
        let data_b = vec![0xBB_u8; 4096];

        handle.write(0, &data_a).await.unwrap();
        handle.write(4096, &data_b).await.unwrap();

        let mut buf = vec![0u8; 4096];
        handle.read(0, &mut buf).await.unwrap();
        assert!(buf.iter().all(|&b| b == 0xAA));

        handle.read(4096, &mut buf).await.unwrap();
        assert!(buf.iter().all(|&b| b == 0xBB));

        assert_eq!(handle.extent_count().await, 2);
        cleanup(&paths);
    }

    /// Concurrent writers to the same unmapped extent must not each allocate
    /// a slot — the second would leak one and discard the first writer's data.
    /// The narrowed write lock re-checks the mapping before allocating, and
    /// this is what pins that.
    #[tokio::test]
    async fn concurrent_first_writes_to_one_extent_allocate_once() {
        let (handle, paths) = setup_test_volume(4096).await;

        let free_before = handle.registry().read().await.total_free_slots();

        // Eight writers race on the same virtual extent.
        let mut tasks = Vec::new();
        for i in 0..8u8 {
            let h = handle.clone();
            tasks.push(tokio::spawn(async move {
                h.write(0, &vec![0xB0 + i; 4096]).await
            }));
        }
        for t in tasks {
            t.await.unwrap().unwrap();
        }

        assert_eq!(handle.extent_count().await, 1, "exactly one extent mapped");
        assert_eq!(
            handle.registry().read().await.total_free_slots(),
            free_before - 1,
            "exactly one slot consumed"
        );

        // Whichever writer won, the extent holds one of their patterns whole.
        let mut buf = vec![0u8; 4096];
        handle.read(0, &mut buf).await.unwrap();
        let first = buf[0];
        assert!(
            (0xB0..0xB8).contains(&first),
            "unexpected content {first:#x}"
        );
        assert!(buf.iter().all(|&b| b == first), "extent must not be torn");

        cleanup(&paths);
    }

    /// Writes to different extents must proceed concurrently rather than
    /// queueing behind one another on a volume-wide lock.
    #[tokio::test]
    async fn concurrent_writes_to_distinct_extents_all_land() {
        let (handle, paths) = setup_test_volume(4096).await;

        let mut tasks = Vec::new();
        for i in 0..16u64 {
            let h = handle.clone();
            tasks.push(tokio::spawn(async move {
                h.write(i * 4096, &vec![(0x40 + i) as u8; 4096]).await
            }));
        }
        for t in tasks {
            t.await.unwrap().unwrap();
        }

        assert_eq!(handle.extent_count().await, 16);
        for i in 0..16u64 {
            let mut buf = vec![0u8; 4096];
            handle.read(i * 4096, &mut buf).await.unwrap();
            assert!(
                buf.iter().all(|&b| b == (0x40 + i) as u8),
                "extent {i} content wrong"
            );
        }

        cleanup(&paths);
    }

    /// A single large write must allocate every extent it spans. Reported
    /// allocation stalling behind what was actually written is #33.
    #[tokio::test]
    async fn one_large_write_allocates_every_extent_it_spans() {
        let slot = 1024 * 1024;
        let (handle, paths) = setup_test_volume(slot).await;

        // 16 MB in a single call spans 16 slots.
        let data = vec![0xA7u8; 16 * slot as usize];
        let n = handle.write(0, &data).await.unwrap();
        assert_eq!(n, data.len());

        assert_eq!(
            handle.extent_count().await,
            16,
            "one extent per slot spanned"
        );
        assert_eq!(
            handle.allocated().await,
            16 * slot,
            "allocated must track the write"
        );

        // And it must read back whole.
        let mut buf = vec![0u8; data.len()];
        handle.read(0, &mut buf).await.unwrap();
        assert!(buf.iter().all(|&b| b == 0xA7));

        cleanup(&paths);
    }

    /// #776: a write over fresh slots takes them as runs of FRESH_RUN, each
    /// slot with its own bytes in its place; a run with a slot already mapped
    /// goes extent by extent and keeps what that slot held around the write;
    /// a range that does not start on a slot is unchanged.
    #[tokio::test]
    async fn fresh_runs_land_each_slot_in_its_place() {
        let slot = 1024 * 1024usize;
        let (handle, paths) = setup_test_volume(slot as u64).await;
        let pattern = |n: usize, at: usize| -> Vec<u8> {
            (0..n)
                .map(|i| (((at + i) / 4096) % 251) as u8 ^ 0x5A)
                .collect()
        };
        // Extent 3 mapped first, with its own byte at its end.
        handle
            .write(3 * slot as u64 + slot as u64 - 4096, &[0xEEu8; 4096])
            .await
            .unwrap();
        // 20 slots from 0: every run that holds extent 3 (from 0, 1, 2, 3)
        // goes extent by extent; then 4..12 and 12..20 are runs.
        let data = pattern(20 * slot, 0);
        assert_eq!(handle.write(0, &data).await.unwrap(), data.len());
        assert_eq!(handle.extent_count().await, 20);
        assert_eq!(handle.allocated().await, 20 * slot as u64);
        let mut back = vec![0u8; data.len()];
        handle.read(0, &mut back).await.unwrap();
        assert!(back == data, "every slot's bytes in its place");
        // Off a slot boundary, across fresh slots: as before.
        let data2 = pattern(3 * slot, 7 * 4096);
        handle
            .write(30 * slot as u64 + 7 * 4096, &data2)
            .await
            .unwrap();
        let mut back2 = vec![0u8; data2.len()];
        handle
            .read(30 * slot as u64 + 7 * 4096, &mut back2)
            .await
            .unwrap();
        assert!(back2 == data2);
        let mut head = vec![1u8; 7 * 4096];
        handle.read(30 * slot as u64, &mut head).await.unwrap();
        assert!(
            head.iter().all(|&b| b == 0),
            "the slot's head reads as zeros"
        );
        cleanup(&paths);
    }

    /// Writing at a high offset must allocate that extent, not silently store
    /// data the map does not know about.
    #[tokio::test]
    async fn write_at_high_offset_allocates_and_reports() {
        let slot = 1024 * 1024;
        let (handle, paths) = setup_test_volume(slot).await;

        let off = 40 * slot;
        handle
            .write(off, &vec![0xBBu8; slot as usize])
            .await
            .unwrap();

        assert_eq!(handle.extent_count().await, 1);
        assert_eq!(handle.allocated().await, slot);

        let mut buf = vec![0u8; slot as usize];
        handle.read(off, &mut buf).await.unwrap();
        assert!(
            buf.iter().all(|&b| b == 0xBB),
            "data at a high offset must persist"
        );

        cleanup(&paths);
    }

    #[tokio::test]
    async fn io_past_virtual_capacity_is_rejected_without_mapping_a_slot() {
        let (handle, paths) = setup_test_volume(1024 * 1024).await;
        let capacity = handle.capacity_bytes();
        let block = vec![0x5au8; handle.block_size() as usize];
        let mut read = vec![0u8; block.len()];

        assert!(matches!(
            handle.write(capacity, &block).await,
            Err(DriveError::OutOfRange { .. })
        ));
        let overflow = handle.write(u64::MAX - 1, &block).await.unwrap_err();
        assert!(matches!(&overflow, DriveError::OutOfRange { .. }));
        assert!(overflow.to_string().contains("18446744073709551614"));
        assert!(matches!(
            handle.read(capacity, &mut read).await,
            Err(DriveError::OutOfRange { .. })
        ));
        assert!(matches!(
            handle.read_uncached(capacity, &mut read).await,
            Err(DriveError::OutOfRange { .. })
        ));
        assert!(matches!(
            handle.discard(capacity, block.len() as u64).await,
            Err(DriveError::OutOfRange { .. })
        ));
        assert!(matches!(
            handle.write_zeroes(u64::MAX - 1, 4).await,
            Err(DriveError::OutOfRange { .. })
        ));
        assert_eq!(handle.extent_count().await, 0);

        assert_eq!(
            handle
                .write(capacity - block.len() as u64, &block)
                .await
                .unwrap(),
            block.len()
        );
        assert_eq!(
            handle
                .read(capacity - block.len() as u64, &mut read)
                .await
                .unwrap(),
            read.len()
        );
        assert_eq!(read, block);
        assert!(handle
            .plan_in_place_on(false, capacity, block.len(), false)
            .is_none());
        assert!(handle
            .plan_in_place_on(true, capacity, block.len(), false)
            .is_none());
        assert!(handle
            .plan_in_place_on(true, u64::MAX - 1, block.len(), false)
            .is_none());
        handle.resize(capacity - 1).await.unwrap();
        assert_eq!(handle.write(capacity - 2, &[0x7b]).await.unwrap(), 1);
        assert_eq!(handle.read(capacity - 2, &mut read[..1]).await.unwrap(), 1);
        assert_eq!(read[0], 0x7b);
        assert!(matches!(
            handle.write(capacity - 1, &[0x7b]).await,
            Err(DriveError::OutOfRange { .. })
        ));
        cleanup(&paths);
    }

    /// A device that counts its flushes and can make them slow (#338), and
    /// counts the FUA writes it is asked for (#409).
    struct SlowFlush {
        inner: Arc<dyn BlockDevice>,
        flushes: Arc<AtomicU64>,
        delay_ms: Arc<AtomicU64>,
        fuas: Arc<AtomicU64>,
    }

    #[async_trait::async_trait]
    impl BlockDevice for SlowFlush {
        fn id(&self) -> &DeviceId {
            self.inner.id()
        }
        fn capacity_bytes(&self) -> u64 {
            self.inner.capacity_bytes()
        }
        fn block_size(&self) -> u32 {
            self.inner.block_size()
        }
        fn optimal_io_size(&self) -> u32 {
            self.inner.optimal_io_size()
        }
        fn device_type(&self) -> crate::drive::DriveType {
            self.inner.device_type()
        }
        async fn read(&self, offset: u64, buf: &mut [u8]) -> DriveResult<usize> {
            self.inner.read(offset, buf).await
        }
        async fn write(&self, offset: u64, buf: &[u8]) -> DriveResult<usize> {
            self.inner.write(offset, buf).await
        }
        async fn write_fua(&self, offset: u64, buf: &[u8]) -> DriveResult<usize> {
            self.fuas.fetch_add(1, Ordering::SeqCst);
            let n = self.inner.write(offset, buf).await?;
            self.inner.flush().await?;
            Ok(n)
        }
        async fn flush(&self) -> DriveResult<()> {
            self.flushes.fetch_add(1, Ordering::SeqCst);
            let d = self.delay_ms.load(Ordering::SeqCst);
            if d > 0 {
                tokio::time::sleep(std::time::Duration::from_millis(d)).await;
            }
            self.inner.flush().await
        }
        async fn discard(&self, offset: u64, len: u64) -> DriveResult<()> {
            self.inner.discard(offset, len).await
        }
    }

    /// Two volumes on one slab over a [`SlowFlush`] device.
    async fn two_volumes_on_a_slow_flush() -> (
        Arc<ThinVolumeHandle>,
        Arc<ThinVolumeHandle>,
        Arc<AtomicU64>,
        Arc<AtomicU64>,
        String,
    ) {
        let path = std::env::temp_dir()
            .join("stormblock-volume-test")
            .join(format!("{}-338.bin", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let path = path.to_str().unwrap().to_string();
        let file: Arc<dyn BlockDevice> = Arc::new(
            FileDevice::open_with_capacity(&path, 32 * 1024 * 1024)
                .await
                .unwrap(),
        );
        let (flushes, delay_ms) = (Arc::new(AtomicU64::new(0)), Arc::new(AtomicU64::new(0)));
        let dev: Arc<dyn BlockDevice> = Arc::new(SlowFlush {
            inner: file,
            flushes: flushes.clone(),
            delay_ms: delay_ms.clone(),
            fuas: Arc::new(AtomicU64::new(0)),
        });
        let slab = Slab::format(dev, 4096, StorageTier::Hot).await.unwrap();
        let mut registry = SlabRegistry::new();
        registry.add(slab);
        let registry = Arc::new(crate::lockwatch::TrackedRwLock::new(registry));
        let gem = Arc::new(crate::lockwatch::TrackedRwLock::new(GlobalExtentMap::new()));
        let mk = |name: &str| {
            Arc::new(ThinVolumeHandle::new(
                ThinVolume::new(name.to_string(), 4 * 1024 * 1024, 4096),
                gem.clone(),
                registry.clone(),
                PlacementPolicy::default(),
            ))
        };
        (mk("busy"), mk("fresh-clone"), flushes, delay_ms, path)
    }

    /// #409: a FUA write into a slot already on the device goes to the drive
    /// as one FUA write and flushes nothing; one that takes a slot is made
    /// durable with the volume's flush (its slot's entry has to be on the
    /// device too). The data reads back either way.
    #[tokio::test]
    async fn a_fua_write_into_a_slot_on_the_device_flushes_nothing() {
        let path = std::env::temp_dir()
            .join("stormblock-volume-test")
            .join(format!("{}-409.bin", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let path = path.to_str().unwrap().to_string();
        let file: Arc<dyn BlockDevice> = Arc::new(
            FileDevice::open_with_capacity(&path, 32 * 1024 * 1024)
                .await
                .unwrap(),
        );
        let (flushes, fuas) = (Arc::new(AtomicU64::new(0)), Arc::new(AtomicU64::new(0)));
        let dev: Arc<dyn BlockDevice> = Arc::new(SlowFlush {
            inner: file,
            flushes: flushes.clone(),
            delay_ms: Arc::new(AtomicU64::new(0)),
            fuas: fuas.clone(),
        });
        let slab = Slab::format(dev, 4096, StorageTier::Hot).await.unwrap();
        let mut registry = SlabRegistry::new();
        registry.add(slab);
        let registry = Arc::new(crate::lockwatch::TrackedRwLock::new(registry));
        let gem = Arc::new(crate::lockwatch::TrackedRwLock::new(GlobalExtentMap::new()));
        let v = Arc::new(ThinVolumeHandle::new(
            ThinVolume::new("etcd".to_string(), 4 * 1024 * 1024, 4096),
            gem.clone(),
            registry.clone(),
            PlacementPolicy::default(),
        ));

        // A first write: the slot is taken, so the volume's flush follows.
        let f0 = flushes.load(Ordering::SeqCst);
        v.write_fua(0, &[1u8; 4096]).await.unwrap();
        assert!(
            flushes.load(Ordering::SeqCst) > f0,
            "a slot just taken is published by a flush"
        );
        assert_eq!(
            fuas.load(Ordering::SeqCst),
            0,
            "no FUA write into a slot not yet on the device"
        );

        // The commit record overwritten: one FUA write, no flush.
        let f1 = flushes.load(Ordering::SeqCst);
        for i in 0..5u8 {
            v.write_fua(0, &[i + 2; 4096]).await.unwrap();
        }
        assert_eq!(
            flushes.load(Ordering::SeqCst),
            f1,
            "a FUA write into a slot on the device flushes nothing"
        );
        assert_eq!(
            fuas.load(Ordering::SeqCst),
            5,
            "each was a FUA write at the device"
        );
        let mut b = vec![0u8; 4096];
        v.read(0, &mut b).await.unwrap();
        assert!(b.iter().all(|&x| x == 6), "the last FUA write reads back");

        // As before #409, with the switch: a write and a flush each.
        std::env::set_var("STORMBLOCK_FUA_BY_FLUSH", "1");
        v.write_fua(0, &[9u8; 4096]).await.unwrap();
        std::env::remove_var("STORMBLOCK_FUA_BY_FLUSH");
        assert!(flushes.load(Ordering::SeqCst) > f1, "by flush: flushed");
        assert_eq!(fuas.load(Ordering::SeqCst), 5);
        let _ = std::fs::remove_file(&path);
    }

    /// #338: a flush with nothing finished since the last successful one
    /// touches no device; one after a write does the full sync.
    #[tokio::test]
    async fn a_flush_with_nothing_to_make_durable_touches_no_device() {
        let (v, _, flushes, _, path) = two_volumes_on_a_slow_flush().await;
        v.write(0, &[0xCC_u8; 4096]).await.unwrap();
        v.flush().await.unwrap();
        let after_first = flushes.load(Ordering::SeqCst);
        assert!(after_first >= 1, "the write's flush reached the device");

        v.flush().await.unwrap();
        v.flush().await.unwrap();
        assert_eq!(
            flushes.load(Ordering::SeqCst),
            after_first,
            "nothing finished since: no device flush"
        );

        // A write, a discard, a write-zeroes: each makes the next flush full.
        v.write(4096, &[1u8; 4096]).await.unwrap();
        v.flush().await.unwrap();
        let n = flushes.load(Ordering::SeqCst);
        assert!(n > after_first, "a write since: the flush syncs");
        v.write_zeroes(0, 4096).await.unwrap();
        v.flush().await.unwrap();
        let m = flushes.load(Ordering::SeqCst);
        assert!(m > n, "write-zeroes since: the flush syncs");
        v.discard(0, 4096).await.unwrap();
        v.flush().await.unwrap();
        assert!(
            flushes.load(Ordering::SeqCst) > m,
            "a discard since: the flush syncs"
        );

        // Read only: still nothing to make durable.
        let before = flushes.load(Ordering::SeqCst);
        let mut buf = vec![0u8; 4096];
        v.read(4096, &mut buf).await.unwrap();
        v.flush().await.unwrap();
        assert_eq!(flushes.load(Ordering::SeqCst), before);
        let _ = std::fs::remove_file(&path);
    }

    /// The issue's case: a fresh clone (flushed once, nothing written since)
    /// flushes while a busy volume on the same slab holds a slow device
    /// flush. It must not wait for it.
    #[tokio::test]
    async fn a_clean_volume_does_not_wait_behind_another_volumes_slow_flush() {
        let (busy, clone, _, delay_ms, path) = two_volumes_on_a_slow_flush().await;
        clone.flush().await.unwrap(); // its first, full one
        delay_ms.store(600, Ordering::SeqCst);
        busy.write(0, &[7u8; 4096]).await.unwrap();
        let slow = tokio::spawn({
            let busy = busy.clone();
            async move { busy.flush().await }
        });
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        let t = std::time::Instant::now();
        clone.flush().await.unwrap();
        assert!(
            t.elapsed() < std::time::Duration::from_millis(100),
            "the clean flush waited {:?}",
            t.elapsed()
        );
        assert!(
            !slow.is_finished(),
            "the busy volume's flush is still on the device"
        );
        slow.await.unwrap().unwrap();
        let _ = std::fs::remove_file(&path);
    }

    /// A write that finishes while a flush is running is not covered by it:
    /// the next flush does the full sync.
    #[tokio::test]
    async fn a_write_that_lands_during_a_flush_makes_the_next_one_full() {
        let (v, _, flushes, delay_ms, path) = two_volumes_on_a_slow_flush().await;
        v.write(0, &[1u8; 4096]).await.unwrap();
        delay_ms.store(300, Ordering::SeqCst);
        let running = tokio::spawn({
            let v = v.clone();
            async move { v.flush().await }
        });
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        v.write(4096, &[2u8; 4096]).await.unwrap(); // lands mid-flush
        running.await.unwrap().unwrap();
        delay_ms.store(0, Ordering::SeqCst);
        let before = flushes.load(Ordering::SeqCst);
        v.flush().await.unwrap();
        assert!(
            flushes.load(Ordering::SeqCst) > before,
            "the write during the last flush is synced now"
        );
        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn flush_works() {
        let (handle, paths) = setup_test_volume(4096).await;
        handle.write(0, &[0xCC_u8; 4096]).await.unwrap();
        handle.flush().await.unwrap();
        cleanup(&paths);
    }

    /// The #25 symptom: allocation must come back down when data is discarded,
    /// and the freed slots must return to the slab, not just leave the GEM.
    #[tokio::test]
    async fn discard_reclaims_extents_and_slab_slots() {
        let (handle, paths) = setup_test_volume(4096).await;

        let free_before = {
            let reg = handle.registry().read().await;
            reg.total_free_slots()
        };

        // Allocate four extents.
        for i in 0..4u64 {
            handle.write(i * 4096, &[0xAB_u8; 4096]).await.unwrap();
        }
        assert_eq!(handle.extent_count().await, 4);
        assert_eq!(handle.allocated().await, 4 * 4096);
        {
            let reg = handle.registry().read().await;
            assert_eq!(reg.total_free_slots(), free_before - 4);
        }

        // Discard the middle two.
        handle.discard(4096, 2 * 4096).await.unwrap();

        assert_eq!(handle.extent_count().await, 2);
        assert_eq!(handle.allocated().await, 2 * 4096);
        {
            let reg = handle.registry().read().await;
            assert_eq!(
                reg.total_free_slots(),
                free_before - 2,
                "discarded slots must return to the slab"
            );
        }

        // Discarded regions read back as zeros (we advertise LBPRZ).
        let mut buf = vec![0xFF_u8; 4096];
        handle.read(4096, &mut buf).await.unwrap();
        assert!(buf.iter().all(|&b| b == 0));

        // Untouched extents still hold their data.
        let mut buf = vec![0u8; 4096];
        handle.read(0, &mut buf).await.unwrap();
        assert!(buf.iter().all(|&b| b == 0xAB));

        cleanup(&paths);
    }

    /// A discard smaller than the reclaim granularity must not silently drop
    /// data — it frees nothing and the extent stays readable.
    #[tokio::test]
    async fn partial_discard_frees_nothing() {
        let (handle, paths) = setup_test_volume(65536).await;

        handle.write(0, &[0xCD_u8; 65536]).await.unwrap();
        assert_eq!(handle.extent_count().await, 1);
        assert_eq!(handle.discard_granularity(), 65536);

        // Half a slot — not enough to reclaim.
        handle.discard(0, 32768).await.unwrap();
        assert_eq!(handle.extent_count().await, 1);

        let mut buf = vec![0u8; 65536];
        handle.read(0, &mut buf).await.unwrap();
        assert!(
            buf.iter().all(|&b| b == 0xCD),
            "partial discard must not lose data"
        );

        cleanup(&paths);
    }
}

#[cfg(test)]
mod redundancy_tests {
    use super::*;
    use crate::drive::filedev::FileDevice;
    use crate::drive::slab::Slab;
    use crate::volume::gem::GlobalExtentMap;

    type Shared<T> = Arc<crate::lockwatch::TrackedRwLock<T>>;

    /// `n` slabs, each on its own file — so each is its own failure domain.
    async fn setup_slabs(
        n: usize,
        slot_size: u64,
    ) -> (
        Shared<GlobalExtentMap>,
        Shared<SlabRegistry>,
        Vec<SlabId>,
        Vec<String>,
    ) {
        let test_id = uuid::Uuid::new_v4().simple().to_string();
        let dir = std::env::temp_dir().join("stormblock-redundancy-test");
        std::fs::create_dir_all(&dir).unwrap();
        let mut registry = SlabRegistry::new();
        let mut ids = Vec::new();
        let mut paths = Vec::new();
        for i in 0..n {
            let path = dir.join(format!("{test_id}-slab-{i}.bin"));
            let path_str = path.to_str().unwrap().to_string();
            let _ = std::fs::remove_file(&path);
            let dev = FileDevice::open_with_capacity(&path_str, 8 * 1024 * 1024)
                .await
                .unwrap();
            let slab = Slab::format(Arc::new(dev), slot_size, StorageTier::Hot)
                .await
                .unwrap();
            ids.push(slab.slab_id());
            registry.add(slab);
            paths.push(path_str);
        }
        (
            Arc::new(crate::lockwatch::TrackedRwLock::new(GlobalExtentMap::new())),
            Arc::new(crate::lockwatch::TrackedRwLock::new(registry)),
            ids,
            paths,
        )
    }

    async fn add_slab(
        registry: &Shared<SlabRegistry>,
        paths: &mut Vec<String>,
        slot_size: u64,
    ) -> SlabId {
        let path = std::env::temp_dir()
            .join("stormblock-redundancy-test")
            .join(format!("{}-spare.bin", uuid::Uuid::new_v4().simple()));
        let path_str = path.to_str().unwrap().to_string();
        let dev = FileDevice::open_with_capacity(&path_str, 8 * 1024 * 1024)
            .await
            .unwrap();
        let slab = Slab::format(Arc::new(dev), slot_size, StorageTier::Hot)
            .await
            .unwrap();
        let id = slab.slab_id();
        registry.write().await.add(slab);
        paths.push(path_str);
        id
    }

    fn volume(
        gem: &Shared<GlobalExtentMap>,
        registry: &Shared<SlabRegistry>,
        policy: &str,
        slot_size: u64,
    ) -> Arc<ThinVolumeHandle> {
        let vol = ThinVolume::new("r".into(), 64 * 1024 * 1024, slot_size);
        Arc::new(ThinVolumeHandle::with_redundancy(
            vol,
            gem.clone(),
            registry.clone(),
            PlacementPolicy::default(),
            RedundancyPolicy::parse(policy).unwrap(),
        ))
    }

    async fn raw(registry: &Shared<SlabRegistry>, leg: Leg, len: usize) -> Vec<u8> {
        let mut buf = vec![0u8; len];
        let reg = registry.read().await;
        reg.get(&leg.slab_id)
            .unwrap()
            .read_slot(leg.slot_idx, 0, &mut buf)
            .await
            .unwrap();
        buf
    }

    async fn loc(gem: &Shared<GlobalExtentMap>, id: VolumeId, vext: u64) -> ExtentLocation {
        gem.read().await.lookup(id, vext).unwrap().clone()
    }

    fn pattern(seed: u8, len: usize) -> Vec<u8> {
        (0..len)
            .map(|i| (i as u8).wrapping_mul(13).wrapping_add(seed))
            .collect()
    }

    fn cleanup(paths: &[String]) {
        for p in paths {
            let _ = std::fs::remove_file(p);
        }
    }

    #[tokio::test]
    async fn mirror_places_two_legs_on_two_slabs() {
        let slot = 4096u64;
        let (gem, reg, _ids, paths) = setup_slabs(2, slot).await;
        let v = volume(&gem, &reg, "mirror:2", slot);
        let data = pattern(1, slot as usize);
        v.write(0, &data).await.unwrap();

        let l = loc(&gem, v.volume_id(), 0).await;
        assert_eq!(l.leg_count(), 2);
        let legs: Vec<Leg> = l.legs().collect();
        assert_ne!(
            legs[0].slab_id, legs[1].slab_id,
            "legs must be on different slabs"
        );
        for leg in legs {
            assert_eq!(
                raw(&reg, leg, slot as usize).await,
                data,
                "both legs carry the data"
            );
        }
        assert_eq!(v.physical().await, 2 * slot);
        assert_eq!(v.allocated().await, slot);
        assert_eq!(v.health().await.state, HealthState::Healthy);

        let mut back = vec![0u8; slot as usize];
        v.read(0, &mut back).await.unwrap();
        assert_eq!(back, data);
        cleanup(&paths);
    }

    #[tokio::test]
    async fn a_seal_on_another_volume_fences_shared_map_rewrites_and_drops_are_owed() {
        let slot = 4096u64;
        let (gem, reg, _ids, paths) = setup_slabs(2, slot).await;
        let sealing = volume(&gem, &reg, "none", slot);
        let rebuilding = volume(&gem, &reg, "mirror:2", slot);
        rebuilding.write(0, &[0x5a; 4096]).await.unwrap();
        let old = loc(&gem, rebuilding.volume_id(), 0).await;
        let legs: Vec<Leg> = old.legs().collect();
        rebuilding
            .set_redundancy(RedundancyPolicy::parse("none").unwrap())
            .unwrap();

        let seal = sealing.hold_seal_writes().await;
        let worker = tokio::spawn({
            let rebuilding = rebuilding.clone();
            async move { rebuilding.resync_with(&ResyncOptions::default()).await }
        });
        tokio::time::sleep(std::time::Duration::from_millis(30)).await;
        assert!(
            !worker.is_finished(),
            "another volume's seal fences global map changes"
        );
        assert_eq!(loc(&gem, rebuilding.volume_id(), 0).await.leg_count(), 2);
        drop(seal);

        let report = worker.await.unwrap();
        assert_eq!(report.legs_dropped, 1, "{report:?}");
        assert_eq!(
            report.owed.len(),
            1,
            "dropped slot stays allocated until records are durable"
        );
        let dropped = report.owed[0];
        assert!(legs.contains(&dropped));
        let before = reg.read().await.get(&dropped.slab_id).unwrap().free_slots();
        rebuilding.release_slots(&report.owed).await;
        let after = reg.read().await.get(&dropped.slab_id).unwrap().free_slots();
        assert_eq!(after, before + 1);
        cleanup(&paths);
    }

    #[tokio::test]
    async fn mirror_zero_fills_the_rest_of_the_slot_on_every_leg() {
        let slot = 16384u64;
        let (gem, reg, _ids, paths) = setup_slabs(2, slot).await;
        let v = volume(&gem, &reg, "mirror", slot);
        v.write(4096, &[0xAB; 4096]).await.unwrap();
        let l = loc(&gem, v.volume_id(), 0).await;
        for leg in l.legs() {
            let r = raw(&reg, leg, slot as usize).await;
            assert!(r[..4096].iter().all(|&b| b == 0));
            assert!(r[4096..8192].iter().all(|&b| b == 0xAB));
            assert!(r[8192..].iter().all(|&b| b == 0));
        }
        let mut back = vec![0xFF; slot as usize];
        v.read(0, &mut back).await.unwrap();
        assert!(back[..4096].iter().all(|&b| b == 0));
        assert!(back[8192..].iter().all(|&b| b == 0));
        cleanup(&paths);
    }

    /// Bytes written, with `write_zeroes` passed through to the device's own.
    struct Counted {
        inner: Arc<dyn BlockDevice>,
        written: Arc<std::sync::atomic::AtomicU64>,
    }

    #[async_trait::async_trait]
    impl BlockDevice for Counted {
        fn id(&self) -> &crate::drive::DeviceId {
            self.inner.id()
        }
        fn capacity_bytes(&self) -> u64 {
            self.inner.capacity_bytes()
        }
        fn block_size(&self) -> u32 {
            self.inner.block_size()
        }
        fn optimal_io_size(&self) -> u32 {
            self.inner.optimal_io_size()
        }
        fn device_type(&self) -> crate::drive::DriveType {
            self.inner.device_type()
        }
        async fn read(&self, offset: u64, buf: &mut [u8]) -> DriveResult<usize> {
            self.inner.read(offset, buf).await
        }
        async fn write(&self, offset: u64, buf: &[u8]) -> DriveResult<usize> {
            self.written
                .fetch_add(buf.len() as u64, std::sync::atomic::Ordering::Relaxed);
            self.inner.write(offset, buf).await
        }
        async fn flush(&self) -> DriveResult<()> {
            self.inner.flush().await
        }
        async fn discard(&self, offset: u64, len: u64) -> DriveResult<()> {
            self.inner.discard(offset, len).await
        }
        async fn write_zeroes(&self, offset: u64, len: u64) -> DriveResult<()> {
            self.inner.write_zeroes(offset, len).await
        }
        fn smart_status(&self) -> DriveResult<crate::drive::SmartData> {
            self.inner.smart_status()
        }
    }

    /// #173: a first write to a fresh 1 MiB slot writes its data and zeroes
    /// the rest with the device's own zeroing (a punched hole here), not a
    /// megabyte of zeros: twenty first writes of 4 KiB cost about 80 KiB of
    /// writes, not 20 MiB. What the slot held before still never shows.
    #[tokio::test]
    async fn a_first_write_zeroes_its_slot_without_writing_a_megabyte() {
        let slot = 1024 * 1024u64;
        let path = std::env::temp_dir()
            .join("stormblock-redundancy-test")
            .join(format!("{}-zero.bin", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let path_str = path.to_str().unwrap().to_string();
        let dev: Arc<dyn BlockDevice> = Arc::new(
            FileDevice::open_with_capacity(&path_str, 64 << 20)
                .await
                .unwrap(),
        );
        // A previous tenant's bytes everywhere.
        let junk = vec![0xEEu8; 1 << 20];
        for i in 0..64u64 {
            dev.write(i << 20, &junk).await.unwrap();
        }
        let written = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let counted: Arc<dyn BlockDevice> = Arc::new(Counted {
            inner: dev,
            written: written.clone(),
        });
        let slab = Slab::format(counted, slot, StorageTier::Hot).await.unwrap();
        let mut registry = SlabRegistry::new();
        registry.add(slab);
        let gem: Shared<GlobalExtentMap> =
            Arc::new(crate::lockwatch::TrackedRwLock::new(GlobalExtentMap::new()));
        let reg: Shared<SlabRegistry> = Arc::new(crate::lockwatch::TrackedRwLock::new(registry));
        let v = volume(&gem, &reg, "none", slot);

        written.store(0, std::sync::atomic::Ordering::Relaxed);
        for e in 0..20u64 {
            v.write(e * slot + 8192, &[0x5A; 4096]).await.unwrap();
        }
        let w = written.load(std::sync::atomic::Ordering::Relaxed);
        assert!(
            w < 20 * 64 * 1024,
            "{w} bytes written for twenty 4 KiB first writes"
        );
        for e in 0..20u64 {
            let mut back = vec![0xFF; slot as usize];
            v.read(e * slot, &mut back).await.unwrap();
            assert!(
                back[..8192].iter().all(|&b| b == 0),
                "extent {e}: before the data"
            );
            assert!(
                back[8192..12288].iter().all(|&b| b == 0x5A),
                "extent {e}: the data"
            );
            assert!(
                back[12288..].iter().all(|&b| b == 0),
                "extent {e}: after the data"
            );
        }
        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn mirror_refused_without_enough_domains() {
        let slot = 4096u64;
        let (gem, reg, _ids, paths) = setup_slabs(1, slot).await;
        assert_eq!(reg.read().await.distinct_domains_with_space("drive"), 1);
        let v = volume(&gem, &reg, "mirror:2", slot);
        let err = v.write(0, &[1u8; 4096]).await.unwrap_err();
        assert!(err.to_string().contains("distinct"), "{err}");
        assert_eq!(v.extent_count().await, 0, "nothing half-mapped");
        assert_eq!(
            reg.read().await.total_free_slots(),
            reg.read().await.total_slots(),
            "nothing leaked"
        );
        cleanup(&paths);
    }

    #[tokio::test]
    async fn mirror_survives_a_lost_slab_and_resyncs() {
        let slot = 4096u64;
        let (gem, reg, ids, mut paths) = setup_slabs(2, slot).await;
        let v = volume(&gem, &reg, "mirror:2", slot);
        let datas: Vec<Vec<u8>> = (0..3).map(|i| pattern(10 + i, slot as usize)).collect();
        for (i, d) in datas.iter().enumerate() {
            v.write(i as u64 * slot, d).await.unwrap();
        }

        // The drive goes away.
        let lost = ids[0];
        reg.write().await.remove(&lost);

        for (i, d) in datas.iter().enumerate() {
            let mut back = vec![0u8; slot as usize];
            v.read(i as u64 * slot, &mut back).await.unwrap();
            assert_eq!(&back, d, "extent {i} still readable from the surviving leg");
        }
        let h = v.health().await;
        assert_eq!(h.state, HealthState::Degraded);
        assert_eq!(h.legs_missing, 3);
        assert_eq!(h.unreadable, 0);

        // A write while degraded lands on what is left.
        v.write(0, &pattern(99, slot as usize)).await.unwrap();

        // Replacement drive arrives; resync rebuilds onto it.
        let spare = add_slab(&reg, &mut paths, slot).await;
        let report = v.resync(false).await;
        assert_eq!(report.legs_rebuilt, 3, "{report:?}");
        assert_eq!(report.unrecoverable, 0);
        let h = v.health().await;
        assert_eq!(h.state, HealthState::Healthy, "{h:?}");
        for i in 0..3u64 {
            let l = loc(&gem, v.volume_id(), i).await;
            assert_eq!(l.leg_count(), 2);
            assert!(l.legs().all(|l| l.slab_id != lost));
            assert!(l.legs().any(|l| l.slab_id == spare));
            let want = if i == 0 {
                pattern(99, slot as usize)
            } else {
                datas[i as usize].clone()
            };
            for leg in l.legs() {
                assert_eq!(
                    raw(&reg, leg, slot as usize).await,
                    want,
                    "leg content after resync"
                );
            }
        }
        cleanup(&paths);
    }

    /// A write that lands while a resync is rebuilding reaches the rebuilt
    /// leg too (#146). The resync used to publish its new legs only at the
    /// end, after each extent's lock was released: a write in between went
    /// to the surviving leg alone, and the rebuilt one served the old data.
    #[tokio::test]
    async fn a_write_during_a_resync_reaches_the_rebuilt_leg() {
        let slot = 4096u64;
        let n = 32u64;
        let (gem, reg, ids, paths) = setup_slabs(3, slot).await;
        let v = volume(&gem, &reg, "mirror:2", slot);
        for i in 0..n {
            v.write(i * slot, &pattern(i as u8, slot as usize))
                .await
                .unwrap();
        }
        reg.write().await.remove(&ids[0]);

        // Slow enough that writes interleave with it: 16 slots a second,
        // two at a time.
        let throttle = Arc::new(crate::volume::throttle::Throttle::new(16 * slot));
        let opts = ResyncOptions {
            in_flight: 2,
            throttle: Some(throttle),
            ..Default::default()
        };
        let rv = v.clone();
        let resync = tokio::spawn(async move { rv.resync_with(&opts).await });
        let mut round = 0u8;
        // Counted by the write: on a slow drive a whole round outlasts it.
        let mut during = 0u32;
        while !resync.is_finished() {
            round = round.wrapping_add(1);
            for i in 0..n {
                v.write(
                    i * slot,
                    &pattern(round.wrapping_mul(31).wrapping_add(i as u8), slot as usize),
                )
                .await
                .unwrap();
                during += u32::from(!resync.is_finished());
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        let report = resync.await.unwrap();
        assert!(during > 0, "writes ran while the resync did");
        assert_eq!(report.unrecoverable, 0, "{report:?}");
        v.release_slots(&report.owed).await;
        assert_eq!(v.health().await.state, HealthState::Healthy);
        for i in 0..n {
            let want = pattern(round.wrapping_mul(31).wrapping_add(i as u8), slot as usize);
            let l = loc(&gem, v.volume_id(), i).await;
            assert_eq!(l.leg_count(), 2);
            for leg in l.legs() {
                assert_eq!(
                    raw(&reg, leg, slot as usize).await,
                    want,
                    "extent {i}: every leg has the last write"
                );
            }
        }
        cleanup(&paths);
    }

    /// A failed drive rules out that drive, not its shelf (#146). With two
    /// drives in shelf A and one each in B and C, a `mirror:2@shelf` leg or a
    /// `raid5:2+1@shelf` member on a failed drive in A is rebuilt onto the
    /// other drive in A — the only place a shelf-apart policy allows it. The
    /// failed drive's domain used to be compared at the policy's rung, which
    /// ruled out all of shelf A and left nowhere to go.
    #[tokio::test]
    async fn a_failed_drive_is_rebuilt_around_within_its_own_shelf() {
        let slot = 4096u64;
        let (gem, reg, ids, paths) = setup_slabs(4, slot).await;
        {
            let mut r = reg.write().await;
            for (id, d) in ids.iter().zip([
                "shelf=A/drive=a1",
                "shelf=A/drive=a2",
                "shelf=B/drive=b1",
                "shelf=C/drive=c1",
            ]) {
                r.set_domain(*id, FailureDomain::parse(d).unwrap());
            }
        }
        let m = volume(&gem, &reg, "mirror:2@shelf", slot);
        let p = volume(&gem, &reg, "raid5:2+1@shelf", slot);
        for i in 0..8u64 {
            m.write(i * slot, &pattern(i as u8, slot as usize))
                .await
                .unwrap();
            p.write(i * slot, &pattern(100 + i as u8, slot as usize))
                .await
                .unwrap();
        }
        // Whichever drive in A holds more of them fails.
        async fn on_slab(gem: &Shared<GlobalExtentMap>, s: SlabId) -> usize {
            let g = gem.read().await;
            g.slab_extents(s).len() + g.slab_parity(s).len()
        }
        let (a1, a2) = (ids[0], ids[1]);
        let (bad, good) = if on_slab(&gem, a1).await >= on_slab(&gem, a2).await {
            (a1, a2)
        } else {
            (a2, a1)
        };
        assert!(on_slab(&gem, bad).await > 0);
        m.set_failed_slabs([bad]);
        p.set_failed_slabs([bad]);
        assert_ne!(m.health().await.state, HealthState::Healthy);

        for v in [&m, &p] {
            let r = v.resync(false).await;
            assert!(r.errors.is_empty(), "{r:?}");
            assert_eq!(v.health().await.state, HealthState::Healthy, "{r:?}");
            let g = gem.read().await;
            assert!(g
                .get_volume_map(&v.volume_id())
                .unwrap()
                .all_legs()
                .all(|l| l.slab_id != bad));
        }
        assert!(
            on_slab(&gem, good).await > 0,
            "the rebuilt members went to the other drive in A"
        );
        for i in 0..8u64 {
            let mut back = vec![0u8; slot as usize];
            m.read(i * slot, &mut back).await.unwrap();
            assert_eq!(back, pattern(i as u8, slot as usize));
            p.read(i * slot, &mut back).await.unwrap();
            assert_eq!(back, pattern(100 + i as u8, slot as usize));
        }
        cleanup(&paths);
    }

    /// `margin` is how many more losses the least protected extent can take.
    #[tokio::test]
    async fn margin_counts_what_the_weakest_extent_can_still_lose() {
        let slot = 4096u64;
        let (gem, reg, ids, paths) = setup_slabs(3, slot).await;
        let m3 = volume(&gem, &reg, "mirror:3", slot);
        let p = volume(&gem, &reg, "raid5:2+1", slot);
        let plain = volume(&gem, &reg, "none", slot);
        for i in 0..4u64 {
            m3.write(i * slot, &pattern(1, slot as usize))
                .await
                .unwrap();
            p.write(i * slot, &pattern(2, slot as usize)).await.unwrap();
            plain
                .write(i * slot, &pattern(3, slot as usize))
                .await
                .unwrap();
        }
        assert_eq!(m3.health().await.margin, 2);
        assert_eq!(p.health().await.margin, 1);
        assert_eq!(plain.health().await.margin, 0);
        reg.write().await.remove(&ids[0]);
        assert_eq!(m3.health().await.margin, 1);
        assert_eq!(
            p.health().await.margin,
            0,
            "one more loss and a stripe is gone"
        );
        cleanup(&paths);
    }

    /// Slabs on emulated drives that can be failed on command (#308).
    async fn emulated_slabs(
        n: usize,
        slot_size: u64,
    ) -> (
        Shared<GlobalExtentMap>,
        Shared<SlabRegistry>,
        Vec<SlabId>,
        Vec<String>,
    ) {
        let mut registry = SlabRegistry::new();
        let (mut ids, mut names) = (Vec::new(), Vec::new());
        for _ in 0..n {
            let name = format!("t308-{}", uuid::Uuid::new_v4().simple());
            let spec =
                crate::drive::emulated::EmulatedSpec::parse(&format!("emulated://{name}?size=8M"))
                    .unwrap()
                    .unwrap();
            let dev = crate::drive::emulated::open(&spec).unwrap();
            let slab = Slab::format(Arc::new(dev), slot_size, StorageTier::Hot)
                .await
                .unwrap();
            ids.push(slab.slab_id());
            registry.add(slab);
            names.push(name);
        }
        (
            Arc::new(crate::lockwatch::TrackedRwLock::new(GlobalExtentMap::new())),
            Arc::new(crate::lockwatch::TrackedRwLock::new(registry)),
            ids,
            names,
        )
    }

    /// #308: a mirror's drive fails between writes, and the flush is the
    /// first I/O to reach it. The flush degrades that leg and succeeds on the
    /// other; the data reads back. An unreplicated volume's flush on a failed
    /// drive, and a mirror with no leg left, still fail.
    #[tokio::test]
    async fn a_flush_to_a_failed_leg_degrades_the_mirror_not_the_volume() {
        let slot = 4096u64;
        let (gem, reg, ids, names) = emulated_slabs(2, slot).await;
        let v = volume(&gem, &reg, "mirror:2", slot);
        for i in 0..4u64 {
            v.write(i * slot, &pattern(i as u8 + 1, slot as usize))
                .await
                .unwrap();
        }
        assert_eq!(v.health().await.state, HealthState::Healthy);

        // The drive under one leg dies; nothing has noticed yet.
        assert!(crate::drive::emulated::set_failed(&names[1], true));
        assert_eq!(
            v.health().await.state,
            HealthState::Healthy,
            "not noticed before any I/O"
        );
        v.flush()
            .await
            .expect("the flush completes on the surviving leg");
        let h = v.health().await;
        assert_eq!(h.state, HealthState::Degraded, "{h:?}");
        assert_eq!(h.failed_slabs, vec![ids[1]]);
        for i in 0..4u64 {
            let mut back = vec![0u8; slot as usize];
            v.read(i * slot, &mut back).await.unwrap();
            assert_eq!(back, pattern(i as u8 + 1, slot as usize));
        }
        // Writes and flushes go on, on the one leg.
        v.write(0, &pattern(9, slot as usize)).await.unwrap();
        v.flush().await.unwrap();

        // The other drive too: nothing is left to flush to.
        assert!(crate::drive::emulated::set_failed(&names[0], true));
        v.write(slot * 8, &pattern(7, slot as usize)).await.ok();
        assert!(v.flush().await.is_err(), "no leg left: the flush fails");

        // An unreplicated volume on a failed drive fails its flush.
        let (g2, r2, _, n2) = emulated_slabs(1, slot).await;
        let plain = volume(&g2, &r2, "none", slot);
        plain.write(0, &pattern(3, slot as usize)).await.unwrap();
        crate::drive::emulated::set_failed(&n2[0], true);
        assert!(
            plain.flush().await.is_err(),
            "no redundancy: the error is the volume's"
        );
    }

    #[tokio::test]
    async fn failed_slab_is_skipped_until_resync_clears_it() {
        let slot = 4096u64;
        let (gem, reg, ids, mut paths) = setup_slabs(2, slot).await;
        let v = volume(&gem, &reg, "mirror:2", slot);
        v.write(0, &pattern(1, slot as usize)).await.unwrap();
        let before = loc(&gem, v.volume_id(), 0).await;

        // A write failed there (simulated): stop trusting it.
        let bad = ids[1];
        v.set_failed_slabs([bad]);
        assert_eq!(v.health().await.state, HealthState::Degraded);

        // Writes now go only to the good leg; the bad one goes stale.
        let newer = pattern(2, slot as usize);
        v.write(0, &newer).await.unwrap();
        let good = before.legs().find(|l| l.slab_id != bad).unwrap();
        let stale = before.legs().find(|l| l.slab_id == bad).unwrap();
        assert_eq!(raw(&reg, good, slot as usize).await, newer);
        assert_ne!(
            raw(&reg, stale, slot as usize).await,
            newer,
            "failed leg must not be written"
        );
        let mut back = vec![0u8; slot as usize];
        v.read(0, &mut back).await.unwrap();
        assert_eq!(back, newer, "reads never touch the failed leg");

        // New extents avoid it too.
        let (_, _, _, _) = (&gem, &reg, &ids, &paths);
        let spare = add_slab(&reg, &mut paths, slot).await;
        v.write(slot, &pattern(3, slot as usize)).await.unwrap();
        let l1 = loc(&gem, v.volume_id(), 1).await;
        assert!(l1.legs().all(|l| l.slab_id != bad));
        assert!(l1.legs().any(|l| l.slab_id == spare));

        let report = v.resync(false).await;
        assert_eq!(report.legs_rebuilt, 1, "{report:?}");
        assert_eq!(report.slabs_cleared, vec![bad]);
        assert!(v.failed_slabs().is_empty());
        assert_eq!(v.health().await.state, HealthState::Healthy);
        cleanup(&paths);
    }

    #[tokio::test]
    async fn parity_2p1_keeps_parity_true_and_reconstructs() {
        let slot = 4096u64;
        let (gem, reg, _ids, mut paths) = setup_slabs(3, slot).await;
        let v = volume(&gem, &reg, "raid5:2+1", slot);
        let a = pattern(1, slot as usize);
        let b = pattern(2, slot as usize);
        v.write(0, &a).await.unwrap();
        v.write(slot, &b).await.unwrap();

        let la = loc(&gem, v.volume_id(), 0).await;
        let lb = loc(&gem, v.volume_id(), 1).await;
        let g = gem
            .read()
            .await
            .lookup_parity(v.volume_id(), 0)
            .unwrap()
            .clone();
        assert_eq!(g.legs.len(), 1);
        assert_eq!(g.data_width, 2);
        let mut slabs = vec![la.slab_id, lb.slab_id, g.legs[0].slab_id];
        slabs.sort_by_key(|s| s.0);
        slabs.dedup();
        assert_eq!(slabs.len(), 3, "data and parity on three different slabs");

        let xor = |x: &[u8], y: &[u8]| -> Vec<u8> { x.iter().zip(y).map(|(p, q)| p ^ q).collect() };
        assert_eq!(
            raw(&reg, g.legs[0], slot as usize).await,
            xor(&a, &b),
            "P = A ^ B"
        );
        assert_eq!(v.physical().await, 3 * slot);

        // A partial overwrite is folded into parity read-modify-write.
        let mut a2 = a.clone();
        a2[1024..2048].copy_from_slice(&[0x5A; 1024]);
        v.write(1024, &[0x5A; 1024]).await.unwrap();
        assert_eq!(raw(&reg, la.primary(), slot as usize).await, a2);
        assert_eq!(
            raw(&reg, g.legs[0], slot as usize).await,
            xor(&a2, &b),
            "P follows the delta"
        );

        // Lose the slab holding A: A comes back from B and P.
        reg.write().await.remove(&la.slab_id);
        let mut back = vec![0u8; slot as usize];
        v.read(0, &mut back).await.unwrap();
        assert_eq!(back, a2, "reconstructed from the stripe");
        let h = v.health().await;
        assert_eq!(h.state, HealthState::Degraded, "{h:?}");
        assert_eq!(h.unreadable, 0);

        // A write to the degraded member rebuilds it on the way through.
        let spare = add_slab(&reg, &mut paths, slot).await;
        v.write(0, &[0x77; 512]).await.unwrap();
        let la2 = loc(&gem, v.volume_id(), 0).await;
        assert_eq!(la2.slab_id, spare, "member rebuilt onto the spare");
        let mut a3 = a2.clone();
        a3[..512].copy_from_slice(&[0x77; 512]);
        assert_eq!(raw(&reg, la2.primary(), slot as usize).await, a3);
        assert_eq!(raw(&reg, g.legs[0], slot as usize).await, xor(&a3, &b));
        assert_eq!(v.health().await.state, HealthState::Healthy);

        // And a full resync with verify leaves everything consistent.
        let report = v.resync(true).await;
        assert_eq!(report.unrecoverable, 0, "{report:?}");
        assert_eq!(report.parity_verified, 1);
        cleanup(&paths);
    }

    /// A file device whose next read stops until let go: an I/O caught
    /// between finding its slots and using them (#240).
    struct Gated(
        Arc<dyn BlockDevice>,
        Arc<(
            std::sync::atomic::AtomicBool,
            tokio::sync::Notify,
            tokio::sync::Notify,
        )>,
    );

    #[async_trait]
    impl BlockDevice for Gated {
        fn id(&self) -> &DeviceId {
            self.0.id()
        }
        fn capacity_bytes(&self) -> u64 {
            self.0.capacity_bytes()
        }
        fn block_size(&self) -> u32 {
            self.0.block_size()
        }
        fn optimal_io_size(&self) -> u32 {
            self.0.optimal_io_size()
        }
        fn device_type(&self) -> DriveType {
            self.0.device_type()
        }
        async fn read(&self, offset: u64, buf: &mut [u8]) -> DriveResult<usize> {
            if self.1 .0.swap(false, Ordering::SeqCst) {
                self.1 .1.notify_one();
                self.1 .2.notified().await;
            }
            self.0.read(offset, buf).await
        }
        async fn write(&self, offset: u64, buf: &[u8]) -> DriveResult<usize> {
            self.0.write(offset, buf).await
        }
        async fn flush(&self) -> DriveResult<()> {
            self.0.flush().await
        }
        async fn discard(&self, offset: u64, len: u64) -> DriveResult<()> {
            self.0.discard(offset, len).await
        }
        fn smart_status(&self) -> DriveResult<SmartData> {
            self.0.smart_status()
        }
    }

    /// #240: a drain moving a parity leg while a stripe's read-modify-write
    /// is in flight. The write has found the stripe (its member and its
    /// parity leg) and is inside the device reading the member's old bytes
    /// when the move runs. Without the stripe fenced, the move copies the
    /// parity, points the map at the copy and lets the old leg go, and the
    /// write then folds its delta into the leg it found: the copy's parity
    /// is stale, and the member it protects reconstructs wrong. With it, the
    /// move finds the leg busy until the write is done.
    ///
    /// `FENCE_OFF_240=1` runs it without the fence, to see the loss.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_parity_leg_is_not_moved_under_a_stripe_write() {
        if std::env::var("FENCE_OFF_240").is_ok() {
            crate::volume::fence::OFF.store(true, Ordering::Relaxed);
        }
        let slot = 4096u64;
        let gate = Arc::new((
            std::sync::atomic::AtomicBool::new(false),
            tokio::sync::Notify::new(),
            tokio::sync::Notify::new(),
        ));
        let dir = tempfile::tempdir().unwrap();
        let mut registry = SlabRegistry::new();
        // Three slabs for the stripe, a fourth for the parity leg to move to.
        for i in 0..4 {
            let path = dir
                .path()
                .join(format!("slab-{i}.bin"))
                .display()
                .to_string();
            let dev = FileDevice::open_with_capacity(&path, 8 * 1024 * 1024)
                .await
                .unwrap();
            let dev: Arc<dyn BlockDevice> = Arc::new(Gated(Arc::new(dev), gate.clone()));
            registry.add(Slab::format(dev, slot, StorageTier::Hot).await.unwrap());
        }
        let gem: Shared<GlobalExtentMap> =
            Arc::new(crate::lockwatch::TrackedRwLock::new(GlobalExtentMap::new()));
        let reg: Shared<SlabRegistry> = Arc::new(crate::lockwatch::TrackedRwLock::new(registry));
        let v = volume(&gem, &reg, "raid5:2+1", slot);
        let a = pattern(1, slot as usize);
        let b = pattern(2, slot as usize);
        v.write(0, &a).await.unwrap();
        v.write(slot, &b).await.unwrap();
        let p_slab = gem
            .read()
            .await
            .lookup_parity(v.volume_id(), 0)
            .unwrap()
            .legs[0]
            .slab_id;

        // The write, stopped inside the device reading member 0's old bytes.
        gate.0.store(true, Ordering::SeqCst);
        let writer = {
            let v = v.clone();
            // A whole block: a shorter write is padded with a read first,
            // and that read, not the stripe's, would meet the gate.
            tokio::spawn(async move { v.write(0, &[0x5A; 4096]).await })
        };
        gate.1.notified().await;

        // The drain's move of the parity leg, meanwhile.
        let engine = crate::placement::PlacementEngine::new();
        let first = {
            let mut g = gem.write().await;
            let mut r = reg.write().await;
            engine
                .migrate_parity_leg_at(&mut g, &mut r, v.volume_id(), 0, p_slab, "drive")
                .await
                .map(|_| ())
        };
        gate.2.notify_one();
        writer.await.unwrap().unwrap();
        if crate::volume::fence::OFF.load(Ordering::Relaxed) {
            assert!(
                first.is_ok(),
                "without the fence the move goes ahead: {first:?}"
            );
        } else {
            assert!(
                matches!(first, Err(crate::placement::PlacementError::Busy { .. })),
                "the stripe's write holds its parity leg: {first:?}"
            );
            // Once it is done, the move goes ahead.
            let mut g = gem.write().await;
            let mut r = reg.write().await;
            engine
                .migrate_parity_leg_at(&mut g, &mut r, v.volume_id(), 0, p_slab, "drive")
                .await
                .map(|_| ())
                .unwrap();
        }

        let g = gem
            .read()
            .await
            .lookup_parity(v.volume_id(), 0)
            .unwrap()
            .clone();
        assert_ne!(g.legs[0].slab_id, p_slab, "the parity leg moved");
        let a2 = vec![0x5A; slot as usize];
        let xor = |x: &[u8], y: &[u8]| -> Vec<u8> { x.iter().zip(y).map(|(p, q)| p ^ q).collect() };
        assert_eq!(
            raw(&reg, g.legs[0], slot as usize).await,
            xor(&a2, &b),
            "P = A' ^ B on the moved leg"
        );
        // And member 0 reconstructs from it.
        let la = loc(&gem, v.volume_id(), 0).await;
        reg.write().await.remove(&la.slab_id);
        let mut back = vec![0u8; slot as usize];
        v.read(0, &mut back).await.unwrap();
        assert_eq!(back, a2, "member 0 rebuilt from B and the moved parity");
    }

    #[tokio::test]
    async fn parity_discard_updates_parity_and_frees_an_empty_stripe() {
        let slot = 4096u64;
        let (gem, reg, _ids, paths) = setup_slabs(3, slot).await;
        let free_before = reg.read().await.total_free_slots();
        let v = volume(&gem, &reg, "raid5:2+1", slot);
        let a = pattern(1, slot as usize);
        let b = pattern(2, slot as usize);
        v.write(0, &a).await.unwrap();
        v.write(slot, &b).await.unwrap();
        let g = gem
            .read()
            .await
            .lookup_parity(v.volume_id(), 0)
            .unwrap()
            .clone();

        v.discard(slot, slot).await.unwrap();
        assert_eq!(
            raw(&reg, g.legs[0], slot as usize).await,
            a,
            "P = A ^ 0 after B is discarded"
        );
        assert_eq!(v.extent_count().await, 1);

        v.discard(0, slot).await.unwrap();
        assert!(
            gem.read().await.lookup_parity(v.volume_id(), 0).is_none(),
            "empty stripe has no parity"
        );
        assert_eq!(
            reg.read().await.total_free_slots(),
            free_before,
            "everything returned"
        );
        cleanup(&paths);
    }

    #[tokio::test]
    async fn parity_clone_copies_its_own_parity_on_write() {
        let slot = 4096u64;
        let (gem, reg, _ids, paths) = setup_slabs(4, slot).await;
        let v = volume(&gem, &reg, "raid5:2+1", slot);
        let a = pattern(1, slot as usize);
        let b = pattern(2, slot as usize);
        v.write(0, &a).await.unwrap();
        v.write(slot, &b).await.unwrap();
        let src_parity = gem
            .read()
            .await
            .lookup_parity(v.volume_id(), 0)
            .unwrap()
            .clone();

        let snap = {
            let mut g = gem.write().await;
            let mut r = reg.write().await;
            crate::volume::snapshot::create_snapshot(
                v.volume_id(),
                "snap",
                64 * 1024 * 1024,
                slot,
                &mut g,
                &mut r,
            )
            .await
            .unwrap()
        };
        let c = Arc::new(ThinVolumeHandle::with_redundancy(
            snap,
            gem.clone(),
            reg.clone(),
            PlacementPolicy::default(),
            v.redundancy(),
        ));
        assert_eq!(
            gem.read()
                .await
                .lookup_parity(c.volume_id(), 0)
                .unwrap()
                .ref_count,
            2
        );

        let cc = pattern(7, slot as usize);
        c.write(0, &cc).await.unwrap();

        let xor = |x: &[u8], y: &[u8]| -> Vec<u8> { x.iter().zip(y).map(|(p, q)| p ^ q).collect() };
        let cg = gem
            .read()
            .await
            .lookup_parity(c.volume_id(), 0)
            .unwrap()
            .clone();
        assert_ne!(cg.legs, src_parity.legs, "the clone got its own parity");
        assert_eq!(cg.ref_count, 1);
        assert_eq!(raw(&reg, cg.legs[0], slot as usize).await, xor(&cc, &b));
        let sg = gem
            .read()
            .await
            .lookup_parity(v.volume_id(), 0)
            .unwrap()
            .clone();
        assert_eq!(sg.legs, src_parity.legs);
        assert_eq!(sg.ref_count, 1, "source's parity is exclusive again");
        assert_eq!(
            raw(&reg, sg.legs[0], slot as usize).await,
            xor(&a, &b),
            "source parity untouched"
        );

        let mut back = vec![0u8; slot as usize];
        v.read(0, &mut back).await.unwrap();
        assert_eq!(back, a);
        c.read(0, &mut back).await.unwrap();
        assert_eq!(back, cc);
        cleanup(&paths);
    }

    #[tokio::test]
    async fn raid6_reconstructs_two_lost_members_and_resyncs() {
        let slot = 4096u64;
        let (gem, reg, _ids, mut paths) = setup_slabs(5, slot).await;
        let v = volume(&gem, &reg, "raid6:3+2", slot);
        let datas: Vec<Vec<u8>> = (0..3).map(|i| pattern(20 + i, slot as usize)).collect();
        for (i, d) in datas.iter().enumerate() {
            v.write(i as u64 * slot, d).await.unwrap();
        }
        let g = gem
            .read()
            .await
            .lookup_parity(v.volume_id(), 0)
            .unwrap()
            .clone();
        assert_eq!(g.legs.len(), 2);

        let l0 = loc(&gem, v.volume_id(), 0).await;
        let l1 = loc(&gem, v.volume_id(), 1).await;
        reg.write().await.remove(&l0.slab_id);
        reg.write().await.remove(&l1.slab_id);
        for (i, d) in datas.iter().enumerate() {
            let mut back = vec![0u8; slot as usize];
            v.read(i as u64 * slot, &mut back).await.unwrap();
            assert_eq!(&back, d, "member {i} with two members lost");
        }
        let h = v.health().await;
        assert_eq!(h.state, HealthState::Degraded, "{h:?}");

        add_slab(&reg, &mut paths, slot).await;
        add_slab(&reg, &mut paths, slot).await;
        let report = v.resync(false).await;
        assert_eq!(report.legs_rebuilt, 2, "{report:?}");
        assert_eq!(v.health().await.state, HealthState::Healthy);
        for (i, d) in datas.iter().enumerate() {
            let l = loc(&gem, v.volume_id(), i as u64).await;
            assert_eq!(raw(&reg, l.primary(), slot as usize).await, d.clone());
        }
        cleanup(&paths);
    }

    /// #159: an `ec:4+3` volume over seven slabs, each member and leg on its
    /// own: written, three slabs lost (two members, one leg), every byte read
    /// back, rebuilt onto three new slabs, and healthy.
    #[tokio::test]
    async fn ec_4_3_reconstructs_three_lost_shards_and_resyncs() {
        let slot = 4096u64;
        let (gem, reg, _ids, mut paths) = setup_slabs(7, slot).await;
        let v = volume(&gem, &reg, "ec:4+3", slot);
        let datas: Vec<Vec<u8>> = (0..4).map(|i| pattern(70 + i, slot as usize)).collect();
        for (i, d) in datas.iter().enumerate() {
            v.write(i as u64 * slot, d).await.unwrap();
        }
        // A partial rewrite: the legs follow by delta.
        let mut d2 = datas[2].clone();
        d2[100..700].fill(0xC3);
        v.write(2 * slot + 100, &d2[100..700]).await.unwrap();
        let datas = vec![datas[0].clone(), datas[1].clone(), d2, datas[3].clone()];
        let g = gem
            .read()
            .await
            .lookup_parity(v.volume_id(), 0)
            .unwrap()
            .clone();
        assert_eq!(g.legs.len(), 3);
        let members: Vec<Vec<u8>> = datas.clone();
        let refs: Vec<Option<&[u8]>> = members.iter().map(|m| Some(m.as_slice())).collect();
        let want = stripe::compute_parity(&refs, slot as usize, 3);
        for (j, leg) in g.legs.iter().enumerate() {
            assert_eq!(
                raw(&reg, *leg, slot as usize).await,
                want[j],
                "leg {j} on disk is the Cauchy row"
            );
        }

        let l0 = loc(&gem, v.volume_id(), 0).await;
        let l3 = loc(&gem, v.volume_id(), 3).await;
        reg.write().await.remove(&l0.slab_id);
        reg.write().await.remove(&l3.slab_id);
        reg.write().await.remove(&g.legs[1].slab_id);
        for (i, d) in datas.iter().enumerate() {
            let mut back = vec![0u8; slot as usize];
            v.read(i as u64 * slot, &mut back).await.unwrap();
            assert_eq!(&back, d, "member {i} with three shards lost");
        }
        assert_eq!(v.health().await.state, HealthState::Degraded);

        for _ in 0..3 {
            add_slab(&reg, &mut paths, slot).await;
        }
        let report = v.resync(false).await;
        assert_eq!(report.legs_rebuilt, 3, "{report:?}");
        assert_eq!(v.health().await.state, HealthState::Healthy);
        for (i, d) in datas.iter().enumerate() {
            let l = loc(&gem, v.volume_id(), i as u64).await;
            assert_eq!(
                raw(&reg, l.primary(), slot as usize).await,
                d.clone(),
                "member {i} rebuilt"
            );
        }
        let g = gem
            .read()
            .await
            .lookup_parity(v.volume_id(), 0)
            .unwrap()
            .clone();
        for (j, leg) in g.legs.iter().enumerate() {
            assert_eq!(
                raw(&reg, *leg, slot as usize).await,
                want[j],
                "leg {j} rebuilt"
            );
        }
        cleanup(&paths);
    }

    #[tokio::test]
    async fn slot_tables_rebuild_legs_and_parity() {
        let slot = 4096u64;
        let (gem, reg, _ids, paths) = setup_slabs(3, slot).await;
        let m = volume(&gem, &reg, "mirror:2", slot);
        m.write(0, &pattern(1, slot as usize)).await.unwrap();
        let p = volume(&gem, &reg, "raid5:2+1", slot);
        p.write(0, &pattern(2, slot as usize)).await.unwrap();
        p.write(slot, &pattern(3, slot as usize)).await.unwrap();

        let rebuilt = {
            let r = reg.read().await;
            GlobalExtentMap::rebuild_from_slabs(r.iter()).await.unwrap()
        };
        let ml = rebuilt.lookup(m.volume_id(), 0).unwrap();
        assert_eq!(ml.leg_count(), 2);
        assert!(ml.same_slots(&loc(&gem, m.volume_id(), 0).await));
        let pg = rebuilt.lookup_parity(p.volume_id(), 0).unwrap();
        assert_eq!(
            pg.legs,
            gem.read()
                .await
                .lookup_parity(p.volume_id(), 0)
                .unwrap()
                .legs
        );
        cleanup(&paths);
    }
}

#[cfg(test)]
mod write_grid_tests {
    use super::grid_over;

    /// #682: a volume's grid from its slabs' grids and where their slots
    /// start.
    #[test]
    fn a_volume_takes_the_grid_its_slabs_share() {
        const MIB: u64 = 1 << 20;
        let s768: u32 = 768 * 1024;
        // One slab on a 3+1 set of 256 KiB units, slots of 3 MiB: 768 KiB.
        assert_eq!(grid_over(3 * MIB, [(s768, 3 * MIB)].into_iter()), s768);
        // A plain-drive slab beside it asks nothing.
        assert_eq!(
            grid_over(3 * MIB, [(s768, 3 * MIB), (0, MIB)].into_iter()),
            s768
        );
        // A slot not a whole number of stripes (a 1 MiB slot): none.
        assert_eq!(grid_over(MIB, [(s768, 0)].into_iter()), 0);
        // Slots that do not start on the stripe: that slab is left out.
        assert_eq!(grid_over(3 * MIB, [(s768, MIB)].into_iter()), 0);
        // Two sets: the least common multiple, when a slot holds it.
        assert_eq!(
            grid_over(4 * MIB, [(MIB as u32, 0), (2 * MIB as u32, 0)].into_iter()),
            2 * MIB as u32
        );
        assert_eq!(
            grid_over(3 * MIB, [(s768, 0), (MIB as u32, 0)].into_iter()),
            3 * MIB as u32
        );
        assert_eq!(
            grid_over(2 * MIB, [(s768, 0), (MIB as u32, 0)].into_iter()),
            0
        );
        assert_eq!(grid_over(MIB, std::iter::empty()), 0);
    }

    #[test]
    fn a_kernel_grid_is_whole_blocks_and_a_partition_starts_on_it() {
        use crate::drive::grid_if_aligned;
        assert_eq!(grid_if_aligned(786432, 4096, 0), 786432);
        assert_eq!(grid_if_aligned(786432, 4096, 2 * 786432), 786432);
        assert_eq!(
            grid_if_aligned(786432, 4096, 1 << 20),
            0,
            "a partition off the stripe"
        );
        assert_eq!(grid_if_aligned(4096, 4096, 0), 0, "one block is no grid");
        assert_eq!(grid_if_aligned(0, 512, 0), 0);
        assert_eq!(grid_if_aligned(6000, 4096, 0), 0);
    }
}
