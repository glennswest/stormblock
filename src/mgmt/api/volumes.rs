//! GET/POST/DELETE /api/v1/volumes — volume management + snapshots.

#[allow(unused_imports)]
use crate::volume::catalog::VolumeView;
use std::sync::Arc;
use axum::body::Bytes;

use axum::{
    Router,
    extract::{Path, Query, State},
    routing::get,
    response::{IntoResponse, Response},
    Json,
};
use serde::{Serialize, Deserialize};
use uuid::Uuid;

use super::ApiError;
use crate::drive::BlockDevice;
use crate::mgmt::AppState;
use crate::mgmt::config::{human_size, parse_size};
use crate::raid::RaidArrayId;
use crate::volume::VolumeId;

#[derive(Debug, Serialize)]
pub struct VolumeResponse {
    pub id: Uuid,
    pub name: String,
    pub virtual_size_bytes: u64,
    pub virtual_size_human: String,
    /// Bytes this volume alone holds — what freeing it would give back.
    ///
    /// **Not its size, and not what it reads.** A copy-on-write clone maps
    /// every extent of its parent and owns none of them until it is written
    /// to, so a fresh clone of an 11 GB golden is 0 here. This counted mapped
    /// extents until now, which reported every clone at full size and made
    /// the thin-provisioning the whole engine is built on invisible.
    pub allocated_bytes: u64,
    pub allocated_human: String,
    /// Bytes this volume reads through but does not own — its parent's,
    /// shared. Real on the drive; not this volume's to free.
    ///
    /// Reported beside `allocated` rather than folded into it, because a
    /// clone showing 0 allocated and nothing else reads as empty, when what
    /// is true is "costs nothing yet, and contains 11 GB".
    pub shared_bytes: u64,
    pub shared_human: String,
    pub array_id: Option<Uuid>,
    /// Filesystem UUID, for a volume cloned from a preformatted template. Each
    /// clone gets its own, stamped at clone time (#38).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fs_uuid: Option<Uuid>,
    /// How the volume is protected: `none`, `mirror:2`, `raid5:4+1`, …
    pub redundancy: String,
    /// A single-copy volume's layout (#153): `affine` (one drive while it
    /// has room, the default) or `spread`. Absent for a redundant volume.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub layout: Option<&'static str>,
    /// `healthy`, `degraded` or `failed` — what the policy asks for versus
    /// what is on trusted slabs.
    pub health: String,
    /// Physical bytes this volume occupies — every leg and parity slot of the
    /// extents it exclusively owns, which is what its redundancy policy costs
    /// on top of `allocated_bytes`.
    pub physical_bytes: u64,
    /// The volume this one was cloned from (#76).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent: Option<Uuid>,
    /// Sealed: takes no writes; what clones are taken from.
    pub sealed: bool,
    /// `rw` or `ro` — whether the volume is set to take writes. A setting,
    /// changeable at any point in the volume's life, unlike sealing.
    pub access: String,
    /// Whether a write would actually land: not sealed *and* not read-only.
    /// A sealed volume reports `access: "rw", writable: false` — sealing is
    /// the stronger statement and does not disturb the setting underneath.
    pub writable: bool,
    /// Bytes per logical block the volume is presented at: 4096, or 512 for
    /// a disk firmware boots from (#228). Clones inherit it.
    pub lba: u32,
    /// The size of the volume's extents (#156): the slot size of every slab
    /// it is on. Clones inherit it.
    pub extent_size: u64,
    /// Which half of the node's mutable storage the volume lives in:
    /// `system` (replaced wholesale by an install) or `data` (identity and
    /// state, which no install path formats). A clone is in its source's
    /// half whatever it is named, so this is how an operator checks that the
    /// volume they meant to be durable actually is (#88).
    pub role: String,
    /// The filesystem on it, when the engine knows.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fs: Option<serde_json::Value>,
    /// What this volume belongs to (#115).
    ///
    /// Absent means nothing has claimed it — which for a clone is the
    /// definition of an orphan, and for a golden or a blank is simply what
    /// it is. `?unowned=true` on the listing asks the question directly.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner: Option<crate::volume::metadata::Owner>,
    /// Where the volume came from (#349): `release` (laid by a release),
    /// `node` (made on this node) or `unmarked` (recorded before origins
    /// were). An install drops a release's system volume the next release
    /// does not name, and carries the node's into the data half.
    pub origin: &'static str,
    /// A secret volume (#74): attached as a local ublk device by one
    /// consumer; never cloned, snapshotted, composed, copied, exported or
    /// read out over the API; erased on delete.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub secret: bool,
    /// The namespace the volume belongs to (#408): a family's project on
    /// forge (`stormcos`, `nana`, …). Names are unique within one.
    pub namespace: String,
    /// A copy an install set aside to roll back with (#565): what it was,
    /// from which release, its generation. `kind` says `rollback`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rollback: Option<crate::volume::metadata::RollbackMark>,
    /// A sealed volume's digest (#384): `sha256` of its content as the
    /// `scheme` hashes it (wherever its extents are, whatever their size),
    /// what the last read of this copy found (`verdict`) and when
    /// (`checked_at`). What a pull checks its copy against (#656). Absent
    /// until the digester has taken it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seal: Option<serde_json::Value>,
    /// Who sealed it (#816): a named forge client by name, a Kubernetes
    /// user, `admin-token`, … Absent for a volume sealed before it was kept.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sealed_by: Option<String>,
    /// What its builder recorded of where its bytes came from (#816): repo,
    /// commit, build id, build VM, template and its sha256, … Set once, by
    /// the sealer (`provenance` on the seal, or `PUT …/{id}/provenance`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provenance: Option<std::collections::BTreeMap<String, String>>,
    /// Where the volume lives — slabs, drives, RAID partners and the state of
    /// each (#136). Always on the single-volume GET; on the listing only with
    /// `?placement=true`. The background publisher walks the extent map.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub placement: Option<super::placement::Placement>,
    /// `kind`, `in_use`, `attachments` and `consumer` (#138): what the
    /// console's Volumes view needs to show only what running containers and
    /// VMs use, and its Images view to show the rest. On the listing and the
    /// single GET.
    #[serde(flatten)]
    pub usage: super::usage::Usage,
}

/// Everything about a volume the response carries beyond name and size.
struct Described {
    shared_bytes: u64,
    redundancy: String,
    layout: Option<&'static str>,
    health: String,
    physical_bytes: u64,
    parent: Option<Uuid>,
    sealed: bool,
    access: String,
    writable: bool,
    lba: u32,
    extent_size: u64,
    role: String,
    fs: Option<serde_json::Value>,
    fs_uuid: Option<Uuid>,
    origin: &'static str,
    secret: bool,
    namespace: String,
    rollback: Option<crate::volume::metadata::RollbackMark>,
    owner: Option<crate::volume::metadata::Owner>,
    seal: Option<crate::volume::metadata::SealDigest>,
}

async fn describe(vm: &impl crate::volume::catalog::VolumeView, id: &VolumeId, space: Option<(u64, u64, u64)>) -> Described {
    match vm.get_volume_handle(id) {
        Some(handle) => {
            let h = handle.health().await;
            let fs = vm.fs_info(id);
            let (_, shared, physical) = match space {
                Some(space) => space,
                None => handle.space_usage().await,
            };
            Described {
                shared_bytes: shared,
                redundancy: h.redundancy,
                layout: handle.redundancy().is_none().then(|| handle.layout().as_str()),
                health: h.state.to_string(),
                physical_bytes: physical,
                parent: vm.parent(id).map(|p| p.0),
                sealed: handle.is_sealed(),
                access: handle.access().to_string(),
                writable: handle.writable(),
                lba: handle.lba(),
                extent_size: handle.extent_size(),
                role: handle.placement_role().to_string(),
                fs: fs.map(|f| f.json()),
                fs_uuid: fs.and_then(|f| f.uuid),
                owner: vm.owner(id).cloned(),
                origin: vm.origin(id).as_str(),
                secret: vm.is_secret(id),
                namespace: vm.namespace(id).to_string(),
                rollback: vm.rollback(id).cloned(),
                seal: vm.seal_digest(id),
            }
        }
        None => Described {
            shared_bytes: 0,
            redundancy: "none".into(),
            layout: None,
            health: "healthy".into(),
            physical_bytes: 0,
            parent: None,
            sealed: false,
            access: crate::volume::Access::ReadWrite.to_string(),
            writable: true,
            lba: crate::volume::Lba::DEFAULT,
            extent_size: 0,
            role: crate::drive::slab::SlabRole::System.to_string(),
            fs: None,
            fs_uuid: None,
            owner: None,
            origin: crate::volume::metadata::Origin::Unmarked.as_str(),
            secret: false,
            namespace: crate::volume::metadata::DEFAULT_NAMESPACE.to_string(),
            rollback: None,
            seal: None,
        },
    }
}

#[derive(Debug, Deserialize)]
pub struct CreateVolumeRequest {
    pub name: String,
    /// Required for a plain volume; optional (grow-only) when cloning a
    /// template, which already knows its size.
    #[serde(default)]
    pub size: Option<String>,
    /// Required for a plain volume. A template clone is placed by the slab
    /// registry, like the source it descends from.
    #[serde(default)]
    pub array_id: Option<Uuid>,
    /// Clone this preformatted filesystem template instead of creating an
    /// empty volume — the mkfs-once path. Template id or name.
    #[serde(default)]
    pub from_template: Option<String>,
    /// Redundancy: `mirror`, `mirror:3`, `raid5:4+1`, `raid6:4+2`, with an
    /// optional `@rung` (`mirror:2@shelf`). A policy is a boundary — the
    /// create is refused when the node cannot place every leg on a distinct
    /// domain. With a policy, `array_id` is not needed: the volume's extents
    /// pick their own slabs.
    #[serde(default)]
    pub redundancy: Option<String>,
    /// Which slabs this volume may live in: `system` (goldens, replaced by an
    /// image) or `data` (identity and state, which no install may reformat).
    ///
    /// Absent lets the node decide: system where it has a system slab,
    /// otherwise data. An appliance whose whole job is holding images has
    /// data slabs and nothing else — its content is meant to outlive a
    /// rebuild of the box — and without that every create asked for a system
    /// slab and found none (#93).
    #[serde(default)]
    pub role: Option<String>,
    /// What the new volume belongs to (#115). Set here rather than patched
    /// afterwards so a volume is never briefly an orphan — the window where
    /// a cleanup would find it unclaimed.
    #[serde(default)]
    pub owner: Option<crate::volume::metadata::Owner>,
    /// Bytes per logical block to present the volume at: 4096 (the default)
    /// or 512, for media firmware reads — an ESP, a boot disk (#228). A clone
    /// (`from_template`) takes its source's.
    #[serde(default)]
    pub lba: Option<u32>,
    /// The size of the volume's extents (#156): `1Mi`, `8Mi` or bytes; fixed
    /// for its life. Unset: 8 MiB for a volume of 64 GiB or more where the
    /// node has a pool of that size, else the node's default. A clone takes
    /// its source's. Sizes other than the default need metadata format 2.
    #[serde(default)]
    pub extent_size: Option<String>,
    /// The new volume's id, when it must be a given one (#83): a volume
    /// served from two nodes is one multipath namespace to a host only when
    /// both carry its id (the NGUID). Refused if a volume here has it. Not
    /// with `from_template` or `array_id`.
    #[serde(default)]
    pub id: Option<Uuid>,
    /// The rung the legs differ at, as a field of its own (#151); the same
    /// as `@rung` on `redundancy`.
    #[serde(default)]
    pub spread: Option<String>,
    /// The tier new extents go to first, falling back to the others (#151):
    /// `hot` (the default), `warm`, `cool`, `cold`. Kept with the volume and
    /// its clones.
    #[serde(default)]
    pub tier: Option<String>,
    /// A single-copy volume's layout (#153): `affine` (the default: its
    /// extents on one drive while it has room, so it is lost with one
    /// drive, not with any of the pool's) or `spread` (each extent on the
    /// emptiest slab, for bandwidth). Kept with the volume and its clones;
    /// a redundant volume spreads whatever this says.
    #[serde(default)]
    pub placement: Option<String>,
    /// A secret volume (#74): attached as a local ublk device by one
    /// consumer, and never cloned, snapshotted, composed, copied, exported
    /// or read out over the API; erased on delete.
    #[serde(default)]
    pub secret: bool,
    /// The namespace the volume belongs to (#408): a family's (`stormcos`,
    /// the default; `nana`, …). A name is unique within a namespace other
    /// than the default; a namespace's quota is kept (`/api/v1/namespaces`).
    #[serde(default)]
    pub namespace: Option<String>,
    /// Where the volume's extents go (#426): `{"to": {"slab"|"drive"|"array":
    /// …}, "except": {…}}`, narrower than a tier and kept as its placement
    /// target, as a move leaves it. Not with `array_id` (a pin already says
    /// where).
    #[serde(default)]
    pub target: Option<crate::mgmt::volume_move::TargetRequest>,
}

/// Give a just-created volume the target its create asked for (#426), or
/// delete it and say why: a volume is never left placed somewhere else than
/// asked.
async fn settle_create_target(
    state: &Arc<AppState>,
    id: VolumeId,
    req: Option<&crate::mgmt::volume_move::TargetRequest>,
) -> Option<Response> {
    let req = req?;
    let handle = state.volume_manager.lock().await.get_volume_handle(&id)?;
    let shape = crate::mgmt::volume_move::shape_of(&handle);
    let res = match crate::mgmt::volume_move::build_target(state, req, &shape).await {
        Ok(t) => crate::mgmt::volume_move::keep_target(state, id, Some(t)),
        Err(r) => Err(r),
    };
    match res {
        Ok(()) => None,
        Err(r) => {
            if let Err(e) = state.volume_manager.lock().await.delete_volume(id).await {
                tracing::error!(volume = %id, "a volume whose target was refused could not be deleted: {e}");
            }
            Some(r)
        }
    }
}

/// `PUT /api/v1/volumes/{id}/owner` — say what a volume belongs to, or with
/// a null owner, that nothing does.
#[derive(Debug, Deserialize)]
pub struct OwnerRequest {
    #[serde(default)]
    pub owner: Option<crate::volume::metadata::Owner>,
}

#[derive(Debug, Deserialize)]
pub struct RedundancyRequest {
    pub redundancy: String,
}

#[derive(Debug, Deserialize, Default)]
pub struct DeleteQuery {
    /// Delete even though a synonym points at it, leaving that name
    /// dangling.
    #[serde(default)]
    pub force: bool,
    /// Overwrite what the delete frees with at least this (#286): `once`,
    /// `dod3`, `dod7`. Never less than the node's `[erase] default`.
    #[serde(default)]
    pub erase: Option<String>,
    /// `used` (#313): overwrite once every slot whose last reference goes
    /// with this delete (thin and copy-on-write aware), then free it, and
    /// answer what was queued. The owner's rule for removing data. Without
    /// it the node's `[erase] default` applies as always (`once` unless
    /// configured) and the delete answers 204.
    #[serde(default)]
    pub scrub: Option<String>,
}

/// The level `?scrub=` asks for (#313): `used` is one pass over what the
/// volume was the last user of.
pub(crate) fn scrub_level(scrub: Option<&str>) -> Result<Option<crate::drive::erase::EraseLevel>, String> {
    match scrub {
        None => Ok(None),
        Some("used") => Ok(Some(crate::drive::erase::EraseLevel::Once)),
        Some(other) => Err(format!(
            "scrub={other}: the only scrub is `used` (overwrite, once, what this volume was the last \
             user of); `erase=dod3|dod7` asks for more passes"
        )),
    }
}

#[derive(Debug, Deserialize, Default)]
pub struct ResyncQuery {
    /// Also recompute and rewrite every stripe's parity.
    #[serde(default)]
    pub verify: bool,
}

#[derive(Debug, Deserialize)]
pub struct CreateSnapshotRequest {
    pub name: String,
    pub source_volume_id: Uuid,
}

#[derive(Debug, Deserialize)]
pub struct ResizeVolumeRequest {
    pub new_size: String,
}

#[derive(Debug, Deserialize, Default)]
pub struct ListVolumesQuery {
    /// Walk each volume's extent map and report where it lives (#136).
    #[serde(default)]
    pub placement: bool,
    /// The generation the caller last saw: 304 when nothing has changed.
    #[serde(default)]
    pub since: Option<u64>,
    /// Only volumes of this kind (#138, #126): `volume`, `golden`, `blank`,
    /// `media`, `snapshot`, `template` (comma-separated for several),
    /// `image` for every kind that is not `volume`, `all` for everything.
    /// Absent: everything, as before.
    #[serde(default)]
    pub kind: Option<String>,
    /// Only volumes something is (or is not) using right now.
    #[serde(default)]
    pub in_use: Option<bool>,
    /// Only volumes nothing has claimed as its owner (#115).
    #[serde(default)]
    pub unowned: bool,
    /// Only this namespace's volumes (#408). Absent: every namespace the
    /// caller may list.
    #[serde(default)]
    pub namespace: Option<String>,
    /// At most this many items (#776): `count` is still every volume the
    /// filters match, so `?limit=0` is how many, and stormpump's probe
    /// (`?limit=1`) no longer carries the whole list. Only the items given
    /// are described. Absent: all of them, as before.
    #[serde(default)]
    pub limit: Option<usize>,
    /// The namespaces a Kubernetes bearer may list in, when it may not list
    /// cluster-wide (#408): set by the auth layer, never by the query.
    #[serde(skip)]
    pub only: Option<Vec<String>>,
}

/// The listing, with the node's volume `generation` beside it (#136).
///
/// A mirror remembers the generation and asks again with `?since=N` (or
/// `If-None-Match: "N"`): a 304 means nothing about any volume — which exist,
/// their lineage, their placement — has changed since, and it need not
/// re-read 481 of them to find that out.
///
/// The generation is the volume manager's (it moves on every metadata
/// persist) plus the number of times what the listing reports *without* a
/// persist has changed (#218): what is attached and how (every transport,
/// mounts included), slab presence, quarantine and failure, running drains,
/// the rebuild queue, RAID member states and owners. Not `allocated_bytes`:
/// a usage counter that moves with every write that maps an extent.
#[derive(Debug, Serialize)]
struct VolumeList {
    items: Vec<VolumeResponse>,
    /// Every volume the filters match: `items.len()` unless `?limit` cut
    /// the items short (#776).
    count: usize,
    generation: u64,
}

/// A complete, immutable API table. The publisher does the extent-map and
/// placement work; request tasks only clone an Arc or filter these rows.
#[derive(Default)]
pub struct ReadTable {
    latest: std::sync::RwLock<Option<Arc<PublishedVolumes>>>,
    started: std::sync::atomic::AtomicBool,
    queued: std::sync::atomic::AtomicBool,
    requested: std::sync::atomic::AtomicU64,
    completed: std::sync::atomic::AtomicU64,
    publish_done: tokio::sync::Notify,
    ready: tokio::sync::Notify,
    refresh: tokio::sync::Mutex<()>,
    detail_interest: std::sync::Mutex<std::collections::HashMap<Vec<VolumeId>, std::time::Instant>>,
    detail: std::sync::RwLock<std::collections::HashMap<Vec<VolumeId>, Arc<PublishedDetails>>>,
    detail_ready: tokio::sync::Notify,
    detail_wake: tokio::sync::Notify,
}

// A detail GET activates a publisher group. Inactive comparison pairs must
// leave the table, or arbitrary base/snapshot requests retain O(volumes²)
// map copies indefinitely. Longer than a request's 30-second first publish.
const DETAIL_INTEREST_TTL: std::time::Duration = std::time::Duration::from_secs(60);

/// One complete generation for a requested volume or comparison pair. A
/// diff's two maps are copied under the same guard, without extending that
/// guard to unrelated requests. Request tasks only clone this Arc.
pub(crate) struct PublishedDetails {
    pub(crate) maps: std::collections::HashMap<VolumeId, Option<crate::volume::gem::VolumeExtentMap>>,
    pub(crate) slabs: std::collections::HashMap<crate::drive::slab::SlabId, (super::slabs::DriveRef, u64, u64)>,
    pub(crate) aliases: std::collections::HashMap<String, Option<VolumeId>>,
}

pub(crate) async fn published_details(state: &Arc<AppState>, ids: &[VolumeId]) -> Option<Arc<PublishedDetails>> {
    spawn_read_table_if_needed(state.clone());
    let mut key = ids.to_vec();
    key.sort_by_key(|id| id.0);
    key.dedup();
    let added = {
        let mut interest = state.volume_read_table.detail_interest.lock().unwrap_or_else(|e| e.into_inner());
        interest.insert(key.clone(), std::time::Instant::now()).is_none()
    };
    // An expired group may still be in the last published table while the
    // publisher is refreshing. A new reader waits for a replacement of that
    // old Arc, without dropping a potentially large map on the GET task.
    let previous = if added {
        state.volume_read_table.detail.read().unwrap_or_else(|e| e.into_inner()).get(&key).cloned()
    } else { None };
    if added { state.volume_read_table.detail_wake.notify_one(); }
    let wait = async {
        loop {
            let notified = state.volume_read_table.detail_ready.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            let latest = state.volume_read_table.detail.read().unwrap_or_else(|e| e.into_inner()).get(&key).cloned();
            if let Some(details) = latest.filter(|d| previous.as_ref().is_none_or(|old| !Arc::ptr_eq(d, old))) {
                return details;
            }
            notified.await;
        }
    };
    tokio::time::timeout(std::time::Duration::from_secs(30), wait).await.ok()
}

pub(crate) struct PublishedVolumes {
    pub(crate) rows: Vec<serde_json::Value>,
    pub(crate) health: std::collections::HashMap<String, serde_json::Value>,
    plain: Bytes,
    placed: Bytes,
    generation: u64,
}

pub(crate) async fn current_read_table(state: &AppState) -> Option<Arc<PublishedVolumes>> {
    state.volume_read_table.wait_ready().await
}

pub(crate) async fn published_rows(state: &Arc<AppState>) -> Option<Arc<PublishedVolumes>> {
    spawn_read_table_if_needed(state.clone());
    state.volume_read_table.wait_ready().await
}

pub(crate) async fn published_rows_in(state: &AppState) -> Option<Arc<PublishedVolumes>> {
    state.volume_read_table.wait_ready().await
}

/// A current inventory for writer decisions. Copy handles under the manager
/// lock and perform every name/allocation read after releasing it.
pub(crate) async fn current_inventory(state: &Arc<AppState>) -> Vec<(VolumeId, String, u64, u64)> {
    crate::volume::catalog::current_inventory(&state.volume_manager).await
}

impl ReadTable {
    fn active_detail_groups(&self) -> Vec<Vec<VolumeId>> {
        let mut interest = self.detail_interest.lock().unwrap_or_else(|e| e.into_inner());
        let now = std::time::Instant::now();
        interest.retain(|_, seen| now.saturating_duration_since(*seen) < DETAIL_INTEREST_TTL);
        interest.keys().cloned().collect()
    }

    fn latest(&self) -> Option<Arc<PublishedVolumes>> {
        self.latest.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    fn publish(&self, next: PublishedVolumes) {
        let mut slot = self.latest.write().unwrap_or_else(|e| e.into_inner());
        let old = slot.replace(Arc::new(next));
        drop(slot);
        drop(old);
        self.ready.notify_waiters();
    }

    async fn wait_ready(&self) -> Option<Arc<PublishedVolumes>> {
        let wait = async {
            loop {
                let notified = self.ready.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                if let Some(table) = self.latest() { return table; }
                notified.await;
            }
        };
        tokio::time::timeout(std::time::Duration::from_secs(30), wait).await.ok()
    }
}

/// Refresh outside request and I/O tasks. An incomplete pass never replaces
/// the last usable table. The next pass picks up changes made while it ran.
pub async fn start_read_table(state: Arc<AppState>) {
    if state.volume_read_table.started.swap(true, std::sync::atomic::Ordering::SeqCst) { return; }
    run_read_table(state).await;
}

/// Direct router users (including integration harnesses) have the same
/// publisher as the management listener.
pub fn spawn_read_table_if_needed(state: Arc<AppState>) {
    let Ok(runtime) = tokio::runtime::Handle::try_current() else { return; };
    if state.volume_read_table.started.swap(true, std::sync::atomic::Ordering::SeqCst) { return; }
    runtime.spawn(run_read_table(state));
}

async fn run_read_table(state: Arc<AppState>) {
    if let Err(e) = refresh_read_table(&state).await {
        tracing::warn!("initial volume read table: {e}");
    }
    tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = tokio::time::sleep(std::time::Duration::from_secs(1)) => {},
                _ = state.volume_read_table.detail_wake.notified() => {},
            }
            if let Err(e) = refresh_read_table(&state).await {
                tracing::warn!("volume read table refresh: {e}");
            }
        }
    });
}

