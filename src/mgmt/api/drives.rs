//! `/api/v1/drives` — what this node has open, and opening or closing one.
//!
//! **Why open/close is engine-level.** Which drives a node carries is a
//! deployment's business, but *opening one* is mechanism, and every profile
//! needs it identically: `docs/layering.md` puts that here so a second
//! deployment does not fork it. The consumer that made this concrete is the
//! registry, which runs against a RouterOS node and an x86 one and must not
//! learn two APIs to give a pallet a home.
//!
//! It matters more than it looks: the pallet store is rebuilt from
//! `state.drives` on every request, so **a drive that is not open does not
//! exist** to publish onto. Before this route, adding one meant a restart —
//! which takes down every volume the node is serving to add a disk that has
//! nothing to do with them.
//!
//! **Closing refuses to strand data.** A drive carrying a slab is refused,
//! by identity rather than by convention: the slab registry is asked whether
//! any slab's device *is* this device. A profile's "drive 0 is the slab" is a
//! convention; this is a fact.

use std::sync::Arc;

use axum::{
    extract::{Path, Query, State},
    response::{IntoResponse, Response},
    routing::get,
    Json, Router,
};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::{ApiError, ListResponse};
use crate::mgmt::config::human_size;
use crate::mgmt::{AppState, DriveInfo};

#[derive(Debug, Serialize)]
pub struct DriveResponse {
    pub uuid: Uuid,
    pub path: String,
    pub model: String,
    pub serial: String,
    /// World-wide name, when the drive has one (#136).
    #[serde(skip_serializing_if = "String::is_empty")]
    pub wwn: String,
    pub device_type: String,
    pub capacity_bytes: u64,
    pub capacity_human: String,
    pub block_size: u32,
    /// Failure-domain labels the drive was registered with (#70), as a
    /// chain: `shelf=S/bay=3`. Empty when nobody said where it is.
    pub labels: String,
    /// Set when this is one partition of a disk (#894): which, and what it
    /// has from the disk and what it has not.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub partition: Option<crate::drive::member::PartitionMember>,
    /// Set for an emulated drive (#208): never media.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub emulated: Option<EmulatedState>,
    /// Opened with a DH-HMAC-CHAP secret (#213). The secret is never shown.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub dhchap: bool,
    /// Its connections are TLS (#822).
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub tls: bool,
    /// This node's system disk (#133): the disk its own slabs were opened
    /// from at boot, which serve its root. Listed so a drive plane sees it;
    /// closed, drained, adopted, relabelled, reported failing or faulted
    /// through this API, never (409).
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub system: bool,
    /// What it held when it was opened here (#154): `ours` (adopted),
    /// `blank` or `foreign` (offered: only a person formats it, with
    /// `POST …/format` and `confirm`). Absent for a drive opened at start.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub offer: Option<crate::mgmt::drive_offer::Offer>,
    /// What `confirm` has to say to format it: its serial, else its path.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub confirm: Option<String>,
}

fn response_of(d: &DriveInfo, system: bool) -> DriveResponse {
    let id = d.device.id();
    DriveResponse {
        uuid: id.uuid,
        path: d.path.clone(),
        model: id.model.clone(),
        serial: id.serial.clone(),
        wwn: id.wwn.clone(),
        device_type: d.device.device_type().to_string(),
        capacity_bytes: d.device.capacity_bytes(),
        capacity_human: human_size(d.device.capacity_bytes()),
        block_size: d.device.block_size(),
        labels: d.labels.to_string(),
        partition: crate::drive::member::info(&id.path),
        emulated: emulated_state(d.device.as_ref()),
        dhchap: d.dhchap,
        tls: d.tls,
        system,
        offer: None,
        confirm: None,
    }
}

/// [`response_of`], with what the drive held when opened (#154).
fn response_with_offer(state: &AppState, d: &DriveInfo, system: bool) -> DriveResponse {
    let mut r = response_of(d, system);
    r.offer = state.drive_offers.lock().unwrap_or_else(|e| e.into_inner()).get(&d.path).cloned();
    if matches!(r.offer, Some(crate::mgmt::drive_offer::Offer::Blank | crate::mgmt::drive_offer::Offer::Foreign { .. })) {
        r.confirm = Some(crate::mgmt::drive_offer::confirmation_of(&r.path, &r.serial));
    }
    r
}

/// A system disk is not changed through the drive API (#133).
async fn refuse_system_disk(state: &AppState, id: &str, what: &str) -> Option<Response> {
    let path = state.system_disk(id).await?;
    Some(ApiError::conflict(format!(
        "{path} is this node's system disk: its slabs serve the node's root, and it is not {what} through the drive API"
    )))
}

/// Whether a slab's device is on `disk` (#133): the drive itself, or a
/// partition of it.
pub(crate) fn slab_is_on(slab: &crate::drive::slab::Slab, disk: &Arc<dyn crate::drive::BlockDevice>, path: &str) -> bool {
    Arc::ptr_eq(slab.device(), disk) || slab.device().id().path == path || slab.device().drive_id().uuid == disk.id().uuid
}

