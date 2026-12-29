//! Management plane — REST API (axum), Prometheus metrics, config.

pub mod api;
pub mod drive_offer;
pub mod hba;
pub mod hotplug;
pub mod auth;
pub mod kubeauth;
pub mod kube_publish;
pub mod kube_goldens;
pub mod kube_raidbench;
pub mod join;
pub mod capacity;
pub mod goldens;
pub mod boot_override;
pub mod config;
pub mod metrics;
pub mod discovery;
pub mod ublk_export;
#[cfg(target_os = "linux")]
pub mod vhost_export;
pub mod debug;
pub mod boot_mounts;
pub mod slab_report;
pub mod storage_layout;
pub mod link;
pub mod replication;
pub mod pull;
pub mod ship;
pub mod drive_busy;
pub mod drive_errors;
pub mod fill;
pub mod grow;
pub mod format_job;
pub mod tls;
pub mod plain;
pub mod boot_listen;
pub mod raid_sets;
pub mod recovery_runs;
pub mod nvme_creds;
pub mod nvme_hosts;
pub mod ana;
pub mod forge;
pub mod forge_trust;
pub mod finder;
pub mod install_config;
pub mod install_plan;
pub mod node_install;
pub mod kernelopt;
pub mod peers;
pub mod live_mirror;
pub mod volume_move;
pub mod backup_creds;
pub mod forge_clients;
pub mod provenance;
pub mod revoked_clients;
pub mod creators;
pub mod namespaces;
pub mod containers;
pub mod rollback;
pub mod stormdist;
#[cfg(feature = "ui")]
pub mod ui;

use std::collections::HashMap;
use std::sync::Arc;

use serde::{Serialize, Deserialize};
use tokio::net::TcpListener;
use uuid::Uuid;

use crate::drive::BlockDevice;
use crate::drive::slab_registry::SlabRegistry;
use crate::raid::{RaidArray, RaidArrayId, RaidLevel};
#[cfg(feature = "iscsi")]
use crate::target::iscsi::IscsiTarget;
use crate::volume::{VolumeManager, GlobalExtentMap};

use config::StormBlockConfig;


/// Information about an opened drive, stored in AppState.
#[derive(Clone)]
pub struct DriveInfo {
    pub device: Arc<dyn BlockDevice>,
    pub path: String,
    /// Where the drive is — failure-domain labels given at registration
    /// (#70). Empty when nobody said.
    pub labels: crate::placement::domain::FailureDomain,
    /// Opened with a DH-HMAC-CHAP secret given for it (#213): reported as
    /// `dhchap: true`. The secret itself is the device's, never kept here.
    pub dhchap: bool,
    /// Its connections are TLS (#822), by a key it was opened with.
    pub tls: bool,
}

/// Information about a RAID array, stored in AppState.
#[derive(Clone)]
pub struct ArrayInfo {
    pub array: Arc<RaidArray>,
    pub level: RaidLevel,
    pub member_count: usize,
    pub capacity_bytes: u64,
    pub stripe_size: u64,
}

/// Protocol for an export entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ExportProtocol {
    Iscsi,
    Nvmeof,
}

/// This node's name, as everything that places or attaches a volume sees it.
///
/// Order: the config, then `$STORMBLOCK_NODE`, then `$HOSTNAME`, then the
/// **kernel's** hostname, then `localhost`.
///
/// The kernel's own name is the one that was missing, and its absence is not
/// cosmetic: a workload started by an init system rather than a shell has no
/// `HOSTNAME` in its environment — nothing exports it but a login shell — so a
/// stormblock started as PID 1's child called itself `localhost` on a node
/// named `storm-2c91b3`. Every local attach then failed with "ublk is a local
/// device: this node is \"localhost\", the attach is for \"storm-2c91b3\"",
/// which reads as a transport problem and is an identity problem.
pub fn local_node_name(config: &crate::mgmt::config::StormBlockConfig) -> String {
    config
        .management
        .node_name
        .clone()
        .or_else(|| std::env::var("STORMBLOCK_NODE").ok())
        .or_else(|| std::env::var("HOSTNAME").ok())
        .or_else(kernel_hostname)
        .unwrap_or_else(|| "localhost".to_string())
}

/// What `uname -n` reports, read where the kernel keeps it.
///
/// `/proc/sys/kernel/hostname` rather than `gethostname(2)` so this needs no
/// libc and works the same on every platform that has procfs; a system without
/// one simply falls through to the next answer.
fn kernel_hostname() -> Option<String> {
    let name = std::fs::read_to_string("/proc/sys/kernel/hostname").ok()?;
    let name = name.trim();
    // A container that has not set one reports the empty string or
    // "localhost"; neither is an identity, and taking one would hide the
    // problem rather than fix it.
    if name.is_empty() || name == "localhost" || name == "(none)" {
        return None;
    }
    Some(name.to_string())
}

impl std::fmt::Display for ExportProtocol {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ExportProtocol::Iscsi => write!(f, "iscsi"),
            ExportProtocol::Nvmeof => write!(f, "nvmeof"),
        }
    }
}

/// Status of an export entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExportStatus {
    Active,
    PendingRestart,
}

/// A volume-to-target export mapping.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExportEntry {
    pub id: Uuid,
    pub volume_id: Uuid,
    pub protocol: ExportProtocol,
    pub target_id: String,
    pub status: ExportStatus,
    /// LUN this volume was given on the iSCSI target. An initiator needs it to
    /// address the right volume once more than one is exported (#24).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lun_id: Option<u64>,
    /// Namespace ID on the NVMe-oF target, for `nvmeof` exports.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub nsid: Option<u32>,
    /// The host this export serves, and its own subsystem (#210). `None`:
    /// the shared subsystem.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_nqn: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subsystem: Option<String>,
    /// Made by `/serve/v1` (#217): served on a portal of its own by the
    /// serving layer's reconciler, and by nothing else. Every other export
    /// (`/api/v1/exports`, the UI) is the engine's, on its own listener with
    /// its own host policy, and the reconciler never touches it. An entry
    /// written before this field is recognised by its name
    /// (`serve::wiring::serve_owned`).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub serve: bool,
}

/// Backing type for a dynamically-created LUN.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum LunBacking {
    File { path: String, size: Option<String> },
    Device { path: String },
    Raid { array_id: RaidArrayId },
    /// A thin/CoW volume from the GEM, exported as a LUN (#22). This is the
    /// backing the registry model uses — one clone per consumer.
    Volume { volume_id: Uuid },
}

/// A LUN entry tracked by the management plane.
pub struct LunEntry {
    pub lun_id: u64,
    pub backing: LunBacking,
    pub readonly: bool,
    pub device: Arc<dyn BlockDevice>,
}

/// The persisted form of a LUN entry — everything needed to re-open the
/// backing device on startup. The live `Arc<dyn BlockDevice>` is rebuilt.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PersistedLun {
    pub lun_id: u64,
    pub backing: LunBacking,
    #[serde(default)]
    pub readonly: bool,
}

