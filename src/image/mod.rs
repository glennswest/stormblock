//! Image assembly — a bootable disk, built out of pallets.
//!
//! From `docs/pallets.md`: *a disk image is a GPT plus a concatenation of
//! pallets*, because every pallet is self-contained and partition-relative.
//! Adding one is appending bytes and adding a GPT entry; removing one is
//! deleting an entry. Nothing inside is rewritten, and nothing is re-signed.
//!
//! ```text
//! ESP (FAT32)                 <- the floor; firmware needs FAT
//! pallet: stormcos-boot v2    <- kernel + initramfs + cmdline
//! pallet: stormcos-boot v1    <- the fallback, still intact
//! pallet: platform-core       <- container images
//! pallet: app-<name>          <- application members
//! stormblock slab             <- everything mutable
//! ```
//!
//! The builder does not reimplement any of that. **An image file is a drive**
//! to this engine — same GPT, same partitions, same code — so assembly opens
//! the file as a `FileDevice` and drives the ordinary `PalletManager`:
//! publishing into an image is the same operation as publishing onto a disk,
//! and every pallet is verified where it lands rather than where it was built.
//!
//! Output formats are conversions of the finished raw image, except the ISO,
//! which is a filesystem in its own right with the same partitions appended
//! behind it.

pub mod build;
pub mod local;
pub mod local_boot;
pub mod stage;
pub mod storage;
pub mod install;
pub mod partner;
pub mod decode;
pub mod import;
pub mod offline;
pub mod fat;
pub mod formats;
pub mod iso;

use std::fmt;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

pub use build::{BuildReport, ImageBuilder};
pub use formats::ImageFormat;

/// Errors from image assembly.
#[derive(Debug)]
pub enum ImageError {
    Io(std::io::Error),
    Drive(crate::drive::DriveError),
    Pallet(crate::pallet::PalletError),
    /// The spec does not describe a buildable image.
    Spec(String),
    /// The declared contents do not fit the declared size.
    TooSmall { need: u64, have: u64 },
    Other(String),
}

impl fmt::Display for ImageError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ImageError::Io(e) => write!(f, "I/O error: {e}"),
            ImageError::Drive(e) => write!(f, "drive error: {e}"),
            ImageError::Pallet(e) => write!(f, "pallet error: {e}"),
            ImageError::Spec(m) => write!(f, "bad image spec: {m}"),
            ImageError::TooSmall { need, have } => write!(
                f,
                "image is {have} bytes and its contents need {need}: raise `size`, or drop it \
                 entirely and let the builder size the image"
            ),
            ImageError::Other(m) => write!(f, "{m}"),
        }
    }
}

impl std::error::Error for ImageError {}

impl From<std::io::Error> for ImageError {
    fn from(e: std::io::Error) -> Self {
        ImageError::Io(e)
    }
}
impl From<crate::drive::DriveError> for ImageError {
    fn from(e: crate::drive::DriveError) -> Self {
        ImageError::Drive(e)
    }
}
impl From<crate::pallet::PalletError> for ImageError {
    fn from(e: crate::pallet::PalletError) -> Self {
        ImageError::Pallet(e)
    }
}

pub type Result<T> = std::result::Result<T, ImageError>;

// ---------------------------------------------------------------- the spec

/// A whole image, as a TOML document.
///
/// Sizes are human strings (`512M`, `8G`). Exactly one partition may say
/// `rest`, and only when the image has an explicit `size` — otherwise there is
/// no "rest" to take.
///
/// **Every struct here rejects a key it does not know** (#81). A spec is a
/// hand-edited file with no schema anywhere else, and a section name is easy
/// to get wrong: `[[slab.clone]]` for `[[slab.golden]]` was accepted in
/// silence, the build reported success, and the failure surfaced one image,
/// one copy and one boot later as a root device that never appeared. A spec
/// naming something the builder does not implement is not going to produce
/// the image its author wanted, so it is refused where it can still be fixed.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ImageSpec {
    #[serde(default)]
    pub name: String,
    /// Total image size. Omit and the builder sizes it from the contents.
    #[serde(default)]
    pub size: Option<String>,
    /// LBA size for the partition table. Unset, it is the block of what is
    /// written to: 4096 for a file. A disk with 512-byte sectors needs 512.
    #[serde(default)]
    pub block_size: Option<u32>,
    #[serde(default)]
    pub esp: Option<EspSpec>,
    #[serde(default, rename = "pallet")]
    pub pallets: Vec<PalletEntry>,
    #[serde(default, rename = "partition")]
    pub partitions: Vec<RawPartition>,
    #[serde(default)]
    pub slab: Option<SlabPartition>,
    /// The *other* mutable end: identity and state, in a partition of its own
    /// so that replacing the system slab is an install rather than an
    /// amnesia event (#88). Omit it and the image has one slab, as before.
    #[serde(default)]
    pub data_slab: Option<SlabPartition>,
}

