//! Per-host NVMe/TCP subsystems, allowed hosts and DH-HMAC-CHAP (#210).
//!
//! pve connected to forge's :4420 with no arrangement and saw 71 namespaces.
//! These tests are the issue's "done when": a host that was given nothing
//! sees nothing, a host sees only what was attached to it, a golden is only
//! ever read-only and only to a named host, and a host that must prove a
//! secret cannot connect without it. Everything goes through the engine's
//! own HTTP surface and over real NVMe/TCP — the in-house initiator for data,
//! the test initiator for Connect statuses, discovery and identify.

use crate::common;
use crate::common::nvmeof_initiator::NvmeofInitiator;
use std::net::SocketAddr;
use std::sync::Arc;

use stormblock::drive::filedev::FileDevice;
use stormblock::drive::nvmeof_dev::{NvmeTcpSpec, NvmeofDevice};
use stormblock::drive::BlockDevice;
use stormblock::mgmt::config::{NvmeofExportConfig, StormBlockConfig};
use stormblock::mgmt::AppState;
use stormblock::raid::RaidArrayId;
use stormblock::target::nvmeof::auth::DhchapKey;
use stormblock::target::nvmeof::{NvmeofConfig, NvmeofTarget};
use stormblock::target::reactor::{ReactorConfig, ReactorPool};
use stormblock::volume::{VolumeId, VolumeManager};

use tempfile::TempDir;
use tokio::net::TcpListener;
use uuid::Uuid;

const MIB: u64 = 1024 * 1024;
const SHARED: &str = "nqn.2026-09.test:shared";
const H1: &str = "nqn.2014-08.org.nvmexpress:uuid:11111111-1111-1111-1111-111111111111";
const H2: &str = "nqn.2014-08.org.nvmexpress:uuid:22222222-2222-2222-2222-222222222222";
/// Connect Invalid Host: SCT 1, SC 0x84.
const INVALID_HOST: u16 = 0x184;
const DNR: u16 = 0x4000;

struct Node {
    state: Arc<AppState>,
    api: String,
    nvme: SocketAddr,
    clone_a: Uuid,
    clone_b: Uuid,
    golden: Uuid,
    _server: tokio::task::JoinHandle<()>,
}

async fn start_target(state: &Arc<AppState>) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let target = Arc::new(NvmeofTarget::new(NvmeofConfig {
        listen_addr: addr,
        nqn: SHARED.into(),
        advertised_addr: Some(addr),
        ..Default::default()
    }));
    *state.nvmeof_target.write().await = Some(target.clone());
    // What the daemon does at startup, in its order.
    stormblock::mgmt::nvme_hosts::apply_shared_policy(state, &target);
    stormblock::mgmt::nvme_hosts::restore(state).await;
    stormblock::mgmt::api::exports::restore_exports(state).await;
    stormblock::mgmt::api::v1::restore_nvme_nsids(state).await;
    tokio::spawn(async move {
        let reactor = ReactorPool::new(&ReactorConfig { core_count: 1, pin_cores: false });
        let _ = target.run_with_listener(listener, &reactor).await;
    });
    common::wait_for_listener(addr).await;
    addr
}

async fn node(dir: &TempDir, allow_any_host: bool) -> Node {
    let mut config = StormBlockConfig::default();
    config.management.data_dir = Some(dir.path().to_string_lossy().to_string());
    config.nvmeof = Some(NvmeofExportConfig {
        listen_addr: "127.0.0.1:0".into(),
        nqn: SHARED.into(),
        export_drives: false,
        allow_any_host,
        allowed_hosts: Vec::new(),
        require_dhchap: false,
        require_tls: false,
        boothost_host_nqn: None,
    });
    let mut vm = VolumeManager::new(MIB);
    let array = RaidArrayId(Uuid::new_v4());
    let dev = FileDevice::open_with_capacity(dir.path().join("pool.bin").to_str().unwrap(), 256 * MIB)
        .await
        .unwrap();
    vm.add_backing_device(array, Arc::new(dev)).await;
    let clone_a = vm.create_volume("clone-a", 16 * MIB, array).await.unwrap().0;
    let clone_b = vm.create_volume("clone-b", 16 * MIB, array).await.unwrap().0;
    let golden = vm.create_volume("golden", 16 * MIB, array).await.unwrap().0;
    vm.seal_volume(VolumeId(golden), None).await.unwrap();
    let (reg, gem) = (vm.registry().clone(), vm.gem().clone());
    let mut st = AppState::new(config, vm, reg, gem);
    // Every boot claim releases the last one at once (no #97 grace).
    st.claim_grace = std::time::Duration::ZERO;
    let state = Arc::new(st);
    let nvme = start_target(&state).await;

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let http = listener.local_addr().unwrap();
    let router = stormblock::mgmt::api::router(state.clone());
    let server = tokio::spawn(async move {
        axum::serve(listener, router).await.unwrap();
    });
    common::wait_for_listener(http).await;
    Node { state, api: format!("http://{http}"), nvme, clone_a, clone_b, golden, _server: server }
}

async fn attach(n: &Node, vol: Uuid, body: serde_json::Value) -> (u16, serde_json::Value) {
    let resp = reqwest::Client::new()
        .post(format!("{}/api/v1/volumes/{vol}/attach", n.api))
        .json(&body)
        .send()
        .await
        .unwrap();
    let status = resp.status().as_u16();
    let v = resp.json::<serde_json::Value>().await.unwrap_or(serde_json::Value::Null);
    (status, v)
}

/// A controller as `host` on `subnqn`: the Connect's (dw0, status).
async fn connect_as(addr: SocketAddr, subnqn: &str, host: &str) -> (u32, u16, NvmeofInitiator) {
    let mut i = NvmeofInitiator::connect(addr).await.unwrap();
    i.ic_handshake().await.unwrap();
    let (dw0, status) = i.fabric_connect_raw(subnqn, host, 0).await.unwrap();
    (dw0, status, i)
}

/// The subsystem NQNs the discovery log page shows `host`.
async fn discover(addr: SocketAddr, host: &str) -> Vec<String> {
    let (_, status, mut i) = connect_as(addr, "nqn.2014-08.org.nvmexpress.discovery", host).await;
    assert_eq!(status, 0, "discovery is open to every host; what it lists is not");
    let page = i.get_log_page(0x70, 4096).await.unwrap();
    let numrec = u64::from_le_bytes(page[8..16].try_into().unwrap()) as usize;
    (0..numrec)
        .map(|k| {
            let e = &page[1024 + k * 1024..1024 + (k + 1) * 1024];
            let nqn = &e[256..512];
            String::from_utf8_lossy(&nqn[..nqn.iter().position(|b| *b == 0).unwrap_or(256)]).to_string()
        })
        .collect()
}

