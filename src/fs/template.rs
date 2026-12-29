//! Preformatted filesystem templates — mkfs once, clone forever.
//!
//! Format an empty filesystem into a volume, seal it as a snapshot, and every
//! consumer that needs a fresh filesystem gets a copy-on-write clone instead
//! of running mkfs. A clone starts at near-zero allocation and shares the
//! template's extents, so provisioning costs a snapshot rather than a format.
//!
//! Measured from the other side of the wire: formatting a 256 MiB ext4 over
//! NVMe/TCP takes ~20s (and took over 10 minutes before write pipelining).
//! Cloning a sealed template is effectively instant. For a consumer
//! provisioning volumes on a critical path — a pod start, a VM boot — that is
//! the whole difference.
//!
//! # Why this lives in the engine
//!
//! Formatting locally is memory-and-disk writes; formatting from a consumer is
//! the same work over a network transport, plus an attach and a detach. And
//! the consumer list is not one platform: RouterOS containers want journal-less
//! ext4, StormOS wants its own root layout, Proxmox VMs want disk images,
//! microVMs want a raw rootfs, x86 hosts want a journal. A packaging profile
//! should carry platform *choices*, not platform-independent capabilities.
//!
//! One piece can only live here: a **fresh filesystem UUID stamped at clone
//! time**. Every layer above clones *through* the engine, so a UUID stamped
//! anywhere else leaves clones sharing identity (stormblockmk#12).
//!
//! # Lifecycle
//!
//! ```text
//! create ──► format ──► seal ──► clone (from_template)
//! ```
//!
//! [`create`] does all of the first three in one call when `format_in_core` is
//! set, which is the normal path. The two-phase form — create a raw volume, let
//! an initiator format it over an export, then [`seal`] — stays available for
//! filesystems this engine cannot write itself.
//!
//! [`seal`] is the guard: it refuses a filesystem whose superblock is not in a
//! state a consumer can mount read-write. Checking only `VALID_FS` is what let
//! a template with `ERROR_FS` set and `RECOVER` pending seal cleanly, then fail
//! days later inside a container as `Read-only file system`
//! (stormblock-registry#10).

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::drive::slab::SlabRole;
use crate::volume::{VolumeId, VolumeManager};

use super::ext4;
use super::xfs;
use super::files::{self, SeedFile};

/// The volume manager, shared. Every entry point here locks it for as short a
/// window as the operation allows and **never across a format or a check** —
/// that is what lets many templates be built at once rather than one at a time.
pub type VmLock = crate::lockwatch::TrackedMutex<VolumeManager>;
/// The template store, shared.
pub type StoreLock = tokio::sync::Mutex<TemplateStore>;

pub const TEMPLATES_FILE: &str = "fstemplates.json";

/// Filesystems this engine can lay down itself.
///
/// One formatter writes the three ext kinds; the kind only decides which
/// features are turned on over the common base, exactly as `mke2fs -t` does.
/// XFS is a formatter of its own (`mkfs-xfs`, #147). A local enum rather than
/// the formatters' own so the persisted store owns its encoding.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum FsKind {
    Ext2,
    Ext3,
    #[default]
    Ext4,
    Xfs,
}

impl FsKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            FsKind::Ext2 => "ext2",
            FsKind::Ext3 => "ext3",
            FsKind::Ext4 => "ext4",
            FsKind::Xfs => "xfs",
        }
    }

    /// The ext formatter's profile. XFS has none; it is formatted by
    /// [`xfs::format`] and never asks.
    pub fn profile(&self) -> ext4::FsProfile {
        match self {
            FsKind::Ext2 => ext4::FsProfile::Ext2,
            FsKind::Ext3 => ext4::FsProfile::Ext3,
            FsKind::Ext4 | FsKind::Xfs => ext4::FsProfile::Ext4,
        }
    }

    pub fn is_xfs(&self) -> bool {
        matches!(self, FsKind::Xfs)
    }
}

impl std::str::FromStr for FsKind {
    type Err = String;

    fn from_str(s: &str) -> std::result::Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "ext2" => Ok(FsKind::Ext2),
            "ext3" => Ok(FsKind::Ext3),
            "ext4" => Ok(FsKind::Ext4),
            "xfs" => Ok(FsKind::Xfs),
            other => Err(format!(
                "unsupported filesystem '{other}' (this engine writes ext2, ext3, ext4 and xfs)"
            )),
        }
    }
}

impl std::fmt::Display for FsKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TemplateState {
    /// A raw volume waiting for something to lay a filesystem down on it.
    AwaitingFormat,
    /// A raw volume that is *already* a filesystem, because it was cloned
    /// from a parent template, waiting for its own content before it is
    /// sealed. There is nothing to format — that work was done once, in the
    /// parent — so this is a distinct state rather than a flavour of
    /// `AwaitingFormat`.
    AwaitingSeed,
    /// Sealed: `sealed_volume_id` is a clean snapshot, safe to clone.
    Ready,
}

impl TemplateState {
    pub fn as_str(&self) -> &'static str {
        match self {
            TemplateState::AwaitingFormat => "awaiting_format",
            TemplateState::AwaitingSeed => "awaiting_seed",
            TemplateState::Ready => "ready",
        }
    }
}

/// What to build.
#[derive(Debug, Clone)]
pub struct TemplateSpec {
    pub name: String,
    pub fs: FsKind,
    pub size_bytes: u64,
    /// Journal on or off — **per template, not a build-time default**.
    /// `None` follows the filesystem kind (ext4 and ext3 have one, ext2 does
    /// not). RouterOS cannot replay a journal, so one that ever goes dirty
    /// there leaves the filesystem read-only permanently; a Linux host or a VM
    /// wants the crash consistency. Both variants coexist, told apart by name.
    pub journal: Option<bool>,
    /// Filesystem label baked into the template. Clones inherit it unless the
    /// clone asks for its own.
    pub label: String,
    /// A `mke2fs -O`-style feature list applied over the kind's defaults, e.g.
    /// `"^64bit"` or `"^metadata_csum,^flex_bg"` for a consumer that predates
    /// them. The engine's own vocabulary is the one every consumer already
    /// speaks, so it is passed through rather than re-invented as flags.
    pub features: Option<String>,
    /// Files written into the filesystem before it is sealed, so every clone
    /// inherits them for free — a skeleton `/etc`, a kernel cmdline, the
    /// `boot.toml` an initramfs reads. Written in userspace, with no mount.
    ///
    /// Only meaningful with `format_in_core`.
    pub seed: Vec<SeedFile>,
    /// Format and seal in this process. False leaves the template in
    /// `awaiting_format` for an initiator to format over an export.
    pub format_in_core: bool,
    /// Build this template's filesystem *from* another template's, rather
    /// than from a blank volume — `FROM` in the sense a container build means
    /// it.
    ///
    /// The raw volume becomes a copy-on-write clone of the parent's sealed
    /// snapshot, so it arrives already formatted and already carrying the
    /// parent's contents. Every block the parent contributed is then *shared*
    /// rather than stored a second time: snapshots clone an extent map and
    /// raise a refcount, so a runtime that five images have in common costs
    /// one copy, not five.
    ///
    /// The filesystem's shape is the parent's — kind, journal, features, block
    /// layout — because it *is* the parent's filesystem. Only `size_bytes` may
    /// differ, and only upwards.
    pub parent: Option<String>,
    /// How the template — and therefore every clone taken from it — is
    /// protected. A golden mirrored two ways hands out clones whose shared
    /// extents already have two legs and whose writes get two.
    pub redundancy: crate::volume::RedundancyPolicy,
    /// Which half of the node's storage the template lives in. Its clones
    /// stay in the same half, so a template for claims must be `Data`: a
    /// claim shares its template's unwritten extents, and the system half is
    /// replaced by every install. `None` asks the node, which is the system
    /// half where there is one.
    pub role: Option<crate::drive::slab::SlabRole>,
}

impl TemplateSpec {
    pub fn new(name: impl Into<String>, size_bytes: u64) -> Self {
        TemplateSpec {
            name: name.into(),
            fs: FsKind::Ext4,
            size_bytes,
            journal: None,
            label: String::new(),
            features: None,
            seed: Vec::new(),
            format_in_core: true,
            parent: None,
            redundancy: Default::default(),
            role: None,
        }
    }

    /// Build this template on top of another — `FROM`, in a container build's
    /// sense. The parent's filesystem is inherited rather than rebuilt, and
    /// its blocks are shared rather than copied.
    pub fn from_parent(mut self, parent: impl Into<String>) -> Self {
        self.parent = Some(parent.into());
        // There is nothing to format: the filesystem arrives with the clone.
        self.format_in_core = false;
        self
    }
}

/// A clone minted ahead of time and waiting to be claimed — **retired** (#137).
///
/// #55 kept one per sealed template because minting was believed to cost
/// seconds. It costs a snapshot (sub-millisecond), one superblock write and a
/// flush; the per-clone fsck went too, since a sealed blank was checked when
/// it was sealed and cannot change. So a claim mints inline, and nothing on a
/// node is a volume nobody asked for. Kept only so a store written before
/// #137 still reads, and so [`retire_standing`] can delete what it names.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StandingClone {
    pub volume_id: Uuid,
    /// The identity stamped when it was minted. A claimer never shares the
    /// template's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fs_uuid: Option<Uuid>,
    pub size_bytes: u64,
    /// Whether it was checked when it was minted, so a claim does not have to.
    #[serde(default)]
    pub verified: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FsTemplate {
    pub id: Uuid,
    pub name: String,
    pub fs: FsKind,
    pub size_bytes: u64,
    /// Whether the filesystem carries a journal, as built.
    #[serde(default)]
    pub journal: bool,
    #[serde(default)]
    pub label: String,
    /// The `-O` list this template was built with, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub features: Option<String>,
    /// Whether the filesystem uses 64-bit block numbers, as built.
    #[serde(default)]
    pub sixty_four_bit: bool,
    /// Whether it carries `metadata_csum`, and the seed that keeps a
    /// clone-time UUID stamp a single superblock write.
    #[serde(default)]
    pub metadata_csum: bool,
    #[serde(default)]
    pub csum_seed: bool,
    /// The UUID the template itself carries. Clones never keep it.
    #[serde(default)]
    pub fs_uuid: Option<Uuid>,
    pub state: TemplateState,
    /// The scratch volume that gets formatted, while it still exists.
    ///
    /// [`seal`] drops it: once the snapshot is taken, the sealed volume holds
    /// every extent (copy-on-write refcounts, so the snapshot does not depend
    /// on its origin) and the scratch copy is pure cost. Keeping it is what
    /// left 94 `-raw` volumes against 17 templates on one node (#47).
    #[serde(default)]
    pub raw_volume_id: Option<Uuid>,
    /// The clean snapshot clones descend from. Set at seal.
    pub sealed_volume_id: Option<Uuid>,
    /// How many clones have been minted from it.
    #[serde(default)]
    pub clones: u64,
    /// Paths seeded into the filesystem before sealing, for the record. The
    /// contents live in the filesystem, not here.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub seeded: Vec<String>,
    /// The clone #55 kept standing by, read from a store written before #137
    /// so [`retire_standing`] can delete it. Never written again.
    #[serde(default, skip_serializing)]
    pub standing: Option<StandingClone>,
    /// The engine is laying this template's filesystem down itself (#141).
    ///
    /// Persisted, because the format outlives nothing it should not: an
    /// engine that stops mid-format finds this at startup and finishes the
    /// job ([`resume_formats`]) rather than leaving a template in
    /// `awaiting_format` that no caller will ever format — which is what a
    /// 1 TiB class blank did when the claim that minted it gave up waiting.
    /// Unset for a template waiting on an external formatter.
    #[serde(default)]
    pub formatting: bool,
    /// The template this one was built `FROM`, if any.
    ///
    /// Recorded for lineage, not for reads: a snapshot owns a complete extent
    /// map of its own, so nothing about reading this template's filesystem
    /// goes through its parent. Deleting the parent is safe for the same
    /// reason — the blocks are refcounted, not borrowed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_id: Option<Uuid>,
}

impl FsTemplate {
    /// The volume clones are taken from — the sealed snapshot, never the raw
    /// volume (which may still be attached and changing).
    pub fn clone_source(&self) -> Option<VolumeId> {
        self.sealed_volume_id.map(VolumeId)
    }

    /// Every volume this template owns. Deleting the template must account for
    /// all of them — a template whose entry goes away while its volumes stay is
    /// space nothing can name afterwards (#47).
    pub fn volumes(&self) -> Vec<VolumeId> {
        [
            self.sealed_volume_id,
            self.raw_volume_id,
            self.standing.as_ref().map(|s| s.volume_id),
        ]
        .into_iter()
        .flatten()
        .map(VolumeId)
        .collect()
    }

    pub fn json(&self) -> serde_json::Value {
        serde_json::json!({
            "id": self.id,
            "name": self.name,
            "fs": self.fs.as_str(),
            "size_bytes": self.size_bytes,
            "journal": self.journal,
            "features": self.features,
            "64bit": self.sixty_four_bit,
            "metadata_csum": self.metadata_csum,
            "metadata_csum_seed": self.csum_seed,
            "label": self.label,
            "fs_uuid": self.fs_uuid,
            // `formatting` or `ready`, nothing else (#663): a template is its
            // sealed volume, so one whose volume is gone is gone (minted again,
            // or re-found), never listed `broken`.
            "state": self.state.as_str(),
            "formatting": self.formatting,
            "raw_volume_id": self.raw_volume_id,
            "sealed_volume_id": self.sealed_volume_id,
            "clones": self.clones,
            "seeded": self.seeded,
            // Lineage, so a consumer can ask what was built on what. Without
            // it a template's parent is knowable only to the engine, and
            // "rebuild everything that sits on this base" is not a question
            // anything outside can answer.
            "parent_id": self.parent_id,
        })
    }
}

impl FsTemplate {
    /// What this template says about its filesystem, in the shape the volume
    /// record keeps (#76).
    pub fn fs_info(&self) -> crate::volume::FsInfo {
        crate::volume::FsInfo {
            kind: self.fs.as_str().to_string(),
            journal: self.journal,
            features: self.features.clone(),
            sixty_four_bit: self.sixty_four_bit,
            metadata_csum: self.metadata_csum,
            csum_seed: self.csum_seed,
            label: self.label.clone(),
            uuid: self.fs_uuid,
        }
    }
}

/// Errors the template lifecycle raises. Each maps to one HTTP status, so the
/// API layer never has to guess from a string.
#[derive(Debug)]
pub enum TemplateError {
    /// The name is already taken.
    Exists(String),
    NotFound(String),
    /// Wrong state for the operation (sealing a sealed template, cloning an
    /// unsealed one, purging one with descendants).
    Conflict(String),
    /// A volume that had to be thrown away could not be, so it is still there
    /// under a name the caller chose. Carries the id, because that is the only
    /// way anyone can clean it up: a clone is created under the *caller's* name
    /// (`pvc-web-1`, not `fstemplate-…`), so a leaked one is indistinguishable
    /// by name from a live consumer volume and no sweeper can safely find it
    /// (#48).
    Leaked { volume_id: Uuid, message: String },
    /// The filesystem on the volume is not in a state a consumer can mount.
    NotSealable(String),
    Invalid(String),
    Internal(String),
}

impl std::fmt::Display for TemplateError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            TemplateError::Exists(m) => write!(f, "{m}"),
            TemplateError::NotFound(m) => write!(f, "{m}"),
            TemplateError::Conflict(m) => write!(f, "{m}"),
            TemplateError::NotSealable(m) => write!(f, "{m}"),
            TemplateError::Invalid(m) => write!(f, "{m}"),
            TemplateError::Internal(m) => write!(f, "{m}"),
            TemplateError::Leaked { volume_id, message } => {
                write!(f, "{message}; volume {volume_id} is leaked")
            }
        }
    }
}

impl std::error::Error for TemplateError {}

type Result<T> = std::result::Result<T, TemplateError>;

/// Templates on disk, so a restart does not lose what has been formatted.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TemplateStore {
    pub version: u32,
    pub templates: Vec<FsTemplate>,
    #[serde(skip)]
    path: Option<PathBuf>,
}

impl Default for TemplateStore {
    fn default() -> Self {
        TemplateStore { version: 1, templates: Vec::new(), path: None }
    }
}

impl TemplateStore {
    /// In-memory only — nothing survives a restart. Used by tests and by a
    /// node running without `--data-dir`.
    pub fn in_memory() -> Self {
        TemplateStore::default()
    }

    pub fn load(data_dir: &Path) -> Self {
        let path = data_dir.join(TEMPLATES_FILE);
        match std::fs::read_to_string(&path) {
            Ok(raw) => match serde_json::from_str::<TemplateStore>(&raw) {
                Ok(mut s) => {
                    s.path = Some(path);
                    s
                }
                Err(e) => {
                    // Keep the bad file: a hand-inspectable corrupt store beats
                    // one that was silently overwritten.
                    let bak = path.with_extension("json.corrupt");
                    tracing::error!(
                        "corrupt {} ({e}) — preserved as {}",
                        path.display(),
                        bak.display()
                    );
                    let _ = std::fs::rename(&path, &bak);
                    TemplateStore { version: 1, templates: Vec::new(), path: Some(path) }
                }
            },
            Err(_) => TemplateStore { version: 1, templates: Vec::new(), path: Some(path) },
        }
    }

