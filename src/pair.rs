//! A system pair (#350, owner 2026-10-08; decided 1B + 2A, 2026-10-17).
//!
//! Two drives, each laid as a whole node disk (its own boot area, system slab
//! and data slab), so either boots the node alone. The system half is the same
//! goldens on both, two identical lays; the data half, the part that changes,
//! is mirrored. Both are one mechanism here: every volume of the node is
//! `mirror:2` spread at `drive`, its second leg on the other drive (the
//! per-volume mirror of #142/#146, never a drive-level RAID). A sealed golden
//! is never written, so its two legs stay identical; they are compared once
//! when the pair is made (the "checked by digest" of the issue).
//!
//! The two data slabs name each other in their headers (`partner`, #402's
//! field), which is how `/init` finds either drive from the other. A drive
//! that is missing is a degraded mirror (named in health), and the pair is
//! made whole again by [`pair_up`] at the next start once it is back or
//! replaced.
//!
//! A `storage:` layout (#573) uses the same mechanism for its system legs:
//! every System-role volume `mirror:n` at `drive`, `n` the drives here that
//! carry a System slab ([`legs_up_unlocked`]); its data half is on the
//! node-data stormraid set instead, redundant below the slab.

use std::collections::HashSet;
use std::sync::Arc;

use crate::drive::slab::{SlabId, SlabRole};
use crate::lockwatch::TrackedMutex;
use crate::volume::redundancy::{Redundancy, RedundancyPolicy};
use crate::volume::thin::ResyncOptions;
use crate::volume::{VolumeId, VolumeManager};

/// The rung a pair's legs differ at: one leg on each drive.
pub const PAIR_RUNG: &str = "drive";

/// What making (or mending) a pair did.
#[derive(Debug, Default, Clone, serde::Serialize)]
pub struct PairReport {
    /// Volumes whose policy became `mirror:2` here.
    pub policies_set: usize,
    /// Volumes resynced.
    pub volumes: usize,
    /// Legs written onto the other drive.
    pub legs_added: usize,
    pub bytes_copied: u64,
    /// Sealed volumes whose two legs were compared, and extents compared.
    pub sealed_checked: usize,
    pub extents_compared: usize,
    /// What did not come out whole: a volume and why.
    pub problems: Vec<String>,
}

impl PairReport {
    pub fn is_whole(&self) -> bool {
        self.problems.is_empty()
    }
}

/// The local data slabs that name each other (#350): `(ours, partner)` for
/// each data slab registered whose header names a partner. A partner that is
/// not registered is a missing drive.
pub async fn pairs_registered(mgr: &VolumeManager) -> Vec<(SlabId, SlabId, bool)> {
    let reg = mgr.registry().read().await;
    reg.iter()
        .filter(|(_, s)| s.role() == SlabRole::Data)
        .filter_map(|(id, s)| s.partner().map(|p| (*id, p, reg.get(&p).is_some_and(|q| q.role() == SlabRole::Data))))
        .collect()
}

/// Whether this node is a system pair: a registered data slab names another
/// data slab as its partner (#402's split names a data slab from a *system*
/// slab, which is not a pair).
pub async fn is_pair(mgr: &VolumeManager) -> bool {
    !pairs_registered(mgr).await.is_empty()
}

/// Make the pair whole, holding the manager only to read what it needs and
/// to write the records (#364): every volume `mirror:2`, resynced onto the
/// other drive; the sealed ones' two legs compared. Safe on a live node: a
/// resync takes each extent's lock as I/O does (#146).
pub async fn pair_up_unlocked(vm: &TrackedMutex<VolumeManager>) -> PairReport {
    mirror_up_unlocked(vm, None, 2).await
}

/// The policy a pair (`n` = 2) or a `storage:` layout's legs (#573) give a
/// volume, when it has fewer copies: `mirror:n` at [`PAIR_RUNG`], a copy on
/// each drive. A parity volume (already redundant across drives) and one with
/// more copies keep theirs.
pub(crate) fn mirror_policy(current: &RedundancyPolicy, n: u8) -> Option<RedundancyPolicy> {
    match current.scheme {
        Redundancy::None => Some(RedundancyPolicy::mirror(n).at(PAIR_RUNG)),
        Redundancy::Mirror { copies } if copies < n => Some(RedundancyPolicy::mirror(n).at(PAIR_RUNG)),
        _ => None,
    }
}

/// The drives that carry a System slab here (#573): distinct at [`PAIR_RUNG`],
/// quarantined slabs (an appliance's, on their way out) not counted.
pub async fn system_legs_here(mgr: &VolumeManager) -> usize {
    let reg = mgr.registry().read().await;
    let mut seen: Vec<crate::placement::domain::FailureDomain> = Vec::new();
    for (id, s) in reg.iter() {
        if s.role() != SlabRole::System || reg.is_quarantined(id) {
            continue;
        }
        let d = reg.domain_of(id);
        if !seen.iter().any(|x| x.same_at(&d, PAIR_RUNG)) {
            seen.push(d);
        }
    }
    seen.len()
}