fn spec(addr: SocketAddr, nqn: &str, nsid: u32, host: &str, key: Option<DhchapKey>) -> NvmeTcpSpec {
    NvmeTcpSpec { addr: addr.to_string(), nqn: nqn.into(), nsid, host_nqn: Some(host.into()), dhchap: key, ..Default::default() }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_host_given_nothing_sees_nothing() {
    let dir = TempDir::new().unwrap();
    let n = node(&dir, false).await;
    // Something is served — to H1.
    let (s, _) = attach(&n, n.clone_a, serde_json::json!({"transport": "nvme-tcp", "host_nqn": H1})).await;
    assert_eq!(s, 200);

    // A stranger's discovery lists nothing, and the shared subsystem refuses it.
    assert!(discover(n.nvme, H2).await.is_empty());
    let (_, status, _) = connect_as(n.nvme, SHARED, H2).await;
    assert_eq!(status & !DNR, INVALID_HOST, "status {status:#x}");
    assert_ne!(status & DNR, 0, "a refusal is not worth retrying");
    // So does a subsystem it merely names.
    let (_, status, _) = connect_as(n.nvme, "nqn.2026-09.test:nothing", H2).await;
    assert_ne!(status, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_host_sees_only_what_was_attached_to_it() {
    let dir = TempDir::new().unwrap();
    let n = node(&dir, false).await;
    let (s, a) = attach(&n, n.clone_a, serde_json::json!({"transport": "nvme-tcp", "host_nqn": H1})).await;
    assert_eq!(s, 200, "{a}");
    let nqn = a["nqn"].as_str().unwrap().to_string();
    assert!(nqn.starts_with(&format!("{SHARED}:host:")), "{nqn}");
    assert_ne!(nqn, SHARED);
    assert_eq!(a["host_nqn"], H1);
    let nsid_a = a["nsid"].as_u64().unwrap() as u32;
    // Again: the same address (idempotent).
    let (_, again) = attach(&n, n.clone_a, serde_json::json!({"transport": "nvme-tcp", "host_nqn": H1})).await;
    assert_eq!((again["nqn"].as_str().unwrap(), again["nsid"].as_u64().unwrap() as u32), (nqn.as_str(), nsid_a));
    // A second volume for the same host lands beside it.
    let (_, b) = attach(&n, n.clone_b, serde_json::json!({"transport": "nvme-tcp", "host_nqn": H1})).await;
    assert_eq!(b["nqn"].as_str().unwrap(), nqn);
    assert_ne!(b["nsid"].as_u64().unwrap() as u32, nsid_a);

    // H1 finds exactly its own subsystem, and exactly those two namespaces.
    assert_eq!(discover(n.nvme, H1).await, vec![nqn.clone()]);
    let (_, status, mut i) = connect_as(n.nvme, &nqn, H1).await;
    assert_eq!(status, 0);
    let mut ns = i.active_namespaces().await.unwrap();
    ns.sort_unstable();
    assert_eq!(ns.len(), 2, "{ns:?}");

    // And reads back what it writes, through the engine's own initiator.
    let dev = NvmeofDevice::connect(&spec(n.nvme, &nqn, nsid_a, H1, None)).await.unwrap();
    let block = vec![0xA5u8; 4096];
    dev.write(0, &block).await.unwrap();
    dev.flush().await.unwrap();
    let mut back = vec![0u8; 4096];
    dev.read(0, &mut back).await.unwrap();
    assert_eq!(back, block);

    // H2 can neither reach H1's subsystem nor see it.
    let (_, status, _) = connect_as(n.nvme, &nqn, H2).await;
    assert_eq!(status & !DNR, INVALID_HOST);
    assert!(NvmeofDevice::connect(&spec(n.nvme, &nqn, nsid_a, H2, None)).await.is_err());
    assert!(discover(n.nvme, H2).await.is_empty());

    // Detached from H1, the subsystem goes with its last namespace.
    let c = reqwest::Client::new();
    for v in [n.clone_a, n.clone_b] {
        let r = c.delete(format!("{}/api/v1/volumes/{v}/attach?host_nqn={H1}", n.api)).send().await.unwrap();
        assert_eq!(r.status(), 200);
    }
    assert!(discover(n.nvme, H1).await.is_empty());
}

/// Connect Invalid Parameters: SCT 1, SC 0x82 (#818), never 0x180.
const INVALID_PARAMETERS: u16 = 0x182;

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_export_is_served_at_the_address_its_answer_names_the_moment_it_answers() {
    // #818: `POST /api/v1/exports` answers with the subsystem live and the
    // address to dial; an unknown subsystem is refused as Connect Invalid
    // Parameters at SUBNQN, a host not admitted as Invalid Host at HOSTNQN.
    let dir = TempDir::new().unwrap();
    let n = node(&dir, false).await;
    let r = reqwest::Client::new()
        .post(format!("{}/api/v1/exports", n.api))
        .json(&serde_json::json!({"volume_id": n.clone_a, "protocol": "nvmeof", "host_nqn": H1}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 201);
    let e: serde_json::Value = r.json().await.unwrap();
    let nqn = e["nqn"].as_str().unwrap().to_string();
    let traddr = e["traddr"].as_str().expect("the answer names the address to dial").to_string();
    let port = e["port"].as_u64().unwrap() as u16;
    assert_eq!(format!("{traddr}:{port}"), n.nvme.to_string(), "{e}");
    assert_eq!(e["portals"], serde_json::json!([n.nvme.to_string()]), "{e}");

    // No wait: the first Connect after the answer is taken.
    let at: SocketAddr = format!("{traddr}:{port}").parse().unwrap();
    let (_, status, _) = connect_as(at, &nqn, H1).await;
    assert_eq!(status, 0, "the subsystem the answer names is served at the address it names");

    // The record says the same, and so does the listing.
    let id = e["id"].as_str().unwrap();
    let g: serde_json::Value =
        reqwest::get(format!("{}/api/v1/exports/{id}", n.api)).await.unwrap().json().await.unwrap();
    assert_eq!((g["nqn"].as_str(), g["traddr"].as_str(), g["port"].as_u64()), (Some(nqn.as_str()), Some(traddr.as_str()), Some(port as u64)), "{g}");
    let l: serde_json::Value = reqwest::get(format!("{}/api/v1/exports", n.api)).await.unwrap().json().await.unwrap();
    assert_eq!(l["items"][0]["traddr"].as_str(), Some(traddr.as_str()), "{l}");

    // A subsystem nobody made: Invalid Parameters, the field SUBNQN.
    let (dw0, status, _) = connect_as(at, "nqn.2026-09.test:nothing", H1).await;
    assert_eq!(status & !DNR, INVALID_PARAMETERS, "status {status:#x}");
    assert_ne!(status & DNR, 0);
    assert_eq!(dw0, (1 << 16) | 256, "IATTR: in the Connect data; IPO: SUBNQN's offset");
    // A host it does not admit: Invalid Host, the field HOSTNQN.
    let (dw0, status, _) = connect_as(at, &nqn, H2).await;
    assert_eq!(status & !DNR, INVALID_HOST, "status {status:#x}");
    assert_eq!(dw0, (1 << 16) | 512);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_attach_that_names_no_host_is_refused_on_a_closed_node() {
    let dir = TempDir::new().unwrap();
    let n = node(&dir, false).await;
    let (s, v) = attach(&n, n.clone_a, serde_json::json!({"transport": "nvme-tcp"})).await;
    assert_eq!(s, 400, "{v}");
    assert!(v.to_string().contains("host_nqn"), "the refusal says what to send: {v}");
    let r = reqwest::Client::new()
        .post(format!("{}/api/v1/exports", n.api))
        .json(&serde_json::json!({"volume_id": n.clone_a, "protocol": "nvmeof"}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 400);
    // Not a host NQN at all.
    let (s, _) = attach(&n, n.clone_a, serde_json::json!({"transport": "nvme-tcp", "host_nqn": "pve"})).await;
    assert_eq!(s, 400);
    // Nothing got onto the shared subsystem on the way.
    let t = n.state.nvmeof_target.read().await.clone().unwrap();
    assert_eq!(t.namespace_count().await, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_golden_is_never_shared_and_only_ever_read_only() {
    let dir = TempDir::new().unwrap();
    // Even on a node that opens its shared subsystem to every host.
    let n = node(&dir, true).await;
    let (s, v) = attach(&n, n.golden, serde_json::json!({"transport": "nvme-tcp", "mode": "ro"})).await;
    assert_eq!(s, 400, "{v}");
    let r = reqwest::Client::new()
        .post(format!("{}/api/v1/exports", n.api))
        .json(&serde_json::json!({"volume_id": n.golden, "protocol": "nvmeof"}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 400);

    // To a named host, read-only: the helper that reads goldens.
    let r = reqwest::Client::new()
        .post(format!("{}/api/v1/exports", n.api))
        .json(&serde_json::json!({"volume_id": n.golden, "protocol": "nvmeof", "host_nqn": H1}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 201);
    let e: serde_json::Value = r.json().await.unwrap();
    let nqn = e["nqn"].as_str().unwrap().to_string();
    let nsid = e["nsid"].as_u64().unwrap() as u32;
    assert_eq!(e["port"].as_u64().unwrap() as u16, n.nvme.port());

    let (_, status, mut i) = connect_as(n.nvme, &nqn, H1).await;
    assert_eq!(status, 0);
    let id = i.identify_namespace(nsid).await.unwrap();
    assert_ne!(id[99] & 1, 0, "NSATTR says write-protected, so the host's block device is read-only");
    let dev = NvmeofDevice::connect(&spec(n.nvme, &nqn, nsid, H1, None)).await.unwrap();
    let mut buf = vec![0u8; 4096];
    dev.read(0, &mut buf).await.unwrap();
    assert!(dev.write(0, &vec![1u8; 4096]).await.is_err(), "a golden takes no write over the wire");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_host_with_a_secret_must_prove_it() {
    let dir = TempDir::new().unwrap();
    let n = node(&dir, false).await;
    let (s, a) = attach(&n, n.clone_a, serde_json::json!({"transport": "nvme-tcp", "host_nqn": H1, "dhchap": true})).await;
    assert_eq!(s, 200, "{a}");
    let secret = a["dhchap_secret"].as_str().expect("the attach hands the host its secret").to_string();
    assert!(secret.starts_with("DHHC-1:"));
    let nqn = a["nqn"].as_str().unwrap().to_string();
    let nsid = a["nsid"].as_u64().unwrap() as u32;
    let key = DhchapKey::parse(&secret).unwrap();

    // The Connect asks for authentication, and nothing else runs first.
    let (dw0, status, mut i) = connect_as(n.nvme, &nqn, H1).await;
    assert_eq!(status, 0);
    assert_ne!(dw0 & stormblock::target::nvmeof::CONNECT_AUTHREQ_ATR, 0);
    assert!(i.identify_controller().await.map(|d| d.is_empty()).unwrap_or(true), "no identify before auth");

    // With the secret: in, and data moves.
    let dev = NvmeofDevice::connect(&spec(n.nvme, &nqn, nsid, H1, Some(key.clone()))).await.unwrap();
    dev.write(0, &vec![7u8; 4096]).await.unwrap();
    let mut back = vec![0u8; 4096];
    dev.read(0, &mut back).await.unwrap();
    assert_eq!(back, vec![7u8; 4096]);

    // Without one, or with another: out. Saying H1's NQN is not enough.
    let e = NvmeofDevice::connect(&spec(n.nvme, &nqn, nsid, H1, None)).await.err().expect("no secret");
    assert!(e.to_string().contains("DH-HMAC-CHAP"), "{e}");
    assert!(NvmeofDevice::connect(&spec(n.nvme, &nqn, nsid, H1, Some(DhchapKey::generate()))).await.is_err());

    // A later attach without `dhchap` does not take the secret away.
    let (_, b) = attach(&n, n.clone_b, serde_json::json!({"transport": "nvme-tcp", "host_nqn": H1})).await;
    assert_eq!(b["dhchap_secret"].as_str(), Some(secret.as_str()));
    assert!(NvmeofDevice::connect(&spec(n.nvme, &nqn, b["nsid"].as_u64().unwrap() as u32, H1, None)).await.is_err());
}

/// An NQN and an NSID are an address a machine has written down: a restart
/// puts every host subsystem back, with the same numbers and the same hosts.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_restart_keeps_every_address_and_every_door() {
    let dir = TempDir::new().unwrap();
    let n = node(&dir, false).await;
    let (_, a) = attach(&n, n.clone_a, serde_json::json!({"transport": "nvme-tcp", "host_nqn": H1})).await;
    let (_, b) = attach(&n, n.clone_b, serde_json::json!({"transport": "nvme-tcp", "host_nqn": H2, "dhchap": true})).await;
    let secret = DhchapKey::parse(b["dhchap_secret"].as_str().unwrap()).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(dir.path().join("nvme_hosts.json")).unwrap().permissions().mode();
        assert_eq!(mode & 0o077, 0, "it holds secrets: {mode:o}");
    }
    let dev = NvmeofDevice::connect(&spec(n.nvme, a["nqn"].as_str().unwrap(), a["nsid"].as_u64().unwrap() as u32, H1, None))
        .await
        .unwrap();
    dev.write(4096, &vec![9u8; 4096]).await.unwrap();
    dev.flush().await.unwrap();
    drop(dev);

    // A new listener over the same engine state: what the daemon rebuilds.
    n.state.nvmeof_target.write().await.take();
    n.state.nvme_hosts.lock().await.subsystems.clear();
    let addr = start_target(&n.state).await;

    let dev = NvmeofDevice::connect(&spec(addr, a["nqn"].as_str().unwrap(), a["nsid"].as_u64().unwrap() as u32, H1, None))
        .await
        .unwrap();
    let mut back = vec![0u8; 4096];
    dev.read(4096, &mut back).await.unwrap();
    assert_eq!(back, vec![9u8; 4096]);
    let bn = b["nqn"].as_str().unwrap();
    let bs = b["nsid"].as_u64().unwrap() as u32;
    assert!(NvmeofDevice::connect(&spec(addr, bn, bs, H2, None)).await.is_err(), "the secret came back too");
    NvmeofDevice::connect(&spec(addr, bn, bs, H2, Some(secret))).await.unwrap();
    // And H2 still cannot reach H1's.
    let (_, status, _) = connect_as(addr, a["nqn"].as_str().unwrap(), H2).await;
    assert_eq!(status & !DNR, INVALID_HOST);
}

/// One volume is never two namespaces of one subsystem — the kernel's
/// "duplicate IDs in subsystem for nsid 3" — and an attach record survives a
/// restart at its NSID instead of being handed to another volume.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn one_volume_is_one_namespace_across_exports_attaches_and_restarts() {
    let dir = TempDir::new().unwrap();
    let n = node(&dir, true).await;
    let c = reqwest::Client::new();
    let e: serde_json::Value = c
        .post(format!("{}/api/v1/exports", n.api))
        .json(&serde_json::json!({"volume_id": n.clone_a, "protocol": "nvmeof"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let exported = e["nsid"].as_u64().unwrap();
    let (s, a) = attach(&n, n.clone_a, serde_json::json!({"transport": "nvme-tcp"})).await;
    assert_eq!(s, 200, "{a}");
    assert_eq!(a["nsid"].as_u64().unwrap(), exported, "the same volume, the same namespace");
    let (_, b) = attach(&n, n.clone_b, serde_json::json!({"transport": "nvme-tcp"})).await;
    let b_nsid = b["nsid"].as_u64().unwrap();
    let t = n.state.nvmeof_target.read().await.clone().unwrap();
    assert_eq!(t.namespace_count().await, 2);

    // Restart: both come back where they were, and nothing is doubled.
    n.state.nvmeof_target.write().await.take();
    let addr = start_target(&n.state).await;
    let t = n.state.nvmeof_target.read().await.clone().unwrap();
    assert_eq!(t.namespace_count().await, 2);
    assert_eq!(t.default_subsystem().nsid_of(n.clone_b).await, Some(b_nsid as u32));
    assert_eq!(t.default_subsystem().nsid_of(n.clone_a).await, Some(exported as u32));
    let (_, status, _) = connect_as(addr, SHARED, H2).await;
    assert_eq!(status, 0, "this node opened its shared subsystem on purpose");
}

/// The duplicate-ID guard at the target itself.
#[tokio::test]
async fn a_subsystem_never_holds_one_device_twice() {
    let dir = TempDir::new().unwrap();
    let dev: Arc<dyn BlockDevice> = Arc::new(
        FileDevice::open_with_capacity(dir.path().join("d.bin").to_str().unwrap(), 4 * MIB).await.unwrap(),
    );
    let t = NvmeofTarget::new(NvmeofConfig::default());
    let sub = t.default_subsystem();
    assert_eq!(sub.add_namespace_next(dev.clone(), false).await, 1);
    assert_eq!(sub.add_namespace_next(dev.clone(), false).await, 1);
    assert!(!sub.add_namespace_at(3, dev.clone(), false).await, "not a second NSID for it");
    assert!(sub.add_namespace_at(1, dev, false).await, "its own NSID again is fine");
    assert_eq!(sub.namespace_count().await, 1);
}

/// A boot claim serves the machine's clone to that machine alone, from its
/// own subsystem, under the host NQN its firmware composes from the name the
/// reply gives (`nqn.2026-09.lo.storm:host-<name>`) — no firmware change —
/// and never the golden it was cloned from. The next boot's clone replaces
/// the last one there.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_boot_claim_is_served_to_that_machine_alone() {
    let dir = TempDir::new().unwrap();
    let n = node(&dir, false).await;
    let c = reqwest::Client::new();
    let r = c
        .post(format!("{}/api/v1/synonyms", n.api))
        .json(&serde_json::json!({"namespace": "boothost", "name": "server1", "volume": n.golden.to_string()}))
        .send()
        .await
        .unwrap();
    assert!(r.status().is_success(), "{}", r.status());
    let claim = |c: reqwest::Client, api: String| async move {
        let r = c.post(format!("{api}/api/v1/synonyms/boothost/server1/claim")).json(&serde_json::json!({})).send().await.unwrap();
        assert_eq!(r.status(), 201);
        r.json::<serde_json::Value>().await.unwrap()
    };
    let first = claim(c.clone(), n.api.clone()).await;
    let at = &first["attach"];
    let nqn = at["nqn"].as_str().expect("a claim answers where to attach").to_string();
    assert_eq!(nqn, format!("{SHARED}:host:server1"));
    assert_eq!(at["port"].as_u64().unwrap() as u16, n.nvme.port());
    let me = "nqn.2026-09.lo.storm:host-server1";
    assert!(at["host_nqns"].as_array().unwrap().iter().any(|h| h == me), "{at}");

    // The machine sees its clone, and only its clone.
    assert_eq!(discover(n.nvme, me).await, vec![nqn.clone()]);
    let (_, status, mut i) = connect_as(n.nvme, &nqn, me).await;
    assert_eq!(status, 0);
    assert_eq!(i.active_namespaces().await.unwrap(), vec![at["nsid"].as_u64().unwrap() as u32]);
    let dev = NvmeofDevice::connect(&spec(n.nvme, &nqn, at["nsid"].as_u64().unwrap() as u32, me, None)).await.unwrap();
    assert_eq!(dev.capacity_bytes(), 16 * MIB);
    drop(dev);
    // Another machine does not.
    let (_, status, _) = connect_as(n.nvme, &nqn, "nqn.2026-09.lo.storm:host-server2").await;
    assert_eq!(status & !DNR, INVALID_HOST);
    assert!(discover(n.nvme, "nqn.2026-09.lo.storm:host-server2").await.is_empty());

    // Next boot: a fresh clone in the same place, the old one gone from it.
    let second = claim(c, n.api.clone()).await;
    assert_eq!(second["attach"]["nqn"].as_str().unwrap(), nqn);
    let (_, _, mut i) = connect_as(n.nvme, &nqn, me).await;
    assert_eq!(i.active_namespaces().await.unwrap(), vec![second["attach"]["nsid"].as_u64().unwrap() as u32]);
    let t = n.state.nvmeof_target.read().await.clone().unwrap();
    assert_eq!(t.namespace_count().await, 0, "nothing on the shared subsystem");
}

/// The namespace a host's subsystem serves `vol` at, if it does.
async fn served_at(n: &Node, nqn: &str, vol: Uuid) -> Option<u32> {
    let t = n.state.nvmeof_target.read().await.clone().unwrap();
    match t.subsystem(nqn) {
        Some(s) => s.nsid_of(vol).await,
        None => None,
    }
}

async fn detach(n: &Node, vol: Uuid, query: &str) -> serde_json::Value {
    reqwest::Client::new()
        .delete(format!("{}/api/v1/volumes/{vol}/attach?{query}", n.api))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap()
}

/// Two builds on one build box read the same input golden (#276): one
/// volume is one namespace of the host's subsystem, and the first job to
/// finish must not take it from the second.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn one_job_detaching_leaves_the_namespace_to_the_other() {
    let dir = TempDir::new().unwrap();
    let n = node(&dir, false).await;
    let body = |holder: &str| serde_json::json!({"transport": "nvme-tcp", "host_nqn": H1, "mode": "ro", "holder": holder});
    let (s, a) = attach(&n, n.golden, body("job-a")).await;
    assert_eq!(s, 200, "{a}");
    let (s, b) = attach(&n, n.golden, body("job-b")).await;
    assert_eq!(s, 200, "{b}");
    assert_eq!(a["nsid"], b["nsid"], "one volume, one namespace, one NSID");
    let nqn = a["nqn"].as_str().unwrap().to_string();
    let nsid = a["nsid"].as_u64().unwrap() as u32;

    // Job A is done.
    let r = detach(&n, n.golden, &format!("host_nqn={H1}&holder=job-a")).await;
    assert_eq!(r["namespace_removed"], false, "{r}");
    assert_eq!(served_at(&n, &nqn, n.golden).await, Some(nsid), "job B still has it");
    let dev = NvmeofDevice::connect(&spec(n.nvme, &nqn, nsid, H1, None)).await.unwrap();
    let mut buf = vec![0u8; 4096];
    dev.read(0, &mut buf).await.expect("job B reads its input after job A detached");
    drop(dev);

    // Job B is done too: now it goes.
    let r = detach(&n, n.golden, &format!("host_nqn={H1}&holder=job-b")).await;
    assert_eq!(r["namespace_removed"], true, "{r}");
    assert_eq!(served_at(&n, &nqn, n.golden).await, None);

    // No holder named: the anonymous one, as before — attach, detach, gone.
    let (_, c) = attach(&n, n.golden, serde_json::json!({"transport": "nvme-tcp", "host_nqn": H1, "mode": "ro"})).await;
    let nqn = c["nqn"].as_str().unwrap().to_string();
    assert!(served_at(&n, &nqn, n.golden).await.is_some());
    let r = detach(&n, n.golden, &format!("host_nqn={H1}")).await;
    assert_eq!(r["namespace_removed"], true, "{r}");
}

/// Two exports of one volume to one host hold it each (#276): deleting one
/// leaves the other's namespace served.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_export_holds_its_namespace_until_it_is_deleted() {
    let dir = TempDir::new().unwrap();
    let n = node(&dir, false).await;
    let c = reqwest::Client::new();
    let mut ids = Vec::new();
    let mut nqn = String::new();
    for _ in 0..2 {
        let r = c
            .post(format!("{}/api/v1/exports", n.api))
            .json(&serde_json::json!({"volume_id": n.golden, "protocol": "nvmeof", "host_nqn": H1}))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 201);
        let e: serde_json::Value = r.json().await.unwrap();
        nqn = e["nqn"].as_str().unwrap().to_string();
        ids.push(e["id"].as_str().unwrap().to_string());
    }
    let r = c.delete(format!("{}/api/v1/exports/{}", n.api, ids[0])).send().await.unwrap();
    assert!(r.status().is_success(), "{}", r.status());
    assert!(served_at(&n, &nqn, n.golden).await.is_some(), "the other export still has it");
    let r = c.delete(format!("{}/api/v1/exports/{}", n.api, ids[1])).send().await.unwrap();
    assert!(r.status().is_success());
    assert_eq!(served_at(&n, &nqn, n.golden).await, None);
}

/// A connection the target serves is counted when it opens and when it
/// closes, with the reason (#276).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn connections_are_counted_open_and_closed() {
    stormblock::mgmt::metrics::init_metrics();
    let dir = TempDir::new().unwrap();
    let n = node(&dir, false).await;
    let (_, a) = attach(&n, n.clone_a, serde_json::json!({"transport": "nvme-tcp", "host_nqn": H1})).await;
    let nqn = a["nqn"].as_str().unwrap().to_string();
    let nsid = a["nsid"].as_u64().unwrap() as u32;
    let dev = NvmeofDevice::connect(&spec(n.nvme, &nqn, nsid, H1, None)).await.unwrap();
    dev.write(0, &vec![7u8; 4096]).await.unwrap();
    drop(dev);
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    let m = reqwest::Client::new().get(format!("{}/metrics", n.api)).send().await.unwrap().text().await.unwrap();
    assert!(m.contains("stormblock_nvmeof_connections_opened_total"), "{m}");
    assert!(m.contains("stormblock_nvmeof_connections_closed_total"), "{m}");
    assert!(m.contains("stormblock_nvmeof_io_seconds"), "{m}");
}

async fn post_drive(n: &Node, body: serde_json::Value) -> (u16, String) {
    let resp = reqwest::Client::new()
        .post(format!("{}/api/v1/drives", n.api))
        .json(&body)
        .send()
        .await
        .unwrap();
    (resp.status().as_u16(), resp.text().await.unwrap_or_default())
}

/// #213: a RAID head attaches a leg whose host must prove a secret through
/// `POST /api/v1/drives {path, dhchap_secret}`. The secret is never in the
/// path, never in a response, a listing or an error, and the drive reports
/// `dhchap: true`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_drive_whose_host_has_a_secret_is_opened_with_it() {
    let dir = TempDir::new().unwrap();
    let n = node(&dir, false).await;
    let (s, a) = attach(&n, n.clone_a, serde_json::json!({"transport": "nvme-tcp", "host_nqn": H1, "dhchap": true})).await;
    assert_eq!(s, 200, "{a}");
    let secret = a["dhchap_secret"].as_str().unwrap().to_string();
    let path = format!(
        "nvme-tcp://{}/{}?nsid={}&hostnqn={H1}",
        n.nvme,
        a["nqn"].as_str().unwrap(),
        a["nsid"].as_u64().unwrap()
    );
    // The key itself, without the DHHC-1:<hh>: framing, is what must not leak.
    let key_b64 = secret.trim_end_matches(':').rsplit(':').next().unwrap().to_string();
    let leaks = |text: &str| text.contains(&key_b64);

    // No secret: the target refuses, and so does the call.
    let (st, body) = post_drive(&n, serde_json::json!({"path": path})).await;
    assert_eq!(st, 400, "{body}");
    assert!(body.contains("DH-HMAC-CHAP"), "{body}");

    // Another host's secret: refused.
    let wrong = DhchapKey::generate().to_secret();
    let (st, body) = post_drive(&n, serde_json::json!({"path": path, "dhchap_secret": wrong})).await;
    assert_eq!(st, 400, "{body}");

    // Not a secret: refused without being repeated.
    let (st, body) = post_drive(&n, serde_json::json!({"path": path, "dhchap_secret": "DHHC-1:01:bm90IGEga2V5:"})).await;
    assert_eq!(st, 400, "{body}");
    assert!(!body.contains("bm90IGEga2V5"), "{body}");

    // A secret for something that is not nvme-tcp://: refused, not ignored.
    let file = dir.path().join("plain.bin").to_string_lossy().to_string();
    let (st, body) =
        post_drive(&n, serde_json::json!({"path": file, "size_bytes": 16 * MIB, "dhchap_secret": secret})).await;
    assert_eq!(st, 400, "{body}");
    assert!(!leaks(&body), "{body}");

    // With it: open, reported, never shown.
    let (st, body) = post_drive(&n, serde_json::json!({"path": path, "dhchap_secret": secret})).await;
    assert_eq!(st, 201, "{body}");
    assert!(!leaks(&body), "the reply carries the secret: {body}");
    let v: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(v["dhchap"], true, "{v}");
    assert_eq!(v["path"].as_str(), Some(path.as_str()));

    let list = reqwest::get(format!("{}/api/v1/drives", n.api)).await.unwrap().text().await.unwrap();
    assert!(!leaks(&list), "{list}");
    let lv: serde_json::Value = serde_json::from_str(&list).unwrap();
    let item = lv["items"].as_array().unwrap().iter().find(|d| d["path"] == path.as_str()).expect("listed");
    assert_eq!(item["dhchap"], true);
    let uuid = item["uuid"].as_str().unwrap();
    let one = reqwest::get(format!("{}/api/v1/drives/{uuid}", n.api)).await.unwrap().text().await.unwrap();
    assert!(one.contains("\"dhchap\":true") && !leaks(&one), "{one}");

    // Data moves through the drive the engine opened.
    let dev = n.state.drives.read().await.iter().find(|d| d.path == path).unwrap().device.clone();
    dev.write(0, &vec![9u8; 4096]).await.unwrap();
    let mut back = vec![0u8; 4096];
    dev.read(0, &mut back).await.unwrap();
    assert_eq!(back, vec![9u8; 4096]);

    // Nothing in the data dir holds it either.
    for e in std::fs::read_dir(dir.path()).unwrap().flatten() {
        if e.path().is_file() && e.path().extension().is_some_and(|x| x == "json") {
            let text = std::fs::read_to_string(e.path()).unwrap_or_default();
            if e.file_name() == "nvme_credentials.json" || e.file_name() == "nvme_hosts.json" {
                // The target's own record of the host's secret, and the copy
                // an engine from before it reads (#210, #822), once each: the
                // drive opened with it adds none.
                assert_eq!(text.matches(secret.as_str()).count(), 1);
                continue;
            }
            assert!(!leaks(&text), "{} holds the secret", e.path().display());
        }
    }
}

/// stormcluster's release/storage-off guard and the registry's clone reaper
/// (#292): who is attached right now, per volume and node-wide, from the
/// connections themselves, not from who may connect.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_hosts_connected_to_a_volume_are_listed_while_they_are_connected() {
    let dir = TempDir::new().unwrap();
    let n = node(&dir, false).await;
    let c = reqwest::Client::new();
    let (s, a) = attach(&n, n.clone_a, serde_json::json!({"transport": "nvme-tcp", "host_nqn": H1})).await;
    assert_eq!(s, 200, "{a}");
    let nqn = a["nqn"].as_str().unwrap().to_string();
    let nsid = a["nsid"].as_u64().unwrap() as u32;
    let remote_of = |v: serde_json::Value| -> Vec<serde_json::Value> {
        v["attachments"]
            .as_array()
            .into_iter()
            .flatten()
            .flat_map(|a| a["remote"].as_array().cloned().unwrap_or_default())
            .collect()
    };
    let get = |path: String| {
        let c = c.clone();
        async move { c.get(path).send().await.unwrap().json::<serde_json::Value>().await.unwrap() }
    };

    // Attached but nobody connected: in use, no remote host.
    let v = get(format!("{}/api/v1/volumes/{}", n.api, n.clone_a)).await;
    assert_eq!(v["in_use"], true, "{v}");
    assert!(remote_of(v.clone()).is_empty(), "nobody is connected yet: {v}");

    let dev = NvmeofDevice::connect(&spec(n.nvme, &nqn, nsid, H1, None)).await.unwrap();
    let mut buf = vec![0u8; 4096];
    dev.read(0, &mut buf).await.unwrap();

    let v = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            let v = get(format!("{}/api/v1/volumes/{}", n.api, n.clone_a)).await;
            if !remote_of(v.clone()).is_empty() { break v; }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    }).await.expect("published remote host");
    let remote = remote_of(v.clone());
    assert_eq!(remote.len(), 1, "one host, its queues counted together: {v}");
    assert_eq!(remote[0]["host"], H1);
    assert_eq!(remote[0]["addr"], "127.0.0.1");
    assert_eq!(remote[0]["protocol"], "nvme-tcp");
    assert_eq!(remote[0]["target"], nqn.as_str());
    assert!(remote[0]["connections"].as_u64().unwrap() >= 1);
    // The listing carries it too, and a volume nobody reaches carries none.
    let list = get(format!("{}/api/v1/volumes?in_use=true", n.api)).await;
    let mine = list["items"].as_array().unwrap().iter().find(|x| x["id"] == n.clone_a.to_string()).cloned().unwrap();
    assert_eq!(remote_of(mine).len(), 1);
    let other = get(format!("{}/api/v1/volumes/{}", n.api, n.clone_b)).await;
    assert!(remote_of(other).is_empty());
    // Node-wide: what a release guard waits to see empty.
    let all = get(format!("{}/api/v1/connections", n.api)).await;
    assert!(
        all["items"].as_array().unwrap().iter().any(|r| r["host"] == H1 && r["target"] == nqn.as_str()),
        "{all}"
    );

    // Gone with the connection.
    drop(dev);
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(15);
    loop {
        let all = get(format!("{}/api/v1/connections", n.api)).await;
        if !all["items"].as_array().unwrap().iter().any(|r| r["target"] == nqn.as_str()) {
            break;
        }
        assert!(tokio::time::Instant::now() < deadline, "still listed after the host went: {all}");
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    let v = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            let v = get(format!("{}/api/v1/volumes/{}", n.api, n.clone_a)).await;
            if remote_of(v.clone()).is_empty() { break v; }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    }).await.expect("published remote disconnect");
    assert!(remote_of(v.clone()).is_empty(), "{v}");
}

// ---------------------------------------------------------------- #822: every
// host proves itself, discovery tells nobody else, and the wire says nothing.

use stormblock::mgmt::nvme_creds::Keys;
use stormblock::target::nvmeof::tls;

/// The spec an attach's reply makes for its host, keys and all.
fn spec_of(addr: SocketAddr, a: &serde_json::Value) -> NvmeTcpSpec {
    let mut s = spec(addr, a["nqn"].as_str().unwrap(), a["nsid"].as_u64().unwrap_or(1) as u32, a["host_nqn"].as_str().unwrap(), None);
    keys_of(a).apply(&mut s).unwrap();
    s
}

fn keys_of(a: &serde_json::Value) -> Keys {
    let key = |n: &str| a[n].as_str().map(str::to_string);
    Keys { dhchap_secret: key("dhchap_secret"), tls_psk: key("tls_psk") }
}

/// A wire tap: a proxy to `to` that keeps every byte of both directions.
async fn tap(to: SocketAddr) -> (SocketAddr, Arc<std::sync::Mutex<Vec<u8>>>) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let at = listener.local_addr().unwrap();
    let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
    let log = seen.clone();
    tokio::spawn(async move {
        while let Ok((a, _)) = listener.accept().await {
            let b = tokio::net::TcpStream::connect(to).await.unwrap();
            let ((ar, aw), (br, bw)) = (a.into_split(), b.into_split());
            for (mut r, mut w) in [(ar, bw), (br, aw)] {
                let log = log.clone();
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 64 << 10];
                    while let Ok(n @ 1..) = r.read(&mut buf).await {
                        log.lock().unwrap().extend_from_slice(&buf[..n]);
                        if w.write_all(&buf[..n]).await.is_err() {
                            break;
                        }
                    }
                });
            }
        }
    });
    (at, seen)
}

