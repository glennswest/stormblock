//! Configuration parsing (stormblock.toml).

use std::net::SocketAddr;
use std::path::Path;

use serde::{Serialize, Deserialize};

use crate::raid::RaidLevel;

/// Top-level configuration parsed from stormblock.toml.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct StormBlockConfig {
    pub management: ManagementConfig,
    #[serde(default)]
    pub drives: Vec<DriveConfig>,
    #[serde(default)]
    pub arrays: Vec<ArrayConfig>,
    #[serde(default)]
    pub volumes: Vec<VolumeConfig>,
    #[serde(default)]
    pub luns: Vec<LunConfig>,
    #[cfg(feature = "iscsi")]
    pub iscsi: Option<IscsiExportConfig>,
    pub nvmeof: Option<NvmeofExportConfig>,
    pub reactor: ReactorCfg,
    #[cfg(feature = "cluster")]
    #[serde(default)]
    pub cluster: crate::cluster::config::ClusterConfig,
    /// Registering this node's volumes with stormstorage (#170).
    #[serde(default)]
    pub registration: crate::registration::RegistrationConfig,
    /// `[stormfs]`: the old spelling of `[registration]` (#170), read when
    /// `[registration]` is not given, with a warning. Never written.
    #[serde(default, skip_serializing)]
    pub stormfs: Option<crate::registration::RegistrationConfig>,
    #[serde(default)]
    pub gc: GcConfig,
    /// Grow the pool when it comes under physical pressure (#18).
    #[serde(default)]
    pub pressure: crate::volume::pressure::PressureConfig,
    /// Rebuilding volumes after a drive fails (#146).
    #[serde(default)]
    pub rebuild: crate::rebuild::RebuildConfig,
    /// The scrub of redundant volumes (#160).
    #[serde(default)]
    pub scrub: crate::scrub::ScrubConfig,
    /// The serving surface — `/serve/v1` (#60).
    #[serde(default)]
    pub serve: ServeSection,
    /// Secure delete: what freed data is overwritten with (#286).
    #[serde(default)]
    pub erase: EraseConfig,
    /// The metadata format new slabs are written in (#158).
    #[serde(default)]
    pub metadata: MetadataSection,
    /// Per-block checksums (#869).
    #[serde(default)]
    pub checksums: ChecksumsSection,
    /// Pool admission (#152).
    #[serde(default)]
    pub capacity: CapacitySection,
    /// The storage network: the interface the data path is on (#85).
    #[serde(default)]
    pub storage: StorageSection,
    /// Optional kernel images from forge (#383).
    #[serde(default)]
    pub kernel: KernelSection,
    /// The other nodes whose volumes this node attaches (#328).
    #[serde(default)]
    pub fabric: FabricSection,
    /// Where `POST /api/v1/images/build` may write (#393).
    #[serde(default)]
    pub images: ImagesSection,
    /// Redundancy schemes this node makes (#159).
    #[serde(default)]
    pub redundancy: RedundancySection,
    /// How many rollback copies an install's set-aside volumes keep (#565).
    #[serde(default)]
    pub rollback: RollbackSection,
    /// Whether a clone must name its owner (#649).
    #[serde(default)]
    pub owners: OwnersSection,
    /// The content read cache below the clones (#673): `percent` of the
    /// node's memory (default 25, none under 8 GiB) or `max_bytes`.
    #[serde(default)]
    pub read_cache: crate::volume::read_cache::ReadCacheConfig,
    /// Container images and roots as volumes (#877).
    #[serde(default)]
    pub containers: ContainersSection,
}

/// `[containers]` (#877): `/api/v1/container-storage`, and where its volumes
/// are on a machine that has no slab of its own (StormCOS Lite).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ContainersSection {
    /// A partition (or any block device) or a file that is this engine's
    /// store. It becomes a slab at start when it is blank, and only then; it
    /// is never exported as a drive. Unset: the slabs the engine has.
    pub store: Option<String>,
    /// The size of a `store` that is a file and is not there yet, its space
    /// taken from its filesystem when it is made. Unset: half of what is
    /// free there.
    pub store_size: Option<String>,
    /// The namespace its volumes are in, with a quota of its own
    /// (`/api/v1/namespaces/{ns}/quota`).
    pub namespace: String,
    /// The size of an image's filesystem, and so of a root cloned from it.
    /// Thin: only what is written takes room.
    pub image_size: String,
    /// The filesystem template images start from, by name, when the node has
    /// one of its own: an ext4 of `image_size`. Unset: one made once by the
    /// engine.
    pub template: Option<String>,
    /// CA certificates (PEM files) a registry may be signed by, beside the
    /// public ones.
    pub ca_files: Vec<String>,
}

impl Default for ContainersSection {
    fn default() -> Self {
        ContainersSection {
            store: None,
            store_size: None,
            namespace: "containers".into(),
            image_size: "32G".into(),
            template: None,
            ca_files: Vec::new(),
        }
    }
}

impl ContainersSection {
    pub fn validate(&self) -> anyhow::Result<()> {
        if !crate::volume::metadata::valid_namespace(&self.namespace) {
            anyhow::bail!("[containers] namespace = {:?} is not a DNS-1123 label", self.namespace);
        }
        for (key, size) in [("image_size", Some(&self.image_size)), ("store_size", self.store_size.as_ref())] {
            if let Some(s) = size {
                match parse_size(s) {
                    Ok(n) if n >= 64 << 20 => {}
                    Ok(_) => anyhow::bail!("[containers] {key} = {s:?}: at least 64M"),
                    Err(e) => anyhow::bail!("[containers] {key} = {s:?}: {e}"),
                }
            }
        }
        if self.store.as_deref().is_some_and(|s| !s.starts_with('/')) {
            anyhow::bail!("[containers] store: an absolute path");
        }
        Ok(())
    }
}

/// `[owners]` (#649): every pod and container traceable to its volumes.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct OwnersSection {
    /// Refuse a clone that names no owner (`422: a clone names its owner`) on
    /// every door that makes one: `POST /api/v1/volumes/{id}/clone`, `POST
    /// /api/v1/volumes` with `from_template`, `POST /api/v1/fstemplates/{id}/
    /// clone` and `…/claim`, and a `/v1` create with a `source`. Off until
    /// every writer sets one (stormd#75, rustkube-node#372,
    /// stormblock-registry#174, stormvm#129, stormblock-csi#69); on by
    /// default in the release after.
    pub require_on_clone: bool,
}

/// `[rollback]` (#565): the node's volumes an install set aside
/// (`<name>@<previous>[.N]`), kept to roll back with.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct RollbackSection {
    /// Copies kept of each name: the newest `keep`. 1 rolls back once.
    pub keep: usize,
    /// When the prune runs: `boot-ok` (a boot pallet marked successful: the
    /// release that set them aside has booted and been confirmed) or `off`
    /// (only `POST /api/v1/rollback/prune`).
    pub prune: String,
}

impl Default for RollbackSection {
    fn default() -> Self {
        RollbackSection { keep: 1, prune: "boot-ok".into() }
    }
}

impl RollbackSection {
    /// Whether a boot-ok runs the prune.
    pub fn on_boot_ok(&self) -> bool {
        self.prune != "off"
    }
}

/// `[redundancy]` (#159).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct RedundancySection {
    /// Make erasure-coded volumes (`ec:K+M`). Off by default (decision A):
    /// an engine before EC reads an EC volume as RAID-6 and lets its third
    /// leg go stale, so EC is turned on only once every release a node could
    /// roll back to refuses it (#159 step 1). Until then `ec:K+M` answers 409.
    pub erasure_coding: bool,
}

/// `[images]` (#393): the one directory an image built or converted through
/// the API may be written into. Unset: `<data_dir>/images`. An output outside
/// it is refused, whatever token sent it; the other place an image may go is
/// a ublk device this engine created by an attach.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct ImagesSection {
    pub dir: Option<String>,
}

impl ImagesSection {
    /// The directory, or none when neither it nor a data directory is set.
    pub fn dir(&self, data_dir: Option<&std::path::Path>) -> Option<std::path::PathBuf> {
        match &self.dir {
            Some(d) if !d.is_empty() => Some(d.into()),
            _ => data_dir.map(|d| d.join("images")),
        }
    }
}

/// `[fabric]` (#328, stormvm#46): the peers this node asks for a volume it
/// does not hold. An attach (or clone) of a volume this engine does not know
/// is asked of each peer in turn; the one that holds it serves it over
/// NVMe/TCP to this node's host NQN, and this engine connects with its own
/// initiator and serves the namespace as a local ublk device, so the caller
/// gets a `device_hint` whichever node the volume is on. Unset: no peers,
/// an unknown volume is a 404 as before.
///
/// The credential is the node's own certificate (the master's decision on
/// #328, 2a): a peer whose `[management] tls_client_ca` is the node CA
/// takes it at the node-token tier (#203), which is enough to look, clone,
/// attach and detach.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct FabricSection {
    /// Each peer's management API, `https://nodeA.g16.lo:9090`.
    pub peers: Vec<String>,
    /// Where more peers come from (#520, stormcos#600): `"kubernetes"` =
    /// every Node of the cluster but this one, `https://<InternalIP>:<peers_port>`,
    /// listed with the `[management.kubernetes]` client (its `token_file`
    /// must be allowed `list nodes`), re-listed when a lookup misses. Added
    /// to `peers`. Unset (or empty): `peers` only. Any other value refuses
    /// the config.
    pub peers_from: Option<String>,
    /// The port a Node's engine answers on, for `peers_from`: 9090.
    pub peers_port: Option<u16>,
    /// The certificate presented to a peer; `[management] tls_cert` when absent.
    pub client_cert: Option<String>,
    /// Its key; `[management] tls_key` when absent.
    pub client_key: Option<String>,
    /// The CA a peer's certificate chains to; `[management] tls_client_ca`
    /// (the node CA) when absent.
    pub ca: Option<String>,
    /// The host NQN this node connects to a peer as; `/etc/nvme/hostnqn`,
    /// else `nqn.2026-09.lo.storm:host-<node name>`, when absent.
    pub host_nqn: Option<String>,
}

impl FabricSection {
    /// Whether the cluster's Nodes are peers (`peers_from = "kubernetes"`).
    pub fn peers_from_kubernetes(&self) -> bool {
        self.peers_from.as_deref().map(str::trim) == Some("kubernetes")
    }
    pub fn peers_port(&self) -> u16 {
        self.peers_port.unwrap_or(9090)
    }
    /// `peers_from` is unset, empty or `kubernetes`: a typo would switch the
    /// fabric off silently (the config has no `deny_unknown_fields`).
    pub fn validate(&self) -> anyhow::Result<()> {
        match self.peers_from.as_deref().map(str::trim) {
            None | Some("") | Some("kubernetes") => Ok(()),
            Some(o) => anyhow::bail!("[fabric] peers_from = {o:?}: the only source is \"kubernetes\""),
        }
    }
    pub fn client_cert<'a>(&'a self, m: &'a ManagementConfig) -> Option<&'a str> {
        self.client_cert.as_deref().or(m.tls_cert.as_deref())
    }
    pub fn client_key<'a>(&'a self, m: &'a ManagementConfig) -> Option<&'a str> {
        self.client_key.as_deref().or(m.tls_key.as_deref())
    }
    pub fn ca<'a>(&'a self, m: &'a ManagementConfig) -> Option<&'a str> {
        self.ca.as_deref().or(m.tls_client_ca.as_deref())
    }
}

/// `[kernel]` (#383): where a node pulls its kernel's optional images (`gpu`,
/// `misc`) from, and with what. Every key has a default that fits a stormcos
/// node: forge is the host the node booted from (port 9090), and the node
/// presents the certificate forge enrolled it with (stormcert#79).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct KernelSection {
    /// Forge's engine, `https://forge.g16.lo:9090`.
    pub forge_url: Option<String>,
    /// The node's enrolled certificate; `/data/stormcert/forge-node.crt.pem`.
    pub client_cert: Option<String>,
    /// Its key; `/data/stormcert/forge-node.key.pem`.
    pub client_key: Option<String>,
    /// The CA forge's engine certificate chains to; forge's CA, as a boot
    /// from it left it (`/run/stormblock/forge/ca.crt`, #381).
    pub forge_ca: Option<String>,
}

impl KernelSection {
    pub fn client_cert(&self) -> std::path::PathBuf {
        self.client_cert.clone().unwrap_or_else(|| "/data/stormcert/forge-node.crt.pem".into()).into()
    }
    pub fn client_key(&self) -> std::path::PathBuf {
        self.client_key.clone().unwrap_or_else(|| "/data/stormcert/forge-node.key.pem".into()).into()
    }
    pub fn forge_ca(&self) -> std::path::PathBuf {
        self.forge_ca.clone().unwrap_or_else(|| format!("{}/ca.crt", crate::mgmt::forge_trust::NODE_DIR)).into()
    }
}

