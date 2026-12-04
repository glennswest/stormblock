//! /v1 CSI-contract API integration tests.
//!
//! Ports the MockEngine spec tests from stormblock-csi (mock.rs is the
//! executable spec) against the real axum surface, plus engine-backed COW
//! verification the mock can't do.

use crate::common;
use std::sync::Arc;

use serde_json::{json, Value};
use stormblock::drive::BlockDevice;
use stormblock::mgmt::config::StormBlockConfig;
use stormblock::mgmt::AppState;
use stormblock::raid::{RaidArray, RaidLevel};
use stormblock::volume::VolumeManager;

use tempfile::TempDir;
use tokio::net::TcpListener;

const SLOT: u64 = 4096;

/// Slab-backed state whose local node is "w1".
async fn setup_state(dir: &TempDir) -> Arc<AppState> {
    let devices = common::create_file_devices(dir, 2, 64 * 1024 * 1024).await;
    let array = RaidArray::create(RaidLevel::Raid1, devices, None).await.unwrap();
    let array_id = array.array_id();
    let backing: Arc<dyn BlockDevice> = Arc::new(array);

    let mut vm = VolumeManager::new(SLOT);
    vm.add_backing_device(array_id, backing).await;

    let mut config = StormBlockConfig::default();
    config.management.node_name = Some("w1".to_string());
    // These tests are about the /v1 contract, and the contract's transport is
    // NVMe-oF/TCP. The local ublk fast path is on by default and fires
    // whenever the master is on this node and `ublk_drv` is loaded — so
    // leaving it on made `attach` answer `ublk` on a Linux box with the module
    // and `nvme_tcp` on one without, which is a property of the build host
    // rather than of the code under test. `should_offer_ublk` is unit-tested
    // where it lives.
    config.management.ublk_transport = false;
    config
        .management
        .topology
        .insert("zone".to_string(), "z1".to_string());

    let slab_registry = vm.registry().clone();
    let gem = vm.gem().clone();
    Arc::new(AppState::new(config, vm, slab_registry, gem))
}

async fn start_server(state: Arc<AppState>) -> (String, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let base_url = format!("http://{addr}");
    let router = stormblock::mgmt::api::router(state);
    let handle = tokio::spawn(async move {
        axum::serve(listener, router).await.unwrap();
    });
    common::wait_for_listener(addr).await;
    (base_url, handle)
}

fn create_req(name: &str, size: u64, slaves: u8) -> Value {
    json!({
        "name": name,
        "size_bytes": size,
        "replica_tier": { "slaves": slaves },
    })
}

async fn post(client: &reqwest::Client, url: String, body: Value) -> (u16, Value) {
    let resp = client.post(url).json(&body).send().await.unwrap();
    let status = resp.status().as_u16();
    let body: Value = resp.json().await.unwrap();
    (status, body)
}

#[tokio::test]
async fn v1_create_is_idempotent_by_name() {
    let dir = TempDir::new().unwrap();
    let state = setup_state(&dir).await;
    let (base, server) = start_server(state).await;
    let c = reqwest::Client::new();

    let (s, a) = post(&c, format!("{base}/v1/volumes"), create_req("pvc-1", 1 << 20, 0)).await;
    assert_eq!(s, 200, "{a}");
    let (s, b) = post(&c, format!("{base}/v1/volumes"), create_req("pvc-1", 1 << 20, 0)).await;
    assert_eq!(s, 200);
    assert_eq!(a["id"], b["id"]);

    // Same name + different size → 409 already_exists envelope.
    let (s, e) = post(&c, format!("{base}/v1/volumes"), create_req("pvc-1", 2 << 20, 0)).await;
    assert_eq!(s, 409);
    assert_eq!(e["code"], "already_exists");

    server.abort();
}

/// #668: a record whose engine volume was deleted underneath it (through
/// /api/v1) is not handed back by name: it is dropped, and the create makes
/// a volume again.
#[tokio::test]
async fn v1_create_by_name_never_answers_a_record_with_no_volume_under_it() {
    let dir = TempDir::new().unwrap();
    let state = setup_state(&dir).await;
    let (base, server) = start_server(state.clone()).await;
    let c = reqwest::Client::new();

    let (s, a) = post(&c, format!("{base}/v1/volumes"), create_req("rkn-golden-1", 1 << 20, 0)).await;
    assert_eq!(s, 200, "{a}");
    let engine: Vec<_> = state.volume_manager.lock().await.list_volumes().await;
    assert_eq!(engine.len(), 1, "{engine:?}");
    state.volume_manager.lock().await.delete_volume(engine[0].0).await.unwrap();

    let (s, b) = post(&c, format!("{base}/v1/volumes"), create_req("rkn-golden-1", 1 << 20, 0)).await;
    assert_eq!(s, 200, "{b}");
    assert_ne!(a["id"], b["id"], "a fresh record, not the one with nothing under it");
    let engine: Vec<_> = state.volume_manager.lock().await.list_volumes().await;
    assert_eq!(engine.len(), 1, "a volume under it again: {engine:?}");
    // And it stays idempotent while the volume is there.
    let (s, c2) = post(&c, format!("{base}/v1/volumes"), create_req("rkn-golden-1", 1 << 20, 0)).await;
    assert_eq!((s, &c2["id"]), (200, &b["id"]));

    server.abort();
}