/// Count the drives with the system half here and tell the manager (#866),
/// so a System-role volume made or cloned from now on is mirrored across
/// them from its first write. Returns the count.
pub async fn note_system_legs(vm: &TrackedMutex<VolumeManager>) -> usize {
    let mut m = vm.lock().await;
    let here = system_legs_here(&m).await;
    m.set_system_legs(if here >= 2 { here } else { 0 });
    here
}

/// A `storage:` layout's system half on every leg (#573): every System-role
/// volume `mirror:n`, `n` the drives here with a System slab, resynced onto
/// each; the data half (on the node-data set, redundant already) untouched.
/// One leg here is nothing to mirror onto: said, and nothing changes. The
/// number of legs expected is said beside the number here, so a leg missing
/// is never silent.
pub async fn legs_up_unlocked(vm: &TrackedMutex<VolumeManager>, expected: usize) -> PairReport {
    let here = note_system_legs(vm).await;
    if here < expected {
        println!(
            "WARNING: SYSTEM LEGS DEGRADED: {here} of {expected} drive(s) with the system half are here; \
             the system volumes run on {here} copy(ies) until the rest are back or replaced (#573)"
        );
        tracing::warn!("system legs degraded: {here} of {expected} here");
    }
    if here < 2 {
        return PairReport::default();
    }
    let n = u8::try_from(here).unwrap_or(u8::MAX);
    mirror_up_unlocked(vm, Some(SlabRole::System), n).await
}

/// Every volume (of `role`, when one is named) given `copies` copies at
/// [`PAIR_RUNG`] and resynced, holding the manager only to read what it needs
/// and to write the records (#364); the sealed ones' legs compared when any
/// were written.
async fn mirror_up_unlocked(vm: &TrackedMutex<VolumeManager>, role: Option<SlabRole>, copies: u8) -> PairReport {
    let mut report = PairReport::default();
    let (handles, sealed, gem, registry) = {
        let m = vm.lock().await;
        let ids = m.volume_ids();
        let handles: Vec<(VolumeId, Arc<crate::volume::thin::ThinVolumeHandle>)> = ids
            .iter()
            .filter_map(|id| m.get_volume_handle(id).map(|h| (*id, h)))
            .filter(|(_, h)| role.is_none_or(|r| h.placement_role() == r))
            .collect();
        // Only the goldens this pass mirrors are compared (#608): a sealed
        // volume of another role (the data half's pvc blanks) or of a parity
        // scheme was never given a second leg here, and every extent of it
        // read as "one leg only".
        let sealed: HashSet<VolumeId> = handles
            .iter()
            .filter(|(id, h)| m.is_sealed(id) && !h.redundancy().scheme.is_parity())
            .map(|(id, _)| *id)
            .collect();
        (handles, sealed, m.gem().clone(), m.registry().clone())
    };
    for (id, h) in &handles {
        if h.refused().is_some() {
            continue;
        }
        if let Some(p) = mirror_policy(&h.redundancy(), copies) {
            match h.set_redundancy(p) {
                Ok(()) => report.policies_set += 1,
                Err(e) => report.problems.push(format!("{}: {e}", id.0)),
            }
        }
    }
    let mut owed = Vec::new();
    for (id, h) in &handles {
        if h.redundancy().scheme.is_parity() {
            continue;
        }
        let mut r = h.resync_with(&ResyncOptions::default()).await;
        // A volume deleted while the pass ran (#610: two minutes after the
        // list was taken) had nothing left to mirror: not a fault.
        if r.legs_added + r.legs_rebuilt == 0 && h.refused().is_some_and(|w| w.contains("has been deleted")) {
            tracing::debug!("legs: {} was deleted during the pass", id.0);
            continue;
        }
        report.volumes += 1;
        report.legs_added += r.legs_added + r.legs_rebuilt;
        report.bytes_copied += r.bytes_copied;
        if r.unrecoverable > 0 || !r.errors.is_empty() {
            report.problems.push(format!(
                "{}: {} extent(s) not mirrored{}",
                id.0,
                r.unrecoverable,
                r.errors.first().map(|e| format!(" ({e})")).unwrap_or_default()
            ));
        }
        owed.push((h.clone(), std::mem::take(&mut r.owed)));
    }
    // The replaced slots only once the maps that stopped naming them are on
    // disk (#366). A pass that changed nothing (the periodic mend's usual
    // case, #866) writes nothing.
    let changed = report.policies_set > 0 || report.legs_added > 0 || owed.iter().any(|(_, o)| !o.is_empty());
    if !changed {
        return report;
    }
    match VolumeManager::persist_detached_checked(vm).await {
        Ok(()) => {
            for (h, o) in owed {
                h.release_slots(&o).await;
            }
        }
        Err(e) => report.problems.push(format!("the pair's records were not written: {e}")),
    }
    // The goldens' legs compared when this wrote any: a pair made, or a
    // drive mirrored again. A start that found the pair whole reads nothing.
    if report.legs_added > 0 {
        compare_sealed(&gem, &registry, &sealed, &mut report).await;
    }
    report
}

