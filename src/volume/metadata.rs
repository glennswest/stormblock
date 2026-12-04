//! On-disk metadata persistence for volume state.
//!
//! Binary envelope: magic + version + payload length + timestamp + bincode payload + CRC32C.
//! Atomic writes via temp-file + fsync + rename. Keeps `.bak` of previous state.

use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Serialize, Deserialize};

use crate::drive::slab::SlabId;
use crate::raid::RaidArrayId;
use crate::volume::extent::VolumeId;
use crate::volume::gem::{ExtentLocation, ParityGroup};
use crate::volume::redundancy::RedundancyPolicy;
use crate::volume::thin::PhysicalExtent;

/// Magic bytes: "STRMVOL\0"
const MAGIC: [u8; 8] = *b"STRMVOL\0";

/// Current metadata format version.
///
/// V2 persists each volume's slab extent map — the piece slot tables cannot
/// express for COW snapshots (shared slots are recorded under the original
/// writer, so a snapshot's view exists only in this file). See issue #13.
///
/// V3 adds [`Retention`]: whether a volume is meant to be kept or thrown
/// away. Nothing recorded that before, so a container's root and a customer's
/// data looked identical to the engine, and anything acting on one had to be
/// told which it was by whoever happened to mount it.
///
/// V4 makes redundancy a property of the volume: each extent location
/// carries its mirror legs, a parity volume carries its stripes' parity
/// groups, and the record names the policy and the slabs the volume has
/// stopped trusting. A V3 record loads as an unreplicated volume.
///
/// V5 puts lineage, sealing and filesystem identity on the volume (#76):
/// `parent`, `sealed`, `fs`. A template is a volume that has been sealed.
///
/// V6 adds [`Access`]: whether the volume takes writes *right now*. Sealing
/// says what a volume is and only moves one way in practice; access is a
/// setting on a clone that moves both ways over its life. A V5 record loads
/// read-write, which is what every volume that predates the question was.
///
/// V9 adds the logical block size a volume is presented at (#228). It is
/// written only when a volume needs it: a payload whose volumes are all at
/// 4096 is written as V8, so a slab or a `volumes.dat` with no 512-byte
/// volume in it — every release slab — stays readable by an older engine,
/// the initramfs of a release composed on a newer appliance included.
const VERSION: u32 = 9;

/// The version written when nothing needs V9. See [`VERSION`].
const VERSION_V8: u32 = 8;

/// Whether a volume takes writes.
///
/// Not the same question as `sealed`, and both are enforced. Sealed says
/// *what a volume is*: the master copy, the thing clones are taken from, so
/// a sealed volume is always read-only whatever its access says. Access is a
/// property of a clone and changes over the clone's life — seeded read-write
/// and then published read-only, attached read-only to a rescue guest,
/// re-opened when it is that volume's turn to be written. Clearing `sealed`
/// on a volume whose access is `ReadOnly` still leaves it read-only.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum Access {
    /// Takes writes, discards and shrinks. The default: a volume nobody said
    /// anything about is an ordinary writable one.
    #[default]
    ReadWrite,
    /// Refuses them, and says so — the target answers "write protected"
    /// rather than a media error, so an initiator can tell a policy from a
    /// fault.
    ReadOnly,
}

impl Access {
    pub fn as_str(self) -> &'static str {
        match self {
            Access::ReadWrite => "rw",
            Access::ReadOnly => "ro",
        }
    }

    pub fn is_read_only(self) -> bool {
        matches!(self, Access::ReadOnly)
    }

    /// Every spelling a caller might reasonably send.
    pub fn parse(s: &str) -> Option<Access> {
        Some(match s.to_ascii_lowercase().as_str() {
            "rw" | "read-write" | "read_write" | "readwrite" | "write" | "w" => Access::ReadWrite,
            "ro" | "read-only" | "read_only" | "readonly" | "read" | "r" => Access::ReadOnly,
            _ => return None,
        })
    }
}

impl std::fmt::Display for Access {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// What is known about the filesystem on a volume — the properties that used
/// to live on a separate template object and are facts about the volume.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FsInfo {
    /// `ext2`, `ext3`, `ext4`, …
    pub kind: String,
    pub journal: bool,
    pub features: Option<String>,
    pub sixty_four_bit: bool,
    pub metadata_csum: bool,
    /// What keeps a UUID stamp to one superblock write.
    pub csum_seed: bool,
    pub label: String,
    /// The filesystem's own UUID. A clone gets a fresh one; two live
    /// filesystems must never claim one identity.
    pub uuid: Option<uuid::Uuid>,
}

impl FsInfo {
    /// What a vfat volume is, for the one case that makes one: a cloud-init
    /// seed. None of the ext-family properties apply, and saying so plainly
    /// beats leaving a record that claims a journal on a FAT filesystem.
    pub fn vfat(label: &str) -> FsInfo {
        FsInfo {
            kind: "vfat".into(),
            journal: false,
            features: None,
            sixty_four_bit: false,
            metadata_csum: false,
            csum_seed: false,
            label: label.to_string(),
            uuid: None,
        }
    }

    pub fn json(&self) -> serde_json::Value {
        serde_json::json!({
            "kind": self.kind,
            "journal": self.journal,
            "features": self.features,
            "64bit": self.sixty_four_bit,
            "metadata_csum": self.metadata_csum,
            "metadata_csum_seed": self.csum_seed,
            "label": self.label,
            "uuid": self.uuid,
        })
    }
}

/// Metadata filename.
const METADATA_FILE: &str = "volumes.dat";
const METADATA_TMP: &str = "volumes.dat.tmp";
const METADATA_BAK: &str = "volumes.dat.bak";

/// Serializable volume metadata payload.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VolumeMetadata {
    pub extent_size: u64,
    pub arrays: Vec<ArrayRecord>,
    pub volumes: Vec<VolumeRecord>,
}

/// Persisted array info — just enough to verify arrays exist on recovery.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ArrayRecord {
    pub array_id: RaidArrayId,
    pub total_capacity: u64,
}

/// Persisted volume state.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VolumeRecord {
    pub id: VolumeId,
    pub name: String,
    pub virtual_size: u64,
    /// Legacy array binding (V1 records); slab-placed volumes carry None.
    pub array_id: Option<RaidArrayId>,
    /// Virtual extent index → slab location. Authoritative for mappings the
    /// slot tables can't reconstruct (a snapshot's shared slots).
    pub extents: BTreeMap<u64, ExtentLocation>,
    /// Whether this volume is meant to survive. See [`Retention`].
    #[serde(default)]
    pub retention: Retention,
    /// How the volume is protected. `none` for everything written before V4.
    pub redundancy: RedundancyPolicy,
    /// Stripe → parity legs, for a parity volume.
    pub parity: BTreeMap<u64, ParityGroup>,
    /// Slabs a write has failed on: skipped until a resync clears them.
    pub failed_slabs: Vec<SlabId>,
    /// The volume this one was cloned from, if any (#76).
    pub parent: Option<VolumeId>,
    /// Sealed: refuses writes; what clones are taken from.
    pub sealed: bool,
    /// A blank to clone from rather than a volume to run.
    ///
    /// `default` so a record written before this existed still loads: an old
    /// slab simply has no templates, which is what it had anyway.
    #[serde(default)]
    pub template: bool,
    /// Whether the volume takes writes at all right now. See [`Access`].
    pub access: Access,
    /// The filesystem on it, when the engine knows.
    pub fs: Option<FsInfo>,
    /// What this volume belongs to (#115).
    ///
    /// `default` so a slab written before owners existed still loads: those
    /// volumes simply have no owner recorded, which is the truth about them.
    ///
    /// **Never `skip_serializing_if` on anything bincode writes.** bincode is
    /// not self-describing: a field left out on write is still read on
    /// decode, from the next record's bytes or past the end. With it here,
    /// one volume with no owner made the whole `volumes.dat` undecodable
    /// (`UnexpectedEnd { additional: 1 }`), which is what every metadata
    /// round-trip test was reporting.
    #[serde(default, with = "owner_bin")]
    pub owner: Option<Owner>,
    /// The logical block size the volume is presented at (#228): 512 for
    /// what firmware reads, 4096 for everything else. V9.
    pub lba: u32,
    /// The size of the volume's extents (#156), 0 for the document's
    /// `extent_size`. Never written by bincode (v1 has one size a document);
    /// a format v2 header carries it.
    #[serde(skip)]
    pub extent_size: u64,
    /// Where the volume came from (#349): what a release laid, or what this
    /// node made. Never written by bincode; a format v2 header carries it in
    /// an extension older readers skip.
    #[serde(skip)]
    pub origin: Origin,
    /// The tier the volume's claim asked for (#151), `None` for hot. Never
    /// written by bincode; a format v2 header carries it after the origin.
    #[serde(skip)]
    pub tier: Option<crate::placement::topology::StorageTier>,
    /// A sealed volume's digest and verdict (#384). Never written by
    /// bincode; a format v2 header carries it after the tier.
    #[serde(skip)]
    pub digest: Option<SealDigest>,
    /// A scheme the record's `redundancy` does not say (#159): carried in a
    /// format-2 header after the digest. Never written by bincode.
    #[serde(skip)]
    pub scheme: Option<SchemeExt>,
    /// A single-copy volume's layout (#153). Never written by bincode; a
    /// format v2 header carries `spread` (affine is the default, and says
    /// nothing).
    #[serde(skip)]
    pub layout: crate::volume::thin::Layout,
    /// A secret volume (#74): never cloned, snapshotted, composed, copied or
    /// exported; attached as a local ublk device only, by one consumer;
    /// erased on delete. Never written by bincode; a format v2 header
    /// carries it last.
    #[serde(skip)]
    pub secret: bool,
    /// The namespace the volume belongs to (#408): a family's project on
    /// forge (`stormcos`, `nana`, …), a Kubernetes namespace there. `None`
    /// reads as [`DEFAULT_NAMESPACE`]. Never written by bincode; a format v2
    /// header carries it last, after the secret.
    #[serde(skip)]
    pub namespace: Option<String>,
    /// A node volume an install set aside to roll back to (#565): what it
    /// was, from which release, which generation. Never written by bincode;
    /// a format v2 header carries it last, after the namespace.
    #[serde(skip)]
    pub rollback: Option<RollbackMark>,
    /// How the engine grows the volume as its filesystem fills (#690), when
    /// something asked. Never written by bincode; a format v2 header carries
    /// it last, after the rollback mark.
    #[serde(skip)]
    pub grow: Option<GrowPolicy>,
}

