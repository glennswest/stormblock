//! Container images and roots as volumes (#877): `/api/v1/container-storage`.
//!
//! No overlayfs. A **layer** is a sealed volume: a copy-on-write clone of the
//! layer below it with that layer's tar unpacked on top, so its filesystem is
//! the image up to there, and every block it shares with the one below is
//! stored once. An **image** is its top layer and its config. A container's
//! **root** is a clone of that layer: made in milliseconds, holding only what
//! the container writes. A **data** volume is a clone of an empty filesystem.
//! `docs/container-storage.md` is the reference.
//!
//! - **Layers are shared by content.** A pulled layer is named by its OCI chain
//!   id, so two images with the same base share its volume, and pulling an image
//!   again unpacks nothing.
//! - **Nothing unverified is sealed.** A layer's digest and diff id are checked
//!   as it streams in and its filesystem is checked after; until then it is a
//!   volume named `containers-pending-…`, deleted on any failure and at start.
//! - **A commit is one moment.** The container's mounted filesystem is frozen
//!   (`FIFREEZE`), snapshotted and thawed; the snapshot's journal is replayed
//!   and the snapshot checked and sealed. The container goes on writing.
//!
//! The volumes are in a namespace of their own (`[containers] namespace`),
//! whose quota (`/api/v1/namespaces/{ns}/quota`) bounds them. What is known
//! about them is in `<data_dir>/containers.json`; an operation on one id at a
//! time, and nothing is deleted while something made from it is there.

use std::collections::{BTreeMap, HashMap};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use bytes::Bytes;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use uuid::Uuid;

use crate::drive::slab::SlabRole;
use crate::drive::BlockDevice;
use crate::fs::template::{self, CloneSpec, FsKind, TemplateError, TemplateSpec, TemplateState};
use crate::mgmt::AppState;
use crate::oci;
use crate::volume::catalog::VolumeView;
use crate::volume::metadata::Owner;
use crate::volume::{VolumeError, VolumeId, VolumeManager};

const FILE: &str = "containers.json";
/// Volumes not finished: an import's layer, a commit's snapshot.
const PENDING: &str = "containers-pending-";
/// Finished pulls kept to be read.
const PULLS_KEPT: usize = 100;
const MIB: u64 = 1 << 20;

// ------------------------------------------------------------------ records

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    /// Pulled, named by its chain id: goes when its last image does.
    Image,
    /// The caller's: written, then sealed; or a commit.
    Layer,
    /// A container's root.
    Root,
    /// A data volume.
    Data,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Layer {
    pub id: String,
    pub kind: Kind,
    pub volume: Uuid,
    /// The layer it was cloned from.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent: Option<String>,
    pub fs: String,
    pub size_bytes: u64,
    pub created_at: u64,
    /// sha256 of the tar unpacked into it, when one was.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diff_id: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub labels: BTreeMap<String, String>,
    /// A tar did not go in whole: what is here is only to be deleted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failed: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Image {
    /// sha256 of the manifest (of the config, for a commit without one).
    pub digest: String,
    /// The index the manifest was found in.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub index_digest: Option<String>,
    pub config_digest: String,
    /// The names it answers to: `registry/name:tag`.
    #[serde(default)]
    pub references: Vec<String>,
    /// Its top layer; none for an image with no layers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub layer: Option<String>,
    /// The digest of each layer's blob, bottom first.
    #[serde(default)]
    pub layer_digests: Vec<String>,
    pub platform: oci::Platform,
    pub created_at: u64,
    /// As the registry (or the caller) gave them, byte for byte.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub manifest: Option<String>,
    pub config: String,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct Records {
    #[serde(default)]
    layers: BTreeMap<String, Layer>,
    #[serde(default)]
    images: BTreeMap<String, Image>,
}

/// Why something was not done: the HTTP status, a word, a sentence.
#[derive(Debug, Clone, PartialEq)]
pub struct Fail {
    pub status: u16,
    pub reason: &'static str,
    pub message: String,
}

impl Fail {
    fn new(status: u16, reason: &'static str, message: impl Into<String>) -> Fail {
        Fail { status, reason, message: message.into() }
    }
    pub fn bad(m: impl Into<String>) -> Fail {
        Fail::new(400, "invalid", m)
    }
    fn missing(m: impl Into<String>) -> Fail {
        Fail::new(404, "not_found", m)
    }
    fn conflict(m: impl Into<String>) -> Fail {
        Fail::new(409, "conflict", m)
    }
    fn internal(m: impl Into<String>) -> Fail {
        Fail::new(500, "internal", m)
    }
}

impl From<oci::OciError> for Fail {
    fn from(e: oci::OciError) -> Fail {
        Fail::new(e.0, "registry", e.1)
    }
}

impl From<TemplateError> for Fail {
    fn from(e: TemplateError) -> Fail {
        match e {
            TemplateError::NotFound(m) => Fail::missing(m),
            TemplateError::Exists(m) | TemplateError::Conflict(m) | TemplateError::NotSealable(m) => Fail::conflict(m),
            TemplateError::Invalid(m) => Fail::bad(m),
            e => Fail::internal(e.to_string()),
        }
    }
}

// -------------------------------------------------------------------- store

/// What this surface knows, and who is at work on what.
pub struct Store {
    records: Mutex<Records>,
    path: Option<PathBuf>,
    /// Bumped by every change; `written` is the one on disk.
    version: AtomicU64,
    written: tokio::sync::Mutex<u64>,
    /// One operation on an id at a time.
    at_work: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    /// Layers something is being made from: not deleted meanwhile.
    pins: Mutex<HashMap<String, usize>>,
    pulls: Mutex<BTreeMap<Uuid, Pull>>,
    pulled: tokio::sync::watch::Sender<u64>,
}

/// A layer held while something is made from it.
struct Pin<'a> {
    store: &'a Store,
    id: String,
}

impl Drop for Pin<'_> {
    fn drop(&mut self) {
        let mut p = lock(&self.store.pins);
        if let Some(n) = p.get_mut(&self.id) {
            *n -= 1;
            if *n == 0 {
                p.remove(&self.id);
            }
        }
    }
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn now() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

impl Store {
    pub fn load(data_dir: Option<&Path>) -> Store {
        let path = data_dir.map(|d| d.join(FILE));
        let records = match path.as_ref().map(std::fs::read) {
            Some(Ok(b)) => serde_json::from_slice(&b).unwrap_or_else(|e| {
                // Kept aside, never written over: it says which volumes are
                // whose.
                let p = path.as_ref().expect("read from it");
                let aside = p.with_extension(format!("json.unreadable-{}", now()));
                tracing::error!("{}: {e}; kept as {}, starting with no container records", p.display(), aside.display());
                let _ = std::fs::rename(p, &aside);
                Records::default()
            }),
            _ => Records::default(),
        };
        Store {
            records: Mutex::new(records),
            path,
            version: AtomicU64::new(0),
            written: tokio::sync::Mutex::new(0),
            at_work: Mutex::default(),
            pins: Mutex::default(),
            pulls: Mutex::default(),
            pulled: tokio::sync::watch::channel(0).0,
        }
    }

    fn read<R>(&self, f: impl FnOnce(&Records) -> R) -> R {
        f(&lock(&self.records))
    }

    fn change<R>(&self, f: impl FnOnce(&mut Records) -> R) -> R {
        let mut r = lock(&self.records);
        let out = f(&mut r);
        self.version.fetch_add(1, Ordering::SeqCst);
        out
    }

    /// Put every change made so far on disk. Callers that come together are
    /// written together.
    async fn save(&self) -> Result<(), Fail> {
        let Some(path) = self.path.clone() else { return Ok(()) };
        let want = self.version.load(Ordering::SeqCst);
        let mut written = self.written.lock().await;
        if *written >= want {
            return Ok(());
        }
        let (version, bytes) = {
            let r = lock(&self.records);
            (self.version.load(Ordering::SeqCst), serde_json::to_vec(&*r))
        };
        let bytes = bytes.map_err(|e| Fail::internal(format!("container records: {e}")))?;
        tokio::task::spawn_blocking(move || crate::serve::wiring::write_atomic(&path, &bytes))
            .await
            .map_err(|e| Fail::internal(e.to_string()))?
            .map_err(|e| Fail::internal(format!("container records: {e}")))?;
        *written = version;
        Ok(())
    }

    /// Wait until nothing else is at work on `id`.
    async fn work_on(&self, id: &str) -> tokio::sync::OwnedMutexGuard<()> {
        let m = {
            let mut all = lock(&self.at_work);
            all.retain(|_, m| Arc::strong_count(m) > 1);
            all.entry(id.to_string()).or_default().clone()
        };
        m.lock_owned().await
    }