/// Shared application state for the management API.
/// What `serve` knows about giving a volume its own subsystem.
#[derive(Clone)]
pub struct PerVolumeServing {
    /// `nqn.2026-08.lo.storm`, to which `:vol-<uuid>` is appended. The volume
    /// GUID *is* the address (#98, #99).
    pub nqn_prefix: String,
    pub portal_base: u16,
    pub portal_span: u16,
    /// The same reactor the rest of the data path runs on — a subsystem
    /// started here must not bring its own thread pool.
    pub reactor: std::sync::Arc<crate::target::reactor::ReactorPool>,
    /// The serving layer, whose one NVMe/TCP listener every per-volume
    /// subsystem is served on (#188): a claim's subsystem goes there too,
    /// never on a listener of its own (#98, #99). Weak: the context holds
    /// this state.
    pub serve: std::sync::Weak<crate::serve::ctx::ServeContext>,
}

/// One volume served as its own subsystem, on the serve listener (#98).
pub struct VolumeSubsystem {
    pub nqn: String,
    pub port: u16,
    /// The listener's target, to withdraw the subsystem from.
    pub target: Arc<crate::target::nvmeof::NvmeofTarget>,
    /// The subsystem, so who may connect can be changed after it started
    /// (#210).
    pub sub: Arc<crate::target::nvmeof::Subsystem>,
}