/// `[storage]` (#85): the data path's own network. A storage VLAN is a
/// different interface (a VLAN sub-interface or a second port) with its own
/// subnet, MTU and usually no gateway. Naming it moves the NVMe/TCP and iSCSI
/// targets onto it — a wildcard bind is narrowed to its address — and makes
/// every attach reply, boot claim and discovery log page advertise that
/// address, while the beacon, health and the management API stay on the LAN.
/// Unset: one network, as before.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct StorageSection {
    /// `eth1.100`, `ens2f1`. `$STORMBLOCK_STORAGE_INTERFACE` overrides
    /// (comma-separated for several).
    pub interface: Option<String>,
    /// More storage interfaces (#90): two NICs, each its own path. The data
    /// targets listen on, and advertise, every one's address, and the
    /// engine's NVMe/TCP initiator leaves by each in turn. `interface`, if
    /// set, is the first.
    pub interfaces: Vec<String>,
    /// Which of the interface's addresses to serve on, when it has several;
    /// else its first IPv4 address (then its first global IPv6 one).
    pub address: Option<String>,
    /// What initiators are told to dial, when it is not the address itself
    /// (a NAT or a name). Host only; each protocol supplies its port.
    pub advertised_addr: Option<String>,
    /// The MTU this network has (9000 for jumbo frames). The interface's own
    /// is compared with it at start and in health: a data path on the wrong
    /// MTU fails as intermittent stalls on large transfers.
    pub mtu: Option<u32>,
    /// How long to wait at start for the interface to have its address
    /// (a VLAN brought up beside the engine). Default 30.
    pub wait_secs: Option<u64>,
    /// Interfaces never used as an NVMe/TCP path (#450). With no
    /// `interface(s)` set, a connection to a remote slab (the flow-over's
    /// source above all) has a path by every NIC that is up and reaches it;
    /// these are left out. `$STORMBLOCK_PATH_SKIP` adds to them
    /// (`rd.stormblock.path-skip=` in the initramfs).
    pub path_skip: Vec<String>,
    /// How an NVMe/TCP path is held to its source (#596): `device` (unset:
    /// its NIC and address, #450) or `address` (the address only: the node's
    /// routing, flowsdn's source rules, takes it out of its port, and keeps
    /// it when the address fails over to the other port).
    pub path_bind: Option<String>,
    /// What a drive offered for this node's `storage:` layout does (#599):
    /// `offer` (unset: the default) shows it and joins it only when a person
    /// asks (`POST /api/v1/storage/candidates/{name}/join`); `replace` joins
    /// one by itself when the node-data set misses a member. A spare or a
    /// system leg is always a person's call.
    pub hotplug: Option<String>,
    /// A drive the install's own plan left out (`not_laid`) may be joined
    /// (#599, forge1's sdb). Off: it is shown and refused.
    pub join_left_out: bool,
    /// The address resolved at start (the first interface's). Not
    /// configuration.
    #[serde(skip)]
    pub resolved: Option<std::net::IpAddr>,
    /// Every interface's address resolved at start, in order (#90).
    #[serde(skip)]
    pub resolved_all: Vec<std::net::IpAddr>,
    /// Set when the interface had no address at start: the data targets are
    /// then bound to loopback only (never the LAN) until a restart.
    #[serde(skip)]
    pub unresolved: bool,
}

impl StorageSection {
    /// The configured interface (the first), `$STORMBLOCK_STORAGE_INTERFACE`
    /// first.
    pub fn interface_name(&self) -> Option<String> {
        self.interface_names().into_iter().next()
    }

    /// Every storage interface, in order: `$STORMBLOCK_STORAGE_INTERFACE`
    /// (comma-separated) when set, else `interface` then `interfaces`.
    pub fn interface_names(&self) -> Vec<String> {
        let mut names: Vec<String> = match std::env::var("STORMBLOCK_STORAGE_INTERFACE") {
            Ok(v) if !v.trim().is_empty() => v.split(',').map(|s| s.trim().to_string()).collect(),
            _ => self.interface.iter().chain(self.interfaces.iter()).map(|s| s.trim().to_string()).collect(),
        };
        names.retain(|s| !s.is_empty());
        let mut seen = std::collections::HashSet::new();
        names.retain(|s| seen.insert(s.clone()));
        names
    }
}

/// `[capacity]` (#152): what a claim past what the data half can promise
/// meets. `report` (the default): admitted, and logged as one `enforce`
/// would refuse. `enforce`: refused with the numbers. The system half is
/// counted and never refuses. `$STORMBLOCK_ADMISSION` too.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct CapacitySection {
    pub admission: Option<String>,
}

/// `[metadata]` (#158): the format new slabs, and the data directory's
/// record, are written in: 2 (the default, `docs/metadata-v2.md`) or 1. With
/// 2, a serving engine migrates its v1 metadata slabs in place at their first
/// persist. `$STORMBLOCK_METADATA_FORMAT` does the same where no config is
/// read.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct MetadataSection {
    pub format: Option<u32>,
    /// Extent maps kept in memory, MiB (#158 stage C): above it, the least
    /// recently used maps of idle volumes (nothing attached or serving them)
    /// leave memory and are read from their format v2 store at their next
    /// use. Unset: every map stays in memory. Only where every metadata store
    /// is format v2.
    pub cache_mb: Option<u64>,
}

/// `[checksums]` (#869): a crc32c of every 4 KiB block of a slab's slots,
/// kept in the slab, checked on every read. Checksums a slab has are always
/// checked and kept.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct ChecksumsSection {
    /// Make them, in free slots (~0.1 %), on the local format 2 slabs this
    /// engine takes that have none. Off until no node can go back to an
    /// engine from before #869: one frees those slots and writes without
    /// them, which this one notices only once a slot is freed.
    pub create: bool,
}

/// `[erase]` (#286): a freed slot is overwritten before it is reused.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct EraseConfig {
    /// `none`, `once` (one pass of zeros, the default), `dod3` or `dod7`.
    /// A delete may ask for more with `?erase=`, never less.
    pub default: crate::drive::erase::EraseLevel,
}

impl Default for EraseConfig {
    fn default() -> Self {
        EraseConfig { default: crate::drive::erase::EraseLevel::Once }
    }
}

/// Where the stock binary gets its serving parameters from.
///
/// `serve::config::ServeConfig` says what serving needs to know and
/// deliberately says nothing about where the values come from — that is a
/// profile's job. This section is the *stock* profile: the answers a
/// single-node server gives when nobody has configured anything, which is the
/// situation `docs/layering.md` describes as the job rather than a choice.
///
/// Every field is an override. Leaving one unset takes the serving default
/// from `ServeConfig::default()`, or derives it from the management config
/// where a derived value is better than a constant — the advertise address
/// and the data directory both work that way.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct ServeSection {
    /// Mount `/serve/v1` at all. On by default: a layer-2 surface that only
    /// some profiles serve is the situation this exists to end (#60).
    pub enabled: bool,
    /// Where the export and wiring tables live. Defaults to
    /// `<management.data_dir>/serve`.
    ///
    /// **Serving is skipped when neither is set.** The wiring table pins LUN
    /// and port assignments across restarts, and without somewhere durable to
    /// keep it a restart can hand a LUN a consumer is already attached to
    /// over to a different volume. Refusing to serve is the safe answer, and
    /// the log says so.
    pub data_dir: Option<String>,
    /// What consumers are told to attach to. Defaults to the storage
    /// network's address (`[storage]`, #85), then `management.advertised_addr`,
    /// then the management listen host, then the default route's address.
    pub advertise_addr: Option<String>,
    /// Serve the legacy shared iSCSI target. Off unless set, matching
    /// `ServeConfig`: NVMe-TCP is the transport.
    pub iscsi_enabled: Option<bool>,
    /// First port of the per-export portal range, and how many it holds.
    pub portal_base: Option<u16>,
    pub portal_span: Option<u16>,
    pub iqn: Option<String>,
    pub iqn_prefix: Option<String>,
    pub nqn: Option<String>,
    pub nqn_prefix: Option<String>,
    pub drain_grace_secs: Option<u64>,
    pub reconcile_secs: Option<u64>,
    pub orphan_export_grace_secs: Option<u64>,
    pub reap_secs: Option<u64>,
    pub reap_apply: Option<bool>,
    pub reap_min_age_secs: Option<u64>,
    pub reap_max_per_pass: Option<usize>,
    /// Whether an NVMe export that names no `host_nqn` admits any host that
    /// reaches its portal (#212). `true` (unset) keeps that; `false` refuses
    /// such an export, and wires a row from before host binding admitting no
    /// host.
    pub allow_any_host: Option<bool>,
}

impl Default for ServeSection {
    fn default() -> Self {
        ServeSection {
            enabled: true,
            data_dir: None,
            advertise_addr: None,
            iscsi_enabled: None,
            portal_base: None,
            portal_span: None,
            iqn: None,
            iqn_prefix: None,
            nqn: None,
            nqn_prefix: None,
            drain_grace_secs: None,
            reconcile_secs: None,
            orphan_export_grace_secs: None,
            reap_secs: None,
            reap_apply: None,
            reap_min_age_secs: None,
            reap_max_per_pass: None,
            allow_any_host: None,
        }
    }
}

/// Why the serving surface is not being mounted.
///
/// Returned rather than logged in place so the caller decides how loudly to
/// say it — and so it can be tested without capturing logs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ServeSkipped {
    /// `serve.enabled = false`.
    Disabled,
    /// Nowhere durable to keep the wiring table.
    NoDataDir,
}

impl std::fmt::Display for ServeSkipped {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ServeSkipped::Disabled => write!(f, "serve.enabled is false"),
            ServeSkipped::NoDataDir => write!(
                f,
                "neither serve.data_dir nor management.data_dir is set, and the wiring table \
                 has to survive a restart: it pins which LUN and which port each volume was \
                 given, so without it a restart can hand a LUN a consumer is already attached \
                 to over to a different volume"
            ),
        }
    }
}

impl StormBlockConfig {
    /// The NQN and IQN prefixes `/serve/v1` names its per-volume exports
    /// with, whether or not serving is on: what tells its exports from the
    /// engine's in a table written before they were marked (#217).
    pub fn serve_prefixes(&self) -> (String, String) {
        let d = crate::serve::config::ServeConfig::default();
        (
            self.serve.nqn_prefix.clone().unwrap_or(d.nqn_prefix),
            self.serve.iqn_prefix.clone().unwrap_or(d.iqn_prefix),
        )
    }

    /// Build the serving parameters for the stock binary, or say why not.
    ///
    /// `iscsi_bind` and `nvmeof_bind` come from wherever the targets are
    /// actually being told to listen — CLI flag or config — because the
    /// portal range binds the same interface as the shared NVMe-oF portal so
    /// that one firewall rule covers it.
    pub fn serve_config(
        &self,
        iscsi_bind: &str,
        nvmeof_bind: &str,
    ) -> Result<crate::serve::config::ServeConfig, ServeSkipped> {
        use crate::serve::config::ServeConfig;

        if !self.serve.enabled {
            return Err(ServeSkipped::Disabled);
        }

        let data_dir = match (&self.serve.data_dir, &self.management.data_dir) {
            (Some(d), _) => d.clone(),
            (None, Some(d)) => std::path::Path::new(d)
                .join("serve")
                .to_string_lossy()
                .to_string(),
            (None, None) => return Err(ServeSkipped::NoDataDir),
        };

        let listen_host = nvmeof_bind.rsplit_once(':').map(|(h, _)| h).unwrap_or("");
        let advertise_addr = self
            .serve
            .advertise_addr
            .clone()
            .unwrap_or_else(|| self.data_host(listen_host));

        let d = ServeConfig::default();
        Ok(ServeConfig {
            data_dir,
            advertise_addr,
            iscsi_enabled: self.serve.iscsi_enabled.unwrap_or(d.iscsi_enabled),
            iscsi_bind: iscsi_bind.to_string(),
            nvmeof_bind: nvmeof_bind.to_string(),
            iqn: self.serve.iqn.clone().unwrap_or(d.iqn),
            iqn_prefix: self.serve.iqn_prefix.clone().unwrap_or(d.iqn_prefix),
            nqn: self.serve.nqn.clone().unwrap_or(d.nqn),
            nqn_prefix: self.serve.nqn_prefix.clone().unwrap_or(d.nqn_prefix),
            portal_base: self.serve.portal_base.unwrap_or(d.portal_base),
            portal_span: self.serve.portal_span.unwrap_or(d.portal_span),
            drain_grace_secs: self.serve.drain_grace_secs.unwrap_or(d.drain_grace_secs),
            reconcile_secs: self.serve.reconcile_secs.unwrap_or(d.reconcile_secs),
            orphan_export_grace_secs: self
                .serve
                .orphan_export_grace_secs
                .unwrap_or(d.orphan_export_grace_secs),
            reap_secs: self.serve.reap_secs.unwrap_or(d.reap_secs),
            reap_apply: self.serve.reap_apply.unwrap_or(d.reap_apply),
            reap_min_age_secs: self.serve.reap_min_age_secs.unwrap_or(d.reap_min_age_secs),
            reap_max_per_pass: self.serve.reap_max_per_pass.unwrap_or(d.reap_max_per_pass),
            allow_any_host: self.serve.allow_any_host.unwrap_or(d.allow_any_host),
        })
    }
}

/// Background extent garbage collection.
///
/// Reclaims slab slots no volume maps. Leaks should not happen, but when
/// accounting between the extent map and a slot table diverges the space is
/// otherwise unrecoverable without reformatting the slab.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct GcConfig {
    /// Run the collector periodically. On by default: the failure it recovers
    /// from is silent and cumulative, and a pass over an unleaked node costs
    /// one scan of the slot tables.
    pub enabled: bool,
    /// Seconds between passes (default 600).
    pub interval_secs: u64,
    /// Require an orphan to be seen by two consecutive passes before its data
    /// is freed. Costs one interval of delay; buys a second independent check
    /// that nothing references the slot.
    pub confirm_passes: bool,
    /// Most slots one pass may free, bounding how long it holds the registry
    /// lock on a badly leaked node (default 4096).
    pub max_reclaim_per_pass: usize,
    /// Find and report orphans, but never free anything.
    pub dry_run: bool,
}

impl Default for GcConfig {
    fn default() -> Self {
        GcConfig {
            enabled: true,
            interval_secs: 600,
            confirm_passes: true,
            max_reclaim_per_pass: 4096,
            dry_run: false,
        }
    }
}