/// The `qos_class` taxonomy is pinned on both sides of the wire
/// (stormblock-csi#10, #35): an unknown class is a hard error, not a string
/// that gets stored and never acted on.
#[tokio::test]
async fn v1_qos_class_is_validated_against_the_taxonomy() {
    let dir = TempDir::new().unwrap();
    let state = setup_state(&dir).await;
    let (base, server) = start_server(state).await;
    let c = reqwest::Client::new();

    for class in ["bronze", "silver", "gold", "platinum"] {
        let mut req = create_req(&format!("pvc-{class}"), 1 << 20, 0);
        req["qos_class"] = json!(class);
        let (s, v) = post(&c, format!("{base}/v1/volumes"), req).await;
        assert_eq!(s, 200, "{class}: {v}");
        assert_eq!(v["qos_class"], class);
    }

    // Absent is not the same as unknown: asking for no class stays valid.
    let (s, v) = post(&c, format!("{base}/v1/volumes"), create_req("pvc-none", 1 << 20, 0)).await;
    assert_eq!(s, 200, "{v}");
    assert!(v["qos_class"].is_null());

    for bad in ["diamond", "Gold", "", "bronze "] {
        let mut req = create_req("pvc-bad", 1 << 20, 0);
        req["qos_class"] = json!(bad);
        let (s, e) = post(&c, format!("{base}/v1/volumes"), req).await;
        assert_eq!(s, 400, "qos_class {bad:?} was accepted: {e}");
        assert_eq!(e["code"], "bad_request");
        assert!(
            e["message"].as_str().unwrap().contains("platinum"),
            "the error names the taxonomy: {e}"
        );
    }

    // Rejected before the name is even looked at: a bad class on an existing
    // name is still a bad request, not an idempotent hit.
    let mut req = create_req("pvc-gold", 1 << 20, 0);
    req["qos_class"] = json!("diamond");
    let (s, _) = post(&c, format!("{base}/v1/volumes"), req).await;
    assert_eq!(s, 400);

    server.abort();
}

#[tokio::test]
async fn v1_pair_lands_on_two_nodes_and_hint_honored() {
    let dir = TempDir::new().unwrap();
    let state = setup_state(&dir).await;
    {
        let mut v1 = state.v1.lock().await;
        v1.add_node("w2", 100 << 30, Default::default());
        v1.add_node("w3", 100 << 30, Default::default());
    }
    let (base, server) = start_server(state).await;
    let c = reqwest::Client::new();

    let (s, v) = post(&c, format!("{base}/v1/volumes"), create_req("pvc-1", 1 << 20, 1)).await;
    assert_eq!(s, 200, "{v}");
    let replicas = v["replicas"].as_array().unwrap();
    assert_eq!(replicas.len(), 2);
    let master = replicas.iter().find(|r| r["role"] == "master").unwrap();
    let slave = replicas.iter().find(|r| r["role"] == "slave").unwrap();
    assert_ne!(master["node"], slave["node"]);

    // Master hint honored.
    let mut req = create_req("pvc-2", 1 << 20, 1);
    req["master_node"] = json!("w2");
    let (s, v) = post(&c, format!("{base}/v1/volumes"), req).await;
    assert_eq!(s, 200, "{v}");
    let master = v["replicas"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["role"] == "master")
        .unwrap();
    assert_eq!(master["node"], "w2");

    server.abort();
}

#[tokio::test]
async fn v1_fence_then_promote_bumps_epoch_and_moves_master() {
    let dir = TempDir::new().unwrap();
    let state = setup_state(&dir).await;
    {
        let mut v1 = state.v1.lock().await;
        v1.add_node("w2", 100 << 30, Default::default());
    }
    let (base, server) = start_server(state).await;
    let c = reqwest::Client::new();

    let (_, v) = post(&c, format!("{base}/v1/volumes"), create_req("pvc-1", 1 << 20, 1)).await;
    let id = v["id"].as_str().unwrap().to_string();
    let epoch = v["epoch"].as_u64().unwrap();
    let slave = v["replicas"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["role"] == "slave")
        .unwrap()["node"]
        .as_str()
        .unwrap()
        .to_string();

    // Promote without fencing → 412 stale_epoch with current_epoch.
    let (s, e) = post(
        &c,
        format!("{base}/v1/volumes/{id}/promote"),
        json!({ "target_node": slave, "fenced_epoch": epoch + 1 }),
    )
    .await;
    assert_eq!(s, 412);
    assert_eq!(e["code"], "stale_epoch");
    assert_eq!(e["current_epoch"].as_u64().unwrap(), epoch);

    // Fence is a CAS: expected epoch matches → bumped.
    let (s, f) = post(
        &c,
        format!("{base}/v1/volumes/{id}/fence"),
        json!({ "expected_epoch": epoch }),
    )
    .await;
    assert_eq!(s, 200);
    let fenced = f["epoch"].as_u64().unwrap();
    assert_eq!(fenced, epoch + 1);

    let (s, p) = post(
        &c,
        format!("{base}/v1/volumes/{id}/promote"),
        json!({ "target_node": slave, "fenced_epoch": fenced }),
    )
    .await;
    assert_eq!(s, 200, "{p}");
    let master = p["replicas"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["role"] == "master")
        .unwrap();
    assert_eq!(master["node"].as_str().unwrap(), slave);
    assert_eq!(p["health"], "degraded");

    // Double-fence with the old epoch fails (zombie tiebreaker guard).
    let (s, e) = post(
        &c,
        format!("{base}/v1/volumes/{id}/fence"),
        json!({ "expected_epoch": epoch }),
    )
    .await;
    assert_eq!(s, 412);
    assert_eq!(e["code"], "stale_epoch");

    server.abort();
}

#[tokio::test]
async fn v1_rw_attach_only_on_master() {
    let dir = TempDir::new().unwrap();
    let state = setup_state(&dir).await;
    {
        let mut v1 = state.v1.lock().await;
        v1.add_node("w2", 100 << 30, Default::default());
    }
    let (base, server) = start_server(state).await;
    let c = reqwest::Client::new();

    let (_, v) = post(&c, format!("{base}/v1/volumes"), create_req("pvc-1", 1 << 20, 1)).await;
    let id = v["id"].as_str().unwrap();
    let replicas = v["replicas"].as_array().unwrap();
    let master = replicas.iter().find(|r| r["role"] == "master").unwrap()["node"]
        .as_str()
        .unwrap();
    let slave = replicas.iter().find(|r| r["role"] == "slave").unwrap()["node"]
        .as_str()
        .unwrap();

    // Wrong node → 409 (the engine-side wrong-node-pod gate).
    let (s, _) = post(
        &c,
        format!("{base}/v1/volumes/{id}/attach"),
        json!({ "node": slave, "mode": "read_write" }),
    )
    .await;
    assert_eq!(s, 409);

    let (s, info) = post(
        &c,
        format!("{base}/v1/volumes/{id}/attach"),
        json!({ "node": master, "mode": "read_write" }),
    )
    .await;
    assert_eq!(s, 200, "{info}");
    assert_eq!(info["transport"], "nvme_tcp");
    // Volumes share one subsystem and are told apart by NSID — a per-volume
    // NQN would force a Connect per attach, which is the overhead the hot-add
    // path exists to avoid. So the NQN must NOT be volume-specific.
    let nqn = info["nqn"].as_str().unwrap();
    assert!(!nqn.is_empty());
    assert!(!nqn.contains(id), "NQN should be the shared subsystem, got {nqn}");
    assert!(!info["addresses"].as_array().unwrap().is_empty());

    server.abort();
}

