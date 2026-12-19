//! Where a volume lives (#136, #114): slabs, drives, the state of each leg,
//! and a generation a mirror can ask "changed?" of.

use crate::common;
use std::sync::Arc;

use stormblock::drive::filedev::FileDevice;
use stormblock::drive::partition::PartitionDevice;
use stormblock::drive::slab::Slab;
use stormblock::drive::BlockDevice;
use stormblock::mgmt::config::StormBlockConfig;
use stormblock::mgmt::AppState;
use stormblock::placement::topology::StorageTier;
use stormblock::volume::redundancy::RedundancyPolicy;
use stormblock::volume::{CreateOptions, VolumeManager};

use tempfile::TempDir;
use tokio::net::TcpListener;

const SLOT: u64 = 4096;

async fn file_slab(dir: &TempDir, tag: &str) -> Slab {
    let path = dir.path().join(format!("{tag}.bin")).to_string_lossy().to_string();
    let dev = FileDevice::open_with_capacity(&path, 8 * 1024 * 1024).await.unwrap();
    Slab::format(Arc::new(dev), SLOT, StorageTier::Hot).await.unwrap()
}

async fn serve(dir: &TempDir, vm: VolumeManager) -> (Arc<AppState>, String, tokio::task::JoinHandle<()>) {
    let mut config = StormBlockConfig::default();
    config.management.data_dir = Some(dir.path().to_string_lossy().to_string());
    config.management.node_name = Some("node-a".into());
    let reg = vm.registry().clone();
    let gem = vm.gem().clone();
    let state = Arc::new(AppState::new(config, vm, reg, gem));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let router = stormblock::mgmt::api::router(state.clone());
    let h = tokio::spawn(async move {
        axum::serve(listener, router).await.unwrap();
    });
    common::wait_for_listener(addr).await;
    (state, format!("http://{addr}"), h)
}

async fn wait_volume(c: &reqwest::Client, url: String, want: impl Fn(&serde_json::Value) -> bool) -> serde_json::Value {
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            let row: serde_json::Value = c.get(&url).send().await.unwrap().json().await.unwrap();
            if want(&row) { return row; }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    }).await.expect("volume publisher did not advance")
}

async fn wait_changed(c: &reqwest::Client, base: &str, since: u64) -> serde_json::Value {
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            let r = c.get(format!("{base}/api/v1/volumes?since={since}")).send().await.unwrap();
            if r.status().is_success() { return r.json().await.unwrap(); }
            assert_eq!(r.status(), reqwest::StatusCode::NOT_MODIFIED);
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    }).await.expect("volume publisher did not advance")
}

