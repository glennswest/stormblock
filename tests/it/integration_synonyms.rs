//! Synonyms — a stable name that points at a volume, re-pointed at will, and
//! a client's way to ask whether what it holds is still current.

use crate::common;
use std::sync::Arc;

use stormblock::drive::BlockDevice;
use stormblock::mgmt::config::StormBlockConfig;
use stormblock::mgmt::{AppState, ArrayInfo, DriveInfo};
use stormblock::raid::{RaidArray, RaidLevel};
use stormblock::volume::{VolumeManager, DEFAULT_EXTENT_SIZE};

use tempfile::TempDir;
use tokio::net::TcpListener;

async fn start(state: Arc<AppState>) -> (String, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let base_url = format!("http://{addr}");
    let router = stormblock::mgmt::api::router(state.clone());
    let handle = tokio::spawn(async move {
        axum::serve(listener, router).await.unwrap();
    });
    common::wait_for_listener(addr).await;
    (base_url, handle)
}

/// Two volumes and a management surface over them.
async fn setup(dir: &TempDir) -> (Arc<AppState>, uuid::Uuid, uuid::Uuid) {
    let devices = common::create_file_devices(dir, 2, 64 * 1024 * 1024).await;
    let drive_infos: Vec<DriveInfo> = devices
        .iter()
        .enumerate()
        .map(|(i, d)| DriveInfo {
            device: d.clone(),
            path: format!("/dev/test{i}"),
            labels: Default::default(),
            dhchap: false,
            tls: false,
        })
        .collect();
    let array = RaidArray::create(RaidLevel::Raid1, devices, None).await.unwrap();
    let array_id = array.array_id();
    let level = array.level();
    let member_count = array.member_count();
    let capacity = array.capacity_bytes();
    let stripe_size = array.stripe_size();
    let arc_array = Arc::new(array);
    let backing: Arc<dyn BlockDevice> = arc_array.clone();

    let mut vm = VolumeManager::new(DEFAULT_EXTENT_SIZE);
    vm.add_backing_device(array_id, backing).await;
    let v1 = vm.create_volume("golden-1", 8 * 1024 * 1024, array_id).await.unwrap();
    let v2 = vm.create_volume("golden-2", 8 * 1024 * 1024, array_id).await.unwrap();

    let mut config = StormBlockConfig::default();
    config.management.data_dir = Some(dir.path().to_str().unwrap().to_string());
    let slab_registry = vm.registry().clone();
    let gem = vm.gem().clone();
    let state = Arc::new(AppState::new(config, vm, slab_registry, gem));
    *state.drives.write().await = drive_infos;
    state.arrays.write().await.insert(
        array_id,
        ArrayInfo { array: arc_array, level, member_count, capacity_bytes: capacity, stripe_size },
    );
    (state, v1.0, v2.0)
}

#[tokio::test]
async fn a_synonym_resolves_re_points_and_says_whether_it_changed() {
    let dir = TempDir::new().unwrap();
    let (state, v1, v2) = setup(&dir).await;
    let (base, server) = start(state.clone()).await;
    let client = reqwest::Client::new();

    // Create by the volume's own name — a caller usually has that, not a uuid.
    let resp = client
        .post(format!("{base}/api/v1/synonyms"))
        .json(&serde_json::json!({"namespace": "images", "name": "fedora", "volume": "golden-1", "label": "43"}))
        .send().await.unwrap();
    assert_eq!(resp.status(), 201);
    let body: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(body["version"], 1);
    assert_eq!(body["target"]["id"], v1.to_string());
    assert_eq!(body["volume"]["name"], "golden-1");

    // Enriching a synonym with its target's name and state must read the
    // published volume row, even while a writer owns the manager (#793).
    let manager = state.volume_manager.lock().await;
    let response = tokio::time::timeout(
        std::time::Duration::from_millis(500),
        client.get(format!("{base}/api/v1/synonyms/images/fedora")).send(),
    ).await.expect("synonym GET waited for the volume manager").unwrap();
    assert_eq!(response.status(), 200);
    let row: serde_json::Value = response.json().await.unwrap();
    assert_eq!(row["volume"]["name"], "golden-1");
    drop(manager);

    // Resolving at the version we hold: unchanged, and the ETag agrees.
    let resp = client
        .get(format!("{base}/api/v1/synonyms/images/fedora?since=1"))
        .send().await.unwrap();
    assert_eq!(resp.status(), 200);
    assert_eq!(resp.headers()["etag"], "\"1\"");
    let body: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(body["changed"], false);

    // The HTTP-native spelling of the same question.
    let resp = client
        .get(format!("{base}/api/v1/synonyms/images/fedora"))
        .header("If-None-Match", "\"1\"")
        .send().await.unwrap();
    assert_eq!(resp.status(), 304);

    // Publish a new version of the same name.
    let resp = client
        .put(format!("{base}/api/v1/synonyms/images/fedora"))
        .json(&serde_json::json!({"volume": v2.to_string(), "label": "44"}))
        .send().await.unwrap();
    assert_eq!(resp.status(), 200);
    let body: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(body["version"], 2);
    assert_eq!(body["target"]["id"], v2.to_string());
    assert_eq!(body["label"], "44");
    assert_eq!(body["history"][0]["target"]["id"], v1.to_string());

    // The client that still holds version 1 learns it moved, and gets the new
    // target in the same call.
    let resp = client
        .get(format!("{base}/api/v1/synonyms/images/fedora?since=1"))
        .send().await.unwrap();
    let body: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(body["changed"], true);
    assert_eq!(body["target"]["id"], v2.to_string());
    assert_eq!(body["volume"]["name"], "golden-2");

    // Stale ETag: not a 304 any more.
    let resp = client
        .get(format!("{base}/api/v1/synonyms/images/fedora"))
        .header("If-None-Match", "\"1\"")
        .send().await.unwrap();
    assert_eq!(resp.status(), 200);

    // Rolling back goes forward in version: undoing a publish is a change.
    let resp = client
        .post(format!("{base}/api/v1/synonyms/images/fedora/rollback"))
        .send().await.unwrap();
    let body: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(body["version"], 3);
    assert_eq!(body["target"]["id"], v1.to_string());
    assert_eq!(body["label"], "43");

    server.abort();
}

/// A name is not a volume: dropping one leaves the other alone, and deleting
/// a volume something still names is refused.
#[tokio::test]
async fn a_synonym_holds_a_reference_but_owns_nothing() {
    let dir = TempDir::new().unwrap();
    let (state, v1, _v2) = setup(&dir).await;
    let (base, server) = start(state.clone()).await;
    let client = reqwest::Client::new();

    client
        .post(format!("{base}/api/v1/synonyms"))
        .json(&serde_json::json!({"name": "node-root", "volume": v1.to_string()}))
        .send().await.unwrap();

    // Deleting the volume under the name is refused, and the refusal names it.
    let resp = client.delete(format!("{base}/api/v1/volumes/{v1}")).send().await.unwrap();
    assert_eq!(resp.status(), 409);
    let text = resp.text().await.unwrap();
    assert!(text.contains("default/node-root"), "{text}");

    // The reverse question — what points at this volume — is answerable.
    let body: serde_json::Value = client
        .get(format!("{base}/api/v1/synonyms?target={v1}"))
        .send().await.unwrap().json().await.unwrap();
    assert_eq!(body["count"], 1);

    // Dropping the name leaves the volume.
    let resp = client.delete(format!("{base}/api/v1/synonyms/node-root")).send().await.unwrap();
    assert_eq!(resp.status(), 200);
    let resp = client.get(format!("{base}/api/v1/volumes/{v1}")).send().await.unwrap();
    assert_eq!(resp.status(), 200);
    // …and now the volume can go.
    let resp = client.delete(format!("{base}/api/v1/volumes/{v1}")).send().await.unwrap();
    assert_eq!(resp.status(), 204);

    server.abort();
}

/// A synonym is usable everywhere a volume is named by id or name — that is
/// the point of it — and it never shadows a real volume.
#[tokio::test]
async fn a_synonym_names_a_volume_at_the_other_doors() {
    let dir = TempDir::new().unwrap();
    let (state, v1, v2) = setup(&dir).await;
    let (base, server) = start(state.clone()).await;
    let client = reqwest::Client::new();

    client
        .post(format!("{base}/api/v1/synonyms"))
        .json(&serde_json::json!({"name": "current", "volume": v1.to_string()}))
        .send().await.unwrap();

    // The access door takes it.
    let resp = client
        .put(format!("{base}/api/v1/volumes/current/access"))
        .json(&serde_json::json!({"access": "ro"}))
        .send().await.unwrap();
    assert_eq!(resp.status(), 200);
    let body: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(body["id"], v1.to_string());
    assert_eq!(body["writable"], false);

    // A synonym whose name collides with a volume's own name does not win.
    client
        .post(format!("{base}/api/v1/synonyms"))
        .json(&serde_json::json!({"name": "golden-1", "volume": v2.to_string()}))
        .send().await.unwrap();
    let body: serde_json::Value = client
        .get(format!("{base}/api/v1/volumes/golden-1/access"))
        .send().await.unwrap().json().await.unwrap();
    assert_eq!(body["id"], v1.to_string(), "the volume answers to its own name first");

    server.abort();
}

/// A name survives a restart, or it is not a name.
#[tokio::test]
async fn synonyms_survive_a_restart() {
    let dir = TempDir::new().unwrap();
    let (state, v1, _v2) = setup(&dir).await;
    {
        let (base, server) = start(state.clone()).await;
        let client = reqwest::Client::new();
        client
            .post(format!("{base}/api/v1/synonyms"))
            .json(&serde_json::json!({"namespace": "images", "name": "boot", "volume": v1.to_string()}))
            .send().await.unwrap();
        client
            .put(format!("{base}/api/v1/synonyms/images/boot"))
            .json(&serde_json::json!({"volume": v1.to_string(), "label": "rebuilt"}))
            .send().await.unwrap();
        server.abort();
    }

    // A second engine over the same data dir, holding no volumes of its own.
    let mut config = StormBlockConfig::default();
    config.management.data_dir = Some(dir.path().to_str().unwrap().to_string());
    let fresh = VolumeManager::new(DEFAULT_EXTENT_SIZE);
    let reg = fresh.registry().clone();
    let gem = fresh.gem().clone();
    let second = Arc::new(AppState::new(config, fresh, reg, gem));
    let (base, server) = start(second).await;
    let client = reqwest::Client::new();
    let body: serde_json::Value = client
        .get(format!("{base}/api/v1/synonyms/images/boot"))
        .send().await.unwrap().json().await.unwrap();
    assert_eq!(body["target"]["id"], v1.to_string());
    assert_eq!(body["version"], 2, "the version a client holds survives too");
    assert_eq!(body["label"], "rebuilt");
    // The volume itself is not in this engine, and the synonym says so
    // rather than pretending.
    assert_eq!(body["dangling"], true);

    server.abort();
}

/// Storage on another node is a legal target, and resolution says so.
#[tokio::test]
async fn a_synonym_can_point_off_node() {
    let dir = TempDir::new().unwrap();
    let (state, _v1, _v2) = setup(&dir).await;
    let (base, server) = start(state.clone()).await;
    let client = reqwest::Client::new();

    let resp = client
        .post(format!("{base}/api/v1/synonyms"))
        .json(&serde_json::json!({
            "name": "far-golden",
            "uri": "nvme-tcp://forge.g16.lo:4420/nqn.2026-09.lo.g16:stormcos?nsid=1"
        }))
        .send().await.unwrap();
    assert_eq!(resp.status(), 201);
    let body: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(body["target"]["kind"], "remote");
    assert!(body["target"]["uri"].as_str().unwrap().starts_with("nvme-tcp://"));
    // No local volume, and it is not dangling either — it is elsewhere.
    assert!(body.get("volume").is_none());
    assert!(body.get("dangling").is_none());

    // Both at once is a request nobody meant.
    let resp = client
        .post(format!("{base}/api/v1/synonyms"))
        .json(&serde_json::json!({"name": "both", "uri": "nvme-tcp://h:4420/n", "volume": "golden-1"}))
        .send().await.unwrap();
    assert_eq!(resp.status(), 400);

    server.abort();
}

/// The rule, at the door where it is cheapest to say: **writes go to a clone,
/// never to the golden.** A read-write attach of a sealed volume is refused
/// before anything boots onto it, and the refusal names the way forward.
#[tokio::test]
async fn a_golden_refuses_a_read_write_attach_and_offers_the_clone() {
    let dir = TempDir::new().unwrap();
    let (state, v1, _v2) = setup(&dir).await;
    let (base, server) = start(state.clone()).await;
    let client = reqwest::Client::new();

    // Unsealed: a rw attach is fine.
    let resp = client
        .post(format!("{base}/api/v1/volumes/{v1}/attach"))
        .json(&serde_json::json!({"transport": "nvme-tcp"}))
        .send().await.unwrap();
    assert!(resp.status().is_success(), "{}", resp.status());

    // Sealed — it is a golden now.
    state
        .volume_manager
        .lock().await
        .seal_volume(stormblock::volume::VolumeId(v1), None)
        .await
        .unwrap();

    let resp = client
        .post(format!("{base}/api/v1/volumes/{v1}/attach"))
        .json(&serde_json::json!({"transport": "nvme-tcp"}))
        .send().await.unwrap();
    assert_eq!(resp.status(), 409);
    let text = resp.text().await.unwrap();
    assert!(text.contains("clone"), "the refusal has to say what to do instead: {text}");

    // Reading it is still fine — that is what a golden is for.
    let resp = client
        .post(format!("{base}/api/v1/volumes/{v1}/attach"))
        .json(&serde_json::json!({"transport": "nvme-tcp", "mode": "ro"}))
        .send().await.unwrap();
    assert!(resp.status().is_success(), "{}", resp.status());

    // So is a read-only volume that is not sealed — a different refusal, and
    // a different way out.
    let resp = client
        .put(format!("{base}/api/v1/volumes/{v1}/access"))
        .json(&serde_json::json!({"access": "ro"}))
        .send().await.unwrap();
    assert_eq!(resp.status(), 200);

    server.abort();
}