async fn refresh_read_table(state: &Arc<AppState>) -> Result<(), String> {
    let _refresh = state.volume_read_table.refresh.lock().await;
    let catalog = state.volume_catalog.latest().ok_or("no volume catalog")?;
    let ctx = super::usage::Context::gather(state).await;
    let q = ListVolumesQuery { placement: true, since: None, kind: None, in_use: None,
        unowned: false, namespace: None, limit: None, only: None };
    let response = list_from(state, &catalog, &ctx, &q, &axum::http::HeaderMap::new()).await;
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await.map_err(|e| e.to_string())?;
    let mut placed: serde_json::Value = serde_json::from_slice(&body).map_err(|e| e.to_string())?;
    let rows = placed["items"].as_array().ok_or("volume rows missing")?.clone();
    let mut health = std::collections::HashMap::new();
    for row in &rows {
        let Some(id) = row["id"].as_str().and_then(|s| Uuid::parse_str(s).ok()) else { continue };
        if let Some(handle) = catalog.get_volume_handle(&VolumeId(id)) {
            let report = serde_json::to_value(handle.health().await).map_err(|e| e.to_string())?;
            health.insert(id.to_string(), report);
        }
    }
    let previous = state.volume_read_table.latest();
    let generation = match &previous {
        Some(old) if old.rows == rows => old.generation,
        Some(old) => old.generation.saturating_add(1),
        None => placed["generation"].as_u64().unwrap_or(1),
    };
    placed["generation"] = generation.into();
    let placed_bytes = Bytes::from(serde_json::to_vec(&placed).map_err(|e| e.to_string())?);
    let mut plain = placed;
    for row in plain["items"].as_array_mut().ok_or("volume rows missing")? {
        row.as_object_mut().ok_or("volume row malformed")?.remove("placement");
        row["array_id"] = serde_json::Value::Null;
    }
    let plain_bytes = Bytes::from(serde_json::to_vec(&plain).map_err(|e| e.to_string())?);
    state.volume_read_table.publish(PublishedVolumes {
        rows, health, plain: plain_bytes, placed: placed_bytes, generation,
    });
    refresh_details(state).await?;
    Ok(())
}

async fn refresh_details(state: &Arc<AppState>) -> Result<(), String> {
    let groups = state.volume_read_table.active_detail_groups();
    let aliases: std::collections::HashMap<String, Option<VolumeId>> = {
        let v1 = state.v1.lock().await;
        v1.volumes.iter().map(|(key, rec)| (key.clone(), rec.local_id.map(VolumeId)))
            .chain(v1.snapshots.iter().map(|(key, rec)| (key.clone(), rec.local_id.map(VolumeId))))
            .collect()
    };
    // Paging is publisher work. Pin first so no map can leave memory
    // between the load and each requested group's consistent copy.
    let pin = state.gem.read().await.pin();
    let mut all_ids = std::collections::HashSet::new();
    for group in &groups {
        all_ids.extend(group.iter().copied());
    }
    for id in all_ids {
        crate::volume::gem::ensure_resident(&state.gem, id).await.map_err(|e| e.to_string())?;
    }
    let mut published = std::collections::HashMap::with_capacity(groups.len());
    for group in groups {
        let maps: std::collections::HashMap<_, _> = {
            let gem = state.gem.read().await;
            group.iter().copied().map(|id| (id, gem.get_volume_map(&id).cloned())).collect()
        };
        let slab_ids: std::collections::HashSet<_> = maps.values().flatten()
            .flat_map(|map| map.all_legs().map(|leg| leg.slab_id)).collect();
        let slabs = {
            let reg = state.slab_registry.read().await;
            slab_ids.into_iter().filter_map(|id| {
                let slab = reg.get(&id)?;
                Some((id, (super::slabs::DriveRef::of(slab.device()),
                    slab.device().drive_offset() + slab.data_offset(), slab.slot_size())))
            }).collect()
        };
        published.insert(group, Arc::new(PublishedDetails { maps, slabs, aliases: aliases.clone() }));
    }
    drop(pin);
    let old = std::mem::replace(&mut *state.volume_read_table.detail.write().unwrap_or_else(|e| e.into_inner()), published);
    drop(old);
    state.volume_read_table.detail_ready.notify_waiters();
    Ok(())
}

/// Coalesce writer notifications after their detached metadata persist.
/// A slow full-table refresh must not delay a successful writer response.
pub(crate) fn queue_read_table_publish(state: Arc<AppState>) -> u64 {
    let ticket = state.volume_read_table.requested.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
    if !state.volume_read_table.queued.swap(true, std::sync::atomic::Ordering::SeqCst) {
        let publisher = state.clone();
        tokio::spawn(async move {
            let state = publisher;
            loop {
                let target = state.volume_read_table.requested.load(std::sync::atomic::Ordering::SeqCst);
                if let Err(e) = refresh_read_table(&state).await {
                    tracing::warn!("volume read table after write: {e}");
                }
                state.volume_read_table.completed.store(target, std::sync::atomic::Ordering::SeqCst);
                state.volume_read_table.publish_done.notify_waiters();
                if state.volume_read_table.requested.load(std::sync::atomic::Ordering::SeqCst) == target {
                    state.volume_read_table.queued.store(false, std::sync::atomic::Ordering::SeqCst);
                    if state.volume_read_table.requested.load(std::sync::atomic::Ordering::SeqCst) == target
                        || state.volume_read_table.queued.swap(true, std::sync::atomic::Ordering::SeqCst) {
                        break;
                    }
                }
            }
        });
    }
    ticket
}

/// Wait only where another published record promises this volume is already
/// visible (for example a completed boothost claim).
pub(crate) async fn request_read_table_publish(state: Arc<AppState>) {
    let ticket = queue_read_table_publish(state.clone());
    // Register before checking the counter, so a publisher completion cannot
    // fall between the check and the notification subscription.
    loop {
        let notified = state.volume_read_table.publish_done.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        if state.volume_read_table.completed.load(std::sync::atomic::Ordering::SeqCst) >= ticket { break; }
        notified.await;
    }
}

/// What the listing reports that a persist does not move (#218), hashed.
async fn listing_fingerprint(state: &AppState, vm: &impl crate::volume::catalog::VolumeView, ctx: &super::usage::Context) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    ctx.fingerprint(&mut h);
    {
        let reg = vm.registry().read().await;
        let mut slabs: Vec<(Uuid, bool)> = reg.iter().map(|(id, _)| (id.0, reg.is_quarantined(id))).collect();
        slabs.sort();
        slabs.hash(&mut h);
    }
    let mut vols: Vec<(Uuid, Vec<Uuid>, String)> = vm
        .volume_ids()
        .into_iter()
        .map(|id| {
            let failed = vm
                .get_volume_handle(&id)
                .map(|v| v.failed_slabs().into_iter().map(|s| s.0).collect())
                .unwrap_or_default();
            let owner = vm.owner(&id).map(|o| serde_json::to_string(o).unwrap_or_default()).unwrap_or_default();
            (id.0, failed, owner)
        })
        .collect();
    vols.sort();
    vols.hash(&mut h);
    serde_json::to_string(&state.rebuilds.jobs()).unwrap_or_default().hash(&mut h);
    {
        let drains = state.drains.read().await;
        let mut all: Vec<String> =
            drains.all().await.iter().map(|d| serde_json::to_string(d).unwrap_or_default()).collect();
        all.sort();
        all.hash(&mut h);
    }
    {
        let arrays = state.arrays.read().await;
        let mut members: Vec<(Uuid, usize, String)> = arrays
            .iter()
            .flat_map(|(id, info)| {
                info.array.member_drives().into_iter().map(move |(i, st, _)| (id.0, i, st.to_string()))
            })
            .collect();
        members.sort();
        members.hash(&mut h);
    }
    h.finish()
}

/// The listing's generation (#218): the volume manager's plus how many times
/// [`listing_fingerprint`] has changed. Both only ever grow, so the sum moves
/// whenever either does.
async fn listing_generation(state: &AppState, vm: &impl crate::volume::catalog::VolumeView, ctx: &super::usage::Context) -> u64 {
    let fp = listing_fingerprint(state, vm, ctx).await;
    let bumps = {
        let mut s = state.listing_state.lock().unwrap();
        if s.0 != fp {
            if s.0 != 0 {
                s.1 += 1;
            }
            s.0 = fp;
        }
        s.1
    };
    vm.generation() + bumps
}

async fn list_volumes(
    State(state): State<Arc<AppState>>,
    axum::extract::Query(mut q): axum::extract::Query<ListVolumesQuery>,
    only: Option<axum::Extension<crate::mgmt::auth::ListNamespaces>>,
    headers: axum::http::HeaderMap,
) -> Response {
    q.only = only.map(|o| o.0 .0);
    metrics::counter!("stormblock_api_requests_total", "endpoint" => "volumes", "method" => "list").increment(1);
    let Some(table) = state.volume_read_table.latest() else {
        return (axum::http::StatusCode::SERVICE_UNAVAILABLE, "volume read table is initializing").into_response();
    };
    serve_read_table(&table, &q, &headers)
}

fn serve_read_table(table: &PublishedVolumes, q: &ListVolumesQuery, headers: &axum::http::HeaderMap) -> Response {
    let etag = format!("\"{}\"", table.generation);
    let known = headers.get(axum::http::header::IF_NONE_MATCH).and_then(|h| h.to_str().ok());
    if q.since == Some(table.generation) || known == Some(etag.as_str()) {
        return (axum::http::StatusCode::NOT_MODIFIED, [(axum::http::header::ETAG, etag)]).into_response();
    }
    if q.kind.is_none() && q.in_use.is_none() && !q.unowned && q.namespace.is_none()
        && q.only.is_none() && q.limit.is_none() {
        let body = if q.placement { table.placed.clone() } else { table.plain.clone() };
        return ([(axum::http::header::ETAG, etag), (axum::http::header::CONTENT_TYPE, "application/json".to_string())], body).into_response();
    }
    let mut items = Vec::new();
    let mut count = 0usize;
    for row in &table.rows {
        if q.namespace.as_deref().is_some_and(|n| row["namespace"].as_str() != Some(n)) { continue; }
        if q.only.as_ref().is_some_and(|only| !only.iter().any(|n| row["namespace"].as_str() == Some(n))) { continue; }
        let kind = row["kind"].as_str().unwrap_or("volume");
        if q.kind.as_deref().is_some_and(|want| {
            want != "all" && !(want == "image" && super::usage::IMAGE_KINDS.contains(&kind))
                && !want.split(',').any(|k| k.trim() == kind)
        }) { continue; }
        if q.in_use.is_some_and(|want| row["in_use"].as_bool() != Some(want)) { continue; }
        if q.unowned && !row["owner"].is_null() { continue; }
        count += 1;
        if items.len() < q.limit.unwrap_or(usize::MAX) {
            let mut item = row.clone();
            if !q.placement {
                item.as_object_mut().expect("volume row").remove("placement");
                item["array_id"] = serde_json::Value::Null;
            }
            items.push(item);
        }
    }
    ([(axum::http::header::ETAG, etag)], Json(serde_json::json!({
        "items": items, "count": count, "generation": table.generation,
    }))).into_response()
}

#[cfg(test)]
mod read_table_tests {
    use super::*;

    #[tokio::test]
    async fn writer_queues_publication_while_full_refresh_is_busy() {
        let vm = crate::volume::VolumeManager::new(crate::volume::DEFAULT_EXTENT_SIZE);
        let registry = vm.registry().clone();
        let gem = vm.gem().clone();
        let state = Arc::new(AppState::new(
            crate::mgmt::config::StormBlockConfig::default(),
            vm, registry, gem,
        ));
        let refresh = state.volume_read_table.refresh.lock().await;
        let start = std::time::Instant::now();
        let ticket = queue_read_table_publish(state.clone());
        assert!(start.elapsed() < std::time::Duration::from_millis(100),
            "queueing a writer waited for the publisher");
        assert!(state.volume_read_table.completed.load(std::sync::atomic::Ordering::SeqCst) < ticket);
        drop(refresh);
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            loop {
                let notified = state.volume_read_table.publish_done.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                if state.volume_read_table.completed.load(std::sync::atomic::Ordering::SeqCst) >= ticket {
                    break;
                }
                notified.await;
            }
        }).await.expect("queued publication finishes after the refresh lock clears");
    }

    #[test]
    fn idle_detail_pairs_leave_the_published_interest_set() {
        let table = ReadTable::default();
        let old = vec![VolumeId(Uuid::new_v4()), VolumeId(Uuid::new_v4())];
        let current = vec![VolumeId(Uuid::new_v4())];
        {
            let mut interest = table.detail_interest.lock().unwrap();
            interest.insert(old.clone(), std::time::Instant::now() - DETAIL_INTEREST_TTL);
            interest.insert(current.clone(), std::time::Instant::now());
        }
        assert_eq!(table.active_detail_groups(), vec![current]);
        assert!(!table.detail_interest.lock().unwrap().contains_key(&old));
    }

    #[test]
    fn ten_thousand_volumes_on_a_thousand_drives_list_during_publication() {
        let mut rows: Vec<_> = (0..10_000).map(|i| serde_json::json!({
            "id": format!("volume-{i}"), "name": format!("volume-{i}"),
            "namespace": "default", "kind": "volume", "in_use": i % 2 == 0,
            "owner": null, "allocated_bytes": 0,
            "placement": { "drives": [{ "drive": i % 1_000 }] },
        })).collect();
        let published = |rows: &Vec<serde_json::Value>, generation| {
            let placed = Bytes::from(serde_json::to_vec(&serde_json::json!({
                "items": rows, "count": rows.len(), "generation": generation,
            })).unwrap());
            let mut plain_rows = rows.clone();
            for row in &mut plain_rows {
                row.as_object_mut().expect("volume row").remove("placement");
            }
            let plain = Bytes::from(serde_json::to_vec(&serde_json::json!({
                "items": plain_rows, "count": rows.len(), "generation": generation,
            })).unwrap());
            PublishedVolumes { rows: rows.clone(), health: Default::default(), plain, placed, generation }
        };
        let table = Arc::new(ReadTable::default());
        table.publish(published(&rows, 1));
        let mut query = ListVolumesQuery { placement: true, since: None, kind: None, in_use: None,
            unowned: false, namespace: None, limit: None, only: None };
        std::thread::scope(|scope| {
            let publisher = table.clone();
            scope.spawn(move || {
                for generation in 2..=20 {
                    // A clone adds a row, an attach changes its use, and a
                    // slab sync moves a placement and its allocation. All
                    // serialization belongs to the publisher thread.
                    let mut clone = rows[0].clone();
                    clone["id"] = serde_json::json!(format!("clone-{generation}"));
                    clone["name"] = clone["id"].clone();
                    rows.push(clone);
                    rows[generation as usize]["in_use"] = serde_json::json!(true);
                    rows[generation as usize]["placement"]["drives"][0]["drive"] = serde_json::json!((generation * 37) % 1_000);
                    rows[generation as usize]["allocated_bytes"] = serde_json::json!(generation * 4096);
                    publisher.publish(published(&rows, generation));
                    std::thread::yield_now();
                }
            });
            for placement in [false, true] {
                query.placement = placement;
                let mut samples = Vec::new();
                for _ in 0..100 {
                    let start = std::time::Instant::now();
                    let snapshot = table.latest().expect("published table");
                    let response = serve_read_table(&snapshot, &query, &axum::http::HeaderMap::new());
                    assert_eq!(response.status(), axum::http::StatusCode::OK);
                    samples.push(start.elapsed());
                }
                samples.sort();
                assert!(samples[98] < std::time::Duration::from_millis(10), "placement={placement} p99: {:?}", samples[98]);
            }
        });
    }
}

async fn list_from(
    state: &Arc<AppState>,
    vm: &impl VolumeView,
    ctx: &super::usage::Context,
    q: &ListVolumesQuery,
    headers: &axum::http::HeaderMap,
) -> Response {
    let generation = listing_generation(state, vm, ctx).await;
    crate::lockwatch::step("generation");
    let etag = format!("\"{generation}\"");
    let known = headers
        .get(axum::http::header::IF_NONE_MATCH)
        .and_then(|v| v.to_str().ok())
        .map(|v| v.trim().to_string());
    if q.since == Some(generation) || known.as_deref() == Some(etag.as_str()) {
        return (axum::http::StatusCode::NOT_MODIFIED, [(axum::http::header::ETAG, etag)]).into_response();
    }
    let mut vols = Vec::new();
    for id in vm.volume_ids() {
        if let Some(handle) = vm.get_volume_handle(&id) {
            vols.push((id, handle.name().await, handle.capacity_bytes(), handle));
        }
    }
    crate::lockwatch::step("names");
    let limit = q.limit.unwrap_or(usize::MAX);
    let mut items: Vec<VolumeResponse> = Vec::with_capacity(vols.len().min(limit));
    let mut matched = 0usize;
    for (id, name, vsize, handle) in &vols {
        let usage = ctx.usage(vm, id);
        if !super::usage::matches(&usage, vm.owner(id).is_some(), q.kind.as_deref(), q.in_use, q.unowned) {
            continue;
        }
        if q.namespace.as_deref().is_some_and(|n| n != vm.namespace(id)) {
            continue;
        }
        if q.only.as_ref().is_some_and(|o| !o.iter().any(|n| n == vm.namespace(id))) {
            continue;
        }
        matched += 1;
        if items.len() >= limit {
            continue; // counted, not described (#776)
        }
        let space = handle.space_usage().await;
        let allocated = space.0;
        let d = describe(vm, id, Some(space)).await;
        let kept = provenance_of(state, &id.0);
        items.push(VolumeResponse {
            placement: None,
            usage,
            id: id.0,
            name: name.clone(),
            virtual_size_bytes: *vsize,
            virtual_size_human: human_size(*vsize),
            allocated_bytes: allocated,
            allocated_human: human_size(allocated),
            shared_bytes: d.shared_bytes,
            shared_human: human_size(d.shared_bytes),
            array_id: None,
            fs_uuid: d.fs_uuid,
            redundancy: d.redundancy,
            layout: d.layout,
            health: d.health,
            physical_bytes: d.physical_bytes,
            parent: d.parent,
            sealed: d.sealed,
            lba: d.lba,
            extent_size: d.extent_size,
            access: d.access.clone(),
            writable: d.writable,
            role: d.role.clone(),
            fs: d.fs,
            owner: d.owner.clone(),
            origin: d.origin,
            secret: d.secret,
            namespace: d.namespace.clone(),
            rollback: d.rollback.clone(),
            seal: d.seal.map(|s| s.json()),
            sealed_by: kept.0,
            provenance: kept.1,
        });
        if q.placement {
            let p = super::placement::of_volume(state, vm, *id).await;
            if let Some(last) = items.last_mut() {
                last.array_id = p.as_ref().and_then(one_array);
                last.placement = p;
            }
        }
    }
    let count = matched;
    (
        [(axum::http::header::ETAG, etag)],
        Json(VolumeList { items, count, generation }),
    )
        .into_response()
}

/// A sealed volume's sealer and provenance as kept (#816).
fn provenance_of(state: &AppState, id: &Uuid) -> (Option<String>, Option<std::collections::BTreeMap<String, String>>) {
    let st = state.provenance.lock().unwrap_or_else(|e| e.into_inner());
    match st.get(id) {
        Some(r) => (r.sealed_by.clone(), (!r.provenance.is_empty()).then(|| r.provenance.clone())),
        None => (None, None),
    }
}

/// Who asks, as a provenance record names them (#816).
fn asker(caller: &Option<axum::Extension<crate::mgmt::auth::Caller>>, tier: &Option<axum::Extension<crate::mgmt::auth::Tier>>) -> String {
    crate::mgmt::provenance::identity(caller.as_ref().map(|c| c.0 .0.as_str()), tier.as_ref().map(|t| t.0 .0.as_str()))
}

/// The array a volume is on, when all of it is on one.
fn one_array(p: &super::placement::Placement) -> Option<Uuid> {
    let mut ids = p.slabs.iter().filter_map(|s| s.array_id);
    let first = ids.next()?;
    ids.all(|a| a == first).then_some(first)
}

/// `GET /api/v1/volumes/{id}` with who made it and its labels (#422).
async fn get_volume_with_creator(State(state): State<Arc<AppState>>, Path(id): Path<String>) -> Response {
    let resp = get_volume(State(state.clone()), Path(id)).await;
    if !resp.status().is_success() {
        return resp;
    }
    let (parts, b) = resp.into_parts();
    let Ok(bytes) = axum::body::to_bytes(b, 64 << 20).await else {
        return ApiError::internal("reading the volume's reply");
    };
    let mut v: serde_json::Value = match serde_json::from_slice(&bytes) {
        Ok(v) => v,
        Err(_) => return Response::from_parts(parts, axum::body::Body::from(bytes)),
    };
    if let Some(c) = crate::mgmt::creators::volume_in(&v).and_then(|k| crate::mgmt::creators::of(&state, &k)) {
        v["creator"] = serde_json::json!(c.who);
        if !c.labels.is_empty() {
            v["labels"] = serde_json::json!(c.labels);
        }
    }
    // A live mirror to a peer (#295), or one a restart left failed.
    if let Some(id) = v.get("id").and_then(|i| i.as_str()).and_then(|i| i.parse::<uuid::Uuid>().ok()) {
        if let Some(m) = crate::mgmt::live_mirror::status_of(&state, id).await {
            v["mirror"] = m;
        }
        // Its placement target and its move (#426).
        if let Some(t) = crate::mgmt::volume_move::target_json(&VolumeId(id)) {
            v["target"] = t;
        }
        if let Some(m) = state.volume_moves.status(&VolumeId(id)).await {
            v["move"] = serde_json::json!(m);
        }
    }
    (parts.status, Json(v)).into_response()
}

/// `DELETE /api/v1/volumes/{id}`, forgetting who made it once it is gone (#422).
async fn delete_volume_forgetting(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    q: axum::extract::Query<DeleteQuery>,
) -> Response {
    let key = volume_key(&state, &id).await.ok();
    let resp = delete_volume(State(state.clone()), Path(id), q).await;
    if resp.status().is_success() {
        if let Some(v) = key {
            crate::mgmt::creators::forget(&state, &crate::mgmt::creators::volume(&v.0));
            crate::mgmt::volume_move::forget(&state, v);
            state.provenance.lock().unwrap_or_else(|e| e.into_inner()).forget(&v.0);
        }
    }
    resp
}