/// A mirrored volume says which slabs and drives hold it, how many legs
/// each, and the state of each — and a failed or quarantined slab shows.
#[tokio::test]
async fn a_mirrored_volume_says_where_its_legs_are() {
    let dir = TempDir::new().unwrap();
    let mut vm = VolumeManager::new(SLOT);
    vm.add_slab(file_slab(&dir, "a").await).await;
    vm.add_slab(file_slab(&dir, "b").await).await;
    let id = vm
        .create_volume_with("m", 1 << 20, CreateOptions::redundant(RedundancyPolicy::mirror(2)))
        .await
        .unwrap();
    let v = vm.get_volume(&id).unwrap();
    for i in 0..3u64 {
        v.write(i * SLOT, &vec![i as u8 + 1; SLOT as usize]).await.unwrap();
    }
    let (state, base, server) = serve(&dir, vm).await;
    let c = reqwest::Client::new();

    let got: serde_json::Value = c
        .get(format!("{base}/api/v1/volumes/{}", id.0))
        .send().await.unwrap().json().await.unwrap();
    let p = &got["placement"];
    let slabs = p["slabs"].as_array().unwrap();
    assert_eq!(slabs.len(), 2, "{p:#}");
    for s in slabs {
        assert_eq!(s["legs"], 3, "one leg of each of three extents on each slab: {s}");
        assert_eq!(s["bytes"], 3 * SLOT);
        assert_eq!(s["state"], "ok");
        assert_eq!(s["node"], "node-a");
        assert!(s["drive"]["path"].as_str().unwrap().ends_with(".bin"), "{s}");
        assert!(s["domain"].as_str().unwrap().starts_with("drive="), "{s}");
    }
    assert_eq!(p["drives"].as_array().unwrap().len(), 2, "two drives");
    assert_eq!(p["legs"]["policy"], "mirror:2");
    assert_eq!(p["legs"]["expected"], 6);
    assert_eq!(p["legs"]["missing"], 0);
    assert_eq!(p["rebuild"], "none");

    // The listing carries it only when asked.
    let plain: serde_json::Value = c.get(format!("{base}/api/v1/volumes")).send().await.unwrap().json().await.unwrap();
    assert!(plain["items"][0].get("placement").is_none(), "opt-in on the listing");
    let full: serde_json::Value = c
        .get(format!("{base}/api/v1/volumes?placement=true"))
        .send().await.unwrap().json().await.unwrap();
    assert_eq!(full["items"][0]["placement"]["slabs"].as_array().unwrap().len(), 2);

    // A leg the volume stops trusting shows as failed, and a rebuild is owed.
    let a = slabs[0]["id"].as_str().unwrap().to_string();
    let a_id = stormblock::drive::slab::SlabId(uuid::Uuid::parse_str(&a).unwrap());
    {
        let vm = state.volume_manager.lock().await;
        vm.get_volume_handle(&id).unwrap().set_failed_slabs([a_id]);
    }
    let got = wait_volume(&c, format!("{base}/api/v1/volumes/{}", id.0), |row| {
        row["placement"]["slabs"].as_array().is_some_and(|slabs| slabs.iter().any(|s| s["state"] == "failed"))
    }).await;
    let p = &got["placement"];
    let failed = p["slabs"].as_array().unwrap().iter().find(|s| s["id"] == a).unwrap();
    assert_eq!(failed["state"], "failed");
    assert_eq!(p["legs"]["missing"], 3);
    assert_eq!(p["rebuild"], "needed");
    assert_eq!(p["legs"]["failed_slabs"][0], a);

    // Quarantined by a health report.
    state.slab_registry.write().await.set_quarantined(
        stormblock::drive::slab::SlabId(uuid::Uuid::parse_str(slabs[1]["id"].as_str().unwrap()).unwrap()),
        true,
    );
    let got = wait_volume(&c, format!("{base}/api/v1/volumes/{}", id.0), |row| {
        row["placement"]["slabs"].as_array().is_some_and(|slabs| slabs.iter().any(|s| s["state"] == "quarantined"))
    }).await;
    let q = got["placement"]["slabs"].as_array().unwrap().iter().find(|s| s["id"] == slabs[1]["id"]).unwrap().clone();
    assert_eq!(q["state"], "quarantined");
    server.abort();
}

/// A mirror asks "has anything changed since N" instead of re-reading every
/// volume.
#[tokio::test]
async fn the_listing_has_a_generation_to_ask_changed_of() {
    let dir = TempDir::new().unwrap();
    let mut vm = VolumeManager::new(SLOT);
    vm.add_slab(file_slab(&dir, "a").await).await;
    let (state, base, server) = serve(&dir, vm).await;
    let c = reqwest::Client::new();

    let first = c.get(format!("{base}/api/v1/volumes")).send().await.unwrap();
    let etag = first.headers()["etag"].to_str().unwrap().to_string();
    let body: serde_json::Value = first.json().await.unwrap();
    let g = body["generation"].as_u64().unwrap();
    assert_eq!(etag, format!("\"{g}\""));

    let same = c.get(format!("{base}/api/v1/volumes?since={g}")).send().await.unwrap();
    assert_eq!(same.status(), 304);
    let same = c.get(format!("{base}/api/v1/volumes")).header("If-None-Match", &etag).send().await.unwrap();
    assert_eq!(same.status(), 304);

    state.volume_manager.lock().await.create_volume_any("new", 1 << 20).await.unwrap();
    let body = wait_changed(&c, &base, g).await;
    assert!(body["generation"].as_u64().unwrap() > g);
    assert_eq!(body["count"], 1);
    server.abort();
}

