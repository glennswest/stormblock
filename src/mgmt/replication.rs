//! `Replication` (#656): sync this engine's store from a peer's.
//!
//! Owner, 2026-11-18: "We should have a sync/replicate!" A site's second
//! store (forge1) takes what its first (forge) holds: goldens, media, blanks
//! (and, from stage 2, writable volumes and the registry's references),
//! once or following it. Managed through the object, the owner's rule:
//! `storage.storm.io/v1` `replications`, kept in `<data_dir>/replications.json`.
//!
//! **How a volume moves** (thin, lineage kept): the peer's listing (`GET
//! /api/v1/volumes?kind=…`) says each volume's name, namespace, size,
//! parent, seal, role, filesystem and owner; its `GET
//! /api/v1/volumes/{id}/legs` lists the extents it maps and where each
//! lives. The bytes come over **NVMe/TCP** (#656, the master's "registry to
//! registry" of 2026-11-18): the peer serves the sealed volume read-only to
//! this node's host NQN (#328's attach), the engine's own initiator reads
//! the extents the plan names, and the namespace is let go of after. A
//! volume with no parent here gets every extent it maps; a clone whose
//! parent is already here is a copy-on-write clone of that, given only the
//! extents it holds of its own (a location that is not its parent's at the
//! same index), and zeros where its parent maps an extent it does not. 87 GiB
//! moves, not the 6 TB the sizes add to. Parents go first. A volume already
//! here under the same name and namespace, sealed, of the same size, is
//! taken as the same and not copied again; one that differs is an error,
//! never overwritten. Nothing here is ever deleted because the peer deleted
//! it: the copy is the point. One volume by id, without an object, is
//! [`crate::mgmt::pull`] (`POST /api/v1/volumes/pull`), the same copy.
//!
//! **Stage 1** (this): sealed goldens, media and blanks. A writable volume is
//! reported, not copied: it moves by the live mirror (#295). The registry's references (`images`) are stage 2.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::drive::BlockDevice;
use crate::mgmt::AppState;
use crate::volume::VolumeId;

const FILE: &str = "replications.json";
/// The most bytes one content request asks for.
const MAX_RANGE: u64 = 8 << 20;

/// Where from.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Peer {
    /// The peer engine's management API (`http://host:9090`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub engine: Option<String>,
    /// The peer registry for `what: [images]` (#660): its URL
    /// (`https://forge.g16.lo:5443`, reached anonymously), or the name of a
    /// peer the node's registry already knows (`forge`, with the credential
    /// its policy holds).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub registry: Option<String>,
    /// A Secret (`name` in kube-system, or `namespace/name`) holding a
    /// closed peer's credential (#660): `token` (a bearer), or `tls.crt`
    /// and `tls.key` (a client certificate).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credential_secret: Option<String>,
    /// A Secret whose `ca.crt` is the peer's CA, trusted instead of the
    /// node CA (#660).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ca_secret: Option<String>,
}

/// What is taken; empty lists take everything.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Select {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub namespaces: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub repos: Vec<String>,
    /// Name patterns, `*` any run of characters (`golden-*`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub names: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Spec {
    pub from: Peer,
    /// `goldens`, `media`, `blanks`, `volumes`, `images`. Empty: the
    /// engine's sealed kinds (goldens, media, blanks).
    #[serde(default)]
    pub what: Vec<String>,
    #[serde(default)]
    pub select: Select,
    /// `once` or `mirror` (follow the peer every `every` seconds).
    #[serde(default = "once")]
    pub mode: String,
    #[serde(default = "every")]
    pub every: u64,
    /// MiB/s; 0 unlimited.
    #[serde(default)]
    pub bandwidth_mi_bps: u64,
    /// How a peer volume that takes writes (`what: [volumes]`) is copied
    /// (#660). `snapshot`: a snapshot is taken on the peer (a write
    /// there), copied as of that instant, crash-consistent, then deleted
    /// on the peer. Unset: such a volume is listed in `status.errors` and
    /// not copied. Each is copied once; a later pass leaves the copy.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub writable: Option<String>,
}

/// `spec.writable`'s one way (#660).
pub const WRITABLE_SNAPSHOT: &str = "snapshot";

/// The transient snapshot's name on the peer: its source and the time,
/// found again by its prefix should a delete be lost.
pub fn snapshot_name(source_id: &str, t: u64) -> String {
    let short: String = source_id.chars().filter(|c| c.is_ascii_hexdigit()).take(8).collect();
    format!("repl-snap-{short}-{t}")
}

/// Take the snapshot on the peer; its id.
async fn peer_snapshot(c: &crate::http::Client, base: &str, source_id: &str, name: &str) -> Result<String, String> {
    let url = format!("{base}/api/v1/volumes/snapshots");
    let r = c
        .post(&url)
        .json(&serde_json::json!({"name": name, "source_volume_id": source_id}))
        .send()
        .await
        .map_err(|e| format!("{url}: {e}"))?;
    if !r.status().is_success() {
        let code = r.status().as_u16();
        let body = r.text().await.unwrap_or_default();
        return Err(format!("a snapshot on the peer: HTTP {code}: {}", body.chars().take(300).collect::<String>()));
    }
    let v: Value = r.json().await.map_err(|e| format!("{url}: {e}"))?;
    v["id"].as_str().map(str::to_string).ok_or_else(|| format!("{url}: the answer names no id"))
}

/// Delete the transient snapshot on the peer.
async fn peer_drop(c: &crate::http::Client, base: &str, id: &str) -> Result<(), String> {
    let url = format!("{base}/api/v1/volumes/{id}");
    let r = c.delete(&url).send().await.map_err(|e| format!("{url}: {e}"))?;
    match r.status().as_u16() {
        // Gone already is gone.
        200..=299 | 404 => Ok(()),
        code => Err(format!("{url}: HTTP {code}: {}", r.text().await.unwrap_or_default().chars().take(300).collect::<String>())),
    }
}

/// The peer volume as its snapshot is copied: the snapshot's extents under
/// the volume's own name, namespace and size, never sealed here, no parent.
pub fn as_snapshot(v: &PeerVol, snap_id: &str) -> PeerVol {
    PeerVol { id: snap_id.to_string(), sealed: false, parent: None, seal_sha256: None, ..v.clone() }
}

/// Copy a writable peer volume through a snapshot on the peer (#660),
/// which is deleted however the copy ends.
pub async fn copy_writable(
    state: &Arc<AppState>,
    c: &crate::http::Client,
    base: &str,
    v: &PeerVol,
    pace: &Pace,
    hooks: &Hooks<'_>,
) -> Result<Copied, String> {
    let name = snapshot_name(&v.id, now());
    let snap = peer_snapshot(c, base, &v.id, &name).await?;
    // The peer publishes its volume read table after acknowledging the
    // snapshot. Wait for the exact legs surface the copy needs, so a slow
    // table refresh cannot turn a durable snapshot into a spurious 404.
    let ready = async {
        let url = format!("{base}/api/v1/volumes/{snap}/legs?start=0&limit=1");
        loop {
            let r = c.get(&url).send().await.map_err(|e| format!("{url}: {e}"))?;
            match r.status().as_u16() {
                200 => break Ok(()),
                404 | 503 => tokio::time::sleep(std::time::Duration::from_millis(50)).await,
                code => break Err(format!("{url}: HTTP {code}")),
            }
        }
    };
    let r = match tokio::time::timeout(std::time::Duration::from_secs(30), ready).await {
        Ok(Ok(())) => copy_one(state, c, base, &as_snapshot(v, &snap), None, &std::sync::RwLock::new(Donors::default()), pace, hooks).await,
        Ok(Err(e)) => Err(e),
        Err(_) => Err(format!("the peer did not publish snapshot {snap} within 30 seconds")),
    };
    match peer_drop(c, base, &snap).await {
        Ok(()) => r,
        Err(e) => {
            tracing::warn!("replication: the peer's snapshot {name} ({snap}) of {}/{} not deleted: {e} (#660)", v.namespace, v.name);
            match r {
                // The copy stands; what is left on the peer is said.
                Ok(c) => Ok(c),
                Err(why) => Err(format!("{why}; and the peer's snapshot {name} ({snap}) was not deleted: {e}")),
            }
        }
    }
}

fn once() -> String {
    "once".into()
}
fn every() -> u64 {
    600
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct Items {
    pub total: u64,
    pub done: u64,
    pub failed: u64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct Bytes {
    pub total: u64,
    pub done: u64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct ItemError {
    pub reference: String,
    pub reason: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Condition {
    #[serde(rename = "type")]
    pub kind: String,
    pub status: String,
    pub reason: String,
    pub message: String,
    pub last_transition_time: u64,
}

/// Field order is the wire's (no sorted map): `phase` first, `items` as
/// `total, done, failed`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Status {
    /// `Pending`, `Listing`, `Syncing`, `Synced`, `Failed` (some items did
    /// not sync), `Waiting` (mirror, between passes).
    pub phase: String,
    pub items: Items,
    pub bytes: Bytes,
    pub rate_mi_bps: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub eta_secs: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_synced: Option<u64>,
    /// What is being copied now.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current: Option<String>,
    /// The step `current` is in (#776): `check`, `legs`, `attach`,
    /// `create`, `copy`, `flush`, `readback`, `seal`, `release`; and since
    /// when (unix seconds). A pass that stops moving says where.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub step: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub step_since: Option<u64>,
    pub errors: Vec<ItemError>,
    /// What the spec asked that this engine does not do yet.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<String>,
    /// `what: [images]` (#660): the node registry's sync from the peer
    /// registry, as it last said.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub images: Option<ImagesStatus>,
    pub conditions: Vec<Condition>,
    pub observed_generation: u64,
}

/// The node registry's sync of the peer registry's references (#660),
/// read from its `GET /v1/replications/{sync}` (stormblock-registry#178).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ImagesStatus {
    /// The registry's sync id (`sync-<unix>`).
    pub sync: String,
    /// The peer's name in the registry's policy.
    pub peer: String,
    /// `scanning`, `running`, `held`, `done`, `failed`, `cancelling`,
    /// `cancelled`.
    pub status: String,
    /// Manifests the peer holds that the selection covers.
    pub references: u64,
    /// Here: already held, or fetched.
    pub done: u64,
    pub failed: u64,
    pub pending: u64,
    pub bytes: Bytes,
    /// Why its next job waits (space, the builder).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hold: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub errors: Vec<String>,
    /// The Replication's generation that started it.
    pub generation: u64,
}

impl ImagesStatus {
    /// From the registry's view of a sync.
    pub fn from_view(v: &Value, generation: u64) -> Option<ImagesStatus> {
        let t = &v["totals"];
        let n = |x: &Value| x.as_u64().unwrap_or(0);
        Some(ImagesStatus {
            sync: v["id"].as_str()?.to_string(),
            peer: v["peer"].as_str().unwrap_or_default().to_string(),
            status: v["status"].as_str().unwrap_or("running").to_string(),
            references: n(&t["references"]),
            done: n(&t["done"]),
            failed: n(&t["failed"]),
            pending: n(&t["pending"]),
            bytes: Bytes { total: n(&t["bytes"]), done: n(&t["bytes_done"]) },
            hold: v["hold"].as_str().map(str::to_string),
            errors: v["errors"].as_array().map(|a| a.iter().filter_map(|e| e.as_str()).take(10).map(str::to_string).collect()).unwrap_or_default(),
            generation,
        })
    }

    pub fn ended(&self) -> bool {
        matches!(self.status.as_str(), "done" | "failed" | "cancelled")
    }

    /// Why it did not end well, or `None` when it did.
    pub fn failure(&self) -> Option<String> {
        if self.status == "done" {
            return None;
        }
        let mut why = format!("the registry's sync {} from {} ended {}: {} of {} here, {} failed", self.sync, self.peer, self.status, self.done, self.references, self.failed);
        if !self.errors.is_empty() {
            why.push_str(&format!("; {}", self.errors.iter().take(3).cloned().collect::<Vec<_>>().join("; ")));
        }
        Some(why)
    }
}

/// The node's registry, where the kubelet and vmimages reach it.
pub const LOCAL_REGISTRY: &str = "http://127.0.0.1:5100";

/// The node registry's URL: `$STORMBLOCK_REGISTRY_URL`, else
/// [`LOCAL_REGISTRY`].
pub fn local_registry() -> String {
    std::env::var("STORMBLOCK_REGISTRY_URL").ok().filter(|s| !s.is_empty()).unwrap_or_else(|| LOCAL_REGISTRY.into()).trim_end_matches('/').to_string()
}

/// The `POST /v1/sync` body for the spec: the peer by URL or by name, the
/// selection's repository patterns, and `mirror` when the Replication
/// follows its peer (the registry's own mirror rule then keeps it in step).
pub fn sync_request(spec: &Spec) -> Result<Value, String> {
    let r = spec.from.registry.as_deref().map(str::trim).filter(|r| !r.is_empty()).ok_or("spec.from.registry: the peer registry's URL or its name in the node registry's policy")?;
    let peer = if r.starts_with("http://") || r.starts_with("https://") {
        serde_json::json!({ "url": r.trim_end_matches('/') })
    } else {
        Value::String(r.to_string())
    };
    Ok(serde_json::json!({
        "peer": peer,
        "repos": spec.select.repos,
        "mode": if spec.mode == "mirror" { "mirror" } else { "once" },
    }))
}

/// Ask the node's registry to sync from the peer registry; the sync's id.
/// A sync of that peer already scanning is followed rather than refused.
async fn start_images(c: &crate::http::Client, base: &str, spec: &Spec) -> Result<String, String> {
    let url = format!("{base}/v1/sync");
    let body = sync_request(spec)?;
    let r = c.post(&url).json(&body).send().await.map_err(|e| format!("{url}: {e}"))?;
    let code = r.status().as_u16();
    let v: Value = r.json().await.unwrap_or(Value::Null);
    match code {
        200..=299 | 409 => v["sync"]["id"].as_str().map(str::to_string).ok_or_else(|| format!("{url}: HTTP {code}: {}", v["error"].as_str().unwrap_or("the answer names no sync"))),
        _ => Err(format!("{url}: HTTP {code}: {}", v["error"].as_str().unwrap_or("refused"))),
    }
}

/// The node registry syncs the peer registry's references (#660 item 2),
/// followed until it ends, its totals in `status.images`. A sync this
/// generation started already (a mirror's later pass, a restart) is
/// followed again, not started twice.
async fn sync_images(state: &Arc<AppState>, name: &str, generation: u64, spec: &Spec) -> Result<(), String> {
    let base = local_registry();
    let c = crate::http::Client::new();
    let prior = with(state, |m| m.get(name).and_then(|r| r.status.images.clone())).filter(|i| i.generation == generation);
    let mut id = match &prior {
        Some(p) => p.sync.clone(),
        None => start_images(&c, &base, spec).await?,
    };
    tracing::info!("replication {name}: images from {} through the node's registry ({base}), sync {id} (#660)", spec.from.registry.as_deref().unwrap_or_default());
    let mut misses = 0u32;
    let mut started_again = prior.is_none();
    loop {
        if !current(state, name, generation) {
            return Ok(());
        }
        let url = format!("{base}/v1/replications/{id}");
        let got = match c.get(&url).send().await {
            Ok(r) if r.status().as_u16() == 404 && !started_again => {
                // The registry no longer keeps it (trimmed, or its state
                // lost): once more from the start.
                started_again = true;
                id = start_images(&c, &base, spec).await?;
                continue;
            }
            Ok(r) if r.status().is_success() => r.json::<Value>().await.map_err(|e| format!("{url}: {e}")),
            Ok(r) => Err(format!("{url}: HTTP {}", r.status().as_u16())),
            Err(e) => Err(format!("{url}: {e}")),
        };
        match got.map(|v| ImagesStatus::from_view(&v, generation)) {
            Ok(Some(i)) => {
                misses = 0;
                let ended = i.ended();
                set_status(state, name, generation, |s, _| s.images = Some(i.clone()));
                if ended {
                    return match i.failure() {
                        None => Ok(()),
                        Some(why) => Err(why),
                    };
                }
            }
            Ok(None) => return Err(format!("{url}: the answer is no sync")),
            Err(e) => {
                misses += 1;
                if misses >= 30 {
                    return Err(format!("the node's registry stopped answering: {e}"));
                }
            }
        }
        tokio::time::sleep(images_every()).await;
    }
}

/// How often a sync is read.
fn images_every() -> std::time::Duration {
    if cfg!(test) || std::env::var_os("STORMBLOCK_REGISTRY_URL").is_some() {
        std::time::Duration::from_millis(200)
    } else {
        std::time::Duration::from_secs(5)
    }
}

/// One Replication as kept.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Record {
    pub name: String,
    pub uid: String,
    pub generation: u64,
    pub created: u64,
    pub spec: Spec,
    pub status: Status,
    /// Peer volume id -> the volume here.
    #[serde(default)]
    pub map: BTreeMap<String, String>,
}

/// The object as served: typed, so its fields keep their order.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Object<'a> {
    pub api_version: &'static str,
    pub kind: &'static str,
    pub metadata: Meta<'a>,
    pub spec: &'a Spec,
    pub status: &'a Status,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Meta<'a> {
    pub name: &'a str,
    pub uid: &'a str,
    pub generation: u64,
    pub creation_timestamp: u64,
}

impl Record {
    pub fn object(&self) -> Object<'_> {
        Object {
            api_version: "storage.storm.io/v1",
            kind: "Replication",
            metadata: Meta { name: &self.name, uid: &self.uid, generation: self.generation, creation_timestamp: self.created },
            spec: &self.spec,
            status: &self.status,
        }
    }
}

