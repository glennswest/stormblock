//! `/api/v1/synonyms` — a stable name that points at a volume.
//!
//! ```text
//! GET    /api/v1/synonyms                 list (?namespace=)
//! POST   /api/v1/synonyms                 create {namespace?, name, target|volume|uri, label?}
//! GET    /api/v1/synonyms/{ns}/{name}     resolve — the target, and whether it changed
//! PUT    /api/v1/synonyms/{ns}/{name}     re-point at a new version
//! POST   /api/v1/synonyms/{ns}/{name}/rollback   put it back to the previous target
//! DELETE /api/v1/synonyms/{ns}/{name}     drop the name (never the volume)
//! GET    /api/v1/synonyms/boothost/{name}/intent      a machine's boot intent (open)
//! PUT    /api/v1/synonyms/boothost/{name}/intent      {intent: install|local|auto}
//! POST   /api/v1/synonyms/boothost/{name}/installed   {volume} — an install finished (open)
//! GET    /api/v1/synonyms/boothost/{name}/command     its pending command (open, #494)
//! PUT    /api/v1/synonyms/boothost/{name}/command     {command, args, id?, sig?, …} (admin)
//! POST   /api/v1/synonyms/boothost/{name}/command/done   {id, result} (open)
//! PUT    /api/v1/synonyms/boothost/{name}/install-config   its install-config.yaml (admin, #459)
//! GET    /api/v1/synonyms/boothost/{name}/install-config   (admin)
//! DELETE /api/v1/synonyms/boothost/{name}/install-config   (admin)
//! ```
//!
//! Both path shapes work: `/api/v1/synonyms/fedora-43` is
//! `/api/v1/synonyms/default/fedora-43`.
//!
//! **The point of the version.** A name is stable, so something else has to
//! carry "this changed". Every re-point bumps a monotonic `version`, and a
//! client that remembers what it resolved can ask in one call whether that is
//! still the answer:
//!
//! ```text
//! GET /api/v1/synonyms/images/nginx?since=7   → 200 {changed: true, …} or 304
//! GET /api/v1/synonyms/images/nginx
//!     If-None-Match: "7"                      → 304 Not Modified
//! ```
//!
//! The ETag is the version, so an ordinary HTTP client gets the same answer
//! without knowing anything about synonyms. A body is returned with
//! `changed: false` — rather than only a 304 — for `since`, because a caller
//! polling a name usually wants the current target in the same round trip
//! when it *has* moved and a plain answer when it has not.

use std::sync::Arc;