/// A volume's grow policy (#690, `spec.grow`): past [`GrowPolicy::AT_PERCENT`]
/// of its filesystem used, the engine grows it by `step` up to `max`. No
/// policy, no grow: the conditions alone say it is filling.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct GrowPolicy {
    /// The most the volume is grown to, in bytes.
    pub max: u64,
    /// What one grow adds, in bytes: whole GiB.
    pub step: u64,
}

impl GrowPolicy {
    pub const GIB: u64 = 1 << 30;
    /// A step when none is said.
    pub const DEFAULT_STEP: u64 = Self::GIB;
    /// Used, in percent of the filesystem, from which the volume grows.
    pub const AT_PERCENT: u64 = 80;

    /// A policy from what a caller asked: `max` and `step` in bytes or
    /// `64G`/`64Gi` (base 1024). The step is rounded up to whole GiB (1 GiB
    /// when not said); `max` is at least one step.
    pub fn parse(max: &serde_json::Value, step: Option<&serde_json::Value>) -> Result<GrowPolicy, String> {
        fn bytes(v: &serde_json::Value, what: &str) -> Result<u64, String> {
            match v {
                serde_json::Value::Number(n) => n.as_u64().ok_or_else(|| format!("spec.grow.{what}: {n} is not a whole number of bytes")),
                serde_json::Value::String(s) => crate::image::storage::parse_bytes(s).map_err(|e| format!("spec.grow.{what}: {e}")),
                other => Err(format!("spec.grow.{what}: {other} is neither bytes nor a size like 64G")),
            }
        }
        let max = bytes(max, "max")?;
        let step = match step {
            None | Some(serde_json::Value::Null) => Self::DEFAULT_STEP,
            Some(v) => bytes(v, "step")?,
        };
        if step == 0 {
            return Err("spec.grow.step: 0 grows nothing".into());
        }
        let step = step.div_ceil(Self::GIB) * Self::GIB;
        if max < step {
            return Err(format!("spec.grow.max: {max} bytes is less than one step ({step})"));
        }
        Ok(GrowPolicy { max, step })
    }

    /// What one grow takes a volume of `capacity` bytes to, within `room`
    /// bytes its pool can still give: `None` when nothing is to be done
    /// (at `max`, or no whole GiB of room).
    pub fn next(&self, capacity: u64, room: u64) -> Option<u64> {
        if capacity >= self.max {
            return None;
        }
        // The room in whole GiB: a step cut by `max` may end off a GiB, one
        // cut by the room never does.
        let by = self.step.min(self.max - capacity).min(room / Self::GIB * Self::GIB);
        (by > 0).then_some(capacity + by)
    }
}

/// A rollback copy (#565): a node volume an install or upgrade renamed aside
/// (`<of>@<from>[.N]`) so the node can roll back once. Pruned to the newest
/// `[rollback] keep` per `of` once a boot of the new release is marked good.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RollbackMark {
    /// The plain name it was set aside from.
    pub of: String,
    /// The release it was the node's under (`previous` when that was not read).
    pub from: String,
    /// 1 for the first copy of `of`, one more for each after it.
    pub generation: u32,
    /// When it was set aside, unix seconds (0: recognised by its name, #565).
    pub set_aside_at: u64,
}

/// Where a volume came from (#349, owner: an install drops old system
/// volumes, never a partner's or a user's).
///
/// `Release`: laid by a release (an image build, the claimed release image).
/// `Node`: made on this node (created, cloned, imported, a template). An
/// install drops a `Release` volume of the system half that the new release
/// does not name, and carries a `Node` one into the data half.
/// `Unmarked`: recorded before origins were; treated as `Node` (carried), so
/// nothing is lost.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum Origin {
    #[default]
    Unmarked,
    Release,
    Node,
}

impl Origin {
    pub fn as_str(self) -> &'static str {
        match self {
            Origin::Unmarked => "unmarked",
            Origin::Release => "release",
            Origin::Node => "node",
        }
    }
    pub fn code(self) -> u8 {
        match self {
            Origin::Unmarked => 0,
            Origin::Release => 1,
            Origin::Node => 2,
        }
    }
    pub fn from_code(c: u8) -> Self {
        match c {
            1 => Origin::Release,
            2 => Origin::Node,
            _ => Origin::Unmarked,
        }
    }
}

/// A sealed volume's digest (#384, #245 step 2): the sha256 of its content,
/// taken when it is sealed, and what the last check of this copy found.
///
/// The content hashed is every non-zero extent in index order, each as its
/// index (u64 little-endian) and its bytes, after the scheme's prefix: so a
/// 16 TiB blank costs what it holds, and an extent a flow-over unmapped
/// because it was all zeros (#401) hashes as it did. Never written by
/// bincode; a format v2 header carries it after the tier, which every v2
/// reader skips.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SealDigest {
    pub sha256: [u8; 32],
    pub verdict: Verdict,
    /// Seconds since the epoch of the last check; 0 when never checked.
    pub checked_at: u64,
}

/// A redundancy scheme carried in a volume's format-2 header extension
/// rather than in its record (#159, step 1 of 3(b)): erasure coding, and
/// whatever comes after it. An engine that does not know `code` **refuses
/// the volume**: it is kept, listed, and written back as it was, but never
/// read, written, rebuilt or cloned, so it is never misread as the `Parity`
/// the record's own field says (an older engine would compute P and Q over
/// an `ec:8+3` stripe and leave its third parity leg stale).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SchemeExt {
    /// 1 = Reed-Solomon `ec:K+M` (#159); no engine reads any code yet.
    pub code: u8,
    pub data: u8,
    pub parity: u8,
}

impl SchemeExt {
    pub const ERASURE: u8 = 1;

    /// The scheme as a policy spells it.
    pub fn spelling(&self) -> String {
        match self.code {
            Self::ERASURE => format!("ec:{}+{}", self.data, self.parity),
            c => format!("scheme {c} ({}+{})", self.data, self.parity),
        }
    }

    /// Whether this engine reads the scheme: erasure coding with 3–4 legs
    /// and at most 24 members (#159).
    pub fn known(&self) -> bool {
        self.code == Self::ERASURE
            && (3..=crate::volume::stripe::MAX_PARITY).contains(&self.parity)
            && self.data >= 2
            && self.data as usize + self.parity as usize <= crate::volume::stripe::MAX_EC_WIDTH
    }

    /// The scheme an erasure-coded policy is written with, so an engine
    /// before EC refuses the volume instead of reading it as RAID-6 (#159).
    pub fn of_policy(p: &crate::volume::RedundancyPolicy) -> Option<SchemeExt> {
        match p.scheme {
            crate::volume::redundancy::Redundancy::Parity { data, parity } if parity >= 3 => {
                Some(SchemeExt { code: Self::ERASURE, data, parity })
            }
            _ => None,
        }
    }

    /// Why this engine refuses the volume.
    pub fn refusal(&self, name: &str, id: &crate::volume::VolumeId) -> String {
        format!(
            "volume '{name}' ({}) is {}, a scheme this engine does not read (#159): it is kept as it \
             is and refused, never read, written, rebuilt or cloned here; an engine that reads it does",
            id.0,
            self.spelling()
        )
    }
}

/// The namespace of a volume that names none (#408): everything made before
/// namespaces existed is stormcos's.
pub const DEFAULT_NAMESPACE: &str = "stormcos";

/// A namespace name as Kubernetes takes one: a DNS-1123 label (#408).
pub fn valid_namespace(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 63
        && s.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        && !s.starts_with('-')
        && !s.ends_with('-')
}

/// What the last read of a sealed volume's copy found against its digest.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Verdict {
    /// Never read here: the digest came with the volume (from the forge that
    /// sealed it, or a stage) or was taken at the seal.
    #[default]
    Unchecked,
    Intact,
    Mismatch,
}

impl Verdict {
    pub fn as_str(self) -> &'static str {
        match self {
            Verdict::Unchecked => "unchecked",
            Verdict::Intact => "intact",
            Verdict::Mismatch => "mismatch",
        }
    }
    pub fn code(self) -> u8 {
        match self {
            Verdict::Unchecked => 0,
            Verdict::Intact => 1,
            Verdict::Mismatch => 2,
        }
    }
    pub fn from_code(c: u8) -> Self {
        match c {
            1 => Verdict::Intact,
            2 => Verdict::Mismatch,
            _ => Verdict::Unchecked,
        }
    }
}

