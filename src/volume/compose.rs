//! Composed volumes — a disk that is a *list of* goldens, not a copy of them.
//!
//! A snapshot maps one source volume onto one destination, extent for extent.
//! A composition does the same for several sources at once, each placed at its
//! own offset, so the result is a volume whose contents are the goldens it
//! names — sharing their slab slots rather than holding a second copy of them.
//!
//! That is the whole of the "virtual disk" idea. A stormcos image today lands
//! every golden twice: once into a pallet partition and once into the slab. A
//! hundred nodes is a hundred of those. Composed, a hundred nodes is one set of
//! goldens and a hundred extent maps, and cutting a new version writes maps
//! rather than gigabytes.
//!
//! Two properties make it safe to hand to a consumer:
//!
//! * **Copy-on-write is already the rule.** Shared slots carry a `ref_count`,
//!   and `ThinVolumeHandle::cow_write` copies before it changes anything. A
//!   node that writes to a composed disk gets its own slot for what it wrote
//!   and keeps sharing the rest, exactly as a clone does.
//! * **Placement is checked, not trusted.** An offset that is not slot-aligned
//!   cannot be expressed by an extent map — it would silently land at the slot
//!   below — and two components that overlap would each believe they own the
//!   slot. Both are refused with the offending pair named.

use std::collections::HashMap;

use crate::drive::slab::SlabId;
use crate::drive::slab_registry::SlabRegistry;
use crate::drive::DeviceId;
use crate::volume::extent::VolumeId;
use crate::volume::gem::GlobalExtentMap;
use crate::volume::thin::{ThinVolume, VolumeError, VolumePurpose};

/// One component of a composed volume.
#[derive(Debug, Clone)]
pub struct Component {
    /// The volume whose extents are shared in. Usually a sealed golden.
    pub source: VolumeId,
    /// Where it starts in the composed volume, in bytes. Slot-aligned.
    pub at: u64,
    /// How much of the composed volume it claims, in bytes — the source's
    /// virtual size, not what it happens to have written. A sparse golden
    /// still owns the whole span it was sized for, and the next component
    /// must start after it.
    pub span: u64,
}

impl Component {
    fn end(&self) -> u64 {
        self.at + self.span
    }
}

/// Check a shared member without reading its data. The source is sealed, so
/// identical physical legs at identical virtual extents carry identical
/// bytes, including holes and parity. Ref counts can differ after sharing.
pub(crate) fn verify_shared_map(
    gem: &GlobalExtentMap,
    dest_id: VolumeId,
    component: &Component,
    slot_size: u64,
) -> Result<(), VolumeError> {
    let bad = || {
        VolumeError::InvalidSize(format!(
            "shared member {} at {} has a different extent map",
            component.source, component.at
        ))
    };
    let source = gem.get_volume_map(&component.source);
    let dest = gem.get_volume_map(&dest_id);
    let base = component.at / slot_size;
    let slots = component.span / slot_size;
    let source_count = source.map_or(0, |m| m.extents.len());
    let dest_count = dest.map_or(0, |m| {
        m.extents
            .iter()
            .filter(|(v, _)| *v >= base && *v < base + slots)
            .count()
    });
    if source_count != dest_count {
        return Err(bad());
    }
    if let Some(source) = source {
        for (v, loc) in source.extents.iter() {
            if v >= slots
                || !dest
                    .and_then(|m| m.extents.get(&(base + v)))
                    .is_some_and(|landed| loc.same_slots(&landed))
            {
                return Err(bad());
            }
        }
        let parity_count = dest.map_or(0, |m| m.parity.range(base..base + slots).count());
        if source.parity.len() != parity_count {
            return Err(bad());
        }
        for (&v, group) in &source.parity {
            if v >= slots
                || !dest
                    .and_then(|m| m.parity.get(&(base + v)))
                    .is_some_and(|landed| {
                        landed.legs == group.legs && landed.data_width == group.data_width
                    })
            {
                return Err(bad());
            }
        }
    }
    Ok(())
}