/// What an emulated drive holds and whether it is failed (#208).
#[derive(Debug, Serialize)]
pub struct EmulatedState {
    pub name: String,
    /// Bytes it actually stores: what was written and is not zero.
    pub stored_bytes: u64,
    /// In memory, or under this directory.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub backing: Option<String>,
    pub failed: bool,
}

fn emulated_state(dev: &dyn crate::drive::BlockDevice) -> Option<EmulatedState> {
    if dev.device_type() != crate::drive::DriveType::Emulated {
        return None;
    }
    let spec = crate::drive::emulated::EmulatedSpec::parse(&dev.id().path)?.ok()?;
    let d = crate::drive::emulated::get(&spec.name)?;
    Some(EmulatedState {
        name: spec.name,
        stored_bytes: d.stored_bytes(),
        backing: spec.backing.map(|b| b.display().to_string()),
        failed: d.is_failed(),
    })
}

async fn list_drives(State(state): State<Arc<AppState>>) -> impl IntoResponse {
    metrics::counter!("stormblock_api_requests_total", "endpoint" => "drives", "method" => "list")
        .increment(1);
    let items: Vec<DriveResponse> =
        state.listed_drives().await.iter().map(|(d, system)| response_with_offer(&state, d, *system)).collect();
    let count = items.len();
    Json(ListResponse { items, count })
}

async fn get_drive(State(state): State<Arc<AppState>>, Path(id): Path<String>) -> Response {
    metrics::counter!("stormblock_api_requests_total", "endpoint" => "drives", "method" => "get")
        .increment(1);
    let uuid = match id.parse::<Uuid>() {
        Ok(u) => u,
        Err(_) => return ApiError::bad_request(format!("invalid UUID: {id}")),
    };

    let drives = state.listed_drives().await;
    match drives.iter().find(|(d, _)| d.device.id().uuid == uuid) {
        Some((d, system)) => Json(response_with_offer(&state, d, *system)).into_response(),
        None => ApiError::not_found(format!("drive {uuid} not found")),
    }
}

/// SMART health data response.
#[derive(Debug, Serialize)]
pub struct SmartResponse {
    pub uuid: Uuid,
    pub healthy: bool,
    pub temperature_celsius: Option<u16>,
    pub power_on_hours: Option<u64>,
    pub media_errors: u64,
    pub available_spare_pct: Option<u8>,
}

async fn get_drive_smart(State(state): State<Arc<AppState>>, Path(id): Path<String>) -> Response {
    metrics::counter!("stormblock_api_requests_total", "endpoint" => "drives", "method" => "smart")
        .increment(1);
    let uuid = match id.parse::<Uuid>() {
        Ok(u) => u,
        Err(_) => return ApiError::bad_request(format!("invalid UUID: {id}")),
    };

    let drives = state.listed_drives().await;
    match drives.iter().find(|(d, _)| d.device.id().uuid == uuid) {
        Some((d, _)) => {
            let smart = d.device.smart_status();
            match smart {
                Ok(data) => {
                    let resp = SmartResponse {
                        uuid,
                        healthy: data.healthy,
                        temperature_celsius: data.temperature_celsius,
                        power_on_hours: data.power_on_hours,
                        media_errors: data.media_errors,
                        available_spare_pct: data.available_spare_pct,
                    };
                    Json(resp).into_response()
                }
                Err(e) => ApiError::internal(format!("failed to read SMART data: {e}")),
            }
        }
        None => ApiError::not_found(format!("drive {uuid} not found")),
    }
}

// ------------------------------------------------------------ open / close

#[derive(Debug, Deserialize)]
pub struct OpenRequest {
    /// A device or a file. What it turns out to be is the drive layer's
    /// problem, which is the point: the same call works on a RouterOS node
    /// where a drive is a file and on an x86 one where it is an NVMe device.
    pub path: String,
    /// Create or extend a *file* to this many bytes before opening it —
    /// sparse, so it costs nothing until written. Omit for something that
    /// already exists, and for anything that is not a file.
    #[serde(default)]
    pub size_bytes: Option<u64>,
    /// Where the drive is: failure-domain labels (`shelf`, `bay`, `hba`,
    /// `rack`, …), as stormdrive resolves them from SES/sysfs (#70). Every
    /// slab on the drive is placed under them — a mirror's legs will not
    /// share a shelf when the policy says `@shelf`.
    #[serde(default)]
    pub labels: std::collections::BTreeMap<String, String>,
    /// A caller-derived stable identity (uuid5 of the WWID, say). Recorded
    /// as the `drive` rung of the labels, since the device's own uuid is
    /// minted per open (#65).
    #[serde(default)]
    pub uuid: Option<Uuid>,
    /// The DH-HMAC-CHAP secret (`DHHC-1:…`) an `nvme-tcp://` drive answers
    /// its target with (#213), for a host the target requires one of. Never
    /// part of `path`, never echoed, never written down: it lives with the
    /// open drive, which reconnects with it. A caller that registers drives
    /// registers them again after a restart, secret included.
    #[serde(default)]
    pub dhchap_secret: Option<crate::mgmt::config::Secret>,
    /// The TLS PSK (`NVMeTLSkey-1:…`) it opens its connections with (#822),
    /// kept as the secret is.
    #[serde(default)]
    pub tls_psk: Option<crate::mgmt::config::Secret>,
}