use axum::{
    extract::{Path, Query, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use serde::Deserialize;
use serde_json::json;

use super::ApiError;
use crate::drive::BlockDevice;
use crate::mgmt::AppState;
use crate::volume::synonym::{self, BootIntent, Host, InstallDone, Synonym, SynonymError, Target, DEFAULT_NAMESPACE};
use crate::volume::VolumeId;

pub fn router(state: Arc<AppState>) -> Router {
    Router::new()
        .route("/", get(list).post(create_recorded))
        .route("/{name}", get(resolve_one).put(repoint).delete(remove))
        .route("/{namespace}/{name}", get(resolve_two).put(repoint_two).delete(remove_two))
        .route("/{name}/rollback", post(rollback_one))
        .route("/{namespace}/{name}/rollback", post(rollback_two))
        .route("/{name}/claim", post(claim_one))
        .route("/{namespace}/{name}/claim", post(claim_two))
        .route("/{namespace}/{name}/intent", get(get_intent).put(put_intent))
        .route("/{namespace}/{name}/installed", post(installed))
        .route("/{namespace}/{name}/command", get(get_command).put(put_command))
        .route("/{namespace}/{name}/command/done", post(command_done))
        .route(
            "/{namespace}/{name}/install-config",
            get(get_install_config).put(put_install_config).delete(delete_install_config),
        )
        .with_state(state)
}

#[derive(Debug, Deserialize, Default)]
pub struct ListQuery {
    /// Only this namespace.
    #[serde(default)]
    pub namespace: Option<String>,
    /// Only synonyms pointing at this volume — the reverse question, which
    /// is what "may I delete this volume" needs.
    #[serde(default)]
    pub target: Option<String>,
}

#[derive(Debug, Deserialize, Default)]
pub struct ResolveQuery {
    /// The version the caller last saw. `changed: false` (and a 304 when the
    /// caller asked for one) if the name still means that.
    #[serde(default)]
    pub since: Option<u64>,
}

#[derive(Debug, Deserialize)]
pub struct CreateRequest {
    #[serde(default)]
    pub namespace: Option<String>,
    pub name: String,
    /// A volume id or an existing volume's name.
    #[serde(default)]
    pub volume: Option<String>,
    /// …or storage another node serves: `nvme-tcp://host:port/<nqn>?nsid=N`.
    #[serde(default)]
    pub uri: Option<String>,
    /// What version the content is, for whoever cares. Never interpreted.
    #[serde(default)]
    pub label: Option<String>,
    #[serde(default)]
    pub description: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct RepointRequest {
    #[serde(default)]
    pub volume: Option<String>,
    #[serde(default)]
    pub uri: Option<String>,
    #[serde(default)]
    pub label: Option<String>,
}

/// The synonym as it goes on the wire, plus what is known about the target
/// right now — a caller resolving a name almost always then asks the volume
/// what it is, and the round trip is free here.
pub(super) async fn body(state: &AppState, s: &Synonym, changed: Option<bool>) -> serde_json::Value {
    let mut v = json!({
        "namespace": s.namespace,
        "name": s.name,
        "key": synonym::key(&s.namespace, &s.name),
        "version": s.version,
        "target": s.target,
        "label": s.label,
        "description": s.description,
        "created_at": s.created_at,
        "updated_at": s.updated_at,
        "history": s.history,
    });
    if let Some(c) = changed {
        v["changed"] = json!(c);
    }
    // Who made it, and its labels (#422).
    if let Some(c) = crate::mgmt::creators::of(state, &crate::mgmt::creators::synonym(&s.namespace, &s.name)) {
        v["creator"] = json!(c.who);
        if !c.labels.is_empty() {
            v["labels"] = json!(c.labels);
        }
    }
    // A machine's assignment says what it last booted (#177): when it
    // claimed, what it got, and the agent that asked.
    if s.namespace == BOOTHOST_NS {
        let store = state.synonyms.read().await;
        if let Some(h) = store.host_of(&s.name).and_then(|h| store.host(&h)) {
            if let Some(c) = &h.last_claim {
                v["last_claim"] = c.json();
            }
            if !h.claims_by_agent.is_empty() {
                v["claims_by_agent"] = h.claims_by_agent.iter().map(|(k, c)| (k.clone(), c.json())).collect::<serde_json::Map<_, _>>().into();
            }
        }
    }
    if let Some(id) = s.target.volume_id() {
        let key = id.0.to_string();
        let row = super::volumes::published_rows_in(state).await.and_then(|table| {
            table.rows.iter().find(|row| row["id"].as_str() == Some(key.as_str())).cloned()
        });
        match row {
            Some(row) => {
                v["volume"] = json!({
                    "id": id.0,
                    "name": row["name"],
                    "size_bytes": row["virtual_size_bytes"],
                    "sealed": row["sealed"],
                    "access": row["access"],
                    "writable": row["writable"],
                    "role": row["role"],
                });
            }
            // A name whose volume is gone. Said plainly rather than by
            // omission: a dangling synonym is a failed boot, and the caller
            // that finds it is the one that can fix it.
            None => v["dangling"] = json!(true),
        }
    }
    v
}

pub(super) fn err(e: SynonymError) -> Response {
    match e {
        SynonymError::NotFound(_) => ApiError::not_found(e.to_string()),
        SynonymError::Exists(_) | SynonymError::Conflict(_) => ApiError::conflict(e.to_string()),
        SynonymError::InvalidName(_) | SynonymError::NoHistory(_) => {
            ApiError::bad_request(e.to_string())
        }
    }
}

/// A target from `volume` (id or name) or `uri`, exactly one of them.
async fn target_of(
    state: &AppState,
    volume: Option<&str>,
    uri: Option<&str>,
) -> Result<Target, Response> {
    match (volume, uri) {
        (Some(_), Some(_)) => Err(ApiError::bad_request("give volume or uri, not both")),
        (None, None) => Err(ApiError::bad_request("give volume (id or name) or uri")),
        (None, Some(u)) => {
            if u.trim().is_empty() {
                return Err(ApiError::bad_request("uri must not be empty"));
            }
            Ok(Target::Remote { uri: u.to_string() })
        }
        (Some(v), None) => {
            let id = state
                .volume_manager
                .lock()
                .await
                .find_volume(v)
                .await
                .ok_or_else(|| ApiError::not_found(format!("no volume {v}")))?;
            Ok(Target::Volume { id })
        }
    }
}

async fn list(State(state): State<Arc<AppState>>, Query(q): Query<ListQuery>) -> Response {
    let target = match &q.target {
        Some(t) => match super::volumes::published_volume_id(&state, t).await {
            Ok(id) => Some(id),
            Err(r) => return r,
        },
        None => None,
    };
    let store = state.synonyms.read().await;
    let picked: Vec<Synonym> = match target {
        Some(id) => store.pointing_at(&id).into_iter().cloned().collect(),
        None => store.list(q.namespace.as_deref()).into_iter().cloned().collect(),
    };
    drop(store);
    let mut items = Vec::with_capacity(picked.len());
    for s in &picked {
        items.push(body(&state, s, None).await);
    }
    let count = items.len();
    Json(json!({ "items": items, "count": count })).into_response()
}

/// `POST /api/v1/synonyms`, with its caller recorded as the synonym's
/// creator (#422). A `boothost/` synonym's creator is the host record's.
async fn create_recorded(
    State(state): State<Arc<AppState>>,
    caller: Option<axum::Extension<crate::mgmt::auth::Caller>>,
    body: axum::body::Bytes,
) -> Response {
    let req: CreateRequest = match serde_json::from_slice(&body) {
        Ok(r) => r,
        Err(e) => return ApiError::bad_request(format!("the request: {e}")),
    };
    let st = state.clone();
    let ns = req.namespace.clone().unwrap_or_else(|| DEFAULT_NAMESPACE.to_string());
    let name = req.name.clone();
    let resp = crate::mgmt::creators::recorded(
        &state,
        caller.as_deref(),
        &body,
        |v| Some(crate::mgmt::creators::synonym(v.get("namespace")?.as_str()?, v.get("name")?.as_str()?)),
        || create(State(st), Json(req)),
    )
    .await;
    // A `boothost/` synonym makes a host: its creator is the host's too, kept
    // after the synonym is gone.
    if resp.status().is_success() && ns == BOOTHOST_NS {
        if let Some(c) = crate::mgmt::creators::of(&state, &crate::mgmt::creators::synonym(&ns, &name)) {
            state.creators.lock().unwrap_or_else(|e| e.into_inner()).set(crate::mgmt::creators::host(&name), c);
        }
    }
    resp
}

async fn create(
    State(state): State<Arc<AppState>>,
    Json(req): Json<CreateRequest>,
) -> Response {
    let target = match target_of(&state, req.volume.as_deref(), req.uri.as_deref()).await {
        Ok(t) => t,
        Err(r) => return r,
    };
    let ns = req.namespace.as_deref().unwrap_or(DEFAULT_NAMESPACE).to_string();
    let made = {
        let mut store = state.synonyms.write().await;
        match store.create(&ns, &req.name, target, req.label.clone(), req.description.clone()) {
            Ok(s) => s.clone(),
            Err(e) => return err(e),
        }
    };
    (StatusCode::CREATED, Json(body(&state, &made, None).await)).into_response()
}

async fn resolve(
    state: Arc<AppState>,
    namespace: &str,
    name: &str,
    since: Option<u64>,
    headers: &HeaderMap,
) -> Response {
    let name = &canonical(&state, namespace, name).await;
    let found = state.synonyms.read().await.get(namespace, name).cloned();
    let Some(s) = found else {
        return ApiError::not_found(format!("no synonym {}", synonym::key(namespace, name)));
    };
    // An `If-None-Match` of the version the caller holds is the HTTP-native
    // spelling of the same question `since` asks.
    let known = headers
        .get(axum::http::header::IF_NONE_MATCH)
        .and_then(|v| v.to_str().ok())
        .map(|v| v.trim_matches('"').to_string())
        .and_then(|v| v.parse::<u64>().ok());
    if known == Some(s.version) {
        return (StatusCode::NOT_MODIFIED, etag(s.version)).into_response();
    }
    let changed = since.map(|v| v != s.version);
    (etag(s.version), Json(body(&state, &s, changed).await)).into_response()
}

fn etag(version: u64) -> HeaderMap {
    let mut h = HeaderMap::new();
    if let Ok(v) = axum::http::HeaderValue::from_str(&format!("\"{version}\"")) {
        h.insert(axum::http::header::ETAG, v);
    }
    h
}

async fn resolve_one(
    State(state): State<Arc<AppState>>,
    Path(name): Path<String>,
    Query(q): Query<ResolveQuery>,
    headers: HeaderMap,
) -> Response {
    resolve(state, DEFAULT_NAMESPACE, &name, q.since, &headers).await
}

async fn resolve_two(
    State(state): State<Arc<AppState>>,
    Path((namespace, name)): Path<(String, String)>,
    Query(q): Query<ResolveQuery>,
    headers: HeaderMap,
) -> Response {
    resolve(state, &namespace, &name, q.since, &headers).await
}

async fn do_repoint(
    state: Arc<AppState>,
    namespace: &str,
    name: &str,
    req: RepointRequest,
) -> Response {
    let name = &canonical(&state, namespace, name).await;
    let target = match target_of(&state, req.volume.as_deref(), req.uri.as_deref()).await {
        Ok(t) => t,
        Err(r) => return r,
    };
    let moved = {
        let mut store = state.synonyms.write().await;
        match store.repoint(namespace, name, target, req.label.clone()) {
            Ok(s) => s.clone(),
            Err(e) => return err(e),
        }
    };
    let rotated = rotate_secrets(&state, namespace, name, &moved).await;
    let mut v = body(&state, &moved, Some(true)).await;
    if !rotated.is_empty() {
        v["rotated_out"] = json!(rotated.iter().map(|i| i.0).collect::<Vec<_>>());
    }
    (etag(moved.version), Json(v)).into_response()
}

/// A secret's rotation (#74): the new material sealed, the synonym
/// re-pointed at it, and the engine keeps exactly one previous copy, for a
/// rollback. A secret volume further back in the history is deleted, erased
/// (the delete of a secret always is), and dropped from the history, unless
/// something still uses it: another synonym's target or its one previous, a
/// device serving it.
async fn rotate_secrets(state: &AppState, namespace: &str, name: &str, syn: &Synonym) -> Vec<VolumeId> {
    let current = syn.target.volume_id();
    let is_secret = |id: &VolumeId, vm: &crate::volume::VolumeManager| vm.is_secret(id);
    let older: Vec<VolumeId> = {
        let vm = state.volume_manager.lock().await;
        if !current.is_some_and(|c| is_secret(&c, &vm)) {
            return Vec::new();
        }
        syn.history.iter().skip(1).filter_map(|p| p.target.volume_id()).filter(|id| is_secret(id, &vm)).collect()
    };
    if older.is_empty() {
        return Vec::new();
    }
    // What any synonym still keeps: its target, and its one previous.
    let kept: std::collections::HashSet<VolumeId> = {
        let store = state.synonyms.read().await;
        store
            .list(None)
            .into_iter()
            .flat_map(|s| s.target.volume_id().into_iter().chain(s.history.first().and_then(|p| p.target.volume_id())))
            .collect()
    };
    let mut gone = Vec::new();
    for id in older {
        if kept.contains(&id) || gone.contains(&id) {
            continue;
        }
        let r = state.volume_manager.lock().await.delete_volume(id).await;
        match r {
            Ok(()) => {
                tracing::info!(volume = %id.0, synonym = %synonym::key(namespace, name), "secret rotated out: deleted, erased");
                gone.push(id);
            }
            Err(crate::volume::VolumeError::VolumeNotFound(_)) => gone.push(id),
            Err(e) => tracing::warn!(volume = %id.0, "secret rotated out but kept: {e}"),
        }
    }
    if !gone.is_empty() {
        let mut store = state.synonyms.write().await;
        for id in &gone {
            store.forget_previous(namespace, name, *id);
        }
    }
    gone
}

async fn repoint(
    State(state): State<Arc<AppState>>,
    Path(name): Path<String>,
    Json(req): Json<RepointRequest>,
) -> Response {
    do_repoint(state, DEFAULT_NAMESPACE, &name, req).await
}

async fn repoint_two(
    State(state): State<Arc<AppState>>,
    Path((namespace, name)): Path<(String, String)>,
    cred: Option<axum::Extension<crate::mgmt::auth::HostCredential>>,
    Json(req): Json<RepointRequest>,
) -> Response {
    // A machine's own host secret (#247): its boothost, to a sealed volume
    // on this node, and nothing else — not a URI, not an unsealed volume.
    if let Some(axum::Extension(c)) = cred {
        if namespace != BOOTHOST_NS {
            return ApiError::forbidden("a host secret re-points only its own boothost");
        }
        if req.uri.is_some() {
            return ApiError::forbidden(format!("host {}: a host secret re-points to a sealed volume, not a URI", c.host));
        }
        let Some(v) = req.volume.as_deref() else {
            return ApiError::bad_request("give volume");
        };
        let sealed = {
            let vm = state.volume_manager.lock().await;
            match vm.find_volume(v).await {
                Some(id) => vm.is_sealed(&id),
                None => return ApiError::not_found(format!("no volume {v}")),
            }
        };
        if !sealed {
            return ApiError::forbidden(format!(
                "host {}: a host secret re-points to a sealed volume (a release golden), and {v} is not sealed",
                c.host
            ));
        }
    }
    do_repoint(state, &namespace, &name, req).await
}

async fn do_rollback(state: Arc<AppState>, namespace: &str, name: &str) -> Response {
    let name = &canonical(&state, namespace, name).await;
    let back = {
        let mut store = state.synonyms.write().await;
        match store.rollback(namespace, name) {
            Ok(s) => s.clone(),
            Err(e) => return err(e),
        }
    };
    (etag(back.version), Json(body(&state, &back, Some(true)).await)).into_response()
}

async fn rollback_one(State(state): State<Arc<AppState>>, Path(name): Path<String>) -> Response {
    do_rollback(state, DEFAULT_NAMESPACE, &name).await
}

async fn rollback_two(
    State(state): State<Arc<AppState>>,
    Path((namespace, name)): Path<(String, String)>,
    cred: Option<axum::Extension<crate::mgmt::auth::HostCredential>>,
) -> Response {
    if cred.is_some() && namespace != BOOTHOST_NS {
        return ApiError::forbidden("a host secret rolls back only its own boothost");
    }
    do_rollback(state, &namespace, &name).await
}

async fn do_remove(state: Arc<AppState>, namespace: &str, name: &str) -> Response {
    let mut store = state.synonyms.write().await;
    match store.remove(namespace, name) {
        // Dropping a name never touches the volume it named: the whole point
        // of keeping the binding out of the volume.
        Ok(gone) => {
            crate::mgmt::creators::forget(&state, &crate::mgmt::creators::synonym(namespace, name));
            Json(json!({
            "namespace": gone.namespace,
            "name": gone.name,
            "removed": true,
            "was": gone.target,
        }))
        .into_response()
        }
        Err(e) => err(e),
    }
}

async fn remove(State(state): State<Arc<AppState>>, Path(name): Path<String>) -> Response {
    do_remove(state, DEFAULT_NAMESPACE, &name).await
}

async fn remove_two(
    State(state): State<Arc<AppState>>,
    Path((namespace, name)): Path<(String, String)>,
) -> Response {
    do_remove(state, &namespace, &name).await
}

#[derive(Debug, Deserialize, Default)]
pub struct ClaimRequest {
    /// Name for the clone. Defaults to the synonym's name with the caller's
    /// namespace in front, which is unique enough to be safe and obvious
    /// enough to be findable.
    #[serde(default)]
    pub name: Option<String>,
    /// Bind a synonym to the clone in this namespace, so the caller keeps
    /// referring to storage by a name of its own — the pattern this whole
    /// surface exists for: one golden, one name per consumer, each pointing
    /// at that consumer's own writable clone.
    #[serde(default)]
    pub namespace: Option<String>,
    /// Grow the clone (never shrinks).
    #[serde(default)]
    pub size: Option<String>,
    /// Give the clone its own filesystem label.
    #[serde(default)]
    pub label: Option<String>,
    /// fsck the clone before handing it back (default true).
    #[serde(default = "yes")]
    pub verify: bool,
    /// Clone a target that is *not* sealed. Off by default: a golden is
    /// sealed, so an unsealed target is something still being written, and a
    /// clone of it is a snapshot of a moving thing — the caller's
    /// consistency question, and one they should have to ask out loud.
    #[serde(default)]
    pub unsealed_ok: bool,
    /// For a claim of `boothost/default` only: the claiming machine's first
    /// NIC MAC, its identity until it is named (#200). The one thing a boot
    /// claim reads from its body; `?mac=` works too.
    #[serde(default)]
    pub mac: Option<String>,
    /// For a boot claim of a name no host has: the machine's SMBIOS serial,
    /// which finds the host it already is when an operator made that serial
    /// one of its aliases (#204). Never used to make a host.
    #[serde(default)]
    pub serial: Option<String>,
    /// A boot claim's agent, as it describes itself (stormbootx#90): kept in
    /// the host's last-claim record (#177), bounded.
    #[serde(default)]
    pub agent: Option<serde_json::Value>,
    /// A boot claim's firmware inventory (stormbootx#20): kept the same way.
    #[serde(default)]
    pub inventory: Option<serde_json::Value>,
    /// A boot claim's image (#497): `maint` answers a clone of
    /// `boothost/maint`'s target for this host (stormbootx's `maint`
    /// command), not its own release. Absent: the host's own image.
    ///
    /// Or a media golden (#739, stormbootx#260): a sealed volume by its
    /// synonym key (`media/windows-server-iso:<ref>`) or id. The host gets a
    /// read-only clone of it as its first namespace (`medium`), with
    /// [`ClaimRequest::extra`] and [`ClaimRequest::target`] after it.
    #[serde(default)]
    pub image: Option<String>,
    /// With a media image (#739): more sealed goldens, each cloned writable
    /// for this boot (an answer drive), in order after the medium (`extra`).
    #[serde(default)]
    pub extra: Vec<String>,
    /// With a media image (#739): the volume an installer writes onto
    /// (`target`), last. Made empty on the first claim and the same one on
    /// every claim after, never released by one: what the boot installed is
    /// there to seal and adopt when it ends.
    #[serde(default)]
    pub target: Option<ClaimTarget>,
    /// The host NQN that will connect to the clone: it is served from that
    /// host's own subsystem, to that host alone (#210). Not read by a boot
    /// claim, which binds the clone to the boot host's own NQNs.
    #[serde(default)]
    pub host_nqn: Option<String>,
    /// Give that host a DH-HMAC-CHAP secret (returned in `attach`).
    #[serde(default)]
    pub dhchap: bool,
    /// Give that host a TLS PSK (returned as `tls_psk`), and refuse it in the
    /// clear from now on (#822).
    #[serde(default)]
    pub tls: bool,
}

/// The target of a media claim (#739).
#[derive(Debug, Clone, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct ClaimTarget {
    /// Its name. Default `<host>-target`.
    #[serde(default)]
    pub name: Option<String>,
    /// Its size when it is made (`64G`); ignored when it exists.
    pub size: String,
}

/// What a boot claim boots (#497, #739).
#[derive(Debug, Clone)]
enum ClaimImage {
    /// The host's own release.
    Own,
    /// The maintenance image.
    Maint,
    /// A media golden, extras and a target (#739).
    Media { image: String, extra: Vec<String>, target: Option<ClaimTarget> },
}

/// Who a claimed clone is served to (#210).
enum AttachFor<'a> {
    /// A boot host: its own subsystem, admitting the NQNs it presents.
    Boothost { name: &'a str, aliases: Vec<String> },
    /// A named host NQN.
    Host { nqn: &'a str, want: crate::mgmt::nvme_creds::Want },
    /// Nobody was named: only where the node admits any host.
    Unnamed,
}

#[derive(Debug, Deserialize, Default)]
pub struct ClaimQuery {
    /// Same as the body's `mac`, for a client that would rather not send one.
    #[serde(default)]
    pub mac: Option<String>,
}

fn yes() -> bool {
    true
}

/// When each claim clone was minted.
///
/// A machine claims **twice per boot**: stormbootx claims to load the kernel,
/// and the initramfs claims again because the firmware's block device ceased
/// to exist when the kernel started. The supersede path reads that second
/// claim as "this consumer is done with what it had" and releases the first
/// clone — while the machine is still attached to it. On an R230 that is a
/// boot loop, and the log shows it plainly: a clone hot-added and attached at
/// 15:09:15, released at 15:09:49 with the controller still connected (#97).
///
/// Ownership is what the other guards check — nothing else names it, it is not
/// sealed, it is a clone of this lineage. None of them ask whether it is *in
/// use*. And the target cannot answer it: one subsystem exposes every
/// namespace, so a connected controller sees all of them and "is this one
/// attached" is not a question NVMe can be asked here.
///
/// So age is the only signal, and the contract is explicit: a claim releases
/// the clone it supersedes **unless that clone is younger than the grace**.
/// Two claims within one boot are seconds apart; two boots are minutes. The
/// cost is at most one extra clone per boot cycle, collected by the next
/// boot — which is the right way round, since the alternative is pulling a
/// namespace out from under a machine that is booting on it.
static CLAIMED_AT: std::sync::OnceLock<
    std::sync::Mutex<std::collections::HashMap<VolumeId, std::time::Instant>>,
> = std::sync::OnceLock::new();

fn claims() -> &'static std::sync::Mutex<std::collections::HashMap<VolumeId, std::time::Instant>> {
    CLAIMED_AT.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()))
}

fn note_claim(id: VolumeId) {
    let mut m = claims().lock().unwrap();
    m.retain(|_, t| t.elapsed() < std::time::Duration::from_secs(3600));
    m.insert(id, std::time::Instant::now());
}

