//! GET/POST/DELETE /api/v1/slabs — Slab extent store management.

use std::sync::Arc;

use axum::{
    Router,
    extract::{Path, State},
    routing::get,
    response::{IntoResponse, Response},
    Json,
};
use serde::{Serialize, Deserialize};

use super::{ApiError, ListResponse};
use crate::drive::slab::SlabId;
use crate::mgmt::AppState;
use crate::mgmt::config::human_size;
use crate::placement::topology::StorageTier;
use crate::volume::catalog::VolumeView;

#[derive(Debug, Serialize)]
pub struct SlabResponse {
    pub id: String,
    pub tier: String,
    /// `system` or `data` — whether an install may reformat this slab (#88).
    pub role: String,
    /// The slab's format: 1, or 2 (#158: metadata v2, slot indexes past 4 Gi).
    pub format: u32,
    /// What fails together with this slab: `drive=…`, or the wider chain a
    /// labelled drive gave it. Redundancy policies spread across these.
    pub domain: String,
    pub slot_size: u64,
    pub total_slots: u64,
    pub free_slots: u64,
    pub allocated_slots: u64,
    /// Freed slots waiting to be overwritten before they are free (#286);
    /// counted in `allocated_slots` until they are.
    pub erasing_slots: u64,
    /// What a slot freed here is overwritten with.
    pub erase: crate::drive::erase::EraseLevel,
    pub total_bytes: u64,
    pub total_bytes_human: String,
    pub free_bytes: u64,
    pub free_bytes_human: String,
    /// The drive the slab is on, by the identity stormdrive uses — serial,
    /// WWN, model — so a slab can be joined to a drive and a drive's free
    /// space read off its slabs (#136). For a slab in a partition, the disk.
    pub drive: DriveRef,
    /// What is promised out of this slab (#152, stormdrive#13): what is
    /// written on it plus its share of its pool's unwritten promise (thin
    /// volumes' room to grow), in proportion to what it can promise.
    pub committed_bytes: u64,
    /// The pool it promises into: `system`, `data`, or `array:<slab>` (#152).
    #[serde(skip_serializing_if = "String::is_empty")]
    pub pool: String,
}

/// A drive, named the way stormdrive names it.
#[derive(Debug, Clone, Serialize, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct DriveRef {
    pub serial: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub wwn: String,
    pub model: String,
    pub path: String,
}

impl DriveRef {
    /// The drive under a device — a partition's disk, not the partition.
    pub fn of(dev: &std::sync::Arc<dyn crate::drive::BlockDevice>) -> Self {
        let id = dev.drive_id();
        DriveRef { serial: id.serial, wwn: id.wwn, model: id.model, path: id.path }
    }
}

#[derive(Debug, Serialize)]
pub struct SlotResponse {
    pub slot_idx: u64,
    pub volume_id: String,
    pub virtual_extent_idx: u64,
    pub ref_count: u32,
    pub generation: u64,
}

#[derive(Debug, Deserialize)]
pub struct FormatSlabRequest {
    pub device_path: String,
    #[serde(default = "default_tier")]
    pub tier: String,
    pub slot_size: Option<u64>,
    /// Failure domain to record for the slab, `rung=value/…`. Defaults to
    /// the device's identity under whatever labels the drive carries.
    #[serde(default)]
    pub domain: Option<String>,
    /// `system` (the default — goldens, replaced by an image) or `data`
    /// (identity and state, which no install path may reformat).
    #[serde(default)]
    pub role: Option<String>,
    /// Bytes reserved in the slab for its own record of what it holds.
    ///
    /// A slab with no metadata region cannot say what volumes are on it, so
    /// the only statement of that lives wherever the engine happened to keep
    /// it — and storage that arrived as a drive has no such place.
    ///
    /// **Every role reserves one by default**, sized from the device. It was
    /// `data` alone, on the reasoning that outliving whatever formatted it is
    /// the entire point of that role — true, and not a reason for a system
    /// slab to be unable to answer. `image build` has always given both roles
    /// a region, so a disk this API formatted and a disk the image builder
    /// laid down behaved differently: `stormblock slab volumes` answered
    /// "keeps no volume metadata" for the first, the initramfs boot probe
    /// could not verify its boot volume, and the fallback the shutdown flush
    /// relies on — "each slab keeps its own copy, which is what adoption
    /// reads" — did not exist for it.
    ///
    /// Pass `0` for a slab that deliberately keeps no record of itself.
    #[serde(default)]
    pub metadata_bytes: Option<u64>,
    /// Destroy what is there (#894): a disk's partition table, or what a
    /// partition holds. Without it both are a 409.
    #[serde(default)]
    pub force: bool,
}

fn default_tier() -> String {
    "hot".to_string()
}