async fn get_volume(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> Response {
    metrics::counter!("stormblock_api_requests_total", "endpoint" => "volumes", "method" => "get").increment(1);
    if state.volume_read_table.wait_ready().await.is_none() {
        return ApiError::internal("volume read table has not been published");
    }
    match published_row(&state, &id) {
        Ok(row) => Json(row).into_response(),
        Err(response) => response,
    }
}

fn published_row(state: &AppState, id: &str) -> Result<serde_json::Value, Response> {
    let Some(table) = state.volume_read_table.latest() else {
        return Err(ApiError::internal("volume read table has not been published"));
    };
    let ns = request_namespace();
    let matches: Vec<_> = table.rows.iter().filter(|row| {
        (row["id"].as_str() == Some(id) || row["name"].as_str() == Some(id))
            && ns.as_deref().is_none_or(|n| row["namespace"].as_str() == Some(n))
    }).collect();
    let selected = matches.iter().find(|row| row["id"].as_str() == Some(id)).copied();
    let synonym = if matches.is_empty() {
        state.synonyms.try_read().ok().and_then(|s| s.find(id).and_then(|entry| entry.target.volume_id()))
            .and_then(|target| {
                let target = target.0.to_string();
                table.rows.iter().find(|row| {
                row["id"].as_str() == Some(target.as_str())
                    && ns.as_deref().is_none_or(|n| row["namespace"].as_str() == Some(n))
                })
            })
    } else { None };
    match selected.or_else(|| (matches.len() == 1).then(|| matches[0])).or(synonym) {
        Some(row) => Ok(row.clone()),
        None if matches.len() > 1 => Err(ApiError::conflict(format!(
            "{} volumes are called {id}: {}; name one by its id",
            matches.len(),
            matches.iter().filter_map(|row| row["id"].as_str()).collect::<Vec<_>>().join(", "),
        ))),
        None => Err(ApiError::not_found(format!("volume {id} not found"))),
    }
}

/// Resolve an API read entirely from the published name and namespace view.
pub(crate) async fn published_volume_id(state: &Arc<AppState>, key: &str) -> Result<VolumeId, Response> {
    if state.volume_read_table.wait_ready().await.is_none() {
        return Err(ApiError::internal("volume read table has not been published"));
    }
    let row = published_row(state, key)?;
    row["id"].as_str().and_then(|id| Uuid::parse_str(id).ok())
        .map(VolumeId).ok_or_else(|| ApiError::internal("published volume id is invalid"))
}

/// The authorization layer runs before the volume router's namespace scope.
/// Resolve a GET's review namespace from the same immutable table it reads.
pub(crate) async fn published_namespace_for_review(state: &AppState, key: &str, asked: Option<&str>) -> Option<String> {
    let table = state.volume_read_table.wait_ready().await?;
    if let Some(row) = table.rows.iter().find(|row| row["id"].as_str() == Some(key)) {
        return row["namespace"].as_str().map(str::to_string);
    }
    let mut matching = table.rows.iter().filter(|row| {
        row["name"].as_str() == Some(key)
            && asked.is_none_or(|ns| row["namespace"].as_str() == Some(ns))
    });
    if let Some(row) = matching.next() {
        if matching.next().is_some() { return None; }
        return row["namespace"].as_str().map(str::to_string);
    }
    let id = super::synonyms::volume_for(state, key).await?;
    let id = id.0.to_string();
    table.rows.iter().find(|row| row["id"].as_str() == Some(id.as_str())
        && asked.is_none_or(|ns| row["namespace"].as_str() == Some(ns)))?
        ["namespace"].as_str().map(str::to_string)
}

fn published_handle(state: &AppState, id: &str) -> Result<(VolumeId, serde_json::Value, Arc<crate::volume::thin::ThinVolumeHandle>), Response> {
    let row = published_row(state, id)?;
    let uuid = row["id"].as_str().and_then(|id| Uuid::parse_str(id).ok())
        .ok_or_else(|| ApiError::internal("published volume id is invalid"))?;
    let id = VolumeId(uuid);
    let handle = state.volume_catalog.latest().and_then(|c| c.get_volume_handle(&id))
        .ok_or_else(|| ApiError::not_found(format!("volume {uuid} not found")))?;
    Ok((id, row, handle))
}

#[derive(Debug, Deserialize)]
pub struct ComposeComponentRequest {
    /// The volume to share in, by id or name. Usually a sealed golden.
    pub volume: String,
    /// Where it starts in the composed volume. Bytes, slot-aligned.
    #[serde(default)]
    pub at: u64,
}

#[derive(Debug, Deserialize)]
pub struct ComposeVolumeRequest {
    pub name: String,
    /// Total size. Omitted takes the end of the last component.
    #[serde(default)]
    pub size: Option<String>,
    pub components: Vec<ComposeComponentRequest>,
}

/// Compose a volume out of other volumes, sharing their extents.
///
/// The result is a disk made *of* its components rather than a copy of them:
/// no bytes are read or written, only the map. What it costs is the map.
#[derive(Debug, Deserialize)]
pub struct RetierRequest {
    /// Where the volume's extents should live: `hot`, `warm`, `cool`, `cold`.
    pub tier: String,
}

/// `POST /api/v1/volumes/{id}/tier` — move a volume's extents to another tier.
///
/// The newest image belongs on the fastest drive and last month's does not.
/// This is how it gets moved: every extent that is not already on a slab of
/// the target tier is migrated to one, **online**, one extent per lock cycle
/// so the volume keeps serving while it moves. Nothing about the volume
/// changes except where its bytes are — same id, same name, same contents,
/// same exports.
///
/// Shared extents move correctly: `migrate_leg` rewrites every map that named
/// the old slot, so a golden and every disk composed from it follow it down
/// together rather than being torn apart.
///
/// Returns as soon as the work is scheduled; the slabs' free counts are how
/// you watch it happen.
async fn retier_volume(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    Json(req): Json<RetierRequest>,
) -> Response {
    metrics::counter!("stormblock_api_requests_total", "endpoint" => "volumes", "method" => "retier").increment(1);

    // A UUID, or a name (#112).
    let uuid = match volume_key(&state, &id).await {
        Ok(v) => v.0,
        Err(r) => return r,
    };
    let vol_id = VolumeId(uuid);
    if let Some(t) = crate::volume::target::of(&vol_id) {
        return ApiError::conflict(format!(
            "volume {uuid} is placed {} (#426): move it (POST …/move), or release the target first",
            t.describe()
        ));
    }

    let Some(tier) = super::slabs::parse_tier(&req.tier) else {
        return ApiError::bad_request(format!(
            "invalid tier '{}' ({})", req.tier, crate::placement::topology::StorageTier::NAMES
        ));
    };

    let (role, size) = {
        let vm = state.volume_manager.lock().await;
        match vm.get_volume_handle(&vol_id) {
            Some(h) => (h.placement_role(), h.extent_size()),
            None => return ApiError::not_found(format!("volume {vol_id} not found")),
        }
    };

    // A destination of the right tier *and* the right role. A data volume does
    // not get demoted onto a system slab: the roles mean different things about
    // what an install is allowed to erase.
    let dest = {
        let reg = state.slab_registry.read().await;
        reg.best_slab_for_tier_in_role(tier, role, size)
    };
    let Some(dest) = dest else {
        return ApiError::conflict(format!(
            "no {} slab in the {role} role to move to", req.tier
        ));
    };

    // What has to move: everything not already there.
    // The work is extent-by-extent and a 32 GB volume is ten thousand of them,
    // so it runs behind the response. The slabs' free counts are how you watch
    // it happen, and "retier complete" is logged when it is.
    let vm_handle = state.volume_manager.clone();
    tokio::spawn(async move {
        if let Err(e) = crate::volume::VolumeManager::retier_volume_unlocked(&vm_handle, vol_id, tier).await {
            tracing::error!(volume = %vol_id, "retier failed: {e}");
        }
    });

    (axum::http::StatusCode::ACCEPTED, Json(serde_json::json!({
        "volume": vol_id.0,
        "tier": tier.to_string(),
        "role": role.to_string(),
        "destination_slab": dest.0,
        "started": true,
    }))).into_response()
}

async fn compose_volume(
    State(state): State<Arc<AppState>>,
    Json(req): Json<ComposeVolumeRequest>,
) -> Response {
    metrics::counter!("stormblock_api_requests_total", "endpoint" => "volumes", "method" => "compose").increment(1);

    if req.components.is_empty() {
        return ApiError::bad_request("a composed volume needs at least one component");
    }

    let size = match super::fstemplates::resolve_size(&req.size, None) {
        Ok(v) => v,
        Err(e) => return ApiError::bad_request(e),
    };

    // Resolve every name before composing, so a typo in the last component
    // does not leave a half-built volume behind.
    let mut placements = Vec::with_capacity(req.components.len());
    {
        let vm = state.volume_manager.lock().await;
        for c in &req.components {
            match vm.find_volume(&c.volume).await {
                Some(id) => placements.push((id, c.at)),
                None => return ApiError::not_found(format!("no volume named {}", c.volume)),
            }
        }
    }

    let id = match crate::volume::VolumeManager::compose_volume_unlocked(
        &state.volume_manager, &req.name, size, &placements,
    ).await {
        Ok(id) => id,
        Err(e) => return ApiError::bad_request(format!("failed to compose volume: {e}")),
    };

    // What it cost is the interesting number, so report it: a composition
    // that shares everything allocates nothing of its own.
    let vm = state.volume_manager.lock().await;
    let handle = vm.get_volume_handle(&id);
    let virtual_size = handle.as_ref().map_or(0, |h| h.capacity_bytes());
    let redundancy = vm.redundancy(&id).map(|r| r.spelling()).unwrap_or_else(|| "none".into());
    let layout = handle.as_ref().filter(|h| h.redundancy().is_none()).map(|h| h.layout().as_str());
    let lba = vm.lba(&id).unwrap_or(crate::volume::Lba::DEFAULT);
    let extent_size = handle.as_ref().map_or(0, |h| h.extent_size());
    let origin = vm.origin(&id).as_str();
    let secret = vm.is_secret(&id);
    let namespace = vm.namespace(&id).to_string();
    let rollback = vm.rollback(&id).cloned();
    let seal = vm.seal_digest(&id).map(|s| s.json());
    let role = handle.as_ref().map(|h| h.placement_role().to_string())
        .unwrap_or_else(|| crate::drive::slab::SlabRole::System.to_string());
    let volume_count = vm.volume_ids().len();
    drop(vm);
    let allocated = match handle { Some(h) => h.allocated().await, None => 0 };

    let resp = VolumeResponse {
        placement: None,
        usage: Default::default(),
        id: id.0,
        name: req.name,
        virtual_size_bytes: virtual_size,
        virtual_size_human: human_size(virtual_size),
        allocated_bytes: allocated,
        allocated_human: human_size(allocated),
        // A volume that was just created shares nothing: a clone's shared
        // extents are counted from its map, and this one has not been read
        // back yet. The next list reports it properly.
        shared_bytes: 0,
        shared_human: human_size(0),
        array_id: None,
        fs_uuid: None,
        redundancy,
        layout,
        health: "healthy".into(),
        physical_bytes: allocated,
        parent: placements.first().map(|(p, _)| p.0),
        sealed: false,
        lba,
        extent_size,
        origin,
        secret,
        namespace,
        rollback,
        seal,
        sealed_by: None,
        provenance: None,
        access: crate::volume::Access::ReadWrite.to_string(),
        writable: true,
        role,
        fs: None,
        // A composed disk belongs to no claim. It is an image being
        // assembled out of other volumes, not storage anything asked for,
        // so it has no owner to record — and inventing one would make the
        // orphan question answer wrongly in the safe-looking direction.
        owner: None,
    };
    metrics::gauge!("stormblock_volumes_total").set(volume_count as f64);
    (axum::http::StatusCode::CREATED, Json(resp)).into_response()
}

/// `POST /api/v1/volumes`, with its caller recorded as the volume's creator
/// and the body's `labels` kept (#422).
async fn create_volume_recorded(
    State(state): State<Arc<AppState>>,
    caller: Option<axum::Extension<crate::mgmt::auth::Caller>>,
    body: axum::body::Bytes,
) -> Response {
    let req: CreateVolumeRequest = match serde_json::from_slice(&body) {
        Ok(r) => r,
        Err(e) => return ApiError::bad_request(format!("the request: {e}")),
    };
    let st = state.clone();
    crate::mgmt::creators::recorded(&state, caller.as_deref(), &body, crate::mgmt::creators::volume_in, || {
        create_volume(State(st), Json(req))
    })
    .await
}

/// `POST /api/v1/volumes/{id}/clone`, recorded as the create is (#422).
async fn clone_volume_recorded(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    caller: Option<axum::Extension<crate::mgmt::auth::Caller>>,
    body: axum::body::Bytes,
) -> Response {
    let req: CloneRequest = match serde_json::from_slice(&body) {
        Ok(r) => r,
        Err(e) => return ApiError::bad_request(format!("the request: {e}")),
    };
    // A volume a peer holds is cloned there (#328): the clone lives beside
    // its source, and an attach of it here connects to it.
    if crate::mgmt::peers::configured(&state) {
        if let Err(r) = resolve_volume(&state, &id).await {
            if r.status() != axum::http::StatusCode::NOT_FOUND {
                return r;
            }
            return match crate::mgmt::peers::clone(&state, &id, &body).await {
                Ok(Some((code, v))) => (
                    axum::http::StatusCode::from_u16(code).unwrap_or(axum::http::StatusCode::BAD_GATEWAY),
                    Json(v),
                )
                    .into_response(),
                Ok(None) => r,
                Err(e) => peer_error(e),
            };
        }
    }
    let st = state.clone();
    crate::mgmt::creators::recorded(&state, caller.as_deref(), &body, crate::mgmt::creators::volume_in, || {
        clone_volume(State(st), Path(id), Json(req))
    })
    .await
}

async fn create_volume(
    State(state): State<Arc<AppState>>,
    Json(req): Json<CreateVolumeRequest>,
) -> Response {
    metrics::counter!("stormblock_api_requests_total", "endpoint" => "volumes", "method" => "create").increment(1);
    if let Err(r) = crate::mgmt::namespaces::asked(req.namespace.as_deref()) {
        return r;
    }

    let size = match super::fstemplates::resolve_size(&req.size, None) {
        Ok(s) => s,
        Err(e) => return ApiError::bad_request(e),
    };
    if let Some(bs) = req.lba {
        if !crate::volume::Lba::valid(bs) {
            return ApiError::bad_request(format!(
                "lba {bs}: a volume is presented at 512 or 4096 bytes per block"
            ));
        }
        if req.from_template.is_some() {
            return ApiError::bad_request(
                "lba: a clone is presented at its source's block size, which its \
                 filesystem was laid in; drop \"lba\" or clone a source made at that size",
            );
        }
    }

    // Cloning a template — or any sealed volume, by id or name — is a
    // snapshot plus a fresh filesystem UUID: no mkfs, no attach. Placement
    // comes from the source's own extents. One namespace: a template is a
    // volume that has been sealed (#76).
    if req.id.is_some() && req.from_template.is_some() {
        return ApiError::bad_request("a clone gets an id of its own; drop id or from_template");
    }
    if let Some(key) = req.from_template.as_deref() {
        if super::usage::ownerless_refused(state.config.owners.require_on_clone, req.owner.as_ref()) {
            return ApiError::unprocessable(super::usage::OWNERLESS);
        }
        // Never a clone of a secret volume, by whatever door (#74).
        if let Ok(v) = volume_key(&state, key).await {
            if let Some(r) = refuse_secret(&state, v, "clone").await {
                return r;
            }
        }
        let is_template = state.fstemplates.lock().await.find(key).is_some();
        let (vol_id, fs_uuid, size_bytes) = if is_template {
            match super::fstemplates::clone_for_volume_api(&state, key, &req.name, size).await {
                Ok(v) => v,
                Err(resp) => return resp,
            }
        } else {
            let source = { state.volume_manager.lock().await.find_volume(key).await };
            let Some(source) = source else {
                return ApiError::not_found(format!("no fstemplate or volume named {key}"));
            };
            let spec = crate::fs::template::CloneSpec { size_bytes: size, ..crate::fs::template::CloneSpec::new(&req.name) };
            match crate::fs::template::clone_volume(&state.volume_manager, source, &spec).await {
                Ok(c) => (c.volume_id, c.fs_uuid, c.size_bytes),
                Err(e) => return super::fstemplates::err(e),
            }
        };
        // Pool admission (#152), before anyone is told it exists.
        if let Some(r) = crate::mgmt::capacity::admit_or_undo(&state, vol_id).await {
            return r;
        }
        if let Some(r) = settle_create_target(&state, vol_id, req.target.as_ref()).await {
            return r;
        }
        if let Some(r) = crate::mgmt::namespaces::settle_new_volume(&state, vol_id, req.namespace.as_deref()).await {
            return r;
        }
        let mut vm = state.volume_manager.lock().await;
        // Before the volume is described, so it is never briefly an orphan.
        if req.owner.is_some() {
            let _ = vm.set_owner(vol_id, req.owner.clone()).await;
        }
        let allocated = match vm.get_volume_handle(&vol_id) {
            Some(h) => h.allocated().await,
            None => 0,
        };
        let d = describe(&vm, &vol_id, None).await;
        let resp = VolumeResponse {
            placement: None,
            usage: Default::default(),
            id: vol_id.0,
            name: req.name,
            virtual_size_bytes: size_bytes,
            virtual_size_human: human_size(size_bytes),
            allocated_bytes: allocated,
            allocated_human: human_size(allocated),
            shared_bytes: d.shared_bytes,
            shared_human: human_size(d.shared_bytes),
            array_id: None,
            fs_uuid: fs_uuid.or(d.fs_uuid),
            redundancy: d.redundancy,
            layout: d.layout,
            health: d.health,
            physical_bytes: d.physical_bytes,
            parent: d.parent,
            sealed: d.sealed,
            lba: d.lba,
            extent_size: d.extent_size,
            access: d.access.clone(),
            writable: d.writable,
            role: d.role.clone(),
            fs: d.fs,
            owner: d.owner.clone(),
            origin: d.origin,
            secret: d.secret,
            namespace: d.namespace.clone(),
            rollback: d.rollback.clone(),
            seal: d.seal.map(|s| s.json()),
            sealed_by: None,
            provenance: None,
        };
        metrics::gauge!("stormblock_volumes_total").set(vm.volume_ids().len() as f64);
        return (axum::http::StatusCode::CREATED, Json(resp)).into_response();
    }

    let size = match size {
        Some(s) => s,
        None => return ApiError::bad_request("size is required"),
    };
    if req.id.is_some() && req.array_id.is_some() {
        return ApiError::bad_request("a given id is for a volume the node places itself; drop array_id");
    }
    let redundancy = match crate::volume::RedundancyPolicy::from_request(req.redundancy.as_deref(), req.spread.as_deref()) {
        Ok(p) => p,
        Err(e) => return ApiError::bad_request(format!("redundancy: {e}")),
    };
    let tier = match req.tier.as_deref() {
        None => crate::placement::topology::StorageTier::Hot,
        Some(t) => match super::slabs::parse_tier(t) {
            Some(t) => t,
            None => return ApiError::bad_request(format!("tier {t}: {}", crate::placement::topology::StorageTier::NAMES)),
        },
    };
    if req.target.is_some() && req.array_id.is_some() {
        return ApiError::bad_request("a volume on an array is pinned there (#150); drop \"target\"");
    }
    if req.tier.is_some() && req.array_id.is_some() {
        return ApiError::bad_request("a volume on an array is that array's storage; drop \"tier\"");
    }
    // An array binding is legacy. A volume's extents pick their own slabs, so
    // the only thing a create needs is somewhere to pick from — and demanding
    // an `array_id` for the plain case meant `{"name","size"}`, the request
    // every consumer actually sends, was refused on a node that had storage
    // and had adopted it.
    let array_id = req.array_id.map(RaidArrayId);
    if array_id.is_none() && state.slab_registry.read().await.is_empty() {
        return ApiError::conflict(
            "this node has no slabs to place a volume in: format one \
             (POST /api/v1/slabs) or configure a drive that already carries one",
        );
    }

    // Verify array exists
    if let Some(array_id) = array_id {
        let arrays = state.arrays.read().await;
        if !arrays.contains_key(&array_id) {
            return ApiError::not_found(format!("array {} not found", array_id.0));
        }
    }

    let role = match req.role.as_deref() {
        Some(r) => match crate::drive::slab::SlabRole::parse(r) {
            Some(r) => Some(r),
            None => {
                return ApiError::bad_request(format!("invalid role '{r}' (use system or data)"))
            }
        },
        None => None,
    };

    // An array binding pins the volume: every extent on the array's slab
    // (#150). The array is the redundancy, and its slab decides the role.
    if array_id.is_some() && !redundancy.is_none() {
        return ApiError::bad_request(format!(
            "a volume on an array takes the array's redundancy; drop \"redundancy\": \"{}\"",
            redundancy.spelling()
        ));
    }
    let mut vm = state.volume_manager.lock().await;
    if let (Some(a), Some(r)) = (array_id, role) {
        let slab_role = match vm.array_slab(&a) {
            Some(s) => state.slab_registry.read().await.role_of(&s),
            None => return ApiError::conflict(format!("array {} has no slab on this node", a.0)),
        };
        if slab_role != r {
            return ApiError::bad_request(format!("array {} is {slab_role} storage, not {r}", a.0));
        }
    }
    let layout = match req.placement.as_deref().map(crate::volume::thin::Layout::parse) {
        None => crate::volume::thin::Layout::default(),
        Some(Ok(l)) => l,
        Some(Err(e)) => return ApiError::bad_request(e),
    };
    let extent_size = match req.extent_size.as_deref().map(parse_size) {
        None => None,
        Some(Ok(n)) => Some(n),
        Some(Err(e)) => return ApiError::bad_request(format!("extent_size: {e}")),
    };
    let created = match array_id {
        Some(a) => vm.create_volume(&req.name, size, a).await,
        _ => {
            let mut opts = crate::volume::CreateOptions {
                placement: crate::volume::PlacementPolicy { layout, ..crate::volume::PlacementPolicy::preferring(tier) },
                ..crate::volume::CreateOptions::redundant(redundancy.clone())
            }
            .in_role_opt(role)
            .with_extent_size(extent_size);
            opts.id = req.id.map(VolumeId);
            vm.create_volume_with(&req.name, size, opts).await
        }
    };
    match created {
        Ok(vol_id) => {
            // Pool admission (#152): counted with the claim, no lock held.
            drop(vm);
            if let Some(r) = crate::mgmt::capacity::admit_or_undo(&state, vol_id).await {
                return r;
            }
            if let Some(r) = settle_create_target(&state, vol_id, req.target.as_ref()).await {
                return r;
            }
            if let Some(r) = crate::mgmt::namespaces::settle_new_volume(&state, vol_id, req.namespace.as_deref()).await {
                return r;
            }
            let mut vm = state.volume_manager.lock().await;
            if req.owner.is_some() {
                let _ = vm.set_owner(vol_id, req.owner.clone()).await;
            }
            if let Some(bs) = req.lba {
                if let Err(e) = vm.set_lba(vol_id, bs).await {
                    return ApiError::bad_request(e.to_string());
                }
            }
            if req.secret {
                let _ = vm.mark_secret(vol_id);
                vm.persist().await;
            }
            let resp = VolumeResponse {
                placement: None,
                usage: Default::default(),
                id: vol_id.0,
                name: req.name,
                virtual_size_bytes: size,
                virtual_size_human: human_size(size),
                allocated_bytes: 0,
                allocated_human: human_size(0),
                shared_bytes: 0,
                shared_human: human_size(0),
                array_id: array_id.map(|a| a.0),
                fs_uuid: None,
                redundancy: redundancy.spelling(),
                layout: redundancy.is_none().then(|| layout.as_str()),
                health: "healthy".into(),
                physical_bytes: 0,
                parent: None,
                sealed: false,
                lba: vm.lba(&vol_id).unwrap_or(crate::volume::Lba::DEFAULT),
                extent_size: vm.get_volume_handle(&vol_id).map(|h| h.extent_size()).unwrap_or(0),
                origin: vm.origin(&vol_id).as_str(),
                secret: req.secret,
                namespace: vm.namespace(&vol_id).to_string(),
                rollback: vm.rollback(&vol_id).cloned(),
                seal: vm.seal_digest(&vol_id).map(|s| s.json()),
                sealed_by: None,
                provenance: None,
                access: crate::volume::Access::ReadWrite.to_string(),
                writable: true,
                // What it was actually placed in, which is not always what
                // was asked for: a node with no system slab places in data.
                role: vm.volume_role(&vol_id).unwrap_or_default().to_string(),
                fs: None,
                owner: req.owner.clone(),
            };
            metrics::gauge!("stormblock_volumes_total").set(vm.volume_ids().len() as f64);
            (axum::http::StatusCode::CREATED, Json(resp)).into_response()
        }
        Err(e @ crate::volume::VolumeError::InsufficientDomains { .. }) => {
            ApiError::conflict(format!("failed to create volume: {e}"))
        }
        Err(e @ crate::volume::VolumeError::ErasureCodingOff(_)) => ApiError::conflict(format!("failed to create volume: {e}")),
        Err(e) => ApiError::bad_request(format!("failed to create volume: {e}")),
    }
}

#[derive(Debug, Deserialize)]
pub struct SecretRequest {
    pub secret: bool,
}

/// `PUT /api/v1/volumes/{id}/secret {"secret": true}` — make a volume
/// secret (#74). One way: `false` is refused, since a volume that was secret
/// and stops being so could then be cloned. Admin (`serve::api`).
async fn set_secret(State(state): State<Arc<AppState>>, Path(id): Path<String>, Json(req): Json<SecretRequest>) -> Response {
    let uuid = match volume_key(&state, &id).await {
        Ok(v) => v,
        Err(r) => return r,
    };
    if !req.secret {
        return ApiError::bad_request(
            "a secret volume stays secret: what was in it could be cloned once it is not. Delete it (it is erased) instead",
        );
    }
    let mut vm = state.volume_manager.lock().await;
    match vm.mark_secret(uuid) {
        Ok(()) => {
            vm.persist().await;
            tracing::info!(volume = %uuid.0, "volume marked secret");
            Json(serde_json::json!({ "id": uuid.0, "secret": true })).into_response()
        }
        Err(e) => ApiError::not_found(e.to_string()),
    }
}

/// `GET /api/v1/volumes/{id}/secret` — whether it is.
async fn get_secret(State(state): State<Arc<AppState>>, Path(id): Path<String>) -> Response {
    if state.volume_read_table.wait_ready().await.is_none() { return ApiError::internal("volume read table has not been published") }
    let row = match published_row(&state, &id) { Ok(row) => row, Err(r) => return r };
    let Some(vol_id) = row["id"].as_str().and_then(|id| Uuid::parse_str(id).ok()).map(VolumeId) else {
        return ApiError::internal("published volume id is invalid");
    };
    let secret = match current_secret(&state, vol_id) { Ok(secret) => secret, Err(r) => return r };
    Json(serde_json::json!({ "id": vol_id.0, "secret": secret })).into_response()
}

/// Secret is an access-control decision. The volume list may lag a completed
/// mark by one publication; use the current in-memory catalog for the guard.
fn current_secret(state: &AppState, id: VolumeId) -> Result<bool, Response> {
    let catalog = state.volume_catalog.latest()
        .ok_or_else(|| ApiError::internal("volume catalog has not been published"))?;
    if catalog.get_volume_handle(&id).is_none() {
        return Err(ApiError::not_found(format!("volume {} not found", id.0)));
    }
    Ok(catalog.is_secret(&id))
}

/// A 409 when the volume is secret (#74): `what` is the copy or the read
/// out it would have been.
pub(crate) async fn refuse_secret(state: &AppState, id: VolumeId, what: &str) -> Option<Response> {
    state.volume_manager.lock().await.refuse_secret(&id, what).err().map(|e| ApiError::conflict(e.to_string()))
}

/// `GET /api/v1/volumes/{id}/health` — the full health report.
async fn volume_health(State(state): State<Arc<AppState>>, Path(id): Path<String>) -> Response {
    if state.volume_read_table.wait_ready().await.is_none() { return ApiError::internal("volume read table has not been published") }
    let row = match published_row(&state, &id) { Ok(row) => row, Err(r) => return r };
    let Some(table) = state.volume_read_table.latest() else { return ApiError::internal("volume read table has not been published") };
    match row["id"].as_str().and_then(|id| table.health.get(id)) {
        Some(report) => Json(report.clone()).into_response(),
        None => ApiError::not_found(format!("volume {id} not found")),
    }
}

/// `PUT /api/v1/volumes/{id}/redundancy` — change the policy. Only
/// none/mirror → mirror is applied in place; the next resync adds or
/// drops legs. Anything involving parity is a re-stripe and is refused.
async fn set_redundancy(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    Json(req): Json<RedundancyRequest>,
) -> Response {
    // A UUID, or a name (#112).
    let uuid = match volume_key(&state, &id).await {
        Ok(v) => v.0,
        Err(r) => return r,
    };
    let policy = match crate::volume::RedundancyPolicy::parse(&req.redundancy) {
        Ok(p) => p,
        Err(e) => return ApiError::bad_request(format!("redundancy: {e}")),
    };
    let mut vm = state.volume_manager.lock().await;
    match vm.set_redundancy(VolumeId(uuid), policy.clone()).await {
        Ok(()) => Json(serde_json::json!({ "id": uuid, "redundancy": policy.spelling() })).into_response(),
        Err(crate::volume::VolumeError::VolumeNotFound(_)) => ApiError::not_found(format!("volume {uuid} not found")),
        Err(e @ crate::volume::VolumeError::InsufficientDomains { .. }) => ApiError::conflict(e.to_string()),
        Err(e) => ApiError::bad_request(e.to_string()),
    }
}

/// One ownerless clone (#649): what the cleanup (#115) finds and leaves.
#[derive(Debug, Serialize)]
pub struct UnownedClone {
    pub id: Uuid,
    pub name: String,
    pub namespace: String,
    /// What it was cloned from: the golden or blank, by id and name.
    pub parent: Uuid,
    pub parent_name: Option<String>,
    pub virtual_size_bytes: u64,
    /// What it holds of its own (its divergence from the parent).
    pub allocated_bytes: u64,
    pub in_use: bool,
    /// Who is using it when no owner says: the mount a ublk device carries.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub consumer: Option<super::usage::Consumer>,
    /// When it was made and by which caller, from the creators record
    /// (#422); absent for a clone made before that record or through a door
    /// that does not keep one (a template clone).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub created_at: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub age_secs: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub created_by: Option<String>,
}

/// `GET /api/v1/volumes/unowned` (#649, #115): every writable clone no
/// creator claimed, as findings with size and age, largest first. Nothing is
/// deleted here or by the engine: an ownerless clone is a question for
/// whoever made it (forge1: 113 of them, the node's own services and
/// container roots).
async fn unowned_clones(State(state): State<Arc<AppState>>) -> Response {
    let Some(table) = state.volume_read_table.wait_ready().await else {
        return ApiError::internal("volume read table has not been published");
    };
    let names: std::collections::HashMap<_, _> = table.rows.iter().filter_map(|row| {
        Some((Uuid::parse_str(row["id"].as_str()?).ok()?, row["name"].as_str()?.to_string()))
    }).collect();
    let mut found = Vec::new();
    for row in &table.rows {
        if !row["owner"].is_null() || row["kind"].as_str() != Some("volume") { continue; }
        let Some(id) = row["id"].as_str().and_then(|s| Uuid::parse_str(s).ok()) else { continue };
        let Some(parent) = row["parent"].as_str().and_then(|s| Uuid::parse_str(s).ok()) else { continue };
        found.push(UnownedClone {
            id,
            name: row["name"].as_str().unwrap_or_default().to_string(),
            namespace: row["namespace"].as_str().unwrap_or_default().to_string(),
            parent,
            parent_name: names.get(&parent).cloned(),
            virtual_size_bytes: row["virtual_size_bytes"].as_u64().unwrap_or_default(),
            allocated_bytes: row["allocated_bytes"].as_u64().unwrap_or_default(),
            in_use: row["in_use"].as_bool().unwrap_or(false),
            consumer: row.get("consumer").and_then(|v| serde_json::from_value(v.clone()).ok()),
            created_at: None,
            age_secs: None,
            created_by: None,
        });
    }
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    for f in &mut found {
        if let Some(c) = crate::mgmt::creators::of(&state, &crate::mgmt::creators::volume(&f.id)) {
            f.created_at = Some(c.at);
            f.age_secs = Some(now.saturating_sub(c.at));
            f.created_by = Some(c.who);
        }
    }
    found.sort_by(|a, b| b.allocated_bytes.cmp(&a.allocated_bytes).then(a.name.cmp(&b.name)));
    let bytes: u64 = found.iter().map(|f| f.allocated_bytes).sum();
    let in_use = found.iter().filter(|f| f.in_use).count();
    Json(serde_json::json!({
        "count": found.len(),
        "in_use": in_use,
        "allocated_bytes": bytes,
        "require_on_clone": state.config.owners.require_on_clone,
        "items": found,
    }))
    .into_response()
}

/// `PUT /api/v1/volumes/{id}/owner` — record what a volume belongs to (#115).
///
/// A `null` owner forgets it, which is a real operation: a claim deleted
/// while its volume is retained leaves storage that genuinely belongs to
/// nobody, and saying so is better than leaving a dangling reference to an
/// object that no longer exists.
async fn set_owner(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    Json(req): Json<OwnerRequest>,
) -> Response {
    // A UUID, or a name (#112).
    let uuid = match volume_key(&state, &id).await {
        Ok(v) => v.0,
        Err(r) => return r,
    };
    if let Some(o) = &req.owner {
        if o.kind.trim().is_empty() || o.name.trim().is_empty() {
            return ApiError::bad_request(
                "an owner needs a kind and a name — a partial one is worse than none, \
                 because it looks like an answer"
                    .to_string(),
            );
        }
    }
    let mut vm = state.volume_manager.lock().await;
    match vm.set_owner(VolumeId(uuid), req.owner.clone()).await {
        Ok(()) => Json(serde_json::json!({ "id": uuid, "owner": req.owner })).into_response(),
        Err(crate::volume::VolumeError::VolumeNotFound(_)) => {
            ApiError::not_found(format!("volume {uuid} not found"))
        }
        Err(e) => ApiError::bad_request(e.to_string()),
    }
}

#[derive(Debug, Deserialize, Default)]
pub struct SealRequest {
    /// Record what is on the volume, when the caller knows and the engine
    /// cannot read it (a filesystem it does not write). Absent: the engine
    /// reads the ext superblock if there is one.
    #[serde(default)]
    pub fs: Option<String>,
    #[serde(default)]
    pub label: Option<String>,
    /// Seal even if no filesystem can be read off it.
    #[serde(default)]
    pub force: bool,
    /// Where its bytes came from (#816), recorded with the seal: see
    /// `mgmt::provenance`.
    #[serde(default)]
    pub provenance: std::collections::BTreeMap<String, String>,
}

/// `POST /api/v1/volumes/{id}/seal` — a volume becomes what clones are taken
/// from: no more writes (#76). The ext superblock, if there is one, is read
/// and recorded so every clone can be stamped with its own identity.
async fn seal_volume(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    caller: Option<axum::Extension<crate::mgmt::auth::Caller>>,
    tier: Option<axum::Extension<crate::mgmt::auth::Tier>>,
    body: Option<Json<SealRequest>>,
) -> Response {
    // A UUID, or a name (#112).
    let uuid = match volume_key(&state, &id).await {
        Ok(v) => v.0,
        Err(r) => return r,
    };
    let req = body.map(|b| b.0).unwrap_or_default();
    if !req.provenance.is_empty() {
        if let Err(e) = crate::mgmt::provenance::check(&req.provenance) {
            return ApiError::bad_request(e);
        }
    }
    let who = asker(&caller, &tier);
    let vol_id = VolumeId(uuid);
    let was_sealed = state.volume_manager.lock().await.is_sealed(&vol_id);
    let dev = match state.volume_manager.lock().await.get_volume(&vol_id) {
        Some(d) => d,
        None => return ApiError::not_found(format!("volume {uuid} not found")),
    };
    let existing = state.volume_manager.lock().await.fs_info(&vol_id).cloned();
    // ext4 by superblock; else a partition table or an ISO (a VM disk golden
    // is a whole disk, and sealing it must not need `force`).
    let fs = match crate::fs::disk::probe(&dev).await {
        Some(mut f) => {
            if let Some(l) = &req.label {
                f.label = l.clone();
            }
            if f.kind == "ext4" {
                if let Some(ex) = &existing {
                    f.features = ex.features.clone();
                }
            }
            Some(f)
        }
        None => match (&req.fs, req.force, existing) {
            (Some(kind), _, _) => Some(crate::volume::FsInfo {
                kind: kind.clone(), journal: false, features: None, sixty_four_bit: false,
                metadata_csum: false, csum_seed: false, label: req.label.clone().unwrap_or_default(), uuid: None,
            }),
            (None, true, existing) => existing,
            (None, false, _) => {
                return ApiError::conflict(format!(
                    "volume {uuid} has no readable filesystem or partition table; seal it with force=true, or say what is on it"
                ))
            }
        },
    };
    drop(dev);
    // The golden's slots checked with no manager lock (#418).
    if let Err(why) = crate::volume::VolumeManager::check_golden_slots_unlocked(&state.volume_manager, vol_id).await {
        tracing::error!("{why}");
        return ApiError::internal(why);
    }
    match crate::volume::VolumeManager::seal_volume_checked_detached(&state.volume_manager, vol_id, fs).await {
        Ok(()) => {
            let vm = state.volume_manager.lock().await;
            let d = describe(&vm, &vol_id, None).await;
            drop(vm);
            // Its sealer, and the builder's provenance with it (#816). A
            // seal of a volume sealed already keeps who sealed it first;
            // provenance on it is the once-only record.
            let kept = {
                let mut st = state.provenance.lock().unwrap_or_else(|e| e.into_inner());
                if !was_sealed {
                    st.sealed(uuid, &who, req.provenance.clone()).map_err(|e| (500, e))
                } else if !req.provenance.is_empty() {
                    st.record(uuid, &who, crate::mgmt::provenance::is_admin(&who), req.provenance.clone()).map_err(|r| (r.0, r.1))
                } else {
                    Ok(st.get(&uuid).cloned().unwrap_or_default())
                }
            };
            match kept {
                Ok(r) => Json(serde_json::json!({
                    "id": uuid,
                    "sealed": true,
                    "fs": d.fs,
                    "sealed_by": r.sealed_by,
                    "provenance": (!r.provenance.is_empty()).then_some(&r.provenance),
                }))
                .into_response(),
                Err((code, e)) => {
                    tracing::warn!("seal of {uuid}: its provenance not recorded (#816): {e}");
                    ApiError::with_status(code, e)
                }
            }
        }
        Err(e) => ApiError::internal(e.to_string()),
    }
}

#[derive(Debug, Deserialize)]
pub struct ProvenanceRequest {
    pub provenance: std::collections::BTreeMap<String, String>,
}

/// `PUT /api/v1/volumes/{id}/provenance {provenance}` (#816): where a sealed
/// volume's bytes came from, recorded once by the identity that sealed it.
/// The same map again is 200; another one 409; another identity 403; an
/// unsealed volume 409.
async fn put_provenance(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    caller: Option<axum::Extension<crate::mgmt::auth::Caller>>,
    tier: Option<axum::Extension<crate::mgmt::auth::Tier>>,
    Json(req): Json<ProvenanceRequest>,
) -> Response {
    let vol_id = match volume_key(&state, &id).await {
        Ok(v) => v,
        Err(r) => return r,
    };
    if !state.volume_manager.lock().await.is_sealed(&vol_id) {
        return ApiError::conflict(format!("volume {} is not sealed: provenance is a sealed volume's", vol_id.0));
    }
    let who = asker(&caller, &tier);
    let r = state.provenance.lock().unwrap_or_else(|e| e.into_inner()).record(
        vol_id.0,
        &who,
        crate::mgmt::provenance::is_admin(&who),
        req.provenance,
    );
    match r {
        Ok(r) => {
            tracing::info!("volume {}: provenance recorded by {who} (#816)", vol_id.0);
            Json(serde_json::json!({
                "id": vol_id.0,
                "sealed_by": r.sealed_by,
                "sealed_at": r.sealed_at,
                "provenance": r.provenance,
                "recorded_by": r.recorded_by,
                "recorded_at": r.recorded_at,
            }))
            .into_response()
        }
        Err(crate::mgmt::provenance::Refused(code, e)) => ApiError::with_status(code, e),
    }
}

/// `GET /api/v1/volumes/{id}/digest` (#271): the sha256 of a **sealed**
/// volume's every byte (its size, slot padding excluded): what a release
/// manifest records for a golden. A verifier compares it without exporting
/// the volume or reading it through a device of its own.
///
/// Read current bytes through the uncached path for every request, including
/// when a prior seal digest was recorded; `?refresh=true` is accepted for
/// existing callers. On a task of its own, so a caller that gives up does
/// not waste the read. An unsealed volume is 409: its bytes may change under
/// the answer.
/// `GET /api/v1/volumes/{id}/content` (#383): a sealed volume's bytes, by
/// Range, for a node pulling a golden from forge (its kernel's `gpu`, with
/// its enrolled certificate, `serve::api::forge_node_read`). Sealed only: a
/// reader resuming a transfer must get the bytes it started on.
async fn volume_content(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    headers: axum::http::HeaderMap,
) -> Response {
    if state.volume_read_table.wait_ready().await.is_none() { return ApiError::internal("volume read table has not been published") }
    let (vol_id, _row, h) = match published_handle(&state, &id) { Ok(found) => found, Err(r) => return r };
    let secret = match current_secret(&state, vol_id) { Ok(secret) => secret, Err(r) => return r };
    if secret {
        return ApiError::conflict(format!("volume {} is secret: read out over the API", vol_id.0));
    }
    if !h.is_sealed() {
        return ApiError::conflict(format!(
            "volume {} is not sealed: its content could change under a reader",
            vol_id.0
        ));
    }
    let name = h.name().await;
    super::releases::serve_device(h, &headers, name.clone(), format!("{name}.img"))
}

async fn volume_digest(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    Query(q): Query<std::collections::HashMap<String, String>>,
) -> Response {
    if state.volume_read_table.wait_ready().await.is_none() { return ApiError::internal("volume read table has not been published") }
    let (vol_id, _row, h) = match published_handle(&state, &id) { Ok(found) => found, Err(r) => return r };
    let dev: Arc<dyn BlockDevice> = h.clone();
    if !h.is_sealed() {
        return ApiError::conflict(format!(
            "volume {} is not sealed: its bytes may change, so it has no digest to give",
            vol_id.0
        ));
    }
    let name = h.name().await;
    // The plain sha256 of its first `bytes` (#816): what a builder wrote
    // and recorded, checked here rather than read back over NVMe/TCP. Not
    // kept: each asks its own length.
    if let Some(b) = q.get("bytes") {
        let cap = dev.capacity_bytes();
        let epoch = h.seal_epoch();
        let n = match b.parse::<u64>() {
            Ok(n) if n > 0 && n <= cap => n,
            _ => return ApiError::bad_request(format!("bytes={b}: 1 to the volume's {cap}")),
        };
        return match tokio::spawn(crate::mgmt::goldens::digest_first(dev, n)).await {
            Ok(Ok(sha)) => {
                if !h.is_sealed() || h.seal_epoch() != epoch
                    || !state.volume_catalog.latest().and_then(|c| c.get_volume_handle(&vol_id))
                        .is_some_and(|live| Arc::ptr_eq(&live, &h))
                {
                    return ApiError::conflict(format!("volume {} changed seal during digest", vol_id.0));
                }
                Json(serde_json::json!({ "id": vol_id.0, "name": name, "sha256": sha, "bytes": n, "size_bytes": cap }))
                    .into_response()
            }
            Ok(Err(e)) => ApiError::internal(format!("reading volume {}: {e}", vol_id.0)),
            Err(e) => ApiError::internal(format!("digest task: {e}")),
        };
    }
    // The digest it was sealed with and what reading this copy found (#384):
    // `sha256` is every byte of its capacity (#271), `seal` its content as
    // the seal digest's scheme hashes it.
    // A cached hash describes an earlier read, not necessarily the bytes on
    // the legs now. A sealed drive can fail or return different bytes without
    // changing the volume's seal epoch (#828).
    let current = h.clone();
    let task = tokio::spawn(async move {
        let epoch = h.seal_epoch();
        let bytes = dev.capacity_bytes();
        let sha = crate::mgmt::goldens::digest(dev).await?;
        Ok::<_, String>((sha, bytes, epoch))
    });
    match task.await {
        Ok(Ok((sha, bytes, epoch))) => {
            if !current.is_sealed() || current.seal_epoch() != epoch
                || !state.volume_catalog.latest().and_then(|c| c.get_volume_handle(&vol_id))
                    .is_some_and(|live| Arc::ptr_eq(&live, &current))
            {
                return ApiError::conflict(format!("volume {} changed seal during digest", vol_id.0));
            }
            let seal = state.volume_catalog.latest().and_then(|c| c.seal_digest(&vol_id)).map(|s| s.json());
            Json(serde_json::json!({ "id": vol_id.0, "name": name, "sha256": sha, "size_bytes": bytes, "cached": false, "seal": seal }))
                .into_response()
        }
        Ok(Err(e)) => ApiError::internal(format!("reading volume {}: {e}", vol_id.0)),
        Err(e) => ApiError::internal(format!("digest task: {e}")),
    }
}

#[derive(Debug, Deserialize)]
pub struct RenameRequest {
    /// The new name.
    #[serde(default)]
    pub name: Option<String>,
    /// The namespace to move the volume to (#408); an unsealed volume only.
    #[serde(default)]
    pub namespace: Option<String>,
    /// Rename a sealed volume too: a golden is found by its name (clones of
    /// it, `from_template`, compose members, a release's reuse), so this is
    /// refused without it.
    #[serde(default)]
    pub force: bool,
}

/// `PATCH /api/v1/volumes/{id} {name?, namespace?, force?}` (#219, #408):
/// rename a volume, or move it to another namespace.
///
/// A volume's identity is its id: attachments, exports, synonyms, templates
/// and lineage name it by id, so they follow. What goes by name is a person
/// or a tool, which is the point (a PVC still called `standby-…` from before
/// #137). Destructive (#274): the admin token, or a reviewed bearer. A name
/// another volume of its namespace has is refused (409), and so is a sealed
/// volume unless `force`; a sealed volume never changes namespace.
async fn rename_volume(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    Json(req): Json<RenameRequest>,
) -> Response {
    let vol_id = match volume_key(&state, &id).await {
        Ok(v) => v,
        Err(r) => return r,
    };
    if req.name.is_none() && req.namespace.is_none() {
        return ApiError::bad_request("name or namespace: what to change");
    }
    let ns = match crate::mgmt::namespaces::asked(req.namespace.as_deref()) {
        Ok(n) => n,
        Err(r) => return r,
    };
    let name = req.name.as_deref().map(|n| n.trim().to_string());
    if let Some(name) = &name {
        if name.is_empty() || name.contains('/') || name.chars().any(|c| c.is_control()) || name.len() > 255 {
            return ApiError::bad_request("a volume's name is 1–255 characters, with no '/' or control characters");
        }
    }
    let mut vm = state.volume_manager.lock().await;
    let Some(h) = vm.get_volume_handle(&vol_id) else {
        return ApiError::not_found(format!("volume {} not found", vol_id.0));
    };
    let previous = h.name().await;
    let previous_ns = vm.namespace(&vol_id).to_string();
    let name = name.unwrap_or_else(|| previous.clone());
    let to_ns = ns.unwrap_or(&previous_ns).to_string();
    if previous == name && previous_ns == to_ns {
        return Json(serde_json::json!({ "id": vol_id.0, "name": name, "previous": previous, "namespace": to_ns, "renamed": false })).into_response();
    }
    if h.is_sealed() && previous_ns != to_ns {
        return ApiError::conflict(format!("{previous} is sealed: its namespace ({previous_ns}) does not change"));
    }
    if h.is_sealed() && previous != name && !req.force {
        return ApiError::conflict(format!(
            "{previous} is sealed: a golden is found by its name (its clones, from_template, compose, a \
             release), so renaming it is refused without force"
        ));
    }
    if previous_ns != to_ns {
        let clash = vm.named_in(&to_ns, &name, Some(vol_id)).await;
        if let Some(other) = clash.first() {
            return ApiError::conflict(format!("namespace '{to_ns}' already has a volume named '{name}' ({})", other.0));
        }
        if let Err(e) = vm.set_namespace(vol_id, &to_ns) {
            return ApiError::conflict(format!("{previous}: {e}"));
        }
    }
    if previous != name {
        if let Err(e) = vm.rename_volume(vol_id, &name).await {
            if previous_ns != to_ns {
                let _ = vm.set_namespace(vol_id, &previous_ns);
            }
            return ApiError::conflict(format!("rename {previous} to {name}: {e}"));
        }
    }
    vm.persist().await;
    tracing::info!("volume {} renamed: {previous_ns}/{previous} -> {to_ns}/{name}", vol_id.0);
    Json(serde_json::json!({
        "id": vol_id.0, "name": name, "previous": previous,
        "namespace": to_ns, "previous_namespace": previous_ns, "renamed": true
    }))
    .into_response()
}

/// A pallet volume's superblock (a composed pallet, #378).
async fn pallet_header(state: &Arc<AppState>, id: VolumeId) -> Result<(Arc<dyn crate::drive::BlockDevice>, Vec<u8>), Response> {
    let Some(dev) = state.volume_catalog.latest().and_then(|c| c.get_volume_handle(&id)) else {
        return Err(ApiError::not_found(format!("volume {} not found", id.0)));
    };
    let dev: Arc<dyn BlockDevice> = dev;
    let mut header = vec![0u8; stormblock_pallet_format::SUPERBLOCK_LEN];
    if let Err(e) = dev.read(0, &mut header).await {
        return Err(ApiError::internal(format!("reading its superblock: {e}")));
    }
    if let Err(e) = stormblock_pallet_format::Superblock::parse(&header) {
        return Err(ApiError::conflict(format!("volume {} is not a pallet: {e:?}", id.0)));
    }
    Ok((dev, header))
}

/// `GET /api/v1/volumes/{id}/pallet-signature` (#378): a pallet volume's
/// signature state and the message (hex) a signer signs with Ed25519.
async fn pallet_signature(State(state): State<Arc<AppState>>, Path(id): Path<String>) -> Response {
    if state.volume_read_table.wait_ready().await.is_none() { return ApiError::internal("volume read table has not been published") }
    let row = match published_row(&state, &id) { Ok(row) => row, Err(r) => return r };
    let id = VolumeId(Uuid::parse_str(row["id"].as_str().expect("published volume id"))
        .expect("published volume UUID"));
    let (_, header) = match pallet_header(&state, id).await {
        Ok(h) => h,
        Err(r) => return r,
    };
    let sb = stormblock_pallet_format::Superblock::parse(&header).expect("parsed above");
    let mut body = crate::pallet::sign::report(&sb);
    body["volume"] = serde_json::json!(id.0);
    Json(body).into_response()
}

#[derive(Debug, Deserialize)]
pub struct SignPalletRequest {
    /// The signer's 32-byte Ed25519 public key, hex.
    pub public_key: String,
    /// The 64-byte signature over the pallet's signing message, hex.
    pub signature: String,
    /// The signed pallet's name; default `<source>.signed`.
    #[serde(default)]
    pub name: Option<String>,
}

/// `POST /api/v1/volumes/{id}/pallet-signature {public_key, signature, name?}`
/// (#378): the pallet signed, as a new sealed volume.
///
/// The signature is checked against the public key and the pallet's message
/// before anything is made. The source is a sealed golden that composed disks
/// share, so it is not changed: the signed pallet is a copy-on-write clone of
/// it whose only own slot is the one holding the superblock (signature, key
/// id, CRC), sealed. Everything else is the source's extents.
async fn sign_pallet_volume(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    Json(req): Json<SignPalletRequest>,
) -> Response {
    let src = match resolve_volume(&state, &id).await {
        Ok(v) => v,
        Err(r) => return r,
    };
    let pk = match crate::pallet::sign::hex32(&req.public_key) {
        Ok(k) => k,
        Err(e) => return ApiError::bad_request(format!("public_key: {e}")),
    };
    let sig = match crate::pallet::sign::hex64(&req.signature) {
        Ok(s) => s,
        Err(e) => return ApiError::bad_request(format!("signature: {e}")),
    };
    let (_, mut header) = match pallet_header(&state, src).await {
        Ok(h) => h,
        Err(r) => return r,
    };
    if let Err(e) = crate::pallet::sign::attach(&mut header, &pk, &sig) {
        return ApiError::bad_request(e);
    }
    let (src_name, fs) = {
        let vm = state.volume_manager.lock().await;
        let name = match vm.get_volume_handle(&src) {
            Some(h) => h.name().await,
            None => return ApiError::not_found(format!("volume {} not found", src.0)),
        };
        (name, vm.fs_info(&src).cloned())
    };
    let name = req.name.clone().unwrap_or_else(|| format!("{src_name}.signed"));
    if state.volume_manager.lock().await.find_volume(&name).await.is_some() {
        return ApiError::conflict(format!("a volume named {name} is already here"));
    }
    let new = match state.volume_manager.lock().await.create_snapshot(src, &name).await {
        Ok(v) => v,
        Err(e) => return ApiError::internal(format!("clone of the pallet: {e}")),
    };
    let undo = |why: Response| {
        let state = state.clone();
        async move {
            let _ = state.volume_manager.lock().await.delete_volume(new).await;
            why
        }
    };
    let Some(dev) = state.volume_manager.lock().await.get_volume(&new) else {
        return undo(ApiError::internal("the clone vanished")).await;
    };
    if let Err(e) = dev.write(0, &header).await {
        return undo(ApiError::internal(format!("writing the signed superblock: {e}"))).await;
    }
    if let Err(e) = dev.flush().await {
        return undo(ApiError::internal(format!("flushing the signed superblock: {e}"))).await;
    }
    drop(dev);
    if let Err(e) = crate::volume::VolumeManager::seal_volume_detached(&state.volume_manager, new, fs).await {
        return undo(ApiError::internal(format!("sealing the signed pallet: {e}"))).await;
    }
    let sb = stormblock_pallet_format::Superblock::parse(&header).expect("signed above");
    let mut body = crate::pallet::sign::report(&sb);
    body["volume"] = serde_json::json!(new.0);
    body["name"] = serde_json::json!(name);
    body["source"] = serde_json::json!(src.0);
    (axum::http::StatusCode::CREATED, Json(body)).into_response()
}

/// `DELETE /api/v1/volumes/{id}/seal` — reopen for writes.
#[derive(Debug, Deserialize)]
pub struct AccessRequest {
    /// `rw` or `ro` (`read-write`/`read-only` also accepted).
    pub access: String,
}

/// `PUT /api/v1/volumes/{id}/access` — take the volume out of service for
/// writes, or put it back.
///
/// The lifecycle lever sealing is not. A sealed volume is the master copy
/// clones are taken from and is read-only for that reason; this is a setting
/// on an ordinary clone, it moves both ways, and it survives a restart. The
/// response reports both, because "sealed" wins over "rw" and an operator
/// who sets `rw` on a sealed volume should see that it is still not writable
/// rather than be told the setting took.
async fn set_access(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    Json(req): Json<AccessRequest>,
) -> Response {
    let Some(access) = crate::volume::Access::parse(&req.access) else {
        return ApiError::bad_request(format!(
            "invalid access '{}' (use rw or ro)", req.access
        ));
    };
    let vol_id = match resolve_volume(&state, &id).await {
        Ok(v) => v,
        Err(r) => return r,
    };
    let mut vm = state.volume_manager.lock().await;
    match vm.set_access(vol_id, access).await {
        Ok(()) => Json(serde_json::json!({
            "id": vol_id.0,
            "access": access.to_string(),
            "sealed": vm.is_sealed(&vol_id),
            "writable": vm.writable(&vol_id),
        }))
        .into_response(),
        Err(crate::volume::VolumeError::VolumeNotFound(_)) => {
            ApiError::not_found(format!("volume {vol_id} not found"))
        }
        Err(e) => ApiError::internal(e.to_string()),
    }
}

/// `GET /api/v1/volumes/{id}/access` — the setting and whether writes land.
async fn get_access(State(state): State<Arc<AppState>>, Path(id): Path<String>) -> Response {
    if state.volume_read_table.wait_ready().await.is_none() { return ApiError::internal("volume read table has not been published") }
    let row = match published_row(&state, &id) { Ok(row) => row, Err(r) => return r };
    Json(serde_json::json!({
        "id": row["id"], "access": row["access"],
        "sealed": row["sealed"], "writable": row["writable"],
    })).into_response()
}

async fn unseal_volume(State(state): State<Arc<AppState>>, Path(id): Path<String>) -> Response {
    // A UUID, or a name (#112).
    let uuid = match volume_key(&state, &id).await {
        Ok(v) => v.0,
        Err(r) => return r,
    };
    match crate::volume::VolumeManager::unseal_volume_detached(&state.volume_manager, VolumeId(uuid)).await {
        Ok(()) => {
            // Its bytes may change now: what was said of them goes (#816).
            state.provenance.lock().unwrap_or_else(|e| e.into_inner()).forget(&uuid);
            Json(serde_json::json!({ "id": uuid, "sealed": false })).into_response()
        }
        Err(crate::volume::VolumeError::VolumeNotFound(_)) => ApiError::not_found(format!("volume {uuid} not found")),
        Err(e) => ApiError::internal(e.to_string()),
    }
}

#[derive(Debug, Deserialize)]
pub struct CloneRequest {
    pub name: String,
    #[serde(default)]
    pub size: Option<String>,
    #[serde(default)]
    pub label: Option<String>,
    /// fsck the clone before handing it out (default true).
    #[serde(default = "default_true")]
    pub verify: bool,
    /// Put the clone in `system` or `data` slabs instead of the source's.
    ///
    /// A copy-on-write clone shares its source's slots, so by default the
    /// clone is in the source's half of the node's storage whatever it is
    /// named — cloning a system golden into something called `…-data` gives a
    /// volume an install replaces. Naming the other role here crosses the
    /// boundary properly, as a real copy that shares nothing (#88).
    #[serde(default)]
    pub role: Option<String>,
    /// What the clone belongs to (#115).
    ///
    /// Not inherited from the source, deliberately: a clone of a golden
    /// belongs to whoever asked for it, and inheriting would make every
    /// container root claim to belong to the image it came from.
    #[serde(default)]
    pub owner: Option<crate::volume::metadata::Owner>,
    /// The clone's namespace (#408). Absent: its source's.
    #[serde(default)]
    pub namespace: Option<String>,
    /// The tier the clone's own writes go to (#672), e.g. `fast`. Absent:
    /// its source's.
    #[serde(default)]
    pub tier: Option<String>,
}

fn default_true() -> bool {
    true
}

/// `POST /api/v1/volumes/{id}/clone` — the one answer to "clone this": a
/// snapshot of a sealed volume, stamped with its own filesystem UUID and
/// checked when the source carries a filesystem, lineage recorded (#76).
async fn clone_volume(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    Json(req): Json<CloneRequest>,
) -> Response {
    // By name as well as by id.
    //
    // A golden is *named* by whatever references it — a VM spec says
    // `dataVolume: { name: fedora-43-x86_64 }`, an image pull writes that
    // name, and nobody carries the uuid around. The volume manager has always
    // resolved either; this door did not, so cloning a golden by the only
    // handle its consumers have came back as "invalid UUID".
    if let Err(r) = crate::mgmt::namespaces::asked(req.namespace.as_deref()) {
        return r;
    }
    let uuid = match resolve_volume(&state, &id).await {
        Ok(u) => u.0,
        Err(r) => return r,
    };
    if let Some(r) = refuse_secret(&state, VolumeId(uuid), "clone").await {
        return r;
    }
    if super::usage::ownerless_refused(state.config.owners.require_on_clone, req.owner.as_ref()) {
        return ApiError::unprocessable(super::usage::OWNERLESS);
    }
    let size = match super::fstemplates::resolve_size(&req.size, None) {
        Ok(s) => s,
        Err(e) => return ApiError::bad_request(e),
    };
    let role = match req.role.as_deref() {
        Some(r) => match crate::drive::slab::SlabRole::parse(r) {
            Some(r) => Some(r),
            None => {
                return ApiError::bad_request(format!("invalid role '{r}' (use system or data)"))
            }
        },
        None => None,
    };
    let tier = match req.tier.as_deref() {
        None => None,
        Some(t) => match super::slabs::parse_tier(t) {
            Some(t) => Some(t),
            None => return ApiError::bad_request(format!("tier {t}: {}", crate::placement::topology::StorageTier::NAMES)),
        },
    };
    let mut spec = crate::fs::template::CloneSpec::new(&req.name);
    spec.size_bytes = size;
    spec.label = req.label;
    spec.verify = req.verify;
    spec.role = role;
    spec.tier = tier;
    match crate::fs::template::clone_volume(&state.volume_manager, VolumeId(uuid), &spec).await {
        Ok(c) => {
            if let Some(r) = crate::mgmt::capacity::admit_or_undo(&state, c.volume_id).await {
                return r;
            }
            crate::lockwatch::step("admit");
            if let Some(r) = crate::mgmt::namespaces::settle_new_volume(&state, c.volume_id, req.namespace.as_deref()).await {
                return r;
            }
            crate::lockwatch::step("namespace");
            let mut vm = state.volume_manager.lock().await;
            // Before the clone is described, so it is never briefly an orphan.
            if req.owner.is_some() {
                let _ = vm.set_owner(c.volume_id, req.owner.clone()).await;
            }
            let d = describe(&vm, &c.volume_id, None).await;
            let allocated = match vm.get_volume_handle(&c.volume_id) {
                Some(h) => h.allocated().await,
                None => 0,
            };
            let resp = VolumeResponse {
                placement: None,
                usage: Default::default(),
                id: c.volume_id.0,
                name: req.name,
                virtual_size_bytes: c.size_bytes,
                virtual_size_human: human_size(c.size_bytes),
                allocated_bytes: allocated,
                allocated_human: human_size(allocated),
                shared_bytes: d.shared_bytes,
                shared_human: human_size(d.shared_bytes),
                array_id: None,
                fs_uuid: c.fs_uuid.or(d.fs_uuid),
                redundancy: d.redundancy,
            layout: d.layout,
                health: d.health,
                physical_bytes: d.physical_bytes,
                parent: d.parent,
                sealed: d.sealed,
                lba: d.lba,
                extent_size: d.extent_size,
                access: d.access.clone(),
                writable: d.writable,
                role: d.role.clone(),
                fs: d.fs,
                owner: d.owner.clone(),
            origin: d.origin,
            secret: d.secret,
            namespace: d.namespace.clone(),
            rollback: d.rollback.clone(),
            seal: d.seal.map(|s| s.json()),
            sealed_by: None,
            provenance: None,
            };
            (axum::http::StatusCode::CREATED, Json(resp)).into_response()
        }
        Err(e) => super::fstemplates::err(e),
    }
}

#[derive(Debug, Deserialize, Default)]
pub struct AttachRequest {
    /// `rw` (the default) or `ro`.
    ///
    /// A read-write attach of a golden is refused, and that is the whole
    /// rule: **you write to a clone, never to the master copy.** A sealed
    /// volume is what clones are taken from, so the answer to "I need to
    /// write to it" is always a clone of it, never a way in. Refusing here
    /// rather than at the first write means the caller is told *before* a
    /// guest boots onto storage that will not take its writes.
    ///
    /// `ro` is an assertion about intent, not a transport-level lock: the
    /// engine's own gate is what actually refuses the write, and it answers
    /// "write protected" when it does.
    #[serde(default)]
    pub mode: Option<String>,
    /// The node attaching. Defaults to this node, which is the only one a
    /// local ublk device can be offered to.
    #[serde(default)]
    pub node: Option<String>,
    /// `ublk` (local device; only when this node is the one attaching and
    /// ublk is enabled), `nvme-tcp`, or absent for the engine's choice —
    /// ublk when it can, nvme-tcp otherwise.
    #[serde(default)]
    pub transport: Option<String>,
    /// The host NQN that will connect over NVMe/TCP. The volume is served
    /// from that host's own subsystem and no other host sees it (#210);
    /// required when the node's shared subsystem admits no host.
    #[serde(default)]
    pub host_nqn: Option<String>,
    /// Give that host a DH-HMAC-CHAP secret (returned as `dhchap_secret`).
    #[serde(default)]
    pub dhchap: bool,
    /// Give that host a TLS PSK (returned as `tls_psk`), and refuse it in the
    /// clear from now on (#822).
    #[serde(default)]
    pub tls: bool,
    /// Who holds this attach (a build job's id), with `host_nqn` (#276): one
    /// volume attached to one host by several holders is one namespace, kept
    /// until the last of them detaches (`DELETE …/attach?host_nqn=&holder=`).
    #[serde(default)]
    pub holder: Option<String>,
}

/// `POST /api/v1/volumes/{id}/attach` — a block device for any engine
/// volume (#78). Attach is a property of the volume, like seal, clone and
/// lineage; it does not require the volume to have come through `/v1`.
///
/// Returns the same `AttachInfo` `/v1` returns: `ublk` with a `device_hint`
/// for the local fast path, or `nvme_tcp` with the shared subsystem's NQN,
/// address and this volume's NSID. Idempotent: attaching twice returns the
/// same device or namespace.
///
/// What `/v1` has and this does not — epochs, fencing, the read-write
/// master gate and the dual-attach window — is the CSI contract, and a
/// caller that wants those uses `/v1`. This is the local-node door.
pub(crate) async fn attach_volume(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    body: Option<Json<AttachRequest>>,
) -> Response {
    let req = body.map(|b| b.0).unwrap_or_default();
    let mode = match req.mode.as_deref() {
        None => crate::volume::Access::ReadWrite,
        Some(m) => match crate::volume::Access::parse(m) {
            Some(a) => a,
            None => return ApiError::bad_request(format!("invalid mode '{m}' (use rw or ro)")),
        },
    };
    // A UUID, or a name (#112).
    let uuid = match volume_key(&state, &id).await {
        Ok(v) => v.0,
        Err(r) if r.status() == axum::http::StatusCode::NOT_FOUND && crate::mgmt::peers::configured(&state) => {
            return attach_from_peer(&state, &id, mode != crate::volume::Access::ReadWrite, r).await;
        }
        Err(r) => return r,
    };
    let vol_id = VolumeId(uuid);
    // The manager's guard ends with this statement: in a `match` scrutinee it
    // would live through the arms, and a peer's attach takes the /v1 state
    // under it, against the lock order (#571, #585).
    let found = state.volume_manager.lock().await.get_volume(&vol_id);
    let device = match found {
        Some(d) => d,
        None if crate::mgmt::peers::configured(&state) => {
            let r = ApiError::not_found(format!("volume {uuid} not found"));
            return attach_from_peer(&state, &id, mode != crate::volume::Access::ReadWrite, r).await;
        }
        None => return ApiError::not_found(format!("volume {uuid} not found")),
    };

    // Writes go to a clone. A golden is the master copy and takes none, and
    // an attach is the last point where saying so is cheap.
    if mode == crate::volume::Access::ReadWrite {
        let vm = state.volume_manager.lock().await;
        if vm.is_sealed(&vol_id) {
            return ApiError::conflict(format!(
                "volume {uuid} is sealed: a golden takes no writes. Clone it \
                 (POST /api/v1/volumes/{uuid}/clone) and attach the clone, or attach it \
                 with mode=ro"
            ));
        }
        if !vm.writable(&vol_id) {
            return ApiError::conflict(format!(
                "volume {uuid} is read-only: set its access to rw \
                 (PUT /api/v1/volumes/{uuid}/access) or attach it with mode=ro"
            ));
        }
    }
    let local_node = state.v1.lock().await.local_node.clone();
    let node = req.node.clone().unwrap_or_else(|| local_node.clone());
    use crate::mgmt::ublk_export::WantTransport;
    let want = match WantTransport::parse(req.transport.as_deref()) {
        Ok(w) => w,
        Err(e) => return ApiError::bad_request(e),
    };
    let key = uuid.to_string();

    // A secret volume (#74): a local ublk device, one consumer at a time.
    if state.volume_manager.lock().await.is_secret(&vol_id) {
        if node != local_node || matches!(want, WantTransport::NvmeTcp | WantTransport::VhostUserBlk) {
            return ApiError::conflict(format!(
                "volume {uuid} is secret: it is attached as a local ublk device only, never over the network or to a VMM (#74)"
            ));
        }
        if let Some(dev) = {
            let u = state.ublk_exports.lock().await;
            u.is_exported(&key).then(|| u.device_path(&key).unwrap_or_else(|| "a boot device".into()))
        } {
            return ApiError::conflict(format!(
                "volume {uuid} is secret and already attached ({dev}): it has one consumer at a time (#74)"
            ));
        }
        return match crate::mgmt::ublk_export::attach_local(&state, &key, uuid, device.clone()).await {
            Err(crate::mgmt::ublk_export::LocalAttachError::Deleted(gone)) => ApiError::not_found(gone),
            Ok(path) => Json(super::v1::AttachInfo::Ublk { device_hint: path }).into_response(),
            Err(crate::mgmt::ublk_export::LocalAttachError::NoDevice(why)) => ApiError::conflict(format!(
                "volume {uuid} is secret: it is attached as a local ublk device only, and none was made: {why}"
            )),
        };
    }

    // A VMM on this node (#82): the guest's virtqueues handed to the engine
    // over a socket. Asked for by name only; read-only at the device when
    // the attach is.
    if want == WantTransport::VhostUserBlk {
        if node != local_node {
            return ApiError::conflict(format!(
                "vhost-user-blk is a socket on this node: this node is {local_node:?}, the attach is for {node:?}"
            ));
        }
        #[cfg(target_os = "linux")]
        {
            let ro = mode != crate::volume::Access::ReadWrite;
            return match state.vhost_exports.lock().await.attach(uuid, device.clone(), ro) {
                Ok(info) => Json(serde_json::json!({
                    "transport": "vhost_user_blk",
                    "socket": info.socket,
                    "read_only": info.read_only,
                    "connected": info.connected,
                }))
                .into_response(),
                Err(e) => ApiError::conflict(e),
            };
        }
        #[cfg(not(target_os = "linux"))]
        return ApiError::conflict("vhost-user-blk is served on Linux only");
    }

    // Local fast path, on the same terms as /v1: enabled, this node, and
    // backed here — which every engine volume is.
    if want != WantTransport::NvmeTcp
        && crate::mgmt::ublk_export::should_offer_ublk(
            state.config.management.ublk_transport,
            &node,
            &local_node,
            true,
        )
    {
        let why = match crate::mgmt::ublk_export::attach_local(&state, &key, uuid, device.clone()).await {
            Err(crate::mgmt::ublk_export::LocalAttachError::Deleted(gone)) => return ApiError::not_found(gone),
            Ok(path) => return Json(super::v1::AttachInfo::Ublk { device_hint: path }).into_response(),
            Err(crate::mgmt::ublk_export::LocalAttachError::NoDevice(why)) => why,
        };
        if want == WantTransport::Ublk {
            #[cfg(target_os = "linux")]
            if let Err(why) = crate::mgmt::ublk_export::room_for_one(&*device) {
                return ApiError::conflict(format!("ublk device not made: {why}"));
            }
            // The reason, not "not available" for a device that did not
            // come up on a node serving a hundred others (#554).
            return ApiError::conflict(format!("ublk was asked for and no device was made: {why}"));
        }
    } else if want == WantTransport::Ublk {
        return ApiError::conflict(format!(
            "ublk is a local device: this node is {local_node:?}, the attach is for {node:?}, \
             or ublk_transport is off"
        ));
    }

    {
        let ro = mode != crate::volume::Access::ReadWrite;
        match super::v1::nvme_attach(&state, &key, uuid, req.host_nqn.as_deref(), crate::mgmt::nvme_creds::Want { dhchap: req.dhchap, tls: req.tls }, ro, req.holder.as_deref()).await {
            Ok(info) => Json(info).into_response(),
            Err(super::v1::NvmeAttachError::BadRequest(m)) => ApiError::bad_request(m),
            Err(super::v1::NvmeAttachError::Conflict(m)) => ApiError::conflict(m),
        }
    }
}

/// A volume this node does not hold, attached from the peer that does
/// (#328): the peer serves it over NVMe/TCP to this node, this engine
/// connects and serves it as a ublk device, and the answer is the same
/// `ublk` + `device_hint` a local volume gets. `not_here` is the answer when
/// no peer holds it either.
async fn attach_from_peer(state: &Arc<AppState>, id: &str, read_only: bool, not_here: Response) -> Response {
    match crate::mgmt::peers::attach(state, id, read_only).await {
        Ok(Some(path)) => Json(super::v1::AttachInfo::Ublk { device_hint: path }).into_response(),
        Ok(None) => not_here,
        Err(e) => peer_error(e),
    }
}

fn peer_error(e: crate::mgmt::peers::PeerError) -> Response {
    match e.status {
        400 => ApiError::bad_request(e.message),
        409 => ApiError::conflict(e.message),
        500 => ApiError::internal(e.message),
        _ => (
            axum::http::StatusCode::BAD_GATEWAY,
            Json(serde_json::json!({ "error": e.message })),
        )
            .into_response(),
    }
}

/// `GET /api/v1/volumes/{id}/attach` — how the volume is being served
/// right now, if it is.
pub(crate) async fn get_attach(State(state): State<Arc<AppState>>, Path(id): Path<String>) -> Response {
    // A peer's volume attached here (#328).
    if let Ok(u) = id.parse::<Uuid>() {
        if let Some(a) = state.peer_attaches.lock().await.get(&u).cloned() {
            return Json(serde_json::json!({
                "id": u, "attached": true,
                "info": super::v1::AttachInfo::Ublk { device_hint: a.device_hint },
                "peer": a.peer, "uri": a.uri, "host_nqn": a.host_nqn,
            }))
            .into_response();
        }
    }
    if state.volume_read_table.wait_ready().await.is_none() { return ApiError::internal("volume read table has not been published") }
    let row = match published_row(&state, &id) { Ok(row) => row, Err(r) => return r };
    let uuid = Uuid::parse_str(row["id"].as_str().expect("published volume id"))
        .expect("published volume UUID");
    let key = uuid.to_string();
    #[cfg(target_os = "linux")]
    if let Some(v) = state.vhost_exports.lock().await.info(uuid) {
        return Json(serde_json::json!({ "id": uuid, "attached": true, "info": {
            "transport": "vhost_user_blk", "socket": v.socket, "read_only": v.read_only,
            "connected": v.connected, "requests": v.requests,
        } }))
        .into_response();
    }
    if let Some(path) = state.ublk_exports.lock().await.device_path(&key) {
        return Json(serde_json::json!({ "id": uuid, "attached": true, "info": super::v1::AttachInfo::Ublk { device_hint: path } })).into_response();
    }
    let nsid = state.v1.lock().await.nvme_nsids.get(&key).copied();
    // And every host it is served to from a host's own subsystem (#210).
    let hosts: Vec<serde_json::Value> = {
        let creds = state.nvme_creds.live();
        let h = state.nvme_hosts.lock().await;
        h.subsystems
            .values()
            .filter_map(|s| {
                s.namespaces.iter().find(|n| n.volume == uuid).map(|n| {
                    serde_json::json!({
                        "nqn": s.nqn,
                        "nsid": n.nsid,
                        "read_only": n.read_only,
                        "hosts": s.hosts.iter().map(|e| serde_json::json!({
                            "host_nqn": e.nqn,
                            "dhchap": creds.get(&e.nqn).is_some_and(|c| c.dhchap.is_some()),
                            "tls": creds.get(&e.nqn).is_some_and(|c| c.tls.is_some()),
                        })).collect::<Vec<_>>(),
                        "boothost": s.boothost,
                    })
                })
            })
            .collect()
    };
    match nsid {
        Some(n) => Json(serde_json::json!({ "id": uuid, "attached": true, "info": super::v1::attach_info_for(&state, Some(n)), "hosts": hosts })).into_response(),
        None if !hosts.is_empty() => Json(serde_json::json!({ "id": uuid, "attached": true, "hosts": hosts })).into_response(),
        None => Json(serde_json::json!({ "id": uuid, "attached": false })).into_response(),
    }
}

#[derive(Debug, Deserialize, Default)]
pub struct DetachQuery {
    /// Stop serving it to this host only; absent = to every host.
    #[serde(default)]
    pub host_nqn: Option<String>,
    /// With `host_nqn`: release this holder only (what the attach named,
    /// #276); the namespace stays while another holder has it.
    #[serde(default)]
    pub holder: Option<String>,
}

/// `DELETE /api/v1/volumes/{id}/attach` — stop serving it: the ublk device
/// goes, the NVMe namespace is withdrawn. Idempotent.
pub(crate) async fn detach_volume(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    Query(q): Query<DetachQuery>,
) -> Response {
    // A UUID, or a name (#112).
    let uuid = match volume_key(&state, &id).await {
        Ok(v) => v.0,
        Err(r) => return r,
    };
    let key = uuid.to_string();
    // Never stop a device under a mounted filesystem: the device is
    // recoverable, so its I/O would wait for ever rather than fail, and the
    // node's every `sync` with it (see `ublk_export::mounted_at`). The caller
    // unmounts first; this says where.
    let ublk_dev = state.ublk_exports.lock().await.device_path(&key);
    if let Some(dev) = ublk_dev {
        // Asked of the kernel (#502, #866), not of the kept mount table.
        let probe = dev.clone();
        match tokio::task::spawn_blocking(move || crate::mgmt::ublk_export::in_use(&probe)).await {
            Ok(None) => {}
            Ok(Some(why)) => {
                return ApiError::conflict(format!("cannot detach volume {uuid}: {dev} {why} — unmount it first"));
            }
            Err(e) => return ApiError::internal(format!("cannot tell whether {dev} is mounted: {e}")),
        }
    }
    // A peer's volume attached here (#328): the device goes, the peer's
    // namespace is let go of.
    if let Some(a) = crate::mgmt::peers::detach(&state, uuid).await {
        return Json(serde_json::json!({ "id": uuid, "attached": false, "peer": a.peer })).into_response();
    }
    if let Some(host) = q.host_nqn.as_deref() {
        // One host's view goes; the volume stays served to anyone else.
        let gone = crate::mgmt::nvme_hosts::detach(
            &state,
            uuid,
            Some(host),
            crate::mgmt::nvme_hosts::Release::Holder(q.holder.as_deref()),
        )
        .await;
        return Json(serde_json::json!({
            "id": uuid,
            "host_nqn": host,
            "holder": q.holder,
            "attached": false,
            // Whether the namespace itself went: another holder may still
            // have it (#276).
            "namespace_removed": gone > 0,
        }))
        .into_response();
    }
    // Answered once the device is gone (#502): a delete right after it then
    // finds the volume unheld, not a device still serving it.
    let stopping = state.ublk_exports.lock().await.remove(&key);
    let left = stopping.settle(crate::mgmt::ublk_export::DETACH_WAIT).await;
    if !left.is_empty() {
        tracing::warn!(volume = %uuid, "detach: {} still stopping; the volume stays held until it is gone", left.join(", "));
    }
    // A vhost-user-blk socket goes with its VMM's connection (#82).
    #[cfg(target_os = "linux")]
    {
        let gone = state.vhost_exports.lock().await.detach(uuid);
        crate::mgmt::vhost_export::stop(gone.into_iter().collect()).await;
    }
    {
        super::v1::release_nvme_namespace(&state, &key).await;
        crate::mgmt::nvme_hosts::detach(&state, uuid, None, crate::mgmt::nvme_hosts::Release::All).await;
    }
    Json(serde_json::json!({ "id": uuid, "attached": false })).into_response()
}

/// `POST /api/v1/volumes/import {name, file|url|blob|volume, byte_len?, format?, redundancy?, size?, seal?, role?, verify?}`
/// — `blob` is `sha256:<hex>` in the engine's blob store, read in place (#733);
/// — `volume` is a sealed volume (id or name), its first `byte_len` bytes
/// (all of it when absent), read in place and held until the import ends (#737);
/// — `role` (`system`|`data`) is the half the golden lands in (#93); a held
/// VM image or any media a node keeps says `data`, which no install lays
/// again (#349).
/// — a cloud image, a VM export (qcow2, vmdk, ova) or an ISO becomes a
/// sealed golden. Async: 202 with the job, poll `GET …/import/{id}`.
/// `POST /api/v1/volumes/{id}/cidata` — make this volume a cloud-init seed.
///
/// **The medium is the contract.** NoCloud looks for a filesystem *labelled*
/// `cidata` (or `CIDATA`) holding `meta-data`, `user-data` and optionally
/// `network-config`, and in practice it has to be **vfat or ISO 9660** — an
/// ext4 volume with the same label and the same files is not picked up, which
/// presents inside the guest as `Did not find any data source, searched
/// classes: ()` with a disk sitting right there. That cost a VM boot to find,
/// so the door that makes a seed makes the right kind of one.
///
/// vfat rather than ISO 9660 because this engine already writes FAT with real
/// long-name entries — `meta-data` does not fit 8.3 — and because a seed is
/// per VM and writable, which an ISO is not.
///
/// The same door writes other config drives (#326, stormvm#63): openSUSE's
/// combustion reads `combustion/script` on a filesystem labelled
/// `combustion` or `ignition`. Paths keep their directories (a flat seed is
/// laid exactly as before), and `"keep_case": true` writes the label as
/// given instead of upper case.
async fn write_cidata(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    Json(req): Json<CidataRequest>,
) -> Response {
    let vol = match resolve_volume(&state, &id).await {
        Ok(v) => v,
        Err(r) => return r,
    };
    let files: Vec<(String, Vec<u8>)> = match req
        .files
        .into_iter()
        .map(|f| f.resolve().and_then(|s| seed_path(&s.path).map(|p| (p, s.contents))))
        .collect::<Result<Vec<_>, _>>()
    {
        Ok(f) => f,
        Err(e) => return ApiError::bad_request(e),
    };
    if files.is_empty() {
        return ApiError::bad_request("a seed with no files is not a seed");
    }
    // Upper case by default: both spellings are accepted by cloud-init, and
    // FAT stores a label upper case by convention — writing it that way means
    // what `blkid` reports is what was asked for. `keep_case` writes it as
    // given, for a reader that looks it up by exact name (combustion's and
    // ignition's `/dev/disk/by-label/combustion`, #326).
    let label = req.label.unwrap_or_else(|| "CIDATA".to_string());
    let label = if req.keep_case { label } else { label.to_uppercase() };
    if label.is_empty() || label.len() > 11 || !label.bytes().all(|b| b.is_ascii_graphic() || b == b' ') {
        return ApiError::bad_request(format!(
            "label {label:?}: a FAT label is 1 to 11 printable ASCII characters"
        ));
    }
    let dev = match writable_volume(&state, vol.0).await {
        Ok(d) => d,
        Err(r) => return r,
    };
    // A flat seed (cloud-init's three files) is laid as it always was; a
    // seed whose paths name directories (combustion's `combustion/script`)
    // is laid as a tree, its directories created (#326).
    let tree = files.iter().any(|(p, _)| p.contains('/'));
    let case = if req.keep_case {
        crate::image::fat::LabelCase::Keep
    } else {
        crate::image::fat::LabelCase::Upper
    };
    let wrote = if tree || req.keep_case {
        crate::image::fat::format_from_tree_labelled(dev, &files, &[], &label, case).await
    } else {
        crate::image::fat::format_from_files(dev, &files, &label).await
    };
    match wrote {
        Ok(()) => {
            let mut vm = state.volume_manager.lock().await;
            let fs = crate::volume::FsInfo::vfat(&label);
            let _ = vm.set_fs_info(vol, Some(fs)).await;
            Json(serde_json::json!({
                "volume_id": vol.0,
                "label": label,
                "type": "vfat",
                "written": files.iter().map(|(n, _)| n).collect::<Vec<_>>(),
            }))
            .into_response()
        }
        Err(e) => ApiError::bad_request(format!("writing the seed: {e}")),
    }
}

/// A seed file's path from the filesystem's root, without the leading `/`:
/// `/user-data` is `user-data`, `/combustion/script` is `combustion/script`.
/// Until #326 every path was cut to its last component, which put
/// combustion's script at the root where combustion never looks.
fn seed_path(path: &str) -> Result<String, String> {
    let parts: Vec<&str> = path.split('/').filter(|p| !p.is_empty()).collect();
    if parts.is_empty() {
        return Err(format!("'{path}' names no file"));
    }
    if parts.iter().any(|p| *p == "." || *p == "..") {
        return Err(format!("'{path}': '.' and '..' are not seed paths"));
    }
    Ok(parts.join("/"))
}

#[derive(Debug, serde::Deserialize)]
pub struct CidataRequest {
    pub files: Vec<super::fstemplates::SeedFileRequest>,
    /// `CIDATA` unless told otherwise.
    #[serde(default)]
    pub label: Option<String>,
    /// Write the label exactly as given rather than upper case (#326).
    #[serde(default)]
    pub keep_case: bool,
}

#[derive(Debug, Deserialize)]
struct AnaRequest {
    state: String,
}

/// The NVMe ANA state of a volume on this node, and where it is served.
async fn ana_view(state: &Arc<AppState>, id: Uuid) -> serde_json::Value {
    use crate::target::nvmeof::ana;
    let mut served = Vec::new();
    if let Some(t) = state.nvmeof_target.read().await.as_ref() {
        for sub in t.subsystems() {
            if let Some(nsid) = sub.nsid_of(id).await {
                served.push(serde_json::json!({ "nqn": sub.nqn(), "nsid": nsid }));
            }
        }
    }
    if let Some(s) = state.volume_subsystems.lock().await.get(&id) {
        served.push(serde_json::json!({ "nqn": s.nqn, "nsid": 1, "port": s.port }));
    }
    let st = ana::state_of(id);
    serde_json::json!({
        "id": id,
        "state": st.as_str(),
        "group": st.group(),
        "change_count": ana::change_count(),
        "served": served,
    })
}

/// `GET /api/v1/volumes/{id}/ana` — the volume's ANA state here (#83).
async fn get_ana(State(state): State<Arc<AppState>>, Path(id): Path<String>) -> Response {
    {
        let vid = match published_volume_id(&state, &id).await {
            Ok(v) => v,
            Err(r) => return r,
        };
        Json(ana_view(&state, vid.0).await).into_response()
    }
}

/// `PUT /api/v1/volumes/{id}/ana {state}` — how hosts should use this
/// node's path to the volume (#83): `optimized`, `non_optimized`,
/// `inaccessible`, `persistent_loss` or `change`. Every subsystem serving it
/// here reports the new state and tells its connected hosts (an ANA change
/// notice); I/O on a state that does not serve is refused with the path
/// status, so a multipath host moves to the other node. Kept across a
/// restart.
async fn set_ana(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    Json(req): Json<AnaRequest>,
) -> Response {
    {
        use crate::target::nvmeof::ana::AnaState;
        let Some(st) = AnaState::parse(req.state.trim()) else {
            return ApiError::bad_request(format!(
                "ANA state {:?}: one of optimized, non_optimized, inaccessible, persistent_loss, change",
                req.state
            ));
        };
        let vid = match resolve_volume(&state, &id).await {
            Ok(v) => v,
            Err(r) => return r,
        };
        if let Err(e) = crate::mgmt::ana::set(&state.config, vid.0, st) {
            return ApiError::internal(format!("ANA state for {} not kept, so not applied: {e}", vid.0));
        }
        Json(ana_view(&state, vid.0).await).into_response()
    }
}

/// A volume by id, by name, or by synonym — for the doors that take one in
/// a path.
///
/// The volume manager is asked first, so a synonym can never shadow a real
/// volume: a name means what it has always meant, and a synonym is only
/// consulted for names nothing else answers to.
/// The volumes called `name`, from a view (#112).
async fn volumes_named(vm: &impl VolumeView, name: &str, namespace: Option<&str>) -> Vec<VolumeId> {
    let mut out = Vec::new();
    for id in vm.volume_ids() {
        if namespace.is_some_and(|n| n != vm.namespace(&id)) {
            continue;
        }
        if let Some(h) = vm.get_volume_handle(&id) {
            if h.name().await == name {
                out.push(id);
            }
        }
    }
    out.sort_by_key(|v| v.0);
    out
}

/// What a `{id}` segment names (#112): a UUID as given; else the one
/// volume of that name; else a synonym. A name nothing answers to is a 404
/// (never a 400: "not there" is an ordinary answer), and a name two volumes
/// share is a 409 naming them, never one picked at random.
pub(crate) async fn volume_key(state: &Arc<AppState>, key: &str) -> Result<VolumeId, Response> {
    volume_key_in(state, key, request_namespace()).await
}

/// [`volume_key_in`] for a caller with no HTTP reply to give (a controller,
/// #743): the refusal as its status code and its words.
pub(crate) async fn volume_key_text(state: &Arc<AppState>, key: &str, ns: Option<String>) -> Result<VolumeId, (u16, String)> {
    match volume_key_in(state, key, ns).await {
        Ok(v) => Ok(v),
        Err(r) => {
            let code = r.status().as_u16();
            let body = axum::body::to_bytes(r.into_body(), 64 * 1024).await.unwrap_or_default();
            let words = serde_json::from_slice::<serde_json::Value>(&body)
                .ok()
                .and_then(|v| v["error"].as_str().or(v["message"].as_str()).map(str::to_string))
                .unwrap_or_else(|| String::from_utf8_lossy(&body).into_owned());
            Err((code, words))
        }
    }
}

/// [`volume_key`] with the namespace given, for a caller outside the
/// volumes router (the auth layer, finding 78ed70cc2493): the same volume
/// the handler will act on.
pub(crate) async fn volume_key_in(state: &Arc<AppState>, key: &str, ns: Option<String>) -> Result<VolumeId, Response> {
    if let Ok(u) = key.parse::<Uuid>() {
        return in_namespace(state, VolumeId(u), key, ns.as_deref()).await;
    }
    // The published catalog when it is current (#364), else the manager;
    // within `?namespace=` when the request names one (#408).
    let named = match state.volume_catalog.latest() {
        Some(c) if crate::volume::catalog::is_current(&c, &state.volume_presence) => volumes_named(&c, key, ns.as_deref()).await,
        _ => volumes_named(&*state.volume_manager.lock().await, key, ns.as_deref()).await,
    };
    match named.as_slice() {
        [one] => Ok(*one),
        [] => match super::synonyms::volume_for(state, key).await {
            Some(id) => in_namespace(state, id, key, ns.as_deref()).await,
            None => Err(ApiError::not_found(format!("no volume {key}"))),
        },
        many => Err(ApiError::conflict(format!(
            "{} volumes are called {key}: {}; name one by its id (or its namespace, ?namespace=)",
            many.len(),
            many.iter().map(|v| v.0.to_string()).collect::<Vec<_>>().join(", ")
        ))),
    }
}

/// `id`, unless `?namespace=` names another namespace than the volume's
/// (finding 3b2c8a529282): then there is no such volume in the namespace
/// asked, a 404, and the request is never served on the volume it was not
/// reviewed for. A volume that is not there is left to the caller.
async fn in_namespace(state: &Arc<AppState>, id: VolumeId, key: &str, ns: Option<&str>) -> Result<VolumeId, Response> {
    let Some(ns) = ns else { return Ok(id) };
    let Some(view) = crate::mgmt::namespaces::current_view(state).await else { return Ok(id) };
    if view.get_volume_handle(&id).is_some() && view.namespace(&id) != ns {
        return Err(ApiError::not_found(format!("no volume {key} in namespace {ns}")));
    }
    Ok(id)
}

/// [`volume_key`], and a 404 for a UUID no volume has.
pub(crate) async fn resolve_volume(state: &Arc<AppState>, key: &str) -> Result<VolumeId, Response> {
    let id = volume_key(state, key).await?;
    if state.volume_presence.contains(&id) {
        Ok(id)
    } else {
        Err(ApiError::not_found(format!("no volume {key}")))
    }
}

/// A sealed volume as the source of an import or an image build (#737), by
/// id or name, its first `byte_len` bytes, held by `what` until dropped: a
/// volume not there is 404, one not sealed or secret 409, a `byte_len` past
/// its end 400.
pub(crate) async fn volume_source(
    state: &Arc<AppState>,
    key: &str,
    byte_len: Option<u64>,
    what: &str,
) -> Result<crate::volume::source::VolumeSource, Response> {
    use crate::volume::source::{SourceError, VolumeSource};
    let id = volume_key(state, key).await?;
    VolumeSource::open_unlocked(&state.volume_manager, id, byte_len, what).await.map_err(|e| match e {
        SourceError::NotFound(m) => ApiError::not_found(m),
        SourceError::Conflict(m) => ApiError::conflict(m),
        SourceError::Invalid(m) => ApiError::bad_request(m),
        SourceError::Io(m) => ApiError::internal(m),
    })
}

async fn start_import(
    State(state): State<Arc<AppState>>,
    caller: Option<axum::Extension<crate::mgmt::auth::Caller>>,
    Json(mut spec): Json<crate::image::import::ImportSpec>,
) -> Response {
    // The volume it makes is the caller's (#422).
    spec.creator = Some(crate::mgmt::creators::who(caller.as_deref()));
    // A blob is looked up, and held, before the job (#733): one not held is
    // a 404 naming it, never a job that fails.
    if let Some(d) = &spec.blob {
        match crate::blobs::source::BlobSource::from_engine(&state, d).await {
            Ok(b) => spec.blob_source = Some(b),
            Err(e) => return super::blobs::err(e),
        }
    }
    // A sealed volume likewise (#737): missing 404, not sealed 409.
    if let Some(v) = &spec.volume {
        let what = format!("an import (golden {})", spec.name);
        match volume_source(&state, v, spec.byte_len, &what).await {
            Ok(src) => spec.volume_source = Some(src),
            Err(r) => return r,
        }
    }
    let started = state.imports.write().await.start(state.clone(), spec);
    match started {
        Ok(status) => {
            let s = status.read().await.clone();
            (axum::http::StatusCode::ACCEPTED, Json(s)).into_response()
        }
        Err(e) => ApiError::bad_request(e),
    }
}

async fn list_imports(State(state): State<Arc<AppState>>) -> Response {
    let items = state.imports.read().await.all().await;
    let count = items.len();
    Json(serde_json::json!({ "items": items, "count": count })).into_response()
}

async fn get_import(State(state): State<Arc<AppState>>, Path(id): Path<String>) -> Response {
    let uuid = match id.parse::<Uuid>() {
        Ok(u) => u,
        Err(_) => return ApiError::bad_request(format!("invalid UUID: {id}")),
    };
    match state.imports.read().await.status(&uuid).await {
        Some(s) => Json(s).into_response(),
        None => ApiError::not_found(format!("import {uuid} not found")),
    }
}

/// `GET /api/v1/volumes/{id}/lineage` — the volume, its parent, and so on up;
/// and the volumes cloned directly from it.
async fn volume_lineage(State(state): State<Arc<AppState>>, Path(id): Path<String>) -> Response {
    if state.volume_read_table.wait_ready().await.is_none() { return ApiError::internal("volume read table has not been published") }
    let row = match published_row(&state, &id) { Ok(row) => row, Err(r) => return r };
    let Some(table) = state.volume_read_table.latest() else { return ApiError::internal("volume read table has not been published") };
    let uuid = row["id"].as_str().expect("published volume id");
    let mut ancestors = Vec::new();
    let mut current = Some(uuid.to_string());
    while let Some(key) = current {
        if ancestors.len() > 1024 || ancestors.iter().any(|a: &serde_json::Value| a["id"].as_str() == Some(key.as_str())) { break; }
        let found = table.rows.iter().find(|r| r["id"].as_str() == Some(key.as_str()));
        ancestors.push(serde_json::json!({
            "id": key, "name": found.map(|r| &r["name"]), "present": found.is_some(),
            "sealed": found.is_some_and(|r| r["sealed"].as_bool() == Some(true)),
        }));
        current = found.and_then(|r| r["parent"].as_str().map(str::to_string));
    }
    let mut children: Vec<serde_json::Value> = table.rows.iter().filter(|r| r["parent"].as_str() == Some(uuid))
        .map(|r| serde_json::json!({ "id": r["id"] })).collect();
    children.sort_by(|a, b| a["id"].as_str().cmp(&b["id"].as_str()));
    Json(serde_json::json!({ "id": uuid, "lineage": ancestors, "children": children })).into_response()
}

/// `POST /api/v1/volumes/{id}/restripe {"redundancy": "raid5:4+1"}` — change
/// the policy to or from parity by rebuilding the placement. Offline: refused
/// while the volume is exported or attached.
async fn restripe_volume(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    Json(req): Json<RedundancyRequest>,
) -> Response {
    // A UUID, or a name (#112).
    let uuid = match volume_key(&state, &id).await {
        Ok(v) => v.0,
        Err(r) => return r,
    };
    let policy = match crate::volume::RedundancyPolicy::parse(&req.redundancy) {
        Ok(p) => p,
        Err(e) => return ApiError::bad_request(format!("redundancy: {e}")),
    };
    let exported = state.exports.read().await.iter().any(|e| e.volume_id == uuid)
        || state.ublk_exports.lock().await.is_exported(&uuid.to_string());
    if exported {
        return ApiError::conflict(format!(
            "volume {uuid} is exported; a restripe rebuilds its placement offline — detach it first"
        ));
    }
    // No manager lock across the copy (#364): the volume's own lock and its
    // operation claim keep it to one restripe at a time.
    match crate::volume::VolumeManager::restripe_unlocked(&state.volume_manager, VolumeId(uuid), policy).await {
        Ok(report) => {
            let handle = { state.volume_manager.lock().await.get_volume_handle(&VolumeId(uuid)) };
            let health = match handle { Some(h) => Some(h.health().await), None => None };
            Json(serde_json::json!({ "id": uuid, "report": report, "health": health })).into_response()
        }
        Err(crate::volume::VolumeError::VolumeNotFound(_)) => ApiError::not_found(format!("volume {uuid} not found")),
        Err(e @ crate::volume::VolumeError::InsufficientDomains { .. }) => ApiError::conflict(e.to_string()),
        Err(e @ crate::volume::VolumeError::Busy(_)) => ApiError::conflict(e.to_string()),
        Err(e @ crate::volume::VolumeError::ErasureCodingOff(_)) => ApiError::conflict(e.to_string()),
        Err(e) => ApiError::internal(e.to_string()),
    }
}

/// `POST /api/v1/volumes/{id}/resync[?verify=true]` — rebuild missing legs,
/// apply a changed policy, clear the failed set.
async fn resync_volume(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    axum::extract::Query(q): axum::extract::Query<ResyncQuery>,
) -> Response {
    // A UUID, or a name (#112).
    let uuid = match volume_key(&state, &id).await {
        Ok(v) => v.0,
        Err(r) => return r,
    };
    // Two resyncs of one volume would each rebuild the same legs.
    if state.rebuilds.holds(&VolumeId(uuid)) {
        return ApiError::conflict(format!(
            "volume {uuid} is being rebuilt (see /api/v1/rebuilds); it is resynced when that finishes"
        ));
    }
    // No manager lock across the rebuild (#364).
    match crate::volume::VolumeManager::resync_volume_unlocked(&state.volume_manager, VolumeId(uuid), q.verify).await {
        Ok(report) => {
            let handle = { state.volume_manager.lock().await.get_volume_handle(&VolumeId(uuid)) };
            let health = match handle { Some(h) => Some(h.health().await), None => None };
            Json(serde_json::json!({ "id": uuid, "report": report, "health": health })).into_response()
        }
        Err(crate::volume::VolumeError::VolumeNotFound(_)) => ApiError::not_found(format!("volume {uuid} not found")),
        Err(e @ crate::volume::VolumeError::Busy(_)) => ApiError::conflict(e.to_string()),
        Err(e) => ApiError::internal(e.to_string()),
    }
}

async fn delete_volume(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    axum::extract::Query(q): axum::extract::Query<DeleteQuery>,
) -> Response {
    metrics::counter!("stormblock_api_requests_total", "endpoint" => "volumes", "method" => "delete").increment(1);
    // A UUID, or a name (#112).
    let uuid = match volume_key(&state, &id).await {
        Ok(v) => v.0,
        Err(r) => return r,
    };

    let vol_id = VolumeId(uuid);
    let erase = match q.erase.as_deref().map(str::parse::<crate::drive::erase::EraseLevel>) {
        None => None,
        Some(Ok(l)) => Some(l),
        Some(Err(e)) => return ApiError::bad_request(e),
    };
    let scrub = match scrub_level(q.scrub.as_deref()) {
        Ok(l) => l,
        Err(e) => return ApiError::bad_request(e),
    };
    // Both asked: the more thorough.
    let erase = erase.max(scrub);

    // A synonym pointing here is a reference held by something that knows
    // this volume only by name. Deleting under it leaves a name that
    // resolves to nothing, and the consumer finds out at its next start —
    // which is a failed boot, and the worst place to learn it. Re-point the
    // name, or say `force=true` and take the dangling synonym knowingly.
    if !q.force {
        let named: Vec<String> = state
            .synonyms
            .read()
            .await
            .pointing_at(&vol_id)
            .iter()
            .map(|s| crate::volume::synonym::key(&s.namespace, &s.name))
            .collect();
        if !named.is_empty() {
            return ApiError::conflict(format!(
                "cannot delete volume {uuid}: the synonym(s) {} point at it — re-point them                  first, or delete with force=true and leave them dangling",
                named.join(", ")
            ));
        }
    }

    // Refuse while anything is serving it. This asks the shared question
    // rather than only checking the export table, so a volume backing a live
    // iSCSI LUN, a ublk device, or a StormFS version pin is covered by the
    // same answer the move guard and the template sweep use.
    let busy = super::what_is_serving(&state, uuid).await;
    if !busy.is_empty() {
        return ApiError::conflict(format!(
            "cannot delete volume {uuid}: it is still served by {}",
            busy.join(", ")
        ));
    }

    // Its slot-table entries read before the manager is taken (#475).
    crate::lockwatch::step("serving");
    let pre = crate::volume::VolumeManager::preread_unlocked(&state.volume_manager, vol_id).await.ok();
    crate::lockwatch::step("preread");
    let mut vm = state.volume_manager.lock().await;
    let deleted = vm.delete_volume_preread(vol_id, erase, pre).await;
    crate::lockwatch::step("delete");
    match deleted {
        Ok(scrubbed) => {
            metrics::gauge!("stormblock_volumes_total").set(vm.volume_ids().len() as f64);
            drop(vm);
            state.eraser.kick();
            // Stop serving it. An address that outlives what it names is the
            // whole failure this addressing was meant to end: the NQN would
            // keep answering, on a bound port, for a volume that is gone
            // (#98).
            stop_volume_subsystem(&state, uuid).await;
            if scrub.is_some() {
                // What was queued; `GET /api/v1/erasures` has the volume's
                // record once every slot is overwritten.
                Json(serde_json::json!({ "deleted": uuid, "scrub": scrubbed })).into_response()
            } else {
                axum::http::StatusCode::NO_CONTENT.into_response()
            }
        }
        Err(e @ crate::volume::thin::VolumeError::InUse { .. }) => {
            ApiError::conflict(format!("cannot delete volume {uuid}: {e}"))
        }
        Err(e) => ApiError::not_found(format!("volume {uuid}: {e}")),
    }
}

/// Stop a volume's own subsystem and stop advertising it: its namespace
/// first (a removal waits for what is in flight, #83), then the subsystem.
pub(crate) async fn stop_volume_subsystem(state: &Arc<AppState>, volume: Uuid) {
    let gone = state.volume_subsystems.lock().await.remove(&volume);
    state.nvme_portals.write().await.remove(&volume);
    if let Some(s) = gone {
        // The keys its host was given for it go too (#822).
        if let crate::target::nvmeof::HostAccess::Hosts(h) = s.sub.access() {
            for host in h.keys() {
                crate::mgmt::nvme_hosts::release_export(state, host, volume).await;
            }
        }
        {
            s.sub.remove_namespace(1).await;
            s.target.remove_subsystem(&s.nqn);
        }
        tracing::info!("volume {volume} no longer served as {} on port {}", s.nqn, s.port);
    }
}

async fn create_snapshot(
    State(state): State<Arc<AppState>>,
    Json(req): Json<CreateSnapshotRequest>,
) -> Response {
    metrics::counter!("stormblock_api_requests_total", "endpoint" => "volumes", "method" => "snapshot").increment(1);

    let source_id = VolumeId(req.source_volume_id);

    // A snapshot of a volume the engine knows carries a filesystem is a
    // clone, and a clone always gets its own identity (#76): two live
    // filesystems must never claim one UUID. A snapshot of anything else is
    // the plain map clone it always was.
    let has_fs = state.volume_manager.lock().await.fs_info(&source_id).is_some();
    let created = if has_fs {
        let mut spec = crate::fs::template::CloneSpec::new(&req.name);
        spec.verify = false;
        crate::fs::template::clone_volume_unsealed_ok(&state.volume_manager, source_id, &spec)
            .await
            .map(|c| c.volume_id)
            .map_err(|e| e.to_string())
    } else {
        state.volume_manager.lock().await.create_snapshot(source_id, &req.name).await.map_err(|e| e.to_string())
    };
    let vm = state.volume_manager.lock().await;
    match created {
        Ok(snap_id) => {
            let handle = vm.get_volume_handle(&snap_id).unwrap();
            let allocated = handle.allocated().await;
            let vsize = handle.capacity_bytes();
            let d = describe(&vm, &snap_id, None).await;
            let resp = VolumeResponse {
                placement: None,
                usage: Default::default(),
                id: snap_id.0,
                name: req.name,
                virtual_size_bytes: vsize,
                virtual_size_human: human_size(vsize),
                allocated_bytes: allocated,
                allocated_human: human_size(allocated),
                shared_bytes: d.shared_bytes,
                shared_human: human_size(d.shared_bytes),
                array_id: None,
                fs_uuid: d.fs_uuid,
                redundancy: d.redundancy,
            layout: d.layout,
                health: d.health,
                physical_bytes: d.physical_bytes,
                parent: d.parent,
                sealed: d.sealed,
                lba: d.lba,
                extent_size: d.extent_size,
                access: d.access.clone(),
                writable: d.writable,
                role: d.role.clone(),
                fs: d.fs,
                owner: d.owner.clone(),
            origin: d.origin,
            secret: d.secret,
            namespace: d.namespace.clone(),
            rollback: d.rollback.clone(),
            seal: d.seal.map(|s| s.json()),
            sealed_by: None,
            provenance: None,
            };
            metrics::gauge!("stormblock_volumes_total").set(vm.volume_ids().len() as f64);
            (axum::http::StatusCode::CREATED, Json(resp)).into_response()
        }
        Err(e) => ApiError::bad_request(format!("failed to create snapshot: {e}")),
    }
}

async fn resize_volume(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    Json(req): Json<ResizeVolumeRequest>,
) -> Response {
    metrics::counter!("stormblock_api_requests_total", "endpoint" => "volumes", "method" => "resize").increment(1);
    // A UUID, or a name (#112).
    let uuid = match volume_key(&state, &id).await {
        Ok(v) => v.0,
        Err(r) => return r,
    };

    let new_size = match parse_size(&req.new_size) {
        Ok(s) => s,
        Err(e) => return ApiError::bad_request(format!("invalid size '{}': {e}", req.new_size)),
    };

    let vol_id = VolumeId(uuid);

    // Check if volume is exported
    {
        let exports = state.exports.read().await;
        if exports.iter().any(|e| e.volume_id == uuid) {
            return ApiError::conflict("cannot resize volume with active exports".to_string());
        }
    }
    // A live mirror's target is the size it was (#295).
    if crate::mgmt::live_mirror::is_mirrored(&state, uuid).await {
        return ApiError::conflict(format!("volume {uuid} is being mirrored to a peer; stop the mirror first"));
    }

    // With its ublk device (#883): it used to stay the size it was.
    let grown = match crate::mgmt::grow::volume_and_device(&state, vol_id, new_size).await {
        Ok(_) => Ok(()),
        Err(crate::mgmt::grow::NotGrown::Volume(e)) => Err(e),
        Err(crate::mgmt::grow::NotGrown::Device(why)) => return ApiError::conflict(format!("volume {uuid} is not grown: {why}")),
    };
    let vm = state.volume_manager.lock().await;
    match grown {
        // Growth only — a shrink frees every extent past the new end and no
        // filesystem above it can follow, so it is a conflict rather than a
        // malformed request (#19).
        Err(crate::volume::VolumeError::ShrinkRefused { current, requested }) => ApiError::conflict(format!(
            "refusing to shrink volume {uuid} from {current} to {requested} bytes: a \
             filesystem on it cannot follow, and the extents past the new end would be \
             freed immediately. Moving a volume to a smaller one is a copy, not a resize."
        )),
        Err(crate::volume::VolumeError::Sealed(_)) => ApiError::conflict(format!(
            "volume {uuid} is sealed; unseal it before resizing"
        )),
        Ok(()) => {
            let handle = match vm.get_volume_handle(&vol_id) {
                Some(h) => h,
                None => return ApiError::not_found(format!("volume {uuid} not found")),
            };
            let name = handle.name().await;
            let allocated = handle.allocated().await;
            let vsize = handle.capacity_bytes();
            let d = describe(&vm, &vol_id, None).await;
            let resp = VolumeResponse {
                placement: None,
                usage: Default::default(),
                id: uuid,
                name,
                virtual_size_bytes: vsize,
                virtual_size_human: human_size(vsize),
                allocated_bytes: allocated,
                allocated_human: human_size(allocated),
                shared_bytes: d.shared_bytes,
                shared_human: human_size(d.shared_bytes),
                array_id: None,
                fs_uuid: d.fs_uuid,
                redundancy: d.redundancy,
            layout: d.layout,
                health: d.health,
                physical_bytes: d.physical_bytes,
                parent: d.parent,
                sealed: d.sealed,
                lba: d.lba,
                extent_size: d.extent_size,
                access: d.access.clone(),
                writable: d.writable,
                role: d.role.clone(),
                fs: d.fs,
                owner: d.owner.clone(),
            origin: d.origin,
            secret: d.secret,
            namespace: d.namespace.clone(),
            rollback: d.rollback.clone(),
            seal: d.seal.map(|s| s.json()),
            sealed_by: None,
            provenance: None,
            };
            Json(resp).into_response()
        }
        Err(e) => ApiError::bad_request(format!("failed to resize volume: {e}")),
    }
}

/// `POST /api/v1/volumes/{id}/legs/clear` — try a volume's failed legs again.
///
/// A leg marked failed is sticky and persisted, so a marking made for a
/// reason that has since gone away leaves a perfectly readable volume
/// reporting no readable leg, across restarts. This clears the marking and
/// reads the volume to prove it; anything still broken marks itself again.
async fn clear_failed_legs(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> Response {
    metrics::counter!("stormblock_api_requests_total", "endpoint" => "volumes", "method" => "legs_clear")
        .increment(1);
    // A UUID, or a name (#112).
    let uuid = match volume_key(&state, &id).await {
        Ok(v) => v.0,
        Err(r) => return r,
    };
    let mgr = state.volume_manager.lock().await;
    match mgr.clear_failed_legs(VolumeId(uuid)).await {
        Ok(r) => Json(serde_json::json!({
            "volume": uuid.to_string(),
            "cleared": r.cleared,
            "still_failed": r.still_failed,
            "healthy": r.still_failed.is_empty(),
        }))
        .into_response(),
        Err(e) => ApiError::not_found(format!("{e}")),
    }
}

/// `POST /api/v1/volumes/{id}/fsck` — check a volume's filesystem, and with
/// `?repair=true` correct what can be corrected.
///
/// Worth having here because of who cannot do it themselves: RouterOS has no
/// fsck and cannot cleanly unmount a network disk, so a volume it left dirty
/// has nowhere else to be repaired. The engine has the volume locally and can
/// check it without an attach.
async fn fsck_volume(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    axum::extract::Query(q): axum::extract::Query<std::collections::HashMap<String, String>>,
) -> Response {
    metrics::counter!("stormblock_api_requests_total", "endpoint" => "volumes", "method" => "fsck")
        .increment(1);
    // A UUID, or a name (#112).
    let uuid = match volume_key(&state, &id).await {
        Ok(v) => v.0,
        Err(r) => return r,
    };
    let repair = matches!(
        q.get("repair").map(|v| v.as_str()),
        Some("") | Some("1") | Some("true") | Some("yes")
    );

    // The lock is held only long enough to take a handle: a check walks every
    // group, and no other volume operation should queue behind it.
    let dev = {
        let vm = state.volume_manager.lock().await;
        match vm.get_volume(&VolumeId(uuid)) {
            Some(d) => d,
            None => return ApiError::not_found(format!("volume {uuid} not found")),
        }
    };

    // Repairing a volume something else is writing would race that writer.
    if repair {
        let exports = state.exports.read().await;
        if exports.iter().any(|e| e.volume_id == uuid) {
            return ApiError::conflict(
                "volume is exported — detach it before repairing, or run without repair=true",
            );
        }
    }

    // XFS (#147): what can be checked without `xfs_repair` — the superblock,
    // then the whole tree walked with every v5 CRC checked. There is no repair.
    if crate::fs::xfs::looks_like_xfs(&dev).await {
        if repair {
            return ApiError::bad_request(format!(
                "volume {uuid} is XFS: there is no XFS repair here yet; run xfs_repair against it"
            ));
        }
        let mut problems = Vec::new();
        if let Ok(b) = crate::fs::xfs::seal_blockers(&dev).await {
            problems.extend(b);
        }
        let walked = match crate::fs::xfs::check(&dev).await {
            Ok(c) => Some(c),
            Err(e) => {
                problems.push(e.to_string());
                None
            }
        };
        return Json(serde_json::json!({
            "volume_id": uuid,
            "fs": "xfs",
            "checker": "walk",
            "clean": problems.is_empty(),
            "repaired": false,
            "walked": walked,
            "problems": problems.iter().map(|m| serde_json::json!({ "severity": "error", "message": m })).collect::<Vec<_>>(),
        }))
        .into_response();
    }

    // A check reads what a mount after a power cut would find (#496): a
    // point-in-time snapshot, its journal replayed. Read live, a mounted
    // filesystem's blocks come from different moments and its journal holds
    // the newer copies, so the check reports what no mount would see.
    // `?live=true` reads the volume itself, as before.
    let live = matches!(
        q.get("live").map(|v| v.as_str()),
        Some("") | Some("1") | Some("true") | Some("yes")
    );
    if !repair && !live {
        return fsck_snapshot(&state, uuid, dev).await;
    }

    let result = if repair {
        crate::fs::ext4::repair(&dev).await
    } else {
        crate::fs::ext4::check(&dev).await
    };

    match result {
        Ok(report) => fsck_json(uuid, &report, serde_json::json!({ "view": "live" })),
        Err(e) => ApiError::bad_request(format!("volume {uuid}: {e}")),
    }
}

/// A check's answer: the report, and how the volume was read (`view`).
fn fsck_json(uuid: Uuid, report: &mkfs_ext4::fsck::FsckReport, view: serde_json::Value) -> Response {
    let mut body = serde_json::json!({
        "volume_id": uuid,
        "clean": report.is_clean(),
        "repaired": report.repaired_anything(),
        "exit_code": report.exit_code(),
        "inodes_used": report.inodes_used,
        "blocks_used": report.blocks_used,
        "directories": report.directories,
        "problems": report.problems.iter().map(|p| serde_json::json!({
            "pass": p.pass,
            "code": p.code,
            "severity": format!("{:?}", p.severity).to_lowercase(),
            "message": p.message,
            "fixed": p.fixed,
        })).collect::<Vec<_>>(),
    });
    if let (Some(b), Some(v)) = (body.as_object_mut(), view.as_object()) {
        b.extend(v.clone());
    }
    Json(body).into_response()
}

/// Check a volume as its next mount would find it (#496): a snapshot taken
/// at one point (the volume's writes in flight land first, none start until
/// it is taken), its journal replayed and orphans released on the snapshot,
/// then the read-only check. The snapshot is deleted after. A sealed volume
/// cannot change and is read as it is; a volume that cannot be snapshotted
/// (a secret one, #74) is read live and says so.
async fn fsck_snapshot(state: &Arc<AppState>, uuid: Uuid, dev: Arc<dyn BlockDevice>) -> Response {
    let id = VolumeId(uuid);
    if state.volume_manager.lock().await.is_sealed(&id) {
        return match crate::fs::ext4::check(&dev).await {
            Ok(r) => fsck_json(uuid, &r, serde_json::json!({ "view": "sealed" })),
            Err(e) => ApiError::bad_request(format!("volume {uuid}: {e}")),
        };
    }
    let name = format!(
        "fsck-snapshot-{uuid}-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis())
            .unwrap_or(0)
    );
    let pre = crate::volume::VolumeManager::preread_unlocked(&state.volume_manager, id).await.ok();
    let taken = {
        let mut vm = state.volume_manager.lock().await;
        match vm.create_snapshot_deferred_preread(id, &name, pre).await {
            Ok(snap) => vm.get_volume(&snap).map(|d| (snap, d)).ok_or_else(|| "the snapshot vanished".to_string()),
            Err(e) => Err(e.to_string()),
        }
    };
    crate::lockwatch::step("snapshot");
    let (snap, snap_dev) = match taken {
        Ok(t) => t,
        Err(why) => {
            return match crate::fs::ext4::check(&dev).await {
                Ok(r) => fsck_json(uuid, &r, serde_json::json!({
                    "view": "live",
                    "why_live": format!("no snapshot: {why}"),
                })),
                Err(e) => ApiError::bad_request(format!("volume {uuid}: {e}")),
            };
        }
    };
    let checked = crate::fs::ext4::check_replayed(&snap_dev).await;
    crate::lockwatch::step("check");
    drop(snap_dev);
    // Let go of the snapshot whatever the check said: it is nobody's.
    let pre = crate::volume::VolumeManager::preread_unlocked(&state.volume_manager, snap).await.ok();
    let (deleted, persist_owed) = {
        let mut vm = state.volume_manager.lock().await;
        let defer = vm.defer_persists();
        let deleted = vm.delete_volume_preread(snap, None, pre).await;
        (deleted, defer.owed())
    };
    if persist_owed {
        if let Err(e) = crate::volume::VolumeManager::persist_detached_checked(&state.volume_manager).await {
            tracing::warn!(volume = %uuid, snapshot = %snap.0, "fsck: persisting the snapshot deletion failed: {e}");
        }
    }
    if let Err(e) = deleted {
        tracing::warn!("fsck: the check's snapshot {} ({name}) of volume {uuid} was not deleted: {e}", snap.0);
    }
    state.eraser.kick();
    crate::lockwatch::step("release");
    match checked {
        Ok((r, replayed)) => fsck_json(uuid, &r, serde_json::json!({
            "view": "snapshot",
            "replayed": replayed,
        })),
        Err(e) => ApiError::bad_request(format!("volume {uuid}: {e}")),
    }
}

#[derive(Debug, Deserialize)]
pub struct WriteFilesRequest {
    pub files: Vec<super::fstemplates::SeedFileRequest>,
}

/// The volume behind an id, refusing while something else may be writing it.
///
/// A file written under a live mount would be a write the mounted filesystem
/// does not know about — its cached metadata would overwrite ours.
async fn writable_volume(
    state: &AppState,
    uuid: Uuid,
) -> Result<Arc<dyn BlockDevice>, Response> {
    {
        let exports = state.exports.read().await;
        if exports.iter().any(|e| e.volume_id == uuid) {
            return Err(ApiError::conflict(
                "volume is exported — detach it before writing files into it",
            ));
        }
    }
    let vm = state.volume_manager.lock().await;
    vm.get_volume(&VolumeId(uuid))
        .ok_or_else(|| ApiError::not_found(format!("volume {uuid} not found")))
}

/// `POST /api/v1/volumes/{id}/files` — write files into the volume's
/// filesystem in userspace: no mount, no loop device, no attach.
async fn write_volume_files(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    Json(req): Json<WriteFilesRequest>,
) -> Response {
    metrics::counter!("stormblock_api_requests_total", "endpoint" => "volumes", "method" => "write_files")
        .increment(1);
    // A UUID, or a name (#112).
    let uuid = match volume_key(&state, &id).await {
        Ok(v) => v.0,
        Err(r) => return r,
    };

    let mut files = Vec::with_capacity(req.files.len());
    for f in req.files {
        match f.resolve() {
            Ok(s) => files.push(s),
            Err(e) => return ApiError::bad_request(e),
        }
    }
    if files.is_empty() {
        return ApiError::bad_request("no files given");
    }

    let dev = match writable_volume(&state, uuid).await {
        Ok(d) => d,
        Err(resp) => return resp,
    };

    if let Err(e) = crate::fs::files::write_files(&dev, &files).await {
        return ApiError::bad_request(format!("volume {uuid}: {e}"));
    }

    // Writing metadata is exactly where a filesystem goes quietly wrong, so
    // say whether it still checks out rather than leaving the caller to ask.
    let clean = crate::fs::ext4::check(&dev)
        .await
        .map(|r| r.is_clean())
        .unwrap_or(false);

    Json(serde_json::json!({
        "volume_id": uuid,
        "written": files.iter().map(|f| &f.path).collect::<Vec<_>>(),
        "clean": clean,
    }))
    .into_response()
}

/// `GET /api/v1/volumes/{id}/files?path=/etc/hostname` — read one file, or
/// list a directory when `path` names one.
async fn read_volume_file(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    axum::extract::Query(q): axum::extract::Query<std::collections::HashMap<String, String>>,
) -> Response {
    metrics::counter!("stormblock_api_requests_total", "endpoint" => "volumes", "method" => "read_files")
        .increment(1);
    if state.volume_read_table.wait_ready().await.is_none() { return ApiError::internal("volume read table has not been published") }
    let (vol_id, _row, h) = match published_handle(&state, &id) { Ok(found) => found, Err(r) => return r };
    let uuid = vol_id.0;
    let secret = match current_secret(&state, vol_id) { Ok(secret) => secret, Err(r) => return r };
    if secret {
        return ApiError::conflict(format!("volume {uuid} is secret: file read out over the API"));
    }
    let path = match q.get("path") {
        Some(p) => p.clone(),
        None => return ApiError::bad_request("path is required"),
    };

    let dev: Arc<dyn BlockDevice> = h;

    // A directory reads as a listing; a file reads as its bytes. Base64 so a
    // binary file survives the trip.
    match crate::fs::files::list_dir(&dev, &path).await {
        Ok(entries) => Json(serde_json::json!({
            "volume_id": uuid,
            "path": path,
            "entries": entries.iter().map(|e| serde_json::json!({
                "name": e.name,
                "is_dir": e.is_dir,
                "size": e.size,
            })).collect::<Vec<_>>(),
        }))
        .into_response(),
        Err(_) => match crate::fs::files::read_file(&dev, &path).await {
            Ok(bytes) => {
                use base64::Engine;
                Json(serde_json::json!({
                    "volume_id": uuid,
                    "path": path,
                    "size": bytes.len(),
                    "contents_base64": base64::engine::general_purpose::STANDARD.encode(&bytes),
                }))
                .into_response()
            }
            Err(e) => ApiError::not_found(format!("volume {uuid}: {e}")),
        },
    }
}

// ------------------------------------------------- composed pallets and disks

#[derive(Debug, Deserialize, Serialize)]
pub struct ComposePalletMemberRequest {
    pub name: String,
    pub role: String,
    /// `kernel`, `initramfs`, `bootconfig`, `rootimage`, … Defaults to `raw`.
    #[serde(default)]
    pub kind: Option<String>,
    /// A volume, by id or name — shared in by its map, never copied.
    #[serde(default)]
    pub volume: Option<String>,
    /// Or inline text — a kernel command line — written.
    #[serde(default)]
    pub text: Option<String>,
    /// Bytes to digest, when the content ends before the volume does.
    #[serde(default)]
    pub len: Option<String>,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct ComposePalletRequest {
    /// The volume's name.
    pub name: String,
    /// The pallet's name. Defaults to `name`.
    #[serde(default)]
    pub pallet: Option<String>,
    /// `boot`, `system`, `kernel`, `kube`, `app`, `runtime`, `data`.
    #[serde(default)]
    pub kind: Option<String>,
    /// Omit to take one past the highest sealed version of this pallet name.
    #[serde(default)]
    pub version: Option<u64>,
    #[serde(default)]
    pub version_label: Option<String>,
    /// LBA size of the disk this pallet will sit in. Defaults to 4096.
    #[serde(default)]
    pub lba: Option<u32>,
    #[serde(default)]
    pub size: Option<String>,
    #[serde(default)]
    pub role: Option<String>,
    #[serde(default)]
    pub sealed: Option<bool>,
    #[serde(default)]
    pub read_only: Option<bool>,
    pub members: Vec<ComposePalletMemberRequest>,
}

#[derive(Debug, Serialize)]
pub struct ComposePalletResponse {
    #[serde(flatten)]
    pub volume: VolumeResponse,
    pub pallet: crate::volume::disk::PalletVolumeReport,
}

#[derive(Clone, Serialize)]
struct ComposePalletJob {
    id: Uuid,
    name: String,
    #[serde(skip)]
    request: [u8; 32],
    state: &'static str,
    status_url: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    result: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

fn pallet_jobs() -> &'static std::sync::Mutex<std::collections::HashMap<Uuid, ComposePalletJob>> {
    static JOBS: std::sync::OnceLock<std::sync::Mutex<std::collections::HashMap<Uuid, ComposePalletJob>>> = std::sync::OnceLock::new();
    JOBS.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()))
}

async fn get_compose_pallet_job(Path(id): Path<Uuid>) -> Response {
    match pallet_jobs().lock().unwrap_or_else(|e| e.into_inner()).get(&id) {
        Some(job) => Json(job.clone()).into_response(),
        None => ApiError::not_found(format!("no pallet compose job {id}")),
    }
}

async fn run_compose_pallet(
    state: &AppState,
    spec: crate::volume::disk::PalletVolumeSpec,
) -> Result<ComposePalletResponse, String> {
    let report = crate::volume::VolumeManager::compose_pallet_unlocked(&state.volume_manager, spec)
        .await.map_err(|e| format!("failed to compose pallet: {e}"))?;
    let volume = volume_response(&state.volume_manager, VolumeId(report.id)).await
        .ok_or_else(|| "composed pallet vanished".to_string())?;
    Ok(ComposePalletResponse { volume, pallet: report })
}

#[derive(Debug, Deserialize)]
pub struct ComposeDiskPartitionRequest {
    /// The volume that is the partition, by id or name.
    pub volume: String,
    /// GPT name. Defaults to the volume's.
    #[serde(default)]
    pub name: Option<String>,
    /// `esp`, `pallet`, `linux`, `swap`, `basic`, or a GUID. Defaults to
    /// what the volume is.
    #[serde(default)]
    pub r#type: Option<String>,
    /// Pallet selection order. Defaults to 1.
    #[serde(default)]
    pub priority: Option<u8>,
    #[serde(default)]
    pub tries: Option<u8>,
    #[serde(default)]
    pub attributes: Option<u64>,
}

#[derive(Debug, Deserialize)]
pub struct ComposeDiskRequest {
    pub name: String,
    /// Total size. Omit for the chain plus the GPT.
    #[serde(default)]
    pub size: Option<String>,
    /// LBA size. Defaults to 4096. The disk is presented at this size (512 or
    /// 4096, #228): a disk firmware boots from says 512.
    #[serde(default)]
    pub lba: Option<u32>,
    /// Give this disk its own GUID, at the cost of the two GPT slots.
    #[serde(default)]
    pub fresh_guid: Option<bool>,
    #[serde(default)]
    pub role: Option<String>,
    pub partitions: Vec<ComposeDiskPartitionRequest>,
}

#[derive(Debug, Serialize)]
pub struct ComposeDiskResponse {
    #[serde(flatten)]
    pub volume: VolumeResponse,
    pub disk: crate::volume::disk::DiskReport,
}

/// A golden entry of a slab compose. An unknown field is refused (#692): a
/// compose never drops what it was asked.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ComposeSlabGoldenRequest {
    /// Base name: the golden is `<name>.golden`, the first clone `<name>`.
    pub name: String,
    /// The volume whose extents become the golden's slots — id or name.
    pub volume: String,
    #[serde(default)]
    pub golden_name: Option<String>,
    #[serde(default)]
    pub clone: Option<String>,
    #[serde(default)]
    pub clones: Vec<String>,
    #[serde(default)]
    pub template: bool,
    /// Its clones are secret (#74).
    #[serde(default)]
    pub secret: bool,
    /// Size inside the slab. Defaults to the volume's, rounded to a slot.
    #[serde(default)]
    pub size: Option<String>,
    /// `{max, step}` (bytes or `64G`, as a Volume's `spec.grow`): the
    /// golden's grow policy in the slab, inherited by its clones and each
    /// node's copy (#692). Absent: the source volume's own policy, if any.
    #[serde(default)]
    pub grow: Option<serde_json::Value>,
    /// `{kind, namespace, name, uid?}`: who the clones belong to (#670), set
    /// on each clone (never the golden) so none is born unclaimed.
    #[serde(default)]
    pub owner: Option<crate::image::OwnerSpec>,
}

