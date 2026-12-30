//! `/api/v1/fstemplates` — preformatted filesystem templates (#38).
//!
//! ```text
//! POST   /api/v1/fstemplates              create (formats and seals by default)
//! GET    /api/v1/fstemplates              list
//! GET    /api/v1/fstemplates/{id}         one, by id or name
//! POST   /api/v1/fstemplates/{id}/seal    verify + snapshot an externally formatted template
//! POST   /api/v1/fstemplates/{id}/clone   mint a CoW clone with a fresh filesystem UUID
//! DELETE /api/v1/fstemplates/{id}         remove, with its volumes (?purge=false keeps them)
//! GET    /api/v1/fstemplates/orphans      template volumes no template claims
//! DELETE /api/v1/fstemplates/orphans      delete them
//! ```
//!
//! `POST /api/v1/volumes` also takes `from_template`, which is the same clone
//! path for callers that already speak the volume API.

use std::sync::Arc;

use axum::{
    extract::{Path, Query, State},
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use serde::Deserialize;
use serde_json::json;
use uuid::Uuid;

use super::ApiError;
use crate::fs::template::{self, CloneSpec, FsKind, TemplateError, TemplateSpec};
use crate::fs::SeedFile;
use crate::mgmt::config::parse_size;
use crate::mgmt::AppState;
use crate::volume::VolumeId;

pub fn router(state: Arc<AppState>) -> Router {
    Router::new()
        .route("/", get(list_templates).post(create_template))
        // Ahead of `/{id}`: a literal path wins over the capture.
        .route("/orphans", get(list_orphans).delete(reclaim_orphans))
        // Check, and enforce. Separate verbs on purpose: asking whether the
        // invariant holds must not be what makes it hold (#55).
        .route("/{id}", get(get_template).delete(delete_template))
        .route("/{id}/seal", post(seal_template))
        .route("/{id}/clone", post(clone_template))
        // A clone minted now, named for the caller (#137).
        .route("/{id}/claim", post(claim_clone))
        .with_state(state)
}

/// Map a lifecycle error onto the status a client can act on.
pub fn err(e: TemplateError) -> Response {
    match e {
        TemplateError::NotFound(m) => ApiError::not_found(m),
        TemplateError::Exists(m) | TemplateError::Conflict(m) => ApiError::conflict(m),
        // A filesystem that is not safe to seal is a state conflict, not a bad
        // request: the caller's job is to unmount it and retry.
        TemplateError::NotSealable(m) => ApiError::conflict(m),
        TemplateError::Invalid(m) => ApiError::bad_request(m),
        TemplateError::Internal(m) => ApiError::internal(m),
        // The id is the response, not a detail of it. A leaked clone carries a
        // caller-chosen name, so nothing on this side can find it by name
        // later — the caller has to be handed the one thing that identifies
        // it, or the volume is unreclaimable (#48).
        TemplateError::Leaked { volume_id, message } => (
            axum::http::StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({
                "error": format!("{message}; volume {volume_id} is leaked"),
                "code": 500,
                "leaked_volume_id": volume_id,
            })),
        )
            .into_response(),
    }
}

fn flag(q: &std::collections::HashMap<String, String>, key: &str) -> bool {
    matches!(q.get(key).map(|v| v.as_str()), Some("") | Some("1") | Some("true") | Some("yes"))
}

/// A flag that is on unless the caller explicitly turns it off.
fn flag_default_on(q: &std::collections::HashMap<String, String>, key: &str) -> bool {
    !matches!(q.get(key).map(|v| v.as_str()), Some("0") | Some("false") | Some("no"))
}