pub struct AppState {
    pub drives: tokio::sync::RwLock<Vec<DriveInfo>>,
    pub arrays: tokio::sync::RwLock<HashMap<RaidArrayId, ArrayInfo>>,
    /// Hot spares for the RAID sets, by pool (#252).
    pub spares: Arc<crate::raid::spares::SparePool>,
    /// Behind an `Arc` so work that outlives a request can hold it.
    pub volume_manager: Arc<crate::lockwatch::TrackedMutex<VolumeManager>>,
    /// Which volumes exist, read without `volume_manager`'s lock (#358).
    pub volume_presence: crate::volume::VolumePresence,
    /// What the volume listing reads without `volume_manager`'s lock (#364).
    pub volume_catalog: crate::volume::catalog::CatalogCell,
    /// Published API volume rows; HTTP readers never enter the engine locks.
    pub volume_read_table: api::volumes::ReadTable,
    /// The content-addressed blob store (#732), opened on first use.
    pub blobs: tokio::sync::Mutex<Option<Arc<crate::blobs::BlobStore>>>,
    /// Container images, layers and roots (#877).
    pub containers: containers::Store,
    pub exports: tokio::sync::RwLock<Vec<ExportEntry>>,
    pub slab_registry: Arc<crate::lockwatch::TrackedRwLock<SlabRegistry>>,
    pub gem: Arc<crate::lockwatch::TrackedRwLock<GlobalExtentMap>>,
    /// Control-plane state behind the /v1 CSI contract surface.
    /// Tracked (#571): a stall names its holder, as the manager's does.
    pub v1: crate::lockwatch::TrackedMutex<api::v1::V1State>,
    /// StormFS chunk ownership, map versions and version pins (#49, #50).
    /// Taken **before** the volume manager wherever both are needed.
    #[cfg(feature = "stormfs-data")]
    pub stormfs: tokio::sync::Mutex<api::stormfs::StormFsState>,
    /// Where each volume is served as a subsystem of its own: volume id ->
    /// (NQN, port).
    ///
    /// A per-volume subsystem is self-describing — the NQN contains the volume
    /// uuid, so there is no namespace number to go stale and a deleted volume
    /// stops answering rather than resolving to a stranger. It is also the
    /// only form that can express a volume whose legs are in several places,
    /// which is what NVMe multipath is: one subsystem, several portals
    /// (#98).
    ///
    /// Written by the reconciler and by a claim (`ensure_volume_subsystem`),
    /// both on the serve listener, and read by the claim so a consumer is
    /// told the address that names its volume.
    pub nvme_portals: tokio::sync::RwLock<HashMap<uuid::Uuid, (String, u16)>>,
    /// How to serve a volume as a subsystem of its own, published by `serve`
    /// at startup because the settings live in its config and the API cannot
    /// see them.
    ///
    /// `None` when nothing is serving — the API then has no way to start a
    /// subsystem, and an unnamed claim is answered with no address (#98:
    /// the shared subsystem is never how a claim is served).
    pub per_volume: tokio::sync::RwLock<Option<PerVolumeServing>>,
    /// Subsystems this side started, kept alive. Dropping the handle stops the
    /// listener, so a volume stops answering when its entry goes.
    pub volume_subsystems: tokio::sync::Mutex<HashMap<uuid::Uuid, VolumeSubsystem>>,
    /// How long a freshly claimed clone is protected from being released by
    /// the next claim. See `api::synonyms` — a machine claims twice per boot
    /// and the first clone is still attached when the second arrives.
    ///
    /// Held here rather than read from the environment because a process-wide
    /// setting cannot be varied per instance, and two tests exercising the two
    /// sides of this would clobber each other.
    pub claim_grace: std::time::Duration,
    /// The serving runtime, when this node serves volumes (#60). Unset only
    /// when it was deliberately turned off or could not be built — the router
    /// mounts `/serve/v1` whenever it is here, so no profile has to remember
    /// to.
    ///
    /// A `OnceLock` rather than a plain field because `ServeContext` holds an
    /// `Arc<AppState>` of its own: the state has to exist before the context
    /// can be built, so the context is put back afterwards. That is a
    /// reference cycle and neither side is ever dropped — which is what a
    /// process that serves until it is killed wants anyway, but it is a cycle
    /// and worth saying so.
    pub serve: std::sync::OnceLock<Arc<crate::serve::ctx::ServeContext>>,
    /// The management listener's TLS, once it is listening with TLS configured.
    pub mgmt_tls: std::sync::OnceLock<Arc<tls::Reloader>>,
    /// Whether `[management] boot_listen` is bound (#524).
    pub boot_listening: std::sync::atomic::AtomicBool,
    /// `stormblock-state`, where the data directory is captured: set by
    /// `adopt-ublk` (#291: a release ticket reaches the next boot through it).
    pub state_store: std::sync::OnceLock<Arc<crate::state::StateStore>>,
    /// Stable names that point at volumes, and can be re-pointed at a new
    /// version. Persisted as `<data_dir>/synonyms.json`; kept apart from the
    /// volume because a volume is extents and a synonym is a binding.
    pub synonyms: tokio::sync::RwLock<crate::volume::SynonymStore>,
    /// Preformatted filesystem templates — mkfs once, clone forever (#38).
    pub fstemplates: Arc<tokio::sync::Mutex<crate::fs::TemplateStore>>,
    /// Live per-volume ublk exports for the local CSI fast path.
    /// Tracked (#571), like `v1`.
    pub ublk_exports: crate::lockwatch::TrackedMutex<ublk_export::UblkExportManager>,
    /// vhost-user-blk sockets for VMMs on this node (#82).
    #[cfg(target_os = "linux")]
    pub vhost_exports: tokio::sync::Mutex<vhost_export::VhostExports>,
    /// Volume moves, live and finished (#20). Kept so a move interrupted
    /// between its copy and its commit is still nameable after a restart —
    /// otherwise a crash there leaves two volumes and no record of which is
    /// which.
    pub moves: tokio::sync::RwLock<HashMap<Uuid, crate::volume::relocate::VolumeMove>>,
    /// Where persisted management state lives, when there is anywhere.
    pub data_dir: Option<std::path::PathBuf>,
    /// What a caller must present. Resolved at startup by
    /// `start_management_server` (config, environment, token file, or minted)
    /// and read on every request by `auth::require_token`.
    ///
    /// Seeded from the config alone so that a router built in-process — a
    /// test, an embedder — enforces a token the moment one is configured, and
    /// a `RwLock` rather than a `OnceLock` because startup then replaces it
    /// with the resolved answer, which may include a token no config names.
    auth: std::sync::RwLock<Arc<crate::serve::api::AuthConfig>>,
    /// Pallet name → drives it should be on (#56). Persisted as
    /// `<data_dir>/pallet_mirrors.json`; the drives carry no record of it.
    pub pallet_mirrors: tokio::sync::RwLock<HashMap<String, u8>>,
    /// Extents of this node's volumes still on a flow-over source (the
    /// appliance's slab), for `/api/v1/health` (#260). -1 when this engine
    /// runs no flow-over; 0 once it has finished. An atomic so the open probe
    /// never waits on the extent map the flow-over is holding.
    pub flow_over_remaining: Arc<std::sync::atomic::AtomicI64>,
    /// Why the flow-over stopped short, when it did (#172): the destination
    /// full, or extents that would not move. Said in health until the next
    /// boot.
    pub flow_over_stalled: Arc<std::sync::Mutex<Option<String>>>,
    /// The paths this engine opened its slabs from (`--slab`, or the
    /// handover record's): where a staged release's boot pallet goes is the
    /// one among them that carries a node layout (#122).
    pub slab_paths: tokio::sync::RwLock<Vec<String>>,
    /// The disks those slabs were opened from, as this engine holds them —
    /// on a network-booted node the claimed clone's `nvme-tcp://` namespace
    /// (#314). Not drives: nothing is placed on them through `drives`. The
    /// pallet reads list and verify the pallets on them; no pallet verb
    /// writes to them (a boot clone is shared with the appliance's lineage).
    pub boot_disks: tokio::sync::RwLock<Vec<DriveInfo>>,
    /// Where the slabs are, for health (#322): the last answer and when.
    pub slab_report: std::sync::Mutex<Option<(std::time::Instant, slab_report::SlabReport)>>,
    /// The release being staged on this node, if any (#122).
    pub stage_job: tokio::sync::Mutex<Option<crate::mgmt::api::releases::StageJob>>,
    /// Drives being emptied so they can be pulled (#70 item 3).
    pub drains: tokio::sync::RwLock<crate::drain::Drains>,
    /// Volume moves onto a named slab, drive or array (#426).
    pub volume_moves: crate::mgmt::volume_move::Moves,
    /// The pool's rebalance, the last one run (#154).
    pub rebalance: tokio::sync::Mutex<crate::rebalance::Rebalance>,
    /// Per-volume rebuilds after a drive fails (#146).
    pub rebuilds: Arc<crate::rebuild::Rebuilds>,
    /// Each mounted volume's fill, conditions and grows (#690).
    pub fill: std::sync::Mutex<fill::Fill>,
    /// Disk images being imported into goldens.
    pub imports: tokio::sync::RwLock<crate::image::import::Imports>,
    /// Who made each volume, synonym and host record (#422).
    pub creators: std::sync::Mutex<creators::Creators>,
    /// Per-node backup credentials this engine minted as a store (#693).
    pub backup_creds: std::sync::Mutex<backup_creds::BackupCreds>,
    /// Named forge client certificates seen, and when each was last used
    /// (#772).
    pub forge_clients: std::sync::Mutex<forge_clients::ForgeClients>,
    /// Each sealed volume's sealer and builder's provenance (#816).
    pub provenance: std::sync::Mutex<provenance::Store>,
    /// Node-CA client certificates revoked by the live list (#773).
    pub revoked_clients: revoked_clients::RevokedClients,
    /// Peers' volumes attached here as ublk devices (#328).
    pub peer_attaches: tokio::sync::Mutex<peers::PeerAttaches>,
    /// The cluster's Nodes as fabric peers, as last listed (#520).
    pub fabric_nodes: tokio::sync::Mutex<peers::NodePeers>,
    /// What each namespace may hold (#408), `quotas.json`.
    pub quotas: std::sync::Mutex<namespaces::Quotas>,
    /// What each drive opened on this node held when it was opened (#154),
    /// by path: ours (adopted), blank or foreign (offered).
    pub drive_offers: std::sync::Mutex<HashMap<String, drive_offer::Offer>>,
    /// Latest pool-pressure sample, kept current by the watcher (#18).
    pub pool_pressure: Option<std::sync::Arc<tokio::sync::RwLock<Option<crate::volume::pressure::PressureStatus>>>>,
    pub config: StormBlockConfig,
    /// Node/cluster discovery. `None` when it could not be started (for
    /// example a network without multicast) — the node still serves its own
    /// volumes, it just cannot see peers.
    pub discovery: Option<Arc<discovery::Discovery>>,
    /// The background eraser (#286): overwrites freed slots before they are
    /// reused. Started by [`AppState::start_eraser`].
    pub eraser: Arc<crate::volume::erase::Eraser>,
    /// Tells the digester to check the goldens that arrived with a digest
    /// (#384): a finished flow-over or stage, or a start with neither.
    pub digest_check: Arc<tokio::sync::Notify>,
    /// The scrub (#160): a weekly, throttled read of every redundant volume.
    pub scrubber: Arc<crate::scrub::Scrubber>,
    /// The apiserver a destructive call's Kubernetes bearer is reviewed
    /// against (#274); `None` refuses such bearers.
    pub kube_auth: Option<Arc<kubeauth::KubeAuth>>,
    /// Where destructive calls are recorded (#274).
    pub audit_log: Option<std::path::PathBuf>,
    /// Most recent extent-GC pass, when the background collector is running.
    pub last_gc: Option<Arc<tokio::sync::RwLock<Option<crate::volume::gc::GcSummary>>>>,
    /// Why the volume records were last not written, while they are not
    /// (#428): health reads it with no manager lock, the collector pauses on
    /// it.
    pub durability: Arc<std::sync::Mutex<Option<String>>>,
    /// Last complete metadata durability report. HTTP reads only this copy;
    /// a detached refresh may wait for the manager without delaying a reader.
    pub durability_report: std::sync::Mutex<Option<(Option<String>, Vec<crate::volume::MetadataPressure>)>>,
    pub durability_refreshing: std::sync::atomic::AtomicBool,
    pub durability_refreshed_at: std::sync::Mutex<Option<std::time::Instant>>,
    #[cfg(feature = "iscsi")]
    pub iscsi_target: tokio::sync::RwLock<Option<Arc<IscsiTarget>>>,
    /// Live NVMe-oF target, so exports can add namespaces at runtime (#26).
    pub nvmeof_target: tokio::sync::RwLock<Option<Arc<crate::target::nvmeof::NvmeofTarget>>>,
    /// Per-host NVMe subsystems and who may reach them (#210).
    pub nvme_hosts: tokio::sync::Mutex<nvme_hosts::NvmeHosts>,
    /// What each host proves itself with (#822).
    pub nvme_creds: nvme_creds::NvmeCreds,
    /// The volume listing's state generation (#218): (the last fingerprint
    /// of what the listing reports that a persist does not move, how many
    /// times it has changed). The listing's `generation` is the volume
    /// manager's plus that count.
    pub listing_state: std::sync::Mutex<(u64, u64)>,
    /// The `[nvmeof]` settings in force: `--config`'s, or the forge settings
    /// this node keeps (#272). Read through [`AppState::nvmeof_settings`],
    /// never `config.nvmeof`, which is only what the file said at start.
    pub nvmeof_settings: std::sync::RwLock<Option<config::NvmeofExportConfig>>,
    /// Who set up the shared target, for `/api/v1/forge` (#272).
    pub forge: tokio::sync::Mutex<forge::Forge>,
    /// Live LUN table, keyed by LUN ID for O(1) lookup at thousands of
    /// LUNs (#24).
    #[cfg(feature = "iscsi")]
    pub lun_entries: tokio::sync::RwLock<HashMap<u64, LunEntry>>,
    /// Writes `luns.json` behind attaches and detaches (#134).
    #[cfg(feature = "iscsi")]
    pub luns_writer: std::sync::OnceLock<Arc<crate::mgmt::api::luns::LunsWriter>>,
    #[cfg(feature = "cluster")]
    pub cluster: std::sync::OnceLock<Arc<crate::cluster::ClusterManager>>,
}

