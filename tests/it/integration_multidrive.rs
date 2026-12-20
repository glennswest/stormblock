//! A node with several drives, end to end over the API (#142): what the
//! multi-drive design builds on, proved rather than described.
//!
//! Four drives in two shelves; volumes placed across them; a drive fails
//! (health report → quarantine, an automatic rebuild of the mirror, then a
//! drain of what has no redundancy), is emptied and rebuilt around; a drive
//! is added and the pool grows.

use crate::common;
use std::sync::Arc;

use serde_json::{json, Value};
use stormblock::mgmt::config::StormBlockConfig;
use stormblock::mgmt::AppState;
use stormblock::volume::{VolumeId, VolumeManager};
use tempfile::TempDir;
use tokio::net::TcpListener;

const MIB: u64 = 1 << 20;

async fn start(dir: &TempDir) -> (Arc<AppState>, String, reqwest::Client) {
    let mut config = StormBlockConfig::default();
    config.management.data_dir = Some(dir.path().to_string_lossy().to_string());
    config.management.node_name = Some("multi".into());
    let vm = VolumeManager::new(MIB);
    let (reg, gem) = (vm.registry().clone(), vm.gem().clone());
    let state = Arc::new(AppState::new(config, vm, reg, gem));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let router = stormblock::mgmt::api::router(state.clone());
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    common::wait_for_listener(addr).await;
    (state, format!("http://{addr}/api/v1"), reqwest::Client::new())
}

async fn call(c: &reqwest::Client, m: reqwest::Method, url: String, body: Option<Value>) -> (u16, Value) {
    let mut r = c.request(m, url);
    if let Some(b) = body {
        r = r.json(&b);
    }
    let resp = r.send().await.unwrap();
    let s = resp.status().as_u16();
    (s, resp.json().await.unwrap_or(Value::Null))
}

/// Open a drive in a shelf and give it a slab. Returns the drive's id.
async fn add_drive(c: &reqwest::Client, api: &str, dir: &TempDir, name: &str, shelf: &str) -> String {
    let path = dir.path().join(name).to_string_lossy().to_string();
    let (s, d) = call(
        c,
        reqwest::Method::POST,
        format!("{api}/drives"),
        Some(json!({ "path": path, "size_bytes": 64 * MIB, "labels": { "shelf": shelf } })),
    )
    .await;
    assert!(s == 200 || s == 201, "{d}");
    let (s, slab) = call(
        c,
        reqwest::Method::POST,
        format!("{api}/slabs"),
        // No volume record in the slab: a slab that holds the record cannot
        // be drained, and draining is part of the story.
        Some(json!({ "device_path": path, "slot_size": MIB, "metadata_bytes": 0 })),
    )
    .await;
    assert!(s == 200 || s == 201, "{slab}");
    d["uuid"].as_str().unwrap().to_string()
}

async fn placement(c: &reqwest::Client, api: &str, id: VolumeId) -> Value {
    call(c, reqwest::Method::GET, format!("{api}/volumes/{}", id.0), None).await.1["placement"].clone()
}

async fn placement_until(c: &reqwest::Client, api: &str, id: VolumeId, ready: impl Fn(&Value) -> bool) -> Value {
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            let p = placement(c, api, id).await;
            if ready(&p) { return p; }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
    }).await.expect("published placement did not catch up")
}

/// Legs per shelf, from a volume's placement.
fn legs_by_shelf(p: &Value) -> std::collections::BTreeMap<String, u64> {
    let mut m = std::collections::BTreeMap::new();
    for s in p["slabs"].as_array().unwrap() {
        let d = s["domain"].as_str().unwrap();
        let shelf = d.split('/').find_map(|r| r.strip_prefix("shelf=")).unwrap_or("?").to_string();
        *m.entry(shelf).or_insert(0) += s["legs"].as_u64().unwrap();
    }
    m
}

async fn fill(state: &AppState, id: VolumeId, extents: u64, seed: u8) {
    let v = state.volume_manager.lock().await.get_volume(&id).unwrap();
    for i in 0..extents {
        v.write(i * MIB, &vec![seed.wrapping_add(i as u8); MIB as usize]).await.unwrap();
    }
}