/// Mend the pair at a start (#350): when both drives are here, every volume
/// mirrored onto both (a drive back after a boot without it, or a new one in
/// its place, or a pair cut off before it was made). Nothing when the node
/// is not a pair or its other drive is missing (health says degraded).
pub async fn mend_at_start(vm: &TrackedMutex<VolumeManager>) -> Option<PairReport> {
    let pairs = pairs_registered(&*vm.lock().await).await;
    if pairs.is_empty() {
        return None;
    }
    if pairs.iter().any(|(_, _, here)| !here) {
        let missing: Vec<String> = pairs.iter().filter(|(_, _, h)| !*h).map(|(_, p, _)| p.0.to_string()).collect();
        println!(
            "WARNING: system pair degraded: the other drive (data slab {}) is not here; every volume runs on this \
             drive alone until it is back or replaced (#350)",
            missing.join(", ")
        );
        tracing::warn!("system pair degraded: data slab(s) {} missing", missing.join(", "));
        return None;
    }
    Some(pair_up_unlocked(vm).await)
}

/// [`pair_up_unlocked`] for a manager no one else holds (boot-local, tests).
pub async fn pair_up(mgr: VolumeManager) -> (VolumeManager, PairReport) {
    let vm = TrackedMutex::new(mgr);
    let r = pair_up_unlocked(&vm).await;
    (vm.into_inner().expect("nothing else holds the manager after the pairing"), r)
}

/// Every sealed volume's extents with two legs: both legs read and compared
/// (#350: the system half "checked by digest" on both drives).
async fn compare_sealed(
    gem: &Arc<crate::lockwatch::TrackedRwLock<crate::volume::gem::GlobalExtentMap>>,
    registry: &Arc<crate::lockwatch::TrackedRwLock<crate::drive::slab_registry::SlabRegistry>>,
    sealed: &HashSet<VolumeId>,
    report: &mut PairReport,
) {
    let _pin = match crate::volume::gem::pin_resident(gem).await {
        Ok(p) => p,
        Err(e) => {
            report.problems.push(format!("loading extent maps to compare the goldens: {e}"));
            return;
        }
    };
    for id in sealed {
        let locs: Vec<(u64, Vec<crate::volume::gem::Leg>)> = {
            let g = gem.read().await;
            match g.get_volume_map(id) {
                Some(m) => m.extents.iter().map(|(v, l)| (v, l.legs().collect())).collect(),
                None => continue,
            }
        };
        report.sealed_checked += 1;
        for (vext, legs) in locs {
            if legs.len() < 2 {
                report.problems.push(format!("{} extent {vext}: one leg only", id.0));
                continue;
            }
            let mut first: Option<Vec<u8>> = None;
            for leg in &legs {
                let reg = registry.read().await;
                let Some(slab) = reg.get(&leg.slab_id) else {
                    report.problems.push(format!("{} extent {vext}: slab {} not here", id.0, leg.slab_id.0));
                    break;
                };
                let mut buf = vec![0u8; slab.slot_size() as usize];
                if let Err(e) = slab.read_slot(leg.slot_idx, 0, &mut buf).await {
                    report.problems.push(format!("{} extent {vext}: reading slab {}: {e}", id.0, leg.slab_id.0));
                    break;
                }
                drop(reg);
                match &first {
                    None => first = Some(buf),
                    Some(f) if *f != buf => {
                        report.problems.push(format!("{} extent {vext}: the legs differ", id.0));
                        break;
                    }
                    Some(_) => {}
                }
            }
            report.extents_compared += 1;
        }
    }
}

/// What a system move did (#350).
#[derive(Debug, Clone, serde::Serialize)]
pub struct MoveReport {
    pub from: String,
    pub to: String,
    pub extents_moved: u64,
    /// The new drive boots on its own (its boot area laid).
    pub bootable: bool,
    /// Slabs on the old drive that point to the new one.
    pub pointer_slabs: usize,
    /// The data slab on the new drive, which the pointer names.
    pub data_slab: String,
}

/// A system move's state, for `GET /api/v1/system/move`: one at a time.
#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct MoveStatus {
    /// `idle`, `moving`, `done` or `failed`.
    pub state: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub from: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub to: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub report: Option<MoveReport>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

static MOVE: std::sync::Mutex<Option<MoveStatus>> = std::sync::Mutex::new(None);

/// The move's state now.
pub fn move_status() -> MoveStatus {
    MOVE.lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
        .unwrap_or(MoveStatus { state: "idle", ..Default::default() })
}

/// Take the move for one caller: `false` when one is under way.
pub fn move_begin(from: Option<&str>, to: &str) -> bool {
    let mut m = MOVE.lock().unwrap_or_else(|e| e.into_inner());
    if m.as_ref().is_some_and(|s| s.state == "moving") {
        return false;
    }
    *m = Some(MoveStatus { state: "moving", from: from.map(str::to_string), to: Some(to.to_string()), ..Default::default() });
    true
}