pub(crate) fn parse_tier(s: &str) -> Option<StorageTier> {
    StorageTier::parse(s)
}

async fn list_slabs(State(state): State<Arc<AppState>>) -> impl IntoResponse {
    metrics::counter!("stormblock_api_requests_total", "endpoint" => "slabs", "method" => "list").increment(1);
    let acc = crate::mgmt::capacity::account_now(&state).await;
    crate::lockwatch::step("account");
    let reg = state.slab_registry.read().await;
    crate::lockwatch::step("registry");
    let items: Vec<SlabResponse> = reg.iter()
        .map(|(id, slab)| {
            let slot_size = slab.slot_size();
            let total = slab.total_slots();
            let free = slab.free_slots();
            let allocated = slab.allocated_slots();
            SlabResponse {
                id: id.0.to_string(),
                tier: format!("{}", slab.tier()),
                role: slab.role().to_string(),
                format: slab.format_version(),
                domain: reg.domain_of(id).to_string(),
                drive: DriveRef::of(slab.device()),
                slot_size,
                total_slots: total,
                free_slots: free,
                allocated_slots: allocated,
                erasing_slots: slab.erasing_slots(),
                erase: slab.erase_level(),
                total_bytes: total * slot_size,
                total_bytes_human: human_size(total * slot_size),
                free_bytes: free * slot_size,
                free_bytes_human: human_size(free * slot_size),
                committed_bytes: acc.slab_committed.get(id).copied().unwrap_or(allocated * slot_size),
                pool: acc.slab_pool.get(id).cloned().unwrap_or_default(),
            }
        })
        .collect();
    let count = items.len();
    Json(ListResponse { items, count })
}

