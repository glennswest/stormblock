//! Building a raw image: lay out the partitions, then fill them.
//!
//! The order on disk is the order of the spec's sections — ESP, then pallets in
//! the order written, then raw partitions, then the slab — because allocation
//! is first-fit out of measured free runs and the builder fills them in that
//! sequence. It is worth being predictable here: an image is often read by
//! something that was told where to look.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::Serialize;
use uuid::Uuid;

use crate::drive::filedev::FileDevice;
use crate::drive::partition::PartitionDevice;
use crate::drive::slab::{auto_metadata_bytes, Slab, SlabFormat, SlabRole, DEFAULT_SLOT_SIZE};
use crate::drive::BlockDevice;
use crate::mgmt::config::parse_size;
use crate::pallet::format::{parse_member_kind, parse_pallet_kind, MemberKind, PalletKind};
use crate::pallet::manager::PublishSpec;
use crate::pallet::{
    BytesContent, Gpt, MemberSpec, PalletManager, PalletStore, PartitionView, PALLET_TYPE_GUID,
};
use crate::placement::topology::StorageTier;
use crate::raid::RaidArrayId;
use crate::volume::{CreateOptions, VolumeId, VolumeManager};

use super::{
    type_guid, EspSpec, GoldenSpec, ImageError, ImageSpec, MemberEntry, PalletEntry, Result,
    SlabPartition,
};

/// Partitions are 1 MiB aligned, as everywhere else.
const ALIGN: u64 = 1024 * 1024;
/// Room for the GPT at both ends plus the first alignment gap.
const GPT_OVERHEAD: u64 = 2 * ALIGN;
/// Default ESP when the spec does not say. Large enough for FAT32 with room.
const DEFAULT_ESP: u64 = 100 * ALIGN;
/// Slack added to an estimated pallet partition, so a manifest and its
/// alignment always fit inside the estimate.
const PALLET_SLACK: u64 = ALIGN;
const COPY_CHUNK: usize = 4 * 1024 * 1024;

/// What a build produced.
#[derive(Debug, Clone, Serialize)]
pub struct BuildReport {
    pub path: PathBuf,
    pub format: String,
    pub size_bytes: u64,
    pub block_size: u32,
    pub partitions: Vec<PartitionReport>,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct PartitionReport {
    pub index: usize,
    pub name: String,
    pub kind: String,
    pub start_bytes: u64,
    pub size_bytes: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pallet_id: Option<Uuid>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pallet_version: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub verified: Option<bool>,
    /// Volumes laid down in a slab partition: a golden and its first clone
    /// for every `[[slab.golden]]`.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub volumes: Vec<VolumeReport>,
}

/// A volume the build created in the slab.
#[derive(Debug, Clone, Serialize)]
pub struct VolumeReport {
    pub id: Uuid,
    pub name: String,
    pub size_bytes: u64,
    /// Bytes mapped to slab slots. A fresh clone maps exactly what its golden
    /// maps and shares every slot with it, so this is what the volume can
    /// read, not what it costs the slab.
    pub allocated_bytes: u64,
    /// The golden this volume was cloned from, when it is a clone.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub clone_of: Option<Uuid>,
    /// Sealed: what clones are taken from (#77). Every golden is.
    pub sealed: bool,
    /// The filesystem UUID the volume carries, when the build could read one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fs_uuid: Option<Uuid>,
    /// Its grow policy, when it has one (#691).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub grow: Option<crate::volume::metadata::GrowPolicy>,
    /// Who it belongs to, when the spec said (#670).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub owner: Option<crate::volume::metadata::Owner>,
}

/// Whether the path names a block device, as opposed to a file to create.
///
/// A path that does not exist is not one: the file build creates it.
async fn is_block_device(path: &std::path::Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::FileTypeExt;
        match tokio::fs::metadata(path).await {
            Ok(m) => m.file_type().is_block_device(),
            Err(_) => false,
        }
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        false
    }
}

/// Builds an image from a spec.
pub struct ImageBuilder {
    spec: ImageSpec,
    /// The engine holding any `volume:` goldens the spec names.
    engine: Option<String>,
    /// The blobs the spec's members name (#733), by `sha256:<hex>`, looked
    /// up and held by whoever runs the build: the engine's API.
    blobs: std::collections::BTreeMap<String, crate::blobs::source::BlobSource>,
    /// The sealed volumes the members and the ESP read (#737), by what the
    /// spec says (`volume`, `byte_len`), opened and held by the engine's API.
    volumes: std::collections::BTreeMap<(String, Option<u64>), crate::volume::source::VolumeSource>,
}

fn align_up(v: u64, a: u64) -> u64 {
    v.div_ceil(a) * a
}

fn size_of(s: &Option<String>) -> Result<Option<u64>> {
    match s.as_deref() {
        None => Ok(None),
        Some(v) if v.eq_ignore_ascii_case("rest") => Ok(None),
        Some(v) => parse_size(v).map(Some).map_err(ImageError::Spec),
    }
}

fn is_rest(s: &Option<String>) -> bool {
    s.as_deref().is_some_and(|v| v.eq_ignore_ascii_case("rest"))
}

async fn file_len(p: &Path) -> Result<u64> {
    Ok(tokio::fs::metadata(p).await?.len())
}

impl ImageBuilder {
    /// Where to find goldens the spec names as `volume:<name>`.
    ///
    /// Not part of the spec: the spec says *which* golden, the invocation says
    /// which engine holds it, so neither file pins the other.
    pub fn engine(mut self, engine: Option<String>) -> Self {
        self.engine = engine;
        self
    }

    pub fn new(spec: ImageSpec) -> Self {
        ImageBuilder {
            engine: None, spec, blobs: Default::default(), volumes: Default::default() }
    }

    /// The blobs the members name (#733), each held until the builder is
    /// dropped. A member naming a blob not given here fails the build.
    pub fn blobs(mut self, blobs: impl IntoIterator<Item = crate::blobs::source::BlobSource>) -> Self {
        self.blobs = blobs.into_iter().map(|b| (b.name(), b)).collect();
        self
    }

    fn blob(&self, m: &MemberEntry, digest: &str) -> Result<&crate::blobs::source::BlobSource> {
        let name = crate::blobs::format::parse_digest(digest)
            .map(|d| crate::blobs::format::digest_string(&d))
            .map_err(|e| ImageError::Spec(format!("member '{}': blob: {e}", m.name)))?;
        self.blobs.get(&name).ok_or_else(|| {
            ImageError::Spec(format!(
                "member '{}': blob {name} is not available here: only a build the engine runs \
                 (POST /api/v1/images) reads its blob store",
                m.name
            ))
        })
    }

    /// The sealed volumes the spec reads (#737), each held until the
    /// builder is dropped, keyed as [`ImageSpec::volume_sources`] gives them.
    /// A member or an ESP naming one not given here fails the build.
    pub fn volumes(
        mut self,
        volumes: impl IntoIterator<Item = ((String, Option<u64>), crate::volume::source::VolumeSource)>,
    ) -> Self {
        self.volumes = volumes.into_iter().collect();
        self
    }

    fn volume(&self, what: &str, v: &str, byte_len: Option<u64>) -> Result<&crate::volume::source::VolumeSource> {
        self.volumes.get(&(v.to_string(), byte_len)).ok_or_else(|| {
            ImageError::Spec(format!(
                "{what}: volume {v} is not available here: only a build the engine runs \
                 (POST /api/v1/images) reads its volumes"
            ))
        })
    }

    async fn member_len(&self, m: &MemberEntry) -> Result<u64> {
        match (&m.blob, &m.volume) {
            (Some(d), _) => Ok(self.blob(m, d)?.len()),
            (None, Some(v)) => Ok(self.volume(&format!("member '{}'", m.name), v, m.byte_len)?.len()),
            (None, None) => member_len(m).await,
        }
    }

    async fn member_spec(&self, m: &MemberEntry) -> Result<MemberSpec> {
        let kind = m.kind.as_deref().map(parse_member_kind).unwrap_or(MemberKind::Raw);
        let content: Arc<dyn crate::pallet::MemberContent> = match (&m.blob, &m.volume) {
            (Some(d), _) => Arc::new(self.blob(m, d)?.clone()),
            (None, Some(v)) => Arc::new(self.volume(&format!("member '{}'", m.name), v, m.byte_len)?.clone()),
            (None, None) => return member_spec(m).await,
        };
        Ok(MemberSpec::new(m.name.to_string(), m.role.to_string(), kind, content))
    }

    pub fn spec(&self) -> &ImageSpec {
        &self.spec
    }

    /// How big the image has to be, when the spec does not say.
    ///
    /// Every estimate here is an upper bound: a pallet partition is sized from
    /// its members' bytes plus slack, and the real layout is never larger. An
    /// image that turns out roomier than it needed costs nothing on a sparse
    /// file, whereas one that turns out too small costs the whole build.
    pub async fn estimated_size(&self) -> Result<u64> {
        let mut total = GPT_OVERHEAD;
        total += align_up(self.esp_size().await?.unwrap_or(0), ALIGN);
        for p in &self.spec.pallets {
            total += align_up(self.pallet_size(p).await?, ALIGN);
        }
        for r in &self.spec.partitions {
            let size = match size_of(&r.size)? {
                Some(s) => s,
                None => match &r.from_file {
                    Some(f) => file_len(f).await?,
                    None => {
                        return Err(ImageError::Spec(format!(
                            "partition '{}' has neither a size nor a file to take one from",
                            r.name
                        )))
                    }
                },
            };
            total += align_up(size, ALIGN);
        }
        if let Some(data) = &self.spec.data_slab {
            total += align_up(size_of(&data.size)?.unwrap_or(64 * ALIGN), ALIGN);
        }
        if let Some(slab) = &self.spec.slab {
            total += align_up(size_of(&slab.size)?.unwrap_or(64 * ALIGN), ALIGN);
        }
        Ok(total)
    }