/// How the move ended.
pub fn move_end(r: Result<MoveReport, String>) {
    let mut m = MOVE.lock().unwrap_or_else(|e| e.into_inner());
    let prev = m.take().unwrap_or_default();
    *m = Some(match r {
        Ok(rep) => MoveStatus { state: "done", from: Some(rep.from.clone()), to: Some(rep.to.clone()), report: Some(rep), error: None },
        Err(e) => MoveStatus { state: "failed", from: prev.from, to: prev.to, report: None, error: Some(e) },
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::drive::slab::Slab;
    use crate::placement::StorageTier;

    #[test]
    fn a_volume_short_of_copies_is_raised_and_no_other() {
        let none = RedundancyPolicy::default();
        assert_eq!(mirror_policy(&none, 3).map(|p| p.scheme), Some(Redundancy::Mirror { copies: 3 }));
        assert_eq!(mirror_policy(&RedundancyPolicy::mirror(2), 3).map(|p| p.scheme), Some(Redundancy::Mirror { copies: 3 }));
        assert!(mirror_policy(&RedundancyPolicy::mirror(3), 3).is_none(), "as many copies: kept");
        assert!(mirror_policy(&RedundancyPolicy::mirror(4), 3).is_none(), "more copies: kept");
    }

    /// Three drives each with a System slab (#573): a system volume ends
    /// `mirror:3`, a copy of every extent on each drive; a data volume is
    /// left alone; a fourth leg expected and missing is degraded, not a
    /// failure.
    #[tokio::test]
    async fn the_system_half_is_mirrored_onto_every_leg() {
        let dir = tempfile::tempdir().unwrap();
        let slot = 64 * 1024;
        let mut mgr = VolumeManager::new(slot);
        let mut drives = Vec::new();
        for n in ["a", "b", "c"] {
            let p = dir.path().join(format!("leg-{n}.raw")).display().to_string();
            let dev = crate::drive::filedev::FileDevice::open_with_capacity(&p, 16 * 1024 * 1024).await.unwrap();
            let slab = Slab::format(Arc::new(dev), slot, StorageTier::Hot).await.unwrap();
            assert_eq!(slab.role(), SlabRole::System);
            drives.push(slab.slab_id());
            mgr.add_slab(slab).await;
        }
        assert_eq!(system_legs_here(&mgr).await, 3);
        let sys = mgr.create_volume_with("sys", 1 << 20, crate::volume::CreateOptions::default()).await.unwrap();
        {
            let v = mgr.get_volume(&sys).unwrap();
            v.write(0, &vec![0x5au8; 4 * slot as usize]).await.unwrap();
            v.flush().await.unwrap();
        }
        let vm = TrackedMutex::new(mgr);
        let r = legs_up_unlocked(&vm, 4).await;
        assert!(r.is_whole(), "{r:?}");
        assert_eq!(r.policies_set, 1, "{r:?}");
        assert!(r.legs_added >= 8, "two more legs of each of four extents: {r:?}");
        let m = vm.lock().await;
        assert_eq!(m.get_volume_handle(&sys).unwrap().redundancy().scheme, Redundancy::Mirror { copies: 3 });
        let _pin = crate::volume::gem::pin_resident(m.gem()).await.unwrap();
        let g = m.gem().read().await;
        let map = g.get_volume_map(&sys).unwrap();
        let mut n = 0;
        for (v, loc) in map.extents.iter() {
            let legs: HashSet<SlabId> = loc.legs().map(|l| l.slab_id).collect();
            assert_eq!(legs, drives.iter().copied().collect(), "extent {v}: a leg on every drive");
            n += 1;
        }
        assert_eq!(n, 4);
        drop(g);
        drop(m);
        // Whole already: a second pass writes nothing.
        let again = legs_up_unlocked(&vm, 3).await;
        assert!(again.is_whole() && again.legs_added == 0 && again.policies_set == 0, "{again:?}");
    }

    /// #866: on a node whose system half is on three legs, a System volume
    /// made after the count, and a clone of one made before it, are
    /// `mirror:3` from their first write, so the mend finds nothing to add;
    /// a data volume and a pinned one are left alone.
    #[tokio::test]
    async fn a_system_volume_made_after_the_count_is_on_every_leg_from_its_first_write() {
        use crate::drive::slab::SlabFormat;
        let dir = tempfile::tempdir().unwrap();
        let slot = 64 * 1024;
        let mut mgr = VolumeManager::new(slot);
        let mut legs = Vec::new();
        for n in ["a", "b", "c"] {
            let p = dir.path().join(format!("leg-{n}.raw")).display().to_string();
            let dev = crate::drive::filedev::FileDevice::open_with_capacity(&p, 16 * 1024 * 1024).await.unwrap();
            let slab = Slab::format(Arc::new(dev), slot, StorageTier::Hot).await.unwrap();
            legs.push(slab.slab_id());
            mgr.add_slab(slab).await;
        }
        let p = dir.path().join("data.raw").display().to_string();
        let dev = crate::drive::filedev::FileDevice::open_with_capacity(&p, 16 * 1024 * 1024).await.unwrap();
        mgr.add_slab(Slab::format_with(Arc::new(dev), SlabFormat::new(slot, StorageTier::Hot).with_role(SlabRole::Data)).await.unwrap()).await;
        let before = mgr.create_volume_with("before", 4 * slot, crate::volume::CreateOptions::default()).await.unwrap();
        assert!(mgr.get_volume_handle(&before).unwrap().redundancy().is_none(), "not counted yet");
        let vm = TrackedMutex::new(mgr);
        assert_eq!(note_system_legs(&vm).await, 3);
        let mut m = vm.lock().await;
        assert_eq!(m.system_legs(), 3);
        let sys = m.create_volume_with("after", 4 * slot, crate::volume::CreateOptions::default()).await.unwrap();
        let clone = m.create_snapshot(before, "clone").await.unwrap();
        let data = m
            .create_volume_with("data", 4 * slot, crate::volume::CreateOptions::default().in_role(SlabRole::Data))
            .await
            .unwrap();
        for id in [sys, clone] {
            assert_eq!(m.get_volume_handle(&id).unwrap().redundancy().scheme, Redundancy::Mirror { copies: 3 });
            let v = m.get_volume(&id).unwrap();
            v.write(0, &vec![0x66u8; 2 * slot as usize]).await.unwrap();
            v.flush().await.unwrap();
        }
        assert!(m.get_volume_handle(&data).unwrap().redundancy().is_none(), "the data half is the set's");
        {
            let _pin = crate::volume::gem::pin_resident(m.gem()).await.unwrap();
            let g = m.gem().read().await;
            for id in [sys, clone] {
                for (v, loc) in g.get_volume_map(&id).unwrap().extents.iter() {
                    let on: HashSet<SlabId> = loc.legs().map(|l| l.slab_id).collect();
                    assert_eq!(on, legs.iter().copied().collect(), "{id:?} extent {v}: on every leg from its write");
                }
            }
        }
        drop(m);
        let r = legs_up_unlocked(&vm, 3).await;
        assert!(r.is_whole(), "{r:?}");
        assert_eq!(r.legs_added, 0, "nothing left for the mend: {r:?}");
    }

    /// #866: a golden shared by a clone, with more extents than one publish
    /// slice, mirrored by the mend: every shared extent on every leg in both
    /// maps (forge1's 12,930 legs were published under one guard).
    #[tokio::test]
    async fn the_mend_publishes_a_shared_golden_in_slices() {
        let dir = tempfile::tempdir().unwrap();
        let slot = 64 * 1024;
        let mut mgr = VolumeManager::new(slot);
        let mut legs = Vec::new();
        for n in ["a", "b"] {
            let p = dir.path().join(format!("leg-{n}.raw")).display().to_string();
            let dev = crate::drive::filedev::FileDevice::open_with_capacity(&p, 64 * 1024 * 1024).await.unwrap();
            let slab = Slab::format(Arc::new(dev), slot, StorageTier::Hot).await.unwrap();
            legs.push(slab.slab_id());
            mgr.add_slab(slab).await;
        }
        let extents = 600u64;
        let golden = mgr.create_volume_with("golden", extents * slot, crate::volume::CreateOptions::default()).await.unwrap();
        {
            let v = mgr.get_volume(&golden).unwrap();
            for e in 0..extents {
                v.write(e * slot, &vec![(e % 251) as u8; 4096]).await.unwrap();
            }
            v.flush().await.unwrap();
        }
        mgr.seal_volume(golden, None).await.unwrap();
        let clone = mgr.create_snapshot(golden, "clone").await.unwrap();
        let vm = TrackedMutex::new(mgr);
        let r = legs_up_unlocked(&vm, 2).await;
        assert!(r.is_whole(), "{:?}", r.problems);
        assert!(r.legs_added as u64 >= extents, "a second leg of each shared extent: {r:?}");
        let m = vm.lock().await;
        let _pin = crate::volume::gem::pin_resident(m.gem()).await.unwrap();
        let g = m.gem().read().await;
        for id in [golden, clone] {
            let map = g.get_volume_map(&id).unwrap();
            assert_eq!(map.extents.iter().count() as u64, extents);
            for (v, loc) in map.extents.iter() {
                let on: HashSet<SlabId> = loc.legs().map(|l| l.slab_id).collect();
                assert_eq!(on, legs.iter().copied().collect(), "{id:?} extent {v}: on both legs");
            }
        }
    }

    /// #866 at forge1's size: 12,930 legs to add, all shared, in maps of
    /// about a million extents. How long anyone else waits for each of the
    /// engine-wide locks while the mend runs; forge1's waited 342 s for the
    /// extent map. Release build, `ci-legs-mend-scale.sh`: minutes in debug.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[ignore = "a measurement at scale: ci-legs-mend-scale.sh"]
    async fn the_mend_at_forge1s_size_lets_every_lock_go() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::time::{Duration, Instant};
        const LEGS: u64 = 12_930;
        const GOLDENS: u64 = 5;
        const CLONES: u64 = 75;
        let dir = tempfile::tempdir().unwrap();
        let slot = 64 * 1024;
        let mut mgr = VolumeManager::new(slot);
        for n in ["a", "b"] {
            let p = dir.path().join(format!("leg-{n}.raw")).display().to_string();
            let dev = crate::drive::filedev::FileDevice::open_with_capacity(&p, 2 << 30).await.unwrap();
            mgr.add_slab(Slab::format(Arc::new(dev), slot, StorageTier::Hot).await.unwrap()).await;
        }
        let each = LEGS / GOLDENS;
        for g in 0..GOLDENS {
            let id = mgr.create_volume_with(&format!("golden-{g}"), each * slot, crate::volume::CreateOptions::default()).await.unwrap();
            {
                let v = mgr.get_volume(&id).unwrap();
                for e in 0..each {
                    v.write(e * slot, &[(e % 251) as u8; 4096]).await.unwrap();
                }
                v.flush().await.unwrap();
            }
            mgr.seal_volume(id, None).await.unwrap();
            for c in 0..CLONES {
                mgr.create_snapshot(id, &format!("clone-{g}-{c}")).await.unwrap();
            }
        }
        let (gem, registry) = (mgr.gem().clone(), mgr.registry().clone());
        let sweep = {
            let _pin = crate::volume::gem::pin_resident(&gem).await.unwrap();
            let mut g = gem.write().await;
            let nobody = crate::volume::gem::Leg::new(SlabId(uuid::Uuid::new_v4()), 0);
            let t = Instant::now();
            assert_eq!(g.add_legs_beside(&[(nobody, nobody)]), 0);
            println!("SCALE maps hold {} extents; one sweep of them {:.1?}", g.total_extents(), t.elapsed());
            t.elapsed()
        };
        let vm = Arc::new(TrackedMutex::new(mgr));
        let stop = Arc::new(AtomicBool::new(false));
        // One waiter a lock, as a flush or an API call is: the longest wait,
        // and how many waits there were.
        macro_rules! probe {
            ($take:expr) => {{
                let stop = stop.clone();
                tokio::spawn(async move {
                    let (mut worst, mut n) = (Duration::ZERO, 0u64);
                    while !stop.load(Ordering::Relaxed) {
                        let t = Instant::now();
                        drop($take.await);
                        worst = worst.max(t.elapsed());
                        n += 1;
                        tokio::time::sleep(Duration::from_millis(1)).await;
                    }
                    (worst, n)
                })
            }};
        }
        let (g1, g2, r1, v1) = (gem.clone(), gem.clone(), registry.clone(), vm.clone());
        let probes = [
            ("extent map, read", probe!(g1.read())),
            ("extent map, write", probe!(g2.write())),
            ("slab registry, write", probe!(r1.write())),
            ("volume manager", probe!(v1.lock())),
        ];
        let t = Instant::now();
        let r = legs_up_unlocked(&vm, 2).await;
        let took = t.elapsed();
        stop.store(true, Ordering::Relaxed);
        println!("SCALE mend: {} legs added in {took:.1?}; one sweep a leg would be {:.0?}", r.legs_added, sweep * LEGS as u32);
        assert!(r.is_whole(), "{:?}", r.problems);
        assert_eq!(r.legs_added as u64, LEGS, "{r:?}");
        let mut long = Vec::new();
        for (name, p) in probes {
            let (worst, n) = p.await.unwrap();
            println!("SCALE {name}: longest wait {worst:.1?} of {n}");
            if worst > Duration::from_secs(2) {
                long.push(name);
            }
        }
        assert!(long.is_empty(), "waited over 2 s for: {long:?}");
    }

    /// #608 (pvetest3 12.86): a sealed volume of the data half (a pvc
    /// blank, sparse ext4) is not one the legs mirror, and is not reported
    /// as "one leg only" for every extent it maps.
    #[tokio::test]
    async fn a_sealed_data_volume_is_not_a_system_leg_problem() {
        use crate::drive::slab::SlabFormat;
        let dir = tempfile::tempdir().unwrap();
        let slot = 64 * 1024;
        let mut mgr = VolumeManager::new(slot);
        for n in ["a", "b"] {
            let p = dir.path().join(format!("leg-{n}.raw")).display().to_string();
            let dev = crate::drive::filedev::FileDevice::open_with_capacity(&p, 16 * 1024 * 1024).await.unwrap();
            mgr.add_slab(Slab::format(Arc::new(dev), slot, StorageTier::Hot).await.unwrap()).await;
        }
        let p = dir.path().join("data.raw").display().to_string();
        let dev = crate::drive::filedev::FileDevice::open_with_capacity(&p, 16 * 1024 * 1024).await.unwrap();
        let data = Slab::format_with(Arc::new(dev), SlabFormat::new(slot, StorageTier::Hot).with_role(SlabRole::Data)).await.unwrap();
        mgr.add_slab(data).await;
        let blank = mgr
            .create_volume_with("pvc-ext4j-1024m", 16 * slot, crate::volume::CreateOptions::default().in_role(SlabRole::Data))
            .await
            .unwrap();
        {
            let v = mgr.get_volume(&blank).unwrap();
            for at in [0, 4, 8] {
                v.write(at * slot, &vec![0x11u8; 4096]).await.unwrap();
            }
            v.flush().await.unwrap();
        }
        mgr.seal_volume(blank, None).await.unwrap();
        let sys = mgr.create_volume_with("sys", 4 * slot, crate::volume::CreateOptions::default()).await.unwrap();
        mgr.get_volume(&sys).unwrap().write(0, &vec![0x22u8; slot as usize]).await.unwrap();
        mgr.seal_volume(sys, None).await.unwrap();
        let vm = TrackedMutex::new(mgr);
        let r = legs_up_unlocked(&vm, 2).await;
        assert!(r.is_whole(), "{:?}", r.problems);
        assert!(!r.problems.iter().any(|p| p.contains("one leg only")), "{:?}", r.problems);
        assert_eq!(r.sealed_checked, 1, "the system golden is compared, the data blank is not: {r:?}");
    }

    /// #610: a volume deleted while the pass runs is not a problem of it.
    #[tokio::test]
    async fn a_volume_deleted_during_the_pass_is_no_problem() {
        let dir = tempfile::tempdir().unwrap();
        let slot = 64 * 1024;
        let mut mgr = VolumeManager::new(slot);
        for n in ["a", "b"] {
            let p = dir.path().join(format!("leg-{n}.raw")).display().to_string();
            let dev = crate::drive::filedev::FileDevice::open_with_capacity(&p, 16 * 1024 * 1024).await.unwrap();
            mgr.add_slab(Slab::format(Arc::new(dev), slot, StorageTier::Hot).await.unwrap()).await;
        }
        let gone = mgr.create_volume_with("gone", 4 * slot, crate::volume::CreateOptions::default()).await.unwrap();
        mgr.get_volume(&gone).unwrap().write(0, &vec![0x33u8; slot as usize]).await.unwrap();
        // As the delete does to a handle the pass already holds.
        mgr.get_volume_handle(&gone).unwrap().refuse(format!("volume {} has been deleted", gone.0));
        let vm = TrackedMutex::new(mgr);
        let r = legs_up_unlocked(&vm, 2).await;
        assert!(!r.problems.iter().any(|p| p.contains("has been deleted")), "{:?}", r.problems);
        assert_eq!(r.volumes, 0, "{r:?}");
    }

    /// Three System slabs and a sealed golden of 16 extents, each extent's
    /// bytes its own; the manager and the golden.
    async fn legs_and_a_golden(dir: &tempfile::TempDir, slot: u64) -> (VolumeManager, VolumeId, Vec<u8>) {
        let mut mgr = VolumeManager::new(slot);
        for n in ["a", "b", "c"] {
            let p = dir.path().join(format!("leg-{n}.raw")).display().to_string();
            let dev = crate::drive::filedev::FileDevice::open_with_capacity(&p, 32 * 1024 * 1024).await.unwrap();
            mgr.add_slab(Slab::format(Arc::new(dev), slot, StorageTier::Hot).await.unwrap()).await;
        }
        let golden = mgr.create_volume_with("snapshot-controller.golden", 16 * slot, crate::volume::CreateOptions::default()).await.unwrap();
        let bytes: Vec<u8> = (0..16 * slot as usize).map(|i| ((i / slot as usize) as u8).wrapping_mul(37) ^ (i % 251) as u8).collect();
        {
            let v = mgr.get_volume(&golden).unwrap();
            v.write(0, &bytes).await.unwrap();
            v.flush().await.unwrap();
        }
        mgr.seal_volume(golden, None).await.unwrap();
        mgr.persist().await;
        (mgr, golden, bytes)
    }

    async fn golden_whole(vm: &TrackedMutex<VolumeManager>, golden: VolumeId, bytes: &[u8], when: &str) {
        VolumeManager::check_golden_slots_unlocked(vm, golden)
            .await
            .unwrap_or_else(|e| panic!("{when}: the golden's slots are not all counted for it: {e}"));
        let v = vm.lock().await.get_volume(&golden).unwrap();
        let mut got = vec![0u8; bytes.len()];
        v.read(0, &mut got).await.unwrap();
        assert!(got == bytes, "{when}: the golden reads as it was sealed");
    }

    /// #760 (pvetest3, 14.09 and 14.13): the system legs mirrored a
    /// container's root, a clone of snapshot-controller's golden, and the
    /// legs it added to the extents it shared were allocated as the root's,
    /// not the golden's (#370's rule, missed here). Published into every map
    /// that shared the extent, the golden's among them, they were the
    /// root's in the slot table: once the root wrote or was deleted, the
    /// golden mapped slots recorded as another volume's, then slots let go,
    /// and every clone of it was refused. A leg added to a shared extent is
    /// the shared slot's owner's.
    #[tokio::test]
    async fn legs_added_through_a_clone_are_the_goldens() {
        let dir = tempfile::tempdir().unwrap();
        let slot = 64 * 1024;
        let (mut mgr, golden, bytes) = legs_and_a_golden(&dir, slot).await;
        let root = mgr.create_snapshot(golden, "ct-root").await.unwrap();
        // The legs job resyncs the root on its own, as it did on pvetest3.
        let h = mgr.get_volume_handle(&root).unwrap();
        h.set_redundancy(RedundancyPolicy::mirror(3)).unwrap();
        let vm = TrackedMutex::new(mgr);
        let r = h.resync_with(&ResyncOptions::default()).await;
        assert!(r.errors.is_empty() && r.unrecoverable == 0, "{r:?}");
        assert!(r.legs_added >= 32, "two legs for each of 16 shared extents: {r:?}");
        VolumeManager::persist_detached(&vm).await;
        golden_whole(&vm, golden, &bytes, "after the root's resync").await;

        // The root writes one extent (copy-on-write), then is deleted.
        let rv = vm.lock().await.get_volume(&root).unwrap();
        rv.write(3 * slot, &vec![0xEE; 4096]).await.unwrap();
        rv.flush().await.unwrap();
        drop(rv);
        golden_whole(&vm, golden, &bytes, "after the root wrote").await;
        vm.lock().await.delete_volume(root).await.unwrap();
        VolumeManager::persist_detached(&vm).await;
        golden_whole(&vm, golden, &bytes, "after the root was deleted").await;
        // And it clones and is checked again, as the kubelet's next root.
        vm.lock().await.create_snapshot(golden, "ct-root-2").await.unwrap();
        golden_whole(&vm, golden, &bytes, "after the next clone").await;
    }

    /// #760: roots cloned, written and deleted while the legs job mirrors
    /// the golden and its clones: a clone made between a leg's copy and its
    /// publication shares the new leg, and the slot counts every map that
    /// names it, never the count it had when it was copied.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn roots_cloned_while_the_legs_are_laid_leave_the_golden_whole() {
        let dir = tempfile::tempdir().unwrap();
        let slot = 64 * 1024;
        let (mut mgr, golden, bytes) = legs_and_a_golden(&dir, slot).await;
        for n in 0..3 {
            mgr.create_snapshot(golden, &format!("ct-old-{n}")).await.unwrap();
        }
        let vm = Arc::new(TrackedMutex::new(mgr));
        let job = {
            let vm = vm.clone();
            tokio::spawn(async move { legs_up_unlocked(&vm, 3).await })
        };
        let mut roots = 0;
        while !job.is_finished() || roots < 8 {
            let root = vm.lock().await.create_snapshot(golden, &format!("ct-{roots}")).await.unwrap();
            let rv = vm.lock().await.get_volume(&root).unwrap();
            rv.write((roots % 16) * slot + 512, &[0xAB; 512]).await.unwrap();
            drop(rv);
            if roots % 2 == 0 {
                vm.lock().await.delete_volume(root).await.unwrap();
            }
            roots += 1;
            if roots > 400 {
                break;
            }
        }
        let r = job.await.unwrap();
        // A root deleted while the job had it listed is said and skipped, as
        // on pvetest3 (`… has been deleted`): not a problem of the golden's.
        let real: Vec<&String> = r.problems.iter().filter(|p| !p.contains("has been deleted")).collect();
        assert!(real.is_empty(), "{real:?}");
        VolumeManager::persist_detached(&vm).await;
        golden_whole(&vm, golden, &bytes, "after the legs job and the roots").await;
        // Every root that is left deleted: the golden keeps every slot.
        let left: Vec<VolumeId> = {
            let m = vm.lock().await;
            m.volume_ids().into_iter().filter(|id| *id != golden).collect()
        };
        for id in left {
            vm.lock().await.delete_volume(id).await.unwrap();
        }
        VolumeManager::persist_detached(&vm).await;
        golden_whole(&vm, golden, &bytes, "after every clone was deleted").await;
    }

    /// One leg here: nothing to mirror onto, nothing changed.
    #[tokio::test]
    async fn one_leg_alone_changes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let slot = 64 * 1024;
        let mut mgr = VolumeManager::new(slot);
        let p = dir.path().join("only.raw").display().to_string();
        let dev = crate::drive::filedev::FileDevice::open_with_capacity(&p, 16 * 1024 * 1024).await.unwrap();
        mgr.add_slab(Slab::format(Arc::new(dev), slot, StorageTier::Hot).await.unwrap()).await;
        let sys = mgr.create_volume_with("sys", 1 << 20, crate::volume::CreateOptions::default()).await.unwrap();
        let vm = TrackedMutex::new(mgr);
        let r = legs_up_unlocked(&vm, 3).await;
        assert_eq!(r.policies_set, 0);
        assert_eq!(vm.lock().await.get_volume_handle(&sys).unwrap().redundancy().scheme, Redundancy::None);
    }
}