#[derive(Debug, Deserialize)]
pub struct CreateTemplateRequest {
    pub name: String,
    /// Size, either as bytes or as a human string ("256M").
    #[serde(default)]
    pub size: Option<String>,
    #[serde(default)]
    pub size_bytes: Option<u64>,
    /// Filesystem to lay down: `ext4` (the default), `ext3`, `ext2` or `xfs`
    /// (#147; mounted by a real kernel in `ci-xfs-mount-verify.sh`, #225).
    #[serde(default)]
    pub fs: Option<String>,
    /// Journal on or off. Absent follows the filesystem kind — ext4 and ext3
    /// have one, ext2 does not. A consumer that cannot replay a journal
    /// (RouterOS) is left read-only the first time one goes dirty, so it is
    /// worth turning off for those and leaving on everywhere else.
    #[serde(default)]
    pub journal: Option<bool>,
    /// A `mke2fs -O`-style feature list applied over the kind's defaults —
    /// `"^64bit"`, `"^metadata_csum,^flex_bg"`, and so on. The `-O` vocabulary
    /// is passed straight through rather than re-invented as flags.
    #[serde(default)]
    pub features: Option<String>,
    #[serde(default)]
    pub label: Option<String>,
    /// Files written into the filesystem before it is sealed, so every clone
    /// inherits them. `contents` is plain text; `contents_base64` carries
    /// anything that is not.
    #[serde(default)]
    pub files: Vec<SeedFileRequest>,
    /// Redundancy for the template and every clone of it: `mirror`,
    /// `mirror:3`, `raid5:4+1`, … (see `POST /api/v1/volumes`).
    #[serde(default)]
    pub redundancy: Option<String>,
    /// The rung the legs differ at (#151), the same as `@rung`. A size-class
    /// blank per `(size, fs, redundancy, spread)` hands its policy to every
    /// claim cloned from it.
    #[serde(default)]
    pub spread: Option<String>,
    /// Format here and seal in one call. Default true; false leaves the
    /// template `awaiting_format` for an initiator to format over an export.
    #[serde(default = "yes")]
    pub format: bool,
    /// Build on top of another template — its name or id. `FROM`, in the
    /// sense a container build means it.
    ///
    /// The new template's raw volume is a copy-on-write clone of the parent's
    /// sealed snapshot, so it starts out already formatted and already
    /// holding the parent's contents; write only what is new and seal. Every
    /// block the parent contributed is shared, so a runtime common to five
    /// images is stored once rather than five times.
    ///
    /// Incompatible with `format`, which would erase what the parent is for.
    #[serde(default)]
    pub parent: Option<String>,
    /// `data` or `system`: the half of the node's storage the template lives
    /// in, and therefore where its clones live. A template for
    /// PersistentVolumeClaims is `data`, so its claims survive an install.
    #[serde(default)]
    pub role: Option<String>,
}

fn yes() -> bool {
    true
}

/// One file to place into a template's filesystem.
#[derive(Debug, Deserialize)]
pub struct SeedFileRequest {
    /// Absolute path inside the filesystem. Parents are created.
    pub path: String,
    #[serde(default)]
    pub contents: Option<String>,
    #[serde(default)]
    pub contents_base64: Option<String>,
}

impl SeedFileRequest {
    pub(crate) fn resolve(self) -> Result<SeedFile, String> {
        let bytes = match (self.contents, self.contents_base64) {
            (Some(_), Some(_)) => {
                return Err(format!("{}: give contents or contents_base64, not both", self.path))
            }
            (Some(text), None) => text.into_bytes(),
            (None, Some(b64)) => {
                use base64::Engine;
                base64::engine::general_purpose::STANDARD
                    .decode(b64.as_bytes())
                    .map_err(|e| format!("{}: contents_base64 is not base64: {e}", self.path))?
            }
            // Neither: almost always a caller whose field name is wrong —
            // serde ignores what it does not know, so `content` instead of
            // `contents` arrives here as "write nothing" and produces a file
            // of zero bytes that looks written. A cloud-init seed built that
            // way boots a guest that finds its datasource and reads an empty
            // user-data, which is indistinguishable from no seed at all and
            // took a VM boot to notice.
            //
            // An empty file is still askable for, explicitly: `contents: ""`.
            (None, None) => {
                return Err(format!(
                    "{}: no contents — give `contents` (or `contents_base64`); \
                     write an empty file with `contents: \"\"`",
                    self.path
                ))
            }
        };
        Ok(SeedFile { path: self.path, contents: bytes })
    }
}