async fn open_drive(State(state): State<Arc<AppState>>, Json(req): Json<OpenRequest>) -> Response {
    // A second open of the system disk is a second writer under the node's
    // own slabs (#133).
    if let Some(r) = refuse_system_disk(&state, &req.path, "opened again").await {
        return r;
    }
    {
        // The same file twice would give the pallet allocator two views of one
        // free space, and it would hand out partitions that overlap — caught
        // by the GPT layer, but only after the first is on the disk.
        let drives = state.drives.read().await;
        if let Some(i) = drives.iter().position(|d| d.path == req.path) {
            return ApiError::conflict(format!("{} is already open as drive {i}", req.path));
        }
    }

    let keys = crate::mgmt::nvme_creds::Keys {
        dhchap_secret: req.dhchap_secret.as_ref().map(|s| s.0.clone()),
        tls_psk: req.tls_psk.as_ref().map(|s| s.0.clone()),
    };
    let (given, given_tls) = (keys.dhchap_secret.is_some(), keys.tls_psk.is_some());
    let mut remote = crate::drive::nvmeof_dev::NvmeTcpSpec::parse(&req.path).filter(|_| req.size_bytes.is_none());
    match remote.as_mut() {
        Some(spec) => {
            if let Err(e) = keys.apply(spec) {
                return ApiError::bad_request(e);
            }
        }
        None if given || given_tls => {
            return ApiError::bad_request(format!(
                "{} is for an nvme-tcp:// drive, and {} is not one",
                if given { "dhchap_secret" } else { "tls_psk" },
                req.path
            ));
        }
        None => {}
    }
    let dev: Arc<dyn crate::drive::BlockDevice> = match req.size_bytes {
        Some(bytes) => {
            match crate::drive::filedev::FileDevice::open_with_capacity(&req.path, bytes).await {
                Ok(d) => Arc::new(d),
                Err(e) => return ApiError::bad_request(format!("opening {}: {e}", req.path)),
            }
        }
        None => {
            let opened = match &remote {
                Some(spec) => crate::mgmt::nvme_creds::connect(&state, spec).await.map(|d| Arc::new(d) as Arc<dyn crate::drive::BlockDevice>),
                None => crate::drive::open_one_drive(&req.path).await.map(Arc::from),
            };
            match opened {
                Ok(d) => d,
                Err(e) => return ApiError::bad_request(format!("opening {}: {e}", req.path)),
            }
        }
    };

    let mut labels = crate::placement::domain::FailureDomain::from_labels(req.labels.clone());
    if let Some(u) = req.uuid {
        labels = labels.with("drive", &u.to_string());
    }
    let index = {
        let mut drives = state.drives.write().await;
        drives.push(crate::mgmt::DriveInfo {
            device: dev.clone(),
            path: req.path.clone(),
            labels: labels.clone(),
            dhchap: given,
            tls: given_tls,
        });
        drives.len() - 1
    };
    if !labels.is_empty() {
        state.slab_registry.write().await.label_device(&req.path, labels.clone());
    }
    let id = dev.id();
    tracing::info!(
        "drive {index} opened: {} ({}) — {} bytes, block_size={}, type={}{}",
        req.path,
        id.uuid,
        dev.capacity_bytes(),
        dev.block_size(),
        dev.device_type(),
        match (given, given_tls) {
            (true, true) => ", DH-HMAC-CHAP, TLS",
            (true, false) => ", DH-HMAC-CHAP",
            (false, true) => ", TLS",
            _ => "",
        }
    );
    // What it holds (#154): ours is adopted, anything else is offered and
    // never formatted on its own.
    let offer = offer_of(&state, &dev, &req.path).await;
    let confirm = match &offer {
        crate::mgmt::drive_offer::Offer::Ours { .. } => None,
        other => {
            tracing::info!(
                drive = %req.path,
                "drive {} is {}; offered, not formatted: only a person formats it (POST /api/v1/drives/{}/format)",
                req.path,
                match other {
                    crate::mgmt::drive_offer::Offer::Blank => "blank".to_string(),
                    o => format!("someone's: {}", o.destroys()),
                },
                id.uuid
            );
            Some(crate::mgmt::drive_offer::confirmation_of(&req.path, &id.serial))
        }
    };
    (
        axum::http::StatusCode::CREATED,
        Json(DriveResponse {
            uuid: id.uuid,
            path: req.path,
            model: id.model.clone(),
            serial: id.serial.clone(),
            wwn: id.wwn.clone(),
            device_type: dev.device_type().to_string(),
            capacity_bytes: dev.capacity_bytes(),
            capacity_human: human_size(dev.capacity_bytes()),
            block_size: dev.block_size(),
            labels: labels.to_string(),
            partition: crate::drive::member::info(&id.path),
            emulated: emulated_state(dev.as_ref()),
            dhchap: given,
            tls: given_tls,
            system: false,
            offer: Some(offer),
            confirm,
        }),
    )
        .into_response()
}