impl ComposeSlabGoldenRequest {
    /// The owner asked, checked as `PUT …/owner` checks one.
    fn owner(&self) -> Result<Option<crate::volume::metadata::Owner>, String> {
        match &self.owner {
            None => Ok(None),
            Some(o) => o.owner().map(Some).map_err(|e| format!("golden '{}': owner: {e}", self.name)),
        }
    }

    /// The `grow` asked, by `spec.grow`'s rules; `null` is the same as
    /// absent (the source's own policy is carried).
    fn grow_policy(&self) -> Result<Option<crate::volume::metadata::GrowPolicy>, String> {
        match &self.grow {
            None => Ok(None),
            Some(v) => super::kube::grow_policy_of(v).map_err(|e| format!("golden '{}': grow: {e}", self.name)),
        }
    }
}

#[derive(Debug, Deserialize)]
pub struct ComposeSlabRequest {
    pub name: String,
    /// The slab's whole size — what the partition will be.
    pub size: String,
    /// `system` or `data`: the role written into the slab's header.
    pub role: String,
    /// `hot`, `cool`, `cold`. Defaults to hot.
    #[serde(default)]
    pub tier: Option<String>,
    /// Bytes reserved for the slab's own `volumes.dat`. Sized from the slab
    /// when absent.
    #[serde(default)]
    pub meta_size: Option<String>,
    /// Where on this engine the composed volume is placed: `system` or
    /// `data`. Follows the first golden when absent.
    #[serde(default)]
    pub placement: Option<String>,
    pub goldens: Vec<ComposeSlabGoldenRequest>,
}

