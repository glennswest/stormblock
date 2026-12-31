//! NVMe-oF/TCP target — port 4420, NVMe over TCP transport.
//!
//! Handles ICReq/ICResp handshake, fabric Connect, then admin or I/O commands.

// The wire half is the portable crate's (#474): the laptop's boot server and
// the engine speak it from one copy, so the two cannot drift.
pub use stormblock_nvmeof::{auth, discovery, fabric, pdu, psk};
pub mod access;
pub mod admin;
pub mod io;
pub mod ana;
pub mod nsid;
pub mod sm;
pub mod tls;

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicU16, Ordering};
use std::sync::Arc;

use tokio::io::{AsyncReadExt, AsyncWriteExt, BufReader, BufWriter};
use tokio::net::{TcpListener, TcpStream};

use crate::drive::BlockDevice;
use super::reactor::ReactorPool;

use pdu::*;
use fabric::*;

/// NVMe-oF/TCP target configuration.
/// Where an initiator should dial a target listening on `port`, from the
/// host the node advertises (#116): an IP literal as it is (IPv6 needs no
/// brackets here), a name resolved to its first address, IPv4 first. A
/// discovery record's `traddr` must be an address (Linux's `connect-all`
/// takes nothing else), and a host that does not parse or resolve used to
/// leave the record at the bind address, `0.0.0.0` on a wildcard listener.
/// Resolved once, where a target is made (start, or forge switched on).
pub fn advertise_at(host: &str, port: u16) -> Option<SocketAddr> {
    let host = host.trim().trim_start_matches('[').trim_end_matches(']');
    if host.is_empty() {
        return None;
    }
    if let Ok(ip) = host.parse::<std::net::IpAddr>() {
        return (!ip.is_unspecified()).then(|| SocketAddr::new(ip, port));
    }
    use std::net::ToSocketAddrs;
    match (host, port).to_socket_addrs() {
        Ok(addrs) => {
            let addrs: Vec<SocketAddr> = addrs.filter(|a| !a.ip().is_unspecified()).collect();
            let pick = addrs.iter().find(|a| a.is_ipv4()).or(addrs.first()).copied();
            if let Some(a) = pick {
                tracing::info!("NVMe-oF: advertising {host} as {a}");
            }
            pick
        }
        Err(e) => {
            tracing::warn!("NVMe-oF: the advertised host {host:?} does not resolve ({e}): not advertised");
            None
        }
    }
}

#[derive(Debug, Clone)]
pub struct NvmeofConfig {
    /// Listen address (default: 0.0.0.0:4420).
    pub listen_addr: SocketAddr,
    /// Subsystem NQN.
    pub nqn: String,
    /// Maximum I/O queues per controller.
    pub max_io_queues: u16,
    /// Queue depth (per queue).
    pub queue_depth: u16,
    /// Maximum H2C data payload per PDU (and the C2H PDUs this target
    /// sends): the transfer size, so a command's data moves as one PDU.
    pub maxh2cdata: u32,
    /// The largest transfer one command may carry, advertised as MDTS
    /// (#407). A read or write asking for more is refused.
    pub max_transfer: usize,
    /// Address reported in the discovery log page. `listen_addr` is usually a
    /// wildcard, which a remote initiator cannot connect back to (#26).
    pub advertised_addr: Option<SocketAddr>,
    /// The controller IDs this target hands out, inclusive. A host that
    /// reaches one subsystem through two nodes (multipath, #83) refuses a
    /// second controller with an ID it already has, so nodes serving the
    /// same subsystem need ranges that do not overlap.
    pub cntlid_min: u16,
    pub cntlid_max: u16,
}

/// The largest transfer one command carries unless told otherwise (#407):
/// 8 MiB, so an extent of either class (1 MiB hot, 8 MiB bulk, #156) moves
/// as one command rather than eight or sixty-four of 128 KiB.
pub const DEFAULT_MAX_TRANSFER: usize = 8 << 20;

/// The most a target may be told to take: NLB is 16 bits, so 65536 blocks
/// of 512 bytes is the most a command can name on a 512-byte namespace.
pub const MAX_TRANSFER_CEILING: usize = stormblock_nvmeof::MAX_TRANSFER_CEILING;

/// `STORMBLOCK_NVME_MAX_TRANSFER` (bytes, a power of two from 4096 to
/// 32 MiB), else [`DEFAULT_MAX_TRANSFER`]. For measuring before and after:
/// 131072 is what every target advertised before #407.
pub fn default_max_transfer() -> usize {
    static V: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *V.get_or_init(|| match std::env::var("STORMBLOCK_NVME_MAX_TRANSFER") {
        Ok(v) => match v.parse::<usize>() {
            Ok(n) if n.is_power_of_two() && (4096..=MAX_TRANSFER_CEILING).contains(&n) => n,
            _ => {
                tracing::warn!(
                    "STORMBLOCK_NVME_MAX_TRANSFER={v} is not a power of two from 4096 to {MAX_TRANSFER_CEILING}; using {DEFAULT_MAX_TRANSFER}"
                );
                DEFAULT_MAX_TRANSFER
            }
        },
        Err(_) => DEFAULT_MAX_TRANSFER,
    })
}

/// MDTS for a transfer size: log2 of it in 4 KiB pages (CAP.MPSMIN = 0).
pub use stormblock_nvmeof::identify::mdts_for;

/// The controller-ID range a target gets unless its config says otherwise:
/// `[management] nvme_cntlid_range` for the whole node (#83). Packed
/// `min << 16 | max`.
static DEFAULT_CNTLID: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new((1 << 16) | 0xFFEF);

/// Set the controller IDs every target made after this hands out.
pub fn set_default_cntlid_range(min: u16, max: u16) {
    DEFAULT_CNTLID.store(((min as u32) << 16) | max as u32, Ordering::SeqCst);
}

impl Default for NvmeofConfig {
    fn default() -> Self {
        let range = DEFAULT_CNTLID.load(Ordering::SeqCst);
        NvmeofConfig {
            listen_addr: "0.0.0.0:4420".parse().unwrap(),
            nqn: "nqn.2024.io.stormblock:default".into(),
            max_io_queues: 64,
            queue_depth: 128,
            maxh2cdata: default_max_transfer() as u32,
            max_transfer: default_max_transfer(),
            advertised_addr: None,
            cntlid_min: (range >> 16) as u16,
            cntlid_max: (range & 0xFFFF) as u16,
        }
    }
}

/// Log page identifier for the Changed Namespace List (NVMe 1.4 §5.14.1.4).
pub const LID_CHANGED_NS_LIST: u8 = 0x04;

/// Completion DW0 for a Namespace Attribute Changed notice: async event type
/// 0x2 (Notice) in bits 2:0, event info 0x00 (Namespace Attribute Changed) in
/// bits 15:8, and the associated log page in bits 23:16.
const AEN_NS_ATTR_CHANGED: u32 = 0x2 | ((LID_CHANGED_NS_LIST as u32) << 16);

/// Complete a held Asynchronous Event Request with a Namespace Attribute
/// Changed notice, pointing the host at the Changed Namespace List log page.
async fn write_ns_changed_aen<W: AsyncWriteExt + Unpin>(
    writer: &mut W,
    cid: u16,
    hdgst: bool,
) -> std::io::Result<()> {
    write_aen(writer, cid, AEN_NS_ATTR_CHANGED, hdgst).await
}

/// Complete a held Asynchronous Event Request with `dw0`.
async fn write_aen<W: AsyncWriteExt + Unpin>(
    writer: &mut W,
    cid: u16,
    dw0: u32,
    hdgst: bool,
) -> std::io::Result<()> {
    let mut cqe = NvmeCqe::success(cid, 0, 0);
    cqe.set_dw0(dw0);
    pdu::write_capsule_resp(writer, &cqe, hdgst).await
}

/// Who may connect to a subsystem.
///
/// `Any` is how the target has always behaved and what a test harness or a
/// single-purpose engine wants; a serving node names its hosts (#210). A
/// named host may carry a DH-HMAC-CHAP key, and then it has to prove it
/// holds it before any command but authentication runs on its queue.
#[derive(Debug, Clone)]
pub enum HostAccess {
    Any,
    Hosts(HashMap<String, Option<auth::DhchapKey>>),
}

impl HostAccess {
    /// Nobody: a subsystem that exists and admits no host.
    pub fn none() -> Self {
        HostAccess::Hosts(HashMap::new())
    }

    /// `Some(key)` when `hostnqn` may connect (`key` = its secret, if any).
    fn admits(&self, hostnqn: &str) -> Option<Option<auth::DhchapKey>> {
        match self {
            HostAccess::Any => Some(None),
            HostAccess::Hosts(h) => h.get(hostnqn).cloned(),
        }
    }

    pub fn is_any(&self) -> bool {
        matches!(self, HostAccess::Any)
    }

    /// Every host either admits (#818: exports of one volume share its
    /// subsystem). A host in both keeps the key the first gives it, or the
    /// second's when the first has none.
    pub fn union(self, other: &HostAccess) -> HostAccess {
        match (self, other) {
            (HostAccess::Any, _) | (_, HostAccess::Any) => HostAccess::Any,
            (HostAccess::Hosts(mut a), HostAccess::Hosts(b)) => {
                for (h, k) in b {
                    let e = a.entry(h.clone()).or_insert(None);
                    if e.is_none() {
                        *e = k.clone();
                    }
                }
                HostAccess::Hosts(a)
            }
        }
    }
}

/// One namespace of a subsystem.
#[derive(Clone)]
struct Namespace {
    device: Arc<dyn BlockDevice>,
    /// Served write-protected: identify says so (NSATTR) and writes are
    /// refused at the protocol, whatever the device would do with them.
    read_only: bool,
    ctl: Arc<NsCtl>,
}

impl Namespace {
    fn new(device: Arc<dyn BlockDevice>, read_only: bool) -> Self {
        Namespace { device, read_only, ctl: Arc::new(NsCtl::default()) }
    }
}

/// What makes a namespace's removal final (#83).
///
/// A command resolves its namespace once, then may wait for R2T data
/// before it touches the device. Taking the namespace out of the map stops
/// the next command; this stops the ones already holding it. Every device
/// operation is bracketed by `inflight` and checks `revoked` inside the
/// bracket; a removal sets `revoked` and then waits for `inflight` to reach
/// zero. Both sides use SeqCst, so one of them always sees the other: either
/// the command sees `revoked` and refuses, or the removal sees it in flight
/// and waits for it. Once a removal returns, nothing from that namespace
/// can still land — which is what a fence answering means.
#[derive(Default)]
struct NsCtl {
    revoked: std::sync::atomic::AtomicBool,
    inflight: std::sync::atomic::AtomicUsize,
}

/// How long a removal waits for commands in flight on the namespace.
const DRAIN_WAIT: std::time::Duration = std::time::Duration::from_secs(30);

impl NsCtl {
    /// Enter a device operation; false when the namespace has been removed.
    fn enter(&self) -> bool {
        self.inflight.fetch_add(1, Ordering::SeqCst);
        if self.revoked.load(Ordering::SeqCst) {
            self.inflight.fetch_sub(1, Ordering::SeqCst);
            return false;
        }
        true
    }

    fn leave(&self) {
        self.inflight.fetch_sub(1, Ordering::SeqCst);
    }

    /// Refuse every later operation and wait for the ones in flight. True
    /// when they all finished within [`DRAIN_WAIT`].
    async fn revoke(&self) -> bool {
        self.revoked.store(true, Ordering::SeqCst);
        let deadline = std::time::Instant::now() + DRAIN_WAIT;
        while self.inflight.load(Ordering::SeqCst) > 0 {
            if std::time::Instant::now() >= deadline {
                return false;
            }
            tokio::time::sleep(std::time::Duration::from_millis(2)).await;
        }
        true
    }
}