#[derive(Debug, Deserialize)]
pub struct CloneRequest {
    pub name: String,
    #[serde(default)]
    pub size: Option<String>,
    #[serde(default)]
    pub size_bytes: Option<u64>,
    /// Give the clone its own filesystem UUID. Default true — without it two
    /// clones on one host collide on mount-by-UUID and in the blkid cache.
    #[serde(default = "yes")]
    pub stamp_uuid: bool,
    /// Also rewrite the backup superblocks: one copy-on-write extent per
    /// backup group, so off unless asked for.
    #[serde(default)]
    pub stamp_backups: bool,
    #[serde(default)]
    pub label: Option<String>,
    /// Check the clone before handing it out. Default true.
    #[serde(default = "yes")]
    pub verify: bool,
    /// What the clone belongs to (#649, #115): the pod, container or VM. Set
    /// before the clone is answered, so it is never an orphan.
    #[serde(default)]
    pub owner: Option<crate::volume::metadata::Owner>,
    /// The tier the clone's own writes go to (#672): `fast` puts the claim
    /// on the node's SSD, which nothing reaches without asking. Absent: the
    /// template's.
    #[serde(default)]
    pub tier: Option<String>,
}

/// Record a new clone's owner (#649).
async fn own(state: &AppState, id: crate::volume::VolumeId, owner: &Option<crate::volume::metadata::Owner>) {
    if owner.is_some() {
        let _ = state.volume_manager.lock().await.set_owner(id, owner.clone()).await;
    }
}

/// Resolve `size` / `size_bytes` into bytes.
pub(crate) fn resolve_size(
    size: &Option<String>,
    size_bytes: Option<u64>,
) -> Result<Option<u64>, String> {
    match (size, size_bytes) {
        (Some(s), _) => parse_size(s).map(Some).map_err(|e| format!("invalid size '{s}': {e}")),
        (None, Some(b)) => Ok(Some(b)),
        (None, None) => Ok(None),
    }
}