impl AppState {
    /// Every drive this engine reports (#133): those opened as drives, then
    /// the disks the node's own slabs were opened from (`boot_disks`), which
    /// are its system disk. Each once; `true` marks a system disk.
    pub async fn listed_drives(&self) -> Vec<(DriveInfo, bool)> {
        let mut out: Vec<(DriveInfo, bool)> = self.drives.read().await.iter().map(|d| (d.clone(), false)).collect();
        for d in self.boot_disks.read().await.iter() {
            let uuid = d.device.id().uuid;
            if !out.iter().any(|(o, _)| o.path == d.path || o.device.id().uuid == uuid) {
                out.push((d.clone(), true));
            }
        }
        out
    }

    /// The path of the system disk `id` (uuid or path) names, when it is one
    /// and was not opened as a drive (#133): the drive API reads it and
    /// changes nothing on it.
    pub async fn system_disk(&self, id: &str) -> Option<String> {
        self.listed_drives()
            .await
            .into_iter()
            .find(|(d, system)| *system && (d.path == id || d.device.id().uuid.to_string() == id))
            .map(|(d, _)| d.path)
    }

    /// The `[nvmeof]` settings in force (#272).
    pub fn nvmeof_settings(&self) -> Option<config::NvmeofExportConfig> {
        self.nvmeof_settings.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// This node's name in the /v1 surface and in discovery beacons.
    pub fn local_node_name(&self) -> String {
        local_node_name(&self.config)
    }

    /// What a caller must present, as of now.
    /// The scheme this node's API is reached at now: what it serves, not what
    /// is configured (a pair may not be there yet, #483).
    pub fn api_scheme(&self) -> &'static str {
        // While callers move (#525), a URL handed out must work for one who
        // has not: it may reach this node in plain, and is counted if it does.
        if self.config.management.tls_optional() {
            return "http";
        }
        let tls = match self.mgmt_tls.get() {
            Some(r) => r.serving_tls(),
            None => self.config.management.tls_cert.is_some(),
        };
        if tls { "https" } else { "http" }
    }

    /// This node's management API, for a caller that reached it as `reached`
    /// (a `Host` header, or an address): the advertised host when one is set,
    /// the listener's port, whichever port the caller asked on (#524).
    pub fn management_url(&self, reached: Option<&str>) -> Option<String> {
        let m = &self.config.management;
        let port = m.listen_addr.rsplit_once(':').map(|(_, p)| p).unwrap_or("9090");
        let host = m.advertised_host().or_else(|| reached.and_then(host_of))?;
        let host = if host.contains(':') && !host.starts_with('[') { format!("[{host}]") } else { host };
        Some(format!("{}://{host}:{port}", self.api_scheme()))
    }

    pub fn auth(&self) -> Arc<crate::serve::api::AuthConfig> {
        // A poisoned lock here would mean a panic while swapping the token at
        // startup; the token itself is still whatever was in there, and
        // failing every request over it would be a worse answer than serving
        // with the credential that is in force.
        match self.auth.read() {
            Ok(g) => g.clone(),
            Err(p) => p.into_inner().clone(),
        }
    }

    /// Put the resolved credential in force. Called once, at startup, before
    /// the listener binds.
    pub fn set_auth(&self, auth: crate::serve::api::AuthConfig) {
        match self.auth.write() {
            Ok(mut g) => *g = Arc::new(auth),
            Err(p) => *p.into_inner() = Arc::new(auth),
        }
    }

    /// Secure delete (#286): put the node's erase level (`[erase] default`)
    /// on every local slab and start the eraser. The daemon and `adopt-ublk`
    /// call it; a node that never does frees as before #286, and a slot
    /// already marked waits on its slab until an engine that does opens it.
    pub async fn start_eraser(&self) {
        let level = self.config.erase.default;
        self.slab_registry.write().await.set_erase_default(level);
        let pending = self.slab_registry.read().await.erasing_slots();
        tracing::info!("secure delete: freed slots are overwritten ({level}); {pending} waiting");
        self.eraser.spawn();
    }

    /// The digester (#384): digests what is sealed here, checks what came
    /// with a digest when [`check_goldens`](Self::check_goldens) says so.
    pub fn start_digests(&self) {
        crate::volume::digest::spawn(self.volume_manager.clone(), self.digest_check.clone());
    }

    /// The scrubber (#160), on its schedule.
    pub fn start_scrub(self: &Arc<Self>) {
        let s = self.scrubber.clone();
        s.spawn(self);
        crate::scrub::spawn_sums_upkeep(&self.slab_registry);
        if self.config.scrub.enabled {
            tracing::info!(
                "scrub: every redundant volume read once in {} day(s), at {} % of the drives' time",
                self.config.scrub.period_days, self.config.scrub.duty_percent
            );
        }
    }

    /// Check this node's goldens against their digests, in the background.
    pub fn check_goldens(&self) {
        self.digest_check.notify_one();
    }

    /// Whether this node requires a credential — reported by `/api/v1/health`
    /// so a fleet can be asked which of its nodes are open (#107).
    pub fn auth_enforced(&self) -> bool {
        self.auth().api_token.is_some()
    }