#[tokio::test]
async fn v1_dual_attach_commit_promotes_target() {
    let dir = TempDir::new().unwrap();
    let state = setup_state(&dir).await;
    {
        let mut v1 = state.v1.lock().await;
        v1.add_node("w2", 100 << 30, Default::default());
    }
    let (base, server) = start_server(state).await;
    let c = reqwest::Client::new();

    let (_, v) = post(&c, format!("{base}/v1/volumes"), create_req("pvc-1", 1 << 20, 1)).await;
    let id = v["id"].as_str().unwrap().to_string();
    let slave = v["replicas"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["role"] == "slave")
        .unwrap()["node"]
        .as_str()
        .unwrap()
        .to_string();

    // Migration-target attach requires the window.
    let (s, _) = post(
        &c,
        format!("{base}/v1/volumes/{id}/attach"),
        json!({ "node": slave, "mode": "migration_target" }),
    )
    .await;
    assert_eq!(s, 409);

    let (s, w) = post(
        &c,
        format!("{base}/v1/volumes/{id}/dual-attach"),
        json!({ "target_node": slave, "ttl_secs": 300 }),
    )
    .await;
    assert_eq!(s, 200, "{w}");
    let epoch = w["epoch"].as_u64().unwrap();

    // Idempotent reopen for the same target.
    let (s, w2) = post(
        &c,
        format!("{base}/v1/volumes/{id}/dual-attach"),
        json!({ "target_node": slave, "ttl_secs": 300 }),
    )
    .await;
    assert_eq!(s, 200);
    assert_eq!(w["expires_at_ms"], w2["expires_at_ms"]);

    let (s, _) = post(
        &c,
        format!("{base}/v1/volumes/{id}/attach"),
        json!({ "node": slave, "mode": "migration_target" }),
    )
    .await;
    assert_eq!(s, 200);

    // Promotion is blocked while the window is open.
    let (s, _) = post(
        &c,
        format!("{base}/v1/volumes/{id}/promote"),
        json!({ "target_node": slave, "fenced_epoch": epoch }),
    )
    .await;
    assert_eq!(s, 409);

    // Commit = fence + promote: sub-second cutover.
    let (s, after) = post(
        &c,
        format!("{base}/v1/volumes/{id}/dual-attach/close"),
        json!({ "epoch": epoch, "outcome": "commit" }),
    )
    .await;
    assert_eq!(s, 200, "{after}");
    let master = after["replicas"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["role"] == "master")
        .unwrap();
    assert_eq!(master["node"].as_str().unwrap(), slave);
    assert_eq!(after["epoch"].as_u64().unwrap(), epoch + 1);

    server.abort();
}

#[tokio::test]
async fn v1_dual_attach_abort_restores_normal_state() {
    let dir = TempDir::new().unwrap();
    let state = setup_state(&dir).await;
    {
        let mut v1 = state.v1.lock().await;
        v1.add_node("w2", 100 << 30, Default::default());
    }
    let (base, server) = start_server(state.clone()).await;
    let c = reqwest::Client::new();

    let (_, v) = post(&c, format!("{base}/v1/volumes"), create_req("pvc-1", 1 << 20, 1)).await;
    let id = v["id"].as_str().unwrap().to_string();
    let master = v["replicas"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["role"] == "master")
        .unwrap()["node"]
        .as_str()
        .unwrap()
        .to_string();
    let slave = v["replicas"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["role"] == "slave")
        .unwrap()["node"]
        .as_str()
        .unwrap()
        .to_string();
    let epoch = v["epoch"].as_u64().unwrap();

    let (_, w) = post(
        &c,
        format!("{base}/v1/volumes/{id}/dual-attach"),
        json!({ "target_node": slave, "ttl_secs": 300 }),
    )
    .await;
    let (s, _) = post(
        &c,
        format!("{base}/v1/volumes/{id}/attach"),
        json!({ "node": slave, "mode": "migration_target" }),
    )
    .await;
    assert_eq!(s, 200);

    let (s, after) = post(
        &c,
        format!("{base}/v1/volumes/{id}/dual-attach/close"),
        json!({ "epoch": w["epoch"].as_u64().unwrap(), "outcome": "abort" }),
    )
    .await;
    assert_eq!(s, 200, "{after}");
    let m = after["replicas"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["role"] == "master")
        .unwrap();
    assert_eq!(m["node"].as_str().unwrap(), master);
    assert_eq!(after["epoch"].as_u64().unwrap(), epoch);

    // Target attach dropped.
    let v1 = state.v1.lock().await;
    assert!(!v1
        .attachments
        .get(&id)
        .map(|nodes| nodes.contains(&slave))
        .unwrap_or(false));

    server.abort();
}

