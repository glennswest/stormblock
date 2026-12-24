//! GET/POST/DELETE /api/v1/exports — volume-to-target export mappings.

use std::path::PathBuf;
use std::sync::Arc;

use axum::{
    Router,
    extract::{Path, State},
    routing::get,
    response::{IntoResponse, Response},
    Json,
};
use serde::{Serialize, Deserialize};
use uuid::Uuid;

use super::{ApiError, ListResponse};
use crate::mgmt::{AppState, ExportEntry, ExportProtocol, ExportStatus};
use crate::volume::VolumeId;

#[derive(Debug, Serialize)]
pub struct ExportResponse {
    pub id: Uuid,
    pub volume_id: Uuid,
    pub protocol: String,
    pub target_id: String,
    pub status: String,
    /// LUN assigned on the iSCSI target — an initiator needs it to address
    /// this volume among the others on the same target (#24).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lun_id: Option<u64>,
    /// Namespace ID assigned on the NVMe-oF target.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub nsid: Option<u32>,
    /// The NVMe subsystem the namespace is in, and the port to dial.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub nqn: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub port: Option<u16>,
    /// The address to dial (#818): the target's advertised address, the
    /// storage network's when there is one. A client of a node with several
    /// addresses, or of a forge with several nodes, dials this, not the
    /// address it reached the API at.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub traddr: Option<String>,
    /// Every `address:port` the target is reached at, one a storage NIC
    /// (#90), the first being `traddr:port`.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub portals: Vec<String>,
    /// The only host that may connect, when one was named (#210).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub host_nqn: Option<String>,
    /// Its DH-HMAC-CHAP secret, on the reply to the create that asked.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dhchap_secret: Option<String>,
    /// Its TLS PSK, likewise (#822).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tls_psk: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct CreateExportRequest {
    pub volume_id: Uuid,
    pub protocol: ExportProtocol,
    pub target_id: Option<String>,
    /// NVMe-oF: the host that will connect; the volume is served from that
    /// host's own subsystem (#210). Required on a node whose shared
    /// subsystem admits no host.
    #[serde(default)]
    pub host_nqn: Option<String>,
    /// NVMe-oF: give that host a DH-HMAC-CHAP secret.
    #[serde(default)]
    pub dhchap: bool,
    /// Give that host a TLS PSK (returned as `tls_psk`), and refuse it in the
    /// clear from now on (#822).
    #[serde(default)]
    pub tls: bool,
}

fn export_to_response(e: &ExportEntry) -> ExportResponse {
    ExportResponse {
        nqn: e.subsystem.clone(),
        port: None,
        traddr: None,
        portals: Vec::new(),
        host_nqn: e.host_nqn.clone(),
        dhchap_secret: None,
        tls_psk: None,
        id: e.id,
        volume_id: e.volume_id,
        protocol: e.protocol.to_string(),
        target_id: e.target_id.clone(),
        status: match e.status {
            ExportStatus::Active => "active".to_string(),
            ExportStatus::PendingRestart => "pending_restart".to_string(),
        },
        lun_id: e.lun_id,
        nsid: e.nsid,
    }
}

/// Where an engine NVMe-oF export is dialled (#818): the subsystem, the
/// port, the address and every portal of the target serving it. Nothing for
/// iSCSI, for `/serve/v1`'s own exports (their answer names their portal) or
/// when no target runs.
fn with_portal(mut r: ExportResponse, e: &ExportEntry, target: Option<&crate::target::nvmeof::NvmeofTarget>) -> ExportResponse {
    let Some(t) = target else { return r };
    if e.protocol != ExportProtocol::Nvmeof || e.serve || e.nsid.is_none() {
        return r;
    }
    if r.nqn.is_none() {
        r.nqn = Some(t.default_subsystem().nqn().to_string());
    }
    let (traddr, port, portals) = portal_of(t);
    r.port = Some(port);
    r.traddr = traddr;
    r.portals = portals;
    r
}

/// The target's advertised address (none when it is a wildcard nobody can
/// dial), its port, and every `address:port` it serves on.
fn portal_of(t: &crate::target::nvmeof::NvmeofTarget) -> (Option<String>, u16, Vec<String>) {
    let adv = t.advertised();
    let traddr = (!adv.ip().is_unspecified()).then(|| adv.ip().to_string());
    let portals = t
        .advertised_all()
        .into_iter()
        .filter(|a| !a.ip().is_unspecified())
        .map(|a| a.to_string())
        .collect();
    (traddr, adv.port(), portals)
}