/// Survey a drive just opened (#154): a slab of ours on it is adopted with
/// what it holds; anything else is recorded as an offer.
async fn offer_of(state: &AppState, dev: &Arc<dyn crate::drive::BlockDevice>, path: &str) -> crate::mgmt::drive_offer::Offer {
    use crate::mgmt::drive_offer::{survey, Offer};
    let slabs = crate::drive::discover::slabs_in_partitions(dev).await;
    let offer = if slabs.is_empty() {
        survey(dev).await
    } else {
        let n = slabs.len();
        match state.volume_manager.lock().await.adopt_slabs(slabs).await {
            Ok(report) => {
                tracing::info!(drive = %path, slabs = n, volumes = report.volumes.len(), "drive carries our slab format: adopted with what it holds");
                Offer::Ours { slabs: n, volumes: report.volumes.len() + report.already_known }
            }
            Err(e) => {
                tracing::warn!(drive = %path, "drive carries our slab format but did not adopt: {e}");
                Offer::Foreign { holds: format!("{n} slab(s) of ours that would not adopt ({e})") }
            }
        }
    };
    state.drive_offers.lock().unwrap_or_else(|e| e.into_inner()).insert(path.to_string(), offer.clone());
    offer
}

#[derive(Debug, Deserialize, Default)]
pub struct CloseQuery {
    /// Close it even though it carries a slab. There is no honest use for
    /// this while volumes are live; it exists so a node with an already-dead
    /// disk can stop listing it.
    #[serde(default)]
    pub force: bool,
}

/// Which slab, if any, lives on this drive: on the same device, the same
/// path, or the same disk ([`slab_is_on`]). By pointer alone it never saw a
/// slab `POST /api/v1/slabs` had formatted, which opens a device of its own,
/// so the guard never fired (#66).
async fn slab_on(state: &AppState, dev: &Arc<dyn crate::drive::BlockDevice>, path: &str) -> Option<String> {
    let registry = state.slab_registry.read().await;
    let hit = registry
        .iter()
        .find(|(_, slab)| slab_is_on(slab, dev, path))
        .map(|(id, _)| id.to_string());
    hit
}

/// `DELETE /api/v1/drives/{id}` — stop serving a drive. `id` is its UUID or
/// its path.
///
/// This removes it from the node's list; it does not tear anything down that
/// is already built on it, which is why a slab-carrying drive is refused.
async fn close_drive(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    Query(q): Query<CloseQuery>,
) -> Response {
    if let Some(r) = refuse_system_disk(&state, &id, "closed").await {
        return r;
    }
    let found = {
        let drives = state.drives.read().await;
        drives
            .iter()
            .position(|d| d.path == id || d.device.id().uuid.to_string() == id)
            .map(|i| (i, drives[i].device.clone(), drives[i].path.clone()))
    };
    let Some((index, dev, path)) = found else {
        return ApiError::not_found(format!("no open drive {id}"));
    };

    // A RAID set's member or a spare is the set's (#252): closing it is
    // failing it, which is said explicitly
    // (`POST /api/v1/arrays/{id}/members/{slot}/fail`), not by accident.
    if let Some(why) = crate::mgmt::raid_sets::drive_in_use(&state, &dev).await {
        if !q.force {
            return ApiError::conflict(format!("{path}: {why}; fail it out of its set (or remove the spare) first"));
        }
        tracing::warn!("drive {index} ({path}) is closed while in use: {why}");
    }

    if let Some(slab) = slab_on(&state, &dev, &path).await {
        if !q.force {
            return ApiError::conflict(format!(
                "{path} carries slab {slab}; every volume on it lives there. Closing this drive would not move them, so it is refused"
            ));
        }
        tracing::warn!("drive {index} ({path}) carries slab {slab} and is being closed anyway");
    }

    state.drives.write().await.remove(index);
    tracing::info!("drive {index} closed: {path}");
    Json(serde_json::json!({
        "closed": path,
        "was_index": index,
        // Callers hold indices, and the pallet API takes them. Say it rather
        // than let a stale one address someone else's disk.
        "note": "indices after this one shifted down; address drives by path or UUID where you can",
    }))
    .into_response()
}

pub fn router(state: Arc<AppState>) -> Router {
    Router::new()
        .route("/", get(list_drives).post(open_drive))
        .route("/{id}", get(get_drive).delete(close_drive))
        .route("/{id}/smart", get(get_drive_smart))
        .route("/{id}/slabs", get(drive_slabs))
        .route("/{id}/adopt", axum::routing::post(adopt_drive))
        .route("/{id}/format", axum::routing::post(format_drive))
        .route("/{id}/labels", axum::routing::put(set_labels))
        .route("/{id}/drain", get(drain_status).post(start_drain).delete(cancel_drain))
        .route("/{id}/health", axum::routing::post(drive_health))
        .route("/{id}/emulate", axum::routing::post(emulate))
        .route("/{id}/overcommit", get(get_overcommit).put(set_overcommit))
        .with_state(state)
}