/// An NVM subsystem: an NQN, its namespaces and who may reach them.
///
/// Several share one listener. A host connects to the one its Connect names
/// and sees only that one's namespaces — which is how a host is shown only
/// what was attached to it rather than every volume the node serves (#210).
pub struct Subsystem {
    nqn: String,
    /// Behind a `RwLock` so namespaces can be added and removed while the
    /// target is serving — the CoW registry model creates exports long after
    /// boot.
    namespaces: tokio::sync::RwLock<HashMap<u32, Namespace>>,
    access: std::sync::RwLock<HostAccess>,
    /// Namespace IDs whose attributes changed, broadcast to admin connections.
    ///
    /// This is what makes hot-add cheap: a host connects once and every
    /// subsequent attach is an async event plus a rescan, with no Connect and
    /// no new TCP session per container.
    ns_changed: tokio::sync::broadcast::Sender<u32>,
    /// False once draining (#188): a Connect to it is refused, so a live
    /// count of 0 means finished, not not-yet-started — the drain a target of
    /// its own on a port of its own used to give, for one subsystem among many
    /// on a shared listener.
    accepting: std::sync::atomic::AtomicBool,
    /// Connections bound to it by their Connect, admin and I/O queues alike.
    live: std::sync::atomic::AtomicUsize,
    /// A machine's firmware boots from it (#822): firmware holds no secret,
    /// so its host goes by its NQN here, and only here.
    boot: std::sync::atomic::AtomicBool,
}

impl Subsystem {
    /// Refuse new Connects; the ones in hand go on (#188). Idempotent.
    pub fn stop_accepting(&self) {
        self.accepting.store(false, std::sync::atomic::Ordering::SeqCst);
    }

    /// Take Connects again (#818): a new export of the volume whose earlier
    /// export was draining this subsystem serves it from now.
    pub fn resume_accepting(&self) {
        self.accepting.store(true, std::sync::atomic::Ordering::SeqCst);
    }

    pub fn is_accepting(&self) -> bool {
        self.accepting.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// How many connections are bound to it right now (#188).
    pub fn live_connections(&self) -> usize {
        self.live.load(std::sync::atomic::Ordering::SeqCst)
    }

    fn new(nqn: String, access: HostAccess) -> Self {
        // Depth only bounds how far an admin connection may fall behind before
        // it is told to rescan wholesale, so a modest buffer is fine.
        let (ns_changed, _) = tokio::sync::broadcast::channel(256);
        Subsystem {
            nqn,
            namespaces: tokio::sync::RwLock::new(HashMap::new()),
            access: std::sync::RwLock::new(access),
            ns_changed,
            accepting: std::sync::atomic::AtomicBool::new(true),
            live: std::sync::atomic::AtomicUsize::new(0),
            boot: std::sync::atomic::AtomicBool::new(false),
        }
    }

    /// Whether firmware boots from it (#822).
    pub fn is_boot(&self) -> bool {
        self.boot.load(Ordering::SeqCst)
    }

    pub fn set_boot(&self, boot: bool) {
        self.boot.store(boot, Ordering::SeqCst);
    }

    pub fn nqn(&self) -> &str {
        &self.nqn
    }

    pub fn access(&self) -> HostAccess {
        self.access.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// Replace who may connect. Connections already made are not cut: the
    /// list is checked at Connect, as an initiator's controller is.
    pub fn set_access(&self, access: HostAccess) {
        *self.access.write().unwrap_or_else(|e| e.into_inner()) = access;
    }

    /// Whether `hostnqn` may connect (used for the discovery log page too).
    pub fn admits(&self, hostnqn: &str) -> bool {
        self.access.read().unwrap_or_else(|e| e.into_inner()).admits(hostnqn).is_some()
    }

    /// Put `device` at `nsid`. Refused (false) when the NSID holds another
    /// device, or when this device is already served here under another
    /// NSID: the NGUID is the volume's id, and two namespaces with one NGUID
    /// is what the kernel reports as "duplicate IDs in subsystem" (#210).
    pub async fn add_namespace_at(&self, nsid: u32, device: Arc<dyn BlockDevice>, read_only: bool) -> bool {
        {
            let mut ns = self.namespaces.write().await;
            let uuid = device.id().uuid;
            if let Some(cur) = ns.get(&nsid) {
                if cur.device.id().uuid != uuid {
                    return false;
                }
            } else if ns.values().any(|n| n.device.id().uuid == uuid) {
                return false;
            }
            if ns.get(&nsid).is_none() {
                ns.insert(nsid, Namespace::new(device, read_only));
            } else if let Some(cur) = ns.get_mut(&nsid) {
                cur.read_only = read_only;
            }
        }
        // Given at an ID (a restore, a fixed NSID): the next one goes above
        // it (#96).
        nsid::raise(&self.nqn, nsid);
        self.notify_ns_changed(nsid);
        true
    }

    /// Add a namespace at the lowest unused ID and answer the ID — chosen and
    /// taken under one lock. Choosing and then adding let two attaches at
    /// once pick the same ID; the second insert replaced the first, and both
    /// volumes' attach URIs named one namespace: each read the other's
    /// writes (found by the long test suite, #139).
    ///
    /// A device already served here answers with the NSID it has: one volume
    /// is never two namespaces of one subsystem.
    pub async fn add_namespace_next(&self, device: Arc<dyn BlockDevice>, read_only: bool) -> u32 {
        let nsid = {
            let mut ns = self.namespaces.write().await;
            let uuid = device.id().uuid;
            if let Some((&n, _)) = ns.iter().find(|(_, v)| v.device.id().uuid == uuid) {
                return n;
            }
            // Above every NSID this subsystem has handed out, never a freed
            // one (#96): an address someone still holds must not reach
            // another volume.
            let nsid = nsid::next(&self.nqn, ns.keys().copied());
            ns.insert(nsid, Namespace::new(device, read_only));
            nsid::raise(&self.nqn, nsid);
            nsid
        };
        self.notify_ns_changed(nsid);
        nsid
    }

    /// Remove a namespace. Returns true if it existed.
    ///
    /// Returns once no command can still reach the device through it:
    /// commands that resolved it before it went (a write waiting for its R2T
    /// data) are refused, and the ones already at the device are waited for
    /// (#83).
    pub async fn remove_namespace(&self, nsid: u32) -> bool {
        let gone = self.namespaces.write().await.remove(&nsid);
        let Some(ns) = gone else { return false };
        self.notify_ns_changed(nsid);
        if !ns.ctl.revoke().await {
            tracing::warn!(
                "{}: namespace {nsid} removed, but commands on it were still at the device after {}s",
                self.nqn,
                DRAIN_WAIT.as_secs()
            );
        }
        true
    }

    /// Whether this subsystem serves the volume whose device UUID this is.
    pub async fn serves(&self, device_uuid: uuid::Uuid) -> bool {
        self.nsid_of(device_uuid).await.is_some()
    }

    /// Every namespace with its ANA state on this node (#83).
    async fn ana_states(&self) -> Vec<(u32, ana::AnaState)> {
        self.namespaces
            .read()
            .await
            .iter()
            .map(|(n, v)| (*n, ana::state_of(v.device.id().uuid)))
            .collect()
    }

    /// The NSID `device_uuid` is served at here, if it is.
    pub async fn nsid_of(&self, device_uuid: uuid::Uuid) -> Option<u32> {
        self.namespaces
            .read()
            .await
            .iter()
            .find(|(_, v)| v.device.id().uuid == device_uuid)
            .map(|(n, _)| *n)
    }

    /// Announce a namespace attribute change to connected hosts.
    ///
    /// Fails only when nobody is listening, which is the common single-node
    /// case — not an error.
    fn notify_ns_changed(&self, nsid: u32) {
        let _ = self.ns_changed.send(nsid);
    }

    /// Lowest unused namespace ID. NSID 0 is reserved by the spec.
    pub async fn next_free_nsid(&self) -> u32 {
        let ns = self.namespaces.read().await;
        nsid::next(&self.nqn, ns.keys().copied())
    }

    /// The highest NSID this subsystem has handed out (#96).
    pub fn nsid_high_water(&self) -> u32 {
        nsid::high(&self.nqn)
    }

    /// Active namespace IDs, sorted.
    pub async fn list_namespaces(&self) -> Vec<u32> {
        let mut ids: Vec<u32> = self.namespaces.read().await.keys().copied().collect();
        ids.sort_unstable();
        ids
    }

    pub async fn namespace_count(&self) -> usize {
        self.namespaces.read().await.len()
    }

    /// Resolve a namespace, cloning the `Arc` so the lock is never held
    /// across I/O.
    async fn namespace(&self, nsid: u32) -> Option<Namespace> {
        self.namespaces.read().await.get(&nsid).cloned()
    }
}

/// What a connection learned at Connect.
/// A connection counted against the subsystem it bound to (#188), until it
/// ends.
struct BoundTo(Arc<Subsystem>);

impl BoundTo {
    fn new(sub: Arc<Subsystem>) -> Self {
        sub.live.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        BoundTo(sub)
    }
}

impl Drop for BoundTo {
    fn drop(&mut self) {
        self.0.live.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
    }
}

struct Session {
    /// `None` on a discovery connection.
    sub: Option<Arc<Subsystem>>,
    /// The count this connection holds on `sub` (#188).
    #[allow(dead_code)]
    bound: Option<BoundTo>,
    /// This connection in the list of who is attached (#292).
    #[allow(dead_code)]
    remote: Option<crate::target::remote::Registered>,
    hostnqn: String,
    /// The host's NQN is more than its word: a TLS key opened the connection,
    /// or `auth` stands between it and every command (#822).
    proved: bool,
    /// The queue's DH-HMAC-CHAP exchange, when its host has a key. Until it
    /// has authenticated, nothing but Authentication Send/Receive runs.
    auth: Option<auth::ControllerAuth>,
    /// What the queue did, for the line a closed connection leaves (#276).
    commands: u64,
    last: Option<LastCommand>,
}

/// The last command a queue received, and when.
#[derive(Clone, Copy)]
struct LastCommand {
    opcode: u8,
    cid: u16,
    at: std::time::Instant,
}

impl Session {
    fn note(&mut self, opcode: u8, cid: u16) {
        self.commands += 1;
        self.last = Some(LastCommand { opcode, cid, at: std::time::Instant::now() });
    }
}

/// Why a connection ended, for its log line and `stormblock_nvmeof_
/// connections_closed_total{reason}` (#276).
fn close_reason(r: &std::io::Result<()>) -> &'static str {
    use std::io::ErrorKind::*;
    match r {
        Ok(()) => "closed",
        Err(e) => match e.kind() {
            UnexpectedEof => "host_closed",
            ConnectionReset | ConnectionAborted | BrokenPipe => "reset",
            TimedOut => "timeout",
            InvalidData | InvalidInput => "protocol_error",
            PermissionDenied => "refused",
            _ => "io_error",
        },
    }
}

/// Transient Transport Error (#392): a command whose data failed its
/// negotiated data digest is not run; the host may send it again.
const SC_TRANSIENT_TRANSPORT: u8 = 0x22;

/// A fatal transport error is answered with a C2HTermReq before the
/// connection closes (#392); anything else just closes it.
async fn terminate<W: AsyncWriteExt + Unpin>(writer: &mut W, e: &std::io::Error) {
    if let Some(f) = pdu::fatal_of(e) {
        let _ = pdu::write_c2h_term_req(writer, f).await;
    }
}

/// The name of an opcode, for a log line.
fn opcode_name(admin: bool, opcode: u8) -> String {
    let name = if opcode == NVME_FABRIC_OPC {
        "fabrics"
    } else if admin {
        match opcode {
            0x02 => "get_log_page",
            0x06 => "identify",
            0x09 => "set_features",
            0x0A => "get_features",
            0x0C => "async_event_request",
            0x18 => "keep_alive",
            _ => "",
        }
    } else {
        match opcode {
            io::IO_FLUSH => "flush",
            io::IO_WRITE => "write",
            io::IO_READ => "read",
            io::IO_WRITE_ZEROES => "write_zeroes",
            io::IO_DATASET_MGMT => "dataset_management",
            _ => "",
        }
    };
    if name.is_empty() { format!("opcode 0x{opcode:02x}") } else { name.to_string() }
}

impl Session {
    fn locked(&self) -> bool {
        self.auth.as_ref().is_some_and(|a| !a.authenticated())
    }
}

/// A refused Connect (#818): SCT 1, DNR, `sc`, and DW0 naming the Connect
/// data field at fault (IATTR/IPO), so the host's log names it: an unknown or
/// withdrawn subsystem is Connect Invalid Parameters at SUBNQN (0x182), never
/// Connect Incompatible Format (0x180).
fn refuse_connect(cid: u16, sc: u8, at: u16) -> NvmeCqe {
    let mut cqe = NvmeCqe::error_dnr(cid, 0, 0, 1, sc);
    cqe.set_dw0(invalid_connect_data(at));
    cqe
}
/// Command status: authentication required first (SCT 1, SC 0x91).
const SC_AUTH_REQUIRED: u8 = 0x91;
/// Connect response DW0: authentication required (ATR), as Linux reads it.
pub const CONNECT_AUTHREQ_ATR: u32 = 1 << 17;

/// NVMe-oF/TCP target server.
pub struct NvmeofTarget {
    config: NvmeofConfig,
    /// The subsystem `config.nqn` names — what every caller had before there
    /// were several.
    default: Arc<Subsystem>,
    /// Every other subsystem on this listener, by NQN (#210).
    others: std::sync::RwLock<HashMap<String, Arc<Subsystem>>>,
    next_cntlid: AtomicU16,
    /// Connections currently being served.
    ///
    /// The target is the only thing that knows this. Everything else has to
    /// infer it — the reconciler was reading /proc/net/tcp and counting
    /// sockets on the portal's port, which is a *sample* of a fact this
    /// process owns exactly, and a sample taken while an initiator is
    /// connecting does not contain it.
    live: std::sync::atomic::AtomicUsize,
    /// Whether new connections are still being accepted.
    ///
    /// Cleared to drain: established connections keep running and the listener
    /// stops. That is what makes a count of zero *final* rather than a guess —
    /// once nothing new can attach, the count can only fall.
    accepting: std::sync::atomic::AtomicBool,
    /// Wakes the accept loop when `accepting` is cleared, so a drain does not
    /// wait for one last connection to arrive before noticing.
    stop_accept: tokio::sync::Notify,
    /// Every address it listens on (#90): `config.listen_addr` first, then
    /// the other storage addresses when it was told a wildcard (or one of
    /// them) on a node with several storage interfaces.
    listen_addrs: Vec<SocketAddr>,
    /// What each host proves itself with, shared with this node's other
    /// listener (#822).
    creds: std::sync::RwLock<Arc<access::Credentials>>,
}

/// What a connection is before its Connect: whose TLS key opened it.
struct Channel {
    /// The host and subsystem the PSK's identity names; `None` in the clear.
    psk: Option<(String, String)>,
}

impl NvmeofTarget {
    /// A target whose subsystem admits any host — a test harness, or an
    /// engine whose caller sets [`Subsystem::set_access`] before serving.
    pub fn new(mut config: NvmeofConfig) -> Self {
        // On a node with a storage network, a wildcard bind is that
        // network's addresses (#85, #90): the data path never listens on the
        // LAN, and listens on every storage NIC.
        let listen_addrs = crate::netif::data_binds(config.listen_addr);
        config.listen_addr = listen_addrs[0];
        if config.advertised_addr.is_none() && config.listen_addr.ip().is_unspecified() {
            // Every node's config is the same file, and its address is known
            // only at boot (#417): advertise the one its default route uses.
            // A configured advertised_addr (forge sets one) always wins.
            match crate::netif::route_source(config.listen_addr) {
                Some(ip) => {
                    let at = SocketAddr::new(ip, config.listen_addr.port());
                    tracing::info!(
                        "NVMe-oF {}: listening on {}: advertising {at}, the address of the default route \
                         (set [management] advertised_addr to choose another)",
                        config.nqn,
                        config.listen_addr
                    );
                    config.advertised_addr = Some(at);
                }
                None => tracing::warn!(
                    "NVMe-oF {}: listening on {} with no advertised address and no default route: its \
                     discovery log page says {} (#116), which no initiator can dial. Set [management] \
                     advertised_addr",
                    config.nqn,
                    config.listen_addr,
                    config.listen_addr
                ),
            }
        }
        let default = Arc::new(Subsystem::new(config.nqn.clone(), HostAccess::Any));
        let first_cntlid = config.cntlid_min.max(1);
        NvmeofTarget {
            config,
            default,
            others: std::sync::RwLock::new(HashMap::new()),
            next_cntlid: AtomicU16::new(first_cntlid),
            live: std::sync::atomic::AtomicUsize::new(0),
            accepting: std::sync::atomic::AtomicBool::new(true),
            stop_accept: tokio::sync::Notify::new(),
            listen_addrs,
            creds: std::sync::RwLock::new(Arc::new(access::Credentials::default())),
        }
    }