/// One golden, a name per consumer, each pointing at that consumer's own
/// writable clone — which is what the whole surface is for.
#[tokio::test]
async fn claiming_a_name_hands_out_a_clone_not_the_golden() {
    let dir = TempDir::new().unwrap();
    let (state, v1, _v2) = setup(&dir).await;
    let (base, server) = start(state.clone()).await;
    let client = reqwest::Client::new();

    client
        .post(format!("{base}/api/v1/synonyms"))
        .json(&serde_json::json!({"namespace": "images", "name": "fedora", "volume": v1.to_string()}))
        .send().await.unwrap();

    // An unsealed target is a moving thing: refused until the caller says so.
    let resp = client
        .post(format!("{base}/api/v1/synonyms/images/fedora/claim"))
        .json(&serde_json::json!({"namespace": "tenant-a", "name": "root"}))
        .send().await.unwrap();
    assert_eq!(resp.status(), 409);
    assert!(resp.text().await.unwrap().contains("not sealed"));

    state
        .volume_manager
        .lock().await
        .seal_volume(stormblock::volume::VolumeId(v1), None)
        .await
        .unwrap();

    // Two consumers claim the same golden and get different volumes.
    let mut claimed = Vec::new();
    for ns in ["tenant-a", "tenant-b"] {
        let resp = client
            .post(format!("{base}/api/v1/synonyms/images/fedora/claim"))
            .json(&serde_json::json!({"namespace": ns, "name": "root", "verify": false}))
            .send().await.unwrap();
        assert_eq!(resp.status(), 201, "{ns}");
        let body: serde_json::Value = resp.json().await.unwrap();
        assert_eq!(body["claimed_from"]["volume"], v1.to_string());
        assert_eq!(body["volume"]["sealed"], false);
        assert_eq!(body["synonym"]["namespace"], ns);
        claimed.push(body["volume"]["id"].as_str().unwrap().to_string());
    }
    assert_ne!(claimed[0], claimed[1], "each consumer writes to its own clone");
    assert_ne!(claimed[0], v1.to_string(), "and never to the golden");

    // A tenant's own name resolves to its own clone, and that clone is
    // writable where the golden is not.
    let body: serde_json::Value = client
        .get(format!("{base}/api/v1/synonyms/tenant-a/root"))
        .send().await.unwrap().json().await.unwrap();
    assert_eq!(body["target"]["id"], claimed[0]);
    assert_eq!(body["volume"]["writable"], true);

    let resp = client
        .post(format!("{base}/api/v1/volumes/{}/attach", claimed[0]))
        .json(&serde_json::json!({"transport": "nvme-tcp"}))
        .send().await.unwrap();
    assert!(resp.status().is_success(), "a clone takes a rw attach: {}", resp.status());

    // Claiming again re-points the tenant's own name at its new clone.
    let resp = client
        .post(format!("{base}/api/v1/synonyms/images/fedora/claim"))
        .json(&serde_json::json!({"namespace": "tenant-a", "name": "root", "verify": false}))
        .send().await.unwrap();
    assert_eq!(resp.status(), 201);
    let body: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(body["synonym"]["version"], 2);
    assert_ne!(body["volume"]["id"].as_str().unwrap(), claimed[0]);

    server.abort();
}

/// Re-claiming releases the clone the consumer just stopped naming.
///
/// A claim mints a clone every time, and re-claiming re-points the consumer's
/// own name at the new one. That used to leave the previous clone alive and
/// named by nothing — invisible, because a clone shares every extent with its
/// golden and so costs almost no space: nothing runs short and nothing
/// complains. Thirty-five accumulated behind one service tag before anyone
/// looked.
#[tokio::test]
async fn re_claiming_releases_the_clone_it_supersedes() {
    // About the release itself, so no in-boot protection; that is covered by
    // a_freshly_claimed_clone_survives_the_next_claim.
    let dir = TempDir::new().unwrap();
    let (mut state, v1, _v2) = setup(&dir).await;
    std::sync::Arc::get_mut(&mut state).unwrap().claim_grace = std::time::Duration::ZERO;
    let (base, server) = start(state.clone()).await;
    let client = reqwest::Client::new();

    state
        .volume_manager
        .lock().await
        .seal_volume(stormblock::volume::VolumeId(v1), None)
        .await
        .unwrap();

    client
        .post(format!("{base}/api/v1/synonyms"))
        .json(&serde_json::json!({"namespace": "boothost", "name": "TAG1", "volume": v1.to_string()}))
        .send().await.unwrap();

    let mut ids = Vec::new();
    for _ in 0..2 {
        let resp = client
            .post(format!("{base}/api/v1/synonyms/boothost/TAG1/claim"))
            .json(&serde_json::json!({"namespace": "boothost", "name": "TAG1-root", "verify": false}))
            .send().await.unwrap();
        assert_eq!(resp.status(), 201);
        let body: serde_json::Value = resp.json().await.unwrap();
        ids.push(body["volume"]["id"].as_str().unwrap().to_string());
    }
    assert_ne!(ids[0], ids[1], "a claim mints a fresh clone every time");

    let volumes: serde_json::Value = client
        .get(format!("{base}/api/v1/volumes"))
        .send().await.unwrap()
        .json().await.unwrap();
    let present: Vec<&str> = volumes["items"]
        .as_array().unwrap()
        .iter()
        .map(|v| v["id"].as_str().unwrap())
        .collect();

    assert!(
        !present.contains(&ids[0].as_str()),
        "the superseded clone should be released, not left alive and unnamed"
    );
    assert!(present.contains(&ids[1].as_str()), "the clone now named stays");
    assert!(
        present.contains(&v1.to_string().as_str()),
        "and the sealed golden is never touched by this path"
    );

    server.abort();
}

/// A boot does not leak a clone.
///
/// The boot path claims with an **empty body** — firmware wants the attach
/// tuple and nothing else, so it names no clone. That skipped the branch that
/// worked out which clone the new one replaced, so nothing was ever released
/// and every boot left one behind. Thirteen accumulated behind a single
/// service tag on forge before a machine had finished booting once (#94).
#[tokio::test]
async fn an_unnamed_claim_still_releases_the_clone_it_replaces() {
    // About the release itself; the in-boot protection is its own test.
    let dir = TempDir::new().unwrap();
    let (mut state, v1, _v2) = setup(&dir).await;
    std::sync::Arc::get_mut(&mut state).unwrap().claim_grace = std::time::Duration::ZERO;
    let (base, server) = start(state.clone()).await;
    let client = reqwest::Client::new();

    state
        .volume_manager
        .lock().await
        .seal_volume(stormblock::volume::VolumeId(v1), None)
        .await
        .unwrap();

    client
        .post(format!("{base}/api/v1/synonyms"))
        .json(&serde_json::json!({"namespace": "boothost", "name": "TAG9", "volume": v1.to_string()}))
        .send().await.unwrap();

    // Exactly what the initramfs sends: no name, no namespace.
    let mut ids = Vec::new();
    for _ in 0..3 {
        let resp = client
            .post(format!("{base}/api/v1/synonyms/boothost/TAG9/claim"))
            .json(&serde_json::json!({}))
            .send().await.unwrap();
        assert_eq!(resp.status(), 201);
        let body: serde_json::Value = resp.json().await.unwrap();
        ids.push(body["volume"]["id"].as_str().unwrap().to_string());
    }

    let volumes: serde_json::Value = client
        .get(format!("{base}/api/v1/volumes"))
        .send().await.unwrap()
        .json().await.unwrap();
    let clones: Vec<&str> = volumes["items"]
        .as_array().unwrap()
        .iter()
        .filter(|v| v["name"] == "boothost-TAG9")
        .map(|v| v["id"].as_str().unwrap())
        .collect();

    assert_eq!(
        clones.len(), 1,
        "one clone per consumer, not one per boot — three boots left {clones:?}"
    );
    assert_eq!(clones[0], ids[2], "the surviving clone is the newest");
    server.abort();
}

/// A pile of old boot clones is collected by one claim (#127).
///
/// Forge had 60 `boothost-C2NR0Q2` volumes: a claim released only the one
/// predecessor `find_volume` happened to meet, so once there were several —
/// or that one was inside the double-claim grace — the rest stayed for good.
#[tokio::test]
async fn one_claim_collects_every_old_boot_clone_of_its_tag() {
    let dir = TempDir::new().unwrap();
    let (mut state, v1, _v2) = setup(&dir).await;
    std::sync::Arc::get_mut(&mut state).unwrap().claim_grace = std::time::Duration::ZERO;
    let (base, server) = start(state.clone()).await;
    let client = reqwest::Client::new();
    sealed(&state, &[v1]).await;
    client
        .post(format!("{base}/api/v1/synonyms"))
        .json(&serde_json::json!({"namespace": "boothost", "name": "PILE", "volume": v1.to_string()}))
        .send().await.unwrap();

    // What forge had: clones of the release, all under the one name, from
    // before claims made a host golden.
    let mut pile = Vec::new();
    for _ in 0..12 {
        let id = state
            .volume_manager
            .lock().await
            .create_snapshot(stormblock::volume::VolumeId(v1), "boothost-PILE")
            .await
            .unwrap();
        pile.push(id);
    }
    // And one that merely shares the name: not a clone of anything this tag
    // has booted, so it is not ours to delete.
    let stranger = state.volume_manager.lock().await.create_volume_any("boothost-PILE", 1 << 20).await.unwrap();

    let body = boot_claim(&client, &base, "PILE").await;
    let released: Vec<String> = body["released"].as_array().unwrap().iter().map(|v| v.as_str().unwrap().to_string()).collect();
    assert_eq!(released.len(), 12, "{body:#}");
    for id in &pile {
        assert!(released.contains(&id.0.to_string()));
    }
    assert_eq!(body["kept"], serde_json::json!([stranger.0.to_string()]));

    let volumes: serde_json::Value = client.get(format!("{base}/api/v1/volumes")).send().await.unwrap().json().await.unwrap();
    let left: Vec<&str> = volumes["items"]
        .as_array().unwrap()
        .iter()
        .filter(|v| v["name"] == "boothost-PILE")
        .map(|v| v["id"].as_str().unwrap())
        .collect();
    let mut want = vec![body["volume"]["id"].as_str().unwrap(), stranger.0.to_string().leak() as &str];
    want.sort();
    let mut left = left;
    left.sort();
    assert_eq!(left, want, "the new boot clone, and the stranger");
    server.abort();
}

/// With the real grace, the clones of this boot cycle stay and older ones go
/// (#127, #97): firmware then initramfs claim seconds apart, and the next boot
/// collects both.
#[tokio::test]
async fn a_claim_keeps_this_boots_clones_and_releases_the_rest() {
    let dir = TempDir::new().unwrap();
    let (state, v1, _v2) = setup(&dir).await;
    assert!(state.claim_grace >= std::time::Duration::from_secs(60));
    let (base, server) = start(state.clone()).await;
    let client = reqwest::Client::new();
    sealed(&state, &[v1]).await;
    client
        .post(format!("{base}/api/v1/synonyms"))
        .json(&serde_json::json!({"namespace": "boothost", "name": "GRACE", "volume": v1.to_string()}))
        .send().await.unwrap();
    // Left from earlier boots: never claimed in this process, so not in grace.
    let mut stale = Vec::new();
    for _ in 0..3 {
        stale.push(
            state.volume_manager.lock().await
                .create_snapshot(stormblock::volume::VolumeId(v1), "boothost-GRACE")
                .await
                .unwrap(),
        );
    }

    let firmware = boot_claim(&client, &base, "GRACE").await;
    let initramfs = boot_claim(&client, &base, "GRACE").await;

    assert_eq!(firmware["released"].as_array().unwrap().len(), 3, "{firmware:#}");
    assert_eq!(
        initramfs["kept"],
        serde_json::json!([firmware["volume"]["id"]]),
        "the firmware's clone of this boot is within the grace: {initramfs:#}"
    );
    let vm = state.volume_manager.lock().await;
    for s in &stale {
        assert!(vm.get_volume_handle(s).is_none(), "an earlier boot's clone is gone");
    }
    assert!(vm.get_volume_handle(&vid(&firmware["volume"]["id"])).is_some());
    assert!(vm.get_volume_handle(&vid(&initramfs["volume"]["id"])).is_some());
    drop(vm);
    server.abort();
}

/// Moving a machine to a new image releases the clone of the old one.
///
/// The guard used to require the superseded clone's parent to be the golden
/// the synonym resolves to *now*. Re-pointing is exactly when the old clone
/// becomes garbage, so the case that mattered was the one it skipped.
#[tokio::test]
async fn repointing_to_a_new_golden_releases_the_clone_of_the_old_one() {
    // About the release itself; the in-boot protection is its own test.
    let dir = TempDir::new().unwrap();
    let (mut state, v1, v2) = setup(&dir).await;
    std::sync::Arc::get_mut(&mut state).unwrap().claim_grace = std::time::Duration::ZERO;
    let (base, server) = start(state.clone()).await;
    let client = reqwest::Client::new();

    {
        let mut vm = state.volume_manager.lock().await;
        vm.seal_volume(stormblock::volume::VolumeId(v1), None).await.unwrap();
        vm.seal_volume(stormblock::volume::VolumeId(v2), None).await.unwrap();
    }

    client
        .post(format!("{base}/api/v1/synonyms"))
        .json(&serde_json::json!({"namespace": "boothost", "name": "TAG8", "volume": v1.to_string()}))
        .send().await.unwrap();
    let first: serde_json::Value = client
        .post(format!("{base}/api/v1/synonyms/boothost/TAG8/claim"))
        .json(&serde_json::json!({})).send().await.unwrap()
        .json().await.unwrap();
    let on_old = first["volume"]["id"].as_str().unwrap().to_string();

    // The machine is moved to the next image, and boots again.
    client
        .put(format!("{base}/api/v1/synonyms/boothost/TAG8"))
        .json(&serde_json::json!({"volume": v2.to_string()}))
        .send().await.unwrap();
    let second: serde_json::Value = client
        .post(format!("{base}/api/v1/synonyms/boothost/TAG8/claim"))
        .json(&serde_json::json!({})).send().await.unwrap()
        .json().await.unwrap();
    let on_new = second["volume"]["id"].as_str().unwrap().to_string();

    assert_ne!(on_old, on_new);
    let volumes: serde_json::Value = client
        .get(format!("{base}/api/v1/volumes"))
        .send().await.unwrap()
        .json().await.unwrap();
    let present: Vec<&str> = volumes["items"]
        .as_array().unwrap()
        .iter()
        .map(|v| v["id"].as_str().unwrap())
        .collect();

    assert!(
        !present.contains(&on_old.as_str()),
        "the clone of the image this machine no longer boots should be released"
    );
    assert!(present.contains(&on_new.as_str()));
    assert!(present.contains(&v1.to_string().as_str()), "goldens are never touched");
    assert!(present.contains(&v2.to_string().as_str()));
    server.abort();
}

/// A claim does not release a clone the machine is still booting on.
///
/// A node claims twice per boot: stormbootx to load the kernel, the initramfs
/// to find the root. The second claim is not a consumer replacing what it had,
/// it is the same consumer at the next stage — and the first clone is still
/// attached. Releasing it took an R230 into a boot loop: hot-added and
/// attached at 15:09:15, released at 15:09:49 with the controller connected.
///
/// One subsystem exposes every namespace, so a controller sees all of them and
/// NVMe cannot be asked "is this one in use". Age is the only signal there is.
#[tokio::test]
async fn a_freshly_claimed_clone_survives_the_next_claim() {
    let dir = TempDir::new().unwrap();
    let (state, v1, _v2) = setup(&dir).await;
    // The default grace already protects it; stated here so the test says what
    // it depends on rather than inheriting it.
    assert!(state.claim_grace >= std::time::Duration::from_secs(60));
    let (base, server) = start(state.clone()).await;
    let client = reqwest::Client::new();

    state
        .volume_manager
        .lock().await
        .seal_volume(stormblock::volume::VolumeId(v1), None)
        .await
        .unwrap();

    client
        .post(format!("{base}/api/v1/synonyms"))
        .json(&serde_json::json!({"namespace": "boothost", "name": "TAG7", "volume": v1.to_string()}))
        .send().await.unwrap();

    // Firmware claims, then the initramfs claims — the same boot, seconds apart.
    let mut ids = Vec::new();
    for _ in 0..2 {
        let body: serde_json::Value = client
            .post(format!("{base}/api/v1/synonyms/boothost/TAG7/claim"))
            .json(&serde_json::json!({})).send().await.unwrap()
            .json().await.unwrap();
        ids.push(body["volume"]["id"].as_str().unwrap().to_string());
    }

    let volumes: serde_json::Value = client
        .get(format!("{base}/api/v1/volumes"))
        .send().await.unwrap()
        .json().await.unwrap();
    let present: Vec<&str> = volumes["items"]
        .as_array().unwrap()
        .iter()
        .map(|v| v["id"].as_str().unwrap())
        .collect();

    assert!(
        present.contains(&ids[0].as_str()),
        "the clone firmware is still attached to must survive the initramfs claim"
    );
    assert!(present.contains(&ids[1].as_str()));
    server.abort();
}

