//! Metadata format v2 through the volume manager (#158, #157): a node whose
//! metadata slabs are v2 keeps its volumes across a restart, a persist writes
//! what changed, persists running at once land in the order they were taken,
//! and v1 and v2 slabs sit side by side.

use std::collections::HashMap;
use std::sync::Arc;

use stormblock::drive::slab::{Slab, SlabFormat, SlabRole, SLAB_VERSION, SLAB_VERSION_2};
use stormblock::drive::BlockDevice;
use stormblock::placement::topology::StorageTier;
use stormblock::volume::VolumeManager;

const SLOT: u64 = 64 * 1024;
const VOL: u64 = 16 * 1024 * 1024; // 256 extents

async fn device(size: &str) -> Arc<dyn BlockDevice> {
    let name = format!("mv2-{}", uuid::Uuid::new_v4());
    stormblock::drive::open_path(&format!("emulated://{name}?size={size}"), false)
        .await
        .unwrap()
}

async fn slab(dev: &Arc<dyn BlockDevice>, version: u32, role: SlabRole) -> Slab {
    let fmt = SlabFormat::new(SLOT, StorageTier::Hot)
        .with_role(role)
        .with_version(version)
        .with_auto_metadata(dev.capacity_bytes());
    Slab::format_with(dev.clone(), fmt).await.unwrap()
}

fn pattern(vol: u8, extent: u64, gen: u8) -> Vec<u8> {
    let mut b = vec![vol ^ gen; 4096];
    b[..8].copy_from_slice(&extent.to_le_bytes());
    b
}

async fn reopen(devs: &[Arc<dyn BlockDevice>]) -> VolumeManager {
    let mut vm = VolumeManager::new(SLOT);
    let mut ids = Vec::new();
    for d in devs {
        let s = Slab::open(d.clone()).await.unwrap();
        ids.push(s.slab_id());
        vm.add_slab(s).await;
    }
    vm.persist_to_slabs(ids);
    vm.restore().await.unwrap();
    vm
}

async fn read_first(vm: &VolumeManager, name: &str, extent: u64) -> Vec<u8> {
    let id = vm
        .find_volume(name)
        .await
        .unwrap_or_else(|| panic!("{name} did not come back"));
    let v = vm.get_volume(&id).unwrap();
    let mut b = vec![0u8; 4096];
    v.read(extent * SLOT, &mut b).await.unwrap();
    b
}

#[tokio::test]
async fn a_v2_node_keeps_its_volumes_across_restarts() {
    let _format = crate::common::slab_format_lock().await; // #585: the default format is process-wide
    let dev = device("256M").await;
    let s = slab(&dev, SLAB_VERSION_2, SlabRole::Data).await;
    let sid = s.slab_id();
    let mut vm = VolumeManager::new(SLOT);
    vm.add_slab(s).await;
    vm.persist_to_slab(sid);

    let a = vm.create_volume_any("a", VOL).await.unwrap();
    let av = vm.get_volume(&a).unwrap();
    for e in 0..100u64 {
        av.write(e * SLOT, &pattern(1, e, 0)).await.unwrap();
    }
    av.flush().await.unwrap();
    vm.persist().await;
    let snap = vm.create_snapshot(a, "a-snap").await.unwrap();
    for e in 0..10u64 {
        av.write(e * SLOT, &pattern(1, e, 1)).await.unwrap();
    }
    let gone = vm.create_volume_any("gone", VOL).await.unwrap();
    vm.get_volume(&gone)
        .unwrap()
        .write(0, &pattern(9, 0, 0))
        .await
        .unwrap();
    av.flush().await.unwrap();
    vm.persist().await;
    vm.delete_volume(gone).await.unwrap();
    assert!(
        vm.durability_fault().is_none(),
        "{:?}",
        vm.durability_fault()
    );
    let used = vm.metadata_v2_usage();
    assert_eq!(used.len(), 1, "one v2 store: {used:?}");
    drop(vm);

    // Twice: the first restart's persist writes the store whole, the second
    // reads that.
    for round in 0..2 {
        let mut vm = reopen(std::slice::from_ref(&dev)).await;
        assert!(
            vm.find_volume("gone").await.is_none(),
            "round {round}: a deleted volume came back"
        );
        assert_eq!(
            read_first(&vm, "a", 3).await,
            pattern(1, 3, 1),
            "round {round}"
        );
        assert_eq!(
            read_first(&vm, "a", 50).await,
            pattern(1, 50, 0),
            "round {round}"
        );
        assert_eq!(
            read_first(&vm, "a-snap", 3).await,
            pattern(1, 3, 0),
            "round {round}"
        );
        let sid2 = vm.find_volume("a-snap").await.unwrap();
        assert_eq!(sid2, snap);
        // Something new each round.
        let n = vm
            .create_volume_any(&format!("new{round}"), VOL)
            .await
            .unwrap();
        let nv = vm.get_volume(&n).unwrap();
        nv.write(0, &pattern(7, 0, round)).await.unwrap();
        nv.flush().await.unwrap();
        vm.persist().await;
        assert!(
            vm.durability_fault().is_none(),
            "{:?}",
            vm.durability_fault()
        );
    }
    let vm = reopen(std::slice::from_ref(&dev)).await;
    assert_eq!(read_first(&vm, "new0", 0).await, pattern(7, 0, 0));
    assert_eq!(read_first(&vm, "new1", 0).await, pattern(7, 0, 1));
}

/// #157: after the first persist, one more extent written costs one log
/// record, not the volume's whole record.
#[tokio::test]
async fn a_persist_writes_what_changed() {
    let _format = crate::common::slab_format_lock().await; // #585: the default format is process-wide
    let dev = device("1G").await;
    let s = slab(&dev, SLAB_VERSION_2, SlabRole::Data).await;
    let sid = s.slab_id();
    let mut vm = VolumeManager::new(SLOT);
    vm.add_slab(s).await;
    vm.persist_to_slab(sid);
    let a = vm.create_volume_any("big", 64 * VOL).await.unwrap();
    let av = vm.get_volume(&a).unwrap();
    for e in 0..4000u64 {
        av.write(e * SLOT, &pattern(2, e, 0)).await.unwrap();
    }
    av.flush().await.unwrap();
    vm.persist().await;
    let before = vm.metadata_v2_usage()[0].1;
    assert!(
        before.pages_used > 20,
        "4000 extents in the tree: {before:?}"
    );
    av.write(4000 * SLOT, &pattern(2, 4000, 0)).await.unwrap();
    av.flush().await.unwrap();
    vm.persist().await;
    let after = vm.metadata_v2_usage()[0].1;
    assert_eq!(
        after.pages_used, before.pages_used,
        "no page rewritten: {before:?} → {after:?}"
    );
    assert!(
        after.log_used - before.log_used <= 4096,
        "one record of one page: {before:?} → {after:?}"
    );
    assert!(vm.durability_fault().is_none());
    drop(vm);
    let vm = reopen(&[dev]).await;
    assert_eq!(read_first(&vm, "big", 4000).await, pattern(2, 4000, 0));
    assert_eq!(read_first(&vm, "big", 1234).await, pattern(2, 1234, 0));
}