    /// Ask of hosts what `creds` says (#822): set before it serves.
    pub fn set_credentials(&self, creds: Arc<access::Credentials>) {
        *self.creds.write().unwrap_or_else(|e| e.into_inner()) = creds;
    }

    pub fn credentials(&self) -> Arc<access::Credentials> {
        self.creds.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// Every address this target listens on (#90), the first being
    /// [`listen_addr`](Self::listen_addr).
    pub fn listen_addrs(&self) -> &[SocketAddr] {
        &self.listen_addrs
    }

    /// The addresses a remote initiator is told (#90): every listen address
    /// when there are several (each is a storage NIC's), else the one
    /// [`advertised`](Self::advertised).
    pub fn advertised_all(&self) -> Vec<SocketAddr> {
        if self.listen_addrs.len() > 1 {
            self.listen_addrs.clone()
        } else {
            vec![self.advertised()]
        }
    }

    /// Bind the listeners after the first (#90) and serve them: the caller
    /// binds and serves `listen_addr` itself, as before.
    pub async fn serve_other_listeners(self: &Arc<Self>, reactor: Arc<ReactorPool>) -> std::io::Result<()> {
        for addr in self.listen_addrs.iter().skip(1).copied() {
            let listener = crate::netif::bind_data_listener(addr).await?;
            tracing::info!("NVMe-oF/TCP target also listening on {addr} ({})", self.config.nqn);
            let me = self.clone();
            let reactor = reactor.clone();
            tokio::spawn(async move {
                if let Err(e) = me.run_with_listener(listener, &reactor).await {
                    tracing::error!("NVMe-oF listener {addr} stopped: {e}");
                }
            });
        }
        Ok(())
    }

    /// The subsystem the configuration names.
    pub fn default_subsystem(&self) -> Arc<Subsystem> {
        self.default.clone()
    }

    /// The subsystem `nqn` names, if this target has it.
    pub fn subsystem(&self, nqn: &str) -> Option<Arc<Subsystem>> {
        if nqn == self.default.nqn {
            return Some(self.default.clone());
        }
        self.others.read().unwrap_or_else(|e| e.into_inner()).get(nqn).cloned()
    }

    /// The subsystem `nqn` names, made if missing, with `access` applied.
    pub fn ensure_subsystem(&self, nqn: &str, access: HostAccess) -> Arc<Subsystem> {
        if let Some(s) = self.subsystem(nqn) {
            s.set_access(access);
            return s;
        }
        let mut others = self.others.write().unwrap_or_else(|e| e.into_inner());
        others
            .entry(nqn.to_string())
            .or_insert_with(|| Arc::new(Subsystem::new(nqn.to_string(), access)))
            .clone()
    }

    /// Take a subsystem off the listener. Its hosts' connections keep what
    /// they hold until they reconnect, and then find nothing. The default
    /// subsystem cannot be removed.
    pub fn remove_subsystem(&self, nqn: &str) -> bool {
        self.others.write().unwrap_or_else(|e| e.into_inner()).remove(nqn).is_some()
    }

    /// Every subsystem, the default first.
    pub fn subsystems(&self) -> Vec<Arc<Subsystem>> {
        let mut v = vec![self.default.clone()];
        let mut rest: Vec<_> = self.others.read().unwrap_or_else(|e| e.into_inner()).values().cloned().collect();
        rest.sort_by(|a, b| a.nqn.cmp(&b.nqn));
        v.extend(rest);
        v
    }

    /// The next controller ID, within `cntlid_min..=cntlid_max` (#83).
    fn alloc_cntlid(&self) -> u16 {
        let lo = self.config.cntlid_min.max(1);
        let hi = self.config.cntlid_max.clamp(lo, 0xFFEF);
        let span = (hi - lo) as u32 + 1;
        let n = self.next_cntlid.fetch_add(1, Ordering::Relaxed);
        lo + ((n.wrapping_sub(lo) as u32) % span) as u16
    }

    /// The address the target listens on.
    pub fn listen_addr(&self) -> SocketAddr {
        self.config.listen_addr
    }

    /// The address a remote initiator is told to connect to.
    pub fn advertised(&self) -> SocketAddr {
        self.config.advertised_addr.unwrap_or(self.config.listen_addr)
    }

    /// Add a namespace mapping at startup (before the target is shared).
    pub fn add_namespace(&mut self, nsid: u32, device: Arc<dyn BlockDevice>) {
        if let Some(d) = Arc::get_mut(&mut self.default) {
            d.namespaces.get_mut().insert(nsid, Namespace::new(device, false));
        }
    }

    /// Add a namespace to the default subsystem at runtime — no `&mut self`,
    /// so this works on a target already shared behind an `Arc` and serving
    /// traffic. Connected hosts are notified, so the namespace shows up
    /// without a reconnect. False when the NSID holds another device, or the
    /// device is already served under another NSID.
    pub async fn add_namespace_dynamic(&self, nsid: u32, device: Arc<dyn BlockDevice>) -> bool {
        self.default.add_namespace_at(nsid, device, false).await
    }

    /// Remove a namespace of the default subsystem. True if it existed.
    pub async fn remove_namespace(&self, nsid: u32) -> bool {
        self.default.remove_namespace(nsid).await
    }

    /// See [`Subsystem::add_namespace_next`]; the default subsystem.
    pub async fn add_namespace_next(&self, device: Arc<dyn BlockDevice>) -> u32 {
        self.default.add_namespace_next(device, false).await
    }

    /// Lowest unused namespace ID of the default subsystem. Only a hint when
    /// anything else may be adding: use [`add_namespace_next`].
    pub async fn next_free_nsid(&self) -> u32 {
        self.default.next_free_nsid().await
    }

    /// Active namespace IDs of the default subsystem, sorted.
    pub async fn list_namespaces(&self) -> Vec<u32> {
        self.default.list_namespaces().await
    }

    /// Number of namespaces of the default subsystem.
    pub async fn namespace_count(&self) -> usize {
        self.default.namespace_count().await
    }

    #[cfg(test)]
    async fn namespace(&self, nsid: u32) -> Option<Arc<dyn BlockDevice>> {
        self.default.namespace(nsid).await.map(|n| n.device)
    }

    /// Start accepting connections.
    pub async fn run(self: Arc<Self>, reactor: &ReactorPool) -> std::io::Result<()> {
        let mut listeners = Vec::new();
        for addr in &self.listen_addrs {
            listeners.push(crate::netif::bind_data_listener(*addr).await?);
            tracing::info!("NVMe-oF/TCP target listening on {addr} ({})", self.config.nqn);
        }
        // Every storage NIC's listener at once (#90); the first to fail ends it.
        futures::future::try_join_all(listeners.into_iter().map(|l| self.clone().run_with_listener(l, reactor)))
            .await
            .map(|_| ())
    }

    /// Accept connections on a pre-bound listener. Useful for tests with ephemeral ports.
    pub async fn run_with_listener(self: Arc<Self>, listener: TcpListener, reactor: &ReactorPool) -> std::io::Result<()> {
        loop {
            // Registered before the flag is read, so a `stop_accepting` that
            // lands between them (or before this task first ran, #333) is
            // never a lost wake-up: `notify_waiters` only reaches waiters
            // already enabled, and a missed one kept the port bound forever.
            let stop = self.stop_accept.notified();
            tokio::pin!(stop);
            stop.as_mut().enable();
            if !self.is_accepting() {
                return Ok(());
            }
            let (stream, peer) = tokio::select! {
                r = listener.accept() => r?,
                // Draining: stop taking new connections and drop the listener,
                // leaving everything already established to finish. From here
                // the live count can only fall, which is what lets a drain end
                // on a fact rather than on a timer.
                _ = &mut stop => {
                    tracing::debug!("NVMe-oF {} stopped accepting", self.config.nqn);
                    return Ok(());
                }
            };
            if !self.is_accepting() {
                return Ok(());
            }
            stream.set_nodelay(true)?;
            let target = self.clone();
            // Counted before the connection is handed off, so a drain that
            // samples immediately after an accept still sees it.
            target.live.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            // Dispatch onto the reactor pool rather than the ambient runtime.
            // The pool was previously accepted and ignored, which is what made
            // --reactor-cores a no-op.
            reactor.dispatch(async move {
                tracing::debug!("NVMe-oF connection from {peer}");
                let r = target.handle_connection(stream, peer).await;
                target.live.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
                if let Err(e) = r {
                    tracing::debug!("NVMe-oF connection {peer} closed: {e}");
                }
            });
        }
    }

    /// How many connections this target is serving right now.
    ///
    /// Authoritative: this is the count the target keeps as it accepts and
    /// finishes connections, not an inference from somewhere else.
    pub fn live_connections(&self) -> usize {
        self.live.load(std::sync::atomic::Ordering::SeqCst)
    }

    pub fn is_accepting(&self) -> bool {
        self.accepting.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Begin draining: refuse new connections, keep serving the ones in hand.
    ///
    /// Idempotent, and the only thing that makes `live_connections() == 0`
    /// mean "finished" instead of "not started yet".
    pub fn stop_accepting(&self) {
        self.accepting.store(false, std::sync::atomic::Ordering::SeqCst);
        self.stop_accept.notify_waiters();
    }

    async fn handle_connection(&self, stream: TcpStream, peer: SocketAddr) -> std::io::Result<()> {
        let opened = std::time::Instant::now();
        let (channel, reader, writer) = match self.open_channel(stream).await {
            Ok(x) => x,
            Err(e) => {
                metrics::counter!("stormblock_nvmeof_connections_closed_total", "reason" => "tls").increment(1);
                tracing::warn!("NVMe-oF connection from {peer} refused: {e}");
                return Err(e);
            }
        };
        let mut reader = BufReader::new(reader);
        let mut writer = BufWriter::new(writer);

        // Step 1: ICReq/ICResp handshake
        let (hdgst, ddgst) = match self.handle_ic_handshake(&mut reader, &mut writer).await {
            Ok(d) => d,
            Err(e) => {
                metrics::counter!("stormblock_nvmeof_connections_closed_total", "reason" => "handshake").increment(1);
                tracing::info!("NVMe-oF connection from {peer} ended in its handshake: {e}");
                terminate(&mut writer, &e).await;
                return Err(e);
            }
        };

        // Step 2: Fabric Connect → which subsystem, which queue, and whether
        // this host is let in at all.
        let dg = Digests { header: hdgst, data: ddgst };
        let (cntlid, qid, mut session) =
            match self.handle_fabric_connect(&mut reader, &mut writer, dg, peer, &channel).await {
                Ok(c) => c,
                Err(e) => {
                    metrics::counter!("stormblock_nvmeof_connections_closed_total", "reason" => "connect").increment(1);
                    tracing::info!("NVMe-oF connection from {peer} ended at Connect: {e}");
                    terminate(&mut writer, &e).await;
                    return Err(e);
                }
            };
        metrics::counter!(
            "stormblock_nvmeof_connections_opened_total",
            "queue" => if qid == 0 { "admin" } else { "io" }
        )
        .increment(1);
        tracing::info!(
            "NVMe-oF controller {cntlid} connected from {peer} ({}), QID={qid}{}{}{}",
            session.hostnqn,
            if session.sub.is_none() { " (discovery)" } else { "" },
            if channel.psk.is_some() { ", TLS" } else { "" },
            if session.auth.is_some() { ", authenticating" } else { "" },
        );

        // Step 3: Command loop. The admin queue gets its own loop because it
        // must be able to complete a held Asynchronous Event Request the
        // moment a namespace changes, not just when the next command arrives.
        let mut props = ControllerProperties::new();
        let result = if qid == 0 {
            self.admin_loop(reader, &mut writer, cntlid, &mut session, &mut props, hdgst, ddgst).await
        } else {
            self.command_loop(&mut reader, &mut writer, qid, cntlid, &mut session, &mut props, hdgst, ddgst).await
        };

        if let Err(e) = &result {
            terminate(&mut writer, e).await;
        }

        // Every connection that ends says so, and why (#276): a build box's
        // "Link has been severed" had nothing on this side to compare with.
        let reason = close_reason(&result);
        metrics::counter!("stormblock_nvmeof_connections_closed_total", "reason" => reason).increment(1);
        let last = match session.last {
            Some(l) => format!(
                "{} (cid {}) {:.1}s before",
                opcode_name(qid == 0, l.opcode),
                l.cid,
                l.at.elapsed().as_secs_f64()
            ),
            None => "none".to_string(),
        };
        let line = format!(
            "NVMe-oF controller {cntlid} QID={qid} from {peer} ({}) closed: {reason}{} — up {:.1}s, {} command(s), last {last}",
            session.hostnqn,
            match &result {
                Err(e) => format!(" ({e})"),
                Ok(()) => String::new(),
            },
            opened.elapsed().as_secs_f64(),
            session.commands,
        );
        if reason == "host_closed" || reason == "closed" {
            tracing::info!("{line}");
        } else {
            tracing::warn!("{line}");
        }
        result
    }

    /// The connection as its host opened it (#822): TLS when it starts with
    /// a TLS record, in the clear when it starts with a PDU, on one port.
    /// Nothing at all under a crypto profile this transport cannot meet.
    async fn open_channel(&self, stream: TcpStream) -> std::io::Result<(Channel, tls::Reader, tls::Writer)> {
        if let Some(why) = self.credentials().rules().profile.refuses_nvme() {
            return Err(std::io::Error::new(std::io::ErrorKind::PermissionDenied, why));
        }
        let mut first = [0u8; 1];
        let n = stream.peek(&mut first).await?;
        let (r, w) = stream.into_split();
        if n == 0 || first[0] != tls::FIRST_BYTE {
            return Ok((Channel { psk: None }, tls::Reader::Plain(r), tls::Writer::Plain(w)));
        }
        let creds = self.credentials();
        let (who, r, w) = tls::accept(r, w, |identity| creds.psk(identity)).await?;
        Ok((Channel { psk: Some(who) }, tls::Reader::Tls(Box::new(r)), tls::Writer::Tls(Box::new(w))))
    }

    /// Admin-queue command loop with async event delivery.
    ///
    /// `read_pdu` is not cancellation-safe, so the socket is drained by a
    /// dedicated task and this loop selects over the resulting channel and the
    /// namespace-change stream. That is what lets a hot-added namespace reach
    /// an already-connected host: the held AER completes immediately, the host
    /// reads the Changed Namespace List and rescans, and no Connect or new TCP
    /// session is needed per volume.
    #[allow(clippy::too_many_arguments)]
    async fn admin_loop<W>(
        &self,
        reader: BufReader<tls::Reader>,
        writer: &mut W,
        cntlid: u16,
        session: &mut Session,
        props: &mut ControllerProperties,
        hdgst: bool,
        ddgst: bool,
    ) -> std::io::Result<()>
    where
        W: AsyncWriteExt + Unpin,
    {
        use std::collections::{BTreeSet, VecDeque};
        use tokio::sync::broadcast::error::RecvError;

        // `None`: the host ended the connection (an H2CTermReq).
        let (tx, mut cmd_rx) =
            tokio::sync::mpsc::channel::<std::io::Result<Option<(NvmeSqe, Vec<u8>, bool)>>>(32);
        let dg = Digests { header: hdgst, data: ddgst };
        tokio::spawn(async move {
            let mut reader = reader;
            loop {
                let next = match pdu::read_pdu_with(&mut reader, dg).await {
                    Ok(NvmeofPdu::CapsuleCmd { sqe, data, data_digest_ok, .. }) => Ok(Some((sqe, data, data_digest_ok))),
                    Ok(NvmeofPdu::H2CTermReq { fes, .. }) => {
                        tracing::info!("NVMe-oF admin queue: the host ended the connection (H2CTermReq, status {fes:#04x})");
                        Ok(None)
                    }
                    // The admin queue never sends an R2T (#392).
                    Ok(other) => Err(Fatal::out_of_sequence(&other, "a PDU other than a command on the admin queue").into_io()),
                    Err(e) => Err(e),
                };
                let end = !matches!(next, Ok(Some(_)));
                if tx.send(next).await.is_err() || end {
                    break;
                }
            }
        });

        // A discovery connection has no namespaces to hear about; it listens
        // on the default subsystem's stream, where nothing it acts on arrives.
        let mut events = session.sub.as_ref().unwrap_or(&self.default).ns_changed.subscribe();
        // ANA changes are per volume and process-wide (#83): each is checked
        // against what this connection's subsystem serves.
        let mut ana_events = ana::subscribe();
        let mut ana_pending = false;
        // AERs the host has posted that we have not answered yet.
        let mut held_aers: VecDeque<u16> = VecDeque::new();
        // Namespaces changed since the host last read the log page.
        let mut changed: BTreeSet<u32> = BTreeSet::new();
        let mut overflow = false;

        loop {
            tokio::select! {
                cmd = cmd_rx.recv() => {
                    let (sqe, data, digest_ok) = match cmd {
                        Some(Ok(Some(c))) => c,
                        Some(Err(e)) => return Err(e),
                        Some(Ok(None)) | None => return Ok(()),
                    };
                    let opcode = sqe.opcode();
                    let cid = sqe.cid();
                    session.note(opcode, cid);
                    if !digest_ok {
                        let cqe = NvmeCqe::error(cid, 0, 0, 0, SC_TRANSIENT_TRANSPORT);
                        pdu::write_capsule_resp(writer, &cqe, hdgst).await?;
                        continue;
                    }

                    if opcode == NVME_FABRIC_OPC {
                        self.handle_fabric_cmd(&sqe, &data, writer, props, session, hdgst, ddgst).await?;
                        continue;
                    }
                    if session.locked() {
                        let cqe = NvmeCqe::error_dnr(cid, 0, 0, 1, SC_AUTH_REQUIRED);
                        pdu::write_capsule_resp(writer, &cqe, hdgst).await?;
                        continue;
                    }

                    match opcode {
                        admin::ADMIN_ASYNC_EVENT_REQ => {
                            held_aers.push_back(cid);
                            // Something already changed while no AER was
                            // outstanding — report it right away.
                            if !changed.is_empty() || overflow {
                                if let Some(cid) = held_aers.pop_front() {
                                    write_ns_changed_aen(writer, cid, hdgst).await?;
                                }
                            } else if ana_pending {
                                if let Some(cid) = held_aers.pop_front() {
                                    ana_pending = false;
                                    write_aen(writer, cid, ana::AEN_ANA_CHANGE, hdgst).await?;
                                }
                            }
                        }
                        admin::ADMIN_GET_LOG_PAGE if (sqe.cdw10() & 0xFF) as u8 == ana::LID_ANA => {
                            // Reading the page is the host catching up: a
                            // change it has not been told of yet is in it.
                            if sqe.cdw10() & (1 << 15) == 0 {
                                ana_pending = false;
                            }
                            self.handle_admin_cmd(&sqe, writer, cntlid, session, hdgst, ddgst).await?;
                        }
                        admin::ADMIN_GET_LOG_PAGE
                            if (sqe.cdw10() & 0xFF) as u8 == LID_CHANGED_NS_LIST =>
                        {
                            // The length is the host's word: bounded by
                            // MDTS before anything is allocated (#714).
                            let Some(len) = stormblock_nvmeof::identify::log_page_len(
                                sqe.cdw10(),
                                sqe.cdw11(),
                                self.config.max_transfer.max(4096),
                            ) else {
                                pdu::write_capsule_resp(writer, &NvmeCqe::error_dnr(cid, 0, 0, 0, 0x02), hdgst).await?;
                                continue;
                            };
                            let list: Vec<u32> = changed.iter().copied().collect();
                            let mut page = admin::changed_ns_list(&list, overflow);
                            page.resize(len, 0);
                            // Reading the page clears it, per spec.
                            changed.clear();
                            overflow = false;
                            pdu::write_c2h_data(writer, cid, 0, &page, true, true, hdgst, ddgst).await?;
                        }
                        _ => {
                            self.handle_admin_cmd(&sqe, writer, cntlid, session, hdgst, ddgst).await?;
                        }
                    }
                }
                ev = ana_events.recv() => {
                    let Some(sub) = session.sub.as_ref() else { continue };
                    let relevant = match ev {
                        Ok(volume) => sub.serves(volume).await,
                        Err(RecvError::Lagged(_)) => true,
                        Err(RecvError::Closed) => false,
                    };
                    if !relevant {
                        continue;
                    }
                    if let Some(cid) = held_aers.pop_front() {
                        ana_pending = false;
                        write_aen(writer, cid, ana::AEN_ANA_CHANGE, hdgst).await?;
                    } else {
                        ana_pending = true;
                    }
                }
                ev = events.recv() => {
                    match ev {
                        Ok(nsid) => { changed.insert(nsid); }
                        // Fell too far behind to enumerate: tell the host to
                        // rescan everything rather than trust a partial list.
                        Err(RecvError::Lagged(_)) => { overflow = true; }
                        Err(RecvError::Closed) => continue,
                    }
                    if session.sub.is_none() {
                        continue;
                    }
                    if let Some(cid) = held_aers.pop_front() {
                        write_ns_changed_aen(writer, cid, hdgst).await?;
                    }
                }
            }
        }
    }

    async fn handle_ic_handshake<R, W>(
        &self,
        reader: &mut R,
        writer: &mut W,
    ) -> std::io::Result<(bool, bool)>
    where
        R: AsyncReadExt + Unpin,
        W: AsyncWriteExt + Unpin,
    {
        let pdu = pdu::read_pdu(reader).await?;
        let icreq = match pdu {
            NvmeofPdu::ICReq(ch, req) => {
                pdu::check_icreq(&ch, &req).map_err(Fatal::into_io)?;
                req
            }
            other => return Err(Fatal::out_of_sequence(&other, "the first PDU is not an ICReq").into_io()),
        };

        // Negotiate digests
        let hdgst = icreq.dgst & 0x01 != 0;
        let ddgst = icreq.dgst & 0x02 != 0;

        let resp = ICResp {
            pfv: 0,
            cpda: 0,
            dgst: icreq.dgst, // accept whatever was requested
            maxh2cdata: self.config.maxh2cdata,
        };

        pdu::write_ic_resp(writer, &resp).await?;

        tracing::debug!("NVMe-oF IC handshake complete, hdgst={hdgst}, ddgst={ddgst}");
        Ok((hdgst, ddgst))
    }

    async fn handle_fabric_connect<R, W>(
        &self,
        reader: &mut R,
        writer: &mut W,
        dg: Digests,
        peer: SocketAddr,
        channel: &Channel,
    ) -> std::io::Result<(u16, u16, Session)>
    where
        R: AsyncReadExt + Unpin,
        W: AsyncWriteExt + Unpin,
    {
        let hdgst = dg.header;
        let pdu = pdu::read_pdu_with(reader, dg).await?;
        let (sqe, data) = match pdu {
            NvmeofPdu::CapsuleCmd { sqe, data, data_digest_ok: true, .. } => (sqe, data),
            NvmeofPdu::CapsuleCmd { sqe, .. } => {
                // A Connect whose data failed its digest is not taken; the
                // host connects again (#392).
                let cqe = NvmeCqe::error(sqe.cid(), 0, 0, 0, SC_TRANSIENT_TRANSPORT);
                pdu::write_capsule_resp(writer, &cqe, hdgst).await?;
                return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, "Connect data digest mismatch"));
            }
            other => return Err(Fatal::out_of_sequence(&other, "the PDU after the ICReq is not a Connect").into_io()),
        };

        let fab = FabricCmd::from_sqe(&sqe).ok_or_else(|| {
            std::io::Error::new(std::io::ErrorKind::InvalidData, "expected fabric command")
        })?;

        if fab.fctype != FCTYPE_CONNECT {
            return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, "expected Connect"));
        }