/// How long ago `id` was claimed, if within `grace` (`AppState::claim_grace`):
///
/// How long a fresh clone is protected from being released by the next claim.
///
/// Long enough to cover firmware handing over to the initramfs — seconds on
/// the machine this was measured on — with room for a slow POST. Short enough
/// that it never protects a clone from the *next boot*, which is what the
/// release is for.
fn claimed_within_grace(
    id: VolumeId,
    grace: std::time::Duration,
) -> Option<std::time::Duration> {
    let m = claims().lock().unwrap();
    m.get(&id).map(|t| t.elapsed()).filter(|e| *e < grace)
}

/// Every volume a claim clone of `syn` may descend from: what it names now
/// and everything it has named before.
fn lineage_of(syn: &synonym::Synonym, source: VolumeId) -> Vec<VolumeId> {
    std::iter::once(source)
        .chain(syn.history.iter().filter_map(|h| h.target.volume_id()))
        .collect()
}

/// Release a clone a newer claim superseded, if every guard allows it.
/// Returns whether it was released.
///
/// Deliberately timid, because the cost of being wrong is someone else's data.
/// Three things must all hold, and any of them failing means leaving it alone
/// and saying so:
///
/// * **nothing else names it** — another synonym pointing here is a reference
///   held by something that knows what it is doing;
/// * **it is not sealed** — a sealed volume is what clones descend *from*, and
///   nothing here should ever delete a golden;
/// * **it is a clone of the same source** — which is what makes it this claim
///   path's own leftover rather than a volume that merely had the name.
async fn release_superseded_clone(state: &Arc<AppState>, old: VolumeId, parents: &[VolumeId]) -> bool {
    // Still being booted from? A clone minted moments ago is the stage before
    // this one, not an abandoned predecessor.
    if let Some(age) = claimed_within_grace(old, state.claim_grace) {
        tracing::info!(
            volume = %old, age_secs = age.as_secs(),
            "not releasing a clone claimed {}s ago - the machine that claimed it is \
             probably still attached (#97)",
            age.as_secs()
        );
        return false;
    }
    {
        let store = state.synonyms.read().await;
        let named_by = store.pointing_at(&old);
        if !named_by.is_empty() {
            tracing::debug!(volume = %old, "superseded clone is still named; leaving it");
            return false;
        }
    }
    {
        let vm = state.volume_manager.lock().await;
        if vm.is_sealed(&old) {
            tracing::warn!(volume = %old, "refusing to release a sealed volume");
            return false;
        }
        // A clone of *anything this name has ever pointed at*, not only what
        // it points at now. Moving a machine to a new image is exactly when
        // the old clone becomes garbage, and requiring the current golden
        // meant that case — the one that matters — was the one skipped.
        let parent = vm.parent(&old);
        let ours = parent.is_some_and(|p| parents.contains(&p));
        if !ours {
            tracing::debug!(
                volume = %old,
                "superseded volume is not a clone of anything this name has named; leaving it"
            );
            return false;
        }
    }

    // Its export goes first: an export outliving its volume is a namespace
    // that answers for nothing.
    {
        // Out of its host's subsystem too (#210): the host keeps the
        // subsystem, and finds its new clone there.
        crate::mgmt::nvme_hosts::detach(state, old.0, None, crate::mgmt::nvme_hosts::Release::All).await;
        let ids: Vec<uuid::Uuid> = state
            .exports
            .read()
            .await
            .iter()
            .filter(|e| e.volume_id == old.0)
            .map(|e| e.id)
            .collect();
        for id in ids {
            super::exports::drop_export(state, id).await;
        }
    }

    let mut vm = state.volume_manager.lock().await;
    match vm.delete_volume(old).await {
        Ok(()) => {
            tracing::info!(volume = %old, "released the clone this claim superseded");
            true
        }
        Err(e) => {
            tracing::warn!(volume = %old, "could not release superseded clone: {e}");
            false
        }
    }
}

/// The tuple an initiator needs, for a volume this node serves.
///
/// Null rather than absent when there is no NVMe-oF target running: a caller
/// that asked for somewhere to attach should be told plainly that there is
/// nowhere, not left to infer it from a missing field.
async fn attach_info(state: &Arc<AppState>, volume: VolumeId, to: AttachFor<'_>) -> serde_json::Value {
    {
        use crate::target::nvmeof::HostAccess;
        let pol = crate::mgmt::nvme_hosts::policy(state);
        let target = state.nvmeof_target.read().await.as_ref().cloned();
        let tuple = |nqn: &str, port: u16, nsid: u32| {
            let hosts = state.config.data_hosts("0.0.0.0");
            let mut v = json!({
                "protocol": "nvme-tcp",
                "address": hosts[0],
                "port": port,
                "nqn": nqn,
                "nsid": nsid,
                "uri": format!("nvme-tcp://{}:{port}/{nqn}?nsid={nsid}", hosts[0]),
            });
            add_paths(&mut v, &hosts, port, &format!("{nqn}?nsid={nsid}"));
            v
        };
        // The hosts this clone may be reached by, when the claim says.
        let named: Option<Vec<String>> = match &to {
            AttachFor::Boothost { name, aliases } => Some(pol.boothost_nqns(name, aliases)),
            AttachFor::Host { nqn, .. } => Some(vec![nqn.to_string()]),
            AttachFor::Unnamed => None,
        };
        match (&to, target.as_ref()) {
            // On the node's listener, in the host's own subsystem: the host
            // sees this clone and whatever else was attached to it, and no
            // other host sees any of it (#210).
            (AttachFor::Boothost { name, aliases }, Some(t)) => {
                return match crate::mgmt::nvme_hosts::attach_for_boothost(state, name, aliases, volume.0).await {
                    Ok((nqn, nsid, hosts)) => {
                        let mut v = tuple(&nqn, t.advertised().port(), nsid);
                        v["host_nqns"] = json!(hosts);
                        v
                    }
                    Err(e) => {
                        tracing::warn!(%volume, "boot claim: cannot serve the clone to {name}: {e}");
                        serde_json::Value::Null
                    }
                };
            }
            (AttachFor::Host { nqn, want }, Some(t)) => {
                return match crate::mgmt::nvme_hosts::attach_for_host(state, volume.0, nqn, false, *want, None).await {
                    Ok(a) => {
                        let mut v = tuple(&a.nqn, t.advertised().port(), a.nsid);
                        v["host_nqn"] = json!(a.host_nqn);
                        put_keys(&mut v, &a.keys);
                        v
                    }
                    Err(e) => {
                        tracing::warn!(%volume, "claim: cannot serve the clone to {nqn}: {e}");
                        serde_json::Value::Null
                    }
                };
            }
            _ => {}
        }
        // No shared listener. A subsystem of the volume's own, admitting the
        // named hosts — or, with nobody named, any host only where the node
        // says so.
        let access = match named {
            Some(hosts) => HostAccess::Hosts(hosts.into_iter().map(|h| (h, None)).collect()),
            None if pol.allow_any_host => HostAccess::Any,
            None => {
                tracing::warn!(
                    %volume,
                    "claim names no host and this node admits no unnamed host: the clone is not \
                     served (send host_nqn) (#210)"
                );
                return serde_json::Value::Null;
            }
        };
        // A subsystem of this volume's own, if it has one. The NQN carries
        // the volume uuid, so the address names what it serves: nothing to go
        // stale, and a deleted volume stops answering rather than resolving to
        // whatever inherited its namespace number. It is also the only form
        // that can describe a volume reachable by several paths, which is
        // where this is going (#98).
        // Give it a subsystem of its own if it has not got one. A claim is
        // exactly the moment a volume acquires a consumer, so it is the right
        // moment to start serving it under its own name.
        // Its host's keys first, held by this clone (#822); a boot host is
        // firmware, which has none.
        let boot = matches!(to, AttachFor::Boothost { .. });
        let want = match &to {
            AttachFor::Host { want, .. } => *want,
            _ => Default::default(),
        };
        let keys = crate::mgmt::nvme_creds::wanted(state, want).and_then(|w| match &to {
            AttachFor::Host { nqn, .. } => {
                crate::mgmt::nvme_creds::check_host_nqn(nqn)?;
                state.nvme_creds.issue(nqn, w, (w != Default::default()).then_some(volume.0))
            }
            AttachFor::Boothost { .. } => crate::mgmt::nvme_creds::firmware(state).map(|()| Default::default()),
            // A host enrolled here opens it with the key it has.
            AttachFor::Unnamed => Ok(Default::default()),
        });
        let keys = match keys {
            Ok(k) => k,
            Err(e) => {
                tracing::warn!(%volume, "claim: the clone is not served: {e}");
                return serde_json::Value::Null;
            }
        };
        let own = super::v1::ensure_volume_subsystem(state, volume.0, access, boot).await;
        if let Some((nqn, port)) = own {
            if !nqn.is_empty() {
                let hosts = state.config.data_hosts("0.0.0.0");
                let mut v = json!({
                    "protocol": "nvme-tcp",
                    "address": hosts[0],
                    "port": port,
                    "nqn": nqn,
                    // Always 1: the volume is the only namespace of its own
                    // subsystem, so the number carries no information and
                    // nothing can disagree about it.
                    "nsid": 1,
                    "uri": format!("nvme-tcp://{}:{port}/{nqn}", hosts[0]),
                });
                add_paths(&mut v, &hosts, port, &nqn);
                put_keys(&mut v, &keys);
                return v;
            }
        }

        // No subsystem of its own (nothing serving on this node): no
        // address. The shared subsystem's NSIDs were the other scheme, and a
        // claim is never served from it (#98).
        tracing::warn!(%volume, "claim: this node serves no per-volume subsystems; the clone is not served");
        serde_json::Value::Null
    }
}

/// The keys a claim's host was given, in its `attach`.
fn put_keys(v: &mut serde_json::Value, keys: &crate::mgmt::nvme_creds::Keys) {
    for (name, key) in [("dhchap_secret", &keys.dhchap_secret), ("tls_psk", &keys.tls_psk)] {
        if let Some(k) = key {
            v[name] = json!(k);
        }
    }
}

/// With several storage addresses (#90): `addresses` (every one) and
/// `uri_multipath` (`nvme-tcp://a:p,b:p/…`, what the engine's own initiator
/// opens). `address` and `uri` stay the first path, for callers that read
/// one (stormbootx).
fn add_paths(v: &mut serde_json::Value, hosts: &[String], port: u16, rest: &str) {
    if hosts.len() < 2 {
        return;
    }
    let bracket = |h: &str| if h.contains(':') { format!("[{h}]") } else { h.to_string() };
    v["addresses"] = json!(hosts.iter().map(|h| json!({"address": h, "port": port})).collect::<Vec<_>>());
    let paths: Vec<String> = hosts.iter().map(|h| format!("{}:{port}", bracket(h))).collect();
    v["uri_multipath"] = json!(format!("nvme-tcp://{}/{rest}", paths.join(",")));
}