/// Persists running at once: each takes its changes in turn and they are
/// written in that order, so the newest value of every extent is what a
/// restart finds.
#[tokio::test]
async fn persists_at_once_land_in_the_order_they_were_taken() {
    let _format = crate::common::slab_format_lock().await; // #585: the default format is process-wide
    let dev = device("512M").await;
    let s = slab(&dev, SLAB_VERSION_2, SlabRole::Data).await;
    let sid = s.slab_id();
    let mut vm = VolumeManager::new(SLOT);
    vm.add_slab(s).await;
    vm.persist_to_slab(sid);
    let mut vols = Vec::new();
    for i in 0..4u8 {
        let id = vm.create_volume_any(&format!("v{i}"), VOL).await.unwrap();
        vols.push((i, id));
    }
    let vm = Arc::new(stormblock::lockwatch::TrackedMutex::new(vm));
    let mut want: HashMap<(u8, u64), u8> = HashMap::new();
    for gen in 1..=6u8 {
        let mut tasks = Vec::new();
        for (i, id) in &vols {
            let v = vm.lock().await.get_volume(id).unwrap();
            for e in 0..40u64 {
                if (e + gen as u64 + *i as u64) % 3 == 0 {
                    v.write(e * SLOT, &pattern(*i, e, gen)).await.unwrap();
                    want.insert((*i, e), gen);
                }
            }
            v.flush().await.unwrap();
            let vm = vm.clone();
            tasks.push(tokio::spawn(async move {
                VolumeManager::persist_detached(&vm).await
            }));
        }
        // A snapshot and its deletion between, so whole-volume changes are
        // in the mix.
        {
            let mut g = vm.lock().await;
            let s = g
                .create_snapshot(vols[0].1, &format!("s{gen}"))
                .await
                .unwrap();
            if gen % 2 == 0 {
                g.delete_volume(s).await.unwrap();
            }
        }
        for t in tasks {
            t.await.unwrap();
        }
    }
    vm.lock().await.persist().await;
    assert!(vm.lock().await.durability_fault().is_none());
    drop(vm);
    let vm = reopen(&[dev]).await;
    for ((i, e), gen) in &want {
        assert_eq!(
            read_first(&vm, &format!("v{i}"), *e).await,
            pattern(*i, *e, *gen),
            "v{i} extent {e}"
        );
    }
    assert!(vm.find_volume("s1").await.is_some());
    assert!(vm.find_volume("s2").await.is_none());
}