fn now() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

// ------------------------------------------------------------------ store

/// Every replication by data dir (tests run several engines in a process).
static STORE: Mutex<Option<HashMap<String, BTreeMap<String, Record>>>> = Mutex::new(None);

fn dir_key(state: &AppState) -> String {
    state.config.management.data_dir.clone().unwrap_or_default()
}

fn load_file(state: &AppState) -> BTreeMap<String, Record> {
    let Some(d) = state.config.management.data_dir.as_ref() else { return BTreeMap::new() };
    std::fs::read(std::path::Path::new(d).join(FILE)).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default()
}

fn with<R>(state: &AppState, f: impl FnOnce(&mut BTreeMap<String, Record>) -> R) -> R {
    let mut g = STORE.lock().unwrap_or_else(|e| e.into_inner());
    let all = g.get_or_insert_with(HashMap::new);
    let k = dir_key(state);
    if !all.contains_key(&k) {
        all.insert(k.clone(), load_file(state));
    }
    f(all.get_mut(&k).expect("inserted"))
}

/// Write the records out (after a change).
fn save(state: &AppState) {
    let Some(d) = state.config.management.data_dir.clone() else { return };
    let body = with(state, |m| serde_json::to_vec_pretty(m).unwrap_or_default());
    record_writer::put(std::path::Path::new(&d).join(FILE), body);
}

/// The record's writes, on a thread of their own (#776). On a node the
/// file is on a volume this engine serves; a write that waits on that
/// volume's I/O held the pass with it (forge1, 2026-12-16: silent after its
/// second copy, while a raw import into an engine volume waited on I/O for
/// minutes). The pass hands over the newest record and goes on; only the
/// newest of each file is written, and a write past 30 s is said.
mod record_writer {
    use std::path::PathBuf;
    use std::sync::{Condvar, Mutex};
    use std::time::{Duration, Instant};

    struct Q {
        /// The newest body of each file not yet written.
        next: Vec<(PathBuf, Vec<u8>)>,
        writing: Option<(PathBuf, Instant)>,
        started: bool,
        warned: Option<Instant>,
    }

    static Q: Mutex<Q> = Mutex::new(Q { next: Vec::new(), writing: None, started: false, warned: None });
    static WAKE: Condvar = Condvar::new();
    const SLOW: Duration = Duration::from_secs(30);

    pub fn put(path: PathBuf, body: Vec<u8>) {
        let mut q = Q.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((p, since)) = &q.writing {
            let late = since.elapsed();
            if late >= SLOW && q.warned.is_none_or(|w| w.elapsed() >= SLOW) {
                tracing::warn!("replication: writing {} has taken {:.0}s: the pass goes on, the newest record is written after it (#776)", p.display(), late.as_secs_f64());
                q.warned = Some(Instant::now());
            }
        }
        match q.next.iter_mut().find(|(p, _)| *p == path) {
            Some(e) => e.1 = body,
            None => q.next.push((path, body)),
        }
        if !q.started {
            q.started = true;
            if let Err(e) = std::thread::Builder::new().name("replication-record".into()).spawn(run) {
                q.started = false;
                // No thread: written here, as before.
                let next = std::mem::take(&mut q.next);
                drop(q);
                tracing::warn!("replication: no record writer thread ({e}); written in place");
                for (p, b) in next {
                    write(&p, &b);
                }
                return;
            }
        }
        WAKE.notify_one();
    }

    fn run() {
        loop {
            let (p, b) = {
                let mut q = Q.lock().unwrap_or_else(|e| e.into_inner());
                loop {
                    if !q.next.is_empty() {
                        let (k, b) = q.next.remove(0);
                        q.writing = Some((k.clone(), Instant::now()));
                        break (k, b);
                    }
                    q = WAKE.wait(q).unwrap_or_else(|e| e.into_inner());
                }
            };
            let t = Instant::now();
            write(&p, &b);
            let took = t.elapsed();
            if took >= SLOW {
                tracing::warn!("replication: {} written after {:.0}s (#776)", p.display(), took.as_secs_f64());
            }
            Q.lock().unwrap_or_else(|e| e.into_inner()).writing = None;
        }
    }

    fn write(p: &std::path::Path, body: &[u8]) {
        let tmp = p.with_extension("json.tmp");
        if std::fs::write(&tmp, body).and_then(|_| std::fs::rename(&tmp, p)).is_err() {
            tracing::warn!("replication: {} not written", p.display());
        }
    }

    /// Wait until every record handed over is written (tests).
    #[cfg(test)]
    pub fn settle() {
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            let q = Q.lock().unwrap_or_else(|e| e.into_inner());
            if q.next.is_empty() && q.writing.is_none() {
                return;
            }
            drop(q);
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}

pub fn get(state: &AppState, name: &str) -> Option<Record> {
    with(state, |m| m.get(name).cloned())
}

pub fn list(state: &AppState) -> Vec<Record> {
    with(state, |m| m.values().cloned().collect())
}

/// A Replication's name: a DNS-1123 label.
pub fn valid_name(s: &str) -> bool {
    crate::volume::metadata::valid_namespace(s)
}

/// Check a spec (#656).
pub fn check(spec: &Spec) -> Result<(), String> {
    let e = spec.from.engine.as_deref().unwrap_or("");
    let engine_kinds = spec.what.is_empty() || spec.what.iter().any(|w| ENGINE_KINDS.iter().any(|(k, _)| k == w));
    if engine_kinds && !(e.starts_with("http://") || e.starts_with("https://")) {
        return Err("spec.from.engine: the peer engine's URL (http:// or https://)".into());
    }
    for w in &spec.what {
        if !ENGINE_KINDS.iter().any(|(k, _)| k == w) && w != "images" {
            return Err(format!("spec.what: {w}: goldens, media, blanks, volumes or images"));
        }
    }
    if !matches!(spec.mode.as_str(), "once" | "mirror") {
        return Err(format!("spec.mode: {}: once or mirror", spec.mode));
    }
    if spec.what.iter().any(|w| w == "images") {
        sync_request(spec)?;
    }
    if let Some(w) = spec.writable.as_deref().filter(|w| *w != WRITABLE_SNAPSHOT) {
        return Err(format!("spec.writable: {w}: {WRITABLE_SNAPSHOT}, or unset"));
    }
    if spec.mode == "mirror" && spec.every < 30 {
        return Err("spec.every: at least 30 seconds".into());
    }
    Ok(())
}

/// Create or replace one (a new spec is a new generation; the run follows it).
pub fn put(state: &Arc<AppState>, name: &str, spec: Spec) -> Result<Record, String> {
    if !valid_name(name) {
        return Err(format!("{name}: a Replication's name is a DNS-1123 label"));
    }
    check(&spec)?;
    let r = with(state, |m| {
        let r = match m.get(name) {
            Some(old) if old.spec == spec => old.clone(),
            Some(old) => Record { spec, generation: old.generation + 1, status: Status { phase: "Pending".into(), ..old.status.clone() }, ..old.clone() },
            None => Record {
                name: name.into(),
                uid: uuid::Uuid::new_v4().to_string(),
                generation: 1,
                created: now(),
                spec,
                status: Status { phase: "Pending".into(), ..Default::default() },
                map: BTreeMap::new(),
            },
        };
        m.insert(name.into(), r.clone());
        r
    });
    save(state);
    start(state.clone(), name.to_string(), r.generation);
    Ok(r)
}

/// Forget one: its run stops; nothing it copied is deleted.
pub fn delete(state: &AppState, name: &str) -> bool {
    let gone = with(state, |m| m.remove(name).is_some());
    if gone {
        save(state);
    }
    gone
}

/// Whether the run of `generation` is still the one asked for.
fn current(state: &AppState, name: &str, generation: u64) -> bool {
    with(state, |m| m.get(name).is_some_and(|r| r.generation == generation))
}

fn set_status(state: &AppState, name: &str, generation: u64, f: impl FnOnce(&mut Status, &mut BTreeMap<String, String>)) -> bool {
    with(state, |m| match m.get_mut(name) {
        Some(r) if r.generation == generation => {
            f(&mut r.status, &mut r.map);
            r.status.observed_generation = generation;
            true
        }
        _ => false,
    })
}

// ------------------------------------------------------------------- run

/// The engine kinds and the listing's `kind` for each.
pub const ENGINE_KINDS: [(&str, &str); 4] = [("goldens", "golden"), ("media", "media"), ("blanks", "blank"), ("volumes", "volume")];

/// A `*` pattern.
pub fn glob(pat: &str, s: &str) -> bool {
    let parts: Vec<&str> = pat.split('*').collect();
    if parts.len() == 1 {
        return pat == s;
    }
    let mut rest = s;
    for (i, p) in parts.iter().enumerate() {
        if i == 0 {
            let Some(r) = rest.strip_prefix(p) else { return false };
            rest = r;
        } else if i == parts.len() - 1 {
            return rest.ends_with(p);
        } else {
            match rest.find(p) {
                Some(at) => rest = &rest[at + p.len()..],
                None => return false,
            }
        }
    }
    true
}

/// A peer volume, from its listing.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct PeerVol {
    pub id: String,
    pub name: String,
    pub namespace: String,
    pub size: u64,
    pub allocated: u64,
    pub sealed: bool,
    pub parent: Option<String>,
    pub kind: String,
    pub lba: u32,
    pub role: Option<String>,
    pub fs: Option<crate::volume::metadata::FsInfo>,
    pub owner: Option<crate::volume::metadata::Owner>,
    /// The peer's seal digest (`sb-seal-1`, #384), when it gives one: what
    /// the copy here is checked against (#656).
    pub seal_sha256: Option<String>,
    /// What it holds shared with another volume on the peer
    /// (`shared_bytes`): with `allocated` 0, every extent it maps is shared
    /// (2,091 of forge's 4,730 goldens).
    pub shared: u64,
}