        let connect = ConnectData::from_bytes(&data).ok_or_else(|| {
            std::io::Error::new(std::io::ErrorKind::InvalidData, "invalid Connect data")
        })?;

        let qid = fab.connect_qid();
        let is_discovery = connect.subnqn == discovery::DISCOVERY_NQN;

        let mut session =
            Session { sub: None, bound: None, remote: None, hostnqn: connect.hostnqn.clone(), proved: false, auth: None, commands: 0, last: None };
        // A TLS key opens one host's connection to one subsystem (#822): the
        // Connect is for the pair the PSK's identity named, or refused.
        if let Some((host, sub)) = &channel.psk {
            if *host != connect.hostnqn || *sub != connect.subnqn {
                tracing::warn!(
                    "NVMe-oF: refused {peer}: a Connect as '{}' to '{}' over the TLS of '{host}' to '{sub}'",
                    connect.hostnqn, connect.subnqn
                );
                let cqe = refuse_connect(sqe.cid(), SC_CONNECT_INVALID_HOST, CONNECT_DATA_HOSTNQN);
                pdu::write_capsule_resp(writer, &cqe, hdgst).await?;
                return Err(std::io::Error::new(std::io::ErrorKind::PermissionDenied, "not the TLS key's host"));
            }
        }
        let mut given = None;
        let mut found = None;
        if !is_discovery {
            // A subsystem this target has, or nothing.
            let Some(sub) = self.subsystem(&connect.subnqn) else {
                tracing::warn!("NVMe-oF: {peer} ({}) asked for unknown subsystem '{}'", connect.hostnqn, connect.subnqn);
                let cqe = refuse_connect(sqe.cid(), SC_CONNECT_INVALID_PARAMETERS, CONNECT_DATA_SUBNQN);
                pdu::write_capsule_resp(writer, &cqe, hdgst).await?;
                return Err(std::io::Error::new(std::io::ErrorKind::NotFound, "unknown NQN"));
            };
            // And a host it lets in. The host NQN alone is a claim anyone can
            // make, which is what a key is for.
            let admitted = sub.access.read().unwrap_or_else(|e| e.into_inner()).admits(&connect.hostnqn);
            let Some(key) = admitted else {
                tracing::warn!(
                    "NVMe-oF: refused {peer}: host '{}' is not allowed on '{}'",
                    connect.hostnqn, connect.subnqn
                );
                let cqe = refuse_connect(sqe.cid(), SC_CONNECT_INVALID_HOST, CONNECT_DATA_HOSTNQN);
                pdu::write_capsule_resp(writer, &cqe, hdgst).await?;
                return Err(std::io::Error::new(std::io::ErrorKind::PermissionDenied, "host not allowed"));
            };
            // A subsystem being drained takes no one new (#188): what is
            // attached finishes, nothing else arrives.
            if !sub.is_accepting() {
                tracing::info!("NVMe-oF: refused {peer}: '{}' is being withdrawn", connect.subnqn);
                let cqe = refuse_connect(sqe.cid(), SC_CONNECT_INVALID_PARAMETERS, CONNECT_DATA_SUBNQN);
                pdu::write_capsule_resp(writer, &cqe, hdgst).await?;
                return Err(std::io::Error::new(std::io::ErrorKind::ConnectionRefused, "subsystem draining"));
            }
            (given, found) = (key, Some(sub));
        }
        // What the host still has to prove, on discovery as anywhere (#822).
        let key = match self.credentials().admit(found.as_deref(), &connect.hostnqn, given, channel.psk.is_some()) {
            Ok(k) => k,
            Err(why) => {
                tracing::warn!("NVMe-oF: refused {peer} on '{}': {why}", connect.subnqn);
                let cqe = refuse_connect(sqe.cid(), SC_CONNECT_INVALID_HOST, CONNECT_DATA_HOSTNQN);
                pdu::write_capsule_resp(writer, &cqe, hdgst).await?;
                return Err(std::io::Error::new(std::io::ErrorKind::PermissionDenied, why));
            }
        };
        session.proved = channel.psk.is_some() || key.is_some();
        session.auth = key.map(|k| auth::ControllerAuth::new(k, &connect.hostnqn, &connect.subnqn));
        if let Some(sub) = found {
            session.bound = Some(BoundTo::new(sub.clone()));
            session.remote = Some(crate::target::remote::register("nvme-tcp", &connect.subnqn, &connect.hostnqn, peer));
            session.sub = Some(sub);
        }