/// `GET /api/v1/drives/{id}/slabs` — the slabs that live on this drive, by
/// identity of the device (#70 item 2). `id` is the drive's UUID or path.
/// `POST /api/v1/drives/{id}/adopt` — take on the slabs already on a drive.
///
/// An appliance handed a whole-disk image serves it as a namespace, and until
/// now that was all it could do with it: the goldens inside are volumes in a
/// slab in one of its partitions, and nothing had opened them. This opens them
/// where they lie, without writing anything, so they can be named — read,
/// cloned, or composed into a disk that shares their extents.
///
/// Safe to call twice: a slab already attached and a volume already known are
/// counted and left alone.
async fn adopt_drive(State(state): State<Arc<AppState>>, Path(id): Path<String>) -> Response {
    metrics::counter!("stormblock_api_requests_total", "endpoint" => "drives", "method" => "adopt").increment(1);
    if let Some(r) = refuse_system_disk(&state, &id, "adopted again").await {
        return r;
    }

    let found = {
        let drives = state.drives.read().await;
        drives
            .iter()
            .find(|d| d.path == id || d.device.id().uuid.to_string() == id)
            .map(|d| (d.device.clone(), d.path.clone()))
    };
    let Some((dev, path)) = found else {
        return ApiError::not_found(format!("no open drive {id}"));
    };

    let slabs = crate::drive::discover::slabs_in_partitions(&dev).await;
    if slabs.is_empty() {
        return ApiError::bad_request(format!(
            "no slab found in any partition of {path} — it may have no partition table, \
             or hold pallets only"
        ));
    }

    let report = {
        let mut vm = state.volume_manager.lock().await;
        match vm.adopt_slabs(slabs).await {
            Ok(r) => r,
            Err(e) => return ApiError::bad_request(format!("adopting {path}: {e}")),
        }
    };

    tracing::info!(
        drive = %path,
        slabs = report.slabs.len(),
        volumes = report.volumes.len(),
        "adopted the storage already on a drive"
    );

    Json(serde_json::json!({
        "drive": dev.id().uuid,
        "path": path,
        "slabs": report.slabs.iter().map(|(sid, label, role)| serde_json::json!({
            "id": sid.0.to_string(),
            "found_in": label,
            "role": role,
        })).collect::<Vec<_>>(),
        "volumes": report.volumes.iter().map(|(vid, name, size)| serde_json::json!({
            "id": vid.0.to_string(),
            "name": name,
            "virtual_size_bytes": size,
            "virtual_size_human": human_size(*size),
        })).collect::<Vec<_>>(),
        "slabs_already_attached": report.already_attached,
        "volumes_already_known": report.already_known,
    })).into_response()
}

async fn drive_slabs(State(state): State<Arc<AppState>>, Path(id): Path<String>) -> Response {
    let found = state
        .listed_drives()
        .await
        .into_iter()
        .find(|(d, _)| d.path == id || d.device.id().uuid.to_string() == id)
        .map(|(d, _)| (d.device, d.path, d.labels));
    let Some((dev, path, labels)) = found else {
        return ApiError::not_found(format!("no open drive {id}"));
    };
    let registry = state.slab_registry.read().await;
    let items: Vec<serde_json::Value> = registry
        .iter()
        .filter(|(_, slab)| slab_is_on(slab, &dev, &path))
        .map(|(sid, slab)| {
            serde_json::json!({
                "id": sid.0.to_string(),
                "tier": slab.tier().to_string(),
                "role": slab.role().to_string(),
                "domain": registry.domain_of(sid).to_string(),
                "total_slots": slab.total_slots(),
                "free_slots": slab.free_slots(),
            })
        })
        .collect();
    let count = items.len();
    Json(serde_json::json!({
        "drive": dev.id().uuid,
        "path": path,
        "labels": labels.to_string(),
        "items": items,
        "count": count,
    }))
    .into_response()
}

#[derive(Debug, Deserialize)]
pub struct LabelsRequest {
    pub labels: std::collections::BTreeMap<String, String>,
}

/// `PUT /api/v1/drives/{id}/labels` — (re)label a drive after the fact;
/// every slab on it moves under the new labels.
async fn set_labels(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    Json(req): Json<LabelsRequest>,
) -> Response {
    if let Some(r) = refuse_system_disk(&state, &id, "relabelled").await {
        return r;
    }
    let labels = crate::placement::domain::FailureDomain::from_labels(req.labels);
    let path = {
        let mut drives = state.drives.write().await;
        let Some(d) = drives
            .iter_mut()
            .find(|d| d.path == id || d.device.id().uuid.to_string() == id)
        else {
            return ApiError::not_found(format!("no open drive {id}"));
        };
        d.labels = labels.clone();
        d.path.clone()
    };
    state.slab_registry.write().await.label_device(&path, labels.clone());
    Json(serde_json::json!({ "path": path, "labels": labels.to_string() })).into_response()
}

/// The body stormdrive sends (stormdrive#13).
#[derive(Debug, Deserialize)]
struct OvercommitRequest {
    enabled: bool,
    #[serde(default = "one")]
    ratio: f64,
    #[serde(default)]
    drive: OvercommitDrive,
}

#[derive(Debug, Default, Deserialize)]
struct OvercommitDrive {
    #[serde(default)]
    uuid: String,
    #[serde(default)]
    wwn: String,
    #[serde(default)]
    serial: String,
    #[serde(default)]
    path: String,
}

fn one() -> f64 {
    1.0
}