    async fn esp_size(&self) -> Result<Option<u64>> {
        let Some(esp) = &self.spec.esp else { return Ok(None) };
        if let Some(s) = size_of(&esp.size)? {
            return Ok(Some(s));
        }
        if let Some(img) = &esp.from_image {
            return Ok(Some(file_len(img).await?));
        }
        if let Some(v) = &esp.from_volume {
            return Ok(Some(self.volume("esp", v, esp.byte_len)?.len()));
        }
        Ok(Some(DEFAULT_ESP))
    }

    async fn pallet_size(&self, p: &PalletEntry) -> Result<u64> {
        if let Some(s) = size_of(&p.size)? {
            return Ok(s);
        }
        if let Some(src) = &p.from_image {
            // Whatever is in there, plus the table it needs at the front.
            return Ok(align_up(file_len(src).await?, ALIGN).min(file_len(src).await?) + PALLET_SLACK);
        }
        let mut bytes = 0u64;
        for m in &p.members {
            bytes += align_up(self.member_len(m).await?, 4096);
        }
        Ok(bytes + PALLET_SLACK)
    }

    /// Build the raw image at `out`.
    pub async fn build(&self, out: &Path) -> Result<BuildReport> {
        // Again here: a spec can be made in code as well as parsed.
        self.spec.check()?;
        let declared = size_of(&self.spec.size)?;
        let rest_count = self.count_rest();
        if rest_count > 1 {
            return Err(ImageError::Spec(
                "only one partition can take the `rest` of an image".into(),
            ));
        }
        if rest_count == 1 && declared.is_none() {
            return Err(ImageError::Spec(
                "a partition asks for the `rest` of the image, but the image has no `size` — \
                 there is no rest to take"
                    .into(),
            ));
        }
        let total = match declared {
            Some(s) => s,
            None => self.estimated_size().await?,
        };
        let need = self.estimated_size().await?;
        if rest_count == 0 && total < need {
            return Err(ImageError::TooSmall { need, have: total });
        }

        // Building onto a block device writes the disk in place. That is the
        // point of it: the device can be a drive an appliance exported over
        // NVMe/TCP, so the image lands on the machine that will serve it and
        // there is never a 32 GB file to copy afterwards. It also means the
        // two paths below must not be confused — unlinking a device node
        // deletes the *node*, and the next open silently creates a regular
        // file in /dev, which builds happily and serves nothing.
        let out_str = out
            .to_str()
            .ok_or_else(|| ImageError::Spec("output path is not UTF-8".into()))?;
        let total = align_up(total, ALIGN);
        let is_block_device = is_block_device(out).await;

        let device: Arc<dyn BlockDevice> = if is_block_device {
            // Its size is the device's and cannot be changed, so this is a
            // check rather than an extend. It is left as it is found: whatever
            // the image does not write stays, which for a device straight from
            // an appliance is zeros, and for a device with a previous life is
            // that life. Nothing reads outside the partitions the new GPT
            // declares, but a byte-for-byte reproducible image wants a device
            // nobody has written yet.
            // O_DIRECT, as the drive it is (#140).
            let dev = crate::drive::open_path(out_str, false).await?;
            let have = dev.capacity_bytes();
            if have < total {
                return Err(ImageError::TooSmall { need: total, have });
            }
            dev
        } else {
            // A sparse file: an image is mostly holes until something fills
            // them, and a 32 GiB image should not cost 32 GiB to build.
            if let Some(parent) = out.parent() {
                if !parent.as_os_str().is_empty() {
                    tokio::fs::create_dir_all(parent).await?;
                }
            }
            if tokio::fs::try_exists(out).await.unwrap_or(false) {
                tokio::fs::remove_file(out).await?;
            }
            Arc::new(FileDevice::open_with_capacity(out_str, total).await?)
        };

        // A GPT is read in the medium's own block size. Firmware — and the
        // Linux partition code — look for the header at LBA 1, which is one
        // *block* in, so a table written for 512-byte sectors onto a device
        // that presents 4096 puts its header at byte 512 where nothing looks:
        // no GPT is found, no partitions appear, and an image whose ESP is
        // perfectly intact is unbootable. That is stormcos#31, and it cost a
        // machine that attached its image and then reported having no ESP.
        //
        // So the default follows the device rather than a constant. A spec may
        // still name a size explicitly — an image built for media the builder
        // is not writing to has a legitimate reason to — but it is told when
        // that disagrees with what it is being written onto.
        let lba = match self.spec.block_size {
            Some(explicit) if explicit != device.block_size() => {
                tracing::warn!(
                    "image spec asks for a {explicit}-byte GPT on a device presenting \
                     {}-byte blocks: the header will be written at byte {explicit} and \
                     a reader of this device will look at byte {}, find nothing, and \
                     conclude the disk has no partition table",
                    device.block_size(),
                    device.block_size(),
                );
                explicit
            }
            Some(explicit) => explicit,
            None => device.block_size(),
        };

        let mut gpt = Gpt::create_with_lba(&device, lba);
        gpt.write(&device).await?;

        let mut report = BuildReport {
            path: out.to_path_buf(),
            format: "raw".into(),
            size_bytes: total,
            block_size: lba,
            partitions: Vec::new(),
        };

        // 1. The ESP first: firmware looks for it, and it is the floor.
        if let Some(esp) = self.spec.esp.clone() {
            let size = align_up(self.esp_size().await?.unwrap_or(DEFAULT_ESP), ALIGN);
            let slot = gpt.allocate(
                esp.label.as_deref().unwrap_or("EFI System"),
                type_guid::ESP,
                size,
                1, // required-partition
            )?;
            gpt.write(&device).await?;
            let start = gpt.entries[slot].start_bytes(lba);
            let len = gpt.entries[slot].size_bytes(lba);
            self.fill_esp(&device, start, len, &esp).await?;
            report.partitions.push(PartitionReport {
                index: slot,
                name: gpt.entries[slot].name.clone(),
                kind: "esp".into(),
                start_bytes: start,
                size_bytes: len,
                pallet_id: None,
                pallet_version: None,
                verified: None,
                volumes: Vec::new(),
            });
        }

        // 2. The pallets, in the order the spec lists them. Publishing into an
        //    image is the same operation as publishing onto a disk — same
        //    allocator, same verify-where-it-landed — so nothing here is a
        //    second implementation of it.
        if !self.spec.pallets.is_empty() {
            let mut store = PalletStore::default();
            store.add_drive(out.display().to_string(), device.clone());
            let mut sources: Vec<PathBuf> = Vec::new();
            for p in &self.spec.pallets {
                if let Some(src) = &p.from_image {
                    if !sources.contains(src) {
                        sources.push(src.clone());
                    }
                }
            }
            for src in &sources {
                let dev = crate::drive::open_path(
                    src.to_str()
                        .ok_or_else(|| ImageError::Spec("source path is not UTF-8".into()))?,
                    true,
                )
                .await?;
                store.add_drive(src.display().to_string(), dev);
            }
            let mgr = PalletManager::new(store);

            for entry in &self.spec.pallets {
                // `tries = 0` on a pallet nobody confirmed is a pallet that
                // is never a candidate: it builds and verifies and simply
                // never appears in the ladder (#57). Say so instead.
                if entry.tries == Some(0) && entry.successful != Some(true) {
                    return Err(ImageError::Spec(format!(
                        "pallet '{}': tries = 0 without successful = true is never booted; \
                         mark the proven fallback successful = true, or give it tries",
                        entry.name.as_deref().unwrap_or("(from_image)")
                    )));
                }
                let landed = match &entry.from_image {
                    Some(src) => self.copy_in(&mgr, entry, src).await?,
                    None => vec![self.publish_one(&mgr, entry).await?],
                };
                if entry.successful == Some(true) {
                    for id in &landed {
                        mgr.mark_successful(*id).await?;
                    }
                }
                for id in landed {
                    let loc = mgr.get(id).await?;
                    let verdict = mgr.verify(id).await?;
                    report.partitions.push(PartitionReport {
                        index: loc.entry_index,
                        name: loc.name.clone(),
                        kind: format!("pallet/{}", loc.kind),
                        start_bytes: loc.start_bytes,
                        size_bytes: loc.size_bytes,
                        pallet_id: Some(loc.id),
                        pallet_version: Some(loc.version),
                        verified: Some(verdict.ok),
                        volumes: Vec::new(),
                    });
                    if !verdict.ok {
                        return Err(ImageError::Other(format!(
                            "pallet '{}' did not verify in the image: {}",
                            loc.name,
                            verdict.reason.unwrap_or_else(|| "unknown".into())
                        )));
                    }
                }
            }
            // The pallet code owns the table while it is publishing; re-read it
            // before allocating anything else, or the entries it wrote would be
            // overwritten by a stale copy.
            gpt = Gpt::read(&device).await?;
        }

        // 3. Anything else the spec asks for, verbatim.
        for raw in &self.spec.partitions {
            let size = match size_of(&raw.size)? {
                Some(s) => s,
                None if is_rest(&raw.size) => gpt.largest_allocatable_bytes(),
                None => match &raw.from_file {
                    Some(f) => file_len(f).await?,
                    None => {
                        return Err(ImageError::Spec(format!(
                            "partition '{}' has neither a size nor a file",
                            raw.name
                        )))
                    }
                },
            };
            let ty = match raw.r#type.as_deref() {
                Some(t) => type_guid::parse(t)
                    .ok_or_else(|| ImageError::Spec(format!("unknown partition type '{t}'")))?,
                None => type_guid::LINUX,
            };
            let slot = gpt.allocate(&raw.name, ty, align_up(size, ALIGN), 0)?;
            gpt.write(&device).await?;
            let start = gpt.entries[slot].start_bytes(lba);
            let len = gpt.entries[slot].size_bytes(lba);
            if let Some(f) = &raw.from_file {
                copy_file_into(&device, start, len, f).await?;
            }
            report.partitions.push(PartitionReport {
                index: slot,
                name: raw.name.clone(),
                kind: "raw".into(),
                start_bytes: start,
                size_bytes: len,
                pallet_id: None,
                pallet_version: None,
                verified: None,
                volumes: Vec::new(),
            });
        }