    pub fn new(
        config: StormBlockConfig,
        mut volume_manager: VolumeManager,
        slab_registry: Arc<crate::lockwatch::TrackedRwLock<SlabRegistry>>,
        gem: Arc<crate::lockwatch::TrackedRwLock<GlobalExtentMap>>,
    ) -> Self {
        // Erasure coding, off until the rollback gate is met (#159).
        volume_manager.set_erasure_coding(config.redundancy.erasure_coding);
        // NSIDs are never handed out twice, across restarts too (#96): the
        // high-water marks live in the data directory.
        if let Some(dir) = config.management.data_dir.as_ref() {
            crate::target::nvmeof::nsid::load(std::path::Path::new(dir).join("nsid_high.json"));
        }
        // The node's own rungs sit under every slab's failure domain, so a
        // policy that spreads at `rack` has something to compare (#72).
        if !config.management.topology.is_empty() {
            let chain = crate::placement::domain::FailureDomain::from_labels(
                config.management.topology.iter().map(|(k, v)| (k.clone(), v.clone())),
            );
            match slab_registry.try_write() {
                Ok(mut reg) => reg.set_node_labels(chain),
                Err(_) => tracing::warn!("slab registry busy at startup; node topology labels not applied"),
            }
        }
        let holds = volume_manager.holds();
        let volume_presence = volume_manager.presence();
        let durability = volume_manager.durability_handle();
        // The API's manager: its persists inside a request are made after
        // the request releases it (#364).
        volume_manager.mark_shared();
        volume_manager.publish_catalog();
        let volume_catalog = volume_manager.catalog_cell();
        // Before any target serves: a volume this node was told is not to be
        // used through it must not answer optimized after a restart (#83).
        ana::load(&config);
        // Where each volume with a placement target may live (#426): before
        // anything allocates for it.
        if let Some(dir) = config.management.data_dir.as_ref() {
            crate::volume::target::load(std::path::Path::new(dir));
        }
        let nvmeof_settings = config.nvmeof.clone();
        let nvme_creds = nvme_creds::NvmeCreds::load(config.management.data_dir.as_deref().map(std::path::Path::new));
        nvme_creds.set_rules(crate::target::nvmeof::access::Rules {
            require_dhchap: config.nvmeof.as_ref().is_some_and(|n| n.require_dhchap),
            require_tls: config.nvmeof.as_ref().is_some_and(|n| n.require_tls),
            profile: config.management.crypto_profile,
        });
        let volume_manager = Arc::new(crate::lockwatch::TrackedMutex::new(volume_manager));
        let rebuilds = crate::rebuild::Rebuilds::new(volume_manager.clone(), &config.rebuild);
        let slab_registry_for_eraser = slab_registry.clone();
        AppState {
            drives: tokio::sync::RwLock::new(Vec::new()),
            arrays: tokio::sync::RwLock::new(HashMap::new()),
            spares: crate::raid::spares::SparePool::new(),
            flow_over_remaining: Arc::new(std::sync::atomic::AtomicI64::new(-1)),
            flow_over_stalled: Arc::new(std::sync::Mutex::new(None)),
            slab_paths: Default::default(),
            boot_disks: tokio::sync::RwLock::new(Vec::new()),
            slab_report: std::sync::Mutex::new(None),
            stage_job: Default::default(),
            volume_manager,
            volume_presence,
            volume_catalog,
            volume_read_table: api::volumes::ReadTable::default(),
            blobs: tokio::sync::Mutex::new(None),
            containers: containers::Store::load(config.management.data_dir.as_deref().map(std::path::Path::new)),
            exports: tokio::sync::RwLock::new(Vec::new()),
            slab_registry,
            gem,
            v1: crate::lockwatch::TrackedMutex::new(api::v1::V1State::from_config(&config)),
            #[cfg(feature = "stormfs-data")]
            stormfs: tokio::sync::Mutex::new(match config.management.data_dir.as_ref() {
                Some(dir) => api::stormfs::StormFsState::load(std::path::Path::new(dir)),
                None => api::stormfs::StormFsState::default(),
            }),
            nvme_portals: tokio::sync::RwLock::new(HashMap::new()),
            per_volume: tokio::sync::RwLock::new(None),
            volume_subsystems: tokio::sync::Mutex::new(HashMap::new()),
            claim_grace: std::time::Duration::from_secs(
                std::env::var("STORMBLOCK_CLAIM_GRACE_SECS")
                    .ok()
                    .and_then(|v| v.parse().ok())
                    .unwrap_or(600),
            ),
            fstemplates: Arc::new(tokio::sync::Mutex::new(
                match config.management.data_dir.as_ref() {
                    Some(dir) => crate::fs::TemplateStore::load(std::path::Path::new(dir)),
                    // No data dir means nothing survives a restart anyway; a
                    // template that outlived its store would be unreachable.
                    None => crate::fs::TemplateStore::in_memory(),
                },
            )),
            synonyms: tokio::sync::RwLock::new(match config.management.data_dir.as_ref() {
                Some(dir) => crate::volume::SynonymStore::load(std::path::Path::new(dir)),
                // A name that does not survive a restart is worse than no
                // name: something would resolve it once and never again.
                None => crate::volume::SynonymStore::in_memory(),
            }),
            ublk_exports: crate::lockwatch::TrackedMutex::new(ublk_export::UblkExportManager::new().with_holds(holds.clone())),
            #[cfg(target_os = "linux")]
            vhost_exports: tokio::sync::Mutex::new(vhost_export::VhostExports::new(
                config.management.data_dir.as_deref().map(std::path::Path::new),
                holds,
            )),
            moves: tokio::sync::RwLock::new(match config.management.data_dir.as_ref() {
                Some(dir) => api::moves::load(std::path::Path::new(dir)),
                None => HashMap::new(),
            }),
            data_dir: config.management.data_dir.as_ref().map(std::path::PathBuf::from),
            auth: std::sync::RwLock::new(Arc::new(crate::serve::api::AuthConfig {
                api_token: config.management.api_token.clone(),
                admin_token: config.management.admin_token.clone(),
                audit_only: false,
            })),
            pallet_mirrors: tokio::sync::RwLock::new(match config.management.data_dir.as_ref() {
                Some(dir) => api::pallets::load_mirrors(std::path::Path::new(dir)),
                None => HashMap::new(),
            }),
            drains: tokio::sync::RwLock::new(crate::drain::Drains::default()),
            volume_moves: Default::default(),
            rebalance: tokio::sync::Mutex::new(crate::rebalance::Rebalance::default()),
            rebuilds,
            fill: Default::default(),
            imports: tokio::sync::RwLock::new(crate::image::import::Imports::default()),
            drive_offers: std::sync::Mutex::new(HashMap::new()),
            creators: std::sync::Mutex::new(creators::Creators::load(
                config.management.data_dir.as_deref().map(std::path::Path::new),
            )),
            backup_creds: std::sync::Mutex::new(backup_creds::BackupCreds::load(
                config.management.data_dir.as_deref().map(std::path::Path::new),
            )),
            forge_clients: std::sync::Mutex::new(forge_clients::ForgeClients::load(
                config.management.data_dir.as_deref().map(std::path::Path::new),
            )),
            provenance: std::sync::Mutex::new(provenance::Store::load(
                config.management.data_dir.as_deref().map(std::path::Path::new),
            )),
            revoked_clients: Default::default(),
            peer_attaches: tokio::sync::Mutex::new(peers::PeerAttaches::load(
                config.management.data_dir.as_deref().map(std::path::Path::new),
            )),
            fabric_nodes: tokio::sync::Mutex::new(peers::NodePeers::default()),
            quotas: std::sync::Mutex::new(namespaces::Quotas::load(
                config.management.data_dir.as_deref().map(std::path::Path::new),
            )),
            serve: std::sync::OnceLock::new(),
            mgmt_tls: std::sync::OnceLock::new(),
            boot_listening: std::sync::atomic::AtomicBool::new(false),
            state_store: std::sync::OnceLock::new(),
            pool_pressure: None,
            kube_auth: kubeauth::KubeAuth::from_config(config.management.kubernetes.as_ref()).map(Arc::new),
            audit_log: config
                .management
                .audit_log
                .clone()
                .map(std::path::PathBuf::from)
                .or_else(|| config.management.data_dir.as_ref().map(|d| std::path::Path::new(d).join("audit.log"))),
            digest_check: Arc::new(tokio::sync::Notify::new()),
            scrubber: crate::scrub::Scrubber::new(config.management.data_dir.as_deref().map(std::path::Path::new)),
            eraser: crate::volume::erase::Eraser::new(
                slab_registry_for_eraser,
                config.management.data_dir.as_ref().map(std::path::PathBuf::from),
            ),
            config,
            discovery: None,
            last_gc: None,
            durability,
            durability_report: std::sync::Mutex::new(None),
            durability_refreshing: std::sync::atomic::AtomicBool::new(false),
            durability_refreshed_at: std::sync::Mutex::new(None),
            #[cfg(feature = "iscsi")]
            iscsi_target: tokio::sync::RwLock::new(None),
            nvmeof_target: tokio::sync::RwLock::new(None),
            nvme_hosts: tokio::sync::Mutex::new(nvme_hosts::NvmeHosts::default()),
            nvme_creds,
            listing_state: std::sync::Mutex::new((0, 0)),
            nvmeof_settings: std::sync::RwLock::new(nvmeof_settings),
            forge: tokio::sync::Mutex::new(forge::Forge::default()),
            #[cfg(feature = "iscsi")]
            lun_entries: tokio::sync::RwLock::new(HashMap::new()),
            #[cfg(feature = "iscsi")]
            luns_writer: std::sync::OnceLock::new(),
            #[cfg(feature = "cluster")]
            cluster: std::sync::OnceLock::new(),
        }
    }
}