/// Adopt the blanks the slabs already carry as templates.
///
/// A template is a blank filesystem something clones from. There are two
/// records of one: `TemplateStore`, kept under `management.data_dir`, and the
/// `template` flag on a volume, which travels *inside the slab*. Only the
/// second survives a netboot — a node booting over the network has no data
/// directory, so the store loads empty however many blanks the image laid
/// down (stormblock#100).
///
/// The flag was added for exactly this and nothing ever read it:
/// `VolumeManager::templates()` had no callers, so a node with five sealed
/// blanks in its data slab reported "0 of 5 blank size(s) sealed — BUILD
/// DEFECT: no template for 1m, 16m, 64m, 256m, 1024m" on every boot, and
/// every claim of those sizes was formatted on demand and slow.
///
/// Adopted, not created: the volume is already there and already sealed, so
/// this records what it is rather than making anything. Anything the store
/// already knows about is left alone, so a node with a real data directory
/// keeps whatever it had.
pub async fn adopt_slab_templates(state: &Arc<AppState>) {
    let recorded: Vec<(Uuid, Option<Uuid>)> = state.fstemplates.lock().await.templates.iter().map(|t| (t.id, t.sealed_volume_id)).collect();
    let (derived, present) = {
        let vm = state.volume_manager.lock().await;
        let mut out = Vec::new();
        for (id, name, size) in vm.templates().await {
            let fs = vm.fs_info(&id).cloned();
            out.push((id, name, size, fs));
        }
        // Which records' sealed volumes are still here (#663).
        let present: std::collections::HashSet<Uuid> =
            recorded.iter().filter(|(_, v)| v.is_some_and(|v| vm.get_volume(&VolumeId(v)).is_some())).map(|(t, _)| *t).collect();
        (out, present)
    };
    if derived.is_empty() {
        return;
    }
    let mut store = state.fstemplates.lock().await;
    let mut adopted = 0usize;
    let mut repointed = 0usize;
    for (id, name, size, fs) in derived {
        if store.templates.iter().any(|t| t.sealed_volume_id == Some(id.0)) {
            continue;
        }
        // `pvc-1G.golden` is the volume; `pvc-1G` is the template. The clone
        // taken from it already carries the shorter name, so using it here
        // keeps one name for one thing.
        let tname = name.strip_suffix(".golden").unwrap_or(&name).to_string();
        // A record of this name already (#663): kept when its volume is
        // here; when it is gone (an install re-laid the release's blank under
        // a new id), this volume is that template from now on. Never a second
        // record of one name.
        if let Some(t) = store.templates.iter_mut().find(|t| t.name == tname) {
            if !present.contains(&t.id) {
                tracing::warn!(
                    "fstemplate {tname}: its sealed volume {} is gone; the slabs' {name} ({}) from now on (#663)",
                    t.sealed_volume_id.map(|v| v.to_string()).unwrap_or_else(|| "(none)".into()),
                    id.0
                );
                t.sealed_volume_id = Some(id.0);
                t.raw_volume_id = None;
                t.state = crate::fs::template::TemplateState::Ready;
                t.formatting = false;
                repointed += 1;
            }
            continue;
        }
        store.insert(crate::fs::template::FsTemplate {
            id: Uuid::new_v4(),
            name: tname,
            // The kind the volume record names — a blank laid down as XFS
            // stays XFS (#147) — else ext4, which is what blanks were before.
            fs: fs.as_ref().and_then(|f| f.kind.parse().ok()).unwrap_or(FsKind::Ext4),
            size_bytes: size,
            journal: fs.as_ref().map(|f| f.journal).unwrap_or(true),
            label: fs.as_ref().map(|f| f.label.clone()).unwrap_or_default(),
            features: fs.as_ref().and_then(|f| f.features.clone()),
            sixty_four_bit: fs.as_ref().map(|f| f.sixty_four_bit).unwrap_or(false),
            metadata_csum: fs.as_ref().map(|f| f.metadata_csum).unwrap_or(false),
            csum_seed: fs.as_ref().map(|f| f.csum_seed).unwrap_or(false),
            fs_uuid: fs.as_ref().and_then(|f| f.uuid),
            state: crate::fs::template::TemplateState::Ready,
            raw_volume_id: None,
            sealed_volume_id: Some(id.0),
            parent_id: None,
            clones: 0,
            seeded: Vec::new(),
            standing: None,
            formatting: false,
        });
        adopted += 1;
    }
    if adopted > 0 {
        tracing::info!("adopted {adopted} blank(s) from the slabs as templates");
    }
    if adopted + repointed > 0 {
        store.persist();
    }
}

/// A template as listed, its sealed volume looked for now (#281): a ready
/// template whose volume has gone is gone (#663: not listed, and made whole
/// in the background: the slabs' blank of its name, or minted again).
///
/// Looked for in the volume presence set, never under the volume manager's
/// lock (#358): that lock is held through every create, clone and delete's
/// durable persist, and taking it once per template made the listing wait
/// in line behind all of them — over 30 s on the Dell.
fn live_json(state: &AppState, t: template::FsTemplate) -> Option<serde_json::Value> {
    if t.state == template::TemplateState::Ready && !t.clone_source().is_some_and(|src| state.volume_presence.contains(&src)) {
        return None;
    }
    Some(t.json())
}

/// Settle every template whose volume is gone, in the background, one pass
/// at a time (#663).
pub fn settle_in_background(state: &Arc<AppState>) {
    static RUNNING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    if RUNNING.swap(true, std::sync::atomic::Ordering::SeqCst) {
        return;
    }
    let state = state.clone();
    tokio::spawn(async move {
        for (name, why, settled) in template::reconcile(&state.volume_manager, &state.fstemplates).await {
            tracing::warn!("fstemplate {name}: {why}; {} (#663)", settled.said());
        }
        RUNNING.store(false, std::sync::atomic::Ordering::SeqCst);
    });
}