    /// Hold a layer something is about to be made from.
    fn pin(&self, id: &str) -> Result<(Pin<'_>, Layer), Fail> {
        // Pins are taken and asked about under the records' lock, so a delete
        // sees either the pin or no record to pin.
        let r = lock(&self.records);
        let l = r.layers.get(id).cloned().ok_or_else(|| Fail::missing(format!("no layer {id}")))?;
        *lock(&self.pins).entry(id.to_string()).or_insert(0) += 1;
        drop(r);
        Ok((Pin { store: self, id: id.to_string() }, l))
    }

    pub fn layer(&self, id: &str) -> Option<Layer> {
        self.read(|r| r.layers.get(id).cloned())
    }

    /// An image by its manifest's, index's or config's digest, or a name.
    pub fn image(&self, key: &str) -> Option<Image> {
        let asked = oci::Reference::parse(key).ok();
        let named = asked.as_ref().map(|r| r.to_string());
        let key = asked.as_ref().and_then(|r| r.digest.as_deref()).unwrap_or(key);
        self.read(|r| {
            r.images
                .get(key)
                .or_else(|| r.images.values().find(|i| i.index_digest.as_deref() == Some(key) || i.config_digest == key))
                .or_else(|| r.images.values().find(|i| i.references.iter().any(|n| n == key || Some(n) == named.as_ref())))
                .cloned()
        })
    }

    /// Take a layer's record away to delete it, unless something needs it.
    fn release(&self, id: &str) -> Result<Layer, Fail> {
        self.change(|r| {
            let l = r.layers.get(id).cloned().ok_or_else(|| Fail::missing(format!("no layer {id}")))?;
            if let Some(why) = needed(r, id) {
                return Err(Fail::conflict(format!("layer {id} is not deleted: {why}")));
            }
            if lock(&self.pins).contains_key(id) {
                return Err(Fail::conflict(format!("layer {id} is not deleted: something is being made from it")));
            }
            r.layers.remove(id);
            Ok(l)
        })
    }
}

/// What stands on a layer, in words.
fn needed(r: &Records, id: &str) -> Option<String> {
    if let Some(i) = r.images.values().find(|i| i.layer.as_deref() == Some(id)) {
        return Some(format!("image {} is it", i.references.first().unwrap_or(&i.digest)));
    }
    let on: Vec<&str> = r.layers.values().filter(|l| l.parent.as_deref() == Some(id)).map(|l| l.id.as_str()).collect();
    match on.as_slice() {
        [] => None,
        [one] => Some(format!("{one} was made from it")),
        [one, rest @ ..] => Some(format!("{one} and {} more were made from it", rest.len())),
    }
}

/// An id a caller gives: podman's are 64 hex digits, stormpod's a name.
fn valid_id(s: &str) -> bool {
    (1..=128).contains(&s.len())
        && s.bytes().all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
        && s.as_bytes()[0].is_ascii_alphanumeric()
}

fn new_id() -> String {
    format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple())
}

fn volume_name(kind: Kind, id: &str) -> String {
    match kind {
        Kind::Image => format!("layer-{id}"),
        _ => format!("ctr-{id}"),
    }
}

fn pending_name() -> String {
    format!("{PENDING}{}", Uuid::new_v4().simple())
}

// ------------------------------------------------------------------ volumes

fn ns(state: &AppState) -> &str {
    &state.config.containers.namespace
}

async fn device(state: &AppState, l: &Layer) -> Result<Arc<dyn BlockDevice>, Fail> {
    state
        .volume_manager
        .lock()
        .await
        .get_volume(&VolumeId(l.volume))
        .ok_or_else(|| Fail::new(410, "volume_gone", format!("{}'s volume {} is not on this node", l.id, l.volume)))
}

async fn sealed(state: &AppState, l: &Layer) -> bool {
    state.volume_manager.lock().await.is_sealed(&VolumeId(l.volume))
}

/// Delete a volume of this surface. One that is not there is deleted.
async fn drop_volume(state: &Arc<AppState>, id: VolumeId) -> Result<(), Fail> {
    let pre = VolumeManager::preread_unlocked(&state.volume_manager, id).await.ok();
    let r = state.volume_manager.lock().await.delete_volume_preread(id, None, pre).await;
    match r {
        Ok(_) | Err(VolumeError::VolumeNotFound(_)) => {
            state.eraser.kick();
            crate::mgmt::api::volumes::stop_volume_subsystem(state, id.0).await;
            Ok(())
        }
        Err(e @ VolumeError::InUse { .. }) => Err(Fail::conflict(e.to_string())),
        Err(e) => Err(Fail::internal(format!("deleting volume {}: {e}", id.0))),
    }
}

/// `why`, with the half-made volume gone.
async fn undo(state: &Arc<AppState>, id: VolumeId, why: Fail) -> Fail {
    if let Err(e) = drop_volume(state, id).await {
        tracing::warn!("container storage: volume {} left behind after a failure: {}", id.0, e.message);
    }
    why
}

/// The namespace and its quota asked about a volume just made; it is deleted
/// when they refuse it. A data volume is a claim on the pool too (#152); a
/// layer or a root is thin by design, and what it writes is what the quota
/// counts.
async fn settle(state: &Arc<AppState>, id: VolumeId, kind: Kind) -> Result<(), Fail> {
    if kind == Kind::Data {
        if let Err(why) = crate::mgmt::capacity::admit(state, id).await {
            return Err(undo(state, id, Fail::new(507, "insufficient_capacity", why)).await);
        }
    }
    crate::mgmt::namespaces::settle(state, id, Some(ns(state)))
        .await
        .map_err(|r| Fail::new(r.status.as_u16(), r.code, r.message))
}

/// The empty filesystem of that kind and size to clone: made and sealed once.
async fn blank(state: &Arc<AppState>, fs: FsKind, bytes: u64) -> Result<String, Fail> {
    let ready = |t: &template::FsTemplate| matches!(t.state, TemplateState::Ready);
    if fs == FsKind::Ext4 && bytes == image_bytes(state)? {
        if let Some(t) = &state.config.containers.template {
            return match state.fstemplates.lock().await.find(t) {
                Some(found) if ready(found) => Ok(t.clone()),
                Some(_) => Err(Fail::conflict(format!("[containers] template {t} is not sealed"))),
                None => Err(Fail::missing(format!("[containers] template {t} is not on this node"))),
            };
        }
    }
    let name = format!("containers-{}-{}m", fs.as_str(), bytes / MIB);
    let _one = state.containers.work_on(&format!("template {name}")).await;
    if state.fstemplates.lock().await.find(&name).is_some_and(ready) {
        return Ok(name);
    }
    let has_data = state.slab_registry.read().await.iter().any(|(_, s)| s.role() == SlabRole::Data);
    let mut spec = TemplateSpec::new(&name, bytes);
    spec.fs = fs;
    // Images outlive a release: the half an install keeps, where there is one.
    spec.role = has_data.then_some(SlabRole::Data);
    template::create(&state.volume_manager, &state.fstemplates, &spec).await?;
    Ok(name)
}

fn parse_size(what: &str, s: &str) -> Result<u64, Fail> {
    let n = crate::mgmt::config::parse_size(s).map_err(|e| Fail::bad(format!("{what} {s:?}: {e}")))?;
    n.checked_next_multiple_of(MIB).filter(|n| *n > 0).ok_or_else(|| Fail::bad(format!("{what} {s:?}: not a size")))
}

fn image_bytes(state: &AppState) -> Result<u64, Fail> {
    parse_size("[containers] image_size", &state.config.containers.image_size)
}

/// Clone a sealed layer, or an empty filesystem of `bytes`.
async fn clone(
    state: &Arc<AppState>,
    from: Option<&Layer>,
    (kind, fs): (Kind, FsKind),
    bytes: u64,
    name: &str,
) -> Result<(VolumeId, u64), Fail> {
    let mut spec = CloneSpec::new(name);
    spec.size_bytes = Some(bytes);
    // Its source was checked when it was sealed. Walking a filesystem's
    // metadata again for every container is most of what a clone would cost.
    spec.verify = false;
    // Written once, with what is set on it from here: by `create` beside its
    // record, by a pull when it is sealed.
    spec.deferred = true;
    let c = match from {
        Some(l) => template::clone_volume(&state.volume_manager, VolumeId(l.volume), &spec).await?,
        None => {
            let t = blank(state, fs, bytes).await?;
            template::clone_template(&state.volume_manager, &state.fstemplates, &t, &spec).await?
        }
    };
    settle(state, c.volume_id, kind).await?;
    Ok((c.volume_id, c.size_bytes))
}