/// The host of a `Host` header: `forge:9089` → `forge`, `[fd00::1]:9089` →
/// `[fd00::1]`.
fn host_of(reached: &str) -> Option<String> {
    let reached = reached.trim();
    let host = match reached.rsplit_once(':') {
        Some((h, p)) if !p.contains(']') && (!h.contains(':') || h.ends_with(']')) => h,
        _ => reached,
    };
    (!host.is_empty()).then(|| host.to_string())
}

/// A TLS connection's first byte: a handshake record (#525).
const TLS_HANDSHAKE: u8 = 0x16;
/// How long a connection may say nothing before `tls_mode = "optional"` can
/// tell what it speaks.
const FIRST_BYTE_WAIT: std::time::Duration = std::time::Duration::from_secs(30);

/// Serve `router` over TLS on `listener` (#203). Each connection takes the
/// reloader's current acceptor; a client certificate the node CA verified is
/// put on every request of that connection as [`tls::ClientCert`].
pub async fn serve_tls(
    listener: TcpListener,
    router: axum::Router,
    reloader: Arc<tls::Reloader>,
) -> anyhow::Result<()> {
    // Files are also looked at with no connection arriving (#483): plain
    // connections end when a pair appears, and health says what is missing.
    let mut tick = tokio::time::interval(reloader.check_every().max(std::time::Duration::from_millis(100)));
    let mut looking: Option<tokio::task::JoinHandle<()>> = None;
    loop {
        let (tcp_stream, peer) = tokio::select! {
            r = listener.accept() => r?,
            _ = tick.tick() => {
                // Off the runtime: on a node the files are on a volume this
                // engine serves. One look at a time, however long it takes.
                if looking.as_ref().is_none_or(|h| h.is_finished()) {
                    let r = reloader.clone();
                    looking = Some(tokio::task::spawn_blocking(move || r.refresh()));
                }
                continue;
            }
        };
        // In this order: a change right after the acceptor still ends it.
        let until = reloader.watch_judged();
        let accepted = reloader.acceptor();
        let app = router.clone();
        let optional = reloader.optional();
        let tally = reloader.plain();
        let rejudge = reloader.clone();
        tokio::spawn(async move {
            let Some((acceptor, classifier)) = accepted else {
                // No pair yet (#483): plain, until there is one.
                let io = hyper_util::rt::TokioIo::new(tcp_stream);
                serve_connection(io, app, peer, None, Some(tally), until, None).await;
                return;
            };
            if optional {
                // Here, not in the accept loop, so that a caller saying nothing
                // waits alone; and bounded, or it holds its fd for good (#510).
                let mut first = [0u8; 1];
                match tokio::time::timeout(FIRST_BYTE_WAIT, tcp_stream.peek(&mut first)).await {
                    Ok(Ok(1)) if first[0] == TLS_HANDSHAKE => {}
                    Ok(Ok(1)) => {
                        let io = hyper_util::rt::TokioIo::new(tcp_stream);
                        serve_connection(io, app, peer, None, Some(tally), until, None).await;
                        return;
                    }
                    _ => return,
                }
            }
            let tls_stream = match acceptor.accept(tcp_stream).await {
                Ok(s) => s,
                Err(e) => {
                    tracing::debug!("TLS handshake failed: {e}");
                    return;
                }
            };
            let cert = tls::client_cert(&tls_stream, &classifier);
            // Kept across a reload of the TLS files while its certificate
            // proves what it proved (#666): stormcert's PUT of forge trust
            // rewrites client-ca.crt and its next request came on a pooled
            // connection the reload had just ended (reset, no close_notify).
            let chain: Vec<rustls::pki_types::CertificateDer<'static>> = tls_stream
                .get_ref()
                .1
                .peer_certificates()
                .map(|c| c.iter().map(|x| x.clone().into_owned()).collect())
                .unwrap_or_default();
            let was = cert.clone();
            let holds: Box<dyn Fn() -> bool + Send> =
                // No certificate in its handshake (none was asked, or none
                // given): nothing to judge again, and the new files may ask
                // for one now: it ends, as before (#483).
                Box::new(move || !chain.is_empty() && rejudge.acceptor().is_some_and(|(_, cl)| cl.classify(&chain) == was));
            let io = hyper_util::rt::TokioIo::new(tls_stream);
            serve_connection(io, app, peer, cert, None, until, Some(holds)).await;
        });
    }
}