/// `POST /api/v1/synonyms/{ns}/{name}/claim` — take a writable clone of what
/// a name points at.
///
/// **You write to a clone, never to the golden.** A golden is the master copy
/// and is sealed, so what a consumer wants from a name is not the volume it
/// resolves to but a copy-on-write clone of it: its own filesystem identity,
/// its own divergence, costing nothing until written. This is that in one
/// call — resolve, clone, and (optionally) bind a name to the clone in the
/// caller's own namespace, which is how one golden ends up behind many
/// consumers each holding a name of their own.
async fn claim(state: Arc<AppState>, namespace: &str, name: &str, req: ClaimRequest, reached: Option<String>) -> Response {
    // A machine claiming its boot image is the one caller that arrives with
    // no credential, so its claim is a different, narrower verb (#107).
    if namespace == BOOTHOST_NS {
        let extra = (
            synonym::claim_extra("agent", req.agent.clone()),
            synonym::claim_extra("inventory", req.inventory.clone()),
        );
        // On a task of its own (#424): a machine that stops waiting (the
        // initramfs gives an attempt a bound) must not cut a claim off
        // between its clone and its record, leaving a clone nobody names.
        let vm = state.volume_manager.clone();
        let (name, mac, serial) = (name.to_string(), req.mac.clone(), req.serial.clone());
        let maint = match req.image.as_deref().map(str::trim) {
            None | Some("") => ClaimImage::Own,
            Some(i) if i.eq_ignore_ascii_case(MAINT_IMAGE) => ClaimImage::Maint,
            // A media golden (#739): a synonym key or a volume id.
            Some(i) if i.contains('/') || uuid::Uuid::parse_str(i).is_ok() => {
                ClaimImage::Media { image: i.to_string(), extra: req.extra.clone(), target: req.target.clone() }
            }
            Some(other) => {
                return ApiError::bad_request(format!(
                    "a boot claim's image is \"{MAINT_IMAGE}\", a media golden (`<namespace>/<name>` or a volume id), \
                     or absent (the host's own), not {other:?}"
                ))
            }
        };
        if !matches!(maint, ClaimImage::Media { .. }) && (!req.extra.is_empty() || req.target.is_some()) {
            return ApiError::bad_request(
                "`extra` and `target` go with a media image (#739): `\"image\": \"media/<name>:<ref>\"`".to_string(),
            );
        }
        let publish_state = state.clone();
        let claimed = crate::lockwatch::spawn_owing(
            async move { claim_boothost(state, &name, mac.as_deref(), serial.as_deref(), extra, maint, reached).await },
            move || async move {
                if let Err(e) = crate::volume::VolumeManager::persist_detached_checked(&vm).await {
                    tracing::error!("boot claim: its clones were not written to the volume metadata: {e}");
                }
                super::volumes::request_read_table_publish(publish_state).await;
            },
        );
        return match claimed.await {
            Ok(r) => r,
            Err(e) => ApiError::internal(format!("the claim stopped: {e}")),
        };
    }
    let found = state.synonyms.read().await.get(namespace, name).cloned();
    let Some(syn) = found else {
        return ApiError::not_found(format!("no synonym {}", synonym::key(namespace, name)));
    };
    let Some(source) = syn.target.volume_id() else {
        return ApiError::conflict(format!(
            "{} names storage on another node ({}); attach it, or import it here first",
            synonym::key(namespace, name),
            syn.target.as_str()
        ));
    };
    {
        let vm = state.volume_manager.lock().await;
        if vm.get_volume_handle(&source).is_none() {
            return ApiError::conflict(format!(
                "{} points at volume {source}, which is not on this node",
                synonym::key(namespace, name)
            ));
        }
        if !vm.is_sealed(&source) && !req.unsealed_ok {
            return ApiError::conflict(format!(
                "volume {source} is not sealed: a claim clones a golden, and an unsealed \
                 volume may be changing under the copy. Seal it, or claim with \
                 unsealed_ok=true and own the consistency question"
            ));
        }
    }

    let size = match super::fstemplates::resolve_size(&req.size, None) {
        Ok(s) => s,
        Err(e) => return ApiError::bad_request(e),
    };
    let clone_ns = req.namespace.as_deref().unwrap_or(namespace).to_string();
    let clone_name = req
        .name
        .clone()
        .unwrap_or_else(|| format!("{clone_ns}-{}", syn.name));
    // The clone this one replaces, found by name rather than by whether the
    // caller asked for a synonym.
    //
    // A claim's clone is named `<namespace>-<name>` deterministically, so the
    // volume already carrying that name *is* this consumer's previous clone.
    // Looking it up here rather than inside the naming branch is the whole
    // fix: the boot path claims with an empty body, so it never took that
    // branch, never computed a predecessor, and left one clone behind on
    // every boot. Thirteen accumulated behind a single service tag on forge
    // before a machine had even finished booting once (#94).
    let predecessor: Option<VolumeId> = {
        let vm = state.volume_manager.lock().await;
        vm.find_volume(&clone_name).await
    };

    let mut spec = crate::fs::template::CloneSpec::new(&clone_name);
    spec.size_bytes = size;
    spec.label = req.label.clone();
    spec.verify = req.verify;
    let cloned = if req.unsealed_ok {
        crate::fs::template::clone_volume_unsealed_ok(&state.volume_manager, source, &spec).await
    } else {
        crate::fs::template::clone_volume(&state.volume_manager, source, &spec).await
    };
    let c = match cloned {
        Ok(c) => c,
        Err(e) => return super::fstemplates::err(e),
    };

    // Bind a name to the clone when one was asked for. A claim that hands
    // back only a uuid puts the caller back where it started: holding an id
    // it has to remember for itself.
    // What this consumer's name pointed at before, so the clone it is about to
    // stop naming can be released instead of leaked.
    let mut superseded: Option<VolumeId> = None;
    let bound = match &req.name {
        _ if req.namespace.is_none() && req.name.is_none() => None,
        _ => {
            let mut store = state.synonyms.write().await;
            let target = Target::Volume { id: c.volume_id };
            superseded = store
                .get(&clone_ns, &clone_name)
                .and_then(|s| s.target.volume_id());
            match store.create(&clone_ns, &clone_name, target.clone(), syn.label.clone(), None) {
                Ok(s) => Some(s.clone()),
                // A consumer claiming again is re-pointing its own name at
                // its new clone, which is the normal second claim.
                Err(SynonymError::Exists(_)) => {
                    store.repoint(&clone_ns, &clone_name, target, syn.label.clone()).ok().cloned()
                }
                Err(e) => return err(e),
            }
        }
    };

    // A claim mints a clone, and re-claiming re-points the consumer's own name
    // at the new one — which left the previous clone alive and named by
    // nothing. It is invisible: it costs almost no space, because it shares
    // every extent with the golden, so nothing runs short and nothing
    // complains. Thirty-five of them accumulated behind one service tag before
    // anyone looked.
    //
    // A consumer re-claiming is saying it is done with what it had.
    // `superseded` is what the consumer's own synonym pointed at; `predecessor`
    // is what carried the clone name. They are the same volume whenever both
    // exist — the second is simply the one the boot path can see.
    if let Some(old) = superseded.or(predecessor).filter(|o| *o != c.volume_id) {
        let _ = release_superseded_clone(&state, old, &lineage_of(&syn, source)).await;
    }

    // Export the clone and hand back the tuple that reaches it.
    //
    // A claim that returns only an id is not something firmware can act on: it
    // knows a volume exists somewhere and still has to be told where. That is a
    // second request, from a client whose whole state machine is "get an
    // address, attach it, boot" — and a window in which the claim is held and
    // nothing is served. sbregistry's `/v1/clones/claim` has always answered
    // with attach info for exactly this reason; this now matches it.
    //
    // Reusing an existing export rather than minting a second one matters: the
    // nsid is part of the address, and handing out a new one for a volume that
    // already has an address would change it under whoever holds the old one.
    note_claim(c.volume_id);
    let to = match req.host_nqn.as_deref().filter(|h| !h.trim().is_empty()) {
        Some(nqn) => AttachFor::Host { nqn, want: crate::mgmt::nvme_creds::Want { dhchap: req.dhchap, tls: req.tls } },
        None => AttachFor::Unnamed,
    };
    let attach = attach_info(&state, c.volume_id, to).await;

    let mut out = json!({
        "claimed_from": {
            "synonym": synonym::key(namespace, name),
            "version": syn.version,
            "volume": source.0,
        },
        "volume": {
            "id": c.volume_id.0,
            "name": clone_name,
            "size_bytes": c.size_bytes,
            "fs_uuid": c.fs_uuid,
            "sealed": false,
            "access": "rw",
        },
        "attach": attach,
    });
    if let Some(b) = bound {
        out["synonym"] = body(&state, &b, None).await;
    }
    (StatusCode::CREATED, Json(out)).into_response()
}

pub use crate::volume::synonym::{BOOTHOST_NS, DEFAULT_HOST, HOSTGOLDEN_NS};

/// In the `boothost` and `hostgolden` namespaces a name may be a host's
/// alias — its serial, a MAC, a former name — and means that host (#199).
/// Everywhere else a name is itself.
async fn canonical(state: &AppState, namespace: &str, name: &str) -> String {
    if namespace != BOOTHOST_NS && namespace != HOSTGOLDEN_NS {
        return name.to_string();
    }
    state.synonyms.read().await.host_of(name).unwrap_or_else(|| name.to_string())
}

/// Which host a claim is for, one claim at a time: a name, MAC or serial
/// resolves to a host (and a new one is made) here, and nowhere else.
static BOOT_CLAIMS: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// One claim at a time per host: two claims for one host must not each mint
/// a host golden or release the clone the other just made. Claims for
/// different machines run at once (#424): one lock for every claim made a
/// machine wait for every other machine's clones, and two first boots on
/// forge's disk took the second past the initramfs's wait.
fn host_claim_lock(host: &str) -> Arc<tokio::sync::Mutex<()>> {
    static LOCKS: std::sync::Mutex<Option<std::collections::HashMap<String, Arc<tokio::sync::Mutex<()>>>>> =
        std::sync::Mutex::new(None);
    let mut locks = LOCKS.lock().unwrap_or_else(|e| e.into_inner());
    locks.get_or_insert_with(Default::default).entry(host.to_ascii_lowercase()).or_default().clone()
}