/// A v1 slab and a v2 slab on one node: each keeps the volumes on it, in
/// its own format.
#[tokio::test]
async fn a_v1_slab_and_a_v2_slab_side_by_side() {
    let _format = crate::common::slab_format_lock().await; // #585: the default format is process-wide
    let (d1, d2) = (device("128M").await, device("128M").await);
    let s1 = slab(&d1, SLAB_VERSION, SlabRole::System).await;
    let s2 = slab(&d2, SLAB_VERSION_2, SlabRole::Data).await;
    let ids = vec![s1.slab_id(), s2.slab_id()];
    let mut vm = VolumeManager::new(SLOT);
    vm.add_slab(s1).await;
    vm.add_slab(s2).await;
    vm.persist_to_slabs(ids);
    let sys = vm
        .create_volume_with(
            "sys",
            VOL,
            stormblock::volume::CreateOptions {
                role: Some(SlabRole::System),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let dat = vm
        .create_volume_with(
            "dat",
            VOL,
            stormblock::volume::CreateOptions {
                role: Some(SlabRole::Data),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    for (id, tag) in [(sys, 1u8), (dat, 2u8)] {
        let v = vm.get_volume(&id).unwrap();
        v.write(0, &pattern(tag, 0, 0)).await.unwrap();
        v.flush().await.unwrap();
    }
    vm.persist().await;
    assert!(
        vm.durability_fault().is_none(),
        "{:?}",
        vm.durability_fault()
    );
    let v1 = Slab::open(d1.clone()).await.unwrap();
    // A v1 slab stays v1 unless format 2 is the default (then it migrated).
    assert_eq!(
        v1.format_version(),
        stormblock::drive::slab::default_format()
    );
    let doc1 = stormblock::volume::metav2::read_slab(&v1)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        doc1.volumes
            .iter()
            .map(|v| v.name.as_str())
            .collect::<Vec<_>>(),
        vec!["sys"]
    );
    let v2 = Slab::open(d2.clone()).await.unwrap();
    let doc = stormblock::volume::metav2::read_slab(&v2)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        doc.volumes
            .iter()
            .map(|v| v.name.as_str())
            .collect::<Vec<_>>(),
        vec!["dat"]
    );
    drop(vm);
    let vm = reopen(&[d1, d2]).await;
    assert_eq!(read_first(&vm, "sys", 0).await, pattern(1, 0, 0));
    assert_eq!(read_first(&vm, "dat", 0).await, pattern(2, 0, 0));
}

/// The data directory in format v2: `metadata.v2` instead of `volumes.dat`.
#[tokio::test]
async fn the_data_directory_keeps_metadata_v2() {
    let _format = crate::common::slab_format_lock().await; // #585: the default format is process-wide
    let dir = tempfile::tempdir().unwrap();
    // Already v2: the gate is not needed for a directory that has the file.
    std::fs::write(dir.path().join("metadata.v2"), b"").unwrap();
    let dev = device("128M").await;
    let s = slab(&dev, SLAB_VERSION, SlabRole::Data).await;
    let mut vm = VolumeManager::with_data_dir(SLOT, dir.path().to_path_buf()).unwrap();
    vm.add_slab(s).await;
    let a = vm.create_volume_any("in-dir", VOL).await.unwrap();
    let av = vm.get_volume(&a).unwrap();
    av.write(SLOT, &pattern(5, 1, 0)).await.unwrap();
    av.flush().await.unwrap();
    vm.persist().await;
    assert!(
        vm.durability_fault().is_none(),
        "{:?}",
        vm.durability_fault()
    );
    assert!(
        !dir.path().join("volumes.dat").exists(),
        "no v1 record beside it"
    );
    drop(vm);
    let mut vm = VolumeManager::with_data_dir(SLOT, dir.path().to_path_buf()).unwrap();
    vm.add_slab(Slab::open(dev).await.unwrap()).await;
    vm.restore().await.unwrap();
    assert_eq!(read_first(&vm, "in-dir", 1).await, pattern(5, 1, 0));
}

/// Stage C: an idle map leaves memory and comes back at its volume's first
/// use; listing it does not load it; GC reads it from the store and frees
/// none of its slots; a write to it after a restart lands where it should.
#[tokio::test]
async fn an_idle_map_leaves_memory_and_comes_back() {
    let _format = crate::common::slab_format_lock().await; // #585: the default format is process-wide
    let dev = device("256M").await;
    let s = slab(&dev, SLAB_VERSION_2, SlabRole::Data).await;
    let sid = s.slab_id();
    let mut vm = VolumeManager::new(SLOT);
    vm.add_slab(s).await;
    vm.persist_to_slab(sid);

    let g = vm.create_volume_any("golden", VOL).await.unwrap();
    let gv = vm.get_volume(&g).unwrap();
    for e in 0..50u64 {
        gv.write(e * SLOT, &pattern(3, e, 0)).await.unwrap();
    }
    gv.flush().await.unwrap();
    drop(gv);
    vm.persist().await;
    let c = vm.create_snapshot(g, "clone").await.unwrap();
    let cv = vm.get_volume(&c).unwrap();
    for e in 0..5u64 {
        cv.write(e * SLOT, &pattern(4, e, 1)).await.unwrap();
    }
    cv.flush().await.unwrap();
    drop(cv);
    vm.persist().await;

    // (With `$STORMBLOCK_METADATA_CACHE_MB` the persist has done it already.)
    vm.evict_idle(0).await;
    assert!(vm.gem().read().await.is_cold(&g));
    assert!(vm.gem().read().await.is_cold(&c));

    // A listing's numbers come from what was kept.
    let h = vm.get_volume_handle(&g).unwrap();
    assert_eq!(h.mapped().await, 50 * SLOT);
    assert!(
        vm.gem().read().await.is_cold(&g),
        "a listing loaded the map"
    );
    drop(h);

    // GC reads the cold maps from the store and frees nothing of theirs.
    let report = stormblock::volume::gc::run_once(
        vm.gem(),
        vm.registry(),
        stormblock::volume::gc::GcOptions {
            confirm_against: None,
            ..Default::default()
        },
    )
    .await;
    assert_eq!(report.reclaimed, 0, "{report:?}");
    assert!(vm.gem().read().await.is_cold(&g), "GC loaded the map");

    // First use loads it.
    assert_eq!(read_first(&vm, "golden", 7).await, pattern(3, 7, 0));
    assert_eq!(read_first(&vm, "clone", 2).await, pattern(4, 2, 1));
    assert_eq!(read_first(&vm, "clone", 30).await, pattern(3, 30, 0));
    assert!(!vm.gem().read().await.is_cold(&g));

    // Out again; a write to the clone (a copy-on-write of the golden's slot,
    // whose map is not in memory) and a restart.
    vm.evict_idle(0).await;
    assert!(vm.gem().read().await.is_cold(&g));
    let cv = vm.get_volume(&c).unwrap();
    cv.write(20 * SLOT, &pattern(4, 20, 2)).await.unwrap();
    cv.flush().await.unwrap();
    drop(cv);
    vm.persist().await;
    vm.evict_idle(0).await;
    assert!(
        vm.durability_fault().is_none(),
        "{:?}",
        vm.durability_fault()
    );
    drop(vm);
    let vm = reopen(&[dev]).await;
    assert_eq!(read_first(&vm, "clone", 20).await, pattern(4, 20, 2));
    assert_eq!(read_first(&vm, "golden", 20).await, pattern(3, 20, 0));
    assert_eq!(read_first(&vm, "clone", 49).await, pattern(3, 49, 0));
}

/// Migration (#158 E): a v1 slab's record moves into a v2 store in place.
/// A cut before the header is written leaves the v1 slab with its record;
/// done, the slab is v2 and its volumes come back.
#[tokio::test]
async fn a_v1_slab_migrates_in_place_and_a_cut_leaves_it_v1() {
    let _format = crate::common::slab_format_lock().await; // #585: the default format is process-wide
                                                           // Format 1 until the migration (this test's process only, under nextest).
    stormblock::drive::slab::set_default_format(SLAB_VERSION);
    let dev = device("256M").await;
    let s = slab(&dev, SLAB_VERSION, SlabRole::Data).await;
    let sid = s.slab_id();
    let mut vm = VolumeManager::new(SLOT);
    vm.add_slab(s).await;
    vm.persist_to_slab(sid);
    let a = vm.create_volume_any("a", VOL).await.unwrap();
    let av = vm.get_volume(&a).unwrap();
    for e in 0..30u64 {
        av.write(e * SLOT, &pattern(6, e, 0)).await.unwrap();
    }
    av.flush().await.unwrap();
    drop(av);
    let _snap = vm.create_snapshot(a, "a-snap").await.unwrap();
    vm.persist().await;
    drop(vm);

    // Cut: everything but the header.
    let s = Slab::open(dev.clone()).await.unwrap();
    let record = s.read_metadata().await.unwrap().unwrap();
    let doc = stormblock::volume::MetadataStore::decode(&record).unwrap();
    s.prepare_v2(&record, stormblock::volume::metav2::document_entries(&doc))
        .await
        .unwrap();
    drop(s);
    let s = Slab::open(dev.clone()).await.unwrap();
    assert_eq!(
        s.format_version(),
        SLAB_VERSION,
        "a cut before the header leaves v1"
    );
    let again =
        stormblock::volume::MetadataStore::decode(&s.read_metadata().await.unwrap().unwrap())
            .unwrap();
    assert_eq!(again.volumes.len(), 2, "and its record readable");
    drop(s);

    // A serving engine with format 2 the default migrates it at its first
    // persist.
    stormblock::drive::slab::set_default_format(SLAB_VERSION_2);
    let vm = reopen(std::slice::from_ref(&dev)).await;
    vm.persist().await;
    assert!(
        vm.durability_fault().is_none(),
        "{:?}",
        vm.durability_fault()
    );
    let fmt = vm
        .registry()
        .read()
        .await
        .get(&sid)
        .unwrap()
        .format_version();
    assert_eq!(fmt, SLAB_VERSION_2);
    drop(vm);
    let s = Slab::open(dev.clone()).await.unwrap();
    assert_eq!(s.format_version(), SLAB_VERSION_2);
    let doc = stormblock::volume::metav2::read_slab(&s)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(doc.volumes.len(), 2);
    drop(s);
    let vm = reopen(&[dev]).await;
    assert_eq!(read_first(&vm, "a", 29).await, pattern(6, 29, 0));
    assert_eq!(read_first(&vm, "a-snap", 3).await, pattern(6, 3, 0));
}

/// #156 with #158: extent size per volume, pools by size. A node with a
/// 1 MiB and an 8 MiB data slab (format 2) places a small volume in 1 MiB
/// extents and a 64 GiB one in 8 MiB extents; a clone keeps its golden's;
/// an explicit size is honoured or refused; a restart brings every volume
/// back at its size; a move never takes an extent into a slot of another size.
#[tokio::test]
async fn volumes_of_each_extent_size_live_in_their_own_pool() {
    let _format = crate::common::slab_format_lock().await; // #585: the default format is process-wide
    use stormblock::volume::{CreateOptions, BULK_EXTENT};
    const MIB: u64 = 1 << 20;
    let (d1, d8) = (device("512M").await, device("1G").await);
    let mk = |dev: Arc<dyn BlockDevice>, slot: u64| async move {
        let fmt = SlabFormat::new(slot, StorageTier::Hot)
            .with_role(SlabRole::Data)
            .with_version(SLAB_VERSION_2)
            .with_auto_metadata(dev.capacity_bytes());
        Slab::format_with(dev, fmt).await.unwrap()
    };
    let (s1, s8) = (mk(d1.clone(), MIB).await, mk(d8.clone(), BULK_EXTENT).await);
    let (id1, id8) = (s1.slab_id(), s8.slab_id());
    let mut vm = VolumeManager::new(MIB);
    vm.add_slab(s1).await;
    vm.add_slab(s8).await;
    vm.persist_to_slabs(vec![id1, id8]);

    let small = vm.create_volume_any("small", 256 * MIB).await.unwrap();
    let big = vm.create_volume_any("big", 64 << 30).await.unwrap();
    let asked = vm
        .create_volume_with(
            "asked",
            256 * MIB,
            CreateOptions::default().with_extent_size(Some(BULK_EXTENT)),
        )
        .await
        .unwrap();
    assert!(vm
        .create_volume_with(
            "nowhere",
            MIB,
            CreateOptions::default().with_extent_size(Some(4 * MIB))
        )
        .await
        .is_err());
    assert_eq!(esize(&vm, small), MIB);
    assert_eq!(esize(&vm, big), BULK_EXTENT);
    assert_eq!(esize(&vm, asked), BULK_EXTENT);

    for (id, tag) in [(small, 1u8), (big, 2), (asked, 3)] {
        let v = vm.get_volume(&id).unwrap();
        for e in 0..4u64 {
            let off = e * esize(&vm, id) + 4096;
            v.write(off, &pattern(tag, e, 0)).await.unwrap();
        }
        v.flush().await.unwrap();
    }
    assert_eq!(legs_on(&vm, small).await, [id1].into_iter().collect());
    assert_eq!(legs_on(&vm, big).await, [id8].into_iter().collect());

    let clone = vm.create_snapshot(big, "big-clone").await.unwrap();
    assert_eq!(esize(&vm, clone), BULK_EXTENT);
    let cv = vm.get_volume(&clone).unwrap();
    cv.write(BULK_EXTENT + 8192, &pattern(9, 1, 1))
        .await
        .unwrap();
    cv.flush().await.unwrap();
    drop(cv);
    assert_eq!(
        legs_on(&vm, clone).await,
        [id8].into_iter().collect(),
        "the copy-on-write stayed in its pool"
    );

    // A move of a 1 MiB extent onto the 8 MiB slab is refused.
    let r = vm.retier_volume(small, StorageTier::Hot).await;
    assert!(legs_on(&vm, small).await.iter().all(|s| *s == id1), "{r:?}");
    vm.persist().await;
    assert!(
        vm.durability_fault().is_none(),
        "{:?}",
        vm.durability_fault()
    );
    drop(vm);

    let vm = reopen(&[d1, d8]).await;
    for (name, want) in [
        ("small", MIB),
        ("big", BULK_EXTENT),
        ("big-clone", BULK_EXTENT),
        ("asked", BULK_EXTENT),
    ] {
        let id = vm.find_volume(name).await.unwrap();
        assert_eq!(esize(&vm, id), want, "{name}");
    }
    assert_eq!(
        read_at(&vm, "small", 2 * MIB + 4096).await,
        pattern(1, 2, 0)
    );
    assert_eq!(
        read_at(&vm, "big", 3 * BULK_EXTENT + 4096).await,
        pattern(2, 3, 0)
    );
    assert_eq!(
        read_at(&vm, "big-clone", BULK_EXTENT + 8192).await,
        pattern(9, 1, 1)
    );
    assert_eq!(
        read_at(&vm, "big-clone", 2 * BULK_EXTENT + 4096).await,
        pattern(2, 2, 0)
    );
    assert_eq!(
        read_at(&vm, "asked", BULK_EXTENT + 4096).await,
        pattern(3, 1, 0)
    );
}

fn esize(vm: &VolumeManager, id: stormblock::volume::VolumeId) -> u64 {
    vm.get_volume_handle(&id).unwrap().extent_size()
}

async fn legs_on(
    vm: &VolumeManager,
    id: stormblock::volume::VolumeId,
) -> std::collections::HashSet<stormblock::drive::slab::SlabId> {
    stormblock::volume::gem::ensure_resident(vm.gem(), id)
        .await
        .unwrap();
    let g = vm.gem().read().await;
    g.get_volume_map(&id)
        .unwrap()
        .all_legs()
        .map(|l| l.slab_id)
        .collect()
}

async fn read_at(vm: &VolumeManager, name: &str, off: u64) -> Vec<u8> {
    let id = vm.find_volume(name).await.unwrap();
    let mut b = vec![0u8; 4096];
    vm.get_volume(&id).unwrap().read(off, &mut b).await.unwrap();
    b
}

/// `metadata.v2` in a data directory starts small and doubles when it fills
/// (stormcos copies the data directory a whole file at a time): no write is
/// lost to a full file, and a restart reads what the grown file holds.
#[tokio::test]
async fn the_data_directory_file_grows_as_it_fills() {
    let _format = crate::common::slab_format_lock().await; // #585: the default format is process-wide
    std::env::set_var("STORMBLOCK_METADATA_DIR_INITIAL", (256 * 1024).to_string());
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("metadata.v2"), b"").unwrap();
    let dev = device("1G").await;
    const SMALL: u64 = 4096;
    let fmt = SlabFormat::new(SMALL, StorageTier::Hot)
        .with_role(SlabRole::Data)
        .with_version(SLAB_VERSION);
    let s = Slab::format_with(dev.clone(), fmt).await.unwrap();
    let mut vm = VolumeManager::with_data_dir(SMALL, dir.path().to_path_buf()).unwrap();
    vm.add_slab(s).await;
    let id = vm
        .create_volume_any("many", 4 * 5000 * SMALL)
        .await
        .unwrap();
    let v = vm.get_volume(&id).unwrap();
    for round in 0..4u64 {
        for e in 0..5000u64 {
            let x = round * 5000 + e;
            v.write(x * SMALL, &pattern(8, x, 0)).await.unwrap();
        }
        v.flush().await.unwrap();
        vm.persist().await;
        assert!(
            vm.durability_fault().is_none(),
            "round {round}: {:?}",
            vm.durability_fault()
        );
    }
    let len = std::fs::metadata(dir.path().join("metadata.v2"))
        .unwrap()
        .len();
    assert!(len > 256 * 1024, "the file grew: {len}");
    assert!(len < 64 << 20, "and stayed in proportion: {len}");
    drop(v);
    drop(vm);
    let mut vm = VolumeManager::with_data_dir(SMALL, dir.path().to_path_buf()).unwrap();
    vm.add_slab(Slab::open(dev).await.unwrap()).await;
    vm.restore().await.unwrap();
    let id = vm.find_volume("many").await.unwrap();
    let v = vm.get_volume(&id).unwrap();
    for x in [0u64, 4999, 12345, 19999] {
        let mut b = vec![0u8; 4096];
        v.read(x * SMALL, &mut b).await.unwrap();
        assert_eq!(b, pattern(8, x, 0), "extent {x}");
    }
}

/// A data directory moves from `volumes.dat` to `metadata.v2` once format 2
/// is the default: read from the old, written to the new, the old set aside
/// so an older engine finds no record rather than a stale one.
#[tokio::test]
async fn a_data_directory_moves_to_metadata_v2() {
    let _format = crate::common::slab_format_lock().await; // #585: the default format is process-wide
    stormblock::drive::slab::set_default_format(SLAB_VERSION);
    let dir = tempfile::tempdir().unwrap();
    let dev = device("128M").await;
    let s = slab(&dev, SLAB_VERSION, SlabRole::Data).await;
    let mut vm = VolumeManager::with_data_dir(SLOT, dir.path().to_path_buf()).unwrap();
    vm.add_slab(s).await;
    let id = vm.create_volume_any("kept", VOL).await.unwrap();
    let v = vm.get_volume(&id).unwrap();
    v.write(3 * SLOT, &pattern(5, 3, 0)).await.unwrap();
    v.flush().await.unwrap();
    drop(v);
    vm.persist().await;
    drop(vm);
    assert!(dir.path().join("volumes.dat").exists());

    stormblock::drive::slab::set_default_format(SLAB_VERSION_2);
    let mut vm = VolumeManager::with_data_dir(SLOT, dir.path().to_path_buf()).unwrap();
    vm.add_slab(Slab::open(dev.clone()).await.unwrap()).await;
    vm.restore().await.unwrap();
    vm.persist().await;
    assert!(
        vm.durability_fault().is_none(),
        "{:?}",
        vm.durability_fault()
    );
    drop(vm);
    assert!(dir.path().join("metadata.v2").exists());
    assert!(
        !dir.path().join("volumes.dat").exists(),
        "the v1 record is set aside"
    );
    assert!(dir.path().join("volumes.dat.pre-v2").exists());

    let mut vm = VolumeManager::with_data_dir(SLOT, dir.path().to_path_buf()).unwrap();
    vm.add_slab(Slab::open(dev).await.unwrap()).await;
    vm.restore().await.unwrap();
    assert_eq!(read_first(&vm, "kept", 3).await, pattern(5, 3, 0));
}

/// #158 at the scale it is for (stage E; stormcos#92, #208): a node on an
/// emulated 1 PiB drive and two 256 TiB ones, 1 MiB extents, metadata v2 on
/// every slab. One of the 256 TiB slabs was laid as v1 by an earlier engine
/// and migrates at the first persist. A thin volume of 8 PiB has extents
/// whose index needs 64 bits; a mirror spans two drives; a hundred goldens
/// and a clone. Maps leave memory and come back, and the node restarts twice
/// from the disks alone with every byte where it was. Times are printed
/// (`--nocapture`); what is asserted is the data. Ignored: a restart reads
/// 1.3 Gi slot entries (~40 s on dev, #307);
/// `cargo nextest run --run-ignored only -E 'test(petabyte_drives)'`.
#[tokio::test]
#[ignore]
async fn a_v2_node_on_petabyte_drives_keeps_its_volumes_across_restarts() {
    let _format = crate::common::slab_format_lock().await; // #585: the default format is process-wide
    use std::time::Instant;
    use stormblock::volume::redundancy::RedundancyPolicy;
    use stormblock::volume::CreateOptions;
    const MIB: u64 = 1 << 20;
    const PIB: u64 = 1 << 50;
    let big = |n: u64| n * MIB;

    async fn open_node(devs: &[Arc<dyn BlockDevice>]) -> VolumeManager {
        let mut vm = VolumeManager::new(1 << 20);
        let mut ids = Vec::new();
        for d in devs {
            let s = Slab::open(d.clone()).await.unwrap();
            ids.push(s.slab_id());
            vm.add_slab(s).await;
        }
        vm.persist_to_slabs(ids);
        vm.restore().await.unwrap();
        vm
    }
    async fn read_mib(vm: &VolumeManager, name: &str, extent: u64) -> Vec<u8> {
        let id = vm
            .find_volume(name)
            .await
            .unwrap_or_else(|| panic!("{name} did not come back"));
        let v = vm.get_volume(&id).unwrap();
        let mut b = vec![0u8; 4096];
        v.read(extent << 20, &mut b).await.unwrap();
        b
    }
    let fmt = |dev: &Arc<dyn BlockDevice>, version: u32| {
        SlabFormat::new(MIB, StorageTier::Hot)
            .with_role(SlabRole::Data)
            .with_version(version)
            .with_auto_metadata(dev.capacity_bytes())
    };

    // An earlier engine's v1 slab, with a volume on it (format 1 for this
    // phase: with 2 the default its own first persist would migrate it).
    stormblock::drive::slab::set_default_format(SLAB_VERSION);
    let old = device("256T").await;
    {
        let t = Instant::now();
        let s = Slab::format_with(old.clone(), fmt(&old, SLAB_VERSION))
            .await
            .unwrap();
        eprintln!(
            "v1 256 TiB slab formatted in {:.2} s",
            t.elapsed().as_secs_f64()
        );
        let sid = s.slab_id();
        let mut vm = VolumeManager::new(MIB);
        vm.add_slab(s).await;
        vm.persist_to_slab(sid);
        let o = vm.create_volume_any("old", 64 * MIB).await.unwrap();
        let ov = vm.get_volume(&o).unwrap();
        for e in 0..16u64 {
            ov.write(big(e), &pattern(5, e, 0)).await.unwrap();
        }
        ov.flush().await.unwrap();
        drop(ov);
        vm.persist().await;
        assert!(
            vm.durability_fault().is_none(),
            "{:?}",
            vm.durability_fault()
        );
    }

    stormblock::drive::slab::set_default_format(SLAB_VERSION_2);
    let pb = device("1P").await;
    let tb = device("256T").await;
    let mut vm = VolumeManager::new(MIB);
    let mut ids = Vec::new();
    for d in [&pb, &tb] {
        let t = Instant::now();
        let s = Slab::format_with(d.clone(), fmt(d, SLAB_VERSION_2))
            .await
            .unwrap();
        eprintln!(
            "v2 {} TiB slab formatted in {:.2} s ({} slots, {} MiB metadata region)",
            d.capacity_bytes() >> 40,
            t.elapsed().as_secs_f64(),
            s.total_slots(),
            s.metadata_capacity() >> 20
        );
        assert_eq!(s.format_version(), SLAB_VERSION_2);
        ids.push(s.slab_id());
        vm.add_slab(s).await;
    }
    let s = Slab::open(old.clone()).await.unwrap();
    assert_eq!(s.format_version(), SLAB_VERSION);
    let old_id = s.slab_id();
    ids.push(old_id);
    vm.add_slab(s).await;
    vm.persist_to_slabs(ids);
    vm.restore().await.unwrap();
    assert_eq!(read_mib(&vm, "old", 15).await, pattern(5, 15, 0));

    // 8 PiB thin: extents at 0, 1 PiB, and past 2^32.
    let far = [
        0u64,
        1,
        1 << 30,
        u32::MAX as u64 + 5,
        5 << 30,
        ((8 * PIB) >> 20) - 1,
    ];
    let h = vm.create_volume_any("huge", 8 * PIB).await.unwrap();
    let hv = vm.get_volume(&h).unwrap();
    for &e in &far {
        hv.write(e << 20, &pattern(1, e, 0)).await.unwrap();
    }
    hv.flush().await.unwrap();
    drop(hv);

    let m = vm
        .create_volume_with(
            "mirror",
            1 << 40,
            CreateOptions::redundant(RedundancyPolicy::mirror(2)),
        )
        .await
        .unwrap();
    let mv = vm.get_volume(&m).unwrap();
    for e in 0..64u64 {
        mv.write(big(e * 1000), &pattern(2, e, 0)).await.unwrap();
    }
    mv.flush().await.unwrap();
    drop(mv);

    for g in 0..100u64 {
        let id = vm
            .create_volume_any(&format!("golden{g}"), 64 * MIB)
            .await
            .unwrap();
        let v = vm.get_volume(&id).unwrap();
        for e in 0..20u64 {
            v.write(big(e), &pattern(g as u8, e, 3)).await.unwrap();
        }
        v.flush().await.unwrap();
    }
    let t = Instant::now();
    vm.persist().await;
    eprintln!(
        "first persist (migrates the v1 slab, writes each store whole): {:.3} s",
        t.elapsed().as_secs_f64()
    );
    assert!(
        vm.durability_fault().is_none(),
        "{:?}",
        vm.durability_fault()
    );
    let g0 = vm.find_volume("golden0").await.unwrap();
    let c = vm.create_snapshot(g0, "clone").await.unwrap();
    let cv = vm.get_volume(&c).unwrap();
    cv.write(big(4), &pattern(9, 4, 4)).await.unwrap();
    cv.flush().await.unwrap();
    drop(cv);
    let hv = vm.get_volume(&h).unwrap();
    hv.write(
        big(u32::MAX as u64 + 6),
        &pattern(1, u32::MAX as u64 + 6, 1),
    )
    .await
    .unwrap();
    hv.flush().await.unwrap();
    drop(hv);
    let t = Instant::now();
    vm.persist().await;
    eprintln!(
        "a persist of what changed: {:.3} s",
        t.elapsed().as_secs_f64()
    );
    assert!(
        vm.durability_fault().is_none(),
        "{:?}",
        vm.durability_fault()
    );
    assert_eq!(
        vm.registry()
            .read()
            .await
            .get(&old_id)
            .unwrap()
            .format_version(),
        SLAB_VERSION_2,
        "the v1 slab migrated"
    );
    let usage = vm.metadata_v2_usage();
    assert_eq!(usage.len(), 3, "three v2 stores: {usage:?}");
    eprintln!("v2 stores: {usage:?}");

    // Out of memory and back.
    vm.evict_idle(0).await;
    assert!(
        vm.gem().read().await.is_cold(&h),
        "an idle map leaves memory"
    );
    let e = u32::MAX as u64 + 5;
    assert_eq!(
        read_mib(&vm, "huge", e).await,
        pattern(1, e, 0),
        "loaded from the store"
    );
    assert!(!vm.gem().read().await.is_cold(&h));
    drop(vm);

    for round in 0..2u8 {
        let t = Instant::now();
        let mut vm = open_node(&[pb.clone(), tb.clone(), old.clone()]).await;
        eprintln!(
            "restart {round}: slabs opened and volumes restored in {:.2} s",
            t.elapsed().as_secs_f64()
        );
        for &e in &far {
            assert_eq!(
                read_mib(&vm, "huge", e).await,
                pattern(1, e, 0),
                "round {round}: huge extent {e}"
            );
        }
        let e = u32::MAX as u64 + 6;
        assert_eq!(
            read_mib(&vm, "huge", e).await,
            pattern(1, e, 1),
            "round {round}"
        );
        for e in [0u64, 31, 63] {
            assert_eq!(
                read_mib(&vm, "mirror", e * 1000).await,
                pattern(2, e, 0),
                "round {round}"
            );
        }
        let mid = vm.find_volume("mirror").await.unwrap();
        let slabs: std::collections::HashSet<_> = vm
            .gem()
            .read()
            .await
            .get_volume_map(&mid)
            .unwrap()
            .all_legs()
            .map(|l| l.slab_id)
            .collect();
        assert!(slabs.len() >= 2, "the mirror spans drives: {slabs:?}");
        for g in [0u64, 57, 99] {
            assert_eq!(
                read_mib(&vm, &format!("golden{g}"), 19).await,
                pattern(g as u8, 19, 3),
                "round {round}"
            );
        }
        assert_eq!(
            read_mib(&vm, "clone", 4).await,
            pattern(9, 4, 4),
            "round {round}"
        );
        assert_eq!(
            read_mib(&vm, "clone", 5).await,
            pattern(0, 5, 3),
            "round {round}"
        );
        assert_eq!(
            read_mib(&vm, "golden0", 4).await,
            pattern(0, 4, 3),
            "round {round}"
        );
        assert_eq!(
            read_mib(&vm, "old", 15).await,
            pattern(5, 15, 0),
            "round {round}"
        );
        // Something new each round.
        let n = vm
            .create_volume_any(&format!("new{round}"), 4 * PIB)
            .await
            .unwrap();
        let nv = vm.get_volume(&n).unwrap();
        nv.write(3 * PIB, &pattern(7, 3 << 30, round))
            .await
            .unwrap();
        nv.flush().await.unwrap();
        drop(nv);
        vm.persist().await;
        assert!(
            vm.durability_fault().is_none(),
            "{:?}",
            vm.durability_fault()
        );
        assert_eq!(
            vm.metadata_v2_usage().len(),
            3,
            "round {round}: every slab a v2 store"
        );
    }
    let vm = open_node(&[pb, tb, old]).await;
    assert_eq!(read_mib(&vm, "new0", 3 << 30).await, pattern(7, 3 << 30, 0));
    assert_eq!(read_mib(&vm, "new1", 3 << 30).await, pattern(7, 3 << 30, 1));
}

/// #367: a copy and a restripe of a volume whose extents are larger than the
/// manager's slot step by the volume's own extent size, and a volume whose
/// map was evicted is loaded first. Both used the manager's slot (1 MiB) on
/// an 8 MiB-extent volume (reading the wrong offsets, reporting success),
/// and both panicked on a cold map.
#[tokio::test]
async fn copy_and_restripe_use_the_volumes_extent_size_and_load_a_cold_map() {
    let _format = crate::common::slab_format_lock().await; // #585: the default format is process-wide
    use stormblock::drive::slab::SlabRole;
    use stormblock::volume::{CreateOptions, RedundancyPolicy, BULK_EXTENT};
    const MIB: u64 = 1 << 20;
    let (d1, d8) = (device("512M").await, device("1G").await);
    let mk = |dev: Arc<dyn BlockDevice>, slot: u64| async move {
        let fmt = SlabFormat::new(slot, StorageTier::Hot)
            .with_role(SlabRole::Data)
            .with_version(SLAB_VERSION_2)
            .with_auto_metadata(dev.capacity_bytes());
        Slab::format_with(dev, fmt).await.unwrap()
    };
    let (s1, s8) = (mk(d1.clone(), MIB).await, mk(d8.clone(), BULK_EXTENT).await);
    let (id1, id8) = (s1.slab_id(), s8.slab_id());
    let mut vm = VolumeManager::new(MIB);
    vm.add_slab(s1).await;
    vm.add_slab(s8).await;
    vm.persist_to_slabs(vec![id1, id8]);

    let big = vm
        .create_volume_with(
            "big",
            64 * MIB,
            CreateOptions::default().with_extent_size(Some(BULK_EXTENT)),
        )
        .await
        .unwrap();
    assert_eq!(esize(&vm, big), BULK_EXTENT);
    // Blocks deep inside each 8 MiB extent: past the first 1 MiB of it.
    let at = |e: u64, k: u64| e * BULK_EXTENT + k * MIB + 4096;
    {
        let v = vm.get_volume(&big).unwrap();
        for e in [0u64, 2, 5] {
            for k in [0u64, 3, 7] {
                v.write(at(e, k), &pattern(7, e * 10 + k, 0)).await.unwrap();
            }
        }
        v.flush().await.unwrap();
    }
    vm.persist().await;
    vm.evict_idle(0).await;
    assert!(vm.gem().read().await.is_cold(&big), "the map evicted");

    let copy = vm
        .copy_volume(big, "big-copy", SlabRole::Data)
        .await
        .unwrap();
    assert_eq!(esize(&vm, copy), BULK_EXTENT);
    for e in [0u64, 2, 5] {
        for k in [0u64, 3, 7] {
            assert_eq!(
                read_at(&vm, "big-copy", at(e, k)).await,
                pattern(7, e * 10 + k, 0),
                "copy: extent {e}, MiB {k}"
            );
        }
    }

    vm.persist().await;
    vm.evict_idle(0).await;
    assert!(vm.gem().read().await.is_cold(&big), "the map evicted again");
    let r = vm.restripe(big, RedundancyPolicy::none()).await.unwrap();
    assert_eq!(r.extents_copied, 3, "{r:?}");
    for e in [0u64, 2, 5] {
        for k in [0u64, 3, 7] {
            assert_eq!(
                read_at(&vm, "big", at(e, k)).await,
                pattern(7, e * 10 + k, 0),
                "restripe: extent {e}, MiB {k}"
            );
        }
    }
    vm.persist().await;
    assert!(
        vm.durability_fault().is_none(),
        "{:?}",
        vm.durability_fault()
    );
}

/// #366: a restripe whose records are not written frees nothing it
/// replaced, and says so; a create whose record is not written is not
/// reported made. Before, both answered success and the restripe had already
/// freed the slots the durable records still named.
#[tokio::test]
async fn a_restripe_or_create_whose_records_fail_frees_nothing_and_says_so() {
    let _format = crate::common::slab_format_lock().await; // #585: the default format is process-wide
    use stormblock::volume::RedundancyPolicy;
    let name = format!("mv2-witness-{}", uuid::Uuid::new_v4());
    let witness = stormblock::drive::open_path(&format!("emulated://{name}?size=64M"), false)
        .await
        .unwrap();
    let d = device("256M").await;
    let mk = |dev: Arc<dyn BlockDevice>, role: SlabRole| async move {
        let fmt = SlabFormat::new(SLOT, StorageTier::Hot)
            .with_role(role)
            .with_version(SLAB_VERSION_2)
            .with_auto_metadata(dev.capacity_bytes());
        Slab::format_with(dev, fmt).await.unwrap()
    };
    let (sd, sw) = (
        mk(d.clone(), SlabRole::Data).await,
        mk(witness.clone(), SlabRole::System).await,
    );
    let (idd, idw) = (sd.slab_id(), sw.slab_id());
    let mut vm = VolumeManager::new(SLOT);
    vm.add_slab(sd).await;
    vm.add_slab(sw).await;
    vm.persist_to_slabs(vec![idd, idw]);
    let id = vm
        .create_volume_with(
            "v",
            VOL,
            stormblock::volume::CreateOptions::default().in_role(SlabRole::Data),
        )
        .await
        .unwrap();
    {
        let v = vm.get_volume(&id).unwrap();
        for e in 0..8u64 {
            v.write(e * SLOT, &pattern(4, e, 0)).await.unwrap();
        }
        v.flush().await.unwrap();
    }
    vm.persist_checked().await.unwrap();
    let free = |vm: &VolumeManager| {
        let vm = vm.registry().clone();
        async move { vm.read().await.get(&idd).unwrap().free_slots() }
    };
    let before = free(&vm).await;

    assert!(stormblock::drive::emulated::set_failed(&name, true));
    let e = vm
        .restripe(id, RedundancyPolicy::none())
        .await
        .expect_err("the records were not written");
    assert!(e.to_string().contains("not written"), "{e}");
    assert_eq!(
        free(&vm).await,
        before - 8,
        "the copy took 8 slots and the old 8 were kept"
    );
    let e = vm
        .create_volume_with(
            "w",
            VOL,
            stormblock::volume::CreateOptions::default().in_role(SlabRole::Data),
        )
        .await
        .expect_err("a create whose record was not written");
    assert!(e.to_string().contains("not written"), "{e}");
    assert!(vm.find_volume("w").await.is_none(), "taken back");

    assert!(stormblock::drive::emulated::set_failed(&name, false));
    vm.persist_checked().await.unwrap();
    for e in 0..8u64 {
        assert_eq!(
            read_at(&vm, "v", e * SLOT).await,
            pattern(4, e, 0),
            "extent {e}"
        );
    }
}

/// #428: a format-1 slab with a 1 MiB region, volumes of `extents` written
/// extents made until its record no longer fits a copy. The names made,
/// the slab, its device and the copy's capacity.
async fn outgrow_format_1(
    extents: u64,
) -> (
    VolumeManager,
    Vec<String>,
    stormblock::drive::slab::SlabId,
    Arc<dyn BlockDevice>,
    u64,
) {
    stormblock::drive::slab::set_default_format(SLAB_VERSION);
    // Room for many more slots than the record can name: the record, not the
    // slab, runs out first, as on forge.
    let dev = device("4G").await;
    let fmt = SlabFormat::new(SLOT, StorageTier::Hot)
        .with_role(SlabRole::Data)
        .with_version(SLAB_VERSION)
        .with_metadata(1 << 20);
    let s = Slab::format_with(dev.clone(), fmt).await.unwrap();
    let sid = s.slab_id();
    let capacity = s.metadata_capacity();
    let mut vm = VolumeManager::new(SLOT);
    vm.add_slab(s).await;
    vm.persist_to_slab(sid);
    let mut made = Vec::new();
    let mut n = 0u64;
    while vm.durability_fault().is_none() {
        let id = vm.create_volume_any(&format!("v{n}"), VOL).await.unwrap();
        let v = vm.get_volume(&id).unwrap();
        for e in 0..extents {
            v.write(e * SLOT, &pattern((n % 251) as u8, e, 1))
                .await
                .unwrap_or_else(|err| {
                    panic!("v{n} extent {e}: {err} (fault {:?})", vm.durability_fault())
                });
        }
        v.flush().await.unwrap();
        vm.persist().await;
        made.push(format!("v{n}"));
        n += 1;
        assert!(n < 20_000, "the record never outgrew its copy");
    }
    let fault = vm.durability_fault().unwrap();
    assert!(fault.contains("reserves"), "{fault}");
    // Nothing new while it cannot be written: a volume, a clone.
    let e = vm
        .create_volume_any("refused", VOL)
        .await
        .expect_err("refused while records are not written");
    assert!(
        e.to_string().contains("volume records cannot be written"),
        "{e}"
    );
    let src = vm.find_volume("v0").await.unwrap();
    let e = vm
        .create_snapshot(src, "refused-clone")
        .await
        .expect_err("a clone too");
    assert!(
        e.to_string().contains("volume records cannot be written"),
        "{e}"
    );
    (vm, made, sid, dev, capacity)
}

/// #428 (forge, 2026-10-10 to 10-14): a format-1 slab whose record outgrew
/// its copy. Every persist failed, the node went on making volumes in memory,
/// and a restart lost 483 of them. Format 2 takes more room than format 1 (a
/// 25-byte key per entry), so the migration does not fit the region either. The fault stands and creates stay refused, with the
/// reason; deletes still persist, and once they bring the record under the
/// copy it is written, the fault clears and creates go on. After a restart
/// what is left is there and what was deleted is not.
#[tokio::test]
async fn a_record_too_large_for_either_format_refuses_creates_until_deletes_make_room() {
    let _format = crate::common::slab_format_lock().await; // #585: the default format is process-wide
    let (mut vm, made, sid, dev, capacity) = outgrow_format_1(8).await;
    // What the last record written (just under a copy) takes in format 2:
    // each entry a 25-byte key and its length beside the value, in 4 KiB
    // pages. The whole region would hold the pages less the log (an eighth).
    let record = vm
        .registry()
        .read()
        .await
        .get(&sid)
        .unwrap()
        .read_metadata()
        .await
        .unwrap()
        .unwrap();
    let doc = stormblock::volume::metadata::MetadataStore::decode(&record).unwrap();
    let v2: usize = stormblock::volume::metav2::document_entries(&doc)
        .iter()
        .map(|(_, v)| 27 + v.len())
        .sum();
    let region = 2 * (capacity + 32);
    eprintln!(
        "#428: v1 record {} bytes ({} volumes, {} B each); v2 entries {v2} bytes = {:.2}x; v2 pages over the whole region {} bytes",
        record.len(),
        doc.volumes.len(),
        record.len() / doc.volumes.len().max(1),
        v2 as f64 / record.len() as f64,
        region - region / 8
    );
    assert!(
        v2 as u64 > region - region / 8,
        "this shape does not fit format 2 either; else the migration would have taken it"
    );
    stormblock::drive::slab::set_default_format(SLAB_VERSION_2);
    let e = vm
        .create_volume_any("still", VOL)
        .await
        .expect_err("v2 does not fit either");
    assert!(
        e.to_string().contains("volume records cannot be written"),
        "{e}"
    );
    let tried = vm.upgrade_slabs(None).await;
    assert!(
        tried
            .iter()
            .all(|(_, r)| r.as_ref().is_err_and(|e| e.contains("region full"))),
        "{tried:?}"
    );
    let mut deleted = Vec::new();
    for name in made.iter().rev() {
        let id = vm.find_volume(name).await.unwrap();
        vm.delete_volume(id).await.unwrap();
        vm.persist().await;
        deleted.push(name.clone());
        if vm.durability_fault().is_none() {
            break;
        }
    }
    assert!(vm.durability_fault().is_none(), "deletes made room");
    let after = vm
        .create_volume_any("after", VOL)
        .await
        .expect("made once records are written again");
    vm.get_volume(&after)
        .unwrap()
        .write(0, &pattern(9, 0, 9))
        .await
        .unwrap();
    vm.get_volume(&after).unwrap().flush().await.unwrap();
    vm.persist().await;
    eprintln!(
        "#428: {} volumes of 8 extents; {} deleted to make room",
        made.len(),
        deleted.len()
    );
    drop(vm);
    let vm = reopen(&[dev]).await;
    for name in &made {
        assert_eq!(
            vm.find_volume(name).await.is_some(),
            !deleted.contains(name),
            "{name} after a restart"
        );
    }
    assert_eq!(read_first(&vm, "v0", 7).await, pattern(0, 7, 1));
    assert_eq!(read_first(&vm, "after", 0).await, pattern(9, 0, 9));
}

/// #583 (forge, 2026-11-11): a v2 slab's own region full while `metadata.v2`
/// in the data directory takes every write. Restore reads the directory
/// first, so the full region is a stale copy, not a record that cannot be
/// written: creates and deletes go on, the slab is reported short, and a
/// restart brings back what the directory holds.
#[tokio::test]
async fn a_full_slab_region_does_not_stop_a_node_with_a_data_directory() {
    let _format = crate::common::slab_format_lock().await; // #585: the default format is process-wide
                                                           // No set_default_format: the slab is v2 by its format and the directory
                                                           // by its file, so the process-wide default other tests flip does not race it.
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("metadata.v2"), b"").unwrap();
    let dev = device("4G").await;
    let fmt = SlabFormat::new(SLOT, StorageTier::Hot)
        .with_role(SlabRole::Data)
        .with_version(SLAB_VERSION_2)
        .with_metadata(1 << 20);
    let s = Slab::format_with(dev.clone(), fmt).await.unwrap();
    let sid = s.slab_id();
    let mut vm = VolumeManager::with_data_dir(SLOT, dir.path().to_path_buf()).unwrap();
    vm.add_slab(s).await;
    vm.persist_to_slab(sid);
    let stale = |p: &[stormblock::volume::MetadataPressure]| {
        p.iter().any(|s| {
            s.slab_id == sid.0.to_string() && !s.fits && s.needed_bytes == s.capacity_bytes
        })
    };
    let mut made = Vec::new();
    let mut n = 0u64;
    while !stale(&vm.metadata_pressure().await) {
        let id = vm
            .create_volume_any(&format!("v{n}"), VOL)
            .await
            .unwrap_or_else(|e| panic!("v{n}: {e}"));
        let v = vm.get_volume(&id).unwrap();
        for e in 0..8u64 {
            v.write(e * SLOT, &pattern((n % 251) as u8, e, 1))
                .await
                .unwrap();
        }
        v.flush().await.unwrap();
        vm.persist().await;
        assert!(
            vm.durability_fault().is_none(),
            "v{n}: {:?}",
            vm.durability_fault()
        );
        made.push(format!("v{n}"));
        n += 1;
        assert!(n < 20_000, "the slab's region never filled");
    }
    // Past it: creates, and deletes, still written.
    for i in 0..3u64 {
        let id = vm
            .create_volume_any(&format!("after{i}"), VOL)
            .await
            .expect("made with the region full");
        let v = vm.get_volume(&id).unwrap();
        v.write(0, &pattern(9, 0, i as u8)).await.unwrap();
        v.flush().await.unwrap();
        vm.persist_checked().await.expect("written to metadata.v2");
    }
    let gone: Vec<String> = made.iter().take(3).cloned().collect();
    for name in &gone {
        let id = vm.find_volume(name).await.unwrap();
        vm.delete_volume(id).await.unwrap();
        vm.persist_checked().await.expect("a delete is written");
    }
    assert!(
        vm.durability_fault().is_none(),
        "{:?}",
        vm.durability_fault()
    );
    eprintln!("#583: region full after {} volumes", made.len());
    drop(vm);
    let mut vm = VolumeManager::with_data_dir(SLOT, dir.path().to_path_buf()).unwrap();
    vm.add_slab(Slab::open(dev).await.unwrap()).await;
    vm.persist_to_slab(sid);
    vm.restore().await.unwrap();
    for name in &made {
        assert_eq!(
            vm.find_volume(name).await.is_some(),
            !gone.contains(name),
            "{name} after a restart"
        );
    }
    for i in 0..3u64 {
        assert_eq!(
            read_first(&vm, &format!("after{i}"), 0).await,
            pattern(9, 0, i as u8)
        );
    }
    // And the node goes on after the restart: the slab is tried whole again
    // (stale once more if it is still full), the directory written.
    vm.create_volume_any("restarted", VOL)
        .await
        .expect("made after a restart");
    vm.persist_checked().await.expect("written after a restart");
}