/// One connection of the management listener. `until`: when it changes, end
/// the connection after its request in flight (#483): what it was judged by no
/// longer holds, and the caller's next connection is judged afresh — unless
/// `holds` says its client certificate proves the same under the new files
/// (#666). `plain`: this connection is not TLS, and each request on it is
/// counted (#525).
async fn serve_connection<IO>(
    io: IO,
    app: axum::Router,
    peer: std::net::SocketAddr,
    cert: Option<tls::ClientCert>,
    plain: Option<Arc<plain::PlainTally>>,
    mut until: tokio::sync::watch::Receiver<u64>,
    holds: Option<Box<dyn Fn() -> bool + Send>>,
) where
    IO: hyper::rt::Read + hyper::rt::Write + Unpin + Send + 'static,
{
    let service = hyper::service::service_fn(move |req: hyper::Request<hyper::body::Incoming>| {
        let app = app.clone();
        let cert = cert.clone();
        let plain = plain.clone();
        async move {
            use tower::Service;
            if let Some(tally) = &plain {
                tally.note(peer.ip(), req.method().as_str(), req.uri().path());
            }
            let mut svc = app;
            let mut req = req.map(axum::body::Body::new);
            // Never from the client: only what the handshake proved.
            req.extensions_mut().remove::<tls::ClientCert>();
            if let Some(c) = cert {
                req.extensions_mut().insert(c);
            }
            req.extensions_mut().insert(axum::extract::ConnectInfo(peer));
            Ok::<_, std::convert::Infallible>(svc.call(req).await.unwrap())
        }
    });
    let builder = hyper_util::server::conn::auto::Builder::new(hyper_util::rt::TokioExecutor::new());
    let conn = builder.serve_connection(io, service);
    tokio::pin!(conn);
    loop {
        tokio::select! {
            _ = conn.as_mut() => return,
            r = until.changed() => {
                if r.is_ok() && holds.as_ref().is_some_and(|h| h()) {
                    tracing::debug!("{peer}: the TLS files changed; its certificate proves what it did: the connection is kept (#666)");
                    continue;
                }
                tracing::debug!("{peer}: the TLS files changed and what this connection was judged by with them: ended after its request in flight (#483, #666)");
                conn.as_mut().graceful_shutdown();
                let _ = conn.await;
                return;
            }
        }
    }
}

/// Start the management REST API server after storage is ready.
pub async fn start_management_server(state: Arc<AppState>) -> anyhow::Result<()> {
    prepare_management(state.clone()).await;
    let router = api::router(state.clone());
    serve_management_server(state, router, None, None).await
}

/// Bind the normal management listener while slabs are still opening (#307).
/// Until activation it answers only health and version; all storage and write
/// routes return 503. The same listener and TLS settings serve the full router
/// after activation, so there is no rebind gap or plain-HTTP exception.
pub struct StartupApi {
    full: std::sync::OnceLock<axum::Router>,
    scanning: std::sync::Mutex<Vec<String>>,
}

impl StartupApi {
    pub fn new(paths: Vec<String>) -> Self {
        Self { full: std::sync::OnceLock::new(), scanning: std::sync::Mutex::new(paths) }
    }

    pub fn mark_scanned(&self, path: &str) {
        self.scanning.lock().unwrap_or_else(|e| e.into_inner()).retain(|p| p != path);
    }
}

fn startup_router(startup: Arc<StartupApi>) -> axum::Router {
    use axum::response::IntoResponse;
    use tower::ServiceExt;
    axum::Router::new().fallback(move |req: axum::extract::Request| {
        let startup = startup.clone();
        async move {
            if let Some(full) = startup.full.get() {
                return full.clone().oneshot(req).await.unwrap();
            }
            if req.method() == axum::http::Method::GET && req.uri().path() == "/api/v1/health" {
                let opening = startup.scanning.lock().unwrap_or_else(|e| e.into_inner()).clone();
                let count = opening.len();
                return axum::Json(serde_json::json!({
                    "status": "starting", "service": "stormblock",
                    "slabs_opening": opening, "slabs_opening_count": count,
                })).into_response();
            }
            if req.method() == axum::http::Method::GET && req.uri().path() == "/api/v1/version" {
                return axum::Json(serde_json::json!({
                    "service": "stormblock", "version": crate::version::VERSION,
                    "commit": crate::version::COMMIT,
                })).into_response();
            }
            (axum::http::StatusCode::SERVICE_UNAVAILABLE,
                axum::Json(serde_json::json!({"error": "slabs are opening"}))).into_response()
        }
    })
}

#[cfg(test)]
#[tokio::test]
async fn startup_health_reports_pending_slabs_and_switches_to_full_router() {
    use tower::ServiceExt;
    let startup = Arc::new(StartupApi::new(vec!["drive-a".into(), "drive-b".into()]));
    let router = startup_router(startup.clone());
    let request = |path| axum::http::Request::builder()
        .uri(path).body(axum::body::Body::empty()).unwrap();
    let health = router.clone().oneshot(request("/api/v1/health")).await.unwrap();
    assert_eq!(health.status(), axum::http::StatusCode::OK);
    let bytes = axum::body::to_bytes(health.into_body(), 4096).await.unwrap();
    let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(body["status"], "starting");
    assert_eq!(body["slabs_opening_count"], 2);
    assert_eq!(router.clone().oneshot(request("/api/v1/volumes")).await.unwrap().status(), axum::http::StatusCode::SERVICE_UNAVAILABLE);
    startup.mark_scanned("drive-a");
    let health = router.clone().oneshot(request("/api/v1/health")).await.unwrap();
    let bytes = axum::body::to_bytes(health.into_body(), 4096).await.unwrap();
    let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(body["slabs_opening"], serde_json::json!(["drive-b"]));
    let full = axum::Router::new().route("/api/v1/volumes", axum::routing::get(|| async { "ready" }));
    assert!(startup.full.set(full).is_ok());
    let ready = router.oneshot(request("/api/v1/volumes")).await.unwrap();
    assert_eq!(ready.status(), axum::http::StatusCode::OK);
}

pub async fn start_early_management_server(
    state: Arc<AppState>, startup: Arc<StartupApi>, listener: TcpListener,
    started: tokio::sync::oneshot::Sender<()>,
) -> anyhow::Result<()> {
    serve_management_server(state, startup_router(startup), Some(listener), Some(started)).await
}

pub async fn activate_management_server(state: Arc<AppState>, startup: &StartupApi) {
    prepare_management(state.clone()).await;
    let _ = startup.full.set(api::router(state.clone()));
    if let Some(ctx) = state.serve.get() {
        ctx.status.set(&ctx.status.mgmt_listening, true);
    }
}