/// The EFI System Partition — the floor, because firmware needs FAT.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EspSpec {
    /// Defaults to 100M, or the size of `from_image`.
    #[serde(default)]
    pub size: Option<String>,
    /// Build a FAT32 filesystem from this directory tree.
    #[serde(default)]
    pub from_dir: Option<PathBuf>,
    /// Or copy a filesystem image in verbatim.
    #[serde(default)]
    pub from_image: Option<PathBuf>,
    /// Or copy one in from a sealed volume in this engine, by id or name
    /// (#737), its first `byte_len` bytes, read in place. Only a build the
    /// engine runs (`POST /api/v1/images`) has volumes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from_volume: Option<String>,
    /// How many bytes of `from_volume` are the image (absent: all of it).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub byte_len: Option<u64>,
    #[serde(default)]
    pub label: Option<String>,
}

/// One pallet in the image: either composed here, or taken from elsewhere.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PalletEntry {
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub kind: Option<String>,
    #[serde(default)]
    pub version: Option<u64>,
    #[serde(default)]
    pub version_label: Option<String>,
    #[serde(default)]
    pub size: Option<String>,
    /// Selection order. Higher wins; 0 never boots.
    #[serde(default)]
    pub priority: Option<u8>,
    /// Boot attempts before it is passed over. `0` is refused unless
    /// `successful` (#57): a pallet with no attempts that was never confirmed
    /// is never a candidate, and would silently never appear in the ladder.
    #[serde(default)]
    pub tries: Option<u8>,
    /// Mark it known-good: the proven fallback beside an upgrade (#57).
    /// Default false: a pallet earns the bit on its first good boot.
    #[serde(default)]
    pub successful: Option<bool>,
    #[serde(default)]
    pub read_only: Option<bool>,
    #[serde(default)]
    pub sealed: Option<bool>,
    #[serde(default)]
    pub members: Vec<MemberEntry>,
    /// Copy a pallet that already exists, from another image or a drive.
    /// Byte for byte: nothing inside is rewritten and nothing is re-signed.
    #[serde(default)]
    pub from_image: Option<PathBuf>,
    /// Which one, when `from_image` holds several. Omit to take them all.
    #[serde(default)]
    pub id: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MemberEntry {
    pub name: String,
    pub role: String,
    #[serde(default)]
    pub kind: Option<String>,
    /// Content from a file…
    #[serde(default)]
    pub file: Option<PathBuf>,
    /// …or written inline, for a kernel command line or a small config…
    #[serde(default)]
    pub text: Option<String>,
    /// …or a blob in the engine's blob store, `sha256:<hex>` (#733), read in
    /// place. Only a build the engine runs (`POST /api/v1/images`) has a
    /// store; it looks each one up, and holds it, before the build starts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blob: Option<String>,
    /// …or a sealed volume in this engine, by id or name (#737), its first
    /// `byte_len` bytes, read in place: a registry blob kept as a volume.
    /// Only a build the engine runs has volumes; it looks each one up, and
    /// holds it, before the build starts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub volume: Option<String>,
    /// How many bytes of `volume` are the member (absent: all of it).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub byte_len: Option<u64>,
}

/// A partition that is not a pallet: firmware blobs, a data image, anything.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RawPartition {
    pub name: String,
    #[serde(default)]
    pub size: Option<String>,
    /// `esp`, `linux`, `swap`, `basic`, or an explicit GUID.
    #[serde(default)]
    pub r#type: Option<String>,
    #[serde(default)]
    pub from_file: Option<PathBuf>,
}

/// The mutable end of the image: a formatted slab, usually taking the rest.
///
/// An empty slab makes an image that *contains* a node; the goldens make one
/// that *is* one. Each `[[slab.golden]]` lands an immutable golden volume in
/// the slab and takes the first CoW clone of it, and the clone is what the
/// node runs from — a golden is never used directly (#62).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SlabPartition {
    #[serde(default)]
    pub size: Option<String>,
    #[serde(default)]
    pub tier: Option<String>,
    #[serde(default)]
    pub slot_size: Option<u64>,
    #[serde(default)]
    pub name: Option<String>,
    /// Bytes reserved inside the slab for its own `volumes.dat`. Omit and the
    /// builder sizes it from the slab; there is no filesystem in an image to
    /// keep that record anywhere else.
    #[serde(default)]
    pub meta_size: Option<String>,
    #[serde(default, rename = "golden")]
    pub goldens: Vec<GoldenSpec>,
}