fn holds(hay: &[u8], needle: &[u8]) -> bool {
    hay.windows(needle.len()).any(|w| w == needle)
}

/// The issue's third test: a capture of an attach and a block read shows no
/// plaintext. The same capture in the clear shows it, so the tap works.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_capture_of_a_tls_attach_and_a_read_shows_no_plaintext() {
    let dir = TempDir::new().unwrap();
    let n = node(&dir, false).await;
    let (st, a) = attach(&n, n.clone_a, serde_json::json!({"transport": "nvme-tcp", "host_nqn": H1, "dhchap": true, "tls": true})).await;
    assert_eq!(st, 200, "{a}");
    assert!(a["tls_psk"].as_str().unwrap().starts_with("NVMeTLSkey-1:01:"));
    let (_, b) = attach(&n, n.clone_b, serde_json::json!({"transport": "nvme-tcp", "host_nqn": H2})).await;

    let secret = b"the volume's own words, sixteen times over; ".repeat(93);
    let mut block = secret[..4092].to_vec();
    block.extend_from_slice(b"end.");
    let words = b"the volume's own words";
    for (reply, clear) in [(&b, true), (&a, false)] {
        let (at, seen) = tap(n.nvme).await;
        let dev = NvmeofDevice::connect(&spec_of(at, reply)).await.unwrap();
        // Larger than one TLS record, and than one PDU of the writer's buffer.
        let big = block.repeat(256);
        dev.write(0, &big).await.unwrap();
        dev.flush().await.unwrap();
        let mut back = vec![0u8; big.len()];
        dev.read(0, &mut back).await.unwrap();
        assert!(back == big, "the data is the same either way");
        let wire = seen.lock().unwrap().clone();
        assert!(wire.len() > 2 * big.len(), "the tap saw the write and the read");
        assert_eq!(holds(&wire, words), clear, "the volume's data on the wire");
        // The model string an Identify answers with, and the exchange of the
        // secret, are inside the TLS too.
        assert_eq!(holds(&wire, b"StormBlock"), clear, "the controller's identity on the wire");
        for k in [&reply["dhchap_secret"], &reply["tls_psk"]] {
            if let Some(k) = k.as_str() {
                assert!(!holds(&wire, k.as_bytes()));
            }
        }
    }
}