    pub fn get(&self, id: &Uuid) -> Option<&FsTemplate> {
        self.templates.iter().find(|t| &t.id == id)
    }

    pub fn get_mut(&mut self, id: &Uuid) -> Option<&mut FsTemplate> {
        self.templates.iter_mut().find(|t| &t.id == id)
    }

    /// Look up by id, or by name for callers that only know `ext4-nojournal`.
    pub fn find(&self, key: &str) -> Option<&FsTemplate> {
        key.parse::<Uuid>()
            .ok()
            .and_then(|id| self.get(&id))
            .or_else(|| self.templates.iter().find(|t| t.name == key))
    }

    pub fn by_name(&self, name: &str) -> Option<&FsTemplate> {
        self.templates.iter().find(|t| t.name == name)
    }

    pub fn insert(&mut self, t: FsTemplate) {
        self.templates.push(t);
    }

    pub fn remove(&mut self, id: &Uuid) -> Option<FsTemplate> {
        let idx = self.templates.iter().position(|t| &t.id == id)?;
        Some(self.templates.remove(idx))
    }

    pub fn persist(&self) {
        let path = match &self.path {
            Some(p) => p,
            None => return,
        };
        let bytes = match serde_json::to_vec_pretty(self) {
            Ok(b) => b,
            Err(e) => {
                tracing::warn!("failed to serialize fstemplates: {e}");
                return;
            }
        };
        let tmp = path.with_extension("json.tmp");
        if std::fs::write(&tmp, bytes)
            .and_then(|_| std::fs::rename(&tmp, path))
            .is_err()
        {
            tracing::warn!("failed to persist fstemplates to {}", path.display());
        }
    }
}

/// Throw away a volume the caller must not be handed, and say so truthfully.
///
/// The whole point is the return value. Discarding used to be `let _ = …`, so
/// when the delete failed the volume survived and the caller was told, in as
/// many words, that it had been discarded (#48). That is not a hypothetical
/// failure: `delete_volume` releases slots best-effort and still reports the
/// ones it could not release (#37).
///
/// Retried once, because most of those failure modes are transient-ish and a
/// second attempt costs nothing next to a volume nobody can ever find again.
async fn discard(vm: &VmLock, id: VolumeId) -> std::result::Result<(), String> {
    let first = match vm.lock().await.delete_volume(id).await {
        Ok(()) => return Ok(()),
        Err(e) => e.to_string(),
    };
    match vm.lock().await.delete_volume(id).await {
        Ok(()) => {
            tracing::warn!("discarding volume {id} succeeded on the second attempt (first: {first})");
            Ok(())
        }
        // A volume that is already gone is discarded, whatever the first error
        // said — this is the retry finding the state it wanted.
        Err(crate::volume::VolumeError::VolumeNotFound(_)) => Ok(()),
        Err(second) => Err(format!("{first} (retry: {second})")),
    }
}

/// Discard a volume, folding a failed discard into the error the caller gets.
///
/// `context` says what went wrong first; the caller is never told the volume
/// was thrown away unless it actually was.
async fn discard_or_report(vm: &VmLock, id: VolumeId, context: String) -> TemplateError {
    match discard(vm, id).await {
        Ok(()) => TemplateError::Internal(format!("{context} — the volume was discarded")),
        Err(why) => {
            tracing::error!(
                volume = %id,
                "{context} — and it could NOT be discarded: {why}. The volume is leaked and \
                 carries a caller-chosen name, so nothing can find it automatically."
            );
            TemplateError::Leaked {
                volume_id: id.0,
                message: format!("{context} — and it could NOT be discarded: {why}"),
            }
        }
    }
}

/// Undo a half-built template: forget it, and delete every volume it made.
///
/// Every failure inside [`create`] goes through here. A create that does not
/// produce a usable template must leave nothing behind, because the caller's
/// next move is to try the same name again — and each attempt that leaves its
/// volumes standing costs the node two more of them for good (#47).
async fn rollback(vm: &VmLock, store: &StoreLock, id: &Uuid) {
    let volumes = {
        let mut s = store.lock().await;
        let volumes = s.get(id).map(|t| t.volumes()).unwrap_or_default();
        s.remove(id);
        s.persist();
        volumes
    };
    let mut m = vm.lock().await;
    for vol in volumes {
        if let Err(e) = m.delete_volume(vol).await {
            tracing::warn!("rolling back template {id}: volume {vol} not deleted: {e}");
        }
    }
}

/// Create a template: a volume, a filesystem on it, and a sealed snapshot.
///
/// With `format_in_core` the whole lifecycle runs here and the returned
/// template is `Ready`. Without it, only the raw volume is created and the
/// caller must format it (over an export) and then call [`seal`].
pub async fn create(
    vm: &VmLock,
    store: &StoreLock,
    spec: &TemplateSpec,
) -> Result<FsTemplate> {
    if spec.name.trim().is_empty() {
        return Err(TemplateError::Invalid("name must not be empty".to_string()));
    }
    if spec.size_bytes == 0 {
        return Err(TemplateError::Invalid("size_bytes must be > 0".to_string()));
    }
    if store.lock().await.by_name(&spec.name).is_some() {
        return Err(TemplateError::Exists(format!("fstemplate {} already exists", spec.name)));
    }
    if spec.fs.is_xfs() && spec.parent.is_none() {
        xfs_spec_ok(spec)?;
    }

    // `FROM` a parent, or from nothing.
    //
    // With a parent the raw volume is a copy-on-write clone of the parent's
    // sealed snapshot, which means it is already a filesystem: there is
    // nothing to mkfs, and the blocks the parent contributed are shared
    // rather than written again. Without one it is a blank volume that
    // something still has to format.
    let parent = match spec.parent.as_deref() {
        None => None,
        Some(key) => {
            let p = store
                .lock()
                .await
                .find(key)
                .cloned()
                .ok_or_else(|| TemplateError::NotFound(format!("parent fstemplate {key} not found")))?;
            if p.state != TemplateState::Ready {
                return Err(TemplateError::Conflict(format!(
                    "parent fstemplate {} is {} — seal it before building on it",
                    p.name,
                    p.state.as_str()
                )));
            }
            if spec.format_in_core {
                // Formatting over a parent would erase the very thing the
                // parent was for. Refuse rather than silently pick one.
                return Err(TemplateError::Invalid(
                    "format_in_core cannot be combined with parent: the parent's filesystem                      is the filesystem"
                        .to_string(),
                ));
            }
            if spec.size_bytes < p.size_bytes {
                return Err(TemplateError::Invalid(format!(
                    "size_bytes {} is smaller than parent {} ({}); a filesystem cannot be                      shrunk into a smaller volume",
                    spec.size_bytes, p.name, p.size_bytes
                )));
            }
            Some(p)
        }
    };

    let raw = match &parent {
        None => vm
            .lock()
            .await
            .create_volume_with(
                &format!("fstemplate-{}-raw", spec.name),
                spec.size_bytes,
                match spec.role {
                    Some(role) => crate::volume::CreateOptions::redundant(spec.redundancy.clone())
                        .in_role(role),
                    None => crate::volume::CreateOptions::redundant(spec.redundancy.clone()),
                },
            )
            .await
            .map_err(|e| TemplateError::Internal(format!("creating template volume: {e}")))?,
        Some(p) => {
            let source = p.clone_source().ok_or_else(|| {
                TemplateError::Internal(format!("parent {} has no sealed snapshot", p.name))
            })?;
            let mut m = vm.lock().await;
            let id = m
                .create_snapshot(source, &format!("fstemplate-{}-raw", spec.name))
                .await
                .map_err(|e| TemplateError::Internal(format!("cloning parent {}: {e}", p.name)))?;
            if spec.size_bytes > p.size_bytes {
                m.resize_volume(id, spec.size_bytes).await.map_err(|e| {
                    TemplateError::Internal(format!("growing template volume: {e}"))
                })?;
            }
            drop(m);

            // Give it an identity of its own, now, before anything is written
            // to it and long before it is sealed.
            //
            // The clone arrives carrying the parent's filesystem UUID, so two
            // templates built on one parent would otherwise both claim it —
            // and with `metadata_csum` the UUID is the seed for every checksum
            // in the filesystem, so stamping it later means rewriting all of
            // them. `metadata_csum_seed` is what makes doing it here a single
            // superblock write instead.
            let dev = vm
                .lock()
                .await
                .get_volume(&id)
                .ok_or_else(|| TemplateError::Internal("cloned volume vanished".to_string()))?;
            let fresh = Uuid::new_v4();
            if let Err(e) = stamp_fs_uuid(p.fs.as_str(), &dev, fresh, true).await {
                drop(dev);
                let _ = discard(vm, id).await;
                return Err(TemplateError::Internal(format!(
                    "stamping a fresh uuid on the clone of {}: {e}",
                    p.name
                )));
            }
            drop(dev);
            id
        }
    };

    // A template built on a parent *is* the parent's filesystem, so its shape
    // is inherited rather than restated: asking for ext2-with-no-journal on
    // top of an ext4 parent describes a filesystem that does not exist.
    let template = FsTemplate {
        standing: None,
        formatting: spec.format_in_core,
        id: Uuid::new_v4(),
        name: spec.name.clone(),
        fs: parent.as_ref().map(|p| p.fs).unwrap_or(spec.fs),
        size_bytes: spec.size_bytes,
        journal: match &parent {
            Some(p) => p.journal,
            // XFS always has a log.
            None => spec.fs.is_xfs() || spec.journal.unwrap_or(spec.fs != FsKind::Ext2),
        },
        label: match &parent {
            Some(p) if spec.label.is_empty() => p.label.clone(),
            _ => spec.label.clone(),
        },
        features: match &parent {
            Some(p) => p.features.clone(),
            None => spec.features.clone(),
        },
        sixty_four_bit: parent.as_ref().map(|p| p.sixty_four_bit).unwrap_or(false),
        metadata_csum: parent.as_ref().map(|p| p.metadata_csum).unwrap_or(false),
        csum_seed: parent.as_ref().map(|p| p.csum_seed).unwrap_or(false),
        // The clone carries the parent's filesystem UUID until something
        // stamps it. Two templates off one parent must not keep sharing it,
        // so `seal` gives this one an identity of its own.
        // Set below for a parent-built template, which was stamped at
        // creation; `seal` re-reads it off the filesystem either way.
        fs_uuid: None,
        state: match &parent {
            Some(_) => TemplateState::AwaitingSeed,
            None => TemplateState::AwaitingFormat,
        },
        raw_volume_id: Some(raw.0),
        sealed_volume_id: None,
        clones: 0,
        seeded: spec.seed.iter().map(|f| f.path.clone()).collect(),
        parent_id: parent.as_ref().map(|p| p.id),
    };

    // Claim the name before the long part. Two creates racing on one name
    // must not both format; the loser gives its volume straight back.
    {
        let mut s = store.lock().await;
        if s.by_name(&spec.name).is_some() {
            drop(s);
            // The loser gives its volume back — and if it cannot, that is the
            // error the caller gets, rather than a tidy "already exists" over
            // a volume nobody will ever look for.
            if let Err(why) = discard(vm, raw).await {
                tracing::error!(volume = %raw, "lost a race for the name {} and could not give the volume back: {why}", spec.name);
                return Err(TemplateError::Leaked {
                    volume_id: raw.0,
                    message: format!(
                        "fstemplate {} already exists, and this attempt's volume could NOT be \
                         discarded: {why}",
                        spec.name
                    ),
                });
            }
            return Err(TemplateError::Exists(format!(
                "fstemplate {} already exists",
                spec.name
            )));
        }
        s.insert(template.clone());
        s.persist();
    }

    if !spec.format_in_core {
        return Ok(template);
    }

    let params = if spec.fs.is_xfs() {
        FormatParams::Xfs(xfs::XfsParams { label: spec.label.clone(), uuid: Uuid::new_v4(), block_size: None })
    } else {
        FormatParams::Ext4(ext4::Ext4Params {
            profile: spec.fs.profile(),
            label: spec.label.clone(),
            uuid: Uuid::new_v4(),
            journal: spec.journal,
            features: spec.features.clone(),
            // The volume was created moments ago and has never been written, so
            // every unwritten block already reads back as zeros. This is what keeps
            // a template's allocation in kilobytes rather than the tens of
            // megabytes its inode tables describe.
            assume_blank: true,
            ..Default::default()
        })
    };
    format_and_seal(vm, store, template.id, raw, params, &spec.seed).await
}

/// Lay the filesystem down on a template's raw volume, seed it, seal it — the
/// long part of [`create`], and what [`resume_formats`] runs again for a
/// template whose engine stopped part-way (#141). Anything that fails rolls
/// the template back: nothing half-formatted survives as a template.
async fn format_and_seal(
    vm: &VmLock,
    store: &StoreLock,
    id: Uuid,
    raw: VolumeId,
    params: FormatParams,
    seed: &[files::SeedFile],
) -> Result<FsTemplate> {
    let name = store.lock().await.get(&id).map(|t| t.name.clone()).unwrap_or_default();
    let dev = vm
        .lock()
        .await
        .get_volume(&raw)
        .ok_or_else(|| TemplateError::Internal("template volume vanished".to_string()))?;

    // **No lock is held across the format.** The formatter fans out across
    // block groups and thin volumes serialise only where a mapping changes, so
    // several templates format concurrently instead of queueing behind one
    // volume-manager mutex — which is the whole reason provisioning many at
    // once is not N times the cost of one.
    let format = match &params {
        FormatParams::Ext4(p) => ext4::format(&dev, p).await.map(|_| ()),
        FormatParams::Xfs(p) => xfs::format(&dev, p).await.map(|_| ()),
    };
    drop(dev);

    if let Err(e) = format {
        rollback(vm, store, &id).await;
        return Err(TemplateError::Internal(format!("formatting {name}: {e}")));
    }

    // Contents go in before the seal, so a clone inherits them without ever
    // writing them again. Also unlocked: this is I/O against one volume.
    if !seed.is_empty() {
        let dev = vm
            .lock()
            .await
            .get_volume(&raw)
            .ok_or_else(|| TemplateError::Internal("template volume vanished".to_string()))?;
        let seeded = files::write_files(&dev, seed).await;
        drop(dev);
        if let Err(e) = seeded {
            rollback(vm, store, &id).await;
            return Err(TemplateError::Internal(format!("seeding {name}: {e}")));
        }
    }

    {
        let mut s = store.lock().await;
        if let Some(t) = s.get_mut(&id) {
            t.fs_uuid = Some(params.uuid());
        }
        s.persist();
    }

    // Seal checks the filesystem, which is also the check on what was just
    // seeded into it. A template that will not seal is not a template: roll it
    // back rather than leave a formatted volume and a store entry the caller
    // cannot use and will not name again (#47).
    match seal(vm, store, &id, false).await {
        Ok(t) => Ok(t),
        Err(e) => {
            rollback(vm, store, &id).await;
            Err(e)
        }
    }
}

/// Finish the formats an engine did not (#141).
///
/// A template is created in `awaiting_format` and persisted before its
/// filesystem is laid down, so an engine that stops mid-format — or, before
/// the create ran on its own task, a caller that gave up waiting — left one
/// that nothing would ever format. Each such template is formatted now: its
/// raw volume is discarded back to zeros first, so nothing a partial format
/// wrote survives, then formatted and sealed; a failure rolls it back, so the
/// next claim mints it afresh.
///
/// Which templates: those marked `formatting`, and — for a store written
/// before that flag existed — any `awaiting_format` template with no parent
/// whose raw volume carries no filesystem and is not being served (`in_use`).
/// A template waiting on an external formatter is served (exported) while it
/// is formatted, or already carries the filesystem it was given, and is left
/// alone.
pub async fn resume_formats(
    vm: &VmLock,
    store: &StoreLock,
    in_use: &std::collections::HashSet<Uuid>,
) -> Vec<(String, std::result::Result<(), String>)> {
    let candidates: Vec<FsTemplate> = store
        .lock()
        .await
        .templates
        .iter()
        .filter(|t| t.state == TemplateState::AwaitingFormat && t.parent_id.is_none())
        .cloned()
        .collect();
    let mut out = Vec::new();
    for t in candidates {
        let Some(raw) = t.raw_volume_id.map(VolumeId) else { continue };
        // A seal that sealed the volume and stopped before recording the
        // template (#336: the volume first, then the template): finish it,
        // never format over a sealed volume.
        if vm.lock().await.is_sealed(&raw) {
            tracing::info!(template = %t.name, "its volume is sealed: recording the template ready (#336)");
            let r = seal(vm, store, &t.id, false).await;
            out.push((t.name.clone(), r.map(|_| ()).map_err(|e| e.to_string())));
            continue;
        }
        let Some(dev) = vm.lock().await.get_volume(&raw) else { continue };
        let ours = t.formatting
            || (!in_use.contains(&raw.0) && read_fs_uuid(t.fs.as_str(), &dev).await.is_err());
        if !ours {
            continue;
        }
        tracing::info!(template = %t.name, "finishing a format the engine did not complete (#141)");
        // Back to zeros, so the format may assume a blank volume again.
        if let Err(e) = dev.discard(0, dev.capacity_bytes()).await {
            drop(dev);
            rollback(vm, store, &t.id).await;
            out.push((t.name.clone(), Err(format!("discarding the partial format: {e}"))));
            continue;
        }
        drop(dev);
        {
            let mut s = store.lock().await;
            if let Some(m) = s.get_mut(&t.id) {
                m.formatting = true;
            }
            s.persist();
        }
        let params = if t.fs.is_xfs() {
            FormatParams::Xfs(xfs::XfsParams { label: t.label.clone(), uuid: Uuid::new_v4(), block_size: None })
        } else {
            FormatParams::Ext4(ext4::Ext4Params {
                profile: t.fs.profile(),
                label: t.label.clone(),
                uuid: Uuid::new_v4(),
                journal: Some(t.journal),
                features: t.features.clone(),
                assume_blank: true,
                ..Default::default()
            })
        };
        let r = format_and_seal(vm, store, t.id, raw, params, &[]).await;
        match &r {
            Ok(_) => tracing::info!(template = %t.name, "formatted and sealed"),
            Err(e) => tracing::warn!(template = %t.name, "could not finish its format, rolled back: {e}"),
        }
        out.push((t.name.clone(), r.map(|_| ()).map_err(|e| e.to_string())));
    }
    out
}