/// Check a finished volume's filesystem, seal it and give it its name.
async fn finish(state: &Arc<AppState>, id: VolumeId, name: &str) -> Result<(), Fail> {
    let fs = {
        let vm = state.volume_manager.lock().await;
        let taken = vm.named_in(ns(state), name, Some(id)).await;
        if let Some(t) = taken.first() {
            return Err(Fail::conflict(format!("a volume named {name} is already here ({})", t.0)));
        }
        vm.fs_info(&id).cloned()
    };
    VolumeManager::seal_volume_detached(&state.volume_manager, id, fs)
        .await
        .map_err(|e| Fail::internal(format!("sealing {name}: {e}")))?;
    let r = state.volume_manager.lock().await.rename_volume(id, name).await;
    r.map_err(|e| Fail::internal(format!("naming {name}: {e}")))
}

async fn check(dev: &Arc<dyn BlockDevice>) -> Result<(), Fail> {
    let why = crate::fs::ext4::seal_blockers(dev).await.map_err(|e| Fail::internal(e.to_string()))?;
    if why.is_empty() {
        return Ok(());
    }
    let why: Vec<String> = why.iter().take(5).map(|w| w.to_string()).collect();
    Err(Fail::internal(format!("the filesystem does not check out: {}", why.join("; "))))
}

/// Unpack a layer's tar, sent into the channel by `fetch`, over `dev`.
async fn lay(
    dev: &Arc<dyn BlockDevice>,
    rx: tokio::sync::mpsc::Receiver<Bytes>,
    fetch: impl Future<Output = Result<(), Fail>>,
) -> Result<(oci::Passed, Value), Fail> {
    enum Side {
        Fetch(Fail),
        Unpack(String),
    }
    let (tar, passed) = oci::decode(rx);
    let unpack = async {
        crate::serve::tarfs::unpack(dev, tar, "/", fio_ext4::archive::Compression::None, true)
            .await
            .map_err(|e| Side::Unpack(e.to_string()))
    };
    let both = {
        let fetch = async { fetch.await.map_err(Side::Fetch) };
        tokio::try_join!(fetch, unpack)
    };
    // The channel's sender is gone by here, so the decoder ends.
    let passed = passed.await.unwrap_or_else(|e| Err(e.to_string()));
    match (both, passed) {
        (Ok((_, report)), Ok(p)) => Ok((p, crate::serve::tarfs::unpack_json(&report))),
        (Ok(_), Err(e)) => Err(Fail::bad(e)),
        (Err(Side::Fetch(e)), _) => Err(e),
        (Err(Side::Unpack(e)), Err(d)) => Err(Fail::bad(format!("{e} ({d})"))),
        (Err(Side::Unpack(e)), Ok(_)) => Err(Fail::bad(e)),
    }
}

// ---------------------------------------------------------------- the store

/// Free bytes on the filesystem `dir` is on.
fn free_under(dir: &Path) -> std::io::Result<u64> {
    use std::os::unix::ffi::OsStrExt;
    let c = std::ffi::CString::new(dir.as_os_str().as_bytes())?;
    // SAFETY: statvfs fills the struct it is given.
    let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statvfs(c.as_ptr(), &mut st) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok((st.f_bavail as u64).saturating_mul(st.f_frsize as u64))
}

/// Make a store's file, its space taken now: a thin store on a sparse file
/// would run out under a container that was promised the room.
fn make_file(path: &Path, size: Option<u64>) -> anyhow::Result<u64> {
    use std::os::unix::fs::OpenOptionsExt;
    let dir = path.parent().unwrap_or(Path::new("/"));
    std::fs::create_dir_all(dir)?;
    let free = free_under(dir)?;
    let size = size.unwrap_or(free / 2) / MIB * MIB;
    if size < 1 << 30 {
        anyhow::bail!("{} bytes free under {}: too little for a store (1 GiB at least)", free, dir.display());
    }
    if size > free {
        anyhow::bail!("store_size is {size} bytes and {} has {free} free", dir.display());
    }
    let f = std::fs::OpenOptions::new().read(true).write(true).create_new(true).mode(0o600).open(path)?;
    let taken = (|| {
        #[cfg(target_os = "linux")]
        {
            use std::os::fd::AsRawFd;
            // SAFETY: a descriptor this function holds.
            if unsafe { libc::fallocate(f.as_raw_fd(), 0, 0, size as libc::off_t) } == 0 {
                return f.sync_all();
            }
            let e = std::io::Error::last_os_error();
            if !matches!(e.raw_os_error(), Some(libc::EOPNOTSUPP | libc::ENOSYS)) {
                return Err(e);
            }
            tracing::warn!("{}: its filesystem reserves no space (fallocate: {e}); the file is sparse", path.display());
        }
        f.set_len(size)?;
        f.sync_all()
    })();
    if let Err(e) = taken {
        let _ = std::fs::remove_file(path);
        anyhow::bail!("{}: {e}", path.display());
    }
    Ok(size)
}

/// Nothing but zeros in the first and last MiB and 64 places between: no
/// filesystem, partition table, RAID member or slab.
async fn is_blank(dev: &Arc<dyn BlockDevice>) -> anyhow::Result<bool> {
    let last = dev.capacity_bytes().saturating_sub(MIB);
    let mut buf = crate::drive::dma::DmaBuf::zeroed(MIB as usize);
    for i in 0..=65 {
        let at = (last / 65 * i).min(last) / MIB * MIB;
        let at = if i == 65 { last / 4096 * 4096 } else { at };
        let n = dev.read(at, &mut buf).await.map_err(|e| anyhow::anyhow!("reading at {at}: {e}"))?;
        if buf[..n].iter().any(|b| *b != 0) {
            return Ok(false);
        }
    }
    Ok(true)
}

/// `[containers] store`, ready to be opened as a drive: the slab that is on
/// it, or one made on it when it is blank. Anything else on it is an error,
/// and is left as it is.
pub async fn open_store(cfg: &crate::mgmt::config::ContainersSection) -> anyhow::Result<Option<String>> {
    let Some(path) = cfg.store.clone() else { return Ok(None) };
    let said = |e: anyhow::Error| anyhow::anyhow!("[containers] store {path}: {e}");
    if !Path::new(&path).exists() {
        if path.starts_with("/dev/") {
            return Err(said(anyhow::anyhow!("no such device")));
        }
        let size = cfg.store_size.as_deref().map(crate::mgmt::config::parse_size).transpose().map_err(|e| said(anyhow::anyhow!(e)))?;
        let size = make_file(Path::new(&path), size).map_err(said)?;
        tracing::info!("container storage: {path} made, {size} bytes");
    }
    let dev = crate::drive::open_path(&path, false).await.map_err(|e| said(e.into()))?;
    let (found, why) = crate::drive::discover::slabs_in_partitions_why(&dev).await;
    if !found.is_empty() {
        return Ok(Some(path));
    }
    if !is_blank(&dev).await.map_err(said)? {
        return Err(said(anyhow::anyhow!(
            "it holds something that is not a slab ({}); nothing was written to it. Clear it (wipefs, blkdiscard) if it is to be the store",
            why.join("; ")
        )));
    }
    let bytes = dev.capacity_bytes();
    let slot = crate::drive::slab::DEFAULT_SLOT_SIZE;
    let opts = crate::drive::slab::SlabFormat::new(slot, crate::placement::topology::StorageTier::Hot)
        .with_role(SlabRole::System)
        .with_auto_metadata(bytes);
    // Sized for many small volumes, not for the slots alone: a root is some
    // 12 KiB of records however little it holds.
    let opts = match opts.version {
        crate::drive::slab::SLAB_VERSION_2 => {
            let room = opts.metadata_bytes.max((bytes / 64).min(256 * MIB) / MIB * MIB);
            opts.with_metadata(room)
        }
        _ => opts,
    };
    let slab = crate::drive::slab::Slab::format_with(dev, opts).await.map_err(|e| said(anyhow::anyhow!("{e}")))?;
    tracing::info!("container storage: {path} was blank; slab {} made on it, {} slots of {slot}", slab.slab_id(), slab.total_slots());
    Ok(Some(path))
}

// -------------------------------------------------------------------- pulls

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PullRequest {
    /// `registry/name:tag`, `registry/name@sha256:…`, or both.
    pub reference: String,
    #[serde(default)]
    pub auth: oci::Credentials,
    /// `os/architecture[/variant]`; this machine's when absent.
    #[serde(default)]
    pub platform: Option<String>,
    /// Speak http to the registry (`true`), or https to one on this machine
    /// (`false`).
    #[serde(default)]
    pub plain_http: Option<bool>,
    /// A CA (PEM) this registry may be signed by.
    #[serde(default)]
    pub ca_pem: Option<String>,
    /// Answer when the image is here, not when its pull has begun.
    #[serde(default)]
    pub wait: bool,
}