/// The issue's first test, by TLS and by DH-HMAC-CHAP: another host's NQN is
/// a name, and a name opens nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn another_hosts_nqn_is_refused() {
    let dir = TempDir::new().unwrap();
    let n = node(&dir, false).await;
    let both = |h: &str| serde_json::json!({"transport": "nvme-tcp", "host_nqn": h, "dhchap": true, "tls": true});
    let (_, a) = attach(&n, n.clone_a, both(H1)).await;
    let (_, b) = attach(&n, n.clone_b, both(H2)).await;
    let mine = spec_of(n.nvme, &a);
    NvmeofDevice::connect(&mine).await.expect("H1 itself");

    // In the clear, whatever it can prove after.
    let (_, status, _) = connect_as(n.nvme, &mine.nqn, H1).await;
    assert_eq!(status & !DNR, INVALID_HOST, "{status:#x}");
    assert!(NvmeofDevice::connect(&NvmeTcpSpec { tls: None, ..mine.clone() }).await.is_err());
    // As H1 with H2's keys: the TLS does not open.
    let theirs = spec_of(n.nvme, &b);
    let forged = NvmeTcpSpec { tls: theirs.tls.clone(), dhchap: theirs.dhchap.clone(), ..mine.clone() };
    let e = NvmeofDevice::connect(&forged).await.err().expect("H2 as H1").to_string();
    assert!(e.contains("TLS"), "{e}");
    // H1's TLS key without its secret, and with H2's.
    for dhchap in [None, theirs.dhchap.clone()] {
        assert!(NvmeofDevice::connect(&NvmeTcpSpec { dhchap, ..mine.clone() }).await.is_err());
    }
    // H2 through its own TLS, naming H1 in the Connect: the PSK's identity is
    // the only host the connection is.
    let stream = tokio::net::TcpStream::connect(n.nvme).await.unwrap();
    let (r, w) = stream.into_split();
    let psk = theirs.tls.as_ref().unwrap().psk(H2, &theirs.nqn).unwrap();
    let (r, w) = tls::connect(r, w, &psk).await.expect("H2's own TLS opens");
    let (_, status) = raw_connect(r, w, &mine.nqn, H1).await;
    assert_eq!(status & !DNR, INVALID_HOST, "{status:#x}");
}