/// A golden volume in the slab, and the first clone taken of it.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GoldenSpec {
    /// Base name. The golden volume is `<name>.golden` unless `golden_name`
    /// says otherwise, and the clone is `<name>` unless `clone` does.
    pub name: String,
    /// Where the content comes from: a path, or `pallet:<pallet>/<member>`
    /// to take it from a pallet this image already carries.
    #[serde(default)]
    pub from: Option<String>,
    /// A file, spelled out. Equivalent to a `from` that is not a `pallet:`.
    #[serde(default)]
    pub file: Option<PathBuf>,
    /// Name of the first clone. Defaults to `name` — this is what
    /// `stormblock.volume=` on the kernel command line resolves to.
    #[serde(default)]
    pub clone: Option<String>,
    /// Several clones of one golden, for a golden that exists to be cloned
    /// repeatedly — a blank filesystem every data container starts from, say.
    /// Each name becomes its own CoW clone sharing the golden's extents, so
    /// ten data containers cost the golden once.
    #[serde(default)]
    pub clones: Vec<String>,
    /// Name of the golden itself. Defaults to `<name>.golden`.
    #[serde(default)]
    pub golden_name: Option<String>,
    /// This golden is a blank template: something to be cloned from, not
    /// something to run.
    ///
    /// The image already says so — `data1` declares its blanks
    /// `role = "blank"` — but that lives on the pallet member and does not
    /// survive onto the volume, so a node attaching the slab has every blank
    /// it needs and no way to know which they are. Recorded here so the fact
    /// travels with the golden and templates can be *derived* at attach
    /// rather than registered in a store that needs a filesystem to exist
    /// (#100).
    #[serde(default)]
    pub template: bool,
    /// Its clones are secret volumes (#74): never cloned, snapshotted,
    /// composed, copied or exported; a local ublk device for one consumer;
    /// erased on delete. The golden is the blank they start from and stays
    /// an ordinary golden (stormcos's `stormcert-data`).
    #[serde(default)]
    pub secret: bool,
    /// Volume size. Defaults to the content, rounded up to a slot.
    #[serde(default)]
    pub size: Option<String>,
    /// The golden's grow policy (#691, #690's `spec.grow`): `grow = { max =
    /// "1T", step = "8G" }`. Set on the golden the build lays, so every
    /// clone of it — the image's own and each node's — grows by `step`, up
    /// to `max`, once its filesystem is past 80% used. `step` defaults to
    /// 1 GiB and is rounded up to whole GiB; `max` is at least one step.
    #[serde(default)]
    pub grow: Option<GrowSpec>,
    /// Who the clones belong to (#670): `owner = { kind = "Service",
    /// namespace = "kube-system", name = "fastetcd" }`. Set on every clone
    /// this entry takes, never on the golden (a golden is the release's), so
    /// no clone is born unclaimed; stage and install carry it to each node.
    #[serde(default)]
    pub owner: Option<OwnerSpec>,
}

/// An owner said by a golden entry (#670): a volume's `owner`, written by
/// whoever writes the release, which is the one place that knows which
/// service a clone is for. An unknown field is refused, never dropped.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OwnerSpec {
    pub kind: String,
    /// Empty for a cluster-scoped owner.
    #[serde(default)]
    pub namespace: String,
    pub name: String,
    /// The owner's uid, when the writer knows it; absent rather than guessed.
    #[serde(default)]
    pub uid: Option<String>,
}

impl OwnerSpec {
    /// The volume owner it says, or why it says none: a kind and a name are
    /// both needed (a partial owner looks like an answer), and a namespace
    /// is a DNS label.
    pub fn owner(&self) -> std::result::Result<crate::volume::metadata::Owner, String> {
        let (kind, name, ns) = (self.kind.trim(), self.name.trim(), self.namespace.trim());
        if kind.is_empty() || name.is_empty() {
            return Err("an owner needs a kind and a name".into());
        }
        if !ns.is_empty() && !crate::volume::metadata::valid_namespace(ns) {
            return Err(format!("owner namespace '{ns}' is not a DNS label"));
        }
        Ok(crate::volume::metadata::Owner {
            kind: kind.to_string(),
            namespace: ns.to_string(),
            name: name.to_string(),
            uid: self.uid.as_deref().map(str::trim).filter(|u| !u.is_empty()).map(str::to_string),
            container: None,
        })
    }
}