#[tokio::test]
async fn v1_prestage_replaces_slave_and_degrades() {
    let dir = TempDir::new().unwrap();
    let state = setup_state(&dir).await;
    {
        let mut v1 = state.v1.lock().await;
        v1.add_node("w2", 100 << 30, Default::default());
        v1.add_node("w3", 100 << 30, Default::default());
    }
    let (base, server) = start_server(state).await;
    let c = reqwest::Client::new();

    let mut req = create_req("pvc-1", 1 << 20, 1);
    req["master_node"] = json!("w1");
    let (_, v) = post(&c, format!("{base}/v1/volumes"), req).await;
    let id = v["id"].as_str().unwrap();
    let old_slave = v["replicas"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["role"] == "slave")
        .unwrap()["node"]
        .as_str()
        .unwrap();
    let new_slave = if old_slave == "w2" { "w3" } else { "w2" };

    let (s, after) = post(
        &c,
        format!("{base}/v1/volumes/{id}/prestage"),
        json!({ "node": new_slave }),
    )
    .await;
    assert_eq!(s, 200, "{after}");
    assert_eq!(after["health"], "degraded");
    let slave = after["replicas"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["role"] == "slave")
        .unwrap();
    assert_eq!(slave["node"], new_slave);
    // Resync progress/lag exposed: the failover-exposure window.
    assert_eq!(slave["sync"]["state"], "resyncing");
    assert!(slave["sync"]["lag_bytes"].as_u64().unwrap() > 0);

    // Anti-affinity is mandatory.
    let (s, _) = post(
        &c,
        format!("{base}/v1/volumes/{id}/placement"),
        json!({ "master_node": "w1", "slave_node": "w1" }),
    )
    .await;
    assert_eq!(s, 409);

    server.abort();
}

#[tokio::test]
async fn v1_snapshot_clone_flow_with_cow_divergence() {
    let dir = TempDir::new().unwrap();
    let state = setup_state(&dir).await;
    let (base, server) = start_server(state.clone()).await;
    let c = reqwest::Client::new();

    // Local master ("w1" is this node) → backed by a real thin volume.
    let (s, v) = post(&c, format!("{base}/v1/volumes"), create_req("golden", 1 << 20, 0)).await;
    assert_eq!(s, 200, "{v}");
    let vol_id = v["id"].as_str().unwrap().to_string();

    // Write through the engine binding.
    let backing = {
        let v1 = state.v1.lock().await;
        v1.volumes[&vol_id].local_id.expect("local master is engine-backed")
    };
    let engine_vol = {
        let vm = state.volume_manager.lock().await;
        vm.get_volume(&stormblock::volume::VolumeId(backing)).unwrap()
    };
    engine_vol.write(0, &vec![0xAA_u8; SLOT as usize]).await.unwrap();

    // Snapshot via the API (idempotent by name).
    let (s, snap) = post(
        &c,
        format!("{base}/v1/snapshots"),
        json!({ "name": "golden-snap", "volume_id": vol_id }),
    )
    .await;
    assert_eq!(s, 200, "{snap}");
    let snap_id = snap["id"].as_str().unwrap().to_string();
    let (s, snap2) = post(
        &c,
        format!("{base}/v1/snapshots"),
        json!({ "name": "golden-snap", "volume_id": vol_id }),
    )
    .await;
    assert_eq!(s, 200);
    assert_eq!(snap["id"], snap2["id"]);

    // The snapshot is a golden (#111): sealed, so nothing can change what a
    // VolumeSnapshot holds, and what a restore clones from.
    let snap_backing = {
        let v1 = state.v1.lock().await;
        v1.snapshots[&snap_id].local_id.expect("a local volume's snapshot is engine-backed")
    };
    {
        let vm = state.volume_manager.lock().await;
        let sb = stormblock::volume::VolumeId(snap_backing);
        assert!(vm.is_sealed(&sb), "a VolumeSnapshot is a sealed golden");
        assert_eq!(vm.parent(&sb), Some(stormblock::volume::VolumeId(backing)));
        let sv = vm.get_volume(&sb).unwrap();
        assert!(sv.write(0, &vec![0xEE_u8; SLOT as usize]).await.is_err(), "a snapshot refuses writes");
    }

    // Clone from the snapshot (the M2 clone-and-attach disk half).
    let mut clone_req = create_req("agent-fork-1", 1 << 20, 0);
    clone_req["source"] = json!({ "kind": "snapshot", "id": snap_id });
    let (s, clone) = post(&c, format!("{base}/v1/volumes"), clone_req).await;
    assert_eq!(s, 200, "{clone}");
    assert_ne!(clone["id"], v["id"]);

    // Diverge the parent; the clone must keep the frozen data.
    engine_vol.write(0, &vec![0xBB_u8; SLOT as usize]).await.unwrap();
    let clone_backing = {
        let v1 = state.v1.lock().await;
        v1.volumes[clone["id"].as_str().unwrap()].local_id.unwrap()
    };
    let clone_vol = {
        let vm = state.volume_manager.lock().await;
        vm.get_volume(&stormblock::volume::VolumeId(clone_backing)).unwrap()
    };
    let mut buf = vec![0u8; SLOT as usize];
    clone_vol.read(0, &mut buf).await.unwrap();
    assert!(buf.iter().all(|&b| b == 0xAA), "clone must not see parent's new writes");

    // Idempotent snapshot delete.
    let del = |id: String| {
        let c = c.clone();
        let base = base.clone();
        async move {
            c.delete(format!("{base}/v1/snapshots/{id}"))
                .send()
                .await
                .unwrap()
                .status()
                .as_u16()
        }
    };
    {
        let vm = state.volume_manager.lock().await;
        assert_eq!(
            vm.parent(&stormblock::volume::VolumeId(clone_backing)),
            Some(stormblock::volume::VolumeId(snap_backing)),
            "a restore is a CoW clone of the snapshot"
        );
    }
    assert_eq!(del(snap_id.clone()).await, 200);
    assert_eq!(del(snap_id).await, 200);

    // Deleting the VolumeSnapshot leaves what was restored from it whole.
    let mut buf = vec![0u8; SLOT as usize];
    clone_vol.read(0, &mut buf).await.unwrap();
    assert!(buf.iter().all(|&b| b == 0xAA), "a restored volume outlives its snapshot");

    server.abort();
}

