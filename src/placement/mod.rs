//! Placement engine — extent-level data placement across storage domains.
//!
//! The placement system manages where data lives. Instead of static RAID arrays
//! where volumes are bound to a fixed set of drives, the placement engine
//! treats each extent independently: data flows toward compute (attraction),
//! replicates for safety, tiers by temperature, and adjusts as devices come
//! and go.
//!
//! # Foundation: Snapshot-Fenced Cold Copies
//!
//! The correctness guarantee starts with cold copies. A cold copy converges to
//! a specific **snapshot** — not to live data. Every extent in the cold copy
//! matches the same point in time. This is the invariant that makes everything
//! else safe: you can't have an inconsistent replica.
//!
//! # Data Flow Model
//!
//! ```text
//! Remote iSCSI ──attraction──▶ Local NVMe (hot, close to CPU)
//!                                    │
//!                              safety replication
//!                                    │
//!                                    ▼
//!                              Local SAS (warm)
//!                                    │
//!                               cold backup
//!                                    │
//!                                    ▼
//!                              Remote archive (cold)
//! ```
//!
//! Each flow is a snapshot-fenced replication stream. The live volume is
//! unaware — all I/O goes through the BlockDevice trait (via ublk), and
//! the placement engine handles replication in the background.

pub mod domain;
pub mod topology;
pub mod cold;

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::sync::Arc;

use uuid::Uuid;

use crate::drive::BlockDevice;
use crate::drive::slab::SlabId;
use crate::drive::slab_registry::SlabRegistry;
use crate::volume::extent::VolumeId;
use crate::placement::domain::{FailureDomain, DEFAULT_RUNG};
use crate::volume::gem::{GlobalExtentMap, Leg, ParityGroup, parity_vext};

/// What a parity slot records as its virtual extent.
fn parity_vext_for(g: &ParityGroup, leg: Leg) -> u64 {
    let i = g.legs.iter().position(|l| *l == leg).unwrap_or(0);
    // The stripe is not carried on the group; the caller passes it through
    // `vext_idx` when it has it. Here we only need the leg index.
    parity_vext(i as u8, 0)
}
use crate::volume::snapshot::snapshot_diff;
use crate::volume::thin::{ThinVolumeHandle, PlacementPolicy};

pub use topology::{StorageTier, Locality, StorageDevice};
pub use cold::{ColdCopy, ReplicationResult, ReplicationError};

/// Errors during extent placement operations.
#[derive(Debug, Clone)]
pub enum PlacementError {
    SlabFull,
    ExtentNotFound { volume_id: VolumeId, vext_idx: u64 },
    SlabNotFound(SlabId),
    NoDestination,
    ReadFailed { slab_id: SlabId, slot_idx: u64, error: String },
    WriteFailed { slab_id: SlabId, slot_idx: u64, error: String },
    Other(String),
    /// The destination would put two legs of one extent on one domain.
    DomainCollision(SlabId),
    /// An I/O is using the slot right now (#239). Nothing moved; try again.
    Busy { slab_id: SlabId, slot_idx: u64 },
    /// The source's slots are another size than the destination's (#156,
    /// #753): an extent fits only a slot of its own size.
    SlotSize { source: SlabId, size: u64, dest: SlabId, dest_size: u64 },
}

impl fmt::Display for PlacementError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            PlacementError::SlabFull => write!(f, "destination slab is full"),
            PlacementError::ExtentNotFound { volume_id, vext_idx } => {
                write!(f, "extent not found: volume {volume_id} vext {vext_idx}")
            }
            PlacementError::SlabNotFound(id) => write!(f, "slab {id} not found"),
            PlacementError::NoDestination => write!(f, "no suitable destination slab"),
            PlacementError::DomainCollision(id) => write!(
                f, "slab {id} shares a failure domain with another leg of the extent"
            ),
            PlacementError::ReadFailed { slab_id, slot_idx, error } => {
                write!(f, "read failed: slab {slab_id} slot {slot_idx}: {error}")
            }
            PlacementError::WriteFailed { slab_id, slot_idx, error } => {
                write!(f, "write failed: slab {slab_id} slot {slot_idx}: {error}")
            }
            PlacementError::Other(e) => write!(f, "{e}"),
            PlacementError::Busy { slab_id, slot_idx } => {
                write!(f, "slab {slab_id} slot {slot_idx} is in use by an I/O; not moved")
            }
            PlacementError::SlotSize { source, size, dest, dest_size } => write!(
                f,
                "slab {source} has {} KiB slots and the destination slab {dest} {} KiB ones: \
                 an extent fits only a slot of its own size",
                size / 1024,
                dest_size / 1024
            ),
        }
    }
}

impl std::error::Error for PlacementError {}

/// An extent of `source` (slots of `size`) that `dest` has no slot for (#753):
/// both slabs and both sizes named, so a flow-over that gives up says why.
fn slot_size_mismatch(
    registry: &SlabRegistry,
    source: SlabId,
    size: u64,
    dest: SlabId,
) -> PlacementError {
    let dest_size = registry.get(&dest).map(|s| s.slot_size()).unwrap_or(0);
    PlacementError::SlotSize { source, size, dest, dest_size }
}

/// Result of migrating a single extent.
pub struct MigrateExtentResult {
    pub volume_id: VolumeId,
    pub vext_idx: u64,
    pub source_slab: SlabId,
    pub dest_slab: SlabId,
    pub dest_slot: u64,
}

/// A slot to read: its device, where it starts, how long it is.
type SourceAt = (Arc<dyn BlockDevice>, u64, u64);

/// Return failed migration destinations without device I/O under the registry
/// guard. Reservations and the allocated bitmap hold them until discard ends.
async fn cancel_unpublished_destinations(
    registry: &crate::lockwatch::TrackedRwLock<SlabRegistry>,
    dest_id: SlabId,
    slots: &[u64],
) {
    if slots.is_empty() { return; }
    let discarder = registry.read().await.get(&dest_id).map(|s| s.unpublished_discarder());
    if let Some(discarder) = discarder {
        discarder.discard(slots).await;
    }
    let finishers = {
        let mut r = registry.write().await;
        let mut finishers = Vec::new();
        for &slot in slots {
            if let Some(slab) = r.get_mut(&dest_id) {
                match slab.cancel_unpublished_after_discard(slot) {
                    Ok(fin) => {
                        r.commit(dest_id, slot);
                        finishers.push(fin);
                    }
                    Err(e) => tracing::warn!(slab = %dest_id, slot, "migration destination cancellation: {e}"),
                }
            }
        }
        finishers
    };
    for fin in finishers {
        if let Err(e) = fin.finish().await {
            tracing::warn!(slab = %dest_id, "migration destination erase entry: {e}");
        }
    }
}

async fn source_owner_offlock(
    registry: &crate::lockwatch::TrackedRwLock<SlabRegistry>,
    source: Leg,
) -> Result<Option<(VolumeId, u64)>, PlacementError> {
    let Some(table) = registry.read().await.get(&source.slab_id).map(|s| s.table()) else {
        return Ok(None);
    };
    for _ in 0..3 {
        let pre = table.read_many(&[source.slot_idx]).await.map_err(|e| PlacementError::ReadFailed {
            slab_id: source.slab_id, slot_idx: source.slot_idx, error: e.to_string(),
        })?;
        let r = registry.read().await;
        let slot = r.get(&source.slab_id)
            .and_then(|s| s.get_slot_preread(source.slot_idx, &pre));
        if pre.epoch != table.epoch() || pre.epoch % 2 != 0 { continue; }
        return Ok(slot.filter(|s| s.state.is_owned())
            .map(|s| (s.volume_id, s.virtual_extent_idx)));
    }
    Err(PlacementError::Busy { slab_id: source.slab_id, slot_idx: source.slot_idx })
}

/// Where a window's time went (#490): reading its sources, writing its
/// copies, reading them back. Reads overlap the writes, so the three can add
/// up to more than the window took.
#[derive(Debug, Clone, Copy, Default)]
pub struct WindowTimes {
    /// From the first source read to the last one's arrival.
    pub read: std::time::Duration,
    /// The destination writes.
    pub write: std::time::Duration,
    /// The read-backs of what was written (#239).
    pub check: std::time::Duration,
}

/// What became of one item of [`PlacementEngine::migrate_window_unlocked`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WindowMove {
    /// Copied to this slot of the destination.
    Moved { dest_slot: u64 },
    /// All zeros: unmapped everywhere instead of copied (#401).
    Zeroed,
}

/// Result of evacuating all extents from a slab.
pub struct EvacuateResult {
    pub slab_id: SlabId,
    pub migrated: u64,
    pub failed: u64,
    /// The extents that could not be moved, and why. An evacuation is run
    /// against a drive that is on its way out, so *which* extents were left
    /// behind is the whole answer: it names what is about to be lost, and a
    /// bare count does not (#67).
    pub failures: Vec<EvacuateFailure>,
}

/// One extent an evacuation could not move.
#[derive(Debug, Clone)]
pub struct EvacuateFailure {
    pub volume_id: VolumeId,
    /// The virtual extent, or the stripe index when `parity` is set.
    pub vext_idx: u64,
    pub parity: bool,
    pub error: String,
}

/// Strategy for rebalancing extents across slabs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RebalanceStrategy {
    /// Move extents from overloaded slabs to underloaded ones.
    EvenDistribution,
    /// Move extents to their preferred tier.
    TierAffinity,
    /// Spread by failure domain at a rung (#71): first separate legs of one
    /// extent or stripe that share a domain (placed before the labels
    /// existed), then even out allocation across the domains — what a node
    /// does after a shelf is added.
    ByFailureDomain { rung: String },
}

/// Result of a rebalance operation.
#[derive(Debug, Clone, Copy)]
pub struct RebalanceResult {
    pub moved: u64,
    pub skipped: u64,
    pub failed: u64,
}

/// The placement engine — manages cold copies and replication streams.
///
/// Currently focused on snapshot-fenced cold copies. Future iterations
/// will add: device attraction (hot migration toward compute), organic
/// RAID level transitions, and tiered data flow.
pub struct PlacementEngine {
    /// Available storage devices, indexed by ID.
    devices: HashMap<Uuid, StorageDevice>,
    /// Cold copies, indexed by cold copy ID.
    cold_copies: HashMap<Uuid, ColdCopy>,
    /// Volume → list of cold copy IDs.
    volume_copies: HashMap<VolumeId, Vec<Uuid>>,
    /// Source slots a migration has stopped referencing but has not yet freed.
    ///
    /// See `move_slot`: the free is owed until the map that no longer names
    /// the slot is on disk, because a slot table and a map that disagree
    /// across a crash is a volume with a hole in it. `release_owed` pays them.
    owed: std::sync::Mutex<Vec<(SlabId, u64)>>,
}

impl PlacementEngine {
    /// Create a new placement engine.
    pub fn new() -> Self {
        PlacementEngine {
            devices: HashMap::new(),
            cold_copies: HashMap::new(),
            volume_copies: HashMap::new(),
            owed: std::sync::Mutex::new(Vec::new()),
        }
    }

    /// Free the source slots of migrations whose map is now durable.
    ///
    /// **Call this only after persisting the map**, never before. Called
    /// early it reintroduces exactly the failure it exists to prevent: a slot
    /// table that says "free" and a map on disk that still points there.
    ///
    /// Returns how many were released. A slot that will not free is logged
    /// and dropped from the list — it is leaked capacity, which is the mild
    /// half of this trade and never a reason to stop.
    pub async fn release_owed(&self, registry: &mut SlabRegistry) -> usize {
        let owed: Vec<(SlabId, u64)> = {
            let mut held = self.owed.lock().unwrap();
            std::mem::take(&mut *held)
        };
        let mut freed = 0;
        for (slab_id, slot_idx) in owed {
            if let Some(slab) = registry.get_mut(&slab_id) {
                match slab.free(slot_idx).await {
                    Ok(_) => freed += 1,
                    Err(e) => tracing::warn!(
                        slab = %slab_id, slot = slot_idx,
                        "migration could not release the source extent: {e}"
                    ),
                }
            }
        }
        freed
    }

    /// How many source slots are waiting on a durable map.
    pub fn owed_count(&self) -> usize {
        self.owed.lock().unwrap().len()
    }

    /// Register a storage device with the placement engine.
    pub fn add_device(&mut self, device: StorageDevice) -> Uuid {
        let id = device.id;
        tracing::info!("placement: registered device {}", device);
        self.devices.insert(id, device);
        id
    }

    /// Remove a storage device.
    pub fn remove_device(&mut self, id: Uuid) -> Option<StorageDevice> {
        let dev = self.devices.remove(&id);
        if let Some(ref d) = dev {
            tracing::info!("placement: removed device {}", d.name);
        }
        dev
    }

    /// List all registered devices.
    pub fn devices(&self) -> impl Iterator<Item = &StorageDevice> {
        self.devices.values()
    }

    /// Create a cold copy of a volume, targeting a snapshot.
    ///
    /// The cold copy will converge to the given snapshot once `replicate()`
    /// is called. The target device must have enough capacity for the volume.
    #[allow(clippy::too_many_arguments)]
    pub fn create_cold_copy(
        &mut self,
        volume_id: VolumeId,
        target: Arc<dyn BlockDevice>,
        target_snapshot: VolumeId,
        total_extents: u64,
        extent_size: u64,
        tier: StorageTier,
        locality: Locality,
    ) -> Uuid {
        let cold = ColdCopy::new(
            volume_id,
            target,
            target_snapshot,
            total_extents,
            extent_size,
            tier,
            locality,
        );
        let id = cold.id();
        tracing::info!(
            "placement: created cold copy {} for volume {} → snapshot {}",
            id, volume_id, target_snapshot,
        );
        self.volume_copies
            .entry(volume_id)
            .or_default()
            .push(id);
        self.cold_copies.insert(id, cold);
        id
    }