/// Share from a complete slot-table snapshot. A changed table epoch or new
/// source leg requests another preread before either map is mutated.
pub(crate) fn share_into_prepared(
    dest_id: VolumeId,
    slot_size: u64,
    components: &[Component],
    gem: &mut GlobalExtentMap,
    registry: &mut SlabRegistry,
    pre: &HashMap<SlabId, crate::drive::slottable::Preread>,
) -> Result<Option<usize>, VolumeError> {
    let mut shared: HashMap<SlabId, Vec<u64>> = HashMap::new();
    for component in components {
        if let Some(map) = gem.get_volume_map(&component.source) {
            for leg in map.all_legs() {
                shared.entry(leg.slab_id).or_default().push(leg.slot_idx);
            }
        }
    }
    let mut prepared = HashMap::new();
    for (slab_id, slots) in &shared {
        let slab = registry
            .get(slab_id)
            .ok_or_else(|| VolumeError::InvalidSize(format!("source slab {slab_id} is missing")))?;
        let Some(entries) = slab
            .prepared_slots(slots, pre.get(slab_id))
            .map_err(VolumeError::Drive)?
        else {
            return Ok(None);
        };
        prepared.insert(*slab_id, entries);
    }
    let mut count = 0;
    for component in components {
        let base_vext = component.at / slot_size;
        count += gem.gather_into(component.source, dest_id, base_vext).len();
    }
    for (slab_id, slots) in shared {
        registry
            .get_mut(&slab_id)
            .expect("validated source slab")
            .inc_ref_batch_prepared(&slots, &prepared[&slab_id])
            .map_err(VolumeError::Drive)?;
    }
    Ok(Some(count))
}

/// Remap source extents with the same off-lock table snapshot used by ordinary
/// composition. `None` means the source or a slot-table epoch changed.
pub(crate) fn share_remapped_prepared(
    dest_id: VolumeId,
    source: VolumeId,
    place: &HashMap<u64, u64>,
    gem: &mut GlobalExtentMap,
    registry: &mut SlabRegistry,
    pre: &HashMap<SlabId, crate::drive::slottable::Preread>,
) -> Result<Option<usize>, VolumeError> {
    let Some(map) = gem.get_volume_map(&source) else {
        return Ok(Some(0));
    };
    if !map.parity.is_empty() {
        return Ok(None);
    }
    let mut shared: HashMap<SlabId, Vec<u64>> = HashMap::new();
    for (vext, loc) in map.extents.iter() {
        if !place.contains_key(&vext) {
            return Err(VolumeError::InvalidSize(format!(
                "source extent {vext} has no composed placement"
            )));
        }
        for leg in loc.legs() {
            shared.entry(leg.slab_id).or_default().push(leg.slot_idx);
        }
    }
    let mut prepared = HashMap::new();
    for (slab_id, slots) in &shared {
        let slab = registry
            .get(slab_id)
            .ok_or_else(|| VolumeError::InvalidSize(format!("source slab {slab_id} is missing")))?;
        let Some(entries) = slab
            .prepared_slots(slots, pre.get(slab_id))
            .map_err(VolumeError::Drive)?
        else {
            return Ok(None);
        };
        prepared.insert(*slab_id, entries);
    }
    let Some(legs) = gem.gather_remapped(source, dest_id, place) else {
        return Ok(None);
    };
    for (slab_id, slots) in shared {
        registry
            .get_mut(&slab_id)
            .expect("validated source slab")
            .inc_ref_batch_prepared(&slots, &prepared[&slab_id])
            .map_err(VolumeError::Drive)?;
    }
    Ok(Some(legs.len()))
}

/// Result of an off-lock prepared share.
pub(crate) enum PreparedShare {
    Applied,
    Stale,
    Invalid,
}

/// Share selected source extents using slot entries read before the global
/// guards. A stale table requests another preread without mutating a map.
pub(crate) fn share_some_prepared(
    dest_id: VolumeId,
    source: VolumeId,
    pairs: &[(u64, u64)],
    gem: &mut GlobalExtentMap,
    registry: &mut SlabRegistry,
    pre: &HashMap<SlabId, crate::drive::slottable::Preread>,
) -> Result<PreparedShare, VolumeError> {
    let Some(map) = gem.get_volume_map(&source) else {
        return Ok(PreparedShare::Invalid);
    };
    if !map.parity.is_empty() {
        return Ok(PreparedShare::Invalid);
    }
    let mut shared: HashMap<SlabId, Vec<u64>> = HashMap::new();
    for &(at, _) in pairs {
        let Some(loc) = map.extents.get(&at) else {
            return Ok(PreparedShare::Invalid);
        };
        for leg in loc.legs() {
            shared.entry(leg.slab_id).or_default().push(leg.slot_idx);
        }
    }
    let mut prepared = HashMap::new();
    for (slab_id, slots) in &shared {
        let slab = registry
            .get(slab_id)
            .ok_or_else(|| VolumeError::InvalidSize(format!("source slab {slab_id} is missing")))?;
        let Some(entries) = slab
            .prepared_slots(slots, pre.get(slab_id))
            .map_err(VolumeError::Drive)?
        else {
            return Ok(PreparedShare::Stale);
        };
        prepared.insert(*slab_id, entries);
    }
    let Some(_) = gem.share_extents(source, dest_id, pairs) else {
        return Ok(PreparedShare::Invalid);
    };
    for (slab_id, slots) in shared {
        registry
            .get_mut(&slab_id)
            .expect("validated source slab")
            .inc_ref_batch_prepared(&slots, &prepared[&slab_id])
            .map_err(VolumeError::Drive)?;
    }
    Ok(PreparedShare::Applied)
}