/// `PUT /api/v1/drives/{path}/overcommit` (#152, stormdrive#13): how far a
/// drive's slabs may promise past what they hold. `{path}` is the drive's
/// device path, URL-encoded; the drive is matched to slabs by its WWN, else
/// its serial, else that path, so it need not be a drive this engine opened
/// (a node's own disk, #133). Kept in `<data_dir>/overcommit.json`.
async fn set_overcommit(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    Json(req): Json<OvercommitRequest>,
) -> Response {
    let o = crate::mgmt::capacity::DriveOvercommit {
        uuid: req.drive.uuid,
        wwn: req.drive.wwn,
        serial: req.drive.serial,
        path: if req.drive.path.is_empty() { id } else { req.drive.path },
        enabled: req.enabled,
        ratio: if req.enabled { req.ratio } else { 1.0 },
    };
    if let Err(e) = crate::mgmt::capacity::set(&state, o.clone()) {
        return ApiError::bad_request(e);
    }
    tracing::info!(
        "drive {} (wwn {:?}, serial {:?}): overcommit {}",
        o.path,
        o.wwn,
        o.serial,
        if o.enabled { format!("{}x", o.ratio) } else { "off".into() }
    );
    Json(serde_json::json!({ "drive": o, "factor": o.factor() })).into_response()
}

/// `GET /api/v1/drives/{path}/overcommit`: what this node was told for the
/// drive, or off.
async fn get_overcommit(State(state): State<Arc<AppState>>, Path(id): Path<String>) -> Response {
    let found = crate::mgmt::capacity::load(&state).into_iter().find(|o| o.path == id || o.wwn == id || o.serial == id);
    match found {
        Some(o) => Json(serde_json::json!({ "drive": o, "factor": o.factor() })).into_response(),
        None => Json(serde_json::json!({ "drive": { "path": id, "enabled": false, "ratio": 1.0 }, "factor": 1.0 }))
            .into_response(),
    }
}

/// Resolve a drive by uuid or path to `(device, path)`.
async fn find_drive(state: &AppState, id: &str) -> Option<(Arc<dyn crate::drive::BlockDevice>, String)> {
    let drives = state.drives.read().await;
    drives
        .iter()
        .find(|d| d.path == id || d.device.id().uuid.to_string() == id)
        .map(|d| (d.device.clone(), d.path.clone()))
}

/// The slabs on a device, by identity.
async fn slabs_on_device(state: &AppState, dev: &Arc<dyn crate::drive::BlockDevice>, path: &str) -> Vec<crate::drive::slab::SlabId> {
    let registry = state.slab_registry.read().await;
    registry
        .iter()
        .filter(|(_, slab)| Arc::ptr_eq(slab.device(), dev) || slab.device().id().path == path)
        .map(|(id, _)| *id)
        .collect()
}

/// `POST /api/v1/drives/{id}/drain` — empty every slab on the drive so it
/// can be removed (#70 item 3). Async: poll `GET …/drain`. Terminal state
/// `empty` means nothing of any volume is left on it.
async fn start_drain(State(state): State<Arc<AppState>>, Path(id): Path<String>) -> Response {
    if let Some(r) = refuse_system_disk(&state, &id, "drained").await {
        return r;
    }
    let Some((dev, path)) = find_drive(&state, &id).await else {
        return ApiError::not_found(format!("no open drive {id}"));
    };
    if state.drains.read().await.is_running(&path).await {
        return ApiError::conflict(format!("{path} is already being drained"));
    }
    if let Some(job) = state.rebuilds.active_for_drive(&path) {
        return ApiError::conflict(format!(
            "{path}'s volumes are being rebuilt (rebuild {job}); the drain starts when that finishes"
        ));
    }
    let slabs = slabs_on_device(&state, &dev, &path).await;
    if slabs.is_empty() {
        return Json(serde_json::json!({
            "drive": path, "state": "empty", "slabs": [], "moved": 0, "failed": 0, "remaining": 0,
            "note": "no slab on this drive; nothing to move",
        }))
        .into_response();
    }
    {
        let vm = state.volume_manager.lock().await;
        if let Some(meta) = slabs.iter().find(|s| vm.is_metadata_slab(s)) {
            {
                return ApiError::conflict(format!(
                    "{path} carries slab {} which holds the volume metadata; a drain would leave the \
                     record with no home. Move the metadata first",
                    meta.0
                ));
            }
        }
    }
    let status = state.drains.write().await.start(
        path.clone(),
        slabs,
        state.gem.clone(),
        state.slab_registry.clone(),
        state.volume_manager.clone(),
    );
    let snapshot = status.read().await.clone();
    (axum::http::StatusCode::ACCEPTED, Json(snapshot)).into_response()
}

/// `GET /api/v1/drives/{id}/drain` — progress of the drain, if one was asked for.
async fn drain_status(State(state): State<Arc<AppState>>, Path(id): Path<String>) -> Response {
    let Some((_, path)) = find_drive(&state, &id).await else {
        return ApiError::not_found(format!("no open drive {id}"));
    };
    match state.drains.read().await.status(&path).await {
        Some(s) => Json(s).into_response(),
        None => ApiError::not_found(format!("no drain has been asked for on {path}")),
    }
}

/// `DELETE /api/v1/drives/{id}/drain` — stop a running drain. What has moved
/// stays moved; the slabs take allocations again.
async fn cancel_drain(State(state): State<Arc<AppState>>, Path(id): Path<String>) -> Response {
    let Some((_, path)) = find_drive(&state, &id).await else {
        return ApiError::not_found(format!("no open drive {id}"));
    };
    let drains = state.drains.read().await;
    match drains.get(&path) {
        Some(d) => {
            d.cancel();
            Json(serde_json::json!({ "drive": path, "cancelled": true })).into_response()
        }
        None => ApiError::not_found(format!("no drain has been asked for on {path}")),
    }
}