#[tokio::test]
async fn a_stale_slab_region_is_written_again_once_deletes_make_room() {
    let _format = crate::common::slab_format_lock().await; // #585: the default format is process-wide
                                                           // #587: forge's slab stayed stale, and /slabs/durability ok:false, after
                                                           // GC freed 912 volumes. A stale slab is reported as such and not counted
                                                           // as short of room; once the node holds a fifth fewer volumes its region
                                                           // is written whole again, and is the record on its own.
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("metadata.v2"), b"").unwrap();
    let dev = device("4G").await;
    let fmt = SlabFormat::new(SLOT, StorageTier::Hot)
        .with_role(SlabRole::Data)
        .with_version(SLAB_VERSION_2)
        .with_metadata(1 << 20);
    let s = Slab::format_with(dev.clone(), fmt).await.unwrap();
    let sid = s.slab_id();
    let mut vm = VolumeManager::with_data_dir(SLOT, dir.path().to_path_buf()).unwrap();
    vm.add_slab(s).await;
    vm.persist_to_slab(sid);
    let mine = |p: Vec<stormblock::volume::MetadataPressure>| {
        p.into_iter()
            .find(|s| s.slab_id == sid.0.to_string())
            .expect("the slab is reported")
    };
    let mut made = Vec::new();
    let mut n = 0u64;
    while !mine(vm.metadata_pressure().await).stale {
        let id = vm
            .create_volume_any(&format!("v{n}"), VOL)
            .await
            .unwrap_or_else(|e| panic!("v{n}: {e}"));
        let v = vm.get_volume(&id).unwrap();
        for e in 0..8u64 {
            v.write(e * SLOT, &pattern((n % 251) as u8, e, 1))
                .await
                .unwrap();
        }
        v.flush().await.unwrap();
        vm.persist().await;
        assert!(
            vm.durability_fault().is_none(),
            "v{n}: {:?}",
            vm.durability_fault()
        );
        made.push(format!("v{n}"));
        n += 1;
        assert!(n < 20_000, "the slab's region never filled");
    }
    let p = mine(vm.metadata_pressure().await);
    assert!(!p.fits && p.stale, "{p:?}");
    eprintln!("#587: region full after {} volumes", made.len());

    // A tenth fewer: still left out, still stale, the record still durable.
    let tenth = made.len() / 10;
    for name in &made[..tenth] {
        let id = vm.find_volume(name).await.unwrap();
        vm.delete_volume(id).await.unwrap();
        vm.persist_checked().await.expect("a delete is written");
    }
    assert!(
        mine(vm.metadata_pressure().await).stale,
        "tried before a fifth were gone"
    );

    // A third fewer: tried, written, current.
    let gone = made.len() / 3;
    for name in &made[tenth..gone] {
        let id = vm.find_volume(name).await.unwrap();
        vm.delete_volume(id).await.unwrap();
        vm.persist_checked().await.expect("a delete is written");
    }
    let p = mine(vm.metadata_pressure().await);
    assert!(!p.stale && p.fits, "the region is not current again: {p:?}");
    assert!(
        vm.durability_fault().is_none(),
        "{:?}",
        vm.durability_fault()
    );
    // Written with the slab current: a create reaches both.
    let id = vm.create_volume_any("after", VOL).await.expect("made");
    let v = vm.get_volume(&id).unwrap();
    v.write(0, &pattern(9, 0, 7)).await.unwrap();
    v.flush().await.unwrap();
    vm.persist_checked().await.expect("written");
    drop(vm);

    // The slab alone, no data directory: it holds the record.
    let vm = reopen(&[dev]).await;
    for (i, name) in made.iter().enumerate() {
        assert_eq!(
            vm.find_volume(name).await.is_some(),
            i >= gone,
            "{name} from the slab alone"
        );
    }
    assert_eq!(
        read_first(&vm, made.last().unwrap(), 0).await,
        pattern(((made.len() - 1) % 251) as u8, 0, 1)
    );
    assert_eq!(read_first(&vm, "after", 0).await, pattern(9, 0, 7));
}