/// A pull, as it goes. In memory: a restart ends it.
#[derive(Debug, Clone, Serialize)]
pub struct Pull {
    pub id: Uuid,
    /// `pulling`, `done` or `failed`.
    pub state: &'static str,
    pub reference: String,
    pub platform: String,
    pub layers_total: usize,
    pub layers_done: usize,
    /// Of those, already here.
    pub layers_shared: usize,
    /// The blobs' bytes, as the manifest gives them.
    pub bytes_total: u64,
    pub bytes_done: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub image: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(skip)]
    pub failure: Option<Fail>,
    pub started_at: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub finished_at: Option<u64>,
}

impl Store {
    pub fn pulls(&self) -> Vec<Pull> {
        lock(&self.pulls).values().cloned().collect()
    }

    pub fn pull(&self, id: &Uuid) -> Option<Pull> {
        lock(&self.pulls).get(id).cloned()
    }

    fn pull_update(&self, id: &Uuid, f: impl FnOnce(&mut Pull)) {
        if let Some(p) = lock(&self.pulls).get_mut(id) {
            f(p);
        }
    }

    /// The pull once it has ended.
    pub async fn pull_ended(&self, id: &Uuid) -> Option<Pull> {
        let mut seen = self.pulled.subscribe();
        loop {
            let p = self.pull(id)?;
            if p.state != "pulling" {
                return Some(p);
            }
            seen.changed().await.ok()?;
        }
    }
}

pub enum Started {
    /// Asked for by digest and here already.
    Here(Box<Image>),
    Pull(Box<Pull>),
}

/// Start a pull, or join the one that is bringing the same thing.
pub async fn pull(state: &Arc<AppState>, req: PullRequest) -> Result<Started, Fail> {
    let r = oci::Reference::parse(&req.reference)?;
    let platform = match req.platform.as_deref() {
        Some(p) => oci::Platform::parse(p)?,
        None => oci::Platform::here(),
    };
    let store = &state.containers;
    if let Some(d) = &r.digest {
        let here = store.image(d).filter(|i| i.digest == *d || (i.index_digest.as_ref() == Some(d) && req.platform.is_none()));
        if let Some(i) = here {
            let i = name_image(state, &i.digest, &r).await?;
            return Ok(Started::Here(Box::new(i)));
        }
    }
    let mut cas = Vec::new();
    for f in &state.config.containers.ca_files {
        let pem = tokio::fs::read(f).await.map_err(|e| Fail::internal(format!("[containers] ca_files {f}: {e}")))?;
        cas.push(pem);
    }
    cas.extend(req.ca_pem.map(String::into_bytes));
    let registry = oci::Registry::open(&r, req.auth, req.plain_http, &cas)?;

    let job = Pull {
        id: Uuid::new_v4(),
        state: "pulling",
        reference: r.to_string(),
        platform: platform.to_string(),
        layers_total: 0,
        layers_done: 0,
        layers_shared: 0,
        bytes_total: 0,
        bytes_done: 0,
        image: None,
        error: None,
        failure: None,
        started_at: now(),
        finished_at: None,
    };
    {
        let mut all = lock(&store.pulls);
        if let Some(p) = all.values().find(|p| p.state == "pulling" && p.reference == job.reference && p.platform == job.platform) {
            return Ok(Started::Pull(Box::new(p.clone())));
        }
        while all.len() >= PULLS_KEPT {
            let Some(old) = all.values().filter(|p| p.state != "pulling").min_by_key(|p| p.finished_at).map(|p| p.id) else { break };
            all.remove(&old);
        }
        all.insert(job.id, job.clone());
    }
    let (st, id) = (state.clone(), job.id);
    tokio::spawn(async move {
        // A panic in an unpack ends the pull, never leaves it `pulling`.
        let work = tokio::spawn({
            let st = st.clone();
            async move { run_pull(&st, id, &registry, &r, &platform).await }
        });
        let done = work.await.unwrap_or_else(|e| Err(Fail::internal(format!("the pull stopped: {e}"))));
        match &done {
            Ok(i) => tracing::info!("container storage: {} is here as {}", i.references.first().unwrap_or(&i.digest), i.digest),
            Err(e) => tracing::warn!("container storage: pull {id} failed: {}", e.message),
        }
        st.containers.pull_update(&id, |p| {
            p.finished_at = Some(now());
            match done {
                Ok(i) => {
                    p.state = "done";
                    p.image = Some(i.digest);
                }
                Err(e) => {
                    p.state = "failed";
                    p.error = Some(e.message.clone());
                    p.failure = Some(e);
                }
            }
        });
        st.containers.pulled.send_modify(|n| *n += 1);
    });
    Ok(Started::Pull(Box::new(job)))
}

async fn run_pull(
    state: &Arc<AppState>,
    job: Uuid,
    registry: &oci::Registry,
    r: &oci::Reference,
    platform: &oci::Platform,
) -> Result<Image, Fail> {
    let store = &state.containers;
    let found = registry.resolve(r, platform).await?;
    if store.read(|s| s.images.contains_key(&found.digest)) {
        return name_image(state, &found.digest, r).await;
    }
    store.pull_update(&job, |p| {
        p.layers_total = found.layers.len();
        p.bytes_total = found.layers.iter().map(|l| l.blob.size).sum();
    });
    // Every layer of it held until the image that needs it is recorded.
    let mut held: Vec<Pin<'_>> = Vec::new();
    let mut below: Option<Layer> = None;
    for l in &found.layers {
        let (pin, layer, shared) = pull_layer(state, registry, l, below.as_ref()).await?;
        held.push(pin);
        below = Some(layer);
        store.pull_update(&job, |p| {
            p.layers_done += 1;
            p.layers_shared += usize::from(shared);
            p.bytes_done += l.blob.size;
        });
    }
    let image = Image {
        digest: found.digest.clone(),
        index_digest: found.index_digest,
        config_digest: found.config_digest,
        references: Vec::new(),
        layer: below.map(|l| l.id),
        layer_digests: found.layers.into_iter().map(|l| l.blob.digest).collect(),
        platform: found.platform,
        created_at: now(),
        manifest: Some(found.manifest),
        config: found.config,
    };
    store.change(|s| {
        s.images.entry(image.digest.clone()).or_insert(image);
    });
    name_image(state, &found.digest, r).await
}

/// One layer of an image: the one here, or made on top of `below`.
async fn pull_layer<'a>(
    state: &'a Arc<AppState>,
    registry: &oci::Registry,
    l: &oci::Layer,
    below: Option<&Layer>,
) -> Result<(Pin<'a>, Layer, bool), Fail> {
    let store = &state.containers;
    let id = l.chain_id.trim_start_matches("sha256:").to_string();
    let _one = store.work_on(&id).await;
    if let Ok((pin, have)) = store.pin(&id) {
        if have.failed.is_none() && sealed(state, &have).await {
            return Ok((pin, have, true));
        }
        drop(pin);
        if have.kind != Kind::Image {
            return Err(Fail::conflict(format!("layer {id} is here, was not pulled and is not sealed")));
        }
        // Its volume is gone from under the record: made again.
        store.change(|r| r.layers.remove(&id));
    }
    let name = volume_name(Kind::Image, &id);
    let layer = |volume: VolumeId, size_bytes: u64| Layer {
        id: id.clone(),
        kind: Kind::Image,
        volume: volume.0,
        parent: below.map(|b| b.id.clone()),
        fs: FsKind::Ext4.as_str().into(),
        size_bytes,
        created_at: now(),
        diff_id: Some(l.diff_id.clone()),
        labels: BTreeMap::new(),
        failed: None,
    };
    let keep = |layer: Layer| {
        store.change(|r| r.layers.insert(layer.id.clone(), layer));
        store.pin(&id)
    };
    // Sealed under that name before its record was written: named last, so
    // it is whole.
    let found = {
        let vm = state.volume_manager.lock().await;
        let v = vm.named_in(ns(state), &name, None).await.into_iter().find(|v| vm.is_sealed(v));
        v.and_then(|v| vm.get_volume(&v).map(|d| (v, d.capacity_bytes())))
    };
    if let Some((v, size)) = found {
        let (pin, l) = keep(layer(v, size))?;
        return Ok((pin, l, true));
    }

    let bytes = match below {
        Some(b) => b.size_bytes,
        None => image_bytes(state)?,
    };
    let (vol, size) = clone(state, below, (Kind::Image, FsKind::Ext4), bytes, &pending_name()).await?;
    let made = async {
        let dev = device(state, &layer(vol, size)).await?;
        let (tx, rx) = oci::channel();
        let fetch = async { registry.blob(&l.blob.digest, tx).await.map(|_| ()).map_err(Fail::from) };
        let (passed, _) = lay(&dev, rx, fetch).await?;
        if passed.digest != l.blob.digest || passed.size != l.blob.size {
            return Err(Fail::new(502, "registry", format!(
                "layer {}: got {} ({} bytes), not {} bytes of it", l.blob.digest, passed.digest, passed.size, l.blob.size
            )));
        }
        if passed.diff_id != l.diff_id {
            return Err(Fail::new(502, "registry", format!("layer {}: its tar is {}, its image says {}", l.blob.digest, passed.diff_id, l.diff_id)));
        }
        check(&dev).await?;
        drop(dev);
        finish(state, vol, &name).await
    };
    if let Err(e) = made.await {
        let e = Fail { message: format!("layer {}: {}", l.blob.digest, e.message), ..e };
        return Err(undo(state, vol, e).await);
    }
    let (pin, l) = keep(layer(vol, size))?;
    // On disk at once: a pull cut short keeps the layers it finished.
    store.save().await?;
    Ok((pin, l, false))
}