/// `POST /api/v1/synonyms/boothost/<tag>/claim` — what a machine boots, and
/// the one thing on this API that needs no credential (#107).
///
/// Firmware has nowhere to keep a token, so this verb has to be safe to leave
/// open, and it is made safe by what it *cannot* do. It takes no options —
/// the body is ignored — and it can only ever hand tag X a fresh clone of X's
/// own golden:
///
/// 1. **The assignment** is `boothost/<tag>`, which only an authenticated
///    caller (stormcentral) can set. A tag seen for the first time takes what
///    `boothost/default` names, and is pinned to it: moving the default later
///    does not move a machine that already has an image.
/// 2. **The host's golden** is `hostgolden/<tag>`: a sealed copy-on-write
///    clone of the assignment, owned by the tag — metadata only, costing
///    nothing until the assignment changes. It is reused for as long as the
///    assignment stays put; a re-point makes a new one, and the old one goes
///    once nothing is cloned from it.
/// 3. **The boot clone** is a fresh clone of the host's golden, every time,
///    and the previous boot's is released. Nothing written to the image
///    survives a reboot; a machine's state lives in its data volumes.
///
/// So the worst a caller that is not machine X can do by claiming as X is get
/// X's image — which is what "the tag is the binding" means until a claim is
/// bound to the host itself (stormcos#35).
///
/// **Universal boot (#200).** A machine with no name of its own claims
/// `boothost/default` and says which machine it is with its first NIC's MAC
/// (`?mac=` or `{"mac": …}` — the one thing a boot claim reads). The MAC is
/// the host it is an alias of, once the machine has been named; until then it
/// is the provisional host `mac-<hex>`, made on the first claim with the MAC
/// as its alias. Either way it is then an ordinary host: its own sealed
/// golden, a copy-on-write clone of the default release it was pinned to,
/// never another machine's. A claim of `boothost/default` with no MAC is
/// refused — tag `default` would be one boot clone for every machine, each
/// claim releasing the clone the last machine is running on.
async fn claim_boothost(
    state: Arc<AppState>,
    claimed_as: &str,
    mac: Option<&str>,
    serial: Option<&str>,
    (agent, inventory): (Option<serde_json::Value>, Option<serde_json::Value>),
    maint: ClaimImage,
    reached: Option<String>,
) -> Response {
    // Where a claim's time goes (#424), said once per claim.
    let mut timing = ClaimTiming::start();
    let by_default = claimed_as.eq_ignore_ascii_case(DEFAULT_HOST);
    // `boothost/maint` is the maintenance image (#497), not a machine: it is
    // claimed with `"image": "maint"` under the machine's own name.
    if !by_default && synonym::is_reserved_host(claimed_as) {
        return ApiError::bad_request(format!(
            "{} is the maintenance image, not a host: a machine claims it as itself with {{\"image\": \"{MAINT_IMAGE}\"}}",
            synonym::key(BOOTHOST_NS, claimed_as)
        ));
    }
    let resolving = BOOT_CLAIMS.lock().await;
    let mut named_claim: Option<synonym::NamedClaim> = None;
    // The MAC the claim named, as named, for its record (#456): below, `mac`
    // becomes the one a new host is given as its alias, or none.
    let claim_mac = mac.map(|m| m.trim().to_string()).filter(|m| !m.is_empty());
    let (tag, mac, new_machine) = if by_default {
        let Some(mac) = mac.filter(|m| !m.trim().is_empty()) else {
            return ApiError::bad_request(format!(
                "a claim of {} must carry the machine's MAC (?mac= or {{\"mac\": …}}): \
                 every machine booting the default gets a clone of its own",
                synonym::key(BOOTHOST_NS, DEFAULT_HOST)
            ));
        };
        // A serial counts only when an operator made it an alias (#202, B).
        let made = state.synonyms.write().await.default_claim_host(mac, serial);
        match made {
            Ok((host, made, by)) => {
                if made {
                    tracing::info!(mac, host, "a machine nobody has named booted the default");
                }
                if by == Some("serial") {
                    tracing::info!(mac, host, "a default claim found its host by the serial alias; the MAC is now an alias too (#202)");
                }
                (host, Some(synonym::normalize_alias(mac)), made)
            }
            Err(e) => return err(e),
        }
    } else {
        // A name from DNS (#204): the machine may already be a host under
        // another name — its MAC's, or its serial's when that is an alias.
        let resolved = state.synonyms.write().await.resolve_named_claim(claimed_as, mac, serial);
        match resolved {
            Ok((host, how)) => {
                match &how {
                    synonym::NamedClaim::Renamed { from, by } => {
                        tracing::info!(host, from, by, "a machine claimed by a name of its own: renamed from its provisional one");
                        crate::mgmt::install_config::rename(&state, from, &host);
                    }
                    synonym::NamedClaim::Aliased { name, by } => {
                        tracing::info!(host, name, by, "a machine claimed by a second name: kept its own, the new one is an alias")
                    }
                    _ => {}
                }
                let new_mac = match &how {
                    synonym::NamedClaim::New { mac } => mac.clone(),
                    _ => None,
                };
                named_claim = Some(how);
                (host, new_mac, false)
            }
            Err(e) => return err(e),
        }
    };
    let tag = tag.as_str();
    let this_host = host_claim_lock(tag);
    drop(resolving);
    let _one_at_a_time = this_host.lock().await;
    timing.step("wait");
    // Every name this host has had: its clones and goldens carry the name
    // they were made under, and a rename must not strand them (#199).
    let mut host = state.synonyms.read().await.host(tag);
    let names: Vec<String> = std::iter::once(tag.to_string())
        .chain(host.iter().flat_map(|h| h.former_names.iter().cloned()))
        .collect();

    // The maintenance image (#497): a clone of its own, nothing of the host's
    // own boot touched.
    if let ClaimImage::Media { image, extra, target } = maint {
        return claim_media(
            &state,
            tag,
            claimed_as,
            host.as_ref(),
            &names,
            (claim_mac, mac, new_machine),
            (agent, inventory),
            timing,
            reached.as_deref(),
            (&image, &extra, target.as_ref()),
        )
        .await;
    }
    if matches!(maint, ClaimImage::Maint) {
        return claim_maint(&state, tag, claimed_as, host.as_ref(), &names, (claim_mac, mac, new_machine), (agent, inventory), timing, reached.as_deref()).await;
    }

    // 0. A boot override for this machine (#354): stormipmi's, read here.
    let agent_name = agent.as_ref().and_then(|a| a.get("name")).and_then(|n| n.as_str()).map(str::to_string);
    let from_initramfs = agent_name.as_deref() == Some(crate::mgmt::boot_override::INITRAMFS_AGENT);
    let mut ov = if crate::mgmt::boot_override::configured(&state) {
        match crate::mgmt::boot_override::fetch(&state, tag).await {
            Ok(o) => o,
            Err(e) => {
                tracing::warn!(host = tag, "boot override not read: {e}; claiming as usual");
                None
            }
        }
    } else {
        None
    };
    if let Some(o) = ov.clone() {
        match o.action.as_str() {
            // Not booted while it stands; nothing reported (that would clear
            // a one-shot hold and let the next retry boot).
            "hold" => {
                tracing::info!(host = tag, id = %o.id, "boot override: hold - claim refused");
                return (
                    StatusCode::LOCKED,
                    Json(json!({
                        "error": format!("{tag} is held by a boot override ({}{})", o.by.as_deref().unwrap_or("?"),
                            o.reason.as_deref().map(|r| format!(": {r}")).unwrap_or_default()),
                        "code": 423,
                        "held": true,
                        "override": o,
                    })),
                )
                    .into_response();
            }
            "install" => {
                if let Err(why) = override_install(&state, tag, &o).await {
                    tracing::warn!(host = tag, id = %o.id, "boot override install not applied: {why}");
                    crate::mgmt::boot_override::report(&state, tag, &o.id, false, why);
                    ov = None;
                }
            }
            _ => {}
        }
        if let Some(o) = &ov {
            let applied = json!({
                "id": o.id, "action": o.action, "release": o.release, "by": o.by, "reason": o.reason,
                "applied_at": std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0),
            });
            state.synonyms.write().await.note_boot_override(tag, Some(applied));
        }
    }

    // 1. The assignment.
    let assignment = {
        let mut store = state.synonyms.write().await;
        match store.get(BOOTHOST_NS, tag).cloned() {
            Some(a) => a,
            None => {
                let Some(default) = store.get(BOOTHOST_NS, DEFAULT_HOST).cloned() else {
                    return ApiError::not_found(format!(
                        "no synonym {} and no {} to give a new machine",
                        synonym::key(BOOTHOST_NS, tag),
                        synonym::key(BOOTHOST_NS, DEFAULT_HOST)
                    ));
                };
                let why = format!(
                    "first claimed {}: pinned to {} v{}",
                    chrono_now(),
                    synonym::key(BOOTHOST_NS, DEFAULT_HOST),
                    default.version
                );
                let made = match store.create(BOOTHOST_NS, tag, default.target.clone(), default.label.clone(), Some(why)) {
                    Ok(s) => {
                        tracing::info!(tag, "new machine: {} pinned to the default image", s.name);
                        s.clone()
                    }
                    Err(e) => return err(e),
                };
                // A new host claimed by name with its MAC (#204): the MAC is
                // its alias, so the next claim by MAC or by default finds it.
                if let (false, Some(m)) = (by_default, mac.as_deref()) {
                    match store.set_aliases(tag, &[m.to_string()]) {
                        Ok(h) => host = Some(h),
                        Err(e) => tracing::warn!(tag, mac = m, "the new host's MAC not kept as its alias: {e}"),
                    }
                }
                made
            }
        }
    };
    let Some(release) = assignment.target.volume_id() else {
        return ApiError::conflict(format!(
            "{} names storage on another node ({}); a machine's golden is made here, so \
             import it first",
            synonym::key(BOOTHOST_NS, tag),
            assignment.target.as_str()
        ));
    };
    {
        let vm = state.volume_manager.lock().await;
        if vm.get_volume_handle(&release).is_none() {
            return ApiError::conflict(format!(
                "{} points at volume {release}, which is not on this node",
                synonym::key(BOOTHOST_NS, tag)
            ));
        }
        if !vm.is_sealed(&release) {
            return ApiError::conflict(format!(
                "{} points at volume {release}, which is not sealed: a machine's image is \
                 made from a golden",
                synonym::key(BOOTHOST_NS, tag)
            ));
        }
    }

    // 2. The host's golden: this one while it still descends from the
    //    assignment, a new one when the assignment has moved.
    let previous = state.synonyms.read().await.get(HOSTGOLDEN_NS, tag).cloned();
    let current = {
        let vm = state.volume_manager.lock().await;
        previous
            .as_ref()
            .and_then(|p| p.target.volume_id())
            .filter(|g| vm.get_volume_handle(g).is_some())
            .filter(|g| vm.is_sealed(g) && vm.parent(g) == Some(release))
    };
    let (golden, minted) = match current {
        Some(g) => (g, false),
        None => {
            let name = format!("{HOSTGOLDEN_NS}-{tag}-v{}", assignment.version);
            let spec = crate::fs::template::CloneSpec::new(&name);
            let c = match crate::fs::template::clone_volume(&state.volume_manager, release, &spec).await {
                Ok(c) => c,
                Err(e) => return super::fstemplates::err(e),
            };
            if let Err(e) = crate::volume::VolumeManager::seal_volume_detached(&state.volume_manager, c.volume_id, None).await {
                return ApiError::internal(format!("sealing {name}: {e}"));
            }
            let target = Target::Volume { id: c.volume_id };
            let mut store = state.synonyms.write().await;
            let bound = if previous.is_some() {
                store.repoint(HOSTGOLDEN_NS, tag, target, assignment.label.clone()).map(|_| ())
            } else {
                store
                    .create(HOSTGOLDEN_NS, tag, target, assignment.label.clone(), Some(format!(
                        "the sealed golden {} boots from; kept by the engine",
                        synonym::key(BOOTHOST_NS, tag)
                    )))
                    .map(|_| ())
            };
            if let Err(e) = bound {
                return err(e);
            }
            tracing::info!(tag, golden = %c.volume_id, "made this machine's own golden from {release}");
            (c.volume_id, true)
        }
    };
    let hostgolden = state.synonyms.read().await.get(HOSTGOLDEN_NS, tag).cloned();
    timing.step(if minted { "host golden made" } else { "host golden" });

    // 3. A fresh boot clone, and every earlier one released (#127).
    //
    // Every volume of this name, not the first `find_volume` meets: releasing
    // one per claim let clones pile up whenever there were already several,
    // or the one it happened to find was inside the grace window — 60 of them
    // on forge. Each still goes through the guards: not claimed within the
    // grace (the live one of this boot), not named, not sealed, and a clone of
    // something this tag has booted.
    let clone_name = format!("{BOOTHOST_NS}-{tag}");
    let clone_names: Vec<String> = names.iter().map(|n| format!("{BOOTHOST_NS}-{n}")).collect();
    let predecessors: Vec<VolumeId> = super::volumes::current_inventory(&state).await
        .into_iter()
        .filter(|(_, name, _, _)| clone_names.contains(name))
        .map(|(id, ..)| id)
        .collect();
    let c = match crate::fs::template::clone_volume(
        &state.volume_manager,
        golden,
        &crate::fs::template::CloneSpec::new(&clone_name),
    )
    .await
    {
        Ok(c) => c,
        Err(e) => return super::fstemplates::err(e),
    };
    timing.step("boot clone");
    // What a claim makes for a host somebody created is theirs too (#422):
    // the boot clone, the host golden and its synonym, so they can remove
    // them as they removed the host's assignment.
    if let Some(owner) = crate::mgmt::creators::of(&state, &crate::mgmt::creators::host(tag)) {
        let mut cr = state.creators.lock().unwrap_or_else(|e| e.into_inner());
        cr.set(crate::mgmt::creators::volume(&c.volume_id.0), owner.clone());
        cr.set(crate::mgmt::creators::volume(&golden.0), owner.clone());
        cr.set(crate::mgmt::creators::synonym(HOSTGOLDEN_NS, tag), owner);
    }
    // What a boot clone of this machine may descend from: any golden it has
    // had, and — for clones made before host goldens existed — any release it
    // was assigned.
    let mut parents = lineage_of(&assignment, release);
    if let Some(h) = &hostgolden {
        parents.extend(lineage_of(h, golden));
    }
    let mut released = Vec::new();
    let mut kept = Vec::new();
    for old in predecessors.into_iter().filter(|o| *o != c.volume_id) {
        if release_superseded_clone(&state, old, &parents).await {
            released.push(old);
        } else {
            kept.push(old);
        }
    }
    let collected = collect_host_goldens(&state, tag, &names, golden).await;
    timing.step("released");

    note_claim(c.volume_id);
    // Under `install`, this clone is the install (#148); the reply tells the
    // initramfs, which takes the disk with force.
    let intent = {
        let mut store = state.synonyms.write().await;
        store.note_install_claim(tag, c.volume_id);
        store.host(tag).map(|h| h.intent).unwrap_or_default()
    };
    // The clone is served to this machine alone: the host NQNs its firmware
    // and initramfs present — `…:host-<name>` with the name this reply gives,
    // and the same for each alias and the tag it claimed as (#210).
    let mut bind_aliases: Vec<String> = host.as_ref().map(|h| h.aliases.clone()).unwrap_or_default();
    if claimed_as != tag {
        bind_aliases.push(claimed_as.to_string());
    }
    let attach = attach_info(&state, c.volume_id, AttachFor::Boothost { name: tag, aliases: bind_aliases }).await;
    timing.step("attach");
    // What stormcert's boot-chain attestation reads (#216): written here, by
    // the engine, from what it served; nothing in it comes from the caller
    // but the name it claimed as.
    let host_nqns: Vec<String> = attach
        .get("host_nqns")
        .and_then(|v| v.as_array())
        .map(|a| a.iter().filter_map(|n| n.as_str().map(str::to_string)).collect())
        .unwrap_or_default();
    // The claim record is a reader-visible completion marker. Publish the
    // clone first so a reader of last_claim can immediately resolve it.
    if let Err(e) = crate::volume::VolumeManager::persist_detached_checked(&state.volume_manager).await {
        return ApiError::internal(format!("boot claim: its clone metadata was not written: {e}"));
    }
    super::volumes::request_read_table_publish(state.clone()).await;
    state.synonyms.write().await.note_claim(
        tag,
        synonym::ClaimRecord {
            clone: c.volume_id,
            clone_name: clone_name.clone(),
            claimed_at: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0),
            claimed_as: claimed_as.to_string(),
            host_nqns,
            host_golden: golden,
            golden: release,
            assignment_version: assignment.version,
            agent,
            inventory,
            mac: claim_mac,
        },
    );
    // This machine's own credential for what a node may do to its own boot
    // (#247): re-point its boothost to a sealed volume, roll it back, set
    // its intent local. New at every claim; the last one is the one that
    // works. Handed only to the machine claiming, and kept hashed.
    let host_secret = state.synonyms.write().await.mint_host_secret(tag);
    // What the override makes of this boot (#354): `local` or `recovery` in
    // place of the intent, reported done by the boot's last claim.
    // `fresh` is `install` to the installer (#754): the boot agent has
    // wiped by now, and an initramfs before it writes no install ticket for
    // a word it does not know. `fresh: true` says which it was.
    let mut intent_word = if intent == BootIntent::Fresh { "install".to_string() } else { intent.as_str().to_string() };
    if let Some(o) = ov.as_ref().filter(|o| o.action == "local" || o.action == "recovery") {
        intent_word = o.action.clone();
        if from_initramfs {
            crate::mgmt::boot_override::report(&state, tag, &o.id, true, format!("{} served to {tag}", o.action));
            state.synonyms.write().await.note_boot_override(tag, None);
        }
    }
    // Its install-config (#459): to this host's own claim only, never logged.
    let install_config = crate::mgmt::install_config::for_claim(&state, tag);
    let out = json!({
        "intent": intent_word,
        "fresh": intent == BootIntent::Fresh,
        "override": ov,
        "host_secret": host_secret,
        // Where that secret is used (#524): the management API, whichever
        // port this claim came in on.
        "management_url": state.management_url(reached.as_deref()),
        "install_config": install_config.as_ref().map(|(_, t)| t),
        "install_config_sha256": install_config.as_ref().map(|(d, _)| d),
        // Forge's CA, apiserver and bootstrap token, for the node's
        // enrolment (#381): null when this forge holds none.
        "forge_trust": crate::mgmt::forge_trust::claim_answer(&state),
        // Who this is, and what the machine called itself: a serial or a MAC
        // resolves to the host it is an alias of (#199).
        "host": {
            "name": tag,
            "claimed_as": claimed_as,
            "aliases": host.as_ref().map(|h| h.aliases.clone()).unwrap_or_default(),
            // Booted the default under its MAC and not named yet (#200).
            "provisional": synonym::is_provisional(tag),
            "mac": mac,
            "new": new_machine,
            // How a claim by name found its host (#204).
            "resolved": match &named_claim {
                Some(synonym::NamedClaim::Renamed { from, by }) => json!({"renamed_from": from, "by": by}),
                Some(synonym::NamedClaim::Aliased { name, by }) => json!({"alias_added": name, "by": by}),
                Some(synonym::NamedClaim::New { .. }) => json!("new"),
                Some(synonym::NamedClaim::Known) => json!("known"),
                None => serde_json::Value::Null,
            },
        },
        "claimed_from": {
            "synonym": synonym::key(BOOTHOST_NS, tag),
            "version": assignment.version,
            "volume": golden.0,
            "release": release.0,
        },
        "host_golden": {
            "synonym": synonym::key(HOSTGOLDEN_NS, tag),
            "volume": golden.0,
            "minted": minted,
            "collected": collected.iter().map(|v| v.0).collect::<Vec<_>>(),
        },
        "volume": {
            "id": c.volume_id.0,
            "name": clone_name,
            "size_bytes": c.size_bytes,
            "fs_uuid": c.fs_uuid,
            "sealed": false,
            "access": "rw",
        },
        // Earlier boot clones of this tag: released now, or kept because a
        // guard held them (claimed within the grace, named, or not ours).
        "released": released.iter().map(|v| v.0).collect::<Vec<_>>(),
        "kept": kept.iter().map(|v| v.0).collect::<Vec<_>>(),
        "attach": attach,
    });
    timing.done(tag, claimed_as);
    let mut out = out;
    out["timing"] = timing.json();
    (StatusCode::CREATED, Json(out)).into_response()
}