/// Seal a formatted template: verify the superblock, snapshot it, mark ready.
///
/// The verification is the point. A sealed template is the ancestor of every
/// clone that follows, so a superblock that says "errors recorded" or
/// "recovery pending" would be inherited by all of them — and a consumer that
/// cannot replay a journal (RouterOS) mounts every one of them read-only.
/// `force` skips the check for an operator who knows better; nothing else does.
pub async fn seal(vm: &VmLock, store: &StoreLock, id: &Uuid, force: bool) -> Result<FsTemplate> {
    let started = std::time::Instant::now();
    let template = store
        .lock()
        .await
        .get(id)
        .cloned()
        .ok_or_else(|| TemplateError::NotFound(format!("fstemplate {id} not found")))?;
    if template.state == TemplateState::Ready {
        return Err(TemplateError::Conflict(format!(
            "fstemplate {} is already sealed",
            template.name
        )));
    }

    let raw = template
        .raw_volume_id
        .map(VolumeId)
        .ok_or_else(|| {
            TemplateError::Conflict(format!(
                "fstemplate {} has no volume to seal",
                template.name
            ))
        })?;
    let dev = vm
        .lock()
        .await
        .get_volume(&raw)
        .ok_or_else(|| TemplateError::NotFound(format!("template volume {raw} is gone")))?;

    // Checking is I/O over the volume and nothing else, so it holds no lock:
    // an fsck of one template must not stall every other volume operation.
    // It reads through a read-ahead view (#677): the volume's mapped extents
    // read first, in order, in 1 MiB I/Os, and the fsck's block-sized reads
    // answered from memory.
    let view = check_view(vm, raw, dev).await;
    let dev: Arc<dyn crate::drive::BlockDevice> = view.clone();
    if template.fs.is_xfs() {
        let checked = seal_check_xfs(&dev, &template.name, force).await?;
        drop(dev);
        let checked_at = started.elapsed();
        say_check(&template.name, raw, &view, checked_at);
        let apply = move |t: &mut FsTemplate| {
            t.journal = true;
            if let Some(l) = &checked {
                t.fs_uuid = Some(l.uuid);
                t.metadata_csum = l.version == 5;
                t.csum_seed = l.meta_uuid_feature;
                t.sixty_four_bit = true;
                if t.label.is_empty() {
                    t.label = l.label.clone();
                }
            }
        };
        return finish_seal(vm, store, id, template, raw, apply, started, checked_at).await;
    }
    let layout = match ext4::read_layout(&dev).await {
        Ok(l) => Some(l),
        Err(e) if force => {
            tracing::warn!("sealing {} with no readable filesystem: {e}", template.name);
            None
        }
        Err(e) => {
            return Err(TemplateError::NotSealable(format!(
                "no usable filesystem on the template volume: {e}"
            )))
        }
    };

    if layout.is_some() {
        match ext4::seal_blockers(&dev).await {
            Ok(blockers) if blockers.is_empty() => {}
            Ok(blockers) => {
                let why = blockers.iter().map(|b| b.to_string()).collect::<Vec<_>>().join("; ");
                if !force {
                    return Err(TemplateError::NotSealable(format!(
                        "refusing to seal {}: {why}",
                        template.name
                    )));
                }
                tracing::warn!("sealing {} despite: {why}", template.name);
            }
            Err(e) if force => tracing::warn!("sealing {} unchecked: {e}", template.name),
            Err(e) => {
                return Err(TemplateError::NotSealable(format!(
                    "checking the template filesystem: {e}"
                )))
            }
        }
    }
    drop(dev);
    let checked_at = started.elapsed();
    say_check(&template.name, raw, &view, checked_at);
    let apply = move |t: &mut FsTemplate| {
        if let Some(l) = &layout {
            t.fs_uuid = Some(l.uuid);
            t.journal = l.has_journal;
            t.sixty_four_bit = l.sixty_four_bit;
            t.metadata_csum = l.metadata_csum;
            t.csum_seed = l.csum_seed;
            if t.label.is_empty() {
                t.label = l.label.clone();
            }
        }
    };
    finish_seal(vm, store, id, template, raw, apply, started, checked_at).await
}

/// The read-ahead view a seal's check reads through (#677), its mapped
/// extents already read in order. A prefetch that fails is said and left to
/// the check, which reads on demand and reports the error itself.
async fn check_view(
    vm: &VmLock,
    raw: VolumeId,
    dev: Arc<dyn crate::drive::BlockDevice>,
) -> Arc<super::readahead::ReadAhead> {
    let view = super::readahead::ReadAhead::new(dev);
    let found = {
        let m = vm.lock().await;
        m.get_volume_handle(&raw).map(|h| (h.extent_size(), m.gem().clone()))
    };
    let Some((extent_size, gem)) = found else { return view };
    let _pin = gem.read().await.pin();
    if let Err(e) = crate::volume::gem::ensure_resident(&gem, raw).await {
        tracing::info!("fstemplate check of {raw}: its extent map did not load ({e}); reading on demand");
        return view;
    }
    let extents: Vec<u64> = {
        let g = gem.read().await;
        g.volume_extents(&raw).map(|it| it.map(|(v, _)| v).collect()).unwrap_or_default()
    };
    drop(_pin);
    let chunk = super::readahead::CHUNK;
    let offsets = extents.into_iter().flat_map(|e| {
        let start = e * extent_size;
        (start..start + extent_size.max(1)).step_by(chunk as usize)
    });
    if let Err(e) = view.prefetch(offsets).await {
        tracing::info!("fstemplate check of {raw}: read-ahead stopped ({e}); the rest on demand");
    }
    view
}

/// A check over this long on a volume this small is said as a WARN, with
/// what its I/O was and who held the engine's locks (#677).
const SLOW_CHECK: std::time::Duration = std::time::Duration::from_secs(10);
const SMALL_VOLUME: u64 = 1 << 30;

/// The check's own numbers (#677): bytes, I/Os and their size, MB/s, and
/// the reads answered from memory.
fn say_check(name: &str, raw: VolumeId, view: &super::readahead::ReadAhead, took: std::time::Duration) {
    use crate::drive::BlockDevice as _;
    let s = view.stats();
    let line = format!(
        "fstemplate {name} check of volume {raw}: {} ms, read {} bytes in {} I/O(s) of {} KiB, {:.1} MB/s over {} ms reading; {} of {} read(s) from memory",
        took.as_millis(),
        s.bytes,
        s.ios,
        s.io_size / 1024,
        s.mb_per_s(),
        s.reading.as_millis(),
        s.hits,
        s.asked
    );
    if took > SLOW_CHECK && view.capacity_bytes() < SMALL_VOLUME {
        let locks = crate::lockwatch::summary().trim().replace('\n', "; ");
        tracing::warn!("{line}; slow for a volume under 1 GiB; locks now: {locks}");
    } else {
        tracing::info!("{line}");
        // On the console too (#677): a node's console carries stdout and
        // WARN, not INFO, and the console is where a seal is seen.
        println!("{line}");
    }
}

/// The end of a seal, once the filesystem checked out.
///
/// Sealing is a state the volume enters, not a snapshot into a second object
/// (#76): the volume that was formatted *is* the template, it just takes no
/// more writes. **The volume is sealed first, and only then is the template
/// recorded `Ready`** (#336): the other order, on a failure or a caller that
/// went away in between, left a ready template whose volume was not sealed,
/// which every clone then refused (#281).
///
/// Each phase is timed and said in one line, a slow one as a WARN, so a seal
/// that takes long names what it waited on: the check (I/O over the volume),
/// the volume manager, or the seal itself (a durable metadata persist).
#[allow(clippy::too_many_arguments)]
async fn finish_seal(
    vm: &VmLock,
    store: &StoreLock,
    id: &Uuid,
    template: FsTemplate,
    raw: VolumeId,
    apply: impl Fn(&mut FsTemplate),
    started: std::time::Instant,
    checked_at: std::time::Duration,
) -> Result<FsTemplate> {
    let mut out = template;
    out.sealed_volume_id = Some(raw.0);
    out.raw_volume_id = None;
    out.state = TemplateState::Ready;
    out.formatting = false;
    apply(&mut out);

    let wait = std::time::Instant::now();
    let mut m = vm.lock().await;
    let waited = wait.elapsed();
    let seal = std::time::Instant::now();
    m.seal_volume(raw, Some(out.fs_info()))
        .await
        .map_err(|e| TemplateError::Internal(format!("sealing volume {raw}: {e}")))?;
    drop(m);
    let sealed_in = seal.elapsed();

    let mut s = store.lock().await;
    let t = s
        .get_mut(id)
        .ok_or_else(|| TemplateError::NotFound(format!("fstemplate {id} was deleted while it was sealed")))?;
    t.sealed_volume_id = Some(raw.0);
    t.raw_volume_id = None;
    t.state = TemplateState::Ready;
    t.formatting = false;
    apply(t);
    let out = t.clone();
    s.persist();
    drop(s);

    let total = started.elapsed();
    let line = format!(
        "fstemplate {} sealed as volume {raw} in {} ms: check {} ms, waiting for the volume manager {} ms, sealing {} ms",
        out.name,
        total.as_millis(),
        checked_at.as_millis(),
        waited.as_millis(),
        sealed_in.as_millis()
    );
    if total > std::time::Duration::from_secs(5) {
        tracing::warn!("{line}");
    } else {
        tracing::info!("{line}");
    }
    Ok(out)
}

/// What a clone should look like.
#[derive(Debug, Clone, Default)]
pub struct CloneSpec {
    pub name: String,
    /// Grow the clone to this size. Never shrinks — the filesystem inside
    /// would not survive it.
    pub size_bytes: Option<u64>,
    /// Give the clone its own filesystem UUID. On by default: without it every
    /// clone of a template presents the same identity, which breaks
    /// mount-by-UUID and the blkid cache the moment two are on one host.
    pub stamp_uuid: bool,
    /// Also rewrite the backup superblocks. Costs one copy-on-write extent per
    /// backup group, so it is off by default — mount, `blkid` and `mount -U`
    /// all read the primary.
    pub stamp_backups: bool,
    /// Give the clone its own label.
    pub label: Option<String>,
    /// Check the clone before handing it out. On by default: a clone that
    /// fails fsck is one that fails inside a container later, and the check is
    /// a read-only pass over metadata the stamp just touched. Turn it off for
    /// a provisioning path that has measured the cost and would rather not pay
    /// it per clone.
    pub verify: bool,
    /// Put the clone in slabs of this role instead of the source's.
    ///
    /// `None` — the default — is the ordinary copy-on-write clone, which
    /// shares the source's slots and is therefore in the source's half of the
    /// node's storage whatever it is called. Asking for the *other* role is
    /// the crossing that sharing cannot express, so it is served by a real
    /// copy instead: the clone depends on nothing in the slab it came from,
    /// and an install that replaces that slab does not take it (#88).
    pub role: Option<SlabRole>,
    /// The tier the clone's own writes go to first, instead of its
    /// source's (#672): `fast` puts a claim cloned from a template on the
    /// HDD onto the node's SSD. What it shares stays where it is.
    pub tier: Option<crate::placement::topology::StorageTier>,
    /// Leave the clone's metadata write to the caller, who has more to record
    /// with it (#877). Until it is made a crash leaves no clone.
    pub deferred: bool,
}

impl CloneSpec {
    pub fn new(name: impl Into<String>) -> Self {
        CloneSpec {
            name: name.into(),
            stamp_uuid: true,
            verify: true,
            ..Default::default()
        }
    }
}

/// What a clone came out as.
#[derive(Debug, Clone)]
pub struct CloneResult {
    pub volume_id: VolumeId,
    /// The volume it was cloned from.
    pub source: VolumeId,
    /// The template, when the clone came through one.
    pub template_id: Option<Uuid>,
    pub fs_uuid: Option<Uuid>,
    pub size_bytes: u64,
    /// Whether this clone was checked before being handed out.
    pub verified: bool,
}

/// Clone any sealed volume — the one answer to "clone this" (#76).
///
/// A snapshot, then — when the source carries a filesystem — a fresh
/// filesystem UUID and a check. Lineage is recorded by the snapshot. The
/// stamp is not optional in spirit: two live filesystems must never claim
/// one identity, and every consumer clones *through* here.
pub async fn clone_volume(
    vm: &Arc<VmLock>,
    source: VolumeId,
    spec: &CloneSpec,
) -> Result<CloneResult> {
    clone_volume_impl(vm, source, spec, true).await
}

/// A snapshot of a volume that is *not* sealed — the plain snapshot the
/// volume API always offered — but with the filesystem identity handled the
/// same way: a source that carries a filesystem yields a clone with its own
/// UUID. The source may still be changing under it; that is the caller's
/// consistency question, as it always was for a snapshot.
pub async fn clone_volume_unsealed_ok(
    vm: &Arc<VmLock>,
    source: VolumeId,
    spec: &CloneSpec,
) -> Result<CloneResult> {
    clone_volume_impl(vm, source, spec, false).await
}

/// Whether a golden was found not to hold what its record says (#665).
pub fn is_broken_golden(id: &VolumeId) -> bool {
    golden_broken(id).is_some()
}

/// Sealed goldens whose content is not their record (#665): the record says a
/// filesystem and the first blocks hold none, found by a clone's stamp. By
/// volume id, with why; not served to clones again. A golden laid again gets a
/// new id; this engine's restart reads it afresh.
static BROKEN_GOLDENS: std::sync::Mutex<Vec<(VolumeId, String)>> = std::sync::Mutex::new(Vec::new());