async fn check(state: &AppState, id: VolumeId, extents: u64, seed: u8) {
    let v = state.volume_manager.lock().await.get_volume(&id).unwrap();
    for i in 0..extents {
        let mut b = vec![0u8; MIB as usize];
        v.read(i * MIB, &mut b).await.unwrap();
        assert!(b.iter().all(|x| *x == seed.wrapping_add(i as u8)), "extent {i} changed");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_node_with_several_drives_places_fails_rebuilds_and_grows() {
    let dir = TempDir::new().unwrap();
    let (state, api, c) = start(&dir).await;
    let d0 = add_drive(&c, &api, &dir, "d0.img", "A").await;
    add_drive(&c, &api, &dir, "d1.img", "A").await;
    add_drive(&c, &api, &dir, "d2.img", "B").await;
    add_drive(&c, &api, &dir, "d3.img", "B").await;

    // Every slab names its shelf and its drive.
    let (_, slabs) = call(&c, reqwest::Method::GET, format!("{api}/slabs"), None).await;
    let domains: Vec<&str> = slabs["items"].as_array().unwrap().iter().map(|s| s["domain"].as_str().unwrap()).collect();
    assert_eq!(domains.len(), 4);
    assert!(domains.iter().all(|d| d.contains("shelf=") && d.contains("drive=")), "{domains:?}");

    // A volume with no redundancy keeps to one drive (#153, affine by
    // default): lost with one drive, not with any of four.
    let (s, plain) = call(&c, reqwest::Method::POST, format!("{api}/volumes"), Some(json!({ "name": "plain", "size": "32M", "redundancy": "none" }))).await;
    assert!(s == 200 || s == 201, "{plain}");
    assert_eq!(plain["layout"], "affine", "{plain}");
    let plain = VolumeId(plain["id"].as_str().unwrap().parse().unwrap());
    fill(&state, plain, 16, 1).await;
    let p = placement_until(&c, &api, plain, |p| p["drives"].as_array().is_some_and(|d| d.len() == 1)).await;
    assert_eq!(p["drives"].as_array().unwrap().len(), 1, "16 extents on one drive: {p:#}");
    // One that asks to spread: each extent on the most-free slab.
    let (s, scratch) = call(&c, reqwest::Method::POST, format!("{api}/volumes"), Some(json!({ "name": "scratch", "size": "32M", "placement": "spread" }))).await;
    assert!(s == 200 || s == 201, "{scratch}");
    assert_eq!(scratch["layout"], "spread");
    let scratch = VolumeId(scratch["id"].as_str().unwrap().parse().unwrap());
    fill(&state, scratch, 16, 9).await;
    let p = placement_until(&c, &api, scratch, |p| p["drives"].as_array().is_some_and(|d| d.len() == 3)).await;
    // The emptiest each time: the three drives `plain` is not on (16 slots
    // emptier than its drive, which 16 extents over three never reach).
    assert_eq!(p["drives"].as_array().unwrap().len(), 3, "16 extents over the three emptier drives: {p:#}");
    let (s, e) = call(&c, reqwest::Method::POST, format!("{api}/volumes"), Some(json!({ "name": "bad", "size": "4M", "placement": "striped" }))).await;
    assert_eq!(s, 400, "{e}");

    // A mirror across shelves: one leg of every extent in each shelf.
    let (s, m) = call(&c, reqwest::Method::POST, format!("{api}/volumes"), Some(json!({ "name": "m", "size": "16M", "redundancy": "mirror:2@shelf" }))).await;
    assert!(s == 200 || s == 201, "{m}");
    let m = VolumeId(m["id"].as_str().unwrap().parse().unwrap());
    fill(&state, m, 8, 50).await;
    let by = legs_by_shelf(&placement_until(&c, &api, m, |p| {
        if p["slabs"].as_array().is_none() { return false; }
        let by = legs_by_shelf(p);
        by.get("A") == Some(&8) && by.get("B") == Some(&8)
    }).await);
    assert_eq!(by.get("A"), Some(&8));
    assert_eq!(by.get("B"), Some(&8));

    // Three copies across two shelves cannot be promised, so it is refused.
    let (s, e) = call(&c, reqwest::Method::POST, format!("{api}/volumes"), Some(json!({ "name": "m3", "size": "16M", "redundancy": "mirror:3@shelf" }))).await;
    assert!(s >= 400, "{e}");

    // Drive 0 fails. Nobody asks for a rebuild (#146): the report quarantines
    // it, rebuilds the mirror from its surviving legs, and then drains what
    // has no redundancy off the drive.
    let (s, h) = call(&c, reqwest::Method::POST, format!("{api}/drives/{d0}/health"), Some(json!({ "state": "failed", "reason": "test" }))).await;
    assert_eq!(s, 200, "{h}");
    let job = h["rebuild"].as_u64().unwrap_or_else(|| panic!("a rebuild was started: {h}"));
    assert_eq!(h["drain_after_rebuild"], true, "{h}");
    let mut rebuilt = Value::Null;
    for _ in 0..800 {
        rebuilt = call(&c, reqwest::Method::GET, format!("{api}/rebuilds/{job}"), None).await.1;
        if rebuilt["state"] != "running" && rebuilt["state"] != "queued" {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    assert_eq!(rebuilt["state"], "done", "{rebuilt:#}");
    let vols = rebuilt["volumes"].as_array().unwrap();
    assert_eq!(vols.len(), 1, "only the mirror: the plain volume has nothing to rebuild from: {rebuilt:#}");
    assert_eq!(vols[0]["name"], "m");
    assert!(vols[0]["legs_rebuilt"].as_u64().unwrap() > 0);
    let mut drained = Value::Null;
    for _ in 0..800 {
        let (s, d) = call(&c, reqwest::Method::GET, format!("{api}/drives/{d0}/drain"), None).await;
        drained = d;
        if s == 200 && drained["state"] != "running" {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    assert_eq!(drained["state"], "empty", "{drained}");
    let listing = call(&c, reqwest::Method::GET, format!("{api}/rebuilds"), None).await.1;
    assert_eq!((listing["queued"].as_u64(), listing["running"].as_u64()), (Some(0), Some(0)), "{listing:#}");
    let (s, set) = call(&c, reqwest::Method::PUT, format!("{api}/rebuilds/settings"), Some(json!({ "parallel": 2, "max_bytes_per_sec": 1048576 }))).await;
    assert_eq!(s, 200, "{set}");
    assert_eq!((set["parallel"].as_u64(), set["max_bytes_per_sec"].as_u64()), (Some(2), Some(1048576)));
    let (s, set) = call(&c, reqwest::Method::PUT, format!("{api}/rebuilds/settings"), Some(json!({ "max_bytes_per_sec": 0 }))).await;
    assert_eq!((s, set["max_bytes_per_sec"].as_u64()), (200, Some(0)));

    // The mirror is rebuilt around it; nothing of either volume is left on it.
    let d0_path = dir.path().join("d0.img").to_string_lossy().to_string();
    for (id, name) in [(m, "m"), (plain, "plain"), (scratch, "scratch")] {
        let p = placement_until(&c, &api, id, |p| p["slabs"].as_array().is_some_and(|slabs| {
            slabs.iter().all(|s| s["drive"]["path"] != d0_path.as_str())
        })).await;
        assert!(
            p["slabs"].as_array().unwrap().iter().all(|s| s["drive"]["path"] != d0_path.as_str()),
            "{name} still has legs on the failed drive: {p:#}"
        );
    }
    let p = placement_until(&c, &api, m, |p| p["legs"]["health"] == "healthy"
        && p["legs"]["missing"] == 0).await;
    assert_eq!(p["legs"]["missing"], 0, "{p:#}");
    assert_eq!(p["legs"]["health"], "healthy");
    let by = legs_by_shelf(&p);
    assert_eq!((by.get("A"), by.get("B")), (Some(&8), Some(&8)), "still one leg per shelf: {by:?}");
    check(&state, plain, 16, 1).await;
    check(&state, scratch, 16, 9).await;
    check(&state, m, 8, 50).await;
    // Drained or not, the affine volume is still on one drive (#153).
    let p = placement(&c, &api, plain).await;
    assert_eq!(p["drives"].as_array().unwrap().len(), 1, "plain kept to one drive: {p:#}");

    // A drive is added in a third shelf: the pool grows by it.
    let before = call(&c, reqwest::Method::GET, format!("{api}/slabs/pool"), None).await.1["usage"]["total_bytes"].as_u64().unwrap();
    add_drive(&c, &api, &dir, "d4.img", "C").await;
    let after = call(&c, reqwest::Method::GET, format!("{api}/slabs/pool"), None).await.1["usage"]["total_bytes"].as_u64().unwrap();
    assert!(after >= before + 60 * MIB, "{before} -> {after}");
    // …and now three shelves can hold three copies.
    let (s, e) = call(&c, reqwest::Method::POST, format!("{api}/volumes"), Some(json!({ "name": "m3b", "size": "16M", "redundancy": "mirror:3@shelf" }))).await;
    assert!(s == 200 || s == 201, "{e}");
}

/// #160: a scrub asked for over the API reads every leg; on `mirror:3` the
/// two copies that agree repair a spoiled third, and the volume's report and
/// the node's list say so. A single-copy volume has nothing to compare.
#[tokio::test]
async fn a_scrub_repairs_a_three_way_mirror_and_reports_it() {
    let dir = TempDir::new().unwrap();
    let (state, api, c) = start(&dir).await;
    for (i, shelf) in ["A", "B", "C"].iter().enumerate() {
        add_drive(&c, &api, &dir, &format!("d{i}.img"), shelf).await;
    }
    state.start_scrub();
    let (s, m) = call(&c, reqwest::Method::POST, format!("{api}/volumes"), Some(json!({ "name": "m3", "size": "8M", "redundancy": "mirror:3" }))).await;
    assert!(s == 200 || s == 201, "{m}");
    let m = VolumeId(m["id"].as_str().unwrap().parse().unwrap());
    fill(&state, m, 2, 70).await;

    // One leg of extent 1 spoiled on its drive.
    let leg = state.gem.read().await.lookup(m, 1).unwrap().legs().nth(2).unwrap();
    {
        let reg = state.slab_registry.read().await;
        let slab = reg.get(&leg.slab_id).unwrap();
        slab.write_slot(leg.slot_idx, 0, &[0xFFu8; 4096]).await.unwrap();
        slab.device().flush().await.unwrap();
    }

    let (s, r) = call(&c, reqwest::Method::POST, format!("{api}/volumes/{}/scrub", m.0), None).await;
    assert_eq!(s, 202, "{r}");
    let mut last = Value::Null;
    for _ in 0..200 {
        let (_, v) = call(&c, reqwest::Method::GET, format!("{api}/volumes/{}/scrub", m.0), None).await;
        if !v["last"].is_null() {
            last = v["last"].clone();
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    let report = &last["report"];
    assert_eq!(report["extents"], 2, "{last}");
    assert_eq!(report["mirror_mismatches"], 1, "{last}");
    assert_eq!(report["mirror_repaired"], 1, "{last}");
    assert_eq!(report["findings"][0]["extent"], 1);

    // Every leg is the data again.
    let mut b = vec![0u8; 4096];
    let reg = state.slab_registry.read().await;
    reg.get(&leg.slab_id).unwrap().read_slot(leg.slot_idx, 0, &mut b).await.unwrap();
    assert!(b.iter().all(|x| *x == 71), "the spoiled leg holds the majority's copy");
    drop(reg);

    let (_, all) = call(&c, reqwest::Method::GET, format!("{api}/scrub"), None).await;
    assert_eq!(all["settings"]["period_days"], 7);
    assert_eq!(all["settings"]["duty_percent"], 10);
    assert_eq!(all["volumes"][0]["mirror_repaired"], 1, "{all}");

    let (s, one) = call(&c, reqwest::Method::POST, format!("{api}/volumes"), Some(json!({ "name": "single", "size": "4M" }))).await;
    assert!(s == 200 || s == 201, "{one}");
    let (s, _) = call(&c, reqwest::Method::POST, format!("{api}/volumes/{}/scrub", one["id"].as_str().unwrap()), None).await;
    assert_eq!(s, 409, "one copy: nothing to compare");
}

/// #154, decision 3 (the owner: "on auto format, no"): a drive opened on a
/// running node is surveyed. One carrying our slab format is adopted with
/// what it holds; a blank or a foreign one is offered and never formatted on
/// its own. Only a request naming the drive (`confirm` = its serial, or its
/// path) formats it; without it the answer names the risk.
#[tokio::test]
async fn a_drive_that_appears_is_offered_and_only_a_person_formats_it() {
    use stormblock::drive::slab::{Slab, SlabFormat, SlabRole};
    use stormblock::drive::BlockDevice;
    let dir = TempDir::new().unwrap();
    let (state, api, c) = start(&dir).await;
    let slabs = |state: &Arc<AppState>| {
        let state = state.clone();
        async move { state.slab_registry.read().await.iter().count() }
    };

    // A blank drive: offered, nothing formatted.
    let blank = dir.path().join("blank.img").to_string_lossy().to_string();
    let (s, d) = call(&c, reqwest::Method::POST, format!("{api}/drives"), Some(json!({ "path": blank, "size_bytes": 64 * MIB }))).await;
    assert_eq!(s, 201, "{d}");
    assert_eq!(d["offer"]["state"], "blank", "{d}");
    let confirm = d["confirm"].as_str().unwrap().to_string();
    let id = d["uuid"].as_str().unwrap().to_string();
    assert_eq!(slabs(&state).await, 0, "nothing formats a drive on its own");
    let (_, listed) = call(&c, reqwest::Method::GET, format!("{api}/drives/{id}"), None).await;
    assert_eq!(listed["offer"]["state"], "blank");

    // Asked to format it without naming it: 412, the risk named.
    let (s, e) = call(&c, reqwest::Method::POST, format!("{api}/drives/{id}/format"), Some(json!({}))).await;
    assert_eq!(s, 412, "{e}");
    let why = e["error"].as_str().unwrap();
    assert!(why.contains("erases") && why.contains("power cut") && why.contains(&confirm), "{why}");
    let (s, _) = call(&c, reqwest::Method::POST, format!("{api}/drives/{id}/format"), Some(json!({ "confirm": "another-drive" }))).await;
    assert_eq!(s, 412, "the wrong drive named");
    assert_eq!(slabs(&state).await, 0);

    // Named: formatted, a data slab, and from then on ours.
    let (s, f) = call(&c, reqwest::Method::POST, format!("{api}/drives/{id}/format"), Some(json!({ "confirm": confirm }))).await;
    assert!(s == 200 || s == 201, "{f}");
    assert_eq!(slabs(&state).await, 1);
    assert_eq!(state.slab_registry.read().await.iter().next().unwrap().1.role(), SlabRole::Data);
    let (_, listed) = call(&c, reqwest::Method::GET, format!("{api}/drives/{id}"), None).await;
    assert_eq!(listed["offer"]["state"], "ours", "{listed}");
    let (s, _) = call(&c, reqwest::Method::POST, format!("{api}/drives/{id}/format"), Some(json!({ "confirm": confirm }))).await;
    assert_eq!(s, 409, "ours is adopted, never formatted again");

    // Someone's filesystem: offered, with what it holds named.
    let foreign = dir.path().join("foreign.img").to_string_lossy().to_string();
    {
        let f = std::fs::File::create(&foreign).unwrap();
        f.set_len(64 * MIB).unwrap();
        use std::os::unix::fs::FileExt;
        f.write_at(&[0x53, 0xEF], 1024 + 56).unwrap();
    }
    let (s, d) = call(&c, reqwest::Method::POST, format!("{api}/drives"), Some(json!({ "path": foreign }))).await;
    assert_eq!(s, 201, "{d}");
    assert_eq!(d["offer"]["state"], "foreign");
    assert_eq!(d["offer"]["holds"], "an ext2/3/4 filesystem");
    assert_eq!(slabs(&state).await, 1, "a foreign drive is not taken");

    // A drive carrying our format (from another node): adopted with its
    // volume, nothing formatted.
    let ours = dir.path().join("ours.img").to_string_lossy().to_string();
    let vol = {
        let dev: Arc<dyn BlockDevice> = Arc::new(stormblock::drive::filedev::FileDevice::open_with_capacity(&ours, 64 * MIB).await.unwrap());
        let slab = Slab::format_with(dev, SlabFormat::new(MIB, stormblock::placement::topology::StorageTier::Hot).with_role(SlabRole::Data).with_metadata(4 * MIB))
            .await
            .unwrap();
        let sid = slab.slab_id();
        let mut vm = VolumeManager::new(MIB);
        vm.add_slab(slab).await;
        vm.persist_to_slab(sid);
        let v = vm.create_volume_any("carried", 4 * MIB).await.unwrap();
        vm.get_volume(&v).unwrap().write(0, &[0x77u8; 4096]).await.unwrap();
        vm.persist().await;
        v
    };
    let (s, d) = call(&c, reqwest::Method::POST, format!("{api}/drives"), Some(json!({ "path": ours }))).await;
    assert_eq!(s, 201, "{d}");
    assert_eq!(d["offer"]["state"], "ours", "{d}");
    assert_eq!(d["offer"]["slabs"], 1);
    assert!(d["confirm"].is_null(), "nothing to confirm: it is not offered for a format");
    assert_eq!(slabs(&state).await, 2, "its slab adopted");
    let dev = state.volume_manager.lock().await.get_volume(&vol).expect("its volume came with it");
    let mut b = vec![0u8; 4096];
    dev.read(0, &mut b).await.unwrap();
    assert!(b.iter().all(|x| *x == 0x77), "with its data");
}