/// The image a boot claim names for maintenance (#497), and the synonym that
/// points at it: `boothost/maint` (baremetalservices' ESP + UKI disk).
const MAINT_IMAGE: &str = synonym::MAINT_HOST;

/// A claim of the maintenance image (#497, stormbootx#167's `maint`): a clone
/// of `boothost/maint`'s sealed target for this host alone, `maint-<host>`,
/// its earlier ones released (two machines in maintenance never share one,
/// the #200 lesson). The host's own boot clone, host golden, assignment and
/// intent are left as they are; the reply's intent is `maint`.
#[allow(clippy::too_many_arguments)]
async fn claim_maint(
    state: &Arc<AppState>,
    tag: &str,
    claimed_as: &str,
    host: Option<&Host>,
    names: &[String],
    (claim_mac, mac, new_machine): (Option<String>, Option<String>, bool),
    (agent, inventory): (Option<serde_json::Value>, Option<serde_json::Value>),
    mut timing: ClaimTiming,
    reached: Option<&str>,
) -> Response {
    let Some(syn) = state.synonyms.read().await.get(BOOTHOST_NS, MAINT_IMAGE).cloned() else {
        return ApiError::not_found(format!(
            "no {} on this forge: the maintenance image is not set up",
            synonym::key(BOOTHOST_NS, MAINT_IMAGE)
        ));
    };
    let Some(image) = syn.target.volume_id() else {
        return ApiError::conflict(format!(
            "{} names storage on another node ({}); import the maintenance image here first",
            synonym::key(BOOTHOST_NS, MAINT_IMAGE),
            syn.target.as_str()
        ));
    };
    {
        let vm = state.volume_manager.lock().await;
        if vm.get_volume_handle(&image).is_none() || !vm.is_sealed(&image) {
            return ApiError::conflict(format!(
                "{} points at volume {image}, which is not a sealed volume on this node",
                synonym::key(BOOTHOST_NS, MAINT_IMAGE)
            ));
        }
    }
    let clone_name = format!("{MAINT_IMAGE}-{tag}");
    let clone_names: Vec<String> = names.iter().map(|n| format!("{MAINT_IMAGE}-{n}")).collect();
    let predecessors: Vec<VolumeId> = super::volumes::current_inventory(state).await
        .into_iter()
        .filter(|(_, name, _, _)| clone_names.contains(name))
        .map(|(id, ..)| id)
        .collect();
    let c = match crate::fs::template::clone_volume(
        &state.volume_manager,
        image,
        &crate::fs::template::CloneSpec::new(&clone_name),
    )
    .await
    {
        Ok(c) => c,
        Err(e) => return super::fstemplates::err(e),
    };
    timing.step("maint clone");
    if let Some(owner) = crate::mgmt::creators::of(state, &crate::mgmt::creators::host(tag)) {
        state
            .creators
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .set(crate::mgmt::creators::volume(&c.volume_id.0), owner);
    }
    let parents = lineage_of(&syn, image);
    let (mut released, mut kept) = (Vec::new(), Vec::new());
    for old in predecessors.into_iter().filter(|o| *o != c.volume_id) {
        if release_superseded_clone(state, old, &parents).await {
            released.push(old);
        } else {
            kept.push(old);
        }
    }
    timing.step("released");
    note_claim(c.volume_id);
    let mut bind_aliases: Vec<String> = host.map(|h| h.aliases.clone()).unwrap_or_default();
    if claimed_as != tag {
        bind_aliases.push(claimed_as.to_string());
    }
    let attach = attach_info(state, c.volume_id, AttachFor::Boothost { name: tag, aliases: bind_aliases }).await;
    timing.step("attach");
    let host_nqns: Vec<String> = attach
        .get("host_nqns")
        .and_then(|v| v.as_array())
        .map(|a| a.iter().filter_map(|n| n.as_str().map(str::to_string)).collect())
        .unwrap_or_default();
    // What this machine booted, for its record and its attestation (#216):
    // the maintenance image, which is the clone's parent.
    state.synonyms.write().await.note_claim(
        tag,
        synonym::ClaimRecord {
            clone: c.volume_id,
            clone_name: clone_name.clone(),
            claimed_at: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0),
            claimed_as: claimed_as.to_string(),
            host_nqns,
            host_golden: image,
            golden: image,
            assignment_version: syn.version,
            agent,
            inventory,
            mac: claim_mac,
        },
    );
    let host_secret = state.synonyms.write().await.mint_host_secret(tag);
    tracing::info!(host = tag, clone = %c.volume_id, "maintenance image claimed (#497)");
    let mut out = json!({
        "intent": MAINT_IMAGE,
        "image": MAINT_IMAGE,
        "host_secret": host_secret,
        "management_url": state.management_url(reached),
        "forge_trust": crate::mgmt::forge_trust::claim_answer(state),
        "host": {
            "name": tag,
            "claimed_as": claimed_as,
            "aliases": host.map(|h| h.aliases.clone()).unwrap_or_default(),
            "provisional": synonym::is_provisional(tag),
            "mac": mac,
            "new": new_machine,
        },
        "claimed_from": {
            "synonym": synonym::key(BOOTHOST_NS, MAINT_IMAGE),
            "version": syn.version,
            "volume": image.0,
            "release": image.0,
        },
        "volume": {
            "id": c.volume_id.0,
            "name": clone_name,
            "size_bytes": c.size_bytes,
            "fs_uuid": c.fs_uuid,
            "sealed": false,
            "access": "rw",
        },
        "released": released.iter().map(|v| v.0).collect::<Vec<_>>(),
        "kept": kept.iter().map(|v| v.0).collect::<Vec<_>>(),
        "attach": attach,
    });
    timing.done(tag, claimed_as);
    out["timing"] = timing.json();
    (StatusCode::CREATED, Json(out)).into_response()
}

/// A sealed volume a media claim names (#739): a synonym key
/// (`media/<name>:<ref>`) or an id, sealed and on this node.
async fn sealed_named(state: &Arc<AppState>, key: &str) -> Result<VolumeId, Response> {
    let id = match uuid::Uuid::parse_str(key.trim()) {
        Ok(u) => VolumeId(u),
        Err(_) => {
            let (ns, name) = synonym::split(key.trim());
            let target = state.synonyms.read().await.get(&ns, &name).map(|s| s.target.clone());
            match target {
                None => return Err(ApiError::not_found(format!("no {} on this node", synonym::key(&ns, &name)))),
                Some(t) => match t.volume_id() {
                    Some(v) => v,
                    None => {
                        return Err(ApiError::conflict(format!(
                            "{} names storage on another node ({}): import it here first",
                            synonym::key(&ns, &name),
                            t.as_str()
                        )))
                    }
                },
            }
        }
    };
    let vm = state.volume_manager.lock().await;
    if vm.get_volume_handle(&id).is_none() || !vm.is_sealed(&id) {
        return Err(ApiError::conflict(format!("{key} is volume {id}, which is not a sealed volume on this node")));
    }
    Ok(id)
}

/// The volume names a media claim of `host` makes (#739): its medium and
/// its extras, released when a later claim of the host makes new ones.
fn media_clone_names(host: &str, extras: usize) -> Vec<String> {
    std::iter::once(format!("media-{host}")).chain((0..extras).map(|i| format!("media-{host}-extra{i}"))).collect()
}

