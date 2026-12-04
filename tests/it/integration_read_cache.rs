//! The content read cache (#673) through the engine's own volumes: one RAM
//! copy of a golden serves every clone's reads, and nothing it holds is ever
//! read back after the bytes under it changed.

use crate::common;

use stormblock::drive::BlockDevice;
use stormblock::raid::RaidArrayId;
use stormblock::volume::{read_cache, VolumeManager, DEFAULT_EXTENT_SIZE};
use tempfile::TempDir;
use uuid::Uuid;

async fn read(v: &dyn BlockDevice, at: u64, n: usize) -> Vec<u8> {
    let mut b = vec![0u8; n];
    v.read(at, &mut b).await.unwrap();
    b
}

#[tokio::test]
async fn a_golden_is_one_copy_for_its_clones_and_never_stale() {
    let dir = TempDir::new().unwrap();
    let devices = common::create_file_devices(&dir, 1, 1 << 30).await;
    let mut vm = VolumeManager::new(DEFAULT_EXTENT_SIZE);
    vm.add_backing_device(RaidArrayId(Uuid::new_v4()), devices[0].clone()).await;
    let rc = read_cache::global();
    rc.configure(256 << 20);
    let x = DEFAULT_EXTENT_SIZE;

    let g = vm.create_volume_any("golden", 4 * x).await.unwrap();
    let gh = vm.get_volume_handle(&g).unwrap();
    gh.write(0, &vec![0x11; 2 * x as usize]).await.unwrap();
    vm.seal_volume(g, None).await.unwrap();
    let a = vm.create_snapshot(g, "clone-a").await.unwrap();
    let b = vm.create_snapshot(g, "clone-b").await.unwrap();
    let ah = vm.get_volume_handle(&a).unwrap();
    let bh = vm.get_volume_handle(&b).unwrap();

    // The first clone's read fills the cache; the second's is served by it.
    let s0 = rc.stats();
    assert!(read(&*ah, 4096, 8192).await.iter().all(|&v| v == 0x11));
    let s1 = rc.stats();
    assert_eq!(s1.misses, s0.misses + 1, "{s1:?}");
    assert!(s1.bytes >= read_cache::CHUNK, "the chunk is held: {s1:?}");
    assert!(read(&*bh, 4096, 8192).await.iter().all(|&v| v == 0x11));
    let s2 = rc.stats();
    assert_eq!((s2.hits, s2.misses), (s1.hits + 1, s1.misses), "the other clone read the same copy: {s2:?}");
    assert!(read(&*gh, 0, 4096).await.iter().all(|&v| v == 0x11), "the golden too");
    assert_eq!(rc.stats().hits, s2.hits + 1);
    // #579: the first miss read ahead (to the slot's end, at most
    // READ_AHEAD), so a sequential reader (a guest's grub) finds what follows
    // held.
    let s3 = rc.stats();
    let ahead = x.min(read_cache::READ_AHEAD);
    assert!(s3.bytes >= ahead, "the slot read ahead: {s3:?}");
    assert!(read(&*bh, ahead - 4096, 4096).await.iter().all(|&v| v == 0x11));
    let s4 = rc.stats();
    assert_eq!((s4.hits, s4.misses), (s3.hits + 1, s3.misses), "the read-ahead's last chunk was held: {s4:?}");

    // A clone's write is its own: never seen through the golden or the other.
    ah.write(4096, &[0x22; 4096]).await.unwrap();
    assert!(read(&*ah, 4096, 4096).await.iter().all(|&v| v == 0x22));
    assert!(read(&*bh, 4096, 4096).await.iter().all(|&v| v == 0x11));
    assert!(read(&*gh, 4096, 4096).await.iter().all(|&v| v == 0x11));

    // A sealed volume with no clone, read (and kept), unsealed and written
    // in place, sealed again: the new bytes, never the kept ones.
    let v = vm.create_volume_any("lone", 2 * x).await.unwrap();
    let vh = vm.get_volume_handle(&v).unwrap();
    vh.write(0, &vec![0x33; x as usize]).await.unwrap();
    vm.seal_volume(v, None).await.unwrap();
    assert!(read(&*vh, 0, 4096).await.iter().all(|&b| b == 0x33));
    assert!(read(&*vh, 0, 4096).await.iter().all(|&b| b == 0x33));
    vh.set_sealed(false);
    vh.write(0, &[0x44; 4096]).await.unwrap();
    vh.set_sealed(true);
    assert!(read(&*vh, 0, 4096).await.iter().all(|&b| b == 0x44), "the write went through the cache's forget");
    assert!(read(&*vh, 4096, 4096).await.iter().all(|&b| b == 0x33), "the rest of the chunk read again");

    // A deleted golden's slots taken by a new volume: the new bytes.
    let held = rc.stats().bytes;
    assert!(held > 0);
    for id in [a, b, v] {
        vm.delete_volume(id).await.unwrap();
    }
    vm.delete_volume(g).await.unwrap();
    let n = vm.create_volume_any("next", 4 * x).await.unwrap();
    let nh = vm.get_volume_handle(&n).unwrap();
    nh.write(0, &vec![0x55; 2 * x as usize]).await.unwrap();
    vm.seal_volume(n, None).await.unwrap();
    assert!(read(&*nh, 0, 2 * x as usize).await.iter().all(|&b| b == 0x55), "a slot taken again is never its old tenant");
}