/// ICReq and a Connect as `host`, over halves of any kind: its (dw0, status).
async fn raw_connect<R, W>(mut r: R, mut w: W, subnqn: &str, host: &str) -> (u32, u16)
where
    R: tokio::io::AsyncRead + Unpin,
    W: tokio::io::AsyncWrite + Unpin,
{
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut ic = vec![0u8; 128];
    (ic[2], ic[4]) = (128, 128);
    w.write_all(&ic).await.unwrap();
    let mut cmd = vec![0u8; 72 + 1024];
    // CapsuleCmd, HLEN 72, PDO 72, PLEN 1096.
    (cmd[0], cmd[2], cmd[3]) = (4, 72, 72);
    cmd[4..8].copy_from_slice(&1096u32.to_le_bytes());
    // The SQE: fabrics, CID 1, Connect.
    (cmd[8], cmd[10], cmd[12]) = (0x7F, 1, 1);
    cmd[8 + 44..8 + 46].copy_from_slice(&31u16.to_le_bytes());
    cmd[72 + 16..72 + 18].copy_from_slice(&[0xFF, 0xFF]);
    cmd[72 + 256..72 + 256 + subnqn.len()].copy_from_slice(subnqn.as_bytes());
    cmd[72 + 512..72 + 512 + host.len()].copy_from_slice(host.as_bytes());
    w.write_all(&cmd).await.unwrap();
    w.flush().await.unwrap();
    let mut answer = [0u8; 128 + 24];
    r.read_exact(&mut answer).await.unwrap();
    (u32::from_le_bytes(answer[136..140].try_into().unwrap()), u16::from_le_bytes([answer[150], answer[151]]) >> 1)
}

