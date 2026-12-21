//! Composed pallets and composed disks — a per-node disk as a chain of goldens.
//!
//! [`compose`](super::compose) makes a volume out of other volumes by sharing
//! their slots. That is a *raw* composition: the result has no partition
//! table and nothing inside it knows it is on a disk, so it is not something
//! a node can boot. What a node boots is a GPT, an ESP, and pallets — and
//! `image build` lays every one of those down as bytes, per image, which is
//! why a fleet of a hundred nodes is a hundred copies of the same goldens.
//!
//! This module makes each of those things a golden too, so a disk is a chain
//! of them and costs its map:
//!
//! ```text
//! slot 0        1..            ..            ..              last
//! ┌──────────┬─────────────┬──────────────┬───────────────┬──────────┐
//! │ GPT head │ ESP         │ boot pallet  │ system pallet │ GPT tail │
//! │ (golden) │ (golden)    │ (pallet vol) │ (pallet vol)  │ (golden) │
//! └──────────┴─────────────┴──────────────┴───────────────┴──────────┘
//!   shared     shared        shared         shared          shared
//! ```
//!
//! - **A pallet is a sealed volume** ([`VolumeManager::compose_pallet`]).
//!   The header is written; every member that is already a golden is placed
//!   on a slot boundary and *shared in* by its extent map. The pallet verifies
//!   through the ordinary reader, exactly as one on a drive does.
//! - **The GPT is two goldens** — the protective MBR, primary header and
//!   entry array in the first slot; the backup array and header in the last.
//!   They are minted once per *layout* and named by a digest of it, so every
//!   disk with the same layout shares them. Partition GUIDs are derived from
//!   the layout too, which makes `root=PARTUUID=…` the same on every node.
//! - **A disk is `compose(head, partitions…, tail)`**
//!   ([`VolumeManager::compose_disk`]). Nothing is written unless the caller
//!   asks for a per-disk GUID, which costs the two GPT slots.
//!
//! Copy-on-write covers the rest, as it does for any composition: a node that
//! writes to its disk — the boot ladder decrementing `tries`, a filesystem
//! journal — gets its own slot for what it changed and keeps sharing
//! everything else.
//!
//! **The LBA size defaults to 4096.** A volume is presented at 4096-byte
//! blocks over NVMe/TCP and ublk, and firmware parses a GPT in the media's
//! own block size; a 512-LBA table on a 4Kn namespace is one the engine can
//! read and the node cannot boot (docs/pallets.md §2.4). A disk meant to be
//! copied onto a 512-byte drive says so.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Instant;

use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::drive::slab::SlabRole;
use crate::drive::BlockDevice;
use crate::image::type_guid;
use crate::pallet::format::{
    Attributes, MemberKind, MemberSpec, Pallet, PalletBuilder, PalletKind, PALLET_TYPE_GUID,
};
use crate::pallet::gpt::{Gpt, GptEntry};
use crate::pallet::{BytesContent, DeviceContent, PartitionView};
use crate::volume::compose::{self, Component};
use crate::volume::extent::VolumeId;
use crate::volume::thin::VolumeError;
use crate::volume::{CreateOptions, FsInfo, VolumeManager};

/// The LBA size a composed disk is laid out in unless told otherwise — what
/// the engine presents a volume at.
pub const DEFAULT_LBA: u32 = 4096;

fn align_up(v: u64, a: u64) -> u64 {
    v.div_ceil(a) * a
}

fn invalid(msg: impl Into<String>) -> VolumeError {
    VolumeError::InvalidSize(msg.into())
}

fn pallet_err(e: crate::pallet::PalletError) -> VolumeError {
    VolumeError::AllocatorError(format!("pallet: {e}"))
}

// ------------------------------------------------------------ pallet volume

/// Where one member's bytes come from.
pub enum MemberSource {
    /// A volume already in the slab — shared in by its map, never copied.
    /// `len` is what the manifest digests; it defaults to the volume's whole
    /// size, and may be less when the caller knows where the content ends
    /// (a kernel imported from a 15.3 MB file into a 16 MiB golden).
    Volume { id: VolumeId, len: Option<u64> },
    /// Inline bytes — a kernel command line, a small config. Written.
    Bytes(Vec<u8>),
}

/// One member of a composed pallet.
pub struct PalletMember {
    pub name: String,
    pub role: String,
    pub kind: MemberKind,
    pub source: MemberSource,
}

/// What to compose a pallet out of.
pub struct PalletVolumeSpec {
    /// The volume's name.
    pub name: String,
    /// The pallet's name — what the superblock and, later, the GPT entry
    /// carry. Defaults to the volume name.
    pub pallet: Option<String>,
    pub kind: PalletKind,
    /// Monotonic per pallet name. `None` takes one past the highest version
    /// any sealed pallet volume of this name carries, which is what makes
    /// "cut a new version" a call with no bookkeeping.
    pub version: Option<u64>,
    pub version_label: String,
    /// Block size the extent table counts in: the LBA size of the disk this
    /// pallet will sit in. Zero takes [`DEFAULT_LBA`].
    pub lba: u32,
    pub sealed: bool,
    pub read_only: bool,
    /// Virtual size. `None` fits the content, rounded up to a slot.
    pub size: Option<u64>,
    pub members: Vec<PalletMember>,
    /// SHA-256 values of exact member byte ranges recorded by the golden
    /// publisher. A value is used only for a still-sealed source of that size.
    pub recorded_digests: HashMap<VolumeId, (u64, [u8; 32])>,
    /// Which half of the node to place in. `None` follows the first shared
    /// golden, else the node's default.
    pub role: Option<SlabRole>,
}

impl PalletVolumeSpec {
    pub fn new(name: impl Into<String>, kind: PalletKind) -> Self {
        PalletVolumeSpec {
            name: name.into(),
            pallet: None,
            kind,
            version: None,
            version_label: String::new(),
            lba: 0,
            sealed: true,
            read_only: true,
            size: None,
            members: Vec::new(),
            recorded_digests: HashMap::new(),
            role: None,
        }
    }
}

/// Where one member landed, and what it cost.
#[derive(Debug, Clone, serde::Serialize)]
pub struct ComposedMember {
    pub name: String,
    pub role: String,
    /// Offset inside the pallet, in bytes.
    pub offset: u64,
    /// Bytes the manifest digests.
    pub len: u64,
    /// Bytes the member occupies, slot-rounded.
    pub span: u64,
    /// Shared in by its map, or written.
    pub shared: bool,
    pub digest: String,
}

/// What composing a pallet produced.
#[derive(Debug, Clone, serde::Serialize)]
pub struct PalletVolumeReport {
    pub id: Uuid,
    pub name: String,
    pub pallet: String,
    pub version: u64,
    pub kind: String,
    pub manifest_digest: String,
    pub lba: u32,
    pub virtual_size: u64,
    pub members: Vec<ComposedMember>,
    /// Bytes that are somebody else's slots.
    pub shared_bytes: u64,
    /// Bytes this pallet had to write: the header, and any inline member.
    pub written_bytes: u64,
    /// Wall time from planning through the durable seal.
    pub elapsed_ms: u64,
}

// ------------------------------------------------------------------- disk

/// One partition of a composed disk.
pub struct DiskPartition {
    /// The volume that *is* the partition — a composed pallet, an ESP golden,
    /// any sealed volume.
    pub volume: VolumeId,
    /// GPT partition name. Defaults to the volume's name.
    pub name: Option<String>,
    /// Type GUID. `None` follows what the volume is: a pallet, a FAT
    /// filesystem (ESP), or plain Linux data.
    pub type_guid: Option<[u8; 16]>,
    /// For a pallet: selection order. Defaults to 1.
    pub priority: Option<u8>,
    /// For a pallet: boot attempts. Defaults to the publisher's default.
    pub tries: Option<u8>,
    /// Raw attribute bits, for a partition that is neither. Defaults to 0,
    /// or to *required* for an ESP.
    pub attributes: Option<u64>,
}

impl DiskPartition {
    pub fn new(volume: VolumeId) -> Self {
        DiskPartition {
            volume,
            name: None,
            type_guid: None,
            priority: None,
            tries: None,
            attributes: None,
        }
    }
}

/// What to compose a disk out of.
pub struct DiskSpec {
    pub name: String,
    /// Total size. `None` is the end of the last partition plus the tail slot.
    pub size: Option<u64>,
    /// LBA size of the table. Zero takes [`DEFAULT_LBA`].
    pub lba: u32,
    /// Stamp this disk its own disk GUID. Costs the two GPT slots; without it
    /// every disk of this layout carries the layout's GUID and the disk is
    /// entirely shared.
    pub fresh_guid: bool,
    pub partitions: Vec<DiskPartition>,
    /// Where the GPT goldens and the disk are placed. `None` follows the
    /// first partition.
    pub role: Option<SlabRole>,
}