impl SealDigest {
    pub fn new(sha256: [u8; 32]) -> Self {
        SealDigest { sha256, verdict: Verdict::Unchecked, checked_at: 0 }
    }
    pub fn hex(&self) -> String {
        self.sha256.iter().map(|b| format!("{b:02x}")).collect()
    }
    /// The same digest, never checked: what a copy of the volume carries.
    pub fn unchecked(self) -> Self {
        SealDigest { verdict: Verdict::Unchecked, checked_at: 0, ..self }
    }
    pub fn json(&self) -> serde_json::Value {
        serde_json::json!({
            "sha256": self.hex(),
            "scheme": crate::volume::digest::SCHEME,
            "verdict": self.verdict.as_str(),
            "checked_at": self.checked_at,
        })
    }
}

/// What a volume belongs to.
///
/// Ownership used to live in the *name*, by convention: `vmimages-data` means
/// "vmimages' data volume" because somebody wrote it that way, not because
/// anything recorded it. A convention a human maintains is not a relationship
/// a program can follow, and three questions depended on following it — what
/// is safe to delete, whether a PVC and a service's data volume are the same
/// thing (they are), and who to ask before draining a slab.
///
/// Deliberately shaped like a Kubernetes owner reference without being one:
/// the engine must be able to say "this belongs to a VirtualMachineInstance"
/// on a node whose apiserver is down, and must not grow a dependency on the
/// API to answer it. `kind` is a free string for the same reason — the engine
/// does not get to decide which kinds of thing may own storage.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Owner {
    /// `PersistentVolumeClaim`, `VirtualMachineInstance`, `CloudImage`, …
    pub kind: String,
    /// Empty for a cluster-scoped owner. Written even when empty: see
    /// `VolumeRecord::owner` on bincode and skipped fields.
    #[serde(default)]
    pub namespace: String,
    pub name: String,
    /// The owner's uid, when the setter knows it.
    ///
    /// What tells a claim from the claim that replaced it under the same
    /// name — which is exactly the case where a wrong answer deletes live
    /// data, so it is carried when it is known and absent rather than
    /// guessed when it is not.
    #[serde(default)]
    pub uid: Option<String>,
    /// The container of a Pod whose root this is (#651, rustkube-node#372):
    /// a pod with two containers has two roots. Absent for every other kind.
    /// Never written by bincode ([`owner_bin`]): a format v2 header carries
    /// it last, after the grow policy.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub container: Option<String>,
}

/// An owner as bincode has always written it (#651): kind, namespace, name,
/// uid. A field added to [`Owner`] would shift every record after it, so
/// what bincode carries is this shape, and the rest rides elsewhere.
pub mod owner_bin {
    use super::Owner;
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    #[derive(Serialize, Deserialize)]
    struct Written {
        kind: String,
        #[serde(default)]
        namespace: String,
        name: String,
        #[serde(default)]
        uid: Option<String>,
    }

    pub fn serialize<S: Serializer>(o: &Option<Owner>, s: S) -> Result<S::Ok, S::Error> {
        o.as_ref()
            .map(|o| Written { kind: o.kind.clone(), namespace: o.namespace.clone(), name: o.name.clone(), uid: o.uid.clone() })
            .serialize(s)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Option<Owner>, D::Error> {
        Ok(Option::<Written>::deserialize(d)?.map(|w| Owner {
            kind: w.kind,
            namespace: w.namespace,
            name: w.name,
            uid: w.uid,
            container: None,
        }))
    }
}

/// What is supposed to happen to a volume's divergence from its golden.
///
/// Every container is a copy-on-write clone of a golden, so what separates a
/// scratch filesystem from a customer's data is not how it is made — it is
/// whether anyone intends to keep it. Nothing recorded that, which left the
/// engine unable to tell a container root from a database, and left every
/// consumer to decide for itself from context it did not have.
///
/// It belongs to the volume rather than to whoever mounted it: the same
/// volume may be mounted by different things over its life, and the answer
/// must not change when it is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum Retention {
    /// Keep it. The default, deliberately: too much kept is a cleanup, and
    /// something thrown away that should not have been is unrecoverable.
    ///
    /// Survives restarts, and an upgrade must carry it forward rather than
    /// removing it with the generation it happened to be created under.
    #[default]
    Keep,
    /// Throw it away. Equivalent to a tmpfs in intent, but backed by the same
    /// copy-on-write machinery as everything else — so it costs nothing until
    /// written, it can be reset to its golden instead of recreated, and the
    /// golden is still there as the fallback.
    ///
    /// Reset when whatever uses it starts.
    Ephemeral,
}

impl Retention {
    pub fn as_str(self) -> &'static str {
        match self {
            Retention::Keep => "keep",
            Retention::Ephemeral => "ephemeral",
        }
    }

    pub fn parse(s: &str) -> Option<Retention> {
        Some(match s.to_ascii_lowercase().as_str() {
            "keep" | "kept" | "persist" | "persistent" => Retention::Keep,
            "ephemeral" | "throwaway" | "throw-away" | "scratch" => Retention::Ephemeral,
            _ => return None,
        })
    }
}

/// The extent location shape every version before V4 wrote: one leg.
#[derive(Debug, Serialize, Deserialize)]
pub struct LegacyLocation {
    pub slab_id: SlabId,
    pub slot_idx: u64,
    pub ref_count: u32,
    pub generation: u64,
}

impl From<LegacyLocation> for ExtentLocation {
    fn from(l: LegacyLocation) -> Self {
        ExtentLocation {
            slab_id: l.slab_id,
            slot_idx: l.slot_idx,
            ref_count: l.ref_count,
            generation: l.generation,
            mirrors: Vec::new(),
        }
    }
}

fn convert_legacy_extents(m: BTreeMap<u64, LegacyLocation>) -> BTreeMap<u64, ExtentLocation> {
    m.into_iter().map(|(k, v)| (k, v.into())).collect()
}

/// V8 payload shapes — the current shape before `lba` (#228). Decoded, and
/// also *written* when every volume is at the default LBA, so an older engine
/// can still read what a newer one wrote as long as nothing needs 512.
mod v8 {
    use super::*;

    #[derive(Debug, Serialize, Deserialize)]
    pub struct VolumeMetadata {
        pub extent_size: u64,
        pub arrays: Vec<super::ArrayRecord>,
        pub volumes: Vec<VolumeRecord>,
    }

    #[derive(Debug, Serialize, Deserialize)]
    pub struct VolumeRecord {
        pub id: VolumeId,
        pub name: String,
        pub virtual_size: u64,
        pub array_id: Option<RaidArrayId>,
        pub extents: BTreeMap<u64, ExtentLocation>,
        pub retention: Retention,
        pub redundancy: RedundancyPolicy,
        pub parity: BTreeMap<u64, ParityGroup>,
        pub failed_slabs: Vec<SlabId>,
        pub parent: Option<VolumeId>,
        pub sealed: bool,
        pub template: bool,
        pub access: Access,
        pub fs: Option<FsInfo>,
        #[serde(with = "super::owner_bin")]
        pub owner: Option<Owner>,
    }
}

impl From<v8::VolumeMetadata> for VolumeMetadata {
    fn from(old: v8::VolumeMetadata) -> Self {
        VolumeMetadata {
            extent_size: old.extent_size,
            arrays: old.arrays,
            volumes: old
                .volumes
                .into_iter()
                .map(|v| VolumeRecord {
                    id: v.id,
                    name: v.name,
                    virtual_size: v.virtual_size,
                    array_id: v.array_id,
                    extents: v.extents,
                    retention: v.retention,
                    redundancy: v.redundancy,
                    parity: v.parity,
                    failed_slabs: v.failed_slabs,
                    parent: v.parent,
                    sealed: v.sealed,
                    template: v.template,
                    access: v.access,
                    fs: v.fs,
                    owner: v.owner,
                    // Every volume before V9 was presented at 4096.
                    lba: crate::volume::thin::Lba::DEFAULT,
                    extent_size: 0,
                    origin: Default::default(),
                    tier: None,
                    digest: None,
                    scheme: None,
                    layout: Default::default(),
                    secret: false,
                    namespace: None,
                    rollback: None,
                    grow: None,
                })
                .collect(),
        }
    }
}

/// The V8 shape of a payload, when nothing in it needs V9.
fn as_v8(m: &VolumeMetadata) -> Option<v8::VolumeMetadata> {
    if m.volumes.iter().any(|v| v.lba != crate::volume::thin::Lba::DEFAULT) {
        return None;
    }
    Some(v8::VolumeMetadata {
        extent_size: m.extent_size,
        arrays: m.arrays.clone(),
        volumes: m
            .volumes
            .iter()
            .map(|v| v8::VolumeRecord {
                id: v.id,
                name: v.name.clone(),
                virtual_size: v.virtual_size,
                array_id: v.array_id,
                extents: v.extents.clone(),
                retention: v.retention,
                redundancy: v.redundancy.clone(),
                parity: v.parity.clone(),
                failed_slabs: v.failed_slabs.clone(),
                parent: v.parent,
                sealed: v.sealed,
                template: v.template,
                access: v.access,
                fs: v.fs.clone(),
                owner: v.owner.clone(),
            })
            .collect(),
    })
}

/// V6 payload shapes — decode-only, converted on load. Everything a V7
/// record carries except `template`.
///
/// This module exists because `VolumeRecord` is encoded with bincode, which
/// is *not* self-describing: a field added to the current shape does not
/// default on read, it makes every record written before it undecodable.
/// `#[serde(default)]` is no help. So a new field is a new version, always —
/// which is what every module below is.
/// V7 payload shapes — decode-only, converted on load.
///
/// The shape before `owner` (#115). Frozen here rather than read around,
/// because bincode is not self-describing and `#[serde(default)]` does
/// nothing for it — the comment on the V3 module says exactly this, and
/// adding the field to the live struct without a new version is how a node
/// came up with its network and no root: the decoder ran off the end of the
/// first record and every volume after it was gone.
mod v7 {
    use super::*;