        // 4. The mutable end — the data slab first, then the system slab.
        //
        //    That order is deliberate. The system slab is the half an image
        //    replaces, and it is the half that says `rest`; putting it last
        //    means growing it across a release does not move the partition
        //    holding the node's identity (#88).
        if let Some(data) = &self.spec.data_slab {
            if is_rest(&data.size) {
                return Err(ImageError::Spec(
                    "the data slab cannot take the `rest` of the image: it is allocated before                      the system slab, so `rest` would leave the system slab nothing. Give it an                      explicit size"
                        .into(),
                ));
            }
            if data.size.is_none() && self.spec.slab.is_some() {
                return Err(ImageError::Spec(
                    "[data_slab] needs an explicit `size` when the image also has a [slab] — an                      identity partition is not something to size by guess"
                        .into(),
                ));
            }
            let part = self
                .lay_slab(&device, &mut gpt, lba, data, SlabRole::Data)
                .await?;
            report.partitions.push(part);
        }
        if let Some(slab) = &self.spec.slab {
            let part = self
                .lay_slab(&device, &mut gpt, lba, slab, SlabRole::System)
                .await?;
            report.partitions.push(part);
        }

        device.flush().await?;
        Ok(report)
    }

    /// Allocate one slab partition, format it, and fill it with its goldens.
    ///
    /// Both slabs go through here: a data slab differs from a system slab in
    /// its GPT type GUID and the role byte in its header, and in nothing else.
    /// It is a slab, holding volumes, built by the same code — what the role
    /// buys is that a reinstall can tell the two apart from the disk rather
    /// than from a path someone typed (#88).
    async fn lay_slab(
        &self,
        device: &Arc<dyn BlockDevice>,
        gpt: &mut Gpt,
        lba: u32,
        slab: &SlabPartition,
        role: SlabRole,
    ) -> Result<PartitionReport> {
        let (type_guid, default_name, kind) = match role {
            SlabRole::System => (type_guid::SLAB, "stormblock", "slab"),
            SlabRole::Data => (type_guid::SLAB_DATA, "stormblock-data", "data-slab"),
        };
        let size = match size_of(&slab.size)? {
            Some(s) => align_up(s, ALIGN),
            None => gpt.largest_allocatable_bytes(),
        };
        if size == 0 {
            return Err(ImageError::Spec(format!(
                "no room left for the {kind}; give the image a larger `size`"
            )));
        }
        let name = slab.name.clone().unwrap_or_else(|| default_name.to_string());
        let slot = gpt.allocate(&name, type_guid, size, 0)?;
        gpt.write(device).await?;
        let start = gpt.entries[slot].start_bytes(lba);
        let len = gpt.entries[slot].size_bytes(lba);
        let part = Arc::new(PartitionDevice::new(device.clone(), start, len)?);
        let tier = slab
            .tier
            .as_deref()
            .map(parse_tier)
            .transpose()?
            .unwrap_or(StorageTier::Hot);
        let slot_size = slab.slot_size.unwrap_or(DEFAULT_SLOT_SIZE);
        // The slab keeps its own volumes.dat: an image has no filesystem
        // to keep one in, and a slab whose contents are only described
        // somewhere else is a slab that boots to "no volume metadata".
        //
        // For the data slab this is not a convenience but the whole point:
        // its record of itself has to survive the system slab being replaced,
        // so it cannot be kept in the system slab's copy.
        let meta_bytes = match size_of(&slab.meta_size)? {
            Some(b) => b,
            None => auto_metadata_bytes(len, slot_size),
        };
        let formatted = Slab::format_with(
            part,
            SlabFormat::new(slot_size, tier)
                .with_metadata(meta_bytes)
                .with_role(role),
        )
        .await?;
        let volumes = self.fill_slab(device, formatted, &slab.goldens, role).await?;
        Ok(PartitionReport {
            index: slot,
            name,
            kind: kind.into(),
            start_bytes: start,
            size_bytes: len,
            pallet_id: None,
            pallet_version: None,
            verified: None,
            volumes,
        })
    }

    /// Lay the goldens into the freshly formatted slab, take the first clone
    /// of each, and leave the slab describing itself.
    ///
    /// The clones are what the node runs from; a golden is never used
    /// directly. That is what makes the upgrade story work — publishing a new
    /// system pallet beside the old one and taking a first clone is the whole
    /// of it, and the previous clone is still there because nothing was
    /// overwritten (#62).
    async fn fill_slab(
        &self,
        device: &Arc<dyn BlockDevice>,
        slab: Slab,
        goldens: &[GoldenSpec],
        role: SlabRole,
    ) -> Result<Vec<VolumeReport>> {
        let slab_id = slab.slab_id();
        let slot_size = slab.slot_size();
        let free_bytes = slab.free_slots() * slot_size;

        let mut mgr = VolumeManager::new(slot_size);
        mgr.attach_slab(RaidArrayId(Uuid::new_v4()), slab)
            .await
            .map_err(|e| ImageError::Other(format!("attach slab: {e}")))?;
        mgr.persist_to_slab(slab_id);

        let mut pallets: Option<PalletStore> = None;
        let mut taken: HashSet<String> = HashSet::new();
        // Each golden and its clones, in the order the spec gives them.
        let mut pairs: Vec<(VolumeId, Vec<VolumeId>)> = Vec::new();
        let mut need = 0u64;

        for g in goldens {
            let golden_name = g
                .golden_name
                .clone()
                .unwrap_or_else(|| format!("{}.golden", g.name));
            // The first clone, then every name `clones` lists (#124): each a
            // CoW clone of its own, stamped with its own identity.
            let clone_names: Vec<String> =
                std::iter::once(g.clone.clone().unwrap_or_else(|| g.name.clone())).chain(g.clones.iter().cloned()).collect();
            for n in std::iter::once(&golden_name).chain(clone_names.iter()) {
                if !taken.insert(n.clone()) {
                    return Err(ImageError::Spec(format!(
                        "two volumes in the slab would both be called '{n}'; a boot resolves a \
                         volume by name, so the names have to be distinct"
                    )));
                }
            }

            let mut source = self.golden_source(device, g, &mut pallets).await?;
            let content = source.byte_len();
            let size = match size_of(&g.size)? {
                Some(s) => s,
                None => align_up(content, slot_size),
            };
            if size < content {
                return Err(ImageError::Spec(format!(
                    "golden '{}' is {content} bytes and its `size` is {size}",
                    g.name
                )));
            }
            need += align_up(content, slot_size);
            if need > free_bytes {
                return Err(ImageError::TooSmall { need, have: free_bytes });
            }

            // In the role of the slab being filled. `PlacementPolicy::default()`
            // is `SlabRole::System`, and this manager has exactly one slab
            // attached — so filling a data slab asked the allocator for a
            // system slab, found none, and failed with "no space: no system
            // slab apart from 0 domain(s)" on the first golden. The clone
            // inherits the golden's role, so setting it here is enough.
            let golden_id = mgr
                .create_volume_with(
                    &golden_name,
                    size,
                    CreateOptions::default().in_role(role),
                )
                .await
                .map_err(|e| ImageError::Other(format!("create golden '{golden_name}': {e}")))?;
            let vol = mgr
                .get_volume(&golden_id)
                .ok_or_else(|| ImageError::Other("golden vanished after create".into()))?;

            // Refuse a filesystem whose blocks are smaller than the sectors it
            // will be read through. This is caught here because it cannot be
            // caught anywhere useful later: the image builds, the pallets
            // verify, the volume attaches, and the kernel refuses the mount at
            // boot with "bad block size" (#40).
            if let Some(fs_block) = source.ext4_block_size().await? {
                let sector = vol.block_size();
                if fs_block < sector {
                    return Err(ImageError::Spec(format!(
                        "golden '{}' is an ext4 filesystem with {fs_block}-byte blocks, and the \
                         volume it goes in has {sector}-byte sectors — the kernel will refuse to \
                         mount it. Rebuild the golden with `mkfs.ext4 -b {sector}`",
                        g.name
                    )));
                }
            }

            source.write_into(&vol, slot_size as usize).await?;
            vol.flush().await?;

            // A golden arrives sealed (#77): what the build lays down is what
            // clones are taken from, and the first pod that wants one must
            // not be the thing that makes it cloneable. The filesystem on it
            // is read into the record here, so a clone can be stamped.
            let fs = crate::fs::disk::probe(&vol).await;
            drop(vol);
            mgr.seal_volume(golden_id, fs.clone())
                .await
                .map_err(|e| ImageError::Other(format!("seal golden '{golden_name}': {e}")))?;

            // A blank travels as a blank. The image already knows which these
            // are; recording it on the volume is what lets a node attaching
            // the slab derive its templates instead of needing a registry
            // that a netbooted node has nowhere to keep (#100).
            if g.template {
                mgr.mark_template(golden_id);
            }

            // A grow policy goes on the golden, before any clone is taken:
            // every clone inherits it, the image's own and each node's
            // (#691, #690).
            if let Some(grow) = &g.grow {
                let policy = grow.policy().map_err(|e| ImageError::Spec(format!("golden '{}': grow: {e}", g.name)))?;
                mgr.set_grow_policy(golden_id, Some(policy))
                    .map_err(|e| ImageError::Other(format!("grow policy on '{golden_name}': {e}")))?;
            }

            // A stamped clone copies on write what its stamp touches: the
            // superblock's slot for ext4, both GPT copies' for a disk.
            if let Some(f) = &fs {
                let per = if f.kind == "ext4" { 1 } else { 2 };
                need += per * slot_size * clone_names.len() as u64;
                if need > free_bytes {
                    return Err(ImageError::TooSmall { need, have: free_bytes });
                }
            }
            let owner = match &g.owner {
                Some(o) => Some(o.owner().map_err(|e| ImageError::Spec(format!("golden '{}': owner: {e}", g.name)))?),
                None => None,
            };
            let mut clones = Vec::with_capacity(clone_names.len());
            for clone_name in &clone_names {
                let clone_id = mgr
                    .create_snapshot(golden_id, clone_name)
                    .await
                    .map_err(|e| ImageError::Other(format!("clone '{clone_name}': {e}")))?;
                // Born claimed (#670): the clone is the service's from the
                // build on, on every node that takes the image.
                if owner.is_some() {
                    mgr.set_owner(clone_id, owner.clone())
                        .await
                        .map_err(|e| ImageError::Other(format!("owner of clone '{clone_name}': {e}")))?;
                }
                if g.secret {
                    mgr.mark_secret(clone_id).map_err(|e| ImageError::Other(format!("clone '{clone_name}': {e}")))?;
                }
                // A clone is a filesystem — or a disk — of its own: two live ones
                // must never claim one identity, and the golden's is the one
                // every clone would otherwise carry (#76).
                if let Some(f) = &fs {
                    let dev = mgr
                        .get_volume(&clone_id)
                        .ok_or_else(|| ImageError::Other("clone vanished after create".into()))?;
                    let fresh = if f.kind == "ext4" {
                        let u = Uuid::new_v4();
                        crate::fs::ext4::stamp_uuid(&dev, u, false)
                            .await
                            .map_err(|e| ImageError::Other(format!("stamp clone '{clone_name}': {e}")))?;
                        Some(u)
                    } else {
                        crate::fs::disk::stamp(&dev, f)
                            .await
                            .map_err(|e| ImageError::Other(format!("stamp clone '{clone_name}': {e}")))?
                    };
                    drop(dev);
                    if let Some(u) = fresh {
                        mgr.set_fs_uuid(clone_id, u)
                            .await
                            .map_err(|e| ImageError::Other(format!("record clone '{clone_name}': {e}")))?;
                    }
                }
                clones.push(clone_id);
            }
            pairs.push((golden_id, clones));
        }

        // Everything an image build lays is the release's (#349): an install
        // drops what the next release no longer names.
        mgr.mark_all(crate::volume::metadata::Origin::Release);
        // Write volumes.dat into the slab. A failure here is the build's, not
        // a warning in a log: an image whose slab cannot say what is in it is
        // an image that drops to a shell.
        mgr.persist_checked()
            .await
            .map_err(|e| ImageError::Other(format!("slab metadata: {e}")))?;

        let clone_of: std::collections::HashMap<VolumeId, VolumeId> =
            pairs.iter().flat_map(|(g, cs)| cs.iter().map(move |c| (*c, *g))).collect();
        let order: Vec<VolumeId> =
            pairs.iter().flat_map(|(g, cs)| std::iter::once(*g).chain(cs.iter().copied())).collect();
        let listed = mgr.list_volumes().await;
        let mut out = Vec::with_capacity(listed.len());
        for id in order {
            if let Some((_, name, size, _)) = listed.iter().find(|(i, ..)| *i == id) {
                // What the field says: bytes mapped to slab slots. The
                // listing's `allocated` is what a volume costs (5e4e5d3), and
                // a golden and its first clone share every slot, so each cost
                // 0 there and the report said nothing landed (#120).
                let mapped = match mgr.get_volume_handle(&id) {
                    Some(h) => h.mapped().await,
                    None => 0,
                };
                out.push(VolumeReport {
                    id: id.0,
                    name: name.clone(),
                    size_bytes: *size,
                    allocated_bytes: mapped,
                    clone_of: clone_of.get(&id).map(|g| g.0),
                    sealed: mgr.is_sealed(&id),
                    fs_uuid: mgr.fs_info(&id).and_then(|f| f.uuid),
                    grow: mgr.grow_policy(&id),
                    owner: mgr.owner(&id).cloned(),
                });
            }
        }
        Ok(out)
    }

    /// Where a golden's content comes from: a file, or a member of a pallet
    /// this image already carries.
    async fn golden_source(
        &self,
        device: &Arc<dyn BlockDevice>,
        g: &GoldenSpec,
        pallets: &mut Option<PalletStore>,
    ) -> Result<GoldenSource> {
        let from = match (&g.file, &g.from) {
            (Some(f), _) => return GoldenSource::open_file(f).await,
            (None, Some(from)) => from.clone(),
            (None, None) => {
                return Err(ImageError::Spec(format!(
                    "golden '{}' has neither `from` nor `file`",
                    g.name
                )))
            }
        };

        if let Some(name) = from.strip_prefix("volume:") {
            let engine = self.engine.as_deref().ok_or_else(|| {
                ImageError::Spec(format!(
                    "golden '{}' is `volume:{name}`, but no engine was given. \
                     Pass --engine, or set STORMBLOCK_ENGINE.",
                    g.name
                ))
            })?;
            return GoldenSource::open_volume(engine, name).await;
        }

        let Some(rest) = from.strip_prefix("pallet:") else {
            return GoldenSource::open_file(Path::new(&from)).await;
        };
        let (pallet_ref, member_name) = rest.split_once('/').ok_or_else(|| {
            ImageError::Spec(format!(
                "golden '{}': `{from}` should be pallet:<pallet>/<member>",
                g.name
            ))
        })?;

        if pallets.is_none() {
            let mut store = PalletStore::default();
            store.add_drive("image".to_string(), device.clone());
            *pallets = Some(store);
        }
        let store = pallets.as_ref().expect("just filled");
        let found = store.scan().await;
        let by_id = Uuid::parse_str(pallet_ref).ok();
        let mut matching: Vec<_> = found
            .into_iter()
            .filter(|p| match by_id {
                Some(id) => p.id == id,
                None => p.name == pallet_ref,
            })
            .collect();
        // Several versions of a name: the newest is the one a fresh image
        // means, and it is also the one selection would boot.
        matching.sort_by_key(|p| std::cmp::Reverse(p.version));
        let loc = matching.into_iter().next().ok_or_else(|| {
            ImageError::Spec(format!(
                "golden '{}': no pallet '{pallet_ref}' in this image",
                g.name
            ))
        })?;
        let view = store.view(&loc)?;
        let pallet = store.open(&loc).await?;
        let member = pallet.find(member_name).map_err(|_| {
            ImageError::Spec(format!(
                "golden '{}': pallet '{}' has no member '{member_name}'",
                g.name, loc.name
            ))
        })?;
        Ok(GoldenSource::Member { pallet: Box::new(pallet), view, member })
    }

    fn count_rest(&self) -> usize {
        let mut n = 0;
        if self.spec.esp.as_ref().is_some_and(|e| is_rest(&e.size)) {
            n += 1;
        }
        n += self.spec.pallets.iter().filter(|p| is_rest(&p.size)).count();
        n += self.spec.partitions.iter().filter(|p| is_rest(&p.size)).count();
        if self.spec.slab.as_ref().is_some_and(|s| is_rest(&s.size)) {
            n += 1;
        }
        if self.spec.data_slab.as_ref().is_some_and(|s| is_rest(&s.size)) {
            n += 1;
        }
        n
    }

    async fn fill_esp(
        &self,
        device: &Arc<dyn BlockDevice>,
        start: u64,
        len: u64,
        esp: &EspSpec,
    ) -> Result<()> {
        if let Some(v) = &esp.from_volume {
            return copy_volume_into(device, start, len, self.volume("esp", v, esp.byte_len)?).await;
        }
        match (&esp.from_image, &esp.from_dir) {
            (Some(img), _) => copy_file_into(device, start, len, img).await,
            (None, Some(dir)) => {
                let part = Arc::new(PartitionDevice::new(device.clone(), start, len)?);
                super::fat::format_from_dir(part, dir, esp.label.as_deref().unwrap_or("EFI")).await
            }
            // An empty, formatted ESP is still useful: something else fills it.
            (None, None) => {
                let part = Arc::new(PartitionDevice::new(device.clone(), start, len)?);
                super::fat::format(part, esp.label.as_deref().unwrap_or("EFI")).await
            }
        }
    }

    async fn publish_one(&self, mgr: &PalletManager, entry: &PalletEntry) -> Result<Uuid> {
        let name = entry
            .name
            .clone()
            .ok_or_else(|| ImageError::Spec("a composed pallet needs a `name`".into()))?;
        let mut spec = PublishSpec::new(
            name,
            entry.kind.as_deref().map(parse_pallet_kind).unwrap_or(PalletKind::Unspecified),
        );
        spec.version = entry.version;
        spec.version_label = entry.version_label.clone().unwrap_or_default();
        spec.drive = Some(0);
        spec.size_bytes = size_of(&entry.size)?;
        spec.priority = entry.priority;
        spec.read_only = entry.read_only.unwrap_or(true);
        spec.sealed = entry.sealed.unwrap_or(true);
        if let Some(t) = entry.tries {
            spec.tries = t;
        }
        for m in &entry.members {
            spec.members.push(self.member_spec(m).await?);
        }
        if spec.members.is_empty() {
            return Err(ImageError::Spec(format!(
                "pallet '{}' has no members and no `from_image`",
                spec.name
            )));
        }
        Ok(mgr.publish(spec).await?.id)
    }

    async fn copy_in(
        &self,
        mgr: &PalletManager,
        entry: &PalletEntry,
        src: &Path,
    ) -> Result<Vec<Uuid>> {
        let src_index = mgr.store().drive_index_of(&src.display().to_string())?;
        let found = mgr.store().scan_drive(src_index).await?;
        let wanted: Vec<_> = match &entry.id {
            Some(id) => {
                let id = Uuid::parse_str(id)
                    .map_err(|_| ImageError::Spec(format!("'{id}' is not a pallet UUID")))?;
                found.into_iter().filter(|p| p.id == id).collect()
            }
            None => found,
        };
        if wanted.is_empty() {
            return Err(ImageError::Spec(format!(
                "no matching pallet in {}",
                src.display()
            )));
        }
        let mut out = Vec::new();
        for loc in wanted {
            if !loc.is_readable() {
                return Err(ImageError::Other(format!(
                    "pallet {} in {} does not parse; it will not be copied into an image",
                    loc.id,
                    src.display()
                )));
            }
            out.push(mgr.copy_pallet(loc.id, 0).await?.id);
        }
        Ok(out)
    }
}