// ------------------------------------------------------------------ #107
//
// Each machine boots from a sealed golden of its own, made from what it is
// assigned; every boot is a fresh clone of that; and the claim is the one
// verb that needs no credential, so it can do nothing else.

async fn boot_claim(client: &reqwest::Client, base: &str, tag: &str) -> serde_json::Value {
    let resp = client
        .post(format!("{base}/api/v1/synonyms/boothost/{tag}/claim"))
        .json(&serde_json::json!({}))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 201, "claim for {tag}");
    resp.json().await.unwrap()
}

async fn sealed(state: &Arc<AppState>, ids: &[uuid::Uuid]) {
    let mut vm = state.volume_manager.lock().await;
    for id in ids {
        vm.seal_volume(stormblock::volume::VolumeId(*id), None).await.unwrap();
    }
}

fn vid(v: &serde_json::Value) -> stormblock::volume::VolumeId {
    stormblock::volume::VolumeId(uuid::Uuid::parse_str(v.as_str().unwrap()).unwrap())
}

/// A machine boots from its own sealed golden — a clone of what it is
/// assigned, not the release itself — and every boot is a fresh clone of it.
#[tokio::test]
async fn a_machine_boots_a_fresh_clone_of_its_own_sealed_golden() {
    let dir = TempDir::new().unwrap();
    let (mut state, v1, _v2) = setup(&dir).await;
    Arc::get_mut(&mut state).unwrap().claim_grace = std::time::Duration::ZERO;
    let (base, server) = start(state.clone()).await;
    let client = reqwest::Client::new();
    sealed(&state, &[v1]).await;
    client
        .post(format!("{base}/api/v1/synonyms"))
        .json(&serde_json::json!({"namespace": "boothost", "name": "HOST1", "volume": v1.to_string()}))
        .send().await.unwrap();

    let first = boot_claim(&client, &base, "HOST1").await;
    let second = boot_claim(&client, &base, "HOST1").await;

    let golden = vid(&first["host_golden"]["volume"]);
    assert_eq!(first["host_golden"]["minted"], true);
    assert_eq!(second["host_golden"]["minted"], false, "the golden is kept across boots");
    assert_eq!(vid(&second["host_golden"]["volume"]), golden);
    assert_ne!(golden.0, v1, "a machine's golden is its own, not the release");
    assert_ne!(first["volume"]["id"], second["volume"]["id"], "every boot is a fresh clone");

    let vm = state.volume_manager.lock().await;
    assert!(vm.is_sealed(&golden), "the host's golden is sealed");
    assert_eq!(vm.parent(&golden), Some(stormblock::volume::VolumeId(v1)));
    let boot = vid(&second["volume"]["id"]);
    assert_eq!(vm.parent(&boot), Some(golden), "boot clones descend from the host's golden");
    assert!(!vm.is_sealed(&boot));
    assert!(
        vm.get_volume_handle(&vid(&first["volume"]["id"])).is_none(),
        "the previous boot's clone is released"
    );
    drop(vm);
    server.abort();
}

/// A tag seen for the first time takes the default image, and keeps it: the
/// default moving later does not move a machine that already has one.
#[tokio::test]
async fn a_new_machine_is_pinned_to_the_default_image() {
    let dir = TempDir::new().unwrap();
    let (mut state, v1, v2) = setup(&dir).await;
    Arc::get_mut(&mut state).unwrap().claim_grace = std::time::Duration::ZERO;
    let (base, server) = start(state.clone()).await;
    let client = reqwest::Client::new();
    sealed(&state, &[v1, v2]).await;

    // Nothing assigned and no default: nothing to boot.
    let resp = client
        .post(format!("{base}/api/v1/synonyms/boothost/NEW1/claim"))
        .json(&serde_json::json!({}))
        .send().await.unwrap();
    assert_eq!(resp.status(), 404);

    client
        .post(format!("{base}/api/v1/synonyms"))
        .json(&serde_json::json!({"namespace": "boothost", "name": "default", "volume": v1.to_string()}))
        .send().await.unwrap();
    let first = boot_claim(&client, &base, "NEW1").await;
    assert_eq!(vid(&first["claimed_from"]["release"]).0, v1);

    let pinned: serde_json::Value = client
        .get(format!("{base}/api/v1/synonyms/boothost/NEW1"))
        .send().await.unwrap().json().await.unwrap();
    assert_eq!(pinned["volume"]["id"], v1.to_string(), "the new machine is pinned to the default's image");

    // The default moves on; this machine does not.
    client
        .put(format!("{base}/api/v1/synonyms/boothost/default"))
        .json(&serde_json::json!({"volume": v2.to_string()}))
        .send().await.unwrap();
    let again = boot_claim(&client, &base, "NEW1").await;
    assert_eq!(vid(&again["claimed_from"]["release"]).0, v1);
    assert_eq!(again["host_golden"]["minted"], false);
    server.abort();
}

/// Re-imaging a machine makes it a new golden, and the old one goes once the
/// clone that descended from it has been released.
#[tokio::test]
async fn re_imaging_makes_a_new_golden_and_collects_the_old_one() {
    let dir = TempDir::new().unwrap();
    let (mut state, v1, v2) = setup(&dir).await;
    Arc::get_mut(&mut state).unwrap().claim_grace = std::time::Duration::ZERO;
    let (base, server) = start(state.clone()).await;
    let client = reqwest::Client::new();
    sealed(&state, &[v1, v2]).await;
    client
        .post(format!("{base}/api/v1/synonyms"))
        .json(&serde_json::json!({"namespace": "boothost", "name": "HOST2", "volume": v1.to_string()}))
        .send().await.unwrap();
    let before = boot_claim(&client, &base, "HOST2").await;
    let old_golden = vid(&before["host_golden"]["volume"]);

    client
        .put(format!("{base}/api/v1/synonyms/boothost/HOST2"))
        .json(&serde_json::json!({"volume": v2.to_string()}))
        .send().await.unwrap();
    let after = boot_claim(&client, &base, "HOST2").await;
    let new_golden = vid(&after["host_golden"]["volume"]);

    assert_eq!(after["host_golden"]["minted"], true);
    assert_ne!(new_golden, old_golden);
    let collected: Vec<&str> = after["host_golden"]["collected"]
        .as_array().unwrap().iter().map(|v| v.as_str().unwrap()).collect();
    assert_eq!(collected, vec![old_golden.0.to_string().as_str()]);
    let vm = state.volume_manager.lock().await;
    assert!(vm.get_volume_handle(&old_golden).is_none(), "the old golden is gone");
    assert_eq!(vm.parent(&new_golden), Some(stormblock::volume::VolumeId(v2)));
    for release in [v1, v2] {
        assert!(
            vm.get_volume_handle(&stormblock::volume::VolumeId(release)).is_some(),
            "a release is never touched by this path"
        );
    }
    drop(vm);
    server.abort();
}

/// The open claim takes no options: whatever the body says, it names nothing,
/// clones nothing unsealed, and grows nothing.
#[tokio::test]
async fn a_boot_claim_ignores_what_the_body_asks_for() {
    let dir = TempDir::new().unwrap();
    let (state, v1, v2) = setup(&dir).await;
    let (base, server) = start(state.clone()).await;
    let client = reqwest::Client::new();
    sealed(&state, &[v1]).await;
    client
        .post(format!("{base}/api/v1/synonyms"))
        .json(&serde_json::json!({"namespace": "boothost", "name": "HOST3", "volume": v1.to_string()}))
        .send().await.unwrap();

    let resp = client
        .post(format!("{base}/api/v1/synonyms/boothost/HOST3/claim"))
        .json(&serde_json::json!({
            "namespace": "images", "name": "hijack", "size": "1G", "unsealed_ok": true
        }))
        .send().await.unwrap();
    assert_eq!(resp.status(), 201);
    let body: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(body["volume"]["name"], "boothost-HOST3");
    assert_eq!(body["volume"]["size_bytes"], 8 * 1024 * 1024, "not grown");
    let named = client
        .get(format!("{base}/api/v1/synonyms/images/hijack"))
        .send().await.unwrap();
    assert_eq!(named.status(), 404, "the open claim binds no names");

    // An unsealed assignment is refused, whatever the body says.
    client
        .post(format!("{base}/api/v1/synonyms"))
        .json(&serde_json::json!({"namespace": "boothost", "name": "HOST4", "volume": v2.to_string()}))
        .send().await.unwrap();
    let resp = client
        .post(format!("{base}/api/v1/synonyms/boothost/HOST4/claim"))
        .json(&serde_json::json!({"unsealed_ok": true}))
        .send().await.unwrap();
    assert_eq!(resp.status(), 409);
    server.abort();
}

/// With a token in force, the boot claim is the only thing that answers
/// without one — the re-point that decides what the machine boots does not.
#[tokio::test]
async fn with_a_token_only_the_boot_claim_is_open() {
    let dir = TempDir::new().unwrap();
    let (state, v1, v2) = setup(&dir).await;
    sealed(&state, &[v1, v2]).await;
    let (base, server) = start(state.clone()).await;
    let client = reqwest::Client::new();
    client
        .post(format!("{base}/api/v1/synonyms"))
        .json(&serde_json::json!({"namespace": "boothost", "name": "HOST5", "volume": v1.to_string()}))
        .send().await.unwrap();
    state.set_auth(stormblock::serve::api::AuthConfig { api_token: Some("tok".into()), admin_token: None, audit_only: false });

    boot_claim(&client, &base, "HOST5").await;
    for req in [
        client.get(format!("{base}/api/v1/volumes")),
        client.get(format!("{base}/api/v1/synonyms/boothost/HOST5")),
        client.put(format!("{base}/api/v1/synonyms/boothost/HOST5")).json(&serde_json::json!({"volume": v2.to_string()})),
        client.post(format!("{base}/api/v1/synonyms/boothost/HOST5/rollback")),
        client.post(format!("{base}/api/v1/synonyms/hostgolden/HOST5/claim")).json(&serde_json::json!({})),
    ] {
        let r = req.send().await.unwrap();
        assert_eq!(r.status(), 401, "{}", r.url());
    }
    let ok = client
        .put(format!("{base}/api/v1/synonyms/boothost/HOST5"))
        .bearer_auth("tok")
        .json(&serde_json::json!({"volume": v2.to_string()}))
        .send().await.unwrap();
    assert_eq!(ok.status(), 200, "the token can re-image a machine");
    server.abort();
}

// A machine is known by its DNS name; its serial and MACs are aliases of the
// same host, and a rename keeps everything it had (#199).

/// A claim by an alias is a claim of the host it belongs to.
#[tokio::test]
async fn a_host_boots_by_its_name_or_any_alias() {
    let dir = TempDir::new().unwrap();
    let (mut state, v1, _v2) = setup(&dir).await;
    Arc::get_mut(&mut state).unwrap().claim_grace = std::time::Duration::ZERO;
    let (base, server) = start(state.clone()).await;
    let client = reqwest::Client::new();
    sealed(&state, &[v1]).await;
    client
        .post(format!("{base}/api/v1/synonyms"))
        .json(&serde_json::json!({"namespace": "boothost", "name": "stormblock1", "volume": v1.to_string()}))
        .send().await.unwrap();
    let set = client
        .put(format!("{base}/api/v1/boothost/stormblock1"))
        .json(&serde_json::json!({"aliases": ["C2NR0Q2", "AA-BB-CC-DD-EE-FF"]}))
        .send().await.unwrap();
    assert_eq!(set.status(), 200);
    let set: serde_json::Value = set.json().await.unwrap();
    assert_eq!(set["aliases"], serde_json::json!(["C2NR0Q2", "aa:bb:cc:dd:ee:ff"]));

    let by_serial = boot_claim(&client, &base, "C2NR0Q2").await;
    assert_eq!(by_serial["host"]["name"], "stormblock1");
    assert_eq!(by_serial["host"]["claimed_as"], "C2NR0Q2");
    assert_eq!(by_serial["volume"]["name"], "boothost-stormblock1");
    assert_eq!(by_serial["claimed_from"]["synonym"], "boothost/stormblock1");

    let by_mac = boot_claim(&client, &base, "aa:bb:cc:dd:ee:ff").await;
    let by_name = boot_claim(&client, &base, "stormblock1").await;
    for c in [&by_mac, &by_name] {
        assert_eq!(c["host"]["name"], "stormblock1");
        assert_eq!(c["host_golden"]["minted"], false, "one host, one golden");
        assert_eq!(c["host_golden"]["volume"], by_serial["host_golden"]["volume"]);
    }

    // No second host appeared, and the assignment answers to the alias too.
    let hosts: serde_json::Value = client
        .get(format!("{base}/api/v1/boothost"))
        .send().await.unwrap().json().await.unwrap();
    assert_eq!(hosts["count"], 1);
    assert_eq!(hosts["items"][0]["name"], "stormblock1");
    assert_eq!(hosts["items"][0]["assignment"]["volume"]["id"], v1.to_string());
    let one: serde_json::Value = client
        .get(format!("{base}/api/v1/boothost/c2nr0q2"))
        .send().await.unwrap().json().await.unwrap();
    assert_eq!((one["name"].as_str(), one["resolved_from"].as_str()), (Some("stormblock1"), Some("c2nr0q2")));
    let resolved: serde_json::Value = client
        .get(format!("{base}/api/v1/synonyms/boothost/C2NR0Q2"))
        .send().await.unwrap().json().await.unwrap();
    assert_eq!(resolved["name"], "stormblock1");
    let unknown = client.get(format!("{base}/api/v1/boothost/nobody")).send().await.unwrap();
    assert_eq!(unknown.status(), 404);
    server.abort();
}