        let cntlid = self.alloc_cntlid();
        let mut cqe = NvmeCqe::success(sqe.cid(), 0, 0);
        // CNTLID in DW0 of the connect response, and ATR when this queue has
        // to authenticate before anything else.
        let atr = if session.auth.is_some() { CONNECT_AUTHREQ_ATR } else { 0 };
        cqe.set_dw0(cntlid as u32 | atr);
        pdu::write_capsule_resp(writer, &cqe, hdgst).await?;

        tracing::debug!("NVMe-oF Connect: host='{}', sub='{}', qid={qid}, cntlid={cntlid}", connect.hostnqn, connect.subnqn);
        Ok((cntlid, qid, session))
    }

    #[allow(clippy::too_many_arguments)]
    async fn command_loop<R, W>(
        &self,
        reader: &mut R,
        writer: &mut W,
        qid: u16,
        cntlid: u16,
        session: &mut Session,
        props: &mut ControllerProperties,
        hdgst: bool,
        ddgst: bool,
    ) -> std::io::Result<()>
    where
        R: AsyncReadExt + Unpin,
        W: AsyncWriteExt + Unpin,
    {
        // Commands that arrived interleaved while a write was collecting its
        // R2T data are parked here and processed in order.
        let mut pending: std::collections::VecDeque<(NvmeSqe, Vec<u8>)> =
            std::collections::VecDeque::new();
        loop {
            let (sqe, data) = if let Some(cmd) = pending.pop_front() {
                cmd
            } else {
                match pdu::read_pdu_with(reader, Digests { header: hdgst, data: ddgst }).await? {
                    NvmeofPdu::CapsuleCmd { sqe, data, data_digest_ok: true, .. } => (sqe, data),
                    NvmeofPdu::CapsuleCmd { sqe, .. } => {
                        session.note(sqe.opcode(), sqe.cid());
                        let cqe = NvmeCqe::error(sqe.cid(), 0, 0, 0, SC_TRANSIENT_TRANSPORT);
                        pdu::write_capsule_resp(writer, &cqe, hdgst).await?;
                        continue;
                    }
                    NvmeofPdu::H2CTermReq { fes, .. } => {
                        tracing::info!("NVMe-oF QID={qid}: the host ended the connection (H2CTermReq, status {fes:#04x})");
                        return Ok(());
                    }
                    // H2CData with no R2T outstanding is not this
                    // connection's to take (#392): it was dropped before.
                    h2c @ NvmeofPdu::H2CData { .. } => {
                        return Err(Fatal::out_of_sequence(&h2c, "H2CData with no R2T outstanding").into_io());
                    }
                    other => return Err(Fatal::out_of_sequence(&other, "a PDU other than a command").into_io()),
                }
            };

            let opcode = sqe.opcode();
            let cid = sqe.cid();
            session.note(opcode, cid);

            if opcode == NVME_FABRIC_OPC {
                self.handle_fabric_cmd(&sqe, &data, writer, props, session, hdgst, ddgst).await?;
            } else if session.locked() {
                let cqe = NvmeCqe::error_dnr(cid, 0, 0, 1, SC_AUTH_REQUIRED);
                pdu::write_capsule_resp(writer, &cqe, hdgst).await?;
            } else if qid == 0 {
                // Admin queue
                self.handle_admin_cmd(&sqe, writer, cntlid, session, hdgst, ddgst).await?;
            } else {
                // I/O queue, timed by operation (#276).
                let began = std::time::Instant::now();
                self.handle_io_cmd(&sqe, &data, reader, writer, cid, session, &mut pending, hdgst, ddgst)
                    .await?;
                metrics::histogram!("stormblock_nvmeof_io_seconds", "op" => opcode_name(false, opcode))
                    .record(began.elapsed().as_secs_f64());
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn handle_fabric_cmd<W: AsyncWriteExt + Unpin>(
        &self,
        sqe: &NvmeSqe,
        data: &[u8],
        writer: &mut W,
        props: &mut ControllerProperties,
        session: &mut Session,
        hdgst: bool,
        ddgst: bool,
    ) -> std::io::Result<()> {
        let fab = FabricCmd::from_sqe(sqe).unwrap();
        let cid = sqe.cid();

        if session.locked()
            && fab.fctype != auth::FCTYPE_AUTH_SEND
            && fab.fctype != auth::FCTYPE_AUTH_RECEIVE
        {
            let cqe = NvmeCqe::error_dnr(cid, 0, 0, 1, SC_AUTH_REQUIRED);
            return pdu::write_capsule_resp(writer, &cqe, hdgst).await;
        }

        match fab.fctype {
            FCTYPE_PROPERTY_GET => {
                let offset = fab.property_offset();
                let prop = NvmeProperty::from_offset(offset);
                let val = match prop {
                    Some(p) => props.get_property(p),
                    None => 0,
                };
                let mut cqe = NvmeCqe::success(cid, 0, 0);
                cqe.set_dw0(val as u32);
                // For 64-bit properties, DW1 holds upper 32 bits
                if fab.property_size_64() {
                    cqe.raw[4..8].copy_from_slice(&((val >> 32) as u32).to_le_bytes());
                }
                pdu::write_capsule_resp(writer, &cqe, hdgst).await
            }
            FCTYPE_PROPERTY_SET => {
                let offset = fab.property_offset();
                let val = sqe.cdw12() as u64 | ((sqe.cdw13() as u64) << 32);
                if let Some(prop) = NvmeProperty::from_offset(offset) {
                    props.set_property(prop, val);
                }
                let cqe = NvmeCqe::success(cid, 0, 0);
                pdu::write_capsule_resp(writer, &cqe, hdgst).await
            }
            auth::FCTYPE_AUTH_SEND | auth::FCTYPE_AUTH_RECEIVE => {
                // CDW10: SPSP0 in byte 1, SPSP1 in byte 2, SECP in byte 3;
                // CDW11: the transfer (send) or allocation (receive) length.
                let cdw10 = sqe.cdw10();
                let (spsp0, spsp1, secp) = ((cdw10 >> 8) as u8, (cdw10 >> 16) as u8, (cdw10 >> 24) as u8);
                let len = sqe.cdw11() as usize;
                let Some(chap) = session.auth.as_mut() else {
                    // Nothing to authenticate against on this queue.
                    let cqe = NvmeCqe::error_dnr(cid, 0, 0, 0, 0x02);
                    return pdu::write_capsule_resp(writer, &cqe, hdgst).await;
                };
                if secp != auth::SECP_DHCHAP || spsp0 != 1 || spsp1 != 1 || len == 0 || len > 8192 {
                    let cqe = NvmeCqe::error_dnr(cid, 0, 0, 0, 0x02);
                    return pdu::write_capsule_resp(writer, &cqe, hdgst).await;
                }
                if fab.fctype == auth::FCTYPE_AUTH_SEND {
                    chap.send(&data[..len.min(data.len())]);
                    let cqe = NvmeCqe::success(cid, 0, 0);
                    pdu::write_capsule_resp(writer, &cqe, hdgst).await
                } else {
                    let r = chap.receive(len);
                    pdu::write_c2h_data(writer, cid, 0, &r.data, true, true, hdgst, ddgst).await?;
                    if r.fatal {
                        writer.flush().await?;
                        tracing::warn!(
                            "NVMe-oF: host '{}' failed DH-HMAC-CHAP on '{}'",
                            session.hostnqn,
                            session.sub.as_ref().map(|s| s.nqn.as_str()).unwrap_or(discovery::DISCOVERY_NQN)
                        );
                        return Err(std::io::Error::new(
                            std::io::ErrorKind::PermissionDenied,
                            "authentication failed",
                        ));
                    }
                    if chap.authenticated() {
                        tracing::debug!("NVMe-oF: host '{}' authenticated", session.hostnqn);
                    }
                    Ok(())
                }
            }
            _ => {
                tracing::debug!("unsupported fabric fctype: {}", fab.fctype);
                let cqe = NvmeCqe::error(cid, 0, 0, 0, 0x01);
                pdu::write_capsule_resp(writer, &cqe, hdgst).await
            }
        }
    }

    async fn handle_admin_cmd<W: AsyncWriteExt + Unpin>(
        &self,
        sqe: &NvmeSqe,
        writer: &mut W,
        cntlid: u16,
        session: &Session,
        hdgst: bool,
        ddgst: bool,
    ) -> std::io::Result<()> {
        let opcode = sqe.opcode();
        let cid = sqe.cid();
        let is_discovery = session.sub.is_none();

        match opcode {
            admin::ADMIN_IDENTIFY => {
                let cns = (sqe.cdw10() & 0xFF) as u8;
                let nsid = sqe.nsid();
                let ns_of = |nsid| async move {
                    match session.sub.as_ref() {
                        Some(s) => s.namespace(nsid).await,
                        None => None,
                    }
                };

                let data = match cns {
                    admin::CNS_CONTROLLER => {
                        let serial = format!("SB{cntlid:04X}");
                        // A connection made to the discovery NQN must identify
                        // as a discovery controller under that NQN.
                        // NN is the largest NSID, not how many there are: MNAN
                        // (= NN) sizes the host's ANA log buffer (#83).
                        let (subnqn, count) = match session.sub.as_ref() {
                            None => (discovery::DISCOVERY_NQN, 0),
                            // NN covers the NSIDs handed out so far and the
                            // next 1024 (#96): they only rise, and a host
                            // that identified the controller before a later
                            // attach still finds the new one within NN.
                            Some(s) => (
                                s.nqn.as_str(),
                                (s.list_namespaces().await.last().copied().unwrap_or(0))
                                    .max(s.nsid_high_water().saturating_add(1024).min(nsid::MAX_NSID))
                                    .max(ana::MAX_NAMESPACES),
                            ),
                        };
                        let mut d = admin::identify_controller(
                            subnqn,
                            &serial,
                            "StormBlock NVMe-oF",
                            "1.0.0",
                            count,
                            is_discovery,
                        );
                        d[77] = mdts_for(self.config.max_transfer);
                        // Set CNTLID
                        d[78..80].copy_from_slice(&cntlid.to_le_bytes());
                        d
                    }
                    admin::CNS_NAMESPACE => {
                        match ns_of(nsid).await {
                            Some(ns) => {
                                let mut d = admin::identify_namespace(&ns.device);
                                if ns.read_only {
                                    d[admin::NSATTR_OFFSET] |= admin::NSATTR_WRITE_PROTECTED;
                                }
                                d
                            }
                            None => {
                                let cqe = NvmeCqe::error(cid, 0, 0, 0, 0x0B); // NS Not Ready
                                return pdu::write_capsule_resp(writer, &cqe, hdgst).await;
                            }
                        }
                    }
                    admin::CNS_ACTIVE_NS_LIST => {
                        let list = match session.sub.as_ref() {
                            Some(s) => s.list_namespaces().await,
                            None => Vec::new(),
                        };
                        admin::active_ns_list(&list)
                    }
                    admin::CNS_NS_DESC_LIST => {
                        match ns_of(nsid).await {
                            Some(ns) => admin::identify_ns_desc_list(
                                ns.device.id().uuid.as_bytes(),
                            ),
                            None => {
                                let cqe = NvmeCqe::error(cid, 0, 0, 0, 0x0B);
                                return pdu::write_capsule_resp(writer, &cqe, hdgst).await;
                            }
                        }
                    }
                    _ => {
                        let cqe = NvmeCqe::error(cid, 0, 0, 0, 0x02);
                        return pdu::write_capsule_resp(writer, &cqe, hdgst).await;
                    }
                };

                // Send identify data via C2HData PDU
                pdu::write_c2h_data(writer, cid, 0, &data, true, true, hdgst, ddgst).await?;
                Ok(())
            }
            admin::ADMIN_GET_LOG_PAGE => {
                let lid = (sqe.cdw10() & 0xFF) as u8;
                // The length is the host's word, and a discovery connection
                // needs no admitted host: bounded by MDTS before anything is
                // allocated for it (#714, finding c001083c059d).
                let Some(log_bytes) =
                    stormblock_nvmeof::identify::log_page_len(sqe.cdw10(), sqe.cdw11(), self.config.max_transfer.max(4096))
                else {
                    pdu::write_capsule_resp(writer, &NvmeCqe::error_dnr(cid, 0, 0, 0, 0x02), hdgst).await?;
                    return Ok(());
                };

                // LPO (log page offset) — the initiator reads the header
                // first, then the entries at their offset.
                let lpo = (sqe.cdw12() as u64) | ((sqe.cdw13() as u64) << 32);

                // Log page 0x70 = Discovery Log Page: only the subsystems the
                // asking host may connect to, so a host that has been given
                // nothing is told of nothing (#210).
                let data = if lid == 0x70 {
                    // One record per address per subsystem (#90): a host's
                    // `connect-all` then makes a path through each storage NIC.
                    let addrs = self.advertised_all();
                    let creds = self.credentials();
                    let needs_tls = creds.needs_tls(&session.hostnqn);
                    let entries: Vec<_> = self
                        .subsystems()
                        .into_iter()
                        .filter(|s| s.admits(&session.hostnqn) && creds.shows(s, session.proved))
                        .flat_map(|s| {
                            let tls = !s.is_boot() && needs_tls;
                            addrs.iter().enumerate().map(move |(i, a)| discovery::DiscoveryEntry {
                                subnqn: s.nqn.clone(),
                                traddr: *a,
                                portid: i as u16 + 1,
                                cntlid: 0xFFFF,
                                subsys_type: discovery::SubsysType::NvmeSubsystem,
                                tls,
                            })
                        })
                        .collect();
                    let log = discovery::build_discovery_log_page(&entries);
                    let start = usize::try_from(lpo).unwrap_or(usize::MAX).min(log.len());
                    let mut out = log[start..].to_vec();
                    out.resize(log_bytes, 0);
                    out
                } else if lid == ana::LID_ANA && session.sub.is_some() {
                    // LSP bit 0 (CDW10 bit 8): Return Groups Only.
                    let rgo = sqe.cdw10() & (1 << 8) != 0;
                    let states = match session.sub.as_ref() {
                        Some(s) => s.ana_states().await,
                        None => Vec::new(),
                    };
                    ana::log_page(&states, rgo, lpo as usize, log_bytes)
                } else {
                    // Return empty log for unknown pages
                    vec![0u8; log_bytes]
                };

                pdu::write_c2h_data(writer, cid, 0, &data, true, true, hdgst, ddgst).await?;
                Ok(())
            }
            admin::ADMIN_SET_FEATURES | admin::ADMIN_GET_FEATURES => {
                let fid = (sqe.cdw10() & 0xFF) as u8;
                let mut cqe = NvmeCqe::success(cid, 0, 0);

                if fid == admin::FEAT_NUM_QUEUES {
                    // The controller reports how many queues it granted in
                    // DW0, 0-based, as (NCQA << 16) | NSQA. Leaving DW0 at
                    // zero — as the old blanket ack did — tells the host it
                    // gets exactly one I/O queue, which is what produced
                    // "creating 1 I/O queues" and capped throughput at a
                    // single core's worth of completions.
                    let (nsqr, ncqr) = if opcode == admin::ADMIN_SET_FEATURES {
                        // Requested counts are 0-based in CDW11.
                        (
                            (sqe.cdw11() & 0xFFFF) as u16,
                            ((sqe.cdw11() >> 16) & 0xFFFF) as u16,
                        )
                    } else {
                        // Get Features: report the maximum we would grant.
                        (u16::MAX, u16::MAX)
                    };

                    // max_io_queues counts queues; the wire value is 0-based,
                    // so the largest grantable index is one less.
                    let cap = self.config.max_io_queues.saturating_sub(1);
                    let granted_sq = nsqr.min(cap);
                    let granted_cq = ncqr.min(cap);
                    cqe.set_dw0(((granted_cq as u32) << 16) | granted_sq as u32);

                    tracing::debug!(
                        "Number of Queues: requested {}sq/{}cq, granted {}sq/{}cq (0-based)",
                        nsqr, ncqr, granted_sq, granted_cq
                    );
                }

                pdu::write_capsule_resp(writer, &cqe, hdgst).await
            }
            admin::ADMIN_ASYNC_EVENT_REQ => {
                // Don't respond immediately — async event requests are held
                Ok(())
            }
            admin::ADMIN_KEEP_ALIVE => {
                metrics::counter!("stormblock_nvmeof_keepalives_total").increment(1);
                // Fabrics keep-alive heartbeat — always succeed.
                let cqe = NvmeCqe::success(cid, 0, 0);
                pdu::write_capsule_resp(writer, &cqe, hdgst).await
            }
            _ => {
                tracing::debug!("unsupported admin opcode: {opcode:#04x}");
                let cqe = NvmeCqe::error(cid, 0, 0, 0, 0x01);
                pdu::write_capsule_resp(writer, &cqe, hdgst).await
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn handle_io_cmd<R, W>(
        &self,
        sqe: &NvmeSqe,
        data: &[u8],
        reader: &mut R,
        writer: &mut W,
        cid: u16,
        session: &Session,
        pending: &mut std::collections::VecDeque<(NvmeSqe, Vec<u8>)>,
        hdgst: bool,
        ddgst: bool,
    ) -> std::io::Result<()>
    where
        R: AsyncReadExt + Unpin,
        W: AsyncWriteExt + Unpin,
    {
        let nsid = sqe.nsid();
        // Clone the Arc out of the map so the namespace lock is not held
        // across the I/O below (and a concurrent add/remove cannot block it).
        let ns = match session.sub.as_ref() {
            Some(s) => s.namespace(nsid).await,
            None => None,
        };
        let Some(ns) = ns else {
            let cqe = NvmeCqe::error(cid, 0, 0, 0, 0x0B);
            return pdu::write_capsule_resp(writer, &cqe, hdgst).await;
        };
        // Not served on this path (#83): the host retries on another and
        // re-reads the ANA log page. Path errors carry no DNR.
        if let Some(sc) = ana::state_of(ns.device.id().uuid).io_refusal() {
            let cqe = NvmeCqe::error(cid, 0, 0, 3, sc);
            return pdu::write_capsule_resp(writer, &cqe, hdgst).await;
        }
        // A write-protected namespace refuses anything that changes it,
        // before any R2T asks the host for data it would only throw away.
        if ns.read_only && matches!(sqe.opcode(), io::IO_WRITE | io::IO_DATASET_MGMT | io::IO_WRITE_ZEROES) {
            let cqe = NvmeCqe::error(cid, 0, 0, 1, 0x20); // Namespace is Write Protected
            return pdu::write_capsule_resp(writer, &cqe, hdgst).await;
        }
        let device = &ns.device;

        // More than MDTS: refused before any buffer is made for it (#407).
        if matches!(sqe.opcode(), io::IO_READ | io::IO_WRITE) {
            let nlb = (sqe.cdw12() & 0xFFFF) as usize + 1;
            if nlb * device.block_size() as usize > self.config.max_transfer {
                let cqe = NvmeCqe::error_dnr(cid, 0, 0, 0, 0x02); // Invalid Field in Command
                return pdu::write_capsule_resp(writer, &cqe, hdgst).await;
            }
        }

        // Writes larger than the in-capsule allowance arrive without their
        // data: send an R2T for the remainder and collect H2CData PDUs,
        // parking any interleaved commands for the main loop.
        let mut full_data: Vec<u8>;
        let mut data: &[u8] = data;
        if sqe.opcode() == io::IO_WRITE {
            let nlb = (sqe.cdw12() & 0xFFFF) as u64 + 1;
            let expected = (nlb * device.block_size() as u64) as usize;
            if data.len() < expected {
                pdu::write_r2t(
                    writer,
                    cid,
                    cid, // ttag: one outstanding transfer per command
                    data.len() as u32,
                    (expected - data.len()) as u32,
                    hdgst,
                )
                .await?;
                full_data = Vec::with_capacity(expected);
                full_data.extend_from_slice(data);
                // Every H2CData PDU is this R2T's, in order, or the
                // connection ends (#392).
                let mut r2t = R2tTransfer::new(cid, cid, data.len() as u32, (expected - data.len()) as u32, self.config.maxh2cdata);
                loop {
                    match pdu::read_pdu_with(reader, Digests { header: hdgst, data: ddgst }).await? {
                        NvmeofPdu::H2CData { header, cccid, ttag, datao, datal, data: chunk, last, data_digest_ok } => {
                            let complete = r2t
                                .take(&header, cccid, ttag, datao, datal, last, data_digest_ok)
                                .map_err(Fatal::into_io)?;
                            full_data.extend_from_slice(&chunk);
                            if complete {
                                break;
                            }
                        }
                        NvmeofPdu::CapsuleCmd { sqe, data, data_digest_ok: true, .. } => {
                            pending.push_back((sqe, data));
                        }
                        NvmeofPdu::CapsuleCmd { sqe, .. } => {
                            let cqe = NvmeCqe::error(sqe.cid(), 0, 0, 0, SC_TRANSIENT_TRANSPORT);
                            pdu::write_capsule_resp(writer, &cqe, hdgst).await?;
                        }
                        NvmeofPdu::H2CTermReq { fes, .. } => {
                            return Err(std::io::Error::new(
                                std::io::ErrorKind::ConnectionAborted,
                                format!("the host ended the connection during an R2T (H2CTermReq, status {fes:#04x})"),
                            ));
                        }
                        other => return Err(Fatal::out_of_sequence(&other, "a PDU other than H2CData or a command during an R2T").into_io()),
                    }
                }
                if r2t.digest_bad() {
                    let cqe = NvmeCqe::error(cid, 0, 0, 0, SC_TRANSIENT_TRANSPORT);
                    return pdu::write_capsule_resp(writer, &cqe, hdgst).await;
                }
                data = &full_data;
            }
        }

        // The namespace may have been removed while this command waited for
        // its data — a fence (#83). Refused then, and counted in flight
        // otherwise, so a removal knows when nothing can still land.
        if !ns.ctl.enter() {
            let cqe = NvmeCqe::error_dnr(cid, 0, 0, 0, 0x0B); // Invalid Namespace
            return pdu::write_capsule_resp(writer, &cqe, hdgst).await;
        }
        let result = io::handle_io_command(sqe, device, data).await;
        ns.ctl.leave();
        if result.cqe.status() != 0 {
            metrics::counter!("stormblock_nvmeof_io_errors_total", "op" => opcode_name(false, sqe.opcode()))
                .increment(1);
        }

        if !result.data.is_empty() {
            // Send read data via C2HData PDU(s)
            let max_seg = self.config.maxh2cdata as usize;
            let chunks: Vec<&[u8]> = result.data.chunks(max_seg).collect();
            let last_idx = chunks.len() - 1;

            for (i, chunk) in chunks.iter().enumerate() {
                let is_last = i == last_idx;
                let offset = (i * max_seg) as u32;
                pdu::write_c2h_data(
                    writer, cid, offset, chunk,
                    is_last, is_last, // last + success on final chunk
                    hdgst, ddgst,
                ).await?;
            }
        } else {
            // No data — send CapsuleResp
            pdu::write_capsule_resp(writer, &result.cqe, hdgst).await?;
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// #116: an advertised host as a dialable address.
    #[test]
    fn an_advertised_host_is_an_address_or_nothing() {
        assert_eq!(advertise_at("192.168.31.202", 3319), Some("192.168.31.202:3319".parse().unwrap()));
        assert_eq!(advertise_at("fd00::5", 4420), Some("[fd00::5]:4420".parse().unwrap()), "bare IPv6");
        assert_eq!(advertise_at("[fd00::5]", 4420), Some("[fd00::5]:4420".parse().unwrap()), "bracketed");
        assert_eq!(advertise_at("0.0.0.0", 4420), None, "a wildcard is no address to dial");
        assert_eq!(advertise_at("", 4420), None);
        let lh = advertise_at("localhost", 7).expect("localhost resolves");
        assert!(lh.ip().is_loopback() && lh.port() == 7, "{lh}");
        assert_eq!(advertise_at("no-such-host.invalid", 4420), None);
    }

    /// #417: a target on a wildcard with nothing configured advertises the
    /// default route's address, not 0.0.0.0; a configured one wins; with no
    /// route it is left unset (and said loudly).
    #[test]
    fn a_wildcard_target_advertises_the_default_routes_address() {
        let cfg = |listen: &str, adv: Option<&str>| NvmeofConfig {
            listen_addr: listen.parse().unwrap(),
            advertised_addr: adv.map(|a| a.parse().unwrap()),
            ..NvmeofConfig::default()
        };
        std::env::set_var("STORMBLOCK_ROUTE_SOURCE", "192.168.30.17");
        let t = NvmeofTarget::new(cfg("0.0.0.0:4420", None));
        assert_eq!(t.config.advertised_addr, Some("192.168.30.17:4420".parse().unwrap()));
        let t = NvmeofTarget::new(cfg("0.0.0.0:4420", Some("10.0.0.5:4420")));
        assert_eq!(t.config.advertised_addr, Some("10.0.0.5:4420".parse().unwrap()), "configured wins");
        let t = NvmeofTarget::new(cfg("127.0.0.1:4420", None));
        assert_eq!(t.config.advertised_addr, None, "a concrete listen address is what it says");
        std::env::set_var("STORMBLOCK_ROUTE_SOURCE", "none");
        let t = NvmeofTarget::new(cfg("0.0.0.0:4420", None));
        assert_eq!(t.config.advertised_addr, None, "no route: left unset");
        std::env::remove_var("STORMBLOCK_ROUTE_SOURCE");
        // The real routing table (a build VM has a default route).
        if let Some(ip) = crate::netif::route_source("0.0.0.0:1".parse().unwrap()) {
            assert!(ip.is_ipv4() && !ip.is_loopback());
            let t = NvmeofTarget::new(cfg("0.0.0.0:4420", None));
            assert_eq!(t.config.advertised_addr, Some(SocketAddr::new(ip, 4420)));
        }
    }

    #[test]
    fn nvmeof_config_defaults() {
        let config = NvmeofConfig::default();
        assert_eq!(config.listen_addr.port(), 4420);
        assert_eq!(config.max_transfer, DEFAULT_MAX_TRANSFER);
        assert_eq!(config.maxh2cdata as usize, DEFAULT_MAX_TRANSFER);
        assert_eq!(mdts_for(DEFAULT_MAX_TRANSFER), 11);
        assert_eq!(mdts_for(1 << 20), 8);
        assert_eq!(mdts_for(128 << 10), 5);
    }

    async fn test_device(tag: &str) -> (Arc<dyn BlockDevice>, String) {
        let dir = std::env::temp_dir().join("stormblock-nvmeof-test");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(format!("{tag}-{}.bin", uuid::Uuid::new_v4().simple()));
        let path_str = path.to_str().unwrap().to_string();
        let dev = crate::drive::filedev::FileDevice::open_with_capacity(&path_str, 1024 * 1024)
            .await
            .unwrap();
        (Arc::new(dev), path_str)
    }

    /// Set Features (Number of Queues) must report the grant in DW0. Leaving
    /// it zero tells the host it gets exactly one I/O queue, which is what
    /// produced "creating 1 I/O queues" and capped throughput at one core
    /// of completions (#27).
    #[test]
    fn num_queues_grant_encoding() {
        // Wire values are 0-based: 0 means one queue.
        let cap: u16 = 64u16.saturating_sub(1);

        // A modest request is granted in full.
        let (nsqr, ncqr) = (7u16, 7u16);
        let dw0 = ((ncqr.min(cap) as u32) << 16) | nsqr.min(cap) as u32;
        assert_eq!(dw0 & 0xFFFF, 7, "8 submission queues granted");
        assert_eq!(dw0 >> 16, 7, "8 completion queues granted");

        // A request beyond our capacity is clamped, not refused.
        let (nsqr, ncqr) = (1000u16, 1000u16);
        let dw0 = ((ncqr.min(cap) as u32) << 16) | nsqr.min(cap) as u32;
        assert_eq!(dw0 & 0xFFFF, cap as u32);
        assert_eq!(dw0 >> 16, cap as u32);

        // The old behaviour left DW0 at zero, which decodes as one queue —
        // hence "creating 1 I/O queues" on the host.
        let old_dw0: u32 = 0;
        assert_eq!((old_dw0 & 0xFFFF) + 1, 1, "zero DW0 means a single I/O queue");
    }

    #[test]
    fn num_queues_feature_id() {
        // Guards against the FID drifting away from the handler's match.
        assert_eq!(admin::FEAT_NUM_QUEUES, 0x07);
    }

    #[tokio::test]
    async fn nvmeof_target_add_namespace() {
        let mut target = NvmeofTarget::new(NvmeofConfig::default());
        let (dev, path) = test_device("boot").await;

        target.add_namespace(1, dev);
        assert_eq!(target.namespace_count().await, 1);

        let _ = std::fs::remove_file(&path);
    }

    /// Namespaces must be addable and removable after the target is shared
    /// behind an `Arc` — the runtime export path has no `&mut` (#26).
    #[tokio::test]
    async fn nvmeof_namespace_dynamic_add_remove() {
        let target = Arc::new(NvmeofTarget::new(NvmeofConfig::default()));
        let (dev1, path1) = test_device("dyn1").await;
        let (dev2, path2) = test_device("dyn2").await;

        target.add_namespace_dynamic(1, dev1).await;
        target.add_namespace_dynamic(7, dev2).await;

        assert_eq!(target.list_namespaces().await, vec![1, 7]);
        assert!(target.namespace(7).await.is_some());

        assert!(target.remove_namespace(1).await);
        assert!(!target.remove_namespace(1).await); // already gone
        assert_eq!(target.list_namespaces().await, vec![7]);
        assert!(target.namespace(1).await.is_none());

        let _ = std::fs::remove_file(&path1);
        let _ = std::fs::remove_file(&path2);
    }

    /// A hot-add must reach already-connected hosts, so adding or removing a
    /// namespace has to raise a change event — that event is what completes a
    /// held AER and saves the host a Connect per container.
    #[tokio::test]
    async fn namespace_changes_are_broadcast() {
        let target = Arc::new(NvmeofTarget::new(NvmeofConfig::default()));
        let mut events = target.default.ns_changed.subscribe();

        let (dev, path) = test_device("evt").await;
        target.add_namespace_dynamic(3, dev).await;
        assert_eq!(events.recv().await.unwrap(), 3);

        assert!(target.remove_namespace(3).await);
        assert_eq!(events.recv().await.unwrap(), 3);

        // Removing something that was never there is not an event.
        assert!(!target.remove_namespace(99).await);
        assert!(events.try_recv().is_err());

        let _ = std::fs::remove_file(&path);
    }

    fn unique_target() -> Arc<NvmeofTarget> {
        let nqn = format!("nqn.2026-10.test:nsid-{}", uuid::Uuid::new_v4().simple());
        Arc::new(NvmeofTarget::new(NvmeofConfig { nqn, ..NvmeofConfig::default() }))
    }

    #[tokio::test]
    async fn next_free_nsid_skips_reserved_and_used() {
        let target = unique_target();
        // NSID 0 is reserved, so the first handed out is 1.
        assert_eq!(target.next_free_nsid().await, 1);

        let (d1, p1) = test_device("nsid1").await;
        let (d2, p2) = test_device("nsid2").await;
        target.add_namespace_dynamic(1, d1).await;
        target.add_namespace_dynamic(2, d2).await;
        assert_eq!(target.next_free_nsid().await, 3);

        // #96: a gap left by a detached volume is never reused: an address
        // someone still holds must not reach another volume.
        target.remove_namespace(1).await;
        assert_eq!(target.next_free_nsid().await, 3);

        let _ = std::fs::remove_file(&p1);
        let _ = std::fs::remove_file(&p2);
    }

    /// #96: a detached volume's NSID goes to nobody, the high-water mark is
    /// kept across a restart, and Identify Controller's NN covers what comes
    /// next.
    #[tokio::test]
    async fn an_nsid_is_never_handed_out_twice_even_after_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        let record = dir.path().join("nsid_high.json");
        nsid::load(record.clone());
        let target = unique_target();
        let nqn = target.default.nqn.clone();
        let (a, pa) = test_device("nsid-a").await;
        let (b, pb) = test_device("nsid-b").await;
        let (c, pc) = test_device("nsid-c").await;
        assert_eq!(target.add_namespace_next(a).await, 1);
        assert_eq!(target.add_namespace_next(b).await, 2);
        assert!(target.remove_namespace(2).await);
        assert!(target.remove_namespace(1).await);
        assert_eq!(target.add_namespace_next(c.clone()).await, 3, "neither freed ID is reused");
        assert!(target.remove_namespace(3).await);
        assert_eq!(nsid::high(&nqn), 3);

        // A restart: the marks come back from the file, and the subsystem
        // starts above them though it serves nothing.
        let saved: std::collections::HashMap<String, u32> =
            serde_json::from_slice(&std::fs::read(&record).unwrap()).unwrap();
        assert_eq!(saved.get(&nqn), Some(&3));
        nsid::load(record.clone());
        let again = Arc::new(NvmeofTarget::new(NvmeofConfig { nqn: nqn.clone(), ..NvmeofConfig::default() }));
        assert_eq!(again.add_namespace_next(c).await, 4);
        for p in [pa, pb, pc] {
            let _ = std::fs::remove_file(&p);
        }
    }

    /// Many attaches at once each get a namespace of their own (#139): the
    /// ID is chosen and taken under one lock.
    #[tokio::test]
    async fn concurrent_adds_never_share_a_namespace() {
        // A subsystem of its own: NSID high-water marks are per NQN and
        // process-wide (#96), so another test's adds to the default NQN
        // would start this one above 1 under `cargo test`.
        let nqn = format!("nqn.2024.io.stormblock:race-{}", uuid::Uuid::new_v4());
        let target = Arc::new(NvmeofTarget::new(NvmeofConfig { nqn, ..NvmeofConfig::default() }));
        let mut paths = Vec::new();
        let mut set = tokio::task::JoinSet::new();
        for i in 0..64 {
            let (dev, path) = test_device(&format!("race{i}")).await;
            paths.push(path);
            let t = target.clone();
            set.spawn(async move { t.add_namespace_next(dev).await });
        }
        let mut got = Vec::new();
        while let Some(r) = set.join_next().await {
            got.push(r.unwrap());
        }
        got.sort_unstable();
        assert_eq!(got, (1..=64).collect::<Vec<u32>>(), "every add got its own NSID");
        assert_eq!(target.namespace_count().await, 64);
        for p in paths {
            let _ = std::fs::remove_file(&p);
        }
    }

    #[test]
    fn aen_dw0_encodes_namespace_attribute_changed() {
        // Type 0x2 (Notice), info 0x00 (NS Attribute Changed), log page 0x04.
        assert_eq!(AEN_NS_ATTR_CHANGED & 0x7, 0x2);
        assert_eq!((AEN_NS_ATTR_CHANGED >> 8) & 0xFF, 0x00);
        assert_eq!((AEN_NS_ATTR_CHANGED >> 16) & 0xFF, LID_CHANGED_NS_LIST as u32);
    }

    /// The controller must advertise the notice in OAES or the host never arms
    /// for it and hot-add silently does nothing.
    #[test]
    fn identify_controller_advertises_ns_change_notices() {
        let data = admin::identify_controller(
            "nqn.test:sub", "SB0001", "StormBlock", "1.0.0", 1, false,
        );
        let oaes = u32::from_le_bytes(data[92..96].try_into().unwrap());
        assert_ne!(oaes & (1 << 8), 0, "OAES must set Namespace Attribute Changed");
    }

    #[test]
    fn changed_ns_list_encoding() {
        let page = admin::changed_ns_list(&[2, 7], false);
        assert_eq!(u32::from_le_bytes(page[0..4].try_into().unwrap()), 2);
        assert_eq!(u32::from_le_bytes(page[4..8].try_into().unwrap()), 7);
        assert_eq!(u32::from_le_bytes(page[8..12].try_into().unwrap()), 0);

        // Overflow tells the host to rescan wholesale rather than trust a
        // truncated list.
        let page = admin::changed_ns_list(&[1], true);
        assert_eq!(u32::from_le_bytes(page[0..4].try_into().unwrap()), admin::NS_LIST_OVERFLOW);

        let many: Vec<u32> = (1..=2000).collect();
        let page = admin::changed_ns_list(&many, false);
        assert_eq!(u32::from_le_bytes(page[0..4].try_into().unwrap()), admin::NS_LIST_OVERFLOW);
    }
    #[test]
    fn controller_ids_stay_in_their_range() {
        let t = NvmeofTarget::new(NvmeofConfig { cntlid_min: 100, cntlid_max: 102, ..Default::default() });
        let ids: Vec<u16> = (0..7).map(|_| t.alloc_cntlid()).collect();
        assert_eq!(ids, vec![100, 101, 102, 100, 101, 102, 100]);
        let d = NvmeofTarget::new(NvmeofConfig::default());
        assert_eq!(d.alloc_cntlid(), 1, "the default range starts where it always did");
    }

    /// A removal returns only once a command already at the device has
    /// finished, and a command that resolved the namespace before it went
    /// (a write waiting for its data) is refused after (#83).
    #[tokio::test]
    async fn removing_a_namespace_waits_for_what_is_in_flight() {
        let target = NvmeofTarget::new(NvmeofConfig::default());
        let (dev, _p) = test_device("drain").await;
        let sub = target.default_subsystem();
        assert!(sub.add_namespace_at(1, dev, false).await);
        let in_flight = sub.namespace(1).await.unwrap();
        let waiting = sub.namespace(1).await.unwrap();
        assert!(in_flight.ctl.enter(), "at the device");

        let sub2 = sub.clone();
        let removal = tokio::spawn(async move { sub2.remove_namespace(1).await });
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert!(!removal.is_finished(), "the removal waits for the command at the device");
        assert!(sub.namespace(1).await.is_none(), "and no new command finds it meanwhile");
        assert!(!waiting.ctl.enter(), "a command that held it from before is refused");
        in_flight.ctl.leave();
        assert!(removal.await.unwrap());
    }
}