/// Content for a golden volume, wherever it comes from.
enum GoldenSource {
    File { file: tokio::fs::File, len: u64 },
    /// A qcow2, a VMDK or the VMDK inside an OVA: a cloud image or a VM
    /// export, laid in as the raw disk it describes.
    Decoded(crate::image::import::Source),
    Member {
        pallet: Box<crate::pallet::Pallet>,
        view: PartitionView,
        member: crate::pallet::format::Member,
    },
    /// A sealed volume on an engine, read over NVMe/TCP.
    ///
    /// The golden is the volume. Nothing is exported to a file, converted, or
    /// copied onto the build box to get an image out of it — the bytes are
    /// read from the thing that already holds them, which is also the thing a
    /// release will eventually compose over rather than copy.
    Volume {
        dev: std::sync::Arc<dyn crate::drive::BlockDevice>,
        len: u64,
        /// Withdrawn when the build finishes. An export left behind is a
        /// volume served to the network that nobody is using. Held, never
        /// read: its drop withdraws the export.
        _export: Option<VolumeExport>,
    },
}

/// An export opened so the build could read a volume, and the engine that owns
/// it, so it can be withdrawn again.
pub struct VolumeExport {
    engine: String,
    id: String,
}

impl Drop for VolumeExport {
    fn drop(&mut self) {
        // Best effort, and deliberately not async: this runs when the source
        // is dropped, including on the failure path, and an export surviving a
        // failed build is worse than a slow one.
        let (engine, id) = (self.engine.clone(), self.id.clone());
        tokio::task::spawn(async move {
            let client = match crate::http::Client::builder()
                .timeout(std::time::Duration::from_secs(10))
                .bearer(crate::mgmt::auth::token_for(&engine))
                .build()
            {
                Ok(c) => c,
                Err(_) => return,
            };
            let url = format!("{}/api/v1/exports/{}", engine.trim_end_matches('/'), id);
            // Cleanup, best effort: a DELETE of an export is safe to repeat
            // (a second answers 404), so it gets a short retry (#359).
            let _ = client.delete(&url).send_retried(crate::retry::Policy::QUICK).await;
        });
    }
}