    #[derive(Debug, Serialize, Deserialize)]
    pub struct VolumeMetadata {
        pub extent_size: u64,
        pub arrays: Vec<super::ArrayRecord>,
        pub volumes: Vec<VolumeRecord>,
    }

    #[derive(Debug, Serialize, Deserialize)]
    pub struct VolumeRecord {
        pub id: VolumeId,
        pub name: String,
        pub virtual_size: u64,
        pub array_id: Option<RaidArrayId>,
        pub extents: BTreeMap<u64, ExtentLocation>,
        pub retention: Retention,
        pub redundancy: RedundancyPolicy,
        pub parity: BTreeMap<u64, ParityGroup>,
        pub failed_slabs: Vec<SlabId>,
        pub parent: Option<VolumeId>,
        pub sealed: bool,
        pub template: bool,
        pub access: Access,
        pub fs: Option<FsInfo>,
    }
}

impl From<v7::VolumeMetadata> for VolumeMetadata {
    fn from(old: v7::VolumeMetadata) -> Self {
        VolumeMetadata {
            extent_size: old.extent_size,
            arrays: old.arrays,
            volumes: old
                .volumes
                .into_iter()
                .map(|v| VolumeRecord {
                    id: v.id,
                    name: v.name,
                    virtual_size: v.virtual_size,
                    array_id: v.array_id,
                    extents: v.extents,
                    retention: v.retention,
                    redundancy: v.redundancy,
                    parity: v.parity,
                    failed_slabs: v.failed_slabs,
                    parent: v.parent,
                    sealed: v.sealed,
                    template: v.template,
                    access: v.access,
                    fs: v.fs,
                    // Nothing claimed these; they predate owners being
                    // recorded at all, which is the truth about them.
                    owner: None,
                    lba: crate::volume::thin::Lba::DEFAULT,
                    extent_size: 0,
                    origin: Default::default(),
                    tier: None,
                    digest: None,
                    scheme: None,
                    layout: Default::default(),
                    secret: false,
                    namespace: None,
                    rollback: None,
                    grow: None,
                })
                .collect(),
        }
    }
}

mod v6 {
    use super::*;

    #[derive(Debug, Serialize, Deserialize)]
    pub struct VolumeMetadata {
        pub extent_size: u64,
        pub arrays: Vec<super::ArrayRecord>,
        pub volumes: Vec<VolumeRecord>,
    }

    #[derive(Debug, Serialize, Deserialize)]
    pub struct VolumeRecord {
        pub id: VolumeId,
        pub name: String,
        pub virtual_size: u64,
        pub array_id: Option<RaidArrayId>,
        pub extents: BTreeMap<u64, ExtentLocation>,
        pub retention: Retention,
        pub redundancy: RedundancyPolicy,
        pub parity: BTreeMap<u64, ParityGroup>,
        pub failed_slabs: Vec<SlabId>,
        pub parent: Option<VolumeId>,
        pub sealed: bool,
        pub access: Access,
        pub fs: Option<FsInfo>,
    }
}

impl From<v6::VolumeMetadata> for VolumeMetadata {
    fn from(old: v6::VolumeMetadata) -> Self {
        VolumeMetadata {
            extent_size: old.extent_size,
            arrays: old.arrays,
            volumes: old
                .volumes
                .into_iter()
                .map(|v| VolumeRecord {
                    id: v.id,
                    name: v.name,
                    virtual_size: v.virtual_size,
                    array_id: v.array_id,
                    extents: v.extents,
                    retention: v.retention,
                    redundancy: v.redundancy,
                    parity: v.parity,
                    failed_slabs: v.failed_slabs,
                    parent: v.parent,
                    sealed: v.sealed,
                    access: v.access,
                    fs: v.fs,
                    owner: None,
                    lba: crate::volume::thin::Lba::DEFAULT,
                    // Nothing before V7 could say which goldens were blanks.
                    // A slab written then simply has no templates, which is
                    // what it had anyway.
                    template: false,
                    extent_size: 0,
                    origin: Default::default(),
                    tier: None,
                    digest: None,
                    scheme: None,
                    layout: Default::default(),
                    secret: false,
                    namespace: None,
                    rollback: None,
                    grow: None,
                })
                .collect(),
        }
    }
}

/// V5 payload shapes — decode-only, converted on load. Everything a V6
/// record carries except `access`.
mod v5 {
    use super::*;

    #[derive(Debug, Serialize, Deserialize)]
    pub struct VolumeMetadata {
        pub extent_size: u64,
        pub arrays: Vec<super::ArrayRecord>,
        pub volumes: Vec<VolumeRecord>,
    }

    #[derive(Debug, Serialize, Deserialize)]
    pub struct VolumeRecord {
        pub id: VolumeId,
        pub name: String,
        pub virtual_size: u64,
        pub array_id: Option<RaidArrayId>,
        pub extents: BTreeMap<u64, ExtentLocation>,
        pub retention: Retention,
        pub redundancy: RedundancyPolicy,
        pub parity: BTreeMap<u64, ParityGroup>,
        pub failed_slabs: Vec<SlabId>,
        pub parent: Option<VolumeId>,
        pub sealed: bool,
        pub fs: Option<FsInfo>,
    }
}

impl From<v5::VolumeMetadata> for VolumeMetadata {
    fn from(old: v5::VolumeMetadata) -> Self {
        VolumeMetadata {
            extent_size: old.extent_size,
            arrays: old.arrays,
            volumes: old
                .volumes
                .into_iter()
                .map(|v| VolumeRecord {
                    id: v.id,
                    name: v.name,
                    virtual_size: v.virtual_size,
                    array_id: v.array_id,
                    extents: v.extents,
                    retention: v.retention,
                    redundancy: v.redundancy,
                    parity: v.parity,
                    failed_slabs: v.failed_slabs,
                    parent: v.parent,
                    sealed: v.sealed,
                    // Nothing before V6 could say otherwise, and a volume
                    // that was writable before an upgrade must stay writable
                    // across it: sealing still refuses writes on its own.
                    access: Access::ReadWrite,
                    fs: v.fs,
                    owner: None,
                    lba: crate::volume::thin::Lba::DEFAULT,
                    template: false,
                        extent_size: 0,
                        origin: Default::default(),
                    tier: None,
                    digest: None,
                    scheme: None,
                    layout: Default::default(),
                    secret: false,
                    namespace: None,
                    rollback: None,
                    grow: None,
                    })
                .collect(),
        }
    }
}

/// V4 payload shapes — decode-only, converted on load.
mod v4 {
    use super::*;

    #[derive(Debug, Serialize, Deserialize)]
    pub struct VolumeMetadata {
        pub extent_size: u64,
        pub arrays: Vec<super::ArrayRecord>,
        pub volumes: Vec<VolumeRecord>,
    }

    #[derive(Debug, Serialize, Deserialize)]
    pub struct VolumeRecord {
        pub id: VolumeId,
        pub name: String,
        pub virtual_size: u64,
        pub array_id: Option<RaidArrayId>,
        pub extents: BTreeMap<u64, ExtentLocation>,
        pub retention: Retention,
        pub redundancy: RedundancyPolicy,
        pub parity: BTreeMap<u64, ParityGroup>,
        pub failed_slabs: Vec<SlabId>,
    }
}

impl From<v4::VolumeMetadata> for VolumeMetadata {
    fn from(old: v4::VolumeMetadata) -> Self {
        VolumeMetadata {
            extent_size: old.extent_size,
            arrays: old.arrays,
            volumes: old
                .volumes
                .into_iter()
                .map(|v| VolumeRecord {
                    id: v.id,
                    name: v.name,
                    virtual_size: v.virtual_size,
                    array_id: v.array_id,
                    extents: v.extents,
                    retention: v.retention,
                    redundancy: v.redundancy,
                    parity: v.parity,
                    failed_slabs: v.failed_slabs,
                    // Nothing before V5 recorded lineage; the template
                    // store's adoption fills in what it knows at startup.
                    parent: None,
                    sealed: false,
                    access: Access::ReadWrite,
                    fs: None,
                    owner: None,
                    lba: crate::volume::thin::Lba::DEFAULT,
                    template: false,
                        extent_size: 0,
                        origin: Default::default(),
                    tier: None,
                    digest: None,
                    scheme: None,
                    layout: Default::default(),
                    secret: false,
                    namespace: None,
                    rollback: None,
                    grow: None,
                    })
                .collect(),
        }
    }
}

/// V3 payload shapes — decode-only, converted on load.
///
/// **bincode is not self-describing**, so a field added to a struct is not
/// something an older payload can be read *around*: the decoder would run off
/// the end of the record or, worse, read the next record's bytes as this
/// one's. `#[serde(default)]` does nothing here. Every version that ever
/// existed therefore keeps its own shape, and conversion happens on load.
mod v3 {
    use super::*;

    #[derive(Debug, Serialize, Deserialize)]
    pub struct VolumeMetadata {
        pub extent_size: u64,
        pub arrays: Vec<super::ArrayRecord>,
        pub volumes: Vec<VolumeRecord>,
    }

    #[derive(Debug, Serialize, Deserialize)]
    pub struct VolumeRecord {
        pub id: VolumeId,
        pub name: String,
        pub virtual_size: u64,
        pub array_id: Option<RaidArrayId>,
        pub extents: BTreeMap<u64, LegacyLocation>,
        pub retention: Retention,
    }
}