/// The goldens found not to hold what their record says (#665), for health.
pub fn broken_goldens() -> Vec<(VolumeId, String)> {
    BROKEN_GOLDENS.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

fn golden_broken(id: &VolumeId) -> Option<String> {
    BROKEN_GOLDENS.lock().unwrap_or_else(|e| e.into_inner()).iter().find(|(v, _)| v == id).map(|(_, w)| w.clone())
}

/// A clone's stamp found no filesystem where its sealed source's record says
/// one (#665: server8's `cilium-operator`, "no ext2/3/4 superblock found"):
/// the golden is marked, said once, and refused to every later clone.
fn mark_golden_broken(id: VolumeId, name: &str, kind: &str, err: &str) -> bool {
    let why = format!(
        "golden {name} ({id}): its record says {kind}, and a clone of it found none ({err}); \
         it is not served to clones: lay it again from the release, the registry or a peer (#665)"
    );
    let mut b = BROKEN_GOLDENS.lock().unwrap_or_else(|e| e.into_inner());
    if b.iter().any(|(v, _)| *v == id) {
        return false;
    }
    tracing::error!("{why}");
    b.push((id, why));
    true
}

/// The name a broken golden is set aside under (#665).
pub fn set_aside_name(name: &str, t: u64) -> String {
    format!("{name}-broken-{t}")
}

/// Set a broken golden aside (#665): renamed `<name>-broken-<unix>`, so its
/// name is free for a good copy. The registry lays an image's golden again
/// on its next demand, a Replication copies it again on its next pass, and
/// a release's golden is laid again by the next install. The broken one
/// stays, with its clones and its id (still refused to clones), as
/// evidence, until someone deletes it. Returns the new name.
pub async fn set_aside_broken(vm: &Arc<VmLock>, id: VolumeId, name: &str) -> Option<String> {
    if name.is_empty() {
        return None;
    }
    let t = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    let aside = set_aside_name(name, t);
    let r = vm.lock().await.rename_volume(id, &aside).await;
    match r {
        Ok(()) => {
            crate::volume::VolumeManager::persist_detached(vm).await;
            let mut b = BROKEN_GOLDENS.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(e) = b.iter_mut().find(|(v, _)| *v == id) {
                e.1.push_str(&format!("; set aside as {aside}, so {name} can be laid again"));
            }
            tracing::warn!("golden {name} ({id}) set aside as {aside}: its name is free for a good copy (#665)");
            Some(aside)
        }
        Err(e) => {
            tracing::warn!("golden {name} ({id}) not set aside: {e} (#665)");
            None
        }
    }
}

/// Whether the volume's first blocks lack the magic of the filesystem its
/// record names (#665): ext4's 0xEF53 at byte 1080, XFS's `XFSB` at 0.
/// `false` when they hold it, when it cannot be read (an I/O error is not the
/// content's) or for a kind with no magic known here.
async fn magic_missing(kind: &str, dev: &Arc<dyn crate::drive::BlockDevice>) -> bool {
    let mut b = vec![0u8; 4096];
    if dev.read(0, &mut b).await.is_err() {
        return false;
    }
    match kind {
        "ext2" | "ext3" | "ext4" => b[1080..1082] != [0x53, 0xEF],
        "xfs" => &b[0..4] != b"XFSB",
        _ => false,
    }
}

/// The one metadata write a mint makes, unless its caller makes it.
async fn persist_clone(vm: &Arc<VmLock>, spec: &CloneSpec) {
    if !spec.deferred {
        crate::volume::VolumeManager::persist_detached(vm).await;
    }
}

async fn clone_volume_impl(
    vm: &Arc<VmLock>,
    source: VolumeId,
    spec: &CloneSpec,
    require_sealed: bool,
) -> Result<CloneResult> {
    if spec.name.trim().is_empty() {
        return Err(TemplateError::Invalid("clone name must not be empty".to_string()));
    }
    let (fs, sealed, exists) = {
        let m = vm.lock().await;
        (m.fs_info(&source).cloned(), m.is_sealed(&source), m.get_volume(&source).is_some())
    };
    if !exists {
        return Err(TemplateError::NotFound(format!("volume {source} not found")));
    }
    if require_sealed && !sealed {
        return Err(TemplateError::Conflict(format!(
            "volume {source} is not sealed — seal it before cloning"
        )));
    }
    if let Some(why) = golden_broken(&source).filter(|_| sealed) {
        return Err(TemplateError::Conflict(why));
    }
    // A golden whose slots its slab does not count for it is not served
    // (#370): a clone would read zeros where the table lost track. Loud,
    // never a damaged filesystem handed out.
    if sealed {
        if let Err(why) = crate::volume::VolumeManager::check_golden_slots_unlocked(vm, source).await {
            tracing::error!("{why}");
            return Err(TemplateError::Conflict(why));
        }
    }

    crate::lockwatch::step("check");
    // Across the role boundary a clone cannot share slots — a slot is in
    // one partition — so it is a copy, made with no manager lock across it
    // (#364). Within the boundary, and by default, it is the ordinary
    // copy-on-write clone (#88).
    let crossing = {
        let m = vm.lock().await;
        spec.role.filter(|want| m.volume_role(&source).is_some_and(|have| have != *want))
    };
    let copied = match crossing {
        Some(role) => Some(
            crate::volume::VolumeManager::copy_volume_unlocked(vm, source, &spec.name, role)
                .await
                .map_err(|e| match e {
                    e @ crate::volume::VolumeError::Secret { .. } => TemplateError::Conflict(e.to_string()),
                    e => TemplateError::Internal(format!("copying volume: {e}")),
                })?,
        ),
        None => None,
    };
    // The source's slot-table entries, read before the manager is taken
    // (#475): on a busy spinning disk that read is the slow part of a clone,
    // and under the manager it held every other API call behind it.
    let pre = match copied {
        Some(_) => None,
        None => Some(
            crate::volume::VolumeManager::preread_unlocked(vm, source)
                .await
                .map_err(|e| TemplateError::Internal(format!("reading clone source: {e}")))?,
        ),
    };
    crate::lockwatch::step("preread");
    let (id, size) = {
        let mut m = vm.lock().await;
        // Persists inside are owed, made below or by the mint's own
        // detached persist at its end (#364).
        let defer = m.defer_persists();
        let id = match copied {
            Some(id) => id,
            // One metadata write for the whole mint, at the end (#137).
            None => m
                .create_snapshot_deferred_preread_on(source, &spec.name, pre, spec.tier)
                .await
                .map_err(|e| match e {
                    e @ crate::volume::VolumeError::Secret { .. } => TemplateError::Conflict(e.to_string()),
                    e => TemplateError::Internal(format!("cloning volume: {e}")),
                })?,
        };

        // A clone inherits the source's size; grow it if the caller asked
        // for more. Shrinking is never attempted — the filesystem inside would
        // not survive it.
        let mut size = m.get_volume(&id).map(|d| d.capacity_bytes()).unwrap_or(0);
        if let Some(want) = spec.size_bytes {
            if want > size {
                m.resize_volume(id, want)
                    .await
                    .map_err(|e| TemplateError::Internal(format!("growing clone: {e}")))?;
                size = want;
            }
        }
        let _ = defer.owed();
        (id, size)
    };

    crate::lockwatch::step("snapshot");
    // No filesystem the engine knows about: a plain clone, done.
    let Some(fs) = fs else {
        persist_clone(vm, spec).await;
        return Ok(CloneResult {
            volume_id: id,
            source,
            template_id: None,
            fs_uuid: None,
            size_bytes: size,
            verified: false,
        });
    };

    // A whole-disk golden (gpt/mbr) gets a fresh *disk* identity; an ISO has
    // none to give. Neither is an ext4 to fsck.
    if matches!(fs.kind.as_str(), "gpt" | "mbr" | "iso9660") {
        let dev = vm
            .lock()
            .await
            .get_volume(&id)
            .ok_or_else(|| TemplateError::Internal("clone volume vanished".to_string()))?;
        let stamped = if spec.stamp_uuid {
            match crate::fs::disk::stamp(&dev, &fs).await {
                Ok(u) => u,
                Err(e) => {
                    drop(dev);
                    return Err(discard_or_report(
                        vm,
                        id,
                        format!("stamping a fresh disk identity on clone {}: {e}", spec.name),
                    )
                    .await);
                }
            }
        } else {
            None
        };
        drop(dev);
        let fs_uuid = stamped.or(fs.uuid);
        {
            let mut m = vm.lock().await;
            let mut info = fs.clone();
            info.uuid = fs_uuid;
            let _ = m.set_fs_info_deferred(id, Some(info));
        }
        persist_clone(vm, spec).await;
        return Ok(CloneResult {
            volume_id: id,
            source,
            template_id: None,
            fs_uuid,
            size_bytes: size,
            verified: false,
        });
    }

    // Fresh identity, with no lock held: this is a superblock write against
    // one volume, and thousands of clones may be minted at once.
    let mut fs_uuid = fs.uuid;
    if spec.stamp_uuid || spec.label.is_some() {
        let dev = vm
            .lock()
            .await
            .get_volume(&id)
            .ok_or_else(|| TemplateError::Internal("clone volume vanished".to_string()))?;
        if spec.stamp_uuid {
            let fresh = Uuid::new_v4();
            // No flush of its own on ext4: the persist at the end of the mint
            // flushes the slab before the records that make this clone exist
            // (#269). A crash before then leaves no clone, never one with its
            // blank's UUID (#137).
            match stamp_fs_uuid_unflushed(&fs.kind, &dev, fresh, spec.stamp_backups).await {
                Ok(_) => fs_uuid = Some(fresh),
                Err(e) => {
                    // Roll the clone back: handing out a volume that silently
                    // shares its source's identity is the bug this exists to
                    // prevent (stormblockmk#12).
                    if sealed && magic_missing(&fs.kind, &dev).await {
                        let handle = vm.lock().await.get_volume_handle(&source);
                        let name = match handle {
                            Some(h) => h.name().await,
                            None => String::new(),
                        };
                        if mark_golden_broken(source, &name, &fs.kind, &e.to_string()) {
                            set_aside_broken(vm, source, &name).await;
                        }
                    }
                    drop(dev);
                    return Err(discard_or_report(
                        vm,
                        id,
                        format!("stamping a fresh filesystem UUID on clone {}: {e}", spec.name),
                    )
                    .await);
                }
            }
        }
        if let Some(label) = &spec.label {
            if let Err(e) = stamp_fs_label(&fs.kind, &dev, label).await {
                tracing::warn!("clone {}: could not set label: {e}", spec.name);
            }
        }
    }

    crate::lockwatch::step("stamp");
    // Verify what is about to be handed out (#137).
    //
    // The stamp is read back, always: it is the one write a mint makes, and
    // a superblock that did not take is a clone sharing its golden's identity
    // — which is the failure this whole path exists to prevent, and one that
    // surfaces as a mount problem on someone else's machine. That costs a
    // single block read.
    //
    // A full fsck only for a source that is *not* sealed. A sealed blank was
    // checked when it was sealed and cannot change since, and a clone of it
    // differs by the superblock just read back: checking every clone again
    // adds nothing a sealed source has not already answered. What it did add
    // was up to a tenth of a second per claim on a 50 GiB blank.
    let mut verified = false;
    if spec.stamp_uuid {
        let dev = vm
            .lock()
            .await
            .get_volume(&id)
            .ok_or_else(|| TemplateError::Internal("clone volume vanished".to_string()))?;
        let back = read_fs_uuid(&fs.kind, &dev).await;
        drop(dev);
        match back {
            Ok(u) if Some(u) == fs_uuid => verified = true,
            Ok(u) => {
                return Err(discard_or_report(
                    vm,
                    id,
                    format!(
                        "clone {} reads back UUID {} after being stamped {:?}",
                        spec.name, u, fs_uuid
                    ),
                )
                .await)
            }
            Err(e) => {
                return Err(discard_or_report(
                    vm,
                    id,
                    format!("clone {}: reading back the stamped superblock: {e}", spec.name),
                )
                .await)
            }
        }
    }
    if spec.verify && !sealed {
        let dev = vm
            .lock()
            .await
            .get_volume(&id)
            .ok_or_else(|| TemplateError::Internal("clone volume vanished".to_string()))?;
        let problem = check_fs(&fs.kind, &dev).await;
        drop(dev);
        if let Some(why) = problem {
            return Err(discard_or_report(
                vm,
                id,
                format!("clone {} did not check out ({why})", spec.name),
            )
            .await);
        }
        verified = true;
    }

    crate::lockwatch::step("readback");
    // The record follows the filesystem: the clone's own UUID and label —
    // and the one metadata write the mint makes, covering the snapshot too.
    {
        let mut m = vm.lock().await;
        let mut info = fs.clone();
        info.uuid = fs_uuid;
        if let Some(l) = &spec.label {
            info.label = l.clone();
        }
        let _ = m.set_fs_info_deferred(id, Some(info));
    }
    // Detached (#269): the manager is held only to take the records, so the
    // rest of the API does not wait behind this mint's flushes.
    persist_clone(vm, spec).await;
    crate::lockwatch::step("persist");

    Ok(CloneResult {
        volume_id: id,
        source,
        template_id: None,
        fs_uuid,
        size_bytes: size,
        verified,
    })
}

// ── Filesystem kind dispatch ─────────────────────────────────────────
//
// Everything below the template lifecycle that touches the filesystem
// itself, keyed on the kind the volume record names. `xfs` goes to
// [`xfs`]; anything else is the ext family, as it always was.

/// What to format a template with.
#[derive(Debug, Clone)]
enum FormatParams {
    Ext4(ext4::Ext4Params),
    Xfs(xfs::XfsParams),
}

impl FormatParams {
    fn uuid(&self) -> Uuid {
        match self {
            FormatParams::Ext4(p) => p.uuid,
            FormatParams::Xfs(p) => p.uuid,
        }
    }
}

/// What an XFS template may ask for (#147). `mkfs-xfs` refuses under 300 MB
/// as `mkfs.xfs` does; `fio-xfs` reads XFS and has no writer, so an XFS
/// template takes no seed files (#671); the ext feature list and a log-less
/// filesystem mean nothing here.
fn xfs_spec_ok(spec: &TemplateSpec) -> Result<()> {
    if spec.size_bytes < xfs::MIN_BYTES {
        return Err(TemplateError::Invalid(format!(
            "an XFS template must be at least 300 MB (mkfs.xfs refuses anything smaller); asked for {} bytes",
            spec.size_bytes
        )));
    }
    if !spec.seed.is_empty() {
        return Err(TemplateError::Invalid(
            "an XFS template takes no seed files: fio-xfs reads XFS and has no writer (#671); seed an ext4 template, or write the files into each clone".to_string(),
        ));
    }
    if spec.features.is_some() {
        return Err(TemplateError::Invalid(
            "`features` is an mke2fs -O list; XFS templates take mkfs.xfs 6.15's defaults".to_string(),
        ));
    }
    if spec.journal == Some(false) {
        return Err(TemplateError::Invalid("XFS always has a log; journal=false does not apply".to_string()));
    }
    if spec.label.len() > 12 {
        return Err(TemplateError::Invalid(format!("an XFS label is at most 12 bytes: {:?}", spec.label)));
    }
    Ok(())
}

/// Give the filesystem on `dev` a new UUID. `backups` is ext's choice to
/// patch the backup superblocks too; XFS always writes every AG's.
async fn stamp_fs_uuid(kind: &str, dev: &Arc<dyn crate::drive::BlockDevice>, uuid: Uuid, backups: bool) -> anyhow::Result<()> {
    if kind == "xfs" {
        xfs::stamp_uuid(dev, uuid).await
    } else {
        ext4::stamp_uuid(dev, uuid, backups).await.map(|_| ())
    }
}

async fn stamp_fs_uuid_unflushed(
    kind: &str,
    dev: &Arc<dyn crate::drive::BlockDevice>,
    uuid: Uuid,
    backups: bool,
) -> anyhow::Result<()> {
    if kind == "xfs" {
        xfs::stamp_uuid(dev, uuid).await
    } else {
        ext4::stamp_uuid_unflushed(dev, uuid, backups).await.map(|_| ())
    }
}

async fn stamp_fs_label(kind: &str, dev: &Arc<dyn crate::drive::BlockDevice>, label: &str) -> anyhow::Result<()> {
    if kind == "xfs" {
        xfs::stamp_label(dev, label).await
    } else {
        ext4::stamp_label(dev, label).await
    }
}

/// The UUID the filesystem on `dev` answers to; an error when there is none.
async fn read_fs_uuid(kind: &str, dev: &Arc<dyn crate::drive::BlockDevice>) -> anyhow::Result<Uuid> {
    if kind == "xfs" {
        Ok(xfs::read_layout(dev).await?.uuid)
    } else {
        Ok(ext4::read_layout(dev).await?.uuid)
    }
}

/// Check the filesystem on `dev`: `None` when it is clean, else why not.
async fn check_fs(kind: &str, dev: &Arc<dyn crate::drive::BlockDevice>) -> Option<String> {
    if kind == "xfs" {
        let blockers = match xfs::seal_blockers(dev).await {
            Ok(b) => b,
            Err(e) => return Some(e.to_string()),
        };
        if !blockers.is_empty() {
            return Some(blockers.join("; "));
        }
        return xfs::check(dev).await.err().map(|e| e.to_string());
    }
    match ext4::check(dev).await {
        Ok(report) if report.is_clean() => None,
        Ok(report) => Some(
            report
                .problems
                .iter()
                .map(|p| format!("{}: {}", p.code, p.message))
                .collect::<Vec<_>>()
                .join("; "),
        ),
        Err(e) => Some(e.to_string()),
    }
}

/// The seal check for an XFS template: a readable superblock with a good
/// CRC, nothing that says the format is unfinished or needs repair, and a
/// tree `fio-xfs` walks end to end. `force` seals whatever is there.
async fn seal_check_xfs(
    dev: &Arc<dyn crate::drive::BlockDevice>,
    name: &str,
    force: bool,
) -> Result<Option<xfs::XfsLayout>> {
    let layout = match xfs::read_layout(dev).await {
        Ok(l) => l,
        Err(e) if force => {
            tracing::warn!("sealing {name} with no readable XFS filesystem: {e}");
            return Ok(None);
        }
        Err(e) => return Err(TemplateError::NotSealable(format!("no usable XFS filesystem on the template volume: {e}"))),
    };
    if let Some(why) = check_fs("xfs", dev).await {
        if !force {
            return Err(TemplateError::NotSealable(format!("refusing to seal {name}: {why}")));
        }
        tracing::warn!("sealing {name} despite: {why}");
    }
    Ok(Some(layout))
}

/// Mint a copy-on-write clone of a sealed template.
///
/// This is the provisioning path: a snapshot plus, at most, one 16-byte patch.
/// No mkfs, no attach, no round trip. The clone itself is [`clone_volume`];
/// what is template-specific is the bookkeeping around it.
pub async fn clone_template(
    vm: &Arc<VmLock>,
    store: &Arc<StoreLock>,
    key: &str,
    spec: &CloneSpec,
) -> Result<CloneResult> {
    let template = store
        .lock()
        .await
        .find(key)
        .cloned()
        .ok_or_else(|| TemplateError::NotFound(format!("fstemplate {key} not found")))?;
    if template.state != TemplateState::Ready {
        return Err(TemplateError::Conflict(format!(
            "fstemplate {} is {} — seal it before cloning",
            template.name,
            template.state.as_str()
        )));
    }
    // Its sealed volume, there and sealed — checked now, not trusted from the
    // store (#281). A template is its sealed volume (#663): one whose volume
    // is gone is made whole first (the slabs' blank of its name, or minted
    // again), and only one that cannot be is refused.
    let template = match check_sealed(vm, &template).await {
        Ok(()) => template,
        Err(why) => match settle_one(vm, store, &template, &why).await {
            Settled::Dropped(how) => return Err(TemplateError::Conflict(gone_message(&template.name, &how))),
            settled => {
                tracing::warn!("fstemplate {}: {why}; {} (#663)", template.name, settled.said());
                store
                    .lock()
                    .await
                    .by_name(&template.name)
                    .cloned()
                    .filter(|t| t.state == TemplateState::Ready)
                    .ok_or_else(|| TemplateError::Conflict(gone_message(&template.name, "it is being minted again")))?
            }
        },
    };
    let source = template.clone_source().ok_or_else(|| TemplateError::Conflict(gone_message(&template.name, "no sealed volume")))?;

    let mut result = clone_volume(vm, source, spec).await?;
    result.template_id = Some(template.id);

    {
        let mut s = store.lock().await;
        if let Some(t) = s.get_mut(&template.id) {
            t.clones += 1;
        }
        s.persist();
    }

    Ok(result)
}

/// Is `template`'s sealed volume there and sealed? Re-seals a volume that is
/// there and unsealed (a store from before #76, or a volume unsealed by hand),
/// and gives a volume its filesystem record when it has none. `Err` is why it
/// cannot be cloned.
async fn check_sealed(vm: &VmLock, template: &FsTemplate) -> std::result::Result<(), String> {
    let Some(source) = template.clone_source() else {
        return Err("no sealed volume is recorded for it".into());
    };
    let mut m = vm.lock().await;
    if m.get_volume(&source).is_none() {
        return Err(format!("its sealed volume {} is missing", source.0));
    }
    if !m.is_sealed(&source) {
        m.seal_volume(source, Some(template.fs_info()))
            .await
            .map_err(|e| format!("its volume {} is not sealed and will not seal ({e})", source.0))?;
        tracing::info!("fstemplate {}: its volume {} was not sealed; sealed it", template.name, source.0);
    } else if m.fs_info(&source).is_none() {
        let _ = m.set_fs_info(source, Some(template.fs_info())).await;
    }
    Ok(())
}

/// The clone refusal for a template that is gone and could not be made
/// whole (#663): 409. "is not sealed" is kept in it for rustkube-node
/// e3ca68d, which deletes and mints a template again on a 409 that says so.
pub fn gone_message(name: &str, why: &str) -> String {
    format!("fstemplate {name} is gone: {why}. It is not sealed and cannot be cloned; mint it again")
}

/// What became of a template whose sealed volume was gone (#663).
#[derive(Debug, Clone, PartialEq)]
pub enum Settled {
    /// Whole by the time it was looked at (another settle got there first).
    Whole,
    /// The blank of its name the slabs carry now (an install re-laid the
    /// release's `<name>.golden` under a new id).
    Repointed(VolumeId),
    /// Minted again, in the data half, from its record.
    Reminted(VolumeId),
    /// Neither: the record is dropped, and why.
    Dropped(String),
}

impl Settled {
    pub fn said(&self) -> String {
        match self {
            Settled::Whole => "whole again".into(),
            Settled::Repointed(v) => format!("the slabs' blank of its name, {}, from now on", v.0),
            Settled::Reminted(v) => format!("minted again in the data half as {}", v.0),
            Settled::Dropped(why) => format!("dropped: {why}"),
        }
    }
}

/// A template that can be minted again from its record alone: a plain blank
/// (no seeded files, not built on a parent).
pub fn remintable(t: &FsTemplate) -> bool {
    t.seeded.is_empty() && t.parent_id.is_none()
}

/// Whether a template's name is an install's rollback copy (#674, #565):
/// `<name>@previous`, `@previous.N` or `@<release>`. A name someone chose
/// with an `@` (`data@east`) is not.
pub fn is_rollback_copy(name: &str) -> bool {
    crate::volume::rollback::split(name).is_some_and(|(_, label)| crate::volume::rollback::install_label(label))
}

/// One settle at a time: two claims of one gone template mint it once.
static SETTLING: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Make whole a template whose sealed volume is gone or will not seal
/// (#663): the volume of its name the slabs carry, else minted again when it
/// is a plain blank, else the record dropped. There is no `broken`: a
/// template is its sealed volume.
pub async fn settle_one(vm: &VmLock, store: &StoreLock, t: &FsTemplate, why: &str) -> Settled {
    let _one = SETTLING.lock().await;
    // Whole already: some record of this name is ready and its volume is
    // there (settled while this waited, or a duplicate). That one stays.
    let same: Vec<FsTemplate> = store.lock().await.templates.iter().filter(|x| x.name == t.name).cloned().collect();
    for now in same.iter().filter(|x| x.state == TemplateState::Ready) {
        if check_sealed(vm, now).await.is_ok() {
            let mut s = store.lock().await;
            for o in same.iter().filter(|x| x.id != now.id) {
                s.remove(&o.id);
            }
            s.persist();
            return Settled::Whole;
        }
    }
    let taken: HashSet<Uuid> = store.lock().await.templates.iter().filter_map(|x| x.sealed_volume_id).collect();
    let found = {
        let m = vm.lock().await;
        let mut hit = None;
        for (id, name, _) in m.templates().await {
            let base = name.strip_suffix(".golden").unwrap_or(&name);
            if base == t.name && !taken.contains(&id.0) && m.is_sealed(&id) {
                hit = Some(id);
                break;
            }
        }
        hit
    };
    let mut s = store.lock().await;
    // Every record of this name goes: the one that is whole is the only one.
    let old: Vec<FsTemplate> = s.templates.iter().filter(|x| x.name == t.name).cloned().collect();
    for o in &old {
        s.remove(&o.id);
    }
    if let Some(id) = found {
        let mut r = t.clone();
        r.sealed_volume_id = Some(id.0);
        r.raw_volume_id = None;
        r.state = TemplateState::Ready;
        r.formatting = false;
        s.insert(r);
        s.persist();
        return Settled::Repointed(id);
    }
    s.persist();
    drop(s);
    // An install's rollback copy (#674): `<class>.golden@previous[.N]` or
    // `@<release>`. Its volume going is the prune after a good boot (#565)
    // doing its job; minting it again made a record and a volume at every
    // boot (server8 12.94: five `…golden@previous.3` a warm reset).
    if is_rollback_copy(&t.name) {
        return Settled::Dropped(format!("{why}: a rollback copy an install set aside, pruned since; not minted again (#674)"));
    }
    if !remintable(t) {
        return Settled::Dropped(format!(
            "{why}, and it was {}: mint it again",
            if t.parent_id.is_some() { "built on a parent" } else { "seeded with files" }
        ));
    }
    let mut spec = TemplateSpec::new(t.name.clone(), t.size_bytes);
    spec.fs = t.fs;
    spec.journal = Some(t.journal);
    spec.label = t.label.clone();
    spec.features = t.features.clone();
    // Where every other node-data volume lives, so an install does not take
    // it again.
    spec.role = Some(crate::drive::slab::SlabRole::Data);
    let made = match create(vm, store, &spec).await {
        Ok(m) => Ok(m),
        Err(_) => {
            // A node with no data half: wherever it has room.
            spec.role = None;
            create(vm, store, &spec).await
        }
    };
    match made {
        Ok(m) => {
            let vol = m.sealed_volume_id.map(VolumeId).unwrap_or(VolumeId(Uuid::nil()));
            // The same id and count as before: callers that kept the id still
            // find it.
            let mut s = store.lock().await;
            if let Some(x) = s.get_mut(&m.id) {
                x.id = t.id;
                x.clones = t.clones;
            }
            s.persist();
            Settled::Reminted(vol)
        }
        Err(e) => Settled::Dropped(format!("{why}, and minting it again failed: {e}")),
    }
}

/// Every `ready` template checked against its sealed volume (#281, #663), at
/// startup and when a listing finds one gone: re-sealed when it is there and
/// unsealed; made whole ([`settle_one`]) when it is not. Duplicate records of
/// one name collapse into the one that is whole. Returns `(name, what was
/// wrong, what became of it)` for each that was not whole.
pub async fn reconcile(vm: &VmLock, store: &StoreLock) -> Vec<(String, String, Settled)> {
    let ready: Vec<FsTemplate> =
        store.lock().await.templates.iter().filter(|t| t.state == TemplateState::Ready).cloned().collect();
    let mut out = Vec::new();
    let mut done: HashSet<String> = HashSet::new();
    for t in ready {
        let dup = store.lock().await.templates.iter().filter(|x| x.name == t.name).count() > 1;
        match check_sealed(vm, &t).await {
            Ok(()) if !dup => continue,
            Ok(()) => {
                // Another record of this name is gone: keep this one only.
                let mut s = store.lock().await;
                let others: Vec<Uuid> = s.templates.iter().filter(|x| x.name == t.name && x.id != t.id).map(|x| x.id).collect();
                for o in others {
                    s.remove(&o);
                }
                s.persist();
                continue;
            }
            Err(why) => {
                if !done.insert(t.name.clone()) {
                    continue;
                }
                let settled = settle_one(vm, store, &t, &why).await;
                out.push((t.name.clone(), why, settled));
            }
        }
    }
    out
}

// ------------------------------------------------------------------ claims

/// What a claim asks for beyond the template itself.
#[derive(Debug, Clone, Default)]
pub struct ClaimSpec {
    /// Grow the clone to this size. Never shrinks.
    pub size_bytes: Option<u64>,
    /// Give it a label.
    pub label: Option<String>,
}

/// The name a claim's clone is minted under, when the caller gives none.
fn claim_name(template: &FsTemplate) -> String {
    format!("claim-{}-{}", template.name, &Uuid::new_v4().simple().to_string()[..8])
}

/// Mint a clone of a sealed template for a claimant, now (#137).
///
/// This used to take a clone minted in advance and mint its replacement
/// behind the caller (#55), because minting was believed to cost seconds.
/// Measured (`examples/claim_timing.rs`), a mint is a sub-millisecond
/// snapshot, one superblock write and a flush, and one metadata persist, so
/// nothing is minted ahead and no volume on a node is one nobody asked for.
pub async fn claim(
    vm: &Arc<VmLock>,
    store: &Arc<StoreLock>,
    key: &str,
    spec: &ClaimSpec,
) -> Result<CloneResult> {
    let template = store
        .lock()
        .await
        .find(key)
        .cloned()
        .ok_or_else(|| TemplateError::NotFound(format!("fstemplate {key} not found")))?;
    let mut clone_spec = CloneSpec::new(claim_name(&template));
    clone_spec.size_bytes = spec.size_bytes;
    clone_spec.label = spec.label.clone();
    clone_template(vm, store, key, &clone_spec).await
}

/// Delete the clones #55 left standing by, and forget them (#137).
///
/// Only the one each template *recorded* as standing: that is the clone
/// nobody has claimed. A claimed clone kept its `standby-…` name — there is
/// no rename — so deleting by name would delete live PVCs. Idempotent: the
/// record is not written back, so a second run finds nothing.
pub async fn retire_standing(vm: &Arc<VmLock>, store: &Arc<StoreLock>) -> Vec<VolumeId> {
    let standing: Vec<(Uuid, VolumeId)> = {
        let mut s = store.lock().await;
        let found: Vec<(Uuid, VolumeId)> = s
            .templates
            .iter_mut()
            .filter_map(|t| t.standing.take().map(|c| (t.id, VolumeId(c.volume_id))))
            .collect();
        if !found.is_empty() {
            s.persist();
        }
        found
    };
    let mut gone = Vec::new();
    let mut m = vm.lock().await;
    for (template, volume) in standing {
        if m.get_volume(&volume).is_none() {
            continue;
        }
        match m.delete_volume(volume).await {
            Ok(()) => {
                tracing::info!(%template, %volume, "retired a standing clone nobody claimed (#137)");
                gone.push(volume);
            }
            Err(e) => tracing::warn!(%template, %volume, "could not retire standing clone: {e}"),
        }
    }
    gone
}

/// Make the volume records agree with the template store: every sealed
/// template's volume is marked sealed and carries its filesystem info. What
/// a store written before #76 needs once; idempotent after.
pub async fn adopt_into_volumes(vm: &Arc<VmLock>, store: &Arc<StoreLock>) -> usize {
    let templates: Vec<FsTemplate> = store.lock().await.templates.clone();
    let mut adopted = 0usize;
    let mut m = vm.lock().await;
    for t in &templates {
        if t.state != TemplateState::Ready {
            continue;
        }
        let Some(sealed) = t.clone_source() else { continue };
        if m.get_volume(&sealed).is_none() {
            continue;
        }
        if (!m.is_sealed(&sealed) || m.fs_info(&sealed).is_none())
            && m.seal_volume(sealed, Some(t.fs_info())).await.is_ok()
        {
            adopted += 1;
        }
    }
    if adopted > 0 {
        tracing::info!("{adopted} sealed template volume(s) adopted as sealed volumes (#76)");
    }
    adopted
}

/// Remove a template, and by default the volumes it owns.
///
/// Clones are independent volumes: a snapshot holds its own refcounted
/// reference to every extent, so deleting the template it descends from takes
/// nothing away from it. That is why `force` is no longer required to purge a
/// template with descendants — it only silences the warning. Pass
/// `purge = false` to keep the volumes, which is how a node ends up with
/// template debris nothing can name (#47), so it is not the default.
pub async fn delete(
    vm: &VmLock,
    store: &StoreLock,
    id: &Uuid,
    purge: bool,
    force: bool,
) -> Result<Vec<Uuid>> {
    let template = store
        .lock()
        .await
        .get(id)
        .cloned()
        .ok_or_else(|| TemplateError::NotFound(format!("fstemplate {id} not found")))?;
    if purge && template.clones > 0 && !force {
        tracing::warn!(
            "purging fstemplate {} with {} clone(s) descending from it — they keep their own \
             refcounted extents and are unaffected",
            template.name,
            template.clones
        );
    }

    let mut purged = Vec::new();
    if purge {
        let mut m = vm.lock().await;
        for vol in template.volumes() {
            match m.delete_volume(vol).await {
                Ok(()) => purged.push(vol.0),
                Err(e) => tracing::warn!("purging template volume {vol}: {e}"),
            }
        }
    }

    let mut s = store.lock().await;
    s.remove(id);
    s.persist();
    Ok(purged)
}

/// A volume that looks like it belonged to a template, and does not.
#[derive(Debug, Clone, Serialize)]
pub struct OrphanVolume {
    pub volume_id: Uuid,
    pub name: String,
    pub size_bytes: u64,
    pub allocated_bytes: u64,
}

/// The prefix every volume this module creates carries: the scratch volume is
/// `fstemplate-{name}-raw`, the sealed snapshot `fstemplate-{fs}-{name}`.
/// Clones are named by whoever asked for them, so they never match.
const VOLUME_PREFIX: &str = "fstemplate-";

/// Volumes named like a template's, which no template in the store claims and
/// nothing is currently serving.
///
/// This is the reconciliation an instance needs *after* the fact. Before the
/// fixes above, a `DELETE` without `purge` removed the store entry and left
/// both volumes standing; nothing afterwards could tell those apart from live
/// ones by name (#47). Comparing against the store is what tells them apart.
///
/// `in_use` is a required argument rather than an optional guard, because the
/// consequence of forgetting it is deleting a volume something has attached
/// (#48). This module cannot compute it — export tables live in the management
/// layer — so the caller must, and being unable to omit it is the point.
pub async fn orphans(
    vm: &VmLock,
    store: &StoreLock,
    in_use: &std::collections::HashSet<Uuid>,
) -> Vec<OrphanVolume> {
    let volumes = crate::volume::catalog::current_inventory(vm).await;
    orphans_from_inventory(volumes, store, in_use).await
}

/// The same orphan rule for a read-only listing whose inventory was already
/// published; reclamation still passes a current writer-side inventory.
pub async fn orphans_from_inventory(
    volumes: Vec<(VolumeId, String, u64, u64)>,
    store: &StoreLock,
    in_use: &std::collections::HashSet<Uuid>,
) -> Vec<OrphanVolume> {
    let claimed: std::collections::HashSet<Uuid> = {
        let s = store.lock().await;
        s.templates.iter().flat_map(|t| t.volumes()).map(|v| v.0).collect()
    };
    volumes
        .into_iter()
        .filter(|(id, name, _, _)| {
            name.starts_with(VOLUME_PREFIX) && !claimed.contains(&id.0) && !in_use.contains(&id.0)
        })
        .map(|(id, name, size, allocated)| OrphanVolume {
            volume_id: id.0,
            name,
            size_bytes: size,
            allocated_bytes: allocated,
        })
        .collect()
}

/// Delete every volume [`orphans`] reports, and say what went.
///
/// A volume that will not delete is reported at `error` and left alone rather
/// than counted as reclaimed — the caller is told what actually went.
pub async fn reclaim_orphans(
    vm: &VmLock,
    store: &StoreLock,
    in_use: &std::collections::HashSet<Uuid>,
) -> Vec<OrphanVolume> {
    let found = orphans(vm, store, in_use).await;
    let mut reclaimed = Vec::with_capacity(found.len());
    for orphan in found {
        match discard(vm, VolumeId(orphan.volume_id)).await {
            Ok(()) => reclaimed.push(orphan),
            Err(why) => tracing::error!(
                "reclaiming orphaned template volume {} ({}) failed: {why} — it is still there",
                orphan.volume_id,
                orphan.name
            ),
        }
    }
    reclaimed
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    /// #674: an install's rollback copies are never minted again.
    #[test]
    fn a_rollback_copy_is_told_from_a_class() {
        for n in ["pvc-ext4j-1m.golden@previous", "pvc-ext4j-1m.golden@previous.3", "registry-data@12.97", "x@12.97.2"] {
            assert!(is_rollback_copy(n), "{n}");
        }
        for n in ["pvc-ext4j-1m", "pvc-ext4j-1m.golden", "data@east", "@previous", "x@"] {
            assert!(!is_rollback_copy(n), "{n}");
        }
    }

    use crate::drive::filedev::FileDevice;
    use crate::drive::BlockDevice;
    use crate::raid::RaidArrayId;

    /// A node with one slab, and the two locks the lifecycle takes.
    async fn node(size: u64) -> (Arc<VmLock>, Arc<StoreLock>, String) {
        node_with_slots(size, 1024 * 1024).await
    }

    /// A node whose slab slots are `slot_size` bytes. The engine sizes slots by
    /// device and a real deployment gets 4 MiB, so the default 1 MiB here is
    /// the smaller, gentler case — anything that only goes wrong on a
    /// copy-on-write of a full-size slot needs this (#46).
    async fn node_with_slots(size: u64, slot_size: u64) -> (Arc<VmLock>, Arc<StoreLock>, String) {
        let dir = std::env::temp_dir().join("stormblock-fstemplate-test");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(format!("{}.slab", Uuid::new_v4().simple()));
        let p = path.to_str().unwrap().to_string();
        let dev = FileDevice::open_with_capacity(&p, size).await.unwrap();
        let mut vm = VolumeManager::new(slot_size);
        vm.add_backing_device(RaidArrayId(Uuid::new_v4()), Arc::new(dev)).await;
        // Arc'd because the paths under test spawn: a take mints the
        // replacement behind the caller, and a task cannot borrow.
        (
            Arc::new(crate::lockwatch::TrackedMutex::new(vm)),
            Arc::new(tokio::sync::Mutex::new(TemplateStore::in_memory())),
            p,
        )
    }

    async fn volume(vm: &VmLock, id: VolumeId) -> Arc<dyn BlockDevice> {
        vm.lock().await.get_volume(&id).expect("volume exists")
    }

    /// `FROM` a sealed template: the child is that filesystem, not a new one.
    ///
    /// This is the layering a container build does, expressed as volumes. The
    /// point is what it costs — the parent's blocks are shared through the
    /// extent map's refcounts, so a runtime five images have in common is
    /// stored once — and the property that makes it safe: a snapshot owns a
    /// complete map of its own, so nothing reads *through* the parent.
    #[tokio::test]
    async fn a_template_can_be_built_from_another() {
        let (vm, store, _path) = node(2 * 1024 * 1024 * 1024).await;

        let base = create(
            &vm,
            &store,
            &TemplateSpec {
                label: "base".to_string(),
                seed: vec![SeedFile {
                    path: "/runtime".to_string(),
                    contents: vec![0xab; 512 * 1024],
                }],
                ..TemplateSpec::new("base-runtime", 64 * 1024 * 1024)
            },
        )
        .await
        .unwrap();
        assert_eq!(base.state, TemplateState::Ready);

        let child = create(
            &vm,
            &store,
            &TemplateSpec::new("app", 64 * 1024 * 1024).from_parent("base-runtime"),
        )
        .await
        .unwrap();

        // Already a filesystem: there is nothing to format, so it is waiting
        // for content rather than for a mkfs.
        assert_eq!(child.state, TemplateState::AwaitingSeed);
        assert_eq!(child.parent_id, Some(base.id));
        assert_eq!(child.fs, base.fs, "the child is the parent's filesystem");
        assert_eq!(child.journal, base.journal);

        // The parent's contents came with it.
        let raw = volume(&vm, VolumeId(child.raw_volume_id.unwrap())).await;
        let got = crate::fs::files::read_file(&raw, "/runtime")
            .await
            .expect("the parent's file is present in the child");
        assert_eq!(got.len(), 512 * 1024);

        // …but not the parent's identity. Two children of one parent must not
        // both claim its filesystem UUID, and with metadata_csum that UUID
        // seeds every checksum, so it is stamped at creation rather than left
        // to be fixed up later.
        let layout = ext4::read_layout(&raw).await.unwrap();
        assert_ne!(
            Some(layout.uuid),
            base.fs_uuid,
            "the child kept its parent's filesystem uuid"
        );
        drop(raw);

        // And it seals like any other template.
        let sealed = seal(&vm, &store, &child.id, false).await.unwrap();
        assert_eq!(sealed.state, TemplateState::Ready);
        assert!(sealed.clone_source().is_some());
    }

    /// The chain a system is actually built as: scratch → runtime → app →
    /// config, each level `FROM` the last.
    ///
    /// Depth is the thing most likely to have an unnoticed limit, and here it
    /// is free: `create_snapshot` clones an extent map and raises a refcount,
    /// so every level owns a *complete* map and nothing reads through its
    /// parent. A four-deep chain is four independent filesystems that happen
    /// to share most of their blocks — not four levels of indirection.
    #[tokio::test]
    async fn layers_stack_to_any_depth() {
        let (vm, store, _path) = node(4 * 1024 * 1024 * 1024).await;

        let seed = |path: &str, byte: u8, len: usize| SeedFile {
            path: path.to_string(),
            contents: vec![byte; len],
        };

        // scratch → the runtime
        let runtime = create(
            &vm,
            &store,
            &TemplateSpec {
                seed: vec![seed("/stormd", 0xaa, 256 * 1024)],
                ..TemplateSpec::new("l-runtime", 64 * 1024 * 1024)
            },
        )
        .await
        .unwrap();

        // FROM the runtime → the app
        let app = create(
            &vm,
            &store,
            &TemplateSpec::new("l-app", 64 * 1024 * 1024).from_parent("l-runtime"),
        )
        .await
        .unwrap();
        {
            let dev = volume(&vm, VolumeId(app.raw_volume_id.unwrap())).await;
            crate::fs::files::write_files(&dev, &[seed("/app/netwatch", 0xbb, 128 * 1024)])
                .await
                .unwrap();
        }
        let app = seal(&vm, &store, &app.id, false).await.unwrap();

        // FROM the app → this deployment's config
        let deploy = create(
            &vm,
            &store,
            &TemplateSpec::new("l-deploy", 64 * 1024 * 1024).from_parent("l-app"),
        )
        .await
        .unwrap();
        {
            let dev = volume(&vm, VolumeId(deploy.raw_volume_id.unwrap())).await;
            crate::fs::files::write_files(&dev, &[seed("/etc/netwatch.toml", 0xcc, 512)])
                .await
                .unwrap();
        }
        let deploy = seal(&vm, &store, &deploy.id, false).await.unwrap();

        // Lineage is a chain, not a star.
        assert_eq!(app.parent_id, Some(runtime.id));
        assert_eq!(deploy.parent_id, Some(app.id));

        // Every level's contents accumulate, and the deepest has all three.
        let dev = volume(&vm, deploy.clone_source().unwrap()).await;
        for (path, len) in [
            ("/stormd", 256 * 1024),
            ("/app/netwatch", 128 * 1024),
            ("/etc/netwatch.toml", 512),
        ] {
            let got = crate::fs::files::read_file(&dev, path)
                .await
                .unwrap_or_else(|e| panic!("{path} missing at the deepest level: {e}"));
            assert_eq!(got.len(), len, "{path} truncated");
        }
        drop(dev);

        // And the middle of the chain is still itself: the app has the
        // runtime and its own binary, and not the deployment's config.
        let dev = volume(&vm, app.clone_source().unwrap()).await;
        assert!(crate::fs::files::read_file(&dev, "/stormd").await.is_ok());
        assert!(crate::fs::files::read_file(&dev, "/app/netwatch").await.is_ok());
        assert!(
            crate::fs::files::read_file(&dev, "/etc/netwatch.toml").await.is_err(),
            "a parent must not see what its child added"
        );
        drop(dev);

        // A clone of the deepest level is what a pod would get.
        let c = clone_template(&vm, &store, "l-deploy", &CloneSpec::new("l-pod"))
            .await
            .unwrap();
        let dev = volume(&vm, c.volume_id).await;
        assert!(crate::fs::files::read_file(&dev, "/stormd").await.is_ok());
        assert!(crate::fs::files::read_file(&dev, "/etc/netwatch.toml").await.is_ok());
    }

    /// A runtime clone is the stack, flattened, for free.
    ///
    /// This is the property the whole design rests on, so it is worth
    /// demonstrating rather than asserting. A pod does not mount a stack of
    /// layers and does not compose anything: `create_snapshot` hands it a
    /// **complete extent map** whose entries point straight at whichever slab
    /// slot holds each block, wherever in the chain that block was written.
    /// One map, direct references across the stack, no indirection at read
    /// time and no chain to walk however deep the chain was.
    ///
    /// Writes land only in the clone — copy-on-write against slots the
    /// goldens still share — so the stack underneath is untouched and the
    /// clone can simply be thrown away.
    ///
    /// The cost is a slot, not a copy: real slab usage grows by what the
    /// clone *writes*, not by what it can *see*. Measured here: a clone of a
    /// 9 MiB stack costs one slot — the clone stamping its own filesystem
    /// identity — and a 4 KiB write into it costs two more, the data slot and
    /// the metadata slot it dirties. Slot granularity, not byte count, is
    /// what a write actually costs.
    ///
    /// Two consequences worth stating plainly, because they are easy to get
    /// backwards:
    ///
    /// 1. **Depth has no read cost, at any depth.** The map is flat by
    ///    construction, so a twelve-level stack reads exactly as fast as a
    ///    one-level one. The reason to squash is space — each level carries
    ///    its own filesystem metadata and rounds its writes up to a slot —
    ///    and never latency. A clone costs a slot and no copying, so it is
    ///    minted when claimed; nothing is parked in advance (#137).
    /// 2. **A write never reaches the levels underneath.** Copy-on-write
    ///    takes fresh slab space and rewrites only this volume's map; the
    ///    goldens keep their refcounts and their bytes. Asserted below by
    ///    reading the golden back after the clone has written to it.
    #[tokio::test]
    async fn a_clone_flattens_the_stack_and_writes_only_to_itself() {
        let slot = 4 * 1024 * 1024;
        let (vm, store, _path) = node_with_slots(4 * 1024 * 1024 * 1024, slot).await;

        async fn used_slots(vm: &VmLock) -> u64 {
            let m = vm.lock().await;
            let reg = m.registry().read().await;
            reg.total_free_slots()
        }

        // runtime → app: two levels, real content in each.
        create(
            &vm,
            &store,
            &TemplateSpec {
                seed: vec![SeedFile {
                    path: "/stormd".to_string(),
                    contents: vec![0xaa; 8 * 1024 * 1024],
                }],
                ..TemplateSpec::new("flat-runtime", 128 * 1024 * 1024)
            },
        )
        .await
        .unwrap();

        let app = create(
            &vm,
            &store,
            &TemplateSpec::new("flat-app", 128 * 1024 * 1024).from_parent("flat-runtime"),
        )
        .await
        .unwrap();
        {
            let dev = volume(&vm, VolumeId(app.raw_volume_id.unwrap())).await;
            crate::fs::files::write_files(
                &dev,
                &[SeedFile { path: "/app".to_string(), contents: vec![0xbb; 1024 * 1024] }],
            )
            .await
            .unwrap();
        }
        seal(&vm, &store, &app.id, false).await.unwrap();

        // What a pod gets.
        let free_before = used_slots(&vm).await;
        let pod = clone_template(&vm, &store, "flat-app", &CloneSpec::new("flat-pod"))
            .await
            .unwrap();
        let free_after_clone = used_slots(&vm).await;

        // Cloning does not copy the stack. It copies a map, raises refcounts,
        // and pays only for stamping the clone's own filesystem identity —
        // one slot, against the 9 MiB of content the clone can now read,
        // which would be three slots at minimum if it were copied.
        let clone_cost = free_before - free_after_clone;
        assert!(
            clone_cost <= 1,
            "cloning cost {clone_cost} slots; it should share the stack, not copy it"
        );

        // And the clone sees the whole stack through that one map.
        let dev = volume(&vm, pod.volume_id).await;
        assert_eq!(
            crate::fs::files::read_file(&dev, "/stormd").await.unwrap().len(),
            8 * 1024 * 1024,
            "the runtime's file, written two levels down"
        );
        assert_eq!(
            crate::fs::files::read_file(&dev, "/app").await.unwrap().len(),
            1024 * 1024
        );

        // Writing touches only the clone.
        crate::fs::files::write_files(
            &dev,
            &[SeedFile { path: "/run/state".to_string(), contents: vec![0xdd; 4096] }],
        )
        .await
        .unwrap();
        drop(dev);
        let free_after_write = used_slots(&vm).await;
        assert!(
            free_after_write < free_after_clone,
            "the write consumed nothing; copy-on-write should have taken a slot"
        );

        // The golden underneath never saw it.
        let app_dev = volume(
            &vm,
            store.lock().await.by_name("flat-app").unwrap().clone_source().unwrap(),
        )
        .await;
        assert!(
            crate::fs::files::read_file(&app_dev, "/run/state").await.is_err(),
            "a pod's write reached the golden it was cloned from"
        );

        println!(
            "clone of a 9 MiB stack cost {clone_cost} slot(s); a 4 KiB write into it cost {} slot(s) of {} MiB",
            free_after_clone - free_after_write,
            slot / 1048576
        );
    }

    /// **These are not overlay layers.** Each level is a complete filesystem
    /// on a block device of its own; nothing is composed at mount time and
    /// nothing reads through a parent.
    ///
    /// The proof is deleting the parent. Under an overlay model a child is a
    /// diff and loses its lower layer with it. Here the child kept a complete
    /// extent map when it was cloned, and the blocks it shares are
    /// refcounted rather than borrowed — so the parent's *entry* goes and the
    /// child's contents do not.
    #[tokio::test]
    async fn a_child_survives_its_parent_being_deleted() {
        let (vm, store, _path) = node(2 * 1024 * 1024 * 1024).await;

        create(
            &vm,
            &store,
            &TemplateSpec {
                seed: vec![SeedFile {
                    path: "/stormd".to_string(),
                    contents: vec![0xaa; 512 * 1024],
                }],
                ..TemplateSpec::new("orphan-base", 64 * 1024 * 1024)
            },
        )
        .await
        .unwrap();

        let child = create(
            &vm,
            &store,
            &TemplateSpec::new("orphan-child", 64 * 1024 * 1024).from_parent("orphan-base"),
        )
        .await
        .unwrap();
        {
            let dev = volume(&vm, VolumeId(child.raw_volume_id.unwrap())).await;
            crate::fs::files::write_files(
                &dev,
                &[SeedFile { path: "/app".to_string(), contents: vec![0xbb; 64 * 1024] }],
            )
            .await
            .unwrap();
        }
        let child = seal(&vm, &store, &child.id, false).await.unwrap();

        // The parent goes entirely — entry and volumes.
        let base_id = store.lock().await.by_name("orphan-base").map(|t| t.id).unwrap();
        delete(&vm, &store, &base_id, true, true).await.unwrap();
        assert!(
            store.lock().await.by_name("orphan-base").is_none(),
            "the parent should be gone"
        );

        // The child is untouched: its own file, and the parent's.
        let dev = volume(&vm, child.clone_source().unwrap()).await;
        let inherited = crate::fs::files::read_file(&dev, "/stormd")
            .await
            .expect("the parent's file must survive the parent");
        assert_eq!(inherited.len(), 512 * 1024);
        assert_eq!(inherited[0], 0xaa, "and still be the right bytes");
        assert_eq!(
            crate::fs::files::read_file(&dev, "/app").await.unwrap().len(),
            64 * 1024
        );
        drop(dev);

        // And it still clones, which is what a pod actually needs.
        let c = clone_template(&vm, &store, "orphan-child", &CloneSpec::new("orphan-pod"))
            .await
            .unwrap();
        let dev = volume(&vm, c.volume_id).await;
        assert_eq!(
            crate::fs::files::read_file(&dev, "/stormd").await.unwrap().len(),
            512 * 1024
        );
    }

    /// Lineage has to be visible from outside, or "rebuild everything built
    /// on this base" is a question only the engine can answer — and the thing
    /// that wants to ask is not the engine.
    #[tokio::test]
    async fn a_childs_parent_is_visible_in_the_api() {
        let (vm, store, _path) = node(1024 * 1024 * 1024).await;
        let base = create(&vm, &store, &TemplateSpec::new("lineage-base", 64 * 1024 * 1024))
            .await
            .unwrap();
        let child = create(
            &vm,
            &store,
            &TemplateSpec::new("lineage-child", 64 * 1024 * 1024).from_parent("lineage-base"),
        )
        .await
        .unwrap();

        let j = child.json();
        assert_eq!(
            j.get("parent_id").and_then(|v| v.as_str()),
            Some(base.id.to_string().as_str()),
            "a child must name its parent in the API, not only on disk"
        );
        // A template with no parent says so, rather than omitting the field
        // and leaving a consumer to guess whether it was asked.
        assert!(base.json().get("parent_id").is_some());
        assert!(base.json()["parent_id"].is_null());
    }

    /// Formatting over a parent would destroy the thing the parent is for.
    #[tokio::test]
    async fn from_parent_refuses_to_also_format() {
        let (vm, store, _path) = node(1024 * 1024 * 1024).await;
        create(&vm, &store, &TemplateSpec::new("base2", 64 * 1024 * 1024)).await.unwrap();

        let mut spec = TemplateSpec::new("app2", 64 * 1024 * 1024).from_parent("base2");
        spec.format_in_core = true; // asking for both
        assert!(matches!(
            create(&vm, &store, &spec).await,
            Err(TemplateError::Invalid(_))
        ));
    }

    /// A parent that is not sealed has no snapshot to descend from.
    #[tokio::test]
    async fn from_parent_requires_a_sealed_parent() {
        let (vm, store, _path) = node(1024 * 1024 * 1024).await;
        let mut unsealed = TemplateSpec::new("half", 64 * 1024 * 1024);
        unsealed.format_in_core = false;
        create(&vm, &store, &unsealed).await.unwrap();

        assert!(matches!(
            create(&vm, &store, &TemplateSpec::new("app3", 64 * 1024 * 1024).from_parent("half"))
                .await,
            Err(TemplateError::Conflict(_))
        ));
    }

    #[tokio::test]
    async fn create_formats_seals_and_clones() {
        let (vm, store, path) = node(2 * 1024 * 1024 * 1024).await;

        let spec = TemplateSpec {
            label: "storm".to_string(),
            ..TemplateSpec::new("ext4-64m", 64 * 1024 * 1024)
        };
        let t = create(&vm, &store, &spec).await.unwrap();
        assert_eq!(t.state, TemplateState::Ready);
        assert_eq!(t.fs, FsKind::Ext4);

        // Thin volumes have 4 KiB sectors, and the kernel refuses to mount a
        // filesystem with smaller blocks than that (#40) — even though fsck is
        // perfectly happy with one.
        let sealed_dev = volume(&vm, t.clone_source().unwrap()).await;
        let layout = ext4::read_layout(&sealed_dev).await.unwrap();
        assert!(
            layout.block_size >= sealed_dev.block_size() as u64,
            "{}-byte blocks on a {}-byte-sector volume will not mount",
            layout.block_size,
            sealed_dev.block_size()
        );
        assert!(t.journal, "the ext4 profile carries one");
        assert!(t.metadata_csum && t.csum_seed, "and the checksums, seeded");
        let template_uuid = t.fs_uuid.expect("template carries a uuid");

        // A template costs the metadata it actually wrote, not the size of the
        // filesystem it describes.
        let sealed = vm.lock().await.get_volume_handle(&t.clone_source().unwrap()).unwrap();
        let allocated = sealed.allocated().await;
        assert!(allocated < 16 * 1024 * 1024, "template allocated {allocated} bytes");

        let clone = clone_template(&vm, &store, "ext4-64m", &CloneSpec::new("pvc-1"))
            .await
            .unwrap();
        let dev = volume(&vm, clone.volume_id).await;
        let l = ext4::read_layout(&dev).await.unwrap();
        assert_eq!(l.label, "storm", "clone inherits the template's label");
        assert!(l.clean);
        assert_ne!(l.uuid, template_uuid, "every clone needs its own identity");
        assert_eq!(Some(l.uuid), clone.fs_uuid);
        // The stamp must leave the filesystem checkable, not merely readable.
        assert!(ext4::check(&dev).await.unwrap().is_clean());
        assert_eq!(store.lock().await.by_name("ext4-64m").unwrap().clones, 1);

        // Two clones of one template must not collide either.
        let second =
            clone_template(&vm, &store, &clone.template_id.unwrap().to_string(), &CloneSpec::new("pvc-2"))
                .await
                .unwrap();
        assert_ne!(second.fs_uuid, clone.fs_uuid);

        // ...and the template itself is untouched by either.
        let tdev = volume(&vm, t.clone_source().unwrap()).await;
        assert_eq!(ext4::read_layout(&tdev).await.unwrap().uuid, template_uuid);

        let _ = std::fs::remove_file(path);
    }

    /// An XFS blank (#147): formatted by `mkfs-xfs`, sealed after `fio-xfs`
    /// walks it, and every clone — a claim is one — answers to its own UUID
    /// while the metadata keeps the blank's, as `xfs_admin -U` leaves it.
    #[tokio::test]
    async fn an_xfs_template_formats_seals_and_clones_with_fresh_identity() {
        let (vm, store, path) = node(4 * 1024 * 1024 * 1024).await;
        let spec = TemplateSpec {
            fs: FsKind::Xfs,
            label: "data".to_string(),
            ..TemplateSpec::new("xfs-1g", 1024 * 1024 * 1024)
        };
        let t = create(&vm, &store, &spec).await.unwrap();
        assert_eq!((t.state, t.fs, t.journal), (TemplateState::Ready, FsKind::Xfs, true));
        assert!(t.metadata_csum, "v5, CRCs");
        let template_uuid = t.fs_uuid.unwrap();
        let source = t.clone_source().unwrap();
        {
            let m = vm.lock().await;
            let info = m.fs_info(&source).cloned().unwrap();
            assert_eq!((info.kind.as_str(), info.uuid), ("xfs", Some(template_uuid)));
            assert!(m.is_sealed(&source));
        }
        // The log mkfs.xfs zeroes is a discard on a thin volume: the blank
        // costs its metadata, not the log.
        let allocated = vm.lock().await.get_volume_handle(&source).unwrap().allocated().await;
        assert!(allocated < 32 * 1024 * 1024, "an XFS blank allocated {allocated} bytes");

        let a = claim(&vm, &store, "xfs-1g", &ClaimSpec { size_bytes: None, label: Some("pvc-a".into()) })
            .await
            .unwrap();
        let b = clone_template(&vm, &store, "xfs-1g", &CloneSpec::new("pvc-b")).await.unwrap();
        assert!(a.verified && b.verified, "the stamp was read back");
        assert_ne!(a.fs_uuid, b.fs_uuid);
        for c in [&a, &b] {
            assert_ne!(c.fs_uuid, Some(template_uuid));
            let dev = volume(&vm, c.volume_id).await;
            let l = xfs::read_layout(&dev).await.unwrap();
            assert_eq!(Some(l.uuid), c.fs_uuid);
            assert_eq!(l.meta_uuid, template_uuid, "metadata keeps the blank's UUID");
            assert!(l.meta_uuid_feature);
            xfs::check(&dev).await.unwrap();
            assert_eq!(vm.lock().await.fs_info(&c.volume_id).unwrap().kind, "xfs");
        }
        assert_eq!(xfs::read_layout(&volume(&vm, a.volume_id).await).await.unwrap().label, "pvc-a");
        // The blank itself is untouched.
        assert_eq!(xfs::read_layout(&volume(&vm, source).await).await.unwrap().uuid, template_uuid);
        let _ = std::fs::remove_file(path);
    }

    /// What an XFS template cannot be, refused up front rather than failed
    /// half-way.
    #[tokio::test]
    async fn xfs_templates_refuse_what_does_not_apply() {
        let (vm, store, path) = node(1024 * 1024 * 1024).await;
        let xfs_spec = |name: &str, size: u64| TemplateSpec { fs: FsKind::Xfs, ..TemplateSpec::new(name, size) };
        for (spec, why) in [
            (xfs_spec("small", 64 * 1024 * 1024), "300 MB"),
            (TemplateSpec { features: Some("^64bit".into()), ..xfs_spec("f", 512 << 20) }, "mke2fs"),
            (TemplateSpec { journal: Some(false), ..xfs_spec("j", 512 << 20) }, "log"),
            (
                TemplateSpec {
                    seed: vec![SeedFile::new("/a", b"x".to_vec())],
                    ..xfs_spec("s", 512 << 20)
                },
                "fio-xfs",
            ),
        ] {
            let e = create(&vm, &store, &spec).await.unwrap_err().to_string();
            assert!(e.contains(why), "{}: {e}", spec.name);
        }
        assert!(store.lock().await.templates.is_empty());
        assert_eq!("xfs".parse::<FsKind>().unwrap(), FsKind::Xfs);
        let _ = std::fs::remove_file(path);
    }

    /// The point of formatting inside the engine with a formatter that takes
    /// `&self`: several templates build at once. If any lock were held across
    /// a format they would queue, and the wall clock would be the sum.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn templates_format_concurrently() {
        let (vm, store, path) = node(4 * 1024 * 1024 * 1024).await;


        let mut tasks = Vec::new();
        for i in 0..4 {
            let vm = vm.clone();
            let store = store.clone();
            tasks.push(tokio::spawn(async move {
                create(
                    &vm,
                    &store,
                    &TemplateSpec::new(format!("parallel-{i}"), 128 * 1024 * 1024),
                )
                .await
            }));
        }

        let mut uuids = std::collections::HashSet::new();
        for task in tasks {
            let t = task.await.unwrap().expect("template built");
            assert_eq!(t.state, TemplateState::Ready);
            assert!(uuids.insert(t.fs_uuid.unwrap()), "templates share a UUID");
        }
        assert_eq!(store.lock().await.templates.len(), 4);

        // Each one is a real, checkable filesystem — concurrency must not have
        // let them write over each other.
        for i in 0..4 {
            let t = store.lock().await.by_name(&format!("parallel-{i}")).cloned().unwrap();
            let dev = volume(&vm, t.clone_source().unwrap()).await;
            let report = ext4::check(&dev).await.unwrap();
            assert!(report.is_clean(), "parallel-{i}: {:?}", report.problems);
        }

        let _ = std::fs::remove_file(path);
    }

    /// Clones are minted on a pod-start path, so they are minted at once too.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn clones_are_minted_concurrently_with_distinct_identity() {
        let (vm, store, path) = node(2 * 1024 * 1024 * 1024).await;

        create(&vm, &store, &TemplateSpec::new("golden", 64 * 1024 * 1024))
            .await
            .unwrap();

        let mut tasks = Vec::new();
        for i in 0..8 {
            let vm = vm.clone();
            let store = store.clone();
            tasks.push(tokio::spawn(async move {
                clone_template(&vm, &store, "golden", &CloneSpec::new(format!("pvc-{i}"))).await
            }));
        }

        let mut uuids = std::collections::HashSet::new();
        for task in tasks {
            let c = task.await.unwrap().expect("clone minted");
            assert!(uuids.insert(c.fs_uuid.unwrap()), "two clones share a UUID");
        }
        assert_eq!(store.lock().await.by_name("golden").unwrap().clones, 8);

        let _ = std::fs::remove_file(path);
    }

    #[tokio::test]
    async fn journal_and_features_are_per_template_choices() {
        let (vm, store, path) = node(4 * 1024 * 1024 * 1024).await;

        // The RouterOS shape and the Linux shape, coexisting by name.
        let plain = create(
            &vm,
            &store,
            &TemplateSpec {
                journal: Some(false),
                features: Some("^64bit,^metadata_csum".to_string()),
                ..TemplateSpec::new("ext4-nojournal-256m", 256 * 1024 * 1024)
            },
        )
        .await
        .unwrap();
        let journalled = create(
            &vm,
            &store,
            &TemplateSpec::new("ext4-journal-256m", 256 * 1024 * 1024),
        )
        .await
        .unwrap();

        for (t, want_journal) in [(&plain, false), (&journalled, true)] {
            let dev = volume(&vm, t.clone_source().unwrap()).await;
            let l = ext4::read_layout(&dev).await.unwrap();
            assert_eq!(l.has_journal, want_journal, "{}", t.name);
            assert!(!l.needs_recovery, "a fresh journal has nothing pending");
            assert!(l.clean);
            assert!(ext4::check(&dev).await.unwrap().is_clean(), "{}", t.name);
        }
        assert!(!plain.metadata_csum && !plain.sixty_four_bit);
        assert!(journalled.metadata_csum && journalled.sixty_four_bit);

        // ext2 and ext3 are the same formatter with different features.
        for (kind, journal) in [(FsKind::Ext2, false), (FsKind::Ext3, true)] {
            let t = create(
                &vm,
                &store,
                &TemplateSpec { fs: kind, ..TemplateSpec::new(kind.as_str(), 64 * 1024 * 1024) },
            )
            .await
            .unwrap();
            assert_eq!(t.journal, journal, "{}", kind.as_str());
            let dev = volume(&vm, t.clone_source().unwrap()).await;
            assert!(ext4::check(&dev).await.unwrap().is_clean(), "{}", kind.as_str());
        }

        let _ = std::fs::remove_file(path);
    }

    /// stormblock-registry#10: sealing must refuse a superblock a consumer
    /// would end up mounting read-only.
    #[tokio::test]
    async fn seal_refuses_a_dirty_filesystem() {
        let (vm, store, path) = node(1024 * 1024 * 1024).await;

        let spec = TemplateSpec {
            format_in_core: false,
            ..TemplateSpec::new("externally-formatted", 64 * 1024 * 1024)
        };
        let t = create(&vm, &store, &spec).await.unwrap();
        assert_eq!(t.state, TemplateState::AwaitingFormat);

        // Nothing formatted it yet: no filesystem, no seal.
        let err = seal(&vm, &store, &t.id, false).await.unwrap_err();
        assert!(matches!(err, TemplateError::NotSealable(_)), "{err}");

        // Format it the way an initiator would, then dirty the superblock the
        // way an unclean unmount does.
        let dev = volume(&vm, VolumeId(t.raw_volume_id.expect("awaiting format"))).await;
        ext4::format(&dev, &ext4::Ext4Params::default()).await.unwrap();
        dirty_superblock(&dev).await;

        let err = seal(&vm, &store, &t.id, false).await.unwrap_err();
        match err {
            TemplateError::NotSealable(m) => {
                assert!(m.contains("ERROR_FS"), "{m}");
                assert!(m.contains("RECOVER"), "{m}");
            }
            other => panic!("expected NotSealable, got {other}"),
        }
        assert_eq!(
            store.lock().await.get(&t.id).unwrap().state,
            TemplateState::AwaitingFormat
        );

        // force is the operator's escape hatch, and only that.
        let sealed = seal(&vm, &store, &t.id, true).await.unwrap();
        assert_eq!(sealed.state, TemplateState::Ready);

        let _ = std::fs::remove_file(path);
    }

    /// #293: a golden whose files keep their xattrs in a block of their own
    /// (Fedora's `security.selinux`, `security.capability`) clones and
    /// passes the clone verify. One block is shared by two inodes
    /// (`h_refcount` 2, as the kernel's mbcache shares identical xattrs), one
    /// is a single inode's. Each sharer counts the block in its `i_blocks`;
    /// the bitmap holds it once. mkfs-ext4 before v4.1.2 counted neither
    /// (`i-blocks-wrong`, one block over, on every such inode).
    #[tokio::test]
    async fn a_golden_with_xattr_blocks_shared_and_not_clones_clean() {
        use mkfs_ext4::fs::Filesystem;
        use mkfs_ext4::structs::xattr;

        let (vm, store, path) = node(1024 * 1024 * 1024).await;
        let spec = TemplateSpec {
            format_in_core: false,
            ..TemplateSpec::new("fedora-like", 64 * 1024 * 1024)
        };
        let t = create(&vm, &store, &spec).await.unwrap();
        let dev = volume(&vm, VolumeId(t.raw_volume_id.expect("awaiting format"))).await;
        ext4::format(&dev, &ext4::Ext4Params::default()).await.unwrap();

        let (a, b, c) = {
            let mut v = fio_ext4::Volume::open(ext4::VolumeDevice::opaque(dev.clone())).await.unwrap();
            v.mkdir_all("/usr/bin").await.unwrap();
            let a = v.write("/usr/bin/ping", b"#!ping\n").await.unwrap();
            let b = v.write("/usr/bin/arping", b"#!arping\n").await.unwrap();
            let c = v.write("/usr/bin/newuidmap", b"#!newuidmap\n").await.unwrap();
            v.flush().await.unwrap();
            (a, b, c)
        };

        {
            let mut fs = Filesystem::open(ext4::VolumeDevice::opaque(dev.clone())).await.unwrap();
            let bs = fs.block_size();
            let sectors = bs as u64 / 512;
            let mut bitmap = fs.read_block_bitmap(0).await.unwrap();
            let first = fs.group_first_block(0);
            let mut free = (0..fs.group_block_count(0) as u64)
                .rev()
                .filter(|&i| !Filesystem::<ext4::VolumeDevice>::test_bit(&bitmap, i))
                .collect::<Vec<_>>()
                .into_iter();
            // (inodes sharing it, its attributes)
            let label = |t: &str| xattr::Xattr::new("security.selinux", format!("system_u:object_r:{t}:s0\0").into_bytes());
            let blocks = [
                (vec![a, b], vec![label("ping_exec_t"), xattr::Xattr::new("security.capability", vec![1u8; 20]), xattr::Xattr::new("user.pad", vec![b'p'; 600])]),
                (vec![c], vec![label("bin_t"), xattr::Xattr::new("user.pad", vec![b'q'; 600])]),
            ];
            let mut used = 0u32;
            for (inodes, attrs) in &blocks {
                let index = free.next().expect("a free block in group 0");
                let block = first + index;
                let mut buf = xattr::write_block_xattrs(bs as usize, attrs).unwrap();
                mkfs_ext4::bytes::put_u32(&mut buf, xattr::block_off::H_REFCOUNT, inodes.len() as u32);
                if fs.has_metadata_csum() {
                    xattr::stamp_block_csum(&mut buf, fs.csum_seed(), block);
                }
                fs.write_block(block, &buf).await.unwrap();
                for &ino in inodes {
                    let mut inode = fs.read_inode(ino).await.unwrap();
                    inode.file_acl = block;
                    inode.blocks += sectors;
                    fs.write_inode(ino, &inode).await.unwrap();
                }
                Filesystem::<ext4::VolumeDevice>::set_bit(&mut bitmap, index, true);
                used += 1;
            }
            let mut desc = fs.group_descs()[0];
            fs.write_block(desc.block_bitmap, &bitmap).await.unwrap();
            fs.stamp_bitmap_csum(&mut desc, &bitmap, true);
            desc.free_blocks_count -= used;
            fs.group_descs_mut()[0] = desc;
            fs.flush_group_descs().await.unwrap();
            fs.superblock_mut().free_blocks_count -= u64::from(used);
            fs.flush_superblock().await.unwrap();
        }
        let report = ext4::check(&dev).await.unwrap();
        assert!(report.is_clean(), "the golden itself: {:?}", report.problems);

        let sealed = seal(&vm, &store, &t.id, false).await.unwrap();
        assert_eq!(sealed.state, TemplateState::Ready);
        // The clone verify runs the same check on the stamped clone.
        let clone = clone_template(&vm, &store, "fedora-like", &CloneSpec::new("vm-1")).await.unwrap();
        assert!(clone.verified, "the clone was checked before it was handed out");
        let cdev = volume(&vm, clone.volume_id).await;
        let report = ext4::check(&cdev).await.unwrap();
        assert!(report.is_clean(), "the clone: {:?}", report.problems);

        let _ = std::fs::remove_file(path);
    }

    /// #336: a template is recorded `Ready` only once its volume is sealed.
    /// While the seal waits on the volume manager, the template still reads
    /// as it was; a seal cancelled there leaves template and volume unsealed
    /// alike, and a later seal finishes both.
    #[tokio::test]
    async fn a_template_is_ready_only_once_its_volume_is_sealed() {
        let (vm, store, path) = node(1024 * 1024 * 1024).await;
        let spec = TemplateSpec {
            format_in_core: false,
            ..TemplateSpec::new("sealed-in-order", 64 * 1024 * 1024)
        };
        let t = create(&vm, &store, &spec).await.unwrap();
        let raw = VolumeId(t.raw_volume_id.expect("awaiting format"));
        let dev = volume(&vm, raw).await;
        ext4::format(&dev, &ext4::Ext4Params::default()).await.unwrap();
        drop(dev);

        // The seal takes the manager twice: to fetch its volume, then to
        // seal it. The lock is fair (FIFO): held, the seal queues; released
        // and taken again at once, the seal has it first (its fetch) and we
        // have it next, while the seal checks the filesystem and then
        // queues for its second take. That is where the old order had
        // already recorded the template `Ready`.
        let held = vm.lock().await;
        let task = {
            let (vm, store, id) = (vm.clone(), store.clone(), t.id);
            tokio::spawn(async move { seal(&vm, &store, &id, false).await })
        };
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        drop(held);
        let held = vm.lock().await;
        tokio::time::sleep(std::time::Duration::from_millis(1000)).await;
        assert!(!task.is_finished(), "the seal waits for the volume manager");
        assert_eq!(
            store.lock().await.get(&t.id).unwrap().state,
            TemplateState::AwaitingFormat,
            "not Ready while its volume is not sealed"
        );
        // Cancelled there (a caller that went away, before #336's task).
        task.abort();
        let _ = task.await;
        assert!(!held.is_sealed(&raw));
        drop(held);
        assert_eq!(store.lock().await.get(&t.id).unwrap().state, TemplateState::AwaitingFormat);
        assert!(!vm.lock().await.is_sealed(&raw), "template and volume agree");

        let sealed = seal(&vm, &store, &t.id, false).await.unwrap();
        assert_eq!(sealed.state, TemplateState::Ready);
        assert!(vm.lock().await.is_sealed(&raw));

        // A stop between the two (the volume sealed, the template not yet
        // recorded): the start after finishes the record, never reformats.
        let u = create(&vm, &store, &TemplateSpec { format_in_core: false, ..TemplateSpec::new("cut-between", 64 * 1024 * 1024) })
            .await
            .unwrap();
        let uraw = VolumeId(u.raw_volume_id.unwrap());
        let dev = volume(&vm, uraw).await;
        ext4::format(&dev, &ext4::Ext4Params::default()).await.unwrap();
        let fs_uuid = ext4::read_layout(&dev).await.unwrap().uuid;
        drop(dev);
        vm.lock().await.seal_volume(uraw, None).await.unwrap();
        let resumed = resume_formats(&vm, &store, &std::collections::HashSet::new()).await;
        assert!(resumed.iter().any(|(n, r)| n == "cut-between" && r.is_ok()), "{resumed:?}");
        let rec = store.lock().await.get(&u.id).unwrap().clone();
        assert_eq!(rec.state, TemplateState::Ready);
        assert_eq!(rec.fs_uuid, Some(fs_uuid), "the filesystem it had, not a new format");

        let _ = std::fs::remove_file(path);
    }

    /// Set the flags an unclean unmount leaves behind, by hand.
    async fn dirty_superblock(dev: &Arc<dyn BlockDevice>) {
        use mkfs_ext4::features::IncompatFeatures;
        use mkfs_ext4::structs::superblock::state;
        let target = ext4::VolumeDevice::opaque(dev.clone());
        let mut fs = mkfs_ext4::fs::Filesystem::open(target).await.unwrap();
        let sb = fs.superblock_mut();
        sb.state = state::VALID_FS | state::ERROR_FS;
        sb.feature_incompat |= IncompatFeatures::RECOVER;
        fs.flush_superblock().await.unwrap();
    }

    /// A clone of a 32 MiB template checks out, on 4 MiB slots (#46).
    ///
    /// At this geometry the inode table runs from 4 KiB to ~2 MiB and the root
    /// directory's data block lands just past it — inside the *second* half of
    /// the first 4 MiB slot. The clone's UUID stamp writes the superblock,
    /// which copies that slot; a copy that stopped at 2 MiB left the inode
    /// table intact and the directory blocks reading back as zeros, which is
    /// exactly what the report described. Small slots never showed it, because
    /// the short transfer was capped at 2 MiB.
    #[tokio::test]
    async fn a_32mib_template_clones_clean_on_full_size_slots() {
        for slot in [4 * 1024 * 1024u64, 8 * 1024 * 1024] {
            let (vm, store, path) = node_with_slots(2 * 1024 * 1024 * 1024, slot).await;
            let t = create(&vm, &store, &TemplateSpec::new("ext4-32m", 32 * 1024 * 1024))
                .await
                .unwrap_or_else(|e| panic!("{slot}-byte slots: creating the template: {e}"));
            assert_eq!(t.state, TemplateState::Ready);

            // verify is on by default, so a clone that does not check out comes
            // back as an error rather than as a volume.
            let c = clone_template(&vm, &store, "ext4-32m", &CloneSpec::new("verify-32m"))
                .await
                .unwrap_or_else(|e| panic!("{slot}-byte slots: {e}"));
            assert!(c.verified);
            assert_ne!(c.fs_uuid, t.fs_uuid, "the clone carries its own identity");

            // And read the root directory back through the filesystem itself,
            // rather than trusting the check alone.
            let dev = volume(&vm, c.volume_id).await;
            let layout = ext4::read_layout(&dev).await.unwrap();
            assert_eq!(layout.uuid, c.fs_uuid.unwrap());

            let _ = std::fs::remove_file(path);
        }
    }

    #[tokio::test]
    async fn clones_diverge_from_the_template_and_each_other() {
        let (vm, store, path) = node(2 * 1024 * 1024 * 1024).await;
        let t = create(&vm, &store, &TemplateSpec::new("t", 64 * 1024 * 1024))
            .await
            .unwrap();

        let a = clone_template(&vm, &store, "t", &CloneSpec::new("a")).await.unwrap();
        let b = clone_template(&vm, &store, "t", &CloneSpec::new("b")).await.unwrap();

        // Write into a data region of clone a; b and the template keep zeros.
        let dev_a = volume(&vm, a.volume_id).await;
        let payload = vec![0xA5u8; 4096];
        let off = 32 * 1024 * 1024;
        let mut done = 0;
        while done < payload.len() {
            done += dev_a.write(off + done as u64, &payload[done..]).await.unwrap();
        }

        let dev_b = volume(&vm, b.volume_id).await;
        let mut got = vec![0u8; 4096];
        dev_b.read(off, &mut got).await.unwrap();
        assert!(got.iter().all(|&x| x == 0), "clone b saw clone a's write");

        let dev_t = volume(&vm, t.clone_source().unwrap()).await;
        dev_t.read(off, &mut got).await.unwrap();
        assert!(got.iter().all(|&x| x == 0), "the template was written through");

        let _ = std::fs::remove_file(path);
    }

    #[tokio::test]
    async fn duplicate_names_and_unsealed_clones_are_refused() {
        let (vm, store, path) = node(1024 * 1024 * 1024).await;

        create(&vm, &store, &TemplateSpec::new("dup", 64 * 1024 * 1024)).await.unwrap();
        let err = create(&vm, &store, &TemplateSpec::new("dup", 64 * 1024 * 1024))
            .await
            .unwrap_err();
        assert!(matches!(err, TemplateError::Exists(_)), "{err}");

        let raw = create(
            &vm,
            &store,
            &TemplateSpec { format_in_core: false, ..TemplateSpec::new("raw", 64 * 1024 * 1024) },
        )
        .await
        .unwrap();
        let err = clone_template(&vm, &store, "raw", &CloneSpec::new("c")).await.unwrap_err();
        assert!(matches!(err, TemplateError::Conflict(_)), "{err}");
        assert!(clone_template(&vm, &store, "nope", &CloneSpec::new("c")).await.is_err());
        assert_eq!(raw.state, TemplateState::AwaitingFormat);

        let _ = std::fs::remove_file(path);
    }

    /// A sealed template owns exactly one volume, and deleting it takes that
    /// volume with it — clones and all (#47).
    #[tokio::test]
    async fn a_template_costs_one_volume_and_purges_it() {
        let (vm, store, path) = node(2 * 1024 * 1024 * 1024).await;
        let t = create(&vm, &store, &TemplateSpec::new("t", 64 * 1024 * 1024))
            .await
            .unwrap();

        // The scratch volume went at seal: the sealed snapshot holds its own
        // refcounted extents and does not need its origin.
        assert!(t.raw_volume_id.is_none(), "the scratch volume outlived the seal");
        let named: Vec<String> = vm
            .lock()
            .await
            .list_volumes()
            .await
            .into_iter()
            .map(|(_, n, _, _)| n)
            .filter(|n| n.starts_with("fstemplate-"))
            .collect();
        assert_eq!(named.len(), 1, "one template, one volume: {named:?}");

        let c = clone_template(&vm, &store, "t", &CloneSpec::new("c")).await.unwrap();

        // Descendants no longer block the purge — a snapshot keeps its own
        // reference to every extent, so the clone is untouched by this.
        let purged = delete(&vm, &store, &t.id, true, false).await.unwrap();
        assert_eq!(purged.len(), 1, "the sealed volume goes");
        assert!(store.lock().await.find("t").is_none());
        assert!(vm.lock().await.get_volume(&c.volume_id).is_some(), "the clone survived");
        let _ = std::fs::remove_file(path);
    }

    /// A clone that fails its verify is really gone before the caller is told
    /// it was discarded (#48).
    ///
    /// The clone carries the *caller's* name — `pvc-1`, not `fstemplate-…` —
    /// so one left behind is indistinguishable from a live consumer volume and
    /// no sweeper can ever find it. Being actually gone is the only guarantee
    /// available.
    #[tokio::test]
    async fn a_discarded_clone_is_really_gone_before_the_caller_is_told() {
        let (vm, store, path) = node(2 * 1024 * 1024 * 1024).await;
        let t = create(&vm, &store, &TemplateSpec::new("t", 64 * 1024 * 1024)).await.unwrap();

        // Wreck the sealed template's filesystem so every clone of it fails
        // its own verify. The clone inherits the damage copy-on-write. A
        // sealed volume refuses writes (#76), so the wrecking has to unseal
        // it first — which is the guard working, not a nuisance.
        {
            let id = t.clone_source().unwrap();
            vm.lock().await.unseal_volume(id).await.unwrap();
            let sealed = volume(&vm, id).await;
            let mut wreck = vec![0xFFu8; 8192];
            wreck[..1024].fill(0);
            sealed.write(0, &wreck).await.unwrap();
            drop(sealed);
            vm.lock().await.seal_volume(id, None).await.unwrap();
        }

        let before: Vec<String> = vm
            .lock()
            .await
            .list_volumes()
            .await
            .into_iter()
            .map(|(_, n, _, _)| n)
            .collect();

        let err = clone_template(&vm, &store, "t", &CloneSpec::new("pvc-1"))
            .await
            .expect_err("a clone of a wrecked template must not be handed out");

        // Whatever it says, it must not claim a discard that did not happen.
        match &err {
            TemplateError::Internal(m) => {
                assert!(m.contains("was discarded"), "{m}");
            }
            TemplateError::Leaked { volume_id, message } => {
                panic!("the clone leaked as {volume_id}: {message}");
            }
            other => panic!("unexpected error: {other}"),
        }

        // And it is gone — by name, which is the only handle anyone has.
        let after: Vec<String> = vm
            .lock()
            .await
            .list_volumes()
            .await
            .into_iter()
            .map(|(_, n, _, _)| n)
            .collect();
        assert_eq!(after.len(), before.len(), "the failed clone leaked: {after:?}");
        assert!(!after.contains(&"pvc-1".to_string()), "{after:?}");

        // It is also not something the orphan sweep could have cleaned up
        // afterwards, which is why it had to go now.
        let nothing = std::collections::HashSet::new();
        assert!(
            !orphans(&vm, &store, &nothing).await.iter().any(|o| o.name == "pvc-1"),
            "a caller-named clone is invisible to the template sweep by design"
        );

        let _ = std::fs::remove_file(path);
    }

    /// A leaked volume names itself, because nothing else can find it: a clone
    /// carries the caller's name, not the template prefix (#48).
    #[test]
    fn a_leak_error_carries_the_volume_id() {
        let id = Uuid::new_v4();
        let e = TemplateError::Leaked {
            volume_id: id,
            message: "clone pvc-1 did not check out (bad) — and it could NOT be discarded: busy"
                .to_string(),
        };
        let rendered = e.to_string();
        assert!(rendered.contains(&id.to_string()), "{rendered}");
        assert!(rendered.contains("could NOT be discarded"), "{rendered}");
        assert!(rendered.contains("leaked"), "{rendered}");
    }

    /// The sweep must never offer up something this node is serving (#48).
    #[tokio::test]
    async fn an_attached_orphan_is_not_reclaimable() {
        let (vm, store, path) = node(2 * 1024 * 1024 * 1024).await;
        let t = create(&vm, &store, &TemplateSpec::new("t", 64 * 1024 * 1024)).await.unwrap();
        let sealed = t.sealed_volume_id.unwrap();

        // The state #47 leaves behind: the store forgets it, the volume stays.
        delete(&vm, &store, &t.id, false, false).await.unwrap();

        // With nothing attached it is debris, and reclaimable.
        let nothing = std::collections::HashSet::new();
        assert_eq!(orphans(&vm, &store, &nothing).await.len(), 1);

        // Attached, it is not — even though it is just as unclaimed.
        let attached: std::collections::HashSet<Uuid> = [sealed].into_iter().collect();
        assert!(
            orphans(&vm, &store, &attached).await.is_empty(),
            "an attached volume was offered for reclamation"
        );
        assert!(reclaim_orphans(&vm, &store, &attached).await.is_empty());
        assert!(
            vm.lock().await.get_volume(&VolumeId(sealed)).is_some(),
            "the attached volume survived the sweep"
        );

        let _ = std::fs::remove_file(path);
    }

    /// The state #47 found a node in: volumes named like a template's that no
    /// template claims, because a `DELETE` without `purge` walked away from them.
    #[tokio::test]
    async fn orphaned_template_volumes_are_found_and_reclaimed() {
        let (vm, store, path) = node(2 * 1024 * 1024 * 1024).await;
        let t = create(&vm, &store, &TemplateSpec::new("t", 64 * 1024 * 1024))
            .await
            .unwrap();
        // A clone, named by its consumer: never mistaken for template debris.
        clone_template(&vm, &store, "t", &CloneSpec::new("pvc-1")).await.unwrap();

        let nothing_attached = std::collections::HashSet::new();
        assert!(
            orphans(&vm, &store, &nothing_attached).await.is_empty(),
            "a live template is not debris"
        );

        // The old behaviour, by hand: forget the template, keep its volumes.
        delete(&vm, &store, &t.id, false, false).await.unwrap();

        let found = orphans(&vm, &store, &nothing_attached).await;
        assert_eq!(found.len(), 1, "the sealed volume is now unclaimed: {found:?}");

        let gone = reclaim_orphans(&vm, &store, &nothing_attached).await;
        assert_eq!(gone.len(), 1);
        assert!(orphans(&vm, &store, &nothing_attached).await.is_empty());
        assert!(
            vm.lock()
                .await
                .list_volumes()
                .await
                .iter()
                .any(|(_, n, _, _)| n == "pvc-1"),
            "reclaiming debris must not touch a clone"
        );

        let _ = std::fs::remove_file(path);
    }

    #[tokio::test]
    async fn templates_survive_a_restart() {
        let dir = std::env::temp_dir().join(format!("sb-fstemplate-{}", Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        let (vm, _unused, path) = node(1024 * 1024 * 1024).await;

        let id = {
            let store = Arc::new(tokio::sync::Mutex::new(TemplateStore::load(&dir)));
            create(&vm, &store, &TemplateSpec::new("persisted", 64 * 1024 * 1024))
                .await
                .unwrap()
                .id
        };

        let reloaded = TemplateStore::load(&dir);
        let t = reloaded.get(&id).expect("template survived");
        assert_eq!(t.name, "persisted");
        assert_eq!(t.state, TemplateState::Ready);
        assert!(t.fs_uuid.is_some());
        assert_eq!(t.fs, FsKind::Ext4);

        let _ = std::fs::remove_file(path);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