/// Start a drain unless one is already running. Returns whether it started.
async fn start_drain_now(state: &Arc<AppState>, path: String, slabs: Vec<crate::drive::slab::SlabId>) -> bool {
    if state.drains.read().await.is_running(&path).await {
        return false;
    }
    state.drains.write().await.start(
        path,
        slabs,
        state.gem.clone(),
        state.slab_registry.clone(),
        state.volume_manager.clone(),
    );
    true
}

/// What a drive watcher (stormdrive) tells us about a drive (#70 item 4).
#[derive(Debug, Deserialize)]
pub struct DriveHealthReport {
    /// `healthy`, `degraded`, `failing`, `failed`, `missing`.
    pub state: String,
    #[serde(default)]
    pub reason: Option<String>,
    /// Order a drain as well. Implied by `failed` and `missing`.
    #[serde(default)]
    pub drain: bool,
}

/// `POST /api/v1/drives/{id}/health` — stop trusting a drive before anyone
/// orders it out: its slabs take no new allocations, and every redundant
/// volume with a leg on them stops reading and writing that leg (the
/// unreplicated ones keep their only copy). `healthy` lifts the quarantine;
/// the volumes' failed sets clear on their next resync. `failed`/`missing`
/// (or `drain: true`) also starts a drain.
async fn drive_health(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    Json(report): Json<DriveHealthReport>,
) -> Response {
    // A failing report on the system disk would quarantine the node's only
    // slabs and order a drain of its root (#133): refused, said.
    if let Some(r) = refuse_system_disk(&state, &id, "quarantined or drained on a health report").await {
        return r;
    }
    let Some((dev, path)) = find_drive(&state, &id).await else {
        return ApiError::not_found(format!("no open drive {id}"));
    };
    let slabs = slabs_on_device(&state, &dev, &path).await;
    let state_lc = report.state.to_ascii_lowercase();
    let distrust = matches!(state_lc.as_str(), "degraded" | "failing" | "failed" | "missing");
    let healthy = state_lc == "healthy";
    if !distrust && !healthy {
        return ApiError::bad_request(format!(
            "unknown drive state '{}' (healthy, degraded, failing, failed, missing)", report.state
        ));
    }
    tracing::warn!(
        drive = %path, state = %state_lc, reason = report.reason.as_deref().unwrap_or("-"),
        "drive health reported"
    );
    let mut volumes_touched = Vec::new();
    {
        let mut reg = state.slab_registry.write().await;
        for s in &slabs {
            reg.set_quarantined(*s, distrust);
        }
    }
    if distrust {
        let mut vm = state.volume_manager.lock().await;
        for s in &slabs {
            volumes_touched.extend(vm.distrust_slab(*s).await);
        }
    }
    volumes_touched.sort_by_key(|v| v.0);
    volumes_touched.dedup();
    // A drive that is a RAID set's member (#252): a drive reported failed is
    // failed out of its set, and the set takes a spare. One reported missing
    // is failed as missing (#256): the set keeps its bitmap, so the drive, if
    // it comes back, is re-added with only what it missed. One reported
    // failing is replaced by a spare while it still serves (#256), so the set
    // keeps full redundancy through it. Degraded is reported, not acted on.
    let mut raid_member = None;
    if let Some((array_id, slot)) = crate::mgmt::raid_sets::member_of(&state, &dev).await {
        let array = state.arrays.read().await.get(&array_id).map(|i| i.array.clone());
        let why = format!("drive reported {state_lc}: {}", report.reason.as_deref().unwrap_or("-"));
        let (mut failed, mut replacing) = (false, None);
        if let Some(a) = array {
            match state_lc.as_str() {
                "failed" => failed = a.fail_member(slot, &why),
                "missing" => failed = a.fail_member_missing(slot, &why),
                "failing" => match a.replace_failing(slot).await {
                    Ok(u) => replacing = u,
                    Err(e) => tracing::warn!("{path}: failing, and its slot could not be replaced: {e}"),
                },
                _ => {}
            }
            a.persist_if_dirty().await;
        }
        raid_member = Some(serde_json::json!({ "array": array_id.0, "slot": slot, "failed": failed, "replacing_with": replacing }));
    }
    // Rebuild every redundant volume with a member here, most endangered
    // first, onto drives of its own choosing (#146).
    let rebuild_job = if distrust && state.rebuilds.automatic() && !volumes_touched.is_empty() {
        Some(
            state
                .rebuilds
                .start(format!("drive {path} {state_lc}"), Some(path.clone()), volumes_touched.clone())
                .await,
        )
    } else {
        None
    };
    let mut drain_started = false;
    let mut drain_after_rebuild = false;
    if distrust && (report.drain || matches!(state_lc.as_str(), "failed" | "missing")) && !slabs.is_empty() {
        let holds_meta = {
            let vm = state.volume_manager.lock().await;
            slabs.iter().any(|s| vm.is_metadata_slab(s))
        };
        if !holds_meta {
            match rebuild_job {
                // The rebuild moves the redundant volumes off, from their
                // surviving members; the drain then takes what has no
                // redundancy, from the drive itself, if it still answers.
                // Run together they would both move the same legs.
                Some(job) => {
                    let st = state.clone();
                    let (p, sl) = (path.clone(), slabs.clone());
                    tokio::spawn(async move {
                        st.rebuilds.wait(job).await;
                        start_drain_now(&st, p, sl).await;
                    });
                    drain_after_rebuild = true;
                }
                None => drain_started = start_drain_now(&state, path.clone(), slabs.clone()).await,
            }
        }
    }
    Json(serde_json::json!({
        "drive": path,
        "state": state_lc,
        "slabs": slabs.iter().map(|s| s.0.to_string()).collect::<Vec<_>>(),
        "quarantined": distrust,
        "raid_member": raid_member,
        "volumes_distrusting": volumes_touched.iter().map(|v| v.0.to_string()).collect::<Vec<_>>(),
        "drain_started": drain_started,
        "drain_after_rebuild": drain_after_rebuild,
        "rebuild": rebuild_job,
    }))
    .into_response()
}