/// `?limit=N` gives at most N items and still counts every match (#776):
/// stormpump's probe (`?limit=1`) and a panel that wants only how many
/// (`?limit=0`) no longer carry thousands of volumes (forge1: 4392).
#[tokio::test]
async fn a_limited_listing_counts_every_volume_and_gives_n() {
    let dir = TempDir::new().unwrap();
    let mut vm = VolumeManager::new(SLOT);
    vm.add_slab(file_slab(&dir, "a").await).await;
    let (state, base, server) = serve(&dir, vm).await;
    for n in ["v1", "v2", "v3"] {
        state.volume_manager.lock().await.create_volume_any(n, 1 << 20).await.unwrap();
    }
    let c = reqwest::Client::new();
    let get = |q: &'static str| {
        let (c, base) = (c.clone(), base.clone());
        async move { c.get(format!("{base}/api/v1/volumes{q}")).send().await.unwrap().json::<serde_json::Value>().await.unwrap() }
    };
    let all = wait_volume(&c, format!("{base}/api/v1/volumes"), |row| row["count"] == 3).await;
    assert_eq!((all["items"].as_array().unwrap().len(), all["count"].as_u64()), (3, Some(3)));
    let one = get("?limit=1").await;
    assert_eq!((one["items"].as_array().unwrap().len(), one["count"].as_u64()), (1, Some(3)));
    assert_eq!(one["generation"], all["generation"], "the same listing, cut short");
    let none = get("?limit=0").await;
    assert_eq!((none["items"].as_array().unwrap().len(), none["count"].as_u64()), (0, Some(3)));
    let more = get("?limit=10").await;
    assert_eq!((more["items"].as_array().unwrap().len(), more["count"].as_u64()), (3, Some(3)));
    // The filters count before the limit: nothing is in use.
    let used = get("?in_use=true&limit=1").await;
    assert_eq!((used["items"].as_array().unwrap().len(), used["count"].as_u64()), (0, Some(0)));
    server.abort();
}

/// Two slabs in two partitions of one drive are one failure domain, so a
/// mirror is refused rather than put both copies on one spindle (#136).
#[tokio::test]
async fn two_slabs_on_one_drive_are_one_failure_domain() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("disk.bin").to_string_lossy().to_string();
    let disk: Arc<dyn BlockDevice> = Arc::new(FileDevice::open_with_capacity(&path, 32 * 1024 * 1024).await.unwrap());
    let half = 16 * 1024 * 1024;
    let mut vm = VolumeManager::new(SLOT);
    for start in [0, half] {
        let part = Arc::new(PartitionDevice::new(disk.clone(), start, half).unwrap());
        assert_eq!(part.drive_id().path, path, "a partition is its drive");
        vm.add_slab(Slab::format(part, SLOT, StorageTier::Hot).await.unwrap()).await;
    }
    {
        let reg = vm.registry().read().await;
        let domains: std::collections::HashSet<String> =
            reg.iter().map(|(id, _)| reg.domain_of(id).to_string()).collect();
        assert_eq!(domains.len(), 1, "one drive, one domain: {domains:?}");
    }
    let err = vm
        .create_volume_with("m", 1 << 20, CreateOptions::redundant(RedundancyPolicy::mirror(2)))
        .await
        .unwrap_err();
    assert!(err.to_string().contains("domain"), "{err}");
}