/// Renaming a machine from its serial to its DNS name keeps its assignment
/// history and its golden, and its old-named clones and goldens are still
/// collected.
#[tokio::test]
async fn a_rename_keeps_the_boot_history_and_the_clones() {
    let dir = TempDir::new().unwrap();
    let (mut state, v1, v2) = setup(&dir).await;
    Arc::get_mut(&mut state).unwrap().claim_grace = std::time::Duration::ZERO;
    let (base, server) = start(state.clone()).await;
    let client = reqwest::Client::new();
    sealed(&state, &[v1, v2]).await;
    client
        .post(format!("{base}/api/v1/synonyms"))
        .json(&serde_json::json!({"namespace": "boothost", "name": "C2NR0Q2", "volume": v1.to_string()}))
        .send().await.unwrap();
    let before = boot_claim(&client, &base, "C2NR0Q2").await;
    assert_eq!(before["volume"]["name"], "boothost-C2NR0Q2");
    let old_clone = before["volume"]["id"].as_str().unwrap().to_string();
    let old_golden = vid(&before["host_golden"]["volume"]);

    let renamed = client
        .post(format!("{base}/api/v1/boothost/C2NR0Q2/rename"))
        .json(&serde_json::json!({"to": "stormblock1"}))
        .send().await.unwrap();
    assert_eq!(renamed.status(), 200);
    let renamed: serde_json::Value = renamed.json().await.unwrap();
    assert_eq!(renamed["name"], "stormblock1");
    assert_eq!(renamed["aliases"], serde_json::json!(["C2NR0Q2"]));
    assert_eq!(renamed["former_names"], serde_json::json!(["C2NR0Q2"]));
    assert_eq!(renamed["assignment"]["version"], 1);
    assert_eq!(vid(&renamed["host_golden"]["volume"]["id"]), old_golden);

    // An agent still claiming by serial boots the same host, keeps its golden,
    // and the clone made under the old name is released.
    let after = boot_claim(&client, &base, "C2NR0Q2").await;
    assert_eq!(after["host"]["name"], "stormblock1");
    assert_eq!(after["volume"]["name"], "boothost-stormblock1");
    assert_eq!(after["host_golden"]["minted"], false);
    assert_eq!(vid(&after["host_golden"]["volume"]), old_golden);
    assert_eq!(after["released"], serde_json::json!([old_clone]));

    // Re-imaged under its new name: a new golden, and the one made under the
    // old name is collected.
    client
        .put(format!("{base}/api/v1/synonyms/boothost/stormblock1"))
        .json(&serde_json::json!({"volume": v2.to_string()}))
        .send().await.unwrap();
    let reimaged = boot_claim(&client, &base, "stormblock1").await;
    assert_eq!(reimaged["host_golden"]["minted"], true);
    assert_eq!(reimaged["host_golden"]["collected"], serde_json::json!([old_golden.0.to_string()]));
    let history: serde_json::Value = client
        .get(format!("{base}/api/v1/synonyms/boothost/stormblock1"))
        .send().await.unwrap().json().await.unwrap();
    assert_eq!(history["version"], 2, "the assignment's history came with the rename");
    assert_eq!(history["history"][0]["target"]["id"], v1.to_string());
    server.abort();
}

/// Two machines never share an alias, and the refusal names both.
#[tokio::test]
async fn two_hosts_may_not_share_an_alias() {
    let dir = TempDir::new().unwrap();
    let (state, v1, _v2) = setup(&dir).await;
    let (base, server) = start(state.clone()).await;
    let client = reqwest::Client::new();
    sealed(&state, &[v1]).await;
    for name in ["mc1", "mc2"] {
        client
            .post(format!("{base}/api/v1/synonyms"))
            .json(&serde_json::json!({"namespace": "boothost", "name": name, "volume": v1.to_string()}))
            .send().await.unwrap();
    }
    let ok = client
        .put(format!("{base}/api/v1/boothost/mc1"))
        .json(&serde_json::json!({"aliases": ["CHASSIS9"]}))
        .send().await.unwrap();
    assert_eq!(ok.status(), 200);

    let clash = client
        .put(format!("{base}/api/v1/boothost/mc2"))
        .json(&serde_json::json!({"aliases": ["chassis9"]}))
        .send().await.unwrap();
    assert_eq!(clash.status(), 409);
    let why = clash.text().await.unwrap();
    assert!(why.contains("mc1") && why.contains("mc2"), "{why}");

    let onto = client
        .post(format!("{base}/api/v1/boothost/mc2/rename"))
        .json(&serde_json::json!({"to": "CHASSIS9"}))
        .send().await.unwrap();
    assert_eq!(onto.status(), 409);
    let why = onto.text().await.unwrap();
    assert!(why.contains("mc1") && why.contains("mc2"), "{why}");

    // A claim by the shared serial boots the one host it names, not a new one.
    let claim: serde_json::Value = client
        .post(format!("{base}/api/v1/synonyms/boothost/CHASSIS9/claim"))
        .json(&serde_json::json!({}))
        .send().await.unwrap().json().await.unwrap();
    assert_eq!(claim["host"]["name"], "mc1");
    server.abort();
}

// ------------------------------------------------------------------ #200
//
// Universal boot: one ISO, no tag. A machine claims `boothost/default` with
// its first NIC's MAC and gets a copy-on-write clone of the default release
// of its own, keyed by that MAC until it is named.

async fn default_claim(client: &reqwest::Client, base: &str, mac: &str) -> serde_json::Value {
    let resp = client
        .post(format!("{base}/api/v1/synonyms/boothost/default/claim"))
        // What stormbootx knows and sends; the serial is ignored — seven
        // MicroCloud blades share one.
        .json(&serde_json::json!({"mac": mac, "serial": "S11075924402016"}))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 201, "default claim for {mac}");
    resp.json().await.unwrap()
}

/// Two machines with one SMBIOS serial and no tag boot the one ISO: each gets
/// its own golden (different volumes, one base), and after naming each claims
/// by its name — or still by the default and its MAC — and gets that same
/// golden back.
#[tokio::test]
async fn two_untagged_machines_booting_the_default_each_get_their_own_clone() {
    let dir = TempDir::new().unwrap();
    let (mut state, v1, _v2) = setup(&dir).await;
    Arc::get_mut(&mut state).unwrap().claim_grace = std::time::Duration::ZERO;
    let (base, server) = start(state.clone()).await;
    let client = reqwest::Client::new();
    sealed(&state, &[v1]).await;
    client
        .post(format!("{base}/api/v1/synonyms"))
        .json(&serde_json::json!({"namespace": "boothost", "name": "default", "volume": v1.to_string()}))
        .send().await.unwrap();

    let a = default_claim(&client, &base, "0C:C4:7A:00:00:01").await;
    let b = default_claim(&client, &base, "0c-c4-7a-00-00-02").await;
    assert_eq!(a["host"]["name"], "mac-0cc47a000001");
    assert_eq!(b["host"]["name"], "mac-0cc47a000002");
    for (c, mac) in [(&a, "0c:c4:7a:00:00:01"), (&b, "0c:c4:7a:00:00:02")] {
        assert_eq!(c["host"]["provisional"], true);
        assert_eq!(c["host"]["new"], true);
        assert_eq!(c["host"]["mac"], mac);
        assert_eq!(c["host"]["aliases"], serde_json::json!([mac]));
        assert_eq!(c["host_golden"]["minted"], true);
        assert_eq!(vid(&c["claimed_from"]["release"]).0, v1);
    }
    let (ga, gb) = (vid(&a["host_golden"]["volume"]), vid(&b["host_golden"]["volume"]));
    assert_ne!(ga, gb, "two machines, two clones");
    assert_ne!(a["volume"]["id"], b["volume"]["id"]);
    assert_ne!(a["volume"]["name"], b["volume"]["name"]);
    {
        let vm = state.volume_manager.lock().await;
        for g in [ga, gb] {
            assert_eq!(vm.parent(&g), Some(stormblock::volume::VolumeId(v1)), "a CoW clone of the default");
            assert!(vm.is_sealed(&g));
        }
        // Machine B's claim did not take machine A's boot clone away.
        assert!(vm.get_volume_handle(&vid(&a["volume"]["id"])).is_some());
        assert_eq!(vm.parent(&vid(&a["volume"]["id"])), Some(ga));
    }

    // The same MAC again: the same machine, the same golden.
    let a2 = default_claim(&client, &base, "0c:c4:7a:00:00:01").await;
    assert_eq!((a2["host"]["name"].as_str(), a2["host"]["new"].as_bool()), (Some("mac-0cc47a000001"), Some(false)));
    assert_eq!(a2["host_golden"]["minted"], false);
    assert_eq!(vid(&a2["host_golden"]["volume"]), ga);

    // Both are waiting for a name.
    let unnamed: serde_json::Value = client
        .get(format!("{base}/api/v1/boothost?unnamed=1"))
        .send().await.unwrap().json().await.unwrap();
    assert_eq!(unnamed["count"], 2);

    // Named. The golden is neither copied nor made again.
    for (from, to) in [("mac-0cc47a000001", "server1"), ("mac-0cc47a000002", "server2")] {
        let r = client
            .post(format!("{base}/api/v1/boothost/{from}/rename"))
            .json(&serde_json::json!({"to": to}))
            .send().await.unwrap();
        assert_eq!(r.status(), 200);
    }
    let s1 = boot_claim(&client, &base, "server1").await;
    let s2 = boot_claim(&client, &base, "server2").await;
    let again = default_claim(&client, &base, "0c:c4:7a:00:00:02").await;
    assert_eq!((s1["host"]["provisional"].as_bool(), s1["host_golden"]["minted"].as_bool()), (Some(false), Some(false)));
    assert_eq!(vid(&s1["host_golden"]["volume"]), ga);
    assert_eq!(vid(&s2["host_golden"]["volume"]), gb);
    assert_eq!(again["host"]["name"], "server2", "the MAC is an alias of the named machine");
    assert_eq!(vid(&again["host_golden"]["volume"]), gb);
    assert_eq!(again["host_golden"]["minted"], false);

    let unnamed: serde_json::Value = client
        .get(format!("{base}/api/v1/boothost?unnamed=true"))
        .send().await.unwrap().json().await.unwrap();
    assert_eq!(unnamed["count"], 0);
    let all: serde_json::Value = client
        .get(format!("{base}/api/v1/boothost"))
        .send().await.unwrap().json().await.unwrap();
    assert_eq!(all["count"], 2, "no third host appeared");
    server.abort();
}

async fn named_claim(client: &reqwest::Client, base: &str, name: &str, body: serde_json::Value) -> serde_json::Value {
    let resp = client
        .post(format!("{base}/api/v1/synonyms/boothost/{name}/claim"))
        .json(&body)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 201, "claim of {name}");
    resp.json().await.unwrap()
}

/// #204 (stormbootx#23: a name from DNS). A machine that booted the default
/// as `mac-…` and now claims `boothost/server3` with that MAC is the same
/// machine: renamed, its golden (lineage) kept, its old name still finding
/// it. A machine claiming an unknown name with an unknown MAC is new, pinned
/// to the default, with the MAC as its alias. A named machine claimed by a
/// second DNS name keeps its own and gains an alias. A shared serial, or one
/// that only names an assignment, finds nobody.
#[tokio::test]
async fn a_named_claim_with_a_known_mac_reaches_that_host() {
    let dir = TempDir::new().unwrap();
    let (mut state, v1, _v2) = setup(&dir).await;
    Arc::get_mut(&mut state).unwrap().claim_grace = std::time::Duration::ZERO;
    let (base, server) = start(state.clone()).await;
    let client = reqwest::Client::new();
    sealed(&state, &[v1]).await;
    client
        .post(format!("{base}/api/v1/synonyms"))
        .json(&serde_json::json!({"namespace": "boothost", "name": "default", "volume": v1.to_string()}))
        .send().await.unwrap();

    // First boot with no name: the provisional host.
    let first = default_claim(&client, &base, "aa:bb:cc:dd:ee:01").await;
    assert_eq!(first["host"]["name"], "mac-aabbccddee01");
    let golden = vid(&first["host_golden"]["volume"]);

    // DNS gives it a name: the same machine, renamed.
    let named = named_claim(&client, &base, "server3", serde_json::json!({"mac": "AA:BB:CC:DD:EE:01", "serial": "S11075924402016"})).await;
    assert_eq!(named["host"]["name"], "server3");
    assert_eq!(named["host"]["resolved"]["renamed_from"], "mac-aabbccddee01");
    assert_eq!(named["host"]["resolved"]["by"], "mac");
    assert_eq!(named["host_golden"]["minted"], false, "the same golden: nothing made again");
    assert_eq!(vid(&named["host_golden"]["volume"]), golden);
    {
        let vm = state.volume_manager.lock().await;
        assert_eq!(vm.parent(&vid(&named["volume"]["id"])), Some(golden), "the same lineage");
    }
    // Its old name and its MAC still find it.
    let by_old = boot_claim(&client, &base, "mac-aabbccddee01").await;
    assert_eq!(by_old["host"]["name"], "server3");
    let by_default = default_claim(&client, &base, "aa:bb:cc:dd:ee:01").await;
    assert_eq!(by_default["host"]["name"], "server3");
    assert_eq!(vid(&by_default["host_golden"]["volume"]), golden);

    // A second DNS name for that named machine: its name stays, an alias added.
    let second = named_claim(&client, &base, "blade3", serde_json::json!({"mac": "aa:bb:cc:dd:ee:01"})).await;
    assert_eq!(second["host"]["name"], "server3");
    assert_eq!(second["host"]["resolved"]["alias_added"], "blade3");
    assert_eq!(vid(&second["host_golden"]["volume"]), golden);

    // A machine nobody has seen: new, from the default, its MAC its alias.
    let new = named_claim(&client, &base, "server4", serde_json::json!({"mac": "aa:bb:cc:dd:ee:04", "serial": "S11075924402016"})).await;
    assert_eq!(new["host"]["name"], "server4");
    assert_eq!(new["host"]["resolved"], "new");
    assert_eq!(new["host"]["new"], false);
    assert_eq!(new["host_golden"]["minted"], true);
    assert_eq!(new["host"]["aliases"], serde_json::json!(["aa:bb:cc:dd:ee:04"]));
    assert_ne!(vid(&new["host_golden"]["volume"]), golden);
    let again = default_claim(&client, &base, "aa:bb:cc:dd:ee:04").await;
    assert_eq!(again["host"]["name"], "server4", "its MAC finds it by default too");

    // The chassis serial both sent belongs to nobody: server5 is new, not server3.
    let s5 = named_claim(&client, &base, "server5", serde_json::json!({"serial": "S11075924402016"})).await;
    assert_eq!(s5["host"]["name"], "server5");
    assert_eq!(s5["host"]["resolved"], "new");

    let all: serde_json::Value = client
        .get(format!("{base}/api/v1/boothost"))
        .send().await.unwrap().json().await.unwrap();
    assert_eq!(all["count"], 3, "server3, server4, server5: no host made twice");
    server.abort();
}

/// Tag `default` is one boot clone for every machine: a claim of it without a
/// MAC, or with something that is not one, is refused and makes nothing.
#[tokio::test]
async fn a_default_claim_without_a_mac_is_refused() {
    let dir = TempDir::new().unwrap();
    let (state, v1, _v2) = setup(&dir).await;
    let (base, server) = start(state.clone()).await;
    let client = reqwest::Client::new();
    sealed(&state, &[v1]).await;
    client
        .post(format!("{base}/api/v1/synonyms"))
        .json(&serde_json::json!({"namespace": "boothost", "name": "default", "volume": v1.to_string()}))
        .send().await.unwrap();
    let before = state.volume_manager.lock().await.list_volumes().await.len();

    for body in [serde_json::json!({}), serde_json::json!({"mac": "C2NR0Q2"}), serde_json::json!({"mac": "00:00:00:00:00:00"})] {
        let r = client
            .post(format!("{base}/api/v1/synonyms/boothost/default/claim"))
            .json(&body)
            .send().await.unwrap();
        assert_eq!(r.status(), 400, "{body}");
    }
    assert_eq!(state.volume_manager.lock().await.list_volumes().await.len(), before, "nothing was cloned");
    assert!(state.synonyms.read().await.get("hostgolden", "default").is_none());

    // The MAC may come as a query parameter instead.
    let r = client
        .post(format!("{base}/api/v1/synonyms/boothost/default/claim?mac=0cc47a0000aa"))
        .send().await.unwrap();
    assert_eq!(r.status(), 201);
    let r: serde_json::Value = r.json().await.unwrap();
    assert_eq!(r["host"]["name"], "mac-0cc47a0000aa");
    server.abort();
}