/// Compose from entries read before taking the extent-map and registry guards.
pub fn compose_volume_prepared(
    name: &str,
    declared_size: Option<u64>,
    slot_size: u64,
    components: &[Component],
    gem: &mut GlobalExtentMap,
    registry: &mut SlabRegistry,
    pre: &HashMap<SlabId, crate::drive::slottable::Preread>,
) -> Result<Option<ThinVolume>, VolumeError> {
    if components.is_empty() {
        return Err(VolumeError::InvalidSize(
            "a composed volume needs at least one component".into(),
        ));
    }

    // Alignment first: an unaligned offset is not a smaller mistake than an
    // overlap, it is the same one arriving later.
    for c in components {
        if c.at % slot_size != 0 {
            return Err(VolumeError::InvalidSize(format!(
                "component at {} is not a multiple of the {slot_size}-byte slot: \
                 an extent map cannot express it",
                c.at
            )));
        }
        if c.span == 0 {
            return Err(VolumeError::InvalidSize(format!(
                "component at {} claims no space",
                c.at
            )));
        }
    }

    // Overlap, against every earlier component rather than only the previous
    // one — the list is not required to be in order.
    for (i, a) in components.iter().enumerate() {
        for b in &components[i + 1..] {
            if a.at < b.end() && b.at < a.end() {
                return Err(VolumeError::InvalidSize(format!(
                    "components overlap: {}..{} and {}..{} would share slots \
                     and each believe it owned them",
                    a.at,
                    a.end(),
                    b.at,
                    b.end()
                )));
            }
        }
    }

    let end = components.iter().map(|c| c.end()).max().unwrap_or(0);
    let virtual_size = match declared_size {
        Some(s) if s < end => {
            return Err(VolumeError::InvalidSize(format!(
                "declared size {s} is smaller than the components, which reach {end}"
            )))
        }
        Some(s) => s,
        None => end,
    };

    let dest_id = VolumeId::new();
    if share_into_prepared(dest_id, slot_size, components, gem, registry, pre)?.is_none() {
        return Ok(None);
    }

    Ok(Some(ThinVolume {
        id: dest_id,
        name: name.to_string(),
        virtual_size,
        slot_size,
        purpose: VolumePurpose::Partition,
        device_id: DeviceId {
            wwn: String::new(),
            uuid: dest_id.0,
            serial: format!("comp-{}", &dest_id.0.simple().to_string()[..8]),
            model: "ThinVolume".to_string(),
            path: format!("volume:{dest_id}"),
        },
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    use crate::drive::filedev::FileDevice;
    use crate::drive::slab::{Slab, SlabFormat, SlabRole};
    use crate::drive::BlockDevice;
    use crate::placement::topology::StorageTier;
    use crate::volume::VolumeManager;

    const SLOT: u64 = 64 * 1024;

    /// A manager over one slab, and a golden written with `fill` in it.
    async fn manager() -> (VolumeManager, String) {
        let id = uuid::Uuid::new_v4().simple().to_string();
        let dir = std::env::temp_dir().join("stormblock-compose-test");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(format!("{id}.bin"));
        let path_str = path.to_str().unwrap().to_string();
        let dev = FileDevice::open_with_capacity(&path_str, 64 * 1024 * 1024)
            .await
            .unwrap();
        let dev: Arc<dyn BlockDevice> = Arc::new(dev);
        let slab = Slab::format(dev, SLOT, StorageTier::Hot).await.unwrap();

        let vm = VolumeManager::new(SLOT);
        vm.registry().write().await.add(slab);
        (vm, path_str)
    }

    async fn golden(vm: &mut VolumeManager, name: &str, size: u64, fill: u8) -> VolumeId {
        let id = vm
            .create_volume_with(name, size, Default::default())
            .await
            .unwrap();
        let h = vm.get_volume_handle(&id).unwrap();
        h.write(0, &vec![fill; size as usize]).await.unwrap();
        id
    }

    /// The point of the whole thing: composing costs the map, not the bytes.
    /// Two goldens laid end to end read back as themselves, and the slab has
    /// not allocated a slot more than the goldens already took.
    #[tokio::test]
    async fn a_composition_reads_as_its_components_and_allocates_nothing() {
        let (mut vm, path) = manager().await;
        let a = golden(&mut vm, "a.golden", 2 * SLOT, 0xAA).await;
        let b = golden(&mut vm, "b.golden", 2 * SLOT, 0xBB).await;

        let free_before = vm.registry().read().await.total_free_slots();

        let composed = vm
            .compose_volume("disk", None, &[(a, 0), (b, 2 * SLOT)])
            .await
            .unwrap();

        let free_after = vm.registry().read().await.total_free_slots();
        assert_eq!(
            free_before, free_after,
            "composing allocated slots — it is supposed to share them"
        );

        let h = vm.get_volume_handle(&composed).unwrap();
        assert_eq!(h.capacity_bytes(), 4 * SLOT);

        let mut buf = vec![0u8; SLOT as usize];
        h.read(0, &mut buf).await.unwrap();
        assert!(buf.iter().all(|&x| x == 0xAA), "first component");
        h.read(2 * SLOT, &mut buf).await.unwrap();
        assert!(
            buf.iter().all(|&x| x == 0xBB),
            "second component, at its offset"
        );

        let _ = std::fs::remove_file(&path);
    }

    /// Writing to a composition must not reach through into the golden it
    /// shares with — that is what ref-counted extents and cow_write are for,
    /// and it is the property that makes one golden safe to hand to a fleet.
    #[tokio::test]
    async fn writing_a_composition_leaves_the_golden_alone() {
        let (mut vm, path) = manager().await;
        let a = golden(&mut vm, "a.golden", 2 * SLOT, 0xAA).await;

        let composed = vm.compose_volume("disk", None, &[(a, 0)]).await.unwrap();
        let ch = vm.get_volume_handle(&composed).unwrap();
        ch.write(0, &vec![0xCC; SLOT as usize]).await.unwrap();

        let mut buf = vec![0u8; SLOT as usize];
        ch.read(0, &mut buf).await.unwrap();
        assert!(
            buf.iter().all(|&x| x == 0xCC),
            "the composition took the write"
        );

        let gh = vm.get_volume_handle(&a).unwrap();
        gh.read(0, &mut buf).await.unwrap();
        assert!(buf.iter().all(|&x| x == 0xAA), "the golden is untouched");

        let _ = std::fs::remove_file(&path);
    }

    /// A manager with a fast slab and a slow one, so demotion has somewhere to
    /// go.
    async fn two_tiers() -> (VolumeManager, SlabId, SlabId, Vec<String>) {
        use crate::drive::slab_registry::SlabRegistry;
        let dir = std::env::temp_dir().join("stormblock-tier-test");
        std::fs::create_dir_all(&dir).unwrap();
        let mut paths = Vec::new();
        let mut ids = Vec::new();
        let mut reg = SlabRegistry::new();
        for (tier, role) in [
            (StorageTier::Hot, SlabRole::System),
            (StorageTier::Cool, SlabRole::System),
            (StorageTier::Hot, SlabRole::Data),
        ] {
            let path = dir.join(format!("{}.bin", uuid::Uuid::new_v4().simple()));
            let ps = path.to_str().unwrap().to_string();
            let dev = FileDevice::open_with_capacity(&ps, 64 * 1024 * 1024)
                .await
                .unwrap();
            let dev: Arc<dyn BlockDevice> = Arc::new(dev);
            let slab = Slab::format_with(dev, SlabFormat::new(SLOT, tier).with_role(role))
                .await
                .unwrap();
            ids.push(slab.slab_id());
            reg.add(slab);
            paths.push(ps);
        }
        let vm = VolumeManager::new(SLOT);
        *vm.registry().write().await = reg;
        (vm, ids[0], ids[1], paths)
    }

    #[tokio::test]
    async fn retiering_a_sealed_volume_copies_current_leg_bytes_not_cached_bytes() {
        let (mut vm, hot, cool, paths) = two_tiers().await;
        let id = golden(&mut vm, "sealed.golden", SLOT, 0xAA).await;
        let h = vm.get_volume_handle(&id).unwrap();
        h.set_sealed(true);

        // A sealed read retains the old slot. Simulate damage to the device
        // below that cache; relocation must copy the device, not its cache.
        let mut cached = vec![0u8; 4096];
        h.read(4096, &mut cached).await.unwrap();
        assert!(cached.iter().all(|&b| b == 0xAA));
        let source = vm.gem().read().await.lookup(id, 0).unwrap().primary();
        assert_eq!(source.slab_id, hot);
        {
            let reg = vm.registry().read().await;
            let slab = reg.get(&hot).unwrap();
            slab.write_slot(source.slot_idx, 4096, &vec![0xEE; 512])
                .await
                .unwrap();
            slab.device().flush().await.unwrap();
        }

        let copied = vm
            .copy_volume(id, "copy", crate::drive::slab::SlabRole::Data)
            .await
            .unwrap();
        let mut copied_bytes = vec![0u8; 512];
        vm.get_volume_handle(&copied)
            .unwrap()
            .read_uncached(4096, &mut copied_bytes)
            .await
            .unwrap();
        assert!(
            copied_bytes.iter().all(|&b| b == 0xEE),
            "copy published stale cached bytes"
        );

        let report = vm.retier_volume(id, StorageTier::Cool).await.unwrap();
        assert_eq!(report.destination, cool);
        assert_eq!(report.moved, 1);
        let moved = vm.gem().read().await.lookup(id, 0).unwrap().primary();
        let mut current = vec![0u8; 512];
        vm.registry()
            .read()
            .await
            .get(&cool)
            .unwrap()
            .read_slot(moved.slot_idx, 4096, &mut current)
            .await
            .unwrap();
        assert!(
            current.iter().all(|&b| b == 0xEE),
            "relocation published stale cached bytes"
        );

        for path in paths {
            let _ = std::fs::remove_file(path);
        }
    }

    /// The demotion rule, which is the whole reason tiering exists here.
    ///
    /// An old image and a new one share some content. Demoting the old one must
    /// put *all* of it on the slow tier — otherwise the archive is incomplete —
    /// while leaving the shared part on the fast tier, because the new image is
    /// still serving from it. And the part only the old image had must stop
    /// occupying the fast tier, which is the space this is all for.
    #[tokio::test]
    async fn demoting_an_old_image_leaves_what_the_new_one_still_uses() {
        let (mut vm, hot, cool, paths) = two_tiers().await;

        // Two extents of shared content, and one the old image alone has.
        let shared = golden(&mut vm, "shared.golden", 2 * SLOT, 0xAA).await;
        let old = vm
            .compose_volume("old", Some(3 * SLOT), &[(shared, 0)])
            .await
            .unwrap();
        let new = vm
            .compose_volume("new", None, &[(shared, 0)])
            .await
            .unwrap();
        let oh = vm.get_volume_handle(&old).unwrap();
        oh.write(2 * SLOT, &vec![0xDD; SLOT as usize])
            .await
            .unwrap();

        let hot_used_before = {
            let reg = vm.registry().read().await;
            reg.get(&hot).map(|s| s.allocated_slots()).unwrap_or(0)
        };

        let report = vm.retier_volume(old, StorageTier::Cool).await.unwrap();
        assert_eq!(report.destination, cool);
        assert_eq!(
            report.copied, 2,
            "the two shared extents are copied, not moved"
        );
        assert_eq!(
            report.moved, 1,
            "the exclusive extent is moved, freeing the fast tier"
        );
        assert_eq!(report.failed, 0);

        // The old image reads the same, and is now entirely on the slow tier.
        let mut buf = vec![0u8; SLOT as usize];
        oh.read(0, &mut buf).await.unwrap();
        assert!(
            buf.iter().all(|&b| b == 0xAA),
            "shared content survived the move"
        );
        oh.read(2 * SLOT, &mut buf).await.unwrap();
        assert!(
            buf.iter().all(|&b| b == 0xDD),
            "exclusive content survived the move"
        );
        {
            let gem = vm.gem().read().await;
            let all_cool = gem
                .volume_extents(&old)
                .map(|it| it.map(|(_, l)| l.slab_id).all(|s| s == cool))
                .unwrap_or(false);
            assert!(
                all_cool,
                "the demoted image should be wholly on the slow tier"
            );
        }

        // The new image did not follow it down.
        {
            let gem = vm.gem().read().await;
            let all_hot = gem
                .volume_extents(&new)
                .map(|it| it.map(|(_, l)| l.slab_id).all(|s| s == hot))
                .unwrap_or(false);
            assert!(all_hot, "the current image must stay on the fast tier");
        }
        let nh = vm.get_volume_handle(&new).unwrap();
        nh.read(0, &mut buf).await.unwrap();
        assert!(buf.iter().all(|&b| b == 0xAA), "and still read correctly");

        // And the fast tier got back exactly the extent nothing else wanted.
        let hot_used_after = {
            let reg = vm.registry().read().await;
            reg.get(&hot).map(|s| s.allocated_slots()).unwrap_or(0)
        };
        assert_eq!(
            hot_used_before - hot_used_after,
            1,
            "only the extent the new image does not share should be freed"
        );

        for p in paths {
            let _ = std::fs::remove_file(&p);
        }
    }

    /// A slab whose slots are a different size from the manager's extents is
    /// refused outright. This is the shape of the defect that corrupted the
    /// serving path: divide by one size, address by another, and every extent
    /// is written across its neighbours. Adoption is a door into the engine
    /// from a disk someone else formatted, so it is the obvious way back in.
    #[tokio::test]
    async fn adopting_a_slab_with_a_different_slot_size_is_refused() {
        use crate::drive::discover::FoundSlab;

        // A manager whose records keep one extent size (format 1). In format
        // 2 another size is a pool of its own (#156), and adopting it works.
        let (_, path) = manager().await;
        let meta = std::env::temp_dir().join(format!(
            "stormblock-compose-meta-{}",
            uuid::Uuid::new_v4().simple()
        ));
        let mut vm = VolumeManager::with_data_dir(SLOT, meta.clone()).unwrap();

        let dir = std::env::temp_dir().join("stormblock-compose-test");
        let other = dir.join(format!("{}.bin", uuid::Uuid::new_v4().simple()));
        let other_str = other.to_str().unwrap().to_string();
        let dev = FileDevice::open_with_capacity(&other_str, 16 * 1024 * 1024)
            .await
            .unwrap();
        let dev: Arc<dyn BlockDevice> = Arc::new(dev);
        // Four times this manager's extent size — the exact 4 MiB against
        // 1 MiB that went wrong in production, scaled down.
        let slab = Slab::format(dev, SLOT * 4, StorageTier::Hot).await.unwrap();

        let r = vm
            .adopt_slabs(vec![FoundSlab {
                label: "test".into(),
                slab,
            }])
            .await;
        if crate::drive::slab::default_format() == crate::drive::slab::SLAB_VERSION_2 {
            r.expect("format 2: another size is another pool");
        } else {
            let msg = r
                .expect_err("a slot-size mismatch must be refused")
                .to_string();
            assert!(msg.contains("slots"), "the error names the sizes: {msg}");
        }
        let _ = std::fs::remove_dir_all(&meta);

        let _ = std::fs::remove_file(&other_str);
        let _ = std::fs::remove_file(&path);
    }

    /// An offset an extent map cannot express would quietly land at the slot
    /// below it, which is a component silently in the wrong place.
    #[tokio::test]
    async fn an_unaligned_component_is_refused() {
        let (mut vm, path) = manager().await;
        let a = golden(&mut vm, "a.golden", SLOT, 0xAA).await;
        let err = vm.compose_volume("disk", None, &[(a, SLOT + 4096)]).await;
        assert!(err.is_err(), "an unaligned offset must be refused");
        let _ = std::fs::remove_file(&path);
    }

    /// Overlapping components would each map the same destination extent, and
    /// the last one written would win with nothing said.
    #[tokio::test]
    async fn overlapping_components_are_refused() {
        let (mut vm, path) = manager().await;
        let a = golden(&mut vm, "a.golden", 2 * SLOT, 0xAA).await;
        let b = golden(&mut vm, "b.golden", 2 * SLOT, 0xBB).await;
        let err = vm.compose_volume("disk", None, &[(a, 0), (b, SLOT)]).await;
        assert!(err.is_err(), "overlapping components must be refused");
        let _ = std::fs::remove_file(&path);
    }
}