/// The container-restart shape: clone a golden image, let it diverge, reset it
/// back. The volume keeps its identity and the golden image is untouched.
#[tokio::test]
async fn v1_reset_discards_divergence_without_recreating_the_volume() {
    let dir = TempDir::new().unwrap();
    let state = setup_state(&dir).await;
    let (base, server) = start_server(state.clone()).await;
    let c = reqwest::Client::new();

    // Golden image with data in it.
    let (s, golden) = post(&c, format!("{base}/v1/volumes"), create_req("golden", 1 << 20, 0)).await;
    assert_eq!(s, 200, "{golden}");
    let golden_id = golden["id"].as_str().unwrap().to_string();

    let golden_backing = {
        let v1 = state.v1.lock().await;
        v1.volumes[&golden_id].local_id.unwrap()
    };
    let golden_vol = {
        let vm = state.volume_manager.lock().await;
        vm.get_volume(&stormblock::volume::VolumeId(golden_backing)).unwrap()
    };
    golden_vol.write(0, &vec![0xAA_u8; SLOT as usize]).await.unwrap();

    // Clone it, the way a container instance would.
    let mut clone_req = create_req("container-1", 1 << 20, 0);
    clone_req["source"] = json!({ "kind": "volume", "id": golden_id });
    let (s, clone) = post(&c, format!("{base}/v1/volumes"), clone_req).await;
    assert_eq!(s, 200, "{clone}");
    let clone_id = clone["id"].as_str().unwrap().to_string();

    let clone_vol = {
        let v1 = state.v1.lock().await;
        let backing = v1.volumes[&clone_id].local_id.unwrap();
        drop(v1);
        let vm = state.volume_manager.lock().await;
        vm.get_volume(&stormblock::volume::VolumeId(backing)).unwrap()
    };

    // The container writes.
    clone_vol.write(0, &vec![0xBB_u8; SLOT as usize]).await.unwrap();
    let mut buf = vec![0u8; SLOT as usize];
    clone_vol.read(0, &mut buf).await.unwrap();
    assert!(buf.iter().all(|&b| b == 0xBB));

    // Container restarts: squash divergence.
    let (s, stats) = post(&c, format!("{base}/v1/volumes/{clone_id}/reset"), json!({})).await;
    assert_eq!(s, 200, "{stats}");
    assert_eq!(stats["freed_extents"], 1, "only the written extent cost anything");
    assert_eq!(stats["restored_extents"], 1);

    // Same volume id, golden contents back.
    clone_vol.read(0, &mut buf).await.unwrap();
    assert!(buf.iter().all(|&b| b == 0xAA), "reset restores the golden image");

    // Golden image itself is untouched, and a post-reset write still copies.
    clone_vol.write(0, &vec![0xCC_u8; SLOT as usize]).await.unwrap();
    golden_vol.read(0, &mut buf).await.unwrap();
    assert!(buf.iter().all(|&b| b == 0xAA), "golden must survive a post-reset write");

    // Resetting a volume that was not cloned is a conflict, not a crash.
    let (s, _) = post(&c, format!("{base}/v1/volumes/{golden_id}/reset"), json!({})).await;
    assert_eq!(s, 409, "a volume with no source cannot be reset");

    // Resetting while attached is refused — contents cannot change under a host.
    let (s, _) = post(
        &c,
        format!("{base}/v1/volumes/{clone_id}/attach"),
        json!({ "node": "w1", "mode": "read_write" }),
    )
    .await;
    assert_eq!(s, 200);
    let (s, _) = post(&c, format!("{base}/v1/volumes/{clone_id}/reset"), json!({})).await;
    assert_eq!(s, 409, "reset must be refused while attached");

    server.abort();
}