async fn get_slab(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> Response {
    metrics::counter!("stormblock_api_requests_total", "endpoint" => "slabs", "method" => "get").increment(1);
    let uuid = match id.parse::<uuid::Uuid>() {
        Ok(u) => u,
        Err(_) => return ApiError::bad_request(format!("invalid UUID: {id}")),
    };
    let slab_id = SlabId(uuid);

    let acc = crate::mgmt::capacity::account_now(&state).await;
    let reg = state.slab_registry.read().await;
    match reg.get(&slab_id) {
        Some(slab) => {
            let slot_size = slab.slot_size();
            let total = slab.total_slots();
            let free = slab.free_slots();
            let allocated = slab.allocated_slots();
            Json(SlabResponse {
                id: slab_id.0.to_string(),
                tier: format!("{}", slab.tier()),
                role: slab.role().to_string(),
                format: slab.format_version(),
                domain: reg.domain_of(&slab_id).to_string(),
                drive: DriveRef::of(slab.device()),
                slot_size,
                total_slots: total,
                free_slots: free,
                allocated_slots: allocated,
                erasing_slots: slab.erasing_slots(),
                erase: slab.erase_level(),
                total_bytes: total * slot_size,
                total_bytes_human: human_size(total * slot_size),
                free_bytes: free * slot_size,
                free_bytes_human: human_size(free * slot_size),
                committed_bytes: acc.slab_committed.get(&slab_id).copied().unwrap_or(allocated * slot_size),
                pool: acc.slab_pool.get(&slab_id).cloned().unwrap_or_default(),
            }).into_response()
        }
        None => ApiError::not_found(format!("slab {uuid} not found")),
    }
}

pub(crate) async fn format_slab(
    State(state): State<Arc<AppState>>,
    Json(req): Json<FormatSlabRequest>,
) -> Response {
    metrics::counter!("stormblock_api_requests_total", "endpoint" => "slabs", "method" => "format").increment(1);

    let tier = match parse_tier(&req.tier) {
        Some(t) => t,
        None => return ApiError::bad_request(format!("invalid tier '{}' (use {})", req.tier, StorageTier::NAMES)),
    };

    let slot_size = req.slot_size.unwrap_or(crate::drive::slab::DEFAULT_SLOT_SIZE);

    // A partition by its name (#894). A path that is not there is a file to
    // make, except under /dev.
    let mut req = req;
    if !req.device_path.contains("://") {
        req.device_path = match crate::drive::member::resolve(&req.device_path).await {
            Ok(p) => p,
            Err(e) => return ApiError::bad_request(format!("cannot open device '{}': {e}", req.device_path)),
        };
    }

    let role = match req.role.as_deref() {
        Some(r) => match crate::drive::slab::SlabRole::parse(r) {
            Some(r) => r,
            None => return ApiError::bad_request(format!("invalid role '{r}' (use system or data)")),
        },
        None => crate::drive::slab::SlabRole::System,
    };

    // Formatting destroys what is there, and a data slab holds the one thing
    // on the node nothing can mint again. Refuse unless the caller says, in
    // this request, that a data slab is what it means to write (#88).
    if role != crate::drive::slab::SlabRole::Data {
        if let Ok(dev) = crate::drive::open_path(&req.device_path, true).await {
            if let Ok(slab) = crate::drive::slab::Slab::open(dev).await {
                if slab.is_data() {
                    return ApiError::conflict(format!(
                        "{} already holds a data slab ({}); pass \"role\": \"data\" to replace it",
                        req.device_path,
                        slab.slab_id().0
                    ));
                }
            }
        }
    }

    // In use, a partitioned disk, or a partition with something on it (#894).
    if crate::drive::is_block_device(&req.device_path) {
        let real = std::fs::canonicalize(&req.device_path)
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_else(|_| req.device_path.clone());
        if let Some(why) = crate::mgmt::drive_busy::engine_reasons(&state, &real).await.into_iter().next() {
            return ApiError::conflict(format!("refusing to format {}: {why}", req.device_path));
        }
    }
    let member = match crate::drive::member::format_check(&req.device_path, req.force).await {
        Ok(m) => m,
        Err(e) => return ApiError::conflict(e),
    };

    // Open the device
    // A block device is opened O_DIRECT as the drive it is (#140); only a
    // path that is not one — a test's scratch file — is created as a file.
    let opened = if crate::drive::is_block_device(&req.device_path) || req.device_path.contains("://") {
        crate::drive::open_path(&req.device_path, false).await
    } else {
        crate::drive::filedev::FileDevice::open(&req.device_path)
            .await
            .map(|d| Arc::new(d) as Arc<dyn crate::drive::BlockDevice>)
    };
    let device = match opened {
        Ok(d) => d,
        Err(e) => return ApiError::bad_request(format!("cannot open device '{}': {e}", req.device_path)),
    };

    let domain = match req.domain.as_deref() {
        Some(d) => match crate::placement::domain::FailureDomain::parse(d) {
            Ok(d) => Some(d),
            Err(e) => return ApiError::bad_request(e),
        },
        None => None,
    };
    // Every slab keeps its own record unless told otherwise. For a data slab
    // that is the reason the role exists — surviving the thing that would
    // otherwise hold it — and for a system slab it is what lets anything ask
    // what is on the disk without attaching it.
    //
    // Size that region from the drive, not from a constant. A volume record
    // carries its whole extent map, so what the region has to hold scales
    // with the slots the slab can hand out — an 11 GB volume is some eleven
    // thousand extents on its own. A flat 4 MiB fits a small slab and is
    // several times too small for a large one, and the way that failure
    // presented was not "out of space": writes kept being acknowledged and
    // nothing was durable, so a restart came back with a fraction of its
    // volumes and a published release that had never been on disk.
    // A partition may be made longer later (#894).
    let grow_to = member.map_or(0, |m| m.growth());
    let meta_bytes = req
        .metadata_bytes
        .unwrap_or_else(|| crate::drive::slab::auto_metadata_bytes(device.capacity_bytes().max(grow_to), slot_size));
    let opts = crate::drive::slab::SlabFormat::new(slot_size, tier)
        .with_role(role)
        .with_growth(grow_to)
        .with_metadata(meta_bytes);
    // On a task of its own (#363, #141's shape): a caller that stops
    // waiting does not cut a format short with the drive half laid and the
    // slab unregistered. The format is bounded (one step of the slot table
    // whatever the drive's size), so the caller rarely has to.
    let vm = state.volume_manager.clone();
    crate::lockwatch::spawn_owing(
        format_and_register(state, device, opts, domain, tier, role, slot_size),
        move || async move {
            if let Err(e) = crate::volume::VolumeManager::persist_detached_checked(&vm).await {
                tracing::error!("slab format: the volume metadata was not written: {e}");
            }
        },
    )
    .await
    .unwrap_or_else(|e| ApiError::internal(format!("slab format task: {e}")))
}

async fn format_and_register(
    state: Arc<AppState>,
    device: Arc<dyn crate::drive::BlockDevice>,
    opts: crate::drive::slab::SlabFormat,
    domain: Option<crate::placement::domain::FailureDomain>,
    tier: crate::placement::topology::StorageTier,
    role: crate::drive::slab::SlabRole,
    slot_size: u64,
) -> Response {
    match crate::drive::slab::Slab::format_with(device, opts).await {
        Ok(mut slab) => {
            // Its checksums (#869), where `[checksums] create` says so.
            slab.prepare_sums().await;
            let slab_id = slab.slab_id();
            let total = slab.total_slots();
            // A slab with a region for its own record should be keeping one.
            // Registering it without saying so left the record living only in
            // whatever directory the engine happened to have — which for
            // storage that arrives as a drive is nowhere, so its contents did
            // not survive a restart.
            let carries_metadata = slab.has_metadata_region();
            let slab_format = slab.format_version();
            let free = slab.free_slots();
            let allocated = slab.allocated_slots();
            let slab_domain = {
                let mut reg = state.slab_registry.write().await;
                match domain {
                    Some(d) => reg.add_in_domain(slab, d),
                    None => reg.add(slab),
                }
                (
                    reg.domain_of(&slab_id).to_string(),
                    reg.get(&slab_id).map(|s| (DriveRef::of(s.device()), s.erase_level())),
                )
            };
            let (slab_domain, drive) = slab_domain;
            let reg_erase = drive.as_ref().map(|d| d.1).unwrap_or_default();
            let drive = drive.map(|d| d.0);
            if carries_metadata {
                let mut vm = state.volume_manager.lock().await;
                let mut slabs = vm.metadata_slabs().to_vec();
                if !slabs.contains(&slab_id) {
                    slabs.push(slab_id);
                    vm.persist_to_slabs(slabs);
                }
            }
            let resp = SlabResponse {
                id: slab_id.0.to_string(),
                tier: format!("{}", tier),
                role: role.to_string(),
                format: slab_format,
                domain: slab_domain,
                drive: drive.unwrap_or(DriveRef {
                    serial: String::new(),
                    wwn: String::new(),
                    model: String::new(),
                    path: String::new(),
                }),
                slot_size,
                total_slots: total,
                free_slots: free,
                allocated_slots: allocated,
                erasing_slots: 0,
                erase: reg_erase,
                total_bytes: total * slot_size,
                total_bytes_human: human_size(total * slot_size),
                free_bytes: free * slot_size,
                free_bytes_human: human_size(free * slot_size),
                committed_bytes: allocated * slot_size,
                pool: String::new(),
            };
            (axum::http::StatusCode::CREATED, Json(resp)).into_response()
        }
        Err(e) => ApiError::internal(format!("failed to format slab: {e}")),
    }
}

async fn delete_slab(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> Response {
    metrics::counter!("stormblock_api_requests_total", "endpoint" => "slabs", "method" => "delete").increment(1);
    let uuid = match id.parse::<uuid::Uuid>() {
        Ok(u) => u,
        Err(_) => return ApiError::bad_request(format!("invalid UUID: {id}")),
    };
    let slab_id = SlabId(uuid);

    let mut reg = state.slab_registry.write().await;
    match reg.get(&slab_id) {
        Some(slab) => {
            if slab.allocated_slots() > 0 {
                return ApiError::conflict("cannot delete slab with allocated slots — evacuate first");
            }
        }
        None => return ApiError::not_found(format!("slab {uuid} not found")),
    }
    reg.remove(&slab_id);
    axum::http::StatusCode::NO_CONTENT.into_response()
}

async fn list_slots(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> Response {
    metrics::counter!("stormblock_api_requests_total", "endpoint" => "slots", "method" => "list").increment(1);
    let uuid = match id.parse::<uuid::Uuid>() {
        Ok(u) => u,
        Err(_) => return ApiError::bad_request(format!("invalid UUID: {id}")),
    };
    let slab_id = SlabId(uuid);

    // The table read with the registry let go (#155, #269).
    let source = state.slab_registry.read().await.get(&slab_id).map(|s| s.view_source());
    match source {
        Some(source) => {
            let slots = match source.read().await {
                Ok(s) => s,
                Err(e) => return ApiError::internal(format!("reading slab {uuid}'s slot table: {e}")),
            };
            let mut items = Vec::new();
            for (idx, slot) in slots {
                {
                    if !slot.state.is_owned() {
                        continue;
                    }
                    items.push(SlotResponse {
                        slot_idx: idx,
                        volume_id: slot.volume_id.0.to_string(),
                        virtual_extent_idx: slot.virtual_extent_idx,
                        ref_count: slot.ref_count,
                        generation: slot.generation,
                    });
                }
            }
            let count = items.len();
            Json(ListResponse { items, count }).into_response()
        }
        None => ApiError::not_found(format!("slab {uuid} not found")),
    }
}

/// Most orphans listed in one response — the counts are always exact, only
/// the sample is bounded.
const MAX_ORPHANS_REPORTED: usize = 100;

#[derive(Debug, Deserialize, Default)]
pub struct GcQuery {
    /// Report what would be freed, without freeing it.
    #[serde(default)]
    pub dry_run: bool,
    /// Cap on slots freed by this pass.
    pub max_reclaim: Option<usize>,
}

#[derive(Debug, Serialize)]
pub struct OrphanResponse {
    pub slab_id: String,
    pub slot_idx: u64,
    /// Owner recorded in the slot table — usually a volume that no longer
    /// exists. Informational; liveness is decided by the extent map.
    pub stale_owner: String,
    pub virtual_extent_idx: u64,
    pub ref_count: u32,
}

#[derive(Debug, Serialize)]
pub struct GcRunResponse {
    pub slabs_scanned: usize,
    pub slots_scanned: u64,
    pub live: u64,
    pub in_flight: usize,
    pub orphans_found: usize,
    pub reclaimed: usize,
    pub bytes_reclaimed: u64,
    pub bytes_reclaimed_human: String,
    pub deferred: usize,
    pub dry_run: bool,
    pub orphans: Vec<OrphanResponse>,
    pub orphans_truncated: bool,
}

/// POST /api/v1/slabs/gc — reclaim slab slots no volume maps.
///
/// One pass, run now. The background collector does the same thing on a
/// timer; this is for when an operator wants the space back immediately, or
/// wants to see what a pass would do (`?dry_run=true`).
pub async fn run_gc(
    State(state): State<Arc<AppState>>,
    axum::extract::Query(q): axum::extract::Query<GcQuery>,
) -> Response {
    // Nothing freed while the volume records are not being written (#428).
    if !q.dry_run {
        if let Some(fault) = state.durability.lock().unwrap_or_else(|e| e.into_inner()).clone() {
            return ApiError::conflict(format!(
                "the volume records are not being written ({fault}): a slot nothing maps may be a volume \
                 whose record was lost, not a leak; nothing is freed until records persist (dry_run=true \
                 to look)"
            ));
        }
    }
    let report = crate::volume::gc::run_once(
        &state.gem,
        &state.slab_registry,
        crate::volume::gc::GcOptions {
            dry_run: q.dry_run,
            confirm_against: None,
            max_reclaim: q.max_reclaim,
        },
    )
    .await;

    let truncated = report.orphans.len() > MAX_ORPHANS_REPORTED;
    Json(GcRunResponse {
        slabs_scanned: report.slabs_scanned,
        slots_scanned: report.slots_scanned,
        live: report.live,
        in_flight: report.in_flight,
        orphans_found: report.orphans.len(),
        reclaimed: report.reclaimed,
        bytes_reclaimed: report.bytes_reclaimed,
        bytes_reclaimed_human: human_size(report.bytes_reclaimed),
        deferred: report.deferred,
        dry_run: report.dry_run,
        orphans: report
            .orphans
            .iter()
            .take(MAX_ORPHANS_REPORTED)
            .map(|o| OrphanResponse {
                slab_id: o.slab_id.to_string(),
                slot_idx: o.slot_idx,
                stale_owner: o.volume_id.to_string(),
                virtual_extent_idx: o.virtual_extent_idx,
                ref_count: o.ref_count,
            })
            .collect(),
        orphans_truncated: truncated,
    })
    .into_response()
}

/// GET /api/v1/slabs/gc — what the background collector last found.
pub async fn gc_status(State(state): State<Arc<AppState>>) -> Response {
    let cfg = &state.config.gc;
    let last = match &state.last_gc {
        Some(l) => l.read().await.clone(),
        None => None,
    };
    Json(serde_json::json!({
        "enabled": cfg.enabled,
        "interval_secs": cfg.interval_secs,
        "confirm_passes": cfg.confirm_passes,
        "max_reclaim_per_pass": cfg.max_reclaim_per_pass,
        "dry_run": cfg.dry_run,
        "running": state.last_gc.is_some(),
        "last_pass": last,
    }))
    .into_response()
}

/// `GET /api/v1/slabs/pool` — the pool as a whole: how full it is, and what
/// the pressure watcher is doing about it (#18).
///
/// Per-slab numbers were always available and nothing summed them, so the one
/// question an operator actually asks — is this node about to run out of
/// physical space — had no answer. Thin volumes overcommit, so it cannot be
/// inferred from what the volumes report either.
pub async fn pool_status(State(state): State<Arc<AppState>>) -> Response {
    metrics::counter!("stormblock_api_requests_total", "endpoint" => "slabs", "method" => "pool")
        .increment(1);

    // The watcher's own view when there is one — it carries the decision
    // history. Otherwise sample directly, so the accounting is available on a
    // node that never enabled growth.
    let capacity = crate::mgmt::capacity::report(&state).await;
    if let Some(cell) = &state.pool_pressure {
        if let Some(status) = cell.read().await.clone() {
            let mut v = serde_json::to_value(status).unwrap_or_default();
            if let Some(o) = v.as_object_mut() {
                o.insert("capacity".into(), capacity);
            }
            return Json(v).into_response();
        }
    }

    let usage = crate::volume::pressure::PoolUsage::sample(&state.slab_registry).await;
    Json(serde_json::json!({
        "enabled": false,
        "high_water_pct": null,
        "used_pct": usage.used_pct(),
        "under_pressure": false,
        "usage": usage,
        "sources_remaining": 0,
        "slabs_added": 0,
        "capacity": capacity,
    }))
    .into_response()
}

/// Whether this node's volume record is reaching the disk, and how close each
/// slab is to not being able to hold it.
///
/// Worth asking before trusting that anything created here will come back.
/// The failure this reports is not one a caller ever sees: the volume is
/// created, the write is acknowledged, and only a restart says otherwise.
pub async fn durability(State(state): State<Arc<AppState>>) -> Response {
    metrics::counter!("stormblock_api_requests_total", "endpoint" => "slabs", "method" => "durability")
        .increment(1);

    refresh_durability_report(&state);
    let report = state.durability_report.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let Some((_, slabs)) = report else {
        return (axum::http::StatusCode::SERVICE_UNAVAILABLE, "durability report is initializing").into_response();
    };
    let fault = state.durability.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let sum = summarize(fault.as_deref(), &slabs);
    let short = &sum.short;
    let stale = &sum.stale;
    Json(serde_json::json!({
        "ok": sum.ok,
        "fault": fault,
        "slabs": slabs,
        "stale": if stale.is_empty() { serde_json::Value::Null } else {
            serde_json::json!({
                "slabs": stale,
                "note": "these slabs' own metadata regions are full and their copy of the volume \
                         record is behind; metadata.v2 in the data directory holds the record and \
                         restore reads it first. Each is written whole again once the node holds a \
                         fifth fewer volumes than when it filled, and at a restart",
            })
        },
        "remedy": if short.is_empty() { serde_json::Value::Null } else {
            serde_json::json!(
                "a slab's metadata region is too small for the record it has to hold; \
                 reformat it with a larger region (the size is chosen from capacity \
                 automatically) or move volumes off it"
            )
        },
    }))
    .into_response()
}

/// Whether the volume record is being kept, in short (#587): what
/// `/api/v1/slabs/durability` says in `ok`, and the open health's `metadata`.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct DurabilitySummary {
    pub ok: bool,
    /// Slabs whose own region filled while `metadata.v2` holds the record.
    pub stale: Vec<String>,
    /// Slabs whose region cannot hold the record, and that are not stale.
    pub short: Vec<String>,
}

/// The rule, in one place. A stale slab (#583) does not count against `ok`
/// (#587): its own copy is behind, but `metadata.v2` in the data directory
/// holds the record and restore reads it first. Counted, a node whose every
/// write is durable read as broken for as long as the region stayed full.
pub fn summarize(fault: Option<&str>, slabs: &[crate::volume::MetadataPressure]) -> DurabilitySummary {
    let short: Vec<String> = slabs.iter().filter(|s| !s.fits && !s.stale).map(|s| s.slab_id.clone()).collect();
    let stale: Vec<String> = slabs.iter().filter(|s| s.stale).map(|s| s.slab_id.clone()).collect();
    DurabilitySummary { ok: fault.is_none() && short.is_empty(), stale, short }
}

/// Only the publisher scans metadata. HTTP readers clone a complete report
/// and never wait for either the manager or the registry (#824).
pub(crate) fn refresh_durability_report(state: &Arc<AppState>) {
    use std::sync::atomic::Ordering;
    if state.durability_refreshed_at.lock().unwrap_or_else(|e| e.into_inner())
        .is_some_and(|at| at.elapsed() < std::time::Duration::from_secs(5)) {
        return;
    }
    if state.durability_refreshing.compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire).is_err() {
        return;
    }
    let state = state.clone();
    tokio::spawn(async move {
        let report = crate::volume::VolumeManager::metadata_pressure_unlocked(&state.volume_manager).await;
        *state.durability_report.lock().unwrap_or_else(|e| e.into_inner()) = Some(report);
        *state.durability_refreshed_at.lock().unwrap_or_else(|e| e.into_inner()) = Some(std::time::Instant::now());
        state.durability_refreshing.store(false, Ordering::Release);
    });
}

/// For the open health (#587): read without waiting on the volume manager
/// (#571); while it is busy, the last reading, or nothing before the first.
pub async fn summary_for_health(state: &Arc<AppState>) -> Option<DurabilitySummary> {
    refresh_durability_report(state);
    let fault = state.durability.lock().unwrap_or_else(|e| e.into_inner()).clone();
    state.durability_report.lock().unwrap_or_else(|e| e.into_inner()).as_ref()
        .map(|(_, slabs)| summarize(fault.as_deref(), slabs))
}

/// `POST /api/v1/slabs/{id}/upgrade` (#158): migrate a metadata slab to
/// format 2 in place, from the record the engine holds for it. Destructive
/// (#274): an engine before #158 cannot open the slab afterwards.
async fn upgrade_slab(State(state): State<Arc<AppState>>, Path(id): Path<String>) -> Response {
    let Ok(uuid) = id.parse::<uuid::Uuid>() else {
        return ApiError::bad_request(format!("invalid UUID: {id}"));
    };
    let slab_id = SlabId(uuid);
    {
        let reg = state.slab_registry.read().await;
        match reg.get(&slab_id) {
            None => return ApiError::not_found(format!("slab {id} not found")),
            Some(s) if s.format_version() == crate::drive::slab::SLAB_VERSION_2 => {
                return Json(serde_json::json!({ "id": id, "format": 2, "upgraded": false })).into_response()
            }
            Some(s) if !s.has_metadata_region() => {
                return ApiError::conflict(format!("slab {id} keeps no volume metadata: there is nothing to migrate"))
            }
            Some(_) => {}
        }
    }
    let vm = state.volume_manager.lock().await;
    match vm.upgrade_slabs(Some(slab_id)).await.into_iter().next() {
        Some((_, Ok(()))) => {
            vm.persist().await;
            Json(serde_json::json!({ "id": id, "format": 2, "upgraded": true })).into_response()
        }
        Some((_, Err(e))) => ApiError::conflict(format!("slab {id}: {e}")),
        None => ApiError::conflict(format!("slab {id} is not one of the engine's metadata slabs")),
    }
}

/// `POST /api/v1/slabs/{id}/grow` (#894): take what the slab's device has
/// gained, in place, while it serves. 409 when the device is smaller than
/// the slab.
async fn grow_slab(State(state): State<Arc<AppState>>, Path(id): Path<String>) -> Response {
    let Ok(uuid) = id.parse::<uuid::Uuid>() else {
        return ApiError::bad_request(format!("invalid UUID: {id}"));
    };
    let slab_id = SlabId(uuid);
    let slot_size = match state.slab_registry.read().await.get(&slab_id) {
        Some(s) => s.slot_size(),
        None => return ApiError::not_found(format!("slab {id} not found")),
    };
    let vm = state.volume_manager.lock().await;
    match vm.grow_slab(slab_id).await {
        Ok((before, after, short)) => Json(serde_json::json!({
            "id": id,
            "slots_before": before,
            "slots_after": after,
            "added_bytes": (after - before) * slot_size,
            "short": short,
        }))
        .into_response(),
        Err(e) => ApiError::conflict(e.to_string()),
    }
}

/// `POST /api/v1/slabs/rebalance` (#154): plan moving extents from fuller
/// slabs onto emptier ones of the same pool; with `"dry_run": false`, run the
/// plan in the background. A dry run is the default. 409 while one runs.
async fn rebalance_start(
    State(state): State<Arc<AppState>>,
    body: Option<Json<crate::rebalance::Request>>,
) -> Response {
    let req = body.map(|Json(r)| r).unwrap_or(crate::rebalance::Request {
        dry_run: true,
        pool: None,
        max_moves: None,
        max_bytes_per_sec: None,
    });
    if let Some(p) = &req.pool {
        if !p.eq_ignore_ascii_case("system") && !p.eq_ignore_ascii_case("data") {
            return ApiError::bad_request(format!("pool {p:?}: system or data"));
        }
    }
    if state.rebalance.lock().await.running().await {
        return ApiError::conflict("a rebalance is running: GET /api/v1/slabs/rebalance, or DELETE it".to_string());
    }
    // Each volume's rung from the published catalog, without taking the
    // manager while a slow plan is starting.
    let (spread, affine): (
        std::collections::HashMap<crate::volume::VolumeId, String>,
        std::collections::HashSet<crate::volume::VolumeId>,
    ) = {
        let Some(catalog) = state.volume_catalog.latest() else {
            return ApiError::internal("volume catalog has not been published");
        };
        let ids = catalog.volume_ids();
        (
            ids.iter().filter_map(|id| catalog.get_volume_handle(id).map(|h| (*id, h.redundancy().spread.clone()))).collect(),
            ids.iter().copied().filter(|id| catalog.get_volume_handle(id).is_some_and(|h| h.affine())).collect(),
        )
    };
    let snapshot = {
        let _pin = match crate::volume::gem::pin_resident(&state.gem).await {
            Ok(p) => p,
            Err(e) => return ApiError::internal(format!("loading extent maps: {e}")),
        };
        // Copy one volume at a time. Rebalance is advisory and each move
        // rechecks live placement; it need not keep the global map locked
        // through the full planning walk.
        let ids = state.gem.read().await.resident_ids();
        let mut snapshot = crate::volume::gem::GlobalExtentMap::new();
        for id in ids {
            let map = state.gem.read().await.get_volume_map(&id).cloned();
            if let Some(map) = map {
                snapshot.restore_volume_map(id, map);
            }
        }
        snapshot
    };
    let registry = {
        let r = state.slab_registry.read().await;
        crate::rebalance::PlanRegistry::capture(&r)
    };
    let plan = crate::rebalance::plan(
        &snapshot,
        &registry,
        &spread,
        &affine,
        req.pool.as_deref(),
        req.max_moves.unwrap_or(crate::rebalance::DEFAULT_MAX_MOVES),
    );
    if req.dry_run || plan.list.is_empty() {
        return Json(serde_json::json!({ "dry_run": req.dry_run, "plan": plan })).into_response();
    }
    let summary = serde_json::to_value(&plan).unwrap_or_default();
    let status = state.rebalance.lock().await.start(
        plan.list,
        req.max_bytes_per_sec,
        state.gem.clone(),
        state.slab_registry.clone(),
        state.volume_manager.clone(),
    );
    let snapshot = status.read().await.clone();
    (axum::http::StatusCode::ACCEPTED, Json(serde_json::json!({ "dry_run": false, "plan": summary, "status": snapshot })))
        .into_response()
}

/// `GET /api/v1/slabs/rebalance`: the last rebalance's progress.
async fn rebalance_status(State(state): State<Arc<AppState>>) -> Response {
    match state.rebalance.lock().await.status().await {
        Some(s) => Json(s).into_response(),
        None => ApiError::not_found("no rebalance has run".to_string()),
    }
}

/// `DELETE /api/v1/slabs/rebalance`: stop it after the move under way; what
/// moved stays moved, and is made durable.
async fn rebalance_cancel(State(state): State<Arc<AppState>>) -> Response {
    let r = state.rebalance.lock().await;
    if r.running().await && r.cancel() {
        Json(serde_json::json!({ "cancelled": true })).into_response()
    } else {
        ApiError::not_found("no rebalance is running".to_string())
    }
}

pub fn router(state: Arc<AppState>) -> Router {
    Router::new()
        .route("/", get(list_slabs).post(format_slab))
        // Before /{id}: "gc" is a verb here, not a slab id.
        .route("/gc", get(gc_status).post(run_gc))
        // Likewise "pool": the aggregate over every slab, not one of them.
        .route("/pool", get(pool_status))
        .route("/rebalance", get(rebalance_status).post(rebalance_start).delete(rebalance_cancel))
        // Likewise "durability": whether the record is actually being written.
        .route("/durability", get(durability))
        .route("/{id}", get(get_slab).delete(delete_slab))
        .route("/{id}/slots", get(list_slots))
        .route("/{id}/upgrade", axum::routing::post(upgrade_slab))
        .route("/{id}/grow", axum::routing::post(grow_slab))
        .with_state(state)
}

#[cfg(test)]
mod durability_summary_tests {
    use super::*;
    use crate::volume::MetadataPressure;

    fn slab(id: &str, fits: bool, stale: bool) -> MetadataPressure {
        MetadataPressure { slab_id: id.into(), volumes: 1, needed_bytes: 10, capacity_bytes: 10, fits, stale }
    }

    #[test]
    fn a_stale_slab_is_named_and_not_counted_against_ok() {
        let s = summarize(None, &[slab("a", true, false), slab("b", false, true)]);
        assert!(s.ok);
        assert_eq!(s.stale, ["b"]);
        assert!(s.short.is_empty());
    }

    #[test]
    fn a_slab_short_of_room_or_a_fault_is_not_ok() {
        let s = summarize(None, &[slab("a", false, false)]);
        assert!(!s.ok);
        assert_eq!(s.short, ["a"]);
        assert!(!summarize(Some("persist failed"), &[slab("a", true, false)]).ok);
    }

    #[tokio::test]
    async fn durability_answers_from_last_report_while_manager_is_held() {
        let vm = crate::volume::VolumeManager::new(4096);
        let registry = vm.registry().clone();
        let gem = vm.gem().clone();
        let state = Arc::new(AppState::new(
            crate::mgmt::config::StormBlockConfig::default(),
            vm,
            registry,
            gem,
        ));
        *state.durability_report.lock().unwrap() = Some((None, vec![slab("a", true, false)]));
        let guard = state.volume_manager.lock().await;
        let response = tokio::time::timeout(std::time::Duration::from_millis(100), durability(State(state.clone())))
            .await.expect("GET waited for the manager");
        assert_eq!(response.status(), axum::http::StatusCode::OK);
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["slabs"][0]["slab_id"], "a");
        drop(guard);
    }
}