/// A volume's seal digest as its answer gives it, in the scheme this engine
/// hashes (another scheme is no digest to check against).
fn seal_of(i: &Value) -> Option<String> {
    let s = i.get("seal")?;
    if s["scheme"].as_str() != Some(crate::volume::digest::SCHEME) {
        return None;
    }
    let h = s["sha256"].as_str()?;
    (h.len() == 64 && h.bytes().all(|b| b.is_ascii_hexdigit())).then(|| h.to_ascii_lowercase())
}

fn fs_of(v: &Value) -> Option<crate::volume::metadata::FsInfo> {
    let k = v.get("kind")?.as_str()?;
    Some(crate::volume::metadata::FsInfo {
        kind: k.to_string(),
        journal: v["journal"].as_bool().unwrap_or(false),
        features: v["features"].as_str().map(str::to_string),
        sixty_four_bit: v["64bit"].as_bool().unwrap_or(false),
        metadata_csum: v["metadata_csum"].as_bool().unwrap_or(false),
        csum_seed: v["metadata_csum_seed"].as_bool().unwrap_or(false),
        label: v["label"].as_str().unwrap_or("").to_string(),
        uuid: v["uuid"].as_str().and_then(|u| u.parse().ok()),
    })
}

/// The peer's listing, as volumes.
pub fn parse_listing(v: &Value) -> Vec<PeerVol> {
    v["items"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|i| {
                    Some(PeerVol {
                        id: i["id"].as_str()?.to_string(),
                        name: i["name"].as_str()?.to_string(),
                        namespace: i["namespace"].as_str().unwrap_or(crate::volume::metadata::DEFAULT_NAMESPACE).to_string(),
                        size: i["virtual_size_bytes"].as_u64()?,
                        allocated: i["allocated_bytes"].as_u64().unwrap_or(0),
                        shared: i["shared_bytes"].as_u64().unwrap_or(0),
                        sealed: i["sealed"].as_bool().unwrap_or(false),
                        parent: i["parent"].as_str().map(str::to_string),
                        kind: i["kind"].as_str().unwrap_or("volume").to_string(),
                        lba: i["lba"].as_u64().unwrap_or(4096) as u32,
                        role: i["role"].as_str().map(str::to_string),
                        fs: i.get("fs").filter(|f| f.is_object()).and_then(fs_of),
                        owner: i.get("owner").filter(|o| o.is_object()).and_then(|o| serde_json::from_value(o.clone()).ok()),
                        seal_sha256: seal_of(i),
                    })
                })
                .collect()
        })
        .unwrap_or_default()
}

/// What a spec selects of a listing, parents ahead of their clones.
pub fn selected(spec: &Spec, all: &[PeerVol]) -> Vec<PeerVol> {
    let kinds: Vec<&str> = if spec.what.is_empty() {
        vec!["golden", "media", "blank"]
    } else {
        ENGINE_KINDS.iter().filter(|(w, _)| spec.what.iter().any(|x| x == w)).map(|(_, k)| *k).collect()
    };
    let s = &spec.select;
    let mut chosen: Vec<PeerVol> = all
        .iter()
        .filter(|v| kinds.contains(&v.kind.as_str()))
        .filter(|v| s.namespaces.is_empty() || s.namespaces.contains(&v.namespace))
        .filter(|v| s.names.is_empty() || s.names.iter().any(|p| glob(p, &v.name)))
        .cloned()
        .collect();
    // Parents first: by depth among what is chosen.
    let ids: HashMap<String, Option<String>> = chosen.iter().map(|v| (v.id.clone(), v.parent.clone())).collect();
    let depth = |v: &PeerVol| {
        let mut d = 0u32;
        let mut p = v.parent.clone();
        let mut seen = HashSet::new();
        while let Some(x) = p {
            if !seen.insert(x.clone()) {
                break;
            }
            match ids.get(&x) {
                Some(next) => {
                    d += 1;
                    p = next.clone();
                }
                None => break,
            }
        }
        d
    };
    chosen.sort_by_key(|v| (depth(v), v.name.clone()));
    chosen
}

/// A peer volume's mapped extents: index -> its first leg's (slab, slot).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Extents {
    pub extent_bytes: u64,
    pub at: BTreeMap<u64, (String, u64)>,
}

/// One page of `/legs`, into `e`; the next start, if any.
pub fn take_legs_page(v: &Value, e: &mut Extents) -> Option<u64> {
    if let Some(b) = v["extent_bytes"].as_u64() {
        e.extent_bytes = b;
    }
    for x in v["extents"].as_array().into_iter().flatten() {
        let Some(i) = x["extent"].as_u64() else { continue };
        let leg = &x["legs"][0];
        e.at.insert(i, (leg["slab"].as_str().unwrap_or("").to_string(), leg["slot"].as_u64().unwrap_or(u64::MAX)));
    }
    v["next"].as_u64()
}

/// What a clone must be given over a copy-on-write clone of its parent: the
/// extents it holds of its own, and the ones its parent maps and it does not
/// (zeros). With no parent: everything it maps.
pub fn plan(own: &Extents, parent: Option<&Extents>) -> (Vec<u64>, Vec<u64>) {
    match parent {
        None => (own.at.keys().copied().collect(), vec![]),
        Some(p) => {
            let copy = own.at.iter().filter(|(i, loc)| p.at.get(i) != Some(loc)).map(|(i, _)| *i).collect();
            let zero = p.at.keys().filter(|i| !own.at.contains_key(i)).copied().collect();
            (copy, zero)
        }
    }
}

/// The extents of volumes already here, by the slot they hold on the peer
/// (#812): a composed volume (a pallet, a system slab, install media, laid
/// out by `compose` from goldens) holds no slot of its own on the peer, only
/// its members'. Each of its extents whose peer slot a volume here holds is
/// shared from that volume's copy, not read; only the rest is copied. It
/// works either way round: a member that comes after its composition shares
/// from the composition's copy. No record names a composition's members, and
/// the slots say it whatever the engine that composed it.
#[derive(Default)]
pub struct Donors {
    by_slot: HashMap<(String, u64), (VolumeId, u64)>,
    extent_bytes: u64,
}

impl Donors {
    /// `local`, the copy here of a peer volume whose extents are `peer`.
    pub fn add(&mut self, local: VolumeId, peer: &Extents) {
        if self.extent_bytes == 0 {
            self.extent_bytes = peer.extent_bytes;
        }
        if peer.extent_bytes != self.extent_bytes {
            return;
        }
        for (vext, slot) in &peer.at {
            self.by_slot.entry(slot.clone()).or_insert((local, *vext));
        }
    }

    pub fn len(&self) -> usize {
        self.by_slot.len()
    }

    pub fn is_empty(&self) -> bool {
        self.by_slot.is_empty()
    }

    /// Of the extents `copy` would read, the ones a volume here holds:
    /// `(what is still to copy, [(the volume here, its extent, the extent
    /// they become)])`. The volume being copied is never its own donor.
    pub fn lend(&self, own: &Extents, copy: Vec<u64>, not: Option<VolumeId>) -> (Vec<u64>, Vec<(VolumeId, u64, u64)>) {
        if self.by_slot.is_empty() || own.extent_bytes != self.extent_bytes {
            return (copy, Vec::new());
        }
        let mut still = Vec::new();
        let mut lent = Vec::new();
        for e in copy {
            match own.at.get(&e).and_then(|slot| self.by_slot.get(slot)) {
                Some(&(local, at)) if Some(local) != not => lent.push((local, at, e)),
                _ => still.push(e),
            }
        }
        (still, lent)
    }
}

/// The donors of a peer volume's members here (#812): each `(volume here,
/// its peer id)`'s extents on the peer, 8 asked at once. A peer volume whose
/// extents cannot be had is left out: its slots are copied.
pub async fn donors_from(c: &crate::http::Client, base: &str, pairs: Vec<(VolumeId, String)>) -> Donors {
    use futures::stream::StreamExt;
    let mut d = Donors::default();
    let mut got = futures::stream::iter(pairs).map(|(local, peer)| async move { (local, legs(c, base, &peer).await) }).buffer_unordered(8);
    while let Some((local, r)) = got.next().await {
        if let Ok(e) = r {
            d.add(local, &e);
        }
    }
    d
}

/// The donors for one pulled volume (#812): the peer's goldens, media and
/// blanks that are here by name, sealed, of their size. On the peer a
/// member and its composition each list the shared slots as shared, so
/// either may be the donor: whichever came first.
pub async fn donors_for_pull(state: &AppState, c: &crate::http::Client, base: &str, not: &str) -> Donors {
    let Ok(list) = get_json(c, &format!("{base}/api/v1/volumes?kind=golden,media,blank")).await else {
        return Donors::default();
    };
    let here = local_index(state).await;
    let pairs: Vec<(VolumeId, String)> = parse_listing(&list)
        .into_iter()
        .filter(|p| p.sealed && p.id != not)
        .filter_map(|p| match here.get(&(p.namespace.clone(), p.name.clone())) {
            Some(&(id, true, size)) if size == p.size => Some((id, p.id)),
            _ => None,
        })
        .collect();
    donors_from(c, base, pairs).await
}

/// Contiguous extents as byte ranges, none longer than `max`, clipped to `size`.
pub fn ranges(extents: &[u64], extent_bytes: u64, size: u64, max: u64) -> Vec<(u64, u64)> {
    let mut out: Vec<(u64, u64)> = Vec::new();
    for &i in extents {
        let from = i * extent_bytes;
        if from >= size {
            continue;
        }
        let to = (from + extent_bytes).min(size);
        match out.last_mut() {
            Some((a, b)) if *b == from && to - *a <= max => *b = to,
            _ => out.push((from, to)),
        }
    }
    out
}

/// The peer is asked as the fabric asks one (#328): this node's
/// certificate when it has one, the node CA to check the peer's.
pub fn client(state: &AppState) -> Result<crate::http::Client, String> {
    crate::mgmt::peers::client(state).map_err(|e| e.message)
}

/// `name` or `namespace/name` (#660): the namespace defaults to the
/// engine's own, kube-system.
pub fn secret_ref(s: &str) -> Result<(String, String), String> {
    let (ns, name) = match s.split_once('/') {
        Some((ns, n)) => (ns, n),
        None => ("kube-system", s),
    };
    // A DNS subdomain: starts and ends with a letter or digit.
    let alnum = |c: char| c.is_ascii_lowercase() || c.is_ascii_digit();
    let ok = |x: &str| {
        x.len() <= 253
            && x.starts_with(alnum)
            && x.ends_with(alnum)
            && !x.contains("..")
            && x.chars().all(|c| alnum(c) || c == '-' || c == '.')
    };
    if !ok(ns) || !ok(name) {
        return Err(format!("{s:?} names no Secret (name, or namespace/name)"));
    }
    Ok((ns.to_string(), name.to_string()))
}

/// A Secret's `data` key, decoded.
pub fn secret_key(secret: &Value, key: &str) -> Option<Vec<u8>> {
    use base64::Engine as _;
    secret["data"][key].as_str().and_then(|b| base64::engine::general_purpose::STANDARD.decode(b).ok())
}

/// What a pass presents to a closed peer (#660): a bearer, a client
/// certificate, and the CA to check it by.
#[derive(Debug, Default, PartialEq)]
pub struct PeerCredential {
    pub bearer: Option<String>,
    pub identity: Option<(Vec<u8>, Vec<u8>)>,
    pub ca: Option<Vec<u8>>,
}

pub fn credential_of(cred: Option<&Value>, ca: Option<&Value>) -> Result<PeerCredential, String> {
    let mut p = PeerCredential::default();
    if let Some(s) = cred {
        p.bearer = secret_key(s, "token").map(|t| String::from_utf8_lossy(&t).trim().to_string()).filter(|t| !t.is_empty());
        if let (Some(c), Some(k)) = (secret_key(s, "tls.crt"), secret_key(s, "tls.key")) {
            p.identity = Some((c, k));
        }
        if p.bearer.is_none() && p.identity.is_none() {
            return Err("credentialSecret holds neither `token` nor `tls.crt` and `tls.key`".into());
        }
    }
    if let Some(s) = ca {
        p.ca = Some(secret_key(s, "ca.crt").ok_or("caSecret holds no `ca.crt`")?);
    }
    Ok(p)
}

/// The client a pass asks its peer with: the fabric's, or with the
/// Replication's Secrets (#660) read from the apiserver.
pub async fn client_for(state: &AppState, from: &Peer) -> Result<crate::http::Client, String> {
    if from.credential_secret.is_none() && from.ca_secret.is_none() {
        return client(state);
    }
    let get = |r: String| async move {
        let (ns, name) = secret_ref(&r)?;
        crate::mgmt::kube_publish::call(state, "GET", &format!("/api/v1/namespaces/{ns}/secrets/{name}"), None)
            .await
            .map_err(|(_, e)| format!("Secret {ns}/{name}: {e}"))
    };
    let cred = match from.credential_secret.clone() {
        Some(r) => Some(get(r).await?),
        None => None,
    };
    let ca = match from.ca_secret.clone() {
        Some(r) => Some(get(r).await?),
        None => None,
    };
    let p = credential_of(cred.as_ref(), ca.as_ref())?;
    let mut b = crate::mgmt::peers::builder(state, p.ca.is_none()).map_err(|e| e.message)?;
    if let Some(pem) = p.ca {
        b = b.add_root_certificate_pem(pem);
    }
    if let Some((c, k)) = p.identity {
        b = b.identity_pem(c, k);
    }
    b.bearer(p.bearer).build().map_err(|e| format!("peer client: {e}"))
}

pub async fn get_json(c: &crate::http::Client, url: &str) -> Result<Value, String> {
    let r = c.get(url).send().await.map_err(|e| format!("{url}: {e}"))?;
    if !r.status().is_success() {
        return Err(format!("{url}: HTTP {}", r.status().as_u16()));
    }
    r.json().await.map_err(|e| format!("{url}: {e}"))
}