#[tokio::test]
async fn v1_group_snapshot_is_atomic_and_idempotent() {
    let dir = TempDir::new().unwrap();
    let state = setup_state(&dir).await;
    let (base, server) = start_server(state.clone()).await;
    let c = reqwest::Client::new();

    let (_, a) = post(&c, format!("{base}/v1/volumes"), create_req("data", 1 << 20, 0)).await;
    let (_, b) = post(&c, format!("{base}/v1/volumes"), create_req("wal", 1 << 20, 0)).await;

    let (s, g1) = post(
        &c,
        format!("{base}/v1/group-snapshots"),
        json!({ "name": "backup-1", "volume_ids": [a["id"], b["id"]] }),
    )
    .await;
    assert_eq!(s, 200, "{g1}");
    let snaps = g1["snapshots"].as_array().unwrap();
    assert_eq!(snaps.len(), 2);
    // Single consistency point.
    assert_eq!(snaps[0]["created_at_ms"], snaps[1]["created_at_ms"]);
    assert_eq!(snaps[0]["group_snapshot_id"], g1["id"]);
    // Every member is a sealed golden (#111).
    {
        let v1 = state.v1.lock().await;
        let vm = state.volume_manager.lock().await;
        for m in snaps {
            let local = v1.snapshots[m["id"].as_str().unwrap()].local_id.expect("engine-backed");
            assert!(vm.is_sealed(&stormblock::volume::VolumeId(local)), "group member is sealed");
        }
    }

    // Idempotent by name.
    let (s, g2) = post(
        &c,
        format!("{base}/v1/group-snapshots"),
        json!({ "name": "backup-1", "volume_ids": [a["id"], b["id"]] }),
    )
    .await;
    assert_eq!(s, 200);
    assert_eq!(g1["id"], g2["id"]);

    // Delete removes member snapshots too.
    let gid = g1["id"].as_str().unwrap();
    let s = c
        .delete(format!("{base}/v1/group-snapshots/{gid}"))
        .send()
        .await
        .unwrap()
        .status()
        .as_u16();
    assert_eq!(s, 200);
    let listed: Vec<Value> = c
        .get(format!("{base}/v1/snapshots"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(listed.is_empty());

    server.abort();
}

#[tokio::test]
async fn v1_capacity_topology_and_delete_idempotency() {
    let dir = TempDir::new().unwrap();
    let state = setup_state(&dir).await;
    let (base, server) = start_server(state).await;
    let c = reqwest::Client::new();

    // Local node reported live from the slab registry with topology labels.
    let nodes: Vec<Value> = c
        .get(format!("{base}/v1/nodes/capacity"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let w1 = nodes.iter().find(|n| n["node"] == "w1").expect("local node listed");
    assert!(w1["total_bytes"].as_u64().unwrap() > 0);
    assert!(w1["free_bytes"].as_u64().unwrap() > 0);
    assert_eq!(w1["topology"]["zone"], "z1");

    let one: Value = c
        .get(format!("{base}/v1/nodes/w1/capacity"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(one["node"], "w1");

    let s = c
        .get(format!("{base}/v1/nodes/nope/capacity"))
        .send()
        .await
        .unwrap()
        .status()
        .as_u16();
    assert_eq!(s, 404);

    // DELETE of an absent volume succeeds; detach replays are no-ops.
    let s = c
        .delete(format!("{base}/v1/volumes/vol-never-existed"))
        .send()
        .await
        .unwrap()
        .status()
        .as_u16();
    assert_eq!(s, 200);
    let (s, _) = post(
        &c,
        format!("{base}/v1/volumes/vol-never-existed/detach"),
        json!({ "node": "w1" }),
    )
    .await;
    assert_eq!(s, 200);

    server.abort();
}

#[tokio::test]
async fn v1_bearer_auth_enforced_when_configured() {
    let dir = TempDir::new().unwrap();
    let devices = common::create_file_devices(&dir, 2, 16 * 1024 * 1024).await;
    let array = RaidArray::create(RaidLevel::Raid1, devices, None).await.unwrap();
    let array_id = array.array_id();
    let mut vm = VolumeManager::new(SLOT);
    vm.add_backing_device(array_id, Arc::new(array)).await;

    let mut config = StormBlockConfig::default();
    config.management.node_name = Some("w1".to_string());
    config.management.api_token = Some("sekrit".to_string());
    let slab_registry = vm.registry().clone();
    let gem = vm.gem().clone();
    let state = Arc::new(AppState::new(config, vm, slab_registry, gem));
    let (base, server) = start_server(state).await;
    let c = reqwest::Client::new();

    let s = c
        .get(format!("{base}/v1/volumes"))
        .send()
        .await
        .unwrap()
        .status()
        .as_u16();
    assert_eq!(s, 401);

    let s = c
        .get(format!("{base}/v1/volumes"))
        .bearer_auth("wrong")
        .send()
        .await
        .unwrap()
        .status()
        .as_u16();
    assert_eq!(s, 401);

    let s = c
        .get(format!("{base}/v1/volumes"))
        .bearer_auth("sekrit")
        .send()
        .await
        .unwrap()
        .status()
        .as_u16();
    assert_eq!(s, 200);

    // And the engine's own surface with it (#107). It used to stay open while
    // /v1 was guarded, which is worse than neither being guarded: the token in
    // the config made the whole node read as closed.
    let s = c
        .get(format!("{base}/api/v1/volumes"))
        .send()
        .await
        .unwrap()
        .status()
        .as_u16();
    assert_eq!(s, 401);

    let s = c
        .get(format!("{base}/api/v1/volumes"))
        .bearer_auth("sekrit")
        .send()
        .await
        .unwrap()
        .status()
        .as_u16();
    assert_eq!(s, 200);

    // The probe an initramfs uses to find an appliance answers without one —
    // a 401 there is indistinguishable from "not an appliance" and drops a
    // booting node to a shell.
    let health = c.get(format!("{base}/api/v1/health")).send().await.unwrap();
    assert_eq!(health.status().as_u16(), 200);
    let body: serde_json::Value = health.json().await.unwrap();
    assert_eq!(body["auth"], "required");

    server.abort();
}

/// A VM's disks are engine volumes made through `/api/v1`; a group snapshot of
/// them through `/v1` is one point in time across both, keeps every identity
/// (the GPT disk GUID included), and restores through `source: snapshot`
/// (#130, stormvm#28).
#[tokio::test]
async fn v1_group_snapshot_of_engine_volumes_is_one_point_in_time() {
    use stormblock::pallet::Gpt;
    use stormblock::volume::VolumeId as Vid;
    const MIB: u64 = 1 << 20;

    let dir = TempDir::new().unwrap();
    let state = setup_state(&dir).await;
    let (root, seed) = {
        let mut vm = state.volume_manager.lock().await;
        let root = vm.create_volume_any("vm-1-root", 2 * MIB).await.unwrap();
        let seed = vm.create_volume_any("vm-1-seed", MIB).await.unwrap();
        (root, seed)
    };
    let (rv, sv) = {
        let vm = state.volume_manager.lock().await;
        (vm.get_volume(&root).unwrap(), vm.get_volume(&seed).unwrap())
    };
    // The root disk carries a GPT, the seed a pattern.
    let gpt = Gpt::create_for(512, 2 * MIB);
    let (head, tail) = gpt.render();
    rv.write(0, &head).await.unwrap();
    rv.write(gpt.tail_offset(), &tail).await.unwrap();
    rv.write(MIB, &vec![0x11; 4096]).await.unwrap();
    sv.write(0, &vec![0x5A; 4096]).await.unwrap();
    let guid_at = |b: &[u8]| b[512 + 56..512 + 72].to_vec();
    let guid = guid_at(&head);

    let (base, server) = start_server(state.clone()).await;
    let c = reqwest::Client::new();
    // By engine id and by engine name.
    let (s, g) = post(
        &c,
        format!("{base}/v1/group-snapshots"),
        json!({ "name": "vm-1-snap", "volume_ids": [root.0.to_string(), "vm-1-seed"] }),
    )
    .await;
    assert_eq!(s, 200, "{g}");
    assert_eq!(g["ready"], true, "{g}");
    let snaps = g["snapshots"].as_array().unwrap().clone();
    assert_eq!(snaps.len(), 2);
    assert!(snaps.iter().all(|m| m["ready"] == true));
    assert_eq!(snaps[0]["source_volume_id"], root.0.to_string());
    assert_eq!(snaps[1]["source_volume_id"], "vm-1-seed");
    assert_eq!(snaps[0]["size_bytes"], 2 * MIB);

    // The guest keeps writing; the snapshot does not move.
    rv.write(MIB, &vec![0x22; 4096]).await.unwrap();
    sv.write(0, &vec![0x6B; 4096]).await.unwrap();

    let local = |i: usize| {
        let st = state.clone();
        let id = snaps[i]["id"].as_str().unwrap().to_string();
        async move { st.v1.lock().await.snapshots[&id].local_id.expect("engine-backed") }
    };
    let (sroot, sseed) = (local(0).await, local(1).await);
    let read = |id: uuid::Uuid, off: u64, len: usize| {
        let st = state.clone();
        async move {
            let v = st.volume_manager.lock().await.get_volume(&Vid(id)).unwrap();
            let mut b = vec![0u8; len];
            v.read(off, &mut b).await.unwrap();
            b
        }
    };
    assert!(read(sroot, MIB, 4096).await.iter().all(|&x| x == 0x11), "root at the snapshot's point");
    assert!(read(sseed, 0, 4096).await.iter().all(|&x| x == 0x5A), "seed at the same point");
    assert_eq!(guid_at(&read(sroot, 0, 1024).await), guid, "the disk GUID is not restamped");
    assert!(state.volume_manager.lock().await.is_sealed(&Vid(sroot)), "a snapshot is a golden");

    // Restore: a new /v1 volume from the seed's snapshot holds its data.
    let (s, v) = post(
        &c,
        format!("{base}/v1/volumes"),
        json!({
            "name": "vm-1-seed-restored",
            "size_bytes": MIB,
            "replica_tier": { "slaves": 0 },
            "source": { "kind": "snapshot", "id": snaps[1]["id"] },
        }),
    )
    .await;
    assert_eq!(s, 200, "{v}");
    let restored = state.v1.lock().await.volumes[v["id"].as_str().unwrap()].local_id.unwrap();
    assert!(read(restored, 0, 4096).await.iter().all(|&x| x == 0x5A));

    // A single snapshot by engine name too.
    let (s, one) = post(
        &c,
        format!("{base}/v1/snapshots"),
        json!({ "name": "seed-now", "volume_id": "vm-1-seed" }),
    )
    .await;
    assert_eq!(s, 200, "{one}");
    assert_eq!(one["ready"], true);

    // Unknown is still a 404.
    let (s, e) = post(
        &c,
        format!("{base}/v1/group-snapshots"),
        json!({ "name": "nope", "volume_ids": ["no-such-volume"] }),
    )
    .await;
    assert_eq!(s, 404, "{e}");

    server.abort();
}

/// A volume mastered on another node has nothing here to copy: its snapshot
/// is not ready, and neither is a group holding it (#130).
#[tokio::test]
async fn v1_snapshot_of_a_remote_master_is_not_ready() {
    let dir = TempDir::new().unwrap();
    let state = setup_state(&dir).await;
    state.v1.lock().await.add_node("w2", 100 << 30, Default::default());
    let (base, server) = start_server(state).await;
    let c = reqwest::Client::new();

    let mut req = create_req("remote", 1 << 20, 0);
    req["master_node"] = json!("w2");
    let (s, v) = post(&c, format!("{base}/v1/volumes"), req).await;
    assert_eq!(s, 200, "{v}");
    let (_, here) = post(&c, format!("{base}/v1/volumes"), create_req("here", 1 << 20, 0)).await;

    let (s, snap) = post(&c, format!("{base}/v1/snapshots"), json!({ "name": "r", "volume_id": v["id"] })).await;
    assert_eq!(s, 200, "{snap}");
    assert_eq!(snap["ready"], false);

    let (s, g) = post(
        &c,
        format!("{base}/v1/group-snapshots"),
        json!({ "name": "mixed", "volume_ids": [here["id"], v["id"]] }),
    )
    .await;
    assert_eq!(s, 200, "{g}");
    assert_eq!(g["ready"], false);
    assert_eq!(g["snapshots"][0]["ready"], true);
    assert_eq!(g["snapshots"][1]["ready"], false);

    server.abort();
}

/// #232: nothing in the engine encrypts, so `encrypted: true` is refused —
/// 422 `unsupported`, nothing created — rather than stored and reported on a
/// volume that holds plaintext. Not even an existing volume of the name is
/// handed back as the answer.
#[tokio::test]
async fn v1_encrypted_true_is_refused_and_creates_nothing() {
    let dir = TempDir::new().unwrap();
    let state = setup_state(&dir).await;
    let (base, server) = start_server(state.clone()).await;
    let client = reqwest::Client::new();

    let mut req = create_req("secret", 16 * 1024 * 1024, 0);
    req["encrypted"] = json!(true);
    let (status, body) = post(&client, format!("{base}/v1/volumes"), req.clone()).await;
    assert_eq!(status, 422, "{body}");
    assert_eq!(body["code"], "unsupported", "{body}");
    assert!(body["message"].as_str().unwrap().contains("does not encrypt"), "{body}");
    let list: Value = client.get(format!("{base}/v1/volumes")).send().await.unwrap().json().await.unwrap();
    assert!(!list.to_string().contains("secret"), "nothing created: {list}");
    assert!(
        state.volume_manager.lock().await.find_volume("secret").await.is_none(),
        "no engine volume behind it"
    );

    // The same name without encryption is created, says false…
    let (status, body) =
        post(&client, format!("{base}/v1/volumes"), create_req("secret", 16 * 1024 * 1024, 0)).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["encrypted"], false);
    // …and asking for it encrypted again is still refused, not idempotently
    // answered with the plaintext one.
    let (status, body) = post(&client, format!("{base}/v1/volumes"), req).await;
    assert_eq!(status, 422, "{body}");

    // `encrypted: false` (what the contract's create fixture sends) works.
    let mut plain = create_req("plain", 16 * 1024 * 1024, 0);
    plain["encrypted"] = json!(false);
    let (status, body) = post(&client, format!("{base}/v1/volumes"), plain).await;
    assert_eq!(status, 200, "{body}");
    server.abort();
}

/// A volume an earlier engine recorded `encrypted: true` is reported false
/// after a restart (#232): it never was encrypted.
#[tokio::test]
async fn v1_a_volume_recorded_encrypted_reads_back_false() {
    let dir = TempDir::new().unwrap();
    let data = dir.path().join("engine");
    std::fs::create_dir_all(&data).unwrap();
    let mut config = StormBlockConfig::default();
    config.management.node_name = Some("w1".to_string());
    config.management.data_dir = Some(data.display().to_string());

    // What an older engine left: the contract's volume, encrypted: true.
    use stormblock::mgmt::api::v1::{V1State, Volume, VolumeRec};
    let vol: Volume =
        serde_json::from_str(include_str!("../../contract/volume.json")).expect("the contract's volume");
    assert!(vol.encrypted, "the fixture says encrypted");
    let id = vol.id.clone();
    let mut old = V1State::default();
    old.volumes.insert(id.clone(), VolumeRec { vol, local_id: None, source_local: None });
    std::fs::write(data.join("v1_state.json"), serde_json::to_vec(&old).unwrap()).unwrap();

    let again = V1State::from_config(&config);
    let v = &again.volumes.get(&id).expect("restored").vol;
    assert!(!v.encrypted, "reported as it is: not encrypted");
}

/// Two drives, each its own failure domain: a mirror of two places, one of
/// three cannot.
async fn setup_two_drives(dir: &TempDir) -> Arc<AppState> {
    let devices = common::create_file_devices(dir, 2, 64 * 1024 * 1024).await;
    let mut vm = VolumeManager::new(SLOT);
    for d in devices {
        vm.add_backing_device(stormblock::raid::RaidArrayId(uuid::Uuid::new_v4()), d).await;
    }
    let mut config = StormBlockConfig::default();
    config.management.node_name = Some("w1".to_string());
    config.management.ublk_transport = false;
    config.management.data_dir = Some(dir.path().join("data").display().to_string());
    std::fs::create_dir_all(dir.path().join("data")).unwrap();
    let slab_registry = vm.registry().clone();
    let gem = vm.gem().clone();
    Arc::new(AppState::new(config, vm, slab_registry, gem))
}

/// #151: a `/v1` claim carries its StorageClass's redundancy, spread and
/// tier; it is placed by them, or refused (409) the way `/api/v1` refuses
/// it. A size-class blank minted per policy hands the policy to every claim
/// cloned from it, and a claim naming another policy for a clone is refused.
#[tokio::test]
async fn v1_create_takes_redundancy_spread_and_tier_and_blanks_carry_theirs() {
    let dir = TempDir::new().unwrap();
    let state = setup_two_drives(&dir).await;
    let (base, server) = start_server(state.clone()).await;
    let c = reqwest::Client::new();
    let backing = |name: &'static str| {
        let state = state.clone();
        async move {
            let vm = state.volume_manager.lock().await;
            let id = vm.find_volume(name).await.expect("the backing volume");
            vm.get_volume_handle(&id).unwrap()
        }
    };

    let mut req = create_req("pvc-mirror", 1 << 20, 0);
    req["redundancy"] = json!("mirror");
    req["spread"] = json!("drive");
    req["tier"] = json!("cold");
    let (s, v) = post(&c, format!("{base}/v1/volumes"), req).await;
    assert_eq!(s, 200, "{v}");
    let h = backing("pvc-mirror").await;
    assert_eq!(h.redundancy().spelling(), "mirror:2", "the claim's policy, not none");
    assert_eq!(h.preferred_tier(), stormblock::placement::topology::StorageTier::Cold);
    // Writes land on both drives.
    h.write(0, &[9u8; 4096]).await.unwrap();
    let health = h.health().await;
    assert_eq!((health.extents, health.legs_expected, health.legs_missing), (1, 2, 0), "{health:?}");

    // Three copies on two drives: refused, as /api/v1 refuses it.
    let mut req = create_req("pvc-three", 1 << 20, 0);
    req["redundancy"] = json!("mirror:3");
    let (s, e) = post(&c, format!("{base}/v1/volumes"), req).await;
    assert_eq!(s, 409, "{e}");
    assert_eq!(e["code"], "conflict");
    assert!(state.volume_manager.lock().await.find_volume("pvc-three").await.is_none(), "nothing left behind");
    // Malformed: 400.
    for (r, sp, t) in [("mirror:2@shelf", Some("rack"), None), ("bogus", None, None), ("mirror", None, Some("lukewarm"))] {
        let mut req = create_req("pvc-bad", 1 << 20, 0);
        req["redundancy"] = json!(r);
        if let Some(sp) = sp {
            req["spread"] = json!(sp);
        }
        if let Some(t) = t {
            req["tier"] = json!(t);
        }
        let (s, e) = post(&c, format!("{base}/v1/volumes"), req).await;
        assert_eq!(s, 400, "{r} {sp:?} {t:?}: {e}");
    }

    // A size-class blank per policy, and a claim cloned from it.
    let (s, t) = post(
        &c,
        format!("{base}/api/v1/fstemplates"),
        json!({"name": "pvc-ext4j-64m-mirror2-drive", "size": "64M", "redundancy": "mirror", "spread": "drive"}),
    )
    .await;
    assert!(s == 200 || s == 201, "{t}");
    let t = t["template"].clone();
    let tid = t["id"].as_str().unwrap().to_string();
    let (s, cl) = post(&c, format!("{base}/api/v1/fstemplates/{tid}/clone"), json!({"name": "claim-1"})).await;
    assert!(s == 200 || s == 201, "{cl}");
    assert_eq!(backing("claim-1").await.redundancy().spelling(), "mirror:2", "the blank's policy");
    // Through /v1 from the blank: the same policy is fine, another refused.
    let blank = t["sealed_volume_id"].as_str().map(str::to_string).unwrap_or(tid.clone());
    let mut req = create_req("claim-2", 64 << 20, 0);
    req["source"] = json!({"kind": "volume", "id": blank});
    req["redundancy"] = json!("mirror:2");
    let (s, v) = post(&c, format!("{base}/v1/volumes"), req).await;
    assert_eq!(s, 200, "{v}");
    assert_eq!(backing("claim-2").await.redundancy().spelling(), "mirror:2");
    let mut req = create_req("claim-3", 64 << 20, 0);
    req["source"] = json!({"kind": "volume", "id": blank});
    req["redundancy"] = json!("none");
    let (s, e) = post(&c, format!("{base}/v1/volumes"), req).await;
    assert_eq!(s, 409, "{e}");
    server.abort();
}