impl From<v3::VolumeMetadata> for VolumeMetadata {
    fn from(old: v3::VolumeMetadata) -> Self {
        VolumeMetadata {
            extent_size: old.extent_size,
            arrays: old.arrays,
            volumes: old
                .volumes
                .into_iter()
                .map(|v| VolumeRecord {
                    id: v.id,
                    name: v.name,
                    virtual_size: v.virtual_size,
                    array_id: v.array_id,
                    extents: convert_legacy_extents(v.extents),
                    retention: v.retention,
                    // Nothing before V4 was replicated: one leg per extent.
                    redundancy: RedundancyPolicy::none(),
                    parity: BTreeMap::new(),
                    failed_slabs: Vec::new(),
                    parent: None,
                    sealed: false,
                    access: Access::ReadWrite,
                    fs: None,
                    owner: None,
                    lba: crate::volume::thin::Lba::DEFAULT,
                    template: false,
                        extent_size: 0,
                        origin: Default::default(),
                    tier: None,
                    digest: None,
                    scheme: None,
                    layout: Default::default(),
                    secret: false,
                    namespace: None,
                    rollback: None,
                    grow: None,
                    })
                .collect(),
        }
    }
}

/// V2 payload shapes — decode-only, converted on load.
mod v2 {
    use super::*;

    #[derive(Debug, Serialize, Deserialize)]
    pub struct VolumeMetadata {
        pub extent_size: u64,
        pub arrays: Vec<super::ArrayRecord>,
        pub volumes: Vec<VolumeRecord>,
    }

    #[derive(Debug, Serialize, Deserialize)]
    pub struct VolumeRecord {
        pub id: VolumeId,
        pub name: String,
        pub virtual_size: u64,
        pub array_id: Option<RaidArrayId>,
        pub extents: BTreeMap<u64, LegacyLocation>,
    }
}

impl From<v2::VolumeMetadata> for VolumeMetadata {
    fn from(old: v2::VolumeMetadata) -> Self {
        VolumeMetadata {
            extent_size: old.extent_size,
            arrays: old.arrays,
            volumes: old
                .volumes
                .into_iter()
                .map(|v| VolumeRecord {
                    id: v.id,
                    name: v.name,
                    virtual_size: v.virtual_size,
                    array_id: v.array_id,
                    extents: convert_legacy_extents(v.extents),
                    // V2 did not ask. Silence means keep — a volume discarded
                    // because its record predates the question is gone.
                    retention: Retention::Keep,
                    redundancy: RedundancyPolicy::none(),
                    parity: BTreeMap::new(),
                    failed_slabs: Vec::new(),
                    parent: None,
                    sealed: false,
                    access: Access::ReadWrite,
                    fs: None,
                    owner: None,
                    lba: crate::volume::thin::Lba::DEFAULT,
                    template: false,
                        extent_size: 0,
                        origin: Default::default(),
                    tier: None,
                    digest: None,
                    scheme: None,
                    layout: Default::default(),
                    secret: false,
                    namespace: None,
                    rollback: None,
                    grow: None,
                    })
                .collect(),
        }
    }
}

/// V1 payload shapes — decode-only, converted on load.
mod v1 {
    use super::*;

    #[derive(Debug, Serialize, Deserialize)]
    pub struct VolumeMetadata {
        pub extent_size: u64,
        pub arrays: Vec<super::ArrayRecord>,
        pub volumes: Vec<VolumeRecord>,
    }

    #[derive(Debug, Serialize, Deserialize)]
    pub struct VolumeRecord {
        pub id: VolumeId,
        pub name: String,
        pub virtual_size: u64,
        pub array_id: RaidArrayId,
        pub extent_map: BTreeMap<u64, PhysicalExtent>,
    }
}

impl From<v1::VolumeMetadata> for VolumeMetadata {
    fn from(old: v1::VolumeMetadata) -> Self {
        VolumeMetadata {
            extent_size: old.extent_size,
            arrays: old.arrays,
            volumes: old
                .volumes
                .into_iter()
                .map(|v| VolumeRecord {
                    id: v.id,
                    name: v.name,
                    virtual_size: v.virtual_size,
                    array_id: Some(v.array_id),
                    // V1 never persisted slab extents; the GEM rebuild from
                    // slot tables covers everything V1 could express.
                    extents: BTreeMap::new(),
                    // Nothing older than V3 said, and the safe reading of
                    // silence is "keep": a volume thrown away because a format
                    // predates the question is not recoverable.
                    retention: Retention::Keep,
                    redundancy: RedundancyPolicy::none(),
                    parity: BTreeMap::new(),
                    failed_slabs: Vec::new(),
                    parent: None,
                    sealed: false,
                    access: Access::ReadWrite,
                    fs: None,
                    owner: None,
                    lba: crate::volume::thin::Lba::DEFAULT,
                    template: false,
                        extent_size: 0,
                        origin: Default::default(),
                    tier: None,
                    digest: None,
                    scheme: None,
                    layout: Default::default(),
                    secret: false,
                    namespace: None,
                    rollback: None,
                    grow: None,
                    })
                .collect(),
        }
    }
}

/// Handles reading/writing volume metadata to disk.
#[derive(Clone)]
pub struct MetadataStore {
    data_dir: PathBuf,
}

impl MetadataStore {
    pub fn new(data_dir: PathBuf) -> io::Result<Self> {
        std::fs::create_dir_all(&data_dir)?;
        Ok(MetadataStore { data_dir })
    }

    pub fn dir(&self) -> &Path {
        &self.data_dir
    }

