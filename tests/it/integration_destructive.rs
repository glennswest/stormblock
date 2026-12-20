//! Destructive verbs need the admin token or a storage-admin
//! SubjectAccessReview; the node token keeps the ordinary ones; every
//! destructive call is audited (#274, owner's B, stormcos#250).

use std::sync::{Arc, Mutex};

use axum::{routing::post, Json, Router};
use serde_json::{json, Value};
use stormblock::mgmt::config::{KubeAuthConfig, StormBlockConfig};
use stormblock::mgmt::AppState;
use stormblock::volume::VolumeManager;
use tempfile::TempDir;
use tokio::net::TcpListener;

const MIB: u64 = 1 << 20;
const NODE: &str = "node-token";
const ADMIN: &str = "admin-token";

/// A stand-in apiserver: `alice` (group storage-admins) may do anything to
/// storage.storm.io; `bob` may not; any other token is not a token. It keeps
/// what it was asked.
async fn apiserver(asked: Arc<Mutex<Vec<Value>>>) -> String {
    let a1 = asked.clone();
    let a2 = asked.clone();
    let app = Router::new()
        .route(
            "/apis/authentication.k8s.io/v1/tokenreviews",
            post(move |h: axum::http::HeaderMap, Json(b): Json<Value>| {
                let a = a1.clone();
                async move {
                    if b["spec"]["token"] == "slow-k8s" {
                        tokio::time::sleep(std::time::Duration::from_secs(9)).await;
                    }
                    let mut seen = b.clone();
                    seen["reviewer"] = json!(h.get("authorization").and_then(|v| v.to_str().ok()));
                    a.lock().unwrap().push(seen);
                    let user = match b["spec"]["token"].as_str() {
                        Some("alice-k8s") => Some(("alice", vec!["storage-admins", "system:authenticated"])),
                        Some("bob-k8s") => Some(("bob", vec!["system:authenticated"])),
                        Some("stormcert-k8s") => Some(("system:serviceaccount:stormcert:stormcert", vec!["system:serviceaccounts"])),
                        Some("forge-signer-k8s") => Some(("system:serviceaccount:kube-system:stormcert-forge", vec!["system:authenticated"])),
                        Some("user-k8s") => Some(("system:serviceaccount:vmimages:vmimages", vec!["storage-users"])),
                        Some("viewer-k8s") => Some(("carol", vec!["storage-viewers"])),
                        // storage-user once stormcos#557 adds `delete` (#422).
                        Some("tester-k8s") => Some(("system:serviceaccount:stormbootx-test:runner", vec!["storage-users-delete"])),
                        Some("other-tester-k8s") => Some(("system:serviceaccount:stormbootx-test:other", vec!["storage-users-delete"])),
                        // A family's builder: its own namespace only (#408).
                        Some("nana-k8s") => Some(("system:serviceaccount:nana:builder", vec!["nana-users"])),
                        _ => None,
                    };
                    Json(match user {
                        Some((u, g)) => json!({ "status": { "authenticated": true, "user": { "username": u, "uid": u, "groups": g } } }),
                        None => json!({ "status": { "authenticated": false, "error": "invalid bearer token" } }),
                    })
                }
            }),
        )
        .route(
            "/apis/authorization.k8s.io/v1/subjectaccessreviews",
            post(move |Json(b): Json<Value>| {
                let a = a2.clone();
                async move {
                    a.lock().unwrap().push(b.clone());
                    let spec = &b["spec"];
                    let ra = &spec["resourceAttributes"];
                    // stormcert: get boothost, resourceNames [server1] only (#216).
                    let stormcert = spec["user"] == "system:serviceaccount:stormcert:stormcert"
                        && ra["resource"] == "boothost"
                        && ra["verb"] == "get"
                        && ra["name"] == "server1";
                    let in_group = |n: &str| spec["groups"].as_array().is_some_and(|g| g.iter().any(|x| x == n));
                    let verb = ra["verb"].as_str().unwrap_or("");
                    // stormcos's roles (#382): storage-admin `*`;
                    // storage-user get/list/watch/create/update;
                    // storage-viewer get/list/watch.
                    let user = in_group("storage-users") && matches!(verb, "get" | "list" | "watch" | "create" | "update");
                    let viewer = in_group("storage-viewers") && matches!(verb, "get" | "list" | "watch");
                    let deleter = in_group("storage-users-delete")
                        && matches!(verb, "get" | "list" | "watch" | "create" | "update" | "delete");
                    // A RoleBinding in `nana` (#408): the volumes of that
                    // namespace and no other's.
                    let nana = in_group("nana-users")
                        && ra["namespace"] == "nana"
                        && matches!(verb, "get" | "list" | "watch" | "create" | "update" | "delete");
                    // stormcos's stormcos:forge-trust (#555).
                    let forge_trust = spec["user"] == "system:serviceaccount:kube-system:stormcert-forge"
                        && ra["resource"] == "forge"
                        && matches!(verb, "get" | "settrust");
                    let ok = (in_group("storage-admins") || forge_trust || stormcert || user || viewer || deleter || nana) && ra["group"] == "storage.storm.io";
                    Json(json!({ "status": { "allowed": ok, "reason": if ok { "storage-admin" } else { "no RBAC policy matched" } } }))
                }
            }),
        );
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
    format!("http://{addr}")
}

struct Node {
    base: String,
    state: Arc<AppState>,
    dir: TempDir,
}

async fn node(audit_only: bool, kube: Option<String>) -> Node {
    node_following(audit_only, kube, None).await
}

async fn node_following(audit_only: bool, kube: Option<String>, record: Option<&str>) -> Node {
    node_kube(audit_only, kube.map(|u| KubeAuthConfig { api_url: u, cluster_record: record.map(str::to_string), ..Default::default() })).await
}

async fn node_kube(audit_only: bool, kube: Option<KubeAuthConfig>) -> Node {
    let dir = TempDir::new().unwrap();
    let mut config = StormBlockConfig::default();
    config.management.data_dir = Some(dir.path().to_string_lossy().to_string());
    config.management.api_token = Some(NODE.into());
    config.management.admin_token = Some(ADMIN.into());
    config.management.kubernetes = kube;
    let mut vm = VolumeManager::new(MIB);
    let dev = stormblock::drive::filedev::FileDevice::open_with_capacity(dir.path().join("pool.bin").to_str().unwrap(), 64 * MIB)
        .await
        .unwrap();
    vm.add_backing_device(stormblock::raid::RaidArrayId(uuid::Uuid::new_v4()), Arc::new(dev)).await;
    let (reg, gem) = (vm.registry().clone(), vm.gem().clone());
    let state = Arc::new(AppState::new(config, vm, reg, gem));
    state.set_auth(stormblock::serve::api::AuthConfig {
        api_token: Some(NODE.into()),
        admin_token: Some(ADMIN.into()),
        audit_only,
    });
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    let router = stormblock::mgmt::api::router(state.clone());
    tokio::spawn(async move { axum::serve(l, router).await.unwrap() });
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    Node { base: format!("http://{addr}/api/v1"), state, dir }
}

async fn call(n: &Node, m: reqwest::Method, path: &str, tok: Option<&str>, body: Option<Value>) -> u16 {
    let mut r = reqwest::Client::new().request(m, format!("{}{path}", n.base));
    if let Some(t) = tok {
        r = r.bearer_auth(t);
    }
    if let Some(b) = body {
        r = r.json(&b);
    }
    r.send().await.unwrap().status().as_u16()
}

/// [`call`]'s status and body.
async fn call_text(n: &Node, m: reqwest::Method, path: &str, tok: Option<&str>, body: Option<Value>) -> (u16, String) {
    let mut r = reqwest::Client::new().request(m, format!("{}{path}", n.base));
    if let Some(t) = tok {
        r = r.bearer_auth(t);
    }
    if let Some(b) = body {
        r = r.json(&b);
    }
    let resp = r.send().await.unwrap();
    let status = resp.status().as_u16();
    (status, resp.text().await.unwrap())
}