#[derive(Debug, Serialize)]
pub struct ComposeSlabResponse {
    #[serde(flatten)]
    pub volume: VolumeResponse,
    pub slab: crate::volume::disk::SlabVolumeReport,
}


/// The ordinary volume response for `id`, or none if it went away.
async fn volume_response(vm: &crate::lockwatch::TrackedMutex<crate::volume::VolumeManager>, id: VolumeId) -> Option<VolumeResponse> {
    let catalog = {
        let manager = vm.lock().await;
        manager.catalog_cell().latest()?
    };
    let vm = catalog.as_ref();
    let handle = crate::volume::catalog::VolumeView::get_volume_handle(vm, &id)?;
    let name = handle.name().await;
    let allocated = handle.allocated().await;
    let vsize = handle.capacity_bytes();
    let d = describe(vm, &id, None).await;
    Some(VolumeResponse {
        placement: None,
        usage: Default::default(),
        id: id.0,
        name,
        virtual_size_bytes: vsize,
        virtual_size_human: human_size(vsize),
        allocated_bytes: allocated,
        allocated_human: human_size(allocated),
        shared_bytes: d.shared_bytes,
        shared_human: human_size(d.shared_bytes),
        array_id: None,
        fs_uuid: d.fs_uuid,
        redundancy: d.redundancy,
            layout: d.layout,
        health: d.health,
        physical_bytes: d.physical_bytes,
        parent: d.parent,
        sealed: d.sealed,
        lba: d.lba,
        extent_size: d.extent_size,
        access: d.access,
        writable: d.writable,
        role: d.role,
        fs: d.fs,
        owner: d.owner.clone(),
            origin: d.origin,
            secret: d.secret,
            namespace: d.namespace.clone(),
            rollback: d.rollback.clone(),
            seal: d.seal.map(|s| s.json()),
            sealed_by: None,
            provenance: None,
    })
}

