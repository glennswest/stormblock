//! `/api/v1/container-storage` (#877) over HTTP on a real engine: images
//! pulled from a registry (one in this process, asking for a token as
//! docker.io does) into volumes, roots cloned from them, commits, quotas,
//! deletes, a restart.

use crate::common;
use std::collections::HashMap;
use std::io::Write;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use axum::extract::{Query, State};
use axum::http::{HeaderMap, Method, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use serde_json::{json, Value};
use stormblock::drive::BlockDevice;
use stormblock::fs::files;
use stormblock::mgmt::config::StormBlockConfig;
use stormblock::mgmt::AppState;
use stormblock::oci::{chain_ids, sha256};
use stormblock::raid::{RaidArray, RaidLevel};
use stormblock::volume::{VolumeId, VolumeManager};
use tempfile::TempDir;

const TOKEN: &str = "node-token"; // notsecret
const USER: &str = "EXAMPLE";

// ------------------------------------------------------------- the registry

#[derive(Default)]
struct Registry {
    addr: String,
    pass: String,
    token: String,
    blobs: Mutex<HashMap<String, Vec<u8>>>,
    /// tag or digest → manifest
    manifests: Mutex<HashMap<String, Vec<u8>>>,
    blob_gets: AtomicUsize,
}

async fn token(State(r): State<Arc<Registry>>, h: HeaderMap, Query(q): Query<HashMap<String, String>>) -> Response {
    use base64::Engine;
    let want = format!("Basic {}", base64::engine::general_purpose::STANDARD.encode(format!("{USER}:{}", r.pass)));
    if h.get("authorization").and_then(|v| v.to_str().ok()) != Some(&want) || q.get("scope").is_none_or(|s| !s.ends_with(":pull")) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    axum::Json(json!({ "token": r.token })).into_response()
}

async fn v2(State(r): State<Arc<Registry>>, m: Method, uri: Uri, h: HeaderMap) -> Response {
    if h.get("authorization").and_then(|v| v.to_str().ok()) != Some(&format!("Bearer {}", r.token)) {
        let c = format!("Bearer realm=\"http://{}/token\",service=\"test\",scope=\"repository:team/app:pull\"", r.addr);
        return (StatusCode::UNAUTHORIZED, [("www-authenticate", c)]).into_response();
    }
    let last = uri.path().rsplit('/').next().unwrap_or_default().to_string();
    let found = if uri.path().contains("/blobs/") {
        r.blob_gets.fetch_add(usize::from(m == Method::GET), Ordering::SeqCst);
        r.blobs.lock().unwrap().get(&last).cloned()
    } else {
        r.manifests.lock().unwrap().get(&last).cloned()
    };
    found.map_or_else(|| StatusCode::NOT_FOUND.into_response(), |b| b.into_response())
}

async fn registry() -> Arc<Registry> {
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    let r = Arc::new(Registry {
        addr: addr.to_string(),
        pass: uuid::Uuid::new_v4().to_string(),
        token: uuid::Uuid::new_v4().to_string(),
        ..Default::default()
    });
    let app = axum::Router::new().route("/token", axum::routing::get(token)).fallback(v2).with_state(r.clone());
    tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
    common::wait_for_listener(addr).await;
    r
}

/// A tar: `(path, content)`; a path that ends in `/` is a directory.
fn tar(entries: &[(&str, &[u8])]) -> Vec<u8> {
    let mut out = Vec::new();
    for (path, body) in entries {
        let dir = path.ends_with('/');
        let mut h = [0u8; 512];
        h[..path.len()].copy_from_slice(path.as_bytes());
        h[100..108].copy_from_slice(if dir { b"0000755\0" } else { b"0000644\0" });
        h[108..116].copy_from_slice(b"0000000\0");
        h[116..124].copy_from_slice(b"0000000\0");
        h[124..136].copy_from_slice(format!("{:011o}\0", body.len()).as_bytes());
        h[136..148].copy_from_slice(b"14000000000\0");
        h[156] = if dir { b'5' } else { b'0' };
        h[257..265].copy_from_slice(b"ustar\x0000");
        h[148..156].fill(b' ');
        let sum: u32 = h.iter().map(|b| *b as u32).sum();
        h[148..156].copy_from_slice(format!("{sum:06o}\0 ").as_bytes());
        out.extend_from_slice(&h);
        out.extend_from_slice(body);
        out.resize(out.len().next_multiple_of(512), 0);
    }
    out.resize(out.len() + 1024, 0);
    out
}

#[derive(Clone, Copy)]
enum Pack {
    Plain,
    Gzip,
    Zstd,
}

fn pack(tar: &[u8], how: Pack) -> (Vec<u8>, &'static str) {
    match how {
        Pack::Plain => (tar.to_vec(), "application/vnd.oci.image.layer.v1.tar"),
        Pack::Gzip => {
            let mut e = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
            e.write_all(tar).unwrap();
            (e.finish().unwrap(), "application/vnd.oci.image.layer.v1.tar+gzip")
        }
        Pack::Zstd => (
            ruzstd::encoding::compress_to_vec(tar, ruzstd::encoding::CompressionLevel::Fastest),
            "application/vnd.oci.image.layer.v1.tar+zstd",
        ),
    }
}

impl Registry {
    fn blob(&self, b: Vec<u8>) -> (String, usize) {
        let (d, n) = (sha256(&b), b.len());
        self.blobs.lock().unwrap().insert(d.clone(), b);
        (d, n)
    }

    /// Push an image behind an index; `(index digest, manifest digest, diff ids)`.
    fn push(&self, tag: &str, layers: &[(Vec<u8>, Pack)]) -> (String, String, Vec<String>) {
        let arch = stormblock::oci::Platform::here().architecture;
        let diff_ids: Vec<String> = layers.iter().map(|(t, _)| sha256(t)).collect();
        let descs: Vec<Value> = layers
            .iter()
            .map(|(t, how)| {
                let (b, media) = pack(t, *how);
                let (d, n) = self.blob(b);
                json!({ "mediaType": media, "digest": d, "size": n })
            })
            .collect();
        let config = json!({
            "architecture": arch, "os": "linux", "config": { "Cmd": ["/bin/hi"], "Labels": { "tag": tag } },
            "rootfs": { "type": "layers", "diff_ids": diff_ids },
        });
        let (cd, cn) = self.blob(config.to_string().into_bytes());
        let m = json!({
            "schemaVersion": 2, "mediaType": "application/vnd.oci.image.manifest.v1+json",
            "config": { "mediaType": "application/vnd.oci.image.config.v1+json", "digest": cd, "size": cn }, "layers": descs,
        })
        .to_string()
        .into_bytes();
        let md = sha256(&m);
        let index = json!({
            "schemaVersion": 2, "mediaType": "application/vnd.oci.image.index.v1+json",
            "manifests": [
                { "mediaType": "application/vnd.oci.image.manifest.v1+json", "digest": sha256(b"other"), "size": 5,
                  "platform": { "os": "linux", "architecture": "s390x" } },
                { "mediaType": "application/vnd.oci.image.manifest.v1+json", "digest": md, "size": m.len(),
                  "platform": { "os": "linux", "architecture": arch } },
            ],
        })
        .to_string()
        .into_bytes();
        let id = sha256(&index);
        let mut all = self.manifests.lock().unwrap();
        all.insert(md.clone(), m);
        all.insert(id.clone(), index.clone());
        all.insert(tag.into(), index);
        (id, md, diff_ids)
    }

    fn name(&self, tag: &str) -> String {
        format!("{}/team/app:{tag}", self.addr)
    }
}

// --------------------------------------------------------------- the engine

fn config(dir: &TempDir) -> StormBlockConfig {
    let mut c = StormBlockConfig::default();
    c.management.node_name = Some("lite1".into());
    c.management.api_token = Some(TOKEN.into());
    c.management.admin_token = Some("admin-token".into()); // notsecret
    c.management.data_dir = Some(dir.path().join("data").display().to_string());
    c.containers.image_size = "256M".into();
    c
}

async fn state(dir: &TempDir) -> Arc<AppState> {
    let c = config(dir);
    std::fs::create_dir_all(dir.path().join("data")).unwrap();
    let devices = common::create_file_devices(dir, 2, 768 * 1024 * 1024).await;
    let array = RaidArray::create(RaidLevel::Raid1, devices, None).await.unwrap();
    let id = array.array_id();
    let backing: Arc<dyn BlockDevice> = Arc::new(array);
    let mut vm = VolumeManager::new(64 * 1024);
    vm.add_backing_device(id, backing).await;
    let (reg, gem) = (vm.registry().clone(), vm.gem().clone());
    Arc::new(AppState::new(c, vm, reg, gem))
}

struct Api {
    base: String,
    c: reqwest::Client,
}

impl Api {
    async fn new(state: Arc<AppState>) -> Api {
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        let router = stormblock::mgmt::api::router(state);
        tokio::spawn(async move { axum::serve(l, router).await.unwrap() });
        common::wait_for_listener(addr).await;
        Api { base: format!("http://{addr}/api/v1/container-storage"), c: reqwest::Client::new() }
    }

    async fn ask(&self, m: reqwest::Method, path: &str, body: Option<Value>) -> (u16, Value) {
        let mut r = self.c.request(m, format!("{}{path}", self.base)).bearer_auth(TOKEN);
        if let Some(b) = body {
            r = r.json(&b);
        }
        let r = r.send().await.unwrap();
        let s = r.status().as_u16();
        let t = r.text().await.unwrap();
        (s, serde_json::from_str(&t).unwrap_or(Value::String(t)))
    }
    async fn get(&self, p: &str) -> (u16, Value) {
        self.ask(reqwest::Method::GET, p, None).await
    }
    async fn post(&self, p: &str, b: Value) -> (u16, Value) {
        self.ask(reqwest::Method::POST, p, Some(b)).await
    }
    async fn delete(&self, p: &str) -> (u16, Value) {
        self.ask(reqwest::Method::DELETE, p, None).await
    }
    async fn pull(&self, r: &Registry, tag: &str) -> (u16, Value) {
        let auth = json!({ "username": USER, "password": r.pass });
        self.post("/images", json!({ "reference": r.name(tag), "auth": auth, "wait": true })).await
    }
}

async fn dev(state: &AppState, layer: &Value) -> Arc<dyn BlockDevice> {
    let id = layer["volume"].as_str().unwrap_or_else(|| panic!("{layer}")).parse().unwrap();
    state.volume_manager.lock().await.get_volume(&VolumeId(id)).unwrap()
}

async fn volumes(state: &AppState) -> usize {
    state.volume_manager.lock().await.volume_ids().len()
}

fn big(seed: u8) -> Vec<u8> {
    (0..3_000_000u64).map(|i| (i.wrapping_mul(2654435761) >> 11) as u8 ^ seed).collect()
}

// ------------------------------------------------------------------- tests

#[tokio::test]
async fn an_image_is_pulled_once_and_every_root_is_a_clone_of_it() {
    let dir = TempDir::new().unwrap();
    let st = state(&dir).await;
    let api = Api::new(st.clone()).await;
    let reg = registry().await;
    let base = tar(&[("etc/", b""), ("etc/os", b"storm\n"), ("etc/old", b"gone soon"), ("d/", b""), ("d/x", b"x"), ("big", &big(1))]);
    let two = tar(&[("etc/", b""), ("etc/.wh.old", b""), ("d/", b""), ("d/.wh..wh..opq", b""), ("d/y", b"y"), ("bin/", b""), ("bin/hi", b"hi")]);
    let three = tar(&[("etc/os", b"storm 2\n")]);
    let (index, manifest, diffs) = reg.push("1", &[(base.clone(), Pack::Gzip), (two, Pack::Zstd), (three, Pack::Plain)]);

    // The token is the node's; the registry's password is asked for.
    assert_eq!(api.c.get(&api.base).send().await.unwrap().status().as_u16(), 401);
    let (s, v) = api.post("/images", json!({ "reference": reg.name("1"), "wait": true })).await;
    assert_eq!(s, 401, "{v}");

    let (s, v) = api.pull(&reg, "1").await;
    assert_eq!(s, 201, "{v}");
    assert_eq!((v["digest"].as_str(), v["index_digest"].as_str()), (Some(&*manifest), Some(&*index)));
    assert_eq!(v["references"], json!([reg.name("1")]));
    let chain: Vec<String> = chain_ids(&diffs).iter().map(|c| c[7..].to_string()).collect();
    assert_eq!(v["layers"], json!(chain));
    assert!(v["config"].as_str().unwrap().contains("/bin/hi"));

    // Again, and by digest: here, and nothing fetched.
    let had = reg.blob_gets.load(Ordering::SeqCst);
    let by_digest = format!("{}/team/app@{index}", reg.addr);
    let (s, v) = api.post("/images", json!({ "reference": by_digest })).await;
    assert_eq!((s, v["digest"].as_str()), (200, Some(&*manifest)), "{v}");
    assert_eq!(reg.blob_gets.load(Ordering::SeqCst), had);

    // Another image on the same base brings its own layer only.
    let (_, m2, _) = reg.push("2", &[(base, Pack::Gzip), (tar(&[("two", b"2")]), Pack::Gzip)]);
    let (s, v) = api.pull(&reg, "2").await;
    assert_eq!(s, 201, "{v}");
    assert_eq!(v["layers"][0], json!(chain[0]));
    assert_eq!(reg.blob_gets.load(Ordering::SeqCst), had + 2, "its config and one layer");

    // A root: the image, whiteouts obeyed.
    let (s, root) = api.post("/layers", json!({ "id": "web", "image": reg.name("1"), "labels": { "a": "b" } })).await;
    assert_eq!(s, 201, "{root}");
    let d = dev(&st, &root).await;
    assert_eq!(files::read_file(&d, "/etc/os").await.unwrap(), b"storm 2\n");
    assert!(!files::exists(&d, "/etc/old").await.unwrap());
    assert!(!files::exists(&d, "/d/x").await.unwrap());
    assert_eq!(files::read_file(&d, "/d/y").await.unwrap(), b"y");
    assert_eq!(files::read_file(&d, "/big").await.unwrap(), big(1));
    let (s, again) = api.post("/layers", json!({ "id": "web", "image": manifest })).await;
    assert_eq!((s, &again["volume"]), (200, &root["volume"]), "the same request again: {again}");
    let (s, _) = api.post("/layers", json!({ "id": "web", "image": m2 })).await;
    assert_eq!(s, 409, "that id is another root's");

    // A hundred of them cost what they write.
    let (_, info) = api.get("").await;
    let before = info["pool"]["free_bytes"].as_u64().unwrap();
    for i in 0..100 {
        let (s, v) = api.post("/layers", json!({ "id": format!("c{i}"), "image": reg.name("1") })).await;
        assert_eq!(s, 201, "{v}");
    }
    let (_, info) = api.get("").await;
    let cost = before - info["pool"]["free_bytes"].as_u64().unwrap();
    assert!(cost <= 100 * 4 * 64 * 1024, "100 roots took {cost} bytes");
    assert_eq!((info["layers"]["root"].as_u64(), info["images"].as_u64()), (Some(101), Some(2)));
    assert_eq!(info["unrecorded"], json!([]));

    // What one writes is its own.
    let c0 = dev(&st, &api.get("/layers/c0").await.1).await;
    files::write_files(&c0, &[files::SeedFile::new("/mine", "c0")]).await.unwrap();
    let c1 = dev(&st, &api.get("/layers/c1").await.1).await;
    assert!(!files::exists(&c1, "/mine").await.unwrap());

    // An image in use stays; one that is not goes, but for the shared base.
    let one = format!("/images/{manifest}");
    let (s, v) = api.delete(&one).await;
    assert_eq!(s, 409, "{v}");
    let (s, v) = api.delete(&format!("/images/{m2}")).await;
    assert_eq!((s, v["layers"].as_array().unwrap().len()), (200, 1), "{v}");
    assert_eq!(api.delete(&format!("/layers/{}", chain[2])).await.0, 409, "a layer an image needs");
    for i in 0..100 {
        assert_eq!(api.delete(&format!("/layers/c{i}")).await.0, 200);
    }
    // Forced: the image goes, its layers when the last root does.
    let (s, v) = api.delete(&format!("{one}?force=true")).await;
    assert_eq!((s, v["layers"].as_array().unwrap().len()), (200, 0), "{v}");
    let (s, v) = api.delete("/layers/web").await;
    assert_eq!((s, v["pruned"].as_array().unwrap().len()), (200, 3), "{v}");
    assert_eq!(api.get("/layers").await.1["count"], 0);
    // Only the blank is left.
    assert!(volumes(&st).await <= 2, "{} volumes left", volumes(&st).await);
}

#[tokio::test]
async fn a_pull_that_goes_wrong_leaves_nothing_and_a_tag_moves() {
    let dir = TempDir::new().unwrap();
    let st = state(&dir).await;
    let api = Api::new(st.clone()).await;
    let reg = registry().await;
    let (_, m1, d1) = reg.push("t", &[(tar(&[("one", b"1")]), Pack::Gzip)]);
    // One layer's bytes are not what its digest says.
    let bad = tar(&[("two", b"2")]);
    reg.push("bad", &[(tar(&[("one", b"1")]), Pack::Gzip), (bad.clone(), Pack::Gzip)]);
    let d = sha256(&pack(&bad, Pack::Gzip).0);
    reg.blobs.lock().unwrap().insert(d, pack(&tar(&[("two", b"evil")]), Pack::Gzip).0);
    let (s, v) = api.pull(&reg, "bad").await;
    assert_eq!(s, 502, "{v}");
    assert!(v["error"].as_str().unwrap().contains("layer sha256:"), "{v}");
    assert_eq!(api.get("/images").await.1["count"], 0);
    let (_, l) = api.get("/layers").await;
    assert_eq!(l["count"], 1, "the good layer is kept for the next try: {l}");
    let (_, info) = api.get("").await;
    assert_eq!(info["unrecorded"], json!([]), "no half-made volume");
    let (_, p) = api.get("/pulls").await;
    assert_eq!(p["items"][0]["state"], "failed", "{p}");

    let (s, v) = api.pull(&reg, "t").await;
    assert_eq!((s, v["layers"][0].as_str()), (201, Some(&chain_ids(&d1)[0][7..])), "{v}");
    // The tag names a new image: the old one keeps its digest, not the name.
    let (_, m2, _) = reg.push("t", &[(tar(&[("new", b"n")]), Pack::Gzip)]);
    assert_eq!(api.pull(&reg, "t").await.0, 201);
    let (_, v) = api.get(&format!("/images?reference={}", reg.name("t"))).await;
    assert_eq!(v["items"][0]["digest"], json!(m2));
    assert_eq!(api.get(&format!("/images/{m1}")).await.1["references"], json!([]));
    // A name goes by itself while it is the only one: with its image.
    let key = reg.name("t").replace('/', "%2F").replace(':', "%3A");
    let (s, v) = api.delete(&format!("/images/{key}")).await;
    assert_eq!((s, v["untagged"].as_bool(), v["layers"].as_array().unwrap().len()), (200, Some(false), 1), "{v}");
    // Not there, not for this machine.
    assert_eq!(api.pull(&reg, "none").await.0, 404);
    let (s, _) = api.post("/images", json!({ "reference": "no-registry", "wait": true })).await;
    assert_eq!(s, 400);
    let auth = json!({ "username": USER, "password": reg.pass });
    let (s, v) = api.post("/images", json!({ "reference": reg.name("t"), "auth": auth, "platform": "linux/riscv64", "wait": true })).await;
    assert_eq!(s, 404, "{v}");
}

#[tokio::test]
async fn a_root_is_committed_and_a_driver_builds_layers() {
    let dir = TempDir::new().unwrap();
    let st = state(&dir).await;
    let api = Api::new(st.clone()).await;
    let reg = registry().await;
    reg.push("1", &[(tar(&[("base", b"b")]), Pack::Gzip)]);
    assert_eq!(api.pull(&reg, "1").await.0, 201);

    // podman commit: the root as it is now, as an image of its own.
    let (_, root) = api.post("/layers", json!({ "id": "c", "image": reg.name("1") })).await;
    let d = dev(&st, &root).await;
    files::write_files(&d, &[files::SeedFile::new("/added", "x")]).await.unwrap();
    let config = json!({ "os": "linux", "architecture": "amd64", "rootfs": { "type": "layers", "diff_ids": [] } });
    let (s, v) = api.post("/layers/c/commit", json!({ "id": "new", "reference": "localhost/mine:1", "config": config })).await;
    assert_eq!(s, 201, "{v}");
    assert_eq!((v["consistency"].as_str(), v["image"]["references"][0].as_str()), (Some("unmounted"), Some("localhost/mine:1")));
    files::write_files(&d, &[files::SeedFile::new("/later", "x")]).await.unwrap();
    let (s, two) = api.post("/layers", json!({ "id": "c2", "image": "localhost/mine:1" })).await;
    assert_eq!(s, 201, "{two}");
    let d2 = dev(&st, &two).await;
    assert_eq!(files::read_file(&d2, "/added").await.unwrap(), b"x");
    assert_eq!(files::read_file(&d2, "/base").await.unwrap(), b"b");
    assert!(!files::exists(&d2, "/later").await.unwrap());
    assert_eq!(api.post("/layers/new/commit", json!({})).await.0, 409, "sealed already");
    assert_eq!(api.post("/layers", json!({ "id": "x", "parent": "c" })).await.0, 409, "a root is not a parent");
    // The source goes; what was committed from it stays.
    assert_eq!(api.delete("/layers/c").await.0, 200);
    assert_eq!(files::read_file(&d2, "/added").await.unwrap(), b"x");

    // A containers/storage driver: create, apply the diff, seal, on top.
    let t = tar(&[("lib/", b""), ("lib/a", b"a")]);
    let (s, l) = api.post("/layers", json!({ "id": "l1", "kind": "layer" })).await;
    assert_eq!(s, 201, "{l}");
    let put = |id: &'static str, q: String, body: Vec<u8>| api.c.put(format!("{}/layers/{id}/diff{q}", api.base)).bearer_auth(TOKEN).body(body).send();
    let r = put("l1", format!("?diff_id={}", sha256(&t)), pack(&t, Pack::Gzip).0).await.unwrap();
    assert_eq!(r.status().as_u16(), 200, "{}", r.text().await.unwrap());
    let (s, l) = api.post("/layers/l1/seal", json!({})).await;
    assert_eq!((s, l["sealed"].as_bool(), l["diff_id"].as_str()), (200, Some(true), Some(&*sha256(&t))), "{l}");
    assert_eq!(put("l1", String::new(), t.clone()).await.unwrap().status().as_u16(), 409, "sealed");
    let (s, l) = api.post("/layers", json!({ "id": "l2", "kind": "layer", "parent": "l1" })).await;
    assert_eq!(s, 201, "{l}");
    assert_eq!(files::read_file(&dev(&st, &l).await, "/lib/a").await.unwrap(), b"a");
    // A diff that is not what it was said to be: only to be deleted.
    let r = put("l2", format!("?diff_id={}", sha256(b"other")), t.clone()).await.unwrap();
    assert_eq!(r.status().as_u16(), 400);
    assert_eq!(api.post("/layers/l2/seal", json!({})).await.0, 409);
    assert_eq!(api.delete("/layers/l1").await.0, 409, "l2 stands on it");
    assert_eq!(api.delete("/layers/l2").await.0, 200);
    assert_eq!(api.delete("/layers/l1").await.0, 200);
}

#[tokio::test]
async fn data_volumes_sizes_and_the_quota() {
    let dir = TempDir::new().unwrap();
    let st = state(&dir).await;
    let api = Api::new(st.clone()).await;
    let (s, v) = api.post("/layers", json!({ "id": "db", "kind": "data", "size": "100M" })).await;
    assert_eq!((s, v["size_bytes"].as_u64()), (201, Some(100 << 20)), "{v}");
    let (s, v) = api.post("/layers", json!({ "id": "x", "kind": "data", "size": "512M", "fs": "xfs" })).await;
    assert_eq!((s, v["fs"].as_str()), (201, Some("xfs")), "{v}");
    let (s, v) = api.ask(reqwest::Method::PUT, "/layers/db/size", Some(json!({ "size": "200M" }))).await;
    assert_eq!(s, 200, "{v}");
    assert_eq!(api.get("/layers/db").await.1["size_bytes"].as_u64(), Some(200 << 20));
    // An empty root larger than the blank, and none smaller.
    let (s, v) = api.post("/layers", json!({ "id": "r", "size": "300M" })).await;
    assert_eq!((s, v["size_bytes"].as_u64()), (201, Some(300 << 20)), "{v}");
    for bad in [
        json!({ "id": "a/b" }),
        json!({ "size": "128M" }),
        json!({ "fs": "xfs" }),
        json!({ "kind": "data", "fs": "zfs" }),
        json!({ "kind": "image" }),
        json!({ "kind": "data", "parent": "db" }),
        json!({ "parent": "a", "image": "b" }),
    ] {
        let (s, v) = api.post("/layers", bad.clone()).await;
        assert_eq!(s, 400, "{bad}: {v}");
    }
    assert_eq!(api.post("/layers", json!({ "parent": "none" })).await.0, 404);

    // The namespace's quota: refused, and nothing left of it.
    let had = volumes(&st).await;
    let q = api.base.replace("container-storage", "namespaces/containers/quota");
    let r = api.c.put(q).bearer_auth("admin-token").json(&json!({ "max_volumes": 1 })).send().await.unwrap();
    assert!(r.status().is_success(), "{}", r.text().await.unwrap());
    let (s, v) = api.post("/layers", json!({ "id": "more", "kind": "data", "size": "100M" })).await;
    assert!((400..500).contains(&s), "{s} {v}");
    assert_eq!(api.get("/layers/more").await.0, 404);
    assert_eq!(volumes(&st).await, had, "{v}");
}

#[tokio::test]
async fn a_restart_keeps_the_records_and_clears_what_was_half_made() {
    let dir = TempDir::new().unwrap();
    let st = state(&dir).await;
    let api = Api::new(st.clone()).await;
    let reg = registry().await;
    reg.push("1", &[(tar(&[("a", b"a")]), Pack::Gzip)]);
    assert_eq!(api.pull(&reg, "1").await.0, 201);
    assert_eq!(api.post("/layers", json!({ "id": "c", "image": reg.name("1") })).await.0, 201);
    let again = stormblock::mgmt::containers::Store::load(Some(&dir.path().join("data")));
    assert!(again.layer("c").is_some());
    assert_eq!(again.image(&reg.name("1")).unwrap().layer, again.layer("c").unwrap().parent);

    // As a stop in the middle of a pull leaves it.
    let v = json!({ "name": "containers-pending-0", "size": "64M" });
    let url = api.base.replace("container-storage", "volumes");
    assert!(api.c.post(url).bearer_auth(TOKEN).json(&v).send().await.unwrap().status().is_success());
    let had = volumes(&st).await;
    stormblock::mgmt::containers::resume(&st).await;
    assert_eq!(volumes(&st).await, had - 1);
    assert_eq!(api.get("/layers").await.1["count"], 2);
}