#[derive(Debug, Deserialize)]
pub struct EmulateRequest {
    /// Fail the emulated drive (every I/O answers EIO), or recover it.
    pub failed: bool,
}

/// `POST /api/v1/drives/{id}/emulate {"failed": true|false}` — fail an
/// emulated drive on command, or recover it (#208): the rebuild test. Only
/// an emulated drive; a real one is answered 409.
async fn emulate(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    Json(req): Json<EmulateRequest>,
) -> Response {
    if let Some(r) = refuse_system_disk(&state, &id, "faulted").await {
        return r;
    }
    let Some((dev, path)) = find_drive(&state, &id).await else {
        return ApiError::not_found(format!("no open drive {id}"));
    };
    if dev.device_type() != crate::drive::DriveType::Emulated
        || !crate::drive::emulated::set_failed(&dev.id().path, req.failed)
    {
        return ApiError::conflict(format!("{path} is not an emulated drive"));
    }
    Json(serde_json::json!({ "drive": path, "emulated": emulated_state(dev.as_ref()) })).into_response()
}


#[derive(Debug, Deserialize, Default)]
pub struct FormatDriveRequest {
    /// The drive's serial (its path when it has none): said by a person,
    /// for this drive, in this request.
    #[serde(default)]
    pub confirm: Option<String>,
    /// `data` (the default here: a drive added to grow the pool) or `system`.
    #[serde(default)]
    pub role: Option<String>,
    #[serde(default)]
    pub tier: Option<String>,
    #[serde(default)]
    pub slot_size: Option<u64>,
}

/// One drive formatted at a time (#154).
static FORMATTING: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// `POST /api/v1/drives/{id}/format {confirm, role?, tier?, slot_size?}`
/// (#154): a person formats an offered drive as a slab. Destructive (#274).
/// Without `confirm` naming the drive the answer is 412 and names the risk;
/// a drive that carries our format is not formatted (409: it is adopted).
async fn format_drive(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    body: Option<Json<FormatDriveRequest>>,
) -> Response {
    let req = body.map(|b| b.0).unwrap_or_default();
    if let Some(r) = refuse_system_disk(&state, &id, "formatted").await {
        return r;
    }
    let found = {
        let drives = state.drives.read().await;
        drives.iter().find(|d| d.path == id || d.device.id().uuid.to_string() == id).map(|d| (d.device.clone(), d.path.clone()))
    };
    let Some((dev, path)) = found else {
        return ApiError::not_found(format!("no open drive {id}"));
    };
    let Ok(_one) = FORMATTING.try_lock() else {
        return ApiError::conflict("another drive is being formatted: one at a time".to_string());
    };
    // What it holds now, not when it was opened.
    let offer = offer_of(&state, &dev, &path).await;
    if let crate::mgmt::drive_offer::Offer::Ours { slabs, volumes } = offer {
        return ApiError::conflict(format!(
            "{path} carries our slab format ({slabs} slab(s), {volumes} volume(s)): it is adopted, not formatted"
        ));
    }
    let id_ = dev.id();
    let want = crate::mgmt::drive_offer::confirmation_of(&path, &id_.serial);
    if req.confirm.as_deref().map(str::trim) != Some(want.as_str()) {
        let why = crate::mgmt::drive_offer::risk(&path, &id_.model, &id_.serial, dev.capacity_bytes(), &offer);
        return (
            axum::http::StatusCode::PRECONDITION_FAILED,
            Json(serde_json::json!({ "error": why, "code": 412, "confirm": want, "holds": offer })),
        )
            .into_response();
    }
    tracing::warn!(drive = %path, holds = %offer.destroys(), "a person formats a drive (#154)");
    let fmt = super::slabs::FormatSlabRequest {
        device_path: path.clone(),
        tier: req.tier.unwrap_or_else(|| "hot".into()),
        slot_size: req.slot_size,
        domain: None,
        role: Some(req.role.unwrap_or_else(|| "data".into())),
        metadata_bytes: None,
        // Confirmed above, with what it holds named.
        force: true,
    };
    let resp = super::slabs::format_slab(State(state.clone()), Json(fmt)).await;
    if resp.status().is_success() {
        offer_of(&state, &dev, &path).await;
    }
    resp
}