fn parse_role(role: &Option<String>) -> Result<Option<crate::drive::slab::SlabRole>, Response> {
    match role.as_deref() {
        Some(r) => match crate::drive::slab::SlabRole::parse(r) {
            Some(role) => Ok(Some(role)),
            None => Err(ApiError::bad_request(format!("unknown role '{r}': system or data"))),
        },
        None => Ok(None),
    }
}

/// `POST /api/v1/volumes/compose/pallet` — a pallet as a sealed volume,
/// sharing its members' slots.
async fn compose_pallet(
    State(state): State<Arc<AppState>>,
    Json(req): Json<ComposePalletRequest>,
) -> Response {
    use crate::volume::disk::{MemberSource, PalletMember, PalletVolumeSpec};
    use sha2::Digest as _;
    metrics::counter!("stormblock_api_requests_total", "endpoint" => "volumes", "method" => "compose_pallet").increment(1);

    if req.members.is_empty() {
        return ApiError::bad_request("a composed pallet needs at least one member");
    }
    let role = match parse_role(&req.role) {
        Ok(r) => r,
        Err(resp) => return resp,
    };
    let size = match super::fstemplates::resolve_size(&req.size, None) {
        Ok(v) => v,
        Err(e) => return ApiError::bad_request(e),
    };

    let vm = state.volume_manager.lock().await;
    let mut members = Vec::with_capacity(req.members.len());
    for m in &req.members {
        let kind = m
            .kind
            .as_deref()
            .map(crate::pallet::format::parse_member_kind)
            .unwrap_or(crate::pallet::format::MemberKind::Raw);
        let source = match (&m.volume, &m.text) {
            (Some(v), None) => {
                let id = match vm.find_volume(v).await {
                    Some(id) => id,
                    None => return ApiError::not_found(format!("member '{}': no volume named {v}", m.name)),
                };
                let len = match super::fstemplates::resolve_size(&m.len, None) {
                    Ok(v) => v,
                    Err(e) => return ApiError::bad_request(format!("member '{}': {e}", m.name)),
                };
                MemberSource::Volume { id, len }
            }
            (None, Some(t)) => MemberSource::Bytes(t.clone().into_bytes()),
            _ => {
                return ApiError::bad_request(format!(
                    "member '{}': give exactly one of `volume` or `text`",
                    m.name
                ))
            }
        };
        members.push(PalletMember { name: m.name.clone(), role: m.role.clone(), kind, source });
    }

    let mut spec = PalletVolumeSpec::new(
        &req.name,
        req.kind
            .as_deref()
            .map(crate::pallet::format::parse_pallet_kind)
            .unwrap_or(crate::pallet::format::PalletKind::Unspecified),
    );
    spec.pallet = req.pallet.clone();
    spec.version = req.version;
    spec.version_label = req.version_label.clone().unwrap_or_default();
    spec.lba = req.lba.unwrap_or(0);
    spec.size = size;
    spec.role = role;
    spec.sealed = req.sealed.unwrap_or(true);
    spec.read_only = req.read_only.unwrap_or(true);
    spec.members = members;

    // A golden record is the publisher's plain SHA-256 of every byte, unlike
    // the sparse seal digest. Reuse it only for the exact length and a sealed
    // source. Older/unrecorded members get one off-lock digest read.
    let records = crate::mgmt::goldens::load(&state);
    let mut missing_bytes = 0u64;
    for member in &spec.members {
        if let MemberSource::Volume { id, len } = &member.source {
            let Some(dev) = vm.get_volume(id) else { continue };
            let bytes = len.unwrap_or(dev.capacity_bytes());
            let recorded = records.iter().find(|r| r.volume_id == id.0 && r.size_bytes == bytes)
                .and_then(|r| hex::decode(&r.sha256).ok())
                .and_then(|v| <[u8; 32]>::try_from(v).ok());
            if vm.is_sealed(id) {
                if let Some(digest) = recorded {
                    spec.recorded_digests.insert(*id, (bytes, digest));
                    continue;
                }
            }
            missing_bytes = missing_bytes.saturating_add(bytes);
        }
    }
    drop(vm);

    // A missing recorded digest may mean reading gigabytes. Never keep a
    // release orchestration HTTP request open for that read (#858).
    if missing_bytes >= 8 * 1024 * 1024 {
        let request: [u8; 32] = sha2::Sha256::digest(
            serde_json::to_vec(&req).expect("compose request serializes")
        ).into();
        let mut jobs = pallet_jobs().lock().unwrap_or_else(|e| e.into_inner());
        if let Some(job) = jobs.values().find(|j| j.name == req.name && j.state != "failed") {
            if job.request != request {
                return ApiError::conflict(format!("pallet {} has another compose job", req.name));
            }
            return (axum::http::StatusCode::ACCEPTED, Json(job.clone())).into_response();
        }
        let id = Uuid::new_v4();
        let job = ComposePalletJob {
            id,
            name: req.name.clone(),
            request,
            state: "running",
            status_url: format!("/api/v1/volumes/compose/pallet/jobs/{id}"),
            result: None,
            error: None,
        };
        jobs.insert(id, job.clone());
        drop(jobs);
        tokio::spawn(async move {
            let result = run_compose_pallet(&state, spec).await;
            // A completed job promises its volume is visible to the next
            // API GET, including pallet-signature and release composition.
            if result.is_ok() {
                request_read_table_publish(state.clone()).await;
            }
            let mut jobs = pallet_jobs().lock().unwrap_or_else(|e| e.into_inner());
            if let Some(job) = jobs.get_mut(&id) {
                match result {
                    Ok(response) => match serde_json::to_value(response) {
                        Ok(value) => {
                            job.state = "complete";
                            job.result = Some(value);
                        }
                        Err(e) => {
                            job.state = "failed";
                            job.error = Some(format!("compose response: {e}"));
                        }
                    },
                    Err(error) => {
                        job.state = "failed";
                        job.error = Some(error);
                    }
                }
            }
        });
        return (axum::http::StatusCode::ACCEPTED, Json(job)).into_response();
    }
    match run_compose_pallet(&state, spec).await {
        Ok(response) => (axum::http::StatusCode::CREATED, Json(response)).into_response(),
        Err(e) => ApiError::bad_request(e),
    }
}