/// Give an image the name it was asked for by; a tag names one image.
async fn name_image(state: &Arc<AppState>, digest: &str, r: &oci::Reference) -> Result<Image, Fail> {
    let store = &state.containers;
    let image = store.change(|s| {
        let name = match (&r.tag, &r.digest) {
            (None, Some(_)) => None,
            _ => Some(oci::Reference { digest: None, ..r.clone() }.to_string()),
        };
        if let Some(n) = &name {
            for i in s.images.values_mut().filter(|i| i.digest != digest) {
                i.references.retain(|x| x != n);
            }
        }
        let i = s.images.get_mut(digest)?;
        if let Some(n) = name.filter(|n| !i.references.contains(n)) {
            i.references.push(n);
        }
        Some(i.clone())
    });
    store.save().await?;
    image.ok_or_else(|| Fail::missing(format!("image {digest} was deleted meanwhile")))
}

/// What a deleted image left.
#[derive(Debug, Serialize)]
pub struct Deleted {
    pub image: String,
    /// Only the name went: the image has others.
    pub untagged: bool,
    pub layers: Vec<String>,
}

/// Delete an image and the layers no one else needs. Asked for by one of its
/// names, only that name goes while it has others.
pub async fn delete_image(state: &Arc<AppState>, key: &str, force: bool) -> Result<Deleted, Fail> {
    let store = &state.containers;
    let i = store.image(key).ok_or_else(|| Fail::missing(format!("no image {key}")))?;
    let by_name = i.references.iter().find(|n| *n == key).cloned();
    let top = store.change(|r| {
        let users: Vec<String> = match &i.layer {
            Some(top) => r.layers.values().filter(|l| l.parent.as_ref() == Some(top) && l.kind != Kind::Image).map(|l| l.id.clone()).collect(),
            None => Vec::new(),
        };
        let rec = r.images.get_mut(&i.digest).ok_or_else(|| Fail::missing(format!("no image {key}")))?;
        if let Some(n) = by_name.filter(|_| rec.references.len() > 1) {
            rec.references.retain(|x| *x != n);
            return Ok(None);
        }
        if !users.is_empty() && !force {
            return Err(Fail::conflict(format!(
                "image {key} is in use by {}: delete them first, or force (its layers stay until they are gone)",
                users.join(", ")
            )));
        }
        r.images.remove(&i.digest);
        Ok(Some(i.layer.clone()))
    })?;
    store.save().await?;
    let untagged = top.is_none();
    let layers = prune(state, top.flatten()).await;
    Ok(Deleted { image: i.digest, untagged, layers })
}

/// Delete pulled layers nothing needs, from `id` down.
async fn prune(state: &Arc<AppState>, mut id: Option<String>) -> Vec<String> {
    let store = &state.containers;
    let mut gone = Vec::new();
    while let Some(i) = id.take() {
        if store.layer(&i).is_none_or(|l| l.kind != Kind::Image) {
            break;
        }
        let _one = store.work_on(&i).await;
        let Ok(l) = store.release(&i) else { break };
        if let Err(e) = drop_volume(state, VolumeId(l.volume)).await {
            tracing::warn!("container storage: layer {i} not deleted: {}", e.message);
            store.change(|r| r.layers.insert(i.clone(), l));
            break;
        }
        gone.push(i);
        id = l.parent;
    }
    if !gone.is_empty() {
        if let Err(e) = store.save().await {
            tracing::warn!("container storage: {}", e.message);
        }
    }
    gone
}

// ------------------------------------------------------------------- layers

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreateRequest {
    /// The caller's id; made when absent. The same request again answers
    /// what the first one made.
    #[serde(default)]
    pub id: Option<String>,
    /// `root` (the default), `layer` or `data`.
    #[serde(default)]
    pub kind: Option<Kind>,
    /// The image to clone, by digest or name…
    #[serde(default)]
    pub image: Option<String>,
    /// …or the sealed layer. Neither: an empty filesystem.
    #[serde(default)]
    pub parent: Option<String>,
    /// At least the image's. A filesystem on a larger volume is grown once it
    /// is mounted (`PUT …/size`).
    #[serde(default)]
    pub size: Option<String>,
    /// `ext4` (the default) or, for a data volume, `xfs`.
    #[serde(default)]
    pub fs: Option<String>,
    #[serde(default)]
    pub owner: Option<Owner>,
    #[serde(default)]
    pub labels: BTreeMap<String, String>,
}

/// Make a root, a writable layer or a data volume. `true` when it was made
/// now.
pub async fn create(state: &Arc<AppState>, req: CreateRequest) -> Result<(Layer, bool), Fail> {
    let store = &state.containers;
    let kind = req.kind.unwrap_or(Kind::Root);
    let id = req.id.clone().unwrap_or_else(new_id);
    if !valid_id(&id) {
        return Err(Fail::bad(format!("id {id:?}: letters, digits, '.', '_' and '-', at most 128")));
    }
    if kind == Kind::Image {
        return Err(Fail::bad("kind image: an image is pulled or committed"));
    }
    let fs = match req.fs.as_deref() {
        None | Some("ext4") => FsKind::Ext4,
        Some("xfs") if kind == Kind::Data => FsKind::Xfs,
        Some("xfs") => return Err(Fail::bad("fs xfs is for data volumes: a layer is unpacked into ext4")),
        Some(o) => return Err(Fail::bad(format!("fs {o:?}: ext4 or xfs"))),
    };
    let parent = match (&req.image, &req.parent) {
        (Some(_), Some(_)) => return Err(Fail::bad("image and parent: one of them")),
        (Some(i), None) => store.image(i).ok_or_else(|| Fail::missing(format!("no image {i}: pull it first")))?.layer,
        (None, p) => p.clone(),
    };
    if kind == Kind::Data && parent.is_some() {
        return Err(Fail::bad("a data volume starts empty: no image, no parent"));
    }
    if state.config.owners.require_on_clone && req.owner.is_none() {
        return Err(Fail::new(422, "owner_required", crate::mgmt::api::usage::OWNERLESS));
    }

    let _one = store.work_on(&id).await;
    if let Some(l) = store.layer(&id) {
        if l.kind != kind || l.parent != parent {
            return Err(Fail::conflict(format!("{id} is here already, and is not that")));
        }
        device(state, &l).await?;
        return Ok((l, false));
    }
    let held = parent.as_deref().map(|p| store.pin(p)).transpose()?;
    let from = held.as_ref().map(|(_, l)| l);
    if let Some(p) = from {
        if !sealed(state, p).await {
            device(state, p).await?;
            return Err(Fail::conflict(format!("layer {} takes writes: seal it, or commit it, and clone that", p.id)));
        }
    }
    let least = match from {
        Some(p) => p.size_bytes,
        None if kind == Kind::Data => 0,
        None => image_bytes(state)?,
    };
    let bytes = match req.size.as_deref() {
        Some(s) => parse_size("size", s)?,
        None => least.max(if kind == Kind::Data { image_bytes(state)? } else { 0 }),
    };
    if bytes < least {
        return Err(Fail::bad(format!("size {bytes}: its image's filesystem is {least} bytes, and does not shrink")));
    }

    let name = volume_name(kind, &id);
    // Made by this request before, and the engine stopped before it was
    // recorded: taken on, never made beside it.
    let before = {
        let vm = state.volume_manager.lock().await;
        let v = vm.named_in(ns(state), &name, None).await.first().copied();
        v.map(|v| (v, vm.parent(&v), vm.is_sealed(&v), vm.get_volume(&v).map(|d| d.capacity_bytes()).unwrap_or(0)))
    };
    let (vol, size) = match before {
        Some((v, p, false, size)) if from.is_some_and(|f| p == Some(VolumeId(f.volume))) => (v, size),
        Some((v, ..)) => return Err(Fail::conflict(format!("a volume named {name} is already here ({}) and is not this surface's", v.0))),
        None if from.is_none() && kind != Kind::Data && bytes > least => {
            // The blank is the image size; the volume, not the filesystem on
            // it, is the size asked.
            let (v, _) = clone(state, None, (kind, fs), least, &name).await?;
            let grown = {
                let mut vm = state.volume_manager.lock().await;
                let later = vm.defer_persists();
                let r = vm.resize_volume(v, bytes).await;
                let _ = later.owed();
                r
            };
            if let Err(e) = grown {
                return Err(undo(state, v, Fail::internal(e.to_string())).await);
            }
            (v, bytes)
        }
        None => clone(state, from, (kind, fs), bytes, &name).await?,
    };
    let owner = req.owner.unwrap_or_else(|| Owner {
        kind: if kind == Kind::Data { "ContainerVolume" } else { "Container" }.into(),
        namespace: String::new(),
        name: id.clone(),
        uid: None,
        container: None,
    });
    let owned = {
        let mut vm = state.volume_manager.lock().await;
        let later = vm.defer_persists();
        let r = vm.set_owner(vol, Some(owner)).await;
        let _ = later.owed();
        r
    };
    if let Err(e) = owned {
        return Err(undo(state, vol, Fail::internal(e.to_string())).await);
    }
    crate::lockwatch::step("settle");
    let l = Layer {
        id: id.clone(),
        kind,
        volume: vol.0,
        parent,
        fs: fs.as_str().into(),
        size_bytes: size,
        created_at: now(),
        diff_id: None,
        labels: req.labels,
        failed: None,
    };
    store.change(|r| r.layers.insert(id.clone(), l.clone()));
    // Side by side: either one alone on disk after a crash is known for what
    // it is (a volume taken on by the same request, a record `missing` its
    // volume).
    let (volume, record) = tokio::join!(VolumeManager::persist_detached_checked(&state.volume_manager), store.save());
    crate::lockwatch::step("records");
    if let Err(e) = volume.map_err(|e| Fail::internal(format!("volume metadata: {e}"))).and(record) {
        store.change(|r| r.layers.remove(&id));
        return Err(undo(state, vol, e).await);
    }
    Ok((l, true))
}