// Boot intent (#148, stormbootx#11): what a machine's boot agent does before
// it claims. Read open under the host's name or any alias (a MAC's 12 hex
// digits for a machine that booted the default); set with the admin token;
// `install` is one-shot, back to `local` when the node reports its install
// done for the clone it was claimed under.

async fn intent(client: &reqwest::Client, base: &str, name: &str) -> (u16, serde_json::Value) {
    let r = client
        .get(format!("{base}/api/v1/synonyms/boothost/{name}/intent"))
        .send()
        .await
        .unwrap();
    let status = r.status().as_u16();
    (status, r.json().await.unwrap_or(serde_json::Value::Null))
}

#[tokio::test]
async fn a_boot_intent_is_read_open_set_by_the_admin_and_install_is_one_shot() {
    let dir = TempDir::new().unwrap();
    let (mut state, v1, _v2) = setup(&dir).await;
    Arc::get_mut(&mut state).unwrap().claim_grace = std::time::Duration::ZERO;
    let (base, server) = start(state.clone()).await;
    let client = reqwest::Client::new();
    sealed(&state, &[v1]).await;
    client
        .post(format!("{base}/api/v1/synonyms"))
        .json(&serde_json::json!({"namespace": "boothost", "name": "default", "volume": v1.to_string()}))
        .send().await.unwrap();
    state.set_auth(stormblock::serve::api::AuthConfig {
        api_token: Some("tok".into()),
        admin_token: Some("adm".into()),
        audit_only: false,
    });

    // A MAC nobody has seen: 404, which firmware reads as auto.
    assert_eq!(intent(&client, &base, "ac1f6b8aa79c").await.0, 404);
    let first = default_claim(&client, &base, "AC:1F:6B:8A:A7:9C").await;
    assert_eq!(first["intent"], "auto", "the claim says what the intent is");

    // Open, under the MAC as firmware spells it; never set is auto.
    let (status, v) = intent(&client, &base, "ac1f6b8aa79c").await;
    assert_eq!((status, v["intent"].as_str(), v["host"].as_str()), (200, Some("auto"), Some("mac-ac1f6b8aa79c")));

    // Setting it: not without a token, not with the api token, with the admin's.
    let put = |tok: Option<&'static str>, body: serde_json::Value| {
        let mut r = client.put(format!("{base}/api/v1/synonyms/boothost/mac-ac1f6b8aa79c/intent")).json(&body);
        if let Some(t) = tok {
            r = r.bearer_auth(t);
        }
        r.send()
    };
    assert_eq!(put(None, serde_json::json!({"intent": "install"})).await.unwrap().status(), 401);
    assert_eq!(put(Some("tok"), serde_json::json!({"intent": "install"})).await.unwrap().status(), 401);
    assert_eq!(put(Some("adm"), serde_json::json!({"intent": "reinstall"})).await.unwrap().status(), 400);
    let r = put(Some("adm"), serde_json::json!({"intent": "Install"})).await.unwrap();
    assert_eq!(r.status(), 200);
    assert_eq!(r.json::<serde_json::Value>().await.unwrap()["intent"], "install");

    // Renamed, the MAC still reaches it, and so does the new name.
    let r = client
        .post(format!("{base}/api/v1/boothost/mac-ac1f6b8aa79c/rename"))
        .bearer_auth("tok")
        .json(&serde_json::json!({"to": "server1"}))
        .send().await.unwrap();
    assert_eq!(r.status(), 200);
    assert_eq!(intent(&client, &base, "ac1f6b8aa79c").await.1["intent"], "install");
    assert_eq!(intent(&client, &base, "server1").await.1["host"], "server1");

    // Firmware claims, then the initramfs: both are told install, and the
    // later clone is the install.
    let fw = default_claim(&client, &base, "ac1f6b8aa79c").await;
    let initramfs = boot_claim(&client, &base, "server1").await;
    assert_eq!((fw["intent"].as_str(), initramfs["intent"].as_str()), (Some("install"), Some("install")));
    let installed = |vol: &serde_json::Value| {
        client
            .post(format!("{base}/api/v1/synonyms/boothost/ac1f6b8aa79c/installed"))
            .json(&serde_json::json!({"volume": vol}))
            .send()
    };
    // A report for another clone is refused and changes nothing.
    assert_eq!(installed(&fw["volume"]["id"]).await.unwrap().status(), 409);
    assert_eq!(installed(&first["volume"]["id"]).await.unwrap().status(), 409);
    assert_eq!(intent(&client, &base, "server1").await.1["intent"], "install");
    // #574: an install that cannot finish says so: a final state, with the
    // node's reason, and the intent stays install for the next power cycle.
    let failed = |vol: &serde_json::Value| {
        client
            .post(format!("{base}/api/v1/synonyms/boothost/server1/installed"))
            .json(&serde_json::json!({"volume": vol, "stage": "failed", "reason": "1 extent(s) did not move onto /dev/sda"}))
            .send()
    };
    assert_eq!(failed(&fw["volume"]["id"]).await.unwrap().status(), 409, "not the install's clone");
    let r = failed(&initramfs["volume"]["id"]).await.unwrap();
    assert_eq!(r.status(), 200);
    let v: serde_json::Value = r.json().await.unwrap();
    assert_eq!((v["intent"].as_str(), v["install"]["state"].as_str()), (Some("install"), Some("failed")), "{v}");
    assert_eq!(v["install"]["reason"], "1 extent(s) did not move onto /dev/sda");
    assert_eq!(intent(&client, &base, "server1").await.1["install"]["state"], "failed");
    // The right one, with no token: back to local.
    let r = installed(&initramfs["volume"]["id"]).await.unwrap();
    assert_eq!(r.status(), 200);
    let v: serde_json::Value = r.json().await.unwrap();
    assert_eq!((v["intent"].as_str(), v["reset"].as_bool()), (Some("local"), Some(true)));
    // Laid, not proven (#220): a report with no stage is an older successor's.
    assert_eq!(v["install"]["state"], "laid", "{v}");
    assert_eq!(v["install"]["clone"], initramfs["volume"]["id"], "{v}");
    assert_eq!(intent(&client, &base, "ac1f6b8aa79c").await.1["intent"], "local");
    // Reported again (a restart): harmless.
    let v: serde_json::Value = installed(&initramfs["volume"]["id"]).await.unwrap().json().await.unwrap();
    assert_eq!((v["intent"].as_str(), v["reset"].as_bool()), (Some("local"), Some(false)));

    // The first boot off the disk proves it (#220): open, like the rest.
    let booted = |vol: &serde_json::Value, stage: &str| {
        client
            .post(format!("{base}/api/v1/synonyms/boothost/server1/installed"))
            .json(&serde_json::json!({"volume": vol, "stage": stage}))
            .send()
    };
    assert_eq!(booted(&fw["volume"]["id"], "booted").await.unwrap().status(), 409, "not the clone it was laid from");
    assert_eq!(booted(&initramfs["volume"]["id"], "rebooted").await.unwrap().status(), 400);
    let r = booted(&initramfs["volume"]["id"], "booted").await.unwrap();
    assert_eq!(r.status(), 200);
    let v: serde_json::Value = r.json().await.unwrap();
    assert_eq!((v["intent"].as_str(), v["install"]["state"].as_str()), (Some("local"), Some("booted")), "{v}");
    assert!(v["install"]["booted_at"].as_u64().is_some());
    assert_eq!(intent(&client, &base, "server1").await.1["install"]["state"], "booted");

    // The host view shows it; other namespaces have no intent.
    let h: serde_json::Value = client
        .get(format!("{base}/api/v1/boothost/server1"))
        .bearer_auth("tok")
        .send().await.unwrap().json().await.unwrap();
    assert_eq!(h["intent"], "local");
    assert_eq!(h["install"]["state"], "booted");

    // #754 (stormbootx#262): `fresh`, set by the admin, is served as itself
    // to the boot agent (which wipes on it); the claim tells the installer
    // `install` with `fresh: true`; laid, it goes back to local, so a reboot
    // never wipes twice.
    let r = put(Some("adm"), serde_json::json!({"intent": "fresh"})).await.unwrap();
    assert_eq!(r.status(), 200);
    assert_eq!(r.json::<serde_json::Value>().await.unwrap()["intent"], "fresh");
    let v = intent(&client, &base, "ac1f6b8aa79c").await.1;
    assert_eq!(v["intent"], "fresh", "{v}");
    assert!(v.get("install").is_none(), "a new request starts over: {v}");
    let fresh = boot_claim(&client, &base, "server1").await;
    assert_eq!((fresh["intent"].as_str(), fresh["fresh"].as_bool()), (Some("install"), Some(true)), "{fresh}");
    let r = installed(&fresh["volume"]["id"]).await.unwrap();
    assert_eq!(r.status(), 200);
    let v: serde_json::Value = r.json().await.unwrap();
    assert_eq!((v["intent"].as_str(), v["reset"].as_bool(), v["install"]["state"].as_str()), (Some("local"), Some(true), Some("laid")), "{v}");
    let again = boot_claim(&client, &base, "server1").await;
    assert_eq!((again["intent"].as_str(), again["fresh"].as_bool()), (Some("local"), Some(false)), "{again}");
    assert_eq!(intent(&client, &base, "nobody").await.0, 404);
    let r = client.get(format!("{base}/api/v1/synonyms/images/server1/intent")).bearer_auth("tok").send().await.unwrap();
    assert_eq!(r.status(), 404);
    server.abort();
}

// ------------------------------------------------------------------ #216
//
// Boot-chain attestation for stormcert: the claim the engine last served a
// machine, checked link by link, and the machine's TPM mark beside it.

#[tokio::test]
async fn an_attestation_states_the_boot_chain_the_engine_served() {
    let dir = TempDir::new().unwrap();
    let (mut state, v1, _v2) = setup(&dir).await;
    Arc::get_mut(&mut state).unwrap().claim_grace = std::time::Duration::ZERO;
    let (base, server) = start(state.clone()).await;
    let client = reqwest::Client::new();
    sealed(&state, &[v1]).await;
    client
        .post(format!("{base}/api/v1/synonyms"))
        .json(&serde_json::json!({"namespace": "boothost", "name": "server1", "volume": v1.to_string(), "label": "11.90"}))
        .send().await.unwrap();
    let r = client
        .post(format!("{base}/api/v1/releases"))
        .json(&serde_json::json!({"version": "11.90", "volume": v1.to_string(), "digest": "sha256:abc"}))
        .send().await.unwrap();
    assert!(r.status().is_success(), "publish: {}", r.status());
    let r = client
        .put(format!("{base}/api/v1/boothost/server1"))
        .json(&serde_json::json!({"aliases": ["C2NR0Q2"]}))
        .send().await.unwrap();
    assert_eq!(r.status(), 200);
    let attest = |name: &'static str| {
        let c = client.clone();
        let b = base.clone();
        async move {
            let r = c.get(format!("{b}/api/v1/boothost/{name}/attestation")).send().await.unwrap();
            (r.status().as_u16(), r.json::<serde_json::Value>().await.unwrap_or_default())
        }
    };

    // Known, never claimed: unset mark, nothing to attest.
    let (s, v) = attest("server1").await;
    assert_eq!((s, v["claimed"].as_bool(), v["tpm"].as_str(), v["requires"].as_str()), (200, Some(false), Some("unset"), Some("boot_chain")));

    boot_claim(&client, &base, "C2NR0Q2").await;
    let claim = boot_claim(&client, &base, "server1").await;
    let (s, v) = attest("server1").await;
    assert_eq!(s, 200);
    assert_eq!(v["chain"], "intact", "{v}");
    assert_eq!(v["clone"]["id"], claim["volume"]["id"], "the latest claim");
    assert_eq!(v["clone"]["claimed_as"], "server1");
    assert_eq!(v["host_golden"]["id"], claim["host_golden"]["volume"]);
    assert_eq!(v["host_golden"]["sealed"], true);
    assert_eq!(v["golden"]["id"], v1.to_string());
    assert_eq!(v["golden"]["sealed"], true);
    assert_eq!(v["golden"]["synonym"], "boothost/server1");
    assert_eq!(v["golden"]["label"], "11.90");
    assert_eq!(v["golden"]["assigned_now"], true);
    assert_eq!(v["golden"]["digest"], "sha256:abc");
    assert_eq!(v["golden"]["release"]["version"], "11.90");
    // No NVMe/TCP listener on this node: nothing was bound, and it says so.
    assert_eq!(v["host_nqns"], serde_json::json!([]));

    // By name only: an alias is not the node a certificate names.
    let (s, v) = attest("C2NR0Q2").await;
    assert_eq!(s, 404);
    assert!(v["error"].as_str().unwrap().contains("alias of host server1"), "{v}");
    assert_eq!(attest("nobody").await.0, 404);

    // The mark: set, shown, kept in synonyms.json; an alias cannot be marked.
    let r = client.put(format!("{base}/api/v1/boothost/server1/tpm")).json(&serde_json::json!({"tpm": "required"})).send().await.unwrap();
    assert_eq!(r.status(), 200);
    let r = client.put(format!("{base}/api/v1/boothost/server1/tpm")).json(&serde_json::json!({"tpm": "maybe"})).send().await.unwrap();
    assert_eq!(r.status(), 400);
    let r = client.put(format!("{base}/api/v1/boothost/C2NR0Q2/tpm")).json(&serde_json::json!({"tpm": "none"})).send().await.unwrap();
    assert_eq!(r.status(), 409);
    let (_, v) = attest("server1").await;
    assert_eq!((v["tpm"].as_str(), v["requires"].as_str()), (Some("required"), Some("tpm_quote")));
    let kept = std::fs::read_to_string(dir.path().join("synonyms.json")).unwrap();
    assert!(kept.contains("\"tpm\": \"required\""), "persisted");
    // A machine may be marked before it is ever seen.
    let r = client.put(format!("{base}/api/v1/boothost/server9/tpm")).json(&serde_json::json!({"tpm": "none"})).send().await.unwrap();
    assert_eq!(r.status(), 200);
    assert_eq!(attest("server9").await.1["tpm"], "none");
    let r = client.delete(format!("{base}/api/v1/boothost/server1/tpm")).send().await.unwrap();
    assert_eq!(r.status(), 200);
    assert_eq!(attest("server1").await.1["tpm"], "unset");

    // A claim never touches the mark.
    client.put(format!("{base}/api/v1/boothost/server1/tpm")).json(&serde_json::json!({"tpm": "required"})).send().await.unwrap();
    boot_claim(&client, &base, "server1").await;
    assert_eq!(attest("server1").await.1["tpm"], "required");

    // The clone gone: the chain says so rather than vouching for it.
    let (_, v) = attest("server1").await;
    let clone = vid(&v["clone"]["id"]);
    state.volume_manager.lock().await.delete_volume(clone).await.unwrap();
    let (_, v) = attest("server1").await;
    assert_eq!(v["chain"], "broken");
    assert_eq!(v["clone"]["present"], false);
    assert!(v["problems"][0].as_str().unwrap().contains("is gone"), "{v}");

    // The host view carries the mark and the last claim.
    let h: serde_json::Value = client.get(format!("{base}/api/v1/boothost/server1")).send().await.unwrap().json().await.unwrap();
    assert_eq!(h["tpm"], "required");
    assert_eq!(h["last_claim"]["clone"], clone.0.to_string());
    server.abort();
}