impl GoldenSource {
    /// Open a sealed volume on an engine and read it as a golden.
    ///
    /// The volume is exported over NVMe/TCP for the length of the build and
    /// withdrawn afterwards. Nothing is written to the build box: the golden
    /// stays the single artefact, on the appliance, where a release will
    /// eventually compose over it instead of copying it at all.
    async fn open_volume(engine: &str, name: &str) -> Result<GoldenSource> {
        let base = engine.trim_end_matches('/');
        let base = if base.contains("://") { base.to_string() } else { format!("http://{base}") };
        // A build reads a golden off an appliance, which wants a credential:
        // `$STORMBLOCK_API_TOKEN` on a build box, or the appliance's own
        // token file when the build runs on it (#107).
        let client = crate::http::Client::builder()
            .timeout(std::time::Duration::from_secs(30))
            .bearer(crate::mgmt::auth::token_for(&base))
            .build()
            .map_err(|e| ImageError::Spec(format!("{e}")))?;

        let spec_err = |e: String| ImageError::Spec(e);

        // Resolve the name. Named, not addressed: a spec says which golden it
        // wants and the invocation says which engine holds it, so neither
        // pins the other.
        let list = client
            .get(format!("{base}/api/v1/volumes"))
            .send()
            .await
            .map_err(|e| spec_err(format!("asking {base} for volumes: {e}")))?
            .text()
            .await
            .map_err(|e| spec_err(format!("reading the volume list: {e}")))?;
        let list: serde_json::Value =
            serde_json::from_str(&list).map_err(|e| spec_err(format!("volume list: {e}")))?;
        let vol = list
            .get("items")
            .and_then(|i| i.as_array())
            .and_then(|items| {
                items.iter().find(|v| v.get("name").and_then(|n| n.as_str()) == Some(name))
            })
            .ok_or_else(|| spec_err(format!("no volume named {name} on {base}")))?;
        let id = vol
            .get("id")
            .and_then(|i| i.as_str())
            .ok_or_else(|| spec_err(format!("volume {name} has no id")))?
            .to_string();
        let len = vol
            .get("virtual_size_bytes")
            .and_then(|v| v.as_u64())
            .ok_or_else(|| spec_err(format!("volume {name} has no size")))?;

        // Exported to this process alone, from a subsystem of its own, and
        // behind a secret: a golden is never on the shared subsystem where
        // every host would see it (#210).
        // A name of its own where the machine has none: two builds with one
        // name would share one host's keys (#822).
        let host_nqn = match crate::drive::nvmeof_dev::named_host_nqn() {
            Some(n) => n.to_string(),
            None => format!("nqn.2024.io.stormblock:build-{}", uuid::Uuid::new_v4()),
        };
        let body = serde_json::json!({
            "volume_id": id,
            "protocol": "nvmeof",
            "host_nqn": host_nqn,
            "dhchap": true,
            "tls": true,
        });
        let resp = client
            .post(format!("{base}/api/v1/exports"))
            .json(&body)
            .send()
            .await
            .map_err(|e| spec_err(format!("exporting {name}: {e}")))?;
        let status = resp.status();
        let text = resp.text().await.unwrap_or_default();
        if !status.is_success() {
            return Err(spec_err(format!("exporting {name}: {status}: {text}")));
        }
        let export: serde_json::Value =
            serde_json::from_str(&text).map_err(|e| spec_err(format!("export reply: {e}")))?;
        let export_id = export
            .get("id")
            .and_then(|i| i.as_str())
            .ok_or_else(|| spec_err("export reply carried no id".to_string()))?
            .to_string();
        let nqn = export
            .get("nqn")
            .and_then(|n| n.as_str())
            .ok_or_else(|| spec_err("export reply carried no nqn".to_string()))?;
        let nsid = export.get("nsid").and_then(|n| n.as_u64()).unwrap_or(1) as u32;
        let port = export.get("port").and_then(|n| n.as_u64()).unwrap_or(4420) as u16;

        let host = base
            .split("://")
            .nth(1)
            .and_then(|h| h.split(':').next())
            .ok_or_else(|| spec_err(format!("cannot tell the host from {base}")))?;

        let mut spec = crate::drive::nvmeof_dev::NvmeTcpSpec {
            addr: format!("{host}:{port}"),
            nqn: nqn.to_string(),
            nsid,
            host_nqn: Some(host_nqn.clone()),
            ..Default::default()
        };
        let key = |name: &str| export.get(name).and_then(|s| s.as_str()).map(str::to_string);
        crate::mgmt::nvme_creds::Keys { dhchap_secret: key("dhchap_secret"), tls_psk: key("tls_psk") }
            .apply(&mut spec)
            .map_err(|e| spec_err(format!("export reply: {e}")))?;
        let dev = crate::drive::nvmeof_dev::NvmeofDevice::connect(&spec)
            .await
            .map_err(|e| spec_err(format!("attaching {name} over {}: {e}", spec.addr)))?;

        Ok(GoldenSource::Volume {
            dev: std::sync::Arc::new(dev),
            len,
            _export: Some(VolumeExport { engine: base, id: export_id }),
        })
    }