/// A boot claim of a media golden (#739, stormbootx#260; owner: "Iso can be a
/// golden … letting our infra boot it"). The host's own subsystem gets, in
/// order:
///
/// 1. `medium`: a clone of the golden, read-only (an install medium);
/// 2. `extra`: a writable clone of each golden in `extra` (an answer drive);
/// 3. `target`: the volume the installer writes, made empty on the first
///    claim and kept: every later claim attaches the same one, and none
///    releases it, so it is there to seal and adopt when the bake ends.
///
/// The answer's `namespaces` lists them in that order, each with its own
/// `attach`; `volume` and `attach` are the medium's, as every claim answers.
/// The clones of an earlier media claim of this host are released as
/// superseded, by the same guards as a host's own clones.
#[allow(clippy::too_many_arguments)]
async fn claim_media(
    state: &Arc<AppState>,
    tag: &str,
    claimed_as: &str,
    host: Option<&Host>,
    names: &[String],
    (claim_mac, mac, new_machine): (Option<String>, Option<String>, bool),
    (agent, inventory): (Option<serde_json::Value>, Option<serde_json::Value>),
    mut timing: ClaimTiming,
    reached: Option<&str>,
    (image_key, extra_keys, target): (&str, &[String], Option<&ClaimTarget>),
) -> Response {
    if extra_keys.len() > 8 {
        return ApiError::bad_request(format!("{} extra volumes: at most 8", extra_keys.len()));
    }
    let image = match sealed_named(state, image_key).await {
        Ok(v) => v,
        Err(r) => return r,
    };
    let mut extras = Vec::with_capacity(extra_keys.len());
    for k in extra_keys {
        match sealed_named(state, k).await {
            Ok(v) => extras.push(v),
            Err(r) => return r,
        }
    }
    // The target, made or found before anything is cloned: a target that
    // cannot be had is refused with nothing left behind.
    let target_name = target.map(|t| t.name.clone().unwrap_or_else(|| format!("{tag}-target")));
    let mut target_made = false;
    let target_id: Option<VolumeId> = match (target, target_name.as_deref()) {
        (Some(t), Some(name)) => {
            if name.is_empty() || name.len() > 64 || !name.chars().all(|c| c.is_ascii_alphanumeric() || "._-".contains(c)) {
                return ApiError::bad_request(format!("target name {name:?}: 1 to 64 of [A-Za-z0-9._-]"));
            }
            let handles: Vec<_> = {
                let vm = state.volume_manager.lock().await;
                vm.volume_ids().into_iter().filter_map(|id| vm.get_volume_handle(&id).map(|h| (id, h))).collect()
            };
            let mut existing = None;
            for (id, handle) in handles {
                if handle.name().await == name {
                    existing = Some((id, handle.is_sealed()));
                    break;
                }
            }
            match existing {
                Some((_, true)) => {
                    return ApiError::conflict(format!(
                        "target {name} is sealed (a finished bake): name a new target"
                    ))
                }
                Some((id, false)) => Some(id),
                None => {
                    let size = match crate::mgmt::config::parse_size(&t.size) {
                        Ok(n) if n > 0 => n,
                        Ok(_) => return ApiError::bad_request("target size must be more than 0".to_string()),
                        Err(e) => return ApiError::bad_request(format!("target size {:?}: {e}", t.size)),
                    };
                    let made = state
                        .volume_manager
                        .lock()
                        .await
                        .create_volume_with(name, size, crate::volume::CreateOptions::default())
                        .await;
                    match made {
                        Ok(id) => {
                            target_made = true;
                            Some(id)
                        }
                        Err(e) => return ApiError::conflict(format!("target {name}: {e}")),
                    }
                }
            }
        }
        _ => None,
    };
    timing.step("target");

    // The medium and the extras, each a clone of its own.
    let new_names = media_clone_names(tag, extras.len());
    let before: Vec<String> = names.iter().flat_map(|n| media_clone_names(n, 8)).collect();
    let predecessors: Vec<VolumeId> = super::volumes::current_inventory(state).await
        .into_iter()
        .filter(|(_, name, _, _)| before.contains(name))
        .map(|(id, ..)| id)
        .collect();
    let sources: Vec<VolumeId> = std::iter::once(image).chain(extras.iter().copied()).collect();
    let mut clones: Vec<crate::fs::template::CloneResult> = Vec::with_capacity(sources.len());
    for (src, name) in sources.iter().zip(&new_names) {
        match crate::fs::template::clone_volume(&state.volume_manager, *src, &crate::fs::template::CloneSpec::new(name)).await {
            Ok(c) => clones.push(c),
            Err(e) => return super::fstemplates::err(e),
        }
    }
    timing.step("media clones");
    // The medium is read-only: an install medium is read, never written.
    if let Some(h) = state.volume_manager.lock().await.get_volume_handle(&clones[0].volume_id) {
        h.set_access(crate::volume::metadata::Access::ReadOnly);
    }
    let owner = crate::mgmt::creators::of(state, &crate::mgmt::creators::host(tag));
    if let Some(owner) = owner {
        let mut cr = state.creators.lock().unwrap_or_else(|e| e.into_inner());
        for v in clones.iter().map(|c| c.volume_id).chain(target_id.filter(|_| target_made)) {
            cr.set(crate::mgmt::creators::volume(&v.0), owner.clone());
        }
    }
    let fresh: Vec<VolumeId> = clones.iter().map(|c| c.volume_id).collect();
    let (mut released, mut kept) = (Vec::new(), Vec::new());
    for old in predecessors.into_iter().filter(|o| !fresh.contains(o) && Some(*o) != target_id) {
        if release_superseded_clone(state, old, &sources).await {
            released.push(old);
        } else {
            kept.push(old);
        }
    }
    timing.step("released");
    for v in &fresh {
        note_claim(*v);
    }

    // Each in the host's own subsystem, in order.
    let mut bind_aliases: Vec<String> = host.map(|h| h.aliases.clone()).unwrap_or_default();
    if claimed_as != tag {
        bind_aliases.push(claimed_as.to_string());
    }
    let mut namespaces = Vec::new();
    let mut medium_attach = serde_json::Value::Null;
    let mut host_nqns: Vec<String> = Vec::new();
    let listed: Vec<(&'static str, VolumeId, String, u64, bool)> = {
        let vm = state.volume_manager.lock().await;
        let size = |v: &VolumeId| vm.get_volume_handle(v).map(|h| h.capacity_bytes()).unwrap_or(0);
        clones
            .iter()
            .enumerate()
            .map(|(i, c)| (if i == 0 { "medium" } else { "extra" }, c.volume_id, new_names[i].clone(), c.size_bytes, i == 0))
            .chain(target_id.map(|t| ("target", t, target_name.clone().unwrap_or_default(), size(&t), false)))
            .collect()
    };
    for (role, id, name, size_bytes, read_only) in listed {
        let attach = attach_info(state, id, AttachFor::Boothost { name: tag, aliases: bind_aliases.clone() }).await;
        if role == "medium" {
            medium_attach = attach.clone();
            host_nqns = attach
                .get("host_nqns")
                .and_then(|v| v.as_array())
                .map(|a| a.iter().filter_map(|n| n.as_str().map(str::to_string)).collect())
                .unwrap_or_default();
        }
        let mut v = json!({
            "role": role,
            "volume": {
                "id": id.0,
                "name": name,
                "size_bytes": size_bytes,
                "access": if read_only { "ro" } else { "rw" },
            },
            "attach": attach,
        });
        if role == "target" {
            v["volume"]["made"] = json!(target_made);
            v["volume"]["kept"] = json!(true);
        }
        namespaces.push(v);
    }
    timing.step("attach");
    let medium = &clones[0];
    state.synonyms.write().await.note_claim(
        tag,
        synonym::ClaimRecord {
            clone: medium.volume_id,
            clone_name: new_names[0].clone(),
            claimed_at: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0),
            claimed_as: claimed_as.to_string(),
            host_nqns,
            host_golden: image,
            golden: image,
            assignment_version: 0,
            agent,
            inventory,
            mac: claim_mac,
        },
    );
    let host_secret = state.synonyms.write().await.mint_host_secret(tag);
    tracing::info!(
        host = tag,
        medium = %medium.volume_id,
        extras = clones.len() - 1,
        target = ?target_id,
        "media golden {image_key} claimed (#739)"
    );
    let mut out = json!({
        "intent": "media",
        "image": image_key,
        "host_secret": host_secret,
        "management_url": state.management_url(reached),
        "forge_trust": crate::mgmt::forge_trust::claim_answer(state),
        "host": {
            "name": tag,
            "claimed_as": claimed_as,
            "aliases": host.map(|h| h.aliases.clone()).unwrap_or_default(),
            "provisional": synonym::is_provisional(tag),
            "mac": mac,
            "new": new_machine,
        },
        "claimed_from": { "synonym": image_key, "volume": image.0 },
        "volume": namespaces[0]["volume"].clone(),
        "attach": medium_attach,
        "namespaces": namespaces,
        "released": released.iter().map(|v| v.0).collect::<Vec<_>>(),
        "kept": kept.iter().map(|v| v.0).collect::<Vec<_>>(),
    });
    timing.done(tag, claimed_as);
    out["timing"] = timing.json();
    (StatusCode::CREATED, Json(out)).into_response()
}

/// A claim's steps and their times (#424): one line per claim, a warning
/// when it took long enough to matter to a booting machine. The persist the
/// request owes comes after (`lockwatch::track`) and is in the request line.
struct ClaimTiming {
    started: std::time::Instant,
    last: std::time::Instant,
    steps: Vec<(&'static str, std::time::Duration)>,
}

impl ClaimTiming {
    fn start() -> Self {
        let now = std::time::Instant::now();
        ClaimTiming { started: now, last: now, steps: Vec::new() }
    }

    fn step(&mut self, what: &'static str) {
        let now = std::time::Instant::now();
        self.steps.push((what, now - self.last));
        self.last = now;
    }

    /// In the reply: what the machine waited for, step by step (ms).
    fn json(&self) -> serde_json::Value {
        let mut steps = serde_json::Map::new();
        for (w, d) in &self.steps {
            steps.insert(w.replace(' ', "_"), json!(d.as_millis() as u64));
        }
        json!({"total_ms": self.started.elapsed().as_millis() as u64, "steps_ms": steps})
    }

    fn done(&self, host: &str, claimed_as: &str) {
        let total = self.started.elapsed();
        let steps: Vec<String> = self.steps.iter().map(|(w, d)| format!("{w} {} ms", d.as_millis())).collect();
        let steps = steps.join(", ");
        let ms = total.as_millis() as u64;
        if total >= std::time::Duration::from_secs(5) {
            tracing::warn!(host, claimed_as, ms, "boot claim took {ms} ms: {steps}");
        } else {
            tracing::info!(host, claimed_as, ms, "boot claim in {ms} ms: {steps}");
        }
    }
}

/// An `install` override (#354): `boothost/<tag>` pointed at the release it
/// names (kept, with history, so a rollback goes back), and the intent
/// `install`, so this claim and the boot's next one install it.
async fn override_install(state: &Arc<AppState>, tag: &str, o: &crate::mgmt::boot_override::Override) -> Result<(), String> {
    let version = o.release.clone().unwrap_or_default();
    let rel = super::releases::load(state)
        .await
        .into_iter()
        .find(|r| r.version == version)
        .ok_or_else(|| format!("no release {version} on this forge"))?;
    let target = Target::Volume { id: VolumeId(rel.volume_id) };
    let mut store = state.synonyms.write().await;
    match store.get(BOOTHOST_NS, tag).map(|s| s.target.clone()) {
        Some(t) if t == target => {}
        Some(_) => {
            store.repoint(BOOTHOST_NS, tag, target, Some(version.clone())).map_err(|e| e.to_string())?;
            tracing::info!(host = tag, release = %version, "boot override: boothost pointed at the release to install");
        }
        None => {
            let why = format!("boot override {}: install {version}", o.id);
            store.create(BOOTHOST_NS, tag, target, Some(version.clone()), Some(why)).map_err(|e| e.to_string())?;
        }
    }
    let intent = store.host(tag).map(|h| h.intent).unwrap_or_default();
    if !intent.is_install() {
        store.set_intent(tag, BootIntent::Install).map_err(|e| e.to_string())?;
    }
    Ok(())
}

/// Delete the host goldens a tag no longer uses: ones `hostgolden/<tag>` used
/// to name, that nothing is cloned from any more and no name points at. A
/// golden a boot clone still descends from stays until that clone is
/// released — at the next boot.
async fn collect_host_goldens(
    state: &Arc<AppState>,
    tag: &str,
    names: &[String],
    current: VolumeId,
) -> Vec<VolumeId> {
    let Some(h) = state.synonyms.read().await.get(HOSTGOLDEN_NS, tag).cloned() else {
        return Vec::new();
    };
    let prefixes: Vec<String> = names.iter().map(|n| format!("{HOSTGOLDEN_NS}-{n}-")).collect();
    let mut gone = Vec::new();
    for old in h.history.iter().filter_map(|p| p.target.volume_id()) {
        if old == current || gone.contains(&old) {
            continue;
        }
        if !state.synonyms.read().await.pointing_at(&old).is_empty() {
            continue;
        }
        let mut vm = state.volume_manager.lock().await;
        let Some(handle) = vm.get_volume_handle(&old) else { continue };
        // Only what this path made: sealed, named as a host golden of this
        // tag, and with nothing cloned from it.
        let named = handle.name().await;
        if !vm.is_sealed(&old) || !prefixes.iter().any(|p| named.starts_with(p)) || !vm.children(&old).is_empty() {
            continue;
        }
        match vm.delete_volume(old).await {
            Ok(()) => {
                tracing::info!(tag, volume = %old, "collected a host golden nothing uses");
                gone.push(old);
            }
            Err(e) => tracing::warn!(tag, volume = %old, "could not collect host golden: {e}"),
        }
    }
    gone
}

fn chrono_now() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    format!("at unix {secs}")
}

/// The name this request reached the node by.
fn reached_as(headers: &HeaderMap) -> Option<String> {
    headers.get(axum::http::header::HOST).and_then(|h| h.to_str().ok()).map(str::to_string)
}

async fn claim_one(
    State(state): State<Arc<AppState>>,
    Path(name): Path<String>,
    Query(q): Query<ClaimQuery>,
    headers: HeaderMap,
    body: Option<Json<ClaimRequest>>,
) -> Response {
    let mut req = body.map(|b| b.0).unwrap_or_default();
    req.mac = req.mac.or(q.mac);
    claim(state, DEFAULT_NAMESPACE, &name, req, reached_as(&headers)).await
}

async fn claim_two(
    State(state): State<Arc<AppState>>,
    Path((namespace, name)): Path<(String, String)>,
    Query(q): Query<ClaimQuery>,
    headers: HeaderMap,
    body: Option<Json<ClaimRequest>>,
) -> Response {
    let mut req = body.map(|b| b.0).unwrap_or_default();
    req.mac = req.mac.or(q.mac);
    claim(state, &namespace, &name, req, reached_as(&headers)).await
}

/// The intent routes live in the `boothost` namespace only.
fn boothost_only(namespace: &str) -> Result<(), Response> {
    if namespace == BOOTHOST_NS {
        Ok(())
    } else {
        Err(ApiError::not_found(format!(
            "a boot intent belongs to a machine: /api/v1/synonyms/{BOOTHOST_NS}/<name>/intent"
        )))
    }
}

/// A host's intent as it goes on the wire. The GET is open, so this says no
/// more than the claim beside it already does: the host's name and one word.
fn intent_body(h: &Host, asked_as: &str) -> serde_json::Value {
    let mut v = json!({
        "host": h.name,
        "intent": h.intent.as_str(),
        "updated_at": h.updated_at,
    });
    // How far the last install got (#220): laid, then booted.
    if let Some(p) = h.install_json() {
        v["install"] = p;
    }
    if !synonym::host_match_key(asked_as).eq(&synonym::host_match_key(&h.name)) {
        v["resolved_from"] = json!(asked_as);
    }
    v
}

/// `GET /api/v1/synonyms/boothost/<name>/intent` — what the machine's boot
/// agent does before it claims (#148, stormbootx#11): `install`, `local` or
/// `auto` (never set).
///
/// Open, like the claim: firmware reads it before it has any credential. The
/// name resolves the way a claim's does — a host's name, or an alias (its
/// serial, or a MAC in any spelling: a machine that booted the default reads
/// under its MAC's 12 hex digits). A machine nobody has heard of is a 404,
/// which stormbootx reads as `auto`.
async fn get_intent(
    State(state): State<Arc<AppState>>,
    Path((namespace, name)): Path<(String, String)>,
) -> Response {
    if let Err(r) = boothost_only(&namespace) {
        return r;
    }
    let found = {
        let store = state.synonyms.read().await;
        store.host_of(&name).and_then(|h| store.host(&h))
    };
    let Some(h) = found else {
        return err(SynonymError::NotFound(synonym::key(BOOTHOST_NS, &name)));
    };
    let mut v = intent_body(&h, &name);
    // A boot override (#354): what the firmware asks before it claims says
    // install or local as the override does; hold and recovery are the
    // claim's to answer.
    if crate::mgmt::boot_override::configured(&state) {
        match crate::mgmt::boot_override::fetch(&state, &h.name).await {
            Ok(Some(o)) => {
                if o.action == "install" || o.action == "local" {
                    v["intent"] = json!(o.action);
                }
                v["override"] = json!(o);
            }
            Ok(None) => {}
            Err(e) => tracing::warn!(host = %h.name, "boot override not read: {e}"),
        }
    }
    Json(v).into_response()
}