/// The issue's second test, against a liar: discovery as a host that holds a
/// key is a locked door until the key is proved.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn discovery_tells_a_host_of_nobody_elses_exports() {
    const DISCOVERY: &str = "nqn.2014-08.org.nvmexpress.discovery";
    let dir = TempDir::new().unwrap();
    let n = node(&dir, false).await;
    let (_, a) = attach(&n, n.clone_a, serde_json::json!({"transport": "nvme-tcp", "host_nqn": H1})).await;
    attach(&n, n.clone_b, serde_json::json!({"transport": "nvme-tcp", "host_nqn": H2, "dhchap": true})).await;
    // As itself: its own, and nothing of H2's.
    assert_eq!(discover(n.nvme, H1).await, vec![a["nqn"].as_str().unwrap().to_string()]);
    // Saying it is H2: asked to prove it, and told nothing first.
    let (dw0, status, mut i) = connect_as(n.nvme, DISCOVERY, H2).await;
    assert_eq!(status, 0);
    assert_ne!(dw0 & stormblock::target::nvmeof::CONNECT_AUTHREQ_ATR, 0);
    let page = i.get_log_page(0x70, 4096).await;
    assert!(page.map(|p| p.iter().all(|b| *b == 0)).unwrap_or(true), "no log page before authentication");
    // With a TLS key, not even that in the clear.
    let (_, b) = attach(&n, n.clone_b, serde_json::json!({"transport": "nvme-tcp", "host_nqn": H2, "tls": true})).await;
    let (_, status, _) = connect_as(n.nvme, DISCOVERY, H2).await;
    assert_eq!(status & !DNR, INVALID_HOST);
    // Its TLS key is proof enough there: nvme-cli gives a discovery
    // controller no secret.
    let (r, w) = tokio::net::TcpStream::connect(n.nvme).await.unwrap().into_split();
    let psk = spec_of(n.nvme, &b).tls.unwrap().psk(H2, DISCOVERY).unwrap();
    let (r, w) = tls::connect(r, w, &psk).await.unwrap();
    let (dw0, status) = raw_connect(r, w, DISCOVERY, H2).await;
    assert_eq!((status, dw0 & stormblock::target::nvmeof::CONNECT_AUTHREQ_ATR), (0, 0));
}