/// The list's ETag (#776): a sha256 of the answer, so a poller that sends it
/// back as `If-None-Match` gets a 304 with no body while nothing changed.
/// forge1 answered this list ~680 times an hour from one local client.
pub(crate) fn list_etag(body: &serde_json::Value) -> String {
    use sha2::{Digest, Sha256};
    let h = Sha256::digest(serde_json::to_vec(body).unwrap_or_default());
    format!("\"{}\"", hex::encode(&h[..16]))
}

async fn list_templates(State(state): State<Arc<AppState>>, headers: axum::http::HeaderMap) -> Response {
    metrics::counter!("stormblock_api_requests_total", "endpoint" => "fstemplates", "method" => "list")
        .increment(1);
    let templates: Vec<template::FsTemplate> = state.fstemplates.lock().await.templates.clone();
    let mut items = Vec::with_capacity(templates.len());
    let mut gone = false;
    for t in templates {
        match live_json(&state, t) {
            Some(v) => items.push(v),
            None => gone = true,
        }
    }
    if gone {
        settle_in_background(&state);
    }
    let count = items.len();
    let body = json!({ "items": items, "count": count });
    let etag = list_etag(&body);
    let known = headers.get(axum::http::header::IF_NONE_MATCH).and_then(|v| v.to_str().ok()).map(str::trim);
    if known == Some(etag.as_str()) {
        return (axum::http::StatusCode::NOT_MODIFIED, [(axum::http::header::ETAG, etag)]).into_response();
    }
    ([(axum::http::header::ETAG, etag)], Json(body)).into_response()
}

async fn get_template(State(state): State<Arc<AppState>>, Path(id): Path<String>) -> Response {
    let found = state.fstemplates.lock().await.find(&id).cloned();
    match found {
        Some(t) => match live_json(&state, t) {
            Some(v) => Json(v).into_response(),
            None => {
                settle_in_background(&state);
                ApiError::not_found(format!("fstemplate {id}: its sealed volume is gone; it is being made whole (the slabs' blank of its name, or minted again)"))
            }
        },
        None => ApiError::not_found(format!("fstemplate {id} not found")),
    }
}

async fn create_template(
    State(state): State<Arc<AppState>>,
    Json(req): Json<CreateTemplateRequest>,
) -> Response {
    metrics::counter!("stormblock_api_requests_total", "endpoint" => "fstemplates", "method" => "create")
        .increment(1);

    let fs: FsKind = match req.fs.as_deref().unwrap_or("ext4").parse() {
        Ok(f) => f,
        Err(e) => return ApiError::bad_request(e),
    };
    let size = match resolve_size(&req.size, req.size_bytes) {
        Ok(Some(s)) => s,
        Ok(None) => return ApiError::bad_request("size (or size_bytes) is required"),
        Err(e) => return ApiError::bad_request(e),
    };

    let mut seed = Vec::with_capacity(req.files.len());
    for f in req.files {
        match f.resolve() {
            Ok(s) => seed.push(s),
            Err(e) => return ApiError::bad_request(e),
        }
    }

    let redundancy = match crate::volume::RedundancyPolicy::from_request(req.redundancy.as_deref(), req.spread.as_deref()) {
        Ok(p) => p,
        Err(e) => return ApiError::bad_request(format!("redundancy: {e}")),
    };
    let role = match req.role.as_deref() {
        None => None,
        Some(r) => match crate::drive::slab::SlabRole::parse(r) {
            Some(r) => Some(r),
            None => return ApiError::bad_request(format!("invalid role '{r}' (use system or data)")),
        },
    };
    let spec = TemplateSpec {
        name: req.name,
        fs,
        size_bytes: size,
        journal: req.journal,
        label: req.label.unwrap_or_default(),
        features: req.features,
        seed,
        // `format` defaults to true, and a caller naming a parent plainly does
        // not want the parent's filesystem formatted away. Treat the parent as
        // the stronger statement rather than making every such request also
        // remember to say `format: false`.
        format_in_core: req.format && req.parent.is_none(),
        parent: req.parent,
        redundancy,
        role,
    };

    // On a task of its own (#141): a caller that stops waiting — a client
    // timeout on a 1 TiB class blank — drops this handler, and the format
    // must not be dropped with it. The task finishes, or rolls back, whether
    // anyone is still listening.
    let created = {
        let state = state.clone();
        // Its persists are made once the build has let go of the manager
        // (#364), not inline under it.
        let vm = state.volume_manager.clone();
        crate::lockwatch::spawn_owing(
            async move { template::create(&state.volume_manager, &state.fstemplates, &spec).await },
            move || async move {
                if let Err(e) = crate::volume::VolumeManager::persist_detached_checked(&vm).await {
                    tracing::error!("template create: its changes were not written to the volume metadata: {e}");
                }
            },
        )
        .await
            .unwrap_or_else(|e| Err(template::TemplateError::Internal(format!("template create task: {e}"))))
    };
    match created {
        Ok(t) => {
            let body = if t.state == crate::fs::TemplateState::AwaitingFormat {
                json!({
                    "template": t.json(),
                    "next": "format the raw volume (export it first), then POST /api/v1/fstemplates/{id}/seal",
                })
            } else {
                json!({ "template": t.json() })
            };
            (axum::http::StatusCode::CREATED, Json(body)).into_response()
        }
        Err(e) => err(e),
    }
}