/// A size in an image spec: bytes, or `64G` / `64Gi` (base 1024).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum SpecSize {
    Bytes(u64),
    Text(String),
}

impl SpecSize {
    fn json(&self) -> serde_json::Value {
        match self {
            SpecSize::Bytes(n) => serde_json::Value::from(*n),
            SpecSize::Text(s) => serde_json::Value::from(s.as_str()),
        }
    }
}

/// `grow = { max, step }` on a golden (#691): the spelling of a Volume's
/// `spec.grow` (#690).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GrowSpec {
    pub max: SpecSize,
    #[serde(default)]
    pub step: Option<SpecSize>,
}

impl GrowSpec {
    /// The policy it says, or why it says none.
    pub fn policy(&self) -> std::result::Result<crate::volume::metadata::GrowPolicy, String> {
        crate::volume::metadata::GrowPolicy::parse(&self.max.json(), self.step.as_ref().map(SpecSize::json).as_ref())
    }
}

impl ImageSpec {
    pub fn from_toml(text: &str) -> Result<ImageSpec> {
        let spec: ImageSpec = toml::from_str(text).map_err(|e| ImageError::Spec(e.to_string()))?;
        spec.check()?;
        Ok(spec)
    }

    /// What a spec says that cannot be built as written, refused before
    /// anything is laid down: a pallet's priority or tries past the four
    /// bits its GPT attribute holds (#102).
    /// Every sealed volume the spec reads (#737), as `(volume, byte_len,
    /// who reads it)`: the members' `volume` and the ESP's `from_volume`.
    /// Whoever runs the build opens each one and hands it to
    /// [`ImageBuilder::volumes`](build::ImageBuilder::volumes).
    pub fn volume_sources(&self) -> Vec<(String, Option<u64>, String)> {
        let mut out = Vec::new();
        if let Some(esp) = &self.esp {
            if let Some(v) = &esp.from_volume {
                out.push((v.clone(), esp.byte_len, "an image build's ESP".to_string()));
            }
        }
        for p in &self.pallets {
            for m in &p.members {
                if let Some(v) = &m.volume {
                    out.push((v.clone(), m.byte_len, format!("an image build's member '{}'", m.name)));
                }
            }
        }
        out
    }

    pub fn check(&self) -> Result<()> {
        for p in &self.pallets {
            crate::pallet::manager::check_attributes(p.priority, p.tries.unwrap_or(0)).map_err(|e| {
                ImageError::Spec(format!(
                    "pallet '{}': {e}",
                    p.name.as_deref().unwrap_or("(from_image)")
                ))
            })?;
        }
        // One source a member (#733, #737): a blob or a volume beside a file
        // or text would leave which one is published to the order the
        // builder reads them.
        for p in &self.pallets {
            for m in &p.members {
                let given = [m.file.is_some(), m.text.is_some(), m.blob.is_some(), m.volume.is_some()];
                if given.iter().filter(|&&g| g).count() > 1 {
                    return Err(ImageError::Spec(format!(
                        "member '{}': give one of file, text, blob or volume",
                        m.name
                    )));
                }
                if m.byte_len.is_some() && m.volume.is_none() {
                    return Err(ImageError::Spec(format!(
                        "member '{}': byte_len is the length of a `volume` source; give it with one",
                        m.name
                    )));
                }
                if let Some(d) = &m.blob {
                    crate::blobs::format::parse_digest(d)
                        .map_err(|e| ImageError::Spec(format!("member '{}': blob: {e}", m.name)))?;
                }
            }
        }
        if let Some(esp) = &self.esp {
            let given = [esp.from_dir.is_some(), esp.from_image.is_some(), esp.from_volume.is_some()];
            if given.iter().filter(|&&g| g).count() > 1 {
                return Err(ImageError::Spec("esp: give one of from_dir, from_image or from_volume".into()));
            }
            if esp.byte_len.is_some() && esp.from_volume.is_none() {
                return Err(ImageError::Spec(
                    "esp: byte_len is the length of `from_volume`; give it with one".into(),
                ));
            }
        }
        // A grow policy (#691) or an owner (#670) that cannot be applied is
        // refused before anything is laid down, not when the golden is.
        for slab in self.slab.iter().chain(self.data_slab.iter()) {
            for g in &slab.goldens {
                if let Some(grow) = &g.grow {
                    grow.policy().map_err(|e| ImageError::Spec(format!("golden '{}': grow: {e}", g.name)))?;
                }
                if let Some(o) = &g.owner {
                    o.owner().map_err(|e| ImageError::Spec(format!("golden '{}': owner: {e}", g.name)))?;
                }
            }
        }
        Ok(())
    }