#[allow(clippy::derivable_impls)]
impl Default for StormBlockConfig {
    fn default() -> Self {
        StormBlockConfig {
            containers: ContainersSection::default(),
            management: ManagementConfig::default(),
            drives: Vec::new(),
            arrays: Vec::new(),
            volumes: Vec::new(),
            luns: Vec::new(),
            #[cfg(feature = "iscsi")]
            iscsi: None,
            nvmeof: None,
            reactor: ReactorCfg::default(),
            #[cfg(feature = "cluster")]
            cluster: crate::cluster::config::ClusterConfig::default(),
            registration: crate::registration::RegistrationConfig::default(),
            stormfs: None,
            gc: GcConfig::default(),
            pressure: crate::volume::pressure::PressureConfig::default(),
            rebuild: crate::rebuild::RebuildConfig::default(),
            scrub: crate::scrub::ScrubConfig::default(),
            serve: ServeSection::default(),
            erase: EraseConfig::default(),
            metadata: MetadataSection::default(),
            checksums: ChecksumsSection::default(),
            capacity: CapacitySection::default(),
            storage: StorageSection::default(),
            kernel: KernelSection::default(),
            fabric: FabricSection::default(),
            images: ImagesSection::default(),
            redundancy: RedundancySection::default(),
            rollback: RollbackSection::default(),
            owners: OwnersSection::default(),
            read_cache: crate::volume::read_cache::ReadCacheConfig::default(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct ManagementConfig {
    pub listen_addr: String,
    /// The serving pair: both or neither. A file not there yet is no error
    /// (#483), here or for the CAs and CRL below: plain HTTP until both are
    /// there, then HTTPS, and `/api/v1/health` says what is missing.
    pub tls_cert: Option<String>,
    pub tls_key: Option<String>,
    /// A plain listener for the boot verbs alone (#524): health, a machine's
    /// claim, intent, command and install report; anything else is 404.
    /// Firmware cannot do TLS. 9089 by convention (stormbootx asks it first).
    /// Unset: no such listener. What a claim answers crosses it in the clear.
    pub boot_listen: Option<String>,
    /// `required` (the default): with a pair, the listener is TLS only.
    /// `optional` (#525): it takes both, by a connection's first byte, while
    /// callers move; a token crosses in the clear from one not moved yet, and
    /// `stormblock_mgmt_plain_requests_total` says who is left. For the move
    /// only: remove it when that count stops.
    pub tls_mode: Option<String>,
    /// The cryptography this deployment may use (#822): `default`, `fips` or
    /// `china-sm`. NVMe/TCP runs under `default` alone; under the others this
    /// engine's targets and initiators refuse every connection.
    #[serde(default)]
    pub crypto_profile: crate::target::nvmeof::access::CryptoProfile,
    /// The node CA (PEM) a client certificate is verified against (#203).
    /// With it, the HTTPS listener asks every client for a certificate; one
    /// the CA issued is a credential at the node token's tier. A client
    /// without one still connects (a token, a health probe). Needs
    /// `tls_cert`/`tls_key`. The pair and this CA are re-read when their
    /// files change.
    pub tls_client_ca: Option<String>,
    /// The node CA's CRL (PEM or DER, #772, stormcos#1709), re-read when it
    /// changes: a node-CA client certificate it revokes is no credential
    /// (401), from the caller's next connection. A named forge client
    /// (`CN=forge-client:<name>`) needs it: set and not there yet, or unable
    /// to say a named client is not revoked, no named client is a credential.
    /// Unset: node-CA certificates are not checked and no named client is a
    /// credential (said at start). Needs
    /// `tls_client_ca`.
    pub tls_client_crl: Option<String>,
    /// Forge's CA (PEM, #379, stormcentral#416). A client certificate it
    /// issued to one of `tls_admin_names` (a SAN DNS name), not revoked by
    /// `tls_admin_crl`, is the admin token's tier: what stormcentral uses on
    /// a node it runs as a second forge, with nothing handed over by hand.
    /// Any other certificate forge issued (every enrolled node has one) is no
    /// credential here. Needs `tls_cert`/`tls_key`; re-read on change.
    pub tls_admin_ca: Option<String>,
    /// Forge's CRL (PEM or DER; several PEM blocks allowed, stormcert#61).
    /// Re-read when it changes. Unset: a revoked certificate stays admin
    /// (said at start). Set and not there yet: no certificate from forge's CA
    /// proves anything until it is (#483).
    pub tls_admin_crl: Option<String>,
    /// The identities (SAN DNS names) a forge-issued certificate is admin
    /// for: a server-style certificate. Empty (the default): none.
    pub tls_admin_names: Vec<String>,
    /// The subject CNs a forge-issued certificate is admin for (#453): how a
    /// forge client certificate is named, since it carries no SAN
    /// (stormcert#117), e.g. `["stormcentral"]`. Exactly one CN, matched
    /// whole; never a `system:` name (a node's). Empty (the default): none.
    pub tls_admin_subjects: Vec<String>,
    pub data_dir: Option<String>,
    /// Bearer token required on **every** management request
    /// (`Authorization: Bearer <token>`), except the public probes listed in
    /// `serve::api::is_public`.
    ///
    /// It used to guard `/v1` alone, which was the whole of the hole in #107:
    /// `/api/v1` — create, clone, seal, delete, re-point a synonym, publish a
    /// release — was open on `0.0.0.0:9090` on a node whose config named a
    /// token. One surface being guarded and the rest not is worse than
    /// neither, because the configured token reads as protection.
    pub api_token: Option<String>,
    /// When set, destructive verbs (delete, seal, repair, apply a trim,
    /// collect extents, write into a filesystem) require **this** token and
    /// the ordinary one is not enough. Unset means `api_token` covers them.
    pub admin_token: Option<String>,
    /// Where a minted token is kept, so something else on this node can read
    /// it. Defaults to `<data_dir>/api_token`, then
    /// `/etc/stormblock/api_token`.
    ///
    /// A token cannot be baked into an image — every node that booted it would
    /// share it — so a node that wants one mints its own at boot and writes it
    /// here, `0600`. That is the file the registry on the same machine reads.
    pub token_file: Option<String>,
    /// Where the admin token is kept when none is configured: minted at boot,
    /// `0600`, in a directory of its own (#274). Default
    /// `/run/stormblock-admin/admin_token`: **never** under `/run/stormblock`,
    /// which every engine caller on a stormcos node mounts read-only.
    pub admin_token_file: Option<String>,
    /// stormipmi's base URL (`http://<bastion>:9097`), where a forge reads a
    /// machine's boot override when it answers its claim (#354, stormipmi#70).
    /// Unset: no overrides. `$STORMBLOCK_BOOT_OVERRIDE_URL` too.
    pub boot_override_url: Option<String>,
    /// The token forge reports an override's result to stormipmi with (its
    /// admin token, or the machine's secret). `$STORMBLOCK_BOOT_OVERRIDE_TOKEN_FILE` too.
    pub boot_override_token_file: Option<String>,
    /// `enforce` (the default): a destructive verb needs the admin token or
    /// a Kubernetes bearer a SubjectAccessReview allows (#274). `audit`: the
    /// node token is still accepted for them, and each such call is logged as
    /// one that `enforce` would refuse — for rolling the rule out.
    /// `$STORMBLOCK_ADMIN_GATE` overrides.
    pub admin_gate: Option<String>,
    /// The audit log of destructive calls (#274), one JSON line each.
    /// Default `<data_dir>/audit.log`; none without a data directory.
    pub audit_log: Option<String>,
    /// The apiserver a destructive call's Kubernetes bearer is reviewed
    /// against (TokenReview, then SubjectAccessReview, #274). Unset: such
    /// bearers are refused.
    pub kubernetes: Option<KubeAuthConfig>,
    /// Whether a token is required.
    ///
    /// * `Some(true)` — required. One is taken from `api_token`, then
    ///   `$STORMBLOCK_API_TOKEN`, then `token_file`; if there is still none,
    ///   the node mints one into `token_file` at boot. Startup fails if it
    ///   cannot.
    /// * `Some(false)` — deliberately open. The node still says so on every
    ///   boot; what it stops saying is that nobody chose this.
    /// * `None` (the default) — required, as with `Some(true)` (#107,
    ///   v17.0.0), except that a node with nowhere to write the minted token
    ///   keeps it in memory for this run (closed, and it says so) rather than
    ///   failing to start.
    ///
    /// A machine claiming its boot image has no credential yet, so its boot
    /// requests — `POST /api/v1/synonyms/boothost/<tag>/claim`, `GET
    /// …/<tag>/intent` and `POST …/<tag>/installed` (#148) — stay open
    /// whatever this says (`serve::api::is_boot_claim`); everything else needs
    /// the token. See `mgmt::auth::resolve` and `docs/auth.md`.
    pub require_auth: Option<bool>,
    /// This node's name in the /v1 surface. Falls back to $STORMBLOCK_NODE,
    /// then $HOSTNAME, then "localhost".
    pub node_name: Option<String>,
    /// Topology labels (zone, rack, ...) reported for this node via
    /// GET /v1/nodes/capacity.
    pub topology: std::collections::BTreeMap<String, String>,
    /// Turn off node auto-discovery. Peers are found over UDP multicast with
    /// no seed list; disable only where multicast is unwanted, accepting that
    /// the node then sees no peers and cannot place replicas.
    #[serde(default)]
    pub discovery_disabled: bool,
    /// How often to announce this node, in seconds (default 5).
    #[serde(default = "default_beacon_secs")]
    pub beacon_secs: u64,
    /// Treat a peer as gone after this long without a beacon (default 30s),
    /// so volumes stop being placed on a node that has fallen silent.
    #[serde(default = "default_peer_stale_secs")]
    pub peer_stale_secs: u64,
    /// Address remote consumers should use to reach this node's targets.
    ///
    /// Target listen addresses are usually wildcards (`0.0.0.0:4420`), which
    /// tell a caller nothing, and falling back to loopback is useless to a
    /// remote initiator. Set this to the node's routable address (host or
    /// `host:port`) and `/v1/.../attach` plus the NVMe-oF discovery log page
    /// report it instead. Falls back to `$STORMBLOCK_ADVERTISED_ADDR`.
    pub advertised_addr: Option<String>,
    /// Offer the ublk transport when a volume is attached on this same node.
    /// The consumer then gets a local `/dev/ublkbN` with no NVMe-oF/TCP round
    /// trip. Requires Linux 6.0+ with `ublk_drv`; when that is missing the
    /// engine falls back to nvme-tcp on its own.
    ///
    /// **On by default**, and it was off. Every guard that makes a local
    /// attach safe is already checked at the call site — the volume must be
    /// backed here, and the request must name this node — so the flag was
    /// guarding nothing that those did not, and its absence produced
    /// `409 Conflict: ublk is a local device …, or ublk_transport is off`,
    /// which reads as a transport problem on a node already serving 39 ublk
    /// devices. Set it to `false` to force every attach through nvme-tcp.
    #[serde(default = "yes")]
    ///
    /// A caller that needs the network whatever node it asks from — a RAID
    /// head assembling legs, a consumer on another machine — says so per
    /// request with `"transport": "nvme_tcp"` on the attach (#149), so this
    /// stays on for the node's own containers.
    pub ublk_transport: bool,
    /// The NVMe controller IDs every target of this node hands out,
    /// `[min, max]` (#83). A host reaching one subsystem through two nodes —
    /// a volume's per-volume subsystem served from both during a move —
    /// refuses a second controller whose ID it already has, so nodes that
    /// may serve the same volume need ranges that do not overlap. Unset:
    /// 1..=65519, as before.
    pub nvme_cntlid_range: Option<[u16; 2]>,
    /// The control channel's interface (#85): the beacon is sent and heard
    /// on it, and with no `advertised_addr` its address is what the beacon
    /// and the forge trust URL name. Unset: the default route's, as before.
    /// It does not narrow `listen_addr` (local callers use loopback); set
    /// `listen_addr` to the LAN address to keep the API off other networks.
    pub interface: Option<String>,
    /// The control interface's address, resolved at start. Not configuration.
    #[serde(skip)]
    pub interface_addr: Option<std::net::IpAddr>,
}

/// serde needs a function for a default of `true`.
fn yes() -> bool {
    true
}

impl Default for ManagementConfig {
    fn default() -> Self {
        ManagementConfig {
            listen_addr: "0.0.0.0:9090".to_string(),
            tls_cert: None,
            tls_key: None,
            boot_listen: None,
            tls_mode: None,
            crypto_profile: Default::default(),
            tls_client_ca: None,
            tls_client_crl: None,
            tls_admin_ca: None,
            tls_admin_crl: None,
            tls_admin_names: Vec::new(),
            tls_admin_subjects: Vec::new(),
            data_dir: None,
            api_token: None,
            admin_token: None,
            token_file: None,
            admin_token_file: None,
            boot_override_url: None,
            boot_override_token_file: None,
            admin_gate: None,
            audit_log: None,
            kubernetes: None,
            require_auth: None,
            node_name: None,
            topology: std::collections::BTreeMap::new(),
            discovery_disabled: false,
            beacon_secs: default_beacon_secs(),
            peer_stale_secs: default_peer_stale_secs(),
            advertised_addr: None,
            ublk_transport: true,
            nvme_cntlid_range: None,
            interface: None,
            interface_addr: None,
        }
    }
}

/// `[management.kubernetes]` (#274): where to review a Kubernetes bearer.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct KubeAuthConfig {
    /// `https://<apiserver>:6443`. `$STORMBLOCK_KUBE_API` overrides.
    pub api_url: String,
    /// The apiserver's CA (PEM). `$STORMBLOCK_KUBE_CA` overrides.
    pub ca_file: Option<String>,
    /// The engine's own bearer for the apiserver, which must be allowed to
    /// create `tokenreviews` and `subjectaccessreviews` (as
    /// `system:auth-delegator` is). Read at each review, so a rotated token
    /// is picked up. `$STORMBLOCK_KUBE_TOKEN_FILE` overrides.
    pub token_file: Option<String>,
    /// The record of the cluster this node is a worker of (#557), which
    /// stormcluster writes at a join and removes at a release. While it is
    /// there, reviews go to the cluster and not to `api_url`. Default:
    /// `engine-cluster.json` beside `token_file`.
    /// `$STORMBLOCK_KUBE_CLUSTER_RECORD` overrides.
    #[serde(default)]
    pub cluster_record: Option<String>,
    /// The live list of revoked client certificates (#773): the ConfigMap
    /// `<namespace>/<name>` whose keys are certificates' SHA-256 (of the
    /// DER). Default `storm-block/stormblock-revoked-clients`.
    #[serde(default)]
    pub revoked_clients: Option<String>,
}

fn default_beacon_secs() -> u64 { 5 }
fn default_peer_stale_secs() -> u64 { 30 }

/// True for a listen host that names no concrete address a peer could dial.
fn is_wildcard_host(host: &str) -> bool {
    matches!(host, "" | "0.0.0.0" | "::" | "[::]" | "*")
}

impl ManagementConfig {
    /// `tls_mode = "optional"` (#525): plain is taken beside TLS.
    pub fn tls_optional(&self) -> bool {
        self.tls_mode.as_deref() == Some("optional")
    }

    /// Host part of the configured advertised address, if any.
    ///
    /// Accepts either a bare host (`10.0.0.5`) or `host:port` — the port is
    /// ignored here because each protocol supplies its own.
    pub fn advertised_host(&self) -> Option<String> {
        let raw = self
            .advertised_addr
            .clone()
            .or_else(|| std::env::var("STORMBLOCK_ADVERTISED_ADDR").ok())?;
        let raw = raw.trim();
        if raw.is_empty() {
            return None;
        }
        // Bracketed IPv6 literal, optionally with a port.
        if let Some(rest) = raw.strip_prefix('[') {
            let host = rest.split(']').next().unwrap_or_default();
            return (!host.is_empty()).then(|| host.to_string());
        }
        // host:port only when there is exactly one colon (bare IPv6 has more).
        let host = match raw.split_once(':') {
            Some((h, _)) if raw.matches(':').count() == 1 => h,
            _ => raw,
        };
        (!is_wildcard_host(host)).then(|| host.to_string())
    }

    /// Resolve the host a remote consumer should dial for a target listening
    /// on `listen_host`.
    ///
    /// Preference order: explicit `advertised_addr`, the target's own listen
    /// host when it is concrete, the management listen host when it is
    /// concrete, then **this node's own routable address**, and loopback only
    /// when there is no route at all.
    ///
    /// The loopback fallback used to be reached whenever everything was a
    /// wildcard — which is the ordinary configuration, since a node that
    /// serves the network binds `0.0.0.0`. An attach then answered
    /// `traddr: 127.0.0.1`, which is not merely unhelpful to a remote
    /// initiator but actively wrong: it names the initiator's own machine.
    /// Observed on forge, where the response could only be used by knowing
    /// the node's address some other way.
    pub fn resolve_advertised_host(&self, listen_host: &str) -> String {
        if let Some(h) = self.advertised_host() {
            return h;
        }
        if !is_wildcard_host(listen_host) {
            return listen_host.to_string();
        }
        let mgmt_host = self
            .listen_addr
            .rsplit_once(':')
            .map(|(h, _)| h)
            .unwrap_or("");
        if !is_wildcard_host(mgmt_host) {
            return mgmt_host.to_string();
        }
        // The control interface the operator named (#85).
        if let Some(ip) = self.interface_addr {
            return ip.to_string();
        }
        // Everything is a wildcard, so the node is listening on every
        // interface and the honest answer is the address it reaches other
        // machines from.
        if let Some(ip) = primary_local_host() {
            return ip;
        }
        "127.0.0.1".to_string()
    }
}

/// The address this node uses to reach other machines, cached for the life of
/// the process.
///
/// **No packet is sent.** Connecting a UDP socket only picks a route and binds
/// a source address, which is exactly the question being asked; the address it
/// is pointed at is TEST-NET-1, which is not routed anywhere real. This beats
/// resolving the node's own name, which depends on DNS agreeing with what the
/// interfaces actually are, and beats walking interfaces, which needs a
/// dependency and still has to guess which one matters.
pub fn primary_local_host() -> Option<String> {
    static CACHED: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    CACHED
        .get_or_init(|| {
            let sock = std::net::UdpSocket::bind("0.0.0.0:0").ok()?;
            sock.connect("192.0.2.1:9").ok()?;
            let ip = sock.local_addr().ok()?.ip();
            (!ip.is_loopback() && !ip.is_unspecified()).then(|| ip.to_string())
        })
        .clone()
}

/// What health says about the node's networks (#85).
#[derive(Debug, Clone, Default, Serialize)]
pub struct NetworkReport {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data_path: Option<crate::netif::NetState>,
    /// Every storage interface, when there are several (#90).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub data_paths: Vec<crate::netif::NetState>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub control: Option<crate::netif::NetState>,
}

/// `interface`'s address (`wanted` when given, and only once it is there),
/// waiting up to `secs` for it.
async fn wait_for_address(interface: &str, wanted: Option<std::net::IpAddr>, secs: u64) -> Option<std::net::IpAddr> {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(secs);
    let mut said = false;
    loop {
        let found = match wanted {
            Some(a) => crate::netif::addresses(interface).contains(&a).then_some(a),
            None => crate::netif::primary_address(interface),
        };
        if found.is_some() || std::time::Instant::now() >= deadline {
            return found;
        }
        if !said {
            tracing::info!("waiting up to {secs} s for {interface} to have its address");
            said = true;
        }
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    }
}

/// Say, once at startup, what consumers will be told to dial and where that
/// answer came from.
///
/// A derived address is a *guess* on a node with more than one network, and a
/// silent guess is the failure mode this whole path keeps producing: forge
/// has eth0 on one network and eth1 on another, its name resolves to the
/// second, and the default route picks the first. Both are defensible; only
/// the operator knows which one the consumers are on. So the derivation stays
/// — it beats loopback, which is never right — and it says so out loud.
pub fn log_advertised_host(config: &StormBlockConfig, listen_host: &str) {
    let cfg = &config.management;
    // A storage network (#85) settles the data side; the control side is
    // the management chain below.
    if let Some(name) = config.storage.interface_name() {
        tracing::info!(
            "initiators are told to attach to {} (the storage network, {name}); \
             the beacon and the control channel use {}",
            config.data_host(listen_host),
            cfg.resolve_advertised_host(cfg.listen_addr.rsplit_once(':').map(|(h, _)| h).unwrap_or(""))
        );
        return;
    }
    let host = cfg.resolve_advertised_host(listen_host);
    if cfg.advertised_host().is_some() {
        tracing::info!("consumers are told to attach to {host} (management.advertised_addr)");
        return;
    }
    if cfg.interface_addr.is_some() {
        tracing::info!("consumers are told to attach to {host} (management.interface)");
        return;
    }
    match primary_local_host() {
        Some(ip) if ip == host => tracing::warn!(
            "consumers are told to attach to {host}, derived from this node's default route — \
             set management.advertised_addr or [storage] interface if they reach this node on a different network"
        ),
        _ => tracing::info!("consumers are told to attach to {host}"),
    }
}

/// A secret read from configuration or a request body (#213). Its `Debug` says
/// nothing of it, so a `{:?}` of what holds it cannot put it in a log line;
/// a field of this type is never serialized (`#[serde(skip_serializing)]`).
#[derive(Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(transparent)]
pub struct Secret(pub String);

impl std::fmt::Debug for Secret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Secret(<redacted>)")
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DriveConfig {
    /// A device, a file or a URI. Unused with `kind = "emulated"`.
    #[serde(default)]
    pub path: String,
    /// `"emulated"`: a drive for scale tests that reports `size` and stores
    /// only what is written, in memory or under `backing` (#208).
    #[serde(default)]
    pub kind: Option<String>,
    /// The emulated drive's capacity: `256T`, `1P` (powers of 1024).
    #[serde(default)]
    pub size: Option<String>,
    /// A directory for the emulated drive's data; memory when unset.
    #[serde(default)]
    pub backing: Option<String>,
    /// The emulated drive's name; `emu<index>` when unset.
    #[serde(default)]
    pub name: Option<String>,
    /// The DH-HMAC-CHAP secret (`DHHC-1:…`) an `nvme-tcp://` drive answers
    /// its target with (#213). Never part of `path`, which is logged and
    /// listed. Prefer `dhchap_secret_file`, which keeps it out of this file.
    #[serde(default, skip_serializing)]
    pub dhchap_secret: Option<Secret>,
    /// A file holding that secret (one line), read at startup.
    #[serde(default)]
    pub dhchap_secret_file: Option<String>,
    /// The TLS PSK (`NVMeTLSkey-1:…`) an `nvme-tcp://` drive opens its
    /// connections with (#822); with one, never in the clear. As
    /// `dhchap_secret`, never part of `path`.
    #[serde(default, skip_serializing)]
    pub tls_psk: Option<Secret>,
    /// A file holding that key (one line), read at startup.
    #[serde(default)]
    pub tls_psk_file: Option<String>,
}

impl DriveConfig {
    /// What to open for the `index`th `[[drives]]` entry: its `path`, or for
    /// an emulated drive the `emulated://` URI its fields spell.
    pub fn device_path(&self, index: usize) -> Result<String, String> {
        match self.kind.as_deref() {
            None | Some("") | Some("device") => {
                if self.path.is_empty() {
                    return Err(format!("[[drives]] #{index}: no path"));
                }
                Ok(self.path.clone())
            }
            Some("emulated") => {
                let size = self.size.as_deref().ok_or_else(|| format!("[[drives]] #{index}: an emulated drive needs size"))?;
                if crate::drive::emulated::parse_size(size).is_none() {
                    return Err(format!("[[drives]] #{index}: size {size:?} is not a size (256T, 1P)"));
                }
                let name = self.name.clone().unwrap_or_else(|| format!("emu{index}"));
                let mut uri = format!("emulated://{name}?size={size}");
                if let Some(b) = self.backing.as_deref().filter(|b| !b.is_empty()) {
                    uri.push_str(&format!("&backing={b}"));
                }
                Ok(uri)
            }
            Some(k) => Err(format!("[[drives]] #{index}: unknown kind {k:?} (device, emulated)")),
        }
    }

    /// The `index`th entry's DH-HMAC-CHAP secret, if it has one (#213):
    /// `dhchap_secret`, or the contents of `dhchap_secret_file`. Refused for
    /// a drive that is not `nvme-tcp://`, and when both are given. An error
    /// never carries the secret.
    pub fn dhchap(&self, index: usize) -> Result<Option<crate::target::nvmeof::auth::DhchapKey>, String> {
        self.key_text(index, "dhchap_secret", &self.dhchap_secret, &self.dhchap_secret_file)?
            .map(|t| {
                crate::target::nvmeof::auth::DhchapKey::parse(&t)
                    .map_err(|e| format!("[[drives]] #{index}: dhchap secret: {e}"))
            })
            .transpose()
    }

    /// The same of its TLS PSK (#822).
    pub fn tls(&self, index: usize) -> Result<Option<crate::target::nvmeof::psk::TlsKey>, String> {
        self.key_text(index, "tls_psk", &self.tls_psk, &self.tls_psk_file)?
            .map(|t| {
                crate::target::nvmeof::psk::TlsKey::parse(&t).map_err(|e| format!("[[drives]] #{index}: tls_psk: {e}"))
            })
            .transpose()
    }

    fn key_text(&self, index: usize, name: &str, given: &Option<Secret>, file: &Option<String>) -> Result<Option<String>, String> {
        let text = match (given, file) {
            (None, None) => return Ok(None),
            (Some(_), Some(_)) => return Err(format!("[[drives]] #{index}: {name} and {name}_file both given; one")),
            (Some(s), None) => s.0.clone(),
            (None, Some(f)) => {
                std::fs::read_to_string(f).map_err(|e| format!("[[drives]] #{index}: {name}_file {f}: {e}"))?
            }
        };
        if !self.device_path(index)?.starts_with("nvme-tcp://") {
            return Err(format!("[[drives]] #{index}: {name} is for an nvme-tcp:// drive"));
        }
        Ok(Some(text))
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ArrayConfig {
    pub name: String,
    pub level: RaidLevel,
    pub drives: Vec<String>,
    #[serde(default = "default_stripe_kb")]
    pub stripe_kb: u64,
}

fn default_stripe_kb() -> u64 {
    64
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VolumeConfig {
    pub name: String,
    pub size: String,
    pub array: String,
    /// `mirror:2`, `raid5:4+1`, … — see `POST /api/v1/volumes`. Absent means
    /// one copy.
    #[serde(default)]
    pub redundancy: Option<String>,
}

#[cfg(feature = "iscsi")]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IscsiExportConfig {
    #[serde(default = "default_iscsi_addr")]
    pub listen_addr: String,
    #[serde(default = "default_iscsi_target_name")]
    pub target_name: String,
    pub chap_user: Option<String>,
    pub chap_secret: Option<String>,
    /// Most connections one session may carry — MC/S (#31). Default 4.
    ///
    /// Negotiation takes the lower of this and what the initiator asks for, so
    /// raising it cannot affect a consumer that does not want more than one.
    #[serde(default = "default_max_connections")]
    pub max_connections: u32,
}

fn default_export_drives() -> bool {
    true
}

#[cfg(feature = "iscsi")]
fn default_max_connections() -> u32 {
    4
}

#[cfg(feature = "iscsi")]
fn default_iscsi_addr() -> String {
    "0.0.0.0:3260".to_string()
}

#[cfg(feature = "iscsi")]
fn default_iscsi_target_name() -> String {
    "iqn.2024.io.stormblock:default".to_string()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NvmeofExportConfig {
    #[serde(default = "default_nvmeof_addr")]
    pub listen_addr: String,
    #[serde(default = "default_nvmeof_nqn")]
    pub nqn: String,
    /// Publish each configured drive as a raw namespace.
    ///
    /// True where the drives *are* what this node serves — an appliance
    /// holding one image per drive, which is what the file-per-image layout
    /// looks like. **False where the drives are this engine's storage pool**:
    /// publishing the pool raw hands every initiator a second, unmanaged
    /// writer into slabs the engine is allocating from, beside the volume
    /// exports that are the intended door.
    #[serde(default = "default_export_drives")]
    pub export_drives: bool,
    /// The shared subsystem (`nqn`) admits any host — the behaviour before
    /// #210, when pve could read every golden on forge by connecting. Off by
    /// default: volumes are served to the host an attach names (`host_nqn`),
    /// each from a subsystem of its own.
    #[serde(default)]
    pub allow_any_host: bool,
    /// Host NQNs the shared subsystem admits while it is not open to all.
    #[serde(default)]
    pub allowed_hosts: Vec<String>,
    /// Give every host a DH-HMAC-CHAP secret, asked for or not, and refuse
    /// one that has none (#822), a boot host's own subsystem excepted.
    #[serde(default)]
    pub require_dhchap: bool,
    /// Give every host a TLS PSK and refuse one that connects in the clear
    /// (#822). A boot host's own subsystem is firmware's and asks neither.
    #[serde(default)]
    pub require_tls: bool,
    /// Host NQN a boot host presents; `{name}` is its name. Default
    /// `nqn.2026-09.lo.storm:host-{name}` — what stormbootx composes.
    #[serde(default)]
    pub boothost_host_nqn: Option<String>,
}

fn default_nvmeof_addr() -> String {
    "0.0.0.0:4420".to_string()
}

pub fn default_nvmeof_nqn() -> String {
    "nqn.2024.io.stormblock:default".to_string()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct ReactorCfg {
    pub cores: usize,
    pub pin_cores: bool,
}

#[allow(clippy::derivable_impls)]
impl Default for ReactorCfg {
    fn default() -> Self {
        ReactorCfg {
            cores: 0,
            pin_cores: cfg!(target_os = "linux"),
        }
    }
}

impl StormBlockConfig {
    /// Load configuration from a TOML file. Returns default if file doesn't exist.
    pub fn load(path: &str) -> anyhow::Result<Self> {
        if !Path::new(path).exists() {
            tracing::info!("Config file not found at {path}, using defaults");
            return Ok(Self::default());
        }
        let contents = std::fs::read_to_string(path)?;
        let mut config: StormBlockConfig = toml::from_str(&contents)?;
        // Every command that reads the file refuses a typo here, not only
        // the daemon's `validate` (#520).
        config.fabric.validate().map_err(|e| anyhow::anyhow!("{path}: {e}"))?;
        if let Some(why) = config.adopt_old_registration(&contents) {
            tracing::warn!("{path}: {why}");
        }
        for key in retired_keys(&contents) {
            tracing::warn!("{path}: {key} is set and does nothing (#165)");
        }
        if let Some(f) = config.metadata.format {
            anyhow::ensure!(f == 1 || f == 2, "[metadata] format = {f}: 1 or 2");
            crate::drive::slab::set_default_format(f);
            tracing::info!("new slabs are written in metadata format {f}");
        }
        crate::drive::sums::set_create(config.checksums.create);
        if let Some([lo, hi]) = config.management.nvme_cntlid_range {
            anyhow::ensure!(
                (1..=0xFFEF).contains(&lo) && (lo..=0xFFEF).contains(&hi),
                "[management] nvme_cntlid_range = [{lo}, {hi}]: 1 <= min <= max <= 65519"
            );
            crate::target::nvmeof::set_default_cntlid_range(lo, hi);
            tracing::info!("NVMe controller IDs {lo}..={hi}");
        }
        crate::mgmt::nvme_creds::set_profile(config.management.crypto_profile);
        Ok(config)
    }

    /// Resolve the networks the configuration names (#85): the storage
    /// interface's address (waiting up to `[storage] wait_secs` for it) and
    /// the control interface's, and narrow every wildcard data-path bind to
    /// the storage address from here on. Called once at start, after the
    /// configuration is merged. Never fails: a storage interface with no
    /// address leaves the data targets on loopback (the LAN never serves
    /// them) and says so; the control channel is not affected.
    pub async fn apply_networks(&mut self) {
        if let Some(name) = self.management.interface.clone().filter(|s| !s.trim().is_empty()) {
            self.management.interface_addr =
                wait_for_address(&name, None, 10).await;
            match self.management.interface_addr {
                Some(a) => tracing::info!("control channel on {name} ({a})"),
                None => tracing::warn!(
                    "[management] interface {name} has no address: the beacon and the control address use the default route"
                ),
            }
        }
        // Interfaces a connection never leaves by (#450).
        crate::netif::set_path_skip(self.storage.path_skip.clone());
        // How a path is held to its source (#596).
        let bind = self.storage.path_bind.as_deref().and_then(|w| {
            let b = crate::netif::PathBind::parse(w);
            if b.is_none() {
                tracing::warn!("[storage] path_bind = {w:?}: device or address; taken as device (#596)");
            }
            b
        });
        crate::netif::set_path_bind(bind);
        let names = self.storage.interface_names();
        let Some(name) = names.first().cloned() else {
            crate::netif::set_data_address(None);
            crate::netif::set_path_sources(Vec::new());
            return;
        };
        let wanted = match self.storage.address.as_deref().map(str::parse::<std::net::IpAddr>) {
            Some(Ok(a)) => Some(a),
            Some(Err(e)) => {
                tracing::error!("[storage] address {:?}: {e}; using {name}'s own", self.storage.address);
                None
            }
            None => None,
        };
        let wait = self.storage.wait_secs.unwrap_or(30);
        // Each interface's address, the first one's waited for in full and
        // the rest with what is left of the wait (#90).
        let started = std::time::Instant::now();
        let mut resolved = Vec::new();
        let mut sources = Vec::new();
        for (i, iface) in names.iter().enumerate() {
            let left = wait.saturating_sub(started.elapsed().as_secs());
            let want = if i == 0 { wanted } else { None };
            match wait_for_address(iface, want, if i == 0 { wait } else { left }).await {
                Some(a) => {
                    let prefix = crate::netif::addresses_with_prefix(iface)
                        .into_iter()
                        .find(|(x, _)| *x == a)
                        .map(|(_, p)| p)
                        .unwrap_or(if a.is_ipv4() { 32 } else { 128 });
                    tracing::info!("data path on {iface} ({a}/{prefix}): NVMe/TCP and iSCSI listen there");
                    resolved.push(a);
                    sources.push(crate::netif::PathSource { interface: iface.clone(), address: a, prefix });
                }
                None => tracing::error!(
                    "[storage] interface {iface} has no address after {wait} s: it carries no path until the engine restarts"
                ),
            }
            let st = crate::netif::state_of(iface, resolved.last().copied(), self.storage.mtu);
            if st.mtu_mismatch {
                tracing::warn!(
                    "[storage] interface {iface} has MTU {} and the storage network is {}: large transfers will stall",
                    st.mtu.unwrap_or(0),
                    self.storage.mtu.unwrap_or(0)
                );
            }
        }
        if resolved.is_empty() {
            let lo = match wanted {
                Some(std::net::IpAddr::V6(_)) => std::net::IpAddr::V6(std::net::Ipv6Addr::LOCALHOST),
                _ => std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST),
            };
            self.storage.resolved = None;
            self.storage.resolved_all = Vec::new();
            self.storage.unresolved = true;
            crate::netif::set_data_address(Some(lo));
            crate::netif::set_path_sources(Vec::new());
            tracing::error!(
                "[storage] interface {} has {} after {wait} s: the data targets listen on {lo} only \
                 until the engine restarts — volumes are unreachable from other machines; the control channel is up",
                names.join(", "),
                match wanted {
                    Some(a) => format!("no address {a}"),
                    None => "no address".to_string(),
                }
            );
            return;
        }
        self.storage.resolved = resolved.first().copied();
        self.storage.resolved_all = resolved.clone();
        self.storage.unresolved = false;
        crate::netif::set_data_addresses(resolved);
        crate::netif::set_path_sources(sources);
    }

    /// Every host a data-path initiator may dial (#90): `[storage]
    /// advertised_addr`, else every storage interface's address, else the
    /// one [`data_host`](Self::data_host).
    pub fn data_hosts(&self, listen_host: &str) -> Vec<String> {
        if self.storage.interface_name().is_some()
            && self.storage.advertised_addr.as_deref().map(str::trim).filter(|h| !h.is_empty()).is_none()
            && self.storage.resolved_all.len() > 1
        {
            return self.storage.resolved_all.iter().map(|a| a.to_string()).collect();
        }
        vec![self.data_host(listen_host)]
    }

    /// The host a data-path initiator is told to dial (#85): `[storage]
    /// advertised_addr`, else the storage interface's address, else (one
    /// network) the management chain for a target listening on `listen_host`.
    pub fn data_host(&self, listen_host: &str) -> String {
        self.data_advertised_host()
            .unwrap_or_else(|| self.management.resolve_advertised_host(listen_host))
    }

    /// The data host when one is known without guessing: the storage
    /// network's, else `management.advertised_addr`.
    pub fn data_advertised_host(&self) -> Option<String> {
        if self.storage.interface_name().is_some() {
            if let Some(h) = self.storage.advertised_addr.as_deref().map(str::trim).filter(|h| !h.is_empty()) {
                return Some(h.to_string());
            }
            if let Some(a) = self.storage.resolved {
                return Some(a.to_string());
            }
            if self.storage.unresolved {
                // Bound to loopback; naming the LAN address would send an
                // initiator to a port nothing listens on.
                return crate::netif::data_address().map(|a| a.to_string());
            }
        }
        self.management.advertised_host()
    }

    /// The data path and control channel as they are now, for health.
    pub fn network_report(&self) -> NetworkReport {
        NetworkReport {
            data_path: self.storage.interface_name().map(|name| {
                let addr = self.storage.resolved.or_else(crate::netif::data_address);
                crate::netif::state_of(&name, addr, self.storage.mtu)
            }),
            data_paths: {
                let names = self.storage.interface_names();
                if names.len() < 2 {
                    Vec::new()
                } else {
                    let sources = crate::netif::path_sources();
                    names
                        .iter()
                        .map(|n| {
                            let addr = sources.iter().find(|s| &s.interface == n).map(|s| s.address);
                            crate::netif::state_of(n, addr, self.storage.mtu)
                        })
                        .collect()
                }
            },
            control: self.management.interface.as_deref().filter(|s| !s.is_empty()).map(|name| {
                crate::netif::state_of(name, self.management.interface_addr, None)
            }),
        }
    }

    /// Merge CLI arguments into this config (CLI takes precedence).
    #[allow(clippy::too_many_arguments)]
    pub fn merge_cli(
        &mut self,
        devices: &[String],
        raid_level: Option<RaidLevel>,
        stripe_kb: u64,
        volumes: &[(String, u64, Option<String>)],
        #[cfg(feature = "iscsi")] iscsi_addr: Option<&str>,
        #[cfg(feature = "iscsi")] iscsi_target_name: Option<&str>,
        #[cfg(feature = "iscsi")] chap_user: Option<&str>,
        #[cfg(feature = "iscsi")] chap_secret: Option<&str>,
        nvmeof_addr: Option<&str>,
        nvmeof_nqn: Option<&str>,
        reactor_cores: usize,
        data_dir: Option<&str>,
    ) {
        // `--data-dir` is the node's data directory, not only the volume
        // manager's (#163): the token file, `/serve/v1`, templates, synonyms,
        // `/v1` state and discovery all read `[management] data_dir`.
        if let Some(d) = data_dir {
            self.management.data_dir = Some(d.to_string());
        }

        // CLI devices override config drives
        if !devices.is_empty() {
            self.drives = devices.iter()
                .map(|p| DriveConfig { path: p.clone(), ..Default::default() })
                .collect();
        }

        // CLI RAID overrides config arrays
        if let Some(level) = raid_level {
            let drive_paths: Vec<String> = self.drives.iter()
                .enumerate()
                .map(|(i, d)| d.device_path(i).unwrap_or_else(|_| d.path.clone()))
                .collect();
            self.arrays = vec![ArrayConfig {
                name: "cli-array".to_string(),
                level,
                drives: drive_paths,
                stripe_kb,
            }];
        }

        // CLI volumes override config volumes
        if !volumes.is_empty() {
            self.volumes = volumes.iter()
                .map(|(name, size, redundancy)| VolumeConfig {
                    name: name.clone(),
                    size: size.to_string(),
                    array: "cli-array".to_string(),
                    redundancy: redundancy.clone(),
                })
                .collect();
        }

        // iSCSI: the flags, else the file, else the defaults (#164). Every
        // value an unset flag leaves alone is the file's; the section is
        // always there afterwards, as the daemon has always had it.
        #[cfg(feature = "iscsi")]
        {
            let existing = self.iscsi.take().unwrap_or(IscsiExportConfig {
                listen_addr: default_iscsi_addr(),
                target_name: default_iscsi_target_name(),
                chap_user: None,
                chap_secret: None,
                max_connections: default_max_connections(),
            });
            self.iscsi = Some(IscsiExportConfig {
                listen_addr: iscsi_addr.unwrap_or(&existing.listen_addr).to_string(),
                target_name: iscsi_target_name.unwrap_or(&existing.target_name).to_string(),
                chap_user: chap_user.map(|s| s.to_string()).or(existing.chap_user),
                chap_secret: chap_secret.map(|s| s.to_string()).or(existing.chap_secret),
                max_connections: existing.max_connections,
            });
        }

        // NVMe-oF likewise (#164).
        {
            let existing = self.nvmeof.take().unwrap_or(NvmeofExportConfig {
                listen_addr: default_nvmeof_addr(),
                nqn: default_nvmeof_nqn(),
                export_drives: default_export_drives(),
                allow_any_host: false,
                allowed_hosts: Vec::new(),
                require_dhchap: false,
                require_tls: false,
                boothost_host_nqn: None,
            });
            // `..existing` rather than a fresh struct: rebuilding it field by
            // field silently dropped everything the overrides did not mention,
            // which is why a `[nvmeof]` setting in the config file appeared to
            // do nothing whenever the command line touched this section at all.
            self.nvmeof = Some(NvmeofExportConfig {
                listen_addr: nvmeof_addr.unwrap_or(&existing.listen_addr).to_string(),
                nqn: nvmeof_nqn.unwrap_or(&existing.nqn).to_string(),
                ..existing
            });
        }

        if reactor_cores > 0 {
            self.reactor.cores = reactor_cores;
        }
    }

    /// The iSCSI settings in effect: the section, else the defaults (#164).
    #[cfg(feature = "iscsi")]
    pub fn iscsi_effective(&self) -> IscsiExportConfig {
        self.iscsi.clone().unwrap_or(IscsiExportConfig {
            listen_addr: default_iscsi_addr(),
            target_name: default_iscsi_target_name(),
            chap_user: None,
            chap_secret: None,
            max_connections: default_max_connections(),
        })
    }

    /// Where the shared NVMe-oF target listens: the section, else the
    /// default (#164).
    pub fn nvmeof_listen(&self) -> String {
        self.nvmeof.as_ref().map(|n| n.listen_addr.clone()).unwrap_or_else(default_nvmeof_addr)
    }

    /// Validate configuration values.
    pub fn validate(&self) -> anyhow::Result<()> {
        if !matches!(self.rollback.prune.as_str(), "boot-ok" | "off") {
            anyhow::bail!("[rollback] prune = {:?}: boot-ok or off", self.rollback.prune);
        }
        self.containers.validate()?;
        // Half a CHAP pair is a mistake, not a choice to run without
        // authentication (#164): refused rather than quietly served open.
        #[cfg(feature = "iscsi")]
        if let Some(i) = &self.iscsi {
            match (&i.chap_user, &i.chap_secret) {
                (Some(_), None) => anyhow::bail!("[iscsi] chap_user is set and chap_secret is not: both, or neither"),
                (None, Some(_)) => anyhow::bail!("[iscsi] chap_secret is set and chap_user is not: both, or neither"),
                (Some(u), Some(s)) if u.is_empty() || s.is_empty() => {
                    anyhow::bail!("[iscsi] chap_user and chap_secret must not be empty")
                }
                _ => {}
            }
        }
        self.fabric.validate()?;
        if let Some(place) = self.management.kubernetes.as_ref().and_then(|k| k.revoked_clients.as_deref()) {
            if crate::mgmt::revoked_clients::parse_place(place).is_none() {
                anyhow::bail!("[management.kubernetes] revoked_clients = {place:?}: <namespace>/<name> (#773)");
            }
        }

        // Check management listen address parses
        self.management.listen_addr.parse::<SocketAddr>()
            .map_err(|e| anyhow::anyhow!("invalid management listen_addr '{}': {e}", self.management.listen_addr))?;

        // Validate TLS config: both cert and key must be provided together. A
        // file that is not there yet is no error (#483): on a node it appears
        // after the engine starts, and `mgmt::tls` takes it up then.
        match (&self.management.tls_cert, &self.management.tls_key) {
            (Some(_), Some(_)) => {}
            (Some(_), None) => anyhow::bail!("tls_cert requires tls_key to also be set"),
            (None, Some(_)) => anyhow::bail!("tls_key requires tls_cert to also be set"),
            (None, None) => {} // No TLS, fine
        }
        if let Some(boot) = &self.management.boot_listen {
            let at = boot.parse::<SocketAddr>().map_err(|e| anyhow::anyhow!("invalid boot_listen '{boot}': {e}"))?;
            let api = self.management.listen_addr.parse::<SocketAddr>().map(|a| a.port()).unwrap_or(0);
            if at.port() == api && api != 0 {
                anyhow::bail!("boot_listen {boot} is the management API's port: it is a port of its own");
            }
        }
        match self.management.tls_mode.as_deref() {
            None | Some("required") | Some("optional") => {}
            Some(other) => anyhow::bail!("tls_mode is \"required\" or \"optional\", not \"{other}\""),
        }
        for (key, file) in [
            ("tls_client_ca", &self.management.tls_client_ca),
            ("tls_client_crl", &self.management.tls_client_crl),
            ("tls_admin_ca", &self.management.tls_admin_ca),
            ("tls_admin_crl", &self.management.tls_admin_crl),
        ] {
            if file.is_some() && self.management.tls_cert.is_none() {
                anyhow::bail!("{key} needs tls_cert and tls_key: client certificates are asked for over TLS only");
            }
        }
        if self.management.tls_client_crl.is_some() && self.management.tls_client_ca.is_none() {
            anyhow::bail!("tls_client_crl needs tls_client_ca: it revokes what the node CA issued");
        }

        // Check for port conflicts
        let mgmt_port = self.management.listen_addr.parse::<SocketAddr>()
            .map(|a| a.port())
            .unwrap_or(9090);

        #[cfg(feature = "iscsi")]
        if let Some(ref iscsi) = self.iscsi {
            let port = iscsi.listen_addr.parse::<SocketAddr>()
                .map_err(|e| anyhow::anyhow!("invalid iSCSI listen_addr: {e}"))?
                .port();
            if port == mgmt_port {
                anyhow::bail!("iSCSI port {port} conflicts with management port");
            }
            // CHAP: both user and secret must be set together
            if iscsi.chap_user.is_some() != iscsi.chap_secret.is_some() {
                anyhow::bail!("CHAP requires both chap_user and chap_secret");
            }
        }

        if let Some(ref nvmeof) = self.nvmeof {
            let port = nvmeof.listen_addr.parse::<SocketAddr>()
                .map_err(|e| anyhow::anyhow!("invalid NVMe-oF listen_addr: {e}"))?
                .port();
            if port == mgmt_port {
                anyhow::bail!("NVMe-oF port {port} conflicts with management port");
            }
        }

        // Validate volume sizes and policies
        for vol in &self.volumes {
            parse_size(&vol.size)
                .map_err(|e| anyhow::anyhow!("invalid volume size '{}': {e}", vol.size))?;
            if let Some(r) = &vol.redundancy {
                crate::volume::RedundancyPolicy::parse(r)
                    .map_err(|e| anyhow::anyhow!("volume '{}': redundancy '{r}': {e}", vol.name))?;
            }
        }

        // Validate cluster TLS config
        #[cfg(feature = "cluster")]
        if self.cluster.enabled && self.cluster.tls_enabled {
            // Cluster TLS requires management TLS (they share the same server)
            if self.management.tls_cert.is_none() || self.management.tls_key.is_none() {
                anyhow::bail!(
                    "cluster.tls_enabled requires management TLS (tls_cert + tls_key) \
                     since cluster RPCs share the management API server"
                );
            }
            // Validate CA cert path if specified
            if let Some(ca_path) = &self.cluster.tls_ca_cert {
                if !Path::new(ca_path).exists() {
                    anyhow::bail!("cluster TLS CA cert file not found: {ca_path}");
                }
            }
        }

        // Registration with stormstorage (#170).
        if self.registration.enabled {
            if self.registration.url.is_empty() {
                anyhow::bail!("[registration] url is required when [registration] enabled = true");
            }
            if self.registration.advertise_addr.is_empty() {
                anyhow::bail!("[registration] advertise_addr is required when [registration] enabled = true");
            }
        }

        // Array stripe sizes should be reasonable
        for arr in &self.arrays {
            if arr.stripe_kb < 4 || arr.stripe_kb > 4096 {
                anyhow::bail!("stripe_kb {} out of range [4..4096]", arr.stripe_kb);
            }
            if arr.drives.is_empty() {
                anyhow::bail!("array '{}' has no drives", arr.name);
            }
        }

        Ok(())
    }
}

/// Configuration for a declarative LUN (loaded from stormblock.toml).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LunConfig {
    /// LUN ID (0-255).
    pub id: u64,
    /// Path to backing file or block device.
    pub path: String,
    /// Size for file-backed LUNs (creates/extends file). Ignored for block devices.
    pub size: Option<String>,
    /// Read-only LUN (default: false).
    #[serde(default)]
    pub readonly: bool,
}

/// Settings the file may still carry that nothing builds (#165), each with
/// why: `[boot]` (an iPXE template server that is not this engine's), and
/// `[cluster]`'s replication mode and factor (volumes are replicated across
/// nodes by stormstorage's heads, #179, not by the engine). Read with a
/// warning, never refused: a node with an older file still starts.
impl StormBlockConfig {
    /// `[stormfs]` is the old spelling of `[registration]` (#170): taken as
    /// it when the file gives no `[registration]`, and ignored when it does.
    /// Answers the warning to log either way.
    pub fn adopt_old_registration(&mut self, contents: &str) -> Option<String> {
        let old = self.stormfs.take()?;
        let has_new = toml::from_str::<serde_json::Value>(contents).ok().is_some_and(|v| v.get("registration").is_some());
        if has_new {
            return Some(
                "[stormfs] is the old spelling of [registration] and is ignored: [registration] is given (#170)".into(),
            );
        }
        self.registration = old;
        Some(
            "[stormfs] is the old spelling of [registration] (the route is stormstorage's, #170); read as \
             [registration] (url = metadata_url). Rename it."
                .into(),
        )
    }
}

pub fn retired_keys(contents: &str) -> Vec<&'static str> {
    let Ok(v) = toml::from_str::<serde_json::Value>(contents) else { return Vec::new() };
    let mut out = Vec::new();
    if v.get("boot").is_some() {
        out.push("[boot] (no iPXE template server in this engine)");
    }
    if let Some(c) = v.get("cluster") {
        if c.get("replication_mode").is_some() {
            out.push("[cluster] replication_mode (cross-node copies are stormstorage's, #179)");
        }
        if c.get("replication_factor").is_some() {
            out.push("[cluster] replication_factor (cross-node copies are stormstorage's, #179)");
        }
    }
    out
}

/// Parse a human-readable size string into bytes.
/// Supports T, G, M, K suffixes (base-1024).
pub fn parse_size(s: &str) -> Result<u64, String> {
    let s = s.trim();
    let (num_str, multiplier) = if let Some(n) = s.strip_suffix('T') {
        (n, 1024u64 * 1024 * 1024 * 1024)
    } else if let Some(n) = s.strip_suffix('G') {
        (n, 1024u64 * 1024 * 1024)
    } else if let Some(n) = s.strip_suffix('M') {
        (n, 1024u64 * 1024)
    } else if let Some(n) = s.strip_suffix('K') {
        (n, 1024u64)
    } else {
        (s, 1u64)
    };
    let num: u64 = num_str.trim().parse()
        .map_err(|_| format!("invalid size number: '{num_str}'"))?;
    Ok(num * multiplier)
}

/// Format bytes as a human-readable size string.
pub fn human_size(bytes: u64) -> String {
    const TB: u64 = 1024 * 1024 * 1024 * 1024;
    const GB: u64 = 1024 * 1024 * 1024;
    const MB: u64 = 1024 * 1024;
    const KB: u64 = 1024;

    if bytes >= TB {
        format!("{:.1} TB", bytes as f64 / TB as f64)
    } else if bytes >= GB {
        format!("{:.1} GB", bytes as f64 / GB as f64)
    } else if bytes >= MB {
        format!("{:.1} MB", bytes as f64 / MB as f64)
    } else if bytes >= KB {
        format!("{:.1} KB", bytes as f64 / KB as f64)
    } else {
        format!("{bytes} B")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mgmt_with(advertised: Option<&str>, listen: &str) -> ManagementConfig {
        ManagementConfig {
            listen_addr: listen.to_string(),
            advertised_addr: advertised.map(|s| s.to_string()),
            ..Default::default()
        }
    }

    #[test]
    fn advertised_host_parses_forms() {
        assert_eq!(
            mgmt_with(Some("10.0.0.5"), "0.0.0.0:9090").advertised_host().as_deref(),
            Some("10.0.0.5")
        );
        assert_eq!(
            mgmt_with(Some("10.0.0.5:4420"), "0.0.0.0:9090").advertised_host().as_deref(),
            Some("10.0.0.5")
        );
        assert_eq!(
            mgmt_with(Some("[fd00::1]:4420"), "0.0.0.0:9090").advertised_host().as_deref(),
            Some("fd00::1")
        );
        // A bare IPv6 literal has more than one colon and keeps all of it.
        assert_eq!(
            mgmt_with(Some("fd00::1"), "0.0.0.0:9090").advertised_host().as_deref(),
            Some("fd00::1")
        );
        // Wildcards and blanks advertise nothing.
        assert!(mgmt_with(Some("0.0.0.0"), "0.0.0.0:9090").advertised_host().is_none());
        assert!(mgmt_with(Some("  "), "0.0.0.0:9090").advertised_host().is_none());
    }

    #[test]
    fn resolve_advertised_host_preference_order() {
        // Explicit advertised address wins over everything.
        let c = mgmt_with(Some("203.0.113.7"), "192.168.1.10:9090");
        assert_eq!(c.resolve_advertised_host("10.1.1.1"), "203.0.113.7");

        // No advertised address: a concrete target listen host is used as-is.
        let c = mgmt_with(None, "0.0.0.0:9090");
        assert_eq!(c.resolve_advertised_host("10.1.1.1"), "10.1.1.1");

        // Wildcard target listen host falls back to a concrete mgmt host.
        let c = mgmt_with(None, "192.168.1.10:9090");
        assert_eq!(c.resolve_advertised_host("0.0.0.0"), "192.168.1.10");

        // Everything wildcard: the node's own routable address, and loopback
        // only on a host that has no route at all. Never the unspecified
        // address, and never loopback while a route exists — that answer
        // names the *initiator's* machine, not this one.
        let c = mgmt_with(None, "0.0.0.0:9090");
        let got = c.resolve_advertised_host("0.0.0.0");
        match primary_local_host() {
            Some(ip) => {
                assert_eq!(got, ip);
                assert_ne!(got, "127.0.0.1");
                assert!(got.parse::<std::net::IpAddr>().is_ok(), "{got}");
            }
            None => assert_eq!(got, "127.0.0.1"),
        }
        assert_ne!(got, "0.0.0.0");
    }

    #[test]
    fn containers_section() {
        // The config StormCOS Lite is given (#877).
        let c: StormBlockConfig = toml::from_str(include_str!("../../deploy/lite/stormblock.toml")).unwrap();
        c.containers.validate().unwrap();
        assert_eq!(c.containers.store.as_deref(), Some("/var/lib/stormblock/containers.img"));
        assert!(c.drives.is_empty());
        for bad in ["store = \"here\"", "image_size = \"1M\"", "store_size = \"x\"", "namespace = \"A_b\""] {
            let c: StormBlockConfig = toml::from_str(&format!("[containers]\n{bad}")).unwrap();
            assert!(c.containers.validate().is_err(), "{bad}");
        }
        assert!(toml::from_str::<StormBlockConfig>("[containers]\nstorre = \"/x\"").is_err());
    }

    #[test]
    fn parse_size_units() {
        assert_eq!(parse_size("100").unwrap(), 100);
        assert_eq!(parse_size("4K").unwrap(), 4096);
        assert_eq!(parse_size("64M").unwrap(), 64 * 1024 * 1024);
        assert_eq!(parse_size("1G").unwrap(), 1024 * 1024 * 1024);
        assert_eq!(parse_size("2T").unwrap(), 2 * 1024 * 1024 * 1024 * 1024);
    }

    #[test]
    fn parse_size_with_whitespace() {
        assert_eq!(parse_size("  100G  ").unwrap(), 100 * 1024 * 1024 * 1024);
    }

    #[test]
    fn parse_size_invalid() {
        assert!(parse_size("abc").is_err());
        assert!(parse_size("G").is_err());
    }

    #[test]
    fn human_size_formatting() {
        assert_eq!(human_size(0), "0 B");
        assert_eq!(human_size(512), "512 B");
        assert_eq!(human_size(1024), "1.0 KB");
        assert_eq!(human_size(1024 * 1024), "1.0 MB");
        assert_eq!(human_size(1024 * 1024 * 1024), "1.0 GB");
        assert_eq!(human_size(1024u64 * 1024 * 1024 * 1024), "1.0 TB");
    }

    #[test]
    fn default_config() {
        let cfg = StormBlockConfig::default();
        assert_eq!(cfg.management.listen_addr, "0.0.0.0:9090");
        assert!(cfg.drives.is_empty());
        assert!(cfg.arrays.is_empty());
        assert!(cfg.volumes.is_empty());
    }

    #[test]
    fn parse_toml_config() {
        let toml_str = r#"
[management]
listen_addr = "127.0.0.1:9091"

[[drives]]
path = "/dev/sda"

[[drives]]
path = "/dev/sdb"

[[arrays]]
name = "data"
level = "Raid1"
drives = ["/dev/sda", "/dev/sdb"]
stripe_kb = 128

[[volumes]]
name = "vol0"
size = "100G"
array = "data"

[reactor]
cores = 4
pin_cores = false
"#;
        let cfg: StormBlockConfig = toml::from_str(toml_str).unwrap();
        assert_eq!(cfg.management.listen_addr, "127.0.0.1:9091");
        assert_eq!(cfg.drives.len(), 2);
        assert_eq!(cfg.arrays.len(), 1);
        assert_eq!(cfg.arrays[0].level, RaidLevel::Raid1);
        assert_eq!(cfg.arrays[0].stripe_kb, 128);
        assert_eq!(cfg.volumes.len(), 1);
        assert_eq!(cfg.reactor.cores, 4);
    }

    #[test]
    fn validate_port_conflict() {
        let mut cfg = StormBlockConfig::default();
        cfg.management.listen_addr = "0.0.0.0:3260".to_string();
        #[cfg(feature = "iscsi")]
        {
            cfg.iscsi = Some(IscsiExportConfig {
                listen_addr: "0.0.0.0:3260".to_string(),
                target_name: "iqn.2024.io.test:t1".to_string(),
                chap_user: None,
                chap_secret: None,
                max_connections: default_max_connections(),
            });
            assert!(cfg.validate().is_err());
        }
    }

    #[test]
    fn validate_bad_stripe() {
        let mut cfg = StormBlockConfig::default();
        cfg.arrays.push(ArrayConfig {
            name: "bad".to_string(),
            level: RaidLevel::Raid5,
            drives: vec!["/dev/sda".to_string()],
            stripe_kb: 2, // too small
        });
        assert!(cfg.validate().is_err());
    }

    // ---- the serving surface (#60) -------------------------------------

    fn cfg_with_data_dir(dir: &str) -> StormBlockConfig {
        let mut c = StormBlockConfig::default();
        c.management.data_dir = Some(dir.to_string());
        c
    }

    /// The point of #60: a node that configured nothing about serving still
    /// serves, because serving volumes is the job rather than a choice.
    #[test]
    fn serving_is_on_by_default_once_there_is_somewhere_to_keep_state() {
        let cfg = cfg_with_data_dir("/var/lib/stormblock");
        let s = cfg
            .serve_config("0.0.0.0:3260", "0.0.0.0:4420")
            .expect("a node with a data dir serves");

        assert_eq!(s.data_dir, "/var/lib/stormblock/serve");
        assert_eq!(s.portal_base, ServeConfigDefaults::portal_base());
        assert!(!s.iscsi_enabled, "NVMe-TCP is the transport");
        assert_eq!(s.nvmeof_bind, "0.0.0.0:4420");
        assert_eq!(s.iscsi_bind, "0.0.0.0:3260");
    }

    /// Without anywhere durable the wiring table cannot survive a restart,
    /// and a restart could then hand a LUN a consumer is attached to over to
    /// a different volume. Refusing is the safe answer.
    #[test]
    fn no_data_dir_anywhere_means_no_serving() {
        let cfg = StormBlockConfig::default();
        let err = cfg.serve_config("0.0.0.0:3260", "0.0.0.0:4420").unwrap_err();
        assert_eq!(err, ServeSkipped::NoDataDir);
        assert!(
            err.to_string().contains("survive a restart"),
            "the reason has to be actionable: {err}"
        );
    }

    #[test]
    fn serving_can_be_turned_off_outright() {
        let mut cfg = cfg_with_data_dir("/var/lib/stormblock");
        cfg.serve.enabled = false;
        assert_eq!(
            cfg.serve_config("0.0.0.0:3260", "0.0.0.0:4420").unwrap_err(),
            ServeSkipped::Disabled
        );
    }

    /// A consumer told to attach to 0.0.0.0 cannot. The advertise address
    /// falls back through the same ladder the NVMe-oF discovery log uses.
    #[test]
    fn the_advertise_address_is_never_a_wildcard_when_anything_better_exists() {
        // Explicit wins.
        let mut cfg = cfg_with_data_dir("/d");
        cfg.management.advertised_addr = Some("10.0.0.5".to_string());
        let s = cfg.serve_config("0.0.0.0:3260", "0.0.0.0:4420").unwrap();
        assert_eq!(s.advertise_addr, "10.0.0.5");

        // Then the target's own listen host.
        let cfg = cfg_with_data_dir("/d");
        let s = cfg.serve_config("0.0.0.0:3260", "10.0.0.6:4420").unwrap();
        assert_eq!(s.advertise_addr, "10.0.0.6");

        // Then the management listen host.
        let mut cfg = cfg_with_data_dir("/d");
        cfg.management.listen_addr = "10.0.0.7:8080".to_string();
        let s = cfg.serve_config("0.0.0.0:3260", "0.0.0.0:4420").unwrap();
        assert_eq!(s.advertise_addr, "10.0.0.7");

        // With nothing configured, the node's own routable address — the
        // serving surface advertises what a remote consumer can dial, and
        // loopback there names the consumer's machine rather than this one.
        let cfg = cfg_with_data_dir("/d");
        let s = cfg.serve_config("0.0.0.0:3260", "0.0.0.0:4420").unwrap();
        assert_eq!(s.advertise_addr, primary_local_host().unwrap_or_else(|| "127.0.0.1".into()));
        assert_ne!(s.advertise_addr, "0.0.0.0");
    }

    /// A storage network (#85): the data path is advertised and bound on it,
    /// the control channel keeps the management address.
    #[tokio::test]
    async fn the_data_path_is_advertised_on_the_storage_network_and_control_on_the_lan() {
        let _serial = crate::testlock::net().await; // #585: process-wide NIC state
        let mut cfg: StormBlockConfig = toml::from_str(
            "[management]\nadvertised_addr = \"192.0.2.5\"\ndata_dir = \"/nonexistent/sb\"\n[storage]\ninterface = \"lo\"\nwait_secs = 1\n",
        )
        .unwrap();
        // Before: one network, the management address for both.
        assert_eq!(cfg.data_host("0.0.0.0"), "192.0.2.5");
        cfg.apply_networks().await;
        assert_eq!(cfg.storage.resolved, Some("127.0.0.1".parse().unwrap()));
        assert_eq!(cfg.data_host("0.0.0.0"), "127.0.0.1");
        assert_eq!(cfg.management.resolve_advertised_host("0.0.0.0"), "192.0.2.5");
        assert_eq!(
            crate::netif::data_bind("0.0.0.0:4420".parse().unwrap()),
            "127.0.0.1:4420".parse().unwrap()
        );
        let s = cfg.serve_config("0.0.0.0:3260", "0.0.0.0:4420");
        if let Ok(s) = s {
            assert_eq!(s.advertise_addr, "127.0.0.1");
        }
        let report = cfg.network_report();
        assert_eq!(report.data_path.as_ref().unwrap().state, "up");
        assert!(report.control.is_none());

        // An explicit advertised address for the storage network wins.
        cfg.storage.advertised_addr = Some("storage.example".into());
        assert_eq!(cfg.data_host("0.0.0.0"), "storage.example");
        crate::netif::set_data_address(None);
    }

    /// A storage interface with no address: the data targets go to loopback
    /// and say so; never the LAN, never the management address.
    #[tokio::test]
    async fn a_storage_interface_without_an_address_keeps_the_data_path_off_the_lan() {
        let _serial = crate::testlock::net().await; // #585: process-wide NIC state
        let mut cfg: StormBlockConfig = toml::from_str(
            "[management]\nadvertised_addr = \"192.0.2.5\"\ninterface = \"lo\"\n[storage]\ninterface = \"nosuch0\"\nwait_secs = 0\n",
        )
        .unwrap();
        cfg.apply_networks().await;
        assert!(cfg.storage.unresolved);
        assert_eq!(
            crate::netif::data_bind("0.0.0.0:4420".parse().unwrap()),
            "127.0.0.1:4420".parse().unwrap()
        );
        assert_eq!(cfg.data_host("0.0.0.0"), "127.0.0.1");
        let report = cfg.network_report();
        assert_eq!(report.data_path.as_ref().unwrap().state, "missing");
        assert_eq!(report.control.as_ref().unwrap().interface, "lo");
        let v = serde_json::to_value(&report).unwrap();
        assert_eq!(v["data_path"]["interface"], "nosuch0");
        crate::netif::set_data_address(None);
    }

    /// The control interface's address is the control fallback (#85).
    #[tokio::test]
    async fn the_control_interface_names_the_control_address() {
        let _serial = crate::testlock::net().await; // #585: process-wide NIC state
        let mut cfg: StormBlockConfig = toml::from_str("[management]\ninterface = \"lo\"\n").unwrap();
        cfg.apply_networks().await;
        assert_eq!(cfg.management.interface_addr, Some("127.0.0.1".parse().unwrap()));
        assert_eq!(cfg.management.resolve_advertised_host("0.0.0.0"), "127.0.0.1");
        // No storage network: data follows control.
        assert_eq!(cfg.data_host("0.0.0.0"), "127.0.0.1");
        assert_eq!(crate::netif::data_address(), None);
    }

    /// `serve.advertise_addr` overrides even an explicit management one: a
    /// node can be reached at a different address for data than for control.
    #[test]
    fn serve_advertise_addr_overrides_the_management_one() {
        let mut cfg = cfg_with_data_dir("/d");
        cfg.management.advertised_addr = Some("10.0.0.5".to_string());
        cfg.serve.advertise_addr = Some("192.168.1.9".to_string());
        let s = cfg.serve_config("0.0.0.0:3260", "0.0.0.0:4420").unwrap();
        assert_eq!(s.advertise_addr, "192.168.1.9");
    }

    #[test]
    fn every_serving_parameter_can_be_overridden() {
        let mut cfg = cfg_with_data_dir("/d");
        cfg.serve.data_dir = Some("/srv/state".to_string());
        cfg.serve.iscsi_enabled = Some(true);
        cfg.serve.portal_base = Some(9000);
        cfg.serve.portal_span = Some(16);
        cfg.serve.drain_grace_secs = Some(7);
        cfg.serve.reap_secs = Some(0);
        cfg.serve.reap_apply = Some(false);
        cfg.serve.nqn_prefix = Some("nqn.2026-08.example".to_string());

        let s = cfg.serve_config("0.0.0.0:3260", "0.0.0.0:4420").unwrap();
        assert_eq!(s.data_dir, "/srv/state");
        assert!(s.iscsi_enabled);
        assert_eq!(s.portal_base, 9000);
        assert_eq!(s.portal_span, 16);
        assert_eq!(s.drain_grace_secs, 7);
        assert_eq!(s.reap_secs, 0, "0 disables the reaper");
        assert!(!s.reap_apply);
        assert_eq!(s.nqn_prefix, "nqn.2026-08.example");
    }

    /// A config file with no `[serve]` section at all must still parse and
    /// still serve — the whole point is that nobody has to know about it.
    #[test]
    fn a_config_without_a_serve_section_still_serves() {
        let toml_str = r#"
[management]
listen_addr = "0.0.0.0:8080"
data_dir = "/var/lib/stormblock"
"#;
        let cfg: StormBlockConfig = toml::from_str(toml_str).unwrap();
        assert!(cfg.serve.enabled);
        assert!(cfg.serve_config("0.0.0.0:3260", "0.0.0.0:4420").is_ok());
    }

    #[test]
    fn a_serve_section_round_trips() {
        let toml_str = r#"
[management]
data_dir = "/var/lib/stormblock"

[serve]
enabled = true
advertise_addr = "10.0.0.5"
portal_base = 9000
"#;
        let cfg: StormBlockConfig = toml::from_str(toml_str).unwrap();
        let s = cfg.serve_config("0.0.0.0:3260", "0.0.0.0:4420").unwrap();
        assert_eq!(s.advertise_addr, "10.0.0.5");
        assert_eq!(s.portal_base, 9000);
    }

    /// Reaches into `ServeConfig::default()` so the assertions above track it
    /// rather than restating constants that could drift apart from it.
    struct ServeConfigDefaults;
    impl ServeConfigDefaults {
        fn portal_base() -> u16 {
            crate::serve::config::ServeConfig::default().portal_base
        }
    }
}

#[cfg(test)]
mod ublk_default_tests {
    use super::*;

    /// The default that cost a node its VM disks: off, on a machine already
    /// serving 39 ublk devices, reported as a transport conflict.
    #[test]
    fn a_local_attach_is_offered_ublk_by_default() {
        assert!(ManagementConfig::default().ublk_transport);
        // And a config that says otherwise is still obeyed — the flag is the
        // door to forcing every attach through the network.
        let off: StormBlockConfig =
            toml::from_str("[management]\nublk_transport = false\n").unwrap();
        assert!(!off.management.ublk_transport);
        // A config that does not mention it gets the new default rather than
        // serde's `bool` default of false.
        let quiet: StormBlockConfig = toml::from_str("[management]\n").unwrap();
        assert!(quiet.management.ublk_transport);
    }

    /// #213: a drive's DH-HMAC-CHAP secret is read from the entry or its
    /// file, refused for anything that is not nvme-tcp://, and never shown
    /// by `{:?}`.
    #[test]
    fn a_drive_secret_is_read_and_never_shown() {
        let key = crate::target::nvmeof::auth::DhchapKey::generate();
        let secret = key.to_secret();
        let dir = tempfile::TempDir::new().unwrap();
        let file = dir.path().join("leg0.secret");
        std::fs::write(&file, format!("{secret}\n")).unwrap();
        let toml_str = format!(
            r#"
[[drives]]
path = "nvme-tcp://10.0.0.5:4420/nqn.x?nsid=1"
dhchap_secret = "{secret}"

[[drives]]
path = "nvme-tcp://10.0.0.6:4420/nqn.y?nsid=1"
dhchap_secret_file = "{}"

[[drives]]
path = "/dev/sdb"
dhchap_secret = "{secret}"

[[drives]]
path = "nvme-tcp://10.0.0.7:4420/nqn.z?nsid=1"
"#,
            file.display()
        );
        let cfg: StormBlockConfig = toml::from_str(&toml_str).unwrap();
        assert_eq!(cfg.drives[0].dhchap(0).unwrap(), Some(key.clone()));
        assert_eq!(cfg.drives[1].dhchap(1).unwrap(), Some(key.clone()));
        let e = cfg.drives[2].dhchap(2).unwrap_err();
        assert!(e.contains("nvme-tcp://") && !e.contains(&secret), "{e}");
        assert_eq!(cfg.drives[3].dhchap(3).unwrap(), None);
        let mut both = cfg.drives[0].clone();
        both.dhchap_secret_file = Some(file.display().to_string());
        assert!(both.dhchap(0).unwrap_err().contains("both"));
        let mut bad = cfg.drives[0].clone();
        bad.dhchap_secret = Some(Secret("DHHC-1:01:bm90IGEga2V5:".into()));
        let e = bad.dhchap(0).unwrap_err();
        assert!(!e.contains("bm90IGEga2V5"), "{e}");
        let shown = format!("{:?}", cfg.drives);
        assert!(!shown.contains(&secret), "{shown}");
        let serialized = serde_json::to_string(&cfg.drives).unwrap();
        assert!(!serialized.contains(&secret), "{serialized}");
    }

    fn merged(file: &str, iscsi: [Option<&str>; 4], nvme: [Option<&str>; 2]) -> StormBlockConfig {
        let mut cfg: StormBlockConfig = toml::from_str(file).unwrap();
        cfg.merge_cli(&[], None, 64, &[], iscsi[0], iscsi[1], iscsi[2], iscsi[3], nvme[0], nvme[1], 0, None);
        cfg
    }

    /// #164: an unset flag leaves the file's value; a set one wins; neither
    /// gives the default. The file's CHAP used to be read and dropped.
    #[test]
    fn the_file_s_iscsi_and_nvmeof_take_effect_unless_a_flag_says_otherwise() {
        let file = "[iscsi]\nlisten_addr = \"10.0.0.1:3261\"\ntarget_name = \"iqn.2026.lo.storm:t\"\n\
                    chap_user = \"node\"\nchap_secret = \"from-the-file\"\nmax_connections = 2\n\
                    [nvmeof]\nlisten_addr = \"10.0.0.1:4421\"\nnqn = \"nqn.2026.lo.storm:n\"\nallowed_hosts = [\"nqn.h\"]\n";
        let c = merged(file, [None; 4], [None; 2]);
        let i = c.iscsi_effective();
        assert_eq!((i.listen_addr.as_str(), i.target_name.as_str()), ("10.0.0.1:3261", "iqn.2026.lo.storm:t"));
        assert_eq!((i.chap_user.as_deref(), i.chap_secret.as_deref()), (Some("node"), Some("from-the-file")));
        assert_eq!(i.max_connections, 2);
        assert_eq!(c.nvmeof_listen(), "10.0.0.1:4421");
        let n = c.nvmeof.as_ref().unwrap();
        assert_eq!((n.nqn.as_str(), n.allowed_hosts.len()), ("nqn.2026.lo.storm:n", 1));
        c.validate().unwrap();

        let c = merged(file, [Some("0.0.0.0:3262"), None, Some("cli"), Some("from-the-flag")], [Some("0.0.0.0:4422"), None]);
        let i = c.iscsi_effective();
        assert_eq!((i.listen_addr.as_str(), i.target_name.as_str()), ("0.0.0.0:3262", "iqn.2026.lo.storm:t"));
        assert_eq!((i.chap_user.as_deref(), i.chap_secret.as_deref()), (Some("cli"), Some("from-the-flag")));
        assert_eq!(c.nvmeof_listen(), "0.0.0.0:4422");
        assert_eq!(c.nvmeof.as_ref().unwrap().nqn, "nqn.2026.lo.storm:n");

        let c = merged("", [None; 4], [None; 2]);
        let i = c.iscsi_effective();
        assert_eq!((i.listen_addr.as_str(), i.chap_user.as_deref()), ("0.0.0.0:3260", None));
        assert_eq!(c.nvmeof_listen(), "0.0.0.0:4420");
        assert!(c.iscsi.is_some() && c.nvmeof.is_some(), "the daemon has both sections, as before");
    }

    /// #164: half a CHAP pair is refused, not served open.
    #[test]
    fn half_a_chap_pair_is_refused() {
        for file in [
            "[iscsi]\nchap_user = \"node\"\n",
            "[iscsi]\nchap_secret = \"s\"\n",
            "[iscsi]\nchap_user = \"\"\nchap_secret = \"s\"\n",
        ] {
            let c = merged(file, [None; 4], [None; 2]);
            assert!(c.validate().is_err(), "{file}");
        }
        // The flags complete what the file started.
        merged("[iscsi]\nchap_user = \"node\"\n", [None, None, None, Some("s")], [None; 2]).validate().unwrap();
    }

    /// #163: `--data-dir` is `[management] data_dir`, and wins over the file.
    #[test]
    fn the_data_dir_flag_is_the_node_s_data_dir() {
        let mut cfg: StormBlockConfig = toml::from_str("[management]\ndata_dir = \"/from/file\"\n").unwrap();
        cfg.merge_cli(&[], None, 64, &[], None, None, None, None, None, None, 0, Some("/from/flag"));
        assert_eq!(cfg.management.data_dir.as_deref(), Some("/from/flag"));
        let mut cfg: StormBlockConfig = toml::from_str("").unwrap();
        cfg.merge_cli(&[], None, 64, &[], None, None, None, None, None, None, 0, Some("/only/flag"));
        assert_eq!(cfg.management.data_dir.as_deref(), Some("/only/flag"));
        let mut cfg: StormBlockConfig = toml::from_str("[management]\ndata_dir = \"/from/file\"\n").unwrap();
        cfg.merge_cli(&[], None, 64, &[], None, None, None, None, None, None, 0, None);
        assert_eq!(cfg.management.data_dir.as_deref(), Some("/from/file"), "no flag: the file's");
    }
}

#[cfg(test)]
mod registration_tests {
    use super::*;

    /// #170: `[registration] url` is the section; `[stormfs] metadata_url`
    /// (its old spelling) is still read, with a warning, and ignored when
    /// `[registration]` is given.
    #[test]
    fn the_old_stormfs_spelling_is_read_as_registration() {
        let new = "[registration]\nenabled = true\nurl = \"http://stormstorage:8500\"\nadvertise_addr = \"10.0.0.5:9090\"\n";
        let mut c: StormBlockConfig = toml::from_str(new).unwrap();
        assert!(c.adopt_old_registration(new).is_none(), "nothing to say");
        assert_eq!(c.registration.url, "http://stormstorage:8500");
        c.validate().unwrap();

        let old = "[stormfs]\nenabled = true\nmetadata_url = \"http://stormstorage:8500\"\nadvertise_addr = \"10.0.0.5:9090\"\nheartbeat_secs = 45\n";
        let mut c: StormBlockConfig = toml::from_str(old).unwrap();
        assert!(!c.registration.enabled, "not yet");
        let why = c.adopt_old_registration(old).expect("a warning");
        assert!(why.contains("old spelling") && why.contains("Rename it"), "{why}");
        assert!(c.registration.enabled);
        assert_eq!(c.registration.url, "http://stormstorage:8500");
        assert_eq!(c.registration.heartbeat_secs, 45);

        let both = format!("{new}{}", old);
        let mut c: StormBlockConfig = toml::from_str(&both).unwrap();
        let why = c.adopt_old_registration(&both).expect("a warning");
        assert!(why.contains("ignored"), "{why}");
        assert_eq!(c.registration.heartbeat_secs, 30, "[registration] wins");

        // metadata_url still spells url inside [registration] too.
        let mixed: StormBlockConfig = toml::from_str("[registration]\nmetadata_url = \"http://x:1\"\n").unwrap();
        assert_eq!(mixed.registration.url, "http://x:1");

        let bad: StormBlockConfig = toml::from_str("[registration]\nenabled = true\nadvertise_addr = \"a:1\"\n").unwrap();
        let e = bad.validate().unwrap_err().to_string();
        assert!(e.contains("[registration] url"), "{e}");
    }
}

#[cfg(test)]
mod golden_config_tests {
    use super::*;

    /// The config the `stormblock` golden ships (#755: its recipe is
    /// `deploy/build-image.sh`, the heredoc between `<< 'CONF'` and `CONF`).
    fn golden_config() -> &'static str {
        let script = include_str!("../../deploy/build-image.sh");
        let start = script.find("<< 'CONF'\n").expect("deploy/build-image.sh writes the config with << 'CONF'") + "<< 'CONF'\n".len();
        let len = script[start..].find("\nCONF\n").expect("the config heredoc ends with CONF");
        &script[start..start + len + 1]
    }

    /// Every key of every section the golden's config sets is in what the
    /// engine reads back of it: the config has no `deny_unknown_fields`, so a
    /// renamed or misspelt field would otherwise ship and be ignored on every
    /// node.
    fn keys_unread(file: &serde_json::Value, read: &serde_json::Value, at: &str, out: &mut Vec<String>) {
        if let (Some(f), Some(r)) = (file.as_object(), read.as_object()) {
            for (k, v) in f {
                let path = if at.is_empty() { k.clone() } else { format!("{at}.{k}") };
                match r.get(k) {
                    None => out.push(path),
                    Some(rv) => keys_unread(v, rv, &path, out),
                }
            }
        }
    }

    #[test]
    fn the_golden_config_is_one_the_engine_reads() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("stormblock.toml");
        std::fs::write(&path, golden_config()).unwrap();
        let cfg = StormBlockConfig::load(path.to_str().unwrap()).expect("the golden's config loads");
        let file: serde_json::Value = toml::from_str(golden_config()).unwrap();
        let read = serde_json::to_value(&cfg).unwrap();
        let mut unread = Vec::new();
        keys_unread(&file, &read, "", &mut unread);
        assert!(unread.is_empty(), "keys the engine does not read: {unread:?}");
        // What the node relies on, read as the engine reads it.
        let m = &cfg.management;
        assert_eq!(m.listen_addr, "0.0.0.0:9090");
        assert_eq!(m.data_dir.as_deref(), Some("/data"));
        assert_eq!(m.tls_mode.as_deref(), Some("optional"));
        assert_eq!(m.boot_listen.as_deref(), Some("0.0.0.0:9089"));
        assert_eq!(m.tls_admin_subjects, vec!["stormcentral".to_string()]);
        assert_eq!(cfg.kernel.forge_ca.as_deref(), Some("/run/stormblock/forge/apiserver-ca.crt"));
    }
}