/// `POST /api/v1/volumes/compose/disk` — a bootable disk as a chain of
/// goldens: a GPT whose partitions are the volumes named.
async fn compose_disk(
    State(state): State<Arc<AppState>>,
    Json(req): Json<ComposeDiskRequest>,
) -> Response {
    use crate::volume::disk::{DiskPartition, DiskSpec};
    metrics::counter!("stormblock_api_requests_total", "endpoint" => "volumes", "method" => "compose_disk").increment(1);

    if req.partitions.is_empty() {
        return ApiError::bad_request("a composed disk needs at least one partition");
    }
    let role = match parse_role(&req.role) {
        Ok(r) => r,
        Err(resp) => return resp,
    };
    let size = match super::fstemplates::resolve_size(&req.size, None) {
        Ok(v) => v,
        Err(e) => return ApiError::bad_request(e),
    };

    let vm = state.volume_manager.lock().await;
    let mut partitions = Vec::with_capacity(req.partitions.len());
    for p in &req.partitions {
        let id = match vm.find_volume(&p.volume).await {
            Some(id) => id,
            None => return ApiError::not_found(format!("no volume named {}", p.volume)),
        };
        let type_guid = match p.r#type.as_deref() {
            Some(t) => match crate::image::type_guid::parse(t) {
                Some(g) => Some(g),
                None => return ApiError::bad_request(format!("unknown partition type '{t}'")),
            },
            None => None,
        };
        partitions.push(DiskPartition {
            volume: id,
            name: p.name.clone(),
            type_guid,
            priority: p.priority,
            tries: p.tries,
            attributes: p.attributes,
        });
    }

    let mut spec = DiskSpec::new(&req.name);
    spec.size = size;
    spec.lba = req.lba.unwrap_or(0);
    spec.fresh_guid = req.fresh_guid.unwrap_or(false);
    spec.role = role;
    spec.partitions = partitions;

    drop(vm);
    let report = match crate::volume::VolumeManager::compose_disk_unlocked(&state.volume_manager, spec).await {
        Ok(r) => r,
        Err(e) => return ApiError::bad_request(format!("failed to compose disk: {e}")),
    };
    match volume_response(&state.volume_manager, VolumeId(report.id)).await {
        Some(volume) => (axum::http::StatusCode::CREATED, Json(ComposeDiskResponse { volume, disk: report })).into_response(),
        None => ApiError::internal("composed disk vanished"),
    }
}