    pub async fn load(path: impl AsRef<std::path::Path>) -> Result<ImageSpec> {
        let text = tokio::fs::read_to_string(path.as_ref()).await?;
        ImageSpec::from_toml(&text)
    }
}

// --------------------------------------------------------- partition types

/// Well-known GPT partition type GUIDs, in the mixed-endian form GPT stores.
pub mod type_guid {
    /// EFI System Partition — `C12A7328-F81F-11D2-BA4B-00A0C93EC93B`.
    pub const ESP: [u8; 16] = [
        0x28, 0x73, 0x2A, 0xC1, 0x1F, 0xF8, 0xD2, 0x11, 0xBA, 0x4B, 0x00, 0xA0, 0xC9, 0x3E, 0xC9,
        0x3B,
    ];
    /// Linux filesystem data — `0FC63DAF-8483-4772-8E79-3D69D8477DE4`.
    pub const LINUX: [u8; 16] = [
        0xAF, 0x3D, 0xC6, 0x0F, 0x83, 0x84, 0x72, 0x47, 0x8E, 0x79, 0x3D, 0x69, 0xD8, 0x47, 0x7D,
        0xE4,
    ];
    /// Linux swap — `0657FD6D-A4AB-43C4-84E5-0933C84B4F4F`.
    pub const SWAP: [u8; 16] = [
        0x6D, 0xFD, 0x57, 0x06, 0xAB, 0xA4, 0xC4, 0x43, 0x84, 0xE5, 0x09, 0x33, 0xC8, 0x4B, 0x4F,
        0x4F,
    ];
    /// Microsoft basic data — `EBD0A0A2-B9E5-4433-87C0-68B6B72699C7`.
    pub const BASIC: [u8; 16] = [
        0xA2, 0xA0, 0xD0, 0xEB, 0xE5, 0xB9, 0x33, 0x44, 0x87, 0xC0, 0x68, 0xB6, 0xB7, 0x26, 0x99,
        0xC7,
    ];

    /// A stormblock slab — `4C9A7B2E-1D63-4F8A-9E51-0B7C2A6D3F14`.
    pub const SLAB: [u8; 16] = [
        0x2E, 0x7B, 0x9A, 0x4C, 0x63, 0x1D, 0x8A, 0x4F, 0x9E, 0x51, 0x0B, 0x7C, 0x2A, 0x6D, 0x3F,
        0x14,
    ];

    /// A stormblock **data** slab — `7D3E5A91-6C24-4B8F-A05D-2E9147BC6F38`.
    ///
    /// Its own type, not a label or a naming convention, because the question
    /// "may this device be reformatted?" is asked of a path an operator typed
    /// and has to be answerable from the partition table alone (#88).
    pub const SLAB_DATA: [u8; 16] = [
        0x91, 0x5A, 0x3E, 0x7D, 0x24, 0x6C, 0x8F, 0x4B, 0xA0, 0x5D, 0x2E, 0x91, 0x47, 0xBC, 0x6F,
        0x38,
    ];

    /// A drive's **data region** under `storage:` (#573) —
    /// `8F3C2D71-4A96-4E0B-B7C5-1D6E9A2F4B83`: one member of the node's
    /// stormraid set, raw. Its own type, so that neither a slab scan nor the
    /// "may this be reformatted" question (#88) takes it for a slab.
    pub const STORAGE_MEMBER: [u8; 16] = [
        0x71, 0x2D, 0x3C, 0x8F, 0x96, 0x4A, 0x0B, 0x4E, 0xB7, 0xC5, 0x1D, 0x6E, 0x9A, 0x2F, 0x4B,
        0x83,
    ];

    /// Resolve a name or an explicit GUID from a spec.
    pub fn parse(s: &str) -> Option<[u8; 16]> {
        match s.to_ascii_lowercase().as_str() {
            "esp" | "efi" => Some(ESP),
            "linux" | "linux-data" => Some(LINUX),
            "swap" => Some(SWAP),
            "basic" | "msdata" | "fat" => Some(BASIC),
            "slab" | "stormblock" => Some(SLAB),
            "data-slab" | "slab-data" | "stormblock-data" => Some(SLAB_DATA),
            "pallet" => Some(crate::pallet::PALLET_TYPE_GUID),
            "storage-member" | "stormblock-raid" => Some(STORAGE_MEMBER),
            other => uuid::Uuid::parse_str(other).ok().map(|u| u.to_bytes_le()),
        }
    }
}