pub async fn legs(c: &crate::http::Client, base: &str, id: &str) -> Result<Extents, String> {
    let mut e = Extents::default();
    let mut start = 0u64;
    loop {
        let v = get_json(c, &format!("{base}/api/v1/volumes/{id}/legs?start={start}&limit=65536")).await?;
        match take_legs_page(&v, &mut e) {
            Some(n) if n > start => start = n,
            _ => break,
        }
    }
    if e.extent_bytes == 0 {
        return Err(format!("{base}: volume {id}'s legs name no extent size"));
    }
    Ok(e)
}

/// Every volume here by (namespace, name): (id, sealed, size). Read once a
/// pass, not once a volume (forge holds 2,466).
pub(crate) async fn local_index(state: &AppState) -> HashMap<(String, String), (VolumeId, bool, u64)> {
    let vm = state.volume_manager.lock().await;
    let mut out = HashMap::new();
    for id in vm.volume_ids() {
        if let Some(h) = vm.get_volume_handle(&id) {
            out.insert((vm.namespace(&id).to_string(), h.name().await), (id, h.is_sealed(), h.capacity_bytes()));
        }
    }
    out
}

/// A volume here as it is now: (id, sealed, size) (#813).
async fn here_now(state: &AppState, id: VolumeId) -> Option<(VolumeId, bool, u64)> {
    let vm = state.volume_manager.lock().await;
    let h = vm.get_volume_handle(&id)?;
    Some((id, h.is_sealed(), h.capacity_bytes()))
}

/// A size here that is the peer's (#813): the same, or the peer's rounded
/// up to a whole extent, as a volume made of that size is.
pub fn same_size(here: u64, peer: u64) -> bool {
    let x = crate::volume::DEFAULT_EXTENT_SIZE;
    here == peer || (peer % x != 0 && here == peer.div_ceil(x) * x)
}

/// A bandwidth limit, MiB/s (0: none), kept over a run.
pub struct Pace {
    start: std::time::Instant,
    /// Bytes moved, by every copy of the pass (#810: several at once).
    bytes: std::sync::atomic::AtomicU64,
    limit: u64,
}

impl Pace {
    pub fn new(limit_mibps: u64) -> Self {
        Pace { start: std::time::Instant::now(), bytes: 0.into(), limit: limit_mibps }
    }

    async fn took(&self, n: u64) {
        let bytes = self.bytes.fetch_add(n, std::sync::atomic::Ordering::Relaxed) + n;
        if self.limit == 0 {
            return;
        }
        let want = bytes as f64 / (self.limit as f64 * 1048576.0);
        let el = self.start.elapsed().as_secs_f64();
        if want > el {
            tokio::time::sleep(std::time::Duration::from_secs_f64(want - el)).await;
        }
    }
}

/// What a copy says as it goes: its plan (bytes to read, extents copied,
/// shared with the parent, zeroed), the volume once made, bytes as they land.
pub struct Hooks<'a> {
    pub planned: &'a (dyn Fn(u64, u64, u64, u64) + Sync),
    pub made: &'a (dyn Fn(VolumeId) + Sync),
    pub moved: &'a (dyn Fn(u64) + Sync),
    /// The step the copy enters (#776): what a pass's minute line and its
    /// status name while one copy takes long.
    pub step: &'a (dyn Fn(&'static str) + Sync),
}

/// What one copy did.
#[derive(Debug, Clone)]
pub struct Copied {
    pub id: VolumeId,
    /// The bytes read from the peer and written here.
    pub bytes: u64,
    /// The peer volume's extents (kept for its clones' plans).
    pub extents: Extents,
    /// Extents copied, and extents its parent maps and it does not (zeroed).
    pub copied: u64,
    pub zeroed: u64,
    /// Extents it shares with its parent's copy here, moved by nothing.
    pub shared: u64,
    /// The copy's content as read back here, and whether it is the peer's.
    pub sha: Sha,
    /// Where its time went (#776).
    pub times: Times,
}

/// Where one copy's time went, in seconds (#776): what forge1's 13-day copy
/// could not say. `read` and `write` are wall time spent waiting on the peer's
/// next range and on writing it here; reads run ahead of the writes, so the
/// two add up to the copy's wall time, not more.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct Times {
    /// The peer's extent list (`GET …/legs`).
    pub legs: f64,
    /// The volume made here (and its record written, no lock held).
    pub create: f64,
    /// Connected and attached over NVMe/TCP (an export on the peer).
    pub attach: f64,
    pub read: f64,
    pub write: f64,
    /// Zeroed extents, the flush and the namespace's settle.
    pub flush: f64,
    /// Read back here for its sha256 (#656).
    pub readback: f64,
    /// Sealed (its slots checked, its record written).
    pub seal: f64,
    /// The peer's export let go.
    pub release: f64,
}

impl Times {
    pub fn total(&self) -> f64 {
        self.legs + self.create + self.attach + self.read + self.write + self.flush + self.readback + self.seal + self.release
    }