/// #218: what the listing reports without a persist — a failed or
/// quarantined slab, an attach and a detach — moves the generation too, and
/// nothing changing still answers 304.
#[tokio::test]
async fn the_generation_moves_on_attach_detach_and_slab_state() {
    let dir = TempDir::new().unwrap();
    let mut vm = VolumeManager::new(SLOT);
    vm.add_slab(file_slab(&dir, "a").await).await;
    vm.add_slab(file_slab(&dir, "b").await).await;
    let id = vm
        .create_volume_with("m", 1 << 20, CreateOptions::redundant(RedundancyPolicy::mirror(2)))
        .await
        .unwrap();
    vm.get_volume(&id).unwrap().write(0, &vec![1u8; SLOT as usize]).await.unwrap();
    let (state, base, server) = serve(&dir, vm).await;
    let c = reqwest::Client::new();

    let get = |since: u64| {
        let c = c.clone();
        let base = base.clone();
        async move {
            let r = c.get(format!("{base}/api/v1/volumes?since={since}")).send().await.unwrap();
            let status = r.status().as_u16();
            let body: serde_json::Value = if status == 200 { r.json().await.unwrap() } else { serde_json::Value::Null };
            (status, body)
        }
    };
    let gen0 = |b: &serde_json::Value| b["generation"].as_u64().unwrap();
    let (_, body) = get(0).await;
    let mut g = gen0(&body);
    assert_eq!(get(g).await.0, 304, "nothing changed");

    // A slab this volume stops trusting.
    let slabs: Vec<stormblock::drive::slab::SlabId> =
        state.slab_registry.read().await.iter().map(|(id, _)| *id).collect();
    state.volume_manager.lock().await.get_volume_handle(&id).unwrap().set_failed_slabs([slabs[0]]);
    let body = wait_changed(&c, &base, g).await;
    assert!(gen0(&body) > g);
    g = gen0(&body);
    assert_eq!(get(g).await.0, 304, "and then nothing changed");

    // A slab a health report quarantined.
    state.slab_registry.write().await.set_quarantined(slabs[1], true);
    let body = wait_changed(&c, &base, g).await;
    g = gen0(&body);
    assert_eq!(get(g).await.0, 304);

    // An attach to a host's own subsystem (#210): the volume is in use, and
    // the listing says so.
    let sub: stormblock::mgmt::nvme_hosts::HostSubsystem = serde_json::from_value(serde_json::json!({
        "nqn": "nqn.test:host:h1",
        "hosts": [],
        "namespaces": [{"volume": id.0, "nsid": 1}]
    }))
    .unwrap();
    state.nvme_hosts.lock().await.subsystems.insert(sub.nqn.clone(), sub);
    let body = wait_changed(&c, &base, g).await;
    let item = &body["items"][0];
    assert_eq!(item["in_use"], true, "{item}");
    assert_eq!(item["attachments"][0]["target"], "nqn.test:host:h1", "{item}");
    g = gen0(&body);
    assert_eq!(get(g).await.0, 304);

    // The detach.
    state.nvme_hosts.lock().await.subsystems.clear();
    let body = wait_changed(&c, &base, g).await;
    assert_eq!(body["items"][0]["in_use"], false);
    assert!(gen0(&body) > g);
    server.abort();
}