fn change_settings(n: &Node, f: impl FnOnce(&mut NvmeofExportConfig)) {
    f(n.state.nvmeof_settings.write().unwrap().as_mut().unwrap());
    stormblock::mgmt::nvme_creds::apply_rules(&n.state);
}

/// `require_dhchap` and `require_tls`: every host, asked for or not, except a
/// machine's firmware on its own boot subsystem.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_node_that_requires_proof_takes_only_firmware_without() {
    let dir = TempDir::new().unwrap();
    let n = node(&dir, false).await;
    // Attached before the rule, with no key: in, and on the list of those the
    // rule would shut out.
    let (_, a) = attach(&n, n.clone_a, serde_json::json!({"transport": "nvme-tcp", "host_nqn": H1})).await;
    NvmeofDevice::connect(&spec_of(n.nvme, &a)).await.unwrap();
    let hosts: serde_json::Value =
        reqwest::get(format!("{}/api/v1/nvme-hosts", n.api)).await.unwrap().json().await.unwrap();
    assert_eq!(hosts["unprotected"][0]["host_nqn"], H1, "{hosts}");
    assert!(hosts["unprotected"][0]["unproved"].as_u64().unwrap() > 0);

    let (boot, nsid, names) =
        stormblock::mgmt::nvme_hosts::attach_for_boothost(&n.state, "blade1", &[], n.clone_b).await.unwrap();
    change_settings(&n, |s| (s.require_dhchap, s.require_tls) = (true, true));

    assert!(NvmeofDevice::connect(&spec_of(n.nvme, &a)).await.is_err(), "no key, no entry");
    NvmeofDevice::connect(&spec(n.nvme, &boot, nsid, &names[0], None)).await.expect("firmware boots by its NQN");
    assert!(NvmeofDevice::connect(&spec(n.nvme, &boot, nsid, H1, None)).await.is_err(), "and nobody else does");
    // Unproved discovery is shown firmware's subsystems alone; here it is
    // refused outright, since TLS is required.
    let (_, status, _) = connect_as(n.nvme, "nqn.2014-08.org.nvmexpress.discovery", H1).await;
    assert_eq!(status & !DNR, INVALID_HOST);

    // The next attach gives the host both keys without being asked.
    let (_, a) = attach(&n, n.clone_a, serde_json::json!({"transport": "nvme-tcp", "host_nqn": H1})).await;
    assert!(a["dhchap_secret"].is_string() && a["tls_psk"].is_string(), "{a}");
    NvmeofDevice::connect(&spec_of(n.nvme, &a)).await.expect("with its keys");

    // `require_dhchap` alone: discovery answers, about nothing.
    change_settings(&n, |s| s.require_tls = false);
    assert!(discover(n.nvme, "nqn.2026-12.test:stranger").await.is_empty());
}