    /// Each step, named: the per-volume line, the pass's sums and `/metrics`.
    pub fn steps(&self) -> [(&'static str, f64); 9] {
        [
            ("legs", self.legs),
            ("create", self.create),
            ("attach", self.attach),
            ("read", self.read),
            ("write", self.write),
            ("flush", self.flush),
            ("readback", self.readback),
            ("seal", self.seal),
            ("release", self.release),
        ]
    }

    fn add(&mut self, o: &Times) {
        self.legs += o.legs;
        self.create += o.create;
        self.attach += o.attach;
        self.read += o.read;
        self.write += o.write;
        self.flush += o.flush;
        self.readback += o.readback;
        self.seal += o.seal;
        self.release += o.release;
    }

    /// `create 0.1s, attach 0.4s, …`, the steps that took time.
    pub fn line(&self) -> String {
        self.steps().iter().filter(|(_, t)| *t >= 0.05).map(|(n, t)| format!("{n} {t:.1}s")).collect::<Vec<_>>().join(", ")
    }
}

/// Ranges read ahead of the one being written (#776). The copy read a range,
/// wrote it, then read the next: each range paid the network's round trip
/// and the write in turn.
const READ_AHEAD: usize = 4;

/// How long one range's read may take before the copy is failed (#776):
/// an 8 MiB range at 1 MB/s takes 8 s.
const READ_DEADLINE: std::time::Duration = std::time::Duration::from_secs(60);

/// The words of a read that did not answer (#776).
pub const READ_HUNG: &str = "the read did not answer";

/// Ranges written here at once by a copy (#776): with [`READ_AHEAD`],
/// 8 × 8 MiB in memory at most.
const WRITE_AHEAD: usize = 4;

/// The copy's sha256 (`sb-seal-1`) read back here, beside the peer's (#656;
/// owner, 2026-11-18: "each has a sha, we can verify by sha"). `verified`
/// when the copy was checked: against the source's digest when the peer
/// gave one, or (#815) against the bytes as they were read from the source
/// when it gave none (forge's 24.2.2), read back here and hashed. A copy
/// that differs is deleted, never kept; there is no copy "not verified".
#[derive(Debug, Clone, Default)]
pub struct Sha {
    pub here: String,
    pub peer: Option<String>,
    pub verified: bool,
    /// What it was verified against (#815): [`AGAINST_SOURCE`] or
    /// [`AGAINST_STREAM`].
    pub against: Option<&'static str>,
}

/// Verified against the peer's seal digest (#656).
pub const AGAINST_SOURCE: &str = "source";
/// Verified against the bytes as read from the source, the copy read back
/// (#815): a source that gives no digest.
pub const AGAINST_STREAM: &str = "stream";

/// The words of a copy whose read-back bytes are not the ones read from the
/// source (#815): it is deleted and copied again, [`VERIFY_TRIES`] times in
/// all.
pub const STREAM_DIFFERS: &str = "the copy read back is not what was read from the source";

/// Tries of one copy whose read-back differs from the bytes read (#815).
pub const VERIFY_TRIES: u32 = 3;

impl Sha {
    /// The words of the step's result (#815): `verified against the source`
    /// or `verified against the stream`.
    pub fn words(&self) -> String {
        match (self.verified, self.against) {
            (true, Some(a)) => format!("verified against the {a}"),
            _ => "failed".into(),
        }
    }
}

/// The sha256 of volume `id` here when it is not the peer volume's: both
/// digests known and different (#656). Unknown on either side says nothing.
pub async fn sha_differs(state: &AppState, id: VolumeId, v: &PeerVol) -> Option<String> {
    let peer = v.seal_sha256.as_deref()?;
    let here = state.volume_manager.lock().await.seal_digest(&id)?.hex();
    (here != peer).then_some(here)
}

/// Copy one sealed peer volume here, through NVMe/TCP (#656): the peer
/// serves it read-only to this node's host NQN (#328's attach), the engine's
/// initiator reads only the extents the plan names, and the peer's namespace
/// is let go of when it ends, however it ends. A copy that did not finish is
/// deleted, never left half made.
pub async fn copy_one(
    state: &Arc<AppState>,
    c: &crate::http::Client,
    base: &str,
    v: &PeerVol,
    parent_here: Option<(VolumeId, Extents)>,
    donors: &std::sync::RwLock<Donors>,
    pace: &Pace,
    hooks: &Hooks<'_>,
) -> Result<Copied, String> {
    let peer_id: uuid::Uuid = v.id.parse().map_err(|_| format!("{base} names volume {:?}, not a uuid", v.id))?;
    let mut times = Times::default();
    let t = std::time::Instant::now();
    (hooks.step)("legs");
    let mine = legs(c, base, &v.id).await?;
    times.legs = t.elapsed().as_secs_f64();
    let (copy, zero) = plan(&mine, parent_here.as_ref().map(|p| &p.1));
    // The members' extents here, shared rather than read (#812).
    let (copy, lent) = donors.read().unwrap_or_else(|e| e.into_inner()).lend(&mine, copy, parent_here.as_ref().map(|p| p.0));
    let (copy, lent) = lendable(state, copy, lent).await;
    if v.shared > 0 && v.allocated == 0 && !copy.is_empty() {
        tracing::info!(
            "copy of {}/{}: {} of its {} extent(s) are held on the peer by volumes that are not here (or by its parent there): read, not shared ({} shared from members here) (#812)",
            v.namespace,
            v.name,
            copy.len(),
            mine.at.len(),
            lent.len()
        );
    }
    let shared = (mine.at.len() as u64).saturating_sub(copy.len() as u64);
    let to_read: u64 = ranges(&copy, mine.extent_bytes, v.size, MAX_RANGE).iter().map(|(a, b)| b - a).sum();
    (hooks.planned)(to_read, copy.len() as u64, shared, zero.len() as u64);
    // Connected before anything is made here: a peer that will not serve it
    // leaves nothing behind.
    let t = std::time::Instant::now();
    (hooks.step)("attach");
    let (src, att) = if copy.is_empty() {
        (None, None)
    } else {
        let (d, a) = crate::mgmt::peers::connect_to(state, base, peer_id, true)
            .await
            .map_err(|e| format!("attaching it over NVMe/TCP: {}", e.message))?;
        (Some(d), Some(a))
    };
    times.attach = t.elapsed().as_secs_f64();
    let target = att.as_ref().map(|a| a.uri.clone()).unwrap_or_else(|| base.to_string());
    // A copy whose read-back is not the bytes read is deleted and made
    // again from the same attach (#815).
    let mut tries = 0;
    let r = loop {
        tries += 1;
        let r = copy_into(state, v, parent_here.as_ref().map(|p| p.0), src.as_deref(), &target, &mine, &copy, &zero, &lent, pace, hooks, &mut times).await;
        match r {
            Err(e) if e.contains(STREAM_DIFFERS) && tries < VERIFY_TRIES => {
                tracing::warn!("copy of {}/{}: {e}; try {} of {VERIFY_TRIES} (#815)", v.namespace, v.name, tries + 1);
            }
            r => break r,
        }
    };
    drop(src);
    let t = std::time::Instant::now();
    (hooks.step)("release");
    if let Some(a) = att {
        crate::mgmt::peers::release(state, &a.peer, a.volume, &a.host_nqn, &a.holder).await;
    }
    times.release = t.elapsed().as_secs_f64();
    let (id, bytes, sha) = r?;
    Ok(Copied { id, bytes, extents: mine, copied: copy.len() as u64, zeroed: zero.len() as u64, shared, sha, times })
}

/// Of the extents lent, the ones whose donor here maps them (#812); the
/// rest go back to be copied.
async fn lendable(state: &AppState, mut copy: Vec<u64>, lent: Vec<(VolumeId, u64, u64)>) -> (Vec<u64>, Vec<(VolumeId, u64, u64)>) {
    if lent.is_empty() {
        return (copy, lent);
    }
    let gem = state.volume_manager.lock().await.gem().clone();
    let _pin = gem.read().await.pin();
    let mut ok = Vec::with_capacity(lent.len());
    let mut resident: HashSet<VolumeId> = HashSet::new();
    for (local, at, to) in lent {
        if !resident.contains(&local) {
            if crate::volume::gem::ensure_resident(&gem, local).await.is_err() {
                copy.push(to);
                continue;
            }
            resident.insert(local);
        }
        let mapped = gem.read().await.lookup(local, at).is_some();
        if mapped {
            ok.push((local, at, to));
        } else {
            copy.push(to);
        }
    }
    copy.sort_unstable();
    (copy, ok)
}

/// Share the extents lent into `id`, one member at a time (#812).
async fn share_lent(state: &AppState, id: VolumeId, lent: &[(VolumeId, u64, u64)]) -> Result<(), String> {
    let mut by: HashMap<VolumeId, Vec<(u64, u64)>> = HashMap::new();
    for &(local, at, to) in lent {
        by.entry(local).or_default().push((at, to));
    }
    let (gem, registry) = {
        let vm = state.volume_manager.lock().await;
        (vm.gem().clone(), vm.registry().clone())
    };
    let _pin = gem.read().await.pin();
    for (local, pairs) in by {
        crate::volume::gem::ensure_resident(&gem, local).await.map_err(|e| format!("{}: {e}", local.0))?;
        crate::volume::gem::ensure_resident(&gem, id).await.map_err(|e| format!("{}: {e}", id.0))?;
        loop {
            let pre = crate::volume::VolumeManager::preread_with(&gem, &registry, local).await
                .map_err(|e| format!("{}: {e}", local.0))?;
            let attempt = {
                let mut g = gem.write().await;
                let mut r = registry.write().await;
                crate::volume::compose::share_some_prepared(id, local, &pairs, &mut g, &mut r, &pre)
                    .map_err(|e| format!("{}: {e}", local.0))?
            };
            match attempt {
                crate::volume::compose::PreparedShare::Applied => break,
                crate::volume::compose::PreparedShare::Stale => continue,
                crate::volume::compose::PreparedShare::Invalid =>
                    return Err(format!("{} no longer maps the extents it lent, or has parity", local.0)),
            }
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn copy_into(
    state: &Arc<AppState>,
    v: &PeerVol,
    parent_here: Option<VolumeId>,
    src: Option<&dyn BlockDevice>,
    target: &str,
    mine: &Extents,
    copy: &[u64],
    zero: &[u64],
    lent: &[(VolumeId, u64, u64)],
    pace: &Pace,
    hooks: &Hooks<'_>,
    times: &mut Times,
) -> Result<(VolumeId, u64, Sha), String> {
    use futures::stream::StreamExt;
    let t = std::time::Instant::now();
    (hooks.step)("create");
    // Made under the manager's lock, its record written with none held
    // (#776): forge1's lock was held 1-2 s a volume here, 53 s once.
    let id = {
        let mut vm = state.volume_manager.lock().await;
        match parent_here {
            Some(p) => {
                let id = vm.create_snapshot_deferred(p, &v.name).await.map_err(|e| format!("a clone of its parent here: {e}"))?;
                if let Some(h) = vm.get_volume_handle(&id) {
                    if v.size > h.capacity_bytes() {
                        vm.resize_volume(id, v.size).await.map_err(|e| format!("grown to {}: {e}", v.size))?;
                    }
                }
                id
            }
            None => {
                let role = v.role.as_deref().and_then(crate::drive::slab::SlabRole::parse);
                let made = vm.create_volume_with_deferred(&v.name, v.size, crate::volume::CreateOptions::default().in_role_opt(role)).await;
                let id = match made {
                    Ok(id) => id,
                    // No slab of that role here: wherever the node has room.
                    Err(_) if role.is_some() => vm
                        .create_volume_with_deferred(&v.name, v.size, crate::volume::CreateOptions::default())
                        .await
                        .map_err(|e| e.to_string())?,
                    Err(e) => return Err(e.to_string()),
                };
                // The peer may record 4096 for a disk laid at 512 (#890).
                let lba = crate::volume::Lba::authored(v.lba, v.fs.as_ref());
                if lba != 4096 {
                    // On the handle: `set_lba` would persist under the lock.
                    if let Some(h) = vm.get_volume_handle(&id) {
                        let _ = h.set_lba(lba);
                    }
                }
                id
            }
        }
    };
    (hooks.made)(id);
    // A copy that did not finish is not left half made.
    let fail = |e: String| async move {
        let _ = state.volume_manager.lock().await.delete_volume(id).await;
        Err::<(VolumeId, u64, Sha), String>(e)
    };
    if let Err(e) = crate::volume::VolumeManager::persist_detached_checked(&state.volume_manager).await {
        return fail(format!("its record: {e}")).await;
    }
    // The members' extents (#812): shared from their copies here, per member.
    if !lent.is_empty() {
        (hooks.step)("compose");
        if let Err(e) = share_lent(state, id, lent).await {
            return fail(format!("sharing its members' extents here: {e}")).await;
        }
    }
    times.create = t.elapsed().as_secs_f64();
    let dev = match state.volume_manager.lock().await.get_volume(&id) {
        Some(d) => d,
        None => return fail("the new volume is gone".into()).await,
    };
    let mut bytes = 0u64;
    // The copy's digest from the bytes as they are written (#810), when the
    // copy writes every byte its volume holds: no parent here, a size of
    // whole chunks (the read-back digest ends on the volume's capacity).
    // Then nothing is read back before the seal: the digest is checked
    // against the peer's now and against the drives by the digester after.
    let mut stream = (parent_here.is_none() && lent.is_empty() && v.size % crate::volume::digest::CHUNK == 0).then(crate::volume::digest::Stream::new);
    // A source that gives no digest (#815: forge's 24.2.2): the ranges read
    // hashed as read, to be read back from the copy and compared, so a copy
    // is never sealed unchecked. With the whole-volume stream above this is
    // the check of a stream that could not be taken in order.
    let mut as_read = v.seal_sha256.is_none().then(crate::volume::digest::Ranges::new);
    (hooks.step)("copy");
    let rs = ranges(copy, mine.extent_bytes, v.size, MAX_RANGE);
    if !rs.is_empty() && src.is_none() {
        return fail("nothing to read it from".into()).await;
    }
    if let Some(src) = src {
        // Up to READ_AHEAD ranges in flight from the peer while the one
        // before is written here, in order (#776).
        let mut reads = futures::stream::iter(rs)
            .map(|(a, b)| async move {
                let mut buf = vec![0u8; (b - a) as usize];
                // A deadline on each range (#776): forge1's mirror waited
                // forever on the first range of a shared-only golden from
                // forge's 24.2.2 target, with no condition and no error.
                let r = match tokio::time::timeout(READ_DEADLINE, src.read(a, &mut buf)).await {
                    Ok(r) => r.map_err(|e| e.to_string()),
                    Err(_) => Err(format!("{READ_HUNG}: no answer in {}s", READ_DEADLINE.as_secs())),
                };
                (a, b, buf, r)
            })
            .buffered(READ_AHEAD);
        // Up to WRITE_AHEAD ranges written here at once (#776): forge1's
        // copies spent 70% of their time writing one 8 MiB range at a time
        // onto four HDDs (241 ms a write). `write` counts the time spent
        // waiting on them, so read and write still add up to the wall time.
        let mut writes = futures::stream::FuturesUnordered::new();
        let mut failed: Option<String> = None;
        loop {
            let t = std::time::Instant::now();
            let Some((a, b, buf, r)) = reads.next().await else { break };
            times.read += t.elapsed().as_secs_f64();
            match r {
                Ok(n) if n as u64 == b - a => {}
                Ok(n) => {
                    failed = Some(format!("reading bytes {a}-{} over NVMe/TCP: {n} came", b - 1));
                    break;
                }
                Err(e) => {
                    let x = mine.extent_bytes.max(1);
                    failed = Some(format!(
                        "reading bytes {a}-{} (extents {}-{}) over NVMe/TCP from {target}: {e}",
                        b - 1,
                        a / x,
                        (b - 1) / x
                    ));
                    break;
                }
            }
            if let Some(st) = stream.as_mut() {
                st.take(a, &buf);
            }
            if let Some(h) = as_read.as_mut() {
                h.take(a, &buf);
            }
            let dev = dev.clone();
            writes.push(async move {
                let r = dev.write(a, &buf).await;
                (a, buf.len() as u64, r)
            });
            let t = std::time::Instant::now();
            while writes.len() >= WRITE_AHEAD {
                let Some((a, n, r)) = writes.next().await else { break };
                if let Err(e) = r {
                    failed.get_or_insert(format!("writing {n} bytes at {a}: {e}"));
                }
                bytes += n;
                (hooks.moved)(n);
                pace.took(n).await;
            }
            times.write += t.elapsed().as_secs_f64();
            if failed.is_some() {
                break;
            }
        }
        // Every write in flight ends before anything else, a failure's
        // delete included.
        let t = std::time::Instant::now();
        while let Some((a, n, r)) = writes.next().await {
            if let Err(e) = r {
                failed.get_or_insert(format!("writing {n} bytes at {a}: {e}"));
            }
            bytes += n;
            (hooks.moved)(n);
        }
        times.write += t.elapsed().as_secs_f64();
        drop(reads);
        if let Some(e) = failed {
            return fail(e).await;
        }
    }
    let t = std::time::Instant::now();
    (hooks.step)("flush");
    for (a, b) in ranges(zero, mine.extent_bytes, v.size, MAX_RANGE) {
        if let Err(e) = dev.write_zeroes(a, b - a).await {
            return fail(format!("zeroing {} bytes at {a}: {e}", b - a)).await;
        }
    }
    if let Err(e) = dev.flush().await {
        return fail(format!("flush: {e}")).await;
    }
    if let Err(r) = crate::mgmt::namespaces::settle(state, id, Some(&v.namespace)).await {
        // `settle` has deleted it already.
        return Err(format!("namespace {}: {}", v.namespace, r.message));
    }
    times.flush = t.elapsed().as_secs_f64();
    // Read back and hashed before the seal (#656): only the peer's sha is
    // the peer's volume. Wherever the extents landed, `sb-seal-1` hashes the
    // content, so the two compare. Read now, never as background work that
    // waits on the API (#776: 74–98% of forge1's pass).
    let streamed = stream.and_then(crate::volume::digest::Stream::finish);
    let source = v.seal_sha256.clone();
    let (here, against) = match (streamed, source.as_deref()) {
        // Of the bytes written (#810), checked against the source's now:
        // `unchecked` until the digester has read them from the drives.
        (Some(sha), Some(_)) => (crate::volume::metadata::SealDigest::new(sha), AGAINST_SOURCE),
        (streamed, source) => {
            let t = std::time::Instant::now();
            (hooks.step)("readback");
            let read = match crate::volume::digest::compute(&state.volume_manager, id, crate::volume::digest::Pace::Now).await {
                Ok(r) => r,
                Err(e) => return fail(format!("reading the copy back for its sha256: {e}")).await,
            };
            let mut against = AGAINST_SOURCE;
            if source.is_none() {
                // No digest at the source (#815): the copy read back is
                // checked against the bytes as they were read from it,
                // the whole volume's sha256 when the stream was taken,
                // else the ranges read, read again from the copy.
                against = AGAINST_STREAM;
                let back = crate::volume::metadata::SealDigest::new(read.sha256).hex();
                match streamed {
                    Some(sha) => {
                        let as_read = crate::volume::metadata::SealDigest::new(sha).hex();
                        if as_read != back {
                            times.readback = t.elapsed().as_secs_f64();
                            return fail(format!("{STREAM_DIFFERS}: sha256 {as_read} as read, {back} read back; the copy was deleted")).await;
                        }
                    }
                    None => {
                        let want = as_read.take().map(crate::volume::digest::Ranges::finish).unwrap_or_default();
                        let mut again = crate::volume::digest::Ranges::new();
                        for (a, b) in ranges(copy, mine.extent_bytes, v.size, MAX_RANGE) {
                            let mut buf = vec![0u8; (b - a) as usize];
                            match dev.read(a, &mut buf).await {
                                Ok(n) if n as u64 == b - a => again.take(a, &buf),
                                Ok(n) => return fail(format!("reading the copy back at {a}: {n} of {} bytes came", b - a)).await,
                                Err(e) => return fail(format!("reading the copy back at {a}: {e}")).await,
                            }
                        }
                        let (want, got) = (crate::volume::metadata::SealDigest::new(want).hex(), crate::volume::metadata::SealDigest::new(again.finish()).hex());
                        if want != got {
                            times.readback = t.elapsed().as_secs_f64();
                            return fail(format!(
                                "{STREAM_DIFFERS}: sha256 {want} of the {} range(s) as read, {got} read back; the copy was deleted",
                                ranges(copy, mine.extent_bytes, v.size, MAX_RANGE).len()
                            ))
                            .await;
                        }
                    }
                }
            }
            times.readback = t.elapsed().as_secs_f64();
            let d = crate::volume::metadata::SealDigest {
                verdict: crate::volume::metadata::Verdict::Intact,
                checked_at: now(),
                ..crate::volume::metadata::SealDigest::new(read.sha256)
            };
            (d, against)
        }
    };
    let verified = match source.as_deref() {
        Some(p) => p == here.hex(),
        None => true,
    };
    let sha = Sha { here: here.hex(), peer: source, verified, against: verified.then_some(against) };
    if let Some(p) = sha.peer.as_deref() {
        if !sha.verified {
            return fail(format!(
                "its sha256 here is {} and on the peer {p}: the copy is not the peer's volume, and was deleted",
                sha.here
            ))
            .await;
        }
    }
    let t = std::time::Instant::now();
    (hooks.step)("seal");
    // The golden's slots checked with no lock held (#418), as the API's
    // seal does: under the lock it was part of forge1's 1-2 s holds (#776).
    if v.sealed {
        if let Err(why) = crate::volume::VolumeManager::check_golden_slots_unlocked(&state.volume_manager, id).await {
            return fail(format!("seal: {why}")).await;
        }
    }
    {
        let mut vm = state.volume_manager.lock().await;
        if v.owner.is_some() {
            let _ = vm.set_owner(id, v.owner.clone()).await;
        }
        if v.kind == "blank" {
            vm.mark_template(id);
        }
        if v.sealed {
            // The digest it was read back with, checked now, or the one of
            // the bytes written, which the digester reads back later (#810).
            vm.set_seal_digest(id, Some(here));
        }
    }
    if v.sealed {
        if let Err(e) = crate::volume::VolumeManager::seal_volume_checked_detached(&state.volume_manager, id, v.fs.clone()).await {
            return fail(format!("seal: {e}")).await;
        }
    } else {
        crate::volume::VolumeManager::persist_detached(&state.volume_manager).await;
    }
    times.seal = t.elapsed().as_secs_f64();
    Ok((id, bytes, sha))
}

/// How often a pass says where it stands (#776), seconds.
const PROGRESS_EVERY: u64 = 60;

/// Where a pass is (#776): each copy in flight with its step and since
/// when (#810: several at once), and what the copies so far took.
#[derive(Default)]
struct Live {
    now: BTreeMap<String, (&'static str, std::time::Instant)>,
    sums: Times,
    copied: u64,
}

impl Live {
    fn enter(&mut self, item: &str, step: &'static str) {
        self.now.insert(item.to_string(), (step, std::time::Instant::now()));
    }

    fn leave(&mut self, item: &str) {
        self.now.remove(item);
    }
}

/// A task stopped when its owner is dropped, however the owner ends.
struct AbortOnDrop(tokio::task::JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// A pass's minute line (#776): items done of all, volumes an hour, MB/s,
/// the hours left, the item now and how long it has been in its step, and
/// which steps the copies' time went to.
fn progress_line(state: &AppState, name: &str, started: std::time::Instant, done_bytes: u64, live: &Mutex<Live>) -> String {
    let (done, failed, total) =
        with(state, |m| m.get(name).map(|r| (r.status.items.done, r.status.items.failed, r.status.items.total)).unwrap_or_default());
    let el = started.elapsed().as_secs_f64().max(0.001);
    let l = live.lock().unwrap_or_else(|e| e.into_inner());
    progress_words(name, done, failed, total, el, done_bytes, &l)
}

fn progress_words(name: &str, done: u64, failed: u64, total: u64, el: f64, done_bytes: u64, l: &Live) -> String {
    let per_hour = (done + failed) as f64 / el * 3600.0;
    let left = total.saturating_sub(done + failed);
    let eta = if per_hour > 0.0 { format!("about {:.1} h left by volumes", left as f64 / per_hour) } else { "no volume finished yet".into() };
    // The copy longest in its step, and how many others are in flight.
    let now = match l.now.iter().min_by_key(|(_, (_, t))| *t) {
        Some((item, (step, t))) => {
            let more = l.now.len() - 1;
            let more = if more > 0 { format!(" (+{more} more in flight)") } else { String::new() };
            format!("; now {item}: {step} for {:.0}s{more}", t.elapsed().as_secs_f64())
        }
        None => String::new(),
    };
    let mut by: Vec<(&str, f64)> = l.sums.steps().to_vec();
    by.sort_by(|a, b| b.1.total_cmp(&a.1));
    let all = l.sums.total();
    let went = if all > 0.0 {
        format!("; their time: {}", by.iter().take(4).map(|(n, t)| format!("{n} {:.0}%", t / all * 100.0)).collect::<Vec<_>>().join(", "))
    } else {
        String::new()
    };
    format!(
        "replication {name}: {} of {total} ({failed} failed) in {:.0} min: {per_hour:.0} volume(s)/h, {:.1} MB/s, {eta}; {} copied{went}{now} (#776)",
        done + failed,
        el / 60.0,
        done_bytes as f64 / el / 1e6,
        l.copied,
    )
}

/// What every copy of a pass shares (#810: several run at once).
struct Cx<'a> {
    state: &'a Arc<AppState>,
    name: &'a str,
    generation: u64,
    spec: &'a Spec,
    c: &'a crate::http::Client,
    base: &'a str,
    pace: &'a Pace,
    done_bytes: &'a std::sync::atomic::AtomicU64,
    live: &'a Mutex<Live>,
    started: std::time::Instant,
    /// Each peer volume's extents, kept for its clones.
    extents: Mutex<HashMap<String, Extents>>,
    /// Every volume here by (namespace, name): (id, sealed, size).
    index: Mutex<HashMap<(String, String), (VolumeId, bool, u64)>>,
    /// The extents of the volumes here by their slots on the peer (#812).
    donors: std::sync::RwLock<Donors>,
    /// Whether `donors` holds the volumes a past pass copied: read once,
    /// at the first volume with shared extents.
    donors_read: tokio::sync::Mutex<bool>,
    /// The chosen volumes: the ones whose copies here may be donors.
    owners: HashSet<String>,
}

impl Cx<'_> {
    /// The donors from past passes, read once (#812).
    async fn read_donors(&self) {
        let mut read = self.donors_read.lock().await;
        if *read {
            return;
        }
        *read = true;
        let map = with(self.state, |m| m.get(self.name).map(|r| r.map.clone())).unwrap_or_default();
        let pairs: Vec<(VolumeId, String)> = map
            .into_iter()
            .filter(|(peer, _)| self.owners.contains(peer))
            .filter_map(|(peer, local)| local.parse().ok().map(|l| (VolumeId(l), peer)))
            .collect();
        let n = pairs.len();
        let t = std::time::Instant::now();
        let d = donors_from(self.c, self.base, pairs).await;
        tracing::info!(
            "replication {}: the extents of {n} volume(s) here read from the peer in {:.1}s, {} slot(s): a composed volume's members are shared from them, not copied (#812)",
            self.name,
            t.elapsed().as_secs_f64(),
            d.len()
        );
        let mut w = self.donors.write().unwrap_or_else(|e| e.into_inner());
        for (k, v) in d.by_slot {
            w.by_slot.entry(k).or_insert(v);
        }
        if w.extent_bytes == 0 {
            w.extent_bytes = d.extent_bytes;
        }
    }
}

/// Copies a pass runs at once (#810): each copy's fixed steps (legs,
/// create, attach, seal, release) took 0.5-1.5 s, one after another, on
/// 50 MB goldens.
const COPIES: usize = 4;

/// One item of a pass: checked, copied when it is not here, its outcome
/// counted and the record kept.
async fn pass_item(cx: &Cx<'_>, v: &PeerVol) {
    let (state, name, generation, spec, done_bytes, live, started) = (cx.state, cx.name, cx.generation, cx.spec, cx.done_bytes, cx.live, cx.started);
    let (c, base, pace) = (cx.c, cx.base, cx.pace);
    let reference = format!("{}/{}", v.namespace, v.name);
    let step = |st: &'static str| {
        live.lock().unwrap_or_else(|e| e.into_inner()).enter(&reference, st);
        set_status(state, name, generation, |s, _| {
            s.current = Some(reference.clone());
            s.step = Some(st.to_string());
            s.step_since = Some(now());
        });
    };
    let here = with(state, |m| m.get(name).and_then(|r| r.map.get(&v.id).cloned()));
    let here_ok = match &here {
        Some(l) => {
            let id = l.parse().ok().map(VolumeId);
            match id {
                // A copy found broken (#665) is set aside: copied again.
                Some(id) => state.volume_manager.lock().await.get_volume_handle(&id).is_some() && !crate::fs::template::is_broken_golden(&id),
                None => false,
            }
        }
        None => false,
    };
    let mut outcome: Result<(), String> = Ok(());
    if !here_ok {
        set_status(state, name, generation, |s, _| s.current = Some(reference.clone()));
        step("check");
        let found = cx.index.lock().unwrap_or_else(|e| e.into_inner()).get(&(v.namespace.clone(), v.name.clone())).copied();
        // As it is now, not as the pass's index read it at its start (#813):
        // a pull by name may have sealed it since.
        let found = match found {
            Some((id, _, _)) => here_now(state, id).await,
            None => None,
        };
        let differs = match found {
            Some((id, true, size)) if same_size(size, v.size) => sha_differs(state, id, v).await,
            _ => None,
        };
        match found {
            Some((id, true, size)) if same_size(size, v.size) && differs.is_some() => {
                let here = differs.unwrap_or_default();
                outcome = Err(format!(
                    "a volume of this name is here ({}) with sha256 {here}, the peer's is {}: not the same, not overwritten",
                    id.0,
                    v.seal_sha256.as_deref().unwrap_or_default()
                ));
            }
            Some((id, true, size)) if same_size(size, v.size) => {
                // Held (#813): the same name, sealed, of its size, and its
                // seal digest the peer's when the peer gives one.
                tracing::info!("replication {name}: {reference}: here already as {} (sealed, same size{}): held (#813)", id.0, if v.seal_sha256.is_some() { ", same sha256" } else { "" });
                cx.index.lock().unwrap_or_else(|e| e.into_inner()).insert((v.namespace.clone(), v.name.clone()), (id, true, size));
                set_status(state, name, generation, |_, m| {
                    m.insert(v.id.clone(), id.0.to_string());
                });
            }
            // Being pulled here now (#813): the next pass holds it.
            Some((id, false, _)) if crate::mgmt::pull::copying(state, id) => {
                tracing::info!("replication {name}: {reference}: a pull is copying it here now ({}): held by the next pass (#813)", id.0);
            }
            Some((id, sealed, size)) => {
                let why = match (sealed, same_size(size, v.size)) {
                    (false, _) => "it is not sealed here".to_string(),
                    (true, _) => format!("it is {} here and {} on the peer", size, v.size),
                };
                outcome = Err(format!("a different volume of this name is here ({}): {why}: not overwritten", id.0))
            }
            None if !v.sealed && spec.writable.is_none() => {
                outcome = Err("takes writes on the peer: copied only with `spec.writable: snapshot` (a snapshot taken on the peer, #660), or moved by the live mirror (#295)".into())
            }
            None => {
                // Its parent here, when the parent was replicated.
                let parent_here = match &v.parent {
                    Some(p) => {
                        let local = with(state, |m| m.get(name).and_then(|r| r.map.get(p).cloned())).and_then(|l| l.parse().ok()).map(VolumeId);
                        match local {
                            Some(l) => {
                                let cached = cx.extents.lock().unwrap_or_else(|e| e.into_inner()).get(p).cloned();
                                let ex = match cached {
                                    Some(e) => Some(e),
                                    None => legs(c, base, p).await.ok(),
                                };
                                ex.map(|e| (l, e))
                            }
                            None => None,
                        }
                    }
                    None => None,
                };
                let moved = |n: u64| {
                    done_bytes.fetch_add(n, std::sync::atomic::Ordering::Relaxed);
                    metrics::counter!("storm_replication_bytes_total", "replication" => name.to_string()).increment(n);
                };
                let (planned, made) = (|_: u64, _: u64, _: u64, _: u64| {}, |_: VolumeId| {});
                let hooks = Hooks { planned: &planned, made: &made, moved: &moved, step: &step };
                if v.shared > 0 {
                    cx.read_donors().await;
                }
                let copied = if v.sealed {
                    copy_one(state, c, base, v, parent_here, &cx.donors, pace, &hooks).await
                } else {
                    copy_writable(state, c, base, v, pace, &hooks).await
                };
                match copied {
                    Ok(Copied { id, extents: mine, bytes, times, sha, .. }) => {
                        // Each copy's time by step (#776), and its check (#815).
                        let total = times.total().max(0.001);
                        tracing::info!(
                            "replication {name}: {reference}: {} in {total:.1}s ({:.1} MB/s): {}; sha256 {} {} (#776, #815)",
                            crate::mgmt::config::human_size(bytes),
                            bytes as f64 / total / 1e6,
                            times.line(),
                            sha.here,
                            sha.words()
                        );
                        for (step, t) in times.steps() {
                            metrics::histogram!("storm_replication_step_seconds", "replication" => name.to_string(), "step" => step).record(t);
                        }
                        {
                            let mut l = live.lock().unwrap_or_else(|e| e.into_inner());
                            l.sums.add(&times);
                            l.copied += 1;
                        }
                        cx.donors.write().unwrap_or_else(|e| e.into_inner()).add(id, &mine);
                        cx.extents.lock().unwrap_or_else(|e| e.into_inner()).insert(v.id.clone(), mine);
                        cx.index.lock().unwrap_or_else(|e| e.into_inner()).insert((v.namespace.clone(), v.name.clone()), (id, v.sealed, v.size));
                        set_status(state, name, generation, |_, m| {
                            m.insert(v.id.clone(), id.0.to_string());
                        });
                    }
                    Err(e) => outcome = Err(e),
                }
            }
        }
    }
    let db = done_bytes.load(std::sync::atomic::Ordering::Relaxed);
    let el = started.elapsed().as_secs_f64().max(0.001);
    let result = if outcome.is_ok() { "done" } else { "failed" };
    metrics::counter!("storm_replication_items_total", "replication" => name.to_string(), "result" => result).increment(1);
    set_status(state, name, generation, |s, _| {
        match &outcome {
            Ok(()) => s.items.done += 1,
            Err(e) => {
                s.items.failed += 1;
                s.errors.push(ItemError { reference: reference.clone(), reason: e.clone() });
            }
        }
        s.bytes.done = db;
        s.rate_mi_bps = db as f64 / el / 1048576.0;
        let left = s.bytes.total.saturating_sub(db);
        s.eta_secs = (db > 0).then(|| (left as f64 / (db as f64 / el)) as u64);
    });
    if let Err(e) = &outcome {
        tracing::warn!("replication {name}: {reference}: {e} (#656)");
        crate::mgmt::kube_publish::emit_replication_event(state, name, "Warning", "ItemFailed", &format!("{reference}: {e}"));
    }
    // Kept as it goes: a restart does not copy again what arrived.
    save(state);
    live.lock().unwrap_or_else(|e| e.into_inner()).leave(&reference);
}

/// One pass over the peer.
async fn pass(state: &Arc<AppState>, name: &str, generation: u64, spec: &Spec) -> Result<(), String> {
    let base = spec.from.engine.clone().unwrap_or_default().trim_end_matches('/').to_string();
    let c = client_for(state, &spec.from).await?;
    set_status(state, name, generation, |s, _| {
        s.phase = "Listing".into();
        s.started = Some(now());
        s.errors.clear();
        s.notes.clear();
    });
    let mut kinds: Vec<&str> = ENGINE_KINDS.iter().filter(|(w, _)| spec.what.iter().any(|x| x == w)).map(|(_, k)| *k).collect();
    if spec.what.is_empty() {
        kinds = vec!["golden", "media", "blank"];
    }
    // The registry's references first (#660 item 2): one item of the pass.
    let images = if spec.what.iter().any(|w| w == "images") {
        set_status(state, name, generation, |s, _| {
            s.phase = "Syncing".into();
            s.current = Some("images".into());
        });
        let r = sync_images(state, name, generation, spec).await;
        if !current(state, name, generation) {
            return Ok(());
        }
        if let Err(e) = &r {
            tracing::warn!("replication {name}: images: {e} (#660)");
            crate::mgmt::kube_publish::emit_replication_event(state, name, "Warning", "ItemFailed", &format!("images: {e}"));
        }
        Some(r)
    } else {
        None
    };
    let all = if kinds.is_empty() {
        Vec::new()
    } else {
        parse_listing(&get_json(&c, &format!("{base}/api/v1/volumes?kind={}", kinds.join(","))).await?)
    };
    let chosen = selected(spec, &all);
    let total_bytes: u64 = chosen.iter().map(|v| v.allocated).sum();
    tracing::info!("replication {name}: {} volume(s) of {} at {base} selected, {} allocated (#656)", chosen.len(), all.len(), crate::mgmt::config::human_size(total_bytes));
    crate::mgmt::kube_publish::emit_replication_event(
        state,
        name,
        "Normal",
        "Started",
        &format!("a pass from {base}: {} volume(s) of {} selected, {} allocated", chosen.len(), all.len(), crate::mgmt::config::human_size(total_bytes)),
    );
    set_status(state, name, generation, |s, _| {
        s.phase = "Syncing".into();
        s.items = Items { total: chosen.len() as u64 + u64::from(images.is_some()), ..Default::default() };
        s.bytes = Bytes { total: total_bytes, done: 0 };
        match &images {
            Some(Ok(())) => s.items.done += 1,
            Some(Err(e)) => {
                s.items.failed += 1;
                s.errors.push(ItemError { reference: "images".into(), reason: e.clone() });
            }
            None => {}
        }
    });
    let started = std::time::Instant::now();
    let pace = Pace { start: started, bytes: 0.into(), limit: spec.bandwidth_mi_bps };
    let done_bytes = Arc::new(std::sync::atomic::AtomicU64::new(0));
    // Where the pass is, said a minute by a timer of its own (#776): forge1's
    // pass of 2026-12-16 went silent after its second volume, because the
    // line was said only as a volume ended.
    let live = Arc::new(Mutex::new(Live::default()));
    let _ticker = {
        let (state, name, live, done) = (state.clone(), name.to_string(), live.clone(), done_bytes.clone());
        AbortOnDrop(tokio::spawn(async move {
            let mut tick = tokio::time::interval(std::time::Duration::from_secs(PROGRESS_EVERY));
            tick.tick().await;
            loop {
                tick.tick().await;
                if !current(&state, &name, generation) {
                    return;
                }
                tracing::info!("{}", progress_line(&state, &name, started, done.load(std::sync::atomic::Ordering::Relaxed), &live));
            }
        }))
    };
    let cx = Cx {
        state,
        name,
        generation,
        spec,
        c: &c,
        base: &base,
        pace: &pace,
        done_bytes: &done_bytes,
        live: &live,
        started,
        extents: Mutex::new(HashMap::new()),
        index: Mutex::new(local_index(state).await),
        donors: std::sync::RwLock::new(Donors::default()),
        donors_read: tokio::sync::Mutex::new(false),
        owners: chosen.iter().map(|v| v.id.clone()).collect(),
    };
    // Up to COPIES at once (#810), in the order chosen (parents ahead of
    // their clones); a clone waits for its parent's copy to end. A pass no
    // longer current starts nothing more and lets what runs end: a copy cut
    // off would leave its volume half made.
    use futures::stream::StreamExt;
    let mut running = futures::stream::FuturesUnordered::new();
    let mut flying: HashSet<String> = HashSet::new();
    for v in &chosen {
        if !current(state, name, generation) {
            break;
        }
        while running.len() >= COPIES || v.parent.as_ref().is_some_and(|p| flying.contains(p)) {
            match running.next().await {
                Some(id) => {
                    flying.remove(&id);
                }
                None => break,
            }
        }
        flying.insert(v.id.clone());
        let cx = &cx;
        running.push(async move {
            pass_item(cx, v).await;
            v.id.clone()
        });
    }
    while running.next().await.is_some() {}
    if !current(state, name, generation) {
        return Ok(());
    }
    let t = now();
    let (sums, copied_n) = {
        let l = live.lock().unwrap_or_else(|e| e.into_inner());
        (l.sums.clone(), l.copied)
    };
    set_status(state, name, generation, |s, _| {
        s.current = None;
        s.step = None;
        s.step_since = None;
        let ok = s.items.failed == 0;
        s.phase = if ok { "Synced" } else { "Failed" }.into();
        if ok {
            s.last_synced = Some(t);
            s.eta_secs = Some(0);
        }
        let status = if ok { "True" } else { "False" };
        let changed = s.conditions.first().is_none_or(|c| c.status != status);
        let since = if changed { t } else { s.conditions[0].last_transition_time };
        s.conditions = vec![Condition {
            kind: "Synced".into(),
            status: status.into(),
            reason: if ok { "AllItemsSynced" } else { "ItemsFailed" }.into(),
            message: format!("{} of {} item(s) here, {} failed", s.items.done, s.items.total, s.items.failed),
            last_transition_time: since,
        }];
    });
    save(state);
    let (done, total, failed) = with(state, |m| m.get(name).map(|r| (r.status.items.done, r.status.items.total, r.status.items.failed)).unwrap_or_default());
    let el = started.elapsed().as_secs_f64().max(0.001);
    crate::mgmt::kube_publish::emit_replication_event(
        state,
        name,
        if failed == 0 { "Normal" } else { "Warning" },
        if failed == 0 { "Synced" } else { "ItemsFailed" },
        &format!("a pass ended: {done} of {total} here, {failed} failed, {copied_n} copied, in {el:.0} s"),
    );
    tracing::info!(
        "replication {name}: a pass ended: {done} of {total} here, {failed} failed, in {:.1} h; {copied_n} copied, {:.1} MB/s; their time: {} (#656, #776)",
        el / 3600.0,
        done_bytes.load(std::sync::atomic::Ordering::Relaxed) as f64 / el / 1e6,
        sums.line()
    );
    Ok(())
}

/// Run a replication of `generation` until it is done (once) or replaced or
/// deleted (mirror).
pub fn start(state: Arc<AppState>, name: String, generation: u64) {
    // One run of a generation at a time (#776): `put` with an unchanged spec
    // keeps the generation and starts it again, which ran a second pass over
    // the same list beside the first.
    let Some(running) = Running::claim(&name, generation) else {
        tracing::info!("replication {name}: generation {generation} runs already; not started twice (#776)");
        return;
    };
    tokio::spawn(async move {
        let _running = running;
        loop {
            let Some(spec) = with(&state, |m| m.get(&name).filter(|r| r.generation == generation).map(|r| r.spec.clone())) else { return };
            if let Err(e) = pass(&state, &name, generation, &spec).await {
                tracing::warn!("replication {name}: {e} (#656)");
                crate::mgmt::kube_publish::emit_replication_event(&state, &name, "Warning", "Failed", &e);
                set_status(&state, &name, generation, |s, _| {
                    s.phase = "Failed".into();
                    s.errors.push(ItemError { reference: spec.from.engine.clone().unwrap_or_default(), reason: e.clone() });
                });
                save(&state);
            }
            if spec.mode != "mirror" {
                return;
            }
            let lag_from = with(&state, |m| m.get(&name).and_then(|r| r.status.last_synced));
            let _ = set_status(&state, &name, generation, |s, _| {
                if s.phase == "Synced" {
                    s.phase = "Waiting".into();
                }
            });
            let mut waited = 0;
            while waited < spec.every {
                tokio::time::sleep(std::time::Duration::from_secs(10)).await;
                waited += 10;
                if !current(&state, &name, generation) {
                    return;
                }
                if let Some(l) = lag_from {
                    metrics::gauge!("storm_replication_lag_seconds", "replication" => name.clone()).set(now().saturating_sub(l) as f64);
                }
            }
        }
    });
}

/// The runs going now, by name and generation (#776).
static RUNNING: Mutex<Option<HashSet<(String, u64)>>> = Mutex::new(None);

/// A claim on one run of a generation, let go when the run ends.
struct Running(String, u64);

impl Running {
    fn claim(name: &str, generation: u64) -> Option<Running> {
        let mut g = RUNNING.lock().unwrap_or_else(|e| e.into_inner());
        g.get_or_insert_with(HashSet::new).insert((name.to_string(), generation)).then(|| Running(name.to_string(), generation))
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        let mut g = RUNNING.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(s) = g.as_mut() {
            s.remove(&(std::mem::take(&mut self.0), self.1));
        }
    }
}

/// At the engine's start: every replication not finished is run again
/// (what arrived is not copied again), and every mirror resumes.
pub fn resume(state: Arc<AppState>) {
    for r in list(&state) {
        if r.spec.mode == "mirror" || r.status.phase != "Synced" {
            tracing::info!("replication {}: resumed ({}, generation {}) (#656)", r.name, r.spec.mode, r.generation);
            start(state.clone(), r.name.clone(), r.generation);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// The peer's seal digest is read only in this engine's scheme.
    #[test]
    fn a_seal_digest_is_read_in_this_scheme_only() {
        let sha = "ab".repeat(32);
        let item = |seal: Value| json!({"id": "i", "name": "golden-x", "virtual_size_bytes": 4096, "sealed": true, "seal": seal});
        let one = |v: Value| parse_listing(&json!({ "items": [v] })).remove(0).seal_sha256;
        assert_eq!(one(item(json!({"sha256": sha.to_uppercase(), "scheme": "sb-seal-1", "verdict": "intact"}))), Some(sha.clone()));
        assert_eq!(one(item(json!({"sha256": sha, "scheme": "sb-seal-2"}))), None, "another scheme is no digest to check against");
        assert_eq!(one(item(json!({"sha256": "abc", "scheme": "sb-seal-1"}))), None);
        assert_eq!(one(json!({"id": "i", "name": "golden-x", "virtual_size_bytes": 4096})), None, "a peer before digests");
    }

    #[test]
    fn a_closed_peers_credential_from_its_secrets() {
        use base64::Engine as _;
        let b = |x: &str| base64::engine::general_purpose::STANDARD.encode(x);
        assert_eq!(secret_ref("peer-cred").unwrap(), ("kube-system".into(), "peer-cred".into()));
        assert_eq!(secret_ref("storm/peer-cred").unwrap(), ("storm".into(), "peer-cred".into()));
        assert!(secret_ref("../x").is_err() && secret_ref("a/b/c").is_err() && secret_ref("").is_err());
        let tok = serde_json::json!({"data": {"token": b("s3cret\n")}});
        let ca = serde_json::json!({"data": {"ca.crt": b("PEM")}});
        let p = credential_of(Some(&tok), Some(&ca)).unwrap();
        assert_eq!((p.bearer.as_deref(), p.ca.as_deref()), (Some("s3cret"), Some(&b"PEM"[..])));
        let tls = serde_json::json!({"data": {"tls.crt": b("C"), "tls.key": b("K")}});
        assert_eq!(credential_of(Some(&tls), None).unwrap().identity, Some((b"C".to_vec(), b"K".to_vec())));
        assert!(credential_of(Some(&serde_json::json!({"data": {}})), None).is_err());
        assert!(credential_of(None, Some(&tok)).is_err(), "a CA secret without ca.crt");
    }

    #[test]
    fn globs() {
        assert!(glob("golden-*", "golden-stormpanel-25da1f262ed5"));
        assert!(!glob("golden-*", "media-x"));
        assert!(glob("*-x86_64", "fedora-43-x86_64"));
        assert!(glob("a*b*c", "aXXbYYc") && !glob("a*b*c", "aXXcYYb"));
        assert!(glob("exact", "exact") && !glob("exact", "exactly"));
        assert!(glob("*", "anything"));
    }

    fn pv(id: &str, name: &str, kind: &str, parent: Option<&str>) -> PeerVol {
        PeerVol { id: id.into(), name: name.into(), namespace: "stormcos".into(), kind: kind.into(), parent: parent.map(str::to_string), sealed: true, size: 1 << 20, ..Default::default() }
    }

    #[test]
    fn selection_and_parents_first() {
        let all = vec![pv("c2", "golden-b-2", "golden", Some("c1")), pv("c1", "golden-b-1", "golden", Some("p")), pv("p", "golden-a", "golden", None), pv("v", "data", "volume", None), pv("m", "iso", "media", None)];
        let spec = Spec { from: Peer::default(), what: vec![], select: Select::default(), mode: "once".into(), every: 600, bandwidth_mi_bps: 0, writable: None };
        let ids: Vec<String> = selected(&spec, &all).into_iter().map(|v| v.id).collect();
        assert_eq!(ids, vec!["p", "m", "c1", "c2"], "the sealed kinds by default, parents before clones, by name at a depth");
        let spec = Spec { what: vec!["volumes".into()], ..spec.clone() };
        assert_eq!(selected(&spec, &all).len(), 1);
        let spec = Spec { what: vec![], select: Select { names: vec!["golden-b-*".into()], ..Default::default() }, ..spec };
        let ids: Vec<String> = selected(&spec, &all).into_iter().map(|v| v.id).collect();
        assert_eq!(ids, vec!["c1", "c2"]);
    }

    /// forge's listing and legs, as 24.2.2 answers them.
    #[test]
    fn listing_and_legs_read() {
        let l = json!({"items": [{"id": "7c0ca6cb-49ae-4678-9f5b-984654e60dfb", "name": "golden-stormpanel-25da1f262ed5", "namespace": "stormcos",
            "virtual_size_bytes": 16777216, "allocated_bytes": 5242880, "sealed": true, "kind": "golden", "lba": 4096, "role": "system",
            "fs": {"kind": "ext4", "journal": false, "features": null, "64bit": true, "metadata_csum": true, "metadata_csum_seed": true, "label": "golden", "uuid": "9cf7a70a-d02e-4095-b0a2-cf5e35b4ab87"},
            "owner": {"kind": "Pod", "namespace": "ns", "name": "p", "uid": null}}]});
        let v = &parse_listing(&l)[0];
        assert_eq!((v.size, v.allocated, v.sealed, v.lba), (16777216, 5242880, true, 4096));
        let fs = v.fs.as_ref().unwrap();
        assert!(fs.kind == "ext4" && fs.sixty_four_bit && fs.csum_seed && fs.uuid.is_some());
        assert_eq!(v.owner.as_ref().unwrap().kind, "Pod");
        let page = json!({"volume": "x", "extent_bytes": 1048576, "extents": [
            {"extent": 0, "offset": 0, "shared": false, "legs": [{"slab": "s1", "slot": 28290}]},
            {"extent": 1, "offset": 1048576, "shared": false, "legs": [{"slab": "s1", "slot": 28291}]}], "next": 2});
        let mut e = Extents::default();
        assert_eq!(take_legs_page(&page, &mut e), Some(2));
        assert_eq!(e.extent_bytes, 1048576);
        assert_eq!(e.at[&1], ("s1".to_string(), 28291));
    }

    #[test]
    fn a_clone_moves_only_what_it_holds() {
        let ex = |v: &[(u64, &str, u64)]| Extents { extent_bytes: 1 << 20, at: v.iter().map(|(i, s, n)| (*i, (s.to_string(), *n))).collect() };
        let parent = ex(&[(0, "a", 1), (1, "a", 2), (2, "a", 3)]);
        let clone = ex(&[(0, "a", 1), (1, "b", 9), (5, "b", 10)]);
        assert_eq!(plan(&clone, Some(&parent)), (vec![1, 5], vec![2]), "own: 1 rewritten, 5 new; 2 unmapped in the clone");
        assert_eq!(plan(&clone, None), (vec![0, 1, 5], vec![]));
        assert_eq!(ranges(&[0, 1, 2, 5, 6], 1 << 20, 100 << 20, 2 << 20), vec![(0, 2 << 20), (2 << 20, 3 << 20), (5 << 20, 7 << 20)]);
        assert_eq!(ranges(&[3], 1 << 20, (3 << 20) + 4096, 8 << 20), vec![(3 << 20, (3 << 20) + 4096)], "clipped to the size");
    }

    /// The proof's shape: `"phase":"Synced"` ahead of `"items":{"total":N,"done":N`.
    #[test]
    fn the_object_keeps_its_order() {
        let r = Record {
            name: "forge".into(),
            uid: "u".into(),
            generation: 1,
            created: 1,
            spec: Spec { from: Peer { engine: Some("http://forge.g16.lo:9090".into()), ..Default::default() }, what: vec![], select: Select::default(), mode: "once".into(), every: 600, bandwidth_mi_bps: 0, writable: None },
            status: Status { phase: "Synced".into(), items: Items { total: 3, done: 3, failed: 0 }, ..Default::default() },
            map: BTreeMap::new(),
        };
        let s = serde_json::to_string(&r.object()).unwrap();
        let re = regex_lite(&s);
        assert!(re, "{s}");
        assert!(s.contains(r#""from":{"engine":"http://forge.g16.lo:9090"}"#), "{s}");
        assert!(check(&r.spec).is_ok());
        assert!(check(&Spec { mode: "sometimes".into(), ..r.spec.clone() }).is_err());
        assert!(check(&Spec { from: Peer::default(), ..r.spec.clone() }).is_err(), "an engine kind needs the engine");
        assert!(check(&Spec { from: Peer { registry: Some("forge".into()), ..Default::default() }, what: vec!["images".into()], ..r.spec.clone() }).is_ok());
    }

    #[test]
    fn images_are_the_node_registrys_sync_of_the_peer_registry() {
        let base = Spec { from: Peer::default(), what: vec!["images".into()], select: Select::default(), mode: "once".into(), every: 600, bandwidth_mi_bps: 0, writable: None };
        assert!(check(&base).unwrap_err().contains("spec.from.registry"), "images need the peer registry");
        let by_url = Spec { from: Peer { registry: Some("https://forge.g16.lo:5443/".into()), ..Default::default() }, select: Select { repos: vec!["stormcos/*".into()], ..Default::default() }, ..base.clone() };
        assert!(check(&by_url).is_ok(), "no engine needed for images alone");
        assert_eq!(sync_request(&by_url).unwrap(), json!({"peer": {"url": "https://forge.g16.lo:5443"}, "repos": ["stormcos/*"], "mode": "once"}));
        let by_name = Spec { from: Peer { registry: Some("forge".into()), ..Default::default() }, mode: "mirror".into(), ..base.clone() };
        assert_eq!(sync_request(&by_name).unwrap(), json!({"peer": "forge", "repos": [], "mode": "mirror"}));
        // The registry's view of a sync (stormblock-registry's SyncRec::view).
        let view = json!({"id": "sync-1765000000", "peer": "forge", "status": "running", "scanning": false, "errors": [],
            "totals": {"references": 40, "done": 31, "failed": 1, "pending": 8, "bytes": 1000, "bytes_done": 600, "rate_bytes_per_sec": 10, "eta_secs": 40}});
        let i = ImagesStatus::from_view(&view, 3).unwrap();
        assert_eq!((i.sync.as_str(), i.references, i.done, i.failed, i.pending, i.bytes.done, i.generation), ("sync-1765000000", 40, 31, 1, 8, 600, 3));
        assert!(!i.ended());
        let failed = ImagesStatus { status: "failed".into(), errors: vec!["apps/x@sha256:ab: 404".into()], ..i.clone() };
        assert!(failed.ended());
        let why = failed.failure().unwrap();
        assert!(why.contains("sync-1765000000") && why.contains("31 of 40 here, 1 failed") && why.contains("apps/x"), "{why}");
        assert_eq!(ImagesStatus { status: "done".into(), ..i.clone() }.failure(), None);
        assert!(ImagesStatus::from_view(&json!({"error": "no sync"}), 1).is_none());
    }

    #[test]
    fn a_writable_volume_is_copied_through_a_snapshot_on_the_peer() {
        let base = Spec { from: Peer { engine: Some("http://peer:9090".into()), ..Default::default() }, what: vec!["volumes".into()], select: Select::default(), mode: "once".into(), every: 600, bandwidth_mi_bps: 0, writable: None };
        assert!(check(&base).is_ok());
        assert!(check(&Spec { writable: Some("snapshot".into()), ..base.clone() }).is_ok());
        assert!(check(&Spec { writable: Some("live".into()), ..base.clone() }).is_err(), "only snapshot");
        let j: Spec = serde_json::from_value(json!({"from": {"engine": "http://peer:9090"}, "what": ["volumes"], "writable": "snapshot"})).unwrap();
        assert_eq!(j.writable.as_deref(), Some(WRITABLE_SNAPSHOT));
        assert!(!serde_json::to_string(&base).unwrap().contains("writable"), "unset is not written");
        let n = snapshot_name("9cf7a70a-d02e-4095-b0a2-cf5e35b4ab87", 1_765_000_000);
        assert_eq!(n, "repl-snap-9cf7a70a-1765000000");
        let v = PeerVol { id: "src".into(), name: "data".into(), namespace: "apps".into(), kind: "volume".into(), sealed: false, parent: Some("gold".into()), seal_sha256: Some("ab".into()), size: 1 << 30, ..Default::default() };
        let s = as_snapshot(&v, "snap");
        assert_eq!((s.id.as_str(), s.name.as_str(), s.namespace.as_str(), s.size), ("snap", "data", "apps", 1 << 30), "the snapshot's extents under the volume's own name");
        assert_eq!((s.sealed, s.parent, s.seal_sha256), (false, None, None));
    }

    fn regex_lite(s: &str) -> bool {
        let Some(p) = s.find(r#""phase":"Synced""#) else { return false };
        let rest = &s[p..];
        let Some(i) = rest.find(r#""items":{"total":"#) else { return false };
        let after = &rest[i + r#""items":{"total":"#.len()..];
        let n: String = after.chars().take_while(|c| c.is_ascii_digit()).collect();
        after[n.len()..].starts_with(&format!(r#","done":{n}"#))
    }
}

#[cfg(test)]
mod times_tests {
    use super::Times;

    /// #776: the record is written off the caller's path, the newest body
    /// of each file last, whatever was handed over before it.
    #[test]
    fn the_record_writer_writes_the_newest_body() {
        let dir = tempfile::TempDir::new().unwrap();
        let p = dir.path().join("replications.json");
        for i in 0..50u32 {
            super::record_writer::put(p.clone(), format!("{{\"n\": {i}}}").into_bytes());
        }
        super::record_writer::settle();
        assert_eq!(std::fs::read_to_string(&p).unwrap(), "{\"n\": 49}");
        assert!(!p.with_extension("json.tmp").exists());
    }

    /// #776 (forge1, 2026-12-16): the minute line names the item and the
    /// step it has been in, before any copy ended, so a pass that stops
    /// moving says where; once copies ended, where their time went.
    #[test]
    fn the_minute_line_names_the_step_now() {
        let mut l = super::Live::default();
        l.enter("stormcos/blob-3", "copy");
        let w = super::progress_words("forge", 2, 0, 4730, 600.0, 110_000_000, &l);
        assert!(w.starts_with("replication forge: 2 of 4730 (0 failed) in 10 min: 12 volume(s)/h, 0.2 MB/s"), "{w}");
        assert!(w.contains("now stormcos/blob-3: copy for 0s"), "{w}");
        let w = super::progress_words("forge", 0, 0, 4730, 60.0, 0, &l);
        assert!(w.contains("no volume finished yet") && w.contains("now stormcos/blob-3: copy"), "{w}");
        l.sums.add(&Times { write: 6.0, read: 1.0, readback: 3.0, ..Default::default() });
        l.copied = 1;
        let w = super::progress_words("forge", 1, 0, 4730, 60.0, 61_000_000, &l);
        assert!(w.contains("1 copied; their time: write 60%, readback 30%, read 10%"), "{w}");
        // #810: several in flight, the one longest in its step named.
        std::thread::sleep(std::time::Duration::from_millis(5));
        l.enter("stormcos/blob-4", "write");
        let w = super::progress_words("forge", 1, 0, 4730, 60.0, 61_000_000, &l);
        assert!(w.contains("now stormcos/blob-3: copy for 0s (+1 more in flight)"), "{w}");
        l.leave("stormcos/blob-3");
        let w = super::progress_words("forge", 1, 0, 4730, 60.0, 61_000_000, &l);
        assert!(w.contains("now stormcos/blob-4: write") && !w.contains("in flight"), "{w}");
        l.leave("stormcos/blob-4");
        assert!(!super::progress_words("forge", 1, 0, 4730, 60.0, 0, &l).contains("now "));
    }

    /// #813: a size here is the peer's when equal, or the peer's rounded up
    /// to a whole extent; anything else is not.
    /// #815: a step's result names what the copy was verified against,
    /// never "not verified".
    #[test]
    fn a_copy_says_what_it_was_verified_against() {
        use super::{Sha, AGAINST_SOURCE, AGAINST_STREAM};
        let s = |verified, against| Sha { verified, against, ..Default::default() }.words();
        assert_eq!(s(true, Some(AGAINST_SOURCE)), "verified against the source");
        assert_eq!(s(true, Some(AGAINST_STREAM)), "verified against the stream");
        assert_eq!(s(false, None), "failed");
    }

    #[test]
    fn a_size_rounded_up_to_an_extent_is_the_same() {
        let x = crate::volume::DEFAULT_EXTENT_SIZE;
        assert!(super::same_size(316 * x, 316 * x));
        assert!(super::same_size(4 * x, 3 * x + 4096));
        assert!(!super::same_size(4 * x, 3 * x));
        assert!(!super::same_size(5 * x, 3 * x + 4096));
    }

    /// #776: a generation runs once at a time; a second start of it is
    /// refused until the first run ends; another generation is its own.
    #[test]
    fn a_generation_is_not_run_twice_at_once() {
        let a = super::Running::claim("rt-twice", 1).expect("the first run");
        assert!(super::Running::claim("rt-twice", 1).is_none(), "the same generation again");
        let b = super::Running::claim("rt-twice", 2).expect("a new generation");
        drop(a);
        assert!(super::Running::claim("rt-twice", 1).is_some(), "once the first run ended");
        drop(b);
    }

    /// #776: a copy's steps add up, the line names the ones that took time,
    /// and a pass's sums add each copy's.
    #[test]
    fn a_copys_steps_add_up_and_are_named() {
        let t = Times { legs: 0.02, create: 0.4, attach: 1.5, read: 3.0, write: 2.0, flush: 0.1, readback: 4.0, seal: 0.9, release: 0.6, };
        assert!((t.total() - 12.52).abs() < 1e-9);
        assert_eq!(t.line(), "create 0.4s, attach 1.5s, read 3.0s, write 2.0s, flush 0.1s, readback 4.0s, seal 0.9s, release 0.6s");
        let mut sum = Times::default();
        sum.add(&t);
        sum.add(&t);
        assert!((sum.total() - 25.04).abs() < 1e-9);
        assert_eq!(sum.steps().len(), 9);
        let json = serde_json::to_value(&t).unwrap();
        assert_eq!(json["readback"], 4.0, "on the pull job as `times`");
    }
}