/// #177: a boot claim leaves a record a manager can read — when the machine
/// last claimed, what it got (the release it was pointed at, the clone, the
/// assignment's version) and the boot agent that asked (stormbootx#90), with
/// its firmware inventory (stormbootx#20). On the assignment
/// (`GET /api/v1/synonyms/boothost/<tag>`) and the host
/// (`GET /api/v1/boothost/<name>`), and across a restart. An agent object
/// past the bound is not kept, and the claim still succeeds.
#[tokio::test]
async fn a_claim_leaves_a_record_a_manager_can_read() {
    let dir = TempDir::new().unwrap();
    let (mut state, v1, _v2) = setup(&dir).await;
    Arc::get_mut(&mut state).unwrap().claim_grace = std::time::Duration::ZERO;
    let (base, server) = start(state.clone()).await;
    let client = reqwest::Client::new();
    sealed(&state, &[v1]).await;
    client
        .post(format!("{base}/api/v1/synonyms"))
        .json(&serde_json::json!({"namespace": "boothost", "name": "HOST77", "volume": v1.to_string()}))
        .send().await.unwrap();

    let agent = serde_json::json!({"name": "stormbootx", "version": "0.20.0", "commit": "8f51155",
        "media": "rustnic ixgbe@563ea8d", "update_serial": 5, "update": "serial:5"});
    let inventory = serde_json::json!({"nics": [{"mac": "52:54:00:12:34:56", "driver": "ixgbe"}],
        "disks": [{"controller": "mpt3sas", "model": "WDC WD20EFAX", "serial": "WD-X"}]});
    let resp = client
        .post(format!("{base}/api/v1/synonyms/boothost/HOST77/claim"))
        .json(&serde_json::json!({"agent": agent, "inventory": inventory, "mac": "52:54:00:12:34:56"}))
        .send().await.unwrap();
    assert_eq!(resp.status(), 201);
    let claim: serde_json::Value = resp.json().await.unwrap();

    let get = |path: &str| {
        let (client, url) = (client.clone(), format!("{base}{path}"));
        async move { client.get(url).send().await.unwrap().json::<serde_json::Value>().await.unwrap() }
    };
    for path in ["/api/v1/synonyms/boothost/HOST77", "/api/v1/boothost/HOST77"] {
        let v = get(path).await;
        let c = &v["last_claim"];
        assert!(c["claimed_at"].as_u64().unwrap() > 0, "{path}: {v}");
        assert_eq!(c["release"], v1.to_string(), "{path}: what it was pointed at");
        assert_eq!(c["clone"], claim["volume"]["id"], "{path}: what it got");
        assert_eq!(c["claimed_as"], "HOST77");
        assert_eq!(c["assignment_version"], 1);
        assert_eq!(c["agent"], agent, "{path}: the agent, as given");
        assert_eq!(c["inventory"], inventory, "{path}: the inventory, as given");
    }
    // The synonym listing carries it too.
    let list = get("/api/v1/synonyms?namespace=boothost").await;
    let item = list["items"].as_array().unwrap().iter().find(|i| i["name"] == "HOST77").unwrap();
    assert_eq!(item["last_claim"]["clone"], claim["volume"]["id"]);

    // An agent past the bound: the claim succeeds, the agent is not kept.
    let huge = serde_json::json!({"name": "x".repeat(20_000)});
    let resp = client
        .post(format!("{base}/api/v1/synonyms/boothost/HOST77/claim"))
        .json(&serde_json::json!({"agent": huge}))
        .send().await.unwrap();
    assert_eq!(resp.status(), 201);
    let second: serde_json::Value = resp.json().await.unwrap();
    let v = get("/api/v1/boothost/HOST77").await;
    assert_eq!(v["last_claim"]["clone"], second["volume"]["id"], "the record moves with every claim");
    assert!(v["last_claim"]["agent"].is_null(), "an oversized agent is not kept: {}", v["last_claim"]);
    server.abort();

    // A restart keeps it.
    let mut config = StormBlockConfig::default();
    config.management.data_dir = Some(dir.path().to_str().unwrap().to_string());
    let fresh = VolumeManager::new(DEFAULT_EXTENT_SIZE);
    let (reg, gem) = (fresh.registry().clone(), fresh.gem().clone());
    let (base, server) = start(Arc::new(AppState::new(config, fresh, reg, gem))).await;
    let v: serde_json::Value = client.get(format!("{base}/api/v1/boothost/HOST77")).send().await.unwrap().json().await.unwrap();
    assert_eq!(v["last_claim"]["clone"], second["volume"]["id"], "after a restart: {v}");
    assert_eq!(v["last_claim"]["release"], v1.to_string());
    server.abort();
}

/// #456: a boot claims twice, stormbootx and then the initramfs seconds
/// later, and `last_claim` keeps only the second. Each agent's last claim is
/// kept by its name, with the MAC it named, on the host and its synonym,
/// across a restart; `last_claim` is unchanged. At most a bounded number of
/// agents are kept (the claim is unauthenticated).
#[tokio::test]
async fn each_boot_agents_last_claim_is_kept_beside_the_last_one() {
    let dir = TempDir::new().unwrap();
    let (mut state, v1, _v2) = setup(&dir).await;
    Arc::get_mut(&mut state).unwrap().claim_grace = std::time::Duration::ZERO;
    let (base, server) = start(state.clone()).await;
    let client = reqwest::Client::new();
    sealed(&state, &[v1]).await;
    client
        .post(format!("{base}/api/v1/synonyms"))
        .json(&serde_json::json!({"namespace": "boothost", "name": "server1", "volume": v1.to_string()}))
        .send().await.unwrap();
    let claim = |body: serde_json::Value| {
        let (client, url) = (client.clone(), format!("{base}/api/v1/synonyms/boothost/server1/claim"));
        async move {
            let r = client.post(url).json(&body).send().await.unwrap();
            assert_eq!(r.status(), 201);
            r.json::<serde_json::Value>().await.unwrap()
        }
    };
    let sbx = serde_json::json!({"name": "stormbootx", "version": "0.26.0", "update_serial": 2, "update": "serial:2"});
    let first = claim(serde_json::json!({"agent": sbx, "mac": "ac:1f:6b:8a:a7:9c"})).await;
    let initramfs = serde_json::json!({"name": "stormblock-initramfs", "version": "20.0.0"});
    let second = claim(serde_json::json!({"agent": initramfs})).await;

    let get = |path: String| {
        let client = client.clone();
        async move { client.get(path).send().await.unwrap().json::<serde_json::Value>().await.unwrap() }
    };
    for path in [format!("{base}/api/v1/boothost/server1"), format!("{base}/api/v1/synonyms/boothost/server1")] {
        let v = get(path.clone()).await;
        assert_eq!(v["last_claim"]["agent"], initramfs, "{path}: the last claim is the initramfs's: {v}");
        assert_eq!(v["last_claim"]["clone"], second["volume"]["id"]);
        let by = &v["claims_by_agent"];
        assert_eq!(by["stormbootx"]["agent"], sbx, "{path}: stormbootx's record survives: {v}");
        assert_eq!(by["stormbootx"]["agent"]["update"], "serial:2", "{path}: its self-update result");
        assert_eq!(by["stormbootx"]["mac"], "ac:1f:6b:8a:a7:9c", "{path}: the MAC it named");
        assert_eq!(by["stormbootx"]["clone"], first["volume"]["id"]);
        assert_eq!(by["stormblock-initramfs"]["clone"], second["volume"]["id"]);
    }

    // Bounded: many agent names keep at most eight, the newest among them.
    for i in 0..10 {
        claim(serde_json::json!({"agent": {"name": format!("agent-{i}")}})).await;
    }
    let v = get(format!("{base}/api/v1/boothost/server1")).await;
    let by = v["claims_by_agent"].as_object().unwrap();
    assert!(by.len() <= 8, "at most eight agents kept: {:?}", by.keys().collect::<Vec<_>>());
    assert!(by.contains_key("agent-9"), "the newest is kept: {:?}", by.keys().collect::<Vec<_>>());
    server.abort();

    // A restart keeps them.
    claim_after_restart(&dir, &client).await;
}

/// The host record read again from a fresh engine on the same data dir (#456).
async fn claim_after_restart(dir: &TempDir, client: &reqwest::Client) {
    let mut config = StormBlockConfig::default();
    config.management.data_dir = Some(dir.path().to_str().unwrap().to_string());
    let fresh = VolumeManager::new(DEFAULT_EXTENT_SIZE);
    let (reg, gem) = (fresh.registry().clone(), fresh.gem().clone());
    let (base, server) = start(Arc::new(AppState::new(config, fresh, reg, gem))).await;
    let v: serde_json::Value = client.get(format!("{base}/api/v1/boothost/server1")).send().await.unwrap().json().await.unwrap();
    assert!(v["claims_by_agent"]["agent-9"]["clone"].is_string(), "after a restart: {v}");
    server.abort();
}

// ------------------------------------------------------------------ #247
//
// A machine's own host secret: handed at every boot claim, it re-points that
// machine's boothost to a sealed volume, rolls it back and sets its intent
// local — and nothing else, for no other host. stormupdate held a copy of the
// appliance's node token for this.

#[tokio::test]
async fn a_host_secret_re_points_only_its_own_boothost_to_a_sealed_volume() {
    let dir = TempDir::new().unwrap();
    let (mut state, v1, v2) = setup(&dir).await;
    Arc::get_mut(&mut state).unwrap().claim_grace = std::time::Duration::ZERO;
    let (base, server) = start(state.clone()).await;
    let client = reqwest::Client::new();
    sealed(&state, &[v1]).await;
    for host in ["server1", "server2"] {
        client
            .post(format!("{base}/api/v1/synonyms"))
            .json(&serde_json::json!({"namespace": "boothost", "name": host, "volume": v1.to_string()}))
            .send().await.unwrap();
    }
    // A second sealed golden to move to: N+1.
    let next = {
        let mut vm = state.volume_manager.lock().await;
        let id = vm.create_snapshot(stormblock::volume::VolumeId(v1), "release-n1").await.unwrap();
        vm.seal_volume(id, None).await.unwrap();
        id.0
    };
    state.set_auth(stormblock::serve::api::AuthConfig {
        api_token: Some("tok".into()),
        admin_token: Some("adm".into()),
        audit_only: false,
    });

    let first = boot_claim(&client, &base, "server1").await;
    let s1 = first["host_secret"].as_str().expect("a claim hands the machine its secret").to_string();
    assert!(s1.len() >= 32);
    let other = boot_claim(&client, &base, "server2").await["host_secret"].as_str().unwrap().to_string();
    // The firmware's claim, then the initramfs's: the later one's works.
    let s1b = boot_claim(&client, &base, "server1").await["host_secret"].as_str().unwrap().to_string();
    assert_ne!(s1, s1b);

    let send = |m: reqwest::Method, path: &str, tok: &str, body: Option<serde_json::Value>| {
        let mut r = client.request(m, format!("{base}{path}")).bearer_auth(tok);
        if let Some(b) = body {
            r = r.json(&b);
        }
        r.send()
    };
    use reqwest::Method;
    let status = |r: reqwest::Response| r.status().as_u16();

    // Its own boothost, to a sealed volume: yes.
    let r = send(Method::PUT, "/api/v1/synonyms/boothost/server1", &s1b, Some(serde_json::json!({"volume": next.to_string(), "label": "11.91"}))).await.unwrap();
    assert_eq!(r.status(), 200, "{:?}", r.text().await);
    // The superseded secret: no.
    let r = send(Method::PUT, "/api/v1/synonyms/boothost/server1", &s1, Some(serde_json::json!({"volume": v1.to_string()}))).await.unwrap();
    assert_eq!(status(r), 401, "a claim replaces the secret");
    // An unsealed volume, or a URI: no.
    let r = send(Method::PUT, "/api/v1/synonyms/boothost/server1", &s1b, Some(serde_json::json!({"volume": v2.to_string()}))).await.unwrap();
    assert_eq!(status(r), 403);
    let r = send(Method::PUT, "/api/v1/synonyms/boothost/server1", &s1b, Some(serde_json::json!({"uri": "nvme-tcp://evil:4420/nqn.x"}))).await.unwrap();
    assert_eq!(status(r), 403);
    // Another host's boothost, with this host's secret: no.
    let r = send(Method::PUT, "/api/v1/synonyms/boothost/server2", &s1b, Some(serde_json::json!({"volume": next.to_string()}))).await.unwrap();
    assert_eq!(status(r), 401);
    let r = send(Method::POST, "/api/v1/synonyms/boothost/server2/rollback", &s1b, None).await.unwrap();
    assert_eq!(status(r), 401);
    // Its own rollback: back to N.
    let r = send(Method::POST, "/api/v1/synonyms/boothost/server1/rollback", &s1b, None).await.unwrap();
    assert_eq!(r.status(), 200);
    let v: serde_json::Value = r.json().await.unwrap();
    assert!(v["target"].to_string().contains(&v1.to_string()), "back on N: {v}");
    // Intent local: yes; install: no (the admin's).
    let r = send(Method::PUT, "/api/v1/synonyms/boothost/server1/intent", &s1b, Some(serde_json::json!({"intent": "local"}))).await.unwrap();
    assert_eq!(status(r), 200);
    let r = send(Method::PUT, "/api/v1/synonyms/boothost/server1/intent", &s1b, Some(serde_json::json!({"intent": "install"}))).await.unwrap();
    assert_eq!(status(r), 403);
    // Nothing else: not a listing, not another verb on the boothost, not a
    // volume delete, not another namespace.
    assert_eq!(status(send(Method::GET, "/api/v1/volumes", &s1b, None).await.unwrap()), 401);
    assert_eq!(status(send(Method::DELETE, "/api/v1/synonyms/boothost/server1", &s1b, None).await.unwrap()), 401);
    assert_eq!(status(send(Method::DELETE, &format!("/api/v1/volumes/{v2}"), &s1b, None).await.unwrap()), 401);
    assert_eq!(status(send(Method::PUT, "/api/v1/synonyms/default/server1", &s1b, Some(serde_json::json!({"volume": next.to_string()}))).await.unwrap()), 401);
    // server2's own secret works for server2.
    let r = send(Method::PUT, "/api/v1/synonyms/boothost/server2", &other, Some(serde_json::json!({"volume": next.to_string()}))).await.unwrap();
    assert_eq!(status(r), 200);
    // The secret is never shown.
    let h: serde_json::Value = client.get(format!("{base}/api/v1/boothost/server1")).bearer_auth("tok").send().await.unwrap().json().await.unwrap();
    assert!(!h.to_string().contains(&s1b) && h.get("host_secret").is_none(), "{h}");
    server.abort();
}