    async fn open_file(path: &Path) -> Result<GoldenSource> {
        match crate::image::decode::detect_file(path).await {
            Ok(crate::image::decode::SourceFormat::Raw) | Err(_) => {}
            Ok(fmt) => {
                let (src, _) = crate::image::import::open_source(path, Some(&fmt.to_string()))
                    .await
                    .map_err(|e| ImageError::Spec(format!("golden content {}: {e}", path.display())))?;
                return Ok(GoldenSource::Decoded(src));
            }
        }
        let len = file_len(path).await?;
        let file = tokio::fs::File::open(path).await.map_err(|e| {
            ImageError::Spec(format!("golden content {}: {e}", path.display()))
        })?;
        Ok(GoldenSource::File { file, len })
    }

    fn byte_len(&self) -> u64 {
        match self {
            GoldenSource::File { len, .. } => *len,
            GoldenSource::Decoded(src) => src.virtual_size(),
            GoldenSource::Member { member, .. } => member.byte_len,
            GoldenSource::Volume { len, .. } => *len,
        }
    }

    async fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> Result<()> {
        match self {
            GoldenSource::File { file, .. } => {
                use tokio::io::{AsyncReadExt, AsyncSeekExt};
                // Seek rather than assume the caller reads in order: the block
                // size is probed from the front before the copy walks the
                // whole thing, and a source that is only correct when read
                // sequentially is a trap for the next caller.
                file.seek(std::io::SeekFrom::Start(offset)).await?;
                file.read_exact(buf).await?;
                Ok(())
            }
            GoldenSource::Decoded(src) => src
                .read_at(offset, buf)
                .await
                .map_err(|e| ImageError::Other(format!("decoding golden content: {e}"))),
            GoldenSource::Volume { dev, .. } => {
                let mut done = 0usize;
                while done < buf.len() {
                    let n = dev
                        .read_uncached(offset + done as u64, &mut buf[done..])
                        .await
                        .map_err(|e| ImageError::Spec(format!("reading golden volume: {e}")))?;
                    if n == 0 {
                        return Err(ImageError::Spec(
                            "golden volume returned a short read".to_string(),
                        ));
                    }
                    done += n;
                }
                Ok(())
            }
            GoldenSource::Member { pallet, view, member } => {
                pallet.read_member(member, view, offset, buf).await?;
                Ok(())
            }
        }
    }

    /// The ext4 block size of this content, if it is an ext4 filesystem.
    ///
    /// A golden is usually a filesystem image built somewhere else, by a
    /// `mke2fs` that sized its blocks for the *file* it was writing into: a
    /// 64 MB file reads as 512-byte sectors, so the size class picks 1024-byte
    /// blocks. Land that in a volume whose logical sector is 4096 and the
    /// kernel refuses the mount outright — `EXT4-fs: bad block size 1024` —
    /// after the image has been built, shipped and booted (#40).
    async fn ext4_block_size(&mut self) -> Result<Option<u32>> {
        // Superblock at byte 1024: magic 0xEF53 at +0x38, s_log_block_size at
        // +0x18, and the block size is 1024 << that.
        const SB_OFF: u64 = 1024;
        if self.byte_len() < SB_OFF + 0x40 {
            return Ok(None);
        }
        let mut sb = [0u8; 64];
        self.read_at(SB_OFF, &mut sb).await?;
        if u16::from_le_bytes([sb[0x38], sb[0x39]]) != 0xEF53 {
            return Ok(None);
        }
        let log = u32::from_le_bytes(sb[0x18..0x1C].try_into().unwrap());
        if log > 16 {
            return Ok(None);
        }
        Ok(Some(1024u32 << log))
    }

    /// Copy the content into a volume, skipping runs of zeros.
    ///
    /// A golden is a filesystem image and mostly holes; writing them would
    /// allocate a slab slot per hole and cost the image the thin provisioning
    /// it exists to have. Zero runs are measured a slot at a time, because a
    /// slot is the unit that would be allocated.
    async fn write_into(&mut self, vol: &Arc<dyn BlockDevice>, chunk: usize) -> Result<u64> {
        let len = self.byte_len();
        let chunk = chunk.clamp(4096, COPY_CHUNK);
        let mut buf = vec![0u8; chunk];
        let mut off = 0u64;
        let mut written = 0u64;
        while off < len {
            let take = ((len - off) as usize).min(chunk);
            // A decoded image knows which clusters it never wrote.
            if let GoldenSource::Decoded(src) = self {
                let may = src
                    .may_have_data(off, take as u64)
                    .await
                    .map_err(|e| ImageError::Other(format!("decoding golden content: {e}")))?;
                if !may {
                    off += take as u64;
                    continue;
                }
            }
            self.read_at(off, &mut buf[..take]).await?;
            if buf[..take].iter().any(|&b| b != 0) {
                crate::drive::write_exact(vol.as_ref(), off, &buf[..take])
                    .await.map_err(|e| ImageError::Other(format!("writing golden content at {off}: {e}")))?;
                written += take as u64;
            }
            off += take as u64;
        }
        Ok(written)
    }
}

fn parse_tier(s: &str) -> Result<StorageTier> {
    StorageTier::parse(s).ok_or_else(|| ImageError::Spec(format!("unknown tier '{s}'")))
}

async fn member_len(m: &MemberEntry) -> Result<u64> {
    match (&m.file, &m.text) {
        (Some(f), _) => file_len(f).await,
        (None, Some(t)) => Ok(t.len() as u64),
        (None, None) => Err(ImageError::Spec(format!(
            "member '{}' has none of `file`, `text`, `blob` or `volume`",
            m.name
        ))),
    }
}

async fn member_spec(m: &MemberEntry) -> Result<MemberSpec> {
    let kind = m.kind.as_deref().map(parse_member_kind).unwrap_or(MemberKind::Raw);
    match (&m.file, &m.text) {
        (Some(f), _) => Ok(crate::pallet::manager::file_member(
            m.name.to_string(),
            m.role.to_string(),
            kind,
            f.clone(),
        )
        .await?),
        (None, Some(t)) => Ok(MemberSpec::new(
            m.name.to_string(),
            m.role.to_string(),
            kind,
            Arc::new(BytesContent(t.clone().into_bytes())),
        )),
        (None, None) => Err(ImageError::Spec(format!(
            "member '{}' has none of `file`, `text`, `blob` or `volume`",
            m.name
        ))),
    }
}

/// Copy a file into a partition, refusing one that does not fit rather than
/// truncating it — a half-copied filesystem is worse than a failed build.
async fn copy_file_into(
    device: &Arc<dyn BlockDevice>,
    start: u64,
    len: u64,
    file: &Path,
) -> Result<()> {
    use tokio::io::AsyncReadExt;
    let size = file_len(file).await?;
    if size > len {
        return Err(ImageError::TooSmall { need: size, have: len });
    }
    let view = PartitionView::new(device.clone(), start, len);
    let mut f = tokio::fs::File::open(file).await?;
    let mut buf = vec![0u8; COPY_CHUNK];
    let mut off = 0u64;
    while off < size {
        let take = ((size - off) as usize).min(COPY_CHUNK);
        f.read_exact(&mut buf[..take]).await?;
        view.write_at(off, &buf[..take]).await?;
        off += take as u64;
    }
    view.flush().await?;
    Ok(())
}

/// Copy a sealed volume's first `src.len()` bytes into a partition (#737),
/// refusing one that does not fit, as [`copy_file_into`] does.
async fn copy_volume_into(
    device: &Arc<dyn BlockDevice>,
    start: u64,
    len: u64,
    src: &crate::volume::source::VolumeSource,
) -> Result<()> {
    let size = src.len();
    if size > len {
        return Err(ImageError::TooSmall { need: size, have: len });
    }
    let view = PartitionView::new(device.clone(), start, len);
    let mut buf = vec![0u8; COPY_CHUNK];
    let mut off = 0u64;
    while off < size {
        let take = ((size - off) as usize).min(COPY_CHUNK);
        src.read_exact_at(off, &mut buf[..take]).await.map_err(|e| ImageError::Other(e.to_string()))?;
        view.write_at(off, &buf[..take]).await?;
        off += take as u64;
    }
    view.flush().await?;
    Ok(())
}

/// Every pallet in an existing image, for tools that want to look before they
/// copy.
pub async fn pallets_in(image: &Path) -> Result<Vec<crate::pallet::PalletLocation>> {
    let dev = FileDevice::open(
        image
            .to_str()
            .ok_or_else(|| ImageError::Spec("path is not UTF-8".into()))?,
    )
    .await?;
    let mut store = PalletStore::default();
    store.add_drive(image.display().to_string(), Arc::new(dev));
    Ok(store.scan().await)
}

/// What a slab partition in an existing image holds, according to the slab
/// itself.
#[derive(Debug, Clone, Serialize)]
pub struct SlabContents {
    pub index: usize,
    pub name: String,
    pub start_bytes: u64,
    pub size_bytes: u64,
    pub slot_size: u64,
    pub total_slots: u64,
    pub free_slots: u64,
    /// False for a slab with nowhere to keep its own volumes.dat — the volume
    /// list is then empty because there is none to read, not because the slab
    /// is empty.
    pub self_describing: bool,
    /// `system` or `data` — what the slab is for, and therefore whether an
    /// install may reformat it (#88).
    pub role: String,
    pub volumes: Vec<VolumeReport>,
}