async fn seal_template(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    Query(q): Query<std::collections::HashMap<String, String>>,
) -> Response {
    metrics::counter!("stormblock_api_requests_total", "endpoint" => "fstemplates", "method" => "seal")
        .increment(1);
    let force = flag(&q, "force");

    let template_id = {
        let store = state.fstemplates.lock().await;
        match store.find(&id) {
            Some(t) => t.id,
            None => return ApiError::not_found(format!("fstemplate {id} not found")),
        }
    };

    // Guard: an export still standing means something may still be mounted,
    // and a snapshot taken mid-write is exactly the dirty superblock this
    // whole path exists to avoid.
    if !force {
        let raw = {
            let store = state.fstemplates.lock().await;
            store.get(&template_id).and_then(|t| t.raw_volume_id)
        };
        if let Some(raw) = raw {
            let exports = state.exports.read().await;
            if exports.iter().any(|e| e.volume_id == raw) {
                return ApiError::conflict(
                    "the template volume is still exported — detach and remove the export before \
                     sealing (or pass force=true)",
                );
            }
        }
    }

    // On a task of its own (#336): a caller that stops waiting must not
    // cancel a seal halfway. It finishes whether anyone is still listening.
    let sealed = {
        let state = state.clone();
        tokio::spawn(async move { template::seal(&state.volume_manager, &state.fstemplates, &template_id, force).await })
            .await
            .unwrap_or_else(|e| Err(template::TemplateError::Internal(format!("template seal task: {e}"))))
    };
    match sealed {
        Ok(t) => Json(t.json()).into_response(),
        Err(e) => err(e),
    }
}