// ------------------------------------------------------------------ #354
//
// A machine's boot override, read from stormipmi (stand-in here) when forge
// answers its claim: hold, install a release, local, recovery — acted on,
// and its result reported back.

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn forge_acts_on_a_machines_boot_override_and_reports_the_result() {
    use axum::routing::{get, post};
    use std::sync::Mutex;
    let current: Arc<Mutex<serde_json::Value>> = Arc::new(Mutex::new(serde_json::json!({"actor": "forge", "override": null})));
    let results: Arc<Mutex<Vec<serde_json::Value>>> = Arc::new(Mutex::new(Vec::new()));
    let (c2, r2) = (current.clone(), results.clone());
    let ipmi = axum::Router::new()
        .route("/api/v1/machines/{tag}/override", get(move || {
            let c = c2.clone();
            async move { axum::Json(c.lock().unwrap().clone()) }
        }))
        .route("/api/v1/machines/{tag}/override/result", post(move |axum::Json(v): axum::Json<serde_json::Value>| {
            let r = r2.clone();
            async move {
                r.lock().unwrap().push(v);
                axum::Json(serde_json::json!({"ok": true}))
            }
        }));
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let ipmi_addr = l.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(l, ipmi).await.unwrap() });
    // This test's own config, never the process-wide env: every other claim
    // test in this binary would read a "hold" from it (#585).
    let dir = TempDir::new().unwrap();
    let (mut state, v1, v2) = setup(&dir).await;
    {
        let s = Arc::get_mut(&mut state).unwrap();
        s.claim_grace = std::time::Duration::ZERO;
        s.config.management.boot_override_url = Some(format!("http://{ipmi_addr}"));
    }
    let (base, server) = start(state.clone()).await;
    let client = reqwest::Client::new();
    sealed(&state, &[v1, v2]).await;
    client.post(format!("{base}/api/v1/synonyms"))
        .json(&serde_json::json!({"namespace": "boothost", "name": "server1", "volume": v1.to_string(), "label": "11.90"}))
        .send().await.unwrap();
    let r = client.post(format!("{base}/api/v1/releases"))
        .json(&serde_json::json!({"version": "11.91", "volume": v2.to_string()}))
        .send().await.unwrap();
    assert!(r.status().is_success(), "publish: {}", r.status());
    let set = |o: serde_json::Value| *current.lock().unwrap() = serde_json::json!({"actor": "forge", "override": o});
    let claim = |initramfs: bool| {
        let c = client.clone();
        let b = base.clone();
        async move {
            let body = if initramfs { serde_json::json!({"agent": {"name": "stormblock-initramfs"}}) } else { serde_json::json!({}) };
            let r = c.post(format!("{b}/api/v1/synonyms/boothost/server1/claim")).json(&body).send().await.unwrap();
            (r.status().as_u16(), r.json::<serde_json::Value>().await.unwrap_or_default())
        }
    };
    let settle = || tokio::time::sleep(std::time::Duration::from_millis(300));

    // No override: as before.
    let (s, v) = claim(false).await;
    assert_eq!((s, v["intent"].as_str()), (201, Some("auto")), "{v}");

    // hold: refused while it stands, nothing reported.
    set(serde_json::json!({"id": "h1", "action": "hold", "by": "op", "reason": "disk swap"}));
    let (s, v) = claim(true).await;
    assert_eq!(s, 423, "{v}");
    assert!(v["error"].as_str().unwrap().contains("disk swap"), "{v}");
    settle().await;
    assert!(results.lock().unwrap().is_empty(), "a hold is never reported (that would clear it)");

    // local: the firmware reads local; its claim says local; the initramfs's
    // claim reports it done.
    set(serde_json::json!({"id": "l1", "action": "local", "by": "op"}));
    let iv: serde_json::Value = client.get(format!("{base}/api/v1/synonyms/boothost/server1/intent")).send().await.unwrap().json().await.unwrap();
    assert_eq!(iv["intent"], "local", "{iv}");
    assert_eq!(claim(false).await.1["intent"], "local");
    settle().await;
    assert!(results.lock().unwrap().is_empty(), "the firmware's claim does not report");
    assert_eq!(claim(true).await.1["intent"], "local");
    settle().await;
    assert_eq!(results.lock().unwrap().last().unwrap()["id"], "l1");
    assert_eq!(results.lock().unwrap().last().unwrap()["result"], "ok");

    // recovery: the claim says so.
    set(serde_json::json!({"id": "r1", "action": "recovery", "by": "op"}));
    assert_eq!(claim(true).await.1["intent"], "recovery");
    settle().await;
    assert_eq!(results.lock().unwrap().last().unwrap()["id"], "r1");

    // install a release this forge does not have: reported failed, the claim
    // goes on as it would have.
    set(serde_json::json!({"id": "i0", "action": "install", "release": "9.99", "by": "op"}));
    let (s, v) = claim(true).await;
    assert_eq!((s, v["intent"].as_str()), (201, Some("auto")), "{v}");
    settle().await;
    let last = results.lock().unwrap().last().unwrap().clone();
    assert_eq!((last["id"].as_str(), last["result"].as_str()), (Some("i0"), Some("failed")), "{last}");
    assert!(last["message"].as_str().unwrap().contains("9.99"));

    // install 11.91: boothost pointed at it, intent install; reported ok once
    // the installer's successor reports the disk laid (#220).
    set(serde_json::json!({"id": "i1", "action": "install", "release": "11.91", "by": "stormcentral", "reason": "testhost install --force"}));
    let (s, v) = claim(true).await;
    assert_eq!((s, v["intent"].as_str()), (201, Some("install")), "{v}");
    assert_eq!(v["claimed_from"]["release"].as_str(), Some(v2.to_string().as_str()), "the release asked for: {v}");
    let h: serde_json::Value = client.get(format!("{base}/api/v1/boothost/server1")).send().await.unwrap().json().await.unwrap();
    assert_eq!(h["boot_override"]["id"], "i1", "shown on the host: {h}");
    settle().await;
    assert_ne!(results.lock().unwrap().last().unwrap()["id"], "i1", "not before the install is laid");
    let r = client.post(format!("{base}/api/v1/synonyms/boothost/server1/installed"))
        .json(&serde_json::json!({"volume": v["volume"]["id"], "stage": "laid"}))
        .send().await.unwrap();
    assert_eq!(r.status(), 200);
    settle().await;
    let last = results.lock().unwrap().last().unwrap().clone();
    assert_eq!((last["id"].as_str(), last["result"].as_str()), (Some("i1"), Some("ok")), "{last}");
    let h: serde_json::Value = client.get(format!("{base}/api/v1/boothost/server1")).send().await.unwrap().json().await.unwrap();
    assert!(h["boot_override"].is_null(), "cleared once reported: {h}");
    server.abort();
}

// ------------------------------------------------------------------ #202
//
// A default claim's serial counts only when it is an alias an operator set
// (owner's decision B): the R230, renamed to its DNS name with its serial
// kept as an alias, keeps its image when it boots the default; a host merely
// named by a serial (the MicroCloud chassis one) is never claimed by it.

#[tokio::test]
async fn a_default_claim_finds_its_host_by_a_serial_alias_never_by_a_serial_name() {
    let dir = TempDir::new().unwrap();
    let (mut state, v1, v2) = setup(&dir).await;
    Arc::get_mut(&mut state).unwrap().claim_grace = std::time::Duration::ZERO;
    let (base, server) = start(state.clone()).await;
    let client = reqwest::Client::new();
    sealed(&state, &[v1, v2]).await;
    for (name, vol) in [("default", v1), ("stormblock1", v2), ("S11075924402016", v2)] {
        client.post(format!("{base}/api/v1/synonyms"))
            .json(&serde_json::json!({"namespace": "boothost", "name": name, "volume": vol.to_string()}))
            .send().await.unwrap();
    }
    let r = client.put(format!("{base}/api/v1/boothost/stormblock1"))
        .json(&serde_json::json!({"aliases": ["C2NR0Q2"]}))
        .send().await.unwrap();
    assert_eq!(r.status(), 200);
    let claim = |mac: &'static str, serial: &'static str| {
        let c = client.clone();
        let b = base.clone();
        async move {
            let r = c.post(format!("{b}/api/v1/synonyms/boothost/default/claim"))
                .json(&serde_json::json!({"mac": mac, "serial": serial}))
                .send().await.unwrap();
            assert_eq!(r.status(), 201);
            r.json::<serde_json::Value>().await.unwrap()
        }
    };

    // The R230, booting the default: its own host and image, its MAC aliased.
    let v = claim("aa:bb:cc:dd:ee:10", "C2NR0Q2").await;
    assert_eq!((v["host"]["name"].as_str(), v["host"]["provisional"].as_bool()), (Some("stormblock1"), Some(false)), "{v}");
    assert_eq!(v["claimed_from"]["release"].as_str(), Some(v2.to_string().as_str()), "its own image: {v}");
    let h: serde_json::Value = client.get(format!("{base}/api/v1/boothost/stormblock1")).send().await.unwrap().json().await.unwrap();
    assert!(h["aliases"].to_string().contains("aa:bb:cc:dd:ee:10"), "the MAC is an alias now: {h}");

    // Two blades with the chassis serial a host is merely named by: each a
    // provisional host of its own, on the default image, never server1's.
    let a = claim("aa:bb:cc:dd:ee:21", "S11075924402016").await;
    let b = claim("aa:bb:cc:dd:ee:22", "S11075924402016").await;
    assert_eq!(a["host"]["name"], "mac-aabbccddee21");
    assert_eq!(b["host"]["name"], "mac-aabbccddee22");
    assert_eq!(a["claimed_from"]["release"].as_str(), Some(v1.to_string().as_str()), "the default image: {a}");
    server.abort();
}

/// #459 (stormcos#604): forge keeps a machine's install-config. The admin
/// puts and reads it, nothing else does; it goes to that machine's claim
/// alone, never into a listing; it follows the host's rename; the install's
/// report records where it came from.
#[tokio::test]
async fn forge_hands_a_host_its_own_install_config_at_its_claim() {
    use std::os::unix::fs::PermissionsExt;
    let dir = TempDir::new().unwrap();
    let (mut state, v1, _v2) = setup(&dir).await;
    Arc::get_mut(&mut state).unwrap().claim_grace = std::time::Duration::ZERO;
    let (base, server) = start(state.clone()).await;
    let client = reqwest::Client::new();
    sealed(&state, &[v1]).await;
    client
        .post(format!("{base}/api/v1/synonyms"))
        .json(&serde_json::json!({"namespace": "boothost", "name": "default", "volume": v1.to_string()}))
        .send().await.unwrap();
    state.set_auth(stormblock::serve::api::AuthConfig {
        api_token: Some("tok".into()),
        admin_token: Some("adm".into()),
        audit_only: false,
    });
    default_claim(&client, &base, "AC:1F:6B:8A:A7:9C").await;
    default_claim(&client, &base, "AC:1F:6B:8A:A7:9D").await;
    let r = client
        .post(format!("{base}/api/v1/boothost/mac-ac1f6b8aa79c/rename"))
        .bearer_auth("tok")
        .json(&serde_json::json!({"to": "pvetest1"}))
        .send().await.unwrap();
    assert_eq!(r.status(), 200);

    let yaml = "apiVersion: v1\nstormupdate:\n  updateToken: SECRET-UPDATE-TOKEN\n";
    let url = |h: &str| format!("{base}/api/v1/synonyms/boothost/{h}/install-config");
    let put = |h: &str, tok: Option<&'static str>, body: &'static str| {
        let mut r = client.put(url(h)).body(body);
        if let Some(t) = tok {
            r = r.bearer_auth(t);
        }
        r.send()
    };
    // The admin's, every verb.
    assert_eq!(put("pvetest1", None, yaml).await.unwrap().status(), 401);
    assert_eq!(put("pvetest1", Some("tok"), yaml).await.unwrap().status(), 401, "the node token is not enough");
    assert_eq!(put("nosuch", Some("adm"), yaml).await.unwrap().status(), 404, "a host forge does not know");
    assert_eq!(put("pvetest1", Some("adm"), "").await.unwrap().status(), 400, "empty");
    let r = put("pvetest1", Some("adm"), yaml).await.unwrap();
    assert_eq!(r.status(), 200);
    let v: serde_json::Value = r.json().await.unwrap();
    assert_eq!(v["bytes"], yaml.len());
    assert!(!v.to_string().contains("SECRET"), "the answer never carries it: {v}");
    assert_eq!(client.get(url("pvetest1")).send().await.unwrap().status(), 401);
    assert_eq!(client.get(url("pvetest1")).bearer_auth("tok").send().await.unwrap().status(), 401);
    let got = client.get(url("pvetest1")).bearer_auth("adm").send().await.unwrap();
    assert_eq!(got.status(), 200);
    assert_eq!(got.text().await.unwrap(), yaml);
    // By an alias too: the MAC reaches the host.
    assert_eq!(client.get(url("ac1f6b8aa79c")).bearer_auth("adm").send().await.unwrap().text().await.unwrap(), yaml);
    let f = dir.path().join("install-configs/pvetest1.yaml");
    assert_eq!(std::fs::metadata(&f).unwrap().permissions().mode() & 0o777, 0o600);

    // Its claim carries it; another machine's does not.
    let c = boot_claim(&client, &base, "pvetest1").await;
    assert_eq!(c["install_config"], yaml);
    use sha2::Digest;
    assert_eq!(c["install_config_sha256"], hex::encode(sha2::Sha256::digest(yaml.as_bytes())));
    let other = default_claim(&client, &base, "AC:1F:6B:8A:A7:9D").await;
    assert!(other["install_config"].is_null(), "{other}");

    // Never in a listing or a read of the host.
    for (u, tok) in [
        (format!("{base}/api/v1/boothost/pvetest1"), Some("tok")),
        (format!("{base}/api/v1/boothost"), Some("tok")),
        (format!("{base}/api/v1/synonyms/boothost/pvetest1"), Some("tok")),
        (format!("{base}/api/v1/synonyms?namespace=boothost"), Some("tok")),
        (format!("{base}/api/v1/synonyms/boothost/pvetest1/intent"), None),
    ] {
        let mut r = client.get(&u);
        if let Some(t) = tok {
            r = r.bearer_auth(t);
        }
        let body = r.send().await.unwrap().text().await.unwrap();
        assert!(!body.contains("SECRET"), "{u} shows it: {body}");
    }
    assert!(!std::fs::read_to_string(dir.path().join("synonyms.json")).unwrap().contains("SECRET"));

    // An install records where its install-config came from, not what.
    let r = client
        .put(format!("{base}/api/v1/synonyms/boothost/pvetest1/intent"))
        .bearer_auth("adm")
        .json(&serde_json::json!({"intent": "install"}))
        .send().await.unwrap();
    assert_eq!(r.status(), 200);
    let c = boot_claim(&client, &base, "pvetest1").await;
    assert_eq!(c["install_config"], yaml, "an install claim carries it");
    let v: serde_json::Value = client
        .post(format!("{base}/api/v1/synonyms/boothost/pvetest1/installed"))
        .json(&serde_json::json!({"volume": c["volume"]["id"], "install_config": "forge"}))
        .send().await.unwrap().json().await.unwrap();
    assert_eq!((v["reset"].as_bool(), v["install"]["install_config"].as_str()), (Some(true), Some("forge")), "{v}");

    // Renamed: it goes with the host.
    let r = client
        .post(format!("{base}/api/v1/boothost/pvetest1/rename"))
        .bearer_auth("tok")
        .json(&serde_json::json!({"to": "pvetest9"}))
        .send().await.unwrap();
    assert_eq!(r.status(), 200);
    assert_eq!(boot_claim(&client, &base, "pvetest9").await["install_config"], yaml);
    assert!(dir.path().join("install-configs/pvetest9.yaml").exists() && !f.exists());

    // Deleted: the next claim carries none.
    let r = client.delete(url("pvetest9")).bearer_auth("adm").send().await.unwrap();
    assert_eq!(r.json::<serde_json::Value>().await.unwrap()["removed"], true);
    assert_eq!(client.get(url("pvetest9")).bearer_auth("adm").send().await.unwrap().status(), 404);
    assert!(boot_claim(&client, &base, "pvetest9").await["install_config"].is_null());
    server.abort();
}

