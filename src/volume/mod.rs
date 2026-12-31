//! Volume manager — thin provisioning, COW snapshots, slab-based allocation.
//!
//! The `VolumeManager` coordinates thin volumes on top of slab-backed storage.
//! Each `ThinVolume` implements `BlockDevice`, so target protocols
//! (NVMe-oF, iSCSI) see volumes as plain block devices.

pub mod read_cache;
pub mod catalog;
#[cfg(feature = "stormfs-data")]
pub mod chunk;
pub mod extent;
pub mod fence;
pub mod gem;
pub mod metadata;
pub mod metav2;
pub mod mirror;
mod persist_v2;
pub mod redundancy;
pub mod thin;
pub mod snapshot;
pub mod compose;
pub mod disk;
pub mod stripe;
pub mod stripelog;
#[cfg(feature = "stormfs-data")]
pub mod versioned;
pub mod gc;
pub mod extable;
pub mod erase;
pub mod bgio;
pub mod digest;
pub mod derived;
#[cfg(test)]
mod scheme_tests;
pub mod holds;
pub mod source;
pub mod pressure;
pub mod relocate;
pub mod rollback;
pub mod synonym;
pub mod target;
pub mod throttle;

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;

use crate::drive::{BlockDevice, DriveError};
use crate::drive::slab::{Slab, SlabId, SlabRole};
use crate::drive::slab_registry::SlabRegistry;
use crate::placement::topology::StorageTier;
use crate::raid::RaidArrayId;

pub use extent::{ExtentAllocator, VolumeId, DEFAULT_EXTENT_SIZE};
pub use metadata::{Access, FsInfo, MetadataStore, Retention};
pub use synonym::{Synonym, SynonymError, SynonymStore, Target as SynonymTarget};
pub use thin::{Lba, ThinVolume, ThinVolumeHandle, VolumeError, PlacementPolicy, VolumeHealth, HealthState, ResyncReport, ResyncOptions, ResyncCheckpoint};
pub use redundancy::{Redundancy, RedundancyPolicy};

/// What a restripe did.
#[derive(Debug, Clone, serde::Serialize)]
pub struct RestripeReport {
    pub extents_copied: usize,
    pub slots_released: usize,
    pub redundancy: String,
}

/// Everything a volume is created with beyond a name and a size.
///
/// `placement.role` is not read here: the role a volume is created in comes
/// from `role`, so that "the caller did not say" is distinguishable from
/// "the caller said system" (#93).
#[derive(Debug, Clone, Default)]
pub struct CreateOptions {
    pub redundancy: RedundancyPolicy,
    pub placement: PlacementPolicy,
    /// Which half of the node's storage to place in. `None` asks the node:
    /// system where it has a system slab, otherwise the role it does have.
    pub role: Option<SlabRole>,
    /// The size of the volume's extents (#156), fixed for its life. `None`:
    /// [`BULK_EXTENT`] for a volume of [`BULK_FROM`] or more where the node
    /// has a pool of that size in the role, else the node's default.
    pub extent_size: Option<u64>,
    /// The volume's id, when it must be a given one: a release's golden
    /// staged on a node keeps the id the release gave it, which is what
    /// `slab holds` compares (#122). `None`: a fresh id.
    pub id: Option<VolumeId>,
    /// The namespace the volume belongs to (#408). `None`: the default.
    pub namespace: Option<String>,
}

/// The bulk extent size (#156, owner 2026-10-05: 8 MiB rather than 64).
pub const BULK_EXTENT: u64 = 8 << 20;
/// Volumes this large or larger are bulk when nothing says otherwise.
pub const BULK_FROM: u64 = 64 << 30;

impl CreateOptions {
    pub fn redundant(policy: RedundancyPolicy) -> Self {
        CreateOptions { redundancy: policy, ..Default::default() }
    }

    /// Place this volume in the node's data slabs — identity and state,
    /// which no install may reformat (#88).
    pub fn in_role(mut self, role: SlabRole) -> Self {
        self.role = Some(role);
        self
    }

    /// Every extent on this slab (#150). The role is the slab's.
    pub fn pinned_to(slab: SlabId) -> Self {
        CreateOptions {
            placement: PlacementPolicy { pinned: Some(slab), ..Default::default() },
            ..Default::default()
        }
    }

    /// Place in `role` when one was named, and let the node decide otherwise.
    pub fn in_role_opt(mut self, role: Option<SlabRole>) -> Self {
        self.role = role;
        self
    }

    /// Extents of this size (#156); `None` lets the node choose.
    pub fn with_extent_size(mut self, size: Option<u64>) -> Self {
        self.extent_size = size;
        self
    }
}
pub use gem::GlobalExtentMap;

/// Default slot size for slabs created via add_backing_device.
pub const DEFAULT_SLOT_SIZE: u64 = crate::drive::slab::DEFAULT_SLOT_SIZE;

/// What moving a volume between tiers did.
#[derive(Debug, Default)]
pub struct RetierReport {
    /// Extents nothing else referenced: relocated, and the space given back.
    pub moved: usize,
    /// Extents shared with another volume: copied, the original left in place.
    pub copied: usize,
    /// Extents already on the destination.
    pub already: usize,
    pub failed: usize,
    pub destination: SlabId,
}

/// What an adoption found and what it did with it.
#[derive(Debug, Default)]
pub struct AdoptReport {
    /// Slabs newly attached: id, the partition they were found in, role.
    pub slabs: Vec<(SlabId, String, String)>,
    /// Volumes now addressable: id, name, virtual size.
    pub volumes: Vec<(VolumeId, String, u64)>,
    /// Slabs this engine already had.
    pub already_attached: usize,
    /// Volumes this engine already knew.
    pub already_known: usize,
}

/// Manages volumes, slab allocation, and snapshots.
/// Which of a volume's failed legs came back when it was asked to try again.
#[derive(Debug, Clone, serde::Serialize)]
pub struct ClearFailedReport {
    pub cleared: Vec<String>,
    pub still_failed: Vec<String>,
}

/// How much room one slab's volume record needs against what it has.
#[derive(Debug, Clone, serde::Serialize)]
pub struct MetadataPressure {
    pub slab_id: String,
    pub volumes: usize,
    pub needed_bytes: u64,
    pub capacity_bytes: u64,
    pub fits: bool,
    /// This slab's own region filled while the data directory's
    /// `metadata.v2` took the record (#583): its copy is behind, the record
    /// is durable, and the region is written whole again once the node holds
    /// a fifth fewer volumes, or at a restart (#587).
    pub stale: bool,
}

/// A metadata persist in progress, as `/debug/locks` and the API watchdog
/// report it (#358): which generation, what it is doing, for how long, and
/// whether its caller holds the volume manager's lock meanwhile (every
/// create, clone, delete and seal does). A request stalled behind the manager
/// then says what holds it, instead of only "HELD".
#[derive(Debug, Clone)]
pub struct PersistActivity {
    pub generation: u64,
    pub phase: &'static str,
    pub secs: f64,
    pub slabs: usize,
    pub holds_manager: bool,
}

fn persists() -> &'static std::sync::Mutex<Vec<(u64, std::time::Instant, &'static str, usize, bool)>> {
    static P: std::sync::OnceLock<std::sync::Mutex<Vec<(u64, std::time::Instant, &'static str, usize, bool)>>> =
        std::sync::OnceLock::new();
    P.get_or_init(Default::default)
}

/// Every persist running now, oldest first.
pub fn persists_in_progress() -> Vec<PersistActivity> {
    let p = persists().lock().unwrap_or_else(|e| e.into_inner());
    p.iter()
        .map(|(g, t, phase, slabs, held)| PersistActivity {
            generation: *g,
            phase,
            secs: t.elapsed().as_secs_f64(),
            slabs: *slabs,
            holds_manager: *held,
        })
        .collect()
}

/// One persist's entry in [`persists_in_progress`], gone when it is dropped.
struct PersistMark(u64);

impl PersistMark {
    fn new(generation: u64, slabs: usize, holds_manager: bool) -> Self {
        persists().lock().unwrap_or_else(|e| e.into_inner()).push((
            generation,
            std::time::Instant::now(),
            "flushing the slabs",
            slabs,
            holds_manager,
        ));
        PersistMark(generation)
    }
    fn phase(&self, phase: &'static str) {
        let mut p = persists().lock().unwrap_or_else(|e| e.into_inner());
        if let Some(e) = p.iter_mut().find(|e| e.0 == self.0) {
            e.2 = phase;
        }
    }
}

impl Drop for PersistMark {
    fn drop(&mut self) {
        let mut p = persists().lock().unwrap_or_else(|e| e.into_inner());
        if let Some(i) = p.iter().position(|e| e.0 == self.0) {
            p.remove(i);
        }
        drop(p);
    }
}

/// See [`VolumeManager::defer_persists`]. Holds the flags, not the manager,
/// so the manager's `&mut` methods can be called while it lives.
pub struct DeferPersists {
    defer: Arc<std::sync::atomic::AtomicBool>,
    owed: Arc<std::sync::atomic::AtomicBool>,
    done: bool,
}

impl DeferPersists {
    /// Stop deferring; whether a persist is owed (make it with
    /// [`VolumeManager::persist_detached`] once the manager is released).
    pub fn owed(mut self) -> bool {
        self.done = true;
        self.defer.store(false, std::sync::atomic::Ordering::SeqCst);
        self.owed.swap(false, std::sync::atomic::Ordering::SeqCst)
    }
}

impl Drop for DeferPersists {
    fn drop(&mut self) {
        if !self.done {
            // An early return (an error): deferral off, so nothing after it
            // skips a persist. What was owed is in memory and goes with the
            // next persist; said, so a crash before then is not a mystery.
            self.defer.store(false, std::sync::atomic::Ordering::SeqCst);
            if self.owed.swap(false, std::sync::atomic::Ordering::SeqCst) {
                tracing::warn!("volume metadata: a deferred persist was left to the next one (an operation ended early)");
            }
        }
    }
}

/// A long operation's claim on one volume (#364), released on drop.
pub struct VolumeOp {
    ops: Arc<std::sync::Mutex<HashMap<VolumeId, &'static str>>>,
    id: VolumeId,
}

impl Drop for VolumeOp {
    fn drop(&mut self) {
        self.ops.lock().unwrap_or_else(|e| e.into_inner()).remove(&self.id);
    }
}

/// Which volumes exist, readable without the manager's lock (#358).
///
/// The manager's own mutex is held through a whole durable persist by every
/// create, clone, delete and seal (their slab flushes included, seconds each
/// on a busy SMR disk), so "does volume X exist" asked under that mutex
/// waits in line behind all of them. The fstemplates listing asked it once
/// per template and did not answer for 30 s on the Dell. This set is kept in
/// step with the manager's map wherever a volume is added or removed.
#[derive(Clone, Default)]
pub struct VolumePresence(Arc<std::sync::RwLock<std::collections::HashSet<VolumeId>>>);

impl VolumePresence {
    pub fn ids(&self) -> Vec<VolumeId> {
        self.0.read().unwrap_or_else(|e| e.into_inner()).iter().copied().collect()
    }
    pub fn contains(&self, id: &VolumeId) -> bool {
        self.0.read().unwrap_or_else(|e| e.into_inner()).contains(id)
    }
    pub fn len(&self) -> usize {
        self.0.read().unwrap_or_else(|e| e.into_inner()).len()
    }
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
    fn insert(&self, id: VolumeId) {
        self.0.write().unwrap_or_else(|e| e.into_inner()).insert(id);
    }
    fn remove(&self, id: &VolumeId) {
        self.0.write().unwrap_or_else(|e| e.into_inner()).remove(id);
    }
}

pub struct VolumeManager {
    gem: Arc<crate::lockwatch::TrackedRwLock<GlobalExtentMap>>,
    registry: Arc<crate::lockwatch::TrackedRwLock<SlabRegistry>>,
    volumes: HashMap<VolumeId, Arc<ThinVolumeHandle>>,
    /// The ids in `volumes`, for readers that must not wait on the manager.
    present: VolumePresence,
    /// While set ([`VolumeManager::defer_persists`]), `persist` only notes
    /// that one is owed (#364): the caller makes it after releasing the
    /// manager, with [`VolumeManager::persist_detached`].
    defer_persist: Arc<std::sync::atomic::AtomicBool>,
    persist_owed: Arc<std::sync::atomic::AtomicBool>,
    /// Long operations running on a volume (#364): one at a time per
    /// volume, any number on different volumes, with no manager lock.
    ops: Arc<std::sync::Mutex<HashMap<VolumeId, &'static str>>>,
    /// The engine's own manager, the one behind the API (#364): inside an
    /// API request its persists are owed and made after the lock is released.
    shared: std::sync::atomic::AtomicBool,
    /// What the listing reads without this manager's lock (#364), published
    /// each time the records are taken.
    catalog: catalog::CatalogCell,
    /// Legacy mapping: array_id → slab_id (for backward compat with callers
    /// that pass array_id to create_volume).
    array_slabs: HashMap<RaidArrayId, SlabId>,
    slot_size: u64,
    metadata_store: Option<MetadataStore>,
    /// Slabs that keep this manager's `volumes.dat` inside themselves. Set
    /// where there is no filesystem to keep it in — an image, an appliance
    /// disk — so the slab is the whole record of what it holds.
    ///
    /// Plural because a node's mutable storage is two partitions, not one.
    /// Each slab records **its own** volumes: the data slab's copy has to
    /// survive the system slab being replaced wholesale, so it cannot live
    /// in the system slab, and a single merged copy in either one would be
    /// exactly the coupling an install is supposed to break (#88).
    metadata_slabs: Vec<SlabId>,
    /// What each volume is for: kept, or thrown away. Held here rather than
    /// on the volume handle because it is a fact about the data, not about
    /// the I/O path, and every consumer of a handle would otherwise have to
    /// carry it around to be able to ask.
    retentions: HashMap<VolumeId, Retention>,
    /// Lineage: which volume each one was cloned from (#76).
    parents: HashMap<VolumeId, VolumeId>,
    /// Volumes that are blanks to clone from rather than volumes to run.
    ///
    /// Held with the volumes rather than in a separate registry on purpose:
    /// the slab is already the record of what it holds, which is why it
    /// carries its own `volumes.dat`. A node that attaches a slab should know
    /// what is in it without a filesystem to look the answer up in (#100).
    templates: std::collections::HashSet<VolumeId>,
    /// What is known about the filesystem on each volume.
    fs_info: HashMap<VolumeId, FsInfo>,
    /// What each volume belongs to, for the volumes anything has said (#115).
    owners: HashMap<VolumeId, crate::volume::metadata::Owner>,
    /// Where each volume came from (#349). Absent = unmarked.
    origins: HashMap<VolumeId, crate::volume::metadata::Origin>,
    /// Schemes carried beside a volume's record (#159): kept, and written
    /// back as they were, whether or not this engine reads them.
    schemes: HashMap<VolumeId, crate::volume::metadata::SchemeExt>,
    /// Secret volumes (#74): never copied, never exported, deleted erased.
    secrets: std::collections::HashSet<VolumeId>,
    /// Whether this node makes erasure-coded volumes (#159): off until every
    /// release a node could roll back to refuses them (decision A).
    erasure_coding: bool,
    /// Sealed volumes' digests and verdicts (#384).
    digests: HashMap<VolumeId, crate::volume::metadata::SealDigest>,
    /// Sealed here with no digest: the digester takes them (#384).
    to_digest: std::collections::HashSet<VolumeId>,
    /// Wakes the digester: a seal to digest, or a copy to check.
    digest_wake: Arc<tokio::sync::Notify>,
    /// The namespace each volume belongs to (#408). Absent = the default.
    namespaces: HashMap<VolumeId, String>,
    /// Rollback copies an install set aside (#565), by volume.
    rollbacks: HashMap<VolumeId, metadata::RollbackMark>,
    /// Grow policies (#690), by volume. Absent = none: never grown.
    grows: HashMap<VolumeId, metadata::GrowPolicy>,
    /// Why the last attempt to write this manager's record failed, if it did.
    ///
    /// A background persist cannot fail the call that triggered it — the
    /// volume is already created, the write already acknowledged. What it
    /// must not do is let that pass unremarked: a node whose record is not
    /// being written is a node that will come back missing volumes, and the
    /// only warning of it was a line in a log. Kept here so the condition is
    /// a thing the API can be asked about rather than something to notice.
    durability: Arc<std::sync::Mutex<Option<String>>>,
    /// Bumped every time the volume metadata is persisted — which is every
    /// time a volume, its lineage or its placement changes. A mirror asks
    /// "has anything changed since N" instead of re-reading everything (#136).
    generation: std::sync::atomic::AtomicU64,
    /// A flow-over in progress: the local system slab, and the slabs being
    /// emptied into it (#258). The destination records every volume with a
    /// leg on a source, moved or not, so a disk whose flow-over is cut short
    /// still names everything the node boots — and the next boot finishes the
    /// flow-over from a fresh clone (#171) instead of finding volumes missing
    /// and re-installing.
    flowing_into: std::sync::Mutex<Vec<(SlabId, Vec<SlabId>)>>,
    /// The drives a `storage:` layout's system half is on here (#573), once
    /// it is two or more: every System-role volume made or cloned from then
    /// on is `mirror:n` from its first write (#866), as the legs mend makes
    /// the ones already there. 0: not such a node.
    system_legs: u8,
    /// What serves each volume as a device right now (#267): a held volume
    /// is not deleted, whichever path asks.
    holds: holds::ServeHolds,
    /// The generation of the newest records written, held while they are
    /// written (#269): two persists may snapshot in one order and finish in
    /// the other, and an older snapshot must never be written over a newer.
    records_written: Arc<tokio::sync::Mutex<u64>>,
    /// What each metadata slab's copy last held (a hash of the encoded
    /// records), so an unchanged copy is not written and flushed again
    /// (#269): the flow-over persists after every extent, and most of its
    /// persists change one slab's records, not both.
    records_on_slab: Arc<std::sync::Mutex<HashMap<SlabId, u64>>>,
    /// The format v2 stores this manager writes, and what each holds (#158).
    v2: Arc<std::sync::Mutex<persist_v2::V2State>>,
    /// Extents a restore or an adoption dropped from a volume it kept, its
    /// slab not attached (#500): id → (name, extents). A volume the caller
    /// named as going (an install's old-release strays) is not here.
    lost: HashMap<VolumeId, (String, usize)>,
}

/// What a persist writes: taken from the manager in memory, written with no
/// manager lock held (#269).
struct Records {
    generation: u64,
    /// `volumes.dat` in the data directory, unless writing it would replace a
    /// record of real storage with an empty one.
    store: Option<(MetadataStore, metadata::VolumeMetadata)>,
    /// Each v1 metadata slab's own copy, encoded.
    slabs: Vec<(SlabId, Result<Vec<u8>, String>)>,
    /// What changed, for each format v2 store (#158).
    v2: Option<persist_v2::V2Records>,
}

/// In-memory inputs for a legacy durability report. Capturing these under the
/// manager is bounded to cloning; cold-map I/O and record encoding use this
/// detached value after the manager guard has gone (#852).
struct LegacyPressureSnapshot {
    gem: Arc<crate::lockwatch::TrackedRwLock<GlobalExtentMap>>,
    registry: Arc<crate::lockwatch::TrackedRwLock<SlabRegistry>>,
    volumes: HashMap<VolumeId, Arc<ThinVolumeHandle>>,
    array_slabs: HashMap<RaidArrayId, SlabId>,
    slot_size: u64,
    metadata_slabs: Vec<SlabId>,
    retentions: HashMap<VolumeId, Retention>,
    parents: HashMap<VolumeId, VolumeId>,
    templates: HashSet<VolumeId>,
    fs_info: HashMap<VolumeId, FsInfo>,
    owners: HashMap<VolumeId, metadata::Owner>,
    origins: HashMap<VolumeId, metadata::Origin>,
    schemes: HashMap<VolumeId, metadata::SchemeExt>,
    secrets: HashSet<VolumeId>,
    digests: HashMap<VolumeId, metadata::SealDigest>,
    namespaces: HashMap<VolumeId, String>,
    rollbacks: HashMap<VolumeId, metadata::RollbackMark>,
    grows: HashMap<VolumeId, metadata::GrowPolicy>,
    flowing_into: std::sync::Mutex<Vec<(SlabId, Vec<SlabId>)>>,
    v2: Arc<std::sync::Mutex<persist_v2::V2State>>,
}

impl LegacyPressureSnapshot {
    fn capture(m: &VolumeManager) -> Self {
        Self {
            gem: m.gem.clone(),
            registry: m.registry.clone(),
            volumes: m.volumes.clone(),
            array_slabs: m.array_slabs.clone(),
            slot_size: m.slot_size,
            metadata_slabs: m.metadata_slabs.clone(),
            retentions: m.retentions.clone(),
            parents: m.parents.clone(),
            templates: m.templates.clone(),
            fs_info: m.fs_info.clone(),
            owners: m.owners.clone(),
            origins: m.origins.clone(),
            schemes: m.schemes.clone(),
            secrets: m.secrets.clone(),
            digests: m.digests.clone(),
            namespaces: m.namespaces.clone(),
            rollbacks: m.rollbacks.clone(),
            grows: m.grows.clone(),
            v2: m.v2.clone(),
            flowing_into: std::sync::Mutex::new(m.flowing_into.lock().unwrap().clone()),
        }
    }

    fn array_of_slab(&self, slab: &SlabId) -> Option<RaidArrayId> {
        self.array_slabs.iter().find_map(|(array, id)| (id == slab).then_some(*array))
    }

    async fn metadata_pressure(&self) -> Vec<MetadataPressure> {
        if let Err(e) = gem::ensure_all_resident(&self.gem).await {
            tracing::error!("metadata pressure: loading extent maps: {e}");
        }
        let records = self.per_slab_metadata().await;
        let reg = self.registry.read().await;
        let mut out = Vec::new();
        for (slab_id, meta) in records {
            if reg.get(&slab_id).is_some_and(|s| s.format_version() == crate::drive::slab::SLAB_VERSION_2) {
                let usage = self.v2.lock().unwrap_or_else(|e| e.into_inner()).usage(persist_v2::Sink::Slab(slab_id));
                let (needed, capacity) = match usage {
                    Some(u) => (u.pages_used * metav2::PAGE, u.pages_total * metav2::PAGE),
                    None => (0, reg.get(&slab_id).map(|s| s.metadata_capacity()).unwrap_or(0)),
                };
                out.push(MetadataPressure {
                    slab_id: slab_id.0.to_string(), volumes: meta.volumes.len(),
                    needed_bytes: needed, capacity_bytes: capacity,
                    fits: capacity > 0 && needed * 10 <= capacity * 9, stale: false,
                });
                continue;
            }
            let needed = MetadataStore::encode(&meta).map(|b| b.len() as u64).unwrap_or(0);
            let capacity = reg.get(&slab_id).map(|s| s.metadata_capacity()).unwrap_or(0);
            out.push(MetadataPressure {
                slab_id: slab_id.0.to_string(), volumes: meta.volumes.len(),
                needed_bytes: needed, capacity_bytes: capacity,
                fits: capacity > 0 && needed <= capacity, stale: false,
            });
        }
        out
    }

    async fn per_slab_metadata(&self) -> Vec<(SlabId, metadata::VolumeMetadata)> {
        if self.metadata_slabs.is_empty() {
            return Vec::new();
        }
        let full = self.snapshot_metadata().await;
        // One metadata slab carries everything — unless it is dedicated, which
        // carries only what is pinned to it (#150).
        if self.metadata_slabs.len() == 1 && !self.registry.read().await.is_dedicated(&self.metadata_slabs[0]) {
            let mut full = full;
            // A v1 record's one extent size is its slab's (#156).
            if let Some(sz) = self.registry.read().await.get(&self.metadata_slabs[0]).map(|s| s.slot_size()) {
                full.extent_size = sz;
            }
            return vec![(self.metadata_slabs[0], full)];
        }
        let pins: HashMap<VolumeId, SlabId> = self
            .volumes
            .iter()
            .filter_map(|(id, h)| h.pinned_slab().map(|p| (*id, p)))
            .collect();

        let mut roles: HashMap<VolumeId, SlabRole> = HashMap::new();
        for (id, handle) in &self.volumes {
            roles.insert(*id, handle.placement_role());
        }
        let touched: HashMap<VolumeId, HashSet<SlabId>> = {
            let gem = self.gem.read().await;
            self.volumes
                .keys()
                .map(|id| {
                    let slabs = gem
                        .get_volume_map(id)
                        .map(|m| m.all_legs().map(|l| l.slab_id).collect())
                        .unwrap_or_default();
                    (*id, slabs)
                })
                .collect()
        };
        let reg = self.registry.read().await;
        // Where a volume with no extents is recorded: the first metadata
        // slab whose role matches it.
        let sizes: HashMap<VolumeId, u64> = self.volumes.iter().map(|(id, h)| (*id, h.extent_size())).collect();
        let home = |vid: &VolumeId| -> Option<SlabId> {
            if let Some(p) = pins.get(vid) {
                return self.metadata_slabs.contains(p).then_some(*p);
            }
            let want = roles.get(vid).copied().unwrap_or_default();
            let ok = |s: &SlabId| reg.role_of(s) == want && !reg.is_dedicated(s);
            // Where its first write would land: a slab of its size (#156).
            let size = sizes.get(vid).copied().unwrap_or(0);
            self.metadata_slabs
                .iter()
                .copied()
                .find(|s| ok(s) && reg.size_ok(s, size))
                .or_else(|| self.metadata_slabs.iter().copied().find(|s| ok(s)))
        };
        let array_of: HashMap<SlabId, RaidArrayId> = self
            .array_slabs
            .iter()
            .map(|(array, slab)| (*slab, *array))
            .collect();

        let flowing = self.flowing_into.lock().unwrap().clone();
        let flows_into = |slab_id: &SlabId, on: &HashSet<SlabId>| {
            flowing.iter().any(|(dest, sources)| dest == slab_id && sources.iter().any(|s| on.contains(s)))
        };

        self.metadata_slabs
            .iter()
            .map(|slab_id| {
                let volumes: Vec<_> = full
                    .volumes
                    .iter()
                    .filter(|v| match touched.get(&v.id) {
                        Some(on) if !on.is_empty() => on.contains(slab_id) || flows_into(slab_id, on),
                        _ => home(&v.id) == Some(*slab_id),
                    })
                    .cloned()
                    .collect();
                let arrays: Vec<_> = match array_of.get(slab_id) {
                    Some(array_id) => full
                        .arrays
                        .iter()
                        .filter(|a| a.array_id == *array_id)
                        .cloned()
                        .collect(),
                    None => Vec::new(),
                };
                (
                    *slab_id,
                    metadata::VolumeMetadata {
                        // A v1 record's one extent size is its slab's (#156).
                        extent_size: reg.get(slab_id).map(|s| s.slot_size()).unwrap_or(full.extent_size),
                        arrays,
                        volumes,
                    },
                )
            })
            .collect()
    }

    async fn snapshot_metadata(&self) -> metadata::VolumeMetadata {
        // Gather per-volume info before taking gem/registry locks so we never
        // hold them across a volume-handle await (I/O paths lock the volume
        // first, then gem/registry).
        let mut vol_info = Vec::with_capacity(self.volumes.len());
        for (id, handle) in &self.volumes {
            vol_info.push((
                *id,
                handle.name().await,
                handle.capacity_bytes(),
                handle.redundancy(),
                handle.failed_slabs(),
                handle.is_sealed(),
                handle.access(),
                handle.pinned_slab(),
                handle.lba(),
                handle.extent_size(),
            ));
        }

        let gem = self.gem.read().await;
        let reg = self.registry.read().await;
        let arrays = self
            .array_slabs
            .iter()
            .map(|(array_id, slab_id)| metadata::ArrayRecord {
                array_id: *array_id,
                total_capacity: reg
                    .get(slab_id)
                    .map(|s| s.total_slots() * s.slot_size())
                    .unwrap_or(0),
            })
            .collect();
        let volumes = vol_info
            .into_iter()
            .map(|(id, name, virtual_size, redundancy, failed_slabs, sealed, access, pinned, lba, extent_size)| metadata::VolumeRecord {
                id,
                name,
                virtual_size,
                // A pin travels as the array the slab is (#150).
                array_id: pinned.and_then(|p| self.array_of_slab(&p)),
                retention: self.retentions.get(&id).copied().unwrap_or_default(),
                parent: self.parents.get(&id).copied(),
                sealed,
                template: self.templates.contains(&id),
                access,
                fs: self.fs_info.get(&id).cloned(),
                owner: self.owners.get(&id).cloned(),
                origin: self.origins.get(&id).copied().unwrap_or_default(),
                tier: self.volumes.get(&id).map(|h| h.preferred_tier()).filter(|t| *t != StorageTier::Hot),
                digest: self.digests.get(&id).copied(),
                scheme: self.schemes.get(&id).copied().or_else(|| metadata::SchemeExt::of_policy(&redundancy)),
                layout: self.volumes.get(&id).map(|h| h.layout()).unwrap_or_default(),
                secret: self.secrets.contains(&id),
                namespace: self.namespaces.get(&id).cloned(),
                rollback: self.rollbacks.get(&id).cloned(),
                grow: self.grows.get(&id).copied(),
                lba,
                extents: gem
                    .get_volume_map(&id)
                    .map(|m| m.extents.to_btree())
                    .unwrap_or_default(),
                redundancy,
                parity: gem
                    .get_volume_map(&id)
                    .map(|m| m.parity.clone())
                    .unwrap_or_default(),
                failed_slabs,
                extent_size,
            })
            .collect();
        metadata::VolumeMetadata {
            extent_size: self.slot_size,
            arrays,
            volumes,
        }
    }

}

/// How many times a delete reads its slot entries again, with the extent map
/// and registry let go, before it reads what is left under them (#805).
pub const PREREAD_TRIES: u32 = 3;

/// How long a golden's slot repair is retried while table writes keep
/// overtaking it, before the check reports it unrepaired (#867).
const GOLDEN_REPAIR_CONTENTION: std::time::Duration = std::time::Duration::from_secs(60);

/// What one delete queued for overwrite (#313, #286): every slot whose last
/// reference went with it. They are overwritten (and discarded on flash) by
/// the eraser, then freed; the volume's record in `GET /api/v1/erasures`
/// says when. Slots on a slab reached over a fabric are not counted: their
/// own engine erases them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
pub struct Scrubbed {
    pub volume: VolumeId,
    pub level: crate::drive::erase::EraseLevel,
    pub slots: u64,
    pub bytes: u64,
}

/// Copy placement from current device bytes, not a sealed slot's read cache.
/// A partial read must not be published as a full extent with an old tail.
async fn read_copy_extent(source: &ThinVolumeHandle, off: u64, buf: &mut [u8]) -> Result<(), DriveError> {
    let got = source.read_uncached(off, buf).await?;
    if got != buf.len() {
        return Err(DriveError::Io(std::io::Error::new(
            std::io::ErrorKind::UnexpectedEof,
            format!("copy read at {off}: expected {} bytes, got {got}", buf.len()),
        )));
    }
    Ok(())
}

async fn write_copy_extent(dest: &ThinVolumeHandle, off: u64, buf: &[u8]) -> Result<(), DriveError> {
    let wrote = dest.write(off, buf).await?;
    if wrote != buf.len() {
        return Err(DriveError::Io(std::io::Error::new(
            std::io::ErrorKind::WriteZero,
            format!("copy write at {off}: expected {} bytes, wrote {wrote}", buf.len()),
        )));
    }
    Ok(())
}

impl VolumeManager {
    /// Create a new VolumeManager.
    ///
    /// `slot_size` is the slab slot size (typically 1 MB for production,
    /// smaller values like 4096 for tests).
    pub fn new(slot_size: u64) -> Self {
        VolumeManager {
            gem: Arc::new(crate::lockwatch::TrackedRwLock::new(GlobalExtentMap::new())),
            registry: Arc::new(crate::lockwatch::TrackedRwLock::new(SlabRegistry::new())),
            volumes: HashMap::new(),
            array_slabs: HashMap::new(),
            slot_size,
            metadata_store: None,
            metadata_slabs: Vec::new(),
            retentions: HashMap::new(),
            parents: HashMap::new(),
            templates: std::collections::HashSet::new(),
            fs_info: HashMap::new(),
            owners: HashMap::new(),
            origins: HashMap::new(),
            digests: HashMap::new(),
            schemes: HashMap::new(),
            secrets: std::collections::HashSet::new(),
            erasure_coding: false,
            to_digest: Default::default(),
            digest_wake: Arc::new(tokio::sync::Notify::new()),
            namespaces: HashMap::new(),
            rollbacks: HashMap::new(),
            grows: HashMap::new(),
            durability: Arc::new(std::sync::Mutex::new(None)),
            generation: std::sync::atomic::AtomicU64::new(1),
            flowing_into: std::sync::Mutex::new(Vec::new()),
            holds: Default::default(),
            present: Default::default(),
            defer_persist: Default::default(),
            persist_owed: Default::default(),
            ops: Default::default(),
            shared: Default::default(),
            catalog: Default::default(),
            records_written: Default::default(),
            records_on_slab: Default::default(),
            lost: HashMap::new(),
            v2: Default::default(),
            system_legs: 0,
        }
    }

    /// Create a VolumeManager with on-disk metadata persistence.
    pub fn with_data_dir(slot_size: u64, data_dir: PathBuf) -> std::io::Result<Self> {
        let store = MetadataStore::new(data_dir)?;
        Ok(VolumeManager {
            gem: Arc::new(crate::lockwatch::TrackedRwLock::new(GlobalExtentMap::new())),
            registry: Arc::new(crate::lockwatch::TrackedRwLock::new(SlabRegistry::new())),
            volumes: HashMap::new(),
            array_slabs: HashMap::new(),
            slot_size,
            metadata_store: Some(store),
            metadata_slabs: Vec::new(),
            retentions: HashMap::new(),
            parents: HashMap::new(),
            templates: std::collections::HashSet::new(),
            fs_info: HashMap::new(),
            owners: HashMap::new(),
            origins: HashMap::new(),
            digests: HashMap::new(),
            schemes: HashMap::new(),
            secrets: std::collections::HashSet::new(),
            erasure_coding: false,
            to_digest: Default::default(),
            digest_wake: Arc::new(tokio::sync::Notify::new()),
            namespaces: HashMap::new(),
            rollbacks: HashMap::new(),
            grows: HashMap::new(),
            durability: Arc::new(std::sync::Mutex::new(None)),
            generation: std::sync::atomic::AtomicU64::new(1),
            flowing_into: std::sync::Mutex::new(Vec::new()),
            holds: Default::default(),
            present: Default::default(),
            defer_persist: Default::default(),
            persist_owed: Default::default(),
            ops: Default::default(),
            shared: Default::default(),
            catalog: Default::default(),
            records_written: Default::default(),
            records_on_slab: Default::default(),
            lost: HashMap::new(),
            v2: Default::default(),
            system_legs: 0,
        })
    }

    /// The holds that keep a served volume from being deleted (#267). Give
    /// a clone to whatever serves volumes as devices.
    pub fn holds(&self) -> holds::ServeHolds {
        self.holds.clone()
    }

    /// Claim `id` for a long operation (`what`: "resync", "restripe", …)
    /// that runs without the manager lock (#364). `Err` names the one already
    /// running: two on one volume would each rebuild the same legs.
    pub fn begin_op(&self, id: VolumeId, what: &'static str) -> Result<VolumeOp, &'static str> {
        let mut o = self.ops.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(running) = o.get(&id) {
            return Err(running);
        }
        o.insert(id, what);
        Ok(VolumeOp { ops: self.ops.clone(), id })
    }

    /// Which volumes exist, for readers that must not wait on this manager's
    /// lock (#358). Take it once, keep it: it stays in step with the manager.
    pub fn presence(&self) -> VolumePresence {
        self.present.clone()
    }

    // ── Lineage, sealing, filesystem identity (#76) ────────────────────

    /// Mark a volume as a blank to clone from.
    pub fn mark_template(&mut self, id: VolumeId) {
        self.templates.insert(id);
    }

    /// Is this a blank to clone from?
    pub fn is_template(&self, id: &VolumeId) -> bool {
        self.templates.contains(id)
    }

    /// Every blank this node can clone from, smallest first.
    ///
    /// Derived from what is attached rather than read from a registry: a
    /// blank added to an image is a template on the next boot with nothing to
    /// register and nothing to keep in sync.
    pub async fn templates(&self) -> Vec<(VolumeId, String, u64)> {
        let mut out: Vec<(VolumeId, String, u64)> = Vec::new();
        for id in &self.templates {
            if let Some(h) = self.volumes.get(id) {
                out.push((*id, h.name().await, h.capacity_bytes()));
            }
        }
        out.sort_by_key(|(_, _, size)| *size);
        out
    }

    /// The volume this one was cloned from.
    pub fn parent(&self, id: &VolumeId) -> Option<VolumeId> {
        self.parents.get(id).copied()
    }

    /// Every volume cloned directly from `id`.
    pub fn children(&self, id: &VolumeId) -> Vec<VolumeId> {
        let mut v: Vec<VolumeId> = self.parents.iter().filter(|(_, p)| *p == id).map(|(c, _)| *c).collect();
        v.sort_by_key(|c| c.0);
        v
    }

    /// `id`, its parent, its parent's parent, … oldest last. Stops at a cycle
    /// or a parent that no longer exists (a deleted golden leaves the link
    /// as a record of where the data came from).
    pub fn lineage(&self, id: &VolumeId) -> Vec<VolumeId> {
        let mut out = vec![*id];
        let mut cur = *id;
        while let Some(p) = self.parents.get(&cur) {
            if out.contains(p) || out.len() > 1024 {
                break;
            }
            out.push(*p);
            cur = *p;
        }
        out
    }

    pub fn is_sealed(&self, id: &VolumeId) -> bool {
        self.volumes.get(id).map(|h| h.is_sealed()).unwrap_or(false)
    }

    /// Seal a volume: from now on it takes no writes and is what clones are
    /// taken from. `fs`, when given, records what is on it.
    /// Every slot a golden maps is counted for it in its slab's table (#370):
    /// owned by the golden or one of its ancestors, or shared (a count of two
    /// or more, as a composed disk's components are). A slot recorded as
    /// someone else's with a count of one is a slot the table does not count
    /// for the golden: the next restore would drop that mapping, and a clone
    /// would read zeros there. `Err` names the extents.
    pub async fn check_golden_slots(&self, id: VolumeId) -> Result<(), String> {
        let lineage: HashSet<VolumeId> = self.lineage(&id).into_iter().collect();
        Self::golden_slots_counted_or_repaired(&self.gem, &self.registry, id, &lineage).await
    }

    /// [`check_golden_slots`](Self::check_golden_slots) with the manager held
    /// only to read the lineage (#418): the check reads a slot-table entry per
    /// extent, pages from the drive when they are not cached, and it runs on
    /// every seal and every clone of a golden.
    pub async fn check_golden_slots_unlocked(
        vm: &crate::lockwatch::TrackedMutex<VolumeManager>,
        id: VolumeId,
    ) -> Result<(), String> {
        let (lineage, gem, registry) = {
            let m = vm.lock().await;
            let lineage: HashSet<VolumeId> = m.lineage(&id).into_iter().collect();
            (lineage, m.gem.clone(), m.registry.clone())
        };
        Self::golden_slots_counted_or_repaired(&gem, &registry, id, &lineage).await
    }

    /// The check, and where it finds slots recorded as another volume's,
    /// those records repaired online and the check made again (#760 ask 2):
    /// the bytes are still the golden's, only the table's owner or count is
    /// wrong, and waiting for a restart (#370's reclaim) let the next delete
    /// free them. A slot already let go is not repaired: its bytes may be
    /// overwritten (#487).
    async fn golden_slots_counted_or_repaired(
        gem: &Arc<crate::lockwatch::TrackedRwLock<GlobalExtentMap>>,
        registry: &Arc<crate::lockwatch::TrackedRwLock<SlabRegistry>>,
        id: VolumeId,
        lineage: &HashSet<VolumeId>,
    ) -> Result<(), String> {
        match Self::golden_slots_counted(gem, registry, id, lineage).await {
            Err(why) if why.contains("another volume's") => {
                // A table writer can advance its epoch between the off-lock
                // read and the short registry guard. Re-read and retry there
                // rather than treating that race as an unrepaired golden.
                // A round whose repairs were overtaken by a table write is
                // not one of the three (#867): on a busy slab it is retried
                // until a deadline, never failed on contention alone.
                let mut last = why;
                let mut tries = 0;
                let deadline = std::time::Instant::now() + GOLDEN_REPAIR_CONTENTION;
                loop {
                    match Self::repair_golden_slots(gem, registry, id, lineage).await {
                        Ok((n, overtaken)) => {
                            if n > 0 {
                                tracing::warn!("volume {id}: {n} slot(s) recorded as another volume's set right online (#760): {last}");
                            }
                            match Self::golden_slots_counted(gem, registry, id, lineage).await {
                                Ok(()) => return Ok(()),
                                Err(e) if e.contains("another volume's") => last = e,
                                Err(e) => return Err(e),
                            }
                            if overtaken == 0 {
                                tries += 1;
                                if tries >= 3 {
                                    return Err(last);
                                }
                            } else if std::time::Instant::now() >= deadline {
                                return Err(format!("{last}; its repair overtaken by slot-table writes for {}s",
                                    GOLDEN_REPAIR_CONTENTION.as_secs()));
                            } else {
                                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                            }
                        }
                        Err(e) => return Err(format!("{last}; not repaired: {e}")),
                    }
                }
            }
            other => other,
        }
    }

    /// Read a golden's slot entries without holding either global guard.
    /// A short registry read validates the table epochs and combines pending
    /// in-memory entries with the preread device entries (#825). Overtaken
    /// by a table write three times (any allocation on a busy forge's slab,
    /// 14.27's two pallets at once), the entries are read a page at a time
    /// with that table's writes held off (#867): contention costs a wait,
    /// never a failed compose.
    async fn golden_slot_snapshot(
        registry: &Arc<crate::lockwatch::TrackedRwLock<SlabRegistry>>,
        legs: &[(u64, gem::Leg)],
    ) -> Result<Vec<(u64, gem::Leg, Option<crate::drive::slab::Slot>, Option<u64>)>, String> {
        let tables: HashMap<SlabId, (Arc<crate::drive::slottable::SlotTable>, Vec<u64>)> = {
            let reg = registry.read().await;
            let mut tables = HashMap::new();
            for (_, leg) in legs {
                if let Some(slab) = reg.get(&leg.slab_id) {
                    tables.entry(leg.slab_id).or_insert_with(|| (slab.table(), Vec::new())).1.push(leg.slot_idx);
                }
            }
            tables
        };
        for _ in 0..3 {
            let mut preread = HashMap::with_capacity(tables.len());
            for (id, (table, slots)) in &tables {
                let pre = table.read_many(slots).await
                    .map_err(|e| format!("golden slot table on slab {}: {e}", id.0))?;
                preread.insert(*id, pre);
            }
            let reg = registry.read().await;
            if preread.iter().any(|(id, pre)| reg.get(id).is_none_or(|slab|
                pre.epoch != slab.table().epoch() || pre.epoch % 2 != 0)) {
                continue;
            }
            let snapshot: Vec<_> = legs.iter().map(|(vext, leg)| {
                let pre = preread.get(&leg.slab_id);
                let slot = reg.get(&leg.slab_id).and_then(|slab| pre
                    .and_then(|pre| slab.get_slot_preread(leg.slot_idx, pre)));
                (*vext, *leg, slot, pre.map(|pre| pre.epoch))
            }).collect();
            if preread.iter().any(|(id, pre)| reg.get(id).is_none_or(|slab|
                pre.epoch != slab.table().epoch())) {
                continue;
            }
            return Ok(snapshot);
        }
        Self::golden_slot_snapshot_held(registry, legs).await
    }

    /// [`golden_slot_snapshot`](Self::golden_slot_snapshot)'s fallback
    /// (#867): each slab's entries read with its table's writes held off a
    /// page at a time ([`crate::drive::slab::ViewSource::slots_held`]), each
    /// leg with the epoch its page was read at. No registry guard is held
    /// across the reads.
    async fn golden_slot_snapshot_held(
        registry: &Arc<crate::lockwatch::TrackedRwLock<SlabRegistry>>,
        legs: &[(u64, gem::Leg)],
    ) -> Result<Vec<(u64, gem::Leg, Option<crate::drive::slab::Slot>, Option<u64>)>, String> {
        let sources: HashMap<SlabId, (crate::drive::slab::ViewSource, Vec<u64>)> = {
            let reg = registry.read().await;
            let mut sources = HashMap::new();
            for (_, leg) in legs {
                if let Some(slab) = reg.get(&leg.slab_id) {
                    sources.entry(leg.slab_id).or_insert_with(|| (slab.view_source(), Vec::new())).1.push(leg.slot_idx);
                }
            }
            sources
        };
        let mut read: HashMap<SlabId, HashMap<u64, (u64, crate::drive::slab::Slot)>> =
            HashMap::with_capacity(sources.len());
        for (id, (source, slots)) in &sources {
            let got = source.slots_held(slots).await
                .map_err(|e| format!("golden slot table on slab {}: {e}", id.0))?;
            read.insert(*id, got);
        }
        Ok(legs.iter().map(|(vext, leg)| {
            match read.get(&leg.slab_id) {
                Some(slots) => match slots.get(&leg.slot_idx) {
                    Some((epoch, slot)) => (*vext, *leg, Some(slot.clone()), Some(*epoch)),
                    // Past the table: no slot, read at the table's epoch.
                    None => (*vext, *leg, None, sources.get(&leg.slab_id).map(|(s, _)| s.epoch())),
                },
                None => (*vext, *leg, None, None),
            }
        }).collect())
    }

    /// Set right each slot a golden maps that its slab records as another
    /// volume's with a count of one (#760): a slot two or more maps name gets
    /// that count; one only the golden names is given back to the golden
    /// (what a restore's reclaim does, #370). Counts are only raised: a
    /// count too high costs a needless copy, never data. The slots set
    /// right, and those left because their table was written since they
    /// were read (#867): the caller reads again for those.
    async fn repair_golden_slots(
        gem: &Arc<crate::lockwatch::TrackedRwLock<GlobalExtentMap>>,
        registry: &Arc<crate::lockwatch::TrackedRwLock<SlabRegistry>>,
        id: VolumeId,
        lineage: &HashSet<VolumeId>,
    ) -> Result<(usize, usize), String> {
        let _pin = gem::pin_resident(gem).await.map_err(|e| format!("the maps do not load: {e}"))?;
        let legs: Vec<(u64, gem::Leg)> = {
            let g = gem.read().await;
            let mut legs = Vec::new();
            if let Some(extents) = g.volume_extents(&id) {
                for (vext, location) in extents {
                    legs.extend(location.legs().map(|leg| (vext, leg)));
                }
            }
            legs
        };
        let mut bad: Vec<(u64, gem::Leg, crate::drive::slab::Slot, u64)> = Vec::new();
        for (vext, leg, slot, epoch) in Self::golden_slot_snapshot(registry, &legs).await? {
            if let (Some(s), Some(epoch)) = (slot.filter(|s| s.state.is_owned()
                && !(lineage.contains(&s.volume_id) || s.ref_count >= 2)), epoch) {
                bad.push((vext, leg, s, epoch));
            }
        }
        let named = {
            let g = gem.read().await;
            g.count_naming(&bad.iter().map(|(_, l, _, _)| *l).collect())
        };
        let reg = registry.write().await;
        let mut done = 0usize;
        let mut overtaken = 0usize;
        let mut changed = HashSet::new();
        for (vext, leg, slot, epoch) in bad {
            let n = named.get(&leg).copied().unwrap_or(0);
            let Some(slab) = reg.get(&leg.slab_id) else { continue };
            if slab.table().epoch() != epoch {
                overtaken += 1;
                continue;
            }
            let owner = (n < 2).then_some((id, vext));
            if slab.repair_golden_slot_pending(leg.slot_idx, &slot, epoch, owner, n.max(slot.ref_count)) {
                done += 1;
                changed.insert(leg.slab_id);
            }
        }
        drop(reg);
        for slab_id in changed {
            crate::drive::slab::sync_registered(registry, slab_id).await
                .map_err(|e| format!("golden {id}: slot repair on slab {}: {e}", slab_id.0))?;
        }
        Ok((done, overtaken))
    }

    async fn golden_slots_counted(
        gem: &Arc<crate::lockwatch::TrackedRwLock<GlobalExtentMap>>,
        registry: &Arc<crate::lockwatch::TrackedRwLock<SlabRegistry>>,
        id: VolumeId,
        lineage: &HashSet<VolumeId>,
    ) -> Result<(), String> {
        if let Err(e) = gem::ensure_resident(gem, id).await {
            return Err(format!("volume {id}: its extent map does not load: {e}"));
        }
        let legs: Vec<(u64, gem::Leg)> = {
            let gem = gem.read().await;
            let legs: Vec<(u64, gem::Leg)> = match gem.volume_extents(&id) {
                Some(it) => it.flat_map(|(v, loc)| loc.legs().map(move |l| (v, l)).collect::<Vec<_>>()).collect(),
                None => Vec::new(),
            };
            legs
        };
        let slots = Self::golden_slot_snapshot(registry, &legs).await?;
        let mut bad = Vec::new();
        // Slots no longer allocated at all (#487): let go while the golden
        // still maps them. Secure delete overwrites a freed slot (#286), so
        // a restart does not give these back.
        let mut released = Vec::new();
        for (vext, _leg, slot, epoch) in slots {
            if epoch.is_none() { continue; }
            match slot {
                Some(s) if s.state.is_owned() => {
                    if !(lineage.contains(&s.volume_id) || s.ref_count >= 2) {
                        bad.push(vext);
                    }
                }
                _ => released.push(vext),
            }
        }
        if bad.is_empty() && released.is_empty() {
            return Ok(());
        }
        let shown = |v: &[u64]| {
            let mut s: Vec<String> = v.iter().take(8).map(|x| x.to_string()).collect();
            if v.len() > 8 {
                s.push("…".into());
            }
            s.join(", ")
        };
        let mut why = Vec::new();
        if !bad.is_empty() {
            why.push(format!(
                "{} extent(s) map slots its slab records as another volume's ({}): the next start \
                 gives them back (#370)",
                bad.len(),
                shown(&bad)
            ));
        }
        if !released.is_empty() {
            why.push(format!(
                "{} extent(s) map slots that were let go ({}): their bytes may already be \
                 overwritten (secure delete, #286), and a restart does not bring them back; the \
                 golden must be laid again (an install or a stage of its release) (#487)",
                released.len(),
                shown(&released)
            ));
        }
        Err(format!(
            "volume {id}: {}; a clone of it would read zeros there, so it is neither sealed nor cloned",
            why.join("; ")
        ))
    }

    pub async fn seal_volume(&mut self, id: VolumeId, fs: Option<FsInfo>) -> Result<(), VolumeError> {
        if let Err(why) = self.check_golden_slots(id).await {
            tracing::error!("{why}");
            return Err(VolumeError::AllocatorError(why));
        }
        self.seal_volume_checked(id, fs).await
    }

    /// The shared-manager seal path: validate slots and flush data outside
    /// the manager's mutex, then write the sealed record after releasing it.
    pub async fn seal_volume_detached(
        vm: &crate::lockwatch::TrackedMutex<VolumeManager>,
        id: VolumeId,
        fs: Option<FsInfo>,
    ) -> Result<(), VolumeError> {
        Self::check_golden_slots_unlocked(vm, id).await
            .map_err(VolumeError::AllocatorError)?;
        Self::seal_volume_checked_detached(vm, id, fs).await
    }

    /// Seal a volume whose slots the caller has just checked with
    /// [`check_golden_slots_unlocked`](Self::check_golden_slots_unlocked)
    /// (#418).
    pub async fn seal_volume_checked(&mut self, id: VolumeId, fs: Option<FsInfo>) -> Result<(), VolumeError> {
        let handle = self.volumes.get(&id).ok_or(VolumeError::VolumeNotFound(id))?.clone();
        // Drain writes already writing slots or copying to a live mirror,
        // then make their data durable before publishing the sealed record.
        let _writes = handle.hold_seal_writes().await;
        handle.flush().await.map_err(VolumeError::Drive)?;
        handle.set_sealed(true);
        if let Some(fs) = fs {
            self.fs_info.insert(id, fs);
        }
        // A deferred persist is not a seal: the write gate may open after
        // this method returns, so the sealed record must reach storage now.
        // A failed write may have reached some metadata copies. Keep this
        // handle sealed on failure so none of them can name changed bytes.
        if let Err(e) = self.write_records_now().await {
            return Err(VolumeError::Drive(DriveError::Io(std::io::Error::other(
                format!("volume {}: seal record was not written to every metadata copy ({e}); volume remains write-protected", id.0),
            ))));
        }
        // A digest of what was sealed (#384), taken in the background with
        // no lock held: only of what this node made. A release's volume (laid
        // from an image, staged) keeps the digest it came with, or has none:
        // a digest of this node's own copy would prove nothing about it.
        if !self.digests.contains_key(&id) && self.origin(&id) != crate::volume::metadata::Origin::Release {
            self.to_digest.insert(id);
            self.digest_wake.notify_one();
        }
        Ok(())
    }

    /// Seal an API volume without holding the manager across its data flush
    /// or the durable record write. The short `try_lock` is deliberate: a
    /// concurrent clone/delete may hold the manager while waiting for this
    /// volume's write gate. On contention, release the gate and retry the
    /// flush so no intervening write is omitted from the seal.
    pub async fn seal_volume_checked_detached(
        vm: &crate::lockwatch::TrackedMutex<VolumeManager>,
        id: VolumeId,
        fs: Option<FsInfo>,
    ) -> Result<(), VolumeError> {
        let handle = vm.lock().await.volumes.get(&id)
            .cloned().ok_or(VolumeError::VolumeNotFound(id))?;
        loop {
            let writes = handle.hold_seal_writes().await;
            handle.flush().await.map_err(VolumeError::Drive)?;
            if let Ok(mut manager) = vm.try_lock() {
                if !manager.volumes.get(&id).is_some_and(|current| Arc::ptr_eq(current, &handle)) {
                    return Err(VolumeError::VolumeNotFound(id));
                }
                handle.set_sealed(true);
                if let Some(fs) = fs.clone() {
                    manager.fs_info.insert(id, fs);
                }
                drop(manager);
                drop(writes);
                // A failed record may have reached one metadata copy. Keep
                // the runtime handle write-protected in that case.
                Self::persist_detached_checked(vm).await.map_err(|e| {
                    VolumeError::Drive(DriveError::Io(std::io::Error::other(format!(
                        "volume {}: seal record was not written to every metadata copy ({e}); volume remains write-protected", id.0
                    ))))
                })?;
                let mut manager = vm.lock().await;
                if manager.volumes.get(&id).is_some_and(|current| Arc::ptr_eq(current, &handle))
                    && !manager.digests.contains_key(&id)
                    && manager.origin(&id) != crate::volume::metadata::Origin::Release
                {
                    manager.to_digest.insert(id);
                    manager.digest_wake.notify_one();
                }
                return Ok(());
            }
            drop(writes);
            tokio::task::yield_now().await;
        }
    }

    /// The logical block size a volume is presented at (#228).
    pub fn lba(&self, id: &VolumeId) -> Option<u32> {
        self.volumes.get(id).map(|h| h.lba())
    }

    /// Present a volume at another logical block size (512 or 4096, #228).
    ///
    /// The size a GPT and a FAT were laid in is a property of their bytes, so
    /// this is said once, by whoever laid them — `compose/disk` or a create —
    /// and clones inherit it. An initiator already attached keeps what it was
    /// told at connect; the caller refuses a change on a volume being served.
    pub async fn set_lba(&mut self, id: VolumeId, bs: u32) -> Result<(), VolumeError> {
        let handle = self.volumes.get(&id).ok_or(VolumeError::VolumeNotFound(id))?.clone();
        if !handle.set_lba(bs) {
            return Err(VolumeError::InvalidSize(format!(
                "a volume is presented at {} or {} bytes per LBA, not {bs}",
                thin::Lba::BOOT,
                thin::Lba::DEFAULT
            )));
        }
        self.persist().await;
        Ok(())
    }

    /// Reopen a sealed volume for writes. Exists for an operator undoing a
    /// mistake; clones already taken keep their own extents either way.
    ///
    /// Unsealing does not make a volume writable on its own: a volume whose
    /// access is read-only stays read-only, because those are two different
    /// statements and undoing one is not consent to undo the other.
    pub async fn unseal_volume(&mut self, id: VolumeId) -> Result<(), VolumeError> {
        let handle = self.volumes.get(&id).ok_or(VolumeError::VolumeNotFound(id))?.clone();
        // Keep writes out until the unsealed record is durable. Otherwise a
        // failed persist leaves changed bytes behind a sealed disk record.
        let _writes = handle.hold_seal_writes().await;
        let prior_digest = self.digests.remove(&id);
        let queued_digest = self.to_digest.remove(&id);
        handle.set_sealed(false);
        // The ordinary checked persist may be deferred by a caller. Opening
        // the write gate requires the record itself to have reached storage.
        if let Err(e) = self.write_records_now().await {
            handle.set_sealed(true);
            if let Some(digest) = prior_digest {
                self.digests.insert(id, digest);
            }
            if queued_digest {
                self.to_digest.insert(id);
                self.digest_wake.notify_one();
            }
            return Err(VolumeError::Drive(DriveError::Io(std::io::Error::other(
                format!("volume {}: unseal record was not written ({e}); volume remains sealed", id.0),
            ))));
        }
        Ok(())
    }

    /// Open a shared-manager volume only after its unsealed record is durable.
    /// The seal gate excludes writes while the record is prepared and written,
    /// while the manager is released for device flushes and metadata writes.
    pub async fn unseal_volume_detached(
        vm: &crate::lockwatch::TrackedMutex<VolumeManager>,
        id: VolumeId,
    ) -> Result<(), VolumeError> {
        let handle = vm.lock().await.volumes.get(&id)
            .cloned().ok_or(VolumeError::VolumeNotFound(id))?;
        loop {
            let writes = handle.hold_seal_writes().await;
            let Ok(mut manager) = vm.try_lock() else {
                drop(writes);
                tokio::task::yield_now().await;
                continue;
            };
            if !manager.volumes.get(&id).is_some_and(|current| Arc::ptr_eq(current, &handle)) {
                return Err(VolumeError::VolumeNotFound(id));
            }
            let prior_digest = manager.digests.remove(&id);
            let queued_digest = manager.to_digest.remove(&id);
            handle.set_sealed(false);
            let generation = manager.generation.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
            let registry = manager.registry.clone();
            let written = manager.records_written.clone();
            let on_slab = manager.records_on_slab.clone();
            let durability = manager.durability.clone();
            let records = manager.records(generation).await;
            drop(manager);
            let result = match records {
                None => Ok(()),
                Some(records) => Self::sync_then_write(&registry, &written, &on_slab, records, false).await,
            };
            let error = result.as_ref().err().map(|e| e.to_string());
            Self::persisted(&durability, result);
            if let Some(error) = error {
                // A failed write may have reached one metadata copy. Keep
                // the handle sealed before reopening the write gate.
                handle.set_sealed(true);
                drop(writes);
                let mut manager = vm.lock().await;
                if manager.volumes.get(&id).is_some_and(|current| Arc::ptr_eq(current, &handle)) {
                    if let Some(digest) = prior_digest {
                        manager.digests.insert(id, digest);
                    }
                    if queued_digest {
                        manager.to_digest.insert(id);
                        manager.digest_wake.notify_one();
                    }
                    manager.catalog.publish(catalog::Catalog::of(&manager));
                }
                return Err(VolumeError::Drive(DriveError::Io(std::io::Error::other(format!(
                    "volume {}: unseal record was not written ({error}); volume remains sealed", id.0
                )))));
            }
            drop(writes);
            return Ok(());
        }
    }

    /// A volume's scheme is one this engine does not read (#159): no clone,
    /// snapshot or restripe of it, which would copy or rewrite its stripes
    /// as the record's `Parity` says rather than as they are.
    pub fn refuse_unknown_scheme(&self, id: &VolumeId) -> Result<(), VolumeError> {
        match self.volumes.get(id).and_then(|h| h.refused().map(str::to_string)) {
            Some(why) => Err(VolumeError::Busy(why)),
            None => Ok(()),
        }
    }

    /// Let this node make erasure-coded volumes (#159), `[redundancy]
    /// erasure_coding`.
    pub fn set_erasure_coding(&mut self, on: bool) {
        self.erasure_coding = on;
    }

    /// Refuse an erasure-coded policy while EC is off on this node (#159).
    pub fn refuse_erasure_off(&self, policy: &RedundancyPolicy) -> Result<(), VolumeError> {
        if policy.is_erasure() && !self.erasure_coding {
            return Err(VolumeError::ErasureCodingOff(policy.spelling()));
        }
        Ok(())
    }

    /// Whether a volume is secret (#74).
    pub fn is_secret(&self, id: &VolumeId) -> bool {
        self.secrets.contains(id)
    }

    /// Make a volume secret (#74). One way: nothing makes it ordinary again
    /// short of deleting it. The caller persists.
    pub fn mark_secret(&mut self, id: VolumeId) -> Result<(), VolumeError> {
        if !self.volumes.contains_key(&id) {
            return Err(VolumeError::VolumeNotFound(id));
        }
        self.secrets.insert(id);
        Ok(())
    }

    /// Refuse `what` (a clone, a snapshot, a copy, a composition, an
    /// export) of a secret volume (#74).
    pub fn refuse_secret(&self, id: &VolumeId, what: &str) -> Result<(), VolumeError> {
        if self.secrets.contains(id) {
            return Err(VolumeError::Secret { id: *id, what: what.to_string() });
        }
        Ok(())
    }

    /// Record a scheme beside a volume's record (#159): what an engine that
    /// writes erasure-coded volumes says of one. The caller persists.
    pub fn set_scheme_ext(&mut self, id: VolumeId, sc: Option<crate::volume::metadata::SchemeExt>) {
        match sc {
            Some(sc) => {
                self.schemes.insert(id, sc);
            }
            None => {
                self.schemes.remove(&id);
            }
        }
    }

    /// The scheme a volume carries beside its record (#159).
    pub fn scheme_ext(&self, id: &VolumeId) -> Option<crate::volume::metadata::SchemeExt> {
        self.schemes.get(id).copied()
    }

    /// Whether a volume keeps to one drive (#153).
    pub fn is_affine(&self, id: &VolumeId) -> bool {
        self.volumes.get(id).is_some_and(|h| h.affine())
    }

    /// A sealed volume's digest and verdict (#384).
    pub fn seal_digest(&self, id: &VolumeId) -> Option<crate::volume::metadata::SealDigest> {
        self.digests.get(id).copied()
    }

    /// Record a sealed volume's digest (or a new verdict on it); `None`
    /// forgets it. The caller persists (owed, #364).
    pub fn set_seal_digest(&mut self, id: VolumeId, d: Option<crate::volume::metadata::SealDigest>) {
        match d {
            Some(d) if self.volumes.contains_key(&id) => {
                self.digests.insert(id, d);
            }
            _ => {
                self.digests.remove(&id);
            }
        }
        self.to_digest.remove(&id);
    }

    /// Every sealed volume's digest, for the checker and health.
    pub fn seal_digests(&self) -> Vec<(VolumeId, crate::volume::metadata::SealDigest)> {
        self.digests.iter().map(|(k, v)| (*k, *v)).collect()
    }

    /// The volumes sealed here that wait for a digest (#384).
    pub fn take_to_digest(&mut self) -> Vec<VolumeId> {
        std::mem::take(&mut self.to_digest).into_iter().filter(|id| self.volumes.contains_key(id)).collect()
    }

    /// How many sealed volumes wait for a digest.
    pub fn digests_waiting(&self) -> usize {
        self.to_digest.len()
    }

    /// Volumes still here that lost mappings at a restore or an adoption,
    /// their slab not attached (#500): id, name, extents dropped. Empty on a
    /// node whose every volume came back whole.
    pub fn lost_mappings(&self) -> Vec<(VolumeId, String, usize)> {
        let mut v: Vec<_> = self
            .lost
            .iter()
            .filter(|(id, _)| self.volumes.contains_key(id))
            .map(|(id, (n, c))| (*id, n.clone(), *c))
            .collect();
        v.sort_by(|a, b| a.1.cmp(&b.1));
        v
    }

    /// What wakes the digester.
    pub fn digest_wake(&self) -> Arc<tokio::sync::Notify> {
        self.digest_wake.clone()
    }

    /// What a volume's access is set to. Say nothing about sealing — ask
    /// [`writable`](Self::writable) for whether a write would land.
    pub fn access(&self, id: &VolumeId) -> Option<Access> {
        self.volumes.get(id).map(|h| h.access())
    }

    /// Whether a write would be taken: not sealed and not read-only.
    pub fn writable(&self, id: &VolumeId) -> bool {
        self.volumes.get(id).map(|h| h.writable()).unwrap_or(false)
    }

    /// Set a volume read-only or read-write, at any point in its life.
    ///
    /// The lever a consumer needs and sealing is not: sealing declares a
    /// volume to be the master copy clones descend from, which is a one-way
    /// statement about what it *is*. This is a setting on an ordinary
    /// clone — published read-only, handed to a rescue guest read-only,
    /// opened again when it is that volume's turn to be written — and it
    /// moves both ways. Persisted, so it survives a restart.
    pub async fn set_access(&mut self, id: VolumeId, access: Access) -> Result<(), VolumeError> {
        let handle = self.volumes.get(&id).ok_or(VolumeError::VolumeNotFound(id))?.clone();
        handle.set_access(access);
        self.persist().await;
        Ok(())
    }

    pub fn fs_info(&self, id: &VolumeId) -> Option<&FsInfo> {
        self.fs_info.get(id)
    }

    /// What this volume belongs to, when anything has said.
    pub fn owner(&self, id: &VolumeId) -> Option<&crate::volume::metadata::Owner> {
        self.owners.get(id)
    }

    /// Where the volume came from (#349).
    pub fn origin(&self, id: &VolumeId) -> crate::volume::metadata::Origin {
        self.origins.get(id).copied().unwrap_or_default()
    }

    /// A rollback copy's mark (#565), when the volume is one.
    pub fn rollback(&self, id: &VolumeId) -> Option<&metadata::RollbackMark> {
        self.rollbacks.get(id)
    }

    /// Every rollback copy's mark (#565).
    pub fn rollbacks(&self) -> &HashMap<VolumeId, metadata::RollbackMark> {
        &self.rollbacks
    }

    /// Mark a volume as a rollback copy (#565), or clear it; written at the
    /// next persist.
    pub fn set_rollback(&mut self, id: VolumeId, mark: Option<metadata::RollbackMark>) -> Result<(), VolumeError> {
        if !self.volumes.contains_key(&id) {
            return Err(VolumeError::VolumeNotFound(id));
        }
        match mark {
            Some(m) => self.rollbacks.insert(id, m),
            None => self.rollbacks.remove(&id),
        };
        Ok(())
    }

    /// A volume's grow policy (#690), when it has one.
    pub fn grow_policy(&self, id: &VolumeId) -> Option<metadata::GrowPolicy> {
        self.grows.get(id).copied()
    }

    /// Set or clear a volume's grow policy (#690); written at the next
    /// persist. A sealed volume (a blank) takes one too: its clones inherit it.
    pub fn set_grow_policy(&mut self, id: VolumeId, policy: Option<metadata::GrowPolicy>) -> Result<(), VolumeError> {
        if !self.volumes.contains_key(&id) {
            return Err(VolumeError::VolumeNotFound(id));
        }
        match policy {
            Some(p) => self.grows.insert(id, p),
            None => self.grows.remove(&id),
        };
        Ok(())
    }

    /// The namespace a volume belongs to (#408): [`metadata::DEFAULT_NAMESPACE`]
    /// unless something said otherwise.
    pub fn namespace(&self, id: &VolumeId) -> &str {
        self.namespaces.get(id).map(String::as_str).unwrap_or(metadata::DEFAULT_NAMESPACE)
    }

    /// Put a volume in a namespace (#408); written at the next persist. A
    /// sealed volume's namespace does not change. The caller checks the name
    /// is free there.
    pub fn set_namespace(&mut self, id: VolumeId, namespace: &str) -> Result<(), VolumeError> {
        let h = self.volumes.get(&id).ok_or(VolumeError::VolumeNotFound(id))?;
        if !metadata::valid_namespace(namespace) {
            return Err(VolumeError::AllocatorError(format!("'{namespace}' is not a namespace name (a DNS-1123 label)")));
        }
        if h.is_sealed() && self.namespace(&id) != namespace {
            return Err(VolumeError::AllocatorError(format!(
                "volume {id} is sealed: its namespace ({}) does not change",
                self.namespace(&id)
            )));
        }
        if namespace == metadata::DEFAULT_NAMESPACE {
            self.namespaces.remove(&id);
        } else {
            self.namespaces.insert(id, namespace.to_string());
        }
        Ok(())
    }

    /// The volumes named `name` in `namespace` (#408), but `except`.
    pub async fn named_in(&self, namespace: &str, name: &str, except: Option<VolumeId>) -> Vec<VolumeId> {
        let mut out = Vec::new();
        for (id, h) in &self.volumes {
            if Some(*id) != except && self.namespace(id) == namespace && h.name().await == name {
                out.push(*id);
            }
        }
        out
    }

    /// Say where a volume came from (#349); written at the next persist.
    pub fn set_origin(&mut self, id: VolumeId, origin: crate::volume::metadata::Origin) {
        if origin == crate::volume::metadata::Origin::Unmarked {
            self.origins.remove(&id);
        } else {
            self.origins.insert(id, origin);
        }
    }

    /// Mark every volume this manager holds with `origin` (#349). What a boot
    /// opens from the release image it claimed, and what an image build lays,
    /// is release content by definition — whatever the engine that composed
    /// it recorded. Returns how many.
    pub fn mark_all(&mut self, origin: crate::volume::metadata::Origin) -> usize {
        let ids: Vec<VolumeId> = self.volumes.keys().copied().collect();
        for id in &ids {
            self.origins.insert(*id, origin);
        }
        ids.len()
    }

    /// Record what a volume belongs to, or forget it with `None` (#115).
    ///
    /// Settable after the fact and not only at create time, because the
    /// volumes that most need an owner are the ones that already exist: a
    /// node's data volumes were cloned at boot by `stormpump`, before there
    /// was an apiserver to own them, and adopting them is how the Kubernetes
    /// view is rebuilt from the storage rather than the other way round.
    pub async fn set_owner(
        &mut self,
        id: VolumeId,
        owner: Option<crate::volume::metadata::Owner>,
    ) -> Result<(), VolumeError> {
        if !self.volumes.contains_key(&id) {
            return Err(VolumeError::VolumeNotFound(id));
        }
        match owner {
            Some(o) => {
                self.owners.insert(id, o);
            }
            None => {
                self.owners.remove(&id);
            }
        }
        self.persist().await;
        Ok(())
    }

    /// Every volume nothing claims — the orphan question, answerable at last.
    ///
    /// Templates and sealed volumes are excluded: a blank is owned by the
    /// node and a golden is owned by whatever clones descend from it, and
    /// neither is a candidate for cleanup on the strength of having no owner.
    pub fn unowned(&self) -> Vec<VolumeId> {
        let mut v: Vec<VolumeId> = self
            .volumes
            .keys()
            .filter(|id| !self.owners.contains_key(id) && !self.templates.contains(id))
            .copied()
            .collect();
        v.sort_by_key(|id| id.0);
        v
    }

    pub async fn set_fs_info(&mut self, id: VolumeId, fs: Option<FsInfo>) -> Result<(), VolumeError> {
        self.set_fs_info_deferred(id, fs)?;
        self.persist().await;
        Ok(())
    }

    /// [`set_fs_info`](Self::set_fs_info) without the persist, for a caller
    /// that persists once at the end of a larger step — a mint is a snapshot
    /// and a record, and two metadata writes where one would do is most of
    /// what it cost (#137).
    pub fn set_fs_info_deferred(&mut self, id: VolumeId, fs: Option<FsInfo>) -> Result<(), VolumeError> {
        if !self.volumes.contains_key(&id) {
            return Err(VolumeError::VolumeNotFound(id));
        }
        match fs {
            Some(f) => {
                self.fs_info.insert(id, f);
            }
            None => {
                self.fs_info.remove(&id);
            }
        }
        Ok(())
    }

    /// Record the filesystem UUID a stamp just wrote.
    pub async fn set_fs_uuid(&mut self, id: VolumeId, uuid: uuid::Uuid) -> Result<(), VolumeError> {
        if !self.volumes.contains_key(&id) {
            return Err(VolumeError::VolumeNotFound(id));
        }
        if let Some(f) = self.fs_info.get_mut(&id) {
            f.uuid = Some(uuid);
        }
        self.persist().await;
        Ok(())
    }

    /// A volume by id or by name.
    pub async fn find_volume(&self, key: &str) -> Option<VolumeId> {
        if let Ok(u) = key.parse::<uuid::Uuid>() {
            if self.volumes.contains_key(&VolumeId(u)) {
                return Some(VolumeId(u));
            }
        }
        for (id, h) in &self.volumes {
            if h.name().await == key {
                return Some(*id);
            }
        }
        None
    }

    /// Keep volume metadata inside `slab_id` instead of (or as well as) a
    /// data directory.
    ///
    /// This is what makes a slab self-describing: the extent maps, the volume
    /// names and the sizes travel with the storage rather than beside it.
    /// An image has nowhere else to put them — there is no filesystem in the
    /// picture until the volume this record names has been exported.
    pub fn persist_to_slab(&mut self, slab_id: SlabId) {
        self.metadata_slabs = vec![slab_id];
    }

    /// The same, for a node whose storage is more than one slab. Each slab
    /// is given the volumes that live on it and nothing else.
    pub fn persist_to_slabs(&mut self, slab_ids: Vec<SlabId>) {
        self.metadata_slabs = slab_ids;
    }

    /// Keep metadata in these slabs as well, ahead of the ones already named.
    ///
    /// First, because order is a decision: a volume with no extents yet is
    /// recorded in the first metadata slab of its own role. On a node that has
    /// just laid its own disk, that slab has to be the local one. Otherwise the
    /// record lives only on an appliance clone that the next boot will not
    /// attach.
    pub fn keep_metadata_in_first(&mut self, slab_ids: &[SlabId]) {
        let mut next: Vec<SlabId> = slab_ids.to_vec();
        next.extend(self.metadata_slabs.iter().copied().filter(|s| !slab_ids.contains(s)));
        self.metadata_slabs = next;
    }

    /// A flow-over empties `sources` into `dest` (#258): from now on `dest`'s
    /// record names every volume with a leg on a source as well as its own.
    ///
    /// Until the flow-over reaches it, a golden lives wholly on the
    /// appliance's clone, so the local disk's record left it out — and a
    /// power cut then left a disk that "is missing N mounted volume(s)", which
    /// the initramfs read as not this node's and installed over (11.63 on
    /// server3). Recorded, the extents on the absent clone are what the next
    /// boot fetches from a fresh one (#171).
    pub fn record_flow_over(&self, dest: SlabId, sources: Vec<SlabId>) {
        // `RECORD_FLOW_OFF_258=1`: the old behaviour, for showing the test
        // fails without it.
        if std::env::var_os("RECORD_FLOW_OFF_258").is_some() {
            return;
        }
        // One entry per destination: the system half and, since #285, the
        // data half flow at once, each into its own local slab.
        let mut f = self.flowing_into.lock().unwrap();
        f.retain(|(d, _)| *d != dest);
        f.push((dest, sources));
    }

    /// Which slab, if any, this manager writes its metadata into. The first
    /// of them where there are several.
    pub fn metadata_slab(&self) -> Option<SlabId> {
        self.metadata_slabs.first().copied()
    }

    /// Every slab this manager writes a copy of its metadata into.
    pub fn metadata_slabs(&self) -> &[SlabId] {
        &self.metadata_slabs
    }

    /// Whether this slab carries part of the manager's own record of itself
    /// — what a delete guard has to ask before removing a drive.
    pub fn is_metadata_slab(&self, id: &SlabId) -> bool {
        self.metadata_slabs.contains(id)
    }

    /// Register a RAID array as a backing device for volumes.
    ///
    /// Formats a slab on the device and registers it in the slab registry.
    /// The `array_id` is kept for backward compatibility with callers that
    /// reference arrays by ID.
    pub async fn add_backing_device(
        &mut self,
        array_id: RaidArrayId,
        device: Arc<dyn BlockDevice>,
    ) {
        let slab = match Slab::format(device, self.slot_size, StorageTier::Hot).await {
            Ok(s) => s,
            Err(e) => {
                tracing::error!("Failed to format slab on array {array_id}: {e}");
                return;
            }
        };
        let slab_id = slab.slab_id();
        {
            let mut reg = self.registry.write().await;
            reg.add(slab);
        }
        self.array_slabs.insert(array_id, slab_id);
        tracing::info!("Registered array {array_id} as slab {}", slab_id.0);
    }

    /// Give a volume another name (#122: a staged release's `<name>@<v>`
    /// becomes `<name>`, and the one it replaces `<name>@<N>`). Refused when
    /// another volume has the name. The device, its exports and attachments
    /// are by id and are not touched; the next boot resolves the new name.
    pub async fn rename_volume(&mut self, id: VolumeId, name: &str) -> Result<(), VolumeError> {
        let handle = self.volumes.get(&id).ok_or(VolumeError::VolumeNotFound(id))?.clone();
        if name.is_empty() {
            return Err(VolumeError::AllocatorError("a volume needs a name".into()));
        }
        // Unique within the volume's namespace (#408).
        let ns = self.namespace(&id).to_string();
        for (other, h) in &self.volumes {
            if *other != id && self.namespace(other) == ns && h.name().await == name {
                return Err(VolumeError::AllocatorError(format!("volume {other} is already called {name}")));
            }
        }
        handle.set_name(name).await;
        // Renamed, a rollback copy is no longer one (#565): an install that
        // sets one aside marks it after renaming it.
        self.rollbacks.remove(&id);
        Ok(())
    }

    /// Give sealed volumes their final names, all of them or none (#442: a
    /// stormdist restore publishes its staged goldens). Every name is
    /// checked free in the volume's namespace first; the renames are then
    /// written by one persist, and put back if it fails, so a golden is
    /// never found by its name before every one of the set is.
    pub async fn publish_sealed(&mut self, items: &[(VolumeId, String)]) -> Result<(), VolumeError> {
        let mut handles = Vec::with_capacity(items.len());
        let mut wanted = std::collections::HashSet::new();
        for (id, name) in items {
            let h = self.volumes.get(id).ok_or(VolumeError::VolumeNotFound(*id))?.clone();
            if !h.is_sealed() {
                return Err(VolumeError::AllocatorError(format!("volume {id} is not sealed: only a sealed volume is published")));
            }
            if name.is_empty() || !wanted.insert((self.namespace(id).to_string(), name.clone())) {
                return Err(VolumeError::AllocatorError(format!("{name:?} is empty or named twice in one publication")));
            }
            let ns = self.namespace(id).to_string();
            for (other, oh) in &self.volumes {
                if other != id && self.namespace(other) == ns && oh.name().await == *name {
                    return Err(VolumeError::AllocatorError(format!("volume {other} is already called {name}")));
                }
            }
            handles.push((h.clone(), h.name().await));
        }
        for ((_, name), (h, _)) in items.iter().zip(&handles) {
            h.set_name(name).await;
        }
        if let Err(e) = self.persist_checked().await {
            for (h, old) in &handles {
                h.set_name(old).await;
            }
            return Err(VolumeError::AllocatorError(format!(
                "{} volumes renamed in memory, but the record was not written ({e}); their names are put back",
                items.len()
            )));
        }
        for (id, _) in items {
            self.rollbacks.remove(id);
        }
        Ok(())
    }

    /// Register a pre-formatted slab directly.
    pub async fn add_slab(&mut self, mut slab: Slab) {
        slab.prepare_sums().await;
        let id = slab.slab_id();
        let mut reg = self.registry.write().await;
        reg.add(slab);
        tracing::info!("Registered slab {}", id.0);
    }

    /// Attach an **existing** slab-formatted device without reformatting.
    ///
    /// Counterpart to `add_backing_device` for the reboot / boot-artifact
    /// path: opens the slab (header + slot table) from the device and
    /// registers it under `array_id`, so `restore()` can resolve volumes
    /// that reference that array. Errors instead of logging — the caller
    /// (initramfs, artifact consumer) must know the attach failed.
    pub async fn open_backing_device(
        &mut self,
        array_id: RaidArrayId,
        device: Arc<dyn BlockDevice>,
    ) -> Result<(), VolumeError> {
        let slab = Slab::open(device).await.map_err(VolumeError::Drive)?;
        self.attach_slab(array_id, slab).await
    }

    /// Register an already-open slab under `array_id`.
    ///
    /// The half of `open_backing_device` that does not re-read the device —
    /// a caller that opened the slab to read its embedded metadata already
    /// holds it, and opening it twice would read the whole slot table again.
    pub async fn attach_slab(
        &mut self,
        array_id: RaidArrayId,
        mut slab: Slab,
    ) -> Result<(), VolumeError> {
        // Another size is another pool (#156), where the records can say
        // each volume's size (format 2).
        if slab.slot_size() != self.slot_size && !self.records_any_size().await {
            return Err(VolumeError::InvalidSize(format!(
                "slab slot size {} does not match manager slot size {}",
                slab.slot_size(),
                self.slot_size,
            )));
        }
        slab.prepare_sums().await;
        let slab_id = slab.slab_id();
        {
            let mut reg = self.registry.write().await;
            reg.add(slab);
        }
        self.array_slabs.insert(array_id, slab_id);
        tracing::info!("Opened array {array_id} as existing slab {}", slab_id.0);
        Ok(())
    }

    /// Create a new thin volume on a specific RAID array.
    ///
    /// The `array_id` parameter maps to a slab for placement preference.
    /// The volume can allocate from any slab if the preferred one is full.
    pub async fn create_volume(
        &mut self,
        name: &str,
        virtual_size: u64,
        array_id: RaidArrayId,
    ) -> Result<VolumeId, VolumeError> {
        let Some(slab) = self.array_slabs.get(&array_id).copied() else {
            return Err(VolumeError::AllocatorError(
                format!("no backing device for array {array_id}")
            ));
        };
        self.create_volume_with(name, virtual_size, CreateOptions::pinned_to(slab)).await
    }

    /// The extent size a new volume gets (#156): what was asked, else bulk for
    /// a volume of [`BULK_FROM`] or more where the role has a bulk pool, else
    /// the node's default, else the smallest size the role has. Sizes other
    /// than the default are recorded only by metadata format 2, so they need
    /// every metadata store to be v2 or to become v2 at its next persist.
    async fn choose_extent_size(
        &self,
        role: SlabRole,
        pinned: Option<SlabId>,
        virtual_size: u64,
        asked: Option<u64>,
    ) -> Result<u64, VolumeError> {
        let (sizes, pin_size) = {
            let reg = self.registry.read().await;
            (reg.sizes_in_role(role), pinned.and_then(|p| reg.get(&p).map(|s| s.slot_size())))
        };
        let v2_ok = self.records_any_size().await;
        if let Some(a) = asked {
            if a < 4096 || !a.is_power_of_two() {
                return Err(VolumeError::InvalidSize(format!("extent size {a}: a power of two of 4 KiB or more")));
            }
            if pin_size.is_some_and(|p| p != a) || (pin_size.is_none() && !sizes.is_empty() && !sizes.contains(&a)) {
                return Err(VolumeError::InvalidSize(format!(
                    "no {role} slab with {a}-byte slots to place it in (this node has {sizes:?})"
                )));
            }
            if a != self.slot_size && !v2_ok {
                return Err(VolumeError::InvalidSize(format!(
                    "{a}-byte extents are recorded only by metadata format 2 ([metadata] format = 2)"
                )));
            }
            return Ok(a);
        }
        if let Some(p) = pin_size {
            return Ok(p);
        }
        if v2_ok && virtual_size >= BULK_FROM && sizes.contains(&BULK_EXTENT) {
            return Ok(BULK_EXTENT);
        }
        if sizes.is_empty() || sizes.contains(&self.slot_size) || !v2_ok {
            return Ok(self.slot_size);
        }
        Ok(sizes[0])
    }

    /// Whether every place this manager records volumes can record a
    /// volume's own extent size (#156): metadata format 2, or format 2 the
    /// default (a v1 metadata slab migrates at the next persist).
    async fn records_any_size(&self) -> bool {
        if crate::drive::slab::default_format() == crate::drive::slab::SLAB_VERSION_2 {
            return true;
        }
        if self.metadata_slabs.is_empty() && self.metadata_store.is_none() {
            return true;
        }
        (self.metadata_store.is_none() || self.dir_v2()) && !self.v1_sinks().await
    }

    /// The slab an array's storage is, when the array has one here.
    pub fn array_slab(&self, array_id: &RaidArrayId) -> Option<SlabId> {
        self.array_slabs.get(array_id).copied()
    }

    /// The volumes on an array's slab: pinned to it, or with any leg there.
    pub async fn volumes_on_slab(&self, slab: SlabId) -> Vec<(VolumeId, String, bool)> {
        let on: HashSet<VolumeId> = {
            let gem = self.gem.read().await;
            let mut on: HashSet<VolumeId> = gem
                .resident_ids()
                .into_iter()
                .filter(|v| gem.get_volume_map(v).map(|m| m.all_legs().any(|l| l.slab_id == slab)).unwrap_or(false))
                .collect();
            // A map not in memory says which slabs it is on (#158).
            on.extend(gem.cold_ids().into_iter().filter(|v| gem.cold(v).is_some_and(|c| c.slabs.contains(&slab))));
            on
        };
        let mut out = Vec::new();
        for (id, h) in &self.volumes {
            let pinned = h.pinned_slab() == Some(slab);
            if pinned || on.contains(id) {
                out.push((*id, h.name().await, pinned));
            }
        }
        out.sort_by(|a, b| a.1.cmp(&b.1));
        out
    }

    /// An array that is one consumer's storage (#150): its slab is formatted
    /// in the data role, *dedicated* (nothing unpinned allocates on it), and
    /// with a metadata region of its own that carries the records of the
    /// volumes pinned to it — so a head that reassembles the same members can
    /// adopt the slab and find its volumes. Returns the slab.
    pub async fn add_dedicated_array(
        &mut self,
        array_id: RaidArrayId,
        device: Arc<dyn BlockDevice>,
    ) -> Result<SlabId, VolumeError> {
        self.add_array_slab(array_id, device, true).await
    }

    /// Format an array's slab in the data role with a metadata region of its
    /// own — dedicated (#150), or in the general pool, which is what a RAID
    /// set on a shelf is (#252): volumes are allocated onto it like onto any
    /// drive, and the slab carries their records, so a restart that
    /// reassembles the set finds them on it.
    pub async fn add_array_slab(
        &mut self,
        array_id: RaidArrayId,
        device: Arc<dyn BlockDevice>,
        dedicated: bool,
    ) -> Result<SlabId, VolumeError> {
        let slab = Self::format_array_slab(self.slot_size, array_id, device, dedicated).await?;
        self.attach_array_slab(array_id, slab).await
    }

    /// Format on the device before taking the volume-manager mutex. Array
    /// creation can take seconds here on a slow member; only registration
    /// and the in-memory catalog publication need the manager.
    pub async fn format_array_slab(
        slot_size: u64,
        array_id: RaidArrayId,
        device: Arc<dyn BlockDevice>,
        dedicated: bool,
    ) -> Result<Slab, VolumeError> {
        let cap = device.capacity_bytes();
        let mut fmt = crate::drive::slab::SlabFormat::new(slot_size, StorageTier::Hot)
            .with_role(SlabRole::Data)
            .with_auto_metadata(cap);
        if dedicated {
            // Room in the table for the array to grow fourfold in place, as
            // a node's data slab has (#318): a leg expanded under the head.
            fmt = fmt.dedicated().with_growth(cap.saturating_mul(4));
        }
        let slab = Slab::format_with(device, fmt)
            .await
            .map_err(|e| VolumeError::AllocatorError(format!("formatting the slab on array {array_id}: {e}")))?;
        Ok(slab)
    }

    /// Register an already formatted slab. The API's deferred persist writes
    /// its records after releasing the manager; callers can publish a catalog
    /// before building the immediate create response.
    pub async fn attach_array_slab(&mut self, array_id: RaidArrayId, mut slab: Slab) -> Result<SlabId, VolumeError> {
        slab.prepare_sums().await;
        let slab_id = slab.slab_id();
        let dedicated = slab.is_dedicated();
        self.registry.write().await.add(slab);
        self.array_slabs.insert(array_id, slab_id);
        if !self.metadata_slabs.contains(&slab_id) {
            self.metadata_slabs.push(slab_id);
        }
        tracing::info!(
            "array {array_id} is {} slab {}",
            if dedicated { "dedicated" } else { "general-pool" },
            slab_id.0
        );
        self.persist().await;
        Ok(slab_id)
    }

    /// Grow an array's slab into its device's capacity, after the array grew
    /// (#318): `(slots before, slots after, why it stopped short)`. A slab
    /// formatted with no room in its slot table (a dedicated slab from before
    /// #318) grows as far as its table reaches, and says so.
    pub async fn grow_array_slab(&self, array_id: &RaidArrayId) -> Result<(u64, u64, Option<String>), VolumeError> {
        let Some(slab_id) = self.array_slabs.get(array_id).copied() else {
            return Err(VolumeError::AllocatorError(format!("array {array_id} has no slab here")));
        };
        let mut reg = self.registry.write().await;
        let Some(slab) = reg.get_mut(&slab_id) else {
            return Err(VolumeError::AllocatorError(format!("array {array_id}'s slab {} is not registered", slab_id.0)));
        };
        let before = slab.total_slots();
        slab.grow()
            .await
            .map_err(|e| VolumeError::AllocatorError(format!("growing slab {} on array {array_id}: {e}", slab_id.0)))?;
        let after = slab.total_slots();
        let fits = slab.device().capacity_bytes().saturating_sub(slab.data_offset()) / slab.slot_size();
        let short = (fits > after).then(|| {
            format!(
                "the slab's slot table has room for {} slots and the array holds {fits}: \
                 formatted with no room to grow (before #318); move its volumes to a new array to use the rest",
                slab.table_capacity()
            )
        });
        if after > before {
            tracing::info!("array {array_id}: slab {} grown from {before} to {after} slots", slab_id.0);
        }
        Ok((before, after, short))
    }

    /// Forget a flow-over's source slab once nothing is left on it (#358).
    ///
    /// The appliance's clone (over NVMe/TCP) stayed registered after a
    /// complete flow-over, so every persist on the node went on flushing it,
    /// and writing records to it, for the rest of the boot. That made the
    /// node's metadata durability depend on a connection it no longer
    /// needed. On the Dell one such flush never returned and held the volume
    /// manager for hours. Refused (`Ok(false)`) while any volume still has a
    /// leg there. The slab itself is left as it is: it is the appliance's
    /// per-boot clone, released by the next claim.
    pub async fn retire_drained_slab(&mut self, slab: SlabId) -> Result<bool, VolumeError> {
        if !self.volumes_on_slab(slab).await.is_empty() {
            return Ok(false);
        }
        if self.registry.write().await.remove(&slab).is_none() {
            return Ok(false);
        }
        self.metadata_slabs.retain(|s| *s != slab);
        self.records_on_slab.lock().unwrap_or_else(|e| e.into_inner()).remove(&slab);
        {
            let mut f = self.flowing_into.lock().unwrap_or_else(|e| e.into_inner());
            for (_, sources) in f.iter_mut() {
                sources.retain(|s| *s != slab);
            }
            f.retain(|(_, sources)| !sources.is_empty());
        }
        // The caller persists once it has let go of the manager
        // (`persist_detached`): a persist here ran under its lock, across
        // the device flushes (#364, #415).
        Ok(true)
    }

    /// Forget an array's slab: refused while any volume is pinned to it or
    /// has a leg there, since removing it would take their data (#150).
    pub async fn remove_array(&mut self, array_id: &RaidArrayId) -> Result<(), VolumeError> {
        let Some(slab) = self.array_slabs.get(array_id).copied() else {
            return Ok(());
        };
        let on = self.volumes_on_slab(slab).await;
        if !on.is_empty() {
            let names: Vec<String> = on.iter().map(|(_, n, _)| n.clone()).collect();
            return Err(VolumeError::AllocatorError(format!(
                "array {array_id} holds {} volume(s): {}",
                on.len(),
                names.join(", ")
            )));
        }
        self.registry.write().await.remove(&slab);
        self.array_slabs.remove(array_id);
        self.metadata_slabs.retain(|s| *s != slab);
        self.persist().await;
        Ok(())
    }

    /// Every volume on an array's slab, or pinned to it (one with no extent
    /// yet has no leg to find it by), by id and name.
    pub async fn volumes_of_array(&self, array_id: &RaidArrayId) -> Vec<(VolumeId, String)> {
        let Some(slab) = self.array_slabs.get(array_id).copied() else {
            return Vec::new();
        };
        let mut ids: Vec<(VolumeId, String)> = self.volumes_on_slab(slab).await.into_iter().map(|(id, n, _)| (id, n)).collect();
        for (id, h) in &self.volumes {
            if h.pinned_slab() == Some(slab) && !ids.iter().any(|(i, _)| i == id) {
                ids.push((*id, h.name().await));
            }
        }
        ids
    }

    /// Let go of an array's slab and every volume on it **without writing
    /// anything** (#296: a RAID head handed to another engine, stormstorage#33):
    /// no persist, no slot-table sync, no erase, no metadata write. The
    /// volumes are dropped from memory (a handle still held is refused from
    /// here), the slab from the registry. The members then belong to the
    /// engine that assembles them next, as if this one had died. Refused for
    /// a volume held (attached: the caller withdraws first) and for one with
    /// legs off the array (it cannot be let go of in half). The volumes let
    /// go of, by id and name.
    pub async fn release_array(&mut self, array_id: &RaidArrayId) -> Result<Vec<(VolumeId, String)>, VolumeError> {
        let Some(slab) = self.array_slabs.get(array_id).copied() else {
            return Ok(Vec::new());
        };
        let ids = self.volumes_of_array(array_id).await;
        for (id, name) in &ids {
            gem::ensure_resident(&self.gem, *id)
                .await
                .map_err(|e| VolumeError::AllocatorError(format!("{name}: loading its map: {e}")))?;
            let off = {
                let g = self.gem.read().await;
                g.get_volume_map(id).is_some_and(|m| {
                    m.all_legs().any(|l| l.slab_id != slab) || m.parity.values().any(|grp| grp.legs.iter().any(|l| l.slab_id != slab))
                })
            };
            if off {
                return Err(VolumeError::AllocatorError(format!(
                    "{name} has extents off array {array_id}: it cannot be released with it"
                )));
            }
            let by = self.holds.held_by(id.0);
            if !by.is_empty() {
                return Err(VolumeError::InUse { id: *id, by });
            }
        }
        for (id, _) in &ids {
            if let Some(h) = self.volumes.remove(id) {
                h.refuse(format!("volume {} was released to another engine with its array (#296)", id.0));
            }
            self.present.remove(id);
            self.parents.remove(id);
            self.fs_info.remove(id);
            self.owners.remove(id);
            self.origins.remove(id);
            self.digests.remove(id);
            self.to_digest.remove(id);
            self.schemes.remove(id);
            self.namespaces.remove(id);
            self.rollbacks.remove(id);
            self.grows.remove(id);
            self.retentions.remove(id);
            self.secrets.remove(id);
            self.gem.write().await.remove_volume(*id);
        }
        self.registry.write().await.remove(&slab);
        self.array_slabs.remove(array_id);
        self.metadata_slabs.retain(|s| *s != slab);
        self.records_on_slab.lock().unwrap_or_else(|e| e.into_inner()).remove(&slab);
        Ok(ids)
    }

    /// Create a new thin volume without binding it to a specific array.
    ///
    /// Slab placement happens at write time via the registry, so the volume
    /// can allocate from any registered slab. Used by the /v1 management
    /// surface where placement is expressed in nodes, not arrays.
    pub async fn create_volume_any(
        &mut self,
        name: &str,
        virtual_size: u64,
    ) -> Result<VolumeId, VolumeError> {
        self.create_volume_with(name, virtual_size, CreateOptions::default()).await
    }

    /// Create a volume with a redundancy policy.
    ///
    /// The policy is a boundary: a node that cannot put every leg of an
    /// extent on a distinct domain at the policy's rung refuses the volume
    /// now, rather than the first write finding out. Thin sizing is not
    /// checked — a volume larger than any one drive is the normal case,
    /// since each extent picks its own slabs.
    /// Whether this node is a system pair with both drives here (#350): a
    /// registered data slab names another registered data slab as its
    /// partner. (#402's split names a data slab from a system slab.)
    pub async fn is_system_pair(&self) -> bool {
        let reg = self.registry.read().await;
        let paired = reg
            .iter()
            .filter(|(_, s)| s.is_data())
            .any(|(_, s)| s.partner().is_some_and(|p| reg.get(&p).is_some_and(|q| q.is_data())));
        paired
    }

    /// The drives this node's system half is on (#573, #866), as the legs
    /// mend counted them: from now on a System-role volume made or cloned
    /// here is mirrored across them from its first write, never left for
    /// the next start's mend (forge1: 12,930 extents on one leg after 29 h).
    pub fn set_system_legs(&mut self, n: usize) {
        self.system_legs = u8::try_from(n).unwrap_or(u8::MAX);
    }

    pub fn system_legs(&self) -> u8 {
        self.system_legs
    }

    /// `policy`, raised to `mirror:n` at the drive for a System-role volume
    /// not pinned to a slab on a node whose system half is on `n` >= 2
    /// drives (#866): what the legs mend would give it, given at once.
    fn with_system_legs(&self, role: SlabRole, pinned: bool, policy: RedundancyPolicy) -> RedundancyPolicy {
        if self.system_legs < 2 || role != SlabRole::System || pinned {
            return policy;
        }
        crate::pair::mirror_policy(&policy, self.system_legs).unwrap_or(policy)
    }

    pub async fn create_volume_with(
        &mut self,
        name: &str,
        virtual_size: u64,
        opts: CreateOptions,
    ) -> Result<VolumeId, VolumeError> {
        let id = self.create_volume_with_deferred(name, virtual_size, opts).await?;
        // A create whose record was not written is not reported made (#366):
        // the volume is taken back (it holds nothing yet) and the error said.
        if let Err(e) = self.persist_checked().await {
            let _ = self.delete_volume(id).await;
            return Err(persist_failed(id, "create", e));
        }
        Ok(id)
    }

    /// [`create_volume_with`](Self::create_volume_with) without the persist
    /// (#776): the caller persists with no lock held
    /// ([`persist_detached_checked`](Self::persist_detached_checked)) and
    /// deletes the volume if that fails. A persist under the manager's lock
    /// held forge1's for 1-2 s each replicated volume, 53 s once, and every
    /// API request waited behind it.
    pub async fn create_volume_with_deferred(
        &mut self,
        name: &str,
        virtual_size: u64,
        mut opts: CreateOptions,
    ) -> Result<VolumeId, VolumeError> {
        self.refuse_if_undurable().await?;
        // On a system pair (#350) every volume is mirrored across its two
        // drives, the new ones from their first write: a volume made with no
        // policy of its own is `mirror:2` spread at `drive`.
        if opts.redundancy.is_none() && opts.placement.pinned.is_none() && self.is_system_pair().await {
            opts.redundancy = RedundancyPolicy::mirror(2).at("drive");
        }
        self.refuse_erasure_off(&opts.redundancy)?;
        // The role is settled here, once, and written onto the handle: an
        // unspecified role means "wherever this node keeps volumes", which is
        // the system slabs on a node that has them and the data slabs on a
        // node that does not (#93).
        if let Some(pin) = opts.placement.pinned {
            if !opts.redundancy.is_none() {
                return Err(VolumeError::AllocatorError(format!(
                    "a volume pinned to one slab cannot be {}: its redundancy is the array's",
                    opts.redundancy.spelling()
                )));
            }
            if self.registry.read().await.get(&pin).is_none() {
                return Err(VolumeError::AllocatorError(format!("slab {} is not attached", pin.0)));
            }
        }
        let role = match (opts.placement.pinned, opts.role) {
            // A pinned volume is in its slab's half, whatever else was said.
            (Some(pin), _) => self.registry.read().await.role_of(&pin),
            (None, Some(r)) => r,
            (None, None) => self.registry.read().await.default_role(opts.extent_size.unwrap_or(0)),
        };
        // A `storage:` layout's system half (#866): mirrored across its legs
        // from the first write, as the pair above.
        opts.redundancy = self.with_system_legs(role, opts.placement.pinned.is_some(), opts.redundancy);
        let extent_size = self.choose_extent_size(role, opts.placement.pinned, virtual_size, opts.extent_size).await?;
        let needed = opts.redundancy.scheme.width();
        if needed > 1 {
            let available = self
                .registry
                .read()
                .await
                .distinct_domains_with_space_in_role(&opts.redundancy.spread, role, extent_size);
            if available < needed {
                return Err(VolumeError::InsufficientDomains {
                    policy: opts.redundancy.spelling(),
                    needed,
                    available,
                });
            }
        }
        if let Some(ns) = &opts.namespace {
            if !metadata::valid_namespace(ns) {
                return Err(VolumeError::AllocatorError(format!("'{ns}' is not a namespace name (a DNS-1123 label)")));
            }
        }
        let placement = PlacementPolicy { role, ..opts.placement };
        let vol = match opts.id {
            Some(id) if self.volumes.contains_key(&id) => {
                return Err(VolumeError::AllocatorError(format!("volume {id} already exists")));
            }
            Some(id) => ThinVolume::restore(id, name.to_string(), virtual_size, extent_size),
            None => ThinVolume::new(name.to_string(), virtual_size, extent_size),
        };
        let id = vol.id();
        let parity = opts.redundancy.scheme.is_parity();
        let handle = Arc::new(ThinVolumeHandle::with_redundancy(
            vol,
            self.gem.clone(),
            self.registry.clone(),
            placement,
            opts.redundancy,
        ));
        if let (Some(store), true) = (&self.metadata_store, parity) {
            handle.use_stripe_log(store.dir());
        }
        self.volumes.insert(id, handle);
        self.present.insert(id);
        self.origins.insert(id, crate::volume::metadata::Origin::Node);
        if let Some(ns) = opts.namespace.filter(|n| n != metadata::DEFAULT_NAMESPACE) {
            self.namespaces.insert(id, ns);
        }
        Ok(id)
    }

    /// Take on the slabs already present on a drive, and the volumes they
    /// describe, without writing anything.
    ///
    /// An appliance is handed a whole-disk image and serves it. The goldens
    /// inside it are volumes in a slab in one of its partitions, and until
    /// they are attached the engine serving that image cannot name them —
    /// which is why an image's contents could only be reached by booting a
    /// node from it. Adoption opens them where they lie.
    ///
    /// **Nothing is written.** The slabs are opened, their volume records read
    /// and their mappings restored into the live map. A volume already known
    /// is left exactly as it is: adopting a drive twice, or adopting one whose
    /// volumes another drive already provided, changes nothing.
    ///
    /// **A slab whose slot size disagrees with this manager's is refused.**
    /// That mismatch is not a detail — the volume layer divides by one and the
    /// slab addresses by the other, so every extent would be written across
    /// its neighbours. It is the defect that corrupted the serving path, and
    /// it is not going to be reintroduced through the back door.
    ///
    /// Adoption lasts for this run. It is a runtime action against a drive the
    /// engine has open, not a change to what the engine is configured to hold.
    pub async fn adopt_slabs(
        &mut self,
        found: Vec<crate::drive::discover::FoundSlab>,
    ) -> Result<AdoptReport, VolumeError> {
        self.adopt_slabs_going(found, &HashSet::new()).await
    }

    /// [`adopt_slabs`](Self::adopt_slabs), `going` the volumes the caller
    /// deletes once they are adopted (#500): an install's old-release strays
    /// (#369), whose records may name an earlier release's appliance slab
    /// that is never attached again. What they drop is said at INFO, as
    /// theirs; a WARN is kept for a volume that stays.
    pub async fn adopt_slabs_going(
        &mut self,
        mut found: Vec<crate::drive::discover::FoundSlab>,
        going: &HashSet<VolumeId>,
    ) -> Result<AdoptReport, VolumeError> {
        let mut report = AdoptReport::default();
        if found.is_empty() {
            return Ok(report);
        }

        let mut metadata_slabs = Vec::new();
        // Slabs whose own metadata region should carry the record from now on.
        let mut adopted_meta: Vec<SlabId> = Vec::new();
        let any_size = self.records_any_size().await;
        // Their checksums (#869), before anything holds their devices and
        // with no lock held.
        for f in &mut found {
            let attached = self.registry.read().await.get(&f.slab.slab_id()).is_some();
            if !attached && (f.slab.slot_size() == self.slot_size || any_size) {
                f.slab.prepare_sums().await;
            }
        }
        {
            let mut reg = self.registry.write().await;
            for f in found {
                let id = f.slab.slab_id();
                if f.slab.slot_size() != self.slot_size && !any_size {
                    return Err(VolumeError::InvalidSize(format!(
                        "slab {} in {} has {}-byte slots and this engine addresses \
                         {}-byte extents: adopting it would write every extent \
                         across its neighbours",
                        id.0, f.label, f.slab.slot_size(), self.slot_size
                    )));
                }
                if reg.get(&id).is_some() {
                    report.already_attached += 1;
                    continue;
                }
                if f.slab.has_metadata_region() {
                    metadata_slabs.push(id);
                }
                adopted_meta.push(id);
                report.slabs.push((id, f.label, f.slab.role().to_string()));
                reg.add(f.slab);
            }
        }

        // The records live in the slab, which is the only place they can live
        // for storage that arrived as a file: there is no data directory
        // belonging to an image.
        // Each record with the role of the slab it was read from: a volume
        // with no extents yet is recorded in a metadata slab of its own role,
        // and that is the only place its role is written down (#141).
        let mut records: Vec<(metadata::VolumeRecord, SlabRole)> = Vec::new();
        let mut arrays_found: Vec<(RaidArrayId, SlabId)> = Vec::new();
        {
            let reg = self.registry.read().await;
            let mut seen: HashSet<VolumeId> = HashSet::new();
            for slab_id in &metadata_slabs {
                let Some(slab) = reg.get(slab_id) else { continue };
                let home = slab.role();
                let doc = match metav2::read_slab(slab).await {
                    Ok(Some(d)) => d,
                    Ok(None) => continue,
                    Err(e) => {
                        tracing::warn!(slab = %slab_id, "adopt: metadata unreadable: {e}");
                        continue;
                    }
                };
                // The arrays a slab says it is (#150): what lets a volume
                // pinned to an array find that array's slab on a new head.
                for a in &doc.arrays {
                    arrays_found.push((a.array_id, *slab_id));
                }
                for v in doc.volumes {
                    if seen.insert(v.id) {
                        records.push((v, home));
                    }
                }
            }
        }
        for (array, slab) in arrays_found {
            self.array_slabs.entry(array).or_insert(slab);
        }

        // The slot tables of what was just adopted, reconciled with the
        // records the way `restore` does (#171). The records are rewritten
        // only now and then; every allocation since is in a slot table, and
        // mapping from the records alone lost it — a volume came back holding
        // what it held at its last record, not what was flushed since.
        // Each adopted slab's table read once, with no lock held (#155).
        let view = {
            let sources = {
                let reg = self.registry.read().await;
                reg.iter().filter(|(id, _)| adopted_meta.contains(id)).map(|(_, s)| s.view_source()).collect()
            };
            gem::SlotView::read(sources).await.map_err(VolumeError::Drive)?
        };
        let mut rebuilt = GlobalExtentMap::rebuild_from_view(&view);
        let parent_of: HashMap<VolumeId, VolumeId> =
            records.iter().filter_map(|(v, _)| v.parent.map(|p| (v.id, p))).collect();
        let live: HashSet<VolumeId> =
            records.iter().map(|(v, _)| v.id).chain(self.volumes.keys().copied()).collect();
        let lineage = |mut id: VolumeId| -> HashSet<VolumeId> {
            let mut set = HashSet::new();
            while set.insert(id) && set.len() < 256 {
                match parent_of.get(&id) {
                    Some(p) => id = *p,
                    None => break,
                }
            }
            set
        };
        let mut absorbed: HashSet<VolumeId> = HashSet::new();
        let mut reclaim: Vec<Reclaim> = Vec::new();
        let mut dropped = Dropped { going: going.clone(), ..Default::default() };

        for (vrec, home) in records {
            if self.volumes.contains_key(&vrec.id) {
                report.already_known += 1;
                continue;
            }

            // Only what these drives can serve: a leg on a slab that is not
            // attached is dropped (and said so) by the reconciliation.
            {
                let reg = self.registry.read().await;
                reconcile_record(&reg, &view, &mut rebuilt, &vrec, &lineage(vrec.id), &live, &parent_of, &mut reclaim, &mut dropped);
                for (stripe, g) in &vrec.parity {
                    rebuilt.insert_parity(vrec.id, *stripe, g.clone());
                }
            }
            absorbed.insert(vrec.id);

            // Where a volume already lives is what it is — the same rule
            // `restore` uses. A volume adopted out of a data slab that came
            // back as `system` could not allocate into the slab it is sitting
            // in: every later write would look for a system slab and find
            // none.
            let role = {
                let reg = self.registry.read().await;
                vrec.extents
                    .values()
                    .next()
                    .map(|loc| reg.role_of(&loc.slab_id))
                    .unwrap_or(home)
            };
            let extent_size = restored_extent_size(&*self.registry.read().await, &vrec, self.slot_size)?;
            let vol = ThinVolume::restore(vrec.id, vrec.name.clone(), vrec.virtual_size, extent_size);
            let handle = Arc::new(ThinVolumeHandle::with_redundancy(
                vol,
                self.gem.clone(),
                self.registry.clone(),
                PlacementPolicy {
                    role,
                    pinned: vrec.array_id.and_then(|a| self.array_slabs.get(&a).copied()),
                    layout: vrec.layout,
                    ..PlacementPolicy::preferring(vrec.tier.unwrap_or(StorageTier::Hot))
                },
                vrec.redundancy.clone(),
            ));
            handle.set_failed_slabs(vrec.failed_slabs.iter().copied());
            // An affine volume keeps to the slab most of it is on (#153).
            handle.set_affinity(affinity_of(&vrec));
            handle.set_sealed(vrec.sealed);
            handle.set_lba(vrec.lba);
            if vrec.template {
                self.templates.insert(vrec.id);
            }
            handle.set_access(vrec.access);
            if let Some(fs) = vrec.fs.clone() {
                self.fs_info.insert(vrec.id, fs);
            }
            if let Some(owner) = vrec.owner.clone() {
                self.owners.insert(vrec.id, owner);
            }
            // Its retention (#694), as a restore reads it: an adopted
            // ephemeral volume was taken as keep.
            self.retentions.insert(vrec.id, vrec.retention);
            if vrec.origin != crate::volume::metadata::Origin::Unmarked {
                self.origins.insert(vrec.id, vrec.origin);
            }
            if let Some(d) = vrec.digest {
                self.digests.insert(vrec.id, d);
            }
            if vrec.secret {
                self.secrets.insert(vrec.id);
            }
            if let Some(sc) = vrec.scheme {
                self.schemes.insert(vrec.id, sc);
                if !sc.known() {
                    let why = sc.refusal(&vrec.name, &vrec.id);
                    tracing::warn!("{why}");
                    handle.refuse(why);
                }
            }
            if let Some(ns) = vrec.namespace.clone().filter(|n| n != metadata::DEFAULT_NAMESPACE) {
                self.namespaces.insert(vrec.id, ns);
            }
            if let Some(r) = vrec.rollback.clone() {
                self.rollbacks.insert(vrec.id, r);
            }
            if let Some(g) = vrec.grow {
                self.grows.insert(vrec.id, g);
            }
            self.volumes.insert(vrec.id, handle);
            self.present.insert(vrec.id);
            if let Some(parent) = vrec.parent {
                self.parents.insert(vrec.id, parent);
            }
            report.volumes.push((vrec.id, vrec.name, vrec.virtual_size));
        }
        {
            let mut gem = self.gem.write().await;
            gem.absorb(rebuilt, &absorbed);
            let mut reg = self.registry.write().await;
            reclaim_slots(&mut reg, &reclaim).await;
            raise_shares(&mut reg, &view, &mut gem).await;
        }
        dropped.report();
        dropped.lost_into(&mut self.lost);

        // An adopted slab keeps its own record from here on. Storage that
        // arrived as a file has no data directory of its own, and a store
        // whose contents live only in the process that imported them is a
        // store that does not survive a restart — which is what happened to
        // the first parts store built this way.
        for id in adopted_meta {
            if !self.metadata_slabs.contains(&id) {
                self.metadata_slabs.push(id);
            }
        }
        if !self.metadata_slabs.is_empty() {
            self.persist().await;
        }

        Ok(report)
    }

    /// Move a volume onto another tier, without dragging anything else with it.
    ///
    /// Extent by extent, so the volume keeps serving throughout, and shared
    /// extents are copied rather than moved — see
    /// [`ThinVolumeHandle::relocate_extent`]. What that yields is the demotion
    /// rule an appliance actually wants: last month's image ends up whole on
    /// the slow drive, whatever it still shares with this month's stays on the
    /// fast one, and whatever nothing else references gives its space back.
    ///
    /// The caller decides *when*. This decides *what moves*.
    pub async fn retier_volume(
        &mut self,
        id: VolumeId,
        tier: StorageTier,
    ) -> Result<RetierReport, VolumeError> {
        let handle = self
            .volumes
            .get(&id)
            .ok_or(VolumeError::VolumeNotFound(id))?
            .clone();
        let report = Self::retier_work(handle, self.gem.clone(), self.registry.clone(), id, tier).await?;
        self.persist().await;
        tracing::info!(volume = %id, tier = %tier, moved = report.moved,
            copied = report.copied, failed = report.failed, "retier complete");
        Ok(report)
    }

    /// Run the extent copy without holding the manager. A retier can take
    /// minutes, and an API inventory must not queue behind that work.
    pub async fn retier_volume_unlocked(
        vm: &crate::lockwatch::TrackedMutex<VolumeManager>,
        id: VolumeId,
        tier: StorageTier,
    ) -> Result<RetierReport, VolumeError> {
        let (handle, gem, registry, _op) = {
            let m = vm.lock().await;
            let handle = m.volumes.get(&id).ok_or(VolumeError::VolumeNotFound(id))?.clone();
            let op = m.begin_op(id, "retier")
                .map_err(|running| VolumeError::Busy(format!("volume {id} has a {running} running")))?;
            (handle, m.gem.clone(), m.registry.clone(), op)
        };
        let report = Self::retier_work(handle, gem, registry, id, tier).await?;
        Self::persist_detached_checked(vm).await.map_err(|e| persist_failed(id, "retier", e))?;
        tracing::info!(volume = %id, tier = %tier, moved = report.moved,
            copied = report.copied, failed = report.failed, "retier complete");
        Ok(report)
    }

    async fn retier_work(
        handle: Arc<ThinVolumeHandle>,
        gem: Arc<crate::lockwatch::TrackedRwLock<GlobalExtentMap>>,
        registry: Arc<crate::lockwatch::TrackedRwLock<SlabRegistry>>,
        id: VolumeId,
        tier: StorageTier,
    ) -> Result<RetierReport, VolumeError> {
        let role = handle.placement_role();

        let dest = {
            let reg = registry.read().await;
            reg.best_slab_for_tier_in_role(tier, role, handle.extent_size())
                .ok_or_else(|| VolumeError::InvalidSize(format!(
                    "no {tier} slab in the {role} role to move to"
                )))?
        };

        gem::ensure_resident(&gem, id).await.map_err(|e| VolumeError::InvalidSize(e.to_string()))?;
        let todo: Vec<u64> = {
            let map = gem.read().await;
            map.volume_extents(&id)
                .map(|it| {
                    it.filter(|(_, loc)| loc.legs().any(|l| l.slab_id != dest))
                        .map(|(vext, _)| vext)
                        .collect()
                })
                .unwrap_or_default()
        };

        let mut report = RetierReport { destination: dest, ..Default::default() };
        for vext in todo {
            match handle.relocate_extent(vext, dest).await {
                Ok(crate::volume::thin::Relocated::Moved) => report.moved += 1,
                Ok(crate::volume::thin::Relocated::Copied) => report.copied += 1,
                Ok(_) => report.already += 1,
                Err(e) => {
                    report.failed += 1;
                    tracing::warn!(volume = %id, extent = vext, "retier: {e}");
                    // A handful of bad extents is worth reporting and pushing
                    // past; a wall of them means something is wrong with the
                    // destination and every further attempt makes it worse.
                    if report.failed > 16 {
                        tracing::error!(volume = %id, "retier: giving up after repeated failures");
                        break;
                    }
                }
            }
            // One extent per iteration, so I/O to the volume interleaves with
            // the move rather than queueing behind all of it.
            tokio::task::yield_now().await;
        }

        Ok(report)
    }

    /// Compose a volume from other volumes, sharing their extents.
    ///
    /// The components are usually sealed goldens, and the result is a disk
    /// made *of* them rather than a copy of them: nothing is read, nothing is
    /// written, and the slots they already occupy are simply referenced once
    /// more. Writing to the result copies on write, the same as a clone.
    ///
    /// Each component is placed at the byte offset given, and takes its span
    /// from the source's virtual size — a sparse golden still owns the whole
    /// span it was sized for.
    pub async fn compose_volume(
        &mut self,
        name: &str,
        declared_size: Option<u64>,
        placements: &[(VolumeId, u64)],
    ) -> Result<VolumeId, VolumeError> {
        let id = self.compose_volume_deferred(name, declared_size, placements).await?;
        self.persist().await;
        Ok(id)
    }

    /// Compose in memory; the shared-manager caller persists after releasing
    /// its mutex so metadata device writes do not hold unrelated API calls.
    pub async fn compose_volume_deferred(
        &mut self,
        name: &str,
        declared_size: Option<u64>,
        placements: &[(VolumeId, u64)],
    ) -> Result<VolumeId, VolumeError> {
        self.refuse_if_undurable().await?;
        let mut components = Vec::with_capacity(placements.len());
        let mut sizes: Vec<u64> = Vec::new();
        for (source, at) in placements {
            self.refuse_unknown_scheme(source)?;
            self.refuse_secret(source, "composition")?;
            let handle = self.volumes.get(source)
                .ok_or(VolumeError::VolumeNotFound(*source))?;
            components.push(compose::Component {
                source: *source,
                at: *at,
                span: handle.capacity_bytes(),
            });
            sizes.push(handle.extent_size());
            gem::ensure_resident(&self.gem, *source).await.map_err(|e| VolumeError::InvalidSize(e.to_string()))?;
        }
        // A composition shares its members' extents: one size (#156).
        sizes.sort_unstable();
        sizes.dedup();
        let extent_size = match sizes.as_slice() {
            [] => self.slot_size,
            [one] => *one,
            many => {
                return Err(VolumeError::InvalidSize(format!(
                    "the components have different extent sizes ({many:?}): a composition shares their extents"
                )))
            }
        };

        // This legacy caller owns the manager, but device reads must still
        // happen before either global write guard. The public API uses
        // compose_volume_unlocked so the manager is free during the preread.
        let mut retries = 0;
        let vol = loop {
            let mut pre: HashMap<SlabId, crate::drive::slottable::Preread> = HashMap::new();
            for component in &components {
                for (slab, read) in Self::preread_with(&self.gem, &self.registry, component.source).await? {
                    match pre.get_mut(&slab) {
                        Some(existing) if existing.epoch == read.epoch => existing.entries.extend(read.entries),
                        _ => { pre.insert(slab, read); }
                    }
                }
            }
            let attempt = {
                let mut gem = self.gem.write().await;
                let mut reg = self.registry.write().await;
                compose::compose_volume_prepared(
                    name, declared_size, extent_size, &components, &mut gem, &mut reg, &pre,
                )?
            };
            if let Some(vol) = attempt { break vol; }
            retries += 1;
            if retries % 16 == 0 {
                tracing::warn!(name, retries, "composed volume: slot entries changed; rereading without global guards");
            }
        };

        let id = vol.id();
        // The composition inherits the first component's policy and role: the
        // result lives beside what it is made of, and a disk composed of
        // system goldens is a system volume.
        let handle = Arc::new(match placements.first() {
            Some((first, _)) => self.inherit_handle(vol, first),
            None => ThinVolumeHandle::with_redundancy(
                vol, self.gem.clone(), self.registry.clone(),
                PlacementPolicy::default(), RedundancyPolicy::none(),
            ),
        });
        self.volumes.insert(id, handle);
        self.present.insert(id);
        self.origins.insert(id, crate::volume::metadata::Origin::Node);
        if let Some((first, _)) = placements.first() {
            self.record_lineage(id, *first);
        }
        Ok(id)
    }

    /// Compose shared slots before taking the manager to publish the new
    /// handle. Slot-table I/O and metadata persistence run without it.
    pub async fn compose_volume_unlocked(
        vm: &crate::lockwatch::TrackedMutex<VolumeManager>,
        name: &str,
        declared_size: Option<u64>,
        placements: &[(VolumeId, u64)],
    ) -> Result<VolumeId, VolumeError> {
        struct SourceHolds {
            holds: holds::ServeHolds,
            ids: Vec<VolumeId>,
        }
        impl Drop for SourceHolds {
            fn drop(&mut self) {
                for id in &self.ids {
                    self.holds.release(id.0, "disk composition");
                }
            }
        }
        let (components, extent_size, gem, registry, _source_holds) = {
            let manager = vm.lock().await;
            manager.refuse_if_undurable().await?;
            let mut components = Vec::with_capacity(placements.len());
            let mut sizes = Vec::with_capacity(placements.len());
            for (source, at) in placements {
                manager.refuse_unknown_scheme(source)?;
                manager.refuse_secret(source, "composition")?;
                let handle = manager.volumes.get(source).ok_or(VolumeError::VolumeNotFound(*source))?;
                components.push(compose::Component { source: *source, at: *at, span: handle.capacity_bytes() });
                sizes.push(handle.extent_size());
            }
            sizes.sort_unstable();
            sizes.dedup();
            let extent_size = match sizes.as_slice() {
                [] => manager.slot_size,
                [one] => *one,
                many => return Err(VolumeError::InvalidSize(format!(
                    "the components have different extent sizes ({many:?}): a composition shares their extents"
                ))),
            };
            let holds = manager.holds();
            let ids: Vec<VolumeId> = placements.iter().map(|(id, _)| *id).collect();
            for id in &ids {
                holds.hold(id.0, "disk composition");
            }
            (components, extent_size, manager.gem.clone(), manager.registry.clone(), SourceHolds { holds, ids })
        };
        for component in &components {
            gem::ensure_resident(&gem, component.source).await
                .map_err(|e| VolumeError::InvalidSize(e.to_string()))?;
        }
        let mut retries = 0;
        let vol = loop {
            let mut pre: HashMap<SlabId, crate::drive::slottable::Preread> = HashMap::new();
            for component in &components {
                for (slab, read) in Self::preread_with(&gem, &registry, component.source).await? {
                    match pre.get_mut(&slab) {
                        Some(existing) if existing.epoch == read.epoch => existing.entries.extend(read.entries),
                        _ => { pre.insert(slab, read); }
                    }
                }
            }
            let attempt = {
                let mut map = gem.write().await;
                let mut slabs = registry.write().await;
                compose::compose_volume_prepared(name, declared_size, extent_size, &components, &mut map, &mut slabs, &pre)?
            };
            if let Some(vol) = attempt { break vol; }
            retries += 1;
            if retries % 16 == 0 {
                tracing::warn!(name, retries, "composed volume: slot entries changed; rereading without global guards");
            }
        };
        let id = vol.id();
        {
            let mut manager = vm.lock().await;
            let handle = Arc::new(match placements.first() {
                Some((first, _)) => manager.inherit_handle(vol, first),
                None => ThinVolumeHandle::with_redundancy(
                    vol, manager.gem.clone(), manager.registry.clone(),
                    PlacementPolicy::default(), RedundancyPolicy::none(),
                ),
            });
            manager.volumes.insert(id, handle);
            manager.present.insert(id);
            manager.origins.insert(id, crate::volume::metadata::Origin::Node);
            if let Some((first, _)) = placements.first() {
                manager.record_lineage(id, *first);
            }
        }
        if let Err(e) = Self::persist_detached_checked(vm).await {
            if let Ok(pre) = Self::preread_unlocked(vm, id).await {
                let _ = vm.lock().await.delete_volume_preread(id, None, Some(pre)).await;
            }
            return Err(persist_failed(id, "compose", e));
        }
        Ok(id)
    }

    /// A volume's policy.
    pub fn redundancy(&self, id: &VolumeId) -> Option<RedundancyPolicy> {
        self.volumes.get(id).map(|h| h.redundancy())
    }

    /// Change a volume's policy; `none`/`mirror` to `mirror` only. Takes
    /// effect at the next `resync_volume`.
    pub async fn set_redundancy(&mut self, id: VolumeId, policy: RedundancyPolicy) -> Result<(), VolumeError> {
        let handle = self.volumes.get(&id).ok_or(VolumeError::VolumeNotFound(id))?.clone();
        handle.check_transition(&policy)?;
        let needed = policy.scheme.width();
        if needed > 1 {
            let available = self
                .registry
                .read()
                .await
                .distinct_domains_with_space_in_role(&policy.spread, handle.placement_role(), handle.extent_size());
            if available < needed {
                return Err(VolumeError::InsufficientDomains {
                    policy: policy.spelling(),
                    needed,
                    available,
                });
            }
        }
        handle.set_redundancy(policy)?;
        self.persist().await;
        Ok(())
    }

    /// Rebuild what a volume is missing and clear the slabs it stopped
    /// trusting. See [`ThinVolumeHandle::resync`].
    pub async fn resync_volume(&mut self, id: VolumeId, verify: bool) -> Result<ResyncReport, VolumeError> {
        let handle = self.volumes.get(&id).ok_or(VolumeError::VolumeNotFound(id))?.clone();
        let mut report = handle.resync_with(&ResyncOptions { verify, ..Default::default() }).await;
        // The replaced slots are freed only once the map that stopped naming
        // them is on disk: written now, and checked (#366).
        self.write_records_now().await.map_err(|e| persist_failed(id, "resync", e))?;
        let owed = std::mem::take(&mut report.owed);
        handle.release_slots(&owed).await;
        Ok(report)
    }

    /// Stop trusting a slab in every redundant volume that has a leg on it —
    /// what a drive-health report from stormdrive turns into (#70 item 4).
    /// An unreplicated volume's only copy is left alone: distrusting it
    /// would make the data unreadable rather than safer. Returns the ids of
    /// the volumes affected.
    pub async fn distrust_slab(&mut self, slab: SlabId) -> Vec<VolumeId> {
        let mut touched = Vec::new();
        let gem = self.gem.read().await;
        for (id, handle) in &self.volumes {
            if handle.redundancy().is_none() {
                continue;
            }
            let has_leg = gem
                .get_volume_map(id)
                .map(|m| m.all_legs().any(|l| l.slab_id == slab))
                .unwrap_or(false);
            if has_leg {
                let mut set: std::collections::HashSet<SlabId> = handle.failed_slabs().into_iter().collect();
                if set.insert(slab) {
                    handle.set_failed_slabs(set);
                    touched.push(*id);
                }
            }
        }
        drop(gem);
        if !touched.is_empty() {
            self.persist().await;
        }
        touched
    }

    /// Change a volume's policy to or from parity by rebuilding its
    /// placement: every extent is copied into a scratch volume with the new
    /// policy, the scratch map becomes the volume's, and the old slots are
    /// released. Holds the volume's mapping lock throughout, so it is an
    /// offline operation — the API refuses it while the volume is exported.
    pub async fn restripe(&mut self, id: VolumeId, policy: RedundancyPolicy) -> Result<RestripeReport, VolumeError> {
        self.refuse_unknown_scheme(&id)?;
        self.refuse_erasure_off(&policy)?;
        let handle = self.volumes.get(&id).ok_or(VolumeError::VolumeNotFound(id))?.clone();
        let (mut r, old) = Self::restripe_work(handle, self.gem.clone(), self.registry.clone(), self.slot_size, id, policy).await?;
        // The old placement is freed only once the map that stopped naming
        // it is on disk (#366); a failed write keeps it (GC reclaims it once
        // a later record no longer names it).
        self.write_records_now().await.map_err(|e| persist_failed(id, "restripe", e))?;
        r.slots_released = release_legs(&self.registry, &old).await;
        Ok(r)
    }

    /// [`restripe`](Self::restripe) holding the manager only to find the
    /// volume (#364): the copy runs under the volume's own lock, and the
    /// persist after it is detached. The API's restripe held the manager for
    /// the whole copy.
    pub async fn restripe_unlocked(
        vm: &crate::lockwatch::TrackedMutex<VolumeManager>,
        id: VolumeId,
        policy: RedundancyPolicy,
    ) -> Result<RestripeReport, VolumeError> {
        let (handle, gem, registry, slot, _op) = {
            let m = vm.lock().await;
            m.refuse_unknown_scheme(&id)?;
            m.refuse_erasure_off(&policy)?;
            let h = m.volumes.get(&id).ok_or(VolumeError::VolumeNotFound(id))?.clone();
            let op = m.begin_op(id, "restripe").map_err(|r| VolumeError::Busy(format!("volume {id} has a {r} running")))?;
            (h, m.gem.clone(), m.registry.clone(), m.slot_size, op)
        };
        let (mut r, old) = Self::restripe_work(handle, gem, registry.clone(), slot, id, policy).await?;
        // Freed only once the new map is on disk (#366).
        Self::persist_detached_checked(vm).await.map_err(|e| persist_failed(id, "restripe", e))?;
        r.slots_released = release_legs(&registry, &old).await;
        Ok(r)
    }

    /// [`resync_volume`](Self::resync_volume) holding the manager only to
    /// find the volume (#364). The replaced slots are released after the
    /// detached persist, as before: only once the map that stopped naming
    /// them is on disk.
    pub async fn resync_volume_unlocked(
        vm: &crate::lockwatch::TrackedMutex<VolumeManager>,
        id: VolumeId,
        verify: bool,
    ) -> Result<ResyncReport, VolumeError> {
        let (handle, _op) = {
            let m = vm.lock().await;
            let h = m.volumes.get(&id).ok_or(VolumeError::VolumeNotFound(id))?.clone();
            let op = m.begin_op(id, "resync").map_err(|r| VolumeError::Busy(format!("volume {id} has a {r} running")))?;
            (h, op)
        };
        let mut report = handle.resync_with(&ResyncOptions { verify, ..Default::default() }).await;
        // Only once the records are written (#366): a failed write keeps the
        // replaced slots, and the resync answers the failure.
        Self::persist_detached_checked(vm).await.map_err(|e| persist_failed(id, "resync", e))?;
        let owed = std::mem::take(&mut report.owed);
        handle.release_slots(&owed).await;
        Ok(report)
    }

    /// The work of a restripe, with no manager (#364): the volume's own lock
    /// is what keeps its I/O out while it is copied.
    async fn restripe_work(
        handle: Arc<ThinVolumeHandle>,
        gem_arc: Arc<crate::lockwatch::TrackedRwLock<GlobalExtentMap>>,
        registry: Arc<crate::lockwatch::TrackedRwLock<SlabRegistry>>,
        slot_size: u64,
        id: VolumeId,
        policy: RedundancyPolicy,
    ) -> Result<(RestripeReport, Vec<gem::Leg>), VolumeError> {
        let needed = policy.scheme.width();
        if needed > 1 {
            let available = registry
                .read()
                .await
                .distinct_domains_with_space_in_role(&policy.spread, handle.placement_role(), handle.extent_size());
            if available < needed {
                return Err(VolumeError::InsufficientDomains { policy: policy.spelling(), needed, available });
            }
        }
        let (name, size) = {
            let v = handle.lock().await;
            (v.name.clone(), v.virtual_size)
        };
        // The volume's own extent size, not the manager's slot (#367): the
        // copy steps by it, and the scratch takes it.
        let extent_size = handle.extent_size();
        let _ = slot_size;
        let scratch = ThinVolume::new(format!("{name}-restripe"), size, extent_size);
        let scratch_id = scratch.id();
        let dest = Arc::new(ThinVolumeHandle::with_redundancy(
            scratch,
            gem_arc.clone(),
            registry.clone(),
            PlacementPolicy { role: handle.placement_role(), ..Default::default() },
            policy.clone(),
        ));

        let (_pin, extents) = match mapped_extents(&gem_arc, id).await {
            Ok(x) => x,
            Err(e) => {
                Self::discard_scratch_in(&gem_arc, &registry, scratch_id).await;
                return Err(e);
            }
        };
        let _seal_guard = handle.hold_seal_stable().await;
        let _hold = handle.lock().await;
        let seal_epoch = handle.is_sealed().then(|| handle.seal_epoch());
        let mut buf = vec![0u8; extent_size as usize];
        let mut copied = 0usize;
        for vext in &extents {
            let off = vext * extent_size;
            if let Err(e) = read_copy_extent(&handle, off, &mut buf).await {
                Self::discard_scratch_in(&gem_arc, &registry, scratch_id).await;
                return Err(VolumeError::Drive(e));
            }
            if let Err(e) = write_copy_extent(&dest, off, &buf).await {
                Self::discard_scratch_in(&gem_arc, &registry, scratch_id).await;
                return Err(VolumeError::Drive(e));
            }
            copied += 1;
        }
        if let Err(e) = dest.flush().await {
            Self::discard_scratch_in(&gem_arc, &registry, scratch_id).await;
            return Err(VolumeError::Drive(e));
        }
        if seal_epoch.is_some_and(|epoch| !handle.is_sealed() || handle.seal_epoch() != epoch) {
            Self::discard_scratch_in(&gem_arc, &registry, scratch_id).await;
            return Err(VolumeError::Drive(DriveError::Io(std::io::Error::other(
                "source seal changed during restripe",
            ))));
        }

        // Swap: the volume takes the scratch placement; the old one goes.
        let old = {
            let mut gem = gem_arc.write().await;
            gem.rename_volume(scratch_id, id)
        };
        // The old placement is the caller's to release, once the map that no
        // longer names it is on disk (#366): freed here, a crash before the
        // persist left durable records naming discarded slots.
        let old: Vec<gem::Leg> = old.map(|m| m.all_legs().collect()).unwrap_or_default();
        handle.force_redundancy(policy.clone());
        handle.set_failed_slabs(Vec::new());
        drop(_hold);
        Ok((RestripeReport { extents_copied: copied, slots_released: 0, redundancy: policy.spelling() }, old))
    }

    async fn discard_scratch_in(
        gem: &Arc<crate::lockwatch::TrackedRwLock<GlobalExtentMap>>,
        registry: &Arc<crate::lockwatch::TrackedRwLock<SlabRegistry>>,
        scratch_id: VolumeId,
    ) {
        let mut pre = match Self::preread_with(gem, registry, scratch_id).await {
            Ok(pre) => pre,
            Err(e) => {
                tracing::warn!(volume = %scratch_id, "scratch cleanup could not preread slot entries: {e}");
                return;
            }
        };
        let mut tries = 0usize;
        let finish = loop {
            let mut map = gem.write().await;
            let mut slabs = registry.write().await;
            if Self::stale_prereads(&map, &slabs, scratch_id, &pre).is_empty() {
                let result = snapshot::delete_snapshot_with(scratch_id, &mut map, &mut slabs, &pre).await;
                drop(slabs);
                drop(map);
                break result;
            }
            drop(slabs);
            drop(map);
            tries = tries.saturating_add(1);
            if tries % 3 == 0 {
                tracing::warn!(volume = %scratch_id, tries, "scratch cleanup rereading changed slot entries without holding the extent map");
            }
            pre = match Self::preread_with(gem, registry, scratch_id).await {
                Ok(pre) => pre,
                Err(e) => {
                    tracing::warn!(volume = %scratch_id, "scratch cleanup could not reread slot entries: {e}");
                    return;
                }
            };
        };
        match finish {
            Ok(finish) => for f in finish {
                if let Err(e) = f.finish().await {
                    tracing::warn!(volume = %scratch_id, "scratch cleanup failed to finish freed slots: {e}");
                }
            },
            Err(e) => tracing::warn!(volume = %scratch_id, "scratch cleanup failed: {e}"),
        }
    }

    #[allow(dead_code)]
    async fn discard_scratch(&self, scratch_id: VolumeId) {
        Self::discard_scratch_in(&self.gem, &self.registry, scratch_id).await;
    }

    /// Whether a volume's data is all there and all protected.
    pub async fn health(&self, id: &VolumeId) -> Option<VolumeHealth> {
        match self.volumes.get(id) {
            Some(h) => Some(h.health().await),
            None => None,
        }
    }

    /// Snapshot several volumes at a single consistency point.
    ///
    /// Holds every source's write gate across the group fence; slot-table
    /// reads and retries occur without either global write guard.
    pub async fn create_snapshots_atomic(
        &mut self,
        sources: &[(VolumeId, String)],
    ) -> Result<Vec<VolumeId>, VolumeError> {
        self.refuse_if_undurable().await?;
        for (source_id, _) in sources {
            self.refuse_unknown_scheme(source_id)?;
            self.refuse_secret(source_id, "snapshot")?;
        }
        let mut params = Vec::with_capacity(sources.len());
        for (source_id, name) in sources {
            let handle = self.volumes.get(source_id)
                .ok_or(VolumeError::VolumeNotFound(*source_id))?
                .clone();
            let vol = handle.lock().await;
            params.push((*source_id, name.clone(), vol.virtual_size, vol.slot_size));
        }
        // Every member's in-place writes held off across the one fence, in
        // id order (#367): the GEM lock alone stops allocations and
        // copy-on-writes, not a write to a slot whose count it read as one.
        let mut gated: Vec<VolumeId> = sources.iter().map(|(id, _)| *id).collect();
        gated.sort_by_key(|id| id.0);
        gated.dedup();
        let mut _writes = Vec::with_capacity(gated.len());
        for id in &gated {
            self.prefetch_volume(*id).await?;
            let h = self.volumes.get(id).ok_or(VolumeError::VolumeNotFound(*id))?.clone();
            _writes.push(h.hold_writes().await);
        }

        let mut snaps = Vec::with_capacity(sources.len());
        for (source_id, name, virtual_size, slot_size) in &params {
            let mut pre = self.preread_volume(*source_id).await?;
            loop {
                let attempt = {
                    let mut gem = self.gem.write().await;
                    let mut reg = self.registry.write().await;
                    snapshot::create_snapshot_prepared(
                        *source_id, name, *virtual_size, *slot_size,
                        &mut gem, &mut reg, &pre,
                    )?
                };
                if let Some(snap) = attempt {
                    snaps.push(snap);
                    break;
                }
                pre = self.preread_volume(*source_id).await?;
            }
        }
        drop(_writes);

        let mut ids = Vec::with_capacity(snaps.len());
        for (snap, (source_id, _)) in snaps.into_iter().zip(sources) {
            let snap_id = snap.id();
            let handle = Arc::new(self.inherit_handle(snap, source_id));
            self.volumes.insert(snap_id, handle);
            self.present.insert(snap_id);
            self.origins.insert(snap_id, crate::volume::metadata::Origin::Node);
            self.record_lineage(snap_id, *source_id);
            self.present_as(snap_id, *source_id);
            ids.push(snap_id);
        }
        self.persist().await;
        Ok(ids)
    }

    /// Delete a volume, freeing all slab slots.
    pub async fn delete_volume(&mut self, id: VolumeId) -> Result<(), VolumeError> {
        self.delete_volume_erasing(id, None).await.map(|_| ())
    }

    /// Delete a volume, overwriting the slots it frees with at least `erase`
    /// (#286) — more than the node's default, never less. Slots it still
    /// shares with another volume are not freed, so not erased.
    ///
    /// Answers what it queued for overwrite (#313): the slots whose last
    /// reference went with it, at the level they will be overwritten with.
    pub async fn delete_volume_erasing(
        &mut self,
        id: VolumeId,
        erase: Option<crate::drive::erase::EraseLevel>,
    ) -> Result<Scrubbed, VolumeError> {
        self.delete_volume_preread(id, erase, None).await
    }

    /// [`delete_volume_erasing`](Self::delete_volume_erasing) with the
    /// volume's table entries read beforehand by
    /// [`preread_unlocked`](Self::preread_unlocked) (#475).
    pub async fn delete_volume_preread(
        &mut self,
        id: VolumeId,
        erase: Option<crate::drive::erase::EraseLevel>,
        pre: Option<HashMap<SlabId, crate::drive::slottable::Preread>>,
    ) -> Result<Scrubbed, VolumeError> {
        let (scrubbed, finishers) = self.delete_volume_preread_deferred(id, erase, pre).await?;
        Self::finish_deleted_slots(id, finishers).await;
        self.persist().await;
        Ok(scrubbed)
    }

    async fn finish_deleted_slots(id: VolumeId, finishers: Vec<crate::drive::slab::FreeFinisher>) {
        for f in finishers {
            let slab = f.slab();
            if let Err(e) = f.finish().await {
                tracing::warn!(volume = %id, slab = %slab, "deleting volume: its freed slots' entries not written ({e}); kept out of use until the next start recounts them");
            }
        }
    }

    /// Apply the in-memory deletion and return device work to be finished
    /// after the caller releases the manager.
    async fn delete_volume_preread_deferred(
        &mut self,
        id: VolumeId,
        erase: Option<crate::drive::erase::EraseLevel>,
        pre: Option<HashMap<SlabId, crate::drive::slottable::Preread>>,
    ) -> Result<(Scrubbed, Vec<crate::drive::slab::FreeFinisher>), VolumeError> {
        // Never under something serving it (#267): a ublk device mounted
        // under running containers read zeros and other volumes' data once
        // its volume was deleted and its slots reused.
        let by = self.holds.held_by(id.0);
        if !by.is_empty() {
            return Err(VolumeError::InUse { id, by });
        }
        let Some(handle) = self.volumes.get(&id).cloned() else {
            return Err(VolumeError::VolumeNotFound(id));
        };
        // No write or discard of it in flight (#487). A copy-on-write reads
        // an extent's location, remaps it under the extent map's lock and
        // then lets go of the old slot; a delete between the read and the
        // remap took the clone's reference on a shared slot, and the write
        // let go of the same slot again. server1's cilium golden lost a share
        // of slot 896 that way when the kubelet deleted a root stormpump was
        // still writing (12.40, stormcos#626), and #370's check refused every
        // clone of it after. Every write and discard holds this gate shared
        // for its whole length; the volume is refused below, so one queued
        // behind it fails rather than remapping a deleted volume. Taken here,
        // under the manager: a clone takes its source's gate under it too,
        // so taking it outside could deadlock; writes never take the manager.
        let _gate = handle.hold_writes().await;
        // Its map in memory and its table pages read before anything is
        // forgotten (#155, #367): a load that fails leaves the volume as it was.
        let pre = match pre {
            Some(p) => p,
            None => self.preread_volume(id).await?,
        };
        // Again, with nothing awaited between this and the removal (#493):
        // an attach that began while the gate or the read above waited holds
        // the volume by now, and its device must not come up on a volume
        // that is gone. One that begins after the removal finds it absent.
        let by = self.holds.held_by(id.0);
        if !by.is_empty() {
            return Err(VolumeError::InUse { id, by });
        }
        let _handle = self.volumes.remove(&id)
            .ok_or(VolumeError::VolumeNotFound(id))?;
        // Anything that still holds the handle (a write queued behind the
        // gate, a stale export) is refused from here (#487).
        handle.refuse(format!("volume {} has been deleted", id.0));
        self.present.remove(&id);
        self.parents.remove(&id);
        self.fs_info.remove(&id);
        self.owners.remove(&id);
        self.origins.remove(&id);
        self.digests.remove(&id);
        self.to_digest.remove(&id);
        self.schemes.remove(&id);
        self.namespaces.remove(&id);
        self.rollbacks.remove(&id);
        self.grows.remove(&id);
        self.retentions.remove(&id);
        // A secret volume's slots are always overwritten (#74), whatever
        // the node's default.
        let erase = if self.secrets.remove(&id) {
            Some(erase.unwrap_or(crate::drive::erase::EraseLevel::Once).max(crate::drive::erase::EraseLevel::Once))
        } else {
            erase
        };

        // Remove all extents from GEM and dec_ref on slabs (their table
        // pages were read above, with no lock held). A table written since
        // that read is read again with both locks let go, never under them
        // (#805): a read under them waits on the drive with every volume's
        // I/O behind it. Keep retrying off-lock when a table epoch changes.
        let mut pre = pre;
        let mut tries = 0;
        let (mut gem, mut reg) = loop {
            let gem = self.gem.write().await;
            let reg = self.registry.write().await;
            let stale = Self::stale_prereads(&gem, &reg, id, &pre);
            if stale.is_empty() {
                break (gem, reg);
            }
            drop(gem);
            drop(reg);
            tries += 1;
            if tries % PREREAD_TRIES == 0 {
                tracing::warn!(volume = %id.0, slabs = stale.len(), tries, "deleting volume: slot entries changed; rereading without holding the extent map (#793)");
            }
            pre = self.preread_volume(id).await?;
        };
        let level = erase.unwrap_or(reg.erase_default()).max(reg.erase_default());
        // Whatever an earlier free left in the counts is not this delete's.
        let _ = reg.take_retired_for_erase();
        reg.set_erase_override(erase);
        let res = snapshot::delete_snapshot_with(id, &mut gem, &mut reg, &pre).await;
        reg.set_erase_override(None);
        let (slots, bytes) = reg.take_retired_for_erase();
        drop(gem);
        drop(reg);
        // The table writes and discards with neither lock held (#761): on
        // forge1 14.11 a root's delete held both 7+ minutes on a write to
        // the node-data set while its server was stuck, and every volume's
        // I/O waited behind it. The slots it let go are reused only once
        // their entries are written.
        Ok((Scrubbed { volume: id, level, slots, bytes }, res?))
    }

    /// Remove a failed composed disk without waiting for slot-table writes
    /// or metadata flushes while holding the volume manager.
    pub async fn delete_composed_disk_detached(
        vm: &crate::lockwatch::TrackedMutex<VolumeManager>,
        id: VolumeId,
    ) -> Result<(), VolumeError> {
        let pre = Self::preread_unlocked(vm, id).await?;
        let finishers = {
            let mut manager = vm.lock().await;
            let (_, finishers) = manager.delete_volume_preread_deferred(id, None, Some(pre)).await?;
            finishers
        };
        Self::finish_deleted_slots(id, finishers).await;
        Self::persist_detached_checked(vm).await.map_err(|e| {
            VolumeError::AllocatorError(format!("failed composed disk deletion was not written: {e}"))
        })
    }

    /// Grow a volume to `new_size` bytes.
    ///
    /// **Growth only.** A shrink comes back as
    /// [`VolumeError::ShrinkRefused`]: the extents past the new end are freed
    /// immediately, and xfs — which is what everything above this actually
    /// runs — cannot shrink at all, so a shrink of a mounted volume destroys
    /// live filesystem data with nothing to undo it (#19). A caller that means
    /// it uses [`VolumeManager::shrink_volume`]; a caller that wants a smaller
    /// volume with its data intact wants a move, which is a different
    /// operation (#20).
    pub async fn resize_volume(&mut self, id: VolumeId, new_size: u64) -> Result<(), VolumeError> {
        let handle = self.volumes.get(&id).ok_or(VolumeError::VolumeNotFound(id))?.clone();
        let current = handle.capacity_bytes();
        if new_size < current {
            return Err(VolumeError::ShrinkRefused { current, requested: new_size });
        }
        self.resize_volume_unchecked(id, new_size).await
    }

    /// Shrink a volume, freeing every extent past the new end.
    ///
    /// Separate from [`VolumeManager::resize_volume`] so that destroying data
    /// is something a caller has to name, rather than something it can reach by
    /// passing a smaller number to the same function (#19). Nothing checks what
    /// is on the volume — that is the caller's to know.
    pub async fn shrink_volume(&mut self, id: VolumeId, new_size: u64) -> Result<(), VolumeError> {
        self.resize_volume_unchecked(id, new_size).await
    }

    async fn resize_volume_unchecked(
        &mut self,
        id: VolumeId,
        new_size: u64,
    ) -> Result<(), VolumeError> {
        if new_size == 0 {
            return Err(VolumeError::InvalidSize("size must be > 0".to_string()));
        }
        let handle = self.volumes.get(&id)
            .ok_or(VolumeError::VolumeNotFound(id))?
            .clone();
        handle.resize(new_size).await?;
        self.persist().await;
        Ok(())
    }

    /// Discard a clone's divergence, returning it to its source's contents.
    ///
    /// Cheaper than deleting and re-cloning: only the extents the clone wrote
    /// are touched, so a container restart costs what that container changed
    /// rather than the size of the golden image it started from.
    pub async fn reset_volume(
        &mut self,
        clone_id: VolumeId,
        source_id: VolumeId,
    ) -> Result<snapshot::ResetStats, VolumeError> {
        let clone = self.volumes.get(&clone_id)
            .ok_or(VolumeError::VolumeNotFound(clone_id))?.clone();
        let source = self.volumes.get(&source_id)
            .ok_or(VolumeError::VolumeNotFound(source_id))?.clone();

        // Reset changes the clone's logical bytes. Drain writes and live
        // mirror copies before changing its map, and serialize with sealing.
        let _source_writes = if source_id != clone_id { Some(source.hold_writes().await) } else { None };
        let _writes = clone.hold_seal_writes().await;
        if clone.is_sealed() {
            return Err(VolumeError::Sealed(clone_id));
        }
        let mut clone_pre = self.preread_volume(clone_id).await?;
        let mut source_pre = self.preread_volume(source_id).await?;
        let (finish, stats) = loop {
            let mut pre = clone_pre.clone();
            for (id, entries) in &source_pre {
                pre.entry(*id).and_modify(|existing| {
                    if existing.epoch == entries.epoch {
                        existing.entries.extend(entries.entries.clone());
                    } else {
                        *existing = entries.clone();
                    }
                }).or_insert_with(|| entries.clone());
            }
            let attempt = {
                let mut gem = self.gem.write().await;
                let mut reg = self.registry.write().await;
                snapshot::reset_to_source_with(clone_id, source_id, &mut gem, &mut reg, Some(&pre)).await?
            };
            if let Some(result) = attempt { break result; }
            clone_pre = self.preread_volume(clone_id).await?;
            source_pre = self.preread_volume(source_id).await?;
        };
        for fin in finish {
            fin.finish().await.map_err(VolumeError::Drive)?;
        }
        self.persist().await;
        Ok(stats)
    }

    /// What changed in `id` against `base` (#399, stormstorage#46): its
    /// extent size, its size, and the changed extents (`zero`: `base` maps
    /// it and `id` does not). The extent maps only, never the data; both
    /// held in memory while compared.
    pub async fn changes(&self, id: VolumeId, base: Option<VolumeId>) -> Result<(u64, u64, Vec<(u64, bool)>), VolumeError> {
        let h = self.volumes.get(&id).ok_or(VolumeError::VolumeNotFound(id))?;
        let (extent_size, size) = (h.extent_size(), h.capacity_bytes());
        if let Some(b) = base {
            let bh = self.volumes.get(&b).ok_or(VolumeError::VolumeNotFound(b))?;
            if bh.extent_size() != extent_size {
                return Err(VolumeError::InvalidSize(format!(
                    "{} has {}-byte extents and the base {} {}: they are not snapshots of one volume",
                    id.0,
                    extent_size,
                    b.0,
                    bh.extent_size()
                )));
            }
        }
        let _pin = self.gem.read().await.pin();
        let mine = placed(&self.gem, id).await?;
        let theirs = match base {
            Some(b) => Some(placed(&self.gem, b).await?),
            None => None,
        };
        Ok((extent_size, size, snapshot::changed_extents(&mine, theirs.as_ref())))
    }

    /// Get a volume handle as a `BlockDevice` for target protocols.
    pub fn get_volume(&self, id: &VolumeId) -> Option<Arc<dyn BlockDevice>> {
        self.volumes.get(id).map(|h| h.clone() as Arc<dyn BlockDevice>)
    }

    /// Get a volume handle for management operations.
    pub fn get_volume_handle(&self, id: &VolumeId) -> Option<Arc<ThinVolumeHandle>> {
        self.volumes.get(id).cloned()
    }

    /// Create a snapshot of an existing volume.
    pub async fn create_snapshot(
        &mut self,
        source_id: VolumeId,
        name: &str,
    ) -> Result<VolumeId, VolumeError> {
        let id = self.create_snapshot_deferred(source_id, name).await?;
        self.persist().await;
        Ok(id)
    }

    /// [`create_snapshot`](Self::create_snapshot) without the persist — the
    /// caller persists once it has finished with the new volume (#137).
    pub async fn create_snapshot_deferred(
        &mut self,
        source_id: VolumeId,
        name: &str,
    ) -> Result<VolumeId, VolumeError> {
        self.create_snapshot_deferred_preread(source_id, name, None).await
    }

    /// [`create_snapshot_deferred`](Self::create_snapshot_deferred) with the
    /// source's table entries read beforehand by
    /// [`preread_unlocked`](Self::preread_unlocked) (#475).
    pub async fn create_snapshot_deferred_preread(
        &mut self,
        source_id: VolumeId,
        name: &str,
        pre: Option<HashMap<SlabId, crate::drive::slottable::Preread>>,
    ) -> Result<VolumeId, VolumeError> {
        self.create_snapshot_deferred_preread_on(source_id, name, pre, None).await
    }

    /// The same, the clone's new extents going to `tier` first instead of
    /// its source's (#672: a `fast` claim cloned from a template on the
    /// HDD). What it shares stays where it is; what it writes goes there.
    pub async fn create_snapshot_deferred_preread_on(
        &mut self,
        source_id: VolumeId,
        name: &str,
        pre: Option<HashMap<SlabId, crate::drive::slottable::Preread>>,
        tier: Option<StorageTier>,
    ) -> Result<VolumeId, VolumeError> {
        self.refuse_if_undurable().await?;
        self.refuse_unknown_scheme(&source_id)?;
        // A clone, a snapshot, a template's claim, a golden: all start here.
        self.refuse_secret(&source_id, "clone or snapshot")?;
        let source_handle = self.volumes.get(&source_id)
            .ok_or(VolumeError::VolumeNotFound(source_id))?
            .clone();
        let source_vol = source_handle.lock().await;
        let virtual_size = source_vol.virtual_size;
        let slot_size = source_vol.slot_size;
        drop(source_vol);

        // Its entries: read before the manager was taken (#475), else now
        // (with the manager held, but neither map lock, #438).
        let mut pre = match pre {
            Some(p) => p,
            None => self.preread_volume(source_id).await?,
        };
        // In-place writes held off while the slots are shared (#367).
        let _writes = source_handle.hold_writes().await;
        let snap = loop {
            let attempt = {
                let mut gem = self.gem.write().await;
                let mut reg = self.registry.write().await;
                snapshot::create_snapshot_prepared(
                    source_id, name, virtual_size, slot_size,
                    &mut gem, &mut reg, &pre,
                )?
            };
            if let Some(snap) = attempt { break snap; }
            pre = self.preread_volume(source_id).await?;
        };
        let snap_id = snap.id();
        let snap_handle = Arc::new(self.inherit_handle_on(snap, &source_id, tier));
        self.volumes.insert(snap_id, snap_handle);
        self.present.insert(snap_id);
        self.origins.insert(snap_id, crate::volume::metadata::Origin::Node);
        self.record_lineage(snap_id, source_id);
        self.present_as(snap_id, source_id);
        Ok(snap_id)
    }

    /// Which half of the node's mutable storage a volume allocates from.
    pub fn volume_role(&self, id: &VolumeId) -> Option<SlabRole> {
        self.volumes.get(id).map(|h| h.placement_role())
    }

    /// Copy a volume into slabs of a different role — a clone that **shares
    /// nothing**.
    ///
    /// A copy-on-write clone shares its source's slots, so a clone is only as
    /// durable as the slab its source is in. That is the right trade inside
    /// one role and the wrong one across the boundary: a clone of a system
    /// golden is a *system* volume however it is named, and an install
    /// replaces the slab holding every extent it never wrote (#88).
    ///
    /// There is no way to make that sharing safe — a slot cannot be in two
    /// partitions — so the crossing costs a real copy: the source's allocated
    /// bytes, once, and the result depends on nothing in the slab it came
    /// from. Lineage and the filesystem record are inherited as with any
    /// clone, so the caller still stamps a fresh filesystem UUID.
    ///
    /// A sealed source is read uncached and its seal generation is checked
    /// before the copy is published. An unsealed source is the caller's
    /// consistency question.
    pub async fn copy_volume(
        &mut self,
        source_id: VolumeId,
        name: &str,
        role: SlabRole,
    ) -> Result<VolumeId, VolumeError> {
        self.refuse_secret(&source_id, "copy")?;
        let source = self
            .volumes
            .get(&source_id)
            .ok_or(VolumeError::VolumeNotFound(source_id))?
            .clone();
        let virtual_size = source.lock().await.virtual_size;
        let opts = CreateOptions {
            redundancy: source.redundancy(),
            placement: PlacementPolicy::default(),
            role: Some(role),
            extent_size: Some(source.extent_size()),
            id: None,
            namespace: Some(self.namespace(&source_id).to_string()),
        };
        let dest_id = self.create_volume_with(name, virtual_size, opts).await?;
        let dest = self
            .volumes
            .get(&dest_id)
            .ok_or(VolumeError::VolumeNotFound(dest_id))?
            .clone();

        // Only the mapped extents: an unmapped one reads as zeros on both
        // sides, and writing it would cost the destination a slot per hole —
        // the same thin provisioning the image builder is careful about.
        let extents = match mapped_extents(&self.gem, source_id).await {
            Ok((_pin, x)) => x,
            Err(e) => {
                drop(dest);
                let _ = self.delete_volume(dest_id).await;
                return Err(e);
            }
        };
        // The source's extent size, which the destination was made with
        // (#367): not the manager's slot.
        let extent_size = source.extent_size();
        let seal_epoch = source.is_sealed().then(|| source.seal_epoch());
        let mut buf = vec![0u8; extent_size as usize];
        for vext in &extents {
            let off = vext * extent_size;
            let failed = match read_copy_extent(&source, off, &mut buf).await {
                Err(e) => Some(e),
                Ok(()) => write_copy_extent(&dest, off, &buf).await.err(),
            };
            if let Some(e) = failed {
                drop(dest);
                let _ = self.delete_volume(dest_id).await;
                return Err(VolumeError::Drive(e));
            }
        }
        if let Err(e) = dest.flush().await {
            drop(dest);
            let _ = self.delete_volume(dest_id).await;
            return Err(VolumeError::Drive(e));
        }
        if seal_epoch.is_some_and(|epoch| !source.is_sealed() || source.seal_epoch() != epoch) {
            drop(dest);
            let _ = self.delete_volume(dest_id).await;
            return Err(VolumeError::Drive(DriveError::Io(std::io::Error::other(
                "source seal changed during copy",
            ))));
        }
        drop(dest);

        self.record_lineage(dest_id, source_id);
        self.present_as(dest_id, source_id);
        self.persist().await;
        tracing::info!(
            "volume {source_id} copied into a {role} slab as '{name}' ({dest_id}): \
             {} extent(s), sharing nothing with the source",
            extents.len()
        );
        Ok(dest_id)
    }

    /// [`copy_volume`](Self::copy_volume) holding the manager only for the
    /// bookkeeping (#364): the destination is created under it, the copy runs
    /// with no manager lock (each extent under the volumes' own fences), and
    /// the lineage is published under it again. The persists go outside it.
    /// A cross-role clone held the manager for the whole copy, and every
    /// listing on the node waited (the Dell: a clone of ~60 s, `GET /volumes`
    /// 10-58 s behind it).
    pub async fn copy_volume_unlocked(
        vm: &crate::lockwatch::TrackedMutex<VolumeManager>,
        source_id: VolumeId,
        name: &str,
        role: SlabRole,
    ) -> Result<VolumeId, VolumeError> {
        let (source, dest_id, dest, extents, slot_size) = {
            let mut m = vm.lock().await;
            m.refuse_secret(&source_id, "copy")?;
            let defer = m.defer_persists();
            let source = m.volumes.get(&source_id).ok_or(VolumeError::VolumeNotFound(source_id))?.clone();
            let virtual_size = source.lock().await.virtual_size;
            let opts = CreateOptions {
                redundancy: source.redundancy(),
                placement: PlacementPolicy::default(),
                role: Some(role),
                extent_size: Some(source.extent_size()),
                id: None,
                namespace: Some(m.namespace(&source_id).to_string()),
            };
            let dest_id = m.create_volume_with(name, virtual_size, opts).await?;
            let dest = m.volumes.get(&dest_id).ok_or(VolumeError::VolumeNotFound(dest_id))?.clone();
            let extents = match mapped_extents(&m.gem, source_id).await {
                Ok((_pin, x)) => x,
                Err(e) => {
                    drop(dest);
                    let _ = m.delete_volume(dest_id).await;
                    let _ = defer.owed();
                    drop(m);
                    Self::persist_detached(vm).await;
                    return Err(e);
                }
            };
            let _ = defer.owed();
            // The source's extent size, which the destination was made with
            // (#367): not the manager's slot.
            let extent_size = source.extent_size();
            (source, dest_id, dest, extents, extent_size)
        };
        // The new volume's record, made durable with no lock held.
        Self::persist_detached(vm).await;

        let seal_epoch = source.is_sealed().then(|| source.seal_epoch());
        let mut buf = vec![0u8; slot_size as usize];
        let mut failed = None;
        for vext in &extents {
            let off = vext * slot_size;
            let r = match read_copy_extent(&source, off, &mut buf).await {
                Err(e) => Some(e),
                Ok(()) => write_copy_extent(&dest, off, &buf).await.err(),
            };
            if r.is_some() {
                failed = r;
                break;
            }
        }
        if failed.is_none() {
            failed = dest.flush().await.err();
        }
        if failed.is_none() && seal_epoch.is_some_and(|epoch| !source.is_sealed() || source.seal_epoch() != epoch) {
            failed = Some(DriveError::Io(std::io::Error::other("source seal changed during copy")));
        }
        drop(dest);
        if let Some(e) = failed {
            {
                let mut m = vm.lock().await;
                let defer = m.defer_persists();
                let _ = m.delete_volume(dest_id).await;
                let _ = defer.owed();
            }
            Self::persist_detached(vm).await;
            return Err(VolumeError::Drive(e));
        }
        {
            let mut m = vm.lock().await;
            m.record_lineage(dest_id, source_id);
            m.present_as(dest_id, source_id);
        }
        Self::persist_detached(vm).await;
        tracing::info!(
            "volume {source_id} copied into a {role} slab as '{name}' ({dest_id}): \
             {} extent(s), sharing nothing with the source; no manager lock held across the copy (#364)",
            extents.len()
        );
        Ok(dest_id)
    }

    /// A clone or a copy is presented at its source's block size, or, of a
    /// sealed source, at the one its record says its GPT was laid in (#890):
    /// a golden written into a plain volume is recorded at 4096. The golden
    /// itself is left as it is: the target reads the size at each command,
    /// and a host attached to it goes by the one it was told. Not for a
    /// composition, which is not the disk its first member is.
    fn present_as(&self, child: VolumeId, source: VolumeId) {
        if let (Some(src), Some(new)) = (self.volumes.get(&source), self.volumes.get(&child)) {
            let fs = if src.is_sealed() { self.fs_info.get(&source) } else { None };
            new.set_lba(thin::Lba::authored(src.lba(), fs));
        }
    }

    /// A clone descends from its source and starts out carrying the same
    /// filesystem (same UUID, until something stamps it — which the
    /// filesystem-aware clone path does).
    fn record_lineage(&mut self, child: VolumeId, source: VolumeId) {
        self.parents.insert(child, source);
        // A clone is in its source's namespace until its maker says
        // otherwise (#408).
        if let Some(ns) = self.namespaces.get(&source).cloned() {
            self.namespaces.insert(child, ns);
        }
        if let Some(fs) = self.fs_info.get(&source).cloned() {
            self.fs_info.insert(child, fs);
        }
        // And grows as its source would (#690): a blank's policy reaches
        // every node's copy of it.
        if let Some(g) = self.grows.get(&source).copied() {
            self.grows.insert(child, g);
        }
    }

    /// A clone is protected the way its source is: its shared extents
    /// already are, and every copy-on-write will be.
    ///
    /// The placement role is inherited for the same reason and is the
    /// stronger case: a clone shares the source's slots, so a clone of a
    /// data volume that copied-on-write into a *system* slab would put half
    /// of the node's identity in the half an install replaces (#88).
    fn inherit_handle(&self, vol: ThinVolume, source_id: &VolumeId) -> ThinVolumeHandle {
        self.inherit_handle_on(vol, source_id, None)
    }

    /// [`inherit_handle`](Self::inherit_handle), with the clone's own tier
    /// when one is asked (#672); everything else is still the source's.
    fn inherit_handle_on(&self, vol: ThinVolume, source_id: &VolumeId, asked: Option<StorageTier>) -> ThinVolumeHandle {
        let (policy, failed, role, pinned, lba, tier, layout) = match self.volumes.get(source_id) {
            Some(src) => (src.redundancy(), src.failed_slabs(), src.placement_role(), src.pinned_slab(), src.lba(), src.preferred_tier(), src.layout()),
            None => (RedundancyPolicy::none(), Vec::new(), SlabRole::System, None, thin::Lba::DEFAULT, StorageTier::Hot, thin::Layout::default()),
        };
        let tier = asked.unwrap_or(tier);
        // A clone's own extents (its copy-on-writes) on every system leg
        // (#866), whatever its source was given.
        let policy = self.with_system_legs(role, pinned.is_some(), policy);
        // A clone of a pinned volume shares its slots on that slab, and its
        // copy-on-writes stay there with them (#150).
        let handle = ThinVolumeHandle::with_redundancy(
            vol,
            self.gem.clone(),
            self.registry.clone(),
            PlacementPolicy { role, pinned, layout, ..PlacementPolicy::preferring(tier) },
            policy,
        );
        handle.set_failed_slabs(failed);
        // A clone is read by whoever read its source: a boot disk's clone is
        // still what firmware reads, at the size its GPT and FAT were laid in
        // (#228).
        handle.set_lba(lba);
        handle
    }

    /// List all volumes: (id, name, virtual_size, allocated).
    /// Every volume's id, with nothing read from the volumes themselves.
    pub fn volume_ids(&self) -> Vec<VolumeId> {
        self.volumes.keys().copied().collect()
    }

    pub async fn list_volumes(&self) -> Vec<(VolumeId, String, u64, u64)> {
        // Each volume copies only its own map while the global lock is held.
        // Never keep that lock across the full listing (#793).
        let mut list = Vec::with_capacity(self.volumes.len());
        for (id, handle) in &self.volumes {
            let name = handle.name().await;
            let allocated = handle.allocated().await;
            list.push((*id, name, handle.capacity_bytes(), allocated));
        }
        list
    }

    /// The slab slot size every volume in this manager is measured in.
    ///
    /// Fixed when the manager is built and shared by every slab it holds:
    /// `attach_slab` refuses one that disagrees, because an extent map means
    /// different things at different slot sizes.
    pub fn slot_size(&self) -> u64 {
        self.slot_size
    }

    /// What a clone has written since it was taken from its golden.
    ///
    /// The audit a copy-on-write clone makes possible: a clone that shares
    /// every extent with its golden has provably never been written, and the
    /// answer costs a map comparison rather than a scan of either volume.
    ///
    /// What it does *not* say is whether the content is what it should be —
    /// an extent can be rewritten with identical bytes. For that, compare the
    /// files; this is the cheap check that says whether it is worth doing.
    pub async fn divergence(
        &self,
        clone_id: VolumeId,
        golden_id: VolumeId,
    ) -> snapshot::Divergence {
        let gem = self.gem.read().await;
        snapshot::divergence(&gem, clone_id, golden_id, self.slot_size)
    }

    /// Say whether a volume is meant to be kept or thrown away.
    ///
    /// Persisted with the volume, so the answer survives a restart and does
    /// not depend on whoever happens to mount it next.
    pub async fn set_retention(&mut self, id: VolumeId, retention: Retention) {
        self.retentions.insert(id, retention);
        self.persist().await;
    }

    /// What a volume is for. [`Retention::Keep`] unless something said
    /// otherwise — silence must not throw data away.
    pub fn retention(&self, id: &VolumeId) -> Retention {
        self.retentions.get(id).copied().unwrap_or_default()
    }

    /// Every volume that is meant to be thrown away.
    ///
    /// What a node reads at boot to know which containers start from their
    /// golden again rather than from where they were left.
    pub fn ephemeral(&self) -> Vec<VolumeId> {
        self.retentions
            .iter()
            .filter(|(_, r)| **r == Retention::Ephemeral)
            .map(|(id, _)| *id)
            .collect()
    }

    /// Get the shared GEM.
    pub fn gem(&self) -> &Arc<crate::lockwatch::TrackedRwLock<GlobalExtentMap>> {
        &self.gem
    }

    /// Read the slot table pages of every slot a volume maps into their
    /// slabs' caches, holding no lock while the device is read (#155): what
    /// a delete or a clone changes next under the registry lock.
    /// Every entry a volume's slots have, read from each slab's table with
    /// no lock held, into memory of the caller's own (#438): a clone's or a
    /// delete's ref-count batch under the GEM and registry write locks then
    /// reads nothing from the device while the table is unwritten. The page
    /// cache is bounded; a golden larger than it was read twice, the second
    /// time with both locks held (9.3 s of a claim on forge, 2026-10-17).
    /// The slabs of `id`'s map whose entries `pre` does not hold as the
    /// device holds them now (missing, or read before a table write, #438).
    fn stale_prereads(
        gem: &GlobalExtentMap,
        reg: &SlabRegistry,
        id: VolumeId,
        pre: &HashMap<SlabId, crate::drive::slottable::Preread>,
    ) -> Vec<SlabId> {
        let mut slabs: Vec<SlabId> = Vec::new();
        if let Some(map) = gem.get_volume_map(&id) {
            for leg in map.all_legs() {
                if !slabs.contains(&leg.slab_id) {
                    slabs.push(leg.slab_id);
                }
            }
        }
        slabs
            .into_iter()
            .filter(|s| match (reg.get(s), pre.get(s)) {
                (Some(_), _) if reg.is_relaid(s) => false,
                (Some(slab), Some(p)) => p.epoch != slab.table().epoch(),
                (Some(_), None) => true,
                // Not in the registry: nothing is read for it.
                (None, _) => false,
            })
            .collect()
    }

    pub async fn preread_volume(&self, id: VolumeId) -> Result<HashMap<SlabId, crate::drive::slottable::Preread>, VolumeError> {
        Self::preread_with(&self.gem, &self.registry, id).await
    }

    /// [`preread_volume`](Self::preread_volume) with the manager held only
    /// to take the map and registry handles (#475): the table pages are read
    /// with no lock of the caller's, so a clone or a delete waiting on a
    /// busy disk does not hold every other API call behind the manager.
    /// What the read finds is checked again under the locks (its epoch,
    /// #438), so a table written in between is read again there.
    pub async fn preread_unlocked(
        vm: &crate::lockwatch::TrackedMutex<VolumeManager>,
        id: VolumeId,
    ) -> Result<HashMap<SlabId, crate::drive::slottable::Preread>, VolumeError> {
        let (gem, registry) = {
            let m = vm.lock().await;
            (m.gem.clone(), m.registry.clone())
        };
        Self::preread_with(&gem, &registry, id).await
    }

    pub(crate) async fn preread_with(
        gem_arc: &Arc<crate::lockwatch::TrackedRwLock<GlobalExtentMap>>,
        registry: &Arc<crate::lockwatch::TrackedRwLock<SlabRegistry>>,
        id: VolumeId,
    ) -> Result<HashMap<SlabId, crate::drive::slottable::Preread>, VolumeError> {
        gem::ensure_resident(gem_arc, id)
            .await
            .map_err(|e| VolumeError::Drive(DriveError::Io(std::io::Error::other(format!("volume {}: loading its extent map: {e}", id.0)))))?;
        let by_slab: HashMap<SlabId, Vec<u64>> = {
            let gem = gem_arc.read().await;
            let mut m: HashMap<SlabId, Vec<u64>> = HashMap::new();
            if let Some(map) = gem.get_volume_map(&id) {
                for leg in map.all_legs() {
                    m.entry(leg.slab_id).or_default().push(leg.slot_idx);
                }
            }
            m
        };
        let tables: Vec<_> = {
            let reg = registry.read().await;
            by_slab.into_iter().filter_map(|(s, idx)| reg.get(&s).map(|slab| (s, slab.table(), idx))).collect()
        };
        let mut out = HashMap::with_capacity(tables.len());
        for (s, t, idx) in tables {
            out.insert(s, t.read_many(&idx).await.map_err(VolumeError::Drive)?);
        }
        Ok(out)
    }

    pub async fn prefetch_volume(&self, id: VolumeId) -> Result<(), VolumeError> {
        // What follows a prefetch (a delete, a clone) needs the map: a load
        // that fails stops it (#367), it does not go on to panic on a cold
        // map or treat the volume as having no extents.
        gem::ensure_resident(&self.gem, id)
            .await
            .map_err(|e| VolumeError::Drive(DriveError::Io(std::io::Error::other(format!("volume {}: loading its extent map: {e}", id.0)))))?;
        let by_slab: HashMap<SlabId, Vec<u64>> = {
            let gem = self.gem.read().await;
            let mut m: HashMap<SlabId, Vec<u64>> = HashMap::new();
            if let Some(map) = gem.get_volume_map(&id) {
                for leg in map.all_legs() {
                    m.entry(leg.slab_id).or_default().push(leg.slot_idx);
                }
            }
            m
        };
        let tables: Vec<_> = {
            let reg = self.registry.read().await;
            by_slab.into_iter().filter_map(|(s, idx)| reg.get(&s).map(|slab| (slab.table(), idx))).collect()
        };
        for (t, idx) in tables {
            t.prefetch(idx).await;
        }
        Ok(())
    }

    /// Get the shared SlabRegistry.
    pub fn registry(&self) -> &Arc<crate::lockwatch::TrackedRwLock<SlabRegistry>> {
        &self.registry
    }

    /// Persist all volume metadata to disk, including each volume's extent
    /// map. No-op if no data_dir configured.
    ///
    /// The extent maps are the piece slab slot tables cannot reconstruct: a
    /// COW snapshot's shared slots are recorded under the original writer,
    /// so without this file a snapshot reads as zeros after reattach (#13).
    /// See the `generation` field: monotonic, never reused within a run.
    pub fn generation(&self) -> u64 {
        self.generation.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// The RAID array a slab sits on, when it was created on one.
    pub fn array_of_slab(&self, slab: &SlabId) -> Option<RaidArrayId> {
        self.array_slabs.iter().find(|(_, s)| *s == slab).map(|(a, _)| *a)
    }

    /// Persists made through this manager while the returned guard lives are
    /// owed, not made (#364): the manager's own methods persist at their end,
    /// under the caller's lock, and that persist flushes every slab. Take
    /// this, do the work, then [`DeferPersists::owed`] and, after the manager
    /// is released, [`VolumeManager::persist_detached`] — the records taken
    /// under the lock, the flushes and writes without it. A guard dropped on
    /// an early return turns deferral off again; what it owed is made by the
    /// next persist.
    pub fn defer_persists(&self) -> DeferPersists {
        self.defer_persist.store(true, std::sync::atomic::Ordering::SeqCst);
        DeferPersists { defer: self.defer_persist.clone(), owed: self.persist_owed.clone(), done: false }
    }

    /// Where this manager publishes what the listing reads (#364). Take it
    /// once, keep it.
    pub fn catalog_cell(&self) -> catalog::CatalogCell {
        self.catalog.clone()
    }

    /// Publish the catalog now (at startup, before the first persist).
    pub fn publish_catalog(&self) {
        self.catalog.publish(catalog::Catalog::of(self));
    }

    /// Which slab each RAID array's volumes sit on (for the catalog).
    pub fn array_slab_pairs(&self) -> Vec<(RaidArrayId, SlabId)> {
        self.array_slabs.iter().map(|(a, s)| (*a, *s)).collect()
    }

    /// The blanks, by id (for the catalog).
    pub fn template_ids(&self) -> std::collections::HashSet<VolumeId> {
        self.templates.clone()
    }

    /// Mark this the engine's shared manager (see `shared`).
    pub fn mark_shared(&self) {
        self.shared.store(true, std::sync::atomic::Ordering::SeqCst);
    }

    pub async fn persist(&self) {
        if self.defer_persist.load(std::sync::atomic::Ordering::SeqCst) {
            self.persist_owed.store(true, std::sync::atomic::Ordering::SeqCst);
            return;
        }
        if self.shared.load(std::sync::atomic::Ordering::SeqCst) && crate::lockwatch::owe_persist() {
            return;
        }
        // A persist made for the API or a consumer is foreground work: a
        // flow-over gives the disk back while there is any (#269). Its own
        // persists are `persist_detached` and do not count.
        crate::volume::thin::FOREGROUND_IO.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let generation = self.generation.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
        let result = match self.records(generation).await {
            None => Ok(()),
            Some(records) => {
                Self::sync_then_write(&self.registry, &self.records_written, &self.records_on_slab, records, true).await
            }
        };
        Self::persisted(&self.durability, result);
        if let Some(mb) = Self::forced_cache() {
            self.evict_idle(mb << 20).await;
        }
    }

    /// [`persist`](Self::persist) holding the manager only to take the
    /// records (#269). The flushes and the writes run with no lock, so the
    /// API (which takes the manager for nearly everything) does not wait
    /// behind a caller that persists over and over: the flow-over persists
    /// after every extent it moves, and on server3's spinning disk each
    /// persist was several flushes of seconds each.
    pub async fn persist_detached(vm: &crate::lockwatch::TrackedMutex<VolumeManager>) {
        let _ = Self::persist_detached_checked(vm).await;
    }

    /// [`persist_detached`](Self::persist_detached), answering whether the
    /// records were written: what an API request's middleware makes once its
    /// handler released the manager (#364), turning a failure into the
    /// request's 500 as a failed `persist_checked` would have.
    pub async fn persist_detached_checked(vm: &crate::lockwatch::TrackedMutex<VolumeManager>) -> anyhow::Result<()> {
        let (registry, written, on_slab, durability, records) = {
            let g = vm.lock().await;
            let generation = g.generation.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
            (
                g.registry.clone(),
                g.records_written.clone(),
                g.records_on_slab.clone(),
                g.durability.clone(),
                g.records(generation).await,
            )
        };
        let result = match records {
            None => Ok(()),
            Some(r) => Self::sync_then_write(&registry, &written, &on_slab, r, false).await,
        };
        let out = result.as_ref().map(|_| ()).map_err(|e| anyhow::anyhow!("{e}"));
        Self::persisted(&durability, result);
        out
    }

    fn persisted(durability: &std::sync::Mutex<Option<String>>, result: anyhow::Result<()>) {
        match result {
            Ok(()) => {
                if let Some(prev) = durability.lock().unwrap().take() {
                    tracing::info!("volume metadata is being written again (was: {prev})");
                }
            }
            Err(e) => {
                // Not a warning. Every write this node acknowledges from here
                // is one it cannot bring back, and the operation that caused
                // this has already returned success to its caller.
                tracing::error!(
                    "DURABILITY: volume metadata was not written: {e}. Volumes created or \
                     changed from now on will not survive a restart"
                );
                *durability.lock().unwrap() = Some(e.to_string());
            }
        }
    }

    /// Stop treating a volume's slabs as failed, and prove it by reading.
    ///
    /// A leg marked failed stays marked and the marking is written into the
    /// record, which is right when the media is gone and wrong when the
    /// marking came from something else — a request the device refused, a
    /// cable, a slab that was not attached yet. There was no way back short
    /// of a restripe, so a volume could be permanently unreadable with
    /// nothing actually wrong with it.
    ///
    /// Not a blind reset: the legs are cleared, the volume is read, and
    /// anything that fails for real marks itself again on the way through.
    /// The report says which slabs came back and which did not.
    pub async fn clear_failed_legs(&self, id: VolumeId) -> anyhow::Result<ClearFailedReport> {
        let handle = self
            .volumes
            .get(&id)
            .ok_or_else(|| anyhow::anyhow!("volume {} not found", id.0))?
            .clone();
        let was: Vec<SlabId> = handle.failed_slabs();
        if was.is_empty() {
            return Ok(ClearFailedReport { cleared: Vec::new(), still_failed: Vec::new() });
        }
        handle.set_failed_slabs(Vec::new());

        // One aligned block, so the read itself cannot be the thing that
        // fails. Errors are ignored here on purpose — what matters is which
        // slabs the read marked again, not what the caller sees.
        let bs = handle.block_size().max(1) as usize;
        let mut buf = crate::drive::dma::DmaBuf::zeroed(bs);
        let _ = handle.read(0, &mut buf).await;

        let still: Vec<SlabId> = handle.failed_slabs();
        let cleared: Vec<String> = was
            .iter()
            .filter(|s| !still.contains(s))
            .map(|s| s.0.to_string())
            .collect();
        self.persist().await;
        Ok(ClearFailedReport {
            cleared,
            still_failed: still.iter().map(|s| s.0.to_string()).collect(),
        })
    }

    /// Why the last persist failed, if it did. `None` while the record is
    /// being written.
    /// Nothing new is made while the volume records cannot be written
    /// (#428): a volume made then lives in memory only and is gone at the
    /// next restart (forge, 2026-10-10 to 10-14: 483 of them). The write is
    /// tried again first — the fault may be gone (a migration to format 2,
    /// room made) — so this clears by itself once records persist.
    pub async fn refuse_if_undurable(&self) -> Result<(), VolumeError> {
        if self.durability.lock().unwrap().is_none() {
            return Ok(());
        }
        let r = self.write_records_now().await;
        Self::persisted(&self.durability, r);
        match self.durability_fault() {
            None => Ok(()),
            Some(e) => Err(VolumeError::AllocatorError(format!(
                "volume records cannot be written ({e}): nothing new is made until they can, or it \
                 would not survive a restart (#428)"
            ))),
        }
    }

    /// The durability fault, shared: what health reads without the
    /// manager's lock, and what the extent collector pauses on (#428).
    pub fn durability_handle(&self) -> Arc<std::sync::Mutex<Option<String>>> {
        self.durability.clone()
    }

    pub fn durability_fault(&self) -> Option<String> {
        self.durability.lock().unwrap().clone()
    }

    /// What each metadata slab's record currently encodes to, against what
    /// that slab reserved for it.
    ///
    /// The margin here is the thing to watch: a record grows with every
    /// volume and with every extent each volume maps, so a slab that fits
    /// today stops fitting silently as it fills.
    pub async fn metadata_pressure(&self) -> Vec<MetadataPressure> {
        let mut out = Vec::new();
        if !self.v1_sinks().await {
            // Every metadata slab in format v2 (#158): what each store holds,
            // with no map read.
            let reg = self.registry.read().await;
            let st = self.v2.lock().unwrap_or_else(|e| e.into_inner());
            return Self::metadata_pressure_v2(&self.metadata_slabs, &reg, &st);
        }
        if let Err(e) = gem::ensure_all_resident(&self.gem).await {
            tracing::error!("metadata pressure: loading extent maps: {e}");
        }
        let reg = self.registry.read().await;
        for (slab_id, meta) in self.per_slab_metadata().await {
            if reg.get(&slab_id).is_some_and(|s| s.format_version() == crate::drive::slab::SLAB_VERSION_2) {
                // Format v2 (#158): pages in use of the region's pages. A
                // store not opened yet (nothing persisted since the start)
                // reports what the record would need as nothing.
                let usage = self.v2.lock().unwrap_or_else(|e| e.into_inner()).usage(persist_v2::Sink::Slab(slab_id));
                let (needed, capacity) = match usage {
                    Some(u) => (u.pages_used * metav2::PAGE, u.pages_total * metav2::PAGE),
                    None => (0, reg.get(&slab_id).map(|s| s.metadata_capacity()).unwrap_or(0)),
                };
                out.push(MetadataPressure {
                    slab_id: slab_id.0.to_string(),
                    volumes: meta.volumes.len(),
                    needed_bytes: needed,
                    capacity_bytes: capacity,
                    fits: capacity > 0 && needed * 10 <= capacity * 9,
                    stale: false,
                });
                continue;
            }
            let needed = MetadataStore::encode(&meta).map(|b| b.len() as u64).unwrap_or(0);
            let capacity = reg.get(&slab_id).map(|s| s.metadata_capacity()).unwrap_or(0);
            out.push(MetadataPressure {
                slab_id: slab_id.0.to_string(),
                volumes: meta.volumes.len(),
                needed_bytes: needed,
                capacity_bytes: capacity,
                fits: capacity > 0 && needed <= capacity,
                stale: false,
            });
        }
        out
    }

    /// The normal format-v2 health scan holds no volume-manager mutex. A
    /// legacy format-v1 report takes a short metadata snapshot, then pages
    /// and encodes the per-slab records after releasing the manager (#852).
    pub async fn metadata_pressure_unlocked(
        vm: &crate::lockwatch::TrackedMutex<VolumeManager>,
    ) -> (Option<String>, Vec<MetadataPressure>) {
        let (fault, slabs, registry, v2) = {
            let m = vm.lock().await;
            (m.durability_fault(), m.metadata_slabs.clone(), m.registry.clone(), m.v2.clone())
        };
        let reg = registry.read().await;
        let v1 = slabs.iter().any(|id| reg.get(id)
            .is_none_or(|s| s.format_version() != crate::drive::slab::SLAB_VERSION_2));
        if v1 {
            drop(reg);
            let snapshot = {
                let m = vm.lock().await;
                LegacyPressureSnapshot::capture(&m)
            };
            return (fault, snapshot.metadata_pressure().await);
        }
        let st = v2.lock().unwrap_or_else(|e| e.into_inner());
        (fault, Self::metadata_pressure_v2(&slabs, &reg, &st))
    }

    fn metadata_pressure_v2(
        slabs: &[SlabId],
        reg: &crate::drive::slab_registry::SlabRegistry,
        st: &persist_v2::V2State,
    ) -> Vec<MetadataPressure> {
        slabs.iter().map(|slab_id| {
            let sink = persist_v2::Sink::Slab(*slab_id);
            let (needed, capacity) = match st.usage(sink) {
                Some(u) => (u.pages_used * metav2::PAGE, u.pages_total * metav2::PAGE),
                None if st.is_stale(slab_id) => {
                    let c = reg.get(slab_id).map(|s| s.metadata_capacity()).unwrap_or(0);
                    (c, c)
                }
                None => (0, reg.get(slab_id).map(|s| s.metadata_capacity()).unwrap_or(0)),
            };
            MetadataPressure {
                slab_id: slab_id.0.to_string(),
                volumes: st.held_count(sink),
                needed_bytes: needed,
                capacity_bytes: capacity,
                fits: capacity > 0 && needed * 10 <= capacity * 9,
                stale: st.is_stale(slab_id),
            }
        }).collect()
    }

    /// Each format v2 store this manager has open (#158): a metadata slab's
    /// id, or `metadata.v2`; pages in use, the log, what is not yet in the
    /// tree.
    pub fn metadata_v2_usage(&self) -> Vec<(String, metav2::Usage)> {
        let st = self.v2.lock().unwrap_or_else(|e| e.into_inner());
        let mut out: Vec<(String, metav2::Usage)> = st
            .sinks
            .keys()
            .filter_map(|k| {
                let name = match k {
                    persist_v2::Sink::Slab(id) => id.0.to_string(),
                    persist_v2::Sink::Dir => persist_v2::DIR_FILE.to_string(),
                };
                st.usage(*k).map(|u| (name, u))
            })
            .collect();
        out.sort_by(|a, b| a.0.cmp(&b.0));
        out
    }

    /// The records a persist writes, taken in memory. `None` when this
    /// manager keeps no records anywhere.
    async fn records(&self, generation: u64) -> Option<Records> {
        // Every persist comes here, under the lock: what the listing reads
        // is published with it (#364).
        self.catalog.publish(catalog::Catalog::of(self));
        if self.metadata_store.is_none() && self.metadata_slabs.is_empty() {
            return None;
        }
        let dir_v2 = self.dir_v2();
        if crate::drive::slab::default_format() == crate::drive::slab::SLAB_VERSION_2 && self.v1_sinks().await {
            // Old slabs migrate at their first persist once format 2 is the
            // default (#158). One that cannot stays v1, and is written as v1.
            for (id, r) in self.upgrade_slabs(None).await {
                if let Err(e) = r {
                    tracing::warn!("slab {}: stays in metadata format 1: {e}", id.0);
                }
            }
        }
        if !self.gem.read().await.cold_ids().is_empty() && (self.v1_sinks().await || (self.metadata_store.is_some() && !dir_v2)) {
            // A v1 record is every map, whole.
            if let Err(e) = gem::ensure_all_resident(&self.gem).await {
                tracing::error!("loading extent maps for a v1 record: {e}");
            }
        }
        let mut store = None;
        if let Some(st) = self.metadata_store.as_ref().filter(|_| !dir_v2) {
            // Knowing about no volumes is not the same as there being none.
            // A manager whose slabs have not been attached yet holds nothing,
            // and writing that over a record describing real storage destroys
            // the only statement of what the slabs contain — the extents
            // survive in the slot tables, but nothing is left to say which
            // volume they belong to or what it was called.
            //
            // This happened: a restart came up with no slabs attached, and the
            // next persist replaced a two-volume record with an empty one.
            let had = if self.volumes.is_empty() && st.exists() {
                st.load().map(|m| m.volumes.len()).unwrap_or(0)
            } else {
                0
            };
            if had > 0 {
                tracing::warn!(
                    "not overwriting a record of {had} volume(s) with an empty one — \
                     this manager has no volumes, which usually means its slabs are \
                     not attached rather than that the storage is empty"
                );
                return None;
            }
            store = Some((st.clone(), self.snapshot_metadata().await));
        }
        let v1_slabs: Vec<SlabId> = {
            let reg = self.registry.read().await;
            self.metadata_slabs
                .iter()
                .filter(|id| reg.get(id).is_none_or(|s| s.format_version() != crate::drive::slab::SLAB_VERSION_2))
                .copied()
                .collect()
        };
        let slabs = if v1_slabs.is_empty() {
            Vec::new()
        } else {
            self.per_slab_metadata()
                .await
                .into_iter()
                .filter(|(id, _)| v1_slabs.contains(id))
                .map(|(id, meta)| (id, MetadataStore::encode(&meta).map_err(|e| format!("encode failed: {e}"))))
                .collect()
        };
        let v2 = self.records_v2(dir_v2).await;
        Some(Records { generation, store, slabs, v2 })
    }

    /// Migrate v1 metadata slabs to format 2 in place (#158): every one, or
    /// only `only`. Each from the record it carries now (what a persist would
    /// write to it), header last (see `Slab::upgrade_to_v2`). What came of
    /// each, by slab.
    pub async fn upgrade_slabs(&self, only: Option<SlabId>) -> Vec<(SlabId, Result<(), String>)> {
        let v1: Vec<SlabId> = {
            let reg = self.registry.read().await;
            self.metadata_slabs
                .iter()
                .filter(|id| only.is_none_or(|o| o == **id))
                .filter(|id| reg.get(id).is_some_and(|s| s.format_version() != crate::drive::slab::SLAB_VERSION_2))
                .copied()
                .collect()
        };
        if v1.is_empty() {
            return Vec::new();
        }
        if let Err(e) = gem::ensure_all_resident(&self.gem).await {
            return v1.into_iter().map(|id| (id, Err(format!("loading extent maps: {e}")))).collect();
        }
        let docs: HashMap<SlabId, metadata::VolumeMetadata> =
            self.per_slab_metadata().await.into_iter().filter(|(id, _)| v1.contains(id)).collect();
        let mut out = Vec::new();
        for id in v1 {
            let Some(doc) = docs.get(&id) else { continue };
            let record = match MetadataStore::encode(doc) {
                Ok(r) => r,
                Err(e) => {
                    out.push((id, Err(format!("encode: {e}"))));
                    continue;
                }
            };
            let entries = metav2::document_entries(doc);
            let r = {
                let mut reg = self.registry.write().await;
                match reg.get_mut(&id) {
                    Some(slab) => slab.upgrade_to_v2(&record, entries).await.map_err(|e| e.to_string()),
                    None => Err("not attached".to_string()),
                }
            };
            if r.is_ok() {
                // What this slab's v1 copy last held no longer matters.
                self.records_on_slab.lock().unwrap().remove(&id);
            }
            out.push((id, r));
        }
        out
    }

    /// Whether any metadata slab is in format v1.
    async fn v1_sinks(&self) -> bool {
        let reg = self.registry.read().await;
        self.metadata_slabs
            .iter()
            .any(|id| reg.get(id).is_none_or(|s| s.format_version() != crate::drive::slab::SLAB_VERSION_2))
    }

    /// Take least recently used maps out of memory until what stays is under
    /// `budget` bytes (#158 stage C). Only a map no one outside the manager
    /// holds a handle to (nothing attached, served, mid-I/O), nothing holds,
    /// that a format v2 store holds as it is now: every sink v2, every record
    /// taken written, no change since. Checked under the GEM's write lock,
    /// which a persist needs to take its records, so none is taken between.
    /// A map is loaded again by the first use of its volume.
    pub async fn evict_idle(&self, budget: u64) -> usize {
        if self.metadata_slabs.is_empty() && self.metadata_store.is_none() {
            return 0;
        }
        if (self.metadata_store.is_some() && !self.dir_v2()) || self.v1_sinks().await {
            return 0;
        }
        let mut idle: Vec<(u64, VolumeId)> = self
            .volumes
            .iter()
            .filter(|(id, h)| Arc::strong_count(h) == 1 && self.holds.held_by(id.0).is_empty())
            .map(|(id, h)| (h.last_use(), *id))
            .collect();
        idle.sort_by_key(|(t, _)| *t);
        let mut gem = self.gem.write().await;
        if gem.pager().is_none() {
            return 0;
        }
        let st = self.v2.lock().unwrap_or_else(|e| e.into_inner());
        if st.sink_count() == 0 || !st.quiet() {
            return 0;
        }
        const BYTES_PER_EXTENT: u64 = 32;
        let mut resident: u64 = gem
            .resident_ids()
            .iter()
            .filter_map(|id| gem.get_volume_map(id))
            .map(|m| (m.len() + m.parity.len()) as u64 * BYTES_PER_EXTENT)
            .sum();
        let mut evicted = 0;
        for (_, id) in idle {
            if resident <= budget {
                break;
            }
            if gem.is_cold(&id) {
                continue;
            }
            let Some(size) = gem.get_volume_map(&id).map(|m| (m.len() + m.parity.len()) as u64 * BYTES_PER_EXTENT)
            else {
                continue;
            };
            if st.held(&id) && gem.evict(id) {
                resident -= size;
                evicted += 1;
            }
        }
        evicted
    }

    /// `$STORMBLOCK_METADATA_CACHE_MB` (tests): evict at the end of every
    /// persist, so a path that touches a map without loading it panics.
    fn forced_cache() -> Option<u64> {
        static V: std::sync::OnceLock<Option<u64>> = std::sync::OnceLock::new();
        *V.get_or_init(|| std::env::var("STORMBLOCK_METADATA_CACHE_MB").ok().and_then(|v| v.trim().parse::<u64>().ok()))
    }

    /// Whether the data directory keeps `metadata.v2` rather than
    /// `volumes.dat`: the gate is on, or it already does (#158).
    fn dir_v2(&self) -> bool {
        self.metadata_store.as_ref().is_some_and(|s| {
            crate::drive::slab::default_format() == crate::drive::slab::SLAB_VERSION_2
                || s.dir().join(persist_v2::DIR_FILE).exists()
        })
    }

    /// What each format v2 store gets from this persist (#158).
    async fn records_v2(&self, dir_v2: bool) -> Option<persist_v2::V2Records> {
        use persist_v2::{Opener, Sink};
        let mut sinks = Vec::new();
        {
            let reg = self.registry.read().await;
            for id in &self.metadata_slabs {
                if let Some(s) = reg.get(id) {
                    if s.format_version() == crate::drive::slab::SLAB_VERSION_2 {
                        if let Some((d, o, z)) = s.metadata_region() {
                            sinks.push((Sink::Slab(*id), Opener::Region(d, o, z)));
                        }
                    }
                }
            }
        }
        if let (true, Some(st)) = (dir_v2, &self.metadata_store) {
            sinks.push((Sink::Dir, Opener::Dir(st.dir().join(persist_v2::DIR_FILE))));
        }
        if sinks.is_empty() {
            if self.gem.read().await.tracking() {
                // No store to load a map from from now on: every map back in
                // memory first.
                if let Err(e) = gem::ensure_all_resident(&self.gem).await {
                    tracing::error!("metadata v2: loading extent maps: {e}");
                }
                let mut g = self.gem.write().await;
                g.track_changes(false);
                g.set_pager(None);
            }
            return None;
        }
        if !self.gem.read().await.tracking() {
            // What changed before now was not recorded: every store whole.
            let mut g = self.gem.write().await;
            g.track_changes(true);
            g.set_pager(Some(Arc::new(persist_v2::StorePager { state: self.v2.clone() })));
            drop(g);
            self.v2.lock().unwrap_or_else(|e| e.into_inner()).forget();
        }
        let names: Vec<Sink> = sinks.iter().map(|(s, _)| *s).collect();
        let headers = self.header_records().await;
        if self.v2.lock().unwrap_or_else(|e| e.into_inner()).rewrites(&names, headers.len()) {
            // A store written whole reads every map it carries.
            if let Err(e) = gem::ensure_all_resident(&self.gem).await {
                tracing::error!("metadata v2: loading extent maps before a whole write: {e}");
            }
        }
        let pins: HashMap<VolumeId, SlabId> =
            self.volumes.iter().filter_map(|(id, h)| h.pinned_slab().map(|p| (*id, p))).collect();
        let roles: HashMap<VolumeId, SlabRole> =
            self.volumes.iter().map(|(id, h)| (*id, h.placement_role())).collect();
        let flowing = self.flowing_into.lock().unwrap().clone();

        let gem = self.gem.read().await;
        let reg = self.registry.read().await;
        let single = self.metadata_slabs.len() == 1 && !reg.is_dedicated(&self.metadata_slabs[0]);
        let sizes: HashMap<VolumeId, u64> = self.volumes.iter().map(|(id, h)| (*id, h.extent_size())).collect();
        let home = |vid: &VolumeId| -> Option<SlabId> {
            if let Some(p) = pins.get(vid) {
                return self.metadata_slabs.contains(p).then_some(*p);
            }
            let want = roles.get(vid).copied().unwrap_or_default();
            let ok = |s: &SlabId| reg.role_of(s) == want && !reg.is_dedicated(s);
            // Where its first write would land: a slab of its size (#156).
            let size = sizes.get(vid).copied().unwrap_or(0);
            self.metadata_slabs
                .iter()
                .copied()
                .find(|s| ok(s) && reg.size_ok(s, size))
                .or_else(|| self.metadata_slabs.iter().copied().find(|s| ok(s)))
        };
        let carries = |sink: Sink, vid: &VolumeId, on: &HashSet<SlabId>| -> bool {
            match sink {
                Sink::Dir => true,
                Sink::Slab(s) if single => s == self.metadata_slabs[0],
                Sink::Slab(s) => {
                    if on.is_empty() {
                        home(vid) == Some(s)
                    } else {
                        on.contains(&s)
                            || flowing.iter().any(|(dest, sources)| *dest == s && sources.iter().any(|x| on.contains(x)))
                    }
                }
            }
        };
        let all_arrays: Vec<(SlabId, metadata::ArrayRecord)> = self
            .array_slabs
            .iter()
            .map(|(array_id, slab_id)| {
                (
                    *slab_id,
                    metadata::ArrayRecord {
                        array_id: *array_id,
                        total_capacity: reg.get(slab_id).map(|s| s.total_slots() * s.slot_size()).unwrap_or(0),
                    },
                )
            })
            .collect();
        let arrays: HashMap<Sink, Vec<metadata::ArrayRecord>> = sinks
            .iter()
            .map(|(sink, _)| {
                let a = all_arrays
                    .iter()
                    .filter(|(slab, _)| matches!(sink, Sink::Dir) || *sink == Sink::Slab(*slab))
                    .map(|(_, a)| a.clone())
                    .collect();
                (*sink, a)
            })
            .collect();
        let changes = gem.take_changes();
        persist_v2::take(
            &self.v2,
            persist_v2::Inputs {
                sinks,
                headers,
                arrays,
                extent_size: self.slot_size,
                gem: &gem,
                changes,
                carries: &carries,
            },
        )
    }

    /// Make durable what the records name, then write them — holding no lock
    /// across a device flush (#269).
    ///
    /// Nothing durable may name a slot before its data is on the device
    /// (#171): every slab is flushed, publishing the entries of slots written
    /// since the last flush, after the records were taken and before they are
    /// written, so every slot they name that had been written is durable.
    async fn sync_then_write(
        registry: &Arc<crate::lockwatch::TrackedRwLock<SlabRegistry>>,
        written: &tokio::sync::Mutex<u64>,
        on_slab: &std::sync::Mutex<HashMap<SlabId, u64>>,
        mut records: Records,
        holds_manager: bool,
    ) -> anyhow::Result<()> {
        // Every slab at once: slabs on one disk are partitions of one
        // device, and its flushes are shared by everyone who asked before
        // each began (#269) — two slabs' syncs cost two cache flushes, not
        // four, where one after the other cost each in full.
        let ids: Vec<SlabId> = registry.read().await.iter().map(|(id, _)| *id).collect();
        let mark = PersistMark::new(records.generation, ids.len(), holds_manager);
        let synced = futures_util::future::join_all(
            ids.iter().map(|id| crate::drive::slab::sync_registered(registry, *id)),
        )
        .await;
        for (id, r) in ids.iter().zip(synced) {
            if let Err(e) = r {
                anyhow::bail!("slab {}: flush before writing volume records: {e}", id.0);
            }
        }

        // Format v2 stores: changes, applied in the order they were taken
        // (never skipped for a newer generation: a change list is not a
        // snapshot).
        mark.phase("writing the v2 records");
        let v2_failed = match records.v2.take() {
            Some(v2) => persist_v2::apply(v2).await,
            None => Vec::new(),
        };

        mark.phase("waiting for the record writer");
        let mut last = written.lock().await;
        mark.phase("writing the records");
        if *last > records.generation {
            // A newer snapshot is already on disk, and it holds all of this.
            if !v2_failed.is_empty() {
                anyhow::bail!("{}", v2_failed.join("; "));
            }
            return Ok(());
        }
        if let Some((store, meta)) = &records.store {
            store.save(meta)?;
        }
        // Report every copy that failed, not the first. A node with two data
        // slabs where one is short of room still has to say so about that one
        // while the other is written.
        let mut failed: Vec<String> = v2_failed;
        // The copies that changed, written at once (their flushes are shared,
        // as above).
        let mut writes = Vec::new();
        for (slab_id, bytes) in records.slabs {
            let bytes = match bytes {
                Ok(b) => b,
                Err(e) => {
                    failed.push(format!("slab {}: {e}", slab_id.0));
                    continue;
                }
            };
            let hash = {
                use std::hash::{Hash, Hasher};
                let mut h = std::collections::hash_map::DefaultHasher::new();
                bytes.hash(&mut h);
                h.finish()
            };
            if on_slab.lock().unwrap().get(&slab_id) == Some(&hash) {
                // This slab's copy already says exactly this.
                continue;
            }
            match registry.read().await.get(&slab_id).map(|s| s.metadata_writer()) {
                Some(w) => writes.push((slab_id, hash, w, bytes)),
                None => failed.push(format!("slab {} is not attached", slab_id.0)),
            }
        }
        let results = futures_util::future::join_all(writes.iter().map(|(_, _, w, b)| w.write(b))).await;
        for ((slab_id, hash, _, _), r) in writes.iter().zip(results) {
            match r {
                Ok(()) => {
                    on_slab.lock().unwrap().insert(*slab_id, *hash);
                }
                Err(e) => {
                    on_slab.lock().unwrap().remove(slab_id);
                    failed.push(format!("slab {}: {e}", slab_id.0));
                }
            }
        }
        *last = records.generation;
        if !failed.is_empty() {
            anyhow::bail!("{}", failed.join("; "));
        }
        Ok(())
    }

    /// One `volumes.dat` per metadata slab, each holding only what that slab
    /// actually carries.
    ///
    /// A volume goes into the copy of every slab it has a leg on. One with no
    /// extents yet — created and not written — has no slab to point at, so it
    /// goes to the first metadata slab of its own role: that is where its
    /// first write would land, and the role is the boundary an install
    /// respects (#88).
    async fn per_slab_metadata(&self) -> Vec<(SlabId, metadata::VolumeMetadata)> {
        if self.metadata_slabs.is_empty() {
            return Vec::new();
        }
        let full = self.snapshot_metadata().await;
        // One metadata slab carries everything — unless it is dedicated, which
        // carries only what is pinned to it (#150).
        if self.metadata_slabs.len() == 1 && !self.registry.read().await.is_dedicated(&self.metadata_slabs[0]) {
            let mut full = full;
            // A v1 record's one extent size is its slab's (#156).
            if let Some(sz) = self.registry.read().await.get(&self.metadata_slabs[0]).map(|s| s.slot_size()) {
                full.extent_size = sz;
            }
            return vec![(self.metadata_slabs[0], full)];
        }
        let pins: HashMap<VolumeId, SlabId> = self
            .volumes
            .iter()
            .filter_map(|(id, h)| h.pinned_slab().map(|p| (*id, p)))
            .collect();

        let mut roles: HashMap<VolumeId, SlabRole> = HashMap::new();
        for (id, handle) in &self.volumes {
            roles.insert(*id, handle.placement_role());
        }
        let touched: HashMap<VolumeId, HashSet<SlabId>> = {
            let gem = self.gem.read().await;
            self.volumes
                .keys()
                .map(|id| {
                    let slabs = gem
                        .get_volume_map(id)
                        .map(|m| m.all_legs().map(|l| l.slab_id).collect())
                        .unwrap_or_default();
                    (*id, slabs)
                })
                .collect()
        };
        let reg = self.registry.read().await;
        // Where a volume with no extents is recorded: the first metadata
        // slab whose role matches it.
        let sizes: HashMap<VolumeId, u64> = self.volumes.iter().map(|(id, h)| (*id, h.extent_size())).collect();
        let home = |vid: &VolumeId| -> Option<SlabId> {
            if let Some(p) = pins.get(vid) {
                return self.metadata_slabs.contains(p).then_some(*p);
            }
            let want = roles.get(vid).copied().unwrap_or_default();
            let ok = |s: &SlabId| reg.role_of(s) == want && !reg.is_dedicated(s);
            // Where its first write would land: a slab of its size (#156).
            let size = sizes.get(vid).copied().unwrap_or(0);
            self.metadata_slabs
                .iter()
                .copied()
                .find(|s| ok(s) && reg.size_ok(s, size))
                .or_else(|| self.metadata_slabs.iter().copied().find(|s| ok(s)))
        };
        let array_of: HashMap<SlabId, RaidArrayId> = self
            .array_slabs
            .iter()
            .map(|(array, slab)| (*slab, *array))
            .collect();

        let flowing = self.flowing_into.lock().unwrap().clone();
        let flows_into = |slab_id: &SlabId, on: &HashSet<SlabId>| {
            flowing.iter().any(|(dest, sources)| dest == slab_id && sources.iter().any(|s| on.contains(s)))
        };

        self.metadata_slabs
            .iter()
            .map(|slab_id| {
                let volumes: Vec<_> = full
                    .volumes
                    .iter()
                    .filter(|v| match touched.get(&v.id) {
                        Some(on) if !on.is_empty() => on.contains(slab_id) || flows_into(slab_id, on),
                        _ => home(&v.id) == Some(*slab_id),
                    })
                    .cloned()
                    .collect();
                let arrays: Vec<_> = match array_of.get(slab_id) {
                    Some(array_id) => full
                        .arrays
                        .iter()
                        .filter(|a| a.array_id == *array_id)
                        .cloned()
                        .collect(),
                    None => Vec::new(),
                };
                (
                    *slab_id,
                    metadata::VolumeMetadata {
                        // A v1 record's one extent size is its slab's (#156).
                        extent_size: reg.get(slab_id).map(|s| s.slot_size()).unwrap_or(full.extent_size),
                        arrays,
                        volumes,
                    },
                )
            })
            .collect()
    }

    /// The volume records the metadata slabs carry, each paired with the role
    /// of the slab it came from — which is what a volume with no extents of
    /// its own is placed by.
    async fn load_slab_records(
        &self,
    ) -> anyhow::Result<Option<Vec<(metadata::VolumeRecord, SlabRole)>>> {
        if self.metadata_slabs.is_empty() {
            return Ok(None);
        }
        // Where each record is, taken under the registry; read after it is
        // let go (#688: 12.96 forge1 held it 14 s through the boot's restore,
        // reading every metadata slab's region with it held).
        enum At {
            Region(Arc<dyn BlockDevice>, u64, u64),
            /// A v1 slab's record is read through the slab, under the lock.
            Legacy,
        }
        let places: Vec<(SlabId, SlabRole, At)> = {
            let reg = self.registry.read().await;
            let mut v = Vec::with_capacity(self.metadata_slabs.len());
            for slab_id in &self.metadata_slabs {
                let slab = reg
                    .get(slab_id)
                    .ok_or_else(|| anyhow::anyhow!("metadata slab {} is not attached", slab_id.0))?;
                let at = if slab.format_version() != crate::drive::slab::SLAB_VERSION_2 {
                    At::Legacy
                } else {
                    match slab.metadata_region() {
                        Some((d, o, n)) => At::Region(d, o, n),
                        None => continue,
                    }
                };
                v.push((*slab_id, slab.role(), at));
            }
            v
        };
        let mut out: Vec<(metadata::VolumeRecord, SlabRole)> = Vec::new();
        let mut seen: HashSet<VolumeId> = HashSet::new();
        let mut found = false;
        for (slab_id, role, at) in places {
            let doc = match at {
                At::Region(d, o, n) => metav2::read_region(d, o, n, &slab_id.to_string()).await?,
                At::Legacy => {
                    let reg = self.registry.read().await;
                    match reg.get(&slab_id) {
                        Some(slab) => metav2::read_slab(slab).await?,
                        None => anyhow::bail!("metadata slab {} is not attached", slab_id.0),
                    }
                }
            };
            let Some(doc) = doc else { continue };
            found = true;
            for v in doc.volumes {
                if seen.insert(v.id) {
                    out.push((v, role));
                }
            }
        }
        if !found {
            return Ok(None);
        }
        Ok(Some(out))
    }

    /// Every volume's record without its extents and parity: what a format
    /// v2 store keeps as the volume's header (#158).
    async fn header_records(&self) -> Vec<metadata::VolumeRecord> {
        let mut out = Vec::with_capacity(self.volumes.len());
        for (id, handle) in &self.volumes {
            out.push(metadata::VolumeRecord {
                id: *id,
                name: handle.name().await,
                virtual_size: handle.capacity_bytes(),
                // A pin travels as the array the slab is (#150).
                array_id: handle.pinned_slab().and_then(|p| self.array_of_slab(&p)),
                retention: self.retentions.get(id).copied().unwrap_or_default(),
                parent: self.parents.get(id).copied(),
                sealed: handle.is_sealed(),
                template: self.templates.contains(id),
                access: handle.access(),
                fs: self.fs_info.get(id).cloned(),
                owner: self.owners.get(id).cloned(),
                origin: self.origins.get(id).copied().unwrap_or_default(),
                tier: Some(handle.preferred_tier()).filter(|t| *t != StorageTier::Hot),
                digest: self.digests.get(id).copied(),
                // An erasure-coded volume says so, so an engine before EC
                // refuses it instead of reading it as RAID-6 (#159).
                scheme: self.schemes.get(id).copied().or_else(|| metadata::SchemeExt::of_policy(&handle.redundancy())),
                layout: handle.layout(),
                secret: self.secrets.contains(id),
                namespace: self.namespaces.get(id).cloned(),
                rollback: self.rollbacks.get(id).cloned(),
                grow: self.grows.get(id).copied(),
                lba: handle.lba(),
                extents: Default::default(),
                redundancy: handle.redundancy(),
                parity: Default::default(),
                failed_slabs: handle.failed_slabs(),
                extent_size: handle.extent_size(),
            });
        }
        out
    }

    /// The record every persist path writes: volumes, their sizes, and the
    /// extent maps the slot tables cannot reconstruct.
    async fn snapshot_metadata(&self) -> metadata::VolumeMetadata {
        // Gather per-volume info before taking gem/registry locks so we never
        // hold them across a volume-handle await (I/O paths lock the volume
        // first, then gem/registry).
        let mut vol_info = Vec::with_capacity(self.volumes.len());
        for (id, handle) in &self.volumes {
            vol_info.push((
                *id,
                handle.name().await,
                handle.capacity_bytes(),
                handle.redundancy(),
                handle.failed_slabs(),
                handle.is_sealed(),
                handle.access(),
                handle.pinned_slab(),
                handle.lba(),
                handle.extent_size(),
            ));
        }

        let gem = self.gem.read().await;
        let reg = self.registry.read().await;
        let arrays = self
            .array_slabs
            .iter()
            .map(|(array_id, slab_id)| metadata::ArrayRecord {
                array_id: *array_id,
                total_capacity: reg
                    .get(slab_id)
                    .map(|s| s.total_slots() * s.slot_size())
                    .unwrap_or(0),
            })
            .collect();
        let volumes = vol_info
            .into_iter()
            .map(|(id, name, virtual_size, redundancy, failed_slabs, sealed, access, pinned, lba, extent_size)| metadata::VolumeRecord {
                id,
                name,
                virtual_size,
                // A pin travels as the array the slab is (#150).
                array_id: pinned.and_then(|p| self.array_of_slab(&p)),
                retention: self.retentions.get(&id).copied().unwrap_or_default(),
                parent: self.parents.get(&id).copied(),
                sealed,
                template: self.templates.contains(&id),
                access,
                fs: self.fs_info.get(&id).cloned(),
                owner: self.owners.get(&id).cloned(),
                origin: self.origins.get(&id).copied().unwrap_or_default(),
                tier: self.volumes.get(&id).map(|h| h.preferred_tier()).filter(|t| *t != StorageTier::Hot),
                digest: self.digests.get(&id).copied(),
                scheme: self.schemes.get(&id).copied().or_else(|| metadata::SchemeExt::of_policy(&redundancy)),
                layout: self.volumes.get(&id).map(|h| h.layout()).unwrap_or_default(),
                secret: self.secrets.contains(&id),
                namespace: self.namespaces.get(&id).cloned(),
                rollback: self.rollbacks.get(&id).cloned(),
                grow: self.grows.get(&id).copied(),
                lba,
                extents: gem
                    .get_volume_map(&id)
                    .map(|m| m.extents.to_btree())
                    .unwrap_or_default(),
                redundancy,
                parity: gem
                    .get_volume_map(&id)
                    .map(|m| m.parity.clone())
                    .unwrap_or_default(),
                failed_slabs,
                extent_size,
            })
            .collect();
        metadata::VolumeMetadata {
            extent_size: self.slot_size,
            arrays,
            volumes,
        }
    }

    /// Persist, reporting what a background persist only logs.
    ///
    /// The image builder is not a running node: a metadata write that fails
    /// there produces an image that cannot boot, so it has to fail the build
    /// rather than warn into a log nobody reads.
    pub async fn persist_checked(&self) -> anyhow::Result<()> {
        if self.defer_persist.load(std::sync::atomic::Ordering::SeqCst) {
            self.persist_owed.store(true, std::sync::atomic::Ordering::SeqCst);
            return Ok(());
        }
        if self.shared.load(std::sync::atomic::Ordering::SeqCst) && crate::lockwatch::owe_persist() {
            return Ok(());
        }
        self.write_records_now().await
    }

    /// The records written now, whatever deferral is in force, and checked:
    /// what must be on disk before something it stopped naming is freed
    /// (#366). A deferred persist answers `Ok` having written nothing.
    pub async fn write_records_now(&self) -> anyhow::Result<()> {
        let generation = self.generation.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
        match self.records(generation).await {
            None => Ok(()),
            Some(records) => {
                Self::sync_then_write(&self.registry, &self.records_written, &self.records_on_slab, records, true).await
            }
        }
    }

    /// The record a data directory keeps, in either format: `metadata.v2`
    /// when it is there (format 2 is the default since #158), else v1's
    /// `volumes.dat`. `None` when the directory keeps neither.
    pub async fn load_data_dir(dir: &std::path::Path) -> anyhow::Result<Option<metadata::VolumeMetadata>> {
        if dir.join(persist_v2::DIR_FILE).exists() {
            return Ok(persist_v2::load_dir(dir).await?);
        }
        let store = metadata::MetadataStore::new(dir.to_path_buf())?;
        if store.exists() {
            return Ok(Some(store.load()?));
        }
        Ok(None)
    }

    /// Restore volumes from persisted metadata. No-op if no data_dir or no metadata file.
    pub async fn restore(&mut self) -> anyhow::Result<()> {
        // A data directory wins where there is one: it is the record a running
        // node has been updating. The slab's own copy is the fallback for a
        // node that has no filesystem to keep one in.
        let from_dir = match &self.metadata_store {
            Some(s) if s.dir().join(persist_v2::DIR_FILE).exists() => persist_v2::load_dir(s.dir()).await?,
            Some(s) if s.exists() => Some(s.load()?),
            _ => None,
        };
        let records: Vec<(metadata::VolumeRecord, SlabRole)> = match from_dir {
            // The data directory's record does not say which half a volume
            // belongs to, and for a volume with no extents yet nothing else
            // does either. Taking `System` for all of them put an unwritten
            // data volume in the half an install replaces — and on a node
            // with only a data slab, made it unwritable: a 1 TiB class blank
            // resumed after a restart failed every write with "no system
            // slab" (#141). So: the half the slabs' own records keep it in,
            // else a half this node has, the way `create` chooses.
            Some(m) => {
                let from_slabs: HashMap<VolumeId, SlabRole> = self
                    .load_slab_records()
                    .await
                    .ok()
                    .flatten()
                    .map(|r| r.into_iter().map(|(v, role)| (v.id, role)).collect())
                    .unwrap_or_default();
                let fallback = {
                    let reg = self.registry.read().await;
                    let has = |r: SlabRole| reg.iter().any(|(_, s)| s.role() == r);
                    if has(SlabRole::System) || !has(SlabRole::Data) {
                        SlabRole::System
                    } else {
                        SlabRole::Data
                    }
                };
                m.volumes
                    .into_iter()
                    .map(|v| {
                        let role = from_slabs.get(&v.id).copied().unwrap_or(fallback);
                        (v, role)
                    })
                    .collect()
            }
            None => match self.load_slab_records().await? {
                Some(r) => r,
                None => {
                    if self.metadata_store.is_some() || !self.metadata_slabs.is_empty() {
                        tracing::info!("No persisted metadata found, starting fresh");
                    }
                    return Ok(());
                }
            },
        };

        // Rebuild GEM from slab slot tables — authoritative for owned and
        // COW'd slots (written at allocation time, so always at least as new
        // as the metadata file after a crash).
        // Every slab's table read once (#155): no per-slot record is kept in
        // memory, so this is where restore reads what the tables say.
        let view = {
            let sources = {
                let reg = self.registry.read().await;
                reg.iter().map(|(_, s)| s.view_source()).collect()
            };
            gem::SlotView::read(sources).await?
        };
        let mut rebuilt = GlobalExtentMap::rebuild_from_view(&view);
        let mut reclaim: Vec<Reclaim> = Vec::new();
        let mut dropped = Dropped::default();

        // Which volumes a record may legitimately share a slot with: its
        // ancestors (#171). Every live volume, to tell a slot another volume
        // has since taken from one whose owner is gone.
        let parent_of: HashMap<VolumeId, VolumeId> =
            records.iter().filter_map(|(v, _)| v.parent.map(|p| (v.id, p))).collect();
        let live: HashSet<VolumeId> = records.iter().map(|(v, _)| v.id).collect();
        let lineage = |mut id: VolumeId| -> HashSet<VolumeId> {
            let mut set = HashSet::new();
            while set.insert(id) && set.len() < 256 {
                match parent_of.get(&id) {
                    Some(p) => id = *p,
                    None => break,
                }
            }
            set
        };

        let mut restored = 0u32;
        let mut dirty_to_verify: Vec<(VolumeId, Arc<ThinVolumeHandle>, Vec<u64>)> = Vec::new();
        for (vrec, home_role) in records {
            // Legacy V1 records bind volumes to arrays; skip if that array
            // isn't attached. V2 slab-placed records restore regardless.
            if let Some(array_id) = vrec.array_id {
                if !self.array_slabs.contains_key(&array_id) {
                    tracing::warn!(
                        "Skipping volume '{}' ({}): array {} not available",
                        vrec.name, vrec.id, array_id
                    );
                    continue;
                }
            }

            // Reconcile the record with the slot tables. The record is what
            // the running node knew — which slots are legs of one extent and
            // which are a clone's leftovers, which the slot tables cannot
            // say. The slot tables win only where they are provably newer: a
            // slot allocated at a higher generation for the same extent is a
            // copy-on-write the record never saw (a crash between the two
            // writes), and a recorded slot that is no longer allocated to
            // this extent has been freed and possibly reused. Persisted
            // mappings fill the gaps the slot tables cannot express — a
            // snapshot's shared slots (#13).
            {
                let reg = self.registry.read().await;
                reconcile_record(&reg, &view, &mut rebuilt, &vrec, &lineage(vrec.id), &live, &parent_of, &mut reclaim, &mut dropped);
            }

            // Parity groups: the record is authoritative — it knows the
            // stripe width, which the slot tables do not.
            for (stripe, group) in &vrec.parity {
                rebuilt.insert_parity(vrec.id, *stripe, group.clone());
            }

            self.retentions.insert(vrec.id, vrec.retention);
            // Where a volume already lives is what it is. The role is not in
            // the record because it does not need to be: a volume whose
            // extents are in a data slab is a data volume, and one written
            // by an older build has no data slab to be in. Deriving it means
            // no metadata version to bump and no way for the record and the
            // placement to disagree (#88).
            let role = {
                let reg = self.registry.read().await;
                rebuilt
                    .get_volume_map(&vrec.id)
                    .and_then(|m| m.all_legs().next().map(|l| reg.role_of(&l.slab_id)))
                    .unwrap_or(home_role)
            };
            let extent_size = restored_extent_size(&*self.registry.read().await, &vrec, self.slot_size)?;
            let vol = ThinVolume::restore(vrec.id, vrec.name.clone(), vrec.virtual_size, extent_size);
            let handle = Arc::new(ThinVolumeHandle::with_redundancy(
                vol,
                self.gem.clone(),
                self.registry.clone(),
                PlacementPolicy {
                    role,
                    pinned: vrec.array_id.and_then(|a| self.array_slabs.get(&a).copied()),
                    layout: vrec.layout,
                    ..PlacementPolicy::preferring(vrec.tier.unwrap_or(StorageTier::Hot))
                },
                vrec.redundancy.clone(),
            ));
            handle.set_failed_slabs(vrec.failed_slabs.iter().copied());
            // An affine volume keeps to the slab most of it is on (#153).
            handle.set_affinity(affinity_of(&vrec));
            handle.set_sealed(vrec.sealed);
            handle.set_lba(vrec.lba);
            if vrec.template {
                self.templates.insert(vrec.id);
            }
            handle.set_access(vrec.access);
            if let Some(p) = vrec.parent {
                self.parents.insert(vrec.id, p);
            }
            if let Some(fs) = vrec.fs.clone() {
                self.fs_info.insert(vrec.id, fs);
            }
            // Who it belongs to (#694): written in every record since #115,
            // and until now read back only by an adopt, so a restart left
            // every volume unclaimed.
            if let Some(owner) = vrec.owner.clone() {
                self.owners.insert(vrec.id, owner);
            }
            // Not for a scheme this engine does not read (#159): verifying
            // its stripes would recompute P and Q over them.
            let read_here = vrec.scheme.is_none_or(|sc| sc.known());
            if let (Some(store), true) = (&self.metadata_store, vrec.redundancy.scheme.is_parity() && read_here) {
                let dirty = handle.use_stripe_log(store.dir());
                if !dirty.is_empty() {
                    dirty_to_verify.push((vrec.id, handle.clone(), dirty));
                }
            }
            self.volumes.insert(vrec.id, handle);
            self.present.insert(vrec.id);
            if vrec.origin != crate::volume::metadata::Origin::Unmarked {
                self.origins.insert(vrec.id, vrec.origin);
            }
            if let Some(d) = vrec.digest {
                self.digests.insert(vrec.id, d);
            }
            if vrec.secret {
                self.secrets.insert(vrec.id);
            }
            if let Some(sc) = vrec.scheme {
                self.schemes.insert(vrec.id, sc);
                if !sc.known() {
                    let why = sc.refusal(&vrec.name, &vrec.id);
                    tracing::warn!("{why}");
                    if let Some(h) = self.volumes.get(&vrec.id) {
                        h.refuse(why);
                    }
                }
            }
            if let Some(ns) = vrec.namespace.clone().filter(|n| n != metadata::DEFAULT_NAMESPACE) {
                self.namespaces.insert(vrec.id, ns);
            }
            if let Some(r) = vrec.rollback.clone() {
                self.rollbacks.insert(vrec.id, r);
            }
            if let Some(g) = vrec.grow {
                self.grows.insert(vrec.id, g);
            }
            restored += 1;
            tracing::info!("Restored volume '{}' ({})", vrec.name, vrec.id);
        }

        // Share counts from the mappings restored (#171): see `raise_shares`.
        {
            let mut reg = self.registry.write().await;
            reclaim_slots(&mut reg, &reclaim).await;
            raise_shares(&mut reg, &view, &mut rebuilt).await;
        }
        dropped.report();
        dropped.lost_into(&mut self.lost);

        *self.gem.write().await = rebuilt;

        // Stripes a previous run left mid-write: their parity may be stale.
        // Recompute those and only those.
        for (id, handle, dirty) in dirty_to_verify {
            let report = handle.verify_stripes(&dirty).await;
            tracing::info!(
                volume = %id, stripes = dirty.len(), verified = report.parity_verified,
                errors = report.errors.len(), "dirty stripes verified after restart"
            );
        }

        tracing::info!("Restored {restored} volume(s) from metadata");
        Ok(())
    }
}

/// Reconcile one volume's record with the slot tables into `rebuilt` (#171).
///
/// The record is what the running node knew — which slots are legs of one
/// extent and which are a clone's leftovers, which the slot tables cannot say.
/// The slot tables win only where they are provably newer: a slot allocated at
/// a higher generation for the same extent is a copy-on-write the record never
/// saw, and a recorded slot that is no longer allocated to this extent has
/// been freed and possibly reused. Persisted mappings fill the gaps the slot
/// tables cannot express — a snapshot's shared slots (#13). Shared by
/// `restore` and `adopt_slabs`, so a volume comes back the same way whichever
/// door it comes through.
/// A slot a sealed volume's record names, recorded in its slot table as one
/// of that volume's own descendants' at the same extent (#370): handed back
/// to the volume after the restore.
type Reclaim = (gem::Leg, VolumeId, u64);

/// What a reconciliation dropped, said once a slab rather than once an
/// extent (#476). A disk whose flow-over was cut short names the old clone's
/// slabs for thousands of extents; a line each was 4822 lines on server8, and
/// /init followed them onto a console that drained three a second while PID 1
/// waited behind them. Each extent is still logged, at debug.
#[derive(Default)]
struct Dropped {
    /// Slab not attached → volume name → extents dropped.
    missing: std::collections::BTreeMap<uuid::Uuid, std::collections::BTreeMap<String, usize>>,
    /// The same for the volumes in `going`, said apart (#500).
    going_missing: std::collections::BTreeMap<uuid::Uuid, std::collections::BTreeMap<String, usize>>,
    /// Volumes the caller deletes once they are adopted (#500).
    going: HashSet<VolumeId>,
    /// Kept volumes' extents dropped: id → (name, extents).
    lost: HashMap<VolumeId, (String, usize)>,
    /// Records older than the slot table: said one by one up to a bound.
    stale: usize,
}

/// Stale-record drops said one by one before the rest are only counted.
const STALE_SAID: usize = 20;

impl Dropped {
    fn missing(&mut self, id: VolumeId, volume: &str, vext: u64, slab: SlabId) {
        tracing::debug!("Volume '{volume}' extent {vext}: slab {} not attached, mapping dropped", slab.0);
        if self.going.contains(&id) {
            *self.going_missing.entry(slab.0).or_default().entry(volume.to_string()).or_default() += 1;
            return;
        }
        *self.missing.entry(slab.0).or_default().entry(volume.to_string()).or_default() += 1;
        self.lost.entry(id).or_insert_with(|| (volume.to_string(), 0)).1 += 1;
    }

    /// The kept volumes' drops into the manager's record (health's
    /// `lost_mappings`, #500).
    fn lost_into(&self, into: &mut HashMap<VolumeId, (String, usize)>) {
        for (id, (name, n)) in &self.lost {
            into.entry(*id).or_insert_with(|| (name.clone(), 0)).1 += n;
        }
    }

    fn stale(&mut self, volume: &str, vext: u64, slab: SlabId, slot: u64, why: &str) {
        self.stale += 1;
        let line = format!(
            "Volume '{volume}' extent {vext}: the record's slot {}:{slot} {why}; \
             the record is older than the slot table, mapping dropped",
            slab.0
        );
        if self.stale <= STALE_SAID {
            tracing::warn!("{line}");
        } else {
            tracing::debug!("{line}");
        }
    }

    /// One line per slab not attached, naming its volumes; one for the stale
    /// records past the bound.
    fn report(&self) {
        let named = |vols: &std::collections::BTreeMap<String, usize>| {
            let mut names: Vec<String> = vols.iter().take(8).map(|(n, c)| format!("{n} ({c})")).collect();
            if vols.len() > 8 {
                names.push(format!("and {} more", vols.len() - 8));
            }
            names.join(", ")
        };
        for (slab, vols) in &self.going_missing {
            let extents: usize = vols.values().sum();
            tracing::info!(
                "slab {slab} not attached: {extents} extent(s) of {} volume(s) recorded on it, all of them \
                 the old release's, dropped and laid again from the release (#369): nothing this node keeps \
                 lost a mapping (#500): {}",
                vols.len(),
                named(vols)
            );
        }
        for (slab, vols) in &self.missing {
            let extents: usize = vols.values().sum();
            tracing::warn!(
                "slab {slab} not attached: {extents} extent(s) of {} volume(s) recorded on it, mapping dropped: {}",
                vols.len(),
                named(vols)
            );
        }
        if self.stale > STALE_SAID {
            tracing::warn!(
                "{} more mapping(s) dropped the same way (records older than the slot table); each at debug",
                self.stale - STALE_SAID
            );
        }
    }

    #[cfg(test)]
    fn missing_extents(&self) -> usize {
        self.missing.values().flat_map(|v| v.values()).sum()
    }
}

fn reconcile_record(
    reg: &SlabRegistry,
    view: &gem::SlotView,
    rebuilt: &mut GlobalExtentMap,
    vrec: &metadata::VolumeRecord,
    lineage: &HashSet<VolumeId>,
    live: &HashSet<VolumeId>,
    parent_of: &HashMap<VolumeId, VolumeId>,
    reclaim: &mut Vec<Reclaim>,
    dropped: &mut Dropped,
) {
    // Does `v` descend from the volume being restored?
    let descends = |mut v: VolumeId| -> bool {
        let mut n = 0;
        while let Some(p) = parent_of.get(&v) {
            if *p == vrec.id {
                return true;
            }
            v = *p;
            n += 1;
            if n > 256 {
                break;
            }
        }
        false
    };
    let slot_gen = |leg: gem::Leg| -> Option<u64> {
        view.get(leg).filter(|s| s.state.is_owned()).map(|s| s.generation)
    };
    for (vext, loc) in &vrec.extents {
        // A mirror whose primary leg's slab is not here (#350: one drive of a
        // system pair booting alone) is read from a leg that is: that leg
        // first, the others still named (degraded; a resync rebuilds them).
        let swapped;
        let loc = if reg.get(&loc.slab_id).is_none() {
            match loc.mirrors.iter().position(|l| reg.get(&l.slab_id).is_some()) {
                Some(i) => {
                    let mut rest: Vec<gem::Leg> = loc.legs().collect();
                    let first = rest.remove(i + 1);
                    swapped = gem::ExtentLocation {
                        slab_id: first.slab_id,
                        slot_idx: first.slot_idx,
                        ref_count: loc.ref_count,
                        generation: loc.generation,
                        mirrors: rest,
                    };
                    &swapped
                }
                None => loc,
            }
        } else {
            loc
        };
        match rebuilt.lookup(vrec.id, *vext) {
            None => {
                if reg.get(&loc.slab_id).is_some() {
                    // No slot on disk names this extent of this
                    // volume, so the record's slot is someone
                    // else's: a share of an ancestor's (or of a
                    // golden a composed disk maps), or a slot
                    // this volume gave back since the record was
                    // written and that may have been taken again.
                    // Mapping the second is handing the consumer
                    // another volume's bytes (#171).
                    let in_range =
                        reg.get(&loc.slab_id).map(|s| loc.slot_idx < s.committed_slots()).unwrap_or(false);
                    let slot = view.get(loc.primary());
                    let why = match slot {
                        _ if !in_range => Some("is out of range".to_string()),
                        None => Some("has been freed".to_string()),
                        Some(s) if !s.state.is_owned() => {
                            Some("has been freed".to_string())
                        }
                        Some(s) if s.volume_id == vrec.id => {
                            Some(format!("was taken again for extent {}", s.virtual_extent_idx))
                        }
                        Some(s) if lineage.contains(&s.volume_id) => {
                            (s.virtual_extent_idx != *vext).then(|| {
                                format!("is the ancestor's extent {}", s.virtual_extent_idx)
                            })
                        }
                        // A sealed volume's slot recorded as one of its own
                        // clones', at the same extent (#370): a move through
                        // the clone's map recorded the clone as the owner,
                        // and the clone has since written that extent away.
                        // A sealed volume never frees a slot, so the bytes
                        // are still its own: kept, and given back.
                        Some(s) if vrec.sealed && s.virtual_extent_idx == *vext && descends(s.volume_id) => {
                            reclaim.push((loc.primary(), vrec.id, *vext));
                            None
                        }
                        // A share of a volume outside the lineage
                        // (a composed disk's golden) has a count
                        // above one; a slot another live volume
                        // took fresh has one.
                        Some(s) if live.contains(&s.volume_id) && s.ref_count <= 1 => {
                            Some(format!("now belongs to volume {}", s.volume_id))
                        }
                        Some(_) => None,
                    };
                    if let Some(why) = why {
                        dropped.stale(&vrec.name, *vext, loc.slab_id, loc.slot_idx, &why);
                        continue;
                    }
                    rebuilt.restore_mapping(vrec.id, *vext, loc.clone());
                } else {
                    dropped.missing(vrec.id, &vrec.name, *vext, loc.slab_id);
                }
            }
            Some(rloc) => {
                // The slot table's slot is one the record names as a leg (a
                // mirror leg a resync added is allocated at a later
                // generation than the primary, #350): the record is live.
                let named = loc.legs().any(|m| m == rloc.primary());
                let recorded_is_live = named || rloc.legs().any(|l| l == loc.primary());
                let newer_on_disk = !named
                    && rloc.primary() != loc.primary()
                    && slot_gen(rloc.primary()) > slot_gen(loc.primary());
                if recorded_is_live && !newer_on_disk {
                    // Legs the record names that are gone stay
                    // named: health reports them, resync rebuilds.
                    rebuilt.insert(vrec.id, *vext, loc.clone());
                } else {
                    tracing::info!(
                        "Volume '{}' extent {vext}: slot table is newer than the record, taking it",
                        vrec.name
                    );
                }
            }
        }
    }
}

/// The extent size a restored volume is addressed at (#156): its record's
/// (the document's, in format 1), which the slot size of every slab it has a
/// leg on must match. An engine that addressed 1 MiB extents in 4 MiB slots
/// once wrote every extent across its neighbours; a record and a slab that
/// disagree are refused, not guessed between.
/// A persist that failed where something was to be freed after it (#366).
fn persist_failed(id: VolumeId, what: &str, e: anyhow::Error) -> VolumeError {
    VolumeError::Drive(DriveError::Io(std::io::Error::other(format!(
        "volume {}: {what} done in memory, but its records were not written ({e}); \
         the slots it replaced are kept until a record that no longer names them is",
        id.0
    ))))
}

/// Release a replaced placement's slots, one reference each (a slot a clone
/// still shares stays): what a restripe hands back once its map is durable.
async fn release_legs(registry: &crate::lockwatch::TrackedRwLock<SlabRegistry>, legs: &[gem::Leg]) -> usize {
    let mut by_slab: HashMap<SlabId, Vec<u64>> = HashMap::new();
    for leg in legs {
        by_slab.entry(leg.slab_id).or_default().push(leg.slot_idx);
    }
    let mut released = 0usize;
    let mut reg = registry.write().await;
    for (slab_id, slots) in by_slab {
        if let Some(slab) = reg.get_mut(&slab_id) {
            match slab.dec_ref_batch(&slots).await {
                Ok(o) => released += o.freed,
                Err(e) => tracing::warn!(slab = %slab_id, "could not release replaced slots: {e}"),
            }
        }
    }
    released
}

/// The extents `id` maps, its map loaded first and every map kept in memory
/// while the returned pin is held (#367): a copy or restripe of a volume
/// whose map was evicted panicked, and a load that fails is an error, not a
/// volume with no extents (which would copy as zeros and report success).
async fn mapped_extents(
    map: &crate::lockwatch::TrackedRwLock<GlobalExtentMap>,
    id: VolumeId,
) -> Result<(gem::Pin, Vec<u64>), VolumeError> {
    let pin = map.read().await.pin();
    gem::ensure_resident(map, id).await.map_err(|e| {
        VolumeError::Drive(DriveError::Io(std::io::Error::other(format!("volume {}: loading its extent map: {e}", id.0))))
    })?;
    let g = map.read().await;
    let extents = g.volume_extents(&id).map(|it| it.map(|(v, _)| v).collect()).unwrap_or_default();
    Ok((pin, extents))
}

/// A volume's map reduced to what a diff compares (#399), loaded first.
async fn placed(map: &crate::lockwatch::TrackedRwLock<GlobalExtentMap>, id: VolumeId) -> Result<snapshot::Placed, VolumeError> {
    gem::ensure_resident(map, id).await.map_err(|e| {
        VolumeError::Drive(DriveError::Io(std::io::Error::other(format!("volume {}: loading its extent map: {e}", id.0))))
    })?;
    let g = map.read().await;
    Ok(g.volume_extents(&id).map(|it| it.map(|(i, l)| (i, (l.slab_id, l.slot_idx))).collect()).unwrap_or_default())
}

/// The slab most of a volume's extents are on (#153): where an affine
/// volume's next extent goes after a restart.
fn affinity_of(vrec: &metadata::VolumeRecord) -> Option<SlabId> {
    let mut count: HashMap<SlabId, u64> = HashMap::new();
    for loc in vrec.extents.values() {
        *count.entry(loc.slab_id).or_default() += 1;
    }
    count.into_iter().max_by_key(|(s, n)| (*n, s.0)).map(|(s, _)| s)
}

fn restored_extent_size(
    reg: &SlabRegistry,
    vrec: &metadata::VolumeRecord,
    default: u64,
) -> Result<u64, VolumeError> {
    let size = if vrec.extent_size != 0 { vrec.extent_size } else { default };
    let mut on: std::collections::BTreeSet<u64> = std::collections::BTreeSet::new();
    let legs = vrec.extents.values().flat_map(|l| l.legs().collect::<Vec<_>>()).chain(vrec.parity.values().flat_map(|g| g.legs.clone()));
    for leg in legs {
        if let Some(s) = reg.get(&leg.slab_id) {
            on.insert(s.slot_size());
        }
    }
    if on.iter().any(|s| *s != size) {
        return Err(VolumeError::InvalidSize(format!(
            "volume {} ({}) is recorded with {size}-byte extents and has legs on slabs of {on:?}-byte \
             slots: addressing it so would read and write across its slots' neighbours",
            vrec.name, vrec.id.0
        )));
    }
    Ok(size)
}

/// Raise share counts to the mappings in `gem` (#171). A count on disk can be
/// behind the map — a copy-on-write's decrement written, the entry of the slot
/// that replaced it not — and a count too low lets a write land in place in a
/// slot another volume still reads. Only ever raised: one too high costs a
/// needless copy, never data.
/// Give each reclaimed slot back to the sealed volume its record names
/// (#370). The bytes were always the golden's; only the slot entry's owner
/// was wrong, and with it every restore dropped the golden's mapping.
async fn reclaim_slots(reg: &mut SlabRegistry, reclaim: &[Reclaim]) {
    if reclaim.is_empty() {
        return;
    }
    let mut done = 0usize;
    for (leg, vid, vext) in reclaim {
        if let Some(slab) = reg.get_mut(&leg.slab_id) {
            match slab.reassign_slot(leg.slot_idx, *vid, *vext).await {
                Ok(()) => done += 1,
                Err(e) => tracing::warn!(
                    "volume {vid} extent {vext}: slot {}:{} could not be given back to it: {e}",
                    leg.slab_id.0, leg.slot_idx
                ),
            }
        }
    }
    tracing::warn!(
        "{done} slot(s) recorded as a clone's were a sealed golden's own (#370): kept and given back to their golden"
    );
}

async fn raise_shares(reg: &mut SlabRegistry, view: &gem::SlotView, rebuilt: &mut GlobalExtentMap) {
    let mut maps: HashMap<gem::Leg, u32> = HashMap::new();
    for vol in rebuilt.volume_ids() {
        if let Some(it) = rebuilt.volume_extents(&vol) {
            for (_, loc) in it {
                for leg in loc.legs() {
                    *maps.entry(leg).or_default() += 1;
                }
            }
        }
    }
    let mut fix: Vec<(VolumeId, u64, u32)> = Vec::new();
    for vol in rebuilt.volume_ids() {
        if let Some(it) = rebuilt.volume_extents(&vol) {
            for (vext, loc) in it {
                let n = maps.get(&loc.primary()).copied().unwrap_or(1);
                if loc.ref_count < n {
                    fix.push((vol, vext, n));
                }
            }
        }
    }
    for (vol, vext, n) in &fix {
        rebuilt.set_extent_ref(*vol, *vext, *n);
    }
    let mut raised = 0usize;
    for (leg, n) in maps {
        // Only what the tables, as read, have below the maps: a slot the
        // view has not (free, or on a slab not read now) is left alone.
        match view.get(leg) {
            Some(s) if s.state.is_owned() && s.ref_count < n => {}
            _ => continue,
        }
        if let Some(slab) = reg.get_mut(&leg.slab_id) {
            if slab.raise_ref(leg.slot_idx, n).await {
                raised += 1;
            }
        }
    }
    if raised > 0 || !fix.is_empty() {
        tracing::info!(
            "restore: {raised} slot share count(s) and {} mapping(s) raised to the maps restored",
            fix.len()
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct SlowPressurePager {
        map: gem::VolumeExtentMap,
        started: Arc<std::sync::atomic::AtomicBool>,
    }

    #[async_trait::async_trait]
    impl gem::Pager for SlowPressurePager {
        async fn load(&self, _: VolumeId) -> std::io::Result<gem::VolumeExtentMap> {
            self.started.store(true, std::sync::atomic::Ordering::Release);
            tokio::time::sleep(std::time::Duration::from_millis(300)).await;
            Ok(self.map.clone())
        }
    }

    #[tokio::test]
    async fn mixed_legacy_pressure_pages_cold_maps_without_manager_lock() {
        use crate::drive::filedev::FileDevice;
        use crate::drive::slab::{SlabFormat, SLAB_VERSION, SLAB_VERSION_2};
        let dir = tempfile::tempdir().unwrap();
        let mut manager = VolumeManager::new(4096);
        let mut ids = Vec::new();
        for (name, version) in [("legacy", SLAB_VERSION), ("current", SLAB_VERSION_2)] {
            let dev: Arc<dyn BlockDevice> = Arc::new(FileDevice::open_with_capacity(
                dir.path().join(name).to_str().unwrap(), 64 << 20,
            ).await.unwrap());
            let mut opts = SlabFormat::new(4096, StorageTier::Hot).with_version(version);
            opts.metadata_bytes = 8192;
            let slab = Slab::format_with(dev, opts).await.unwrap();
            ids.push(slab.slab_id());
            manager.add_slab(slab).await;
        }
        manager.persist_to_slabs(ids.clone());
        let cold_id = VolumeId::new();
        let mut map = GlobalExtentMap::new();
        map.insert(cold_id, 0, gem::ExtentLocation::new(ids[0], 0));
        let saved = map.get_volume_map(&cold_id).unwrap().clone();
        assert!(map.evict(cold_id));
        let started = Arc::new(std::sync::atomic::AtomicBool::new(false));
        map.set_pager(Some(Arc::new(SlowPressurePager { map: saved, started: started.clone() })));
        manager.gem = Arc::new(crate::lockwatch::TrackedRwLock::new(map));
        let vm = Arc::new(crate::lockwatch::TrackedMutex::new(manager));
        let task = {
            let vm = vm.clone();
            tokio::spawn(async move { VolumeManager::metadata_pressure_unlocked(&vm).await })
        };
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while !started.load(std::sync::atomic::Ordering::Acquire) {
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        }).await.expect("legacy refresh did not page the cold map");
        tokio::time::timeout(std::time::Duration::from_millis(100), vm.lock()).await
            .expect("legacy durability refresh held the volume manager");
        let (_, report) = task.await.unwrap();
        assert_eq!(report.len(), 2);
        assert!(report.iter().all(|row| row.volumes == 0 && !row.stale));
    }

    struct SlowRepairWrites {
        inner: Arc<dyn crate::drive::BlockDevice>,
        slow: Arc<std::sync::atomic::AtomicBool>,
        writing: Arc<std::sync::atomic::AtomicBool>,
        slow_reads: Arc<std::sync::atomic::AtomicBool>,
        reading: Arc<std::sync::atomic::AtomicBool>,
    }

    #[async_trait::async_trait]
    impl crate::drive::BlockDevice for SlowRepairWrites {
        fn id(&self) -> &crate::drive::DeviceId { self.inner.id() }
        fn capacity_bytes(&self) -> u64 { self.inner.capacity_bytes() }
        fn block_size(&self) -> u32 { self.inner.block_size() }
        fn optimal_io_size(&self) -> u32 { self.inner.optimal_io_size() }
        fn device_type(&self) -> crate::drive::DriveType { self.inner.device_type() }
        async fn read(&self, offset: u64, buf: &mut [u8]) -> crate::drive::DriveResult<usize> {
            if self.slow_reads.load(std::sync::atomic::Ordering::Acquire) {
                self.reading.store(true, std::sync::atomic::Ordering::Release);
                tokio::time::sleep(std::time::Duration::from_millis(300)).await;
            }
            self.inner.read(offset, buf).await
        }
        async fn write(&self, offset: u64, buf: &[u8]) -> crate::drive::DriveResult<usize> {
            if self.slow.load(std::sync::atomic::Ordering::Acquire) {
                self.writing.store(true, std::sync::atomic::Ordering::Release);
                tokio::time::sleep(std::time::Duration::from_millis(300)).await;
            }
            self.inner.write(offset, buf).await
        }
        async fn flush(&self) -> crate::drive::DriveResult<()> { self.inner.flush().await }
        async fn discard(&self, offset: u64, len: u64) -> crate::drive::DriveResult<()> {
            self.inner.discard(offset, len).await
        }
    }

    #[tokio::test]
    async fn golden_repair_table_write_does_not_hold_extent_map() {
        use crate::drive::slab::Slab;
        use crate::drive::filedev::FileDevice;
        use crate::placement::topology::StorageTier;
        let dir = tempfile::tempdir().unwrap();
        let file: Arc<dyn crate::drive::BlockDevice> = Arc::new(
            FileDevice::open_with_capacity(dir.path().join("slab.bin").to_str().unwrap(), 64 << 20)
                .await.unwrap(),
        );
        let slow = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let writing = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let slow_reads = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let reading = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let dev: Arc<dyn crate::drive::BlockDevice> = Arc::new(SlowRepairWrites {
            inner: file, slow: slow.clone(), writing: writing.clone(), slow_reads, reading,
        });
        let mut slab = Slab::format(dev, 4096, StorageTier::Hot).await.unwrap();
        let golden = VolumeId::new();
        let other = VolumeId::new();
        let slot = slab.allocate(other, 0).await.unwrap();
        let slab_id = slab.slab_id();
        let mut registry = SlabRegistry::new();
        registry.add(slab);
        let registry = Arc::new(crate::lockwatch::TrackedRwLock::new(registry));
        crate::drive::slab::sync_registered(&registry, slab_id).await.unwrap();
        let mut map = GlobalExtentMap::new();
        map.insert(golden, 0, gem::ExtentLocation::new(slab_id, slot));
        let gem = Arc::new(crate::lockwatch::TrackedRwLock::new(map));
        slow.store(true, std::sync::atomic::Ordering::Release);
        let task = {
            let (gem, registry) = (gem.clone(), registry.clone());
            tokio::spawn(async move {
                VolumeManager::repair_golden_slots(&gem, &registry, golden, &HashSet::from([golden])).await
            })
        };
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while !writing.load(std::sync::atomic::Ordering::Acquire) {
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        }).await.expect("repair did not reach slow table write");
        let read = tokio::time::timeout(std::time::Duration::from_millis(100), gem.read()).await;
        assert!(read.is_ok(), "extent map reader waited for slot-table I/O");
        assert_eq!(task.await.unwrap().unwrap(), (1, 0));
        let reg = registry.read().await;
        assert_eq!(reg.get(&slab_id).unwrap().get_slot(slot).await.unwrap().volume_id, golden);
    }

    #[tokio::test]
    async fn golden_slot_read_does_not_hold_registry() {
        use crate::drive::slab::Slab;
        use crate::drive::filedev::FileDevice;
        use crate::placement::topology::StorageTier;
        let dir = tempfile::tempdir().unwrap();
        let file: Arc<dyn crate::drive::BlockDevice> = Arc::new(
            FileDevice::open_with_capacity(dir.path().join("slab.bin").to_str().unwrap(), 64 << 20)
                .await.unwrap(),
        );
        let slow_reads = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let reading = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let dev: Arc<dyn crate::drive::BlockDevice> = Arc::new(SlowRepairWrites {
            inner: file,
            slow: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            writing: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            slow_reads: slow_reads.clone(),
            reading: reading.clone(),
        });
        let mut slab = Slab::format(dev.clone(), 4096, StorageTier::Hot).await.unwrap();
        let volume = VolumeId::new();
        let slot = slab.allocate(volume, 0).await.unwrap();
        // Reopen with an empty page cache so the snapshot must reach the
        // device rather than answer from the allocation's cached page.
        let slab = Slab::open(dev).await.unwrap();
        let slab_id = slab.slab_id();
        let mut registry = SlabRegistry::new();
        registry.add(slab);
        let registry = Arc::new(crate::lockwatch::TrackedRwLock::new(registry));
        slow_reads.store(true, std::sync::atomic::Ordering::Release);
        let task = {
            let registry = registry.clone();
            tokio::spawn(async move {
                VolumeManager::golden_slot_snapshot(&registry, &[(0, gem::Leg::new(slab_id, slot))]).await
            })
        };
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while !reading.load(std::sync::atomic::Ordering::Acquire) {
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        }).await.expect("snapshot did not reach slow table read");
        let guard = tokio::time::timeout(std::time::Duration::from_millis(100), registry.read()).await
            .expect("registry reader waited for golden slot-table read");
        drop(guard);
        assert_eq!(task.await.unwrap().unwrap()[0].2.as_ref().unwrap().volume_id, volume);
    }

    /// #867: a slab whose table is written all the time (14.27's two
    /// pallets composing at once on forge1) overtakes every off-lock read;
    /// the snapshot falls back to reads with the table's writes held off and
    /// succeeds, with the entry still only in memory taken from there.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn golden_slot_snapshot_survives_table_contention() {
        use crate::drive::slab::Slab;
        use crate::drive::filedev::FileDevice;
        use crate::placement::topology::StorageTier;
        let dir = tempfile::tempdir().unwrap();
        let file: Arc<dyn crate::drive::BlockDevice> = Arc::new(
            FileDevice::open_with_capacity(dir.path().join("slab.bin").to_str().unwrap(), 64 << 20)
                .await.unwrap(),
        );
        let slow_reads = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let reading = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let dev: Arc<dyn crate::drive::BlockDevice> = Arc::new(SlowRepairWrites {
            inner: file,
            slow: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            writing: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            slow_reads: slow_reads.clone(),
            reading,
        });
        let mut slab = Slab::format(dev.clone(), 4096, StorageTier::Hot).await.unwrap();
        let volume = VolumeId::new();
        let on_disk = slab.allocate(volume, 0).await.unwrap();
        slab.sync().await.unwrap();
        drop(slab);
        // Reopened: nothing cached, so every read reaches the slow device.
        let mut slab = Slab::open(dev).await.unwrap();
        let in_memory = slab.allocate(volume, 1).await.unwrap();
        let slab_id = slab.slab_id();
        let mut registry = SlabRegistry::new();
        registry.add(slab);
        let registry = Arc::new(crate::lockwatch::TrackedRwLock::new(registry));
        let table = registry.read().await.get(&slab_id).unwrap().table();
        // The allocation cached the page: every read must reach the device.
        table.forget_cached();
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let writes = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let writer = {
            let (table, stop, writes) = (table.clone(), stop.clone(), writes.clone());
            tokio::spawn(async move {
                while !stop.load(std::sync::atomic::Ordering::Acquire) {
                    table.write(&[]).await.unwrap();
                    writes.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    tokio::time::sleep(std::time::Duration::from_millis(1)).await;
                }
            })
        };
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while writes.load(std::sync::atomic::Ordering::Relaxed) < 3 {
                tokio::time::sleep(std::time::Duration::from_millis(1)).await;
            }
        }).await.expect("the table writer did not start");
        slow_reads.store(true, std::sync::atomic::Ordering::Release);
        let legs = [(0, gem::Leg::new(slab_id, on_disk)), (1, gem::Leg::new(slab_id, in_memory))];
        let started = std::time::Instant::now();
        let snap = tokio::time::timeout(std::time::Duration::from_secs(30),
            VolumeManager::golden_slot_snapshot(&registry, &legs)).await
            .expect("snapshot waited out the contention")
            .expect("contention failed the snapshot");
        // Three off-lock reads of 300 ms, each overtaken, then the held one.
        assert!(started.elapsed() >= std::time::Duration::from_millis(1100),
            "the off-lock reads were not overtaken: {:?}", started.elapsed());
        let held = tokio::time::timeout(std::time::Duration::from_secs(30),
            VolumeManager::golden_slot_snapshot_held(&registry, &legs)).await
            .expect("held read waited out the contention")
            .expect("held read failed");
        stop.store(true, std::sync::atomic::Ordering::Release);
        writer.await.unwrap();
        for snap in [snap, held] {
            assert_eq!(snap.len(), 2);
            for (i, (vext, _, slot, epoch)) in snap.iter().enumerate() {
                let slot = slot.as_ref().expect("a slot for each leg");
                assert_eq!(*vext, i as u64);
                assert_eq!(slot.volume_id, volume);
                assert_eq!(slot.virtual_extent_idx, i as u64);
                assert_eq!(epoch.expect("an epoch for each leg") % 2, 0);
            }
        }
    }

    /// #476: a disk whose records name a slab that is not attached drops
    /// thousands of mappings; that is said once for the slab (with its
    /// volumes), not once an extent, and stale records past a bound only
    /// counted.
    #[test]
    fn mappings_dropped_are_said_once_a_slab() {
        #[derive(Clone, Default)]
        struct Buf(Arc<std::sync::Mutex<Vec<u8>>>);
        impl std::io::Write for Buf {
            fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(b);
                Ok(b.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let buf = Buf::default();
        let w = buf.clone();
        let sub = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::WARN)
            .with_ansi(false)
            .with_writer(move || w.clone())
            .finish();
        let (gone, other) = (SlabId::new(), SlabId::new());
        let mut d = Dropped::default();
        tracing::subscriber::with_default(sub, || {
            for v in 0..40u64 {
                let id = VolumeId::new();
                for e in 0..120u64 {
                    d.missing(id, &format!("vol-{v:02}"), e, gone);
                }
            }
            d.missing(VolumeId::new(), "pod-logs", 7, other);
            for e in 0..(STALE_SAID as u64 + 5) {
                d.stale("busybox", e, other, e, "has been freed");
            }
            d.report();
        });
        assert_eq!(d.missing_extents(), 40 * 120 + 1);
        let text = String::from_utf8(buf.0.lock().unwrap().clone()).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        // 20 stale lines said, one count of the rest, one line per slab.
        assert_eq!(lines.len(), STALE_SAID + 1 + 2, "{text}");
        let g = lines.iter().find(|l| l.contains(&gone.0.to_string())).unwrap();
        assert!(g.contains("4800 extent(s) of 40 volume(s)"), "{g}");
        assert!(g.contains("vol-00 (120)") && g.contains("and 32 more"), "{g}");
        assert!(g.contains("mapping dropped"), "{g}");
        assert!(text.contains("5 more mapping(s) dropped"), "{text}");
    }

    /// #500: an install adopts the data half with the old release's strays
    /// (#369) it deletes right after; their records name an earlier
    /// release's appliance slab, never attached again. What they drop is
    /// theirs, said at INFO and kept out of `lost`; a WARN and `lost` only
    /// for a volume that stays.
    #[test]
    fn what_a_volume_on_its_way_out_drops_is_not_a_loss() {
        #[derive(Clone, Default)]
        struct Buf(Arc<std::sync::Mutex<Vec<u8>>>);
        impl std::io::Write for Buf {
            fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(b);
                Ok(b.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let buf = Buf::default();
        let w = buf.clone();
        let sub = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::INFO)
            .with_ansi(false)
            .with_writer(move || w.clone())
            .finish();
        let old_release = SlabId::new();
        let (cilium, golden, kept) = (VolumeId::new(), VolumeId::new(), VolumeId::new());
        let mut d = Dropped { going: [cilium, golden].into_iter().collect(), ..Default::default() };
        tracing::subscriber::with_default(sub, || {
            for e in 0..16 {
                d.missing(cilium, "cilium", e, old_release);
                d.missing(golden, "cilium.golden", e, old_release);
            }
            d.report();
        });
        let text = String::from_utf8(buf.0.lock().unwrap().clone()).unwrap();
        assert!(!text.contains("WARN"), "{text}");
        assert!(text.contains("INFO") && text.contains("32 extent(s) of 2 volume(s)"), "{text}");
        assert!(text.contains("the old release's") && text.contains("nothing this node keeps"), "{text}");
        let mut lost = HashMap::new();
        d.lost_into(&mut lost);
        assert!(lost.is_empty(), "{lost:?}");

        // A kept volume's drop is a loss: WARN, and in `lost`.
        let buf = Buf::default();
        let w = buf.clone();
        let sub = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::INFO)
            .with_ansi(false)
            .with_writer(move || w.clone())
            .finish();
        tracing::subscriber::with_default(sub, || {
            d.missing(kept, "pod-logs", 3, old_release);
            d.missing(kept, "pod-logs", 4, old_release);
            d.report();
        });
        let text = String::from_utf8(buf.0.lock().unwrap().clone()).unwrap();
        assert!(text.contains("WARN") && text.contains("pod-logs (2)"), "{text}");
        d.lost_into(&mut lost);
        assert_eq!(lost.get(&kept), Some(&("pod-logs".to_string(), 2)));
        assert_eq!(lost.len(), 1);
    }

    /// #358: a persist in progress is listed with its phase and whether its
    /// caller holds the manager, and is gone once it ends.
    #[test]
    fn a_persist_in_progress_is_listed_until_it_ends() {
        let gen = u64::MAX - 7;
        let mark = PersistMark::new(gen, 3, true);
        mark.phase("writing the records");
        let now = persists_in_progress();
        let a = now.iter().find(|a| a.generation == gen).expect("listed");
        assert_eq!(a.phase, "writing the records");
        assert_eq!(a.slabs, 3);
        assert!(a.holds_manager);
        drop(mark);
        assert!(persists_in_progress().iter().all(|a| a.generation != gen));
    }
    use crate::drive::filedev::FileDevice;
    use crate::raid::{RaidArray, RaidLevel};

    /// A laid disk's slabs come first, and nothing is named twice (#118).
    #[test]
    fn local_metadata_slabs_go_first() {
        let (appliance_data, appliance_sys) = (SlabId::new(), SlabId::new());
        let (local_data, local_sys) = (SlabId::new(), SlabId::new());
        let mut mgr = VolumeManager::new(4096);
        mgr.persist_to_slabs(vec![appliance_data, appliance_sys]);
        mgr.keep_metadata_in_first(&[local_data, local_sys, appliance_sys]);
        assert_eq!(
            mgr.metadata_slabs(),
            &[local_data, local_sys, appliance_sys, appliance_data]
        );
    }

    async fn create_test_array() -> (RaidArrayId, Arc<dyn BlockDevice>, Vec<String>) {
        let test_id = uuid::Uuid::new_v4().simple().to_string();
        let dir = std::env::temp_dir().join("stormblock-volmgr-test");
        std::fs::create_dir_all(&dir).unwrap();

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
        let array_id = array.array_id();
        let backing: Arc<dyn BlockDevice> = Arc::new(array);
        (array_id, backing, paths)
    }

    fn cleanup(paths: &[String]) {
        for p in paths {
            let _ = std::fs::remove_file(p);
        }
    }

    #[tokio::test]
    async fn volume_manager_create_and_list() {
        let (array_id, backing, paths) = create_test_array().await;

        let mut mgr = VolumeManager::new(4096);
        mgr.add_backing_device(array_id, backing).await;

        let vol_id = mgr.create_volume("data", 100 * 1024 * 1024, array_id).await.unwrap();
        let list = mgr.list_volumes().await;
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].0, vol_id);
        assert_eq!(list[0].1, "data");
        assert_eq!(list[0].2, 100 * 1024 * 1024);
        assert_eq!(list[0].3, 0); // No data written yet

        cleanup(&paths);
    }

    #[tokio::test]
    async fn volume_manager_write_read_roundtrip() {
        let (array_id, backing, paths) = create_test_array().await;

        let mut mgr = VolumeManager::new(4096);
        mgr.add_backing_device(array_id, backing).await;

        let vol_id = mgr.create_volume("data", 100 * 1024 * 1024, array_id).await.unwrap();
        let vol = mgr.get_volume(&vol_id).unwrap();

        let data = vec![0xDE_u8; 4096];
        vol.write(0, &data).await.unwrap();

        let mut buf = vec![0u8; 4096];
        vol.read(0, &mut buf).await.unwrap();
        assert_eq!(buf, data);

        cleanup(&paths);
    }

    #[tokio::test]
    async fn volume_manager_snapshot_roundtrip() {
        let (array_id, backing, paths) = create_test_array().await;

        let mut mgr = VolumeManager::new(4096);
        mgr.add_backing_device(array_id, backing).await;

        let vol_id = mgr.create_volume("data", 100 * 1024 * 1024, array_id).await.unwrap();
        let vol = mgr.get_volume(&vol_id).unwrap();
        vol.write(0, &vec![0xAA_u8; 4096]).await.unwrap();

        let snap_id = mgr.create_snapshot(vol_id, "snap1").await.unwrap();

        // Write new data to source
        vol.write(0, &vec![0xBB_u8; 4096]).await.unwrap();

        // Source has new data
        let mut src_buf = vec![0u8; 4096];
        vol.read(0, &mut src_buf).await.unwrap();
        assert!(src_buf.iter().all(|&b| b == 0xBB));

        // Snapshot has old data
        let snap = mgr.get_volume(&snap_id).unwrap();
        let mut snap_buf = vec![0u8; 4096];
        snap.read(0, &mut snap_buf).await.unwrap();
        assert!(snap_buf.iter().all(|&b| b == 0xAA));

        cleanup(&paths);
    }

    #[tokio::test]
    async fn volume_manager_delete() {
        let (array_id, backing, paths) = create_test_array().await;

        let mut mgr = VolumeManager::new(4096);
        mgr.add_backing_device(array_id, backing).await;

        let vol_id = mgr.create_volume("to-delete", 50 * 1024 * 1024, array_id).await.unwrap();
        let vol = mgr.get_volume(&vol_id).unwrap();
        vol.write(0, &vec![0xFF_u8; 4096]).await.unwrap();
        drop(vol);

        mgr.delete_volume(vol_id).await.unwrap();
        assert!(mgr.get_volume(&vol_id).is_none());
        assert!(mgr.delete_volume(vol_id).await.is_err());

        cleanup(&paths);
    }

    #[tokio::test]
    async fn volume_manager_resize_grow() {
        let (array_id, backing, paths) = create_test_array().await;

        let mut mgr = VolumeManager::new(4096);
        mgr.add_backing_device(array_id, backing).await;

        let vol_id = mgr.create_volume("resize-grow", 50 * 1024 * 1024, array_id).await.unwrap();
        mgr.resize_volume(vol_id, 100 * 1024 * 1024).await.unwrap();

        let list = mgr.list_volumes().await;
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].2, 100 * 1024 * 1024);

        let vol = mgr.get_volume(&vol_id).unwrap();
        let data = vec![0xCD_u8; 4096];
        vol.write(60 * 1024 * 1024, &data).await.unwrap();

        let mut buf = vec![0u8; 4096];
        vol.read(60 * 1024 * 1024, &mut buf).await.unwrap();
        assert_eq!(buf, data);

        cleanup(&paths);
    }

    #[tokio::test]
    async fn volume_manager_resize_shrink() {
        let (array_id, backing, paths) = create_test_array().await;

        let mut mgr = VolumeManager::new(4096);
        mgr.add_backing_device(array_id, backing).await;

        let vol_id = mgr.create_volume("resize-shrink", 100 * 1024 * 1024, array_id).await.unwrap();
        let vol = mgr.get_volume(&vol_id).unwrap();

        let data_low = vec![0xAA_u8; 4096];
        vol.write(0, &data_low).await.unwrap();
        vol.write(60 * 1024 * 1024, &vec![0xBB_u8; 4096]).await.unwrap();

        let handle = mgr.get_volume_handle(&vol_id).unwrap();
        let extents_before = handle.extent_count().await;
        assert_eq!(extents_before, 2);

        // Shrinking through the ordinary resize path is refused: it frees the
        // extents past the new end, and no filesystem above can follow (#19).
        let refused = mgr.resize_volume(vol_id, 50 * 1024 * 1024).await.unwrap_err();
        assert!(
            matches!(refused, VolumeError::ShrinkRefused { .. }),
            "{refused}"
        );
        assert_eq!(handle.extent_count().await, extents_before, "nothing was freed");

        // Naming it is what makes it happen.
        mgr.shrink_volume(vol_id, 50 * 1024 * 1024).await.unwrap();

        let extents_after = handle.extent_count().await;
        assert_eq!(extents_after, 1);

        let mut buf = vec![0u8; 4096];
        vol.read(0, &mut buf).await.unwrap();
        assert_eq!(buf, data_low);

        cleanup(&paths);
    }

    #[tokio::test]
    async fn volume_manager_resize_zero_rejected() {
        let (array_id, backing, paths) = create_test_array().await;

        let mut mgr = VolumeManager::new(4096);
        mgr.add_backing_device(array_id, backing).await;

        let vol_id = mgr.create_volume("no-zero", 50 * 1024 * 1024, array_id).await.unwrap();
        // Zero is a shrink first and an invalid size second, so that is what
        // comes back through the grow-only door.
        let result = mgr.resize_volume(vol_id, 0).await;
        assert!(matches!(result, Err(VolumeError::ShrinkRefused { .. })), "{result:?}");
        // Through the explicit door it is still rejected, as a size.
        let result = mgr.shrink_volume(vol_id, 0).await;
        assert!(result.is_err());
        assert!(format!("{}", result.unwrap_err()).contains("size must be > 0"));

        cleanup(&paths);
    }

    /// The boot-artifact / reboot path: build a slab + volume in one manager,
    /// reattach the same backing file in a fresh manager via
    /// open_backing_device (no reformat), restore metadata, read data back.
    #[tokio::test]
    async fn open_backing_device_restores_existing_volume() {
        let test_id = uuid::Uuid::new_v4().simple().to_string();
        let dir = std::env::temp_dir().join("stormblock-volmgr-test");
        std::fs::create_dir_all(&dir).unwrap();
        let backing_path = dir.join(format!("{test_id}-reopen.bin"));
        let backing_str = backing_path.to_str().unwrap().to_string();
        let _ = std::fs::remove_file(&backing_path);
        let meta_dir = dir.join(format!("{test_id}-meta"));

        let array_id = RaidArrayId(uuid::Uuid::new_v4());
        let data: Vec<u8> = (0..2 * 1024 * 1024 + 331).map(|i| (i % 249) as u8).collect();

        // Phase 1: create, write, persist metadata.
        let vol_id = {
            let dev = FileDevice::open_with_capacity(&backing_str, 64 * 1024 * 1024)
                .await
                .unwrap();
            let mut mgr = VolumeManager::with_data_dir(4096, meta_dir.clone()).unwrap();
            mgr.add_backing_device(array_id, Arc::new(dev)).await;
            let vol_id = mgr
                .create_volume("reopen-me", data.len() as u64, array_id)
                .await
                .unwrap();
            let vol = mgr.get_volume(&vol_id).unwrap();
            let mut off = 0usize;
            while off < data.len() {
                let n = vol.write(off as u64, &data[off..]).await.unwrap();
                assert!(n > 0);
                off += n;
            }
            vol.flush().await.unwrap();
            mgr.persist().await;
            vol_id
        };

        // Phase 2: fresh manager, attach WITHOUT reformatting, restore, read.
        let dev = FileDevice::open(&backing_str).await.unwrap();
        let mut mgr = VolumeManager::with_data_dir(4096, meta_dir.clone()).unwrap();
        mgr.open_backing_device(array_id, Arc::new(dev))
            .await
            .unwrap();
        mgr.restore().await.unwrap();

        let vol = mgr
            .get_volume(&vol_id)
            .expect("volume restored from metadata");
        let mut got = vec![0u8; data.len()];
        let mut off = 0usize;
        while off < got.len() {
            let end = got.len();
            let n = vol.read(off as u64, &mut got[off..end]).await.unwrap();
            assert!(n > 0);
            off += n;
        }
        assert_eq!(got, data, "restored volume content differs");

        // A manager of another extent size never misreads it: where its
        // records keep one size (format 1) the slab is refused; where they
        // keep each volume's (format 2, #156) the volume is addressed at its
        // own size, checked against the slab it is on.
        let dev = FileDevice::open(&backing_str).await.unwrap();
        let mut wrong = VolumeManager::with_data_dir(8192, meta_dir.clone()).unwrap();
        match wrong.open_backing_device(array_id, Arc::new(dev)).await {
            Err(_) => assert_eq!(crate::drive::slab::default_format(), crate::drive::slab::SLAB_VERSION),
            Ok(()) => {
                wrong.restore().await.unwrap();
                let v = wrong.get_volume_handle(&vol_id).expect("restored");
                assert_eq!(v.extent_size(), 4096);
                let mut again = vec![0u8; data.len()];
                let mut off = 0usize;
                while off < again.len() {
                    let end = again.len();
                    off += v.read(off as u64, &mut again[off..end]).await.unwrap();
                }
                assert_eq!(again, data, "read at its own extent size");
            }
        }

        let _ = std::fs::remove_file(&backing_path);
        let _ = std::fs::remove_dir_all(&meta_dir);
    }

    /// Issue #13: a COW snapshot must survive detach/reattach with its FULL
    /// content intact — including the shared (never-COW'd) extents that only
    /// exist in the persisted extent map, not in slab slot tables. The parent
    /// diverges after the snapshot, so any mapping confusion shows up as the
    /// snapshot reading the parent's new data (or zeros).
    #[tokio::test]
    async fn snapshot_full_content_survives_reattach() {
        let test_id = uuid::Uuid::new_v4().simple().to_string();
        let dir = std::env::temp_dir().join("stormblock-volmgr-test");
        std::fs::create_dir_all(&dir).unwrap();
        let backing_path = dir.join(format!("{test_id}-snap-reattach.bin"));
        let backing_str = backing_path.to_str().unwrap().to_string();
        let _ = std::fs::remove_file(&backing_path);
        let meta_dir = dir.join(format!("{test_id}-snap-meta"));

        let array_id = RaidArrayId(uuid::Uuid::new_v4());
        // Multiple extents, deterministic per-byte pattern.
        let golden: Vec<u8> = (0..3 * 4096 + 777).map(|i| (i % 251) as u8).collect();

        // Phase 1: create parent, write golden, snapshot, diverge parent.
        let (parent_id, snap_id) = {
            let dev = FileDevice::open_with_capacity(&backing_str, 64 * 1024 * 1024)
                .await
                .unwrap();
            let mut mgr = VolumeManager::with_data_dir(4096, meta_dir.clone()).unwrap();
            mgr.add_backing_device(array_id, Arc::new(dev)).await;
            let parent_id = mgr
                .create_volume("golden", golden.len() as u64, array_id)
                .await
                .unwrap();
            let vol = mgr.get_volume(&parent_id).unwrap();
            let mut off = 0;
            while off < golden.len() {
                off += vol.write(off as u64, &golden[off..]).await.unwrap();
            }
            let snap_id = mgr.create_snapshot(parent_id, "snap-cp-01").await.unwrap();

            // Diverge the parent AFTER the snapshot (COW moves the parent to
            // new slots; the snapshot keeps the originals).
            vol.write(0, &vec![0xEE_u8; 4096]).await.unwrap();
            vol.flush().await.unwrap();
            mgr.persist().await;
            (parent_id, snap_id)
        };

        // Phase 2: fresh manager — attach without reformat, restore, verify.
        let dev = FileDevice::open(&backing_str).await.unwrap();
        let mut mgr = VolumeManager::with_data_dir(4096, meta_dir.clone()).unwrap();
        mgr.open_backing_device(array_id, Arc::new(dev)).await.unwrap();
        mgr.restore().await.unwrap();

        let snap = mgr.get_volume(&snap_id).expect("snapshot restored");
        let mut got = vec![0u8; golden.len()];
        let mut off = 0;
        while off < got.len() {
            let end = got.len();
            let n = snap.read(off as u64, &mut got[off..end]).await.unwrap();
            assert!(n > 0);
            off += n;
        }
        assert_eq!(got, golden, "snapshot content diverged after reattach (#13)");

        // Parent kept its post-snapshot write.
        let parent = mgr.get_volume(&parent_id).expect("parent restored");
        let mut head = vec![0u8; 4096];
        parent.read(0, &mut head).await.unwrap();
        assert!(head.iter().all(|&b| b == 0xEE), "parent lost its divergent write");
        // And the rest of the parent still matches golden.
        let mut tail = vec![0u8; golden.len() - 4096];
        let mut off = 0;
        while off < tail.len() {
            let end = tail.len();
            let n = parent.read((4096 + off) as u64, &mut tail[off..end]).await.unwrap();
            assert!(n > 0);
            off += n;
        }
        assert_eq!(tail, golden[4096..], "parent unshared content corrupted");

        let _ = std::fs::remove_file(&backing_path);
        let _ = std::fs::remove_dir_all(&meta_dir);
    }
}

#[cfg(test)]
mod redundancy_tests {
    use super::*;
    use crate::drive::filedev::FileDevice;
    use sha2::Digest as _;

    async fn file_slab(dir: &std::path::Path, tag: &str, slot: u64) -> (Slab, String) {
        let path = dir.join(format!("{tag}.bin"));
        let path_str = path.to_str().unwrap().to_string();
        let _ = std::fs::remove_file(&path);
        let dev = FileDevice::open_with_capacity(&path_str, 8 * 1024 * 1024).await.unwrap();
        (Slab::format(Arc::new(dev), slot, StorageTier::Hot).await.unwrap(), path_str)
    }

    /// A device whose writes below `below` (the slot table) wait while
    /// `hang` is set, as the node-data set's did on forge1 14.11 (#761).
    struct TableHang {
        inner: Arc<dyn crate::drive::BlockDevice>,
        hang: Arc<std::sync::atomic::AtomicBool>,
        hit: Arc<std::sync::atomic::AtomicBool>,
        fail: Arc<std::sync::atomic::AtomicBool>,
        below: std::sync::atomic::AtomicU64,
    }

    #[async_trait::async_trait]
    impl crate::drive::BlockDevice for TableHang {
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
        async fn read(&self, offset: u64, buf: &mut [u8]) -> crate::drive::DriveResult<usize> {
            self.inner.read(offset, buf).await
        }
        async fn write(&self, offset: u64, buf: &[u8]) -> crate::drive::DriveResult<usize> {
            use std::sync::atomic::Ordering::SeqCst;
            if offset < self.below.load(SeqCst) && self.fail.load(SeqCst) {
                return Err(DriveError::Io(std::io::Error::other("injected metadata write failure")));
            }
            if offset < self.below.load(SeqCst) && self.hang.load(SeqCst) {
                self.hit.store(true, SeqCst);
                while self.hang.load(SeqCst) {
                    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                }
            }
            self.inner.write(offset, buf).await
        }
        async fn write_zeroes(&self, offset: u64, len: u64) -> crate::drive::DriveResult<()> {
            self.inner.write_zeroes(offset, len).await
        }
        async fn flush(&self) -> crate::drive::DriveResult<()> {
            self.inner.flush().await
        }
        async fn discard(&self, offset: u64, len: u64) -> crate::drive::DriveResult<()> {
            self.inner.discard(offset, len).await
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn detached_unseal_keeps_manager_free_while_metadata_device_waits() {
        use crate::drive::slab::SlabFormat;
        use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::SeqCst};
        let d = dir();
        let slot = 4096u64;
        let path = d.join("unseal-slab.bin").to_str().unwrap().to_string();
        let file = FileDevice::open_with_capacity(&path, 8 * 1024 * 1024).await.unwrap();
        let (hang, hit) = (Arc::new(AtomicBool::new(false)), Arc::new(AtomicBool::new(false)));
        let dev = Arc::new(TableHang {
            inner: Arc::new(file), hang: hang.clone(), hit: hit.clone(),
            fail: Arc::new(AtomicBool::new(false)),
            below: AtomicU64::new(0),
        });
        let slab = Slab::format_with(dev.clone(), SlabFormat::new(slot, StorageTier::Hot)
            .with_auto_metadata(8 * 1024 * 1024)).await.unwrap();
        dev.below.store(slab.data_offset(), SeqCst);
        let slab_id = slab.slab_id();
        let mut manager = VolumeManager::new(slot);
        manager.add_slab(slab).await;
        manager.persist_to_slab(slab_id);
        let id = manager.create_volume_any("sealed", slot).await.unwrap();
        let handle = manager.get_volume_handle(&id).unwrap();
        handle.write(0, &[1; 4096]).await.unwrap();
        manager.seal_volume(id, None).await.unwrap();
        let vm = Arc::new(crate::lockwatch::TrackedMutex::new(manager));

        hang.store(true, SeqCst);
        let task = {
            let vm = vm.clone();
            tokio::spawn(async move { VolumeManager::unseal_volume_detached(&vm, id).await })
        };
        let start = std::time::Instant::now();
        while !hit.load(SeqCst) {
            assert!(start.elapsed() < std::time::Duration::from_secs(10), "unseal reaches metadata write");
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        assert!(vm.try_lock().is_ok(), "unseal released the volume manager for device I/O");
        let writer = tokio::spawn({
            let handle = handle.clone();
            async move { handle.write(0, &[2; 4096]).await }
        });
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert!(!writer.is_finished(), "write gate remains closed until the record is durable");
        hang.store(false, SeqCst);
        task.await.unwrap().unwrap();
        writer.await.unwrap().unwrap();
        assert!(!handle.is_sealed());
        let _ = std::fs::remove_dir_all(d);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn disk_compose_keeps_manager_free_while_gpt_device_waits() {
        use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::SeqCst};
        let d = dir();
        let slot = 64 * 1024u64;
        let path = d.join("compose-slab.bin").to_str().unwrap().to_string();
        let file = FileDevice::open_with_capacity(&path, 8 * 1024 * 1024).await.unwrap();
        let (hang, hit) = (Arc::new(AtomicBool::new(false)), Arc::new(AtomicBool::new(false)));
        let dev = Arc::new(TableHang {
            inner: Arc::new(file), hang: hang.clone(), hit: hit.clone(),
            fail: Arc::new(AtomicBool::new(false)),
            below: AtomicU64::new(0),
        });
        let slab = Slab::format(dev.clone(), slot, StorageTier::Hot).await.unwrap();
        let mut manager = VolumeManager::new(slot);
        manager.add_slab(slab).await;
        let member = manager.create_volume_any("disk-member", slot).await.unwrap();
        manager.get_volume_handle(&member).unwrap().write(0, &[3; 4096]).await.unwrap();
        let gem = manager.gem.clone();
        let registry = manager.registry.clone();
        let vm = Arc::new(crate::lockwatch::TrackedMutex::new(manager));
        let mut spec = crate::volume::disk::DiskSpec::new("composed-disk");
        spec.partitions.push(crate::volume::disk::DiskPartition::new(member));

        dev.below.store(u64::MAX, SeqCst);
        hang.store(true, SeqCst);
        let task = {
            let vm = vm.clone();
            tokio::spawn(async move { VolumeManager::compose_disk_unlocked(&vm, spec).await })
        };
        let start = std::time::Instant::now();
        while !hit.load(SeqCst) {
            assert!(start.elapsed() < std::time::Duration::from_secs(10), "compose reaches GPT write");
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        assert!(vm.try_lock().is_ok(), "GPT write does not hold the volume manager");
        assert!(gem.try_read().is_ok(), "GPT write does not hold the extent map");
        assert!(registry.try_read().is_ok(), "GPT write does not hold the slab registry");
        assert!(matches!(vm.lock().await.delete_volume(member).await, Err(VolumeError::InUse { .. })),
            "a source cannot be deleted while its map is being composed");
        hang.store(false, SeqCst);
        let report = task.await.unwrap().unwrap();
        assert!(report.gpt_minted);
        let _ = std::fs::remove_dir_all(d);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn disk_compose_writes_share_counts_without_global_guards() {
        use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::SeqCst};
        let d = dir();
        let slot = 64 * 1024u64;
        let path = d.join("compose-shares.bin").to_str().unwrap().to_string();
        let file = FileDevice::open_with_capacity(&path, 8 * 1024 * 1024).await.unwrap();
        let (hang, hit) = (Arc::new(AtomicBool::new(false)), Arc::new(AtomicBool::new(false)));
        let dev = Arc::new(TableHang {
            inner: Arc::new(file), hang: hang.clone(), hit: hit.clone(),
            fail: Arc::new(AtomicBool::new(false)), below: AtomicU64::new(0),
        });
        let slab = Slab::format(dev.clone(), slot, StorageTier::Hot).await.unwrap();
        let slab_id = slab.slab_id();
        dev.below.store(slab.data_offset(), SeqCst);
        let mut manager = VolumeManager::new(slot);
        manager.add_slab(slab).await;
        let member = manager.create_volume_any("member", slot).await.unwrap();
        manager.get_volume_handle(&member).unwrap().write(0, &[3; 4096]).await.unwrap();
        let gem = manager.gem.clone();
        let registry = manager.registry.clone();
        let vm = Arc::new(crate::lockwatch::TrackedMutex::new(manager));
        let spec = |name| {
            let mut s = crate::volume::disk::DiskSpec::new(name);
            s.partitions.push(crate::volume::disk::DiskPartition::new(member));
            s
        };
        VolumeManager::compose_disk_unlocked(&vm, spec("first-disk")).await.unwrap();
        vm.lock().await.persist_to_slab(slab_id);

        hang.store(true, SeqCst);
        let task = {
            let vm = vm.clone();
            let second = spec("second-disk");
            tokio::spawn(async move { VolumeManager::compose_disk_unlocked(&vm, second).await })
        };
        let start = std::time::Instant::now();
        while !hit.load(SeqCst) {
            assert!(start.elapsed() < std::time::Duration::from_secs(10), "composition persists shared slot entries");
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        assert!(vm.try_lock().is_ok(), "slot-table write does not hold the manager");
        assert!(gem.try_read().is_ok(), "slot-table write does not hold the extent map");
        assert!(registry.try_read().is_ok(), "slot-table write does not hold the slab registry");
        hang.store(false, SeqCst);
        let report = task.await.unwrap().unwrap();
        assert!(!report.gpt_minted);
        let _ = std::fs::remove_dir_all(d);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn raw_compose_writes_share_counts_without_manager_or_global_guards() {
        use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::SeqCst};
        let d = dir();
        let slot = 64 * 1024u64;
        let path = d.join("raw-compose-shares.bin").to_str().unwrap().to_string();
        let file = FileDevice::open_with_capacity(&path, 8 * 1024 * 1024).await.unwrap();
        let (hang, hit) = (Arc::new(AtomicBool::new(false)), Arc::new(AtomicBool::new(false)));
        let dev = Arc::new(TableHang {
            inner: Arc::new(file), hang: hang.clone(), hit: hit.clone(),
            fail: Arc::new(AtomicBool::new(false)), below: AtomicU64::new(0),
        });
        let slab = Slab::format(dev.clone(), slot, StorageTier::Hot).await.unwrap();
        dev.below.store(slab.data_offset(), SeqCst);
        let slab_id = slab.slab_id();
        let mut manager = VolumeManager::new(slot);
        manager.add_slab(slab).await;
        let member = manager.create_volume_any("member", slot).await.unwrap();
        manager.get_volume_handle(&member).unwrap().write(0, &[3; 4096]).await.unwrap();
        manager.persist_to_slab(slab_id);
        let gem = manager.gem.clone();
        let registry = manager.registry.clone();
        let vm = Arc::new(crate::lockwatch::TrackedMutex::new(manager));
        hang.store(true, SeqCst);
        let task = {
            let vm = vm.clone();
            tokio::spawn(async move {
                VolumeManager::compose_volume_unlocked(&vm, "raw-compose", None, &[(member, 0)]).await
            })
        };
        let start = std::time::Instant::now();
        while !hit.load(SeqCst) {
            assert!(start.elapsed() < std::time::Duration::from_secs(10), "composition persists shared slots");
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        assert!(vm.try_lock().is_ok(), "slot-table write does not hold the manager");
        assert!(gem.try_read().is_ok(), "slot-table write does not hold the extent map");
        assert!(registry.try_read().is_ok(), "slot-table write does not hold the registry");
        hang.store(false, SeqCst);
        task.await.unwrap().unwrap();
        let _ = std::fs::remove_dir_all(d);
    }

    /// #761 (forge1 14.11): a container root's delete waited 7+ minutes on
    /// its slot-table write to the node-data set, whose server was stuck,
    /// holding the extent map and the slab registry; every volume's I/O
    /// waited on them and the apiserver never listened. Now the write is
    /// made with neither held: while it waits, both are free and another
    /// volume reads and writes; the deleted volume's slots are not reused
    /// until it is written, and are free once it is.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_delete_waits_on_its_table_write_with_the_extent_map_and_registry_free() {
        use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::SeqCst};
        let d = dir();
        let slot = 4096u64;
        let path = d.join("node-data.bin").to_str().unwrap().to_string();
        let file = FileDevice::open_with_capacity(&path, 8 * 1024 * 1024).await.unwrap();
        let (hang, hit) = (Arc::new(AtomicBool::new(false)), Arc::new(AtomicBool::new(false)));
        let dev = Arc::new(TableHang { inner: Arc::new(file), hang: hang.clone(), hit: hit.clone(),
            fail: Arc::new(AtomicBool::new(false)), below: AtomicU64::new(0) });
        let slab = Slab::format(dev.clone(), slot, StorageTier::Hot).await.unwrap();
        dev.below.store(slab.data_offset(), SeqCst);
        let slab_id = slab.slab_id();
        let mut mgr = VolumeManager::new(slot);
        mgr.add_slab(slab).await;
        let root = mgr.create_volume_any("ctr-root", 8 * slot).await.unwrap();
        let etcd = mgr.create_volume_any("fastetcd-data", 4 * slot).await.unwrap();
        for (v, n, b) in [(root, 8u64, 0x11u8), (etcd, 4, 0x22)] {
            let h = mgr.get_volume(&v).unwrap();
            h.write(0, &vec![b; (n * slot) as usize]).await.unwrap();
            h.flush().await.unwrap();
        }
        let (gem, reg) = (mgr.gem.clone(), mgr.registry.clone());
        let etcd_dev = mgr.get_volume(&etcd).unwrap();
        let free_before = reg.read().await.get(&slab_id).unwrap().free_slots();
        let vm = Arc::new(crate::lockwatch::TrackedMutex::new(mgr));

        hang.store(true, SeqCst);
        let del = {
            let vm = vm.clone();
            tokio::spawn(async move { vm.lock().await.delete_volume(root).await })
        };
        let t0 = std::time::Instant::now();
        while !hit.load(SeqCst) {
            assert!(t0.elapsed() < std::time::Duration::from_secs(10), "the delete reaches its table write");
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        assert!(!del.is_finished(), "the delete is waiting on its table write");
        let quick = std::time::Duration::from_secs(2);
        drop(tokio::time::timeout(quick, gem.read()).await.expect("the extent map is not held by the delete"));
        let free_now = {
            let r = tokio::time::timeout(quick, reg.read()).await.expect("the slab registry is not held by the delete");
            r.get(&slab_id).unwrap().free_slots()
        };
        assert_eq!(free_now, free_before, "the deleted volume's slots are not reusable before their entries are written");
        // fastetcd-data's I/O goes on.
        tokio::time::timeout(quick, async {
            etcd_dev.write(slot, &vec![0x33u8; slot as usize]).await.unwrap();
            let mut buf = vec![0u8; slot as usize];
            etcd_dev.read(slot, &mut buf).await.unwrap();
            assert!(buf.iter().all(|b| *b == 0x33));
        })
        .await
        .expect("another volume's I/O is answered while the delete waits");

        hang.store(false, SeqCst);
        del.await.unwrap().unwrap();
        let free_after = reg.read().await.get(&slab_id).unwrap().free_slots();
        assert_eq!(free_after, free_before + 8, "the root's 8 slots are let go once written");
        let r = reg.read().await;
        let s = r.get(&slab_id).unwrap();
        let owned_by_root = {
            let mut n = 0;
            for i in 0..s.total_slots() {
                if s.owner(i).await.map(|o| o.0) == Some(root) {
                    n += 1;
                }
            }
            n
        };
        assert_eq!(owned_by_root, 0, "the table names no slot as the deleted root's");
        let _ = std::fs::remove_dir_all(&d);
    }

    fn dir() -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("stormblock-vm-redundancy-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[tokio::test]
    async fn seal_drains_writes_and_refuses_a_write_queued_behind_it() {
        let d = dir();
        let slot = 4096;
        let mut mgr = VolumeManager::with_data_dir(slot, d.join("meta")).unwrap();
        let (slab, _) = file_slab(&d, "seal", slot).await;
        mgr.add_slab(slab).await;
        let id = mgr.create_volume_any("golden", slot).await.unwrap();
        let handle = mgr.get_volume_handle(&id).unwrap();
        handle.write(0, &[1; 4096]).await.unwrap();
        handle.flush().await.unwrap();
        let held = handle.hold_writes().await;
        let mgr = Arc::new(tokio::sync::Mutex::new(mgr));
        let sealing = {
            let mgr = mgr.clone();
            tokio::spawn(async move { mgr.lock().await.seal_volume(id, None).await })
        };
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert!(!sealing.is_finished(), "seal must wait for a write already in flight");
        let writing = {
            let handle = handle.clone();
            tokio::spawn(async move { handle.write(0, &[7; 4096]).await })
        };
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        drop(held);
        sealing.await.unwrap().unwrap();
        assert!(writing.await.unwrap().is_err(), "a queued write must recheck the seal after the gate");
        let mut actual = [0u8; 4096];
        handle.read(0, &mut actual).await.unwrap();
        assert_eq!(actual, [1; 4096]);
        let _ = std::fs::remove_dir_all(d);
    }

    #[tokio::test]
    async fn integrity_read_bypasses_a_sealed_slots_cached_bytes() {
        let d = dir();
        let slot = 4096;
        let mut mgr = VolumeManager::with_data_dir(slot, d.join("meta")).unwrap();
        let (slab, _) = file_slab(&d, "digest", slot).await;
        mgr.add_slab(slab).await;
        let id = mgr.create_volume_any("golden", slot).await.unwrap();
        let handle = mgr.get_volume_handle(&id).unwrap();
        handle.write(0, &[1; 4096]).await.unwrap();
        handle.flush().await.unwrap();
        mgr.seal_volume(id, None).await.unwrap();

        crate::volume::read_cache::global().configure(1 << 20);
        let mut cached = [0u8; 4096];
        handle.read(0, &mut cached).await.unwrap();
        assert_eq!(cached, [1; 4096]);

        // Model a changed physical leg without passing through this volume's
        // write path. An ordinary sealed read may still see its slot cache;
        // a verification read must see the leg's current bytes.
        let leg = mgr.gem().read().await.lookup(id, 0).unwrap().primary();
        let (device, at) = mgr.registry().read().await.get(&leg.slab_id).unwrap()
            .slot_device_and_offset(leg.slot_idx, 0).unwrap();
        device.write(at, &[2; 4096]).await.unwrap();
        device.flush().await.unwrap();
        handle.read(0, &mut cached).await.unwrap();
        assert_eq!(cached, [1; 4096], "ordinary reads still use the prior slot cache");
        let mut fresh = [0u8; 4096];
        handle.read_uncached(0, &mut fresh).await.unwrap();
        assert_eq!(fresh, [2; 4096]);
        assert_eq!(crate::mgmt::goldens::digest_first(handle.clone(), slot).await.unwrap(),
            hex::encode(sha2::Sha256::digest([2; 4096])));
        let mut seal_hash = sha2::Sha256::new();
        seal_hash.update(crate::volume::digest::SCHEME.as_bytes());
        seal_hash.update(b"\n");
        seal_hash.update(0u64.to_le_bytes());
        seal_hash.update([2; 4096]);
        let expected_seal: [u8; 32] = seal_hash.finalize().into();
        assert_eq!(crate::volume::digest::compute_at_boot(&mgr, id).await.unwrap().sha256,
            expected_seal);
        crate::volume::read_cache::global().configure(0);
        let _ = std::fs::remove_dir_all(d);
    }

    /// Model a backing device with a stale read cache below the slab.
    struct CachedLeg {
        inner: Arc<dyn BlockDevice>,
        stale_at: std::sync::atomic::AtomicU64,
    }

    #[async_trait::async_trait]
    impl BlockDevice for CachedLeg {
        fn id(&self) -> &crate::drive::DeviceId { self.inner.id() }
        fn capacity_bytes(&self) -> u64 { self.inner.capacity_bytes() }
        fn block_size(&self) -> u32 { self.inner.block_size() }
        fn optimal_io_size(&self) -> u32 { self.inner.optimal_io_size() }
        fn device_type(&self) -> crate::drive::DriveType { self.inner.device_type() }
        async fn read(&self, offset: u64, buf: &mut [u8]) -> crate::drive::DriveResult<usize> {
            if offset == self.stale_at.load(std::sync::atomic::Ordering::SeqCst) && buf.len() == 4096 {
                buf.fill(1);
                Ok(buf.len())
            } else {
                self.inner.read(offset, buf).await
            }
        }
        async fn read_uncached(&self, offset: u64, buf: &mut [u8]) -> crate::drive::DriveResult<usize> {
            self.inner.read_uncached(offset, buf).await
        }
        async fn write(&self, offset: u64, buf: &[u8]) -> crate::drive::DriveResult<usize> { self.inner.write(offset, buf).await }
        async fn flush(&self) -> crate::drive::DriveResult<()> { self.inner.flush().await }
        async fn discard(&self, offset: u64, len: u64) -> crate::drive::DriveResult<()> { self.inner.discard(offset, len).await }
        async fn write_zeroes(&self, offset: u64, len: u64) -> crate::drive::DriveResult<()> { self.inner.write_zeroes(offset, len).await }
    }

    #[tokio::test]
    async fn integrity_read_bypasses_the_underlying_devices_cache() {
        let d = dir();
        let slot = 4096;
        let mut mgr = VolumeManager::with_data_dir(slot, d.join("meta")).unwrap();
        let path = d.join("cached-leg.bin");
        let inner: Arc<dyn BlockDevice> = Arc::new(FileDevice::open_with_capacity(path.to_str().unwrap(), 8 * 1024 * 1024).await.unwrap());
        let cached = Arc::new(CachedLeg { inner: inner.clone(), stale_at: std::sync::atomic::AtomicU64::new(u64::MAX) });
        let slab = Slab::format(cached.clone(), slot, StorageTier::Hot).await.unwrap();
        mgr.add_slab(slab).await;
        let id = mgr.create_volume_any("golden", slot).await.unwrap();
        let handle = mgr.get_volume_handle(&id).unwrap();
        handle.write(0, &[1; 4096]).await.unwrap();
        mgr.seal_volume(id, None).await.unwrap();

        let leg = mgr.gem().read().await.lookup(id, 0).unwrap().primary();
        let at = mgr.registry().read().await.get(&leg.slab_id).unwrap()
            .slot_device_and_offset(leg.slot_idx, 0).unwrap().1;
        inner.write(at, &[2; 4096]).await.unwrap();
        inner.flush().await.unwrap();
        cached.stale_at.store(at, std::sync::atomic::Ordering::SeqCst);
        let mut bytes = [0u8; 4096];
        handle.read_uncached(0, &mut bytes).await.unwrap();
        assert_eq!(bytes, [2; 4096]);
        assert_eq!(crate::mgmt::goldens::digest_first(handle, slot).await.unwrap(),
            hex::encode(sha2::Sha256::digest([2; 4096])));
        let _ = std::fs::remove_dir_all(d);
    }

    #[tokio::test]
    async fn mirror_rebuild_waits_for_the_seal_gate() {
        let d = dir();
        let slot = 4096;
        let mut mgr = VolumeManager::with_data_dir(slot, d.join("meta")).unwrap();
        let (source, _) = file_slab(&d, "source", slot).await;
        mgr.add_slab(source).await;
        let id = mgr.create_volume_any("mirror", slot).await.unwrap();
        mgr.get_volume(&id).unwrap().write(0, &[7; 4096]).await.unwrap();
        let (target, _) = file_slab(&d, "target", slot).await;
        mgr.add_slab(target).await;
        mgr.set_redundancy(id, RedundancyPolicy::mirror(2)).await.unwrap();
        let handle = mgr.get_volume_handle(&id).unwrap();
        let seal = handle.hold_seal_writes().await;
        let rebuild = tokio::spawn({
            let handle = handle.clone();
            async move { handle.resync_with(&crate::volume::thin::ResyncOptions::default()).await }
        });
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert_eq!(mgr.gem().read().await.lookup(id, 0).unwrap().leg_count(), 1);
        assert!(!rebuild.is_finished(), "rebuild must wait until seal publishes its record");
        drop(seal);
        let report = rebuild.await.unwrap();
        assert_eq!(report.legs_added, 1, "{report:?}");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[tokio::test]
    async fn sealed_mirror_rebuild_copies_current_device_bytes() {
        let d = dir();
        let slot = 4096;
        let mut mgr = VolumeManager::with_data_dir(slot, d.join("meta")).unwrap();
        let path = d.join("cached-source.bin");
        let inner: Arc<dyn BlockDevice> = Arc::new(
            FileDevice::open_with_capacity(path.to_str().unwrap(), 8 * 1024 * 1024).await.unwrap(),
        );
        let cached = Arc::new(CachedLeg {
            inner: inner.clone(),
            stale_at: std::sync::atomic::AtomicU64::new(u64::MAX),
        });
        mgr.add_slab(Slab::format(cached.clone(), slot, StorageTier::Hot).await.unwrap()).await;
        let id = mgr.create_volume_any("sealed", slot).await.unwrap();
        mgr.get_volume(&id).unwrap().write(0, &[1; 4096]).await.unwrap();
        mgr.seal_volume(id, None).await.unwrap();
        let source = mgr.gem().read().await.lookup(id, 0).unwrap().primary();
        let at = mgr.registry().read().await.get(&source.slab_id).unwrap()
            .slot_device_and_offset(source.slot_idx, 0).unwrap().1;
        inner.write(at, &[2; 4096]).await.unwrap();
        inner.flush().await.unwrap();
        cached.stale_at.store(at, std::sync::atomic::Ordering::SeqCst);

        let (target, _) = file_slab(&d, "rebuild-target", slot).await;
        mgr.add_slab(target).await;
        mgr.set_redundancy(id, RedundancyPolicy::mirror(2)).await.unwrap();
        let report = mgr.resync_volume(id, false).await.unwrap();
        assert_eq!(report.legs_added, 1, "{report:?}");
        let new = mgr.gem().read().await.lookup(id, 0).unwrap().legs()
            .find(|leg| *leg != source).unwrap();
        let reg = mgr.registry().read().await;
        let mut copied = [0u8; 4096];
        reg.get(&new.slab_id).unwrap().read_slot(new.slot_idx, 0, &mut copied).await.unwrap();
        assert_eq!(copied, [2; 4096], "rebuild must copy the current physical bytes");
        drop(reg);
        let scrubbed = mgr.get_volume_handle(&id).unwrap().scrub(
            &crate::volume::thin::scrub::ScrubOptions::default(), || false, |_, _| {},
        ).await;
        assert_eq!(scrubbed.mirror_mismatches, 0, "scrub must compare current physical bytes");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[tokio::test]
    async fn clone_rebuild_copies_current_bytes_for_its_sealed_parent() {
        let d = dir();
        let slot = 4096;
        let mut mgr = VolumeManager::with_data_dir(slot, d.join("meta")).unwrap();
        let path = d.join("shared-source.bin");
        let inner: Arc<dyn BlockDevice> = Arc::new(
            FileDevice::open_with_capacity(path.to_str().unwrap(), 8 * 1024 * 1024).await.unwrap(),
        );
        let cached = Arc::new(CachedLeg {
            inner: inner.clone(),
            stale_at: std::sync::atomic::AtomicU64::new(u64::MAX),
        });
        mgr.add_slab(Slab::format(cached.clone(), slot, StorageTier::Hot).await.unwrap()).await;
        let parent = mgr.create_volume_any("sealed-parent", slot).await.unwrap();
        mgr.get_volume(&parent).unwrap().write(0, &[1; 4096]).await.unwrap();
        mgr.seal_volume(parent, None).await.unwrap();
        let clone = mgr.create_snapshot(parent, "writable-clone").await.unwrap();
        let source = mgr.gem().read().await.lookup(parent, 0).unwrap().primary();
        let at = mgr.registry().read().await.get(&source.slab_id).unwrap()
            .slot_device_and_offset(source.slot_idx, 0).unwrap().1;
        inner.write(at, &[2; 4096]).await.unwrap();
        inner.flush().await.unwrap();
        cached.stale_at.store(at, std::sync::atomic::Ordering::SeqCst);

        let (target, _) = file_slab(&d, "shared-target", slot).await;
        mgr.add_slab(target).await;
        mgr.set_redundancy(clone, RedundancyPolicy::mirror(2)).await.unwrap();
        let report = mgr.resync_volume(clone, false).await.unwrap();
        assert_eq!(report.legs_added, 1, "{report:?}");
        let parent_legs = mgr.gem().read().await.lookup(parent, 0).unwrap();
        let clone_legs = mgr.gem().read().await.lookup(clone, 0).unwrap();
        let new = clone_legs.legs().find(|leg| *leg != source).unwrap();
        assert!(parent_legs.legs().any(|leg| leg == new), "shared rebuild reaches sealed parent");
        let reg = mgr.registry().read().await;
        let mut copied = [0u8; 4096];
        reg.get(&new.slab_id).unwrap().read_slot(new.slot_idx, 0, &mut copied).await.unwrap();
        assert_eq!(copied, [2; 4096], "sealed parent's replacement must use current bytes");
        drop(reg);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[tokio::test]
    async fn sealed_parity_rebuild_hashes_current_member_bytes() {
        let d = dir();
        let slot = 4096;
        let mut mgr = VolumeManager::with_data_dir(slot, d.join("meta")).unwrap();
        let mut devices = HashMap::new();
        for name in ["a", "b", "c", "d"] {
            let path = d.join(format!("{name}.bin"));
            let inner: Arc<dyn BlockDevice> = Arc::new(
                FileDevice::open_with_capacity(path.to_str().unwrap(), 8 * 1024 * 1024).await.unwrap(),
            );
            let cached = Arc::new(CachedLeg {
                inner: inner.clone(),
                stale_at: std::sync::atomic::AtomicU64::new(u64::MAX),
            });
            let slab = Slab::format(cached.clone(), slot, StorageTier::Hot).await.unwrap();
            devices.insert(slab.slab_id(), (inner, cached));
            mgr.add_slab(slab).await;
        }
        let id = mgr.create_volume_with(
            "sealed-parity", slot * 2,
            CreateOptions::redundant(RedundancyPolicy::parity(2, 1)),
        ).await.unwrap();
        let handle = mgr.get_volume_handle(&id).unwrap();
        handle.write(0, &[1; 4096]).await.unwrap();
        handle.write(slot, &[2; 4096]).await.unwrap();
        handle.flush().await.unwrap();
        mgr.seal_volume(id, None).await.unwrap();
        let (data, lost) = {
            let gem = mgr.gem().read().await;
            (gem.lookup(id, 0).unwrap().primary(), gem.lookup_parity(id, 0).unwrap().legs[0])
        };
        let at = mgr.registry().read().await.get(&data.slab_id).unwrap()
            .slot_device_and_offset(data.slot_idx, 0).unwrap().1;
        let (inner, cached) = devices.get(&data.slab_id).unwrap();
        inner.write(at, &[4; 4096]).await.unwrap();
        inner.flush().await.unwrap();
        cached.stale_at.store(at, std::sync::atomic::Ordering::SeqCst);
        let scrubbed = handle.scrub(
            &crate::volume::thin::scrub::ScrubOptions::default(), || false, |_, _| {},
        ).await;
        assert_eq!(scrubbed.parity_mismatches, 1, "scrub must see current physical data");
        mgr.distrust_slab(lost.slab_id).await;

        let report = mgr.resync_volume(id, false).await.unwrap();
        assert_eq!(report.unrecoverable, 0, "{report:?}");
        let rebuilt = mgr.gem().read().await.lookup_parity(id, 0).unwrap().legs[0];
        assert_ne!(rebuilt, lost);
        let reg = mgr.registry().read().await;
        let mut parity = [0u8; 4096];
        reg.get(&rebuilt.slab_id).unwrap().read_slot(rebuilt.slot_idx, 0, &mut parity).await.unwrap();
        assert_eq!(parity, [4 ^ 2; 4096], "parity must use the current source bytes");
        drop(reg);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[tokio::test]
    async fn clone_dirty_parity_repair_does_not_rewrite_sealed_parents_leg() {
        let d = dir();
        let slot = 4096;
        let mut mgr = VolumeManager::with_data_dir(slot, d.join("meta")).unwrap();
        for name in ["parity-a", "parity-b", "parity-c", "parity-d"] {
            let (slab, _) = file_slab(&d, name, slot).await;
            mgr.add_slab(slab).await;
        }
        let parent = mgr.create_volume_with(
            "sealed-parity-parent", slot * 2,
            CreateOptions::redundant(RedundancyPolicy::parity(2, 1)),
        ).await.unwrap();
        let parent_dev = mgr.get_volume(&parent).unwrap();
        parent_dev.write(0, &[1; 4096]).await.unwrap();
        parent_dev.write(slot, &[2; 4096]).await.unwrap();
        parent_dev.flush().await.unwrap();
        mgr.seal_volume(parent, None).await.unwrap();
        let clone = mgr.create_snapshot(parent, "parity-clone").await.unwrap();
        let old = mgr.gem().read().await.lookup_parity(parent, 0).unwrap().legs[0];
        let source = mgr.gem().read().await.lookup(parent, 0).unwrap().primary();
        let (device, at) = mgr.registry().read().await.get(&source.slab_id).unwrap()
            .slot_device_and_offset(source.slot_idx, 0).unwrap();
        device.write(at, &[4; 4096]).await.unwrap();
        device.flush().await.unwrap();

        let report = mgr.get_volume_handle(&clone).unwrap().verify_stripes(&[0]).await;
        assert_eq!(report.parity_verified, 1, "{report:?}");
        let parent_leg = mgr.gem().read().await.lookup_parity(parent, 0).unwrap().legs[0];
        let clone_leg = mgr.gem().read().await.lookup_parity(clone, 0).unwrap().legs[0];
        assert_eq!(parent_leg, old);
        assert_ne!(clone_leg, old);
        let reg = mgr.registry().read().await;
        let mut parent_parity = [0u8; 4096];
        let mut clone_parity = [0u8; 4096];
        reg.get(&old.slab_id).unwrap().read_slot(old.slot_idx, 0, &mut parent_parity).await.unwrap();
        reg.get(&clone_leg.slab_id).unwrap().read_slot(clone_leg.slot_idx, 0, &mut clone_parity).await.unwrap();
        assert_eq!(parent_parity, [1 ^ 2; 4096]);
        assert_eq!(clone_parity, [4 ^ 2; 4096]);
        drop(reg);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[tokio::test]
    async fn failed_seal_persist_keeps_the_volume_write_protected() {
        let d = dir();
        let slot = 4096;
        let metadata = d.join("meta");
        let mut mgr = VolumeManager::with_data_dir(slot, metadata.clone()).unwrap();
        let (slab, _) = file_slab(&d, "seal", slot).await;
        mgr.add_slab(slab).await;
        let id = mgr.create_volume_any("golden", slot).await.unwrap();
        let handle = mgr.get_volume_handle(&id).unwrap();
        handle.write(0, &[1; 4096]).await.unwrap();

        // Another metadata sink may already have accepted the sealed record
        // when one fails. The live handle must not allow a write after that.
        let saved = d.join("meta-saved");
        std::fs::rename(&metadata, &saved).unwrap();
        std::fs::write(&metadata, b"blocked").unwrap();
        assert!(mgr.seal_volume(id, None).await.is_err());
        assert!(handle.is_sealed());
        assert!(handle.write(0, &[2; 4096]).await.is_err());

        std::fs::remove_file(&metadata).unwrap();
        std::fs::rename(&saved, &metadata).unwrap();
        mgr.seal_volume(id, None).await.unwrap();
        let record = VolumeManager::load_data_dir(&metadata).await.unwrap().unwrap();
        assert!(record.volumes.iter().find(|v| v.id == id).unwrap().sealed);
        let _ = std::fs::remove_dir_all(d);
    }

    #[tokio::test]
    async fn failed_unseal_persist_keeps_the_volume_write_protected() {
        let d = dir();
        let slot = 4096;
        let metadata = d.join("meta");
        let mut mgr = VolumeManager::with_data_dir(slot, metadata.clone()).unwrap();
        let (slab, _) = file_slab(&d, "unseal", slot).await;
        mgr.add_slab(slab).await;
        let id = mgr.create_volume_any("golden", slot).await.unwrap();
        let handle = mgr.get_volume_handle(&id).unwrap();
        handle.write(0, &[1; 4096]).await.unwrap();
        mgr.seal_volume(id, None).await.unwrap();
        let digest = crate::volume::metadata::SealDigest::new([7; 32]);
        mgr.set_seal_digest(id, Some(digest));
        mgr.write_records_now().await.unwrap();

        // A failed metadata write must not open an in-memory write window:
        // on restart the last good record can still say this is sealed.
        let saved = d.join("meta-saved");
        std::fs::rename(&metadata, &saved).unwrap();
        std::fs::write(&metadata, b"blocked").unwrap();
        assert!(mgr.unseal_volume(id).await.is_err());
        assert!(handle.is_sealed());
        assert_eq!(mgr.seal_digest(&id), Some(digest));
        assert!(handle.write(0, &[2; 4096]).await.is_err());

        std::fs::remove_file(&metadata).unwrap();
        std::fs::rename(&saved, &metadata).unwrap();
        mgr.unseal_volume(id).await.unwrap();
        let record = VolumeManager::load_data_dir(&metadata).await.unwrap().unwrap();
        let unsealed = record.volumes.iter().find(|v| v.id == id).unwrap();
        assert!(!unsealed.sealed);
        assert!(unsealed.digest.is_none());
        handle.write(0, &[2; 4096]).await.unwrap();
        let _ = std::fs::remove_dir_all(d);
    }

    #[tokio::test]
    async fn detached_unseal_restores_digest_and_write_protection_after_failed_record() {
        let d = dir();
        let metadata = d.join("meta");
        let mut mgr = VolumeManager::with_data_dir(4096, metadata.clone()).unwrap();
        let (slab, _) = file_slab(&d, "detached-unseal", 4096).await;
        mgr.add_slab(slab).await;
        let id = mgr.create_volume_any("golden", 4096).await.unwrap();
        let handle = mgr.get_volume_handle(&id).unwrap();
        handle.write(0, &[1; 4096]).await.unwrap();
        mgr.seal_volume(id, None).await.unwrap();
        let digest = crate::volume::metadata::SealDigest::new([7; 32]);
        mgr.set_seal_digest(id, Some(digest));
        mgr.write_records_now().await.unwrap();
        let vm = crate::lockwatch::TrackedMutex::new(mgr);

        let saved = d.join("meta-saved");
        std::fs::rename(&metadata, &saved).unwrap();
        std::fs::write(&metadata, b"blocked").unwrap();
        assert!(VolumeManager::unseal_volume_detached(&vm, id).await.is_err());
        assert!(handle.is_sealed());
        assert_eq!(vm.lock().await.seal_digest(&id), Some(digest));
        assert!(handle.write(0, &[2; 4096]).await.is_err());

        std::fs::remove_file(&metadata).unwrap();
        std::fs::rename(&saved, &metadata).unwrap();
        VolumeManager::unseal_volume_detached(&vm, id).await.unwrap();
        let record = VolumeManager::load_data_dir(&metadata).await.unwrap().unwrap();
        let unsealed = record.volumes.iter().find(|v| v.id == id).unwrap();
        assert!(!unsealed.sealed);
        assert!(unsealed.digest.is_none());
        handle.write(0, &[2; 4096]).await.unwrap();
        let _ = std::fs::remove_dir_all(d);
    }

    /// #672: a blade's SSD as a `fast` slab beside the HDD's hot one. A
    /// volume that does not name `fast` never lands there, not even with
    /// the hot slab full (it is out of room, not spilled); one that names
    /// it does, and so does a clone of a hot volume that names it, while
    /// what the clone shares stays on the hot slab. The tier is kept across
    /// a restart, and the fast slab is no domain a mirror may count.
    #[tokio::test]
    async fn nothing_lands_on_a_fast_slab_unasked() {
        let d = dir();
        let meta = d.join("meta");
        let slot = 4096u64;
        let (hot, fast, path_h, path_f, plain, fastvol, clone) = {
            let mut mgr = VolumeManager::with_data_dir(slot, meta.clone()).unwrap();
            let (h, ph) = file_slab(&d, "hdd", slot).await;
            let pf = d.join("ssd.bin").to_str().unwrap().to_string();
            let fdev = FileDevice::open_with_capacity(&pf, 8 * 1024 * 1024).await.unwrap();
            let f = Slab::format(Arc::new(fdev), slot, StorageTier::Fast).await.unwrap();
            let (hot, fast) = (h.slab_id(), f.slab_id());
            mgr.add_slab(h).await;
            mgr.add_slab(f).await;
            assert_eq!(mgr.registry().read().await.distinct_domains_with_space("drive"), 1, "the fast slab is no domain to promise on");
            assert!(
                mgr.create_volume_with("m", 1 << 20, CreateOptions::redundant(RedundancyPolicy::parse("mirror:2").unwrap())).await.is_err(),
                "a mirror is not promised across the fast slab"
            );

            let plain = mgr.create_volume_any("plain", 1 << 20).await.unwrap();
            let fastvol = mgr
                .create_volume_with("fast", 1 << 20, CreateOptions { placement: PlacementPolicy::preferring(StorageTier::Fast), ..Default::default() })
                .await
                .unwrap();
            let pv = mgr.get_volume(&plain).unwrap();
            for i in 0..8u64 {
                pv.write(i * slot, &[1u8; 4096]).await.unwrap();
            }
            mgr.get_volume(&fastvol).unwrap().write(0, &[2u8; 4096]).await.unwrap();
            mgr.seal_volume(plain, None).await.unwrap();
            let clone = mgr
                .create_snapshot_deferred_preread_on(plain, "fast-clone", None, Some(StorageTier::Fast))
                .await
                .unwrap();
            assert_eq!(mgr.get_volume_handle(&clone).unwrap().preferred_tier(), StorageTier::Fast);
            mgr.get_volume(&clone).unwrap().write(0, &[3u8; 4096]).await.unwrap();
            mgr.get_volume(&clone).unwrap().write(100 * slot, &[4u8; 4096]).await.unwrap();
            {
                let gem = mgr.gem().read().await;
                assert!(gem.get_volume_map(&plain).unwrap().all_legs().all(|l| l.slab_id == hot), "a plain volume reached the fast slab");
                assert!(gem.get_volume_map(&fastvol).unwrap().all_legs().all(|l| l.slab_id == fast), "a fast volume missed it");
                let m = gem.get_volume_map(&clone).unwrap();
                let legs: Vec<_> = m.all_legs().map(|l| l.slab_id).collect();
                assert!(legs.contains(&fast), "the fast clone's writes went elsewhere: {legs:?}");
                assert!(legs.contains(&hot), "what the clone shares stays where it is: {legs:?}");
            }

            // The hot slab filled: a plain volume is out of room, never on the SSD.
            let filler = mgr.create_volume_any("filler", 16 << 20).await.unwrap();
            let fv = mgr.get_volume(&filler).unwrap();
            let mut i = 0u64;
            while fv.write(i * slot, &[5u8; 4096]).await.is_ok() {
                i += 1;
                assert!(i < 4096, "the hot slab never filled");
            }
            {
                let gem = mgr.gem().read().await;
                assert!(gem.get_volume_map(&filler).unwrap().all_legs().all(|l| l.slab_id == hot), "a full hot slab spilled onto the fast one");
            }
            mgr.persist().await;
            (hot, fast, ph, pf, plain, fastvol, clone)
        };
        let _ = (hot, fast);
        let mut mgr = VolumeManager::with_data_dir(slot, meta.clone()).unwrap();
        for p in [&path_h, &path_f] {
            let dev = FileDevice::open(p).await.unwrap();
            mgr.add_slab(Slab::open(Arc::new(dev)).await.unwrap()).await;
        }
        mgr.restore().await.unwrap();
        for (id, tier) in [(plain, StorageTier::Hot), (fastvol, StorageTier::Fast), (clone, StorageTier::Fast)] {
            assert_eq!(mgr.get_volume_handle(&id).unwrap().preferred_tier(), tier, "{id} after a restart");
        }
        assert_eq!(mgr.registry().read().await.get(&fast).unwrap().tier(), StorageTier::Fast, "the slab header keeps fast");
    }

    /// A general slab and an array's dedicated slab (#150): the pool never
    /// allocates on the array, a volume pinned to it never allocates
    /// anywhere else — nor does its clone — and the array cannot be removed
    /// out from under its volumes.
    #[tokio::test]
    async fn a_pinned_volume_lives_on_its_array_and_nothing_else_does() {
        let d = dir();
        let slot = 4096u64;
        let mut mgr = VolumeManager::new(slot);
        let (general, _) = file_slab(&d, "general", slot).await;
        let gid = general.slab_id();
        mgr.add_slab(general).await;
        let array = RaidArrayId(uuid::Uuid::new_v4());
        let adev = FileDevice::open_with_capacity(d.join("array.bin").to_str().unwrap(), 4 * 1024 * 1024).await.unwrap();
        let aslab = mgr.add_dedicated_array(array, Arc::new(adev)).await.unwrap();
        {
            let reg = mgr.registry().read().await;
            assert!(reg.is_dedicated(&aslab) && !reg.is_dedicated(&gid));
            assert_eq!(reg.role_of(&aslab), SlabRole::Data);
            assert!(reg.get(&aslab).unwrap().has_metadata_region());
        }

        // Unpinned volumes fill the general slab and never touch the array,
        // though the array is the emptier of the two once the general slab
        // is filling up.
        let plain = mgr.create_volume_any("plain", 1 << 20).await.unwrap();
        let data_plain = mgr.create_volume_with("data-plain", 1 << 20, CreateOptions::default().in_role(SlabRole::Data)).await.unwrap();
        let pv = mgr.get_volume(&plain).unwrap();
        for i in 0..64u64 {
            pv.write(i * slot, &[1u8; 4096]).await.unwrap();
        }
        // A data volume with no general data slab has nowhere to go: the
        // dedicated slab is not one.
        assert!(mgr.get_volume(&data_plain).unwrap().write(0, &[2u8; 4096]).await.is_err());

        let pinned = mgr.create_volume("mirror-vol", 1 << 20, array).await.unwrap();
        assert_eq!(mgr.get_volume_handle(&pinned).unwrap().pinned_slab(), Some(aslab));
        assert_eq!(mgr.volume_role(&pinned), Some(SlabRole::Data));
        let v = mgr.get_volume(&pinned).unwrap();
        for i in 0..16u64 {
            v.write(i * slot, &vec![0x40 + i as u8; 4096]).await.unwrap();
        }
        let clone = mgr.create_snapshot(pinned, "clone").await.unwrap();
        let cv = mgr.get_volume(&clone).unwrap();
        for i in 0..4u64 {
            cv.write(i * slot, &[0x99; 4096]).await.unwrap();
        }
        {
            let gem = mgr.gem().read().await;
            for id in [pinned, clone] {
                assert!(gem.get_volume_map(&id).unwrap().all_legs().all(|l| l.slab_id == aslab), "{id:?} left its array");
            }
            assert!(gem.get_volume_map(&plain).unwrap().all_legs().all(|l| l.slab_id == gid), "the pool used the array");
        }
        let mut buf = vec![0u8; 4096];
        v.read(5 * slot, &mut buf).await.unwrap();
        assert!(buf.iter().all(|&b| b == 0x45));

        // A pin carries the array's redundancy and nothing else.
        assert!(mgr
            .create_volume_with("m2", 1 << 20, CreateOptions { redundancy: RedundancyPolicy::mirror(2), ..CreateOptions::pinned_to(aslab) })
            .await
            .is_err());

        // Full is full: the pinned volume is refused, never spilled.
        let big = mgr.create_volume("big", 64 << 20, array).await.unwrap();
        let bv = mgr.get_volume(&big).unwrap();
        let mut refused = false;
        for i in 0..2048u64 {
            if bv.write(i * slot, &[3u8; 4096]).await.is_err() {
                refused = true;
                break;
            }
        }
        assert!(refused, "the array never filled");
        assert!(mgr.gem().read().await.get_volume_map(&big).unwrap().all_legs().all(|l| l.slab_id == aslab));

        // The array's own record carries its volumes and nobody else's.
        mgr.persist().await;
        {
            let reg = mgr.registry().read().await;
            let doc = metav2::read_slab(reg.get(&aslab).unwrap()).await.unwrap().unwrap();
            let mut names: Vec<String> = doc.volumes.iter().map(|v| v.name.clone()).collect();
            names.sort();
            assert_eq!(names, vec!["big", "clone", "mirror-vol"]);
            assert!(doc.volumes.iter().all(|v| v.array_id == Some(array)));
            assert_eq!(doc.arrays.len(), 1);
            assert_eq!(doc.arrays[0].array_id, array);
        }

        // Removal waits for every volume on it.
        assert!(mgr.remove_array(&array).await.is_err());
        let names: Vec<String> = mgr.volumes_on_slab(aslab).await.into_iter().map(|(_, n, _)| n).collect();
        assert_eq!(names, vec!["big", "clone", "mirror-vol"]);
        for id in [clone, pinned, big] {
            mgr.delete_volume(id).await.unwrap();
        }
        mgr.remove_array(&array).await.unwrap();
        assert!(mgr.registry().read().await.get(&aslab).is_none(), "the slab went with the array");
        assert!(!mgr.is_metadata_slab(&aslab));
        let _ = std::fs::remove_dir_all(&d);
    }

    /// #694: a volume's owner and retention come back from its record
    /// whichever way it is read: a restore (an engine's restart, from its
    /// data directory or a slab's own record) and an adopt (an install's
    /// data half, a stage's image).
    #[tokio::test]
    async fn owner_and_retention_survive_a_restore_and_an_adopt() {
        use crate::drive::slab::SlabFormat;
        use crate::volume::metadata::{Owner, Retention};
        let d = dir();
        let meta = d.join("meta");
        let slot = 4096u64;
        let path = d.join("own.bin").to_str().unwrap().to_string();
        let owner = Owner { kind: "Service".into(), namespace: "kube-system".into(), name: "cadvisor".into(), uid: Some("u".into()), container: None };
        let open = |path: String| async move {
            let dev = FileDevice::open(&path).await.unwrap();
            Slab::open(Arc::new(dev)).await.unwrap()
        };
        let (slab_id, owned, scratch) = {
            let dev = FileDevice::open_with_capacity(&path, 8 * 1024 * 1024).await.unwrap();
            let fmt = SlabFormat::new(slot, StorageTier::Hot).with_auto_metadata(8 * 1024 * 1024);
            let slab = Slab::format_with(Arc::new(dev), fmt).await.unwrap();
            let slab_id = slab.slab_id();
            let mut mgr = VolumeManager::with_data_dir(slot, meta.clone()).unwrap();
            mgr.add_slab(slab).await;
            mgr.persist_to_slab(slab_id);
            let owned = mgr.create_volume_with("cadvisor-logs", 1 << 20, CreateOptions::default()).await.unwrap();
            let scratch = mgr.create_volume_with("scratch", 1 << 20, CreateOptions::default()).await.unwrap();
            for v in [owned, scratch] {
                let h = mgr.get_volume(&v).unwrap();
                h.write(0, &[0x67u8; 4096]).await.unwrap();
                h.flush().await.unwrap();
            }
            mgr.set_owner(owned, Some(owner.clone())).await.unwrap();
            mgr.set_retention(scratch, Retention::Ephemeral).await;
            mgr.persist_checked().await.unwrap();
            (slab_id, owned, scratch)
        };

        // A restart from the data directory, and from the slab's own record.
        for from_dir in [true, false] {
            let mut restored = if from_dir {
                VolumeManager::with_data_dir(slot, meta.clone()).unwrap()
            } else {
                VolumeManager::new(slot)
            };
            restored.add_slab(open(path.clone()).await).await;
            restored.persist_to_slab(slab_id);
            restored.restore().await.unwrap();
            let how = if from_dir { "restore from the data directory" } else { "restore from the slab" };
            assert!(restored.get_volume_handle(&owned).is_some(), "{how}: the volume is back");
            assert_eq!(restored.owner(&owned), Some(&owner), "{how}: the owner");
            assert_eq!(restored.owner(&scratch), None, "{how}");
            assert_eq!(restored.retention(&scratch), Retention::Ephemeral, "{how}: the retention");
        }

        let mut adopted = VolumeManager::new(slot);
        adopted
            .adopt_slabs(vec![crate::drive::discover::FoundSlab { label: "own".into(), slab: open(path.clone()).await }])
            .await
            .unwrap();
        assert!(adopted.get_volume_handle(&owned).is_some(), "adopt: the volume is there");
        assert_eq!(adopted.owner(&owned), Some(&owner), "adopt: the owner");
        assert_eq!(adopted.retention(&scratch), Retention::Ephemeral, "adopt: the retention");
        assert_eq!(adopted.retention(&owned), Retention::Keep);
        let _ = std::fs::remove_dir_all(&d);
    }

    /// A new head that reassembles the members adopts the array's slab: it is
    /// still dedicated (the flag is on disk), the volume comes back, and it is
    /// still pinned (the array is named in the slab's own record).
    #[tokio::test]
    async fn an_adopted_array_slab_keeps_its_pins_and_its_dedication() {
        let d = dir();
        let slot = 4096u64;
        let path = d.join("array.bin");
        let array = RaidArrayId(uuid::Uuid::new_v4());
        let (aslab, pinned) = {
            let mut mgr = VolumeManager::new(slot);
            let dev = FileDevice::open_with_capacity(path.to_str().unwrap(), 4 * 1024 * 1024).await.unwrap();
            let aslab = mgr.add_dedicated_array(array, Arc::new(dev)).await.unwrap();
            let pinned = mgr.create_volume("pv", 1 << 20, array).await.unwrap();
            mgr.get_volume(&pinned).unwrap().write(0, &[7u8; 4096]).await.unwrap();
            mgr.persist().await;
            (aslab, pinned)
        };

        let mut head = VolumeManager::new(slot);
        let (general, _) = file_slab(&d, "general", slot).await;
        head.add_slab(general).await;
        let dev = FileDevice::open(path.to_str().unwrap()).await.unwrap();
        let slab = Slab::open(Arc::new(dev)).await.unwrap();
        assert!(slab.is_dedicated());
        let report = head
            .adopt_slabs(vec![crate::drive::discover::FoundSlab { label: "array".into(), slab }])
            .await
            .unwrap();
        assert_eq!(report.volumes.len(), 1);
        assert!(head.registry().read().await.is_dedicated(&aslab));
        assert_eq!(head.array_slab(&array), Some(aslab));
        let h = head.get_volume_handle(&pinned).unwrap();
        assert_eq!(h.pinned_slab(), Some(aslab), "still pinned after adoption");
        let mut buf = vec![0u8; 4096];
        h.read(0, &mut buf).await.unwrap();
        assert!(buf.iter().all(|&b| b == 7));
        // New writes stay on the array; the general slab is not a fallback.
        h.write(8 * slot, &[8u8; 4096]).await.unwrap();
        assert!(head.gem().read().await.get_volume_map(&pinned).unwrap().all_legs().all(|l| l.slab_id == aslab));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[tokio::test]
    async fn create_refuses_a_policy_the_node_cannot_place() {
        let d = dir();
        let mut mgr = VolumeManager::new(4096);
        let (s, _) = file_slab(&d, "only", 4096).await;
        mgr.add_slab(s).await;
        let err = mgr
            .create_volume_with("m", 1 << 20, CreateOptions::redundant(RedundancyPolicy::mirror(2)))
            .await
            .unwrap_err();
        assert!(matches!(err, VolumeError::InsufficientDomains { needed: 2, available: 1, .. }), "{err}");
        // Nothing was created.
        assert!(mgr.list_volumes().await.is_empty());
        let _ = std::fs::remove_dir_all(&d);
    }

    /// An empty volume on a node with only a data slab comes back from the
    /// data directory as a data volume that takes writes (#141). It came back
    /// as `System`, with no system slab to write into.
    #[tokio::test]
    async fn an_empty_volume_on_a_data_only_node_is_still_writable_after_a_restart() {
        use crate::drive::slab::{SlabFormat, SlabRole};
        let d = dir();
        let meta = d.join("meta");
        let slot = 4096u64;
        let path = d.join("data.bin").to_str().unwrap().to_string();
        let id = {
            let dev = FileDevice::open_with_capacity(&path, 8 * 1024 * 1024).await.unwrap();
            let slab = Slab::format_with(
                Arc::new(dev),
                SlabFormat::new(slot, StorageTier::Hot).with_role(SlabRole::Data),
            )
            .await
            .unwrap();
            let mut mgr = VolumeManager::with_data_dir(slot, meta.clone()).unwrap();
            mgr.add_slab(slab).await;
            let id = mgr.create_volume_any("pvc-empty", 1 << 20).await.unwrap();
            assert_eq!(mgr.volume_role(&id), Some(SlabRole::Data));
            mgr.persist().await;
            id
        };
        let mut mgr = VolumeManager::with_data_dir(slot, meta).unwrap();
        let dev = FileDevice::open(&path).await.unwrap();
        mgr.add_slab(Slab::open(Arc::new(dev)).await.unwrap()).await;
        mgr.restore().await.unwrap();
        assert_eq!(mgr.volume_role(&id), Some(SlabRole::Data), "the half it can live in");
        let v = mgr.get_volume(&id).unwrap();
        v.write(0, &[7u8; 4096]).await.expect("an empty data volume takes writes after a restart");
        let _ = std::fs::remove_dir_all(&d);
    }

    /// #358: a slab nothing has a leg on is taken out of the manager (no
    /// persist touches it again); one that still holds an extent is kept.
    #[tokio::test]
    async fn a_drained_slab_is_retired_and_a_used_one_is_kept() {
        let d = dir();
        let slot = 4096u64;
        let mut mgr = VolumeManager::new(slot);
        let mut ids = Vec::new();
        for n in ["a.bin", "b.bin"] {
            let dev = FileDevice::open_with_capacity(d.join(n).to_str().unwrap(), 8 * 1024 * 1024).await.unwrap();
            let slab = Slab::format_with(
                Arc::new(dev),
                crate::drive::slab::SlabFormat::new(slot, StorageTier::Hot).with_role(SlabRole::Data),
            )
            .await
            .unwrap();
            ids.push(slab.slab_id());
            mgr.add_slab(slab).await;
        }
        let vol = mgr.create_volume_any("v", 1 << 20).await.unwrap();
        mgr.get_volume(&vol).unwrap().write(0, &[9u8; 4096]).await.unwrap();
        let used: Vec<bool> = {
            let mut u = Vec::new();
            for id in &ids {
                u.push(!mgr.volumes_on_slab(*id).await.is_empty());
            }
            u
        };
        assert_eq!(used.iter().filter(|u| **u).count(), 1, "one extent, on one slab");
        for (id, used) in ids.iter().zip(&used) {
            let retired = mgr.retire_drained_slab(*id).await.unwrap();
            assert_eq!(retired, !used, "slab {}: used {used}", id.0);
            assert_eq!(mgr.registry().read().await.get(id).is_some(), *used);
        }
        let mut back = vec![0u8; 4096];
        mgr.get_volume(&vol).unwrap().read(0, &mut back).await.unwrap();
        assert!(back.iter().all(|b| *b == 9), "the volume reads on");
        let _ = std::fs::remove_dir_all(&d);
    }

    /// #370: the Dell's goldens lost extents at every restart. A golden and
    /// its clone share a slot; the slot is moved through the clone's map
    /// (as a flow-over may) and the clone then writes that extent. The
    /// golden must read its own bytes after a restart, its slot counted
    /// for it.
    #[tokio::test]
    async fn a_shared_slot_moved_through_a_clone_stays_the_goldens() {
        let d = dir();
        let meta = d.join("meta");
        let slot = 4096u64;
        let (g, c, paths) = {
            let mut mgr = VolumeManager::with_data_dir(slot, meta.clone()).unwrap();
            let (a, pa) = file_slab(&d, "a", slot).await;
            let (b, pb) = file_slab(&d, "b", slot).await;
            let b_id = b.slab_id();
            mgr.add_slab(a).await;
            let g = mgr.create_volume_any("blank.golden", 16 * slot).await.unwrap();
            let v = mgr.get_volume(&g).unwrap();
            v.write(0, &vec![0x47u8; 4 * slot as usize]).await.unwrap();
            v.flush().await.unwrap();
            mgr.seal_volume(g, None).await.unwrap();
            let c = mgr.create_snapshot(g, "blank").await.unwrap();
            mgr.add_slab(b).await;
            {
                let mut gem = mgr.gem.write().await;
                let mut reg = mgr.registry.write().await;
                crate::placement::PlacementEngine::new()
                    .migrate_extent(&mut gem, &mut reg, c, 0, Some(b_id))
                    .await
                    .unwrap();
            }
            let cv = mgr.get_volume(&c).unwrap();
            cv.write(0, &vec![0x43u8; slot as usize]).await.unwrap();
            cv.flush().await.unwrap();
            mgr.persist().await;
            assert!(mgr.check_golden_slots(g).await.is_ok(), "the moved slot is still the golden's");
            (g, c, vec![pa, pb])
        };
        let mut mgr = VolumeManager::with_data_dir(slot, meta.clone()).unwrap();
        for p in &paths {
            let dev = FileDevice::open(p).await.unwrap();
            mgr.add_slab(Slab::open(Arc::new(dev)).await.unwrap()).await;
        }
        mgr.restore().await.unwrap();
        let mut buf = vec![0u8; slot as usize];
        mgr.get_volume(&g).unwrap().read(0, &mut buf).await.unwrap();
        assert!(buf.iter().all(|x| *x == 0x47), "the golden's extent 0 after a restart");
        mgr.get_volume(&c).unwrap().read(0, &mut buf).await.unwrap();
        assert!(buf.iter().all(|x| *x == 0x43), "the clone's own write");
        assert!(mgr.check_golden_slots(g).await.is_ok());
        let _ = std::fs::remove_dir_all(&d);
    }

    /// #493: an attach whose device begins while a delete waits (for the
    /// volume's writes, #487) holds the volume by the time the delete would
    /// remove it, and the delete is refused rather than leaving the device
    /// to come up on a volume that is gone.
    #[tokio::test]
    async fn a_listing_waits_on_no_volumes_lock() {
        // #491: a volume's lock is held across its allocating writes' I/O. A
        // listing, made with the volume manager held (the reconciler's
        // counters, every pass), must not wait on it, or every API call
        // queues behind the busiest volume's writes.
        let d = dir();
        let slot = 4096u64;
        let mut mgr = VolumeManager::new(slot);
        let (a, _pa) = file_slab(&d, "a", slot).await;
        mgr.add_slab(a).await;
        let busy = mgr.create_volume_any("load", 8 * slot).await.unwrap();
        let other = mgr.create_volume_any("probe", 8 * slot).await.unwrap();
        let handle = mgr.get_volume_handle(&busy).unwrap();
        let held = handle.lock().await;
        let listed = tokio::time::timeout(std::time::Duration::from_secs(2), mgr.list_volumes())
            .await
            .expect("the listing answered with a volume's lock held");
        drop(held);
        let mut names: Vec<String> = listed.into_iter().map(|(_, n, _, _)| n).collect();
        names.sort();
        assert_eq!(names, vec!["load".to_string(), "probe".to_string()]);
        // A rename is what the listing says from then on.
        mgr.rename_volume(other, "probe-2").await.unwrap();
        assert_eq!(mgr.get_volume_handle(&other).unwrap().name().await, "probe-2");
        assert!(mgr.list_volumes().await.iter().any(|(id, n, _, _)| *id == other && n == "probe-2"));
        assert_eq!(mgr.get_volume_handle(&other).unwrap().lock().await.name, "probe-2", "the record too");
    }

    #[tokio::test]
    async fn a_delete_is_refused_by_a_hold_taken_while_it_waited() {
        let d = dir();
        let slot = 4096u64;
        let mut mgr = VolumeManager::new(slot);
        let (a, _pa) = file_slab(&d, "a", slot).await;
        mgr.add_slab(a).await;
        let v = mgr.create_volume_any("ctr-ct-00000008", 8 * slot).await.unwrap();
        let holds = mgr.holds();
        let handle = mgr.get_volume_handle(&v).unwrap();
        let gate = handle.hold_writes().await;
        let mgr = Arc::new(tokio::sync::Mutex::new(mgr));
        let del = {
            let m = mgr.clone();
            tokio::spawn(async move { m.lock().await.delete_volume(v).await })
        };
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        assert!(!del.is_finished(), "the delete waits for the volume's writes");
        holds.hold(v.0, "a ublk device being started");
        drop(gate);
        match del.await.unwrap() {
            Err(VolumeError::InUse { by, .. }) => assert_eq!(by, vec!["a ublk device being started".to_string()]),
            other => panic!("the delete went through under a starting device: {other:?}"),
        }
        assert!(mgr.lock().await.get_volume(&v).is_some(), "the volume is still there");
        holds.release(v.0, "a ublk device being started");
        mgr.lock().await.delete_volume(v).await.expect("deleted once nothing holds it");
    }

    /// #487: a golden whose slot was let go under it (a delete beside a
    /// copy-on-write in flight, before the fix) is refused, and said so as
    /// what it is: not one a restart gives back.
    #[tokio::test]
    async fn a_golden_slot_let_go_under_it_is_refused_and_named_so() {
        let d = dir();
        let slot = 4096u64;
        let mut mgr = VolumeManager::new(slot);
        let (a, _pa) = file_slab(&d, "a", slot).await;
        let a_id = a.slab_id();
        mgr.add_slab(a).await;
        let g = mgr.create_volume_any("cilium.golden", 8 * slot).await.unwrap();
        let v = mgr.get_volume(&g).unwrap();
        v.write(0, &vec![0x4Cu8; 2 * slot as usize]).await.unwrap();
        v.flush().await.unwrap();
        mgr.seal_volume(g, None).await.unwrap();
        let leg = { mgr.gem.read().await.lookup(g, 1).unwrap().primary() };
        assert!(mgr.registry.write().await.get_mut(&a_id).unwrap().dec_ref(leg.slot_idx).await.unwrap(), "freed");
        let why = mgr.check_golden_slots(g).await.expect_err("a released slot is found");
        assert!(why.contains("1 extent(s) map slots that were let go (1)"), "{why}");
        assert!(why.contains("a restart does not bring them back"), "{why}");
        assert!(!why.contains("another volume's"), "{why}");
    }

    /// #370, a node already in the state: a golden's slot recorded as its
    /// clone's with a count of one. Since #760 the check sets it right
    /// online (the slot given back to the golden), so the clone's delete no
    /// longer frees it; a restart keeps the mapping as before.
    #[tokio::test]
    async fn a_golden_slot_recorded_as_its_clones_is_set_right_online_and_kept() {
        let d = dir();
        let meta = d.join("meta");
        let slot = 4096u64;
        let (g, paths) = {
            let mut mgr = VolumeManager::with_data_dir(slot, meta.clone()).unwrap();
            let (a, pa) = file_slab(&d, "a", slot).await;
            let a_id = a.slab_id();
            mgr.add_slab(a).await;
            let g = mgr.create_volume_any("logs.golden", 8 * slot).await.unwrap();
            let v = mgr.get_volume(&g).unwrap();
            v.write(0, &vec![0x4Cu8; 2 * slot as usize]).await.unwrap();
            v.flush().await.unwrap();
            mgr.seal_volume(g, None).await.unwrap();
            let c = mgr.create_snapshot(g, "logs").await.unwrap();
            // What the old move did: the shared slot recorded as the clone's.
            let leg = { mgr.gem.read().await.lookup(g, 0).unwrap().primary() };
            mgr.registry.write().await.get_mut(&a_id).unwrap().reassign_slot(leg.slot_idx, c, 0).await.unwrap();
            // The clone writes that extent: the count goes to one.
            let cv = mgr.get_volume(&c).unwrap();
            cv.write(0, &vec![0x6Cu8; slot as usize]).await.unwrap();
            cv.flush().await.unwrap();
            mgr.persist().await;
            // Set right online (#760 ask 2): the slot given back to the
            // golden, its bytes the golden's.
            mgr.check_golden_slots(g).await.expect("repaired online, not refused until a restart");
            let owner = mgr.registry.read().await.get(&a_id).unwrap().owner(leg.slot_idx).await.map(|o| o.0);
            assert_eq!(owner, Some(g), "the slot is the golden's again");
            let mut buf = vec![0u8; slot as usize];
            mgr.get_volume(&g).unwrap().read(0, &mut buf).await.unwrap();
            assert!(buf.iter().all(|x| *x == 0x4C));
            mgr.delete_volume(c).await.unwrap();
            mgr.check_golden_slots(g).await.expect("the clone's delete leaves the golden counted");
            mgr.persist().await;
            (g, vec![pa])
        };
        let mut mgr = VolumeManager::with_data_dir(slot, meta.clone()).unwrap();
        for p in &paths {
            let dev = FileDevice::open(p).await.unwrap();
            mgr.add_slab(Slab::open(Arc::new(dev)).await.unwrap()).await;
        }
        mgr.restore().await.unwrap();
        let mut buf = vec![0u8; slot as usize];
        mgr.get_volume(&g).unwrap().read(0, &mut buf).await.unwrap();
        assert!(buf.iter().all(|x| *x == 0x4C), "kept through the restart, not dropped");
        assert!(mgr.check_golden_slots(g).await.is_ok(), "and given back: the golden is served again");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[tokio::test]
    async fn a_redundant_volume_survives_a_restart() {
        let d = dir();
        let meta = d.join("meta");
        let slot = 4096u64;
        let data: Vec<u8> = (0..2 * slot as usize + 100).map(|i| (i % 241) as u8).collect();

        let (vol_id, paths) = {
            let mut mgr = VolumeManager::with_data_dir(slot, meta.clone()).unwrap();
            let (a, pa) = file_slab(&d, "a", slot).await;
            let (b, pb) = file_slab(&d, "b", slot).await;
            mgr.add_slab(a).await;
            mgr.add_slab(b).await;
            let id = mgr
                .create_volume_with("m", 1 << 20, CreateOptions::redundant(RedundancyPolicy::mirror(2)))
                .await
                .unwrap();
            let v = mgr.get_volume(&id).unwrap();
            let mut off = 0;
            while off < data.len() {
                off += v.write(off as u64, &data[off..]).await.unwrap();
            }
            v.flush().await.unwrap();
            // A clone inherits the policy.
            let snap = mgr.create_snapshot(id, "clone").await.unwrap();
            assert_eq!(mgr.redundancy(&snap).unwrap(), RedundancyPolicy::mirror(2));
            mgr.persist().await;
            (id, vec![pa, pb])
        };

        let mut mgr = VolumeManager::with_data_dir(slot, meta.clone()).unwrap();
        for p in &paths {
            let dev = FileDevice::open(p).await.unwrap();
            mgr.add_slab(Slab::open(Arc::new(dev)).await.unwrap()).await;
        }
        mgr.restore().await.unwrap();
        assert_eq!(mgr.redundancy(&vol_id).unwrap(), RedundancyPolicy::mirror(2));
        let h = mgr.health(&vol_id).await.unwrap();
        assert_eq!(h.state, HealthState::Healthy, "{h:?}");
        assert_eq!(h.legs_expected, 6, "three extents, two legs each");
        let v = mgr.get_volume(&vol_id).unwrap();
        let mut got = vec![0u8; data.len()];
        let mut off = 0;
        while off < got.len() {
            let end = got.len();
            off += v.read(off as u64, &mut got[off..end]).await.unwrap();
        }
        assert_eq!(got, data);
        for p in &paths {
            let _ = std::fs::remove_file(p);
        }
        let _ = std::fs::remove_dir_all(&d);
    }

    #[tokio::test]
    async fn setting_mirror_on_a_plain_volume_takes_effect_at_resync() {
        let d = dir();
        let slot = 4096u64;
        let mut mgr = VolumeManager::new(slot);
        let (a, _) = file_slab(&d, "a", slot).await;
        mgr.add_slab(a).await;
        let id = mgr.create_volume_any("plain", 1 << 20).await.unwrap();
        let v = mgr.get_volume(&id).unwrap();
        for i in 0..4u64 {
            v.write(i * slot, &vec![i as u8 + 1; slot as usize]).await.unwrap();
        }
        assert_eq!(mgr.get_volume_handle(&id).unwrap().physical().await, 4 * slot);

        // One drive: a mirror cannot be promised.
        assert!(mgr.set_redundancy(id, RedundancyPolicy::mirror(2)).await.is_err());
        let (b, _) = file_slab(&d, "b", slot).await;
        mgr.add_slab(b).await;
        mgr.set_redundancy(id, RedundancyPolicy::mirror(2)).await.unwrap();
        assert_eq!(mgr.health(&id).await.unwrap().state, HealthState::Degraded, "asked for more than exists");

        let report = mgr.resync_volume(id, false).await.unwrap();
        assert_eq!(report.legs_added, 4, "{report:?}");
        let h = mgr.health(&id).await.unwrap();
        assert_eq!(h.state, HealthState::Healthy, "{h:?}");
        assert_eq!(mgr.get_volume_handle(&id).unwrap().physical().await, 8 * slot);
        for i in 0..4u64 {
            let mut back = vec![0u8; slot as usize];
            v.read(i * slot, &mut back).await.unwrap();
            assert!(back.iter().all(|&b| b == i as u8 + 1));
        }

        // Parity is a restripe, refused as a setting.
        let err = mgr.set_redundancy(id, RedundancyPolicy::parity(2, 1)).await.unwrap_err();
        assert!(matches!(err, VolumeError::RestripeRequired { .. }), "{err}");
        let _ = std::fs::remove_dir_all(&d);
    }

    /// A leg a golden shares with its snapshot is rebuilt once and every map
    /// that names it is pointed at the new slot (#146): the shared extents are
    /// published together at the end, while an extent the source has since
    /// written (its own now) is published under its lock.
    #[tokio::test]
    async fn a_shared_leg_is_rebuilt_once_for_every_map_that_names_it() {
        let d = dir();
        let slot = 4096u64;
        let mut mgr = VolumeManager::new(slot);
        let mut sids = Vec::new();
        for n in ["a", "b", "c"] {
            let (s, _) = file_slab(&d, n, slot).await;
            sids.push(s.slab_id());
            mgr.add_slab(s).await;
        }
        let src = mgr.create_volume_with("m", 1 << 20, CreateOptions::redundant(RedundancyPolicy::mirror(2))).await.unwrap();
        let v = mgr.get_volume(&src).unwrap();
        for i in 0..6u64 {
            v.write(i * slot, &vec![0x30 + i as u8; slot as usize]).await.unwrap();
        }
        let snap = mgr.create_snapshot(src, "snap").await.unwrap();
        // The source moves on for one extent: that one is its own now.
        v.write(0, &vec![0x77; slot as usize]).await.unwrap();

        // The drive holding the most legs goes bad.
        let lost = {
            let gem = mgr.gem().read().await;
            *sids.iter().max_by_key(|s| gem.slab_extents(**s).len()).unwrap()
        };
        let touched = mgr.distrust_slab(lost).await;
        assert!(touched.contains(&src) && touched.contains(&snap), "{touched:?}");
        let free_before = mgr.registry().read().await.total_free_slots();

        let report = mgr.resync_volume(src, false).await.unwrap();
        assert_eq!(report.unrecoverable, 0, "{report:?}");
        assert_eq!(mgr.health(&src).await.unwrap().state, HealthState::Healthy);
        // The snapshot's shared legs moved with the source's. The one extent
        // the source rewrote is the snapshot's alone now, so that one is left
        // for the snapshot's own resync: at most one leg.
        {
            let gem = mgr.gem().read().await;
            assert!(gem.get_volume_map(&src).unwrap().all_legs().all(|l| l.slab_id != lost));
            let smap = gem.get_volume_map(&snap).unwrap();
            for (vext, loc) in &smap.extents {
                if vext != 0 {
                    assert!(loc.legs().all(|l| l.slab_id != lost), "snapshot extent {vext} still names the lost slab");
                }
            }
        }
        let again = mgr.resync_volume(snap, false).await.unwrap();
        assert!(again.legs_rebuilt <= 1, "{again:?}");
        assert!(mgr.gem().read().await.get_volume_map(&snap).unwrap().all_legs().all(|l| l.slab_id != lost));
        assert_eq!(mgr.health(&snap).await.unwrap().state, HealthState::Healthy);
        // Rebuilt once, not once per map: the pool gave up one slot per leg
        // that moved and got back the one it replaced.
        let free_after = mgr.registry().read().await.total_free_slots();
        assert_eq!(free_before, free_after, "every rebuilt slot freed the one it replaced");

        let sv = mgr.get_volume(&snap).unwrap();
        for i in 0..6u64 {
            let mut back = vec![0u8; slot as usize];
            sv.read(i * slot, &mut back).await.unwrap();
            assert!(back.iter().all(|&b| b == 0x30 + i as u8), "snapshot extent {i}");
            v.read(i * slot, &mut back).await.unwrap();
            let want = if i == 0 { 0x77 } else { 0x30 + i as u8 };
            assert!(back.iter().all(|&b| b == want), "source extent {i}");
        }
        let _ = std::fs::remove_dir_all(&d);
    }

    #[tokio::test]
    async fn distrust_touches_only_redundant_volumes_with_a_leg_there() {
        let d = dir();
        let slot = 4096u64;
        let mut mgr = VolumeManager::new(slot);
        let (a, _) = file_slab(&d, "a", slot).await;
        let (b, _) = file_slab(&d, "b", slot).await;
        let ida = a.slab_id();
        mgr.add_slab(a).await;
        mgr.add_slab(b).await;
        let plain = mgr.create_volume_any("plain", 1 << 20).await.unwrap();
        let m = mgr.create_volume_with("m", 1 << 20, CreateOptions::redundant(RedundancyPolicy::mirror(2))).await.unwrap();
        let untouched = mgr.create_volume_with("u", 1 << 20, CreateOptions::redundant(RedundancyPolicy::mirror(2))).await.unwrap();
        mgr.get_volume(&plain).unwrap().write(0, &[1u8; 4096]).await.unwrap();
        mgr.get_volume(&m).unwrap().write(0, &[2u8; 4096]).await.unwrap();

        let touched = mgr.distrust_slab(ida).await;
        assert_eq!(touched, vec![m], "only the mirror with a leg on a");
        assert_eq!(mgr.get_volume_handle(&m).unwrap().failed_slabs(), vec![ida]);
        assert!(mgr.get_volume_handle(&plain).unwrap().failed_slabs().is_empty(), "the only copy stays trusted");
        assert!(mgr.get_volume_handle(&untouched).unwrap().failed_slabs().is_empty());
        assert_eq!(mgr.health(&m).await.unwrap().state, HealthState::Degraded);
        let mut buf = vec![0u8; 4096];
        mgr.get_volume(&m).unwrap().read(0, &mut buf).await.unwrap();
        assert!(buf.iter().all(|&x| x == 2));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[tokio::test]
    async fn restripe_a_sealed_volume_reads_current_slot_bytes() {
        let d = dir();
        let slot = 4096u64;
        let mut mgr = VolumeManager::new(slot);
        for n in ["a", "b"] {
            let (slab, _) = file_slab(&d, n, slot).await;
            mgr.add_slab(slab).await;
        }
        let id = mgr.create_volume_any("sealed", slot).await.unwrap();
        let h = mgr.get_volume_handle(&id).unwrap();
        h.write(0, &[0xAA; 4096]).await.unwrap();
        h.set_sealed(true);
        let mut cached = [0u8; 4096];
        h.read(0, &mut cached).await.unwrap();
        let old = mgr.gem().read().await.lookup(id, 0).unwrap().primary();
        {
            let reg = mgr.registry().read().await;
            let slab = reg.get(&old.slab_id).unwrap();
            slab.write_slot(old.slot_idx, 0, &[0xEE; 4096]).await.unwrap();
            slab.device().flush().await.unwrap();
        }

        mgr.restripe(id, RedundancyPolicy::mirror(2)).await.unwrap();
        let legs: Vec<_> = mgr.gem().read().await.lookup(id, 0).unwrap().legs().collect();
        for leg in legs {
            let mut bytes = [0u8; 4096];
            mgr.registry().read().await.get(&leg.slab_id).unwrap().read_slot(leg.slot_idx, 0, &mut bytes).await.unwrap();
            assert!(bytes.iter().all(|&b| b == 0xEE), "restripe published stale cached bytes");
        }
        let _ = std::fs::remove_dir_all(&d);
    }

    #[tokio::test]
    async fn restripe_moves_a_volume_between_policies_with_its_data() {
        let d = dir();
        let slot = 4096u64;
        let mut mgr = VolumeManager::new(slot);
        for n in ["a", "b", "c"] {
            let (s, _) = file_slab(&d, n, slot).await;
            mgr.add_slab(s).await;
        }
        let free0 = mgr.registry().read().await.total_free_slots();
        let id = mgr.create_volume_any("v", 1 << 20).await.unwrap();
        let v = mgr.get_volume(&id).unwrap();
        let datas: Vec<Vec<u8>> = (0..5).map(|i| vec![0xA0 + i as u8; slot as usize]).collect();
        for (i, dd) in datas.iter().enumerate() {
            v.write(i as u64 * slot, dd).await.unwrap();
        }
        assert_eq!(mgr.registry().read().await.total_free_slots(), free0 - 5);

        // none → raid5:2+1: 5 data slots + 3 stripes of parity.
        let r = mgr.restripe(id, RedundancyPolicy::parity(2, 1)).await.unwrap();
        assert_eq!(r.extents_copied, 5);
        assert_eq!(r.slots_released, 5, "the old placement is gone");
        assert_eq!(mgr.redundancy(&id).unwrap(), RedundancyPolicy::parity(2, 1));
        assert_eq!(mgr.registry().read().await.total_free_slots(), free0 - 8);
        assert_eq!(mgr.health(&id).await.unwrap().state, HealthState::Healthy);
        let v = mgr.get_volume(&id).unwrap();
        for (i, dd) in datas.iter().enumerate() {
            let mut buf = vec![0u8; slot as usize];
            v.read(i as u64 * slot, &mut buf).await.unwrap();
            assert_eq!(&buf, dd, "extent {i} after restripe to parity");
        }
        assert_eq!(mgr.get_volume_handle(&id).unwrap().physical().await, 8 * slot);

        // raid5 → mirror:2: 10 slots.
        let r = mgr.restripe(id, RedundancyPolicy::mirror(2)).await.unwrap();
        assert_eq!(r.slots_released, 8);
        assert_eq!(mgr.registry().read().await.total_free_slots(), free0 - 10);
        for (i, dd) in datas.iter().enumerate() {
            let mut buf = vec![0u8; slot as usize];
            v.read(i as u64 * slot, &mut buf).await.unwrap();
            assert_eq!(&buf, dd, "extent {i} after restripe to mirror");
        }
        assert_eq!(mgr.health(&id).await.unwrap().state, HealthState::Healthy);
        let _ = std::fs::remove_dir_all(&d);
    }

    /// #708 (finding 07322d3af07a): a parity write whose dirty mark cannot
    /// be made durable is refused before it touches the stripe: the data and
    /// the stripe's parity are as they were, no mark is left in memory to
    /// pass for a durable one, and the retry writes and marks it, so a
    /// restart sees the stripe to verify.
    #[tokio::test]
    async fn a_parity_write_with_no_durable_mark_is_refused_and_the_retry_marks_it() {
        let d = dir();
        let meta = d.join("meta");
        let slot = 4096u64;
        let mut mgr = VolumeManager::with_data_dir(slot, meta.clone()).unwrap();
        for n in ["a", "b", "c"] {
            let (s, _) = file_slab(&d, n, slot).await;
            mgr.add_slab(s).await;
        }
        let id = mgr.create_volume_with("p", 1 << 20, CreateOptions::redundant(RedundancyPolicy::parity(2, 1))).await.unwrap();
        let h = mgr.get_volume_handle(&id).unwrap();
        h.write(0, &[1u8; 4096]).await.unwrap();
        h.write(slot, &[2u8; 4096]).await.unwrap();
        h.flush().await.unwrap();
        assert!(h.dirty_stripes().is_empty());
        let parity_leg = mgr.gem().read().await.lookup_parity(id, 0).unwrap().legs[0];
        let parity_of = |mgr: &VolumeManager| {
            let reg = mgr.registry().clone();
            async move {
                let mut p = vec![0u8; 4096];
                reg.read().await.get(&parity_leg.slab_id).unwrap().read_slot(parity_leg.slot_idx, 0, &mut p).await.unwrap();
                p
            }
        };
        let parity_before = parity_of(&mgr).await;
        assert_eq!(parity_before, vec![1u8 ^ 2; 4096]);

        // The log's write fails (a full data directory): the write is refused.
        crate::volume::stripelog::tests::fail_writes(1);
        let e = h.write(0, &[9u8; 4096]).await.expect_err("no durable mark, no write");
        assert!(e.to_string().contains("dirty mark"), "{e}");
        assert!(h.dirty_stripes().is_empty(), "no mark left to pass for a durable one");
        let mut got = [0u8; 4096];
        h.read(0, &mut got).await.unwrap();
        assert_eq!(got, [1u8; 4096], "the data as it was");
        assert_eq!(parity_of(&mgr).await, parity_before, "the parity as it was");

        // The retry marks it durably and writes.
        h.write(0, &[9u8; 4096]).await.unwrap();
        assert_eq!(h.dirty_stripes(), vec![0]);
        assert_eq!(crate::volume::stripelog::StripeLog::at(&meta, id.0).load(), vec![0], "a restart verifies stripe 0");
        assert_eq!(parity_of(&mgr).await, vec![9u8 ^ 2; 4096]);
        let _ = std::fs::remove_dir_all(&d);
    }

    /// The dirty-stripe log: a parity write marks its stripe, a flush clears
    /// it, and a restart with marks left over verifies exactly those stripes
    /// and leaves nothing behind.
    #[tokio::test]
    async fn dirty_stripes_are_logged_cleared_on_flush_and_verified_on_restart() {
        let d = dir();
        let meta = d.join("meta");
        let slot = 4096u64;
        let (id, paths, parity_leg) = {
            let mut mgr = VolumeManager::with_data_dir(slot, meta.clone()).unwrap();
            let mut paths = Vec::new();
            for n in ["a", "b", "c"] {
                let (s, p) = file_slab(&d, n, slot).await;
                mgr.add_slab(s).await;
                paths.push(p);
            }
            let id = mgr.create_volume_with("p", 1 << 20, CreateOptions::redundant(RedundancyPolicy::parity(2, 1))).await.unwrap();
            let h = mgr.get_volume_handle(&id).unwrap();
            h.write(0, &[1u8; 4096]).await.unwrap();
            h.write(slot, &[2u8; 4096]).await.unwrap();
            h.write(2 * slot, &[3u8; 4096]).await.unwrap();
            assert_eq!(h.dirty_stripes(), vec![0, 1], "two stripes were written since the last flush");
            assert!(meta.join(format!("stripes-{}.log", id.0.simple())).exists());
            h.flush().await.unwrap();
            assert!(h.dirty_stripes().is_empty());
            assert!(!meta.join(format!("stripes-{}.log", id.0.simple())).exists());

            // A write after the flush, then a "crash": no flush, metadata persisted.
            h.write(0, &[9u8; 4096]).await.unwrap();
            assert_eq!(h.dirty_stripes(), vec![0]);
            let parity_leg = mgr.gem().read().await.lookup_parity(id, 0).unwrap().legs[0];
            // Corrupt stripe 0's parity to prove the restart recomputes it.
            {
                let reg = mgr.registry().read().await;
                reg.get(&parity_leg.slab_id).unwrap().write_slot(parity_leg.slot_idx, 0, &[0xFF; 4096]).await.unwrap();
            }
            mgr.persist().await;
            (id, paths, parity_leg)
        };

        let mut mgr = VolumeManager::with_data_dir(slot, meta.clone()).unwrap();
        for p in &paths {
            let dev = FileDevice::open(p).await.unwrap();
            mgr.add_slab(Slab::open(Arc::new(dev)).await.unwrap()).await;
        }
        mgr.restore().await.unwrap();
        assert!(!meta.join(format!("stripes-{}.log", id.0.simple())).exists(), "verified stripes are cleared");
        let mut p = vec![0u8; 4096];
        mgr.registry().read().await.get(&parity_leg.slab_id).unwrap().read_slot(parity_leg.slot_idx, 0, &mut p).await.unwrap();
        let want: Vec<u8> = (0..4096).map(|_| 9u8 ^ 2u8).collect();
        assert_eq!(p, want, "stripe 0 parity recomputed on restart");
        let _ = std::fs::remove_dir_all(&d);
    }

    /// #228: a volume presented at 512 says so to every reader, takes a
    /// 512-byte write without disturbing its neighbours, hands the size to
    /// its clones, and keeps it across a restart.
    #[tokio::test]
    async fn a_512_byte_volume_is_512_to_readers_clones_and_restarts() {
        let d = dir();
        let meta = d.join("meta");
        let slot = 4096u64;
        let (boot, clone, plain, path) = {
            let mut mgr = VolumeManager::with_data_dir(slot, meta.clone()).unwrap();
            let (s, p) = file_slab(&d, "a", slot).await;
            mgr.add_slab(s).await;
            let boot = mgr.create_volume_any("boot", 1 << 20).await.unwrap();
            let plain = mgr.create_volume_any("plain", 1 << 20).await.unwrap();
            assert_eq!(mgr.lba(&boot), Some(Lba::DEFAULT), "4096 unless told");
            assert!(mgr.set_lba(boot, 1024).await.is_err(), "only 512 and 4096");
            mgr.set_lba(boot, Lba::BOOT).await.unwrap();

            let dev = mgr.get_volume(&boot).unwrap();
            assert_eq!(dev.block_size(), 512);
            assert_eq!(mgr.get_volume(&plain).unwrap().block_size(), 4096);
            // What an NVMe/TCP host is told: LBADS 9, and the capacity in
            // 512-byte blocks.
            {
                let id = crate::target::nvmeof::admin::identify_namespace(&dev);
                assert_eq!(id[130], 9);
                assert_eq!(u64::from_le_bytes(id[0..8].try_into().unwrap()), (1 << 20) / 512);
            }

            // A one-sector write in the middle of a 4096-byte block.
            dev.write(0, &[0xAAu8; 4096]).await.unwrap();
            dev.write(1024, &[0x55u8; 512]).await.unwrap();
            let mut back = vec![0u8; 4096];
            dev.read(0, &mut back).await.unwrap();
            assert!(back[..1024].iter().all(|&b| b == 0xAA));
            assert!(back[1024..1536].iter().all(|&b| b == 0x55));
            assert!(back[1536..].iter().all(|&b| b == 0xAA));

            mgr.seal_volume(boot, None).await.unwrap();
            let clone = mgr.create_snapshot(boot, "boot-clone").await.unwrap();
            assert_eq!(mgr.lba(&clone), Some(Lba::BOOT), "a clone is read by whoever read its source");
            mgr.persist().await;
            (boot, clone, plain, p)
        };

        let mut mgr = VolumeManager::with_data_dir(slot, meta.clone()).unwrap();
        let dev = FileDevice::open(&path).await.unwrap();
        mgr.add_slab(Slab::open(Arc::new(dev)).await.unwrap()).await;
        mgr.restore().await.unwrap();
        assert_eq!(mgr.lba(&boot), Some(Lba::BOOT), "the size survives a restart");
        assert_eq!(mgr.lba(&clone), Some(Lba::BOOT));
        assert_eq!(mgr.lba(&plain), Some(Lba::DEFAULT));
        let mut back = vec![0u8; 512];
        mgr.get_volume(&clone).unwrap().read(1024, &mut back).await.unwrap();
        assert!(back.iter().all(|&b| b == 0x55));
    }

    /// #890: a disk image written into a plain volume (4096) and sealed. Its
    /// clones, and theirs, are presented at the 512 its GPT was laid in, and
    /// stay so across a restart; a GPT laid at 4096 stays at 4096.
    #[tokio::test]
    async fn a_clone_of_a_sealed_disk_is_presented_at_the_block_its_gpt_was_laid_in() {
        let d = dir();
        let meta = d.join("meta");
        let slot = 4096u64;
        let (golden, boot, path) = {
            let mut mgr = VolumeManager::with_data_dir(slot, meta.clone()).unwrap();
            let (s, p) = file_slab(&d, "a", slot).await;
            mgr.add_slab(s).await;
            let mut made = Vec::new();
            for (name, at) in [("g512", 512u64), ("g4096", 4096)] {
                let id = mgr.create_volume_any(name, 1 << 20).await.unwrap();
                let dev: Arc<dyn BlockDevice> = mgr.get_volume(&id).unwrap();
                let mut head = vec![0u8; 8192];
                head[at as usize..at as usize + 8].copy_from_slice(b"EFI PART");
                dev.write(0, &head).await.unwrap();
                // What the seal verb records.
                let fs = crate::fs::disk::probe(&dev).await;
                let open = mgr.create_snapshot(id, &format!("{name}-open")).await.unwrap();
                assert_eq!(mgr.lba(&open), Some(Lba::DEFAULT), "nothing is known of an unsealed source");
                mgr.seal_volume(id, fs).await.unwrap();
                made.push(id);
            }
            // The host's own golden, then the boot clone, as a claim makes them.
            let host = mgr.create_snapshot(made[0], "hostgolden").await.unwrap();
            mgr.seal_volume(host, None).await.unwrap();
            let boot = mgr.create_snapshot(host, "boot").await.unwrap();
            assert_eq!(mgr.lba(&made[0]), Some(Lba::DEFAULT), "the golden is left as it was made");
            assert_eq!(mgr.lba(&host), Some(Lba::BOOT));
            let dev = mgr.get_volume(&boot).unwrap();
            assert_eq!(dev.block_size(), 512);
            // The GPT header is at the LBA 1 a host is told.
            let id = crate::target::nvmeof::admin::identify_namespace(&dev);
            assert_eq!(id[130], 9);
            let mut lba1 = vec![0u8; 512];
            dev.read(512, &mut lba1).await.unwrap();
            assert_eq!(&lba1[..8], b"EFI PART");
            // A copy across roles, which shares nothing.
            let copy = mgr.copy_volume(made[0], "copy", SlabRole::System).await.unwrap();
            assert_eq!(mgr.lba(&copy), Some(Lba::BOOT));
            let c = mgr.create_snapshot(made[1], "c4096").await.unwrap();
            assert_eq!(mgr.lba(&c), Some(Lba::DEFAULT), "laid at 4096, presented at 4096");
            mgr.persist().await;
            (made[0], boot, p)
        };
        let mut mgr = VolumeManager::with_data_dir(slot, meta).unwrap();
        let dev = FileDevice::open(&path).await.unwrap();
        mgr.add_slab(Slab::open(Arc::new(dev)).await.unwrap()).await;
        mgr.restore().await.unwrap();
        assert_eq!(mgr.lba(&boot), Some(Lba::BOOT));
        let again = mgr.create_snapshot(golden, "again").await.unwrap();
        assert_eq!(mgr.lba(&again), Some(Lba::BOOT), "a golden sealed before this, by its record");
        let _ = std::fs::remove_dir_all(&d);
    }

    /// #151: the tier a claim asked for is a preference that places the
    /// volume's extents on a hot-only node too, is inherited by a clone, and
    /// survives a restart.
    #[tokio::test]
    async fn a_claims_tier_is_kept_by_its_clones_and_across_a_restart() {
        let d = dir();
        let meta = d.join("meta");
        let slot = 4096u64;
        let (cold, clone, plain, path) = {
            let mut mgr = VolumeManager::with_data_dir(slot, meta.clone()).unwrap();
            let (s, p) = file_slab(&d, "a", slot).await;
            mgr.add_slab(s).await;
            let cold = mgr
                .create_volume_with(
                    "cold",
                    1 << 20,
                    CreateOptions { placement: PlacementPolicy::preferring(StorageTier::Cold), ..Default::default() },
                )
                .await
                .unwrap();
            let plain = mgr.create_volume_any("plain", 1 << 20).await.unwrap();
            // Only a hot slab here: placed anyway (a preference, not a refusal).
            mgr.get_volume(&cold).unwrap().write(0, &[3u8; 4096]).await.unwrap();
            assert_eq!(mgr.get_volume_handle(&cold).unwrap().preferred_tier(), StorageTier::Cold);
            mgr.seal_volume(cold, None).await.unwrap();
            let clone = mgr.create_snapshot(cold, "cold-clone").await.unwrap();
            assert_eq!(mgr.get_volume_handle(&clone).unwrap().preferred_tier(), StorageTier::Cold, "inherited");
            mgr.persist().await;
            (cold, clone, plain, p)
        };
        let mut mgr = VolumeManager::with_data_dir(slot, meta.clone()).unwrap();
        let dev = FileDevice::open(&path).await.unwrap();
        mgr.add_slab(Slab::open(Arc::new(dev)).await.unwrap()).await;
        mgr.restore().await.unwrap();
        for (id, tier) in [(cold, StorageTier::Cold), (clone, StorageTier::Cold), (plain, StorageTier::Hot)] {
            assert_eq!(mgr.get_volume_handle(&id).unwrap().preferred_tier(), tier, "{id} after a restart");
        }
        let mut back = vec![0u8; 4096];
        mgr.get_volume(&clone).unwrap().read(0, &mut back).await.unwrap();
        assert!(back.iter().all(|&b| b == 3));
    }

    /// Group snapshots and resets use the prepared refcount path (#829).
    #[tokio::test]
    async fn group_clone_and_reset_share_without_global_guard_io() {
        let d = dir();
        let mut mgr = VolumeManager::with_data_dir(4096, d.join("meta")).unwrap();
        let (slab, _) = file_slab(&d, "a", 4096).await;
        mgr.add_slab(slab).await;
        let a = mgr.create_volume_any("a", 1 << 20).await.unwrap();
        let b = mgr.create_volume_any("b", 1 << 20).await.unwrap();
        mgr.get_volume(&a).unwrap().write(0, &[7; 4096]).await.unwrap();
        mgr.get_volume(&b).unwrap().write(0, &[8; 4096]).await.unwrap();
        let group = mgr.create_snapshots_atomic(&[(a, "a-copy".into()), (b, "b-copy".into())]).await.unwrap();
        let copy = group[0];
        mgr.get_volume(&copy).unwrap().write(0, &[9; 4096]).await.unwrap();
        let stats = mgr.reset_volume(copy, a).await.unwrap();
        assert_eq!(stats.restored, 1);
        let mut data = [0; 4096];
        mgr.get_volume(&copy).unwrap().read(0, &mut data).await.unwrap();
        assert_eq!(data[0], 7);
        mgr.get_volume(&group[1]).unwrap().read(0, &mut data).await.unwrap();
        assert_eq!(data[0], 8);
    }

    /// #76: a sealed volume takes no writes, a clone records its parent and
    /// inherits the filesystem record, and all of it survives a restart.
    #[tokio::test]
    async fn sealing_and_lineage_are_volume_facts_that_survive_a_restart() {
        let d = dir();
        let meta = d.join("meta");
        let slot = 4096u64;
        let (golden, child, grandchild, path) = {
            let mut mgr = VolumeManager::with_data_dir(slot, meta.clone()).unwrap();
            let (s, p) = file_slab(&d, "a", slot).await;
            mgr.add_slab(s).await;
            let golden = mgr.create_volume_any("golden", 1 << 20).await.unwrap();
            mgr.get_volume(&golden).unwrap().write(0, &[7u8; 4096]).await.unwrap();
            let fs = FsInfo {
                kind: "ext4".into(), journal: true, features: None, sixty_four_bit: false,
                metadata_csum: true, csum_seed: true, label: "root".into(),
                uuid: Some(uuid::Uuid::from_u128(0xA0)),
            };
            mgr.seal_volume(golden, Some(fs.clone())).await.unwrap();
            assert!(mgr.is_sealed(&golden));
            let err = mgr.get_volume(&golden).unwrap().write(0, &[1u8; 4096]).await.unwrap_err();
            assert!(err.to_string().contains("sealed"), "{err}");
            assert!(mgr.get_volume(&golden).unwrap().discard(0, 4096).await.is_err());
            assert!(matches!(mgr.shrink_volume(golden, 4096).await, Err(VolumeError::Sealed(_))));
            let sealed_size = mgr.get_volume_handle(&golden).unwrap().capacity_bytes();
            assert!(matches!(mgr.resize_volume(golden, sealed_size + 4096).await, Err(VolumeError::Sealed(_))));
            assert_eq!(mgr.get_volume_handle(&golden).unwrap().capacity_bytes(), sealed_size);

            let child = mgr.create_snapshot(golden, "child").await.unwrap();
            assert_eq!(mgr.parent(&child), Some(golden));
            assert_eq!(mgr.fs_info(&child).unwrap().uuid, fs.uuid, "inherited until stamped");
            assert!(!mgr.is_sealed(&child), "a clone is writable");
            mgr.set_fs_uuid(child, uuid::Uuid::from_u128(0xB0)).await.unwrap();
            let grandchild = mgr.create_snapshot(child, "grandchild").await.unwrap();
            assert_eq!(mgr.lineage(&grandchild), vec![grandchild, child, golden]);
            assert_eq!(mgr.children(&golden), vec![child]);
            mgr.seal_volume(child, None).await.unwrap();
            assert!(matches!(mgr.reset_volume(child, golden).await, Err(VolumeError::Sealed(_))));
            mgr.unseal_volume(child).await.unwrap();
            mgr.persist().await;
            (golden, child, grandchild, p)
        };

        let mut mgr = VolumeManager::with_data_dir(slot, meta.clone()).unwrap();
        let dev = FileDevice::open(&path).await.unwrap();
        mgr.add_slab(Slab::open(Arc::new(dev)).await.unwrap()).await;
        mgr.restore().await.unwrap();
        assert!(mgr.is_sealed(&golden), "sealing survives");
        assert!(!mgr.is_sealed(&child));
        assert_eq!(mgr.lineage(&grandchild), vec![grandchild, child, golden]);
        assert_eq!(mgr.fs_info(&child).unwrap().uuid, Some(uuid::Uuid::from_u128(0xB0)));
        assert_eq!(mgr.fs_info(&grandchild).unwrap().uuid, Some(uuid::Uuid::from_u128(0xB0)), "inherited the stamped one");
        assert!(mgr.get_volume(&golden).unwrap().write(0, &[1u8; 4096]).await.is_err());
        assert_eq!(mgr.find_volume("child").await, Some(child));
        assert_eq!(mgr.find_volume(&golden.0.to_string()).await, Some(golden));

        // Deleting the golden leaves the child's link as a record.
        mgr.delete_volume(golden).await.unwrap();
        assert_eq!(mgr.parent(&child), Some(golden));
        assert_eq!(mgr.lineage(&child), vec![child, golden]);
        let mut buf = vec![0u8; 4096];
        mgr.get_volume(&child).unwrap().read(0, &mut buf).await.unwrap();
        assert!(buf.iter().all(|&b| b == 7), "the clone keeps its refcounted extents");
        let _ = std::fs::remove_dir_all(&d);
    }

    /// Holds the next write inside the device, once armed, until let go.
    struct HoldWrite(Arc<dyn BlockDevice>, Arc<(std::sync::atomic::AtomicBool, tokio::sync::Notify, tokio::sync::Notify)>);

    #[async_trait::async_trait]
    impl BlockDevice for HoldWrite {
        fn id(&self) -> &crate::drive::DeviceId { self.0.id() }
        fn capacity_bytes(&self) -> u64 { self.0.capacity_bytes() }
        fn block_size(&self) -> u32 { self.0.block_size() }
        fn optimal_io_size(&self) -> u32 { self.0.optimal_io_size() }
        fn device_type(&self) -> crate::drive::DriveType { self.0.device_type() }
        async fn read(&self, offset: u64, buf: &mut [u8]) -> crate::drive::DriveResult<usize> { self.0.read(offset, buf).await }
        async fn write(&self, offset: u64, buf: &[u8]) -> crate::drive::DriveResult<usize> {
            if self.1 .0.swap(false, std::sync::atomic::Ordering::SeqCst) {
                self.1 .1.notify_one();
                self.1 .2.notified().await;
            }
            self.0.write(offset, buf).await
        }
        async fn flush(&self) -> crate::drive::DriveResult<()> { self.0.flush().await }
        async fn discard(&self, offset: u64, len: u64) -> crate::drive::DriveResult<()> { self.0.discard(offset, len).await }
    }

    /// #367: a write that found its extent unshared (count one) and is on its
    /// way to the device in place keeps a snapshot waiting until it has
    /// landed. Before, the snapshot shared the slot first and the write
    /// changed it underneath: what the snapshot read changed after it was
    /// taken.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_snapshot_waits_for_an_in_place_write_already_under_way() {
        const SLOT: u64 = 64 * 1024;
        let d = dir();
        let path = d.join("held.bin").display().to_string();
        let file: Arc<dyn BlockDevice> = Arc::new(FileDevice::open_with_capacity(&path, 8 * 1024 * 1024).await.unwrap());
        let hold = Arc::new((std::sync::atomic::AtomicBool::new(false), tokio::sync::Notify::new(), tokio::sync::Notify::new()));
        let dev: Arc<dyn BlockDevice> = Arc::new(HoldWrite(file, hold.clone()));
        let slab = Slab::format(dev, SLOT, StorageTier::Hot).await.unwrap();
        let mut mgr = VolumeManager::new(SLOT);
        mgr.add_slab(slab).await;
        let id = mgr.create_volume_any("v", 4 * SLOT).await.unwrap();
        let v = mgr.get_volume(&id).unwrap();
        v.write(0, &vec![0xAA; SLOT as usize]).await.unwrap();
        v.flush().await.unwrap();
        let mgr = Arc::new(tokio::sync::Mutex::new(mgr));

        hold.0.store(true, std::sync::atomic::Ordering::SeqCst);
        let write = {
            let v = v.clone();
            tokio::spawn(async move { v.write(0, &[0xBB; 4096]).await.unwrap() })
        };
        hold.1.notified().await;
        let snap = {
            let mgr = mgr.clone();
            tokio::spawn(async move { mgr.lock().await.create_snapshot(id, "v-snap").await.unwrap() })
        };
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        assert!(!snap.is_finished(), "the snapshot shared the slot while a write to it in place was under way");
        hold.2.notify_one();
        write.await.unwrap();
        let snap_id = snap.await.unwrap();

        let s = mgr.lock().await.get_volume(&snap_id).unwrap();
        let mut b = vec![0u8; 4096];
        s.read(0, &mut b).await.unwrap();
        assert_eq!(b, vec![0xBB; 4096], "the write landed before the snapshot");
        v.write(0, &[0xCC; 4096]).await.unwrap();
        s.read(0, &mut b).await.unwrap();
        assert_eq!(b, vec![0xBB; 4096], "the snapshot does not change after it was taken");
        let _ = std::fs::remove_dir_all(&d);
    }
}