async fn clone_template(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    Json(req): Json<CloneRequest>,
) -> Response {
    metrics::counter!("stormblock_api_requests_total", "endpoint" => "fstemplates", "method" => "clone")
        .increment(1);

    if super::usage::ownerless_refused(state.config.owners.require_on_clone, req.owner.as_ref()) {
        return ApiError::unprocessable(super::usage::OWNERLESS);
    }
    let size = match resolve_size(&req.size, req.size_bytes) {
        Ok(s) => s,
        Err(e) => return ApiError::bad_request(e),
    };
    let tier = match req.tier.as_deref() {
        None => None,
        Some(t) => match crate::placement::topology::StorageTier::parse(t) {
            Some(t) => Some(t),
            None => return ApiError::bad_request(format!("tier {t}: {}", crate::placement::topology::StorageTier::NAMES)),
        },
    };
    let owner = req.owner.clone();
    let spec = CloneSpec {
        name: req.name,
        size_bytes: size,
        stamp_uuid: req.stamp_uuid,
        stamp_backups: req.stamp_backups,
        label: req.label,
        verify: req.verify,
        // A template's clones stay in the template's half of the node's
        // storage. Crossing is `POST /api/v1/volumes/{id}/clone` with a
        // `role`, where the copy it costs is the caller's decision (#88).
        role: None,
        tier,
        deferred: false,
    };

    match template::clone_template(&state.volume_manager, &state.fstemplates, &id, &spec).await {
        Ok(c) => {
            // Pool admission (#152).
            if let Some(r) = crate::mgmt::capacity::admit_or_undo(&state, c.volume_id).await {
                return r;
            }
            own(&state, c.volume_id, &owner).await;
            (
            axum::http::StatusCode::CREATED,
            Json(json!({
                "volume_id": c.volume_id.0,
                "name": spec.name,
                "template_id": c.template_id,
                "fs_uuid": c.fs_uuid,
                "size_bytes": c.size_bytes,
                "verified": c.verified,
            })),
        )
            .into_response()
        }
        Err(e) => err(e),
    }
}

async fn delete_template(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    Query(q): Query<std::collections::HashMap<String, String>>,
) -> Response {
    metrics::counter!("stormblock_api_requests_total", "endpoint" => "fstemplates", "method" => "delete")
        .increment(1);
    // Purging is the default. Removing the store entry while leaving the
    // volumes standing is how a node fills with template debris nothing can
    // name afterwards — 186 of 187 volumes on one instance (#47).
    let purge = flag_default_on(&q, "purge");
    let force = flag(&q, "force");

    let template_id = {
        let store = state.fstemplates.lock().await;
        match store.find(&id) {
            Some(t) => t.id,
            None => return ApiError::not_found(format!("fstemplate {id} not found")),
        }
    };

    match template::delete(&state.volume_manager, &state.fstemplates, &template_id, purge, force).await {
        Ok(purged) => Json(json!({ "deleted": template_id, "purged_volumes": purged })).into_response(),
        Err(e) => err(e),
    }
}

/// A pulled golden with a local-template-looking name is the mirror's copy,
/// not debris from this node's template store (#814).
async fn protected_from_reap(state: &AppState) -> std::collections::HashSet<uuid::Uuid> {
    let mut protected = super::volumes_in_use(state).await;
    protected.extend(crate::mgmt::pull::list(state).into_iter().filter_map(|j| j.volume));
    protected
}

async fn list_orphans(State(state): State<Arc<AppState>>) -> Response {
    metrics::counter!("stormblock_api_requests_total", "endpoint" => "fstemplates", "method" => "orphans")
        .increment(1);
    // Never offer to reclaim something this node is serving (#48).
    let in_use = protected_from_reap(&state).await;
    let Some(table) = super::volumes::published_rows(&state).await else {
        return ApiError::internal("volume read table has not been published");
    };
    let volumes = table.rows.iter().filter_map(|row| Some((
        VolumeId(row["id"].as_str()?.parse().ok()?),
        row["name"].as_str()?.to_string(),
        row["virtual_size_bytes"].as_u64()?,
        row["allocated_bytes"].as_u64()?,
    ))).collect();
    let found = template::orphans_from_inventory(volumes, &state.fstemplates, &in_use).await;
    let bytes: u64 = found.iter().map(|o| o.allocated_bytes).sum();
    Json(json!({ "orphans": found, "count": found.len(), "allocated_bytes": bytes }))
        .into_response()
}

async fn reclaim_orphans(State(state): State<Arc<AppState>>) -> Response {
    metrics::counter!("stormblock_api_requests_total", "endpoint" => "fstemplates", "method" => "reclaim_orphans")
        .increment(1);
    let in_use = protected_from_reap(&state).await;
    let gone = template::reclaim_orphans(&state.volume_manager, &state.fstemplates, &in_use).await;
    let bytes: u64 = gone.iter().map(|o| o.allocated_bytes).sum();
    tracing::info!("reclaimed {} orphaned template volume(s), {bytes} bytes", gone.len());
    Json(json!({ "reclaimed": gone, "count": gone.len(), "allocated_bytes": bytes }))
        .into_response()
}