fn get(state: &AppState, id: &str) -> Result<Layer, Fail> {
    state.containers.layer(id).ok_or_else(|| Fail::missing(format!("no layer {id}")))
}

/// The volume to attach, once it is one that can be.
pub fn attachable(state: &AppState, id: &str) -> Result<Layer, Fail> {
    let l = get(state, id)?;
    match &l.failed {
        Some(why) => Err(Fail::conflict(format!("{id} is only to be deleted: {why}"))),
        None => Ok(l),
    }
}

/// Refuse while the volume is served to anything.
async fn idle(state: &AppState, l: &Layer, what: &str) -> Result<(), Fail> {
    let busy = crate::mgmt::api::what_is_serving(state, l.volume).await;
    if busy.is_empty() {
        return Ok(());
    }
    Err(Fail::conflict(format!("{} is not {what} while it is attached ({}): detach it first", l.id, busy.join(", "))))
}

/// Delete a root, a layer or a data volume, and the pulled layers that were
/// kept only for it.
pub async fn delete(state: &Arc<AppState>, id: &str) -> Result<Vec<String>, Fail> {
    let store = &state.containers;
    let parent = {
        let _one = store.work_on(id).await;
        let l = get(state, id)?;
        idle(state, &l, "deleted").await?;
        let l = store.release(id)?;
        if let Err(e) = drop_volume(state, VolumeId(l.volume)).await {
            store.change(|r| r.layers.insert(id.to_string(), l));
            return Err(e);
        }
        store.save().await?;
        l.parent
    };
    Ok(prune(state, parent).await)
}

/// A tar unpacked over a layer, its whiteouts obeyed.
pub struct Diff {
    pub digest: Option<String>,
    pub diff_id: Option<String>,
}

pub async fn apply(
    state: &Arc<AppState>,
    id: &str,
    want: Diff,
    rx: tokio::sync::mpsc::Receiver<Bytes>,
    send: impl Future<Output = Result<(), Fail>>,
) -> Result<Value, Fail> {
    for d in [&want.digest, &want.diff_id].into_iter().flatten() {
        if !oci::valid_digest(d) {
            return Err(Fail::bad(format!("{d:?} is not a sha256 digest")));
        }
    }
    let store = &state.containers;
    let _one = store.work_on(id).await;
    let l = attachable(state, id)?;
    if !matches!(l.kind, Kind::Layer | Kind::Root) || sealed(state, &l).await {
        return Err(Fail::conflict(format!("{id} takes no tar: only a layer or a root that is not sealed does")));
    }
    idle(state, &l, "unpacked into").await?;
    let dev = device(state, &l).await?;
    // Said before the first byte: a caller that goes away, or an engine that
    // stops, leaves a layer nobody takes for whole.
    let failed = |why: Option<String>, diff_id: Option<String>| {
        store.change(|r| {
            if let Some(rec) = r.layers.get_mut(id) {
                rec.failed = why;
                rec.diff_id = diff_id;
            }
        })
    };
    failed(Some("a tar did not go in whole".into()), None);
    store.save().await?;
    let laid = async {
        let (p, report) = lay(&dev, rx, send).await?;
        for (what, want, got) in [("digest", &want.digest, &p.digest), ("diff id", &want.diff_id, &p.diff_id)] {
            if want.as_ref().is_some_and(|w| w != got) {
                return Err(Fail::bad(format!("the {what} is {got}, not {}", want.as_deref().unwrap_or_default())));
            }
        }
        Ok((p, report))
    };
    let laid = laid.await;
    match &laid {
        Ok((p, _)) => failed(None, Some(p.diff_id.clone())),
        Err(e) => failed(Some(format!("a tar did not go in whole: {}", e.message)), None),
    }
    store.save().await?;
    let (p, report) = laid?;
    Ok(json!({ "id": id, "digest": p.digest, "size": p.size, "diff_id": p.diff_id, "tar_bytes": p.tar_bytes, "unpacked": report }))
}

/// Make a written layer one that others are cloned from.
pub async fn seal(state: &Arc<AppState>, id: &str) -> Result<Layer, Fail> {
    let _one = state.containers.work_on(id).await;
    let l = attachable(state, id)?;
    if sealed(state, &l).await {
        return Ok(l);
    }
    if l.kind != Kind::Layer {
        return Err(Fail::conflict(format!("{id} is not a layer: commit it, and what it holds now becomes one")));
    }
    idle(state, &l, "sealed").await?;
    let dev = device(state, &l).await?;
    // Written through a mount since: its journal may still hold something.
    settle_fs(&dev).await?;
    drop(dev);
    let fs = state.volume_manager.lock().await.fs_info(&VolumeId(l.volume)).cloned();
    VolumeManager::seal_volume_detached(&state.volume_manager, VolumeId(l.volume), fs)
        .await
        .map_err(|e| Fail::internal(format!("sealing {id}: {e}")))?;
    Ok(l)
}

/// Replay an unmounted filesystem's journal and check it. Writes to `dev`.
async fn settle_fs(dev: &Arc<dyn BlockDevice>) -> Result<(), Fail> {
    let (report, replayed) = crate::fs::ext4::check_replayed(dev).await.map_err(|e| Fail::internal(e.to_string()))?;
    let mut why = replayed.errors;
    why.extend(crate::fs::ext4::faults(&report));
    if why.is_empty() {
        return Ok(());
    }
    why.truncate(5);
    Err(Fail::internal(format!("the filesystem does not check out: {}", why.join("; "))))
}

/// Grow a root or a data volume, and the ext4 on it when it is mounted here.
pub async fn grow(state: &Arc<AppState>, id: &str, size: &str) -> Result<Value, Fail> {
    let store = &state.containers;
    let _one = store.work_on(id).await;
    let l = attachable(state, id)?;
    let to = parse_size("size", size)?;
    let mut done = crate::mgmt::api::kube::grow_volume(state, VolumeId(l.volume), to)
        .await
        .map_err(|r| Fail::new(r.code.as_u16(), "not_grown", r.message))?;
    // Made larger than its image and mounted only now: the volume is that
    // size already, the filesystem on it not yet.
    let dev = state.ublk_exports.lock().await.device_path(&l.volume.to_string());
    if let Some(dev) = dev.filter(|_| l.fs == "ext4") {
        let fs = tokio::task::spawn_blocking(move || {
            crate::mgmt::ublk_export::reach_now(&dev).map(|(at, reach)| crate::fs::grow::grow_mounted(&reach, &at, to))
        })
        .await
        .map_err(|e| Fail::internal(e.to_string()))?;
        done["filesystem"] = match fs {
            None => json!("not mounted: grown when this is asked again once it is"),
            Some(Ok(s)) => json!(s),
            Some(Err(e)) => return Err(Fail::internal(e)),
        };
    }
    if l.size_bytes != to {
        store.change(|r| {
            if let Some(rec) = r.layers.get_mut(id) {
                rec.size_bytes = to;
            }
        });
        store.save().await?;
    }
    Ok(done)
}