#[derive(Debug, Deserialize)]
pub struct IntentRequest {
    pub intent: String,
}

/// `PUT /api/v1/synonyms/boothost/<name>/intent {"intent": …}` — set it.
///
/// Needs the admin token when one is configured (`serve::api`): `install`
/// takes the machine's disk whatever it carries, its identity included. It
/// is one-shot — the node reports the install done and the engine sets
/// `local`.
async fn put_intent(
    State(state): State<Arc<AppState>>,
    Path((namespace, name)): Path<(String, String)>,
    cred: Option<axum::Extension<crate::mgmt::auth::HostCredential>>,
    Json(req): Json<IntentRequest>,
) -> Response {
    if let Err(r) = boothost_only(&namespace) {
        return r;
    }
    let intent: BootIntent = match req.intent.parse() {
        Ok(i) => i,
        Err(e) => return ApiError::bad_request(e),
    };
    // A machine's own host secret sets `local` and nothing else (#247):
    // `install` destroys the disk's identity, and stays the admin's.
    if let Some(axum::Extension(c)) = &cred {
        if intent != BootIntent::Local {
            return ApiError::forbidden(format!(
                "host {}: a host secret sets the intent local only; {} needs the admin token",
                c.host,
                intent.as_str()
            ));
        }
    }
    let set = state.synonyms.write().await.set_intent(&name, intent);
    match set {
        Ok(h) => {
            tracing::info!(host = %h.name, intent = intent.as_str(), "boot intent set");
            Json(intent_body(&h, &name)).into_response()
        }
        Err(e) => err(e),
    }
}

/// A refused command as the API answers it (#494).
fn command_refused(r: stormblock_nvmeof::command::Refused) -> Response {
    match r.status() {
        409 => ApiError::conflict(r.message().to_string()),
        _ => ApiError::bad_request(r.message().to_string()),
    }
}

/// `GET /api/v1/synonyms/boothost/<name>/command` — the machine's pending
/// command (#494, stormbootx#167), as it was put: stormbootx checks its
/// `sig`, the engine never does. Open, like the intent: stormbootx reads it
/// at every boot, before the intent, under the name the intent answered for
/// (a name or an alias). None pending is a 404 that says `next_id` (what a
/// signer signs for next) and the last result.
async fn get_command(
    State(state): State<Arc<AppState>>,
    Path((namespace, name)): Path<(String, String)>,
) -> Response {
    if let Err(r) = boothost_only(&namespace) {
        return r;
    }
    let got = state.synonyms.read().await.command_of(&name);
    match got {
        Ok((_, slot)) if slot.pending.is_some() => Json(slot.pending).into_response(),
        Ok((host, slot)) => (axum::http::StatusCode::NOT_FOUND, Json(slot.none_pending(&host))).into_response(),
        Err(e) => err(e),
    }
}

/// `PUT /api/v1/synonyms/boothost/<name>/command` — put the machine's next
/// command (#494): the admin's (`serve::api`: commands include `install` and
/// `format`). The id is minted when not given; one given must be above every
/// id the host has had.
async fn put_command(
    State(state): State<Arc<AppState>>,
    Path((namespace, name)): Path<(String, String)>,
    Json(req): Json<stormblock_nvmeof::command::CommandRequest>,
) -> Response {
    if let Err(r) = boothost_only(&namespace) {
        return r;
    }
    let put = state.synonyms.write().await.put_command(&name, req);
    match put {
        Ok(c) => {
            tracing::info!(host = %c.host, id = c.id, command = %c.command, by = %c.by, "boot command put");
            Json(c).into_response()
        }
        Err(Ok(r)) => command_refused(r),
        Err(Err(e)) => err(e),
    }
}

/// `POST /api/v1/synonyms/boothost/<name>/command/done {id, result}` — the
/// machine did it (#494). Open, like `installed`: it can only clear the
/// pending command it names and record its text; the id already done
/// answers again (stormbootx's "taken before").
async fn command_done(
    State(state): State<Arc<AppState>>,
    Path((namespace, name)): Path<(String, String)>,
    Json(req): Json<stormblock_nvmeof::command::DoneRequest>,
) -> Response {
    if let Err(r) = boothost_only(&namespace) {
        return r;
    }
    let done = state.synonyms.write().await.command_done(&name, req);
    match done {
        Ok(d) => {
            tracing::info!(host = %name, id = d.id, command = %d.command, "boot command done: {}", d.result.lines().next().unwrap_or(""));
            Json(d).into_response()
        }
        Err(Ok(r)) => command_refused(r),
        Err(Err(e)) => err(e),
    }
}

/// The host an install-config route names: a host forge knows, by its name
/// or an alias, in the `boothost` namespace.
async fn install_config_host(state: &AppState, namespace: &str, name: &str) -> Result<String, Response> {
    boothost_only(namespace)?;
    let store = state.synonyms.read().await;
    store.host_of(name).ok_or_else(|| err(SynonymError::NotFound(synonym::key(BOOTHOST_NS, name))))
}

fn install_config_body(host: &str, bytes: &[u8]) -> serde_json::Value {
    use sha2::Digest;
    json!({ "host": host, "bytes": bytes.len(), "sha256": hex::encode(sha2::Sha256::digest(bytes)) })
}

/// `PUT /api/v1/synonyms/boothost/<name>/install-config` — the machine's
/// install-config.yaml (#459), handed to it at its next claims and written
/// to `/state` by an install. The body is the YAML; the answer says how
/// many bytes and their sha256, never the content. Admin (`serve::api`).
async fn put_install_config(
    State(state): State<Arc<AppState>>,
    Path((namespace, name)): Path<(String, String)>,
    body: axum::body::Bytes,
) -> Response {
    let host = match install_config_host(&state, &namespace, &name).await {
        Ok(h) => h,
        Err(r) => return r,
    };
    match crate::mgmt::install_config::put(&state, &host, &body) {
        Ok(()) => {
            tracing::info!(host = %host, bytes = body.len(), "install-config kept for the host's claims");
            Json(install_config_body(&host, &body)).into_response()
        }
        Err(e) => ApiError::bad_request(e),
    }
}

/// `GET …/install-config` — the YAML forge keeps for the host (admin).
async fn get_install_config(
    State(state): State<Arc<AppState>>,
    Path((namespace, name)): Path<(String, String)>,
) -> Response {
    let host = match install_config_host(&state, &namespace, &name).await {
        Ok(h) => h,
        Err(r) => return r,
    };
    match crate::mgmt::install_config::get(&state, &host) {
        Some(b) => ([(axum::http::header::CONTENT_TYPE, "application/yaml")], b).into_response(),
        None => ApiError::not_found(format!("forge keeps no install-config for {host}")),
    }
}

/// `DELETE …/install-config` — forget it (admin). Idempotent.
async fn delete_install_config(
    State(state): State<Arc<AppState>>,
    Path((namespace, name)): Path<(String, String)>,
) -> Response {
    let host = match install_config_host(&state, &namespace, &name).await {
        Ok(h) => h,
        Err(r) => return r,
    };
    let removed = crate::mgmt::install_config::delete(&state, &host);
    Json(json!({ "host": host, "removed": removed })).into_response()
}

#[derive(Debug, Deserialize)]
pub struct InstalledRequest {
    /// The boot clone the node installed from — the `volume.id` of its claim.
    pub volume: String,
    /// `laid` (or absent: an engine from before #220) from the installer's
    /// successor once the disk is laid; `booted` from the first boot off it;
    /// `failed` when the install cannot finish (#574), with `reason`.
    #[serde(default)]
    pub stage: Option<String>,
    /// Why, with `failed` (#574).
    #[serde(default)]
    pub reason: Option<String>,
    /// Where the install's install-config came from (#459): `media`,
    /// `forge` or `none`. Never its content.
    #[serde(default)]
    pub install_config: Option<String>,
}

/// `POST /api/v1/synonyms/boothost/<name>/installed {"volume": <clone id>}` —
/// the node booted under `install` has finished its flow-over and its disk
/// boots on its own, so the intent goes back to `local`: one request, one
/// install.
///
/// Open, like the claim: the node's engine has no token for this appliance
/// (stormcos#89). It can only ever lower `install` to `local`, and only for
/// the clone a claim handed out under that `install` — a report of any other
/// is a 409 and changes nothing. When the intent is not `install` it is a
/// no-op, so a report repeated after a restart is harmless.
async fn installed(
    State(state): State<Arc<AppState>>,
    Path((namespace, name)): Path<(String, String)>,
    Json(req): Json<InstalledRequest>,
) -> Response {
    if let Err(r) = boothost_only(&namespace) {
        return r;
    }
    let Ok(clone) = uuid::Uuid::parse_str(req.volume.trim()).map(VolumeId) else {
        return ApiError::bad_request(format!("volume {:?} is not a volume id", req.volume));
    };
    match req.stage.as_deref().map(str::trim) {
        None | Some("") | Some("laid") => {}
        Some("booted") => {
            let r = state.synonyms.write().await.install_booted(&name, clone);
            return match r {
                Ok(h) => {
                    tracing::info!(host = %h.name, volume = %clone.0, "install proven: the machine booted from its own disk");
                    let mut v = intent_body(&h, &name);
                    v["reset"] = json!(false);
                    Json(v).into_response()
                }
                Err(e) => err(e),
            };
        }
        Some("failed") => {
            let reason = req.reason.as_deref().map(str::trim).filter(|r| !r.is_empty()).unwrap_or("no reason given");
            let r = state.synonyms.write().await.install_failed(&name, clone, reason);
            return match r {
                Ok((h, outcome)) => {
                    if outcome == InstallDone::Reset {
                        tracing::error!(host = %h.name, volume = %clone.0, "install failed: {reason}");
                        // An install a boot override asked for has an answer (#354).
                        if let Some(o) = h.boot_override.as_ref().filter(|o| o["action"] == "install") {
                            if let Some(id) = o["id"].as_str() {
                                let what = format!("install on {} failed: {reason}", h.name);
                                crate::mgmt::boot_override::report(&state, &h.name, id, false, what);
                            }
                        }
                    }
                    let mut v = intent_body(&h, &name);
                    v["reset"] = json!(false);
                    Json(v).into_response()
                }
                Err(e) => err(e),
            };
        }
        Some(step) if crate::volume::synonym::INSTALL_STEPS.contains(&step) => {
            // A long step under way (#573): said, the intent left alone.
            let detail = req.reason.as_deref().map(str::trim).unwrap_or("");
            let r = state.synonyms.write().await.install_step(&name, clone, step, detail);
            return match r {
                Ok((h, _)) => {
                    tracing::info!(host = %h.name, volume = %clone.0, "install {step}: {detail}");
                    let mut v = intent_body(&h, &name);
                    v["reset"] = json!(false);
                    Json(v).into_response()
                }
                Err(e) => err(e),
            };
        }
        Some(other) => return ApiError::bad_request(format!("stage {other:?} is laid, booted, failed or formatting")),
    }
    let done = {
        let mut store = state.synonyms.write().await;
        let done = store.install_done(&name, clone);
        // Where its install-config came from (#459), in the record answered.
        match (done, req.install_config.as_deref()) {
            (Ok((h, InstallDone::Reset)), Some(src)) if matches!(src, "media" | "forge" | "none") => {
                store.note_install_config_source(&h.name, src);
                Ok((store.host(&h.name).unwrap_or(h), InstallDone::Reset))
            }
            (d, _) => d,
        }
    };
    match done {
        Ok((h, outcome)) => {
            let reset = outcome == InstallDone::Reset;
            if reset {
                tracing::info!(host = %h.name, volume = %clone.0, "install finished: boot intent is local again");
                // An install a boot override asked for is done (#354).
                if let Some(o) = h.boot_override.as_ref().filter(|o| o["action"] == "install") {
                    if let Some(id) = o["id"].as_str() {
                        let what = format!("installed {} on {}: the disk is laid", o["release"].as_str().unwrap_or("?"), h.name);
                        crate::mgmt::boot_override::report(&state, &h.name, id, true, what);
                    }
                    state.synonyms.write().await.note_boot_override(&h.name, None);
                }
            }
            let mut v = intent_body(&h, &name);
            v["reset"] = json!(reset);
            Json(v).into_response()
        }
        Err(e) => err(e),
    }
}

/// Resolve a synonym to a volume id, for the surfaces that take "an id or a
/// name". `None` when nothing of that name is a synonym, or when it names
/// storage on another node — which is a real answer, not a failure, and the
/// caller has to be able to tell it apart from "no such name".
pub async fn volume_for(state: &AppState, key: &str) -> Option<VolumeId> {
    state.synonyms.read().await.find(key).and_then(|s| s.target.volume_id())
}