#[derive(Debug, Default, Deserialize)]
pub struct ClaimRequest {
    /// Grow the claimed clone. Never shrinks.
    #[serde(default)]
    pub size_bytes: Option<u64>,
    /// Give it a label. Costs a superblock write, so the fast path is the one
    /// that does not ask.
    #[serde(default)]
    pub label: Option<String>,
    /// What the clone belongs to (#649).
    #[serde(default)]
    pub owner: Option<crate::volume::metadata::Owner>,
}

/// `POST /api/v1/fstemplates/{id}/claim` — a fresh clone of the template,
/// minted now (#137). What `clone` is, with a name chosen for the caller.
async fn claim_clone(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    body: Option<Json<ClaimRequest>>,
) -> Response {
    metrics::counter!("stormblock_api_requests_total", "endpoint" => "fstemplates", "method" => "claim")
        .increment(1);
    let req = body.map(|Json(b)| b).unwrap_or_default();
    if super::usage::ownerless_refused(state.config.owners.require_on_clone, req.owner.as_ref()) {
        return ApiError::unprocessable(super::usage::OWNERLESS);
    }
    let spec = template::ClaimSpec { size_bytes: req.size_bytes, label: req.label };
    match template::claim(&state.volume_manager, &state.fstemplates, &id, &spec).await {
        Ok(c) => {
            // Pool admission (#152).
            if let Some(r) = crate::mgmt::capacity::admit_or_undo(&state, c.volume_id).await {
                return r;
            }
            own(&state, c.volume_id, &req.owner).await;
            metrics::counter!("stormblock_fstemplate_claims_total").increment(1);
            Json(json!({
                "volume_id": c.volume_id.0,
                "template_id": c.template_id,
                "fs_uuid": c.fs_uuid,
                "size_bytes": c.size_bytes,
                "verified": c.verified,
            }))
            .into_response()
        }
        Err(e) => err(e),
    }
}


/// Clone a template on behalf of `POST /api/v1/volumes {from_template}`.
///
/// Kept here so both entry points share one implementation — a clone must
/// always go through the fresh-UUID stamp, whichever door it came in.
pub async fn clone_for_volume_api(
    state: &AppState,
    key: &str,
    name: &str,
    size_bytes: Option<u64>,
) -> Result<(VolumeId, Option<Uuid>, u64), Response> {
    let spec = CloneSpec { size_bytes, ..CloneSpec::new(name) };
    match template::clone_template(&state.volume_manager, &state.fstemplates, key, &spec).await {
        Ok(c) => Ok((c.volume_id, c.fs_uuid, c.size_bytes)),
        Err(e) => Err(err(e)),
    }
}

#[cfg(test)]
mod seed_file_tests {
    use super::SeedFileRequest;

    /// serde ignores a field it does not know, so a caller writing `content`
    /// instead of `contents` used to get a file of zero bytes that looked
    /// written — and a cloud-init seed built that way is indistinguishable
    /// from no seed at all until a guest boots and finds nothing.
    #[test]
    fn a_file_with_no_contents_is_refused_and_an_empty_one_is_not() {
        let neither = SeedFileRequest {
            path: "/user-data".into(),
            contents: None,
            contents_base64: None,
        };
        let e = neither.resolve().unwrap_err();
        assert!(e.contains("no contents"), "{e}");
        assert!(e.contains("contents_base64"), "it must say what to use instead: {e}");

        // Asking for an empty file explicitly still works.
        let empty = SeedFileRequest {
            path: "/marker".into(),
            contents: Some(String::new()),
            contents_base64: None,
        };
        assert!(empty.resolve().unwrap().contents.is_empty());

        // And both at once is still a contradiction.
        let both = SeedFileRequest {
            path: "/x".into(),
            contents: Some("a".into()),
            contents_base64: Some("YQ==".into()),
        };
        assert!(both.resolve().is_err());
    }
}