    /// Get a cold copy by ID.
    pub fn get_cold_copy(&self, id: &Uuid) -> Option<&ColdCopy> {
        self.cold_copies.get(id)
    }

    /// Get a mutable cold copy by ID.
    pub fn get_cold_copy_mut(&mut self, id: &Uuid) -> Option<&mut ColdCopy> {
        self.cold_copies.get_mut(id)
    }

    /// List cold copies for a volume.
    pub fn volume_cold_copies(&self, volume_id: &VolumeId) -> Vec<&ColdCopy> {
        self.volume_copies
            .get(volume_id)
            .map(|ids| {
                ids.iter()
                    .filter_map(|id| self.cold_copies.get(id))
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Replicate a cold copy from its target snapshot.
    ///
    /// Reads unsynced extents from the snapshot and writes them to the
    /// cold copy's target device. Returns when all extents are synced
    /// or the shutdown signal fires.
    pub async fn replicate(
        &mut self,
        cold_copy_id: &Uuid,
        snapshot: &dyn BlockDevice,
        rate_limit: Option<u64>,
        shutdown: &tokio::sync::watch::Receiver<bool>,
    ) -> Result<ReplicationResult, ReplicationError> {
        let cold = self.cold_copies.get_mut(cold_copy_id)
            .ok_or_else(|| ReplicationError::ReadFailed {
                extent_idx: 0,
                error: "cold copy not found".into(),
            })?;

        cold::replicate(snapshot, cold, rate_limit, shutdown).await
    }

    /// Advance a cold copy to a new snapshot using incremental diff.
    ///
    /// Computes which extents changed between the old and new snapshot,
    /// marks only those as needing re-sync, then replicates just the delta.
    pub async fn advance_cold_copy(
        &mut self,
        cold_copy_id: &Uuid,
        old_snapshot: &ThinVolumeHandle,
        new_snapshot: &ThinVolumeHandle,
        new_snapshot_device: &dyn BlockDevice,
        rate_limit: Option<u64>,
        shutdown: &tokio::sync::watch::Receiver<bool>,
    ) -> Result<ReplicationResult, ReplicationError> {
        let old_id = old_snapshot.volume_id();
        let new_snap_id = new_snapshot.volume_id();

        // Compute diff via GEM
        let changed = {
            let gem = new_snapshot.gem().read().await;
            snapshot_diff(&gem, old_id, new_snap_id)
        };

        tracing::info!(
            "placement: advancing cold copy {}: {} extents changed",
            cold_copy_id, changed.len(),
        );

        // Advance state
        let cold = self.cold_copies.get_mut(cold_copy_id)
            .ok_or_else(|| ReplicationError::ReadFailed {
                extent_idx: 0,
                error: "cold copy not found".into(),
            })?;
        cold.advance_to(new_snap_id, &changed);

        // Replicate only the delta
        cold::replicate(new_snapshot_device, cold, rate_limit, shutdown).await
    }

    /// Remove a cold copy.
    pub fn remove_cold_copy(&mut self, id: &Uuid) -> Option<ColdCopy> {
        if let Some(cold) = self.cold_copies.remove(id) {
            if let Some(ids) = self.volume_copies.get_mut(&cold.volume_id()) {
                ids.retain(|cid| cid != id);
            }
            Some(cold)
        } else {
            None
        }
    }

    // ── Extent-level placement operations ──────────────────────────────

    /// Migrate a single extent from one slab to another.
    ///
    /// Moves the extent's **primary** leg; `migrate_leg` moves a named one.
    /// If `dest_slab_id` is None, picks the best slab for the given tier
    /// (excluding the source and the domains of the extent's other legs).
    pub async fn migrate_extent(
        &self,
        gem: &mut GlobalExtentMap,
        registry: &mut SlabRegistry,
        volume_id: VolumeId,
        vext_idx: u64,
        dest_slab_id: Option<SlabId>,
    ) -> Result<MigrateExtentResult, PlacementError> {
        let from = gem.lookup(volume_id, vext_idx)
            .ok_or(PlacementError::ExtentNotFound { volume_id, vext_idx })?
            .slab_id;
        self.migrate_leg(gem, registry, volume_id, vext_idx, from, dest_slab_id).await
    }

    /// [`migrate_leg`](Self::migrate_leg) for a caller that already holds the
    /// slot's fence (#239): it waited for the volume's I/O on the slot
    /// *before* taking the map and the registry, which is the only way a
    /// move of a live volume is sure to get its turn. The leg the guard
    /// covers must still be the one on `from_slab`, or the extent moved
    /// meanwhile and this reports `Busy`.
    #[allow(clippy::too_many_arguments)]
    pub async fn migrate_leg_fenced(
        &self,
        gem: &mut GlobalExtentMap,
        registry: &mut SlabRegistry,
        volume_id: VolumeId,
        vext_idx: u64,
        from_slab: SlabId,
        dest_slab_id: Option<SlabId>,
        fence: &crate::volume::fence::Exclusive,
    ) -> Result<MigrateExtentResult, PlacementError> {
        self.migrate_leg_held(gem, registry, volume_id, vext_idx, from_slab, dest_slab_id, Some(fence)).await
    }

    /// Move the leg of `(volume, extent)` that lives on `from_slab` to another
    /// slab, keeping every other leg where it is.
    ///
    /// Reads the slot, allocates a slot in the destination, writes the data,
    /// then rewrites **every** map that named the old slot — a golden and its
    /// clones share the physical slot, and all of them must follow — and
    /// frees the old slot outright, since nothing references it any more.
    /// The destination is kept off the domains of the extent's other legs, so
    /// a move never collapses a mirror onto one drive.
    pub async fn migrate_leg(
        &self,
        gem: &mut GlobalExtentMap,
        registry: &mut SlabRegistry,
        volume_id: VolumeId,
        vext_idx: u64,
        from_slab: SlabId,
        dest_slab_id: Option<SlabId>,
    ) -> Result<MigrateExtentResult, PlacementError> {
        self.migrate_leg_held(gem, registry, volume_id, vext_idx, from_slab, dest_slab_id, None).await
    }

    #[allow(clippy::too_many_arguments)]
    async fn migrate_leg_held(
        &self,
        gem: &mut GlobalExtentMap,
        registry: &mut SlabRegistry,
        volume_id: VolumeId,
        vext_idx: u64,
        from_slab: SlabId,
        dest_slab_id: Option<SlabId>,
        fence: Option<&crate::volume::fence::Exclusive>,
    ) -> Result<MigrateExtentResult, PlacementError> {
        let loc = gem.lookup(volume_id, vext_idx)
            .ok_or(PlacementError::ExtentNotFound { volume_id, vext_idx })?
            .clone();
        let old = loc.leg_on(from_slab)
            .ok_or(PlacementError::ExtentNotFound { volume_id, vext_idx })?;
        let others: Vec<FailureDomain> = loc
            .legs()
            .filter(|l| *l != old)
            .map(|l| registry.domain_of(&l.slab_id))
            .collect();
        let new = self
            .move_slot(
                gem,
                registry,
                volume_id,
                vext_idx,
                old,
                loc.ref_count,
                Self::moved_generation(loc.generation, old == loc.primary()),
                &others,
                dest_slab_id,
                fence,
            )
            .await?;
        Ok(MigrateExtentResult {
            volume_id,
            vext_idx,
            source_slab: old.slab_id,
            dest_slab: new.slab_id,
            dest_slot: new.slot_idx,
        })
    }

    /// Move one parity leg of a stripe off `from_slab`.
    pub async fn migrate_parity_leg(
        &self,
        gem: &mut GlobalExtentMap,
        registry: &mut SlabRegistry,
        volume_id: VolumeId,
        stripe: u64,
        from_slab: SlabId,
        dest_slab_id: Option<SlabId>,
    ) -> Result<MigrateExtentResult, PlacementError> {
        let g = gem.lookup_parity(volume_id, stripe)
            .ok_or(PlacementError::ExtentNotFound { volume_id, vext_idx: stripe })?
            .clone();
        let old = g.legs.iter().copied().find(|l| l.slab_id == from_slab)
            .ok_or(PlacementError::ExtentNotFound { volume_id, vext_idx: stripe })?;
        let mut others: Vec<FailureDomain> = g
            .legs
            .iter()
            .filter(|l| **l != old)
            .map(|l| registry.domain_of(&l.slab_id))
            .collect();
        // Keep parity off the stripe's data members too.
        for vext in g.members(stripe) {
            if let Some(l) = gem.lookup(volume_id, vext) {
                for leg in l.legs() {
                    others.push(registry.domain_of(&leg.slab_id));
                }
            }
        }
        let new = self
            .move_slot(gem, registry, volume_id, parity_vext_for(&g, old), old, g.ref_count, g.generation, &others, dest_slab_id, None)
            .await?;
        Ok(MigrateExtentResult {
            volume_id,
            vext_idx: stripe,
            source_slab: old.slab_id,
            dest_slab: new.slab_id,
            dest_slot: new.slot_idx,
        })
    }

    /// The physical move behind `migrate_leg` and `migrate_parity_leg`.
    /// `vext_idx` is what the destination slot records as its extent — a
    /// parity leg records its tagged index.
    #[allow(clippy::too_many_arguments)]
    /// The generation a moved leg's new slot is allocated at (#277).
    ///
    /// A moved primary takes `generation + 1`, which is what
    /// [`GlobalExtentMap::rewrite_legs`] gives the map that names it. Until the
    /// persist that records the move, the durable record names the source at
    /// `generation`; a write to the extent lands in place on the new slot and
    /// its fsync publishes the slot's entry. At equal generations restore kept
    /// the record's slot, the source, and lost that write; one higher, the slot
    /// table is provably newer and restore takes the new slot. Without a write
    /// the two hold the same bytes, so either is right.
    ///
    /// A mirror or parity leg keeps its generation: the legs of an extent (or
    /// of a stripe) are told apart from a stale copy by sharing one.
    ///
    /// `MOVE_SAME_GEN_277=1`: the old rule, for showing the test fails without it.
    pub(crate) fn moved_generation(generation: u64, is_primary: bool) -> u64 {
        if is_primary && std::env::var_os("MOVE_SAME_GEN_277").is_none() {
            generation + 1
        } else {
            generation
        }
    }

    async fn move_slot(
        &self,
        gem: &mut GlobalExtentMap,
        registry: &mut SlabRegistry,
        volume_id: VolumeId,
        vext_idx: u64,
        old: Leg,
        ref_count: u32,
        generation: u64,
        keep_apart_from: &[FailureDomain],
        dest_slab_id: Option<SlabId>,
        fence: Option<&crate::volume::fence::Exclusive>,
    ) -> Result<Leg, PlacementError> {
        let source_slab_id = old.slab_id;
        let source_slot_idx = old.slot_idx;

        // Legacy callers already hold the GEM and registry write guards.
        // Never wait for a seal behind those guards: seal persistence needs
        // the GEM. Refuse this move and let its caller retry after sealing.
        let _seal = crate::volume::thin::shared_map_seal_gate()
            .try_read()
            .map_err(|_| PlacementError::Busy { slab_id: source_slab_id, slot_idx: source_slot_idx })?;

        // No I/O on the slot while it is copied and the maps are rewritten
        // (#239): a write after the copy would be lost, and a read after the
        // source is freed reads a discarded slot. A caller holding the map
        // and the registry cannot wait for the fence (an I/O holding it may
        // be waiting for them), so it only tries.
        let _tried;
        match fence {
            Some(f) if f.covers(old) => {}
            _ => {
                _tried = crate::volume::fence::try_exclusive(old).ok_or(PlacementError::Busy {
                    slab_id: source_slab_id,
                    slot_idx: source_slot_idx,
                })?;
            }
        }

        // Read data from source slot
        let slot_size = registry.get(&source_slab_id)
            .ok_or(PlacementError::SlabNotFound(source_slab_id))?
            .slot_size();
        let mut data = vec![0u8; slot_size as usize];

        registry.get(&source_slab_id)
            .ok_or(PlacementError::SlabNotFound(source_slab_id))?
            .read_slot(source_slot_idx, 0, &mut data)
            .await
            .map_err(|e| PlacementError::ReadFailed {
                slab_id: source_slab_id,
                slot_idx: source_slot_idx,
                error: e.to_string(),
            })?;

        // Pick destination slab
        let dest_id = match dest_slab_id {
            Some(id) => {
                // Verify it exists and has space
                let slab = registry.get(&id)
                    .ok_or(PlacementError::SlabNotFound(id))?;
                if slab.free_slots() == 0 {
                    return Err(PlacementError::SlabFull);
                }
                if registry.collides(&id, keep_apart_from, DEFAULT_RUNG) {
                    return Err(PlacementError::DomainCollision(id));
                }
                if registry.is_quarantined(&id) {
                    return Err(PlacementError::NoDestination);
                }
                // An extent fits only a slot of its size (#156).
                let size = registry.get(&source_slab_id).map(|s| s.slot_size()).unwrap_or(0);
                if !registry.size_ok(&id, size) {
                    return Err(slot_size_mismatch(registry, source_slab_id, size, id));
                }
                id
            }
            None => {
                // Pick best slab on the same tier, excluding source
                let source_tier = registry.get(&source_slab_id)
                    .ok_or(PlacementError::SlabNotFound(source_slab_id))?
                    .tier();
                self.best_slab_excluding(registry, source_tier, source_slab_id, keep_apart_from)?
            }
        };

        // Allocate slot in destination slab, recorded as the same extent so
        // the slot-table fallback agrees with the map, at the generation the
        // caller worked out for it (`moved_generation`, #277) — and as the
        // source slot's own owner (#370). A shared slot belongs to the volume
        // that wrote it (a golden); moved through a clone's map it used to be
        // recorded as the clone's, and once the clone wrote that extent
        // (copy-on-write, the count down to one) every restore took the
        // golden's mapping for a stale one and dropped it.
        let (own_vol, own_vext) = match registry.get(&source_slab_id) {
            Some(s) => s.owner(source_slot_idx).await.unwrap_or((volume_id, vext_idx)),
            None => (volume_id, vext_idx),
        };
        let dest_slot = registry.get_mut(&dest_id)
            .ok_or(PlacementError::SlabNotFound(dest_id))?
            .allocate_deferred(own_vol, own_vext, generation)
            .await
            .map_err(|_| PlacementError::SlabFull)?;

        // Write data to destination slot
        registry.get(&dest_id)
            .ok_or(PlacementError::SlabNotFound(dest_id))?
            .write_slot(dest_slot, 0, &data)
            .await
            .map_err(|e| PlacementError::WriteFailed {
                slab_id: dest_id,
                slot_idx: dest_slot,
                error: e.to_string(),
            })?;
        // Read back before any map names the copy (#239). A copy that does
        // not read back as what was read is refused here, where the source
        // still holds the data, rather than found by a filesystem later.
        let mut check = vec![0u8; data.len()];
        let back = registry.get(&dest_id)
            .ok_or(PlacementError::SlabNotFound(dest_id))?
            .read_slot(dest_slot, 0, &mut check)
            .await;
        if !matches!(back, Ok(n) if n == data.len()) || check != data {
            if let Some(slab) = registry.get_mut(&dest_id) {
                let _ = slab.free(dest_slot).await;
            }
            return Err(PlacementError::WriteFailed {
                slab_id: dest_id,
                slot_idx: dest_slot,
                error: match back {
                    Err(e) => format!("reading the copy back: {e}"),
                    Ok(n) if n != data.len() => {
                        format!("the copy reads back {n} of {} bytes", data.len())
                    }
                    Ok(_) => {
                        let at = check.iter().zip(&data).position(|(a, b)| a != b).unwrap_or(0);
                        format!("the copy reads back different from the source at byte {at}")
                    }
                },
            });
        }
        // Its entry is published at the destination's next flush, after the
        // data it names (#171).
        if let Some(slab) = registry.get(&dest_id) {
            slab.confirm(dest_slot);
        }

        // A shared slot stays shared: the new slot carries the same count.
        // Published with the slot's entry at the next sync, not a table
        // write for each share (#723).
        if ref_count > 1 {
            if let Some(slab) = registry.get_mut(&dest_id) {
                if let Err(e) = slab.carry_shares(dest_slot, ref_count).await {
                    tracing::warn!(
                        volume = %volume_id, slab = %dest_id, slot = dest_slot,
                        "could not carry the share count to the moved slot: {e}"
                    );
                }
            }
        }

        // Every map that named the old slot now names the new one.
        let new = Leg::new(dest_id, dest_slot);
        let mut moves = HashMap::new();
        moves.insert(old, new);
        gem.rewrite_legs(&moves);

        // **The source is not freed here.** It is owed, and paid once the map
        // that no longer names it is on disk.
        //
        // A slot table is written to the slab the moment a slot is allocated
        // or freed; the map that says which extent lives in which slot is in
        // memory until something persists it. Freeing the source here made
        // those two disagree across a crash: the slot table said "source
        // free, destination allocated" and the persisted map still pointed at
        // the source, so the extent had no home. A machine power-cycled during
        // a migration came back with twelve volumes reporting
        //
        //   EXT4-fs error (device ublkb3): ext4_lookup:1787: inode #16385:
        //       iget: checksum invalid
        //
        // and thousands of "slot table is newer than the record, taking it" —
        // goldens and data volumes alike, because a flow-over touches both.
        //
        // Deferring the free makes every interruption survivable, in either
        // direction. Crash before the map is persisted: it still names the
        // source, the source is still allocated, the volume is whole, and the
        // destination slot is an unreferenced leak. Crash after: the map names
        // the destination, which holds the data, and the source is the leak. A
        // leaked slot is capacity to reclaim; a torn map is a filesystem.
        self.owed.lock().unwrap().push((source_slab_id, source_slot_idx));

        Ok(new)
    }

    /// Move the leg of `(volume, extent)` on `from_slab` to `dest`, holding
    /// the map and the registry only to allocate and to publish (#269).
    ///
    /// [`move_slot`](Self::move_slot) reads the source, writes the copy and
    /// reads it back with both write locks held. For a flow-over that is a
    /// round trip to the appliance and two I/Os on a spinning disk per
    /// extent, thousands of times, and every volume's I/O and every API call
    /// that touches the map or the registry queued behind each one: on the
    /// Dell (11.78) template clones and volume listings timed out at 60 s for
    /// the whole install.
    ///
    /// The slot fence (`fence`, held exclusively on the source slot by the
    /// caller) is what keeps I/O off the slot while it is copied, as it did
    /// for `move_slot` (#239); the global locks were never needed for the
    /// copy itself. Here they are taken twice, briefly:
    ///
    /// 1. the registry, to allocate the destination slot (reserved, so the
    ///    extent collector does not take it while it is unmapped);
    /// 2. the map and the registry, to publish — after checking the extent
    ///    still names the source (a delete or a discard may have released it
    ///    meanwhile; the copy is given back then) and carrying the source
    ///    slot's share count as the slab has it now.
    ///
    /// The source is owed, as in `move_slot`: freed once the map that no
    /// longer names it is on disk.
    pub async fn migrate_leg_unlocked(
        &self,
        gem: &crate::lockwatch::TrackedRwLock<GlobalExtentMap>,
        registry: &crate::lockwatch::TrackedRwLock<SlabRegistry>,
        volume_id: VolumeId,
        vext_idx: u64,
        old: Leg,
        dest_id: SlabId,
        fence: &crate::volume::fence::Exclusive,
    ) -> Result<MigrateExtentResult, PlacementError> {
        if !fence.covers(old) {
            return Err(PlacementError::Busy { slab_id: old.slab_id, slot_idx: old.slot_idx });
        }
        let generation = {
            let g = gem.read().await;
            let loc = g
                .lookup(volume_id, vext_idx)
                .ok_or(PlacementError::ExtentNotFound { volume_id, vext_idx })?;
            if loc.leg_on(old.slab_id) != Some(old) {
                return Err(PlacementError::ExtentNotFound { volume_id, vext_idx });
            }
            Self::moved_generation(loc.generation, old == loc.primary())
        };

        // The source's device and where the slot is on it, then no lock.
        let (src_dev, src_at, slot_size) = {
            let r = registry.read().await;
            let src = r.get(&old.slab_id).ok_or(PlacementError::SlabNotFound(old.slab_id))?;
            let size = src.slot_size();
            (src.device().clone(), src.data_offset() + old.slot_idx * size, size)
        };
        let mut data = vec![0u8; slot_size as usize];
        let read_err = |e: String| PlacementError::ReadFailed {
            slab_id: old.slab_id,
            slot_idx: old.slot_idx,
            error: e,
        };
        match src_dev.read_uncached(src_at, &mut data).await {
            Ok(n) if n == data.len() => {}
            Ok(n) => return Err(read_err(format!("read {n} of {} bytes", data.len()))),
            Err(e) => return Err(read_err(e.to_string())),
        }

        // The source slot's owner (#370): the moved slot is recorded as the
        // volume that wrote it, whichever map's extent asked for the move.
        let owner = source_owner_offlock(registry, old).await?.unwrap_or((volume_id, vext_idx));

        // 1. Allocate, briefly.
        let (dest_slot, dest_dev, dest_at) = {
            let mut r = registry.write().await;
            let slab = r.get(&dest_id).ok_or(PlacementError::SlabNotFound(dest_id))?;
            if slab.free_slots() == 0 {
                return Err(PlacementError::SlabFull);
            }
            if r.is_quarantined(&dest_id) {
                return Err(PlacementError::NoDestination);
            }
            // An extent fits only a slot of its size (#156).
            let size = r.get(&old.slab_id).map(|s| s.slot_size()).unwrap_or(0);
            if !r.size_ok(&dest_id, size) {
                return Err(slot_size_mismatch(&r, old.slab_id, size, dest_id));
            }
            let slab = r.get_mut(&dest_id).ok_or(PlacementError::SlabNotFound(dest_id))?;
            let slot = slab
                .allocate_deferred(owner.0, owner.1, generation)
                .await
                .map_err(|_| PlacementError::SlabFull)?;
            let at = slab.data_offset() + slot as u64 * slab.slot_size();
            let dev = slab.device().clone();
            r.reserve(dest_id, slot);
            (slot, dev, at)
        };
        let give_back = |why: PlacementError| async move {
            cancel_unpublished_destinations(registry, dest_id, &[dest_slot]).await;
            Err(why)
        };

        // The copy, with only the fence held, and read back before any map
        // names it (#239).
        let write_err = |e: String| PlacementError::WriteFailed { slab_id: dest_id, slot_idx: dest_slot, error: e };
        match dest_dev.write(dest_at, &data).await {
            Ok(n) if n == data.len() => {}
            Ok(n) => return give_back(write_err(format!("wrote {n} of {} bytes", data.len()))).await,
            Err(e) => return give_back(write_err(e.to_string())).await,
        }
        let mut check = vec![0u8; data.len()];
        match dest_dev.read_uncached(dest_at, &mut check).await {
            Ok(n) if n == data.len() && check == data => {}
            Ok(n) if n != data.len() => {
                return give_back(write_err(format!("the copy reads back {n} of {} bytes", data.len()))).await
            }
            Ok(_) => {
                let at = check.iter().zip(&data).position(|(a, b)| a != b).unwrap_or(0);
                return give_back(write_err(format!("the copy reads back different from the source at byte {at}")))
                    .await;
            }
            Err(e) => return give_back(write_err(format!("reading the copy back: {e}"))).await,
        }

        // 2. Publish, briefly. A table read is made before the guards, and
        // an epoch change retries outside them (#825).
        let Some(table) = registry.read().await.get(&old.slab_id).map(|s| s.table()) else {
            return give_back(PlacementError::SlabNotFound(old.slab_id)).await;
        };
        for _ in 0..3 {
            let pre = match table.read_many(&[old.slot_idx]).await {
                Ok(pre) => pre,
                Err(e) => return give_back(read_err(e.to_string())).await,
            };
            let _seal = crate::volume::thin::shared_map_seal_gate().read().await;
            let mut g = gem.write().await;
            let mut r = registry.write().await;
            if pre.epoch != table.epoch() || pre.epoch % 2 != 0 {
                drop(r);
                drop(g);
                continue;
            }
            let still = g.lookup(volume_id, vext_idx).and_then(|l| l.leg_on(old.slab_id)) == Some(old);
            let shares = r.get(&old.slab_id)
                .and_then(|s| s.get_slot_preread(old.slot_idx, &pre))
                .filter(|s| s.state.is_owned()).map(|s| s.ref_count)
                // A resumed flow-over opens a fresh clone of the claim. Its
                // slot table can predate writes whose durable map lives on
                // the local disk. That map is the authority for the count;
                // the source bytes were read and checked above.
                .or_else(|| g.lookup(volume_id, vext_idx).map(|l| l.ref_count));
            if pre.epoch != table.epoch() {
                drop(r);
                drop(g);
                continue;
            }
            if !still || shares.is_none() {
                drop(r);
                drop(g);
                return give_back(PlacementError::ExtentNotFound { volume_id, vext_idx }).await;
            }
            r.commit(dest_id, dest_slot);
            let Some(slab) = r.get_mut(&dest_id) else {
                drop(r);
                drop(g);
                return give_back(PlacementError::SlabNotFound(dest_id)).await;
            };
            slab.confirm(dest_slot);
            if let Err(e) = slab.carry_shares_pending(dest_slot, shares.unwrap()) {
                tracing::warn!(volume = %volume_id, slab = %dest_id, slot = dest_slot,
                    "could not carry the share count to the moved slot: {e}");
            }
            let mut moves = HashMap::new();
            moves.insert(old, Leg::new(dest_id, dest_slot));
            g.rewrite_legs(&moves);
            self.owed.lock().unwrap().push((old.slab_id, old.slot_idx));
            return Ok(MigrateExtentResult {
                volume_id, vext_idx, source_slab: old.slab_id, dest_slab: dest_id, dest_slot,
            });
        }
        give_back(PlacementError::Busy { slab_id: old.slab_id, slot_idx: old.slot_idx }).await
    }

    /// Move a window of legs to `dest` the way a slow disk wants them (#401,
    /// #490): the sources read in parallel and, as they arrive, written in
    /// slot order as runs of up to `run_bytes` (one write and one read-back
    /// each, not one per extent) while the later sources are still being
    /// read, then published with one sweep of the maps. A source that reads
    /// as all zeros is not copied: its slot is unmapped from every map naming
    /// it (an unmapped extent reads as zeros), where every reference is that
    /// slot alone.
    ///
    /// Each item carries the exclusive fence on its source slot, held by the
    /// caller until this returns (#239), as for [`migrate_leg_unlocked`].
    /// The locks are taken as there: the registry to allocate, the map and
    /// the registry to publish. Every source moved or unmapped is owed, freed
    /// once the map that no longer names it is on disk.
    ///
    /// `read_back`: each run is read back before any map names it (#239).
    /// A flow-over whose sources are held for #412's validation does without
    /// (#490): the validation compares every moved extent with the appliance
    /// before anything is let go, and on a disk-bound destination the
    /// read-back was half the copy's time.
    ///
    /// Returns one outcome per item, in the order given, and where the time
    /// went.
    pub async fn migrate_window_unlocked(
        &self,
        gem: &crate::lockwatch::TrackedRwLock<GlobalExtentMap>,
        registry: &crate::lockwatch::TrackedRwLock<SlabRegistry>,
        items: &[(VolumeId, u64, Leg, &crate::volume::fence::Exclusive)],
        dest_id: SlabId,
        run_bytes: u64,
        reads_at_once: usize,
        read_back: bool,
    ) -> (Vec<Result<WindowMove, PlacementError>>, WindowTimes) {
        use futures_util::StreamExt;
        let n = items.len();
        let mut out: Vec<Option<Result<WindowMove, PlacementError>>> = (0..n).map(|_| None).collect();
        let mut times = WindowTimes::default();

        // Which items still name their source, and the generation a move
        // records.
        let mut gens = vec![0u64; n];
        {
            let g = gem.read().await;
            for (i, (vol, vext, old, fence)) in items.iter().enumerate() {
                if !fence.covers(*old) {
                    out[i] = Some(Err(PlacementError::Busy { slab_id: old.slab_id, slot_idx: old.slot_idx }));
                    continue;
                }
                match g.lookup(*vol, *vext) {
                    Some(loc) if loc.leg_on(old.slab_id) == Some(*old) => {
                        gens[i] = Self::moved_generation(loc.generation, *old == loc.primary());
                    }
                    _ => out[i] = Some(Err(PlacementError::ExtentNotFound { volume_id: *vol, vext_idx: *vext })),
                }
            }
        }

        let sources: Vec<Option<SourceAt>> = {
            let r = registry.read().await;
            items
                .iter()
                .map(|(_, _, old, _)| {
                    r.get(&old.slab_id).map(|s| {
                        let size = s.slot_size();
                        (s.device().clone(), s.data_offset() + old.slot_idx * size, size)
                    })
                })
                .collect()
        };
        let (dest_dev, data_offset, slot_size) = {
            let r = registry.read().await;
            match r.get(&dest_id) {
                Some(slab) => (slab.device().clone(), slab.data_offset(), slab.slot_size()),
                None => {
                    for o in out.iter_mut().filter(|o| o.is_none()) {
                        *o = Some(Err(PlacementError::SlabNotFound(dest_id)));
                    }
                    return (out.into_iter().map(|o| o.unwrap_or(Err(PlacementError::NoDestination))).collect(), times);
                }
            }
        };
        let todo: Vec<usize> = (0..n).filter(|i| out[*i].is_none()).collect();

        // The sources, in parallel (each is a round trip to the appliance),
        // with no lock held, handed to the writer as each arrives.
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<(usize, Result<Vec<u8>, PlacementError>)>();
        let reader = async {
            let t = std::time::Instant::now();
            futures_util::stream::iter(todo)
                .map(|i| {
                    let src = sources[i].clone();
                    let old = items[i].2;
                    async move {
                        let Some((dev, at, size)) = src else {
                            return (i, Err(PlacementError::SlabNotFound(old.slab_id)));
                        };
                        let mut buf = vec![0u8; size as usize];
                        let err = |e: String| PlacementError::ReadFailed { slab_id: old.slab_id, slot_idx: old.slot_idx, error: e };
                        match dev.read_uncached(at, &mut buf).await {
                            Ok(got) if got == buf.len() => (i, Ok(buf)),
                            Ok(got) => (i, Err(err(format!("read {got} of {} bytes", buf.len())))),
                            Err(e) => (i, Err(err(e.to_string()))),
                        }
                    }
                })
                .buffer_unordered(reads_at_once.max(1))
                .for_each(|m| {
                    let _ = tx.send(m);
                    std::future::ready(())
                })
                .await;
            drop(tx);
            t.elapsed()
        };

        // The writer: whatever has arrived, a run's worth at a time, and a
        // run never more than half the window, so the later half's sources
        // are read while the first half is written.
        // `STORMBLOCK_FLOW_OVERLAP=0`: the whole window read first, as
        // before, for measuring.
        let overlap = std::env::var("STORMBLOCK_FLOW_OVERLAP").map(|v| v.trim() != "0").unwrap_or(true);
        let half = if overlap { n.div_ceil(2) } else { n };
        let per_run = ((run_bytes / slot_size.max(1)) as usize).min(half).max(1);
        let mut written: Vec<(usize, u64)> = Vec::new();
        let mut failed_slots: Vec<u64> = Vec::new();
        let writer = async {
            let mut arrived: Vec<(usize, Vec<u8>)> = Vec::new();
            let mut open = true;
            while open || !arrived.is_empty() {
                if open {
                    match rx.recv().await {
                        Some(m) => {
                            let mut take = |(i, r): (usize, Result<Vec<u8>, PlacementError>)| match r {
                                Ok(b) => arrived.push((i, b)),
                                Err(e) => out[i] = Some(Err(e)),
                            };
                            take(m);
                            while let Ok(m) = rx.try_recv() {
                                take(m);
                            }
                        }
                        None => open = false,
                    }
                    // Wait for a run's worth while more is coming (all of
                    // it, not overlapping).
                    if open && (arrived.len() < per_run || !overlap) {
                        continue;
                    }
                }
                let chunk: Vec<(usize, Vec<u8>)> = std::mem::take(&mut arrived);
                self.write_chunk(
                    gem, registry, items, &gens, dest_id, (&dest_dev, data_offset, slot_size), per_run,
                    read_back, chunk, &mut out, &mut written, &mut failed_slots, &mut times,
                )
                .await;
            }
        };
        let (read_took, ()) = futures_util::join!(reader, writer);
        times.read = read_took;

        // Publish the window from table entries read before either publish
        // guard. If a table changed, read again off-lock (#825).
        let tables: HashMap<SlabId, (Arc<crate::drive::slottable::SlotTable>, Vec<u64>)> = {
            let r = registry.read().await;
            let mut tables = HashMap::new();
            for (i, _) in &written {
                let old = items[*i].2;
                if let Some(slab) = r.get(&old.slab_id) {
                    tables.entry(old.slab_id).or_insert_with(|| (slab.table(), Vec::new())).1.push(old.slot_idx);
                }
            }
            tables
        };
        for _ in 0..3 {
            let mut preread = HashMap::with_capacity(tables.len());
            for (id, (table, slots)) in &tables {
                match table.read_many(slots).await {
                    Ok(pre) => { preread.insert(*id, pre); }
                    Err(e) => { tracing::warn!(slab = %id.0, "migration table read: {e}"); }
                }
            }
            if preread.len() != tables.len() {
                continue;
            }
            let _seal = crate::volume::thin::shared_map_seal_gate().read().await;
            let mut g = gem.write().await;
            let mut r = registry.write().await;
            if preread.iter().any(|(id, pre)| r.get(id).is_none_or(|s|
                pre.epoch != s.table().epoch() || pre.epoch % 2 != 0)) {
                drop(r);
                drop(g);
                continue;
            }
            let shares: Vec<Option<u32>> = written.iter().map(|(i, _)| {
                let (vol, vext, old, _) = items[*i];
                r.get(&old.slab_id).and_then(|s|
                    preread.get(&old.slab_id).and_then(|pre| s.get_slot_preread(old.slot_idx, pre)))
                    .filter(|s| s.state.is_owned()).map(|s| s.ref_count)
                    .or_else(|| g.lookup(vol, vext).filter(|l| l.leg_on(old.slab_id) == Some(old))
                        .map(|l| l.ref_count))
            }).collect();
            if shares.iter().any(Option::is_none) || preread.iter().any(|(id, pre)|
                r.get(id).is_none_or(|s| pre.epoch != s.table().epoch())) {
                drop(r);
                drop(g);
                continue;
            }
            let mut to_free = failed_slots.clone();
            let mut moves = HashMap::new();
            for (&(i, slot), shares) in written.iter().zip(shares) {
                let (vol, vext, old, _) = items[i];
                let still = g.lookup(vol, vext).and_then(|l| l.leg_on(old.slab_id)) == Some(old);
                let Some(slab) = r.get_mut(&dest_id) else {
                    out[i] = Some(Err(PlacementError::SlabNotFound(dest_id)));
                    continue;
                };
                let Some(shares) = shares.filter(|_| still) else {
                    to_free.push(slot);
                    out[i] = Some(Err(PlacementError::ExtentNotFound { volume_id: vol, vext_idx: vext }));
                    continue;
                };
                slab.confirm(slot);
                if let Err(e) = slab.carry_shares_pending(slot, shares) {
                    tracing::warn!(volume = %vol, slab = %dest_id, slot, "could not carry the share count to the moved slot: {e}");
                }
                r.commit(dest_id, slot);
                moves.insert(old, Leg::new(dest_id, slot));
                out[i] = Some(Ok(WindowMove::Moved { dest_slot: slot }));
            }
            g.rewrite_legs(&moves);
            drop(r);
            drop(g);
            cancel_unpublished_destinations(registry, dest_id, &to_free).await;
            self.owed.lock().unwrap().extend(moves.keys().map(|l| (l.slab_id, l.slot_idx)));
            return (out.into_iter().map(|o| o.unwrap_or(Err(PlacementError::NoDestination))).collect(), times);
        }
        // A hot table did not give us a stable publish epoch. Nothing was
        // mapped to the destinations, so return their reservations.
        let unused: Vec<u64> = written.iter().map(|(_, slot)| *slot).chain(failed_slots).collect();
        cancel_unpublished_destinations(registry, dest_id, &unused).await;
        for (i, _) in written {
            let old = items[i].2;
            out[i] = Some(Err(PlacementError::Busy { slab_id: old.slab_id, slot_idx: old.slot_idx }));
        }
        (out.into_iter().map(|o| o.unwrap_or(Err(PlacementError::NoDestination))).collect(), times)
    }

    /// One batch of a window's arrived sources (#490): those that read all
    /// zeros unmapped, the rest given destination slots together and written
    /// in slot order, neighbours merged into runs of up to `per_run` slots,
    /// each run read back before any map names it when `read_back` (#239).
    #[allow(clippy::too_many_arguments)]
    async fn write_chunk(
        &self,
        gem: &crate::lockwatch::TrackedRwLock<GlobalExtentMap>,
        registry: &crate::lockwatch::TrackedRwLock<SlabRegistry>,
        items: &[(VolumeId, u64, Leg, &crate::volume::fence::Exclusive)],
        gens: &[u64],
        dest_id: SlabId,
        (dest_dev, data_offset, slot_size): (&Arc<dyn BlockDevice>, u64, u64),
        per_run: usize,
        read_back: bool,
        chunk: Vec<(usize, Vec<u8>)>,
        out: &mut [Option<Result<WindowMove, PlacementError>>],
        written: &mut Vec<(usize, u64)>,
        failed_slots: &mut Vec<u64>,
        times: &mut WindowTimes,
    ) {
        // All zeros: unmapped, not copied (tried first; a slot some
        // reference keeps is copied like any other).
        let zero: HashSet<Leg> = chunk
            .iter()
            .filter(|(_, b)| b.iter().all(|x| *x == 0))
            .map(|(i, _)| items[*i].2)
            .collect();
        let unmapped = if zero.is_empty() {
            HashSet::new()
        } else {
            let _seal = crate::volume::thin::shared_map_seal_gate().read().await;
            let mut g = gem.write().await;
            let done = g.unmap_legs_everywhere(&zero);
            drop(g);
            let mut owed = self.owed.lock().unwrap();
            for leg in &done {
                owed.push((leg.slab_id, leg.slot_idx));
            }
            done
        };
        let mut data: HashMap<usize, Vec<u8>> = HashMap::new();
        for (i, b) in chunk {
            if unmapped.contains(&items[i].2) {
                out[i] = Some(Ok(WindowMove::Zeroed));
            } else {
                data.insert(i, b);
            }
        }
        if data.is_empty() {
            return;
        }

        // Destination slots, together (first-fit: a fresh slab hands out a
        // run, and the next batch's follow it).
        let mut copy: Vec<usize> = data.keys().copied().collect();
        copy.sort_unstable();
        let owner_tables: HashMap<SlabId, (Arc<crate::drive::slottable::SlotTable>, Vec<u64>)> = {
            let r = registry.read().await;
            let mut tables = HashMap::new();
            for &i in &copy {
                let old = items[i].2;
                if let Some(slab) = r.get(&old.slab_id) {
                    tables.entry(old.slab_id).or_insert_with(|| (slab.table(), Vec::new())).1.push(old.slot_idx);
                }
            }
            tables
        };
        let mut owner_preread = HashMap::new();
        for (id, (table, slots)) in &owner_tables {
            if let Ok(pre) = table.read_many(slots).await {
                owner_preread.insert(*id, pre);
            }
        }
        let owners: HashMap<usize, (VolumeId, u64)> = {
            let r = registry.read().await;
            copy.iter().filter_map(|&i| {
                let old = items[i].2;
                r.get(&old.slab_id)
                    .and_then(|s| owner_preread.get(&old.slab_id)
                        .and_then(|pre| s.get_slot_preread(old.slot_idx, pre)))
                    .filter(|slot| slot.state.is_owned())
                    .map(|slot| (i, (slot.volume_id, slot.virtual_extent_idx)))
            }).collect()
        };
        let mut dest: Vec<(usize, u64)> = Vec::with_capacity(copy.len());
        {
            let mut r = registry.write().await;
            let quarantined = r.is_quarantined(&dest_id);
            for i in copy {
                let old = items[i].2;
                let src_size = r.get(&old.slab_id).map(|s| s.slot_size()).unwrap_or(0);
                if quarantined {
                    out[i] = Some(Err(PlacementError::NoDestination));
                    continue;
                }
                if !r.size_ok(&dest_id, src_size) {
                    out[i] = Some(Err(slot_size_mismatch(&r, old.slab_id, src_size, dest_id)));
                    continue;
                }
                let owner = owners.get(&i).copied().unwrap_or((items[i].0, items[i].1));
                let Some(slab) = r.get_mut(&dest_id) else {
                    out[i] = Some(Err(PlacementError::SlabNotFound(dest_id)));
                    continue;
                };
                if slab.free_slots() == 0 {
                    out[i] = Some(Err(PlacementError::SlabFull));
                    continue;
                }
                match slab.allocate_deferred(owner.0, owner.1, gens[i]).await {
                    Ok(slot) => {
                        r.reserve(dest_id, slot);
                        dest.push((i, slot));
                    }
                    Err(_) => out[i] = Some(Err(PlacementError::SlabFull)),
                }
            }
        }

        // Written in slot order, neighbours merged into one write, each run
        // read back before any map names it (#239).
        dest.sort_by_key(|(_, slot)| *slot);
        let mut runs: Vec<Vec<(usize, u64)>> = Vec::new();
        for d in dest {
            match runs.last_mut() {
                Some(run) if run.len() < per_run && run.last().is_some_and(|(_, s)| *s + 1 == d.1) => run.push(d),
                _ => runs.push(vec![d]),
            }
        }
        for run in runs {
            let first = run[0].1;
            let mut buf = Vec::with_capacity(run.len() * slot_size as usize);
            for (i, _) in &run {
                buf.extend_from_slice(data.get(i).map(|b| b.as_slice()).unwrap_or(&[]));
            }
            let at = data_offset + first * slot_size;
            let err = |e: String| PlacementError::WriteFailed { slab_id: dest_id, slot_idx: first, error: e };
            let t = std::time::Instant::now();
            let wrote = dest_dev.write(at, &buf).await;
            times.write += t.elapsed();
            let res = match wrote {
                Err(e) => Err(err(e.to_string())),
                Ok(got) if got != buf.len() => Err(err(format!("wrote {got} of {} bytes", buf.len()))),
                Ok(_) if !read_back => Ok(()),
                Ok(_) => {
                    let mut check = vec![0u8; buf.len()];
                    let t = std::time::Instant::now();
                    let back = dest_dev.read_uncached(at, &mut check).await;
                    times.check += t.elapsed();
                    match back {
                        Ok(got) if got == buf.len() && check == buf => Ok(()),
                        Ok(got) if got != buf.len() => Err(err(format!("the copy reads back {got} of {} bytes", buf.len()))),
                        Ok(_) => Err(err("the copy reads back different from the source".into())),
                        Err(e) => Err(err(format!("reading the copy back: {e}"))),
                    }
                }
            };
            match res {
                Ok(()) => written.extend(run),
                Err(e) => {
                    for (i, slot) in run {
                        out[i] = Some(Err(e.clone()));
                        failed_slots.push(slot);
                    }
                }
            }
        }
    }

    /// Evacuate all extents from a slab, moving them to other available slabs.
    ///
    /// Iterates the GEM's reverse index for all extents on the target slab.
    /// For each extent, calls `migrate_extent()` to move it elsewhere.
    /// Respects shutdown signal. Returns count of migrated/failed.
    pub async fn evacuate_slab(
        &self,
        gem: &mut GlobalExtentMap,
        registry: &mut SlabRegistry,
        slab_id: SlabId,
        shutdown: &tokio::sync::watch::Receiver<bool>,
    ) -> Result<EvacuateResult, PlacementError> {
        // Verify slab exists
        if registry.get(&slab_id).is_none() {
            return Err(PlacementError::SlabNotFound(slab_id));
        }

        let mut migrated = 0u64;
        let mut failures: Vec<EvacuateFailure> = Vec::new();
        // What actually prevents the infinite loop: an extent that failed is
        // still in the GEM on the next pass, so it has to be *skipped*, not
        // stopped at. The original code broke out of the loop instead, which
        // is the worst behaviour available for the case this exists to serve
        // — one unreadable extent abandoned everything still readable on a
        // failing drive (#67).
        let mut skip: HashSet<(VolumeId, u64)> = HashSet::new();
        let mut skip_parity: HashSet<(VolumeId, u64)> = HashSet::new();

        loop {
            // Check shutdown
            if *shutdown.borrow() {
                tracing::info!("placement: evacuate_slab interrupted by shutdown");
                break;
            }

            // Re-collect remaining extents each iteration (GEM changes as we migrate)
            let extents = gem.slab_extents(slab_id);
            let next = extents
                .iter()
                .find(|(v, x, _)| !skip.contains(&(*v, *x)))
                .map(|(v, x, _)| (*v, *x));
            if let Some((vol_id, vext_idx)) = next {
                if let Err(e) =
                    self.migrate_leg(gem, registry, vol_id, vext_idx, slab_id, None).await
                {
                    tracing::warn!(
                        "placement: failed to evacuate vol={} vext={}: {}",
                        vol_id, vext_idx, e
                    );
                    skip.insert((vol_id, vext_idx));
                    failures.push(EvacuateFailure {
                        volume_id: vol_id,
                        vext_idx,
                        parity: false,
                        error: e.to_string(),
                    });
                } else {
                    migrated += 1;
                }
                continue;
            }

            let parity = gem.slab_parity(slab_id);
            let next = parity
                .iter()
                .find(|(v, s, _)| !skip_parity.contains(&(*v, *s)))
                .map(|(v, s, _)| (*v, *s));
            let Some((vol_id, stripe)) = next else { break };
            if let Err(e) =
                self.migrate_parity_leg(gem, registry, vol_id, stripe, slab_id, None).await
            {
                tracing::warn!(
                    "placement: failed to evacuate parity vol={} stripe={}: {}",
                    vol_id, stripe, e
                );
                skip_parity.insert((vol_id, stripe));
                failures.push(EvacuateFailure {
                    volume_id: vol_id,
                    vext_idx: stripe,
                    parity: true,
                    error: e.to_string(),
                });
            } else {
                migrated += 1;
            }
        }

        Ok(EvacuateResult {
            slab_id,
            migrated,
            failed: failures.len() as u64,
            failures,
        })
    }

    /// Rebalance extents across slabs.
    ///
    /// Two strategies:
    /// - `EvenDistribution`: Move extents from overloaded slabs to underloaded ones.
    /// - `TierAffinity`: Move extents to their preferred tier based on volume placement policy.
    pub async fn rebalance(
        &self,
        gem: &mut GlobalExtentMap,
        registry: &mut SlabRegistry,
        strategy: RebalanceStrategy,
        volume_policies: &HashMap<VolumeId, PlacementPolicy>,
        shutdown: &tokio::sync::watch::Receiver<bool>,
    ) -> Result<RebalanceResult, PlacementError> {
        match strategy {
            RebalanceStrategy::EvenDistribution => {
                self.rebalance_even(gem, registry, shutdown).await
            }
            RebalanceStrategy::TierAffinity => {
                self.rebalance_tier_affinity(gem, registry, volume_policies, shutdown).await
            }
            RebalanceStrategy::ByFailureDomain { rung } => {
                self.rebalance_by_domain(gem, registry, &rung, shutdown).await
            }
        }
    }

    /// Pass 1: legs of one extent (or members and parity of one stripe) that
    /// collide at `rung` are separated. Pass 2: allocation is evened out
    /// across the domains at `rung`.
    async fn rebalance_by_domain(
        &self,
        gem: &mut GlobalExtentMap,
        registry: &mut SlabRegistry,
        rung: &str,
        shutdown: &tokio::sync::watch::Receiver<bool>,
    ) -> Result<RebalanceResult, PlacementError> {
        let mut moved = 0u64;
        let mut skipped = 0u64;
        let mut failed = 0u64;

        // Pass 1 — collisions.
        let mut work: Vec<(VolumeId, u64, Leg, bool)> = Vec::new();
        for vol in gem.volume_ids() {
            let Some(map) = gem.get_volume_map(&vol) else { continue };
            for (vext, loc) in &map.extents {
                if loc.mirrors.is_empty() {
                    continue;
                }
                let mut seen: Vec<FailureDomain> = Vec::new();
                for leg in loc.legs() {
                    let d = registry.domain_of(&leg.slab_id);
                    if !d.is_empty() && seen.iter().any(|t| t.same_at(&d, rung)) {
                        work.push((vol, vext, leg, false));
                    } else {
                        seen.push(d);
                    }
                }
            }
            for (stripe, g) in &map.parity {
                let mut seen: Vec<FailureDomain> = Vec::new();
                for vext in g.members(*stripe) {
                    if let Some(l) = map.extents.get(&vext) {
                        for leg in l.legs() {
                            let d = registry.domain_of(&leg.slab_id);
                            if !d.is_empty() && seen.iter().any(|t| t.same_at(&d, rung)) {
                                work.push((vol, vext, leg, false));
                            } else {
                                seen.push(d);
                            }
                        }
                    }
                }
                for leg in &g.legs {
                    let d = registry.domain_of(&leg.slab_id);
                    if !d.is_empty() && seen.iter().any(|t| t.same_at(&d, rung)) {
                        work.push((vol, *stripe, *leg, true));
                    } else {
                        seen.push(d);
                    }
                }
            }
        }
        for (vol, idx, leg, is_parity) in work {
            if *shutdown.borrow() {
                break;
            }
            // The domain the leg must leave and the ones it must stay off:
            // everything else the extent or stripe already sits on.
            let res = if is_parity {
                self.migrate_parity_leg_at(gem, registry, vol, idx, leg.slab_id, rung).await
            } else {
                self.migrate_leg_at(gem, registry, vol, idx, leg.slab_id, rung).await
            };
            match res {
                Ok(_) => moved += 1,
                Err(PlacementError::NoDestination | PlacementError::SlabFull | PlacementError::SlotSize { .. }) => skipped += 1,
                Err(_) => failed += 1,
            }
        }

        // Pass 2 — even out across domains.
        loop {
            if *shutdown.borrow() {
                break;
            }
            // Per domain key at the rung: (allocated, total, slabs).
            let mut domains: Vec<(FailureDomain, u64, u64, Vec<SlabId>)> = Vec::new();
            for (&id, slab) in registry.iter() {
                let d = registry.domain_of(&id);
                // A dedicated slab is not part of the pool being evened out:
                // nothing may move onto it, and what is on it is pinned (#150).
                if d.is_empty() || registry.is_dedicated(&id) {
                    continue;
                }
                match domains.iter_mut().find(|(k, _, _, _)| k.same_at(&d, rung)) {
                    Some(e) => {
                        e.1 += slab.allocated_slots();
                        e.2 += slab.total_slots();
                        e.3.push(id);
                    }
                    None => domains.push((d, slab.allocated_slots(), slab.total_slots(), vec![id])),
                }
            }
            if domains.len() < 2 {
                break;
            }
            let total_alloc: u64 = domains.iter().map(|d| d.1).sum();
            let total_cap: u64 = domains.iter().map(|d| d.2).sum();
            if total_cap == 0 {
                break;
            }
            let avg = total_alloc * 1000 / total_cap;
            let Some(over) = domains
                .iter()
                .filter(|d| d.2 > 0 && d.1 * 1000 / d.2 > avg + 50)
                .max_by_key(|d| d.1 * 1000 / d.2)
            else {
                break;
            };
            let Some(under) = domains
                .iter()
                .filter(|d| d.2 > 0 && d.1 * 1000 / d.2 < avg)
                .filter(|d| d.3.iter().any(|s| registry.get(s).map(|x| x.free_slots() > 0).unwrap_or(false)))
                .min_by_key(|d| d.1 * 1000 / d.2)
            else {
                break;
            };
            // Any leg on any slab of the overloaded domain, that can go to
            // the underloaded one without colliding with its extent's others.
            let mut candidate: Option<(VolumeId, u64, SlabId, bool)> = None;
            for s in &over.3 {
                if let Some((vol, vext, _)) = gem.slab_extents(*s).into_iter().next() {
                    candidate = Some((vol, vext, *s, false));
                    break;
                }
                if let Some((vol, stripe, _)) = gem.slab_parity(*s).into_iter().next() {
                    candidate = Some((vol, stripe, *s, true));
                    break;
                }
            }
            let Some((vol, idx, from, is_parity)) = candidate else { break };
            let dest = under
                .3
                .iter()
                .copied()
                .filter(|s| registry.get(s).map(|x| x.free_slots() > 0).unwrap_or(false))
                .max_by_key(|s| registry.get(s).map(|x| x.free_slots()).unwrap_or(0));
            let Some(dest) = dest else { break };
            let res = if is_parity {
                self.migrate_parity_leg(gem, registry, vol, idx, from, Some(dest)).await
            } else {
                self.migrate_leg(gem, registry, vol, idx, from, Some(dest)).await
            };
            match res {
                Ok(_) => moved += 1,
                Err(PlacementError::DomainCollision(_)) | Err(PlacementError::SlabFull) => {
                    skipped += 1;
                    break;
                }
                Err(_) => {
                    failed += 1;
                    break;
                }
            }
        }

        Ok(RebalanceResult { moved, skipped, failed })
    }

    /// `migrate_leg` with the domain comparison at `rung` rather than the
    /// default, so a collision at `shelf` is resolved by a slab on another
    /// shelf.
    pub async fn migrate_leg_at(
        &self,
        gem: &mut GlobalExtentMap,
        registry: &mut SlabRegistry,
        volume_id: VolumeId,
        vext_idx: u64,
        from_slab: SlabId,
        rung: &str,
    ) -> Result<MigrateExtentResult, PlacementError> {
        self.migrate_leg_at_held(gem, registry, volume_id, vext_idx, from_slab, rung, None).await
    }

    /// [`migrate_leg_at`](Self::migrate_leg_at) under a fence the caller
    /// already holds; see [`migrate_leg_fenced`](Self::migrate_leg_fenced).
    #[allow(clippy::too_many_arguments)]
    pub async fn migrate_leg_at_held(
        &self,
        gem: &mut GlobalExtentMap,
        registry: &mut SlabRegistry,
        volume_id: VolumeId,
        vext_idx: u64,
        from_slab: SlabId,
        rung: &str,
        fence: Option<&crate::volume::fence::Exclusive>,
    ) -> Result<MigrateExtentResult, PlacementError> {
        let loc = gem.lookup(volume_id, vext_idx)
            .ok_or(PlacementError::ExtentNotFound { volume_id, vext_idx })?
            .clone();
        let old = loc.leg_on(from_slab)
            .ok_or(PlacementError::ExtentNotFound { volume_id, vext_idx })?;
        let others: Vec<FailureDomain> = loc
            .legs()
            .filter(|l| *l != old)
            .map(|l| registry.domain_of(&l.slab_id))
            .collect();
        let tier = registry.get(&from_slab).ok_or(PlacementError::SlabNotFound(from_slab))?.tier();
        let dest = self.best_slab_apart_at(registry, tier, from_slab, &others, rung)?;
        let new = self
            .move_slot(
                gem,
                registry,
                volume_id,
                vext_idx,
                old,
                loc.ref_count,
                Self::moved_generation(loc.generation, old == loc.primary()),
                &others,
                Some(dest),
                fence,
            )
            .await?;
        Ok(MigrateExtentResult { volume_id, vext_idx, source_slab: old.slab_id, dest_slab: new.slab_id, dest_slot: new.slot_idx })
    }

    pub async fn migrate_parity_leg_at(
        &self,
        gem: &mut GlobalExtentMap,
        registry: &mut SlabRegistry,
        volume_id: VolumeId,
        stripe: u64,
        from_slab: SlabId,
        rung: &str,
    ) -> Result<MigrateExtentResult, PlacementError> {
        let g = gem.lookup_parity(volume_id, stripe)
            .ok_or(PlacementError::ExtentNotFound { volume_id, vext_idx: stripe })?
            .clone();
        let old = g.legs.iter().copied().find(|l| l.slab_id == from_slab)
            .ok_or(PlacementError::ExtentNotFound { volume_id, vext_idx: stripe })?;
        let mut others: Vec<FailureDomain> = g.legs.iter().filter(|l| **l != old).map(|l| registry.domain_of(&l.slab_id)).collect();
        for vext in g.members(stripe) {
            if let Some(l) = gem.lookup(volume_id, vext) {
                others.extend(l.legs().map(|leg| registry.domain_of(&leg.slab_id)));
            }
        }
        let tier = registry.get(&from_slab).ok_or(PlacementError::SlabNotFound(from_slab))?.tier();
        let dest = self.best_slab_apart_at(registry, tier, from_slab, &others, rung)?;
        let new = self
            .move_slot(gem, registry, volume_id, parity_vext_for(&g, old), old, g.ref_count, g.generation, &others, Some(dest), None)
            .await?;
        Ok(MigrateExtentResult { volume_id, vext_idx: stripe, source_slab: old.slab_id, dest_slab: new.slab_id, dest_slot: new.slot_idx })
    }

    pub(crate) fn best_slab_apart_at(
        &self,
        registry: &SlabRegistry,
        tier: StorageTier,
        exclude: SlabId,
        keep_apart_from: &[FailureDomain],
        rung: &str,
    ) -> Result<SlabId, PlacementError> {
        // A leg stays in its half (#88): a move never takes a system volume's
        // extent into a data slab or the other way round.
        let role = registry.role_of(&exclude);
        // And keeps its size (#156): an extent fits only a slot of its size.
        let size = registry.get(&exclude).map(|s| s.slot_size()).unwrap_or(0);
        let pick = |ids: Vec<SlabId>| -> Option<SlabId> {
            ids.into_iter()
                .filter(|id| *id != exclude && !registry.is_quarantined(id))
                .filter(|id| registry.size_ok(id, size))
                // A dedicated slab holds only what is pinned to it (#150).
                .filter(|id| !registry.is_dedicated(id))
                .filter(|id| registry.role_of(id) == role)
                .filter(|id| !registry.collides(id, keep_apart_from, rung))
                .filter_map(|id| registry.get(&id).map(|s| (id, s.free_slots())))
                .filter(|(_, f)| *f > 0)
                .max_by_key(|(_, f)| *f)
                .map(|(id, _)| id)
        };
        if let Some(id) = pick(registry.by_tier(tier).to_vec()) {
            return Ok(id);
        }
        pick(registry.iter().map(|(id, _)| *id).collect()).ok_or(PlacementError::NoDestination)
    }

    /// Even distribution: move extents from slabs with usage above average to slabs below average.
    async fn rebalance_even(
        &self,
        gem: &mut GlobalExtentMap,
        registry: &mut SlabRegistry,
        shutdown: &tokio::sync::watch::Receiver<bool>,
    ) -> Result<RebalanceResult, PlacementError> {
        let mut moved = 0u64;
        let mut skipped = 0u64;
        let mut failed = 0u64;

        loop {
            if *shutdown.borrow() {
                break;
            }

            // Calculate average usage fraction across all slabs
            let slab_stats: Vec<(SlabId, u64, u64)> = registry.iter()
                .filter(|(id, _)| !registry.is_dedicated(id))
                .map(|(&id, slab)| (id, slab.allocated_slots(), slab.total_slots()))
                .collect();

            if slab_stats.is_empty() || slab_stats.len() < 2 {
                break;
            }

            let total_allocated: u64 = slab_stats.iter().map(|(_, a, _)| a).sum();
            let total_capacity: u64 = slab_stats.iter().map(|(_, _, t)| t).sum();

            if total_capacity == 0 {
                break;
            }

            // Average usage ratio (as parts per 1000 for integer math)
            let avg_ratio_ppm = (total_allocated * 1000) / total_capacity;

            // Find the most overloaded slab (highest usage ratio)
            let overloaded = slab_stats.iter()
                .filter(|(_, alloc, total)| {
                    if *total == 0 { return false; }
                    let ratio = (*alloc * 1000) / *total;
                    // Only consider if significantly above average (>5% margin)
                    ratio > avg_ratio_ppm + 50
                })
                .max_by_key(|(_, alloc, total)| (*alloc * 1000) / *total);

            let overloaded_id = match overloaded {
                Some((id, _, _)) => *id,
                None => break, // No slab significantly above average
            };

            // Find an underloaded slab to receive the extent
            let underloaded = slab_stats.iter()
                .filter(|(id, alloc, total)| {
                    if *total == 0 || *id == overloaded_id { return false; }
                    let ratio = (*alloc * 1000) / *total;
                    ratio < avg_ratio_ppm && registry.get(id).map(|s| s.free_slots() > 0).unwrap_or(false)
                })
                .min_by_key(|(_, alloc, total)| (*alloc * 1000) / *total);

            let underloaded_id = match underloaded {
                Some((id, _, _)) => *id,
                None => break,
            };

            // Pick one extent from overloaded slab
            let extents = gem.slab_extents(overloaded_id);
            if extents.is_empty() {
                break;
            }

            let (vol_id, vext_idx, _) = &extents[0];

            match self.migrate_extent(gem, registry, *vol_id, *vext_idx, Some(underloaded_id)).await {
                Ok(_) => moved += 1,
                Err(PlacementError::SlabFull) => {
                    skipped += 1;
                    break;
                }
                Err(_) => {
                    failed += 1;
                    break;
                }
            }
        }

        Ok(RebalanceResult { moved, skipped, failed })
    }

    /// Tier affinity: move extents to their volume's preferred tier when possible.
    async fn rebalance_tier_affinity(
        &self,
        gem: &mut GlobalExtentMap,
        registry: &mut SlabRegistry,
        volume_policies: &HashMap<VolumeId, PlacementPolicy>,
        shutdown: &tokio::sync::watch::Receiver<bool>,
    ) -> Result<RebalanceResult, PlacementError> {
        let mut moved = 0u64;
        let mut skipped = 0u64;
        let mut failed = 0u64;

        // Collect all extents that are on the wrong tier
        let misplaced: Vec<(VolumeId, u64, SlabId, StorageTier)> = {
            let mut result = Vec::new();
            for (&vol_id, policy) in volume_policies {
                if let Some(iter) = gem.volume_extents(&vol_id) {
                    for (vext_idx, loc) in iter {
                        // Pinned where it is (#150).
                        if registry.is_dedicated(&loc.slab_id) {
                            continue;
                        }
                        let current_tier = registry.get(&loc.slab_id)
                            .map(|s| s.tier());
                        if let Some(tier) = current_tier {
                            if tier != policy.preferred_tier {
                                result.push((vol_id, vext_idx, loc.slab_id, policy.preferred_tier));
                            }
                        }
                    }
                }
            }
            result
        };

        for (vol_id, vext_idx, _source_slab, preferred_tier) in misplaced {
            if *shutdown.borrow() {
                break;
            }

            // Find a slab on the preferred tier with space, of the
            // extent's size (#156).
            let size = registry.get(&_source_slab).map(|s| s.slot_size()).unwrap_or(0);
            let dest = registry.best_slab_for_tier_sized(preferred_tier, size);
            match dest {
                Some(dest_id) => {
                    match self.migrate_extent(gem, registry, vol_id, vext_idx, Some(dest_id)).await {
                        Ok(_) => moved += 1,
                        Err(PlacementError::SlabFull) => skipped += 1,
                        Err(_) => failed += 1,
                    }
                }
                None => skipped += 1,
            }
        }

        Ok(RebalanceResult { moved, skipped, failed })
    }

    /// Find the best slab on a given tier, excluding a specific slab.
    fn best_slab_excluding(
        &self,
        registry: &SlabRegistry,
        tier: StorageTier,
        exclude: SlabId,
        keep_apart_from: &[FailureDomain],
    ) -> Result<SlabId, PlacementError> {
        // A leg stays in its half (#88).
        let role = registry.role_of(&exclude);
        // And keeps its size (#156).
        let size = registry.get(&exclude).map(|s| s.slot_size()).unwrap_or(0);
        // First try same tier
        let candidates: Vec<(SlabId, u64)> = registry.by_tier(tier)
            .iter()
            .filter(|&&id| id != exclude && !registry.is_quarantined(&id))
            .filter(|&&id| registry.size_ok(&id, size))
            .filter(|&&id| !registry.is_dedicated(&id))
            .filter(|&&id| registry.role_of(&id) == role)
            .filter(|&id| !registry.collides(id, keep_apart_from, DEFAULT_RUNG))
            .filter_map(|id| {
                registry.get(id).and_then(|s| {
                    if s.free_slots() > 0 { Some((*id, s.free_slots())) } else { None }
                })
            })
            .collect();

        if let Some((id, _)) = candidates.iter().max_by_key(|(_, free)| *free) {
            return Ok(*id);
        }

        // Fallback: any tier with space, excluding source
        for (id, slab) in registry.iter() {
            if *id != exclude
                && !registry.is_quarantined(id)
                && !registry.is_dedicated(id)
                && registry.role_of(id) == role
                && registry.size_ok(id, size)
                && slab.free_slots() > 0
                && !registry.collides(id, keep_apart_from, DEFAULT_RUNG)
            {
                return Ok(*id);
            }
        }

        Err(PlacementError::NoDestination)
    }
}

impl Default for PlacementEngine {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};
    use crate::volume::gem::ExtentLocation;
    use crate::drive::filedev::FileDevice;
    use crate::drive::BlockDevice;
    use crate::drive::slab::Slab;
    use crate::drive::slab_registry::SlabRegistry;
    use crate::raid::{RaidArray, RaidLevel};
    use crate::volume::gem::GlobalExtentMap;
    use crate::volume::snapshot::create_snapshot;
    use crate::volume::thin::{ThinVolume, PlacementPolicy};

    struct SlowDiscard {
        inner: Arc<dyn BlockDevice>,
        discarding: Arc<AtomicBool>,
    }

    #[async_trait::async_trait]
    impl BlockDevice for SlowDiscard {
        fn id(&self) -> &crate::drive::DeviceId { self.inner.id() }
        fn capacity_bytes(&self) -> u64 { self.inner.capacity_bytes() }
        fn block_size(&self) -> u32 { self.inner.block_size() }
        fn optimal_io_size(&self) -> u32 { self.inner.optimal_io_size() }
        fn device_type(&self) -> crate::drive::DriveType { self.inner.device_type() }
        async fn read(&self, offset: u64, buf: &mut [u8]) -> crate::drive::DriveResult<usize> {
            self.inner.read(offset, buf).await
        }
        async fn write(&self, offset: u64, buf: &[u8]) -> crate::drive::DriveResult<usize> {
            self.inner.write(offset, buf).await
        }
        async fn flush(&self) -> crate::drive::DriveResult<()> { self.inner.flush().await }
        async fn discard(&self, offset: u64, len: u64) -> crate::drive::DriveResult<()> {
            self.discarding.store(true, Ordering::Release);
            tokio::time::sleep(std::time::Duration::from_millis(300)).await;
            self.inner.discard(offset, len).await
        }
    }

    #[tokio::test]
    async fn rejected_migration_discard_does_not_hold_registry() {
        let dir = tempfile::tempdir().unwrap();
        let file: Arc<dyn BlockDevice> = Arc::new(FileDevice::open_with_capacity(
            dir.path().join("slab.bin").to_str().unwrap(), 64 << 20,
        ).await.unwrap());
        let discarding = Arc::new(AtomicBool::new(false));
        let dev: Arc<dyn BlockDevice> = Arc::new(SlowDiscard {
            inner: file, discarding: discarding.clone(),
        });
        let mut slab = Slab::format(dev, 4096, StorageTier::Hot).await.unwrap();
        let id = slab.slab_id();
        let slot = slab.allocate_deferred(VolumeId::new(), 0, 1).await.unwrap();
        let mut r = SlabRegistry::new();
        r.add(slab);
        r.reserve(id, slot);
        let registry = Arc::new(crate::lockwatch::TrackedRwLock::new(r));
        let task = {
            let registry = registry.clone();
            tokio::spawn(async move { cancel_unpublished_destinations(&registry, id, &[slot]).await })
        };
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while !discarding.load(Ordering::Acquire) {
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        }).await.expect("cancellation did not reach discard");
        let guard = tokio::time::timeout(std::time::Duration::from_millis(100), registry.read()).await
            .expect("registry reader waited for destination discard");
        assert!(guard.is_reserved(id, slot), "destination was released before discard ended");
        drop(guard);
        task.await.unwrap();
        let guard = registry.read().await;
        assert!(!guard.is_reserved(id, slot));
        assert_eq!(guard.get(&id).unwrap().get_slot(slot).await.unwrap().state, crate::drive::slab::SlotState::Free);
    }

    async fn setup_test_env(
        slot_size: u64,
    ) -> (Arc<ThinVolumeHandle>, Arc<crate::lockwatch::TrackedRwLock<GlobalExtentMap>>, Arc<crate::lockwatch::TrackedRwLock<SlabRegistry>>, PlacementEngine, Vec<String>) {
        let test_id = uuid::Uuid::new_v4().simple().to_string();
        let dir = std::env::temp_dir().join("stormblock-placement-test");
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
        let backing: Arc<dyn BlockDevice> = Arc::new(array);

        let slab = Slab::format(backing, slot_size, StorageTier::Hot)
            .await
            .unwrap();

        let mut registry = SlabRegistry::new();
        registry.add(slab);
        let registry = Arc::new(crate::lockwatch::TrackedRwLock::new(registry));
        let gem = Arc::new(crate::lockwatch::TrackedRwLock::new(GlobalExtentMap::new()));

        let vol = ThinVolume::new("source".to_string(), 32 * 1024 * 1024, slot_size);
        let vol_handle = Arc::new(ThinVolumeHandle::new(
            vol,
            gem.clone(),
            registry.clone(),
            PlacementPolicy::default(),
        ));
        let engine = PlacementEngine::new();
        (vol_handle, gem, registry, engine, paths)
    }

    fn cleanup(paths: &[String]) {
        for p in paths {
            let _ = std::fs::remove_file(p);
        }
    }

    #[tokio::test]
    async fn engine_full_cold_copy_lifecycle() {
        let slot_size = 4096u64;
        let (vol_handle, gem, registry, mut engine, mut paths) = setup_test_env(slot_size).await;

        // Write data
        vol_handle.write(0, &vec![0xAA; 4096]).await.unwrap();
        vol_handle.write(4096, &vec![0xBB; 4096]).await.unwrap();

        // Snapshot
        let source_id = vol_handle.volume_id();
        let snap1 = {
            let mut gem_guard = gem.write().await;
            let mut reg_guard = registry.write().await;
            let snap_vol = create_snapshot(source_id, "snap1", 32 * 1024 * 1024, slot_size, &mut gem_guard, &mut reg_guard)
                .await
                .unwrap();
            Arc::new(ThinVolumeHandle::new(
                snap_vol,
                gem.clone(),
                registry.clone(),
                PlacementPolicy::default(),
            ))
        };
        let snap1_id = snap1.volume_id();

        // Create cold copy target
        let cold_path = {
            let test_id = uuid::Uuid::new_v4().simple().to_string();
            let dir = std::env::temp_dir().join("stormblock-placement-test");
            let path = dir.join(format!("{test_id}-cold.bin"));
            let path_str = path.to_str().unwrap().to_string();
            let _ = std::fs::remove_file(&path);
            paths.push(path_str.clone());
            path_str
        };
        let cold_dev = Arc::new(
            FileDevice::open_with_capacity(&cold_path, 32 * 1024 * 1024)
                .await
                .unwrap(),
        ) as Arc<dyn BlockDevice>;

        let total_extents = 32 * 1024 * 1024 / slot_size;
        let vol_id = vol_handle.volume_id();

        let cold_id = engine.create_cold_copy(
            vol_id,
            cold_dev.clone(),
            snap1_id,
            total_extents,
            slot_size,
            StorageTier::Cold,
            Locality::Local,
        );

        // Replicate
        let (_tx, rx) = tokio::sync::watch::channel(false);
        let result = engine
            .replicate(&cold_id, snap1.as_ref(), None, &rx)
            .await
            .unwrap();
        assert!(result.consistent);

        // Verify data
        let mut buf = vec![0u8; 4096];
        cold_dev.read(0, &mut buf).await.unwrap();
        assert!(buf.iter().all(|&b| b == 0xAA));
        cold_dev.read(4096, &mut buf).await.unwrap();
        assert!(buf.iter().all(|&b| b == 0xBB));

        // Modify live volume
        vol_handle.write(0, &vec![0xDD; 4096]).await.unwrap();

        // Snapshot 2
        let snap2 = {
            let mut gem_guard = gem.write().await;
            let mut reg_guard = registry.write().await;
            let snap_vol = create_snapshot(source_id, "snap2", 32 * 1024 * 1024, slot_size, &mut gem_guard, &mut reg_guard)
                .await
                .unwrap();
            Arc::new(ThinVolumeHandle::new(
                snap_vol,
                gem.clone(),
                registry.clone(),
                PlacementPolicy::default(),
            ))
        };

        // Advance cold copy
        let result2 = engine
            .advance_cold_copy(
                &cold_id,
                snap1.as_ref(),
                snap2.as_ref(),
                snap2.as_ref(),
                None,
                &rx,
            )
            .await
            .unwrap();
        assert!(result2.consistent);

        // Verify updated data
        cold_dev.read(0, &mut buf).await.unwrap();
        assert!(buf.iter().all(|&b| b == 0xDD));
        // Extent 1 unchanged
        cold_dev.read(4096, &mut buf).await.unwrap();
        assert!(buf.iter().all(|&b| b == 0xBB));

        // Check volume_cold_copies
        let copies = engine.volume_cold_copies(&vol_id);
        assert_eq!(copies.len(), 1);
        assert!(copies[0].is_consistent());

        // Remove cold copy
        let removed = engine.remove_cold_copy(&cold_id);
        assert!(removed.is_some());
        assert!(engine.volume_cold_copies(&vol_id).is_empty());

        cleanup(&paths);
    }

    #[test]
    fn engine_device_management() {
        let mut engine = PlacementEngine::new();
        assert_eq!(engine.devices().count(), 0);

        // Can't test with real devices in a unit test, but we can test
        // the HashMap operations
        assert!(engine.remove_device(Uuid::new_v4()).is_none());
    }

    // ── Helpers for slab-level placement tests ─────────────────────────

    use crate::drive::slab::DEFAULT_SLOT_SIZE;

    async fn make_slab(size: u64, tier: StorageTier) -> (Slab, String) {
        let dir = std::env::temp_dir().join("stormblock-placement-slab-test");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(format!("pl-{}.bin", uuid::Uuid::new_v4().simple()));
        let path_str = path.to_str().unwrap().to_string();
        let _ = std::fs::remove_file(&path);
        let dev: Arc<dyn BlockDevice> = Arc::new(
            FileDevice::open_with_capacity(&path_str, size).await.unwrap()
        );
        let slab = Slab::format(dev, DEFAULT_SLOT_SIZE, tier).await.unwrap();
        (slab, path_str)
    }

    #[tokio::test]
    async fn test_migrate_extent() {
        let (mut slab_a, p1) = make_slab(10 * 1024 * 1024, StorageTier::Hot).await;
        let (slab_b, p2) = make_slab(10 * 1024 * 1024, StorageTier::Hot).await;
        let slab_a_id = slab_a.slab_id();
        let slab_b_id = slab_b.slab_id();

        let vol = VolumeId::new();

        // Allocate and write data in slab A
        let slot = slab_a.allocate(vol, 0).await.unwrap();
        slab_a.write_slot(slot, 0, &vec![0xDE; 4096]).await.unwrap();

        // Set up GEM
        let mut gem = GlobalExtentMap::new();
        gem.insert(vol, 0, ExtentLocation::new(slab_a_id, slot));

        let mut registry = SlabRegistry::new();
        registry.add(slab_a);
        registry.add(slab_b);

        let engine = PlacementEngine::new();

        // A caller holding the global map must fail promptly while a seal
        // owns the shared-map fence, without changing the source mapping.
        let seal = crate::volume::thin::shared_map_seal_gate().write().await;
        assert!(matches!(
            engine.migrate_extent(&mut gem, &mut registry, vol, 0, Some(slab_b_id)).await,
            Err(PlacementError::Busy { .. })
        ));
        assert_eq!(gem.lookup(vol, 0).unwrap().slab_id, slab_a_id);
        drop(seal);

        // Migrate extent to slab B
        let result = engine.migrate_extent(
            &mut gem, &mut registry, vol, 0, Some(slab_b_id)
        ).await.unwrap();

        assert_eq!(result.source_slab, slab_a_id);
        assert_eq!(result.dest_slab, slab_b_id);
        assert_eq!(result.volume_id, vol);

        // Verify GEM points to slab B
        let loc = gem.lookup(vol, 0).unwrap();
        assert_eq!(loc.slab_id, slab_b_id);
        assert_eq!(loc.generation, 2);

        // Verify data integrity
        let dest_slab = registry.get(&slab_b_id).unwrap();
        let mut buf = vec![0u8; 4096];
        dest_slab.read_slot(result.dest_slot, 0, &mut buf).await.unwrap();
        assert!(buf.iter().all(|&b| b == 0xDE));

        // Source slab slot is owed until the map is durable (b270bfd), then
        // freed.
        assert_eq!(engine.owed_count(), 1);
        engine.release_owed(&mut registry).await;
        let src_slab = registry.get(&slab_a_id).unwrap();
        assert_eq!(src_slab.find_slot(vol, 0).await, None);

        // Reverse index should point to new location
        assert!(gem.reverse_lookup(slab_a_id, slot).is_none());
        assert_eq!(gem.reverse_lookup(slab_b_id, result.dest_slot), Some((vol, 0)));

        cleanup(&[p1, p2]);
    }

    /// #67 — one extent that cannot be moved must not abandon the rest.
    ///
    /// An evacuation is what runs against a drive on its way out. Stopping at
    /// the first failure is the worst behaviour available there: everything
    /// still readable is left on the failing drive. The extent is skipped,
    /// the rest are moved, and the ones that were left behind are named.
    #[tokio::test]
    async fn an_extent_that_cannot_move_is_skipped_and_named() {
        let (mut slab_a, p1) = make_slab(10 * 1024 * 1024, StorageTier::Hot).await;
        let (slab_b, p2) = make_slab(10 * 1024 * 1024, StorageTier::Hot).await;
        let slab_a_id = slab_a.slab_id();
        let slab_b_id = slab_b.slab_id();
        let vol = VolumeId::new();

        let mut gem = GlobalExtentMap::new();
        for i in 0..4 {
            let slot = slab_a.allocate(vol, i).await.unwrap();
            slab_a.write_slot(slot, 0, &vec![i as u8 + 0x20; 4096]).await.unwrap();
            gem.insert(vol, i, ExtentLocation::new(slab_a_id, slot));
        }
        // A fifth extent whose slot does not exist on the source: reading it
        // fails, which is what a bad sector looks like from here.
        let bogus_slot = slab_a.total_slots() + 7;
        gem.insert(vol, 99, ExtentLocation::new(slab_a_id, bogus_slot));

        let mut registry = SlabRegistry::new();
        registry.add(slab_a);
        registry.add(slab_b);

        let engine = PlacementEngine::new();
        let (_tx, rx) = tokio::sync::watch::channel(false);
        let result = engine
            .evacuate_slab(&mut gem, &mut registry, slab_a_id, &rx)
            .await
            .unwrap();

        assert_eq!(result.migrated, 4, "the readable extents were left behind");
        assert_eq!(result.failed, 1);
        assert_eq!(result.failures.len(), 1);
        assert_eq!(result.failures[0].volume_id, vol);
        assert_eq!(result.failures[0].vext_idx, 99);
        assert!(!result.failures[0].parity);
        assert!(!result.failures[0].error.is_empty(), "the failure says nothing");

        // Everything readable moved; only the unreadable one is still here.
        let left: Vec<u64> = gem.slab_extents(slab_a_id).into_iter().map(|(_, x, _)| x).collect();
        assert_eq!(left, vec![99]);
        for i in 0..4 {
            assert_eq!(gem.lookup(vol, i).unwrap().slab_id, slab_b_id);
        }

        cleanup(&[p1, p2]);
    }

    #[tokio::test]
    async fn test_evacuate_slab() {
        let (mut slab_a, p1) = make_slab(10 * 1024 * 1024, StorageTier::Hot).await;
        let (slab_b, p2) = make_slab(10 * 1024 * 1024, StorageTier::Hot).await;
        let slab_a_id = slab_a.slab_id();
        let slab_b_id = slab_b.slab_id();

        let vol = VolumeId::new();

        // Allocate 5 extents in slab A
        let mut gem = GlobalExtentMap::new();
        for i in 0..5 {
            let slot = slab_a.allocate(vol, i).await.unwrap();
            slab_a.write_slot(slot, 0, &vec![i as u8 + 0x10; 4096]).await.unwrap();
            gem.insert(vol, i, ExtentLocation::new(slab_a_id, slot));
        }

        let mut registry = SlabRegistry::new();
        registry.add(slab_a);
        registry.add(slab_b);

        let engine = PlacementEngine::new();
        let (_tx, rx) = tokio::sync::watch::channel(false);

        let result = engine.evacuate_slab(&mut gem, &mut registry, slab_a_id, &rx)
            .await.unwrap();

        assert_eq!(result.migrated, 5);
        assert_eq!(result.failed, 0);

        // No extents should remain on slab A
        assert!(gem.slab_extents(slab_a_id).is_empty());

        // All extents should now be on slab B
        for i in 0..5 {
            let loc = gem.lookup(vol, i).unwrap();
            assert_eq!(loc.slab_id, slab_b_id);

            // Verify data integrity
            let slab = registry.get(&slab_b_id).unwrap();
            let mut buf = vec![0u8; 4096];
            slab.read_slot(loc.slot_idx, 0, &mut buf).await.unwrap();
            assert!(buf.iter().all(|&b| b == (i as u8 + 0x10)));
        }

        // Source slab should have all slots free, once the owed frees are
        // paid (b270bfd).
        engine.release_owed(&mut registry).await;
        let src = registry.get(&slab_a_id).unwrap();
        assert_eq!(src.allocated_slots(), 0);

        cleanup(&[p1, p2]);
    }

    #[tokio::test]
    async fn test_rebalance_even() {
        // Slab A: 5 MB device → ~4 slots (small)
        // Slab B: 10 MB device → ~9 slots (larger)
        // Put all extents on slab A → A is overloaded
        let (mut slab_a, p1) = make_slab(5 * 1024 * 1024, StorageTier::Hot).await;
        let (slab_b, p2) = make_slab(10 * 1024 * 1024, StorageTier::Hot).await;
        let slab_a_id = slab_a.slab_id();
        let slab_b_id = slab_b.slab_id();
        let total_a = slab_a.total_slots();

        let vol = VolumeId::new();
        let mut gem = GlobalExtentMap::new();

        // Fill slab A completely
        for i in 0..total_a {
            let slot = slab_a.allocate(vol, i).await.unwrap();
            slab_a.write_slot(slot, 0, &vec![0xFF; 512]).await.unwrap();
            gem.insert(vol, i, ExtentLocation::new(slab_a_id, slot));
        }

        let mut registry = SlabRegistry::new();
        registry.add(slab_a);
        registry.add(slab_b);

        let engine = PlacementEngine::new();
        let (_tx, rx) = tokio::sync::watch::channel(false);
        let policies = HashMap::new();

        let result = engine.rebalance(
            &mut gem, &mut registry,
            RebalanceStrategy::EvenDistribution,
            &policies, &rx,
        ).await.unwrap();

        // Should have moved some extents to balance things out
        assert!(result.moved > 0, "rebalance should have moved at least one extent");

        // Slab B should now have some allocated extents
        let b_alloc = registry.get(&slab_b_id).unwrap().allocated_slots();
        assert!(b_alloc > 0, "slab B should have received extents");

        // Slab A should have fewer than it started with, once the owed
        // frees are paid (b270bfd).
        engine.release_owed(&mut registry).await;
        let a_alloc = registry.get(&slab_a_id).unwrap().allocated_slots();
        assert!(a_alloc < total_a, "slab A should have fewer extents after rebalance");

        cleanup(&[p1, p2]);
    }

    #[tokio::test]
    async fn test_rebalance_tier_affinity() {
        // Slab A: Cold tier — wrong tier for this volume
        // Slab B: Hot tier — preferred tier
        let (mut slab_cold, p1) = make_slab(10 * 1024 * 1024, StorageTier::Cold).await;
        let (slab_hot, p2) = make_slab(10 * 1024 * 1024, StorageTier::Hot).await;
        let cold_id = slab_cold.slab_id();
        let hot_id = slab_hot.slab_id();

        let vol = VolumeId::new();
        let mut gem = GlobalExtentMap::new();

        // Put 3 extents on the cold slab
        for i in 0..3 {
            let slot = slab_cold.allocate(vol, i).await.unwrap();
            slab_cold.write_slot(slot, 0, &vec![i as u8 + 0x50; 4096]).await.unwrap();
            gem.insert(vol, i, ExtentLocation::new(cold_id, slot));
        }

        let mut registry = SlabRegistry::new();
        registry.add(slab_cold);
        registry.add(slab_hot);

        let engine = PlacementEngine::new();
        let (_tx, rx) = tokio::sync::watch::channel(false);

        // Volume prefers hot tier
        let mut policies = HashMap::new();
        policies.insert(vol, PlacementPolicy {
            preferred_tier: StorageTier::Hot,
            tier_fallback: vec![StorageTier::Warm, StorageTier::Cold],
            ..Default::default()
        });

        let result = engine.rebalance(
            &mut gem, &mut registry,
            RebalanceStrategy::TierAffinity,
            &policies, &rx,
        ).await.unwrap();

        assert_eq!(result.moved, 3);
        assert_eq!(result.failed, 0);

        // All extents should now be on the hot slab
        for i in 0..3 {
            let loc = gem.lookup(vol, i).unwrap();
            assert_eq!(loc.slab_id, hot_id);

            // Verify data integrity
            let slab = registry.get(&hot_id).unwrap();
            let mut buf = vec![0u8; 4096];
            slab.read_slot(loc.slot_idx, 0, &mut buf).await.unwrap();
            assert!(buf.iter().all(|&b| b == (i as u8 + 0x50)));
        }

        // Cold slab should be empty
        assert!(gem.slab_extents(cold_id).is_empty());

        cleanup(&[p1, p2]);
    }

    #[test]
    fn placement_error_display() {
        let vol = VolumeId::new();
        let slab = SlabId::new();

        assert!(PlacementError::SlabFull.to_string().contains("full"));
        assert!(PlacementError::ExtentNotFound { volume_id: vol, vext_idx: 5 }
            .to_string().contains("not found"));
        assert!(PlacementError::SlabNotFound(slab).to_string().contains("not found"));
        assert!(PlacementError::NoDestination.to_string().contains("destination"));
        assert!(PlacementError::ReadFailed { slab_id: slab, slot_idx: 0, error: "io".into() }
            .to_string().contains("read failed"));
        assert!(PlacementError::WriteFailed { slab_id: slab, slot_idx: 0, error: "io".into() }
            .to_string().contains("write failed"));
        assert!(PlacementError::Other("test".into()).to_string().contains("test"));
    }

    /// #71 item 3: legs placed before a shelf label existed can end up on one
    /// shelf; rebalancing at the shelf rung moves one of them to another.
    #[tokio::test]
    async fn rebalance_by_domain_separates_legs_that_share_a_shelf() {
        use crate::placement::domain::FailureDomain;
        use crate::volume::thin::{ThinVolume, ThinVolumeHandle, PlacementPolicy};
        use crate::volume::RedundancyPolicy;

        let dir = std::env::temp_dir().join(format!("stormblock-rebalance-domain-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        let slot = 4096u64;
        let mut registry = SlabRegistry::new();
        let mut ids = Vec::new();
        for n in ["a", "b", "c"] {
            let path = dir.join(format!("{n}.bin"));
            let dev = crate::drive::filedev::FileDevice::open_with_capacity(path.to_str().unwrap(), 8 * 1024 * 1024).await.unwrap();
            let slab = crate::drive::slab::Slab::format(Arc::new(dev), slot, StorageTier::Hot).await.unwrap();
            ids.push(slab.slab_id());
            registry.add(slab);
        }
        let gem = Arc::new(crate::lockwatch::TrackedRwLock::new(GlobalExtentMap::new()));
        let registry = Arc::new(crate::lockwatch::TrackedRwLock::new(registry));

        // Only a and b exist as far as placement is concerned: quarantine c.
        registry.write().await.set_quarantined(ids[2], true);
        let vol = ThinVolume::new("m".into(), 1 << 20, slot);
        let vid = vol.id();
        let h = ThinVolumeHandle::with_redundancy(vol, gem.clone(), registry.clone(), PlacementPolicy::default(), RedundancyPolicy::mirror(2));
        for i in 0..4u64 {
            h.write(i * slot, &vec![i as u8 + 1; slot as usize]).await.unwrap();
        }
        // Now the labels arrive: a and b are one shelf, c is another.
        {
            let mut r = registry.write().await;
            let da = r.domain_of(&ids[0]).merged_under(&FailureDomain::parse("shelf=S1").unwrap());
            let db = r.domain_of(&ids[1]).merged_under(&FailureDomain::parse("shelf=S1").unwrap());
            let dc = r.domain_of(&ids[2]).merged_under(&FailureDomain::parse("shelf=S2").unwrap());
            r.set_domain(ids[0], da);
            r.set_domain(ids[1], db);
            r.set_domain(ids[2], dc);
            r.set_quarantined(ids[2], false);
        }
        let engine = PlacementEngine::new();
        let (_tx, rx) = tokio::sync::watch::channel(false);
        let result = {
            let mut g = gem.write().await;
            let mut r = registry.write().await;
            engine.rebalance(&mut g, &mut r, RebalanceStrategy::ByFailureDomain { rung: "shelf".into() }, &HashMap::new(), &rx).await.unwrap()
        };
        assert!(result.moved >= 4, "{result:?}");
        let g = gem.read().await;
        let r = registry.read().await;
        for i in 0..4u64 {
            let loc = g.lookup(vid, i).unwrap();
            let legs: Vec<Leg> = loc.legs().collect();
            assert_eq!(legs.len(), 2);
            assert!(!r.domain_of(&legs[0].slab_id).same_at(&r.domain_of(&legs[1].slab_id), "shelf"), "extent {i} legs on different shelves");
        }
        drop((g, r));
        for i in 0..4u64 {
            let mut buf = vec![0u8; slot as usize];
            h.read(i * slot, &mut buf).await.unwrap();
            assert!(buf.iter().all(|&x| x == i as u8 + 1));
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Counts the writes that reach a device (#723).
    struct CountWrites(Arc<dyn BlockDevice>, std::sync::atomic::AtomicUsize);

    #[async_trait::async_trait]
    impl BlockDevice for CountWrites {
        fn id(&self) -> &crate::drive::DeviceId { self.0.id() }
        fn capacity_bytes(&self) -> u64 { self.0.capacity_bytes() }
        fn block_size(&self) -> u32 { self.0.block_size() }
        fn optimal_io_size(&self) -> u32 { self.0.optimal_io_size() }
        fn device_type(&self) -> crate::drive::DriveType { self.0.device_type() }
        async fn read(&self, o: u64, b: &mut [u8]) -> crate::drive::DriveResult<usize> { self.0.read(o, b).await }
        async fn write(&self, o: u64, b: &[u8]) -> crate::drive::DriveResult<usize> {
            self.1.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            self.0.write(o, b).await
        }
        async fn flush(&self) -> crate::drive::DriveResult<()> { self.0.flush().await }
        async fn discard(&self, o: u64, l: u64) -> crate::drive::DriveResult<()> { self.0.discard(o, l).await }
    }

    /// #723 (an X9's drive-managed SMR disk): four neighbouring slots, each
    /// shared by three maps (a golden and two clones), moved as a window
    /// reach the destination as their runs' writes and nothing else; their share counts
    /// change in memory and reach the table with their entries at the next
    /// sync (#171), where they read back as 3. Each share used to be a table
    /// write of its own, synchronously, between the runs: here eight more.
    #[tokio::test]
    async fn a_window_of_shared_slots_is_one_write_and_its_shares_come_with_the_sync() {
        let dir = std::env::temp_dir().join("stormblock-placement-slab-test");
        std::fs::create_dir_all(&dir).unwrap();
        let (mut src, p1) = make_slab(32 * 1024 * 1024, StorageTier::Hot).await;
        let p2 = dir.join(format!("pl-{}.bin", uuid::Uuid::new_v4().simple())).display().to_string();
        let inner: Arc<dyn BlockDevice> = Arc::new(FileDevice::open_with_capacity(&p2, 32 * 1024 * 1024).await.unwrap());
        let counted = Arc::new(CountWrites(inner.clone(), Default::default()));
        let dest_dev: Arc<dyn BlockDevice> = counted.clone();
        let dest = Slab::format(dest_dev.clone(), DEFAULT_SLOT_SIZE, StorageTier::Hot).await.unwrap();
        let (src_id, dest_id) = (src.slab_id(), dest.slab_id());
        let slot = DEFAULT_SLOT_SIZE;
        let maps = [VolumeId::new(), VolumeId::new(), VolumeId::new()];
        let mut gem = GlobalExtentMap::new();
        let mut legs = Vec::new();
        for v in 0..4u64 {
            let idx = src.allocate(maps[0], v).await.unwrap();
            src.inc_ref(idx).await.unwrap();
            src.inc_ref(idx).await.unwrap();
            src.write_slot(idx, 0, &vec![0x30 + v as u8; slot as usize]).await.unwrap();
            for m in &maps {
                let mut loc = ExtentLocation::new(src_id, idx);
                loc.ref_count = 3;
                gem.insert(*m, v, loc);
            }
            legs.push((v, Leg::new(src_id, idx)));
        }
        src.sync().await.unwrap();
        let mut registry = SlabRegistry::new();
        registry.add(src);
        registry.add(dest);
        let gem = crate::lockwatch::TrackedRwLock::new(gem);
        let registry = crate::lockwatch::TrackedRwLock::new(registry);
        let engine = PlacementEngine::new();
        let fences: Vec<_> = legs.iter().map(|(_, l)| crate::volume::fence::try_exclusive(*l).unwrap()).collect();
        let items: Vec<_> = legs.iter().zip(&fences).map(|((v, l), f)| (maps[1], *v, *l, f)).collect();
        let before = counted.1.load(std::sync::atomic::Ordering::SeqCst);
        let (outs, _) = engine.migrate_window_unlocked(&gem, &registry, &items, dest_id, 64 << 20, 4, true).await;
        let writes = counted.1.load(std::sync::atomic::Ordering::SeqCst) - before;
        drop(items);
        drop(fences);
        let mut dest_slots = Vec::new();
        for o in &outs {
            match o {
                Ok(WindowMove::Moved { dest_slot }) => dest_slots.push(*dest_slot),
                other => panic!("not moved: {other:?}"),
            }
        }
        // A run is at most half the window (so one half is read while the
        // other is written): two runs, three if the reads arrive unevenly.
        // Never a table write for a share: that was eight more.
        assert!((1..=3).contains(&writes), "{writes} writes: the window's runs only, no table write for a share (#723)");
        // Every map follows, every byte as it was.
        {
            let g = gem.read().await;
            for (v, _) in &legs {
                for m in &maps {
                    assert_eq!(g.lookup(*m, *v).unwrap().slab_id, dest_id);
                }
            }
        }
        registry.read().await.get(&dest_id).unwrap().sync().await.unwrap();
        // The table on the device, read afresh: three shares each.
        let reopened = Slab::open(inner.clone()).await.unwrap();
        for (i, d) in dest_slots.iter().enumerate() {
            assert_eq!(reopened.shares(*d).await, 3, "slot {d}: its shares on the device");
            let mut buf = vec![0u8; slot as usize];
            reopened.read_slot(*d, 0, &mut buf).await.unwrap();
            assert!(buf.iter().all(|b| *b == 0x30 + i as u8), "slot {d}: its bytes");
        }
        let _ = std::fs::remove_file(&p1);
        let _ = std::fs::remove_file(&p2);
    }
}