/// Every slab in an image, and the volumes each one says it holds.
pub async fn slabs_in(image: &Path) -> Result<Vec<SlabContents>> {
    let dev: Arc<dyn BlockDevice> = Arc::new(
        FileDevice::open(
            image
                .to_str()
                .ok_or_else(|| ImageError::Spec("path is not UTF-8".into()))?,
        )
        .await?,
    );
    let gpt = Gpt::read(&dev).await?;
    let mut out = Vec::new();
    for (index, entry) in gpt.partitions() {
        if entry.type_guid != type_guid::SLAB && entry.type_guid != type_guid::SLAB_DATA {
            continue;
        }
        let start = entry.start_bytes(gpt.block_size);
        let size = entry.size_bytes(gpt.block_size);
        let part = Arc::new(PartitionDevice::new(dev.clone(), start, size)?);
        let slab = Slab::open(part).await?;
        let mut volumes = Vec::new();
        if let Some(meta) = crate::volume::metav2::read_slab(&slab)
            .await
            .map_err(|e| ImageError::Other(format!("slab volume metadata: {e}")))?
        {
            for v in meta.volumes {
                volumes.push(VolumeReport {
                    id: v.id.0,
                    name: v.name,
                    size_bytes: v.virtual_size,
                    allocated_bytes: v.extents.len() as u64 * meta.extent_size,
                    // Lineage is in the record since V5; a CoW is a volume
                    // like any other once it exists.
                    clone_of: v.parent.map(|p| p.0),
                    sealed: v.sealed,
                    fs_uuid: v.fs.as_ref().and_then(|f| f.uuid),
                    grow: v.grow,
                    owner: v.owner,
                });
            }
            volumes.sort_by(|a, b| a.name.cmp(&b.name));
        }
        out.push(SlabContents {
            index,
            name: entry.name.clone(),
            start_bytes: start,
            size_bytes: size,
            slot_size: slab.slot_size(),
            total_slots: slab.total_slots(),
            free_slots: slab.free_slots(),
            self_describing: slab.has_metadata_region(),
            role: slab.role().to_string(),
            volumes,
        });
    }
    Ok(out)
}

/// The GPT of an existing image, for the same reason.
pub async fn table_of(image: &Path) -> Result<Gpt> {
    let dev: Arc<dyn BlockDevice> = Arc::new(
        FileDevice::open(
            image
                .to_str()
                .ok_or_else(|| ImageError::Spec("path is not UTF-8".into()))?,
        )
        .await?,
    );
    Ok(Gpt::read(&dev).await?)
}

/// The pallet type GUID, re-exported for callers laying out their own tables.
pub const PALLET_GUID: [u8; 16] = PALLET_TYPE_GUID;

#[cfg(test)]
mod out_kind_tests {
    use super::is_block_device;

    /// A path that does not exist is a file to create, not a device to write
    /// in place — the file build makes it. Getting this backwards would refuse
    /// every ordinary output.
    #[tokio::test]
    async fn a_missing_path_and_a_plain_file_are_not_devices() {
        let dir = std::env::temp_dir().join("stormblock-out-kind-test");
        std::fs::create_dir_all(&dir).unwrap();

        let missing = dir.join("nothing-here.img");
        let _ = std::fs::remove_file(&missing);
        assert!(!is_block_device(&missing).await);

        let plain = dir.join("plain.img");
        std::fs::write(&plain, b"x").unwrap();
        assert!(!is_block_device(&plain).await);
        let _ = std::fs::remove_file(&plain);
    }

    /// And a real device is. Skipped where none is present rather than
    /// asserting on a machine that has no disks to see.
    #[tokio::test]
    async fn a_block_device_is_recognised() {
        for candidate in ["/dev/sda", "/dev/vda", "/dev/nvme0n1", "/dev/loop0"] {
            let p = std::path::Path::new(candidate);
            if p.exists() {
                assert!(is_block_device(p).await, "{candidate} is a block device");
                return;
            }
        }
        eprintln!("no block device present; skipping");
    }

    /// #57: `tries = 0` without `successful` is refused; `successful = true`
    /// is how a spec says "this is the proven fallback".
    #[tokio::test]
    async fn a_spec_marks_its_proven_fallback_and_refuses_a_pallet_that_never_boots() {
        let dir = tempfile::TempDir::new().unwrap();
        let spec = |extra: &str| {
            crate::image::ImageSpec::from_toml(&format!(
                r#"
size = "64M"
[[pallet]]
name = "stormcos-boot"
kind = "boot"
priority = 14
{extra}
members = [ {{ name = "cmdline", role = "cmdline", kind = "bootconfig", text = "root=ublk0 ro" }} ]
"#
            ))
            .unwrap()
        };
        let out = dir.path().join("never.img");
        let e = crate::image::ImageBuilder::new(spec("tries = 0")).build(&out).await.unwrap_err().to_string();
        assert!(e.contains("tries = 0"), "{e}");

        let out = dir.path().join("proven.img");
        let report = crate::image::ImageBuilder::new(spec("tries = 0\nsuccessful = true")).build(&out).await.unwrap();
        let id = report.partitions.iter().find_map(|p| p.pallet_id).unwrap();
        let dev = crate::drive::open_path(out.to_str().unwrap(), true).await.unwrap();
        let mut store = crate::pallet::PalletStore::new(Vec::new());
        store.add_drive(out.display().to_string(), dev);
        let mgr = crate::pallet::PalletManager::new(store);
        let loc = mgr.get(id).await.unwrap();
        assert!(loc.attributes.successful, "marked proven by the spec");

        let out = dir.path().join("plain.img");
        let report = crate::image::ImageBuilder::new(spec("")).build(&out).await.unwrap();
        let id = report.partitions.iter().find_map(|p| p.pallet_id).unwrap();
        let dev = crate::drive::open_path(out.to_str().unwrap(), true).await.unwrap();
        let mut store = crate::pallet::PalletStore::new(Vec::new());
        store.add_drive(out.display().to_string(), dev);
        let loc = crate::pallet::PalletManager::new(store).get(id).await.unwrap();
        assert!(!loc.attributes.successful && loc.attributes.tries_left > 0, "earned, not given: {:?}", loc.attributes);
    }

    /// #102: a priority or tries past the GPT attribute's four bits is
    /// refused when the spec is read, naming the range, not masked (20 was
    /// laid as 4, below a sibling at 10). 15 is the top and lands as 15.
    #[tokio::test]
    async fn a_priority_or_tries_past_four_bits_is_refused_not_masked() {
        let text = |attrs: &str| {
            format!(
                r#"
size = "64M"
[[pallet]]
name = "boot-v2"
kind = "boot"
{attrs}
members = [ {{ name = "cmdline", role = "cmdline", kind = "bootconfig", text = "root=ublk0 ro" }} ]
"#
            )
        };
        let e = crate::image::ImageSpec::from_toml(&text("priority = 20")).unwrap_err().to_string();
        assert!(e.contains("boot-v2") && e.contains("priority = 20") && e.contains("0..=15"), "{e}");
        let e = crate::image::ImageSpec::from_toml(&text("priority = 10\ntries = 16")).unwrap_err().to_string();
        assert!(e.contains("tries = 16") && e.contains("0..=15"), "{e}");

        // A spec made in code is checked by the build, before anything is written.
        let dir = tempfile::TempDir::new().unwrap();
        let mut spec = crate::image::ImageSpec::from_toml(&text("priority = 10")).unwrap();
        spec.pallets[0].priority = Some(20);
        let out = dir.path().join("masked.img");
        let e = crate::image::ImageBuilder::new(spec).build(&out).await.unwrap_err().to_string();
        assert!(e.contains("priority = 20"), "{e}");
        assert!(!out.exists(), "nothing laid down");

        let out = dir.path().join("top.img");
        let spec = crate::image::ImageSpec::from_toml(&text("priority = 15\ntries = 15")).unwrap();
        let report = crate::image::ImageBuilder::new(spec).build(&out).await.unwrap();
        let id = report.partitions.iter().find_map(|p| p.pallet_id).unwrap();
        let dev = crate::drive::open_path(out.to_str().unwrap(), true).await.unwrap();
        let mut store = crate::pallet::PalletStore::new(Vec::new());
        store.add_drive(out.display().to_string(), dev);
        let loc = crate::pallet::PalletManager::new(store).get(id).await.unwrap();
        assert_eq!((loc.attributes.priority, loc.attributes.tries_left), (15, 15));
    }