/// `POST /api/v1/volumes/compose/slab` — a slab as a sealed volume: its
/// header, slot table and volume record written, every golden's slots the
/// source volume's slots shared in, every first clone a CoW snapshot.
async fn compose_slab(
    State(state): State<Arc<AppState>>,
    Json(req): Json<ComposeSlabRequest>,
) -> Response {
    use crate::volume::disk::{SlabGolden, SlabVolumeSpec};
    metrics::counter!("stormblock_api_requests_total", "endpoint" => "volumes", "method" => "compose_slab").increment(1);

    if req.goldens.is_empty() {
        return ApiError::bad_request("a composed slab needs at least one golden");
    }
    let role = match crate::drive::slab::SlabRole::parse(&req.role) {
        Some(r) => r,
        None => return ApiError::bad_request(format!("unknown role '{}': system or data", req.role)),
    };
    let placement = match parse_role(&req.placement) {
        Ok(r) => r,
        Err(resp) => return resp,
    };
    let tier = match req.tier.as_deref() {
        None => crate::placement::topology::StorageTier::Hot,
        Some(t) => match super::slabs::parse_tier(t) {
            Some(t) => t,
            None => return ApiError::bad_request(format!("unknown tier '{t}': {}", crate::placement::topology::StorageTier::NAMES)),
        },
    };
    let size = match super::fstemplates::resolve_size(&Some(req.size.clone()), None) {
        Ok(Some(v)) => v,
        Ok(None) => return ApiError::bad_request("a composed slab needs a size"),
        Err(e) => return ApiError::bad_request(e),
    };
    let meta_bytes = match super::fstemplates::resolve_size(&req.meta_size, None) {
        Ok(v) => v,
        Err(e) => return ApiError::bad_request(format!("meta_size: {e}")),
    };

    let vm = state.volume_manager.lock().await;
    let mut goldens = Vec::with_capacity(req.goldens.len());
    for g in &req.goldens {
        let source = match vm.find_volume(&g.volume).await {
            Some(id) => id,
            None => return ApiError::not_found(format!("golden '{}': no volume named {}", g.name, g.volume)),
        };
        let size = match super::fstemplates::resolve_size(&g.size, None) {
            Ok(v) => v,
            Err(e) => return ApiError::bad_request(format!("golden '{}': {e}", g.name)),
        };
        let grow = match g.grow_policy() {
            Ok(p) => p,
            Err(e) => return ApiError::bad_request(e),
        };
        let owner = match g.owner() {
            Ok(o) => o,
            Err(e) => return ApiError::bad_request(e),
        };
        goldens.push(SlabGolden {
            name: g.name.clone(),
            source,
            golden_name: g.golden_name.clone(),
            clone: g.clone.clone(),
            clones: g.clones.clone(),
            template: g.template,
            secret: g.secret,
            size,
            grow,
            owner,
        });
    }

    let spec = SlabVolumeSpec {
        name: req.name.clone(),
        size,
        role,
        tier,
        meta_bytes,
        goldens,
        placement,
    };
    // Laying the slab, stamping its clones and flushing it is I/O: not with
    // the manager held (#418).
    drop(vm);
    let report = match crate::volume::VolumeManager::compose_slab_unlocked(&state.volume_manager, spec).await {
        Ok(r) => r,
        Err(e) => return ApiError::bad_request(format!("failed to compose slab: {e}")),
    };
    match volume_response(&state.volume_manager, VolumeId(report.id)).await {
        Some(volume) => (axum::http::StatusCode::CREATED, Json(ComposeSlabResponse { volume, slab: report })).into_response(),
        None => ApiError::internal("composed slab vanished"),
    }
}

pub fn router(state: Arc<AppState>) -> Router {
    Router::new()
        .route("/", get(list_volumes).post(create_volume_recorded))
        .route("/{id}", get(get_volume_with_creator).delete(delete_volume_forgetting).patch(rename_volume))
        .route("/{id}/resize", axum::routing::patch(resize_volume))
        .route("/{id}/health", get(volume_health))
        .route("/{id}/redundancy", axum::routing::put(set_redundancy))
        .route("/{id}/owner", axum::routing::put(set_owner))
        .route("/{id}/secret", get(get_secret).put(set_secret))
        .route("/{id}/resync", axum::routing::post(resync_volume))
        .route("/{id}/tier", axum::routing::post(retier_volume))
        .route("/{id}/move", get(crate::mgmt::volume_move::get).post(crate::mgmt::volume_move::start).delete(crate::mgmt::volume_move::cancel))
        .route("/{id}/restripe", axum::routing::post(restripe_volume))
        .route("/{id}/seal", axum::routing::post(seal_volume).delete(unseal_volume))
        .route("/{id}/pallet-signature", get(pallet_signature).post(sign_pallet_volume))
        .route("/{id}/digest", get(volume_digest))
        .route("/{id}/provenance", axum::routing::put(put_provenance))
        .route("/{id}/scrub", get(super::scrub::volume_scrub).post(super::scrub::start_volume_scrub))
        .route("/{id}/scrub/repair", axum::routing::post(super::scrub::repair))
        .route("/{id}/scrub/repair-parity", axum::routing::post(super::scrub::start_volume_scrub_repairing_parity))
        .route("/{id}/content", get(volume_content))
        .route("/{id}/legs", get(super::legs::volume_legs))
        .route("/{id}/access", get(get_access).put(set_access))
        .route("/{id}/clone", axum::routing::post(clone_volume_recorded))
        .route("/{id}/lineage", get(volume_lineage))
        .route("/{id}/attach", get(get_attach).post(attach_volume).delete(detach_volume))
        .route("/{id}/ana", get(get_ana).put(set_ana))
        .route("/{id}/mirror", axum::routing::post(crate::mgmt::live_mirror::post).delete(crate::mgmt::live_mirror::delete))
        .route("/unowned", get(unowned_clones))
        .route("/import", get(list_imports).post(start_import))
        .route("/pull", get(crate::mgmt::pull::get_all).post(crate::mgmt::pull::post))
        .route("/pull/{job}", get(crate::mgmt::pull::get_one))
        .route("/import/{id}", get(get_import))
        .route("/{id}/fsck", axum::routing::post(fsck_volume))
        .route("/{id}/legs/clear", axum::routing::post(clear_failed_legs))
        .route("/{id}/files", get(read_volume_file).post(write_volume_files))
        .route("/{id}/cidata", axum::routing::post(write_cidata))
        .route("/snapshots", axum::routing::post(create_snapshot))
        .route("/compose", axum::routing::post(compose_volume))
        .route("/compose/pallet", axum::routing::post(compose_pallet))
        .route("/compose/pallet/jobs/{id}", get(get_compose_pallet_job))
        .route("/compose/disk", axum::routing::post(compose_disk))
        .route("/compose/slab", axum::routing::post(compose_slab))
        .layer(axum::middleware::from_fn(namespace_scope))
        .with_state(state)
}

tokio::task_local! {
    /// The namespace a request's `?namespace=` names (#408): a `{id}` that is
    /// a name is looked for there.
    static REQUEST_NAMESPACE: Option<String>;
}

/// Carries `?namespace=` to [`volume_key`] for every route under
/// `/api/v1/volumes` (#408).
async fn namespace_scope(req: axum::extract::Request, next: axum::middleware::Next) -> Response {
    let ns = req
        .uri()
        .query()
        .and_then(|q| q.split('&').find_map(|kv| kv.strip_prefix("namespace=").map(str::to_string)))
        .filter(|n| !n.is_empty());
    REQUEST_NAMESPACE.scope(ns, next.run(req)).await
}

fn request_namespace() -> Option<String> {
    REQUEST_NAMESPACE.try_with(|n| n.clone()).ok().flatten()
}

#[cfg(test)]
mod compose_slab_request_tests {
    use super::ComposeSlabGoldenRequest;
    use crate::volume::metadata::GrowPolicy;
    use serde_json::json;

    fn golden(v: serde_json::Value) -> Result<ComposeSlabGoldenRequest, serde_json::Error> {
        serde_json::from_value(v)
    }

    /// #692: a golden entry's `grow` is read as a Volume's `spec.grow`; a
    /// field the entry does not know is refused, never dropped.
    #[test]
    fn a_golden_entrys_grow_is_read_and_an_unknown_field_refused() {
        const G: u64 = GrowPolicy::GIB;
        let g = golden(json!({"name": "registry-data", "volume": "v", "grow": {"max": "1T", "step": "8G"}})).unwrap();
        assert_eq!(g.grow_policy().unwrap(), Some(GrowPolicy { max: 1024 * G, step: 8 * G }));
        let g = golden(json!({"name": "d", "volume": "v", "grow": {"max": 32 * G}})).unwrap();
        assert_eq!(g.grow_policy().unwrap(), Some(GrowPolicy { max: 32 * G, step: G }), "a step is 1 GiB unsaid");
        for absent in [json!({"name": "d", "volume": "v"}), json!({"name": "d", "volume": "v", "grow": null})] {
            assert_eq!(golden(absent).unwrap().grow_policy().unwrap(), None);
        }
        let e = golden(json!({"name": "d", "volume": "v", "grow": {"max": "512M"}})).unwrap().grow_policy().unwrap_err();
        assert!(e.contains("golden 'd'") && e.contains("less than one step"), "{e}");
        let e = golden(json!({"name": "d", "volume": "v", "grow": {"max": "1T", "every": 1}})).unwrap().grow_policy().unwrap_err();
        assert!(e.contains("every"), "{e}");
        let e = golden(json!({"name": "d", "volume": "v", "grwo": {"max": "1T"}})).unwrap_err().to_string();
        assert!(e.contains("grwo"), "an unknown field is refused: {e}");
    }

    /// #670: a golden entry's `owner` is read and checked; a partial one or
    /// an unknown key in it is refused, never dropped.
    #[test]
    fn a_golden_entrys_owner_is_read_and_checked() {
        let g = golden(json!({"name": "fastetcd-data", "volume": "v",
            "owner": {"kind": "Service", "namespace": "kube-system", "name": "fastetcd"}})).unwrap();
        let o = g.owner().unwrap().unwrap();
        assert_eq!((o.kind.as_str(), o.namespace.as_str(), o.name.as_str(), o.uid), ("Service", "kube-system", "fastetcd", None));
        assert_eq!(golden(json!({"name": "d", "volume": "v"})).unwrap().owner().unwrap(), None);
        let e = golden(json!({"name": "d", "volume": "v", "owner": {"kind": "Service", "name": " "}})).unwrap().owner().unwrap_err();
        assert!(e.contains("golden 'd'") && e.contains("kind and a name"), "{e}");
        let e = golden(json!({"name": "d", "volume": "v", "owner": {"kind": "Service", "name": "x", "uuid": "u"}})).unwrap_err().to_string();
        assert!(e.contains("uuid"), "an unknown key in owner is refused: {e}");
    }
}