// ------------------------------------------------------------------- commit

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CommitRequest {
    /// The new layer's id; made when absent.
    #[serde(default)]
    pub id: Option<String>,
    /// Make it an image of this name…
    #[serde(default)]
    pub reference: Option<String>,
    /// …with this config (an OCI image config), kept as it is given.
    #[serde(default)]
    pub config: Option<Value>,
    /// Its manifest, when the caller has one: its digest is the image's.
    #[serde(default)]
    pub manifest: Option<String>,
    #[serde(default)]
    pub labels: BTreeMap<String, String>,
}

/// What a commit made.
#[derive(Debug, Serialize)]
pub struct Committed {
    pub layer: Layer,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub image: Option<Image>,
    /// How the filesystem was held for it: `frozen`, `synced`, `unmounted`,
    /// or `crash` (served to another host, which was not asked to stop).
    pub consistency: &'static str,
    /// How long the container's writes waited, in milliseconds.
    pub held_ms: u64,
}

/// What a container's root (or a written layer) holds now, as a new sealed
/// layer beside it, and an image of it when asked. The container runs on.
pub async fn commit(state: &Arc<AppState>, id: &str, req: CommitRequest) -> Result<Committed, Fail> {
    let store = &state.containers;
    let new = req.id.clone().unwrap_or_else(new_id);
    if !valid_id(&new) || new == id {
        return Err(Fail::bad(format!("id {new:?}: a new id, letters, digits, '.', '_' and '-', at most 128")));
    }
    let reference = req.reference.as_deref().map(oci::Reference::parse).transpose()?;
    if reference.as_ref().is_some_and(|r| r.digest.is_some()) {
        return Err(Fail::bad("reference: a name and a tag, no digest (it is made here)"));
    }
    if (reference.is_some() || req.manifest.is_some()) && req.config.is_none() {
        return Err(Fail::bad("an image has a config: send `config` with the reference"));
    }
    let _new = store.work_on(&new).await;
    if store.layer(&new).is_some() {
        return Err(Fail::conflict(format!("{new} is here already")));
    }
    // A pin, not the source's own turn: nothing here changes it.
    let (_pin, from) = store.pin(id)?;
    if let Some(why) = &from.failed {
        return Err(Fail::conflict(format!("{id} is only to be deleted: {why}")));
    }
    if from.fs != "ext4" || !matches!(from.kind, Kind::Root | Kind::Layer) || sealed(state, &from).await {
        return Err(Fail::conflict(format!("{id} is not committed: only a root or a layer that takes writes is")));
    }
    device(state, &from).await?;
    // Held through `from`'s layer below, which the new one stands on too.
    let _below = from.parent.as_deref().map(|p| store.pin(p)).transpose()?;

    let (snap, consistency, held_ms) = snapshot(state, &from).await?;
    let (t0, checked) = (std::time::Instant::now(), AtomicU64::new(0));
    let made = async {
        settle(state, snap, Kind::Layer).await?;
        let dev = state.volume_manager.lock().await.get_volume(&snap).ok_or_else(|| Fail::internal("the snapshot vanished"))?;
        settle_fs(&dev).await?;
        checked.store(t0.elapsed().as_millis() as u64, Ordering::Relaxed);
        let size = dev.capacity_bytes();
        drop(dev);
        finish(state, snap, &volume_name(Kind::Layer, &new)).await?;
        Ok::<u64, Fail>(size)
    };
    let size_bytes = match made.await {
        Ok(s) => s,
        Err(e) => return Err(undo(state, snap, e).await),
    };
    tracing::info!(
        "container storage: {id} committed as {new}: held {held_ms} ms ({consistency}), checked in {} ms, sealed in {} ms",
        checked.load(Ordering::Relaxed),
        t0.elapsed().as_millis() as u64 - checked.load(Ordering::Relaxed)
    );
    let layer = Layer {
        id: new.clone(),
        kind: Kind::Layer,
        volume: snap.0,
        parent: from.parent.clone(),
        fs: from.fs.clone(),
        size_bytes,
        created_at: now(),
        diff_id: None,
        labels: req.labels,
        failed: None,
    };
    store.change(|r| r.layers.insert(new.clone(), layer.clone()));
    let image = match req.config {
        None => None,
        Some(c) => Some(record_image(state, &new, c, req.manifest, reference.as_ref()).await?),
    };
    store.save().await?;
    Ok(Committed { layer, image, consistency, held_ms })
}

/// Record an image over a sealed layer.
async fn record_image(
    state: &Arc<AppState>,
    layer: &str,
    config: Value,
    manifest: Option<String>,
    reference: Option<&oci::Reference>,
) -> Result<Image, Fail> {
    let config = match config {
        // Sent as text, its digest is the text's; as JSON, its compact form's.
        Value::String(s) => s,
        v => v.to_string(),
    };
    let platform: oci::Platform = serde_json::from_str(&config).map_err(|e| Fail::bad(format!("config: {e}")))?;
    let config_digest = oci::sha256(config.as_bytes());
    let digest = manifest.as_ref().map_or_else(|| config_digest.clone(), |m| oci::sha256(m.as_bytes()));
    let image = Image {
        digest: digest.clone(),
        index_digest: None,
        config_digest,
        references: Vec::new(),
        layer: Some(layer.to_string()),
        layer_digests: Vec::new(),
        platform,
        created_at: now(),
        manifest,
        config,
    };
    let taken = state.containers.change(|r| match r.images.get(&digest) {
        Some(have) => have.layer.as_deref() != Some(layer),
        None => {
            r.images.insert(digest.clone(), image.clone());
            false
        }
    });
    if taken {
        return Err(Fail::conflict(format!("image {digest} is here already with another layer (the layer {layer} was made)")));
    }
    match reference {
        Some(r) => name_image(state, &digest, r).await,
        None => Ok(image),
    }
}

/// One moment of a volume something may be writing to, under a pending name.
async fn snapshot(state: &Arc<AppState>, from: &Layer) -> Result<(VolumeId, &'static str, u64), Fail> {
    let id = VolumeId(from.volume);
    let served = !crate::mgmt::api::what_is_serving(state, from.volume).await.is_empty();
    let dev = state.ublk_exports.lock().await.device_path(&from.volume.to_string());
    // Its slot-table entries read before anything is held.
    let pre = VolumeManager::preread_unlocked(&state.volume_manager, id).await.ok();
    let began = std::time::Instant::now();
    let still = match dev {
        None => None,
        Some(dev) => tokio::task::spawn_blocking(move || -> Result<_, String> {
            if crate::mgmt::ublk_export::in_use(&dev).is_none() {
                return Ok(None);
            }
            let (_, reach) = crate::mgmt::ublk_export::reach_now(&dev)
                .ok_or_else(|| format!("{dev} is held and its mount is not seen from here: nothing can be told to write out what it holds"))?;
            crate::fs::freeze::still(&reach).map(Some)
        })
        .await
        .map_err(|e| Fail::internal(e.to_string()))?
        .map_err(Fail::conflict)?,
    };
    let consistency = match &still {
        Some(s) if s.held == crate::fs::freeze::Held::Frozen => "frozen",
        Some(_) => "synced",
        None if served && state.ublk_exports.lock().await.device_path(&from.volume.to_string()).is_none() => "crash",
        None => "unmounted",
    };
    let taken = state.volume_manager.lock().await.create_snapshot_deferred_preread(id, &pending_name(), pre).await;
    let held_ms = if still.is_some() { began.elapsed().as_millis() as u64 } else { 0 };
    if still.is_some() {
        let _ = tokio::task::spawn_blocking(move || drop(still)).await;
    }
    let snap = taken.map_err(|e| Fail::internal(format!("snapshot: {e}")))?;
    let mut vm = state.volume_manager.lock().await;
    let fs = vm.fs_info(&id).cloned();
    let _ = vm.set_fs_info_deferred(snap, fs);
    Ok((snap, consistency, held_ms))
}

// ------------------------------------------------------------------- report

/// What a volume holds: `(allocated, shared with others)`.
async fn held(view: &crate::volume::catalog::Catalog, volume: Uuid) -> Option<(u64, u64, bool)> {
    let h = view.get_volume_handle(&VolumeId(volume))?;
    Some((h.allocated().await, h.shared().await, h.is_sealed()))
}

async fn row(state: &AppState, view: Option<&crate::volume::catalog::Catalog>, l: Layer) -> Value {
    let have = match view {
        Some(v) => held(v, l.volume).await,
        None => None,
    };
    let device = state.ublk_exports.lock().await.device_path(&l.volume.to_string());
    let mut v = json!(l);
    match have {
        Some((allocated, shared, sealed)) => {
            v["allocated_bytes"] = json!(allocated);
            v["own_bytes"] = json!(allocated.saturating_sub(shared));
            v["sealed"] = json!(sealed);
        }
        None => v["missing"] = json!(true),
    }
    v["device"] = json!(device);
    v
}