/// Enrolment: the admin gives a host its keys once; an attach never repeats
/// them, and they outlast every volume and a restart.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_enrolled_host_brings_its_own_keys() {
    let dir = TempDir::new().unwrap();
    let n = node(&dir, false).await;
    let c = reqwest::Client::new();
    let url = format!("{}/api/v1/nvme-hosts", n.api);
    let enrol = |body: serde_json::Value| {
        let (c, url) = (c.clone(), url.clone());
        async move {
            let r = c.post(url).json(&body).send().await.unwrap();
            (r.status().as_u16(), r.json::<serde_json::Value>().await.unwrap_or_default())
        }
    };
    let (st, _) = enrol(serde_json::json!({"host_nqn": "pve"})).await;
    assert_eq!(st, 400);
    let (st, e) = enrol(serde_json::json!({"host_nqn": H1})).await;
    assert_eq!(st, 201, "{e}");
    let (_, a) = attach(&n, n.clone_a, serde_json::json!({"transport": "nvme-tcp", "host_nqn": H1, "dhchap": true, "tls": true})).await;
    assert!(a["dhchap_secret"].is_null() && a["tls_psk"].is_null(), "{a}");
    let mut s = spec_of(n.nvme, &a);
    assert!(NvmeofDevice::connect(&s).await.is_err());
    // An engine from before the credentials' record reads this table alone,
    // and must find the host's secret there.
    let table = std::fs::read_to_string(dir.path().join("nvme_hosts.json")).unwrap();
    assert!(table.contains(e["dhchap_secret"].as_str().unwrap()));
    keys_of(&e).apply(&mut s).unwrap();
    NvmeofDevice::connect(&s).await.expect("with what it was enrolled with");

    // The list says who, never what.
    let shown = c.get(&url).send().await.unwrap().text().await.unwrap();
    assert!(shown.contains(H1) && shown.contains("\"enrolled\":true"), "{shown}");
    for k in [&e["dhchap_secret"], &e["tls_psk"]] {
        assert!(!shown.contains(k.as_str().unwrap()));
    }

    // Kept over a restart of the engine: another one reads the same record.
    let again = stormblock::mgmt::nvme_creds::NvmeCreds::load(Some(dir.path()));
    assert_eq!(again.live().get(H1).unwrap().tls, s.tls);

    // Enrolled again: new keys, and the old ones are nothing now.
    let (_, e2) = enrol(serde_json::json!({"host_nqn": H1})).await;
    assert!(NvmeofDevice::connect(&s).await.is_err(), "the old keys");
    keys_of(&e2).apply(&mut s).unwrap();
    NvmeofDevice::connect(&s).await.expect("the new ones");
    // Removed: back to what the node's rules say of a host with no key.
    let r = c.delete(format!("{url}/{H1}")).send().await.unwrap();
    assert_eq!(r.status(), 204);
    NvmeofDevice::connect(&spec_of(n.nvme, &a)).await.expect("no key held, none asked for");
}

/// A crypto profile with no conforming NVMe/TCP transport: nothing attaches
/// and nothing connects, firmware included.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_profile_without_a_transport_refuses_every_attach() {
    use stormblock::target::nvmeof::access::{CryptoProfile, Rules};
    let dir = TempDir::new().unwrap();
    let n = node(&dir, false).await;
    let (_, a) = attach(&n, n.clone_a, serde_json::json!({"transport": "nvme-tcp", "host_nqn": H1, "tls": true})).await;
    {
        let profile = CryptoProfile::Fips;
        n.state.nvme_creds.set_rules(Rules { profile, ..Default::default() });
        assert!(NvmeofDevice::connect(&spec_of(n.nvme, &a)).await.is_err());
        let (st, e) = attach(&n, n.clone_b, serde_json::json!({"transport": "nvme-tcp", "host_nqn": H1, "tls": true})).await;
        assert!(st >= 400 && e.to_string().contains(profile.as_str()), "{st} {e}");
        assert!(stormblock::mgmt::nvme_hosts::attach_for_boothost(&n.state, "b", &[], n.clone_b).await.is_err());
    }
}

/// `china-sm` (#874): an attach and a block read between two engines over
/// TLS_SM4_GCM_SM3, and nothing by any other way in.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn china_sm_attaches_and_reads_over_an_sm_suite_alone() {
    use stormblock::target::nvmeof::access::{set_initiator_profile, CryptoProfile, Rules};
    use stormblock::target::nvmeof::psk::TlsKey;
    let dir = TempDir::new().unwrap();
    let n = node(&dir, true).await;
    // From before: a host with keys of the default profile.
    let (_, before) = attach(&n, n.clone_a, serde_json::json!({"transport": "nvme-tcp", "host_nqn": H1, "dhchap": true, "tls": true})).await;
    let old = spec_of(n.nvme, &before);
    let old_psk = TlsKey::parse(before["tls_psk"].as_str().unwrap()).unwrap().psk(H1, before["nqn"].as_str().unwrap()).unwrap();
    // The TLS alone, as an initiator of the default profile opens it: this
    // process's own has one profile for its life.
    let aes = || async {
        let (r, w) = tokio::net::TcpStream::connect(n.nvme).await.unwrap().into_split();
        stormblock::target::nvmeof::tls::connect(r, w, &old_psk).await.map(|_| ())
    };
    aes().await.expect("under the default profile");
    n.state.nvme_creds.set_rules(Rules { profile: CryptoProfile::ChinaSm, ..Default::default() });
    assert!(aes().await.is_err(), "the target takes AES no more");
    set_initiator_profile(CryptoProfile::ChinaSm);
    let e = NvmeofDevice::connect(&old).await.err().unwrap().to_string();
    assert!(e.contains("china-sm"), "the initiator does not offer it either: {e}");

    // Every attach for a host is given an SM key, asked for or not.
    let (st, a) = attach(&n, n.clone_a, serde_json::json!({"transport": "nvme-tcp", "host_nqn": H1})).await;
    assert_eq!(st, 200, "{a}");
    assert!(a["tls_psk"].as_str().unwrap().starts_with("StormSM3TLSkey-1:"), "{a}");
    assert!(a["dhchap_secret"].is_null(), "{a}");
    let words = b"the volume's own words";
    let mut block = words.repeat(187);
    block.resize(4096, b'.');
    let (at, seen) = tap(n.nvme).await;
    let dev = NvmeofDevice::connect(&spec_of(at, &a)).await.unwrap();
    dev.write(0, &block).await.unwrap();
    let mut got = vec![0u8; 4096];
    dev.read(0, &mut got).await.unwrap();
    assert!(got == block);
    let seen = seen.lock().unwrap().clone();
    assert!(!holds(&seen, words), "the wire shows the block");
    // The ServerHello's suite, 0x00C6, after its version, random and empty
    // session id, and curveSM2 (41) with a 65-byte share.
    let hello = seen.windows(6).position(|w| w[0] == 2 && w[1] == 0 && w[4..6] == [3, 3]).expect("a ServerHello");
    assert_eq!(seen[hello + 39..hello + 41], [0x00, 0xC6]);
    assert!(holds(&seen, &[0, 51, 0, 69, 0, 41, 0, 65, 4]));

    // No way round it: in the clear, another key, DH-HMAC-CHAP, firmware.
    let mut s = spec_of(n.nvme, &a);
    s.tls = None;
    assert!(NvmeofDevice::connect(&s).await.is_err());
    s.tls = Some(TlsKey::generate_sm());
    assert!(NvmeofDevice::connect(&s).await.is_err());
    for sub in [a["nqn"].as_str().unwrap(), SHARED, "nqn.2014-08.org.nvmexpress.discovery"] {
        let mut i = NvmeofInitiator::connect(n.nvme).await.unwrap();
        i.ic_handshake().await.unwrap();
        if let Ok((_, status)) = i.fabric_connect_raw(sub, H1, 0).await {
            assert_ne!(status, 0, "{sub} in the clear");
        }
    }
    let (st, e) = attach(&n, n.clone_b, serde_json::json!({"transport": "nvme-tcp", "host_nqn": H2, "dhchap": true})).await;
    assert!(st >= 400 && e.to_string().contains("china-sm"), "{st} {e}");
    let e = stormblock::mgmt::nvme_hosts::attach_for_boothost(&n.state, "b", &[], n.clone_b).await.unwrap_err();
    assert!(e.contains("firmware"), "{e}");

    // Enrolment makes what the profile has.
    let c = reqwest::Client::new();
    let url = format!("{}/api/v1/nvme-hosts", n.api);
    let r = c.post(&url).json(&serde_json::json!({"host_nqn": H2})).send().await.unwrap();
    assert_eq!(r.status(), 201);
    let k: serde_json::Value = r.json().await.unwrap();
    assert!(k["dhchap_secret"].is_null() && k["tls_psk"].as_str().unwrap().starts_with("StormSM3TLSkey-1:"), "{k}");
    let r = c.post(&url).json(&serde_json::json!({"host_nqn": H2, "dhchap": true})).send().await.unwrap();
    assert_eq!(r.status(), 400);
    let v: serde_json::Value = c.get(&url).send().await.unwrap().json().await.unwrap();
    assert!(v["refused"].is_null() && v["crypto_profile"] == "china-sm", "{v}");
}