async fn prepare_management(state: Arc<AppState>) {
    api::volumes::start_read_table(state.clone()).await;
    // The content read cache, sized from the node's memory (#673).
    crate::volume::read_cache::start(&state.config.read_cache);
    // Drives that come and go while the engine runs (#593): logged, and on a
    // node laid by storage: offered for its layout.
    if std::env::var_os("STORMBLOCK_NO_HOTPLUG").is_none() {
        hotplug::spawn(state.clone());
        // The card's rows kept current (#611): read again every 30 s and on
        // every drive event.
        hba::spawn();
    }
    // The live list of revoked client certificates (#773), read from the
    // start: a credential certificate is refused until it is.
    crate::mgmt::revoked_clients::start(&state);
    // Delete the clones #55 kept standing by (#137). A claim mints inline
    // now, and a volume nobody asked for is a volume nobody can account for.
    {
        let state = state.clone();
        tokio::spawn(async move {
            let gone =
                crate::fs::template::retire_standing(&state.volume_manager, &state.fstemplates).await;
            if !gone.is_empty() {
                tracing::info!("retired {} standing clone(s) nobody had claimed", gone.len());
            }
            // A pull a restart cut short is not left half made (#656).
            crate::mgmt::pull::resume(&state).await;
            // Nor an image import or a commit (#877).
            crate::mgmt::containers::resume(&state).await;
            // Every replication not finished, and every mirror, run again (#656).
            crate::mgmt::replication::resume(state.clone());
            // This node's Volume and Replication objects on the cluster's
            // apiserver, and the spec changes asked there (#655).
            crate::mgmt::kube_publish::start(&state);
            // This boot's fresh install, when /init left it to the node (#623).
            #[cfg(all(target_os = "linux", target_pointer_width = "64"))]
            crate::mgmt::node_install::start(&state);
            // Each mounted volume's fill read, and grown by its policy (#690).
            crate::mgmt::fill::spawn(state.clone());
            // Every ship job a restart cut short resumes, or reads failed (#400).
            crate::mgmt::ship::resume(state.clone()).await;
            // And finish the formats a previous run left in the middle (#141).
            let in_use = api::volumes_in_use(&state).await;
            for (name, r) in
                crate::fs::template::resume_formats(&state.volume_manager, &state.fstemplates, &in_use).await
            {
                match r {
                    Ok(()) => tracing::info!("fstemplate {name}: finished the format a previous run left"),
                    Err(e) => tracing::warn!("fstemplate {name}: format not finished ({e}); rolled back — the next claim mints it afresh"),
                }
            }
            // And a template is its sealed volume (#663): one whose volume is
            // gone (an install re-laid the half it was in) is made whole now,
            // the slabs' blank of its name or minted again in the data half,
            // never kept `broken`. Said on the console.
            for (name, why, settled) in
                crate::fs::template::reconcile(&state.volume_manager, &state.fstemplates).await
            {
                tracing::warn!("fstemplate {name}: {why}; {} (#663)", settled.said());
            }
        });
    }

}

async fn serve_management_server(
    state: Arc<AppState>, router: axum::Router, listener: Option<TcpListener>,
    started: Option<tokio::sync::oneshot::Sender<()>>,
) -> anyhow::Result<()> {
    let mut started = started;
    let listen_addr = &state.config.management.listen_addr;

    // The stall watchdog and its heartbeat (#269).
    debug::start(state.clone());

    // Who may call this, decided before anything can be called (#107). A
    // failure here — `require_auth` set with nowhere to keep a token — stops
    // the server starting; the one thing it must never do is fall through to
    // serving the whole API to anyone who can reach the port.
    let resolved = auth::resolve(&state.config.management)?;
    auth::log_mode(&resolved, listen_addr, &state.config.management);
    state.set_auth(resolved.auth.clone());
    // Only a token this node was *given* is presented to peers — see
    // `auth::fleet_token`.
    auth::set_fleet_token(match resolved.source {
        auth::Source::Config | auth::Source::Env => resolved.auth.api_token.clone(),
        _ => None,
    });

    let listener = match listener {
        Some(listener) => listener,
        None => TcpListener::bind(listen_addr).await?,
    };

    // Beside it, what firmware asks (#524).
    if let Some(boot) = &state.config.management.boot_listen {
        boot_listen::spawn(state.clone(), boot.clone(), router.clone());
    }

    // Check if TLS is configured
    if let (Some(cert_path), Some(key_path)) = (
        &state.config.management.tls_cert,
        &state.config.management.tls_key,
    ) {
        let reloader = Arc::new(tls::Reloader::new(tls::TlsFiles {
            cert: cert_path.into(),
            key: key_path.into(),
            client_ca: state.config.management.tls_client_ca.as_ref().map(Into::into),
            admin_ca: state.config.management.tls_admin_ca.as_ref().map(Into::into),
            admin_crl: state.config.management.tls_admin_crl.as_ref().map(Into::into),
            client_crl: state.config.management.tls_client_crl.as_ref().map(Into::into),
            admin_names: state.config.management.tls_admin_names.clone(),
            admin_subjects: state.config.management.tls_admin_subjects.clone(),
        })?.with_mode(state.config.management.tls_optional(), state.audit_log.clone()));
        if reloader.optional() {
            tracing::warn!(
                "Management API on {listen_addr} takes plain and TLS (tls_mode = optional, #525): a token crosses in the clear from a caller not moved yet; {} names who is left",
                plain::PLAIN_REQUESTS
            );
        }
        if state.config.management.tls_admin_ca.is_some() {
            if state.config.management.tls_admin_names.is_empty() && state.config.management.tls_admin_subjects.is_empty() {
                tracing::warn!("tls_admin_ca is set and neither tls_admin_subjects nor tls_admin_names lists anyone: no certificate is admin (#379, #453)");
            } else if state.config.management.tls_admin_crl.is_none() {
                tracing::warn!("tls_admin_ca is set with no tls_admin_crl: a certificate forge revokes stays admin here (#379)");
            }
        }
        if state.config.management.tls_client_ca.is_some() && state.config.management.tls_client_crl.is_none() {
            tracing::warn!(
                "tls_client_ca is set with no tls_client_crl: a node-CA client certificate is not checked for revocation, and no named forge client certificate is a credential (#772)"
            );
        }
        if !reloader.serving_tls() {
            tracing::warn!("Management API listening on {listen_addr} (plain HTTP: the TLS pair is not there yet, #483)");
        } else {
            match &state.config.management.tls_client_ca {
                Some(ca) => tracing::info!(
                    "Management API listening on {listen_addr} (HTTPS; a client certificate from {ca} is a credential)"
                ),
                None => tracing::info!("Management API listening on {listen_addr} (HTTPS)"),
            }
        }
        let _ = state.mgmt_tls.set(reloader.clone());
        // Readiness asks whether this is listening, and only this code knows.
        // Set through the serving context when there is one — a node that is
        // not serving /serve/v1 has nobody to tell.
        if let Some(ctx) = state.serve.get() {
            ctx.status.set(&ctx.status.mgmt_listening, true);
        }
        if let Some(tx) = started.take() { let _ = tx.send(()); }
        serve_tls(listener, router, reloader).await?;
    } else {
        tracing::info!("Management API listening on {listen_addr} (HTTP)");
        if state.config.management.tls_optional() {
            tracing::warn!("tls_mode = optional with no tls_cert/tls_key: nothing to be optional about, and plain requests are not counted (#525)");
        }
        // Readiness asks whether this is listening, and only this code knows.
        // Set through the serving context when there is one — a node that is
        // not serving /serve/v1 has nobody to tell.
        if let Some(ctx) = state.serve.get() {
            ctx.status.set(&ctx.status.mgmt_listening, true);
        }
        if let Some(tx) = started.take() { let _ = tx.send(()); }
        // The peer's address on every request, for its log line (#365).
        axum::serve(listener, router.into_make_service_with_connect_info::<std::net::SocketAddr>())
            .await
            .map_err(|e| anyhow::anyhow!("management server error: {e}"))?;
    }

    Ok(())
}