impl DiskSpec {
    pub fn new(name: impl Into<String>) -> Self {
        DiskSpec { name: name.into(), size: None, lba: 0, fresh_guid: false, partitions: Vec::new(), role: None }
    }
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct DiskPartitionReport {
    pub index: usize,
    pub name: String,
    pub type_guid: Uuid,
    pub start_bytes: u64,
    pub size_bytes: u64,
    pub volume: Uuid,
    /// The partition's own GUID — derived from the layout, so the same on
    /// every disk composed from it.
    pub partuuid: Uuid,
    pub attributes: u64,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct DiskReport {
    pub id: Uuid,
    pub name: String,
    pub lba: u32,
    pub size_bytes: u64,
    pub disk_guid: Uuid,
    /// The layout's digest — what names the GPT goldens.
    pub layout: String,
    pub head_golden: Uuid,
    pub tail_golden: Uuid,
    /// Whether this call had to mint the GPT goldens, or found them.
    pub gpt_minted: bool,
    pub partitions: Vec<DiskPartitionReport>,
    pub shared_bytes: u64,
    /// Bytes written for this disk alone: zero unless `fresh_guid`.
    pub written_bytes: u64,
}

/// Namespace for every identity derived from a layout.
const LAYOUT_NS: Uuid = Uuid::from_u128(0x5f0c_a4c2_7c1e_4d3a_9b6b_2e8f_1a7d_3c55);
static COMPOSE_DISK_GATE: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

struct Laid {
    volume: VolumeId,
    name: String,
    type_guid: [u8; 16],
    attributes: u64,
    start: u64,
    span: u64,
}

struct DiskPlan {
    spec: DiskSpec,
    laid: Vec<Laid>,
    slot: u64,
    lba: u32,
    total: u64,
    gpt: Gpt,
    disk_guid: Uuid,
    parts: Vec<DiskPartitionReport>,
    layout_hex: String,
    role: Option<SlabRole>,
    head_name: String,
    tail_name: String,
    head: Vec<u8>,
    tail: Vec<u8>,
}

struct DiskSourceHolds {
    holds: crate::volume::holds::ServeHolds,
    sources: Vec<VolumeId>,
}

impl Drop for DiskSourceHolds {
    fn drop(&mut self) {
        for id in &self.sources {
            self.holds.release(id.0, "disk composition");
        }
    }
}

impl VolumeManager {
    /// Compose a pallet as a sealed volume, sharing its members' slots.
    ///
    /// The header is written into the first slot; each member is placed on a
    /// slot boundary, and a member that is a volume is shared in by its map
    /// rather than copied. Its header and inline bytes are read back; each
    /// shared member is checked against the source extent map before sealing.
    pub async fn compose_pallet(
        &mut self,
        spec: PalletVolumeSpec,
    ) -> Result<PalletVolumeReport, VolumeError> {
        let started = Instant::now();
        let plan = self.plan_pallet(spec).await?;
        let built = plan.build().await?;
        let id = self.create_pallet_volume(&plan, &built).await?;
        let handle = self.get_volume_handle(&id).ok_or(VolumeError::VolumeNotFound(id))?;
        let result = plan.fill(&built, id, handle, &self.gem, &self.registry).await;
        let mut report = self.finish_pallet(&plan, id, result).await?;
        report.elapsed_ms = started.elapsed().as_millis() as u64;
        Ok(report)
    }

    /// [`compose_pallet`](Self::compose_pallet) holding the manager only for
    /// its bookkeeping (#418). A source without a recorded raw digest may
    /// still need one off-lock read; the API runs that case as a polled job.
    pub async fn compose_pallet_unlocked(
        vm: &crate::lockwatch::TrackedMutex<VolumeManager>,
        spec: PalletVolumeSpec,
    ) -> Result<PalletVolumeReport, VolumeError> {
        let started = Instant::now();
        let (plan, gem, registry) = {
            let m = vm.lock().await;
            (m.plan_pallet(spec).await?, m.gem.clone(), m.registry.clone())
        };
        let built = plan.build().await?;
        let (id, handle) = {
            let mut m = vm.lock().await;
            let id = m.create_pallet_volume(&plan, &built).await?;
            (id, m.get_volume_handle(&id).ok_or(VolumeError::VolumeNotFound(id))?)
        };
        let result = plan.fill(&built, id, handle, &gem, &registry).await;
        match result {
            Ok(report) => {
                let fs = FsInfo {
                    kind: "pallet".into(), journal: false,
                    features: Some(format!("lba={}", plan.lba)),
                    sixty_four_bit: false, metadata_csum: false, csum_seed: false,
                    label: plan.pallet_name.clone(), uuid: None,
                };
                Self::seal_volume_detached(vm, id, Some(fs)).await?;
                Ok(PalletVolumeReport { elapsed_ms: started.elapsed().as_millis() as u64, ..report })
            }
            Err(e) => vm.lock().await.finish_pallet(&plan, id, Err(e)).await,
        }
    }

    /// What a compose reads and writes, resolved before anything exists, so a
    /// bad member is refused first.
    async fn plan_pallet(&self, spec: PalletVolumeSpec) -> Result<PalletPlan, VolumeError> {
        if spec.members.is_empty() {
            return Err(invalid("a composed pallet needs at least one member"));
        }
        let slot = self.slot_size;
        let lba = if spec.lba == 0 { DEFAULT_LBA } else { spec.lba };
        if !lba.is_power_of_two() || lba < 512 || lba as u64 > slot {
            return Err(invalid(format!("lba {lba}: must be a power of two from 512 up to the {slot}-byte slot")));
        }
        let pallet_name = spec.pallet.clone().unwrap_or_else(|| spec.name.clone());
        let version = match spec.version {
            Some(v) => v,
            None => self.highest_pallet_version(&pallet_name).await + 1,
        };
        let mut role = spec.role;
        let mut specs: Vec<(MemberSpec, bool, u64)> = Vec::with_capacity(spec.members.len());
        let mut digest_sources = HashMap::new();
        for m in &spec.members {
            match &m.source {
                MemberSource::Volume { id, len } => {
                    self.refuse_unknown_scheme(id)?;
                    self.refuse_secret(id, "pallet member")?;
                    let dev = self.get_volume(id).ok_or(VolumeError::VolumeNotFound(*id))?;
                    let cap = dev.capacity_bytes();
                    let len = len.unwrap_or(cap);
                    if len == 0 || len > cap {
                        return Err(invalid(format!(
                            "member '{}': len {len} is not within the volume's {cap} bytes",
                            m.name
                        )));
                    }
                    if role.is_none() {
                        role = self.volume_role(id);
                    }
                    let span = align_up(cap, slot);
                    let content = Arc::new(DeviceContent::new(dev, len));
                    let mut member = MemberSpec::new(&m.name, &m.role, m.kind, content).with_reserve(cap);
                    if self.is_sealed(id) {
                        if let Some((bytes, digest)) = spec.recorded_digests.get(id) {
                            if *bytes == len {
                                member = member.with_recorded_digest(*digest);
                                let handle = self.get_volume_handle(id).ok_or(VolumeError::VolumeNotFound(*id))?;
                                digest_sources.insert(*id, (handle.clone(), handle.seal_epoch()));
                            }
                        }
                    }
                    specs.push((
                        member,
                        true,
                        span,
                    ));
                }
                MemberSource::Bytes(b) => {
                    let span = align_up(b.len() as u64, slot);
                    let content = Arc::new(BytesContent(b.clone()));
                    specs.push((MemberSpec::new(&m.name, &m.role, m.kind, content), false, span));
                }
            }
        }
        Ok(PalletPlan { spec, slot, lba, pallet_name, version, role, specs, digest_sources })
    }

    async fn create_pallet_volume(&mut self, plan: &PalletPlan, built: &crate::pallet::format::BuiltPallet) -> Result<VolumeId, VolumeError> {
        let virtual_size = align_up(plan.spec.size.unwrap_or(0).max(built.total_bytes), plan.slot);
        self.create_volume_with(&plan.spec.name, virtual_size, CreateOptions::default().in_role_opt(plan.role)).await
    }

    /// Sealed when it verified; taken back when it did not.
    async fn finish_pallet(
        &mut self,
        plan: &PalletPlan,
        id: VolumeId,
        result: Result<PalletVolumeReport, VolumeError>,
    ) -> Result<PalletVolumeReport, VolumeError> {
        match result {
            Ok(report) => {
                let fs = FsInfo {
                    kind: "pallet".into(),
                    journal: false,
                    features: Some(format!("lba={}", plan.lba)),
                    sixty_four_bit: false,
                    metadata_csum: false,
                    csum_seed: false,
                    label: plan.pallet_name.clone(),
                    uuid: None,
                };
                self.seal_volume(id, Some(fs)).await?;
                Ok(report)
            }
            Err(e) => {
                // Half a pallet is worse than none: it parses as nothing and
                // holds references.
                if let Err(d) = self.delete_volume(id).await {
                    tracing::warn!(volume = %id, "composed pallet failed ({e}) and its volume could not be removed: {d}");
                }
                Err(e)
            }
        }
    }

    /// Compose a bootable disk out of volumes: a GPT whose partitions are the
    /// volumes named, each shared in by its map.
    ///
    /// The partition table itself is two goldens minted once per layout and
    /// reused, so a disk costs nothing but its map unless `fresh_guid` asks
    /// for a per-disk identity. The result is sealed as nothing — it is a
    /// node's disk, and the node writes to it.
    async fn plan_disk(&self, spec: DiskSpec) -> Result<DiskPlan, VolumeError> {
        if spec.partitions.is_empty() {
            return Err(invalid("a composed disk needs at least one partition"));
        }
        let slot = self.slot_size;
        let lba = if spec.lba == 0 { DEFAULT_LBA } else { spec.lba };
        if !lba.is_power_of_two() || lba < 512 || lba as u64 > slot {
            return Err(invalid(format!("lba {lba}: must be a power of two from 512 up to the {slot}-byte slot")));
        }

        // Lay the partitions out: each on a slot boundary, in order, after the
        // head slot. A partition's span is its volume's whole size — that is
        // what its map brings.
        let mut role = spec.role;
        let mut laid: Vec<Laid> = Vec::with_capacity(spec.partitions.len());
        let mut cursor = slot;
        for p in &spec.partitions {
            // Four bits each in the GPT attributes: refused, never masked (#102).
            if let Err(e) = crate::pallet::manager::check_attributes(p.priority, p.tries.unwrap_or(0)) {
                return Err(invalid(format!("partition {}: {e}", p.volume)));
            }
        }
        for p in &spec.partitions {
            self.refuse_secret(&p.volume, "composed disk")?;
            let handle = self.get_volume_handle(&p.volume).ok_or(VolumeError::VolumeNotFound(p.volume))?;
            if role.is_none() {
                role = self.volume_role(&p.volume);
            }
            let fs_kind = self.fs_info(&p.volume).map(|f| f.kind.clone()).unwrap_or_default();
            let type_guid = p.type_guid.unwrap_or(match fs_kind.as_str() {
                "pallet" => PALLET_TYPE_GUID,
                "vfat" | "fat" | "fat16" | "fat32" => type_guid::ESP,
                "slab" => type_guid::SLAB,
                "data-slab" => type_guid::SLAB_DATA,
                _ => type_guid::LINUX,
            });
            let attributes = match p.attributes {
                Some(a) => a,
                None if type_guid == PALLET_TYPE_GUID => Attributes {
                    priority: p.priority.unwrap_or(1),
                    tries_left: p.tries.unwrap_or(crate::pallet::manager::DEFAULT_TRIES),
                    successful: false,
                    sealed: true,
                    read_only: true,
                    required: true,
                }
                .to_u64(),
                None if type_guid == type_guid::ESP => 1,
                None => 0,
            };
            let name = match &p.name {
                Some(n) => n.clone(),
                None => handle.name().await,
            };
            let span = align_up(handle.capacity_bytes(), slot);
            laid.push(Laid { volume: p.volume, name, type_guid, attributes, start: cursor, span });
            cursor += span;
        }
        let end = cursor + slot;
        let total = match spec.size {
            Some(s) if s < end => {
                return Err(invalid(format!(
                    "size {s} is smaller than the partitions and the GPT, which need {end}"
                )))
            }
            Some(s) => align_up(s, slot),
            None => end,
        };

        // The table. Head in slot 0, tail in the last slot; both have to fit.
        let mut gpt = Gpt::create_for(lba, total);
        if gpt.head_bytes() > slot || gpt.tail_bytes() > slot {
            return Err(invalid(format!(
                "a {slot}-byte slot cannot hold a GPT at {lba}-byte LBAs ({} + {} bytes)",
                gpt.head_bytes(),
                gpt.tail_bytes()
            )));
        }
        let lba64 = lba as u64;
        gpt.first_usable_lba = slot / lba64;
        gpt.last_usable_lba = (total - slot) / lba64 - 1;

        // Identity is a function of the layout, so two disks of one layout
        // are one pair of GPT goldens — and one set of PARTUUIDs, which is
        // what lets a kernel command line be the same on every node.
        let mut h = Sha256::new();
        h.update(lba.to_le_bytes());
        h.update(total.to_le_bytes());
        for l in &laid {
            h.update(l.type_guid);
            h.update(l.start.to_le_bytes());
            h.update(l.span.to_le_bytes());
            h.update(l.attributes.to_le_bytes());
            h.update(l.name.as_bytes());
            h.update([0u8]);
        }
        let layout: [u8; 32] = h.finalize().into();
        let layout_hex = hex::encode(&layout[..8]);
        let disk_guid = Uuid::new_v5(&LAYOUT_NS, &[b"disk:", &layout[..]].concat());
        gpt.disk_guid = disk_guid.to_bytes_le();

        let mut parts = Vec::with_capacity(laid.len());
        for (i, l) in laid.iter().enumerate() {
            let partuuid = Uuid::new_v5(&LAYOUT_NS, &[format!("part:{i}:").as_bytes(), &layout[..]].concat());
            let index = gpt
                .insert(GptEntry {
                    type_guid: l.type_guid,
                    unique_guid: partuuid.to_bytes_le(),
                    first_lba: l.start / lba64,
                    last_lba: (l.start + l.span) / lba64 - 1,
                    attributes: l.attributes,
                    name: l.name.clone(),
                })
                .map_err(pallet_err)?;
            parts.push(DiskPartitionReport {
                index,
                name: l.name.clone(),
                type_guid: Uuid::from_bytes_le(l.type_guid),
                start_bytes: l.start,
                size_bytes: l.span,
                volume: l.volume.0,
                partuuid,
                attributes: l.attributes,
            });
        }

        let head_name = format!("gpt-{layout_hex}.head.golden");
        let tail_name = format!("gpt-{layout_hex}.tail.golden");
        let (head, tail) = gpt.render();
        Ok(DiskPlan { spec, laid, slot, lba, total, gpt, disk_guid, parts, layout_hex, role, head_name, tail_name, head, tail })
    }

    /// API composition: keep GPT writes, seal flushes, and readback outside
    /// the shared volume-manager mutex.
    pub async fn compose_disk_unlocked(
        vm: &crate::lockwatch::TrackedMutex<VolumeManager>,
        spec: DiskSpec,
    ) -> Result<DiskReport, VolumeError> {
        // The golden names identify a layout. Only one caller may mint a
        // missing pair; this gate never holds the volume-manager mutex.
        let _compose = COMPOSE_DISK_GATE.lock().await;
        let (plan, _source_holds) = {
            let manager = vm.lock().await;
            let plan = manager.plan_disk(spec).await?;
            let holds = manager.holds();
            let sources: Vec<VolumeId> = plan.laid.iter().map(|l| l.volume).collect();
            for id in &sources {
                holds.hold(id.0, "disk composition");
            }
            (plan, DiskSourceHolds { holds, sources })
        };
        let DiskPlan { spec, laid, slot, lba, total, gpt, disk_guid, parts, layout_hex, role, head_name, tail_name, head, tail } = plan;
        let mut minted = false;
        let existing_head = {
            let m = vm.lock().await;
            m.find_volume(&head_name).await.map(|id| (id, m.is_sealed(&id)))
        };
        let head_id = match existing_head {
            Some((id, true)) => id,
            Some((id, false)) => return Err(invalid(format!("{head_name} exists ({id}) and is not sealed"))),
            None => {
                minted = true;
                Self::mint_golden_unlocked(vm, &head_name, slot, &head, 0, role, FsInfo {
                    kind: "gpt".into(), journal: false, features: Some(format!("lba={lba}")),
                    sixty_four_bit: false, metadata_csum: false, csum_seed: false,
                    label: String::new(), uuid: Some(disk_guid),
                }).await?
            }
        };
        let existing_tail = {
            let m = vm.lock().await;
            m.find_volume(&tail_name).await.map(|id| (id, m.is_sealed(&id)))
        };
        let tail_id = match existing_tail {
            Some((id, true)) => id,
            Some((id, false)) => return Err(invalid(format!("{tail_name} exists ({id}) and is not sealed"))),
            None => {
                minted = true;
                Self::mint_golden_unlocked(vm, &tail_name, slot, &tail, slot - gpt.tail_bytes(), role, FsInfo {
                    kind: "gpt-backup".into(), journal: false, features: Some(format!("lba={lba}")),
                    sixty_four_bit: false, metadata_csum: false, csum_seed: false,
                    label: String::new(), uuid: Some(disk_guid),
                }).await?
            }
        };
        let mut placements = Vec::with_capacity(laid.len() + 2);
        placements.push((head_id, 0));
        placements.extend(laid.iter().map(|l| (l.volume, l.start)));
        placements.push((tail_id, total - slot));
        let id = VolumeManager::compose_volume_unlocked(vm, &spec.name, Some(total), &placements).await?;
        let dev = {
            let m = vm.lock().await;
            if crate::volume::Lba::valid(lba) {
                let handle = m.get_volume_handle(&id).ok_or(VolumeError::VolumeNotFound(id))?;
                if !handle.set_lba(lba) {
                    return Err(invalid(format!("cannot present disk at {lba}-byte LBAs")));
                }
            }
            m.get_volume(&id).ok_or(VolumeError::VolumeNotFound(id))?
        };
        if let Err(e) = VolumeManager::persist_detached_checked(vm).await {
            Self::cleanup_failed_disk(vm, id).await;
            return Err(VolumeError::AllocatorError(format!("composed disk record was not written: {e}")));
        }
        let shared_bytes = laid.iter().map(|l| l.span).sum::<u64>() + 2 * slot;
        let lba64 = lba as u64;
        let result: Result<(Uuid, u64), VolumeError> = async {
            let mut guid = disk_guid;
            let mut written = 0;
            if spec.fresh_guid {
                guid = Uuid::new_v4();
                crate::fs::disk::stamp_gpt(&dev, lba64, guid).await.map_err(VolumeError::Drive)?;
                written = 2 * slot;
            }
            let back = Gpt::read(&dev).await.map_err(pallet_err)?;
            if back.block_size != lba || back.partitions().count() != laid.len() {
                return Err(VolumeError::AllocatorError(format!(
                    "composed disk reads back as {} partitions at {}-byte LBAs; expected {} at {lba}",
                    back.partitions().count(), back.block_size, laid.len()
                )));
            }
            for (i, l) in laid.iter().enumerate() {
                if l.type_guid == PALLET_TYPE_GUID {
                    let view = back.view(&dev, parts[i].index).map_err(pallet_err)?;
                    let p = Pallet::read(&view).await.map_err(|e| {
                        VolumeError::AllocatorError(format!("partition '{}' does not read as a pallet: {e}", l.name))
                    })?;
                    p.verify_manifest().map_err(pallet_err)?;
                }
            }
            Ok((guid, written))
        }.await;
        match result {
            Ok((guid, written)) => {
                {
                    let mut m = vm.lock().await;
                    m.set_fs_info_deferred(id, Some(FsInfo {
                        kind: "gpt".into(), journal: false, features: Some(format!("lba={lba}")),
                        sixty_four_bit: false, metadata_csum: false, csum_seed: false,
                        label: String::new(), uuid: Some(guid),
                    }))?;
                }
                if let Err(e) = VolumeManager::persist_detached_checked(vm).await {
                    Self::cleanup_failed_disk(vm, id).await;
                    return Err(VolumeError::AllocatorError(format!("composed disk filesystem record was not written: {e}")));
                }
                Ok(DiskReport {
                    id: id.0, name: spec.name, lba, size_bytes: total, disk_guid: guid,
                    layout: layout_hex, head_golden: head_id.0, tail_golden: tail_id.0,
                    gpt_minted: minted, partitions: parts, shared_bytes, written_bytes: written,
                })
            }
            Err(e) => {
                Self::cleanup_failed_disk(vm, id).await;
                Err(e)
            }
        }
    }

    async fn cleanup_failed_disk(vm: &crate::lockwatch::TrackedMutex<VolumeManager>, id: VolumeId) {
        if let Err(e) = VolumeManager::delete_composed_disk_detached(vm, id).await {
            tracing::warn!(volume = %id, "failed composed disk could not be removed: {e}");
        }
    }

    async fn mint_golden_unlocked(
        vm: &crate::lockwatch::TrackedMutex<VolumeManager>,
        name: &str,
        size: u64,
        bytes: &[u8],
        at: u64,
        role: Option<SlabRole>,
        fs: FsInfo,
    ) -> Result<VolumeId, VolumeError> {
        let (id, handle) = {
            let mut m = vm.lock().await;
            let id = m.create_volume_with_deferred(name, size, CreateOptions::default().in_role_opt(role)).await?;
            let handle = m.get_volume_handle(&id).ok_or(VolumeError::VolumeNotFound(id))?;
            (id, handle)
        };
        if let Err(e) = VolumeManager::persist_detached_checked(vm).await {
            Self::cleanup_failed_disk(vm, id).await;
            return Err(VolumeError::AllocatorError(format!("GPT golden record was not written: {e}")));
        }
        if let Err(e) = crate::drive::write_exact(handle.as_ref(), at, bytes).await {
            Self::cleanup_failed_disk(vm, id).await;
            return Err(VolumeError::Drive(e));
        }
        VolumeManager::seal_volume_detached(vm, id, Some(fs)).await?;
        Ok(id)
    }

    pub async fn compose_disk(&mut self, spec: DiskSpec) -> Result<DiskReport, VolumeError> {
        let DiskPlan { spec, laid, slot, lba, total, gpt, disk_guid, parts, layout_hex, role, head_name, tail_name, head, tail } = self.plan_disk(spec).await?;
        let mut minted = false;
        let head_id = match self.find_volume(&head_name).await {
            Some(id) if self.is_sealed(&id) => id,
            Some(id) => return Err(invalid(format!("{head_name} exists ({id}) and is not sealed"))),
            None => {
                minted = true;
                self.mint_golden(&head_name, slot, &head, 0, role, FsInfo {
                    kind: "gpt".into(),
                    journal: false,
                    features: Some(format!("lba={lba}")),
                    sixty_four_bit: false,
                    metadata_csum: false,
                    csum_seed: false,
                    label: String::new(),
                    uuid: Some(disk_guid),
                })
                .await?
            }
        };
        let tail_id = match self.find_volume(&tail_name).await {
            Some(id) if self.is_sealed(&id) => id,
            Some(id) => return Err(invalid(format!("{tail_name} exists ({id}) and is not sealed"))),
            None => {
                minted = true;
                // The backup half sits at the end of its slot, so that the
                // slot's last LBA is the disk's last LBA.
                let at = slot - gpt.tail_bytes();
                self.mint_golden(&tail_name, slot, &tail, at, role, FsInfo {
                    kind: "gpt-backup".into(),
                    journal: false,
                    features: Some(format!("lba={lba}")),
                    sixty_four_bit: false,
                    metadata_csum: false,
                    csum_seed: false,
                    label: String::new(),
                    uuid: Some(disk_guid),
                })
                .await?
            }
        };

        // The chain.
        let mut placements: Vec<(VolumeId, u64)> = Vec::with_capacity(laid.len() + 2);
        placements.push((head_id, 0));
        for l in &laid {
            placements.push((l.volume, l.start));
        }
        placements.push((tail_id, total - slot));
        let id = self.compose_volume(&spec.name, Some(total), &placements).await?;
        // Presented at the LBA its table was written in (#228): firmware
        // parses a GPT, and a FAT's sectors, in the medium's own block size,
        // so a 512-byte disk served at 4096 is a disk with no partitions to
        // it. The composition inherited its head golden's size; this is the
        // size that matters. Sizes a volume cannot be presented at (1024,
        // 2048) keep the default, as every disk did before.
        if crate::volume::Lba::valid(lba) {
            self.set_lba(id, lba).await?;
        }
        let shared_bytes: u64 = laid.iter().map(|l| l.span).sum::<u64>() + 2 * slot;

        let result: Result<(Uuid, u64), VolumeError> = async {
            let dev = self.get_volume(&id).ok_or(VolumeError::VolumeNotFound(id))?;
            let mut written = 0u64;
            let mut guid = disk_guid;
            if spec.fresh_guid {
                guid = Uuid::new_v4();
                crate::fs::disk::stamp_gpt(&dev, lba as u64, guid).await.map_err(VolumeError::Drive)?;
                written = 2 * slot;
            }
            // Read the table back through the map, and each pallet's manifest
            // through its entry: the proof that the chain lines up.
            let back = Gpt::read(&dev).await.map_err(pallet_err)?;
            if back.block_size != lba || back.partitions().count() != laid.len() {
                return Err(VolumeError::AllocatorError(format!(
                    "composed disk reads back as {} partitions at {}-byte LBAs; expected {} at {lba}",
                    back.partitions().count(),
                    back.block_size,
                    laid.len()
                )));
            }
            for (i, l) in laid.iter().enumerate() {
                if l.type_guid == PALLET_TYPE_GUID {
                    let view = back.view(&dev, parts[i].index).map_err(pallet_err)?;
                    let p = Pallet::read(&view).await.map_err(|e| {
                        VolumeError::AllocatorError(format!("partition '{}' does not read as a pallet: {e}", l.name))
                    })?;
                    p.verify_manifest().map_err(pallet_err)?;
                }
            }
            Ok((guid, written))
        }
        .await;

        match result {
            Ok((guid, written)) => {
                self.set_fs_info(id, Some(FsInfo {
                    kind: "gpt".into(),
                    journal: false,
                    features: Some(format!("lba={lba}")),
                    sixty_four_bit: false,
                    metadata_csum: false,
                    csum_seed: false,
                    label: String::new(),
                    uuid: Some(guid),
                }))
                .await?;
                Ok(DiskReport {
                    id: id.0,
                    name: spec.name,
                    lba,
                    size_bytes: total,
                    disk_guid: guid,
                    layout: layout_hex,
                    head_golden: head_id.0,
                    tail_golden: tail_id.0,
                    gpt_minted: minted,
                    partitions: parts,
                    shared_bytes,
                    written_bytes: written,
                })
            }
            Err(e) => {
                if let Err(d) = self.delete_volume(id).await {
                    tracing::warn!(volume = %id, "composed disk failed ({e}) and could not be removed: {d}");
                }
                Err(e)
            }
        }
    }

    /// The highest `pallet_version` among sealed pallet volumes named `name`,
    /// or 0. Read off each one's superblock: the record says what a volume
    /// is, the pallet says which version.
    pub async fn highest_pallet_version(&self, name: &str) -> u64 {
        let mut best = 0u64;
        for (id, fs) in self.fs_info.iter() {
            if fs.kind != "pallet" || fs.label != name || !self.is_sealed(id) {
                continue;
            }
            if let Some(dev) = self.get_volume(id) {
                if let Ok(p) = Pallet::read(&PartitionView::whole(dev)).await {
                    best = best.max(p.version());
                }
            }
        }
        best
    }

    /// A one-off golden: `size` bytes, `bytes` written at `at`, sealed.
    async fn mint_golden(
        &mut self,
        name: &str,
        size: u64,
        bytes: &[u8],
        at: u64,
        role: Option<SlabRole>,
        fs: FsInfo,
    ) -> Result<VolumeId, VolumeError> {
        let id = self
            .create_volume_with(name, size, CreateOptions::default().in_role_opt(role))
            .await?;
        let handle = self.get_volume_handle(&id).ok_or(VolumeError::VolumeNotFound(id))?;
        if let Err(e) = crate::drive::write_exact(handle.as_ref(), at, bytes).await {
            let _ = self.delete_volume(id).await;
            return Err(VolumeError::Drive(e));
        }
        self.seal_volume(id, Some(fs)).await?;
        Ok(id)
    }
}

// ------------------------------------------------------------------- slab

/// One golden of a composed slab, and the clones taken of it.
///
/// The golden's content is a volume this engine already holds — a sealed
/// blob, a golden from another image — and it is shared into the slab by its
/// map. Nothing is read to put it there.
pub struct SlabGolden {
    /// Base name: the golden is `<name>.golden` and the first clone `<name>`
    /// unless told otherwise, which is what the kernel command line resolves.
    pub name: String,
    /// The volume whose extents become the golden's slots.
    pub source: VolumeId,
    pub golden_name: Option<String>,
    pub clone: Option<String>,
    /// Further clones, each its own CoW snapshot of the same golden.
    pub clones: Vec<String>,
    /// A blank to be cloned from rather than run (#100).
    pub template: bool,
    /// Its clones are secret (#74); the golden stays an ordinary blank.
    pub secret: bool,
    /// Volume size inside the slab. Defaults to the source, rounded to a slot.
    pub size: Option<u64>,
    /// The golden's grow policy in the slab (#692, #690's `spec.grow`); its
    /// clones, and each node's copy, inherit it. `None` carries the source
    /// volume's own policy, when it has one.
    pub grow: Option<crate::volume::metadata::GrowPolicy>,
    /// Who its clones belong to (#670): set on each clone, never the golden.
    pub owner: Option<crate::volume::metadata::Owner>,
}

/// What to compose a slab out of.
pub struct SlabVolumeSpec {
    pub name: String,
    /// The slab's whole size — what the partition will be.
    pub size: u64,
    /// System or data: written into the header, and what the node reads to
    /// tell the half an install replaces from the half it keeps (#88).
    pub role: SlabRole,
    pub tier: crate::placement::topology::StorageTier,
    /// Bytes reserved for the slab's own `volumes.dat`. Sized from the slab
    /// when absent.
    pub meta_bytes: Option<u64>,
    pub goldens: Vec<SlabGolden>,
    /// Where on *this* engine the composed volume is placed. `None` follows
    /// the first golden.
    pub placement: Option<SlabRole>,
}

/// One volume inside a composed slab.
#[derive(Debug, Clone, serde::Serialize)]
pub struct ComposedSlabVolume {
    pub id: Uuid,
    pub name: String,
    pub size_bytes: u64,
    /// First slot of the slab this volume occupies, and how many: one per
    /// extent its source maps (#362), so a blank's are its metadata, not its
    /// declared size. Contiguous from `first_slot`.
    pub first_slot: u64,
    pub slots: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub clone_of: Option<Uuid>,
    pub template: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fs_uuid: Option<Uuid>,
    /// Its grow policy in the slab's record (#692).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub grow: Option<crate::volume::metadata::GrowPolicy>,
    /// Its owner in the slab's record (#670): a clone's, when asked.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub owner: Option<crate::volume::metadata::Owner>,
}

/// What composing a slab produced.
#[derive(Debug, Clone, serde::Serialize)]
pub struct SlabVolumeReport {
    pub id: Uuid,
    pub name: String,
    pub role: String,
    /// The slab's own identity, as its header carries it.
    pub slab_uuid: Uuid,
    pub slot_size: u64,
    pub total_slots: u64,
    /// Where the slots begin inside the volume — every golden's first slot
    /// sits on an engine slot boundary from here.
    pub data_offset: u64,
    pub volumes: Vec<ComposedSlabVolume>,
    /// Bytes that are the goldens' own slots, shared in.
    pub shared_bytes: u64,
    /// Bytes this slab had to write: its header, slot table and volume
    /// record, plus one slot per clone that was stamped an identity.
    pub written_bytes: u64,
}

impl VolumeManager {
    /// Compose a slab as a volume: the goldens' slots are shared in by the
    /// map, and only the slab's own record is written.
    ///
    /// A slab formatted inside a volume is a slab; the node opens it and
    /// finds volumes exactly as it would in one `image build` laid down. The
    /// difference is what it cost. `image build` copies every golden into
    /// the slab — the same bytes the pallets already carry, written again.
    /// Here the nested slab's slot size is the engine's, so a nested slot
    /// *is* an engine slot, and a golden's slots inside the slab are mapped
    /// onto the volume that holds its content. What gets written is the
    /// superblock, the slot table, `volumes.dat`, and one slot for every
    /// clone stamped with its own filesystem identity (#76) — the CoW that
    /// stamp forces.
    ///
    /// Slots are taken in order from a fresh slab, so each golden's run is
    /// contiguous and the outer map can be laid over it in one component.
    /// That is checked, not assumed: a run that came back with a gap would
    /// share the wrong slot, and the fault would surface as a golden that
    /// reads as a different golden a slot in.
    pub async fn compose_slab(&mut self, spec: SlabVolumeSpec) -> Result<SlabVolumeReport, VolumeError> {
        let plan = self.plan_slab(spec).await?;
        let id = self.create_volume_with(&plan.spec.name, plan.size, CreateOptions::default().in_role_opt(plan.placement)).await?;
        let handle = self.get_volume_handle(&id).ok_or(VolumeError::VolumeNotFound(id))?;
        let result = plan.fill(id, handle, &self.gem, &self.registry).await;
        self.finish_slab(plan, id, result).await
    }

    /// [`compose_slab`](Self::compose_slab) holding the manager only for its
    /// bookkeeping (#418): laying a slab inside the volume, probing and
    /// stamping its clones and flushing it is I/O, and with the manager held
    /// through it nothing else on the node answered. Planned under the lock,
    /// created under it, filled and sealed with none.
    pub async fn compose_slab_unlocked(
        vm: &crate::lockwatch::TrackedMutex<VolumeManager>,
        spec: SlabVolumeSpec,
    ) -> Result<SlabVolumeReport, VolumeError> {
        let (plan, gem, registry) = {
            let m = vm.lock().await;
            (m.plan_slab(spec).await?, m.gem.clone(), m.registry.clone())
        };
        let (id, handle) = {
            let mut m = vm.lock().await;
            let id = m.create_volume_with(&plan.spec.name, plan.size, CreateOptions::default().in_role_opt(plan.placement)).await?;
            (id, m.get_volume_handle(&id).ok_or(VolumeError::VolumeNotFound(id))?)
        };
        let result = plan.fill(id, handle, &gem, &registry).await;
        match result {
            Ok(report) => {
                let fs = FsInfo {
                    kind: match plan.spec.role {
                        SlabRole::System => "slab".into(),
                        SlabRole::Data => "data-slab".into(),
                    },
                    journal: false,
                    features: Some(format!("slot={}", plan.slot)),
                    sixty_four_bit: false, metadata_csum: false, csum_seed: false,
                    label: plan.spec.name,
                    uuid: Some(report.slab_uuid),
                };
                Self::seal_volume_detached(vm, id, Some(fs)).await?;
                Ok(report)
            }
            Err(e) => vm.lock().await.finish_slab(plan, id, Err(e)).await,
        }
    }

    async fn plan_slab(&self, spec: SlabVolumeSpec) -> Result<SlabPlan, VolumeError> {
        if spec.goldens.is_empty() {
            return Err(invalid("a composed slab needs at least one golden"));
        }
        let slot = self.slot_size;
        let size = align_up(spec.size, slot);

        // Every source resolved and every name checked before anything
        // exists. A name a boot resolves has to be unique inside the slab.
        let mut taken = std::collections::HashSet::new();
        let mut placement = spec.placement;
        let mut planned = Vec::with_capacity(spec.goldens.len());
        for g in &spec.goldens {
            self.refuse_unknown_scheme(&g.source)?;
            self.refuse_secret(&g.source, "composed slab")?;
            let handle = self.get_volume_handle(&g.source).ok_or(VolumeError::VolumeNotFound(g.source))?;
            if !self.is_sealed(&g.source) {
                return Err(invalid(format!(
                    "golden '{}': volume {} is not sealed; a golden that can change under a map is not a golden",
                    g.name, g.source
                )));
            }
            if placement.is_none() {
                placement = self.volume_role(&g.source);
            }
            let cap = handle.capacity_bytes();
            let gsize = align_up(g.size.unwrap_or(cap), slot);
            if gsize < cap {
                return Err(invalid(format!(
                    "golden '{}' is {cap} bytes and its size is {gsize}",
                    g.name
                )));
            }
            let golden_name = g.golden_name.clone().unwrap_or_else(|| format!("{}.golden", g.name));
            let mut clone_names = vec![g.clone.clone().unwrap_or_else(|| g.name.clone())];
            clone_names.extend(g.clones.iter().cloned());
            for n in std::iter::once(&golden_name).chain(clone_names.iter()) {
                if !taken.insert(n.clone()) {
                    return Err(invalid(format!(
                        "two volumes in the slab would both be called '{n}'; a boot resolves a volume by name, so the names have to be distinct"
                    )));
                }
            }
            planned.push(Planned {
                golden_name,
                clone_names,
                source: g.source,
                source_bytes: cap,
                size: gsize,
                template: g.template,
                secret: g.secret,
                digest: self.seal_digest(&g.source),
                grow: g.grow.or_else(|| self.grow_policy(&g.source)),
                owner: g.owner.clone(),
            });
        }

        Ok(SlabPlan { spec, slot, size, placement, planned })
    }

    async fn finish_slab(
        &mut self,
        plan: SlabPlan,
        id: VolumeId,
        result: Result<SlabVolumeReport, VolumeError>,
    ) -> Result<SlabVolumeReport, VolumeError> {
        let (spec, slot) = (plan.spec, plan.slot);
        match result {
            Ok(report) => {
                let fs = FsInfo {
                    kind: match spec.role {
                        SlabRole::System => "slab".into(),
                        SlabRole::Data => "data-slab".into(),
                    },
                    journal: false,
                    features: Some(format!("slot={slot}")),
                    sixty_four_bit: false,
                    metadata_csum: false,
                    csum_seed: false,
                    label: spec.name,
                    uuid: Some(report.slab_uuid),
                };
                self.seal_volume(id, Some(fs)).await?;
                Ok(report)
            }
            Err(e) => {
                // Half a slab holds references to every golden it got to and
                // describes none of them.
                if let Err(d) = self.delete_volume(id).await {
                    tracing::warn!(volume = %id, "composed slab failed ({e}) and its volume could not be removed: {d}");
                }
                Err(e)
            }
        }
    }
}

/// A pallet compose, planned (#418): what each step needs, so the steps that
/// read and write run with no manager lock.
pub struct PalletPlan {
    spec: PalletVolumeSpec,
    slot: u64,
    lba: u32,
    pallet_name: String,
    version: u64,
    role: Option<SlabRole>,
    specs: Vec<(MemberSpec, bool, u64)>,
    digest_sources: HashMap<VolumeId, (Arc<crate::volume::thin::ThinVolumeHandle>, u64)>,
}

impl PalletPlan {
    /// The header, every member digested — reading each golden once.
    async fn build(&self) -> Result<crate::pallet::format::BuiltPallet, VolumeError> {
        let attrs = Attributes {
            priority: 1,
            tries_left: crate::pallet::manager::DEFAULT_TRIES,
            successful: false,
            sealed: self.spec.sealed,
            read_only: self.spec.read_only,
            required: true,
        };
        let mut builder = PalletBuilder::new(self.pallet_name.clone(), self.version)
            .kind(self.spec.kind)
            .version_label(self.spec.version_label.clone())
            .attributes(attrs)
            .block_size(self.lba)
            .content_align(self.slot);
        for (m, _, _) in &self.specs {
            builder = builder.member(MemberSpec {
                name: m.name.clone(),
                role: m.role.clone(),
                kind: m.kind,
                flags: m.flags,
                content: m.content.clone(),
                recorded_digest: m.recorded_digest,
                reserve: m.reserve,
            });
        }
        builder.build().await.map_err(pallet_err)
    }

    /// The header written, each golden's slots shared in, inline members
    /// written, with shared maps and inline bytes checked before sealing.
    async fn fill(
        &self,
        built: &crate::pallet::format::BuiltPallet,
        id: VolumeId,
        handle: Arc<crate::volume::thin::ThinVolumeHandle>,
        gem: &Arc<crate::lockwatch::TrackedRwLock<crate::volume::gem::GlobalExtentMap>>,
        registry: &Arc<crate::lockwatch::TrackedRwLock<crate::drive::slab_registry::SlabRegistry>>,
    ) -> Result<PalletVolumeReport, VolumeError> {
        let (slot, lba, spec) = (self.slot, self.lba, &self.spec);
        let dev: Arc<dyn BlockDevice> = handle.clone();

        // The header, without its zero padding: the volume reads
        // unallocated space as zeros already.
        let used = built.header.iter().rposition(|&b| b != 0).map_or(0, |p| p + 1);
        let header_len = align_up(used as u64, lba as u64) as usize;
        crate::drive::write_exact(handle.as_ref(), 0, &built.header[..header_len]).await?;
        let mut written = header_len as u64;
        let mut shared_bytes = 0u64;

        let mut members = Vec::with_capacity(self.specs.len());
        for p in &built.placements {
            let (m, is_volume, span) = &self.specs[p.member];
            if *is_volume {
                let source = match &spec.members[p.member].source {
                    MemberSource::Volume { id, .. } => *id,
                    MemberSource::Bytes(_) => unreachable!(),
                };
                let comp = Component { source, at: p.offset, span: *span };
                loop {
                    let pre = VolumeManager::preread_with(gem, registry, source).await?;
                    let attempt = {
                        let mut map = gem.write().await;
                        let mut reg = registry.write().await;
                        compose::share_into_prepared(id, slot, std::slice::from_ref(&comp), &mut map, &mut reg, &pre)?
                    };
                    if attempt.is_some() { break; }
                }
                shared_bytes += span;
            } else if p.len > 0 {
                let bytes = match &spec.members[p.member].source {
                    MemberSource::Bytes(b) => b,
                    MemberSource::Volume { .. } => unreachable!(),
                };
                crate::drive::write_exact(handle.as_ref(), p.offset, bytes).await?;
                written += align_up(bytes.len() as u64, lba as u64);
            }
            members.push(ComposedMember {
                name: m.name.clone(),
                role: m.role.clone(),
                offset: p.offset,
                len: p.len,
                span: *span,
                shared: *is_volume,
                digest: hex::encode(p.digest),
            });
        }
        for (source, (handle, epoch)) in &self.digest_sources {
            if !handle.is_sealed() || handle.seal_epoch() != *epoch {
                return Err(invalid(format!("pallet source {source} changed after its recorded digest was selected")));
            }
        }

        // The ordinary reader checks the actual header CRCs and manifest.
        // A shared member's source map proves the landed bytes without I/O;
        // only inline bytes need a read-back digest.
        let view = PartitionView::whole(dev.clone());
        let pallet = Pallet::read(&view).await.map_err(pallet_err)?;
        pallet.verify_manifest().map_err(pallet_err)?;
        if pallet.manifest_digest() != built.manifest_digest {
            return Err(invalid("composed pallet manifest differs from the built header"));
        }
        for p in &built.placements {
            let (_, is_volume, span) = &self.specs[p.member];
            if *is_volume {
                let source = match &spec.members[p.member].source {
                    MemberSource::Volume { id, .. } => *id,
                    MemberSource::Bytes(_) => unreachable!(),
                };
                let map = gem.read().await;
                compose::verify_shared_map(&map, id, &Component { source, at: p.offset, span: *span }, slot)?;
            } else {
                let member = pallet.members().into_iter().nth(p.member)
                    .ok_or_else(|| invalid("composed pallet lost an inline member"))?;
                pallet.verify_member(&member, &view).await.map_err(pallet_err)?;
            }
        }
        for (source, (handle, epoch)) in &self.digest_sources {
            if !handle.is_sealed() || handle.seal_epoch() != *epoch {
                return Err(invalid(format!("pallet source {source} changed during compose")));
            }
        }

        Ok(PalletVolumeReport {
            id: id.0,
            name: spec.name.clone(),
            pallet: self.pallet_name.clone(),
            version: self.version,
            kind: spec.kind.to_string(),
            manifest_digest: hex::encode(built.manifest_digest),
            lba,
            virtual_size: handle.capacity_bytes(),
            members,
            shared_bytes,
            written_bytes: written,
            elapsed_ms: 0,
        })
    }
}

/// A golden a composed slab carries, resolved.
struct Planned {
    golden_name: String,
    clone_names: Vec<String>,
    source: VolumeId,
    source_bytes: u64,
    size: u64,
    template: bool,
    secret: bool,
    /// The source's digest (#384): the composed golden is its content, so it
    /// carries it, unchecked, to every node that installs the image.
    digest: Option<crate::volume::metadata::SealDigest>,
    /// What the golden grows by in the slab (#692): asked, or the source's.
    grow: Option<crate::volume::metadata::GrowPolicy>,
    /// Who its clones belong to (#670).
    owner: Option<crate::volume::metadata::Owner>,
}

/// A slab compose, planned (#418).
pub struct SlabPlan {
    spec: SlabVolumeSpec,
    slot: u64,
    size: u64,
    placement: Option<SlabRole>,
    planned: Vec<Planned>,
}

impl SlabPlan {
    /// The slab laid inside the volume, its goldens' slots shared in, its
    /// clones made and stamped, its record written and flushed — with no
    /// manager lock (#418).
    async fn fill(
        &self,
        id: VolumeId,
        handle: Arc<crate::volume::thin::ThinVolumeHandle>,
        gem: &Arc<crate::lockwatch::TrackedRwLock<crate::volume::gem::GlobalExtentMap>>,
        registry: &Arc<crate::lockwatch::TrackedRwLock<crate::drive::slab_registry::SlabRegistry>>,
    ) -> Result<SlabVolumeReport, VolumeError> {
        use crate::drive::slab::{auto_metadata_bytes, Slab, SlabFormat};
        use crate::raid::RaidArrayId;
        use crate::volume::gem::ExtentLocation;
        let (spec, slot, size, planned) = (&self.spec, self.slot, self.size, &self.planned);
        let dev: Arc<dyn BlockDevice> = handle.clone();

        // The slab's own record lives inside it: an image has no
        // filesystem to keep one anywhere else.
        let meta = spec.meta_bytes.unwrap_or_else(|| auto_metadata_bytes(size, slot));
        let slab = Slab::format_with(
            dev.clone(),
            SlabFormat::new(slot, spec.tier).with_metadata(meta).with_role(spec.role),
        )
        .await
        .map_err(VolumeError::Drive)?;
        let slab_id = slab.slab_id();
        let data_offset = slab.data_offset();
        let total_slots = slab.total_slots();
        if data_offset % slot != 0 {
            return Err(invalid(format!(
                "the slab's data region starts at {data_offset}, which is not on a {slot}-byte slot boundary"
            )));
        }
        let mut written = data_offset;
        let mut shared = 0u64;

        let mut nested = VolumeManager::new(slot);
        nested.attach_slab(RaidArrayId(Uuid::new_v4()), slab).await?;
        nested.persist_to_slab(slab_id);

        let mut volumes = Vec::new();
        let mut free = total_slots;
        for p in planned.iter() {
            // Thin (#362): a golden takes a slot only for each extent its
            // source maps. A blank's holes (a 16 TiB ext4 is tens of MiB
            // of metadata) read as zeros either way; taking a slot for
            // every extent of the declared size refused a ladder of
            // blanks up to 16 TiB in a 16 GiB slab. A source with parity
            // keeps the full contiguous run: its stripes cannot be
            // renumbered extent by extent.
            crate::volume::gem::ensure_resident(gem, p.source)
                .await
                .map_err(|e| VolumeError::AllocatorError(format!("golden '{}': {e}", p.golden_name)))?;
            let mapped: Option<Vec<u64>> = {
                let gem = gem.read().await;
                match gem.get_volume_map(&p.source) {
                    Some(m) if !m.parity.is_empty() => None,
                    Some(m) => {
                        let mut k: Vec<u64> = m.extents.keys().collect();
                        k.sort_unstable();
                        Some(k)
                    }
                    None => Some(Vec::new()),
                }
            };
            let slots = match &mapped {
                Some(m) => m.len() as u64,
                None => p.size / slot,
            };
            if slots > free {
                return Err(invalid(format!(
                    "golden '{}' needs {slots} slots (the extents it maps) and the slab has {free} left of {total_slots}",
                    p.golden_name
                )));
            }
            free -= slots;

            let gid = nested
                .create_volume_with(&p.golden_name, p.size, CreateOptions::default().in_role(spec.role))
                .await?;

            // Take the golden's slots explicitly — a thin volume maps
            // nothing until written, and nothing is going to be written.
            // The nested golden's extent k is the source's extent at the
            // same offset: the k-th mapped one when thin, k itself when not.
            let nested_vext = |k: usize| -> u64 {
                match &mapped {
                    Some(m) => m[k],
                    None => k as u64,
                }
            };
            let run: Vec<u64> = {
                let mut reg = nested.registry.write().await;
                let s = reg
                    .get_mut(&slab_id)
                    .ok_or_else(|| VolumeError::AllocatorError("nested slab vanished".into()))?;
                let mut run = Vec::with_capacity(slots as usize);
                for k in 0..slots as usize {
                    run.push(s.allocate(gid, nested_vext(k)).await.map_err(VolumeError::Drive)?);
                }
                run
            };
            if run.windows(2).any(|w| w[1] != w[0] + 1) {
                return Err(VolumeError::AllocatorError(format!(
                    "golden '{}' was not given a contiguous run of slots ({:?}...)",
                    p.golden_name,
                    &run[..run.len().min(4)]
                )));
            }
            {
                let mut gem = nested.gem.write().await;
                for (k, &s) in run.iter().enumerate() {
                    gem.insert(gid, nested_vext(k), ExtentLocation::new(slab_id, s));
                }
            }
            {
                let mut reg = nested.registry.write().await;
                for &s in &run {
                    reg.commit(slab_id, s);
                }
            }

            // Now the outer map: the bytes of those nested slots are the
            // source's slots. From here on the golden reads as its content.
            match &mapped {
                Some(m) => {
                    // Each mapped source extent lands where its nested slot is.
                    let base = data_offset / slot;
                    let place: std::collections::HashMap<u64, u64> =
                        m.iter().zip(&run).map(|(&v, &s)| (v, base + s)).collect();
                    loop {
                        let pre = VolumeManager::preread_with(gem, registry, p.source).await?;
                        let attempt = {
                            let mut map = gem.write().await;
                            let mut reg = registry.write().await;
                            compose::share_remapped_prepared(id, p.source, &place, &mut map, &mut reg, &pre)?
                        };
                        if attempt.is_some() { break; }
                        if gem.read().await.get_volume_map(&p.source)
                            .is_some_and(|m| !m.parity.is_empty()) {
                            return Err(VolumeError::AllocatorError(format!(
                                "golden '{}': its source gained parity while composing", p.golden_name
                            )));
                        }
                    }
                    shared += m.len() as u64 * slot;
                }
                None => {
                    let at = data_offset + run[0] * slot;
                    let comp = Component { source: p.source, at, span: p.size };
                    loop {
                        let pre = VolumeManager::preread_with(gem, registry, p.source).await?;
                        let attempt = {
                            let mut map = gem.write().await;
                            let mut reg = registry.write().await;
                            compose::share_into_prepared(id, slot, std::slice::from_ref(&comp), &mut map, &mut reg, &pre)?
                        };
                        if attempt.is_some() { break; }
                    }
                    shared += align_up(p.source_bytes, slot);
                }
            }
            let first_slot = run.first().copied().unwrap_or(0);

            let fs = {
                let vol = nested.get_volume(&gid).ok_or(VolumeError::VolumeNotFound(gid))?;
                crate::fs::disk::probe(&vol).await
            };
            nested.set_seal_digest(gid, p.digest.map(|d| d.unchecked()));
            nested.seal_volume(gid, fs.clone()).await?;
            if p.template {
                nested.mark_template(gid);
            }
            // Before any clone is taken: each inherits it (#692).
            if p.grow.is_some() {
                nested.set_grow_policy(gid, p.grow)?;
            }
            volumes.push(ComposedSlabVolume {
                id: gid.0,
                name: p.golden_name.clone(),
                size_bytes: p.size,
                first_slot,
                slots,
                clone_of: None,
                template: p.template,
                fs_uuid: fs.as_ref().and_then(|f| f.uuid),
                grow: p.grow,
                owner: None,
            });

            for cname in &p.clone_names {
                let cid = nested.create_snapshot(gid, cname).await?;
                if p.secret {
                    nested.mark_secret(cid)?;
                }
                // Born claimed (#670): the service's on every node that
                // takes the image.
                if p.owner.is_some() {
                    nested.set_owner(cid, p.owner.clone()).await?;
                }
                // A clone is a filesystem of its own (#76). Stamping it
                // is the one write a clone costs: the slot the superblock
                // sits in is copied, and the rest stays shared.
                let mut fresh = None;
                if let Some(f) = &fs {
                    let cdev = nested.get_volume(&cid).ok_or(VolumeError::VolumeNotFound(cid))?;
                    fresh = if f.kind == "ext4" {
                        let u = Uuid::new_v4();
                        crate::fs::ext4::stamp_uuid(&cdev, u, false)
                            .await
                            .map_err(|e| VolumeError::AllocatorError(format!("stamp clone '{cname}': {e}")))?;
                        Some(u)
                    } else {
                        crate::fs::disk::stamp(&cdev, f).await.map_err(VolumeError::Drive)?
                    };
                    if fresh.is_some() {
                        written += slot;
                    }
                }
                if let Some(u) = fresh {
                    nested.set_fs_uuid(cid, u).await?;
                }
                volumes.push(ComposedSlabVolume {
                    id: cid.0,
                    name: cname.clone(),
                    size_bytes: p.size,
                    first_slot,
                    slots,
                    clone_of: Some(gid.0),
                    template: false,
                    fs_uuid: fresh,
                    grow: nested.grow_policy(&cid),
                    owner: nested.owner(&cid).cloned(),
                });
            }
        }

        // The record. A slab that cannot say what is in it boots to "no
        // volume metadata", so this failing is the composition failing.
        nested
            .persist_checked()
            .await
            .map_err(|e| VolumeError::AllocatorError(format!("slab metadata: {e}")))?;
        handle.flush().await?;

        Ok(SlabVolumeReport {
            id: id.0,
            name: spec.name.clone(),
            role: spec.role.to_string(),
            slab_uuid: slab_id.0,
            slot_size: slot,
            total_slots,
            data_offset,
            volumes,
            shared_bytes: shared,
            written_bytes: written,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::sync::atomic::{AtomicU64, Ordering};
    use crate::pallet::{MemberContent, PalletError};

    use crate::drive::filedev::FileDevice;
    use crate::drive::slab::Slab;
    use crate::pallet::store::PalletStore;
    use crate::placement::topology::StorageTier;

    const SLOT: u64 = 64 * 1024;

    async fn manager() -> (VolumeManager, String) {
        let id = uuid::Uuid::new_v4().simple().to_string();
        let dir = std::env::temp_dir().join("stormblock-disk-test");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(format!("{id}.bin"));
        let path_str = path.to_str().unwrap().to_string();
        let dev = FileDevice::open_with_capacity(&path_str, 64 * 1024 * 1024).await.unwrap();
        let dev: Arc<dyn BlockDevice> = Arc::new(dev);
        let slab = Slab::format(dev, SLOT, StorageTier::Hot).await.unwrap();
        let vm = VolumeManager::new(SLOT);
        vm.registry().write().await.add(slab);
        (vm, path_str)
    }

    async fn golden(vm: &mut VolumeManager, name: &str, size: u64, fill: u8) -> VolumeId {
        let id = vm.create_volume_with(name, size, Default::default()).await.unwrap();
        let h = vm.get_volume_handle(&id).unwrap();
        h.write(0, &vec![fill; size as usize]).await.unwrap();
        vm.seal_volume(id, None).await.unwrap();
        id
    }

    struct CountedContent {
        len: u64,
        reads: Arc<AtomicU64>,
    }

    #[async_trait::async_trait]
    impl MemberContent for CountedContent {
        fn byte_len(&self) -> u64 { self.len }
        async fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<(), PalletError> {
            self.reads.fetch_add(1, Ordering::SeqCst);
            Err(PalletError::OutOfRange { offset, len: buf.len() as u64 })
        }
    }

    #[tokio::test]
    async fn sealed_mapped_members_need_zero_content_reads() {
        let (mut vm, path) = manager().await;
        let source = golden(&mut vm, "shared.golden", 2 * SLOT, 0x59).await;
        let mut spec = PalletVolumeSpec::new("counted", PalletKind::Boot);
        let digest: [u8; 32] = Sha256::digest(vec![0x59; (2 * SLOT) as usize]).into();
        spec.recorded_digests.insert(source, (2 * SLOT, digest));
        spec.members.push(PalletMember {
            name: "shared".into(), role: "kernel".into(), kind: MemberKind::Kernel,
            source: MemberSource::Volume { id: source, len: None },
        });
        spec.members.push(PalletMember {
            name: "inline".into(), role: "cmdline".into(), kind: MemberKind::BootConfig,
            source: MemberSource::Bytes(b"root=shared".to_vec()),
        });
        let mut plan = vm.plan_pallet(spec).await.unwrap();
        let reads = Arc::new(AtomicU64::new(0));
        plan.specs[0].0.content = Arc::new(CountedContent { len: 2 * SLOT, reads: reads.clone() });
        let built = plan.build().await.unwrap();
        let id = vm.create_pallet_volume(&plan, &built).await.unwrap();
        let handle = vm.get_volume_handle(&id).unwrap();
        let report = plan.fill(&built, id, handle, &vm.gem, &vm.registry).await.unwrap();
        vm.finish_pallet(&plan, id, Ok(report)).await.unwrap();
        assert_eq!(reads.load(Ordering::SeqCst), 0, "sealed shared member was read");
        assert!(compose::verify_shared_map(
            &*vm.gem.read().await, id,
            &Component { source, at: 2 * SLOT, span: 2 * SLOT }, SLOT,
        ).is_err(), "a misplaced extent must be refused");
        let view = PartitionView::whole(vm.get_volume(&id).unwrap());
        Pallet::read(&view).await.unwrap().verify_all(&view).await.unwrap();
        std::fs::remove_file(path).unwrap();
    }

    async fn free_slots(vm: &VolumeManager) -> u64 {
        vm.registry().read().await.total_free_slots()
    }

    fn boot_pallet(kernel: VolumeId, initrd: VolumeId) -> PalletVolumeSpec {
        let mut spec = PalletVolumeSpec::new("boot1", PalletKind::Boot);
        spec.version_label = "6.12.0".into();
        spec.members.push(PalletMember {
            name: "kernel".into(),
            role: "kernel".into(),
            kind: MemberKind::Kernel,
            source: MemberSource::Volume { id: kernel, len: None },
        });
        spec.members.push(PalletMember {
            name: "initramfs".into(),
            role: "initramfs".into(),
            kind: MemberKind::Initramfs,
            source: MemberSource::Volume { id: initrd, len: None },
        });
        spec.members.push(PalletMember {
            name: "cmdline".into(),
            role: "cmdline".into(),
            kind: MemberKind::BootConfig,
            source: MemberSource::Bytes(b"root=PARTUUID=x ro".to_vec()),
        });
        spec
    }

    /// A composed pallet shares its goldens' slots and writes only its header
    /// and inline members — and it verifies through the reader every
    /// consumer uses, which is the property that makes it a pallet.
    #[tokio::test]
    async fn a_composed_pallet_verifies_and_costs_its_header() {
        let (mut vm, path) = manager().await;
        let kernel = golden(&mut vm, "kernel.golden", 3 * SLOT, 0x4B).await;
        let initrd = golden(&mut vm, "initrd.golden", 2 * SLOT, 0x49).await;
        let before = free_slots(&vm).await;

        let report = vm.compose_pallet(boot_pallet(kernel, initrd)).await.unwrap();

        // One slot for the header, one for the cmdline; the goldens shared.
        assert_eq!(before - free_slots(&vm).await, 2, "only the header and the inline member cost a slot");
        assert_eq!(report.shared_bytes, 5 * SLOT);
        assert!(report.members[0].shared && report.members[1].shared && !report.members[2].shared);
        assert_eq!(report.members[0].offset, SLOT, "first member sits on the slot after the header");
        assert_eq!(report.members[1].offset, 4 * SLOT, "second member starts after the whole first golden");
        assert!(vm.is_sealed(&VolumeId(report.id)));
        assert_eq!(vm.fs_info(&VolumeId(report.id)).unwrap().kind, "pallet");

        // Read back as a pallet, verify every member, and the content is the
        // goldens'.
        let dev = vm.get_volume(&VolumeId(report.id)).unwrap();
        let view = PartitionView::whole(dev.clone());
        let pallet = Pallet::read(&view).await.unwrap();
        assert_eq!(pallet.name(), "boot1");
        assert_eq!(pallet.kind(), PalletKind::Boot);
        pallet.verify_all(&view).await.unwrap();
        let k = pallet.find("kernel").unwrap();
        let mut buf = vec![0u8; 4096];
        pallet.read_member(&k, &view, 0, &mut buf).await.unwrap();
        assert!(buf.iter().all(|&b| b == 0x4B));
        let c = pallet.find("cmdline").unwrap();
        let mut buf = vec![0u8; c.byte_len as usize];
        pallet.read_member(&c, &view, 0, &mut buf).await.unwrap();
        assert_eq!(&buf, b"root=PARTUUID=x ro");

        let _ = std::fs::remove_file(&path);
    }

    /// Cutting a new version of a pallet is one call: the version follows
    /// the last sealed one of that name.
    #[tokio::test]
    async fn a_new_version_follows_the_last() {
        let (mut vm, path) = manager().await;
        let kernel = golden(&mut vm, "kernel.golden", SLOT, 0x4B).await;
        let initrd = golden(&mut vm, "initrd.golden", SLOT, 0x49).await;
        let mut first = boot_pallet(kernel, initrd);
        first.pallet = Some("boot".into());
        let one = vm.compose_pallet(first).await.unwrap();
        assert_eq!(one.version, 1);

        let kernel2 = golden(&mut vm, "kernel2.golden", SLOT, 0x4C).await;
        let mut second = boot_pallet(kernel2, initrd);
        second.name = "boot2".into();
        second.pallet = Some("boot".into());
        let before = free_slots(&vm).await;
        let two = vm.compose_pallet(second).await.unwrap();
        assert_eq!(two.version, 2);
        assert_eq!(before - free_slots(&vm).await, 2, "a new version is a header and a cmdline; the initramfs is shared");
        let _ = std::fs::remove_file(&path);
    }

    /// A member may digest less than its golden holds; the next member still
    /// lands after the whole golden, or its slots would be aliased.
    #[tokio::test]
    async fn a_shorter_member_still_reserves_its_golden() {
        let (mut vm, path) = manager().await;
        let kernel = golden(&mut vm, "kernel.golden", 3 * SLOT, 0x4B).await;
        let initrd = golden(&mut vm, "initrd.golden", SLOT, 0x49).await;
        let mut spec = boot_pallet(kernel, initrd);
        if let MemberSource::Volume { len, .. } = &mut spec.members[0].source {
            *len = Some(SLOT + 100);
        }
        let report = vm.compose_pallet(spec).await.unwrap();
        assert_eq!(report.members[0].len, SLOT + 100);
        assert_eq!(report.members[0].span, 3 * SLOT);
        assert_eq!(report.members[1].offset, 4 * SLOT);
        let dev = vm.get_volume(&VolumeId(report.id)).unwrap();
        let view = PartitionView::whole(dev);
        Pallet::read(&view).await.unwrap().verify_all(&view).await.unwrap();
        let _ = std::fs::remove_file(&path);
    }

    /// #102: a pallet partition's priority or tries past four bits is
    /// refused, before anything is laid, rather than masked into the GPT.
    #[tokio::test]
    async fn a_partition_priority_past_four_bits_is_refused() {
        let (mut vm, path) = manager().await;
        let kernel = golden(&mut vm, "kernel.golden", SLOT, 0x4B).await;
        let initrd = golden(&mut vm, "initrd.golden", SLOT, 0x49).await;
        let pallet = vm.compose_pallet(boot_pallet(kernel, initrd)).await.unwrap();
        for (priority, tries, field) in [(Some(20), None, "priority = 20"), (Some(5), Some(16), "tries = 16")] {
            let mut spec = DiskSpec::new("node1.disk");
            spec.partitions.push(DiskPartition { priority, tries, ..DiskPartition::new(VolumeId(pallet.id)) });
            let e = vm.compose_disk(spec).await.unwrap_err().to_string();
            assert!(e.contains(field) && e.contains("0..=15"), "{e}");
        }
        assert!(vm.find_volume("node1.disk").await.is_none(), "nothing made");
        let _ = std::fs::remove_file(&path);
    }

    /// The whole point: a disk is a chain of goldens. It reads back as a GPT
    /// whose pallet partition verifies, and it allocated nothing of its own.
    #[tokio::test]
    async fn a_composed_disk_is_a_gpt_over_shared_goldens() {
        let (mut vm, path) = manager().await;
        let kernel = golden(&mut vm, "kernel.golden", 2 * SLOT, 0x4B).await;
        let initrd = golden(&mut vm, "initrd.golden", SLOT, 0x49).await;
        let pallet = vm.compose_pallet(boot_pallet(kernel, initrd)).await.unwrap();
        let esp = golden(&mut vm, "esp.golden", 2 * SLOT, 0xE5).await;

        let before = free_slots(&vm).await;
        let mut spec = DiskSpec::new("node1.disk");
        spec.partitions.push(DiskPartition { name: Some("EFI".into()), type_guid: Some(type_guid::ESP), ..DiskPartition::new(esp) });
        spec.partitions.push(DiskPartition { priority: Some(7), ..DiskPartition::new(VolumeId(pallet.id)) });
        let report = vm.compose_disk(spec).await.unwrap();

        // Two slots minted for the GPT goldens, and nothing for the disk.
        assert!(report.gpt_minted);
        assert_eq!(before - free_slots(&vm).await, 2, "the GPT goldens are the only new slots");
        assert_eq!(report.written_bytes, 0);
        assert_eq!(report.lba, 4096);
        assert_eq!(report.partitions.len(), 2);
        assert_eq!(report.partitions[0].start_bytes, SLOT);
        assert_eq!(report.partitions[1].start_bytes, 3 * SLOT);
        assert_eq!(report.size_bytes, 3 * SLOT + pallet.virtual_size + SLOT);

        let dev = vm.get_volume(&VolumeId(report.id)).unwrap();
        let gpt = Gpt::read(&dev).await.unwrap();
        assert!(!gpt.recovered_from_backup, "the primary header is where it should be");
        assert_eq!(gpt.block_size, 4096);
        assert_eq!(Uuid::from_bytes_le(gpt.disk_guid), report.disk_guid);
        let parts: Vec<_> = gpt.partitions().collect();
        assert_eq!(parts.len(), 2);
        assert_eq!(parts[0].1.name, "EFI");
        assert_eq!(parts[0].1.type_guid, type_guid::ESP);
        assert_eq!(parts[1].1.type_guid, PALLET_TYPE_GUID);
        assert_eq!(parts[1].1.start_bytes(4096), 3 * SLOT);
        assert!(parts[1].1.attributes & (1 << 0) != 0, "required");

        // The pallet inside verifies through its GPT entry, and the ESP reads
        // as its golden.
        let view = gpt.view(&dev, parts[1].0).unwrap();
        let p = Pallet::read(&view).await.unwrap();
        p.verify_all(&view).await.unwrap();
        let mut buf = vec![0u8; 4096];
        gpt.view(&dev, parts[0].0).unwrap().read_at(0, &mut buf).await.unwrap();
        assert!(buf.iter().all(|&b| b == 0xE5));

        // The backup header is at the last LBA, which is what a tool reads
        // when the primary is gone.
        let last = dev.capacity_bytes() - 4096;
        let mut hdr = vec![0u8; 4096];
        dev.read(last, &mut hdr).await.unwrap();
        assert_eq!(&hdr[..8], b"EFI PART");

        // The disk records what it is.
        let fs = vm.fs_info(&VolumeId(report.id)).unwrap();
        assert_eq!(fs.kind, "gpt");
        assert_eq!(fs.uuid, Some(report.disk_guid));

        // And a pallet store over it selects the pallet, as firmware would.
        let mut store = PalletStore::default();
        store.add_drive("node1.disk", dev.clone());
        let found = store.scan().await;
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].name, "boot1");
        assert_eq!(found[0].attributes.priority, 7);

        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn shared_manager_disk_composition_mints_once_and_reads_back() {
        let (mut manager, path) = manager().await;
        let esp = golden(&mut manager, "shared-esp.golden", 2 * SLOT, 0xE5).await;
        let vm = crate::lockwatch::TrackedMutex::new(manager);
        let mut first = DiskSpec::new("shared-node-1.disk");
        first.partitions.push(DiskPartition {
            name: Some("EFI".into()), type_guid: Some(type_guid::ESP),
            ..DiskPartition::new(esp)
        });
        let report = VolumeManager::compose_disk_unlocked(&vm, first).await.unwrap();
        assert!(report.gpt_minted);
        let dev = vm.lock().await.get_volume(&VolumeId(report.id)).unwrap();
        let gpt = Gpt::read(&dev).await.unwrap();
        assert_eq!(gpt.partitions().count(), 1);
        assert_eq!(Uuid::from_bytes_le(gpt.disk_guid), report.disk_guid);

        let mut second = DiskSpec::new("shared-node-2.disk");
        second.partitions.push(DiskPartition {
            name: Some("EFI".into()), type_guid: Some(type_guid::ESP),
            ..DiskPartition::new(esp)
        });
        let reused = VolumeManager::compose_disk_unlocked(&vm, second).await.unwrap();
        assert!(!reused.gpt_minted);
        assert_eq!(report.head_golden, reused.head_golden);
        assert_eq!(report.tail_golden, reused.tail_golden);
        let _ = std::fs::remove_file(path);
    }

    /// A second disk of the same layout finds the GPT goldens rather than
    /// minting them, carries the same PARTUUIDs, and allocates nothing.
    #[tokio::test]
    async fn two_disks_of_one_layout_share_the_gpt() {
        let (mut vm, path) = manager().await;
        let kernel = golden(&mut vm, "kernel.golden", SLOT, 0x4B).await;
        let initrd = golden(&mut vm, "initrd.golden", SLOT, 0x49).await;
        let pallet = vm.compose_pallet(boot_pallet(kernel, initrd)).await.unwrap();

        let mut spec = DiskSpec::new("node1.disk");
        spec.partitions.push(DiskPartition::new(VolumeId(pallet.id)));
        let one = vm.compose_disk(spec).await.unwrap();
        let before = free_slots(&vm).await;

        let mut spec = DiskSpec::new("node2.disk");
        spec.partitions.push(DiskPartition::new(VolumeId(pallet.id)));
        let two = vm.compose_disk(spec).await.unwrap();

        assert!(!two.gpt_minted);
        assert_eq!(two.head_golden, one.head_golden);
        assert_eq!(two.tail_golden, one.tail_golden);
        assert_eq!(two.disk_guid, one.disk_guid);
        assert_eq!(two.partitions[0].partuuid, one.partitions[0].partuuid);
        assert_eq!(free_slots(&vm).await, before, "the second disk is only a map");

        // Writing to one disk does not reach the other: the boot ladder on
        // node 2 decrementing tries is node 2's slot.
        let d2 = vm.get_volume(&VolumeId(two.id)).unwrap();
        let mut gpt = Gpt::read(&d2).await.unwrap();
        gpt.entries[0].attributes |= 1 << 56; // successful
        gpt.write(&d2).await.unwrap();
        let d1 = vm.get_volume(&VolumeId(one.id)).unwrap();
        let g1 = Gpt::read(&d1).await.unwrap();
        assert_eq!(g1.entries[0].attributes & (1 << 56), 0, "node 1's table is untouched");
        assert_eq!(before - free_slots(&vm).await, 2, "and node 2 paid two slots for its two headers");

        let _ = std::fs::remove_file(&path);
    }

    /// A per-disk GUID costs exactly the two GPT slots, and the goldens keep
    /// the layout's.
    #[tokio::test]
    async fn a_fresh_guid_costs_the_two_gpt_slots() {
        let (mut vm, path) = manager().await;
        let kernel = golden(&mut vm, "kernel.golden", SLOT, 0x4B).await;
        let initrd = golden(&mut vm, "initrd.golden", SLOT, 0x49).await;
        let pallet = vm.compose_pallet(boot_pallet(kernel, initrd)).await.unwrap();

        let mut spec = DiskSpec::new("node1.disk");
        spec.partitions.push(DiskPartition::new(VolumeId(pallet.id)));
        let one = vm.compose_disk(spec).await.unwrap();
        let before = free_slots(&vm).await;

        let mut spec = DiskSpec::new("node2.disk");
        spec.fresh_guid = true;
        spec.partitions.push(DiskPartition::new(VolumeId(pallet.id)));
        let two = vm.compose_disk(spec).await.unwrap();

        assert_ne!(two.disk_guid, one.disk_guid);
        assert_eq!(two.written_bytes, 2 * SLOT);
        assert_eq!(before - free_slots(&vm).await, 2);
        let d2 = vm.get_volume(&VolumeId(two.id)).unwrap();
        let gpt = Gpt::read(&d2).await.unwrap();
        assert_eq!(Uuid::from_bytes_le(gpt.disk_guid), two.disk_guid);
        // The head golden still carries the layout's GUID: the stamp landed
        // on node 2's copy-on-write slot, not on the shared one.
        let head = vm.get_volume(&VolumeId(two.head_golden)).unwrap();
        let mut hdr = vec![0u8; 4096];
        head.read(4096, &mut hdr).await.unwrap();
        assert_eq!(Uuid::from_bytes_le(hdr[56..72].try_into().unwrap()), one.disk_guid);

        let _ = std::fs::remove_file(&path);
    }

    /// A 512-byte table for a disk that will be copied onto a 512-byte drive.
    #[tokio::test]
    async fn a_512_lba_disk_reads_back_at_512() {
        let (mut vm, path) = manager().await;
        let kernel = golden(&mut vm, "kernel.golden", SLOT, 0x4B).await;
        let initrd = golden(&mut vm, "initrd.golden", SLOT, 0x49).await;
        let mut ps = boot_pallet(kernel, initrd);
        ps.lba = 512;
        let pallet = vm.compose_pallet(ps).await.unwrap();
        let mut spec = DiskSpec::new("node1.disk");
        spec.lba = 512;
        spec.partitions.push(DiskPartition::new(VolumeId(pallet.id)));
        let report = vm.compose_disk(spec).await.unwrap();
        let dev = vm.get_volume(&VolumeId(report.id)).unwrap();
        let gpt = Gpt::read(&dev).await.unwrap();
        assert_eq!(gpt.block_size, 512);
        let view = gpt.view(&dev, report.partitions[0].index).unwrap();
        Pallet::read(&view).await.unwrap().verify_all(&view).await.unwrap();
        let _ = std::fs::remove_file(&path);
    }

    /// A declared size smaller than the chain is refused, and a larger one
    /// puts the tail at the end.
    #[tokio::test]
    async fn declared_size_bounds_the_chain() {
        let (mut vm, path) = manager().await;
        let kernel = golden(&mut vm, "kernel.golden", SLOT, 0x4B).await;
        let initrd = golden(&mut vm, "initrd.golden", SLOT, 0x49).await;
        let pallet = vm.compose_pallet(boot_pallet(kernel, initrd)).await.unwrap();

        let mut spec = DiskSpec::new("small.disk");
        spec.size = Some(2 * SLOT);
        spec.partitions.push(DiskPartition::new(VolumeId(pallet.id)));
        assert!(vm.compose_disk(spec).await.is_err());

        let mut spec = DiskSpec::new("big.disk");
        spec.size = Some(32 * SLOT);
        spec.partitions.push(DiskPartition::new(VolumeId(pallet.id)));
        let report = vm.compose_disk(spec).await.unwrap();
        assert_eq!(report.size_bytes, 32 * SLOT);
        let dev = vm.get_volume(&VolumeId(report.id)).unwrap();
        let gpt = Gpt::read(&dev).await.unwrap();
        assert_eq!(gpt.alternate_lba, 32 * SLOT / 4096 - 1);
        assert_eq!(gpt.last_usable_lba, 31 * SLOT / 4096 - 1);
        let _ = std::fs::remove_file(&path);
    }

    /// A composed slab is a slab — it opens, restores its volumes, and each
    /// golden reads as the volume it was mapped onto — and it costs its own
    /// record and nothing of the goldens.
    #[tokio::test]
    async fn a_composed_slab_opens_as_a_slab_and_shares_its_goldens() {
        let (mut vm, path) = manager().await;
        let a = golden(&mut vm, "a.blob", 3 * SLOT, 0x41).await;
        let b = golden(&mut vm, "b.blob", 2 * SLOT, 0x42).await;
        let before = free_slots(&vm).await;
        // a's forge took its digest at the seal (#384).
        let sealed_with = crate::volume::metadata::SealDigest {
            sha256: [9; 32],
            verdict: crate::volume::metadata::Verdict::Intact,
            checked_at: 5,
        };
        vm.set_seal_digest(a, Some(sealed_with));
        // #692: a's grow asked in the compose; b's source has its own.
        const G: u64 = crate::volume::metadata::GrowPolicy::GIB;
        let asked = crate::volume::metadata::GrowPolicy { max: 1024 * G, step: 8 * G };
        let bs = crate::volume::metadata::GrowPolicy { max: 32 * G, step: 2 * G };
        vm.set_grow_policy(b, Some(bs)).unwrap();

        // #670: a's clones are a service's.
        let svc = crate::volume::metadata::Owner { kind: "Service".into(), namespace: "kube-system".into(), name: "a".into(), uid: None, container: None };
        let spec = SlabVolumeSpec {
            name: "system-1".into(),
            size: 96 * SLOT,
            role: SlabRole::System,
            tier: StorageTier::Hot,
            meta_bytes: None,
            placement: None,
            goldens: vec![
                SlabGolden {
                    name: "a".into(),
                    source: a,
                    golden_name: None,
                    clone: None,
                    clones: vec!["a-two".into()],
                    template: false,
                    secret: false,
                    size: None,
                    grow: Some(asked),
                    owner: Some(svc.clone()),
                },
                SlabGolden {
                    name: "b".into(),
                    source: b,
                    golden_name: Some("bee.golden".into()),
                    clone: Some("bee".into()),
                    clones: vec![],
                    template: true,
                    secret: false,
                    size: None,
                    grow: None,
                    owner: None,
                },
            ],
        };
        let report = vm.compose_slab(spec).await.unwrap();
        let spent = before - free_slots(&vm).await;

        // The goldens' five slots were shared, not allocated: everything
        // this cost lies before the data region.
        assert_eq!(report.shared_bytes, 5 * SLOT);
        assert!(spent >= 1 && spent <= report.data_offset / SLOT, "spent {spent} slots, data at slot {}", report.data_offset / SLOT);
        assert_eq!(report.data_offset % SLOT, 0);
        assert_eq!(report.volumes.len(), 5, "two goldens, three clones");
        assert_eq!(report.volumes[0].name, "a.golden");
        assert_eq!(report.volumes[1].name, "a");
        assert_eq!(report.volumes[2].name, "a-two");
        assert_eq!(report.volumes[3].name, "bee.golden");
        assert!(report.volumes[3].template);
        assert_eq!(report.volumes[3].first_slot, report.volumes[0].first_slot + 3, "b follows a's whole run");
        let id = VolumeId(report.id);
        assert!(vm.is_sealed(&id));
        assert_eq!(vm.fs_info(&id).unwrap().kind, "slab");

        // Open it the way a node does.
        let dev = vm.get_volume(&id).unwrap();
        let slab = Slab::open(dev).await.unwrap();
        assert_eq!(slab.role(), SlabRole::System);
        assert_eq!(slab.slot_size(), SLOT);
        let slab_id = slab.slab_id();
        let mut node = VolumeManager::new(SLOT);
        node.attach_slab(crate::raid::RaidArrayId(Uuid::new_v4()), slab).await.unwrap();
        node.persist_to_slab(slab_id);
        node.restore().await.unwrap();

        // The flag has to survive into the slab's own record, because that is
        // the only copy a netbooted node has: it has no data directory, so
        // the separate template store loads empty however many blanks the
        // image laid down (#100). A node reported "0 of 5 blank size(s)
        // sealed" with five sealed blanks in front of it.
        let tmpl: Vec<String> = node.templates().await.into_iter().map(|(_, n, _)| n).collect();
        assert!(tmpl.contains(&"bee.golden".to_string()),
                "the template flag did not survive into the slab record: {tmpl:?}");
        assert!(!tmpl.contains(&"a.golden".to_string()), "only the blank is a template");

        let names: Vec<String> = node.list_volumes().await.into_iter().map(|(_, n, _, _)| n).collect();
        for n in ["a.golden", "a", "a-two", "bee.golden", "bee"] {
            assert!(names.contains(&n.to_string()), "{n} missing from {names:?}");
        }
        let ag = node.find_volume("a.golden").await.unwrap();
        assert!(node.is_sealed(&ag));
        // The image's golden carries its source's digest, to be checked on
        // every node's copy (#384): unchecked, never forge's verdict.
        assert_eq!(node.seal_digest(&ag), Some(sealed_with.unchecked()));
        let bg = node.find_volume("bee.golden").await.unwrap();
        assert_eq!(node.seal_digest(&bg), None, "b had none");
        // The grow policy is in the slab's record (#692): asked for a, the
        // source's own for b, and every clone of each inherits it.
        let by = |n: &str| report.volumes.iter().find(|v| v.name == n).unwrap().grow;
        for (n, want) in [("a.golden", asked), ("a", asked), ("a-two", asked), ("bee.golden", bs), ("bee", bs)] {
            let v = node.find_volume(n).await.unwrap();
            assert_eq!(node.grow_policy(&v), Some(want), "{n} on the node");
            assert_eq!(by(n), Some(want), "{n} in the report");
        }
        // The owner (#670): on a's clones, in the slab's record and the
        // report; never on a golden; b said none.
        for (n, want) in [("a.golden", None), ("a", Some(&svc)), ("a-two", Some(&svc)), ("bee.golden", None), ("bee", None)] {
            let v = node.find_volume(n).await.unwrap();
            assert_eq!(node.owner(&v), want, "{n} on the node");
            assert_eq!(report.volumes.iter().find(|v| v.name == n).unwrap().owner.as_ref(), want, "{n} in the report");
        }
        let clone = node.get_volume(&node.find_volume("a").await.unwrap()).unwrap();
        let mut buf = vec![0u8; 4096];
        clone.read(0, &mut buf).await.unwrap();
        assert!(buf.iter().all(|&x| x == 0x41), "a's first block is a.blob's");
        clone.read(3 * SLOT - 4096, &mut buf).await.unwrap();
        assert!(buf.iter().all(|&x| x == 0x41), "a's last block is a.blob's");
        let bee = node.get_volume(&node.find_volume("bee").await.unwrap()).unwrap();
        bee.read(SLOT, &mut buf).await.unwrap();
        assert!(buf.iter().all(|&x| x == 0x42), "bee's second slot is b.blob's");

        let _ = std::fs::remove_file(&path);
    }

    /// Open a composed slab the way a node does: a clone of it (the sealed
    /// slab takes no writes, as forge's boot claim does not hand it out
    /// either), then its record and its volumes.
    async fn open_composed(vm: &mut VolumeManager, id: VolumeId) -> VolumeManager {
        let mine = vm.create_snapshot(id, &format!("node-{}", Uuid::new_v4().simple())).await.unwrap();
        let dev = vm.get_volume(&mine).unwrap();
        let slab = Slab::open(dev).await.unwrap();
        let slab_id = slab.slab_id();
        let mut node = VolumeManager::new(SLOT);
        node.attach_slab(crate::raid::RaidArrayId(Uuid::new_v4()), slab).await.unwrap();
        node.persist_to_slab(slab_id);
        node.restore().await.unwrap();
        node
    }

    /// #362: a golden takes a slot only for each extent its source maps. A
    /// sparse golden declared at 1000 slots, with three extents written, goes
    /// into a 48-slot slab: three slots, its holes read as zeros, its written
    /// extents as the source's, and a clone writes into the holes.
    #[tokio::test]
    async fn a_sparse_golden_takes_only_the_slots_it_maps() {
        let (mut vm, path) = manager().await;
        let declared = 1000 * SLOT;
        let blank = vm.create_volume_with("blank.blob", declared, Default::default()).await.unwrap();
        {
            let h = vm.get_volume_handle(&blank).unwrap();
            for (ext, fill) in [(0u64, 0x51u8), (1, 0x52), (700, 0x53)] {
                h.write(ext * SLOT, &vec![fill; SLOT as usize]).await.unwrap();
            }
        }
        vm.seal_volume(blank, None).await.unwrap();
        let dense = golden(&mut vm, "dense.blob", 2 * SLOT, 0x44).await;

        let spec = SlabVolumeSpec {
            name: "data-1".into(),
            size: 48 * SLOT,
            role: SlabRole::Data,
            tier: StorageTier::Hot,
            meta_bytes: None,
            placement: None,
            goldens: vec![
                SlabGolden {
                    name: "pvc-1000".into(),
                    source: blank,
                    golden_name: None,
                    clone: None,
                    clones: vec![],
                    template: true,
                    secret: false,
                    size: None,
                    grow: None,
                    owner: None,
                },
                SlabGolden {
                    name: "dense".into(),
                    source: dense,
                    golden_name: None,
                    clone: None,
                    clones: vec![],
                    template: false,
                    secret: false,
                    size: None,
                    grow: None,
                    owner: None,
                },
            ],
        };
        let report = vm.compose_slab(spec).await.expect("a sparse golden fits by what it maps");
        let g = &report.volumes[0];
        assert_eq!(g.name, "pvc-1000.golden");
        assert_eq!(g.slots, 3, "one slot per mapped extent");
        assert_eq!(g.size_bytes, declared, "the declared size is kept");
        assert_eq!(report.volumes[2].first_slot, g.first_slot + 3, "the next golden follows the 3");
        assert_eq!(report.shared_bytes, 5 * SLOT);

        let mut node = open_composed(&mut vm, VolumeId(report.id)).await;
        let golden_id = node.find_volume("pvc-1000.golden").await.unwrap();
        assert!(node.is_sealed(&golden_id));
        let clone = node.get_volume(&node.find_volume("pvc-1000").await.unwrap()).unwrap();
        assert_eq!(clone.capacity_bytes(), declared);
        let mut buf = vec![0u8; 4096];
        for (ext, fill) in [(0u64, 0x51u8), (1, 0x52), (700, 0x53), (5, 0), (999, 0)] {
            clone.read(ext * SLOT + SLOT - 4096, &mut buf).await.unwrap();
            assert!(buf.iter().all(|&x| x == fill), "extent {ext} reads {:#x}, not {fill:#x}", buf[0]);
        }
        // A claim is a clone of the golden (the template's own clone is the
        // blank and stays sealed); it writes into a hole like any thin clone.
        let claim = node.create_snapshot(golden_id, "pvc-claim").await.unwrap();
        let claim = node.get_volume(&claim).unwrap();
        claim.write(900 * SLOT, &vec![0x77u8; 4096]).await.expect("a clone writes into a hole");
        claim.read(900 * SLOT, &mut buf).await.unwrap();
        assert!(buf.iter().all(|&x| x == 0x77));
        let d = node.get_volume(&node.find_volume("dense").await.unwrap()).unwrap();
        d.read(SLOT, &mut buf).await.unwrap();
        assert!(buf.iter().all(|&x| x == 0x44), "the golden after it reads as its own");
        let _ = std::fs::remove_file(&path);
    }

    /// #362: a 64 GiB ext4 blank (a million slots at this test's slot size)
    /// goes into a 32 MiB slab by the metadata it maps, and the clone a node
    /// sees is a whole filesystem.
    #[tokio::test]
    async fn an_ext4_blank_is_placed_by_its_metadata_not_its_size() {
        let dir = std::env::temp_dir().join("stormblock-disk-test");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(format!("{}.bin", Uuid::new_v4().simple())).to_str().unwrap().to_string();
        let dev: Arc<dyn BlockDevice> =
            Arc::new(FileDevice::open_with_capacity(&path, 256 * 1024 * 1024).await.unwrap());
        let mut vm = VolumeManager::new(SLOT);
        vm.registry().write().await.add(Slab::format(dev, SLOT, StorageTier::Hot).await.unwrap());

        let declared = 64u64 << 30;
        let blank = vm.create_volume_with("ext4-64g.blob", declared, Default::default()).await.unwrap();
        {
            let h: Arc<dyn BlockDevice> = vm.get_volume_handle(&blank).unwrap();
            crate::fs::ext4::format(&h, &crate::fs::ext4::Ext4Params::default()).await.unwrap();
        }
        vm.seal_volume(blank, None).await.unwrap();
        let mapped = vm.get_volume_handle(&blank).unwrap().mapped().await / SLOT;
        assert!(mapped < 512, "an ext4 blank maps its metadata only: {mapped} slots");

        let spec = SlabVolumeSpec {
            name: "data-1".into(),
            size: 512 * SLOT,
            role: SlabRole::Data,
            tier: StorageTier::Hot,
            meta_bytes: None,
            placement: None,
            goldens: vec![SlabGolden {
                name: "pvc-ext4j-65536m".into(),
                source: blank,
                golden_name: None,
                clone: None,
                clones: vec![],
                template: true,
                secret: false,
                size: None,
                grow: None,
                owner: None,
            }],
        };
        let report = vm.compose_slab(spec).await.expect("a 64 GiB blank in a 32 MiB slab");
        assert_eq!(report.volumes[0].slots, mapped);
        println!("64 GiB ext4 blank: {mapped} slot(s) of {} KiB in the slab", SLOT / 1024);

        let node = open_composed(&mut vm, VolumeId(report.id)).await;
        let clone = node.get_volume(&node.find_volume("pvc-ext4j-65536m").await.unwrap()).unwrap();
        assert_eq!(clone.capacity_bytes(), declared);
        let fsck = crate::fs::ext4::check(&clone).await.expect("the clone is a whole filesystem");
        assert!(fsck.is_clean(), "{fsck:?}");
        let _ = std::fs::remove_file(&path);
    }
}