async fn volume(n: &Node, name: &str, sealed: bool) -> String {
    let mut vm = n.state.volume_manager.lock().await;
    let id = vm.create_volume_any(name, 4 * MIB).await.unwrap();
    if sealed {
        vm.seal_volume(id, None).await.unwrap();
    }
    drop(vm);
    let key = id.0.to_string();
    // This helper writes the manager directly, outside an API request. Its
    // published read table catches up on the background refresh.
    tokio::time::timeout(std::time::Duration::from_secs(3), async {
        while call(n, reqwest::Method::GET, &format!("/volumes/{key}"), Some(NODE), None).await != 200 {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    }).await.expect("directly created volume reached the read table");
    key
}

fn audit(n: &Node) -> Vec<Value> {
    std::fs::read_to_string(n.dir.path().join("audit.log"))
        .unwrap_or_default()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
}

/// The node token: the ordinary verbs, an unsealed volume's delete among
/// them; never a slab, an array, forge, or a sealed golden.
#[tokio::test]
async fn the_node_token_keeps_the_ordinary_verbs_and_only_those() {
    use reqwest::Method as M;
    let n = node(false, None).await;
    let plain = volume(&n, "plain", false).await;
    let golden = volume(&n, "golden", true).await;

    assert_eq!(call(&n, M::GET, "/volumes", Some(NODE), None).await, 200);
    assert_eq!(call(&n, M::DELETE, &format!("/volumes/{plain}"), Some(NODE), None).await, 204, "an unsealed volume is the node token's");
    assert_eq!(call(&n, M::DELETE, &format!("/volumes/{golden}"), Some(NODE), None).await, 401, "a sealed golden is not");
    let id = uuid::Uuid::new_v4();
    assert_ne!(call(&n, M::DELETE, &format!("/volumes/{id}/attach"), Some(NODE), None).await, 401, "a detach is ordinary");
    assert_ne!(call(&n, M::DELETE, &format!("/exports/{id}"), Some(NODE), None).await, 401, "an export withdrawn is ordinary");
    for (m, p, b) in [
        (M::POST, "/slabs".to_string(), Some(json!({ "device_path": "/nonexistent" }))),
        (M::DELETE, format!("/slabs/{id}"), None),
        (M::POST, "/arrays".to_string(), Some(json!({}))),
        (M::POST, format!("/arrays/{id}/members/0/fail"), None),
        (M::POST, format!("/arrays/{id}/release"), None),
        (M::POST, format!("/arrays/{id}/grow"), None),
        (M::POST, format!("/volumes/{id}/mirror"), Some(json!({"target": "nvme-tcp://127.0.0.1:1/x"}))),
        (M::PUT, "/forge".to_string(), Some(json!({}))),
        (M::DELETE, "/forge".to_string(), None),
        (M::POST, "/forge/default".to_string(), None),
        (M::POST, "/spares".to_string(), Some(json!({}))),
        (M::POST, "/pallets/gpt".to_string(), Some(json!({}))),
        (M::POST, "/images/build".to_string(), Some(json!({ "out": "/nonexistent/x.img" }))),
        (M::POST, "/images/convert".to_string(), Some(json!({ "input": "/nonexistent", "out": "/nonexistent/x.img" }))),
        (M::POST, format!("/volumes/{golden}/seal"), None),
    ] {
        assert_eq!(call(&n, m.clone(), &p, Some(NODE), b.clone()).await, 401, "{m} {p} with the node token");
        assert_ne!(call(&n, m.clone(), &p, Some(ADMIN), b).await, 401, "{m} {p} with the admin token");
    }
    assert_eq!(call(&n, M::DELETE, &format!("/volumes/{golden}"), Some(ADMIN), None).await, 204);

    // Every destructive call is in the audit log, refusals too.
    let log = audit(&n);
    assert!(log.iter().any(|r| r["who"] == "node-token" && r["decision"] == "refused" && r["path"] == format!("/api/v1/volumes/{golden}")));
    let del = log.iter().find(|r| r["who"] == "admin-token" && r["path"] == format!("/api/v1/volumes/{golden}")).unwrap();
    assert_eq!((del["decision"].as_str(), del["status"].as_u64(), del["resource"].as_str(), del["verb"].as_str()), (Some("allowed"), Some(204), Some("volumes"), Some("destroy")));
    assert_eq!(del["target"], golden.as_str());
    assert!(!log.iter().any(|r| r["path"] == format!("/api/v1/volumes/{plain}")), "an ordinary delete is not audited");
}

/// `admin_gate = audit`: the node token gets through, and the log says each
/// call enforce would refuse.
#[tokio::test]
async fn audit_mode_lets_the_node_token_through_and_says_so() {
    let n = node(true, None).await;
    let golden = volume(&n, "g", true).await;
    assert_eq!(call(&n, reqwest::Method::DELETE, &format!("/volumes/{golden}"), Some(NODE), None).await, 204);
    let log = audit(&n);
    assert_eq!(log.len(), 1, "{log:?}");
    assert_eq!(log[0]["decision"], "allowed-audit-only");
    assert_eq!(log[0]["who"], "node-token");
}

/// A Kubernetes bearer: TokenReview names the user, a SubjectAccessReview
/// for storage.storm.io decides. alice (storage-admins) may; bob may not
/// (403); a bad token is 401; with no apiserver configured, 401.
#[tokio::test]
async fn a_kubernetes_bearer_is_reviewed_and_named_in_the_audit_log() {
    use reqwest::Method as M;
    let asked = Arc::new(Mutex::new(Vec::new()));
    let api = apiserver(asked.clone()).await;
    let n = node(false, Some(api)).await;
    let g1 = volume(&n, "g1", true).await;
    let g2 = volume(&n, "g2", true).await;

    assert_eq!(call(&n, M::DELETE, &format!("/volumes/{g1}"), Some("bob-k8s"), None).await, 403);
    assert_eq!(call(&n, M::DELETE, &format!("/volumes/{g1}"), Some("nobody"), None).await, 401);
    assert_eq!(call(&n, M::DELETE, &format!("/volumes/{g1}"), Some("alice-k8s"), None).await, 204);
    // A reviewed bearer reads too (#382): `list` on volumes.
    assert_eq!(call(&n, M::GET, "/volumes", Some("alice-k8s"), None).await, 200);
    // Neither the review's namespace lookup nor the list may wait for a
    // writer holding the manager (#793).
    let guard = n.state.volume_manager.lock().await;
    let listed = tokio::time::timeout(std::time::Duration::from_millis(500),
        call(&n, M::GET, "/volumes", Some("alice-k8s"), None)).await;
    assert_eq!(listed.expect("bearer list waited for the manager"), 200);
    drop(guard);
    for _ in 0..30 {
        if call(&n, M::GET, &format!("/volumes/{g2}"), Some(ADMIN), None).await == 200 { break; }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    let guard = n.state.volume_manager.lock().await;
    let shown = tokio::time::timeout(std::time::Duration::from_millis(500),
        call(&n, M::GET, &format!("/volumes/{g2}"), Some("alice-k8s"), None)).await;
    assert_eq!(shown.expect("bearer show waited for the manager"), 200);
    drop(guard);

    let sar: Vec<Value> = asked.lock().unwrap().iter().filter(|b| b["kind"] == "SubjectAccessReview").cloned().collect();
    let attrs = &sar.iter().rev().find(|b| b["spec"]["resourceAttributes"]["verb"] == "destroy").unwrap()["spec"]["resourceAttributes"];
    assert_eq!((attrs["group"].as_str(), attrs["resource"].as_str(), attrs["verb"].as_str()), (Some("storage.storm.io"), Some("volumes"), Some("destroy")));
    assert_eq!(attrs["name"], g1.as_str());

    let log = audit(&n);
    assert!(log.iter().any(|r| r["who"] == "kubernetes:bob" && r["decision"] == "refused"));
    assert!(log.iter().any(|r| r["who"] == "kubernetes:alice" && r["decision"] == "allowed" && r["status"] == 204));

    // A review is of one name (#216): g2 is asked about afresh.
    let before = asked.lock().unwrap().len();
    assert_eq!(call(&n, M::DELETE, &format!("/volumes/{g2}"), Some("alice-k8s"), None).await, 204);
    assert!(asked.lock().unwrap().len() > before, "another volume, another review");
    // Asked again within the minute, of the same name: answered from the cache.
    let tpm = Some(json!({"tpm": "none"}));
    assert_eq!(call(&n, M::PUT, "/boothost/server1/tpm", Some("alice-k8s"), tpm.clone()).await, 200);
    let before = asked.lock().unwrap().len();
    assert_eq!(call(&n, M::PUT, "/boothost/server1/tpm", Some("alice-k8s"), tpm).await, 200);
    assert_eq!(asked.lock().unwrap().len(), before, "the review was cached");

    // No apiserver named: a bearer that is not the admin token is refused.
    let m = node(false, None).await;
    let g3 = volume(&m, "g3", true).await;
    assert_eq!(call(&m, M::DELETE, &format!("/volumes/{g3}"), Some("alice-k8s"), None).await, 401);
}

/// A review that outlives a caller's request budget cannot leave a word
/// behind: authorization must finish before the durable write begins (#820).
#[tokio::test]
async fn a_slow_erase_word_bearer_review_refuses_before_persisting() {
    let api = apiserver(Arc::new(Mutex::new(Vec::new()))).await;
    let n = node(false, Some(api)).await;
    let state_dir = TempDir::new().unwrap();
    let _ = n.state.state_store.set(Arc::new(stormblock::state::StateStore::in_dir(state_dir.path())));
    let started = std::time::Instant::now();
    let (code, body) = call_text(&n, reqwest::Method::PUT, "/erase-word", Some("slow-k8s"),
        Some(json!({"volume": "stormcert-data", "id": "slow-review"}))).await;
    assert_eq!(code, 503, "{body}");
    assert!(started.elapsed() < std::time::Duration::from_secs(10));
    assert!(n.state.state_store.get().unwrap().get("erase-word.json").await.is_none());
    assert!(!std::path::Path::new(n.state.config.management.data_dir.as_deref().unwrap()).join("erase-word.json").exists());
}

/// A self-signed CA, only for its PEM to be read into a root store (#430).
const TEST_CA: &str = "-----BEGIN CERTIFICATE-----
MIIBjzCCATWgAwIBAgIUEMiFQkRFkzRpgA7bq8xrTnpLZUMwCgYIKoZIzj0EAwIw
HDEaMBgGA1UEAwwRdGVzdC1hcGlzZXJ2ZXItY2EwIBcNMjYxMTI2MDQxNTU2WhgP
MjEyNjExMDIwNDE1NTZaMBwxGjAYBgNVBAMMEXRlc3QtYXBpc2VydmVyLWNhMFkw
EwYHKoZIzj0CAQYIKoZIzj0DAQcDQgAEKeZ+Mir4gjacOi7cs5fGMinZAV76g7Yr
YsbzwCWgf7lFFYurpAuMK21vJOe0ESU8+rWW94Z8Zn8OEOurEO4vT6NTMFEwHQYD
VR0OBBYEFBXr+QHr71mIXR6cCIcISjf6gfT9MB8GA1UdIwQYMBaAFBXr+QHr71mI
XR6cCIcISjf6gfT9MA8GA1UdEwEB/wQFMAMBAf8wCgYIKoZIzj0EAwIDSAAwRQIh
AKEBJDcaBSe784a1S1PVkWCa/ChHLFUuXnjGxMmi1RZzAiA0Sk5S3gV5iMqvL9OQ
mZcvsFx6j7t2o6WD+Szqg3PLgA==
-----END CERTIFICATE-----
";

/// #430: on a first boot the engine starts before stormcert has written the
/// apiserver's CA. That is "not yet": a bearer meanwhile gets a 503 naming
/// the file (not a 401 blaming the config), and once the CA is written the
/// same engine reviews it, with no restart. A CA written but not a
/// certificate yet (half-written) is not yet either.
#[tokio::test]
async fn a_ca_written_after_the_start_brings_kubernetes_auth_up_without_a_restart() {
    use reqwest::Method as M;
    let asked = Arc::new(Mutex::new(Vec::new()));
    let api = apiserver(asked.clone()).await;
    let cadir = TempDir::new().unwrap();
    let ca = cadir.path().join("ca.crt");
    let n = node_kube(
        false,
        Some(KubeAuthConfig { api_url: api.clone(), ca_file: Some(ca.display().to_string()), ..Default::default() }),
    )
    .await;
    assert!(n.state.kube_auth.is_some(), "a missing CA leaves Kubernetes auth configured");
    let g = volume(&n, "g", true).await;

    let (code, said) = call_text(&n, M::DELETE, &format!("/volumes/{g}"), Some("alice-k8s"), None).await;
    assert_eq!(code, 503, "{said}");
    assert!(said.contains(ca.to_str().unwrap()) && said.contains("not there yet"), "{said}");
    assert!(!said.contains("[management.kubernetes]"), "the config is not blamed: {said}");
    assert!(asked.lock().unwrap().is_empty(), "nothing was asked without the CA");

    // Half-written: still not yet, and said so.
    std::fs::write(&ca, "-----BEGIN CERTIFICATE-----\n").unwrap();
    let (code, said) = call_text(&n, M::DELETE, &format!("/volumes/{g}"), Some("alice-k8s"), None).await;
    assert_eq!(code, 503, "{said}");
    assert!(said.contains("not usable yet"), "{said}");

    // stormcert has written it: the same engine reviews the bearer.
    std::fs::write(&ca, TEST_CA).unwrap();
    assert_eq!(call(&n, M::DELETE, &format!("/volumes/{g}"), Some("bob-k8s"), None).await, 403, "reviewed: bob may not");
    assert_eq!(call(&n, M::DELETE, &format!("/volumes/{g}"), Some("alice-k8s"), None).await, 204, "reviewed: alice may");
    assert!(asked.lock().unwrap().iter().any(|b| b["kind"] == "TokenReview"));

    // A CA that is there at the start is read at the start, as before.
    let m = node_kube(
        false,
        Some(KubeAuthConfig { api_url: api, ca_file: Some(ca.display().to_string()), ..Default::default() }),
    )
    .await;
    let g2 = volume(&m, "g2", true).await;
    assert_eq!(call(&m, M::DELETE, &format!("/volumes/{g2}"), Some("alice-k8s"), None).await, 204);
}

/// stormcert reads a machine's attestation with its own ServiceAccount: a
/// bearer a SubjectAccessReview allows `get` on `boothost` of that machine,
/// and nothing else (#216). The TPM mark is the admin's.
#[tokio::test]
async fn stormcert_reads_an_attestation_with_its_own_bearer_and_only_that() {
    use reqwest::Method as M;
    let asked = Arc::new(Mutex::new(Vec::new()));
    let api = apiserver(asked.clone()).await;
    let n = node(false, Some(api)).await;

    // The mark: not the node token (it would let a node downgrade itself).
    let tpm = json!({"tpm": "required"});
    assert_eq!(call(&n, M::PUT, "/boothost/server1/tpm", Some(NODE), Some(tpm.clone())).await, 401);
    assert_eq!(call(&n, M::PUT, "/boothost/server1/tpm", Some("stormcert-k8s"), Some(tpm.clone())).await, 403);
    assert_eq!(call(&n, M::PUT, "/boothost/server1/tpm", Some(ADMIN), Some(tpm.clone())).await, 200);
    assert_eq!(call(&n, M::PUT, "/boothost/server2/tpm", Some("alice-k8s"), Some(json!({"tpm": "none"}))).await, 200);
    assert_eq!(call(&n, M::DELETE, "/boothost/server2/tpm", Some(NODE), None).await, 401);
    assert!(audit(&n).iter().any(|r| r["path"] == "/api/v1/boothost/server1/tpm" && r["who"] == "admin-token"));

    // The read: stormcert's bearer for server1, not server2, and nothing else.
    assert_eq!(call(&n, M::GET, "/boothost/server1/attestation", Some("stormcert-k8s"), None).await, 200);
    assert_eq!(call(&n, M::GET, "/boothost/server2/attestation", Some("stormcert-k8s"), None).await, 403);
    // Since #382 its bearer reads what its role allows (`get` boothost
    // server1) and nothing else.
    assert_eq!(call(&n, M::GET, "/boothost/server1", Some("stormcert-k8s"), None).await, 200);
    assert_eq!(call(&n, M::GET, "/volumes", Some("stormcert-k8s"), None).await, 403);
    assert_eq!(call(&n, M::GET, "/boothost/server1/attestation", Some("nobody"), None).await, 401);
    assert_eq!(call(&n, M::GET, "/boothost/server1/attestation", None, None).await, 401);
    assert_eq!(call(&n, M::GET, "/boothost/server2/attestation", Some(NODE), None).await, 200);
    let sar: Vec<Value> = asked.lock().unwrap().iter().filter(|b| b["kind"] == "SubjectAccessReview").cloned().collect();
    let attrs = &sar.iter().rev().find(|b| b["spec"]["resourceAttributes"]["name"] == "server2").unwrap()["spec"]["resourceAttributes"];
    assert_eq!((attrs["resource"].as_str(), attrs["verb"].as_str(), attrs["name"].as_str()), (Some("boothost"), Some("get"), Some("server2")));

    let v: Value = reqwest::Client::new()
        .get(format!("{}/boothost/server1/attestation", n.base))
        .bearer_auth("stormcert-k8s")
        .send().await.unwrap().json().await.unwrap();
    assert_eq!((v["tpm"].as_str(), v["requires"].as_str(), v["claimed"].as_bool()), (Some("required"), Some("tpm_quote"), Some(false)));
}

/// An admin token is minted into its own file when none is configured, 0600,
/// apart from the node token.
#[test]
fn an_admin_token_is_minted_apart_from_the_node_token() {
    let dir = TempDir::new().unwrap();
    let mut m = stormblock::mgmt::config::ManagementConfig {
        data_dir: Some(dir.path().join("engine").to_string_lossy().to_string()),
        admin_token_file: Some(dir.path().join("admin/admin_token").to_string_lossy().to_string()),
        ..Default::default()
    };
    let r = stormblock::mgmt::auth::resolve(&m).unwrap();
    let admin = r.auth.admin_token.clone().unwrap();
    assert_ne!(Some(admin.clone()), r.auth.api_token);
    let f = dir.path().join("admin/admin_token");
    assert_eq!(std::fs::read_to_string(&f).unwrap().trim(), admin);
    use std::os::unix::fs::PermissionsExt;
    assert_eq!(std::fs::metadata(&f).unwrap().permissions().mode() & 0o777, 0o600);
    assert_eq!(std::fs::metadata(dir.path().join("admin")).unwrap().permissions().mode() & 0o777, 0o700);
    assert_eq!(stormblock::mgmt::auth::resolve(&m).unwrap().auth.admin_token, Some(admin), "kept, not re-minted");
    assert!(!r.auth.audit_only);
    m.admin_gate = Some("audit".into());
    assert!(stormblock::mgmt::auth::resolve(&m).unwrap().auth.audit_only);
}

/// #143: a builder off the node (a Kubernetes bearer allowed `create` on
/// `goldens`) makes a named golden from a stopped VM's disk; forge pulls it
/// with the reply's ticket and import body, checks the digest and records it.
#[tokio::test]
async fn a_stopped_vms_disk_becomes_a_named_golden_that_forge_pulls_with_a_ticket() {
    use sha2::{Digest, Sha256};
    let asked = Arc::new(Mutex::new(Vec::new()));
    let api = apiserver(asked.clone()).await;
    let n = node(false, Some(api)).await;
    let forge = node(false, None).await;
    let c = reqwest::Client::new();

    // The VM's root: a clone of a base golden, written by the guest.
    let (root, base) = {
        let mut vm = n.state.volume_manager.lock().await;
        let base = vm.create_volume_any("golden-base", 4 * MIB).await.unwrap();
        vm.seal_volume(base, None).await.unwrap();
        let root = vm.create_snapshot(base, "default.vm1-root").await.unwrap();
        (root, base)
    };
    let dev = n.state.volume_manager.lock().await.get_volume(&root).unwrap();
    dev.write(MIB, &vec![0x5au8; 4096]).await.unwrap();
    dev.flush().await.unwrap();
    let mut all = vec![0u8; (4 * MIB) as usize];
    dev.read(0, &mut all).await.unwrap();
    let want = hex::encode(Sha256::digest(&all));
    drop(dev);

    let body = json!({ "volume": "default.vm1-root", "name": "bb", "provenance": { "commit": "abc123", "builder": "make-golden.sh" } });
    assert_eq!(call(&n, reqwest::Method::POST, "/goldens", Some(NODE), Some(body.clone())).await, 401, "the node token does not make goldens");
    assert_eq!(call(&n, reqwest::Method::POST, "/goldens", Some("bob-k8s"), Some(body.clone())).await, 403);
    let r = c.post(format!("{}/goldens", n.base)).bearer_auth("alice-k8s").json(&body).send().await.unwrap();
    assert_eq!(r.status().as_u16(), 201);
    let made: Value = r.json().await.unwrap();
    let g = &made["golden"];
    let name = format!("golden-bb-{}", &want[..12]);
    assert_eq!(g["name"], name.as_str(), "{made}");
    assert_eq!(g["sha256"], want.as_str(), "the digest is every byte of the disk");
    assert_eq!(g["parent"], "golden-base");
    assert_eq!(g["source"]["name"], "default.vm1-root");
    assert_eq!(g["provenance"]["commit"], "abc123");
    assert_eq!(g["made_by"], "kubernetes:alice");
    let sar: Vec<Value> = asked.lock().unwrap().iter().filter(|b| b["kind"] == "SubjectAccessReview").cloned().collect();
    assert!(sar.iter().any(|b| b["spec"]["resourceAttributes"]["resource"] == "goldens" && b["spec"]["resourceAttributes"]["verb"] == "create"), "{sar:?}");
    {
        let vm = n.state.volume_manager.lock().await;
        let gid = stormblock::volume::VolumeId(g["volume_id"].as_str().unwrap().parse().unwrap());
        assert!(vm.is_sealed(&gid), "the golden is sealed");
        assert!(!vm.is_sealed(&root), "the VM's own volume is left as it was");
        assert_eq!(vm.parent(&gid), Some(root));
        let _ = base;
    }

    // The same content again is the golden already here; nothing new.
    let again: Value = c.post(format!("{}/goldens", n.base)).bearer_auth("alice-k8s").json(&body).send().await.unwrap().json().await.unwrap();
    assert_eq!(again["existing"], true);
    assert_eq!(again["golden"]["volume_id"], g["volume_id"]);
    let goldens = n.state.volume_manager.lock().await.list_volumes().await.into_iter().filter(|v| v.1.starts_with("golden-bb-")).count();
    assert_eq!(goldens, 1, "no pending snapshot left behind");

    // The ticket: the golden's bytes, by range, to the ticket alone.
    let url = made["ticket"]["url"].as_str().unwrap().to_string();
    assert!(url.starts_with("http://"), "{url}");
    let r = c.get(&url).header("Range", format!("bytes={}-{}", MIB, MIB + 9)).send().await.unwrap();
    assert_eq!(r.status().as_u16(), 206);
    assert_eq!(r.bytes().await.unwrap().to_vec(), vec![0x5au8; 10]);
    let bare = url.split('?').next().unwrap();
    assert_eq!(c.get(bare).send().await.unwrap().status().as_u16(), 401, "no ticket, no content");
    assert_eq!(c.get(format!("{bare}?ticket=nope")).send().await.unwrap().status().as_u16(), 401);
    let other = url.replace(&format!("/goldens/{name}/"), "/goldens/golden-base/");
    assert_eq!(c.get(other).send().await.unwrap().status().as_u16(), 401, "a ticket reads its own golden only");

    // Forge pulls with the reply's import body, as is.
    let import = |b: Value| {
        let (c, base) = (c.clone(), forge.base.clone());
        async move {
            let st: Value = c.post(format!("{base}/volumes/import")).bearer_auth(ADMIN).json(&b).send().await.unwrap().json().await.unwrap();
            let id = st["id"].as_str().unwrap().to_string();
            for _ in 0..400 {
                let s: Value = c.get(format!("{base}/volumes/import/{id}")).bearer_auth(ADMIN).send().await.unwrap().json().await.unwrap();
                if s["state"] == "done" || s["state"] == "failed" {
                    return s;
                }
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
            panic!("import {id} never finished");
        }
    };
    let mut ib = made["import"].clone();
    ib["verify"] = json!(false);
    let done = import(ib.clone()).await;
    assert_eq!(done["state"], "done", "{done}");
    let rec: Value = c.get(format!("{}/goldens/{name}", forge.base)).bearer_auth(NODE).send().await.unwrap().json().await.unwrap();
    assert_eq!(rec["how"], "imported");
    assert_eq!(rec["sha256"], want.as_str());
    assert_eq!(rec["parent"], "golden-base");
    assert_eq!(rec["provenance"]["commit"], "abc123");
    assert!(!rec["from"].as_str().unwrap().contains("ticket"), "the ticket is not kept: {rec}");

    // Content that is not the digest it claims is refused.
    ib["name"] = json!("golden-bb-wrong");
    ib["sha256"] = json!("0".repeat(64));
    let bad = import(ib).await;
    assert_eq!(bad["state"], "failed", "{bad}");
    assert_eq!(bad["phase"], "verify", "{bad}");
}

/// #66: a drive that carries a slab `POST /api/v1/slabs` formatted (which
/// opens a device of its own) is not closed unless forced.
#[tokio::test]
async fn a_drive_carrying_an_api_formatted_slab_is_not_closed() {
    let n = node(false, None).await;
    let c = reqwest::Client::new();
    let path = n.dir.path().join("disk.bin").to_string_lossy().to_string();
    let r = c.post(format!("{}/drives", n.base)).bearer_auth(NODE).json(&json!({ "path": path, "size_bytes": 64 * MIB })).send().await.unwrap();
    assert!(r.status().is_success(), "{}", r.text().await.unwrap());
    let r = c.post(format!("{}/slabs", n.base)).bearer_auth(ADMIN).json(&json!({ "device_path": path, "slot_size": MIB })).send().await.unwrap();
    assert!(r.status().is_success(), "{}", r.text().await.unwrap());
    for _ in 0..200 {
        let on = n.state.slab_registry.read().await.iter().any(|(_, s)| s.device().id().path == path);
        if on {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    let enc: String = path.bytes().map(|b| format!("%{b:02X}")).collect();
    let r = c.delete(format!("{}/drives/{enc}", n.base)).bearer_auth(ADMIN).send().await.unwrap();
    assert_eq!(r.status().as_u16(), 409, "{}", r.text().await.unwrap());
    let still: Value = c.get(format!("{}/drives", n.base)).bearer_auth(NODE).send().await.unwrap().json().await.unwrap();
    assert!(still.to_string().contains(&path), "the drive is still listed: {still}");
    let r = c.delete(format!("{}/drives/{enc}?force=true", n.base)).bearer_auth(ADMIN).send().await.unwrap();
    assert!(r.status().is_success(), "force closes it: {}", r.text().await.unwrap());
}

/// #65: a drive's id is who it is, not minted per open: the same after a
/// close and reopen, and on another engine (a restart), and addressable by it.
#[tokio::test]
async fn a_drive_keeps_its_id_across_opens_and_restarts() {
    let n = node(false, None).await;
    let c = reqwest::Client::new();
    let path = n.dir.path().join("disk.bin").to_string_lossy().to_string();
    let open = |base: String| {
        let (c, path) = (c.clone(), path.clone());
        async move {
            let r: Value = c.post(format!("{base}/drives")).bearer_auth(NODE).json(&json!({ "path": path, "size_bytes": 16 * MIB })).send().await.unwrap().json().await.unwrap();
            r["uuid"].as_str().unwrap_or_else(|| panic!("{r}")).to_string()
        }
    };
    let first = open(n.base.clone()).await;
    let r = c.delete(format!("{}/drives/{first}", n.base)).bearer_auth(ADMIN).send().await.unwrap();
    assert!(r.status().is_success(), "closed by its id: {}", r.text().await.unwrap());
    let again = open(n.base.clone()).await;
    assert_eq!(again, first, "the same drive, the same id");

    let other = node(false, None).await;
    assert_eq!(open(other.base.clone()).await, first, "and on another engine: a restart keeps it");
    let got = c.get(format!("{}/drives/{first}", other.base)).bearer_auth(NODE).send().await.unwrap();
    assert_eq!(got.status().as_u16(), 200);

    let elsewhere = n.dir.path().join("other.bin").to_string_lossy().to_string();
    let r: Value = c.post(format!("{}/drives", n.base)).bearer_auth(NODE).json(&json!({ "path": elsewhere, "size_bytes": 16 * MIB })).send().await.unwrap().json().await.unwrap();
    assert_ne!(r["uuid"].as_str().unwrap(), first, "another drive, another id");
}


/// A cluster worker runs no apiserver (#557): its engine reviews at the cluster
/// while the record names it, with the token the cluster issued, and goes back
/// to its own apiserver when a release removes the record.
#[tokio::test]
async fn a_worker_with_no_local_apiserver_reviews_at_the_cluster() {
    use reqwest::Method as M;
    let asked = Arc::new(Mutex::new(Vec::new()));
    let cluster = apiserver(asked.clone()).await;
    let own = apiserver(Arc::new(Mutex::new(Vec::new()))).await;
    let rec_dir = TempDir::new().unwrap();
    let rec = rec_dir.path().join("engine-cluster.json");
    let write = |v: Value| {
        let tmp = rec.with_extension("tmp");
        std::fs::write(&tmp, v.to_string()).unwrap();
        std::fs::rename(&tmp, &rec).unwrap();
    };
    let record = json!({"api_url": cluster, "ca": "", "token": "issued-by-the-cluster"});

    // Nothing listens at the worker's own 127.0.0.1:6443.
    let worker = node_following(false, Some("http://127.0.0.1:1".into()), Some(rec.to_str().unwrap())).await;
    let (status, said) = call_text(&worker, M::POST, "/release", Some("alice-k8s"), Some(json!({"erase": "once", "dry_run": true}))).await;
    assert_eq!(status, 503, "as stormcentral#360 saw");
    // 12.69 said only the address: the 503 names the missing record (#557).
    assert!(said.contains("cluster record at") && said.contains(rec.to_str().unwrap()), "{said}");
    // Just started, the connection refused: an own apiserver still coming up
    // is said first (#749: every SNO reboot).
    assert!(said.contains("not answering yet") && said.contains("retry"), "{said}");

    write(record.clone());
    let released = call(&worker, M::POST, "/release", Some("alice-k8s"), Some(json!({"erase": "once", "dry_run": true}))).await;
    assert_eq!(released, 200, "a reviewed release on a worker: its dry run, through the whole gate");
    assert_eq!(call(&worker, M::POST, "/release", Some("user-k8s"), Some(json!({"erase": "once", "dry_run": true}))).await, 403, "the cluster's RBAC decides");
    assert_eq!(call(&worker, M::POST, "/release", Some("not-a-token"), Some(json!({"erase": "once", "dry_run": true}))).await, 401);
    let reviewer = asked.lock().unwrap().iter().find(|b| b["kind"] == "TokenReview").unwrap()["reviewer"].clone();
    assert_eq!(reviewer, "Bearer issued-by-the-cluster", "the cluster's own token, not the node's");

    // A renewal: the new token, with no restart.
    write(json!({"api_url": cluster, "ca": "", "token": "renewed"}));
    asked.lock().unwrap().clear();
    assert_eq!(call(&worker, M::GET, "/volumes", Some("user-k8s"), None).await, 200);
    assert_eq!(asked.lock().unwrap().iter().find(|b| b["kind"] == "TokenReview").unwrap()["reviewer"], "Bearer renewed");

    // A record it cannot use: nothing reviewed, and its own apiserver not asked.
    let joined = node_following(false, Some(own), Some(rec.to_str().unwrap())).await;
    for bad in [
        json!({"api_url": cluster, "ca": ""}),
        json!({"api_url": "http://192.168.16.96:7443", "ca": "", "token": "t"}),
        json!({"api_url": "https://192.168.16.96:7443", "ca": "", "token": "t"}),
    ] {
        write(bad.clone());
        assert_eq!(call(&joined, M::POST, "/release", Some("alice-k8s"), Some(json!({"erase": "once", "dry_run": true}))).await, 503, "{bad}");
    }
    // A usable record whose cluster does not answer (its VIP down): no word of a missing record.
    write(json!({"api_url": "http://127.0.0.1:1", "ca": "", "token": "t"}));
    let (status, said) = call_text(&joined, M::POST, "/release", Some("alice-k8s"), Some(json!({"erase": "once", "dry_run": true}))).await;
    assert_eq!(status, 503, "the cluster is down");
    assert!(said.contains("127.0.0.1:1") && !said.contains("no cluster record"), "{said}");
    std::fs::write(&rec, "not json").unwrap();
    assert_eq!(call(&joined, M::POST, "/release", Some("alice-k8s"), Some(json!({"erase": "once", "dry_run": true}))).await, 503, "not json");

    // Released: the record gone, and its own apiserver reviews again.
    std::fs::remove_file(&rec).unwrap();
    assert_eq!(call(&joined, M::POST, "/release", Some("alice-k8s"), Some(json!({"erase": "once", "dry_run": true}))).await, 200, "its own apiserver reviews again");
    assert_eq!(call(&worker, M::POST, "/release", Some("alice-k8s"), Some(json!({"erase": "once", "dry_run": true}))).await, 503, "what the cluster said is forgotten, and this node has no apiserver of its own to ask");
}

/// forge's stormcert gives the engine forge's trust and can do nothing else
/// to forge (#555), and `update`, which every storage-user holds, does not
/// reach what every booting node is handed.
#[tokio::test]
async fn forges_stormcert_sets_the_trust_and_nothing_else() {
    use reqwest::Method as M;
    let asked = Arc::new(Mutex::new(Vec::new()));
    let api = apiserver(asked.clone()).await;
    let n = node(false, Some(api)).await;
    let trust = json!({
        "ca": "-----BEGIN CERTIFICATE-----\nMIIB\n-----END CERTIFICATE-----\n",
        "bootstrap_token": "abc.def"
    });

    assert_eq!(call(&n, M::PUT, "/forge/trust", Some("forge-signer-k8s"), Some(trust.clone())).await, 200, "the trust is set");
    assert_eq!(call(&n, M::GET, "/forge/trust", Some("forge-signer-k8s"), None).await, 200, "and read");
    assert_eq!(call(&n, M::DELETE, "/forge/trust", Some("forge-signer-k8s"), None).await, 403, "not taken away");
    assert_eq!(call(&n, M::PUT, "/forge", Some("forge-signer-k8s"), Some(json!({}))).await, 403, "forge not turned on");
    assert_eq!(call(&n, M::DELETE, "/forge", Some("forge-signer-k8s"), None).await, 403, "or off");

    assert_eq!(call(&n, M::PUT, "/forge/trust", Some("user-k8s"), Some(trust.clone())).await, 403, "a storage-user holds update, not this");
    assert_eq!(call(&n, M::PUT, "/forge/trust", Some("alice-k8s"), Some(trust)).await, 200, "storage-admin holds everything");

    let verbs: Vec<String> = asked
        .lock()
        .unwrap()
        .iter()
        .filter(|b| b["kind"] == "SubjectAccessReview" && b["spec"]["resourceAttributes"]["resource"] == "forge")
        .map(|b| b["spec"]["resourceAttributes"]["verb"].as_str().unwrap().to_string())
        .collect();
    assert!(verbs.iter().any(|v| v == "settrust"), "{verbs:?}");
    assert!(verbs.iter().any(|v| v == "destroy"), "{verbs:?}");
    assert!(!verbs.iter().any(|v| v == "update"), "{verbs:?}");
}

/// #382 (owner's (A) on stormcos#241): a Kubernetes bearer is reviewed for
/// ordinary verbs too; destructive verbs are reviewed as `destroy`, which
/// only storage-admin holds. storage-user clones and attaches and is refused
/// a destructive verb; storage-viewer only reads; no bearer is the node
/// token's rules.
#[tokio::test]
async fn a_storage_user_bearer_clones_and_attaches_and_never_destroys() {
    use reqwest::Method as M;
    let asked = Arc::new(Mutex::new(Vec::new()));
    let api = apiserver(asked.clone()).await;
    let n = node(false, Some(api)).await;
    let golden = volume(&n, "base.golden", true).await;

    // storage-user: reads, creates, clones, attaches.
    assert_eq!(call(&n, M::GET, "/volumes", Some("user-k8s"), None).await, 200);
    assert_eq!(call(&n, M::GET, &format!("/volumes/{golden}"), Some("user-k8s"), None).await, 200);
    assert_eq!(call(&n, M::POST, "/volumes", Some("user-k8s"), Some(json!({"name": "scratch", "size": "4M"}))).await, 201);
    let clone = reqwest::Client::new()
        .post(format!("{}/volumes/{golden}/clone", n.base))
        .bearer_auth("user-k8s")
        .json(&json!({"name": "vm1-root"}))
        .send()
        .await
        .unwrap();
    assert_eq!(clone.status().as_u16(), 201, "{}", clone.text().await.unwrap());
    let attach = call(&n, M::POST, "/volumes/vm1-root/attach", Some("user-k8s"), Some(json!({}))).await;
    assert!(attach != 401 && attach != 403, "attach is the user's to ask: {attach}");
    // …and never a destructive verb.
    assert_eq!(call(&n, M::DELETE, &format!("/volumes/{golden}"), Some("user-k8s"), None).await, 403, "a golden's delete");
    assert_eq!(call(&n, M::POST, "/slabs", Some("user-k8s"), Some(json!({"device_path": "/nope"}))).await, 403, "a format");
    assert_eq!(call(&n, M::PUT, "/forge", Some("user-k8s"), Some(json!({}))).await, 403, "forge on");

    // storage-viewer: reads only.
    assert_eq!(call(&n, M::GET, "/volumes", Some("viewer-k8s"), None).await, 200);
    assert_eq!(call(&n, M::POST, "/volumes", Some("viewer-k8s"), Some(json!({"name": "v", "size": "4M"}))).await, 403);

    // What was asked: list, get, create, update (the clone), and destroy.
    let sar: Vec<(String, String)> = asked
        .lock()
        .unwrap()
        .iter()
        .filter(|b| b["kind"] == "SubjectAccessReview" && b["spec"]["user"] == "system:serviceaccount:vmimages:vmimages")
        .map(|b| {
            let ra = &b["spec"]["resourceAttributes"];
            (ra["resource"].as_str().unwrap().to_string(), ra["verb"].as_str().unwrap().to_string())
        })
        .collect();
    for want in [("volumes", "list"), ("volumes", "get"), ("volumes", "create"), ("volumes", "update"), ("volumes", "destroy"), ("slabs", "destroy")] {
        assert!(sar.iter().any(|(r, v)| r == want.0 && v == want.1), "{want:?} not asked: {sar:?}");
    }

    // No bearer, a bad one: the node token's rules, as before.
    assert_eq!(call(&n, M::GET, "/volumes", None, None).await, 401);
    assert_eq!(call(&n, M::GET, "/volumes", Some("nobody"), None).await, 401);
    assert_eq!(call(&n, M::GET, "/volumes", Some(NODE), None).await, 200);
    // A node with no apiserver named reviews nothing: a bearer is no credential.
    let m = node(false, None).await;
    assert_eq!(call(&m, M::GET, "/volumes", Some("user-k8s"), None).await, 401);
}

/// #219: a volume is renamed by `PATCH /api/v1/volumes/{id} {name}`: the
/// admin's (destructive), refused for a name another volume has, and for a
/// sealed one unless forced. The listing (the catalog a persist publishes)
/// shows the new name; lookups by the old name no longer find it.
#[tokio::test]
async fn a_volume_is_renamed_by_the_admin_and_a_golden_only_with_force() {
    use reqwest::Method as M;
    let n = node(false, None).await;
    let c = reqwest::Client::new();
    let pvc = volume(&n, "standby-pvc-ext4j-64m-1a2b", false).await;
    let _other = volume(&n, "taken", false).await;
    let golden = volume(&n, "base.golden", true).await;

    let rename = |id: String, body: Value, tok: &'static str| {
        let (c, base) = (c.clone(), n.base.clone());
        async move {
            let r = c.patch(format!("{base}/volumes/{id}")).bearer_auth(tok).json(&body).send().await.unwrap();
            let s = r.status().as_u16();
            (s, r.json::<Value>().await.unwrap_or_default())
        }
    };
    assert_eq!(rename(pvc.clone(), json!({"name": "default.data-web-0"}), NODE).await.0, 401, "the node token does not rename");
    let (s, body) = rename(pvc.clone(), json!({"name": "default.data-web-0"}), ADMIN).await;
    assert_eq!(s, 200, "{body}");
    assert_eq!((body["previous"].as_str(), body["renamed"].as_bool()), (Some("standby-pvc-ext4j-64m-1a2b"), Some(true)));

    let list: Value = c.get(format!("{}/volumes", n.base)).bearer_auth(NODE).send().await.unwrap().json().await.unwrap();
    let names: Vec<&str> = list["items"].as_array().or(list.as_array()).unwrap().iter().filter_map(|v| v["name"].as_str()).collect();
    assert!(names.contains(&"default.data-web-0") && !names.contains(&"standby-pvc-ext4j-64m-1a2b"), "{names:?}");
    assert_eq!(call(&n, M::GET, "/volumes/default.data-web-0", Some(NODE), None).await, 200, "found by its new name");
    assert_eq!(call(&n, M::GET, "/volumes/standby-pvc-ext4j-64m-1a2b", Some(NODE), None).await, 404);

    assert_eq!(rename(pvc.clone(), json!({"name": "taken"}), ADMIN).await.0, 409, "another volume's name");
    assert_eq!(rename(pvc.clone(), json!({"name": "a/b"}), ADMIN).await.0, 400);
    assert_eq!(rename(pvc.clone(), json!({"name": "default.data-web-0"}), ADMIN).await.1["renamed"], false, "the same name: nothing to do");

    let (s, body) = rename(golden.clone(), json!({"name": "base-v2.golden"}), ADMIN).await;
    assert_eq!(s, 409, "a golden goes by its name: {body}");
    let (s, body) = rename(golden.clone(), json!({"name": "base-v2.golden", "force": true}), ADMIN).await;
    assert_eq!(s, 200, "{body}");
    assert!(audit(&n).iter().any(|r| r["method"] == "PATCH" && r["who"] == "admin-token"), "a rename is audited");
}

/// #271: a sealed volume's digest is the sha256 of every byte, on the node
/// token; read once per seal and kept; an unsealed volume has none (409);
/// unsealed, written and sealed again, it is read afresh.
#[tokio::test]
async fn a_sealed_volumes_digest_is_every_byte_and_kept_for_its_seal() {
    use sha2::{Digest, Sha256};
    let n = node(false, None).await;
    let c = reqwest::Client::new();
    let id = volume(&n, "golden-x", false).await;
    let vid = stormblock::volume::VolumeId(id.parse().unwrap());
    let bytes = |fill: u8| vec![fill; (4 * MIB) as usize];
    let dev = n.state.volume_manager.lock().await.get_volume(&vid).unwrap();
    dev.write(0, &bytes(0x3C)).await.unwrap();
    dev.flush().await.unwrap();
    let digest = |q: &'static str| {
        let (c, base, id) = (c.clone(), n.base.clone(), id.clone());
        async move {
            let r = c.get(format!("{base}/volumes/{id}/digest{q}")).bearer_auth(NODE).send().await.unwrap();
            (r.status().as_u16(), r.json::<Value>().await.unwrap_or_default())
        }
    };
    assert_eq!(digest("").await.0, 409, "unsealed: no digest");
    assert_eq!(call(&n, reqwest::Method::POST, &format!("/volumes/{id}/seal"), Some(ADMIN), Some(json!({"force": true}))).await, 200);

    let (s, first) = digest("").await;
    assert_eq!(s, 200, "{first}");
    assert_eq!(first["sha256"], hex::encode(Sha256::digest(bytes(0x3C))), "every byte");
    assert_eq!(first["size_bytes"], 4 * MIB);
    assert_eq!(first["cached"], false);
    let (_, again) = digest("").await;
    // Each verification reads the current legs: a sealed drive can return
    // different bytes without a seal-epoch change (#828).
    assert_eq!((again["sha256"].clone(), again["cached"].clone()), (first["sha256"].clone(), json!(false)), "read again for this seal");
    let (_, refreshed) = digest("?refresh=true").await;
    assert_eq!((refreshed["sha256"].clone(), refreshed["cached"].clone()), (first["sha256"].clone(), json!(false)));
    assert_eq!(call(&n, reqwest::Method::GET, "/volumes/golden-x/digest", Some(NODE), None).await, 200, "by name too");

    // Unsealed, written, sealed again: the old digest is not the answer.
    assert_eq!(call(&n, reqwest::Method::DELETE, &format!("/volumes/{id}/seal"), Some(ADMIN), None).await, 200);
    assert_eq!(digest("").await.0, 409);
    dev.write(0, &bytes(0x7E)).await.unwrap();
    dev.flush().await.unwrap();
    assert_eq!(call(&n, reqwest::Method::POST, &format!("/volumes/{id}/seal"), Some(ADMIN), Some(json!({"force": true}))).await, 200);
    let (_, resealed) = digest("").await;
    assert_eq!(resealed["sha256"], hex::encode(Sha256::digest(bytes(0x7E))));
    assert_eq!(resealed["cached"], false);
}

/// #166: the web UI (feature `ui`) is behind the same check as the API: no
/// token, no page and no form; the node token reads its pages; its forms
/// (creating and deleting arrays, volumes, exports) need the admin token:
/// the node token is refused by the admin gate (401, as for any destructive
/// verb).
#[cfg(feature = "ui")]
#[tokio::test]
async fn the_web_ui_is_behind_the_token_and_its_forms_behind_the_admin_gate() {
    let n = node(false, None).await;
    let root = n.base.trim_end_matches("/api/v1").to_string();
    let call_ui = |m: reqwest::Method, path: &str, tok: Option<&str>| {
        let mut r = reqwest::Client::builder().redirect(reqwest::redirect::Policy::none()).build().unwrap().request(m, format!("{root}{path}"));
        if let Some(t) = tok {
            r = r.bearer_auth(t);
        }
        r.form(&[("name", "ui-made"), ("size", "4M")]).send()
    };
    for p in ["/ui/", "/ui/volumes", "/"] {
        assert_eq!(call_ui(reqwest::Method::GET, p, None).await.unwrap().status(), 401, "GET {p} with no token");
    }
    assert_eq!(call_ui(reqwest::Method::GET, "/ui/volumes", Some(NODE)).await.unwrap().status(), 200, "the node token reads a page");
    for (m, p) in [(reqwest::Method::POST, "/ui/volumes"), (reqwest::Method::POST, "/ui/arrays"), (reqwest::Method::DELETE, "/ui/volumes/x")] {
        assert_eq!(call_ui(m.clone(), p, None).await.unwrap().status(), 401, "{m} {p} with no token");
        // As every destructive verb answers the node token (#274).
        let r = call_ui(m.clone(), p, Some(NODE)).await.unwrap();
        assert_eq!(r.status(), 401, "{m} {p} with the node token");
        assert!(r.text().await.unwrap().contains("admin token required"), "{m} {p}: the admin gate says why");
    }
    assert!(n.state.volume_manager.lock().await.list_volumes().await.iter().all(|v| v.1 != "ui-made"), "nothing was made");
    assert_ne!(call_ui(reqwest::Method::POST, "/ui/volumes", Some(ADMIN)).await.unwrap().status(), 401, "the admin token gets through the gate");
}

/// #422 (the owner's option 1 on stormbootx-test#2): a storage-user (with
/// `delete`, as stormcos#557 grants it) removes what it created itself and
/// nothing else. It imports an image, adds `boothost/<mac>`, the machine
/// claims (a host golden, its synonym and a boot clone, made for it), and
/// then it detaches and deletes the clone, the synonyms, the golden, the
/// image and the host record. Another storage-user gets 403 on each of
/// those, and on the node's own (unrecorded) volumes the first does too.
#[tokio::test]
async fn a_storage_user_deletes_what_it_created_and_nothing_else() {
    use reqwest::Method as M;
    const ME: &str = "tester-k8s";
    const THEM: &str = "other-tester-k8s";
    const SA: &str = "kubernetes:system:serviceaccount:stormbootx-test:runner";
    let asked = Arc::new(Mutex::new(Vec::new()));
    let api = apiserver(asked.clone()).await;
    let n = node(false, Some(api)).await;
    let c = reqwest::Client::new();
    let theirs = volume(&n, "node-scratch", false).await;
    let theirs_sealed = volume(&n, "node-golden", true).await;

    // Import an image, labelled with its run.
    let image = n.dir.path().join("boot.raw");
    std::fs::write(&image, vec![0x5Au8; (4 * MIB) as usize]).unwrap();
    let r = c
        .post(format!("{}/volumes/import", n.base))
        .bearer_auth(ME)
        .json(&json!({"name": "boot-image", "file": image.to_str().unwrap(), "format": "raw",
                      "labels": {"storm.io/test-run": "run-1"}}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status().as_u16(), 202, "{}", r.text().await.unwrap());
    let job: Value = r.json().await.unwrap();
    let mut img = Value::Null;
    for _ in 0..200 {
        img = c.get(format!("{}/volumes/import/{}", n.base, job["id"].as_str().unwrap())).bearer_auth(ME).send().await.unwrap().json().await.unwrap();
        if img["state"] == "done" || img["state"] == "failed" {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    assert_eq!(img["state"], "done", "{img}");
    let v: Value = c.get(format!("{}/volumes/boot-image", n.base)).bearer_auth(ME).send().await.unwrap().json().await.unwrap();
    assert_eq!(v["creator"], SA, "{v}");
    assert_eq!(v["labels"]["storm.io/test-run"], "run-1");

    // Its host, and the machine's claim.
    let mac = "mac-0a0b0c0d0e0f";
    assert_eq!(
        call(&n, M::POST, "/synonyms", Some(ME), Some(json!({"namespace": "boothost", "name": mac, "volume": "boot-image"}))).await,
        201
    );
    let claim: Value = c.post(format!("{}/synonyms/boothost/{mac}/claim", n.base)).json(&json!({})).send().await.unwrap().json().await.unwrap();
    let clone = claim["volume"]["id"].as_str().map(str::to_string).unwrap_or_else(|| panic!("the claim names its clone: {claim}"));
    let golden = claim["host_golden"]["volume"].as_str().map(str::to_string).unwrap_or_else(|| panic!("{claim}"));
    let s: Value = c.get(format!("{}/synonyms/hostgolden/{mac}", n.base)).bearer_auth(ME).send().await.unwrap().json().await.unwrap();
    assert_eq!(s["creator"], SA, "the claim's host golden synonym is the host's creator's: {s}");
    let g: Value = c.get(format!("{}/volumes/{golden}", n.base)).bearer_auth(ME).send().await.unwrap().json().await.unwrap();
    assert_eq!(g["creator"], SA, "the host golden too: {g}");
    let host: Value = c.get(format!("{}/boothost/{mac}", n.base)).bearer_auth(ME).send().await.unwrap().json().await.unwrap();
    assert_eq!(host["creator"], SA, "{host}");

    // Somebody else's: 403 on every one.
    for (m, path) in [
        (M::DELETE, format!("/volumes/{clone}/attach")),
        (M::DELETE, format!("/volumes/{clone}")),
        (M::DELETE, format!("/synonyms/hostgolden/{mac}")),
        (M::DELETE, format!("/synonyms/boothost/{mac}")),
        (M::DELETE, format!("/volumes/{golden}")),
        (M::DELETE, "/volumes/boot-image".to_string()),
        (M::DELETE, format!("/boothost/{mac}")),
    ] {
        assert_eq!(call(&n, m, &path, Some(THEM), None).await, 403, "{path} by another storage-user");
    }
    // The node's own volumes (no record): never the storage-user's.
    assert_eq!(call(&n, M::DELETE, &format!("/volumes/{theirs}"), Some(ME), None).await, 403, "an unrecorded volume");
    assert_eq!(call(&n, M::DELETE, &format!("/volumes/{theirs}/attach"), Some(ME), None).await, 403);
    assert_eq!(call(&n, M::DELETE, &format!("/volumes/{theirs_sealed}"), Some(ME), None).await, 403);

    // Its own: removed, in the test's order.
    let detach = call(&n, M::DELETE, &format!("/volumes/{clone}/attach"), Some(ME), None).await;
    assert!(detach != 401 && detach != 403, "its own clone's detach: {detach}");
    assert_eq!(call(&n, M::DELETE, &format!("/volumes/{clone}"), Some(ME), None).await, 204, "its boot clone");
    assert_eq!(call(&n, M::DELETE, &format!("/synonyms/hostgolden/{mac}"), Some(ME), None).await, 200);
    assert_eq!(call(&n, M::DELETE, &format!("/synonyms/boothost/{mac}"), Some(ME), None).await, 200);
    assert_eq!(call(&n, M::DELETE, &format!("/volumes/{golden}"), Some(ME), None).await, 204, "its host golden (sealed)");
    assert_eq!(call(&n, M::DELETE, "/volumes/boot-image", Some(ME), None).await, 204, "its image (sealed)");
    assert_eq!(call(&n, M::DELETE, &format!("/boothost/{mac}"), Some(ME), None).await, 200, "its host record");
    assert_eq!(call(&n, M::GET, &format!("/boothost/{mac}"), Some(ME), None).await, 404, "gone");
    let left: Value = c.get(format!("{}/volumes", n.base)).bearer_auth(ME).send().await.unwrap().json().await.unwrap();
    let names: Vec<String> = left["items"].as_array().unwrap().iter().filter_map(|v| v["name"].as_str().map(str::to_string)).collect();
    assert!(!names.iter().any(|n| n.starts_with("boothost-") || n.starts_with("hostgolden-") || n == "boot-image"), "{names:?}");

    // Reviewed as `delete`, said in the audit log; the node's are still `destroy`.
    let a = audit(&n);
    assert!(a.iter().any(|r| r["who"] == SA && r["verb"] == "delete" && r["decision"] == "allowed"
        && r["reason"].as_str().is_some_and(|s| s.contains("its own"))), "{a:?}");
    assert!(a.iter().any(|r| r["who"] == SA && r["verb"] == "destroy" && r["decision"] == "refused"), "{a:?}");
    // The admin token's rules are unchanged.
    assert_eq!(call(&n, M::DELETE, &format!("/volumes/{theirs_sealed}"), Some(ADMIN), None).await, 204);
}

/// #384: a volume sealed on this node is digested in the background (no
/// request waits for it), and `GET …/digest` and health say so.
#[tokio::test]
async fn a_sealed_volumes_seal_digest_is_taken_in_the_background_and_reported() {
    let n = node(false, None).await;
    n.state.start_digests();
    let c = reqwest::Client::new();
    let id = volume(&n, "golden-d", false).await;
    let vid = stormblock::volume::VolumeId(id.parse().unwrap());
    let dev = n.state.volume_manager.lock().await.get_volume(&vid).unwrap();
    dev.write(0, &vec![0x3Cu8; (4 * MIB) as usize]).await.unwrap();
    dev.flush().await.unwrap();
    n.state.volume_manager.lock().await.seal_volume(vid, None).await.unwrap();

    // Up to 30 s: in one process with every other test (plain `cargo test`),
    // the background digest shares the machine with them (#585).
    let mut seal = Value::Null;
    for _ in 0..600 {
        let r = c.get(format!("{}/volumes/{id}/digest", n.base)).bearer_auth(NODE).send().await.unwrap();
        let v: Value = r.json().await.unwrap();
        if !v["seal"].is_null() {
            seal = v["seal"].clone();
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    assert_eq!(seal["scheme"], "sb-seal-1", "the seal digest arrived: {seal}");
    assert_eq!(seal["verdict"], "intact");
    assert_eq!(seal["sha256"].as_str().unwrap().len(), 64);
    let h: Value = c.get(format!("{}/health", n.base)).send().await.unwrap().json().await.unwrap();
    assert_eq!(h["digests"]["intact"], 1, "{h}");
    assert_eq!(h["digests"]["mismatch"], 0);
}

/// #408: a volume belongs to a namespace. A family's bearer (a RoleBinding
/// in `nana` on forge's apiserver) makes, reads and lists its own
/// namespace's volumes and no other's; a name is unique within `nana`; a
/// namespace's quota is kept; `?namespace=` resolves a name.
#[tokio::test]
async fn a_familys_bearer_keeps_to_its_namespace_and_its_quota() {
    use reqwest::Method as M;
    const NANA: &str = "nana-k8s";
    let asked = Arc::new(Mutex::new(Vec::new()));
    let api = apiserver(asked.clone()).await;
    let n = node(false, Some(api)).await;
    let c = reqwest::Client::new();
    let stormcos_img = volume(&n, "img", false).await;

    // In its namespace: made; in the default one (nothing named): refused.
    let r = c.post(format!("{}/volumes", n.base)).bearer_auth(NANA)
        .json(&json!({"name": "img", "size": "4M", "namespace": "nana"})).send().await.unwrap();
    assert_eq!(r.status().as_u16(), 201, "{}", r.text().await.unwrap());
    let v: Value = r.json().await.unwrap();
    assert_eq!(v["namespace"], "nana", "{v}");
    let nana_img = v["id"].as_str().unwrap().to_string();
    assert_eq!(call(&n, M::POST, "/volumes", Some(NANA), Some(json!({"name": "x", "size": "4M"}))).await, 403, "stormcos's namespace");
    assert_eq!(call(&n, M::POST, "/volumes", Some(NODE), Some(json!({"name": "x", "size": "4M", "namespace": "Not_A_Label"}))).await, 400);

    // A name is unique within nana; the same name in stormcos is another volume.
    let again = c.post(format!("{}/volumes", n.base)).bearer_auth(NANA)
        .json(&json!({"name": "img", "size": "4M", "namespace": "nana"})).send().await.unwrap();
    assert_eq!(again.status().as_u16(), 409);
    let body: Value = again.json().await.unwrap();
    assert_eq!((body["code"].as_str(), body["volume"].as_str()), (Some("name_taken"), Some(nana_img.as_str())), "{body}");

    // `img` is two volumes; `?namespace=` says which.
    assert_eq!(call(&n, M::GET, "/volumes/img", Some(NODE), None).await, 409);
    let one: Value = c.get(format!("{}/volumes/img?namespace=nana", n.base)).bearer_auth(NODE).send().await.unwrap().json().await.unwrap();
    assert_eq!(one["id"].as_str(), Some(nana_img.as_str()), "{one}");
    let one: Value = c.get(format!("{}/volumes/img?namespace=stormcos", n.base)).bearer_auth(NODE).send().await.unwrap().json().await.unwrap();
    assert_eq!(one["id"].as_str(), Some(stormcos_img.as_str()), "{one}");

    // Its own volume, by id or by name in its namespace; never stormcos's.
    assert_eq!(call(&n, M::GET, &format!("/volumes/{nana_img}"), Some(NANA), None).await, 200);
    assert_eq!(call(&n, M::GET, "/volumes/img?namespace=nana", Some(NANA), None).await, 200);
    assert_eq!(call(&n, M::GET, &format!("/volumes/{stormcos_img}"), Some(NANA), None).await, 403);
    // Finding 3b2c8a529282: a stormcos volume's UUID with `?namespace=nana`
    // is reviewed in stormcos, never in the namespace the query names, for
    // a read, a subresource and a mutation; and a caller every namespace
    // allows is told there is no such volume in nana, never served it.
    for (m, path, body) in [
        (M::GET, format!("/volumes/{stormcos_img}?namespace=nana"), None),
        (M::GET, format!("/volumes/{stormcos_img}/digest?namespace=nana"), None),
        (M::POST, format!("/volumes/{stormcos_img}/clone?namespace=nana"), Some(json!({"name": "stolen", "namespace": "nana"}))),
    ] {
        assert_eq!(call(&n, m.clone(), &path, Some(NANA), body.clone()).await, 403, "{m} {path} by nana's bearer");
    }
    assert_eq!(call(&n, M::GET, &format!("/volumes/{stormcos_img}?namespace=nana"), Some(NODE), None).await, 404, "not nana's");
    assert_eq!(call(&n, M::GET, &format!("/volumes/{stormcos_img}/digest?namespace=nana"), Some(NODE), None).await, 404);
    assert_eq!(call(&n, M::GET, &format!("/volumes/{stormcos_img}?namespace=stormcos"), Some(NODE), None).await, 200, "its own namespace");
    assert_eq!(call(&n, M::GET, &format!("/volumes/{nana_img}?namespace=nana"), Some(NANA), None).await, 200, "nana's, as asked");

    // A clone is in its source's namespace (a sealed source, as every clone's).
    {
        let mut vm = n.state.volume_manager.lock().await;
        vm.seal_volume(stormblock::volume::VolumeId(nana_img.parse().unwrap()), None).await.unwrap();
    }
    let cl = c.post(format!("{}/volumes/{nana_img}/clone", n.base)).bearer_auth(NANA)
        .json(&json!({"name": "img-clone"})).send().await.unwrap();
    assert_eq!(cl.status().as_u16(), 201, "{}", cl.text().await.unwrap());
    let cl: Value = cl.json().await.unwrap();
    assert_eq!(cl["namespace"], "nana", "{cl}");

    // Its listing: what it may list, nana's only.
    let list: Value = c.get(format!("{}/volumes", n.base)).bearer_auth(NANA).send().await.unwrap().json().await.unwrap();
    let mut names: Vec<(String, String)> = list["items"].as_array().unwrap().iter()
        .map(|v| (v["namespace"].as_str().unwrap().to_string(), v["name"].as_str().unwrap().to_string())).collect();
    names.sort();
    assert_eq!(names, vec![("nana".into(), "img".into()), ("nana".into(), "img-clone".into())], "{list}");
    // The node token: every namespace.
    let all: Value = c.get(format!("{}/volumes", n.base)).bearer_auth(NODE).send().await.unwrap().json().await.unwrap();
    assert_eq!(all["items"].as_array().unwrap().len(), 3);

    // A quota: the admin's to set; past it, nothing more is made.
    assert_eq!(call(&n, M::PUT, "/namespaces/nana/quota", Some(NODE), Some(json!({"max_volumes": 2}))).await, 401, "destructive");
    assert_eq!(call(&n, M::PUT, "/namespaces/nana/quota", Some(ADMIN), Some(json!({"max_volumes": 2}))).await, 200);
    let over = c.post(format!("{}/volumes", n.base)).bearer_auth(NANA)
        .json(&json!({"name": "third", "size": "4M", "namespace": "nana"})).send().await.unwrap();
    assert_eq!(over.status().as_u16(), 403);
    let body: Value = over.json().await.unwrap();
    assert_eq!(body["code"], "quota_exceeded", "{body}");
    assert_eq!(body["usage"]["volumes"], 3, "the refused one counted, then undone: {body}");
    let ns: Value = c.get(format!("{}/namespaces/nana", n.base)).bearer_auth(NODE).send().await.unwrap().json().await.unwrap();
    assert_eq!((ns["usage"]["volumes"].as_u64(), ns["quota"]["max_volumes"].as_u64()), (Some(2), Some(2)), "{ns}");
    let listed: Value = c.get(format!("{}/namespaces", n.base)).bearer_auth(NODE).send().await.unwrap().json().await.unwrap();
    let rows: Vec<&str> = listed["namespaces"].as_array().unwrap().iter().map(|r| r["name"].as_str().unwrap()).collect();
    assert_eq!(rows, vec!["nana", "stormcos"], "{listed}");
    // Kept across a restart of the store.
    assert_eq!(
        stormblock::mgmt::namespaces::Quotas::load(Some(n.dir.path())).get("nana").and_then(|q| q.max_volumes),
        Some(2)
    );
    assert_eq!(call(&n, M::DELETE, "/namespaces/nana/quota", Some(ADMIN), None).await, 204);
    assert_eq!(call(&n, M::POST, "/volumes", Some(NANA), Some(json!({"name": "third", "size": "4M", "namespace": "nana"}))).await, 201);

    // Moved to another namespace by the admin: an unsealed volume, a free name.
    let r = c.patch(format!("{}/volumes/third?namespace=nana", n.base)).bearer_auth(ADMIN)
        .json(&json!({"namespace": "stormcos", "name": "img"})).send().await.unwrap();
    assert_eq!(r.status().as_u16(), 409, "img is stormcos's already: {}", r.text().await.unwrap());
    let r = c.patch(format!("{}/volumes/third?namespace=nana", n.base)).bearer_auth(ADMIN)
        .json(&json!({"namespace": "stormcos"})).send().await.unwrap();
    assert_eq!(r.status().as_u16(), 200, "{}", r.text().await.unwrap());
    let moved: Value = c.get(format!("{}/volumes/third", n.base)).bearer_auth(NODE).send().await.unwrap().json().await.unwrap();
    assert_eq!(moved["namespace"], "stormcos", "{moved}");

    // Every review of nana's bearer named a namespace when it was about one volume.
    let sar: Vec<Value> = asked.lock().unwrap().iter()
        .filter(|b| b["kind"] == "SubjectAccessReview" && b["spec"]["user"] == "system:serviceaccount:nana:builder")
        .map(|b| b["spec"]["resourceAttributes"].clone()).collect();
    assert!(sar.iter().any(|ra| ra["verb"] == "create" && ra["namespace"] == "nana"), "{sar:?}");
    assert!(sar.iter().any(|ra| ra["verb"] == "get" && ra["namespace"] == "stormcos"), "{sar:?}");
    assert!(sar.iter().any(|ra| ra["verb"] == "list" && ra["namespace"].is_null()), "the cluster-wide list first: {sar:?}");
}

/// #393: an image is built by the admin, into the images directory (or onto
/// a ublk device the engine attached): an output anywhere else is refused
/// before a byte is written, and one inside is built.
#[tokio::test]
async fn an_image_is_built_by_the_admin_into_the_images_directory_only() {
    let n = node(false, None).await;
    let spec = r#"
size = "64M"
[[pallet]]
name = "boot"
kind = "boot"
priority = 14
members = [ { name = "cmdline", role = "cmdline", kind = "bootconfig", text = "root=ublk0 ro" } ]
"#;
    let post = |tok: &'static str, body: Value| {
        let url = format!("{}/images/build", n.base);
        async move {
            let r = reqwest::Client::new().post(url).bearer_auth(tok).json(&body).send().await.unwrap();
            let status = r.status().as_u16();
            (status, r.text().await.unwrap())
        }
    };
    let outside = n.dir.path().join("elsewhere.img");
    let images = n.dir.path().join("images");

    let (st, _) = post(NODE, json!({ "spec_toml": spec, "out": images.join("a.img") })).await;
    assert_eq!(st, 401, "the node token does not build an image");

    for out in [outside.clone(), images.join("../elsewhere.img"), "/dev/ublkb0".into()] {
        let (st, body) = post(ADMIN, json!({ "spec_toml": spec, "out": out })).await;
        assert_eq!(st, 400, "{}: {body}", out.display());
        assert!(body.contains("images directory"), "{body}");
    }
    assert!(!outside.exists(), "nothing written outside");

    let (st, body) = post(ADMIN, json!({ "spec_toml": spec, "out": images.join("a.img") })).await;
    assert_eq!(st, 200, "{body}");
    assert!(std::fs::metadata(images.join("a.img")).unwrap().len() > 0);

    // A conversion goes to the same places.
    let r = reqwest::Client::new()
        .post(format!("{}/images/convert", n.base))
        .bearer_auth(ADMIN)
        .json(&json!({ "input": images.join("a.img"), "out": outside.with_extension("qcow2") }))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status().as_u16(), 400);
    assert!(!outside.with_extension("qcow2").exists());
}

/// A release erase (#291): asked of the running node with the admin token,
/// planned, recorded as a ticket in the state volume before the answer, and
/// refused where it cannot run.
#[tokio::test]
async fn a_release_erase_is_planned_recorded_for_the_next_boot_and_refused_where_it_cannot_run() {
    use reqwest::Method as M;
    use stormblock::volume::metadata::Origin;
    let n = node(false, None).await;
    {
        let mut vm = n.state.volume_manager.lock().await;
        let g = vm.create_volume_any("fastetcd-data.golden", 4 * MIB).await.unwrap();
        vm.seal_volume(g, None).await.unwrap();
        vm.set_origin(g, Origin::Release);
        let c = vm.create_snapshot(g, "fastetcd-data").await.unwrap();
        vm.set_origin(c, Origin::Release);
        let p = vm.create_volume_any("pvc-0001", 4 * MIB).await.unwrap();
        vm.set_origin(p, Origin::Node);
        vm.create_volume_any("system-data", 4 * MIB).await.unwrap();
    }
    let ask = |tok: &'static str, body: Value| {
        let base = n.base.clone();
        async move {
            let r = reqwest::Client::new().post(format!("{base}/release")).bearer_auth(tok).json(&body).send().await.unwrap();
            let code = r.status().as_u16();
            (code, r.json::<Value>().await.unwrap_or(Value::Null))
        }
    };
    let names = |v: &Value, k: &str| -> Vec<String> {
        let mut x: Vec<String> = v[k].as_array().unwrap().iter().map(|i| i["name"].as_str().unwrap().to_string()).collect();
        x.sort();
        x
    };

    // Destructive: never the node token.
    assert_eq!(call(&n, M::POST, "/release", Some(NODE), Some(json!({"dry_run": true}))).await, 401);
    let (code, dry) = ask(ADMIN, json!({"dry_run": true})).await;
    assert_eq!(code, 200, "{dry}");
    let plan = &dry["plan"];
    assert_eq!(names(plan, "keep"), ["fastetcd-data.golden", "system-data"]);
    assert_eq!(names(plan, "relay"), ["fastetcd-data"]);
    assert_eq!(names(plan, "erased"), ["pvc-0001"]);
    assert_eq!(plan["erase"], "once");

    // An engine with no state volume is not a node a release runs on.
    let (code, body) = ask(ADMIN, json!({})).await;
    assert_eq!((code, body["code"].as_str()), (409, Some("not_a_node")), "{body}");

    let state_dir = TempDir::new().unwrap();
    let _ = n.state.state_store.set(Arc::new(stormblock::state::StateStore::in_dir(state_dir.path())));
    // Not while a flow-over is still moving the node onto its disk.
    n.state.flow_over_remaining.store(5, std::sync::atomic::Ordering::Relaxed);
    let (code, body) = ask(ADMIN, json!({})).await;
    assert_eq!((code, body["code"].as_str()), (409, Some("flow_over_running")), "{body}");
    n.state.flow_over_remaining.store(-1, std::sync::atomic::Ordering::Relaxed);

    // Recorded: in the data directory and captured to the state volume
    // before the answer; never below `once`.
    let (code, body) = ask(ADMIN, json!({"erase": "none"})).await;
    assert_eq!(code, 202, "{body}");
    assert_eq!(body["ticket"]["erase"], "once");
    assert_eq!(body["ticket"]["state"], "pending");
    let kept: Value = serde_json::from_slice(&std::fs::read(state_dir.path().join("release-ticket.json")).unwrap()).unwrap();
    assert_eq!(kept["id"], body["ticket"]["id"]);
    let get = |p: &'static str| {
        let base = n.base.clone();
        async move { reqwest::Client::new().get(format!("{base}{p}")).bearer_auth(ADMIN).send().await.unwrap().json::<Value>().await.unwrap() }
    };
    assert_eq!(get("/release").await["pending"], true);
    assert_eq!(get("/health").await["release"], "pending");

    // Cancelled: written, not removed (the state store keeps files).
    assert_eq!(call(&n, M::DELETE, "/release", Some(NODE), None).await, 401);
    assert_eq!(call(&n, M::DELETE, "/release", Some(ADMIN), None).await, 200);
    let kept: Value = serde_json::from_slice(&std::fs::read(state_dir.path().join("release-ticket.json")).unwrap()).unwrap();
    assert_eq!(kept["state"], "cancelled");
    assert_eq!(get("/release").await["pending"], false);
    assert!(get("/health").await.get("release").is_none());
    assert_eq!(call(&n, M::DELETE, "/release", Some(ADMIN), None).await, 404);
}

/// #791: the erase word delivered to a running node through the API: the
/// admin's, checked by the boot's own rules, refused on an appliance without
/// the owner's word, kept in the state volume before the answer, cancelled
/// by DELETE; GET shows the word, each id's outcome and the last boot.
#[tokio::test]
async fn an_erase_word_is_kept_for_the_next_boot_by_the_api() {
    use reqwest::Method as M;
    let n = node(false, None).await;
    let put = |tok: &'static str, body: Value| {
        let base = n.base.clone();
        async move {
            let r = reqwest::Client::new().put(format!("{base}/erase-word")).bearer_auth(tok).json(&body).send().await.unwrap();
            let code = r.status().as_u16();
            (code, r.json::<Value>().await.unwrap_or(Value::Null))
        }
    };
    let get = || {
        let base = n.base.clone();
        async move {
            reqwest::Client::new().get(format!("{base}/erase-word")).bearer_auth(ADMIN).send().await.unwrap().json::<Value>().await.unwrap()
        }
    };
    let word = json!({"volume": "stormcert-data", "id": "c2nr0q2-1711-3"});

    // Destructive: never the node token.
    assert_eq!(call(&n, M::PUT, "/erase-word", Some(NODE), Some(word.clone())).await, 401);
    // An engine with no state volume runs no boot word.
    let (code, body) = put(ADMIN, word.clone()).await;
    assert_eq!((code, body["code"].as_str()), (409, Some("not_a_node")), "{body}");
    let state_dir = TempDir::new().unwrap();
    let _ = n.state.state_store.set(Arc::new(stormblock::state::StateStore::in_dir(state_dir.path())));
    let data_dir = n.state.config.management.data_dir.clone().unwrap();
    std::fs::write(std::path::Path::new(&data_dir).join("unrelated-state.bin"), vec![0u8; 16 << 20]).unwrap();
    let local_word = std::path::Path::new(&data_dir).join("erase-word.json");
    std::fs::write(&local_word, serde_json::to_vec(&json!({
        "volume": "stormcert-data", "id": "staged-only", "state": "pending",
        "asked_at": 1, "asked_by": "admin",
    })).unwrap()).unwrap();
    assert_eq!(get().await["pending"], false, "a local staged word is not durable");
    std::fs::remove_file(&local_word).unwrap();

    // What the boot would refuse is refused here.
    for bad in [
        json!({"volume": "fastetcd-data", "id": "a"}),
        json!({"volume": "stormcert-data", "id": ""}),
        json!({"volume": "stormcert-data", "id": "a b"}),
        json!({"volume": "stormcert-data", "id": "a", "appliance": "yes"}),
    ] {
        let (code, body) = put(ADMIN, bad.clone()).await;
        assert_eq!((code, body["code"].as_str()), (400, Some("invalid")), "{bad}: {body}");
    }
    let (code, _) = put(ADMIN, json!({"volume": "stormcert-data", "id": "a", "force": true})).await;
    assert!(code == 400 || code == 422, "an unknown field: {code}");

    // An appliance: only with the owner's word.
    n.state.synonyms.write().await.set_aliases("server7", &[]).unwrap();
    let (code, body) = put(ADMIN, word.clone()).await;
    assert_eq!((code, body["code"].as_str()), (409, Some("appliance")), "{body}");
    assert_eq!(get().await["appliance"], true);
    let mut allowed = word.clone();
    allowed["appliance"] = json!("allowed");
    let (code, body) = put(ADMIN, allowed.clone()).await;
    assert_eq!(code, 202, "{body}");
    assert_eq!(body["word"]["appliance"], "allowed");
    n.state.synonyms.write().await.remove_host("server7").unwrap();

    // A retry with the same id cannot silently change the durable word.
    let (code, conflict) = put(ADMIN, word.clone()).await;
    assert_eq!((code, conflict["code"].as_str()), (409, Some("id_conflict")), "{conflict}");
    assert_eq!(get().await["word"]["appliance"], "allowed");

    // Kept: in the data directory and captured to the state volume.
    let (code, body) = put(ADMIN, allowed.clone()).await;
    assert_eq!(code, 202, "{body}");
    assert_eq!(body["word"]["state"], "pending");
    assert_eq!(body["word"]["id"], "c2nr0q2-1711-3");
    assert!(n.state.state_store.get().unwrap().get("unrelated-state.bin").await.is_none(),
        "the erase-word PUT must not capture unrelated state files");
    tokio::time::sleep(std::time::Duration::from_secs(1)).await;
    let (code, retried) = put(ADMIN, allowed.clone()).await;
    assert_eq!(code, 202, "{retried}");
    assert_eq!(retried["word"], body["word"], "a retry reports the durable original word");
    let kept: Value = serde_json::from_slice(&std::fs::read(state_dir.path().join("erase-word.json")).unwrap()).unwrap();
    assert_eq!((kept["id"].as_str(), kept["state"].as_str()), (Some("c2nr0q2-1711-3"), Some("pending")));
    let g = get().await;
    assert_eq!(g["pending"], true, "{g}");
    assert_eq!(g["runs_here"], true);
    assert!(g["last"].is_null(), "no boot has looked yet: {g}");

    // A local staging file may disappear after the state-volume write.
    // Retries and cancellation must still use the durable word.
    std::fs::remove_file(&local_word).unwrap();
    let (code, retried) = put(ADMIN, allowed.clone()).await;
    assert_eq!(code, 202, "{retried}");
    assert_eq!(retried["word"], body["word"], "retry must return the durable original");

    // Cancelled: written, not removed.
    assert_eq!(call(&n, M::DELETE, "/erase-word", Some(NODE), None).await, 401);
    assert_eq!(call(&n, M::DELETE, "/erase-word", Some(ADMIN), None).await, 200);
    let kept: Value = serde_json::from_slice(&std::fs::read(state_dir.path().join("erase-word.json")).unwrap()).unwrap();
    assert_eq!(kept["state"], "cancelled");
    assert_eq!(get().await["pending"], false);
    assert_eq!(call(&n, M::DELETE, "/erase-word", Some(ADMIN), None).await, 404);

    // An id a boot recorded done is not asked again.
    std::fs::write(
        std::path::Path::new(&data_dir).join("erase-words.json"),
        serde_json::to_vec(&json!({"c2nr0q2-1711-3": {"volume": "stormcert-data", "state": "done", "source": "x", "at": 1}})).unwrap(),
    )
    .unwrap();
    let (code, body) = put(ADMIN, word.clone()).await;
    assert_eq!((code, body["code"].as_str()), (409, Some("already_run")), "{body}");
    assert_eq!(get().await["record"]["c2nr0q2-1711-3"]["state"], "done");
}

/// #820: a retry after replacement or cancellation must not revive an old
/// destructive request whose first acknowledgement may have timed out.
#[tokio::test]
async fn an_old_erase_word_id_cannot_replace_a_newer_or_cancelled_word() {
    let n = node(false, None).await;
    let state_dir = TempDir::new().unwrap();
    let _ = n.state.state_store.set(Arc::new(stormblock::state::StateStore::in_dir(state_dir.path())));
    let client = reqwest::Client::new();
    let put = |id: &'static str| {
        let client = client.clone();
        let base = n.base.clone();
        async move {
            client.put(format!("{base}/erase-word")).bearer_auth(ADMIN)
                .json(&json!({"volume": "stormcert-data", "id": id}))
                .send().await.unwrap()
        }
    };
    assert_eq!(put("first").await.status().as_u16(), 202);
    assert_eq!(put("second").await.status().as_u16(), 202);
    let stale = put("first").await;
    assert_eq!(stale.status().as_u16(), 409);
    let current: Value = serde_json::from_slice(&std::fs::read(state_dir.path().join("erase-word.json")).unwrap()).unwrap();
    assert_eq!(current["id"], "second");
    assert_eq!(current["state"], "pending");

    assert_eq!(client.delete(format!("{}/erase-word", n.base)).bearer_auth(ADMIN)
        .send().await.unwrap().status().as_u16(), 200);
    assert_eq!(put("second").await.status().as_u16(), 409);
    assert_eq!(put("first").await.status().as_u16(), 409);
    let current: Value = serde_json::from_slice(&std::fs::read(state_dir.path().join("erase-word.json")).unwrap()).unwrap();
    assert_eq!(current["id"], "second");
    assert_eq!(current["state"], "cancelled");
}

/// #821: a recovery may leave Kubernetes unavailable, so the last outcome
/// is open without exposing the word, while the write still needs admin.
#[tokio::test]
async fn erase_word_last_is_readable_with_the_apiserver_down() {
    use reqwest::Method as M;
    let n = node(false, Some("http://127.0.0.1:1".into())).await;
    let dir = TempDir::new().unwrap();
    let store = Arc::new(stormblock::state::StateStore::in_dir(dir.path()));
    let _ = n.state.state_store.set(store.clone());
    assert_eq!(call(&n, M::GET, "/erase-word/last", None, None).await, 404);
    store.put("erase-word-last.json", serde_json::to_vec(&json!({
        "at": 1234, "outcome": "done", "id": "private-word-id",
        "source": "node", "why": "private reason", "read": ["node"]
    })).unwrap()).await.unwrap();
    let resp = reqwest::Client::new().get(format!("{}/erase-word/last", n.base)).send().await.unwrap();
    assert_eq!(resp.status().as_u16(), 200);
    assert_eq!(resp.json::<Value>().await.unwrap(), json!({"at": 1234, "outcome": "done"}));
    assert_eq!(call(&n, M::GET, "/erase-word", None, None).await, 401);
    assert_eq!(call(&n, M::PUT, "/erase-word", None, Some(json!({"volume": "stormcert-data", "id": "x"}))).await, 401);
    assert_eq!(call(&n, M::DELETE, "/erase-word", None, None).await, 401);
}

#[tokio::test]
async fn erase_word_reads_report_an_unreadable_durable_store() {
    use reqwest::Method as M;
    let n = node(false, None).await;
    let dir = TempDir::new().unwrap();
    let occupied = dir.path().join("occupied");
    std::fs::write(&occupied, b"x").unwrap();
    let _ = n.state.state_store.set(Arc::new(stormblock::state::StateStore::in_dir(&occupied)));
    assert_eq!(call(&n, M::GET, "/erase-word", Some(ADMIN), None).await, 500);
    assert_eq!(call(&n, M::GET, "/erase-word/last", None, None).await, 500);
    assert_eq!(call(&n, M::PUT, "/erase-word", Some(ADMIN),
        Some(json!({"volume": "stormcert-data", "id": "retry"}))).await, 500);
}

/// #709 (finding d893aaefa0ff): a Volume patched on the engine's kube
/// surface is the admin's, as the REST `…/seal` and PATCH are. The node token
/// can neither open a golden again (`sealed: false`), nor seal a live volume,
/// nor make one writable; the admin can, both ways. Reads stay the node
/// token's.
#[tokio::test]
async fn a_kube_volume_patch_is_the_admins_both_ways() {
    let n = node(false, None).await;
    let golden = volume(&n, "golden-709", true).await;
    let plain = volume(&n, "plain-709", false).await;
    let root = n.base.trim_end_matches("/api/v1").to_string();
    let c = reqwest::Client::new();
    let patch = |id: &str, tok: &str, spec: Value| {
        c.patch(format!("{root}/apis/storage.storm.io/v1/volumes/{id}")).bearer_auth(tok.to_string()).json(&json!({ "spec": spec })).send()
    };
    let sealed = |id: &str| {
        let state = n.state.clone();
        let id = stormblock::volume::VolumeId(uuid::Uuid::parse_str(id).unwrap());
        async move { state.volume_manager.lock().await.get_volume_handle(&id).unwrap().is_sealed() }
    };

    let r = c.get(format!("{root}/apis/storage.storm.io/v1/volumes/{golden}")).bearer_auth(NODE).send().await.unwrap();
    assert_eq!(r.status().as_u16(), 200, "a read is the node token's");

    assert_eq!(patch(&golden, NODE, json!({ "sealed": false })).await.unwrap().status().as_u16(), 401, "a golden is not opened again by the node token");
    assert!(sealed(&golden).await, "still sealed");
    assert_eq!(patch(&plain, NODE, json!({ "sealed": true })).await.unwrap().status().as_u16(), 401, "nor a live volume sealed");
    assert!(!sealed(&plain).await);
    assert_eq!(patch(&plain, NODE, json!({ "access": "ro" })).await.unwrap().status().as_u16(), 401, "nor its access changed");

    let r = patch(&golden, ADMIN, json!({ "sealed": false })).await.unwrap();
    assert_eq!(r.status().as_u16(), 200, "{}", r.text().await.unwrap_or_default());
    assert!(!sealed(&golden).await, "the admin opens it");
    let r = patch(&plain, ADMIN, json!({ "sealed": true })).await.unwrap();
    assert_eq!(r.status().as_u16(), 200, "{}", r.text().await.unwrap_or_default());
    assert!(sealed(&plain).await, "the admin seals it");
    assert!(audit(&n).iter().any(|a| a["path"].as_str().is_some_and(|p| p.contains("/apis/storage.storm.io/v1/volumes/"))), "audited as destructive");
}

/// Finding 78ed70cc2493: a sealed golden, or a template, is the admin's to
/// delete whatever names it: its id, its name, or a synonym (with `force`
/// too). The node token is refused all three and the volume stays; the
/// admin deletes it by name.
#[tokio::test]
async fn a_sealed_or_template_volume_is_the_admins_by_id_name_or_synonym() {
    use reqwest::Method as M;
    let n = node(false, None).await;
    let golden = volume(&n, "golden-by-name", true).await;
    let tmpl = volume(&n, "tmpl-by-name", false).await;
    n.state.volume_manager.lock().await.mark_template(stormblock::volume::VolumeId(tmpl.parse().unwrap()));
    assert_eq!(
        call(&n, M::POST, "/synonyms", Some(ADMIN), Some(json!({"name": "syn-golden", "volume": golden}))).await,
        201,
        "a synonym for the golden"
    );
    for key in [golden.as_str(), "golden-by-name", "syn-golden"] {
        for q in ["", "?force=true"] {
            assert_eq!(call(&n, M::DELETE, &format!("/volumes/{key}{q}"), Some(NODE), None).await, 401, "the golden by {key}{q}");
        }
    }
    for key in [tmpl.as_str(), "tmpl-by-name"] {
        assert_eq!(call(&n, M::DELETE, &format!("/volumes/{key}"), Some(NODE), None).await, 401, "the template by {key}");
    }
    let vm = n.state.volume_manager.lock().await;
    assert!(vm.get_volume_handle(&stormblock::volume::VolumeId(golden.parse().unwrap())).is_some(), "the golden stays");
    assert!(vm.get_volume_handle(&stormblock::volume::VolumeId(tmpl.parse().unwrap())).is_some(), "the template stays");
    drop(vm);
    let plain = volume(&n, "plain-by-name", false).await;
    assert_eq!(call(&n, M::DELETE, "/volumes/plain-by-name", Some(NODE), None).await, 204, "an unsealed volume by name is the node token's");
    assert!(n.state.volume_manager.lock().await.get_volume_handle(&stormblock::volume::VolumeId(plain.parse().unwrap())).is_none());
    assert_eq!(call(&n, M::DELETE, "/volumes/tmpl-by-name", Some(ADMIN), None).await, 204, "the admin's");
}

/// Finding 4dbf706d9a2b: a bearer that may list volumes in one namespace
/// only is narrowed to it on the REST collection listing alone. The
/// Kubernetes surface's list and items, which do not filter by namespace,
/// stay refused, as does a REST item it is denied.
#[tokio::test]
async fn the_namespace_list_fallback_is_the_rest_listing_only() {
    use reqwest::Method as M;
    const NANA: &str = "nana-k8s";
    let asked = Arc::new(Mutex::new(Vec::new()));
    let api = apiserver(asked.clone()).await;
    let n = node(false, Some(api)).await;
    let c = reqwest::Client::new();
    let theirs = volume(&n, "stormcos-vol", false).await;
    let r = c.post(format!("{}/volumes", n.base)).bearer_auth(NANA)
        .json(&json!({"name": "mine", "size": "4M", "namespace": "nana"})).send().await.unwrap();
    assert_eq!(r.status().as_u16(), 201, "{}", r.text().await.unwrap());

    // The REST listing: nana's alone.
    let list: Value = c.get(format!("{}/volumes", n.base)).bearer_auth(NANA).send().await.unwrap().json().await.unwrap();
    let names: Vec<&str> = list["items"].as_array().unwrap().iter().filter_map(|v| v["name"].as_str()).collect();
    assert_eq!(names, vec!["mine"], "{list}");

    // The Kubernetes surface: never the fallback.
    let root = n.base.trim_end_matches("/api/v1").to_string();
    for path in ["/apis/storage.storm.io/v1/volumes".to_string(), format!("/apis/storage.storm.io/v1/volumes/{theirs}"), "/apis/storage.storm.io/v1/volumes/stormcos-vol".into()] {
        let r = c.get(format!("{root}{path}")).bearer_auth(NANA).send().await.unwrap();
        assert_eq!(r.status().as_u16(), 403, "GET {path} by nana's bearer: {}", r.text().await.unwrap());
    }
    // A REST item of another namespace: refused.
    assert_eq!(call(&n, M::GET, &format!("/volumes/{theirs}"), Some(NANA), None).await, 403);
    // The node token still lists the Kubernetes surface.
    assert_eq!(c.get(format!("{root}/apis/storage.storm.io/v1/volumes")).bearer_auth(NODE).send().await.unwrap().status().as_u16(), 200);
}

/// #816 (stormcentral#2232): a sealed volume carries its builder's
/// provenance on the engine. The sealer is kept with the seal; the
/// provenance is recorded once, by that identity (`PUT …/provenance`, or
/// with the seal), served on the volume and the listing beside `seal`, and
/// forgotten on unseal. `digest?bytes=N` is the plain sha256 of the first N
/// bytes, what a builder wrote.
#[tokio::test]
async fn a_sealed_volume_carries_its_sealers_provenance_set_once() {
    use reqwest::Method as M;
    use sha2::{Digest, Sha256};
    let n = node(false, Some(apiserver(Arc::new(Mutex::new(Vec::new()))).await)).await;
    let c = reqwest::Client::new();
    let id = volume(&n, "fstemplate-img-0123abc-root-raw", false).await;
    let vid = stormblock::volume::VolumeId(id.parse().unwrap());
    let dev = n.state.volume_manager.lock().await.get_volume(&vid).unwrap();
    dev.write(0, &vec![0x5A; MIB as usize]).await.unwrap();
    dev.flush().await.unwrap();
    let p = json!({ "repo": "glennswest/stormos", "commit": "0123abc", "build_id": "b-42", "build_vm": "bvm-7",
        "template": "fedora-45", "template_sha256": "ab".repeat(32), "stormcentral_version": "3.1.0", "crates_csv_sha256": "cd".repeat(32) });
    let get = |key: String| {
        let (c, base) = (c.clone(), n.base.clone());
        async move { c.get(format!("{base}/volumes/{key}")).bearer_auth(NODE).send().await.unwrap().json::<Value>().await.unwrap() }
    };

    // Unsealed: no provenance to record.
    let put = |tok: &'static str, body: Value| {
        let (c, base, id) = (c.clone(), n.base.clone(), id.clone());
        async move {
            let r = c.put(format!("{base}/volumes/{id}/provenance")).bearer_auth(tok).json(&body).send().await.unwrap();
            (r.status().as_u16(), r.text().await.unwrap())
        }
    };
    assert_eq!(put(NODE, json!({ "provenance": p })).await.0, 409);
    // Sealed by a storage admin's bearer (the builder's path: create,
    // write, seal; a seal is the admin's, #274: never the node token).
    assert_eq!(call(&n, M::POST, &format!("/volumes/{id}/seal"), Some(NODE), Some(json!({ "force": true }))).await, 401);
    let (s, b) = call_text(&n, M::POST, &format!("/volumes/{id}/seal"), Some("alice-k8s"), Some(json!({ "force": true }))).await;
    assert_eq!(s, 200, "{b}");
    let v = get(id.clone()).await;
    assert_eq!(v["sealed_by"], "kubernetes:alice", "{v}");
    assert!(v.get("provenance").is_none(), "none yet: {v}");
    // Only its sealer records it: not the admin, not a storage user.
    let (s, b) = put(ADMIN, json!({ "provenance": p })).await;
    assert_eq!(s, 403, "{b}");
    assert!(b.contains("sealed by kubernetes:alice"), "{b}");
    assert_eq!(put("user-k8s", json!({ "provenance": p })).await.0, 403);
    assert_eq!(put(NODE, json!({ "provenance": p })).await.0, 403);
    assert_eq!(put("alice-k8s", json!({ "provenance": { "bad key": "x" } })).await.0, 400);
    let (s, b) = put("alice-k8s", json!({ "provenance": p })).await;
    assert_eq!(s, 200, "{b}");
    let r: Value = serde_json::from_str(&b).unwrap();
    assert_eq!((r["recorded_by"].as_str(), r["provenance"].clone()), (Some("kubernetes:alice"), p.clone()), "{r}");
    // Served on the volume and the listing, beside its seal.
    let v = get(id.clone()).await;
    assert_eq!(v["provenance"], p, "{v}");
    let list: Value = c.get(format!("{}/volumes", n.base)).bearer_auth(NODE).send().await.unwrap().json().await.unwrap();
    let item = list["items"].as_array().unwrap().iter().find(|i| i["id"] == id.as_str()).unwrap();
    assert_eq!((item["provenance"].clone(), item["sealed_by"].clone()), (p.clone(), json!("kubernetes:alice")), "{item}");
    // Once: the same again is no change; another map is a conflict.
    assert_eq!(put("alice-k8s", json!({ "provenance": p })).await.0, 200);
    let (s, b) = put("alice-k8s", json!({ "provenance": { "commit": "fffffff" } })).await;
    assert_eq!(s, 409, "{b}");
    assert_eq!(get(id.clone()).await["provenance"], p, "unchanged");
    // The first MiB's sha256, against what the builder wrote.
    let d: Value = c.get(format!("{}/volumes/{id}/digest?bytes={MIB}", n.base)).bearer_auth(NODE).send().await.unwrap().json().await.unwrap();
    assert_eq!((d["sha256"].as_str(), d["bytes"].as_u64()), (Some(hex::encode(Sha256::digest(vec![0x5A; MIB as usize])).as_str()), Some(MIB)), "{d}");
    assert_eq!(call(&n, M::GET, &format!("/volumes/{id}/digest?bytes=0"), Some(NODE), None).await, 400);
    assert_eq!(call(&n, M::GET, &format!("/volumes/{id}/digest?bytes={}", 64 * MIB), Some(NODE), None).await, 400, "past its end");
    // Unsealed: its bytes may change, what was said of them goes.
    assert_eq!(call(&n, M::DELETE, &format!("/volumes/{id}/seal"), Some(ADMIN), None).await, 200);
    let v = get(id.clone()).await;
    assert!(v.get("provenance").is_none() && v.get("sealed_by").is_none(), "{v}");

    // With the seal itself, by the admin.
    let other = volume(&n, "golden-y", false).await;
    let (s, b) = call_text(&n, M::POST, &format!("/volumes/{other}/seal"), Some(ADMIN), Some(json!({ "force": true, "provenance": p }))).await;
    assert_eq!(s, 200, "{b}");
    let r: Value = serde_json::from_str(&b).unwrap();
    assert_eq!((r["sealed_by"].as_str(), r["provenance"].clone()), (Some("admin-token"), p.clone()), "{r}");
    let v = get(other.clone()).await;
    assert_eq!((v["sealed_by"].as_str(), v["provenance"].clone()), (Some("admin-token"), p.clone()));
    // Kept with the engine's records, read again at a start.
    let kept = stormblock::mgmt::provenance::Store::load(Some(n.dir.path()));
    assert_eq!(kept.get(&other.parse().unwrap()).unwrap().provenance.get("commit").map(String::as_str), Some("0123abc"));
}