/// #176: every leg's place on its drive. A reader that must not reconstruct
/// RAID reads the drive itself at the offset given and finds the extent's
/// bytes: each mirror leg, a parity volume's data legs, and P = the XOR of
/// its stripe. Slabs sit on partitions 1 MiB into their drives, so the
/// offset is the drive's, not the slab's. Pages with `next`.
#[tokio::test]
async fn each_legs_place_on_its_drive_holds_the_extents_bytes() {
    use std::os::unix::fs::FileExt;
    let dir = TempDir::new().unwrap();
    let mut vm = VolumeManager::new(SLOT);
    let mut files = Vec::new();
    for tag in ["a", "b", "c"] {
        let path = dir.path().join(format!("{tag}.disk")).to_string_lossy().to_string();
        let disk: Arc<dyn BlockDevice> = Arc::new(FileDevice::open_with_capacity(&path, 10 << 20).await.unwrap());
        let part = Arc::new(PartitionDevice::new(disk, 1 << 20, 8 << 20).unwrap());
        assert_eq!(part.drive_offset(), 1 << 20);
        vm.add_slab(Slab::format(part, SLOT, StorageTier::Hot).await.unwrap()).await;
        files.push(path);
    }
    let byte = |vol: u8, e: u64| vol.wrapping_mul(16).wrapping_add(e as u8 + 1);
    let mut ids = Vec::new();
    for (vol, policy) in [(1u8, RedundancyPolicy::mirror(2)), (2u8, RedundancyPolicy::parse("raid5:2+1").unwrap())] {
        let id = vm.create_volume_with(&format!("v{vol}"), 1 << 20, CreateOptions::redundant(policy)).await.unwrap();
        let v = vm.get_volume(&id).unwrap();
        for e in 0..4u64 {
            v.write(e * SLOT, &vec![byte(vol, e); SLOT as usize]).await.unwrap();
        }
        v.flush().await.unwrap();
        ids.push((vol, id));
    }
    let (_state, base, server) = serve(&dir, vm).await;
    let c = reqwest::Client::new();
    let read_at = |path: &str, at: u64| {
        let f = std::fs::File::open(path).unwrap();
        let mut b = vec![0u8; SLOT as usize];
        f.read_exact_at(&mut b, at).unwrap();
        b
    };

    for (vol, id) in &ids {
        let got: serde_json::Value =
            c.get(format!("{base}/api/v1/volumes/{}/legs", id.0)).send().await.unwrap().json().await.unwrap();
        assert_eq!(got["extent_bytes"], SLOT, "{got:#}");
        let extents = got["extents"].as_array().unwrap();
        assert_eq!(extents.len(), 4, "{got:#}");
        for x in extents {
            let e = x["extent"].as_u64().unwrap();
            assert_eq!(x["offset"].as_u64().unwrap(), e * SLOT);
            let legs = x["legs"].as_array().unwrap();
            assert_eq!(legs.len(), if *vol == 1 { 2 } else { 1 }, "{x}");
            for leg in legs {
                let path = leg["drive"]["path"].as_str().unwrap();
                assert!(files.iter().any(|f| f == path), "the drive, not the partition: {leg}");
                assert_eq!(leg["state"], "ok");
                let at = leg["drive_offset"].as_u64().unwrap();
                assert!(at >= 1 << 20, "past the partition's start: {leg}");
                assert!(read_at(path, at).iter().all(|b| *b == byte(*vol, e)), "volume {vol} extent {e} at {path}:{at}");
            }
        }
        if *vol == 2 {
            let parity = got["parity"].as_array().unwrap();
            assert_eq!(parity.len(), 2, "two stripes of two: {got:#}");
            for s in parity {
                let members: Vec<u64> = s["members"].as_array().unwrap().iter().map(|m| m.as_u64().unwrap()).collect();
                let p = &s["legs"][0];
                let want: Vec<u8> = (0..SLOT as usize).map(|_| members.iter().fold(0u8, |a, m| a ^ byte(2, *m))).collect();
                assert_eq!(read_at(p["drive"]["path"].as_str().unwrap(), p["drive_offset"].as_u64().unwrap()), want, "P of {members:?}");
            }
        } else {
            assert!(got.get("parity").is_none(), "no parity on a mirror");
        }
    }

    // Pages.
    let id = ids[0].1;
    let page: serde_json::Value =
        c.get(format!("{base}/api/v1/volumes/{}/legs?limit=3", id.0)).send().await.unwrap().json().await.unwrap();
    assert_eq!(page["extents"].as_array().unwrap().len(), 3);
    let next = page["next"].as_u64().expect("a next page");
    let rest: serde_json::Value = c
        .get(format!("{base}/api/v1/volumes/{}/legs?start={next}&limit=3", id.0))
        .send().await.unwrap().json().await.unwrap();
    assert_eq!(rest["extents"].as_array().unwrap().len(), 1);
    assert!(rest.get("next").is_none());
    let by_name = c.get(format!("{base}/api/v1/volumes/v1/legs")).send().await.unwrap();
    assert_eq!(by_name.status(), 200, "by name too (#112)");
    server.abort();
}