    /// #124: `clones = [...]` makes every clone it names, beside the first:
    /// each a CoW clone of the golden with an identity of its own, all
    /// reported, and a name used twice refused.
    #[tokio::test]
    async fn every_clone_a_golden_lists_is_made_with_its_own_identity() {
        let dir = tempfile::TempDir::new().unwrap();
        let blank = dir.path().join("blank.img").display().to_string();
        {
            let dev: std::sync::Arc<dyn crate::drive::BlockDevice> = std::sync::Arc::new(
                crate::drive::filedev::FileDevice::open_with_capacity(&blank, 32 << 20).await.unwrap(),
            );
            crate::fs::ext4::format(&dev, &crate::fs::ext4::Ext4Params::default()).await.unwrap();
        }
        let spec = |clones: &str| {
            crate::image::ImageSpec::from_toml(&format!(
                r#"
size = "512M"
[slab]
size = "256M"
[[slab.golden]]
name = "blank"
file = "{blank}"
clones = [{clones}]
template = true
"#
            ))
            .unwrap()
        };
        let out = dir.path().join("image.img");
        let report = crate::image::ImageBuilder::new(spec(r#""pvc-a", "pvc-b""#)).build(&out).await.unwrap();
        let vols: Vec<&super::VolumeReport> = report.partitions.iter().flat_map(|p| p.volumes.iter()).collect();
        let names: Vec<&str> = vols.iter().map(|v| v.name.as_str()).collect();
        assert_eq!(names, vec!["blank.golden", "blank", "pvc-a", "pvc-b"], "the golden, then every clone");
        let golden = vols[0];
        assert!(golden.sealed && golden.clone_of.is_none());
        let mut uuids = std::collections::HashSet::new();
        uuids.insert(golden.fs_uuid.expect("the golden's filesystem"));
        for c in &vols[1..] {
            assert_eq!(c.clone_of, Some(golden.id), "{} is a clone of the golden", c.name);
            assert!(uuids.insert(c.fs_uuid.expect("a stamped identity")), "{}'s identity is its own", c.name);
        }

        let e = crate::image::ImageBuilder::new(spec(r#""pvc-a", "pvc-a""#))
            .build(&dir.path().join("twice.img"))
            .await
            .unwrap_err()
            .to_string();
        assert!(e.contains("'pvc-a'"), "a name used twice is refused: {e}");
        let e = crate::image::ImageBuilder::new(spec(r#""blank""#))
            .build(&dir.path().join("first.img"))
            .await
            .unwrap_err()
            .to_string();
        assert!(e.contains("'blank'"), "the first clone's name too: {e}");

        // A slab that takes the `rest` of the image fits it: it was sized to
        // the largest free run counted from the table's end, not from the
        // 1 MiB boundary the partition starts at, and never fitted.
        let rest = crate::image::ImageSpec::from_toml(&format!(
            r#"
size = "256M"
[slab]
size = "rest"
[[slab.golden]]
name = "blank"
file = "{blank}"
clones = ["pvc-a"]
"#
        ))
        .unwrap();
        let report = crate::image::ImageBuilder::new(rest).build(&dir.path().join("rest.img")).await.unwrap();
        let slab = report.partitions.iter().find(|p| !p.volumes.is_empty()).expect("the slab");
        assert!(slab.size_bytes >= 250 << 20, "the rest of a 256M image: {}", slab.size_bytes);
        assert_eq!(slab.volumes.len(), 3);
    }

    /// #691: `grow = { max, step }` on a golden is set on the golden the
    /// build lays, every clone inherits it, and it is in the slab's record
    /// (what a node attaching the slab reads); a golden without one has
    /// none, and a policy that cannot apply is refused at load.
    #[tokio::test]
    async fn a_goldens_grow_policy_is_on_the_golden_and_every_clone() {
        use crate::volume::metadata::GrowPolicy;
        const G: u64 = GrowPolicy::GIB;
        let dir = tempfile::TempDir::new().unwrap();
        let blank = dir.path().join("blank.img").display().to_string();
        {
            let dev: std::sync::Arc<dyn crate::drive::BlockDevice> = std::sync::Arc::new(
                crate::drive::filedev::FileDevice::open_with_capacity(&blank, 32 << 20).await.unwrap(),
            );
            crate::fs::ext4::format(&dev, &crate::fs::ext4::Ext4Params::default()).await.unwrap();
        }
        let spec = |grow: &str| {
            crate::image::ImageSpec::from_toml(&format!(
                r#"
size = "512M"
[slab]
size = "128M"
[[slab.golden]]
name = "plain"
file = "{blank}"
[data_slab]
size = "256M"
[[data_slab.golden]]
name = "registry-data"
file = "{blank}"
clones = ["registry-data-b"]
{grow}
"#
            ))
        };
        let out = dir.path().join("image.img");
        let report = crate::image::ImageBuilder::new(spec(r#"grow = { max = "1T", step = "8G" }"#).unwrap())
            .build(&out)
            .await
            .unwrap();
        let want = GrowPolicy { max: 1024 * G, step: 8 * G };
        let vols: Vec<&super::VolumeReport> = report.partitions.iter().flat_map(|p| p.volumes.iter()).collect();
        for name in ["registry-data.golden", "registry-data", "registry-data-b"] {
            let v = vols.iter().find(|v| v.name == name).unwrap_or_else(|| panic!("{name} in {vols:?}"));
            assert_eq!(v.grow, Some(want), "{name}: the golden's policy");
        }
        for name in ["plain.golden", "plain"] {
            let v = vols.iter().find(|v| v.name == name).unwrap();
            assert_eq!(v.grow, None, "{name}: no grow said, none set");
        }
        // Written: the slab's own record says it, as a node attaching it reads.
        let slabs = super::slabs_in(&out).await.unwrap();
        let data = slabs.iter().find(|s| s.role == "data").expect("the data slab");
        assert_eq!(data.volumes.len(), 3, "{:?}", data.volumes);
        for v in &data.volumes {
            assert_eq!(v.grow, Some(want), "{} in the slab's record", v.name);
        }
        let sys = slabs.iter().find(|s| s.role == "system").expect("the system slab");
        assert!(sys.volumes.iter().all(|v| v.grow.is_none()), "{:?}", sys.volumes);

        // Bytes, and a step unsaid: 1 GiB.
        let s = spec(&format!("grow = {{ max = {} }}", 32 * G)).unwrap();
        let g = s.data_slab.as_ref().unwrap().goldens[0].grow.as_ref().unwrap().policy().unwrap();
        assert_eq!(g, GrowPolicy { max: 32 * G, step: G });
        // Refused at load, naming the golden.
        let e = spec(r#"grow = { max = "512M" }"#).unwrap_err().to_string();
        assert!(e.contains("registry-data") && e.contains("less than one step"), "{e}");
        let e = spec(r#"grow = { max = "1T", step = 0 }"#).unwrap_err().to_string();
        assert!(e.contains("registry-data") && e.contains("grows nothing"), "{e}");
        let e = spec(r#"grow = { max = "1T", every = "8G" }"#).unwrap_err().to_string();
        assert!(e.contains("every"), "an unknown key in grow is refused: {e}");
        assert!(spec(r#"grow = { step = "8G" }"#).is_err(), "max is required");
    }

    /// #670: `owner = {kind, namespace, name}` on a golden is set on every
    /// clone the entry takes, never on the golden, and is in the slab's own
    /// record (what stage and install carry to a node). A partial owner or
    /// an unknown key is refused at load.
    #[tokio::test]
    async fn a_goldens_owner_is_on_every_clone_and_not_the_golden() {
        let dir = tempfile::TempDir::new().unwrap();
        let blank = dir.path().join("blank.img").display().to_string();
        {
            let dev: std::sync::Arc<dyn crate::drive::BlockDevice> = std::sync::Arc::new(
                crate::drive::filedev::FileDevice::open_with_capacity(&blank, 32 << 20).await.unwrap(),
            );
            crate::fs::ext4::format(&dev, &crate::fs::ext4::Ext4Params::default()).await.unwrap();
        }
        let spec = |owner: &str| {
            crate::image::ImageSpec::from_toml(&format!(
                r#"
size = "512M"
[slab]
size = "128M"
[[slab.golden]]
name = "plain"
file = "{blank}"
[[slab.golden]]
name = "stormvm-logs"
file = "{blank}"
owner = {{ kind = "Service", namespace = "kube-system", name = "stormvm" }}
[data_slab]
size = "256M"
[[data_slab.golden]]
name = "fastetcd-data"
file = "{blank}"
clones = ["fastetcd-data-b"]
{owner}
"#
            ))
        };
        let out = dir.path().join("image.img");
        let report = crate::image::ImageBuilder::new(spec(r#"owner = { kind = "Service", namespace = "kube-system", name = "fastetcd" }"#).unwrap())
            .build(&out)
            .await
            .unwrap();
        let svc = |name: &str| crate::volume::metadata::Owner {
            kind: "Service".into(),
            namespace: "kube-system".into(),
            name: name.into(),
            uid: None,
            container: None,
        };
        let vols: Vec<&super::VolumeReport> = report.partitions.iter().flat_map(|p| p.volumes.iter()).collect();
        let want = [
            ("fastetcd-data", Some(svc("fastetcd"))),
            ("fastetcd-data-b", Some(svc("fastetcd"))),
            ("fastetcd-data.golden", None),
            ("stormvm-logs", Some(svc("stormvm"))),
            ("stormvm-logs.golden", None),
            ("plain", None),
            ("plain.golden", None),
        ];
        for (name, owner) in &want {
            let v = vols.iter().find(|v| v.name == *name).unwrap_or_else(|| panic!("{name} in {vols:?}"));
            assert_eq!(&v.owner, owner, "{name} in the build's report");
        }
        // Written: the slabs' own records say it, as a node attaching them reads.
        let slabs = super::slabs_in(&out).await.unwrap();
        let recorded: Vec<&super::VolumeReport> = slabs.iter().flat_map(|s| s.volumes.iter()).collect();
        for (name, owner) in &want {
            let v = recorded.iter().find(|v| v.name == *name).unwrap_or_else(|| panic!("{name} in {recorded:?}"));
            assert_eq!(&v.owner, owner, "{name} in the slab's record");
        }

        // Refused at load, naming the golden.
        for bad in [
            r#"owner = { kind = "Service", name = "" }"#,
            r#"owner = { kind = "", name = "fastetcd" }"#,
            r#"owner = { kind = "Service", namespace = "Kube_System", name = "fastetcd" }"#,
        ] {
            let e = spec(bad).unwrap_err().to_string();
            assert!(e.contains("fastetcd-data") && e.contains("owner"), "{bad}: {e}");
        }
        let e = spec(r#"owner = { kind = "Service", name = "fastetcd", nmae = "x" }"#).unwrap_err().to_string();
        assert!(e.contains("nmae"), "an unknown key in owner is refused: {e}");
        assert!(spec(r#"owner = { kind = "Service" }"#).is_err(), "name is required");
    }
}