async fn list_exports(State(state): State<Arc<AppState>>) -> impl IntoResponse {
    metrics::counter!("stormblock_api_requests_total", "endpoint" => "exports", "method" => "list").increment(1);
    let target = state.nvmeof_target.read().await.as_ref().cloned();
    let exports = state.exports.read().await;
    let items: Vec<ExportResponse> =
        exports.iter().map(|e| with_portal(export_to_response(e), e, target.as_deref())).collect();
    let count = items.len();
    Json(ListResponse { items, count })
}

async fn get_export(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> Response {
    metrics::counter!("stormblock_api_requests_total", "endpoint" => "exports", "method" => "get").increment(1);
    let uuid = match id.parse::<Uuid>() {
        Ok(u) => u,
        Err(_) => return ApiError::bad_request(format!("invalid UUID: {id}")),
    };

    let target = state.nvmeof_target.read().await.as_ref().cloned();
    let exports = state.exports.read().await;
    match exports.iter().find(|e| e.id == uuid) {
        Some(e) => Json(with_portal(export_to_response(e), e, target.as_deref())).into_response(),
        None => ApiError::not_found(format!("export {uuid} not found")),
    }
}

/// GET /api/v1/exports/{id}/connections — the remote hosts connected to the
/// target this export is served on, right now (#292). A host connected to a
/// subsystem reaches every namespace in it (a session every LUN of its
/// target), so this is the honest answer to "is anyone attached?".
async fn export_connections(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> Response {
    let uuid = match id.parse::<Uuid>() {
        Ok(u) => u,
        Err(_) => return ApiError::bad_request(format!("invalid UUID: {id}")),
    };
    let e = match state.exports.read().await.iter().find(|e| e.id == uuid) {
        Some(e) => e.clone(),
        None => return ApiError::not_found(format!("export {uuid} not found")),
    };
    let target = export_target(&state, &e).await;
    let items = target.as_deref().map(crate::target::remote::on).unwrap_or_default();
    Json(serde_json::json!({
        "export": uuid,
        "volume": e.volume_id,
        "target": target,
        "count": items.len(),
        "items": items,
    }))
    .into_response()
}

/// GET /api/v1/connections — every remote host connected to any target of
/// this engine right now, NVMe/TCP and iSCSI (#292): what a release or
/// storage-off guard waits to see empty (stormcluster#15/#21). Per volume the
/// same list rides on each attachment (`attachments[].remote`).
async fn list_connections() -> Response {
    let items = crate::target::remote::all();
    Json(serde_json::json!({ "count": items.len(), "items": items })).into_response()
}

pub fn connections_router() -> Router {
    Router::new().route("/", get(list_connections))
}

/// The subsystem NQN or target IQN an export is served on.
pub(crate) async fn export_target(state: &AppState, e: &ExportEntry) -> Option<String> {
    if let Some(s) = e.subsystem.clone() {
        return Some(s);
    }
    if !e.target_id.is_empty() {
        return Some(e.target_id.clone());
    }
    match e.protocol {
        ExportProtocol::Nvmeof => state.nvmeof_settings().map(|n| n.nqn),
        #[cfg(feature = "iscsi")]
        ExportProtocol::Iscsi => state.iscsi_target.read().await.as_ref().map(|t| t.target_name().to_string()),
        #[cfg(not(feature = "iscsi"))]
        ExportProtocol::Iscsi => None,
    }
}

/// Path of the persisted export table, when a data dir is configured.
fn exports_path(state: &AppState) -> Option<PathBuf> {
    state
        .config
        .management
        .data_dir
        .as_ref()
        .map(|d| PathBuf::from(d).join("exports.json"))
}

/// Write the current export table to disk. Best-effort: a persistence failure
/// must not fail the API call that triggered it.
///
/// An export is the address a consumer was given — a subsystem and a namespace
/// number that something out there has written down, and that firmware booting
/// over NVMe/TCP has baked into its configuration. Losing the table across a
/// restart does not merely forget an API call: it silently stops answering at
/// an address a machine is still dialling.
pub async fn persist_exports(state: &AppState) {
    let Some(path) = exports_path(state) else { return };
    // One persist at a time, the table read under the lock, each with a
    // temporary file of its own (#174).
    static PERSIST: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    let _one = PERSIST.lock().await;

    let snapshot: Vec<ExportEntry> = state.exports.read().await.clone();
    let bytes = match serde_json::to_vec_pretty(&snapshot) {
        Ok(b) => b,
        Err(e) => {
            tracing::warn!("failed to serialize export table: {e}");
            return;
        }
    };

    // Temp file and rename, so a crash mid-write cannot truncate the table
    // that is already there.
    let written = tokio::task::spawn_blocking(move || crate::serve::wiring::write_atomic(&path, &bytes)).await;
    match written {
        Ok(Ok(())) => {}
        Ok(Err(e)) => tracing::warn!("failed to persist the export table: {e}"),
        Err(e) => tracing::warn!("failed to persist the export table: {e}"),
    }
}

/// Re-wire persisted exports into the running targets.
///
/// **The namespace id is restored, not reassigned.** Handing a volume the next
/// free nsid on restart would be a quiet renumbering, and everything that
/// attached by the old one — a boot command line, a saved configuration, a
/// machine's firmware — would come back pointing at a different volume or at
/// nothing. The number is part of the address, so it is part of the record.
///
/// Individual failures are logged and skipped: one volume that did not come
/// back must not stop the rest from being served.
pub async fn restore_exports(state: &Arc<AppState>) -> usize {
    let Some(path) = exports_path(state) else { return 0 };
    let Ok(bytes) = std::fs::read(&path) else { return 0 };

    let persisted: Vec<ExportEntry> = match serde_json::from_slice(&bytes) {
        Ok(p) => p,
        Err(e) => {
            tracing::warn!("failed to parse {}: {e}", path.display());
            return 0;
        }
    };

    let mut restored = 0usize;
    let mut entries = Vec::with_capacity(persisted.len());

    let (nqn_prefix, iqn_prefix) = state.config.serve_prefixes();
    for mut entry in persisted {
        // `/serve/v1`'s own exports are its reconciler's to serve, each as
        // namespace 1 of a subsystem of its own on its own portal (#217).
        // Putting one on the shared subsystem as well — which its recorded
        // NSID 1 used to do at every start — served it to whoever the shared
        // subsystem admits, at an NSID another export may hold.
        if crate::serve::wiring::serve_owned(&entry, &nqn_prefix, &iqn_prefix) {
            entry.serve = true;
            entries.push(entry);
            continue;
        }
        match entry.protocol {
            ExportProtocol::Nvmeof if entry.subsystem.is_some() => {
                // Served from a host subsystem, which `nvme_hosts::restore`
                // puts back with its access list.
                let served = match (state.nvmeof_target.read().await.as_ref(), entry.subsystem.as_deref()) {
                    (Some(t), Some(nqn)) => match t.subsystem(nqn) {
                        Some(sub) => sub.nsid_of(entry.volume_id).await.is_some(),
                        None => false,
                    },
                    _ => false,
                };
                entry.status = if served { ExportStatus::Active } else { ExportStatus::PendingRestart };
                if served {
                    restored += 1;
                }
            }
            ExportProtocol::Nvmeof => {
                let Some(nsid) = entry.nsid else {
                    tracing::warn!(
                        "export {}: no namespace recorded, cannot restore", entry.id
                    );
                    continue;
                };
                let device = {
                    let vm = state.volume_manager.lock().await;
                    vm.get_volume(&VolumeId(entry.volume_id))
                };
                let Some(device) = device else {
                    tracing::warn!(
                        "export {}: volume {} is not attached, so nsid {nsid} stays unserved",
                        entry.id, entry.volume_id
                    );
                    entry.status = ExportStatus::PendingRestart;
                    entries.push(entry);
                    continue;
                };
                // A golden is never on the shared subsystem (#210). Exports
                // made before that rule stay recorded and unserved, so the
                // operator sees them and re-exports for a host.
                if state.volume_manager.lock().await.is_sealed(&VolumeId(entry.volume_id)) {
                    tracing::warn!(
                        "export {}: volume {} is a sealed golden; not served on the shared \
                         subsystem — export it for a host (host_nqn) instead (#210)",
                        entry.id, entry.volume_id
                    );
                    entry.status = ExportStatus::PendingRestart;
                    entries.push(entry);
                    continue;
                }
                match state.nvmeof_target.read().await.as_ref() {
                    Some(target) => {
                        if target.add_namespace_dynamic(nsid, device).await {
                            entry.status = ExportStatus::Active;
                            restored += 1;
                        } else {
                            // Another volume holds the NSID, or this one is
                            // already served at another: never two answers
                            // at one address (#210).
                            tracing::warn!(
                                "export {}: nsid {nsid} for volume {} conflicts on the shared subsystem",
                                entry.id, entry.volume_id
                            );
                            entry.status = ExportStatus::PendingRestart;
                        }
                    }
                    None => {
                        tracing::warn!("NVMe-oF target not running; export stays pending");
                        entry.status = ExportStatus::PendingRestart;
                    }
                }
            }

            // iSCSI exports ride on the LUN table, which restores itself.
            ExportProtocol::Iscsi => {
                entry.status = ExportStatus::Active;
                restored += 1;
            }
        }
        entries.push(entry);
    }

    {
        let mut exports = state.exports.write().await;
        *exports = entries;
        metrics::gauge!("stormblock_exports_total").set(exports.len() as f64);
    }

    if restored > 0 {
        tracing::info!("restored {restored} export(s) from {}", path.display());
    }
    restored
}

async fn create_export(
    State(state): State<Arc<AppState>>,
    Json(req): Json<CreateExportRequest>,
) -> Response {
    metrics::counter!("stormblock_api_requests_total", "endpoint" => "exports", "method" => "create").increment(1);
    let export_id = Uuid::new_v4();

    // Verify volume exists
    let vol_id = VolumeId(req.volume_id);
    {
        let vm = state.volume_manager.lock().await;
        if vm.get_volume(&vol_id).is_none() {
            return ApiError::not_found(format!("volume {} not found", req.volume_id));
        }
    }
    if let Some(r) = super::volumes::refuse_secret(&state, vol_id, "export").await {
        return r;
    }

    let target_id = req.target_id.unwrap_or_else(|| {
        match req.protocol {
            ExportProtocol::Iscsi => format!("iqn.2024.io.stormblock:{}", req.volume_id),
            ExportProtocol::Nvmeof => format!("nqn.2024.io.stormblock:{}", req.volume_id),
        }
    });

    // Wire the export into the running target. Both protocols can now do this
    // without a restart — iSCSI via add_lun_dynamic, NVMe-oF via
    // add_namespace_dynamic (#26) — so an export goes straight to active.
    #[cfg_attr(not(feature = "iscsi"), allow(unused_mut))]
    let mut lun_id = None;
    let mut nsid = None;
    let mut status = ExportStatus::PendingRestart;
    let mut subsystem = None;
    let mut host_nqn = None;
    let mut keys = crate::mgmt::nvme_creds::Keys::default();
    let mut nqn_port = None;

    match req.protocol {
        #[cfg(feature = "iscsi")]
        ExportProtocol::Iscsi => {
            let backing = crate::mgmt::LunBacking::Volume { volume_id: req.volume_id };
            match super::luns::attach_lun(&state, backing, None, false).await {
                Ok(id) => {
                    lun_id = Some(id);
                    status = ExportStatus::Active;
                }
                Err(e) => {
                    tracing::warn!("export {}: cannot attach LUN: {e}", req.volume_id);
                    return ApiError::internal(format!("failed to attach LUN: {e}"));
                }
            }
        }
        #[cfg(not(feature = "iscsi"))]
        ExportProtocol::Iscsi => return ApiError::internal("iSCSI support not compiled in"),

        ExportProtocol::Nvmeof => {
            let device = {
                let vm = state.volume_manager.lock().await;
                vm.get_volume(&vol_id)
            };
            let Some(device) = device else {
                return ApiError::not_found(format!("volume {} not found", req.volume_id));
            };
            let sealed = state.volume_manager.lock().await.is_sealed(&vol_id);
            let target = state.nvmeof_target.read().await.as_ref().cloned();
            match (target, req.host_nqn.as_deref().filter(|h| !h.trim().is_empty())) {
                (Some(target), Some(host)) => {
                    // The export holds the namespace (#276): two exports of one
                    // volume to one host are one namespace, kept until both go.
                    let holder = format!("export:{export_id}");
                    match crate::mgmt::nvme_hosts::attach_for_host(&state, req.volume_id, host, sealed, crate::mgmt::nvme_creds::Want { dhchap: req.dhchap, tls: req.tls }, Some(&holder)).await {
                        Ok(a) => {
                            nsid = Some(a.nsid);
                            nqn_port = Some((a.nqn.clone(), portal_of(&target)));
                            subsystem = Some(a.nqn);
                            host_nqn = Some(a.host_nqn);
                            keys = a.keys;
                            status = ExportStatus::Active;
                        }
                        Err(e) => return ApiError::bad_request(e),
                    }
                }
                (Some(target), None) => {
                    let pol = crate::mgmt::nvme_hosts::policy(&state);
                    if sealed {
                        return ApiError::bad_request(format!(
                            "volume {} is sealed: a golden is never put on the shared NVMe subsystem. \
                             Name the host that reads it (host_nqn) (#210)",
                            req.volume_id
                        ));
                    }
                    if !pol.shared_reachable() {
                        return ApiError::bad_request(format!(
                            "the shared NVMe subsystem {} admits no host: name the host that will \
                             connect (host_nqn) (#210)",
                            target.default_subsystem().nqn()
                        ));
                    }
                    // Chosen and taken in one step: two exports at once must
                    // not share an NSID (#139).
                    let id = target.add_namespace_next(device).await;
                    nsid = Some(id);
                    nqn_port = Some((target.default_subsystem().nqn().to_string(), portal_of(&target)));
                    status = ExportStatus::Active;
                }
                (None, _) => {
                    tracing::warn!("NVMe-oF target not running; export stays pending");
                }
            }
        }
    }

    let entry = ExportEntry {
        id: export_id,
        volume_id: req.volume_id,
        protocol: req.protocol,
        target_id,
        status,
        lun_id,
        nsid,
        host_nqn,
        subsystem,
        serve: false,
    };

    let mut resp = export_to_response(&entry);
    // The subsystem is live on the target before this answer goes (#818):
    // `attach_for_host` and `add_namespace_next` put it there synchronously,
    // so the host may dial `traddr:port` the moment it reads this.
    if let Some((nqn, (traddr, port, portals))) = nqn_port {
        resp.nqn = Some(nqn);
        resp.port = Some(port);
        resp.traddr = traddr;
        resp.portals = portals;
    }
    (resp.dhchap_secret, resp.tls_psk) = (keys.dhchap_secret, keys.tls_psk);

    {
        let mut exports = state.exports.write().await;
        exports.push(entry);
        metrics::gauge!("stormblock_exports_total").set(exports.len() as f64);
    }
    persist_exports(&state).await;

    (axum::http::StatusCode::CREATED, Json(resp)).into_response()
}

async fn delete_export(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> Response {
    metrics::counter!("stormblock_api_requests_total", "endpoint" => "exports", "method" => "delete").increment(1);
    let uuid = match id.parse::<Uuid>() {
        Ok(u) => u,
        Err(_) => return ApiError::bad_request(format!("invalid UUID: {id}")),
    };

    if !drop_export(&state, uuid).await {
        return ApiError::not_found(format!("export {uuid} not found"));
    }
    axum::http::StatusCode::NO_CONTENT.into_response()
}

/// Take an export out of the table and stop serving it.
///
/// Factored out because tearing an export down is not only something a
/// caller asks for: releasing the volume behind it has to do the same, and an
/// export that outlives its volume is a namespace answering for nothing.
///
/// Returns whether there was one to remove.
pub(crate) async fn drop_export(state: &Arc<AppState>, id: Uuid) -> bool {
    // Take the entry out first so we know what to tear down on the target.
    let removed = {
        let mut exports = state.exports.write().await;
        match exports.iter().position(|e| e.id == id) {
            Some(i) => {
                let e = exports.remove(i);
                metrics::gauge!("stormblock_exports_total").set(exports.len() as f64);
                Some(e)
            }
            None => None,
        }
    };

    let Some(entry) = removed else { return false };

    // An export that outlives its record would keep the volume pinned and its
    // LUN number allocated.
    #[cfg(feature = "iscsi")]
    if let Some(lun) = entry.lun_id {
        super::luns::detach_lun(state, lun).await;
    }
    if entry.subsystem.is_some() {
        let holder = format!("export:{}", entry.id);
        crate::mgmt::nvme_hosts::detach(
            state,
            entry.volume_id,
            entry.host_nqn.as_deref(),
            crate::mgmt::nvme_hosts::Release::Holder(Some(&holder)),
        )
        .await;
    } else if let Some(nsid) = entry.nsid {
        // A /v1 attach of the same volume shares the NSID: it keeps it.
        let used = state.v1.lock().await.nvme_nsids.get(&entry.volume_id.to_string()) == Some(&nsid);
        if !used {
            if let Some(target) = state.nvmeof_target.read().await.as_ref() {
                // Only if that NSID is this volume: a /serve/v1 export is
                // NSID 1 of a subsystem of its own, and removing the shared
                // subsystem's NSID 1 for it withdrew somebody else's volume.
                let sub = target.default_subsystem();
                if sub.nsid_of(entry.volume_id).await == Some(nsid) {
                    sub.remove_namespace(nsid).await;
                }
            }
        }
    }

    persist_exports(state).await;
    true
}

pub fn router(state: Arc<AppState>) -> Router {
    Router::new()
        .route("/", get(list_exports).post(create_export))
        .route("/{id}", get(get_export).delete(delete_export))
        .route("/{id}/connections", get(export_connections))
        .with_state(state)
}