pub async fn layer_row(state: &AppState, id: &str) -> Result<Value, Fail> {
    let l = get(state, id)?;
    let view = crate::mgmt::namespaces::current_view(state).await;
    Ok(row(state, view.as_deref(), l).await)
}

pub async fn layer_rows(state: &AppState, kind: Option<Kind>) -> Vec<Value> {
    let view = crate::mgmt::namespaces::current_view(state).await;
    let all: Vec<Layer> = state.containers.read(|r| r.layers.values().filter(|l| kind.is_none_or(|k| l.kind == k)).cloned().collect());
    let mut out = Vec::with_capacity(all.len());
    for l in all {
        out.push(row(state, view.as_deref(), l).await);
    }
    out
}

/// An image and the layers under it, bottom first.
pub fn image_json(state: &AppState, i: &Image, whole: bool) -> Value {
    let layers = state.containers.read(|r| {
        let mut out = Vec::new();
        let mut at = i.layer.as_ref();
        while let Some(l) = at.and_then(|id| r.layers.get(id)) {
            out.push(l.id.clone());
            at = l.parent.as_ref();
        }
        out.reverse();
        out
    });
    let mut v = json!(i);
    v["layers"] = json!(layers);
    if !whole {
        if let Some(o) = v.as_object_mut() {
            o.remove("manifest");
            o.remove("config");
        }
    }
    v
}

pub fn images(state: &AppState) -> Vec<Image> {
    state.containers.read(|r| r.images.values().cloned().collect())
}

/// What a runtime's `info` shows.
pub async fn info(state: &AppState) -> Value {
    let ns = ns(state);
    let view = crate::mgmt::namespaces::current_view(state).await;
    let usage = match view.as_deref() {
        Some(v) => crate::mgmt::namespaces::usage(v).await.get(ns).copied().unwrap_or_default(),
        None => Default::default(),
    };
    let quota = state.quotas.lock().unwrap_or_else(|e| e.into_inner()).get(ns);
    let known: std::collections::HashSet<Uuid> = state.containers.read(|r| r.layers.values().map(|l| l.volume).collect());
    let mut unrecorded: Vec<Uuid> = Vec::new();
    if let Some(v) = view.as_deref() {
        for id in v.volume_ids().into_iter().filter(|id| v.namespace(id) == ns && !known.contains(&id.0)) {
            // One being made now is not forgotten.
            if let Some(h) = v.get_volume_handle(&id) {
                if !h.name().await.starts_with(PENDING) {
                    unrecorded.push(id.0);
                }
            }
        }
    }
    let (total, free) = {
        let r = state.slab_registry.read().await;
        r.iter().fold((0u64, 0u64), |(t, f), (_, s)| (t + s.total_slots() * s.slot_size(), f + s.free_slots() * s.slot_size()))
    };
    let count = |k: Kind| state.containers.read(|r| r.layers.values().filter(|l| l.kind == k).count());
    let ublk = state.config.management.ublk_transport && Path::new("/dev/ublk-control").exists();
    json!({
        "driver": "stormblock",
        "version": env!("CARGO_PKG_VERSION"),
        "filesystem": "ext4",
        "data_filesystems": ["ext4", "xfs"],
        "transport": if ublk { "ublk" } else { "nvme_tcp" },
        "namespace": ns,
        "store": state.config.containers.store,
        "image_size_bytes": image_bytes(state).ok(),
        "images": state.containers.read(|r| r.images.len()),
        "layers": { "image": count(Kind::Image), "layer": count(Kind::Layer), "root": count(Kind::Root), "data": count(Kind::Data) },
        "usage": usage,
        "quota": quota,
        "pool": { "total_bytes": total, "free_bytes": free },
        // Volumes of the namespace no record names: an engine that stopped
        // between making one and writing it down.
        "unrecorded": unrecorded,
    })
}

/// At start: what a stop cut short is not left half made.
pub async fn resume(state: &Arc<AppState>) {
    let left: Vec<VolumeId> = {
        let vm = state.volume_manager.lock().await;
        let mut out = Vec::new();
        for id in vm.volume_ids() {
            if vm.namespace(&id) != ns(state) && !matches!(vm.namespace(&id), crate::volume::metadata::DEFAULT_NAMESPACE) {
                continue;
            }
            if let Some(h) = vm.get_volume_handle(&id) {
                if h.name().await.starts_with(PENDING) {
                    out.push(id);
                }
            }
        }
        out
    };
    let known: std::collections::HashSet<Uuid> = state.containers.read(|r| r.layers.values().map(|l| l.volume).collect());
    for id in left.into_iter().filter(|id| !known.contains(&id.0)) {
        match drop_volume(state, id).await {
            Ok(()) => tracing::info!("container storage: {} was not finished before the restart; deleted", id.0),
            Err(e) => tracing::warn!("container storage: {}", e.message),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mgmt::config::ContainersSection;

    fn section(store: &Path, size: Option<&str>) -> ContainersSection {
        ContainersSection { store: Some(store.display().to_string()), store_size: size.map(String::from), ..Default::default() }
    }

    fn layer(id: &str, parent: Option<&str>) -> Layer {
        Layer {
            id: id.into(),
            kind: Kind::Image,
            volume: Uuid::new_v4(),
            parent: parent.map(String::from),
            fs: "ext4".into(),
            size_bytes: 1,
            created_at: 1,
            diff_id: None,
            labels: BTreeMap::new(),
            failed: None,
        }
    }

    #[test]
    fn ids() {
        for ok in ["a", "web-1", "a.b_c", &"f".repeat(64)] {
            assert!(valid_id(ok), "{ok}");
        }
        for bad in ["", ".", "..", "-a", "a/b", "a b", &"f".repeat(129)] {
            assert!(!valid_id(bad), "{bad}");
        }
    }

    #[tokio::test]
    async fn a_store_file_is_made_once_and_opened_after() {
        let dir = tempfile::TempDir::new().unwrap();
        let p = dir.path().join("sub/containers.img");
        let cfg = section(&p, Some("1G"));
        assert_eq!(open_store(&cfg).await.unwrap(), cfg.store);
        assert_eq!(std::fs::metadata(&p).unwrap().len(), 1 << 30);
        let dev = crate::drive::open_path(cfg.store.as_ref().unwrap(), false).await.unwrap();
        let first = crate::drive::discover::slabs_in_partitions_why(&dev).await.0;
        assert_eq!(first.len(), 1);
        open_store(&cfg).await.unwrap();
        let again = crate::drive::discover::slabs_in_partitions_why(&dev).await.0;
        assert_eq!(first[0].slab.slab_id(), again[0].slab.slab_id(), "opened, not made again");
    }

    #[tokio::test]
    async fn a_store_that_holds_something_is_left_alone() {
        let dir = tempfile::TempDir::new().unwrap();
        let p = dir.path().join("used.img");
        let mut was = vec![0u8; 8 << 20];
        was[1080] = 0x53; // an ext4 superblock's magic
        was[1081] = 0xef;
        std::fs::write(&p, &was).unwrap();
        let e = open_store(&section(&p, None)).await.unwrap_err().to_string();
        assert!(e.contains("nothing was written"), "{e}");
        assert!(std::fs::read(&p).unwrap() == was);
        // No room for it: nothing made.
        let p = dir.path().join("huge.img");
        assert!(open_store(&section(&p, Some("4000000G"))).await.is_err());
        assert!(!p.exists());
        // A device that is not there is not made as a file.
        assert!(open_store(&section(Path::new("/dev/no-such-disk"), None)).await.is_err());
    }

    #[tokio::test]
    async fn records_are_kept_and_an_unreadable_file_is_set_aside() {
        let dir = tempfile::TempDir::new().unwrap();
        let s = Store::load(Some(dir.path()));
        s.change(|r| r.layers.insert("a".into(), layer("a", None)));
        s.save().await.unwrap();
        assert!(Store::load(Some(dir.path())).layer("a").is_some());
        std::fs::write(dir.path().join(FILE), "{ not json").unwrap();
        assert!(Store::load(Some(dir.path())).layer("a").is_none());
        let aside = std::fs::read_dir(dir.path()).unwrap().filter(|e| {
            e.as_ref().unwrap().file_name().to_string_lossy().contains("unreadable")
        });
        assert_eq!(aside.count(), 1);
    }

    #[test]
    fn a_layer_something_stands_on_is_not_released() {
        let s = Store::load(None);
        s.change(|r| {
            r.layers.insert("a".into(), layer("a", None));
            r.layers.insert("b".into(), layer("b", Some("a")));
        });
        assert_eq!(s.release("a").unwrap_err().status, 409);
        let pin = s.pin("b").unwrap();
        assert_eq!(s.release("b").unwrap_err().status, 409, "held");
        drop(pin);
        s.release("b").unwrap();
        s.release("a").unwrap();
        assert_eq!(s.release("a").unwrap_err().status, 404);
    }
}