    /// Serialize metadata into the binary envelope format.
    ///
    /// Public because the envelope — not the file — is the format. A slab
    /// that carries its own metadata stores exactly these bytes, so there is
    /// one encoder however the record is kept.
    pub fn encode(metadata: &VolumeMetadata) -> io::Result<Vec<u8>> {
        // Format 1 records one extent size a document (#156).
        if let Some(v) = metadata
            .volumes
            .iter()
            .find(|v| v.extent_size != 0 && v.extent_size != metadata.extent_size)
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "volume {} has {}-byte extents and this record {}-byte ones: \
                     only metadata format 2 records both",
                    v.name, v.extent_size, metadata.extent_size
                ),
            ));
        }
        let (version, payload) = match as_v8(metadata) {
            Some(old) => (VERSION_V8, bincode::serde::encode_to_vec(&old, bincode::config::standard())),
            None => (VERSION, bincode::serde::encode_to_vec(metadata, bincode::config::standard())),
        };
        let payload = payload.map_err(|e| io::Error::other(format!("bincode encode: {e}")))?;

        let payload_len = payload.len() as u64;
        let timestamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();

        // Header: magic(8) + version(4) + payload_len(8) + timestamp(8) = 28 bytes
        let total = 28 + payload.len() + 4; // +4 for CRC32C
        let mut buf = Vec::with_capacity(total);
        buf.extend_from_slice(&MAGIC);
        buf.extend_from_slice(&version.to_le_bytes());
        buf.extend_from_slice(&payload_len.to_le_bytes());
        buf.extend_from_slice(&timestamp.to_le_bytes());
        buf.extend_from_slice(&payload);

        let crc = crc32c::crc32c(&buf);
        buf.extend_from_slice(&crc.to_le_bytes());

        Ok(buf)
    }

    /// Decode the binary envelope, verify magic + CRC, return payload.
    pub fn decode(data: &[u8]) -> io::Result<VolumeMetadata> {
        let mut doc = Self::decode_envelope(data)?;
        // One size a document in format 1: every volume's (#156).
        for v in &mut doc.volumes {
            v.extent_size = doc.extent_size;
        }
        Ok(doc)
    }

    fn decode_envelope(data: &[u8]) -> io::Result<VolumeMetadata> {
        if data.len() < 32 {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "metadata too short"));
        }

        // Check magic
        if data[0..8] != MAGIC {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "bad magic"));
        }

        // Every version that ever existed is decoded through its own shapes
        // and converted; see the note on `mod v2`.
        let version = u32::from_le_bytes(data[8..12].try_into().unwrap());
        if !(1..=VERSION).contains(&version) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("unsupported metadata version {version}"),
            ));
        }

        let payload_len = u64::from_le_bytes(data[12..20].try_into().unwrap()) as usize;
        let _timestamp = u64::from_le_bytes(data[20..28].try_into().unwrap());

        let expected_total = 28 + payload_len + 4;
        if data.len() < expected_total {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("truncated metadata: expected {expected_total} bytes, got {}", data.len()),
            ));
        }

        // Verify CRC32C
        let crc_offset = 28 + payload_len;
        let stored_crc = u32::from_le_bytes(data[crc_offset..crc_offset + 4].try_into().unwrap());
        let computed_crc = crc32c::crc32c(&data[..crc_offset]);
        if stored_crc != computed_crc {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("CRC32C mismatch: stored={stored_crc:#x}, computed={computed_crc:#x}"),
            ));
        }

        let payload = &data[28..28 + payload_len];
        if version == 1 {
            let (old, _): (v1::VolumeMetadata, _) =
                bincode::serde::decode_from_slice(payload, bincode::config::standard())
                    .map_err(|e| io::Error::other(format!("bincode decode (v1): {e}")))?;
            return Ok(old.into());
        }
        if version == 2 {
            let (old, _): (v2::VolumeMetadata, _) =
                bincode::serde::decode_from_slice(payload, bincode::config::standard())
                    .map_err(|e| io::Error::other(format!("bincode decode (v2): {e}")))?;
            return Ok(old.into());
        }
        if version == 3 {
            let (old, _): (v3::VolumeMetadata, _) =
                bincode::serde::decode_from_slice(payload, bincode::config::standard())
                    .map_err(|e| io::Error::other(format!("bincode decode (v3): {e}")))?;
            return Ok(old.into());
        }
        if version == 4 {
            let (old, _): (v4::VolumeMetadata, _) =
                bincode::serde::decode_from_slice(payload, bincode::config::standard())
                    .map_err(|e| io::Error::other(format!("bincode decode (v4): {e}")))?;
            return Ok(old.into());
        }
        if version == 8 {
            let (old, _): (v8::VolumeMetadata, _) =
                bincode::serde::decode_from_slice(payload, bincode::config::standard())
                    .map_err(|e| io::Error::other(format!("bincode decode (v8): {e}")))?;
            return Ok(old.into());
        }
        if version == 7 {
            let (old, _): (v7::VolumeMetadata, _) =
                bincode::serde::decode_from_slice(payload, bincode::config::standard())
                    .map_err(|e| io::Error::other(format!("bincode decode (v7): {e}")))?;
            return Ok(old.into());
        }
        if version == 6 {
            let (old, _): (v6::VolumeMetadata, _) =
                bincode::serde::decode_from_slice(payload, bincode::config::standard())
                    .map_err(|e| io::Error::other(format!("bincode decode (v6): {e}")))?;
            return Ok(old.into());
        }
        if version == 5 {
            let (old, _): (v5::VolumeMetadata, _) =
                bincode::serde::decode_from_slice(payload, bincode::config::standard())
                    .map_err(|e| io::Error::other(format!("bincode decode (v5): {e}")))?;
            return Ok(old.into());
        }
        let (metadata, _): (VolumeMetadata, _) =
            bincode::serde::decode_from_slice(payload, bincode::config::standard())
                .map_err(|e| io::Error::other(format!("bincode decode: {e}")))?;

        Ok(metadata)
    }

    /// Persist volume metadata to disk atomically.
    pub fn save(&self, metadata: &VolumeMetadata) -> io::Result<()> {
        let dat_path = self.data_dir.join(METADATA_FILE);
        let tmp_path = self.data_dir.join(METADATA_TMP);
        let bak_path = self.data_dir.join(METADATA_BAK);

        let buf = Self::encode(metadata)?;

        // Backup current .dat → .bak
        if dat_path.exists() {
            let _ = std::fs::rename(&dat_path, &bak_path);
        }

        // Write to .tmp
        std::fs::write(&tmp_path, &buf)?;

        // fsync the file
        let file = std::fs::File::open(&tmp_path)?;
        file.sync_all()?;
        drop(file);

        // Rename .tmp → .dat
        std::fs::rename(&tmp_path, &dat_path)?;

        // fsync the directory
        if let Ok(dir) = std::fs::File::open(&self.data_dir) {
            let _ = dir.sync_all();
        }

        Ok(())
    }

    /// Load volume metadata from disk. Tries `.dat` first, falls back to `.bak`.
    pub fn load(&self) -> io::Result<VolumeMetadata> {
        let dat_path = self.data_dir.join(METADATA_FILE);
        let bak_path = self.data_dir.join(METADATA_BAK);

        // Try primary
        if dat_path.exists() {
            match Self::try_load(&dat_path) {
                Ok(m) => return Ok(m),
                Err(e) => {
                    tracing::warn!("Primary metadata corrupt: {e}, trying backup");
                }
            }
        }

        // Try backup
        if bak_path.exists() {
            match Self::try_load(&bak_path) {
                Ok(m) => {
                    tracing::info!("Restored metadata from backup");
                    return Ok(m);
                }
                Err(e) => {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("both primary and backup metadata corrupt: {e}"),
                    ));
                }
            }
        }

        Err(io::Error::new(io::ErrorKind::NotFound, "no metadata file found"))
    }

    fn try_load(path: &Path) -> io::Result<VolumeMetadata> {
        let data = std::fs::read(path)?;
        Self::decode(&data)
    }

    /// Check if any metadata file exists.
    pub fn exists(&self) -> bool {
        self.data_dir.join(METADATA_FILE).exists() || self.data_dir.join(METADATA_BAK).exists()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use uuid::Uuid;

    fn test_metadata() -> VolumeMetadata {
        let array_id = RaidArrayId(Uuid::new_v4());
        let vol_id = VolumeId(Uuid::new_v4());
        let slab_id = crate::drive::slab::SlabId(Uuid::new_v4());
        let mut extents = BTreeMap::new();
        extents.insert(0, ExtentLocation { slab_id, slot_idx: 3, ref_count: 2, generation: 1, mirrors: vec![] });
        extents.insert(1, ExtentLocation::new(slab_id, 9));

        VolumeMetadata {
            extent_size: 4 * 1024 * 1024,
            arrays: vec![ArrayRecord {
                array_id,
                total_capacity: 64 * 1024 * 1024,
            }],
            volumes: vec![VolumeRecord {
                id: vol_id,
                name: "test-vol".to_string(),
                virtual_size: 100 * 1024 * 1024,
                array_id: Some(array_id),
                extents,
                retention: Retention::Keep,
                redundancy: RedundancyPolicy::none(),
                parity: BTreeMap::new(),
                failed_slabs: Vec::new(),
                parent: None,
                sealed: false,
                access: Access::ReadWrite,
                fs: None,
                owner: None,
                    lba: crate::volume::thin::Lba::DEFAULT,
                template: false,
                    extent_size: 0,
                    origin: Default::default(),
                    tier: None,
                    digest: None,
                    scheme: None,
                    layout: Default::default(),
                    secret: false,
                    namespace: None,
                    rollback: None,
                    grow: None,
                }],
        }
    }

    /// A V5 record — everything but access — loads read-write.
    ///
    /// The safe reading of silence: a volume that took writes before an
    /// upgrade must still take them after one. Sealing still refuses on its
    /// own, so a sealed V5 record does not become writable here.
    #[test]
    fn a_v5_record_loads_read_write() {
        let slab_id = crate::drive::slab::SlabId(Uuid::new_v4());
        let mut extents = BTreeMap::new();
        extents.insert(3u64, ExtentLocation::new(slab_id, 9));
        let old = v5::VolumeMetadata {
            extent_size: 1 << 20,
            arrays: vec![],
            volumes: vec![
                v5::VolumeRecord {
                    id: VolumeId(Uuid::from_u128(55)),
                    name: "five".into(),
                    virtual_size: 1 << 30,
                    array_id: None,
                    extents,
                    retention: Retention::Keep,
                    redundancy: RedundancyPolicy::mirror(2),
                    parity: BTreeMap::new(),
                    failed_slabs: vec![slab_id],
                    parent: Some(VolumeId(Uuid::from_u128(54))),
                    sealed: false,
                    fs: None,
                    },
                v5::VolumeRecord {
                    id: VolumeId(Uuid::from_u128(56)),
                    name: "golden".into(),
                    virtual_size: 1 << 30,
                    array_id: None,
                    extents: BTreeMap::new(),
                    retention: Retention::Keep,
                    redundancy: RedundancyPolicy::none(),
                    parity: BTreeMap::new(),
                    failed_slabs: vec![],
                    parent: None,
                    sealed: true,
                    fs: None,
                },
            ],
        };
        let payload = bincode::serde::encode_to_vec(&old, bincode::config::standard()).unwrap();
        let mut buf = Vec::new();
        buf.extend_from_slice(&MAGIC);
        buf.extend_from_slice(&5u32.to_le_bytes());
        buf.extend_from_slice(&(payload.len() as u64).to_le_bytes());
        buf.extend_from_slice(&0u64.to_le_bytes());
        buf.extend_from_slice(&payload);
        let crc = crc32c::crc32c(&buf);
        buf.extend_from_slice(&crc.to_le_bytes());
        let back = MetadataStore::decode(&buf).expect("a V5 record must still load");
        let v = &back.volumes[0];
        assert_eq!(v.access, Access::ReadWrite);
        assert_eq!(v.parent, Some(VolumeId(Uuid::from_u128(54))));
        assert_eq!(v.failed_slabs, vec![slab_id]);
        let g = &back.volumes[1];
        assert!(g.sealed, "sealing survives the conversion");
        assert_eq!(g.access, Access::ReadWrite, "and is not confused with the setting");
    }

    /// A V4 record — redundancy but no lineage — loads with nothing sealed.
    #[test]
    fn a_v4_record_loads_with_no_lineage() {
        let slab_id = crate::drive::slab::SlabId(Uuid::new_v4());
        let mut extents = BTreeMap::new();
        extents.insert(1u64, ExtentLocation::new(slab_id, 5));
        let old = v4::VolumeMetadata {
            extent_size: 1 << 20,
            arrays: vec![],
            volumes: vec![v4::VolumeRecord {
                id: VolumeId(Uuid::from_u128(44)),
                name: "four".into(),
                virtual_size: 1 << 30,
                array_id: None,
                extents,
                retention: Retention::Keep,
                redundancy: RedundancyPolicy::mirror(2),
                parity: BTreeMap::new(),
                failed_slabs: vec![slab_id],
                }],
        };
        let payload = bincode::serde::encode_to_vec(&old, bincode::config::standard()).unwrap();
        let mut buf = Vec::new();
        buf.extend_from_slice(&MAGIC);
        buf.extend_from_slice(&4u32.to_le_bytes());
        buf.extend_from_slice(&(payload.len() as u64).to_le_bytes());
        buf.extend_from_slice(&0u64.to_le_bytes());
        buf.extend_from_slice(&payload);
        let crc = crc32c::crc32c(&buf);
        buf.extend_from_slice(&crc.to_le_bytes());
        let back = MetadataStore::decode(&buf).expect("a V4 record must still load");
        let v = &back.volumes[0];
        assert_eq!(v.redundancy, RedundancyPolicy::mirror(2));
        assert_eq!(v.failed_slabs, vec![slab_id]);
        assert!(v.parent.is_none() && !v.sealed && v.fs.is_none());
    }

    #[test]
    fn v5_lineage_round_trips() {
        let parent = VolumeId(Uuid::from_u128(1));
        let meta = VolumeMetadata {
            extent_size: 1 << 20,
            arrays: vec![],
            volumes: vec![VolumeRecord {
                id: VolumeId(Uuid::from_u128(2)),
                name: "child".into(),
                virtual_size: 1 << 30,
                array_id: None,
                extents: BTreeMap::new(),
                retention: Retention::Keep,
                redundancy: RedundancyPolicy::none(),
                parity: BTreeMap::new(),
                failed_slabs: Vec::new(),
                parent: Some(parent),
                sealed: true,
                access: Access::ReadWrite,
                fs: Some(FsInfo {
                    kind: "ext4".into(),
                    journal: true,
                    features: Some("^64bit".into()),
                    sixty_four_bit: false,
                    metadata_csum: true,
                    csum_seed: true,
                    label: "root".into(),
                    uuid: Some(Uuid::from_u128(9)),
                }),
                template: false,
                owner: None,
                    lba: crate::volume::thin::Lba::DEFAULT,
                extent_size: 0,
                origin: Default::default(),
                    tier: None,
                    digest: None,
                    scheme: None,
                    layout: Default::default(),
                    secret: false,
                    namespace: None,
                    rollback: None,
                    grow: None,
            }],
        };
        let back = MetadataStore::decode(&MetadataStore::encode(&meta).unwrap()).unwrap();
        let v = &back.volumes[0];
        assert_eq!(v.parent, Some(parent));
        assert!(v.sealed);
        assert_eq!(v.fs.as_ref().unwrap().uuid, Some(Uuid::from_u128(9)));
    }

    /// A V3 record — one leg per extent, no policy — must load as an
    /// unreplicated volume with its extents intact. Same reasoning as the V2
    /// test below: bincode has no defaults, so the old shape is decoded as
    /// itself.
    #[test]
    fn a_v3_record_loads_as_unreplicated() {
        let slab_id = crate::drive::slab::SlabId(Uuid::new_v4());
        let mut extents = BTreeMap::new();
        extents.insert(4u64, LegacyLocation { slab_id, slot_idx: 11, ref_count: 2, generation: 3 });
        let old = v3::VolumeMetadata {
            extent_size: 1 << 20,
            arrays: vec![],
            volumes: vec![v3::VolumeRecord {
                id: VolumeId(Uuid::from_u128(3)),
                name: "three".into(),
                virtual_size: 1 << 30,
                array_id: None,
                extents,
                retention: Retention::Ephemeral,
                }],
        };
        let payload = bincode::serde::encode_to_vec(&old, bincode::config::standard()).unwrap();
        let mut buf = Vec::new();
        buf.extend_from_slice(&MAGIC);
        buf.extend_from_slice(&3u32.to_le_bytes());
        buf.extend_from_slice(&(payload.len() as u64).to_le_bytes());
        buf.extend_from_slice(&0u64.to_le_bytes());
        buf.extend_from_slice(&payload);
        let crc = crc32c::crc32c(&buf);
        buf.extend_from_slice(&crc.to_le_bytes());

        let back = MetadataStore::decode(&buf).expect("a V3 record must still load");
        let v = &back.volumes[0];
        assert_eq!(v.name, "three");
        assert_eq!(v.retention, Retention::Ephemeral);
        assert!(v.redundancy.is_none());
        let loc = &v.extents[&4];
        assert_eq!((loc.slab_id, loc.slot_idx, loc.ref_count, loc.generation), (slab_id, 11, 2, 3));
        assert!(loc.mirrors.is_empty());
        assert!(v.parity.is_empty() && v.failed_slabs.is_empty());
    }

    /// Mirrors, parity groups, the policy and the failed set all survive.
    #[test]
    fn v4_redundancy_round_trips() {
        let (a, b, c) = (
            crate::drive::slab::SlabId(Uuid::new_v4()),
            crate::drive::slab::SlabId(Uuid::new_v4()),
            crate::drive::slab::SlabId(Uuid::new_v4()),
        );
        let mut extents = BTreeMap::new();
        extents.insert(0u64, ExtentLocation::with_legs(
            crate::volume::gem::Leg::new(a, 1), vec![crate::volume::gem::Leg::new(b, 2)],
        ));
        let mut parity = BTreeMap::new();
        parity.insert(0u64, ParityGroup::new(vec![crate::volume::gem::Leg::new(c, 5)], 4));
        let meta = VolumeMetadata {
            extent_size: 1 << 20,
            arrays: vec![],
            volumes: vec![VolumeRecord {
                id: VolumeId(Uuid::from_u128(4)),
                name: "four".into(),
                virtual_size: 1 << 30,
                array_id: None,
                extents,
                retention: Retention::Keep,
                redundancy: RedundancyPolicy::parse("raid5:4+1@shelf").unwrap(),
                parity,
                failed_slabs: vec![b],
                parent: None,
                sealed: false,
                access: Access::ReadWrite,
                fs: None,
                owner: None,
                    lba: crate::volume::thin::Lba::DEFAULT,
                template: false,
                    extent_size: 0,
                    origin: Default::default(),
                    tier: None,
                    digest: None,
                    scheme: None,
                    layout: Default::default(),
                    secret: false,
                    namespace: None,
                    rollback: None,
                    grow: None,
                }],
        };
        let back = MetadataStore::decode(&MetadataStore::encode(&meta).unwrap()).unwrap();
        let v = &back.volumes[0];
        assert_eq!(v.redundancy.spelling(), "raid5:4+1@shelf");
        assert_eq!(v.extents[&0].mirrors, vec![crate::volume::gem::Leg::new(b, 2)]);
        assert_eq!(v.parity[&0].legs, vec![crate::volume::gem::Leg::new(c, 5)]);
        assert_eq!(v.failed_slabs, vec![b]);
    }

    /// A record with no owner, beside one with a cluster-scoped owner whose
    /// uid is unknown, must decode. With `skip_serializing_if` on those fields
    /// bincode wrote less than it read and the whole file failed with
    /// `UnexpectedEnd` (#118 found it; every round-trip test here was red).
    #[test]
    fn records_without_an_owner_round_trip() {
        let mut meta = test_metadata();
        let mut owned = meta.volumes[0].clone();
        meta.volumes[0].owner = None;
        owned.id = VolumeId(Uuid::from_u128(77));
        owned.name = "owned".into();
        owned.owner = Some(Owner {
            kind: "CloudImage".into(),
            namespace: String::new(),
            name: "fedora-44".into(),
            uid: None,
            container: None,
        });
        meta.volumes.push(owned);
        let back = MetadataStore::decode(&MetadataStore::encode(&meta).unwrap())
            .expect("records without an owner must decode");
        assert_eq!(back.volumes.len(), 2);
        assert!(back.volumes[0].owner.is_none());
        assert_eq!(back.volumes[1].owner.as_ref().unwrap().name, "fedora-44");
    }

    #[test]
    fn encode_decode_roundtrip() {
        let meta = test_metadata();
        let encoded = MetadataStore::encode(&meta).unwrap();

        // Verify header
        assert_eq!(&encoded[0..8], b"STRMVOL\0");
        let version = u32::from_le_bytes(encoded[8..12].try_into().unwrap());
        // Nothing here needs V9, so it is written as V8 (#228).
        assert_eq!(version, VERSION_V8);

        let decoded = MetadataStore::decode(&encoded).unwrap();
        assert_eq!(decoded.extent_size, meta.extent_size);
        assert_eq!(decoded.volumes.len(), 1);
        assert_eq!(decoded.volumes[0].name, "test-vol");
        assert_eq!(decoded.volumes[0].extents.len(), 2);
        assert_eq!(decoded.volumes[0].lba, 4096);
    }

    /// #228: a 512-byte volume makes the payload V9 and keeps its LBA; the
    /// same payload without it is V8 bytes an older engine decodes as its
    /// own current shape.
    #[test]
    fn lba_512_is_v9_and_default_is_v8() {
        let mut meta = test_metadata();
        let v8_bytes = MetadataStore::encode(&meta).unwrap();
        assert_eq!(u32::from_le_bytes(v8_bytes[8..12].try_into().unwrap()), 8);
        // What a V8 engine does with it: decode the payload as its own shape.
        let (old, _): (v8::VolumeMetadata, _) = bincode::serde::decode_from_slice(
            &v8_bytes[28..v8_bytes.len() - 4],
            bincode::config::standard(),
        )
        .expect("an older engine reads a payload with no 512 volume");
        assert_eq!(old.volumes[0].name, "test-vol");

        meta.volumes[0].lba = 512;
        let v9_bytes = MetadataStore::encode(&meta).unwrap();
        assert_eq!(u32::from_le_bytes(v9_bytes[8..12].try_into().unwrap()), 9);
        let back = MetadataStore::decode(&v9_bytes).unwrap();
        assert_eq!(back.volumes[0].lba, 512);
        assert_eq!(back.volumes[0].extents.len(), 2);
    }

    /// A V1 file (pre-#13) must still load: legacy shapes decode and convert,
    /// with empty slab extents (the GEM rebuild covers what V1 could express).
    #[test]
    fn v1_metadata_still_loads() {
        let array_id = RaidArrayId(Uuid::new_v4());
        let vol_id = VolumeId(Uuid::new_v4());
        let mut extent_map = BTreeMap::new();
        extent_map.insert(0, PhysicalExtent {
            array_id,
            offset: 0,
            length: 4 * 1024 * 1024,
            ref_count: 1,
        });
        let old = v1::VolumeMetadata {
            extent_size: 4 * 1024 * 1024,
            arrays: vec![ArrayRecord { array_id, total_capacity: 64 * 1024 * 1024 }],
            volumes: vec![v1::VolumeRecord {
                id: vol_id,
                name: "legacy".to_string(),
                virtual_size: 100 * 1024 * 1024,
                array_id,
                extent_map,
                }],
        };

        // Hand-build a version-1 envelope around the V1 payload.
        let payload =
            bincode::serde::encode_to_vec(&old, bincode::config::standard()).unwrap();
        let mut buf = Vec::new();
        buf.extend_from_slice(&MAGIC);
        buf.extend_from_slice(&1u32.to_le_bytes());
        buf.extend_from_slice(&(payload.len() as u64).to_le_bytes());
        buf.extend_from_slice(&0u64.to_le_bytes());
        buf.extend_from_slice(&payload);
        let crc = crc32c::crc32c(&buf);
        buf.extend_from_slice(&crc.to_le_bytes());

        let loaded = MetadataStore::decode(&buf).unwrap();
        assert_eq!(loaded.volumes.len(), 1);
        assert_eq!(loaded.volumes[0].name, "legacy");
        assert_eq!(loaded.volumes[0].array_id, Some(array_id));
        assert!(loaded.volumes[0].extents.is_empty());
    }

    #[test]
    fn save_and_load() {
        let dir = std::env::temp_dir().join(format!("stormblock-meta-test-{}", Uuid::new_v4()));
        let store = MetadataStore::new(dir.clone()).unwrap();
        let meta = test_metadata();

        store.save(&meta).unwrap();
        assert!(store.exists());

        let loaded = store.load().unwrap();
        assert_eq!(loaded.extent_size, meta.extent_size);
        assert_eq!(loaded.volumes.len(), 1);
        assert_eq!(loaded.volumes[0].name, "test-vol");
        assert_eq!(loaded.volumes[0].extents.len(), 2);
        assert_eq!(loaded.arrays.len(), 1);

        // Cleanup
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn corrupt_primary_falls_back_to_backup() {
        let dir = std::env::temp_dir().join(format!("stormblock-meta-backup-{}", Uuid::new_v4()));
        let store = MetadataStore::new(dir.clone()).unwrap();
        let meta = test_metadata();

        // Save good data (creates .dat)
        store.save(&meta).unwrap();

        // Save again (moves previous .dat → .bak, writes new .dat)
        store.save(&meta).unwrap();

        // Corrupt the primary .dat
        let dat_path = dir.join("volumes.dat");
        std::fs::write(&dat_path, b"CORRUPTED DATA").unwrap();

        // Load should fall back to .bak
        let loaded = store.load().unwrap();
        assert_eq!(loaded.volumes.len(), 1);
        assert_eq!(loaded.volumes[0].name, "test-vol");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn decode_bad_magic() {
        let mut data = MetadataStore::encode(&test_metadata()).unwrap();
        data[0..8].copy_from_slice(b"BADMAGIC");
        assert!(MetadataStore::decode(&data).is_err());
    }

    #[test]
    fn decode_bad_crc() {
        let mut data = MetadataStore::encode(&test_metadata()).unwrap();
        let len = data.len();
        data[len - 1] ^= 0xFF; // flip CRC byte
        assert!(MetadataStore::decode(&data).is_err());
    }

    #[test]
    fn decode_truncated() {
        let data = MetadataStore::encode(&test_metadata()).unwrap();
        assert!(MetadataStore::decode(&data[..20]).is_err());
    }

    #[test]
    fn no_metadata_returns_not_found() {
        let dir = std::env::temp_dir().join(format!("stormblock-meta-empty-{}", Uuid::new_v4()));
        let store = MetadataStore::new(dir.clone()).unwrap();
        assert!(!store.exists());
        let err = store.load().unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::NotFound);
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod retention_tests {
    use super::*;

    fn v3_record(retention: Retention) -> VolumeMetadata {
        VolumeMetadata {
            extent_size: 1 << 20,
            arrays: vec![],
            volumes: vec![VolumeRecord {
                id: VolumeId(uuid::Uuid::from_u128(7)),
                name: "data".into(),
                virtual_size: 1 << 30,
                array_id: None,
                extents: BTreeMap::new(),
                retention,
                redundancy: RedundancyPolicy::none(),
                parity: BTreeMap::new(),
                failed_slabs: Vec::new(),
                parent: None,
                sealed: false,
                access: Access::ReadWrite,
                fs: None,
                owner: None,
                    lba: crate::volume::thin::Lba::DEFAULT,
                template: false,
                    extent_size: 0,
                    origin: Default::default(),
                    tier: None,
                    digest: None,
                    scheme: None,
                    layout: Default::default(),
                    secret: false,
                    namespace: None,
                    rollback: None,
                    grow: None,
                }],
        }
    }

    #[test]
    fn retention_survives_the_round_trip() {
        for r in [Retention::Keep, Retention::Ephemeral] {
            let bytes = MetadataStore::encode(&v3_record(r)).unwrap();
            let back = MetadataStore::decode(&bytes).unwrap();
            assert_eq!(back.volumes[0].retention, r);
        }
    }

    /// A record written before the question existed must still load, and must
    /// load as **keep**. bincode is not self-describing, so this is not a
    /// matter of a defaulted field — the older shape has to be decoded as
    /// itself and converted, or the decoder reads past the end of the record.
    #[test]
    fn a_v2_record_still_loads_and_is_kept() {
        // Encode a genuine V2 payload: the old shape, with the old version.
        let old = v2::VolumeMetadata {
            extent_size: 1 << 20,
            arrays: vec![],
            volumes: vec![v2::VolumeRecord {
                id: VolumeId(uuid::Uuid::from_u128(9)),
                name: "from-before".into(),
                virtual_size: 4096,
                array_id: None,
                extents: BTreeMap::new(),
                }],
        };
        let payload =
            bincode::serde::encode_to_vec(&old, bincode::config::standard()).unwrap();
        let mut buf = Vec::new();
        buf.extend_from_slice(&MAGIC);
        buf.extend_from_slice(&2u32.to_le_bytes());
        buf.extend_from_slice(&(payload.len() as u64).to_le_bytes());
        buf.extend_from_slice(&0u64.to_le_bytes());
        buf.extend_from_slice(&payload);
        let crc = crc32c::crc32c(&buf);
        buf.extend_from_slice(&crc.to_le_bytes());

        let back = MetadataStore::decode(&buf).expect("a V2 record must still load");
        assert_eq!(back.volumes[0].name, "from-before");
        assert_eq!(
            back.volumes[0].retention,
            Retention::Keep,
            "silence must not throw data away"
        );
    }

    #[test]
    fn silence_means_keep() {
        assert_eq!(Retention::default(), Retention::Keep);
    }

    #[test]
    fn every_spelling_an_operator_might_write() {
        assert_eq!(Retention::parse("keep"), Some(Retention::Keep));
        assert_eq!(Retention::parse("persistent"), Some(Retention::Keep));
        assert_eq!(Retention::parse("Ephemeral"), Some(Retention::Ephemeral));
        assert_eq!(Retention::parse("throw-away"), Some(Retention::Ephemeral));
        assert_eq!(Retention::parse("scratch"), Some(Retention::Ephemeral));
        assert_eq!(Retention::parse("maybe"), None);
        for r in [Retention::Keep, Retention::Ephemeral] {
            assert_eq!(Retention::parse(r.as_str()), Some(r));
        }
    }
}

/// The u64 slot index in memory (#158, stage A) changes nothing on disk:
/// bincode's standard config writes integers as varints, so a v1 record
/// written now decodes in an engine whose slot index was u32, and the other
/// way round, for every slot a v1 slab can have.
#[cfg(test)]
mod u64_slot_compat {
    use crate::drive::slab::SlabId;
    use crate::volume::gem::{ExtentLocation, Leg};

    #[derive(serde::Serialize, serde::Deserialize, Debug, PartialEq)]
    struct OldLeg {
        slab_id: SlabId,
        slot_idx: u32,
    }

    #[derive(serde::Serialize, serde::Deserialize, Debug, PartialEq)]
    struct OldLocation {
        slab_id: SlabId,
        slot_idx: u32,
        ref_count: u32,
        generation: u64,
        mirrors: Vec<OldLeg>,
    }

    #[test]
    fn a_record_written_with_u64_slots_reads_as_the_u32_shape_and_back() {
        let cfg = bincode::config::standard();
        let sid = SlabId(uuid::Uuid::new_v4());
        for slot in [0u64, 1, 300, 70_000, u32::MAX as u64] {
            let now = ExtentLocation {
                slab_id: sid,
                slot_idx: slot,
                ref_count: 2,
                generation: 9,
                mirrors: vec![Leg::new(sid, slot / 2)],
            };
            let bytes = bincode::serde::encode_to_vec(&now, cfg).unwrap();
            let (old, _): (OldLocation, _) = bincode::serde::decode_from_slice(&bytes, cfg).unwrap();
            assert_eq!(old.slot_idx as u64, slot);
            assert_eq!(old.mirrors[0].slot_idx as u64, slot / 2);
            let back = bincode::serde::encode_to_vec(&old, cfg).unwrap();
            assert_eq!(back, bytes, "the same bytes either way");
            let (again, _): (ExtentLocation, _) = bincode::serde::decode_from_slice(&back, cfg).unwrap();
            assert_eq!(again.slot_idx, slot);
        }
    }
}