/// #494 (stormbootx#167): a machine's pending command beside its intent.
/// Read open under any of its names, put by the admin only (the id minted,
/// a used one refused, `sig` kept as given), reported done open, its result
/// kept on the host; a repeat report answers again.
#[tokio::test]
async fn a_machines_command_is_put_by_the_admin_read_open_and_reported_done() {
    let dir = TempDir::new().unwrap();
    let (mut state, v1, _v2) = setup(&dir).await;
    Arc::get_mut(&mut state).unwrap().claim_grace = std::time::Duration::ZERO;
    let (base, server) = start(state.clone()).await;
    let client = reqwest::Client::new();
    sealed(&state, &[v1]).await;
    client
        .post(format!("{base}/api/v1/synonyms"))
        .json(&serde_json::json!({"namespace": "boothost", "name": "default", "volume": v1.to_string()}))
        .send().await.unwrap();
    state.set_auth(stormblock::serve::api::AuthConfig {
        api_token: Some("tok".into()),
        admin_token: Some("adm".into()),
        audit_only: false,
    });
    default_claim(&client, &base, "AC:1F:6B:8A:A7:9C").await;
    let host = "mac-ac1f6b8aa79c";
    let get = |name: &'static str| client.get(format!("{base}/api/v1/synonyms/boothost/{name}/command")).send();
    let put = |tok: Option<&'static str>, body: serde_json::Value| {
        let mut r = client.put(format!("{base}/api/v1/synonyms/boothost/{host}/command")).json(&body);
        if let Some(t) = tok {
            r = r.bearer_auth(t);
        }
        r.send()
    };
    let done = |body: serde_json::Value| {
        client.post(format!("{base}/api/v1/synonyms/boothost/ac1f6b8aa79c/command/done")).json(&body).send()
    };

    // None yet: a 404 that says the next id; an unknown machine is a 404 too.
    let r = get("ac1f6b8aa79c").await.unwrap();
    assert_eq!(r.status(), 404);
    assert_eq!(r.json::<serde_json::Value>().await.unwrap()["next_id"], 1);
    assert_eq!(get("nobody").await.unwrap().status(), 404);

    // Putting: the admin's only; a verb stormbootx knows.
    let cmd = serde_json::json!({"command": "hold", "by": "stormcentral", "sig": "ab12"});
    assert_eq!(put(None, cmd.clone()).await.unwrap().status(), 401);
    assert_eq!(put(Some("tok"), cmd.clone()).await.unwrap().status(), 401);
    assert_eq!(put(Some("adm"), serde_json::json!({"command": "explode"})).await.unwrap().status(), 400);
    let r = put(Some("adm"), cmd).await.unwrap();
    assert_eq!(r.status(), 200);
    let c: serde_json::Value = r.json().await.unwrap();
    assert_eq!((c["id"].as_u64(), c["host"].as_str(), c["sig"].as_str()), (Some(1), Some(host), Some("ab12")));
    assert!(c["issued"].as_str().unwrap().ends_with('Z'), "issued now: {c}");
    let stale = put(Some("adm"), serde_json::json!({"command": "reboot", "id": 1})).await.unwrap();
    assert_eq!(stale.status(), 409, "an id the host has had");

    // Read open, under the MAC as stormbootx sends it and under the name.
    for name in ["ac1f6b8aa79c", "mac-ac1f6b8aa79c"] {
        let r = get(name).await.unwrap();
        assert_eq!(r.status(), 200, "{name}");
        let v: serde_json::Value = r.json().await.unwrap();
        assert_eq!((v["id"].as_u64(), v["command"].as_str()), (Some(1), Some("hold")), "{v}");
    }

    // Done, open: the wrong id is refused, the right one clears it.
    assert_eq!(done(serde_json::json!({"id": 2, "result": "x"})).await.unwrap().status(), 409);
    let r = done(serde_json::json!({"id": 1, "result": "holding until another command"})).await.unwrap();
    assert_eq!(r.status(), 200);
    let r = get("ac1f6b8aa79c").await.unwrap();
    assert_eq!(r.status(), 404);
    let v: serde_json::Value = r.json().await.unwrap();
    assert_eq!((v["next_id"].as_u64(), v["last_done"]["result"].as_str()), (Some(2), Some("holding until another command")));
    // A repeat report ("taken before") answers what was recorded.
    let again = done(serde_json::json!({"id": 1, "result": "taken before"})).await.unwrap();
    assert_eq!(again.status(), 200);
    assert_eq!(again.json::<serde_json::Value>().await.unwrap()["result"], "holding until another command");

    // On the host's record, and kept with the synonyms.
    let view: serde_json::Value = client
        .get(format!("{base}/api/v1/boothost/{host}"))
        .bearer_auth("tok")
        .send().await.unwrap().json().await.unwrap();
    assert_eq!(view["command"]["last_done"]["id"], 1, "{view}");
    let (_, slot) = state.synonyms.read().await.command_of(host).unwrap();
    assert_eq!((slot.last_id, slot.pending.is_none()), (1, true));
    server.abort();
}

/// #497 (stormbootx#167's `maint`): a boot claim with `"image": "maint"`
/// gets this host's own clone of `boothost/maint`'s target, `maint-<host>`,
/// never another machine's; the host's own boot clone and intent are left
/// as they are; the next maint claim releases the last; `maint` is no host.
#[tokio::test]
async fn a_maint_claim_gives_each_host_its_own_clone_of_the_maintenance_image() {
    let dir = TempDir::new().unwrap();
    let (mut state, v1, v2) = setup(&dir).await;
    Arc::get_mut(&mut state).unwrap().claim_grace = std::time::Duration::ZERO;
    let (base, server) = start(state.clone()).await;
    let client = reqwest::Client::new();
    sealed(&state, &[v1, v2]).await;
    let syn = |name: &str, v: uuid::Uuid| {
        client
            .post(format!("{base}/api/v1/synonyms"))
            .json(&serde_json::json!({"namespace": "boothost", "name": name, "volume": v.to_string()}))
            .send()
    };
    syn("default", v1).await.unwrap();
    let maint = |mac: &str, image: &str| {
        client
            .post(format!("{base}/api/v1/synonyms/boothost/default/claim"))
            .json(&serde_json::json!({"mac": mac, "image": image}))
            .send()
    };

    // Each machine booted its own image first.
    let a = default_claim(&client, &base, "AC:1F:6B:00:00:0A").await;
    default_claim(&client, &base, "AC:1F:6B:00:00:0B").await;
    let a_boot = a["volume"]["id"].as_str().unwrap().to_string();

    // No maintenance image yet: a 404 that says so; an image nobody knows: 400.
    let r = maint("AC:1F:6B:00:00:0A", "maint").await.unwrap();
    assert_eq!(r.status(), 404);
    assert!(r.text().await.unwrap().contains("boothost/maint"));
    assert_eq!(maint("AC:1F:6B:00:00:0A", "rescue").await.unwrap().status(), 400);

    // With one: each host its own clone of it.
    assert!(syn("maint", v2).await.unwrap().status().is_success());
    let r = maint("AC:1F:6B:00:00:0A", "maint").await.unwrap();
    assert_eq!(r.status(), 201);
    let ma: serde_json::Value = r.json().await.unwrap();
    assert_eq!((ma["intent"].as_str(), ma["volume"]["name"].as_str()), (Some("maint"), Some("maint-mac-ac1f6b00000a")), "{ma}");
    assert_eq!(ma["claimed_from"]["volume"].as_str(), Some(v2.to_string().as_str()));
    // Recorded as what this host booted: its maintenance clone, from the image.
    let rec = state.synonyms.read().await.host("mac-ac1f6b00000a").unwrap().last_claim.unwrap();
    assert_eq!((rec.clone_name.as_str(), rec.golden.0), ("maint-mac-ac1f6b00000a", v2));
    let mb: serde_json::Value = maint("AC:1F:6B:00:00:0B", "maint").await.unwrap().json().await.unwrap();
    assert_ne!(ma["volume"]["id"], mb["volume"]["id"], "never one clone for two machines");

    // The host's own boot is untouched: its boot clone is there, its intent auto.
    {
        let vm = state.volume_manager.lock().await;
        assert!(vm.get_volume_handle(&stormblock::volume::VolumeId(a_boot.parse().unwrap())).is_some());
    }
    let i: serde_json::Value = client
        .get(format!("{base}/api/v1/synonyms/boothost/ac1f6b00000a/intent"))
        .send().await.unwrap().json().await.unwrap();
    assert_eq!(i["intent"], "auto");

    // The next maint claim releases the last one, not the other machine's.
    let ma2: serde_json::Value = maint("AC:1F:6B:00:00:0A", "maint").await.unwrap().json().await.unwrap();
    assert_eq!(ma2["released"], serde_json::json!([ma["volume"]["id"]]), "{ma2}");
    {
        let vm = state.volume_manager.lock().await;
        let id = |v: &serde_json::Value| stormblock::volume::VolumeId(v["volume"]["id"].as_str().unwrap().parse().unwrap());
        assert!(vm.get_volume_handle(&id(&ma)).is_none(), "released");
        assert!(vm.get_volume_handle(&id(&mb)).is_some(), "the other machine's kept");
    }

    // `maint` is not a host: not listed, not claimable by name.
    let hosts: serde_json::Value = client.get(format!("{base}/api/v1/boothost")).send().await.unwrap().json().await.unwrap();
    assert!(!hosts.to_string().contains("\"name\":\"maint\""), "{hosts}");
    let named = client
        .post(format!("{base}/api/v1/synonyms/boothost/maint/claim"))
        .json(&serde_json::json!({"mac": "AC:1F:6B:00:00:0C"}))
        .send().await.unwrap();
    assert!(named.status().is_client_error(), "a claim as `maint` is refused: {}", named.status());
    server.abort();
}

/// #739 (stormbootx#260): a boot claim of a media golden gives the host, in
/// order, a read-only clone of the medium, a writable clone of each extra and
/// a target it keeps: made on the first claim, the same on the next, never
/// released by one; the next claim releases the last claim's clones only.
#[tokio::test]
async fn a_media_claim_gives_a_medium_extras_and_a_kept_target() {
    let dir = TempDir::new().unwrap();
    let (mut state, v1, v2) = setup(&dir).await;
    Arc::get_mut(&mut state).unwrap().claim_grace = std::time::Duration::ZERO;
    let (base, server) = start(state.clone()).await;
    let client = reqwest::Client::new();
    sealed(&state, &[v1, v2]).await;
    client
        .post(format!("{base}/api/v1/synonyms"))
        .json(&serde_json::json!({"namespace": "boothost", "name": "default", "volume": v1.to_string()}))
        .send().await.unwrap();
    let r = client
        .post(format!("{base}/api/v1/synonyms"))
        .json(&serde_json::json!({"namespace": "media", "name": "fedora-netinst", "volume": v2.to_string()}))
        .send().await.unwrap();
    assert!(r.status().is_success(), "{}", r.text().await.unwrap());
    let claim = |body: serde_json::Value| {
        client.post(format!("{base}/api/v1/synonyms/boothost/default/claim")).json(&body).send()
    };
    let mac = "AC:1F:6B:00:00:1A";
    let body = serde_json::json!({
        "mac": mac,
        "image": "media/fedora-netinst",
        "extra": [v1.to_string()],
        "target": {"size": "64M"},
    });

    // Refused: extra/target without a media image; a medium nobody has.
    assert_eq!(claim(serde_json::json!({"mac": mac, "target": {"size": "1G"}})).await.unwrap().status(), 400);
    assert_eq!(claim(serde_json::json!({"mac": mac, "image": "media/nothing"})).await.unwrap().status(), 404);

    let r = claim(body.clone()).await.unwrap();
    assert_eq!(r.status(), 201);
    let a: serde_json::Value = r.json().await.unwrap();
    let ns = a["namespaces"].as_array().unwrap();
    let roles: Vec<&str> = ns.iter().map(|n| n["role"].as_str().unwrap()).collect();
    assert_eq!(roles, ["medium", "extra", "target"], "{a}");
    assert_eq!(a["intent"], "media");
    assert_eq!(a["volume"], ns[0]["volume"], "volume is the medium's, as every claim answers");
    assert_eq!(ns[0]["volume"]["access"], "ro");
    assert_eq!((ns[1]["volume"]["access"].as_str(), ns[2]["volume"]["access"].as_str()), (Some("rw"), Some("rw")));
    assert_eq!(ns[2]["volume"]["name"], "mac-ac1f6b00001a-target");
    assert_eq!(ns[2]["volume"]["made"], true);
    assert_eq!(ns[2]["volume"]["size_bytes"], 64 << 20);
    // Each in the host's own subsystem, its own namespace.
    let nsids: Vec<u64> = ns.iter().filter_map(|n| n["attach"]["nsid"].as_u64()).collect();
    if nsids.len() == 3 {
        let mut d = nsids.clone();
        d.dedup();
        assert_eq!(d.len(), 3, "{nsids:?}");
    }
    let id = |v: &serde_json::Value| stormblock::volume::VolumeId(v["volume"]["id"].as_str().unwrap().parse().unwrap());
    {
        let vm = state.volume_manager.lock().await;
        let medium = vm.get_volume_handle(&id(&ns[0])).unwrap();
        assert!(!medium.writable(), "the medium is read-only");
        assert!(vm.get_volume_handle(&id(&ns[1])).unwrap().writable());
        assert!(vm.get_volume_handle(&id(&ns[2])).unwrap().writable());
        assert_eq!(vm.parent(&id(&ns[0])), Some(stormblock::volume::VolumeId(v2)));
    }

    // Again: new medium and extra clones, the same target, the old clones released.
    let b: serde_json::Value = claim(body.clone()).await.unwrap().json().await.unwrap();
    let nb = b["namespaces"].as_array().unwrap();
    assert_eq!(nb[2]["volume"]["id"], ns[2]["volume"]["id"], "the same target: {b}");
    assert_eq!(nb[2]["volume"]["made"], false);
    assert_ne!(nb[0]["volume"]["id"], ns[0]["volume"]["id"]);
    let released: Vec<String> = b["released"].as_array().unwrap().iter().map(|v| v.as_str().unwrap().to_string()).collect();
    for old in [&ns[0], &ns[1]] {
        assert!(released.contains(&old["volume"]["id"].as_str().unwrap().to_string()), "{b}");
    }
    assert!(!released.contains(&ns[2]["volume"]["id"].as_str().unwrap().to_string()), "never the target");
    {
        let vm = state.volume_manager.lock().await;
        assert!(vm.get_volume_handle(&id(&ns[2])).is_some(), "the target is kept");
    }
    server.abort();
}
