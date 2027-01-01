//! Slab — extent store with fixed-size slots on a block device.
//!
//! Each device (or device region) is formatted as a Slab with a header,
//! a slot table, and a data region of 1 MB slots. Any volume can allocate
//! slots in any slab. This replaces the monolithic DiskPool/VDrive model
//! with organic, per-extent data placement.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::{BlockDevice, DriveError, DriveResult};
use crate::placement::topology::StorageTier;
use crate::volume::extent::VolumeId;

/// Slab header magic: "STRMSLAB"
pub const SLAB_MAGIC: [u8; 8] = *b"STRMSLAB";

/// Slab header version 1: what every engine before #158 writes and reads.
pub const SLAB_VERSION: u32 = 1;
/// Slab header version 2 (#158): `table_capacity` in 64 bits, slot indexes
/// past 4 Gi, and a metadata region in format v2 (`volume::metav2`). An
/// engine before #158 refuses the slab rather than misread it.
pub const SLAB_VERSION_2: u32 = 2;

static DEFAULT_FORMAT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

/// The format new slabs are written in: `[metadata] format`, else
/// `$STORMBLOCK_METADATA_FORMAT`, else 2 (#158 stage E; 1 keeps format 1).
pub fn default_format() -> u32 {
    use std::sync::atomic::Ordering;
    match DEFAULT_FORMAT.load(Ordering::Relaxed) {
        0 => {
            let f = match std::env::var("STORMBLOCK_METADATA_FORMAT").ok().as_deref().map(str::trim) {
                Some("1") => SLAB_VERSION,
                _ => SLAB_VERSION_2,
            };
            DEFAULT_FORMAT.store(f, Ordering::Relaxed);
            f
        }
        f => f,
    }
}

/// Set the format new slabs are written in (1 or 2).
pub fn set_default_format(f: u32) {
    let f = if f == SLAB_VERSION_2 { SLAB_VERSION_2 } else { SLAB_VERSION };
    DEFAULT_FORMAT.store(f, std::sync::atomic::Ordering::Relaxed);
}

/// Default slot size: 1 MB.
pub const DEFAULT_SLOT_SIZE: u64 = 1024 * 1024;

/// Slab header size on disk (4 KB).
const HEADER_SIZE: u64 = 4096;

/// Slot entry size on disk (64 bytes).
const SLOT_ENTRY_SIZE: u64 = 64;

/// Slot table entries zeroed at a time in a format-2 slab (#363): 64 MiB of
/// table, 1 TiB of 1 MiB slots. A format zeroes one step, whatever the
/// drive's size; the next is zeroed ahead of need as slots are used.
pub const COMMIT_STEP: u64 = 1 << 20;
/// Bytes of one slot table entry on the device.
pub const SLOT_ENTRY_BYTES: u64 = SLOT_ENTRY_SIZE;

/// Magic for a copy of the slab's embedded volume metadata: "STRMVMET".
pub const SLAB_META_MAGIC: [u8; 8] = *b"STRMVMET";

/// Version of the embedded-metadata copy header.
const SLAB_META_VERSION: u32 = 1;

/// Bytes of copy header in front of an embedded metadata payload.
const META_COPY_HEADER: u64 = 32;

/// Each copy of the metadata region starts on a 4 KiB boundary.
const META_ALIGN: u64 = 4096;

/// How much metadata room an auto-sized region gets per slot, across both
/// copies. An extent mapping costs ~45 bytes and a clone maps its source's
/// extents again, so 256 bytes a slot leaves room for a golden plus a few
/// dozen clones of it before the region has to be sized by hand.
const META_BYTES_PER_SLOT: u64 = 256;
const META_MIN: u64 = 64 * 1024;
/// The ceiling is address space, not write cost: `write_metadata` writes the
/// header and the payload rounded up to a block, never the whole region, so
/// reserving generously costs disk and nothing else. It has to be generous —
/// a 2 TB slab of 1 MiB slots is two million extents, and at ~45 bytes each
/// that record is past 64 MiB long before the drive is full. A cap that a
/// full slab can outgrow is the same fault as a region sized by a constant,
/// arriving later.
const META_MAX: u64 = 256 * 1024 * 1024;

/// Unique identifier for a slab.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct SlabId(pub Uuid);

impl SlabId {
    pub fn new() -> Self {
        SlabId(Uuid::new_v4())
    }
}

impl Default for SlabId {
    fn default() -> Self {
        Self::new()
    }
}

impl std::fmt::Display for SlabId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// State of a slot in the slab.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum SlotState {
    Free = 0,
    Allocated = 1,
    Moving = 2,
    /// Freed, waiting to be overwritten before it is free (#286): owned by
    /// nobody, never handed out. The entry keeps the volume it belonged to
    /// and, in its share-count field, the erase level. An engine older than
    /// #286 reads it as free.
    Erasing = 3,
}

impl SlotState {
    /// Whether the slot holds a volume's data: allocated or moving. Free and
    /// erasing slots are nobody's.
    pub fn is_owned(self) -> bool {
        matches!(self, SlotState::Allocated | SlotState::Moving)
    }
}

impl From<u8> for SlotState {
    fn from(v: u8) -> Self {
        match v {
            1 => SlotState::Allocated,
            2 => SlotState::Moving,
            3 => SlotState::Erasing,
            _ => SlotState::Free,
        }
    }
}

/// Why a slot in a release batch could not be decremented.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DecRefReject {
    /// Index past the end of the slot table.
    OutOfRange,
    /// Already free, or already at zero references — the extent map named a
    /// slot the slot table no longer considers owned.
    AlreadyFree,
    /// The same slot appeared earlier in this batch.
    Duplicate,
}

impl std::fmt::Display for DecRefReject {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            DecRefReject::OutOfRange => write!(f, "out of range"),
            DecRefReject::AlreadyFree => write!(f, "already free"),
            DecRefReject::Duplicate => write!(f, "duplicate in batch"),
        }
    }
}

/// What a batched reference release actually managed to do.
///
/// Carries the per-slot failures rather than collapsing them into a single
/// error, so a caller can free what it can and still report the divergence.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DecRefOutcome {
    /// Slots whose last reference went away — space returned to the slab.
    pub freed: usize,
    /// Slots decremented but still referenced by someone else.
    pub retained: usize,
    /// Slots that could not be decremented, and why.
    pub rejected: Vec<(u64, DecRefReject)>,
}

/// In-memory representation of a slot.
#[derive(Debug, Clone)]
pub struct Slot {
    pub state: SlotState,
    pub volume_id: VolumeId,
    pub virtual_extent_idx: u64,
    pub ref_count: u32,
    pub generation: u64,
}

impl Slot {
    pub(crate) fn free() -> Self {
        Slot {
            state: SlotState::Free,
            volume_id: VolumeId(Uuid::nil()),
            virtual_extent_idx: 0,
            ref_count: 0,
            generation: 0,
        }
    }

    pub(crate) fn to_bytes(&self) -> [u8; SLOT_ENTRY_SIZE as usize] {
        let mut buf = [0u8; SLOT_ENTRY_SIZE as usize];
        buf[0] = self.state as u8;
        // bytes 1..4 pad
        buf[4..20].copy_from_slice(self.volume_id.0.as_bytes());
        buf[20..28].copy_from_slice(&self.virtual_extent_idx.to_le_bytes());
        buf[28..32].copy_from_slice(&self.ref_count.to_le_bytes());
        buf[32..40].copy_from_slice(&self.generation.to_le_bytes());
        // bytes 40..60 reserved
        let crc = crc32c::crc32c(&buf[..60]);
        buf[60..64].copy_from_slice(&crc.to_le_bytes());
        buf
    }

    pub(crate) fn from_bytes(data: &[u8]) -> Option<Self> {
        if data.len() < SLOT_ENTRY_SIZE as usize {
            return None;
        }
        let stored_crc = u32::from_le_bytes(data[60..64].try_into().unwrap());
        let computed_crc = crc32c::crc32c(&data[..60]);
        if stored_crc != computed_crc {
            return None;
        }

        let state = SlotState::from(data[0]);
        let mut uuid_bytes = [0u8; 16];
        uuid_bytes.copy_from_slice(&data[4..20]);
        let volume_id = VolumeId(Uuid::from_bytes(uuid_bytes));
        let virtual_extent_idx = u64::from_le_bytes(data[20..28].try_into().unwrap());
        let ref_count = u32::from_le_bytes(data[28..32].try_into().unwrap());
        let generation = u64::from_le_bytes(data[32..40].try_into().unwrap());

        Some(Slot {
            state,
            volume_id,
            virtual_extent_idx,
            ref_count,
            generation,
        })
    }
}

/// What a slab is for, and therefore what may reformat it.
///
/// A node's mutable end is two slabs, not one. The **system** slab holds the
/// goldens and the clones the node runs from: an image replaces it wholesale,
/// and that is the upgrade. The **data** slab holds what the node minted and
/// nothing else can mint again — its CA private key, its ServiceAccount token
/// signing key, its `-data` volumes. Reformatting the first is an install;
/// reformatting the second invalidates every token the cluster ever issued,
/// and the node comes up looking healthy (#88).
///
/// The distinction has to be readable *from the disk*, because the operator
/// supplies a path and a path proves nothing. It is recorded twice: here, in
/// a byte v1 left as padding, and in the partition's GPT type GUID
/// (`image::type_guid::SLAB_DATA`) so a whole drive can be judged without
/// opening every partition. A slab formatted before this reads as `System`,
/// which is what every slab in the field is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SlabRole {
    /// Goldens and their clones. An image build replaces this.
    #[default]
    System,
    /// Identity and state. Nothing in an install path may format this.
    Data,
}

impl SlabRole {
    pub fn as_str(&self) -> &'static str {
        match self {
            SlabRole::System => "system",
            SlabRole::Data => "data",
        }
    }

    /// Parse a spelling from a spec or a command line.
    pub fn parse(s: &str) -> Option<SlabRole> {
        match s.to_ascii_lowercase().as_str() {
            "system" | "" => Some(SlabRole::System),
            "data" => Some(SlabRole::Data),
            _ => None,
        }
    }
}

impl std::fmt::Display for SlabRole {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// On-disk slab header (128 bytes used of 4096).
#[derive(Debug, Clone)]
struct SlabHeader {
    slab_uuid: Uuid,
    device_uuid: Uuid,
    slot_size: u64,
    total_slots: u64,
    free_slots: u64,
    data_offset: u64,
    table_offset: u64,
    create_time: u64,
    update_time: u64,
    tier: StorageTier,
    /// Bit 0: [`FLAG_DEDICATED`]. The byte was written as 0 by every earlier
    /// version and never read, so an older engine opens a dedicated slab as
    /// an ordinary one.
    flags: u8,
    /// What the slab is for. Written into a v1 pad byte, so a slab formatted
    /// before this reads as `System` rather than as garbage.
    role: SlabRole,
    /// Byte offset of the embedded volume-metadata region, 0 when the slab
    /// has none. Written into what v1 left reserved, so a slab formatted
    /// before this reads as "no region" rather than as garbage, and a slab
    /// with one still opens on older code — every other offset in the header
    /// is absolute.
    meta_offset: u64,
    /// Size of that region, both copies together.
    meta_size: u64,
    /// Slots the slot table has room for, which may be more than
    /// `total_slots`: the room a slab can grow into without moving its data
    /// region. Written into what v1 left reserved (bytes 120..124), so a slab
    /// formatted before this reads 0, meaning exactly `total_slots`, and
    /// older code ignores it.
    table_capacity: u64,
    /// Slots the table has room for, zeroed or not (#363): entries from
    /// `table_capacity` up to here were never written and are not read.
    /// Format 2 only, at bytes 136..144 (0 = `table_capacity`); an older
    /// engine ignores it, so it sees `table_capacity` as all the room there
    /// is and can never grow into unzeroed entries.
    table_room: u64,
    /// Slots the slab's device holds (#363), of which `total_slots` (what an
    /// older engine reads) is the part whose entries are zeroed. Format 2
    /// only, at bytes 144..152 (0 = `total_slots`).
    span: u64,
    /// The slab this one is paired with (#402): on a system slab laid on a
    /// drive of its own, the node's data slab on the other drive, so either
    /// drive finds the other by id. Format 2 only, at bytes 152..168 (nil =
    /// none); covered by the v2 checksum, which an older engine computes over
    /// the same bytes and otherwise ignores.
    partner: Uuid,
    /// Where this node's system went when it moved off this drive (#350): the
    /// data slab on the drive it moved to. A boot from this drive follows it
    /// and asks for the BIOS boot order to be set. Format 2 only, at bytes
    /// 168..184 (nil = not moved); covered by the v2 checksum, ignored by an
    /// older engine.
    moved_to: Uuid,
    /// The slot the slab's checksums begin in, plus one, and their id (#869,
    /// `drive::sums`). Format 2 only, at bytes 184..200 (0 = none). An older
    /// engine ignores them and drops them when it writes the header.
    sums_slot: u64,
    sums_id: u64,
    #[allow(dead_code)]
    checksum: u32,
    /// [`SLAB_VERSION`] or [`SLAB_VERSION_2`].
    version: u32,
}

impl SlabHeader {
    fn to_bytes(&self) -> Vec<u8> {
        let mut buf = vec![0u8; HEADER_SIZE as usize];
        buf[0..8].copy_from_slice(&SLAB_MAGIC);
        buf[8..12].copy_from_slice(&self.version.to_le_bytes());
        buf[12..28].copy_from_slice(self.slab_uuid.as_bytes());
        buf[28..44].copy_from_slice(self.device_uuid.as_bytes());
        buf[44..52].copy_from_slice(&self.slot_size.to_le_bytes());
        buf[52..60].copy_from_slice(&self.total_slots.to_le_bytes());
        buf[60..68].copy_from_slice(&self.free_slots.to_le_bytes());
        buf[68..76].copy_from_slice(&self.data_offset.to_le_bytes());
        buf[76..84].copy_from_slice(&self.table_offset.to_le_bytes());
        buf[84..92].copy_from_slice(&self.create_time.to_le_bytes());
        buf[92..100].copy_from_slice(&self.update_time.to_le_bytes());
        buf[100] = self.tier as u8;
        buf[101] = self.flags;
        buf[102] = self.role as u8;
        // byte 103 pad
        buf[104..112].copy_from_slice(&self.meta_offset.to_le_bytes());
        buf[112..120].copy_from_slice(&self.meta_size.to_le_bytes());
        // Zero when the table has no room beyond `total_slots`, which keeps a
        // slab that cannot grow byte-identical to one written before this.
        let cap = if self.table_capacity > self.total_slots { self.table_capacity } else { 0 };
        if self.version == SLAB_VERSION_2 {
            // v2: the capacity in 64 bits at 128, and the checksum over
            // everything but itself up to 256.
            buf[128..136].copy_from_slice(&cap.to_le_bytes());
            let room = if self.table_room > self.table_capacity.max(self.total_slots) { self.table_room } else { 0 };
            buf[136..144].copy_from_slice(&room.to_le_bytes());
            let span = if self.span > self.total_slots { self.span } else { 0 };
            buf[144..152].copy_from_slice(&span.to_le_bytes());
            buf[152..168].copy_from_slice(self.partner.as_bytes());
            buf[168..184].copy_from_slice(self.moved_to.as_bytes());
            buf[184..192].copy_from_slice(&self.sums_slot.to_le_bytes());
            buf[192..200].copy_from_slice(&self.sums_id.to_le_bytes());
            let crc = Self::crc_v2(&buf);
            buf[124..128].copy_from_slice(&crc.to_le_bytes());
            return buf;
        }
        buf[120..124].copy_from_slice(&(cap.min(u32::MAX as u64) as u32).to_le_bytes());
        let crc = crc32c::crc32c(&buf[..124]);
        buf[124..128].copy_from_slice(&crc.to_le_bytes());
        buf
    }

    fn crc_v2(buf: &[u8]) -> u32 {
        let mut c = buf[..124].to_vec();
        c.extend_from_slice(&buf[128..256]);
        crc32c::crc32c(&c)
    }

    fn from_bytes(data: &[u8]) -> Result<Self, DriveError> {
        if data.len() < 128 {
            return Err(DriveError::Other(anyhow::anyhow!("slab header too short")));
        }
        if data[0..8] != SLAB_MAGIC {
            return Err(DriveError::Other(anyhow::anyhow!("bad slab magic")));
        }
        let version = u32::from_le_bytes(data[8..12].try_into().unwrap());
        if version != SLAB_VERSION && version != SLAB_VERSION_2 {
            return Err(DriveError::Other(anyhow::anyhow!(
                "slab version {version}, expected {SLAB_VERSION} or {SLAB_VERSION_2}"
            )));
        }
        if version == SLAB_VERSION_2 && data.len() < 256 {
            return Err(DriveError::Other(anyhow::anyhow!("slab header too short")));
        }

        let stored_crc = u32::from_le_bytes(data[124..128].try_into().unwrap());
        let computed = if version == SLAB_VERSION_2 { Self::crc_v2(data) } else { crc32c::crc32c(&data[..124]) };
        if stored_crc != computed {
            return Err(DriveError::Other(anyhow::anyhow!("slab header CRC mismatch")));
        }

        let mut uuid_bytes = [0u8; 16];
        uuid_bytes.copy_from_slice(&data[12..28]);
        let slab_uuid = Uuid::from_bytes(uuid_bytes);

        let mut dev_bytes = [0u8; 16];
        dev_bytes.copy_from_slice(&data[28..44]);
        let device_uuid = Uuid::from_bytes(dev_bytes);

        let slot_size = u64::from_le_bytes(data[44..52].try_into().unwrap());
        let total_slots = u64::from_le_bytes(data[52..60].try_into().unwrap());
        let free_slots = u64::from_le_bytes(data[60..68].try_into().unwrap());
        let data_offset = u64::from_le_bytes(data[68..76].try_into().unwrap());
        let table_offset = u64::from_le_bytes(data[76..84].try_into().unwrap());
        let create_time = u64::from_le_bytes(data[84..92].try_into().unwrap());
        let update_time = u64::from_le_bytes(data[92..100].try_into().unwrap());
        // A byte no tier has reads as cold, as it always did (#672: 4 is `fast`).
        let tier = StorageTier::from_byte(data[100]).unwrap_or(StorageTier::Cold);
        let flags = data[101];
        let role = match data[102] {
            1 => SlabRole::Data,
            _ => SlabRole::System,
        };
        let meta_offset = u64::from_le_bytes(data[104..112].try_into().unwrap());
        let meta_size = u64::from_le_bytes(data[112..120].try_into().unwrap());
        let table_capacity = if version == SLAB_VERSION_2 {
            u64::from_le_bytes(data[128..136].try_into().unwrap()).max(total_slots)
        } else {
            (u32::from_le_bytes(data[120..124].try_into().unwrap()) as u64).max(total_slots)
        };
        let (table_room, span) = if version == SLAB_VERSION_2 {
            (
                u64::from_le_bytes(data[136..144].try_into().unwrap()).max(table_capacity),
                u64::from_le_bytes(data[144..152].try_into().unwrap()).max(total_slots),
            )
        } else {
            (table_capacity, total_slots)
        };
        let partner = if version == SLAB_VERSION_2 {
            Uuid::from_slice(&data[152..168]).unwrap_or_default()
        } else {
            Uuid::nil()
        };
        let moved_to = if version == SLAB_VERSION_2 {
            Uuid::from_slice(&data[168..184]).unwrap_or_default()
        } else {
            Uuid::nil()
        };

        let (sums_slot, sums_id) = if version == SLAB_VERSION_2 {
            (
                u64::from_le_bytes(data[184..192].try_into().unwrap()),
                u64::from_le_bytes(data[192..200].try_into().unwrap()),
            )
        } else {
            (0, 0)
        };

        Ok(SlabHeader {
            slab_uuid,
            device_uuid,
            slot_size,
            total_slots,
            free_slots,
            data_offset,
            table_offset,
            create_time,
            update_time,
            tier,
            flags,
            role,
            meta_offset,
            meta_size,
            table_capacity,
            table_room,
            span,
            partner,
            moved_to,
            sums_slot,
            sums_id,
            checksum: stored_crc,
            version,
        })
    }
}

/// Header `flags` bit: the slab takes allocations only for volumes pinned
/// to it (#150). An array built for one consumer's volume is dedicated, so
/// nothing else on the node lands on it, and deleting the array cannot take
/// anyone else's data with it.
pub const FLAG_DEDICATED: u8 = 0x01;

/// What to reserve when formatting a slab.
#[derive(Debug, Clone, Copy)]
pub struct SlabFormat {
    pub slot_size: u64,
    pub tier: StorageTier,
    /// Bytes reserved for the slab's own volume metadata, both copies
    /// together. Zero — the default — formats a slab that is not
    /// self-describing, which is right wherever a data directory holds
    /// `volumes.dat` instead.
    pub metadata_bytes: u64,
    /// What the slab is for. [`SlabRole::System`] unless said otherwise —
    /// a data slab is the exception a caller has to ask for.
    pub role: SlabRole,
    /// Bytes the slab should be able to grow to in place, or 0 for exactly
    /// its device. The slot table is sized for this; see [`Slab::grow`].
    pub grow_to: u64,
    /// Only volumes pinned to this slab allocate on it (#150).
    pub dedicated: bool,
    /// [`SLAB_VERSION`] or [`SLAB_VERSION_2`]: [`default_format`] unless
    /// said otherwise.
    pub version: u32,
    /// Slot table entries committed at a time (#363): [`COMMIT_STEP`]
    /// unless a test asks for fewer.
    pub commit_step: u64,
}

impl SlabFormat {
    pub fn new(slot_size: u64, tier: StorageTier) -> Self {
        SlabFormat {
            slot_size,
            tier,
            metadata_bytes: 0,
            role: SlabRole::System,
            grow_to: 0,
            dedicated: false,
            version: default_format(),
            commit_step: COMMIT_STEP,
        }
    }

    /// Commit the slot table `entries` at a time (a multiple of 64; #363).
    pub fn with_commit_step(mut self, entries: u64) -> Self {
        self.commit_step = entries.div_ceil(64).max(1) * 64;
        self
    }

    /// Write the slab in this format (1 or 2) whatever the default.
    pub fn with_version(mut self, version: u32) -> Self {
        self.version = version;
        self
    }

    /// Take allocations only for volumes pinned to this slab (#150).
    pub fn dedicated(mut self) -> Self {
        self.dedicated = true;
        self
    }

    /// Format this slab as identity storage: nothing on an install path may
    /// reformat it, and the role travels on the disk rather than in the
    /// caller's memory of which path it handed over (#88).
    pub fn with_role(mut self, role: SlabRole) -> Self {
        self.role = role;
        self
    }

    /// Leave room in the slot table for the slab to grow in place to
    /// `bytes` — the size of its device after that device has grown.
    ///
    /// The table sits between the metadata region and the data, so it cannot
    /// be extended later without moving every slot; reserving it now is what
    /// makes a later grow a header write. It is cheap: an entry is 64 bytes
    /// per slot, 1/16384 of what it describes.
    pub fn with_growth(mut self, bytes: u64) -> Self {
        self.grow_to = bytes;
        self
    }

    /// Reserve an explicit number of bytes for embedded metadata.
    pub fn with_metadata(mut self, bytes: u64) -> Self {
        self.metadata_bytes = bytes;
        self
    }

    /// Reserve a region sized from what the slab can hold.
    pub fn with_auto_metadata(mut self, capacity: u64) -> Self {
        self.metadata_bytes = if self.version == SLAB_VERSION_2 {
            auto_metadata_bytes_v2(capacity, self.slot_size)
        } else {
            auto_metadata_bytes(capacity, self.slot_size)
        };
        self
    }
}

/// How large an auto-sized metadata region is for a device of this capacity.
///
/// Bounded on both ends: a small slab must not spend most of itself on a
/// region it will never fill, and a very large one does not need a region
/// that scales without limit.
pub fn auto_metadata_bytes(capacity: u64, slot_size: u64) -> u64 {
    let per_slot = SLOT_ENTRY_SIZE + slot_size.max(1);
    let slots = capacity.saturating_sub(HEADER_SIZE) / per_slot;
    let want = slots.saturating_mul(META_BYTES_PER_SLOT);
    // Never more than an eighth of the device, so a small slab stays a slab.
    let ceiling = (capacity / 8).clamp(2 * META_ALIGN, META_MAX);
    align_up(want.clamp(META_MIN.min(ceiling), ceiling), 2 * META_ALIGN)
}

/// How large an auto-sized v2 metadata region is (#158): 64 bytes of tree
/// per slot (an extent entry is ~51 in a full page; #546 measured 48 too few
/// once leaves are not all full), the log (an eighth of the region, at most
/// 64 MiB), never under 1 MiB nor over an eighth of the device. No 256 MiB
/// ceiling: a persist writes what changed, not the region; and since #546 no
/// write needs room for a second tree. A slab whose volumes are mostly clones
/// of each other maps more extents than it has slots, and outgrows this.
pub fn auto_metadata_bytes_v2(capacity: u64, slot_size: u64) -> u64 {
    let per_slot = SLOT_ENTRY_SIZE + slot_size.max(1);
    let slots = capacity.saturating_sub(HEADER_SIZE) / per_slot;
    let tree = slots.saturating_mul(64);
    let want = tree.saturating_add((tree / 7).min(64 << 20)).saturating_add(1 << 20);
    let ceiling = (capacity / 8).max(2 * META_ALIGN);
    align_up(want.min(ceiling), 2 * META_ALIGN)
}

/// Write `len` zero bytes at `offset`, a chunk at a time.
async fn write_zeros(device: &Arc<dyn BlockDevice>, offset: u64, len: u64) -> DriveResult<()> {
    // In 8 MiB steps through the device's own `write_zeroes`: a device that
    // can promise zeros without writing them (an emulated 1 PiB drive, whose
    // table is 64 GiB of zeros, #208) does, and the rest write them.
    const CHUNK: u64 = 8 * 1024 * 1024;
    if device.device_type() == super::DriveType::Emulated {
        return device.write_zeroes(offset, len).await;
    }
    let zero = vec![0u8; CHUNK.min(len) as usize];
    let mut done = 0u64;
    while done < len {
        let n = CHUNK.min(len - done);
        super::write_exact(device.as_ref(), offset + done, &zero[..n as usize]).await?;
        done += n;
    }
    Ok(())
}

/// How much of a slab's slot table is committed (#363), shared so a step can
/// be zeroed with no slab or registry lock held.
pub(crate) struct Commit {
    /// One step at a time; held across the zeroing, never with the
    /// registry waiting on it from the step's side.
    lock: tokio::sync::Mutex<()>,
    /// Entries zeroed: the header's `table_capacity`.
    cap: std::sync::atomic::AtomicU64,
    /// Slots the device holds: the header's span.
    span: std::sync::atomic::AtomicU64,
    /// Entries the table has room for.
    room: u64,
    /// A step ahead of need is running.
    ahead: std::sync::atomic::AtomicBool,
    /// Entries a step commits.
    step: std::sync::atomic::AtomicU64,
}

impl Commit {
    fn new(cap: u64, span: u64, room: u64) -> Self {
        Commit {
            lock: tokio::sync::Mutex::new(()),
            cap: cap.into(),
            span: span.into(),
            room,
            ahead: false.into(),
            step: COMMIT_STEP.into(),
        }
    }
    /// Slots whose entries can be read: the span, as far as it is zeroed.
    fn committed(&self) -> u64 {
        use std::sync::atomic::Ordering::SeqCst;
        self.span.load(SeqCst).min(self.cap.load(SeqCst))
    }
    fn whole(&self) -> bool {
        use std::sync::atomic::Ordering::SeqCst;
        self.cap.load(SeqCst) >= self.span.load(SeqCst).min(self.room)
    }
}

/// Zero the next step of the table, make it durable, then name it in the
/// header (#363): an entry the header names reads as free or as what was
/// written to it, never as what the device held before. Returns whether a
/// step was taken.
async fn commit_step(c: &Commit, device: &Arc<dyn BlockDevice>, mut header: SlabHeader) -> DriveResult<bool> {
    use std::sync::atomic::Ordering::SeqCst;
    let _g = c.lock.lock().await;
    let cap = c.cap.load(SeqCst);
    let span = c.span.load(SeqCst);
    let limit = span.min(c.room);
    if cap >= limit {
        return Ok(false);
    }
    // Whole table pages (64 entries), never past the room.
    let target = (cap + c.step.load(SeqCst)).min(limit).div_ceil(64).saturating_mul(64).min(c.room);
    let mut len = (target - cap) * SLOT_ENTRY_SIZE;
    let bs = device.block_size() as u64;
    if bs > 1 && len % bs != 0 {
        len = len.div_ceil(bs) * bs;
    }
    write_zeros(device, header.table_offset + cap * SLOT_ENTRY_SIZE, len).await?;
    device.flush().await?;
    header.table_capacity = target;
    header.span = span;
    header.total_slots = span.min(target);
    header.update_time = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    super::write_exact(device.as_ref(), 0, &header.to_bytes()).await?;
    device.flush().await?;
    c.cap.store(target, SeqCst);
    tracing::debug!("slab {}: slot table committed to {target} of {} entries", header.slab_uuid, c.room);
    Ok(true)
}

/// A slab manages a device as an extent store with fixed-size slots.
///
/// Any volume can allocate slots in any slab. The slab tracks
/// which volume owns each slot, enabling many-to-many volume-device mapping.
pub struct Slab {
    pub id: SlabId,
    header: SlabHeader,
    /// The drive, or [`Summed`](super::sums::Summed) over it.
    device: Arc<dyn BlockDevice>,
    /// The slab's checksums (#869), when it has them: `device` itself.
    sums: Option<Arc<super::sums::Summed>>,
    /// The header on disk names checksums that are not to be used.
    sums_stale: bool,
    tier: StorageTier,
    /// Free slots, with a per-chunk summary so first-fit does not scan
    /// every bit (#145).
    free_bitmap: super::freemap::FreeMap,
    /// The slot table, on the device, through a bounded page cache (#155):
    /// no per-slot record in memory beyond the free map and `pending`.
    table: Arc<super::slottable::SlotTable>,
    /// Occupied entries from the open scan, consumed by the first restore
    /// view so a restart does not read every table byte twice (#307).
    opened_view: Arc<std::sync::Mutex<Option<(u64, Vec<(u64, Slot)>)>>>,
    free_count: u64,
    /// The committed part of the slot table (#363); the free map covers it.
    commit: Arc<Commit>,
    /// Slots allocated whose table entry is not on the device yet (#171).
    pending: Arc<std::sync::Mutex<Pending>>,
    /// Group commit for [`sync`](Self::sync) (#264).
    syncs: Arc<SyncGate>,
    /// What a slot freed here is overwritten with (#286). Set by the
    /// registry from the node's default; `None` on a fresh slab.
    erase: super::erase::EraseLevel,
    /// For the frees of one delete that asked for more (#286), set and
    /// cleared around it under the registry's write lock.
    erase_now: Option<super::erase::EraseLevel>,
    /// Slots this slab has marked `Erasing` since the count was last taken
    /// (#313): what one delete queued for overwrite, read and reset by its
    /// caller under the registry's write lock.
    retired_for_erase: u64,
}

/// What a sync of one slab needs, apart from the slab (#269): taken from the
/// slab under the registry lock, used with no lock held across a device
/// flush. See [`sync_registered`].
#[derive(Clone)]
pub struct SlabSyncHandle {
    device: Arc<dyn BlockDevice>,
    pending: Arc<std::sync::Mutex<Pending>>,
    syncs: Arc<SyncGate>,
    table: Arc<super::slottable::SlotTable>,
}

/// Slow capacity work for an allocation, detached from the slab registry.
pub struct SlabAllocationCapacity {
    device: Arc<dyn BlockDevice>,
    pending: Arc<std::sync::Mutex<Pending>>,
    commit: Arc<Commit>,
    header: SlabHeader,
}

impl SlabAllocationCapacity {
    pub async fn replenish(self) -> DriveResult<bool> {
        let freeing = std::mem::take(&mut self.pending.lock().unwrap_or_else(|e| e.into_inner()).freeing);
        let had_freeing = !freeing.is_empty();
        if !freeing.is_empty() {
            if let Err(e) = self.device.flush().await {
                self.pending.lock().unwrap_or_else(|e| e.into_inner()).freeing.extend(freeing);
                return Err(e);
            }
            self.pending.lock().unwrap_or_else(|e| e.into_inner()).released.extend(freeing);
        }
        let committed = if !self.commit.whole() {
            commit_step(&self.commit, &self.device, self.header).await?
        } else {
            false
        };
        Ok(had_freeing || committed)
    }
}

impl SlabSyncHandle {
    /// Write entries [`Slab::ready_entries`] read, with no slab or registry
    /// lock held (#364). Under the table's page lock, before anything is
    /// written, every entry must still be what memory has and still be
    /// waiting: a slot freed, re-confirmed or changed since answers `None`
    /// and nothing is written (the caller reads again). Then the slots are
    /// published exactly as [`Slab::publish_ready`] does it.
    async fn publish_unlocked(
        &self,
        entries: Vec<(u64, [u8; SLOT_ENTRY_SIZE as usize])>,
    ) -> DriveResult<Option<bool>> {
        if entries.is_empty() {
            return Ok(Some(false));
        }
        let pending = self.pending.clone();
        let taken: std::sync::Mutex<Vec<u64>> = Default::default();
        let wrote = self
            .table
            .write_checked(&entries, || {
                let mut p = pending.lock().unwrap_or_else(|e| e.into_inner());
                let current = entries.iter().all(|(idx, bytes)| {
                    p.ready.contains(idx) && p.entries.get(idx).map(|s| s.to_bytes() == *bytes).unwrap_or(false)
                });
                if !current {
                    return false;
                }
                let mut newly = taken.lock().unwrap();
                for (idx, _) in &entries {
                    p.ready.remove(idx);
                    if p.unpublished.remove(idx) {
                        newly.push(*idx);
                    }
                }
                true
            })
            .await;
        let newly = taken.into_inner().unwrap();
        let unchanged = |p: &Pending, idx: &u64, bytes: &[u8; SLOT_ENTRY_SIZE as usize]| {
            p.entries.get(idx).map(|s| s.to_bytes() == *bytes).unwrap_or(false)
        };
        match wrote {
            Ok(false) => Ok(None),
            Ok(true) => {
                // On the device now: memory need not hold what the table
                // says, unless it changed while the write ran.
                let mut p = self.pending.lock().unwrap_or_else(|e| e.into_inner());
                for (idx, bytes) in &entries {
                    if !p.unpublished.contains(idx) && unchanged(&p, idx, bytes) {
                        p.entries.remove(idx);
                    }
                }
                Ok(Some(true))
            }
            Err(e) => {
                // Not on the device: they wait for the next sync, unless a
                // free or a change has taken them over meanwhile.
                let mut p = self.pending.lock().unwrap_or_else(|e| e.into_inner());
                for (idx, bytes) in &entries {
                    if unchanged(&p, idx, bytes) {
                        if newly.contains(idx) {
                            p.unpublished.insert(*idx);
                        }
                        p.ready.insert(*idx);
                    }
                }
                Err(e)
            }
        }
    }

    /// One sync at a time, one for many callers (#264): see [`SyncGate`].
    /// `publish` takes the confirmed slots and writes their entries, and says
    /// whether it wrote any.
    async fn run<P, F>(&self, publish: P) -> DriveResult<()>
    where
        P: FnOnce() -> F,
        F: std::future::Future<Output = DriveResult<bool>>,
    {
        use std::sync::atomic::Ordering::SeqCst;
        let asked = std::time::Instant::now();
        let ticket = self.syncs.asked.fetch_add(1, SeqCst) + 1;
        let _running = self.syncs.running.lock().await;
        if self.syncs.done.load(SeqCst) >= ticket {
            return Ok(());
        }
        let waited = asked.elapsed();
        let covers = self.syncs.asked.load(SeqCst);
        // Free entries written before this flush are durable after it.
        let freeing = std::mem::take(&mut self.pending.lock().unwrap_or_else(|e| e.into_inner()).freeing);
        let t = std::time::Instant::now();
        if let Err(e) = self.device.flush().await {
            self.pending.lock().unwrap_or_else(|e| e.into_inner()).freeing.extend(freeing);
            return Err(e);
        }
        let data = t.elapsed();
        self.pending.lock().unwrap_or_else(|e| e.into_inner()).released.extend(freeing);
        let t = std::time::Instant::now();
        let wrote = publish().await?;
        let entries = t.elapsed();
        let t = std::time::Instant::now();
        if wrote {
            self.device.flush().await?;
        }
        let after = t.elapsed();
        self.syncs.done.fetch_max(covers, SeqCst);
        // Where a slow sync's time went (#582: an ext4 unmount on an SMR X9
        // took 5-22 s in its flush): queued behind the slab's last sync, the
        // device's cache flush before the entries, writing them, the flush
        // after them. Said past 2 s, on the console an install shows.
        let total = asked.elapsed();
        if total >= SLOW_SYNC {
            tracing::warn!(
                "slab sync on {} took {:.1} s: {:.1} s waiting for the slab's previous sync, {:.1} s flushing the data, \
                 {:.1} s writing slot entries, {:.1} s flushing them; {} caller(s) covered (#582)",
                self.device.id().path,
                total.as_secs_f64(),
                waited.as_secs_f64(),
                data.as_secs_f64(),
                entries.as_secs_f64(),
                after.as_secs_f64(),
                covers + 1 - ticket
            );
        }
        Ok(())
    }
}

/// A slab sync this long says where its time went (#582).
const SLOW_SYNC: std::time::Duration = std::time::Duration::from_secs(2);

/// Frees slots the eraser overwrote (#286), with no slab or registry lock
/// held (#521).
///
/// The eraser freed each slot under the registry's write lock, one table
/// write after another: on pvetest3 (12.74) that held the registry 1-2 s a
/// batch, and every listing, allocation and volume I/O that reads the
/// registry waited behind it. An erasing slot is nobody's and nothing but
/// the eraser changes it, so its free entry is written here with only the
/// table's own page lock, one write a page.
pub struct EraseFinisher {
    pending: Arc<std::sync::Mutex<Pending>>,
    table: Arc<super::slottable::SlotTable>,
}

impl EraseFinisher {
    /// Free `slots`: their free entries written, then each `freeing`
    /// (reusable once a flush makes the entry durable). A slot no longer
    /// waiting for or taken by the eraser is left alone. The slots freed.
    pub async fn finish(&self, slots: &[u64]) -> DriveResult<Vec<u64>> {
        let mut idxs: Vec<u64> = slots.to_vec();
        idxs.sort_unstable();
        idxs.dedup();
        let erasing = |p: &Pending, idx: &u64| p.erasing_now.contains_key(idx) || p.erasing.contains_key(idx);
        idxs.retain(|i| erasing(&self.pending.lock().unwrap_or_else(|e| e.into_inner()), i));
        if idxs.is_empty() {
            return Ok(idxs);
        }
        let free = Slot::free().to_bytes();
        let entries: Vec<(u64, [u8; SLOT_ENTRY_SIZE as usize])> = idxs.iter().map(|&i| (i, free)).collect();
        let pending = self.pending.clone();
        let wrote = self
            .table
            .write_checked(&entries, || {
                let p = pending.lock().unwrap_or_else(|e| e.into_inner());
                idxs.iter().all(|i| erasing(&p, i))
            })
            .await?;
        if !wrote {
            // Only the eraser takes a slot off the queue: not reached.
            return Ok(Vec::new());
        }
        // `freeing` only now the entry is on the device (#171): a flush that
        // releases the slot for reuse covers its free entry.
        let mut p = self.pending.lock().unwrap_or_else(|e| e.into_inner());
        for &idx in &idxs {
            let job = p.erasing_now.remove(&idx).or_else(|| p.erasing.remove(&idx));
            if let Some((_, vol)) = job {
                if let Some(n) = p.erasing_by_volume.get_mut(&vol) {
                    *n -= 1;
                    if *n == 0 {
                        p.erasing_by_volume.remove(&vol);
                    }
                }
            }
            // The device says free now: memory need not say it too.
            if p.unpublished.contains(&idx) {
                p.entries.insert(idx, Slot::free());
            } else {
                p.entries.remove(&idx);
            }
            p.freeing.push(idx);
        }
        Ok(idxs)
    }
}

/// What a batch that let slots go ([`Slab::dec_ref_batch_deferred`]) still
/// has to do on the device, done with no slab or registry lock held (#761):
/// the freed and `Erasing` entries written, the freed slots discarded, and
/// only then each freed slot `freeing` (reusable once a flush makes its entry
/// durable) and each erasing slot queued for the eraser.
///
/// forge1 14.11: a container root's delete held the extent map and the slab
/// registry for 7+ minutes on a table write to the node-data set, whose
/// server was stuck; every volume's I/O waited on those two locks, and the
/// apiserver never listened. Until `finish` runs, the slots are in no free
/// map and no erase queue: nothing takes them, and memory says what the
/// device will.
#[must_use = "the slots are let go only once finish has run"]
pub struct FreeFinisher {
    pending: Arc<std::sync::Mutex<Pending>>,
    table: Arc<super::slottable::SlotTable>,
    discarder: SlotDiscarder,
    freed: Vec<u64>,
    erasing: Vec<(u64, super::erase::EraseLevel, VolumeId)>,
}

impl FreeFinisher {
    pub fn is_empty(&self) -> bool {
        self.freed.is_empty() && self.erasing.is_empty()
    }

    /// The slab whose slots these are.
    pub fn slab(&self) -> uuid::Uuid {
        self.discarder.slab
    }

    /// Write, discard, release. A failed write leaves the slots out of every
    /// free map until the next start recounts them: never reused with the
    /// device still naming their old owner.
    pub async fn finish(self) -> DriveResult<()> {
        if self.is_empty() {
            return Ok(());
        }
        let mut entries: Vec<(u64, [u8; SLOT_ENTRY_SIZE as usize])> = Vec::with_capacity(self.freed.len() + self.erasing.len());
        {
            let p = self.pending.lock().unwrap_or_else(|e| e.into_inner());
            for &idx in &self.freed {
                entries.push((idx, Slot::free().to_bytes()));
            }
            for (idx, _, _) in &self.erasing {
                let slot = p.entries.get(idx).cloned();
                if let Some(slot) = slot {
                    entries.push((*idx, slot.to_bytes()));
                }
            }
        }
        entries.sort_unstable_by_key(|e| e.0);
        self.table.write(&entries).await?;
        if !self.freed.is_empty() {
            self.discarder.discard(&self.freed).await;
        }
        let mut p = self.pending.lock().unwrap_or_else(|e| e.into_inner());
        for &idx in &self.freed {
            // The device says free: memory need not say it too.
            if !p.unpublished.contains(&idx) {
                p.entries.remove(&idx);
            }
            p.freeing.push(idx);
        }
        for (idx, level, vol) in self.erasing {
            p.entries.remove(&idx);
            if p.erasing.insert(idx, (level, vol)).is_none() {
                *p.erasing_by_volume.entry(vol).or_default() += 1;
            }
        }
        Ok(())
    }
}

/// Discards freed slots on a slab's device, with no lock on the slab (#521).
pub struct SlotDiscarder {
    device: Arc<dyn BlockDevice>,
    slab: uuid::Uuid,
    data_offset: u64,
    slot_size: u64,
}

impl SlotDiscarder {
    /// See [`Slab::discard_slots`]. Only for slots that cannot be taken by
    /// anything before this returns: already out of the bitmap, or still owned.
    pub async fn discard(&self, slot_indices: &[u64]) {
        let mut sorted: Vec<u64> = slot_indices.to_vec();
        sorted.sort_unstable();
        sorted.dedup();
        let mut slots = sorted.into_iter();
        let Some(first) = slots.next() else { return };
        let (mut run_start, mut run_end) = (first, first); // inclusive
        for idx in slots {
            if idx == run_end + 1 {
                run_end = idx;
            } else {
                self.discard_run(run_start, run_end).await;
                run_start = idx;
                run_end = idx;
            }
        }
        self.discard_run(run_start, run_end).await;
    }

    async fn discard_run(&self, first: u64, last: u64) {
        let offset = self.data_offset + first * self.slot_size;
        let len = (last - first + 1) * self.slot_size;
        if let Err(e) = self.device.discard(offset, len).await {
            tracing::debug!("slab {}: discard of slots {first}..={last} failed: {e}", self.slab);
        }
    }
}

/// [`Slab::sync`] for a slab in a registry, never holding the registry
/// across a device flush (#269).
///
/// The registry's read lock is taken only to snapshot confirmed entries;
/// table writes and the two surrounding flushes hold nothing. On server3's
/// spinning disk a flush took seconds, and a reader held across it let the first
/// allocation queue for the write lock, after which every read of every
/// volume queued behind that: the node's I/O and its API stopped for as long
/// as the flow-over kept flushing.
pub async fn sync_registered(
    registry: &crate::lockwatch::TrackedRwLock<super::slab_registry::SlabRegistry>,
    id: SlabId,
) -> DriveResult<()> {
    let handle = match registry.read().await.get(&id) {
        Some(slab) => slab.sync_handle(),
        None => return Ok(()),
    };
    // The pages the publish will write, read now with no lock held (#155,
    // #269): a page read under the registry would hold every volume's I/O.
    let ready: Vec<u64> = handle.pending.lock().unwrap_or_else(|e| e.into_inner()).ready.iter().copied().collect();
    handle.table.prefetch(ready).await;
    let publisher = handle.clone();
    handle
        .run(|| async move {
            // The entries are read under the registry and written with
            // nothing held (#364): a table write is device I/O, and a reader
            // held across it queues every allocation, then every reader.
            // Something changed between the two: read them again without
            // falling back to a device write under the registry read guard.
            loop {
                let entries = {
                    let r = registry.read().await;
                    match r.get(&id) {
                        Some(slab) => slab.ready_entries(),
                        None => return Ok(false),
                    }
                };
                if let Some(wrote) = publisher.publish_unlocked(entries).await? {
                    return Ok(wrote);
                }
                tokio::task::yield_now().await;
            }
        })
        .await?;
    // The next step of the table ahead of need, with no lock held (#363).
    let ahead = registry.read().await.get(&id).and_then(|s| s.commit_ahead());
    if let Some((commit, device, header)) = ahead {
        tokio::spawn(async move {
            if let Err(e) = commit_step(&commit, &device, header).await {
                tracing::warn!("slab {id}: committing the next part of the slot table: {e}");
            }
            commit.ahead.store(false, std::sync::atomic::Ordering::SeqCst);
        });
    }
    Ok(())
}

/// Where a slab's own `volumes.dat` copies are, to write one with no lock
/// held (#269). See [`Slab::write_metadata`].
pub struct MetadataWriter {
    id: SlabId,
    device: Arc<dyn BlockDevice>,
    meta_offset: u64,
    meta_size: u64,
    version: u32,
}

/// A slab's table, to read with no lock held: [`Slab::view_source`].
pub struct ViewSource {
    pub slab: SlabId,
    table: Arc<super::slottable::SlotTable>,
    total: u64,
    pending: Arc<std::sync::Mutex<Pending>>,
    opened_view: Arc<std::sync::Mutex<Option<(u64, Vec<(u64, Slot)>)>>>,
    sums: Option<Arc<super::sums::Summed>>,
}

impl ViewSource {
    /// Every slot not free, as the engine has it now: the device's table
    /// with the entries changed in memory applied. Not the slots that hold
    /// the slab's checksums (#869): they are no volume's, and nothing that
    /// reads the table may move or free them.
    pub async fn read(&self) -> DriveResult<Vec<(u64, Slot)>> {
        let opened = self.opened_view.lock().unwrap_or_else(|e| e.into_inner()).take();
        let entries = match opened {
            Some((epoch, slots)) if epoch == self.table.epoch() && epoch % 2 == 0 => slots,
            _ => self.table.scan(self.total).await?,
        };
        let mut map: std::collections::BTreeMap<u64, Slot> =
            entries.into_iter().collect();
        let p = self.pending.lock().unwrap_or_else(|e| e.into_inner());
        for (idx, slot) in &p.entries {
            if p.unpublished.contains(idx) || slot.state != SlotState::Free {
                map.insert(*idx, slot.clone());
            } else {
                map.remove(idx);
            }
        }
        if let Some(s) = &self.sums {
            map.retain(|idx, slot| slot.volume_id.0 != super::sums::OWNER || !s.layout().holds(*idx));
        }
        Ok(map.into_iter().collect())
    }

    /// The table's write epoch now.
    pub fn epoch(&self) -> u64 {
        self.table.epoch()
    }

    /// The slots `idxs` as the engine has them, each with the table epoch
    /// it was read at, read with the table's writes held off a page at a
    /// time (#867): the device's entry and the one changed in memory agree
    /// at that epoch, whatever else writes the slab meanwhile. Neither
    /// registry guard is held, only this table's page lock for one page:
    /// what an off-lock read that keeps being overtaken falls back to. An
    /// index past the table has no slot.
    pub async fn slots_held(&self, idxs: &[u64]) -> DriveResult<HashMap<u64, (u64, Slot)>> {
        let mut out = HashMap::with_capacity(idxs.len());
        self.table.read_many_held(idxs, |pre| {
            // The page lock is still held: a publish removes an entry from
            // memory only after its write, so an entry is either here or
            // already what `pre` read.
            let p = self.pending.lock().unwrap_or_else(|e| e.into_inner());
            for (idx, slot) in pre.entries {
                if idx < self.total {
                    out.insert(idx, (pre.epoch, p.entries.get(&idx).cloned().unwrap_or(slot)));
                }
            }
        }).await?;
        Ok(out)
    }
}

/// A slot to overwrite (#286), taken from a slab with
/// [`Slab::take_erasing`]: the device and range, written with no lock held.
#[derive(Clone)]
pub struct EraseJob {
    pub slab: SlabId,
    pub slot: u64,
    pub device: Arc<dyn BlockDevice>,
    pub offset: u64,
    pub len: u64,
    pub level: super::erase::EraseLevel,
    /// The volume the slot belonged to (its owner when it was shared).
    pub volume: VolumeId,
}

/// One [`Slab::sync`] at a time, and one for many callers (#264).
///
/// Every caller is numbered when it asks. A sync covers every caller numbered
/// before it began: their writes had completed when they asked, so its first
/// device flush made their data durable, and the slots they confirmed were in
/// the `ready` set it published. A caller that finds such a sync finished
/// while it waited returns without flushing again.
///
/// Serialising also closes a hole the unserialised sync had: two volumes'
/// flushes on one slab, the second taking an empty `ready` set because the
/// first had just taken it, returned before the first had written those
/// entries — a FLUSH acknowledged with its slots still unpublished (#171).
#[derive(Default)]
struct SyncGate {
    asked: std::sync::atomic::AtomicU64,
    done: std::sync::atomic::AtomicU64,
    running: tokio::sync::Mutex<()>,
}

/// The write-ordering rule for a slot (#171): **its table entry reaches the
/// device only after its data is durable.** A drive with a write-back cache
/// may keep any subset of what it was sent when the power goes, so an entry
/// written beside a slot's data can survive while the data does not — and
/// recovery then maps the extent to a slot that never got it, losing what the
/// consumer fsync'd in the rest of that extent.
///
/// So a slot taken with [`Slab::allocate_deferred`] is *unpublished*: it is
/// allocated in memory, and every table sector written meanwhile shows it
/// free, as the device does. Once its data is written the caller
/// [`confirm`](Slab::confirm)s it; [`sync`](Slab::sync) then flushes the
/// device (the data is durable), writes the entries, and flushes again.
///
/// The mirror of it for a free: **a slot is not reused until its free entry is
/// durable.** Otherwise a power cut can keep the new tenant's data and the old
/// owner's entry, and recovery maps the old owner's extent to someone else's
/// bytes.
#[derive(Default)]
struct Pending {
    /// Allocated in memory; the device still says free.
    unpublished: HashSet<u64>,
    /// Entries to write at the next sync: confirmed slots, and share counts
    /// that moved.
    ready: std::collections::BTreeSet<u64>,
    /// Freed, the free entry written but not yet flushed: not reusable.
    freeing: Vec<u64>,
    /// Freed and flushed: reusable, not yet back in the bitmap.
    released: Vec<u64>,
    /// Marked `Erasing`, waiting for the eraser (#286): the level asked for
    /// and the volume the slot was allocated for.
    erasing: std::collections::BTreeMap<u64, (super::erase::EraseLevel, VolumeId)>,
    /// Taken by the eraser, being overwritten.
    erasing_now: HashMap<u64, (super::erase::EraseLevel, VolumeId)>,
    /// Entries that differ from the device (#155): allocated and not yet
    /// published (the device says free), and changes written at the next
    /// sync or the next write of their page. Everything else is read from
    /// the device.
    entries: HashMap<u64, Slot>,
    /// Erasing slots (waiting or taken) by the volume they belonged to.
    erasing_by_volume: HashMap<VolumeId, u64>,
}

impl Slab {
    /// Format a device as a new slab.
    ///
    /// No embedded metadata region — see [`SlabFormat`] for a slab that
    /// carries its own volume metadata.
    pub async fn format(
        device: Arc<dyn BlockDevice>,
        slot_size: u64,
        tier: StorageTier,
    ) -> DriveResult<Self> {
        Slab::format_with(device, SlabFormat::new(slot_size, tier)).await
    }

    /// Format a device as a new slab, choosing what it reserves.
    pub async fn format_with(
        device: Arc<dyn BlockDevice>,
        opts: SlabFormat,
    ) -> DriveResult<Self> {
        let slot_size = opts.slot_size;
        let tier = opts.tier;
        let capacity = device.capacity_bytes();

        // Two copies, each starting on a 4 KiB boundary. A v2 region (#158)
        // is never smaller than its own auto size: callers size regions by
        // v1's rule, and a tree of every extent needs room in proportion.
        let wanted = if opts.version == SLAB_VERSION_2 && opts.metadata_bytes > 0 {
            opts.metadata_bytes.max(auto_metadata_bytes_v2(capacity, slot_size))
        } else {
            opts.metadata_bytes
        };
        let meta_size = align_up(wanted, 2 * META_ALIGN);
        let meta_offset = if meta_size > 0 { HEADER_SIZE } else { 0 };
        let table_offset = HEADER_SIZE + meta_size;

        // Calculate how many slots fit: we need header + metadata + table + data
        // table_size = total_slots * SLOT_ENTRY_SIZE
        // data_size = total_slots * slot_size
        // capacity >= table_offset + total_slots * (SLOT_ENTRY_SIZE + slot_size)
        let usable = capacity.saturating_sub(table_offset);
        let per_slot = SLOT_ENTRY_SIZE + slot_size;
        if per_slot == 0 || usable < per_slot {
            return Err(DriveError::Other(anyhow::anyhow!(
                "device too small for slab ({capacity} bytes, {meta_size} reserved for metadata)"
            )));
        }
        let total_slots = usable / per_slot;
        // Room for growth: as many entries as a device of `grow_to` bytes
        // would need, never fewer than fit now.
        let table_capacity = total_slots.max(opts.grow_to / slot_size.max(1));
        let table_size = table_capacity * SLOT_ENTRY_SIZE;

        // Align data offset to slot_size boundary
        let raw_data_offset = table_offset + table_size;
        let data_offset = align_up(raw_data_offset, slot_size);

        // Recalculate: data region must fit
        let data_region = capacity.saturating_sub(data_offset);
        let total_slots = total_slots.min(data_region / slot_size);

        if total_slots == 0 {
            return Err(DriveError::Other(anyhow::anyhow!(
                "device too small for even one slot"
            )));
        }
        // Format v1 keeps slot indexes in 32 bits on disk (#158): a slab past
        // 4 Gi slots needs format v2 (larger slots until then).
        if opts.version != SLAB_VERSION_2 && table_capacity > u32::MAX as u64 {
            return Err(DriveError::Other(anyhow::anyhow!(
                "{total_slots} slots ({} reserved for growth) is more than slab format v1 \
                 holds (4 Gi): use larger slots",
                table_capacity
            )));
        }

        let slab_uuid = Uuid::new_v4();
        let device_uuid = device.id().uuid;
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();

        let header = SlabHeader {
            slab_uuid,
            device_uuid,
            slot_size,
            total_slots,
            free_slots: total_slots,
            data_offset,
            table_offset,
            create_time: now,
            update_time: now,
            tier,
            flags: if opts.dedicated { FLAG_DEDICATED } else { 0 },
            role: opts.role,
            meta_offset,
            meta_size,
            table_capacity: table_capacity.max(total_slots),
            table_room: table_capacity.max(total_slots),
            span: total_slots,
            partner: Uuid::nil(), moved_to: Uuid::nil(), sums_slot: 0, sums_id: 0,
            checksum: 0,
            version: if opts.version == SLAB_VERSION_2 { SLAB_VERSION_2 } else { SLAB_VERSION },
        };
        // Format 2 commits the table in steps (#363): one now, whatever the
        // drive's size. Format 1 is read by engines that know no steps, so
        // its whole table is zeroed as before.
        let room = header.table_room;
        let committed_cap = if header.version == SLAB_VERSION_2 {
            total_slots.min(opts.commit_step).div_ceil(64).saturating_mul(64).min(room)
        } else {
            room
        };
        let mut header = header;
        header.table_capacity = committed_cap;
        header.total_slots = total_slots.min(committed_cap);

        // Write header
        let header_bytes = header.to_bytes();
        device.write(0, &header_bytes).await?;

        // Invalidate both metadata copies before anything can read them: a
        // reused device could otherwise hand back a previous slab's volumes.
        if meta_size > 0 && header.version == SLAB_VERSION_2 {
            // An empty v2 store (#158).
            crate::volume::metav2::MetaV2::format(device.clone(), meta_offset, meta_size)
                .await
                .map_err(|e| DriveError::Other(anyhow::anyhow!("metadata region: {e}")))?;
        } else if meta_size > 0 {
            let zero = vec![0u8; META_ALIGN as usize];
            device.write(meta_offset, &zero).await?;
            device.write(meta_offset + meta_size / 2, &zero).await?;
        }

        // Write zeroed slot table (padded to device block_size for alignment):
        // the committed part (#363). The rest is zeroed a step at a time,
        // before the header names it.
        let table_bytes = committed_cap as usize * SLOT_ENTRY_SIZE as usize;
        let bs = device.block_size() as usize;
        let padded_table = if bs > 1 && table_bytes % bs != 0 {
            table_bytes.div_ceil(bs) * bs
        } else {
            table_bytes
        };
        write_zeros(&device, table_offset, padded_table as u64).await?;
        device.flush().await?;

        let id = SlabId(slab_uuid);
        let commit = Arc::new(Commit::new(committed_cap, total_slots, room));
        commit.step.store(opts.commit_step, std::sync::atomic::Ordering::SeqCst);
        let committed = commit.committed();
        let free_bitmap = super::freemap::FreeMap::new(committed as usize, true);
        let table = Arc::new(super::slottable::SlotTable::new(device.clone(), table_offset, data_offset));

        Ok(Slab {
            id,
            header,
            device,
            sums: None,
            sums_stale: false,
            tier,
            free_bitmap,
            table,
            opened_view: Default::default(),
            free_count: committed,
            commit,
            pending: Default::default(),
            syncs: Default::default(),
            erase: Default::default(),
            erase_now: None,
            retired_for_erase: 0,
        })
    }

    /// Open an existing slab from a device.
    pub async fn open(device: Arc<dyn BlockDevice>) -> DriveResult<Self> {
        // Read header
        let mut header_buf = vec![0u8; HEADER_SIZE as usize];
        device.read(0, &mut header_buf).await?;
        let mut header = SlabHeader::from_bytes(&header_buf)?;
        // A partition made smaller under its slab (#894): what was past the
        // end is gone, and nothing is served, written or freed on a guess.
        let needs = header.data_offset.saturating_add(header.span.saturating_mul(header.slot_size));
        let has = device.capacity_bytes();
        if needs > has {
            return Err(DriveError::Other(anyhow::anyhow!(
                "slab {} takes {needs} bytes and its device has {has}: the device was made smaller. \
                 Nothing was written; make it at least {needs} bytes again",
                header.slab_uuid
            )));
        }

        // The committed part of the table only (#363): entries past it were
        // never written.
        let commit = Arc::new(Commit::new(header.table_capacity, header.span, header.table_room));
        let total_slots = commit.committed() as usize;
        let table = Arc::new(super::slottable::SlotTable::new(
            device.clone(),
            header.table_offset,
            header.data_offset,
        ));

        // The table in one pass. Keep only a small occupied list for immediate
        // adoption; a full slab's open must not retain millions of records
        // per in-flight scan (#307).
        const OPEN_VIEW_LIMIT: usize = 65_536;
        let mut free_bitmap = super::freemap::FreeMap::new(total_slots, true);
        let mut pending = Pending::default();
        let mut used = 0u64;
        let mut opened = Vec::new();
        let mut cacheable = true;
        let mut sums_slots: HashSet<u64> = HashSet::new();
        table.scan_with(total_slots as u64, |i, slot| {
            let i = i as usize;
            if i >= total_slots {
                return;
            }
            free_bitmap.set(i, false);
            used += 1;
            if slot.volume_id.0 == super::sums::OWNER && slot.state.is_owned() {
                sums_slots.insert(i as u64);
            }
            if slot.state == SlotState::Erasing {
                // An erase a stop or a power cut interrupted: resumed (#286).
                let level = super::erase::EraseLevel::from_code(slot.ref_count);
                pending.erasing.insert(i as u64, (level, slot.volume_id));
                *pending.erasing_by_volume.entry(slot.volume_id).or_default() += 1;
            }
            if cacheable {
                if opened.len() < OPEN_VIEW_LIMIT {
                    opened.push((i as u64, slot));
                } else {
                    opened.clear();
                    cacheable = false;
                }
            }
        }).await?;
        let free_count = total_slots as u64 - used;
        let opened_epoch = table.epoch();

        // The slab's checksums (#869): only while every slot they are in is
        // still theirs. An engine from before them frees those slots (nothing
        // maps them) and writes data without them.
        let mut sums = None;
        let mut sums_stale = false;
        if header.sums_slot != 0 {
            let first = header.sums_slot - 1;
            let layout = if sums_slots.contains(&first) {
                super::sums::Layout::read(device.as_ref(), first, header.sums_id, header.slot_size, header.data_offset).await?
            } else {
                None
            };
            match layout {
                Some(l) if l.runs.iter().all(|(at, n)| (*at..at + n).all(|s| sums_slots.contains(&s))) => {
                    sums = Some(Arc::new(super::sums::Summed::open(device.clone(), l).await?));
                }
                _ => {
                    tracing::warn!(slab = %header.slab_uuid, "the slab's checksums are not whole (an older engine ran, or their directory is lost): not used");
                    header.sums_slot = 0;
                    header.sums_id = 0;
                    sums_stale = true;
                }
            }
        }
        let device: Arc<dyn BlockDevice> = match &sums {
            Some(s) => s.clone(),
            None => device,
        };

        let id = SlabId(header.slab_uuid);
        let tier = header.tier;

        Ok(Slab {
            id,
            header,
            device,
            sums,
            sums_stale,
            tier,
            free_bitmap,
            table,
            opened_view: Arc::new(std::sync::Mutex::new(cacheable.then_some((opened_epoch, opened)))),
            free_count,
            commit,
            pending: Arc::new(std::sync::Mutex::new(pending)),
            syncs: Default::default(),
            erase: Default::default(),
            erase_now: None,
            retired_for_erase: 0,
        })
    }

    /// The slab's checksums (#869), if it has them.
    pub fn sums(&self) -> Option<&Arc<super::sums::Summed>> {
        self.sums.as_ref()
    }

    /// Before the engine takes the slab, and only then (nothing may hold its
    /// device yet): a header that names checksums not to be used is written
    /// without them, and checksums are made where `[checksums] create` says
    /// so. The slab serves either way.
    pub async fn prepare_sums(&mut self) {
        if self.sums_stale {
            if let Err(e) = self.name_sums(0, 0).await {
                tracing::warn!(slab = %self.id, "the header still names checksums that are not used: {e}");
            } else {
                self.sums_stale = false;
            }
        }
        use super::DriveType::{Emulated, Iscsi, NvmeTcp};
        let local = !matches!(self.device.device_type(), NvmeTcp | Iscsi | Emulated);
        if self.sums.is_none() && !self.sums_stale && local && super::sums::create() {
            match self.make_sums().await {
                Ok(()) => tracing::info!(slab = %self.id, "checksums made: every block written from now on is checked when read"),
                Err(e) => tracing::warn!(slab = %self.id, "no checksums on this slab: {e}"),
            }
        }
    }

    /// Give this slab checksums (#869), in slots of its own that are free.
    /// What is on it already has none until it is written, or scrubbed with
    /// its copies equal. Nothing may hold the slab's device yet.
    pub async fn make_sums(&mut self) -> DriveResult<()> {
        use super::sums::{Layout, Summed, BLOCK, OWNER};
        let refuse = |why: String| Err(DriveError::Other(anyhow::anyhow!(why)));
        if self.sums.is_some() {
            return Ok(());
        }
        let slot_size = self.header.slot_size;
        if self.header.version != SLAB_VERSION_2 {
            return refuse("the slab is format 1, its header has no room to name them".into());
        }
        if slot_size % BLOCK != 0 || self.header.data_offset % BLOCK != 0 {
            return refuse(format!("{slot_size}-byte slots are not whole 4 KiB blocks"));
        }
        let covered = self.total_slots();
        let need = Layout::slots_needed(covered, slot_size);
        if self.free_slots() < need * 4 {
            return refuse(format!("they take {need} slots and {} are free", self.free_slots()));
        }
        let mut slots = Vec::with_capacity(need as usize);
        let made = async {
            for i in 0..need {
                slots.push(self.allocate_deferred(VolumeId(OWNER), i, 1).await?);
            }
            let layout = Layout::new(rand::random::<u64>().max(1), slot_size, self.header.data_offset, covered, &slots);
            layout.write_new(self.device.as_ref()).await?;
            for s in &slots {
                self.confirm(*s);
            }
            // The store, then its slots' entries, then the header that names
            // it: a cut before the last leaves slots nothing maps, which the
            // collector frees.
            self.sync().await?;
            let summed = Summed::open(self.device.clone(), layout.clone()).await?;
            self.name_sums(layout.runs[0].0 + 1, layout.id).await?;
            Ok(summed)
        }
        .await;
        match made {
            Ok(summed) => {
                let summed = Arc::new(summed);
                self.device = summed.clone();
                self.sums = Some(summed);
                Ok(())
            }
            Err(e) => {
                for s in slots {
                    let _ = self.free(s).await;
                }
                Err(e)
            }
        }
    }

    async fn name_sums(&mut self, slot: u64, id: u64) -> DriveResult<()> {
        // With the step lock: a step writes the header too (#363).
        let commit = self.commit.clone();
        let _g = commit.lock.lock().await;
        let mut h = self.header_now();
        h.sums_slot = slot;
        h.sums_id = id;
        super::write_exact(self.device.as_ref(), 0, &h.to_bytes()).await?;
        self.device.flush().await?;
        self.header = h;
        Ok(())
    }

    /// Allocate a slot for a volume's virtual extent.
    pub async fn allocate(
        &mut self,
        volume_id: VolumeId,
        vext_idx: u64,
    ) -> DriveResult<u64> {
        self.allocate_gen(volume_id, vext_idx, 1).await
    }

    /// Allocate a slot whose table entry waits for its data (#171): nothing
    /// is written now. The caller writes the slot, then
    /// [`confirm`](Self::confirm)s it; the entry reaches the device at the next
    /// [`sync`](Self::sync), after the data is durable. Until then the device
    /// says the slot is free, so a power cut leaves the extent where it was.
    pub async fn allocate_deferred(
        &mut self,
        volume_id: VolumeId,
        vext_idx: u64,
        generation: u64,
    ) -> DriveResult<u64> {
        let idx = self.take_slot_or_flush(volume_id, vext_idx, generation).await?;
        self.pending.lock().unwrap_or_else(|e| e.into_inner()).unpublished.insert(idx);
        Ok(idx)
    }

    /// Take a slot entirely in memory for a caller that holds the registry
    /// only across this step. Its table entry remains unpublished until the
    /// caller writes data, confirms it and syncs outside the registry lock.
    pub fn allocate_pending(&mut self, volume_id: VolumeId, vext_idx: u64) -> DriveResult<Option<u64>> {
        self.take_committed();
        self.absorb_released();
        if self.free_count == 0 {
            return Ok(None);
        }
        let idx = self.take_slot(volume_id, vext_idx, 1)?;
        self.pending.lock().unwrap_or_else(|e| e.into_inner()).unpublished.insert(idx);
        Ok(Some(idx))
    }

    /// What a full slab needs to free durable slots or commit its next
    /// table step with no global registry guard held.
    pub fn allocation_capacity(&self) -> SlabAllocationCapacity {
        SlabAllocationCapacity {
            device: self.device.clone(),
            pending: self.pending.clone(),
            commit: self.commit.clone(),
            header: self.header_now(),
        }
    }

    /// The slot's data is written: its entry may be published at the next
    /// [`sync`](Self::sync). A no-op for a slot already on the device.
    /// Whether a slot was taken and its entry is not on the device yet: a
    /// write into it is durable only once a sync publishes the entry (#409).
    pub fn is_unpublished(&self, slot_idx: u64) -> bool {
        self.pending.lock().unwrap_or_else(|e| e.into_inner()).unpublished.contains(&slot_idx)
    }

    pub fn confirm(&self, slot_idx: u64) {
        let mut p = self.pending.lock().unwrap_or_else(|e| e.into_inner());
        if p.unpublished.contains(&slot_idx) {
            p.ready.insert(slot_idx);
        }
    }

    /// Whether any confirmed slot is waiting for [`sync`](Self::sync).
    pub fn has_ready(&self) -> bool {
        !self.pending.lock().unwrap_or_else(|e| e.into_inner()).ready.is_empty()
    }

    /// Make everything written to this slab so far durable, in the order a
    /// power cut requires: flush the device (every confirmed slot's data is
    /// on the media), write the confirmed slots' table entries, flush again.
    /// With nothing waiting, one flush.
    pub async fn sync(&self) -> DriveResult<()> {
        self.sync_handle().run(|| self.publish_ready()).await
    }

    /// What a sync needs, to run it with no lock on this slab (#269).
    pub fn sync_handle(&self) -> SlabSyncHandle {
        SlabSyncHandle {
            device: self.device.clone(),
            pending: self.pending.clone(),
            syncs: self.syncs.clone(),
            table: self.table.clone(),
        }
    }

    /// Write the entries of the slots confirmed since the last sync (their
    /// data is durable: the sync flushed first). Whether any were written.
    async fn publish_ready(&self) -> DriveResult<bool> {
        let (ready, newly): (Vec<u64>, Vec<u64>) = {
            let mut p = self.pending.lock().unwrap_or_else(|e| e.into_inner());
            let ready: Vec<u64> = std::mem::take(&mut p.ready).into_iter().collect();
            let newly = ready.iter().copied().filter(|r| p.unpublished.remove(r)).collect();
            (ready, newly)
        };
        if ready.is_empty() {
            return Ok(false);
        }
        if let Err(e) = self.persist_slots(&ready).await {
            // Not on the device: they wait for the next sync.
            let mut p = self.pending.lock().unwrap_or_else(|e| e.into_inner());
            p.unpublished.extend(newly);
            p.ready.extend(ready);
            return Err(e);
        }
        Ok(true)
    }

    /// The confirmed slots' entries as they are to be published, read with
    /// this slab borrowed and nothing changed (#364): the caller writes them
    /// through [`SlabSyncHandle::publish_unlocked`] once it has let go.
    fn ready_entries(&self) -> Vec<(u64, [u8; SLOT_ENTRY_SIZE as usize])> {
        // Every entry waiting differs from the device, so memory holds it; one
        // memory no longer holds was written since by its own write.
        let mut p = self.pending.lock().unwrap_or_else(|e| e.into_inner());
        let mut out = Vec::with_capacity(p.ready.len());
        let mut written = Vec::new();
        for &idx in &p.ready {
            match p.entries.get(&idx) {
                Some(slot) => out.push((idx, slot.to_bytes())),
                None if !p.unpublished.contains(&idx) => written.push(idx),
                // Allocated slots are always held (take_slot): not reached.
                None => {}
            }
        }
        for idx in written {
            p.ready.remove(&idx);
        }
        out
    }

    /// Put slots whose free is durable back in the bitmap.
    fn absorb_released(&mut self) {
        let released = std::mem::take(&mut self.pending.lock().unwrap_or_else(|e| e.into_inner()).released);
        for idx in released {
            // Freed and the free on the device: nothing can have taken it,
            // since it was in no free map.
            if !self.free_bitmap.is_free(idx as usize) {
                self.free_bitmap.set(idx as usize, true);
                self.free_count += 1;
            }
        }
    }

    /// [`take_slot`](Self::take_slot), and if the only free slots are ones
    /// whose free is not yet durable, flush to make it so and take one.
    async fn take_slot_or_flush(&mut self, volume_id: VolumeId, vext_idx: u64, generation: u64) -> DriveResult<u64> {
        self.take_committed();
        self.absorb_released();
        if self.free_count == 0 {
            let freeing = std::mem::take(&mut self.pending.lock().unwrap_or_else(|e| e.into_inner()).freeing);
            if !freeing.is_empty() {
                if let Err(e) = self.device.flush().await {
                    self.pending.lock().unwrap_or_else(|e| e.into_inner()).freeing.extend(freeing);
                    return Err(e);
                }
                self.pending.lock().unwrap_or_else(|e| e.into_inner()).released.extend(freeing);
                self.absorb_released();
            }
        }
        if self.free_count == 0 && !self.commit.whole() {
            // Nothing committed is free and no step ran ahead of need (#363):
            // take one now, under the caller's lock. Rare: a step is a TiB
            // of 1 MiB slots, and the sync path commits ahead.
            commit_step(&self.commit, &self.device, self.header_now()).await?;
            self.take_committed();
        }
        self.take_slot(volume_id, vext_idx, generation)
    }

    /// Take into the free map what a step committed since (#363).
    fn take_committed(&mut self) {
        let committed = self.commit.committed() as usize;
        let len = self.free_bitmap.len();
        if committed > len {
            self.free_bitmap.resize(committed, true);
            self.free_count += (committed - len) as u64;
        }
    }

    /// The header as it is now: the committed part as the shared state has
    /// it (#363).
    fn header_now(&self) -> SlabHeader {
        use std::sync::atomic::Ordering::SeqCst;
        let mut h = self.header.clone();
        let cap = self.commit.cap.load(SeqCst);
        let span = self.commit.span.load(SeqCst);
        h.table_capacity = cap;
        h.span = span;
        h.total_slots = span.min(cap);
        h
    }

    /// When the committed part is running short, what a step needs, to take
    /// it with no lock held (#363): see [`sync_registered`].
    fn commit_ahead(&self) -> Option<(Arc<Commit>, Arc<dyn BlockDevice>, SlabHeader)> {
        use std::sync::atomic::Ordering::SeqCst;
        if self.commit.whole() {
            return None;
        }
        let committed = self.commit.committed();
        let free_committed = self.free_count + committed.saturating_sub(self.free_bitmap.len() as u64);
        let step = self.commit.step.load(SeqCst);
        if free_committed >= step / 4 && free_committed * 4 >= committed {
            return None;
        }
        if self.commit.ahead.swap(true, SeqCst) {
            return None;
        }
        Some((self.commit.clone(), self.device.clone(), self.header_now()))
    }

    /// Mark a slot free in memory. A slot never published goes straight back
    /// to the bitmap (the device already says free); one that was is held
    /// until its free entry is durable. Returns whether the entry must be
    /// written.
    ///
    /// With an erase level set (#286) the slot is marked `Erasing` instead,
    /// kept out of the bitmap, and queued for the eraser, which frees it
    /// the same way once it is overwritten; its entry is written either way,
    /// so an erase a power cut interrupts is resumed.
    async fn retire(&mut self, idx: usize) -> DriveResult<bool> {
        let level = self.erase_now.unwrap_or(self.erase).max(self.erase);
        if level != super::erase::EraseLevel::None {
            let old = self.slot_now(idx as u64).await?;
            let mut p = self.pending.lock().unwrap_or_else(|e| e.into_inner());
            p.entries.insert(
                idx as u64,
                Slot {
                    state: SlotState::Erasing,
                    volume_id: old.volume_id,
                    virtual_extent_idx: old.virtual_extent_idx,
                    ref_count: level.code(),
                    generation: old.generation,
                },
            );
            p.ready.remove(&(idx as u64));
            // Never published or not, its bytes may be on the media.
            p.unpublished.remove(&(idx as u64));
            if p.erasing.insert(idx as u64, (level, old.volume_id)).is_none() {
                *p.erasing_by_volume.entry(old.volume_id).or_default() += 1;
                drop(p);
                self.retired_for_erase += 1;
            }
            return Ok(true);
        }
        let mut p = self.pending.lock().unwrap_or_else(|e| e.into_inner());
        p.ready.remove(&(idx as u64));
        if p.unpublished.remove(&(idx as u64)) {
            // The device already says free.
            p.entries.remove(&(idx as u64));
            drop(p);
            self.free_bitmap.set(idx, true);
            self.free_count += 1;
            Ok(false)
        } else {
            p.entries.insert(idx as u64, Slot::free());
            p.freeing.push(idx as u64);
            Ok(true)
        }
    }

    /// A slot's entry as the engine has it now: changed in memory, else as
    /// the device has it.
    async fn slot_now(&self, slot_idx: u64) -> DriveResult<Slot> {
        if let Some(s) = self.pending.lock().unwrap_or_else(|e| e.into_inner()).entries.get(&slot_idx) {
            return Ok(s.clone());
        }
        self.table.read(slot_idx).await
    }

    /// [`slot_now`](Self::slot_now), taking the device's entry from `pre`
    /// when the table has not been written since it was read (#438): what a
    /// batch under the registry lock reads instead of the device.
    async fn slot_with(&self, slot_idx: u64, pre: Option<&super::slottable::Preread>) -> DriveResult<Slot> {
        if let Some(s) = self.pending.lock().unwrap_or_else(|e| e.into_inner()).entries.get(&slot_idx) {
            return Ok(s.clone());
        }
        if let Some(p) = pre.filter(|p| p.epoch == self.table.epoch()) {
            if let Some(s) = p.entries.get(&slot_idx) {
                return Ok(s.clone());
            }
        }
        self.table.read(slot_idx).await
    }

    /// Whether `pre` still says what the device holds (#438).
    fn preread_valid(&self, pre: Option<&super::slottable::Preread>) -> bool {
        pre.is_some_and(|p| p.epoch == self.table.epoch())
    }

    /// Resolve a whole refcount batch from memory. A stale or incomplete
    /// preread asks the caller to reread after dropping its global guards.
    pub fn prepared_slots(
        &self,
        indices: &[u64],
        pre: Option<&super::slottable::Preread>,
    ) -> DriveResult<Option<HashMap<u64, Slot>>> {
        let epoch = self.table.epoch();
        let pending = self.pending.lock().unwrap_or_else(|e| e.into_inner());
        let mut slots = HashMap::with_capacity(indices.len());
        for &idx in indices {
            self.in_range(idx)?;
            let slot = pending.entries.get(&idx).or_else(|| {
                pre.filter(|p| p.epoch == epoch).and_then(|p| p.entries.get(&idx))
            });
            let Some(slot) = slot else { return Ok(None) };
            slots.insert(idx, slot.clone());
        }
        if self.table.epoch() != epoch { return Ok(None); }
        Ok(Some(slots))
    }

    /// Raise counts from a complete memory snapshot, with no device access.
    pub fn inc_ref_batch_prepared(&mut self, indices: &[u64], slots: &HashMap<u64, Slot>) -> DriveResult<()> {
        let mut pending = self.pending.lock().unwrap_or_else(|e| e.into_inner());
        for &idx in indices {
            let slot = slots.get(&idx).ok_or_else(|| DriveError::Other(anyhow::anyhow!("missing prepared slot {idx}")))?;
            if !slot.state.is_owned() { return Err(DriveError::Other(anyhow::anyhow!("cannot inc_ref on free slot {idx}"))); }
        }
        for &idx in indices {
            let slot = pending.entries.entry(idx).or_insert_with(|| slots[&idx].clone());
            slot.ref_count += 1;
            pending.ready.insert(idx);
        }
        Ok(())
    }

    /// Change an entry in memory; written by the next write of it.
    fn set_slot(&self, slot_idx: u64, slot: Slot) {
        self.pending.lock().unwrap_or_else(|e| e.into_inner()).entries.insert(slot_idx, slot);
    }

    /// The bytes the device should hold for a slot's entry: a slot not yet
    /// published is free there, whatever memory says.
    async fn entry_bytes(&self, slot_idx: u64) -> DriveResult<[u8; SLOT_ENTRY_SIZE as usize]> {
        if self.pending.lock().unwrap_or_else(|e| e.into_inner()).unpublished.contains(&slot_idx) {
            return Ok(Slot::free().to_bytes());
        }
        Ok(self.slot_now(slot_idx).await?.to_bytes())
    }

    /// Allocate a slot recording `generation` — a copy-on-write allocates
    /// at the old extent's generation plus one, so the slot table can tell
    /// the current slot of an extent from the one a clone still shares, and
    /// a mirror's legs all carry the same one.
    pub async fn allocate_gen(
        &mut self,
        volume_id: VolumeId,
        vext_idx: u64,
        generation: u64,
    ) -> DriveResult<u64> {
        let slot_idx = self.take_slot_or_flush(volume_id, vext_idx, generation).await?;
        // Only the slot entry is persisted here. The header's free_slots is
        // derived — `open` recounts it from the slot table — so writing it on
        // every allocation was a second disk round trip under the registry
        // lock for a value that is never read back authoritatively.
        self.persist_slot(slot_idx).await?;
        Ok(slot_idx)
    }

    /// Take the first free slot in memory, for `(volume, vext)`.
    fn take_slot(&mut self, volume_id: VolumeId, vext_idx: u64, generation: u64) -> DriveResult<u64> {
        if self.free_count == 0 {
            return Err(DriveError::Other(anyhow::anyhow!("slab full")));
        }
        let slot_idx = self.free_bitmap.first_free()
            .ok_or_else(|| DriveError::Other(anyhow::anyhow!("bitmap inconsistency")))?;
        self.free_bitmap.set(slot_idx, false);
        self.free_count -= 1;
        self.set_slot(
            slot_idx as u64,
            Slot { state: SlotState::Allocated, volume_id, virtual_extent_idx: vext_idx, ref_count: 1, generation },
        );
        // A slot taken again: what the read cache kept of its last tenant
        // goes (#673).
        crate::volume::read_cache::global().forget(self.slab_id(), slot_idx as u64);
        Ok(slot_idx as u64)
    }

    /// Free a slot, returning it to the free pool.
    pub async fn free(&mut self, slot_idx: u64) -> DriveResult<()> {
        let idx = slot_idx as usize;
        self.in_range(slot_idx)?;
        if !self.slot_now(slot_idx).await?.state.is_owned() {
            return Err(DriveError::Other(anyhow::anyhow!(
                "double free of slot {slot_idx}"
            )));
        }
        if self.retire(idx).await? {
            self.persist_slot(slot_idx).await?;
        }
        if !self.is_erasing(slot_idx) {
            self.discard_slots(&[slot_idx]).await;
        }
        Ok(())
    }

    fn in_range(&self, slot_idx: u64) -> DriveResult<()> {
        if slot_idx >= self.commit.committed() {
            return Err(DriveError::Other(anyhow::anyhow!("slot index {slot_idx} out of range")));
        }
        Ok(())
    }

    fn is_erasing(&self, slot_idx: u64) -> bool {
        let p = self.pending.lock().unwrap_or_else(|e| e.into_inner());
        p.erasing.contains_key(&slot_idx) || p.erasing_now.contains_key(&slot_idx)
    }

    /// Hand freed slots back to the underlying device.
    ///
    /// Marking a slot free only reclaims it *within* the slab; without this
    /// the backing store keeps every byte it ever wrote, so a
    /// clone-per-container workload grows monotonically however much is
    /// deleted. Contiguous slots are coalesced into one call, which is the
    /// common case when a clone's extents are released together.
    ///
    /// Best-effort: a device that cannot discard is not a failure, the slot is
    /// still free.
    async fn discard_slots(&self, slot_indices: &[u64]) {
        self.discarder().discard(slot_indices).await
    }

    fn discarder(&self) -> SlotDiscarder {
        SlotDiscarder {
            device: self.device.clone(),
            slab: self.id.0,
            data_offset: self.header.data_offset,
            slot_size: self.header.slot_size,
        }
    }

    /// A migration's unpublished destination stays reserved and allocated
    /// while its copied bytes are discarded without the registry guard.
    pub fn unpublished_discarder(&self) -> SlotDiscarder {
        self.discarder()
    }

    /// Finish cancelling a reserved, unpublished destination after its data
    /// was discarded. This only changes memory; an erase entry is returned
    /// for persistence after the registry guard is released (#825).
    pub fn cancel_unpublished_after_discard(&mut self, slot_idx: u64) -> DriveResult<FreeFinisher> {
        self.in_range(slot_idx)?;
        let level = self.erase_now.unwrap_or(self.erase).max(self.erase);
        let mut p = self.pending.lock().unwrap_or_else(|e| e.into_inner());
        if !p.unpublished.contains(&slot_idx) {
            return Err(DriveError::Other(anyhow::anyhow!("slot {slot_idx} was published before cancellation")));
        }
        let slot = p.entries.get(&slot_idx).cloned().ok_or_else(||
            DriveError::Other(anyhow::anyhow!("unpublished slot {slot_idx} has no pending entry")))?;
        if !slot.state.is_owned() {
            return Err(DriveError::Other(anyhow::anyhow!("unpublished slot {slot_idx} is not owned")));
        }
        let mut fin = FreeFinisher {
            pending: self.pending.clone(),
            table: self.table.clone(),
            discarder: self.discarder(),
            freed: Vec::new(),
            erasing: Vec::new(),
        };
        p.unpublished.remove(&slot_idx);
        p.ready.remove(&slot_idx);
        if level == super::erase::EraseLevel::None {
            p.entries.remove(&slot_idx);
            drop(p);
            self.free_bitmap.set(slot_idx as usize, true);
            self.free_count += 1;
        } else {
            p.entries.insert(slot_idx, Slot {
                state: SlotState::Erasing,
                volume_id: slot.volume_id,
                virtual_extent_idx: slot.virtual_extent_idx,
                ref_count: level.code(),
                generation: slot.generation,
            });
            drop(p);
            fin.erasing.push((slot_idx, level, slot.volume_id));
            self.retired_for_erase += 1;
        }
        Ok(fin)
    }

    /// What a batch letting go of slots needs before it takes the registry
    /// (#521): those of `slots` this slab owns now, by `pre`, and how to
    /// discard them with no lock held. No discarder when freed slots are
    /// queued for the eraser instead, which discards after its passes.
    pub async fn plan_free(
        &self,
        slots: &[u64],
        pre: &super::slottable::Preread,
    ) -> DriveResult<(Vec<u64>, Option<SlotDiscarder>)> {
        let mut owned = Vec::with_capacity(slots.len());
        for &slot in slots {
            self.in_range(slot)?;
            if self.slot_with(slot, Some(pre)).await?.state.is_owned() {
                owned.push(slot);
            }
        }
        let erases = self.erase_now.unwrap_or(self.erase).max(self.erase) != super::erase::EraseLevel::None;
        Ok((owned, (!erases).then(|| self.discarder())))
    }

    /// [`free`](Self::free) of many slots with one table write and no discard
    /// (#521: the caller discarded them first, by [`plan_free`](Self::plan_free)):
    /// the registry is held for a batch's table write, not a round trip per
    /// slot. Returns how many were let go; a slot not owned is left alone.
    pub async fn free_planned(&mut self, slots: &[u64], pre: &super::slottable::Preread) -> DriveResult<usize> {
        let mut write = Vec::with_capacity(slots.len());
        let mut freed = 0;
        for &slot in slots {
            self.in_range(slot)?;
            if !self.slot_with(slot, Some(pre)).await?.state.is_owned() {
                continue;
            }
            if self.retire(slot as usize).await? {
                write.push(slot);
            }
            freed += 1;
        }
        self.persist_slots(&write).await?;
        Ok(freed)
    }

    /// Read data from a slot at the given offset within the slot.
    pub async fn read_slot(
        &self,
        slot_idx: u64,
        offset_in_slot: u64,
        buf: &mut [u8],
    ) -> DriveResult<usize> {
        self.in_range(slot_idx)?;
        let phys_offset = self.header.data_offset
            + slot_idx * self.header.slot_size
            + offset_in_slot;
        self.device.read(phys_offset, buf).await
    }

    /// Write data to a slot at the given offset within the slot.
    pub async fn write_slot(
        &self,
        slot_idx: u64,
        offset_in_slot: u64,
        buf: &[u8],
    ) -> DriveResult<usize> {
        self.in_range(slot_idx)?;
        let phys_offset = self.header.data_offset
            + slot_idx * self.header.slot_size
            + offset_in_slot;
        self.device.write(phys_offset, buf).await
    }

    /// Increment the reference count on a slot (for COW snapshots).
    pub async fn inc_ref(&mut self, slot_idx: u64) -> DriveResult<()> {
        self.in_range(slot_idx)?;
        let mut slot = self.slot_now(slot_idx).await?;
        if !slot.state.is_owned() {
            return Err(DriveError::Other(anyhow::anyhow!(
                "cannot inc_ref on free slot {slot_idx}"
            )));
        }
        slot.ref_count += 1;
        self.set_slot(slot_idx, slot);
        self.persist_slot(slot_idx).await
    }

    /// A moved slot's share count, `shares` in all (#723): raised in memory
    /// and written with the slot's entry by the next [`sync`](Self::sync),
    /// after the data it names (#171), as [`inc_ref_batch`](Self::inc_ref_batch)
    /// does. [`inc_ref`](Self::inc_ref) once a share wrote a table sector for
    /// each, synchronously: scattered writes in the middle of a carry's or a
    /// flow-over's runs, slow on a drive-managed SMR disk. A count of 1 or
    /// less changes nothing.
    pub async fn carry_shares(&mut self, slot_idx: u64, shares: u32) -> DriveResult<()> {
        if shares <= 1 {
            return Ok(());
        }
        let extra = vec![slot_idx; (shares - 1) as usize];
        self.inc_ref_batch(&extra).await
    }

    /// Carry shares onto a destination allocated by this writer. Its entry
    /// is already in `pending`, so publication needs no table read or write
    /// while the extent map is locked (#825).
    pub fn carry_shares_pending(&mut self, slot_idx: u64, shares: u32) -> DriveResult<()> {
        let mut p = self.pending.lock().unwrap_or_else(|e| e.into_inner());
        let slot = p.entries.get_mut(&slot_idx).ok_or_else(||
            DriveError::Other(anyhow::anyhow!("destination slot {slot_idx} has no pending entry"))
        )?;
        if !slot.state.is_owned() {
            return Err(DriveError::Other(anyhow::anyhow!("destination slot {slot_idx} is free")));
        }
        slot.ref_count = slot.ref_count.max(shares);
        p.ready.insert(slot_idx);
        Ok(())
    }

    /// Set a newly allocated, still unpublished slot's exact share count.
    /// A rebuild can gain or lose sharers before its new leg is published;
    /// the map's count is written with the slot at commit, with no table I/O
    /// while the slab registry is held.
    pub fn set_pending_shares(&mut self, slot_idx: u64, shares: u32) -> DriveResult<()> {
        if shares == 0 {
            return Err(DriveError::Other(anyhow::anyhow!("destination slot {slot_idx} has no sharers")));
        }
        let mut p = self.pending.lock().unwrap_or_else(|e| e.into_inner());
        let slot = p.entries.get_mut(&slot_idx).ok_or_else(||
            DriveError::Other(anyhow::anyhow!("destination slot {slot_idx} has no pending entry"))
        )?;
        if !slot.state.is_owned() {
            return Err(DriveError::Other(anyhow::anyhow!("destination slot {slot_idx} is free")));
        }
        slot.ref_count = shares;
        p.ready.insert(slot_idx);
        Ok(())
    }

    /// Increment reference counts on many slots at once.
    ///
    /// Cloning a volume bumps every extent it shares with its source. The
    /// counts change in memory and are written by the slab's next
    /// [`sync`](Self::sync), by sector and with no lock held (#364): a clone
    /// is taken under the extent map's and the registry's write locks, and a
    /// table write there held every volume's I/O. Safe to defer: the clone's
    /// record is persisted only after a sync of every slab, so a cut before
    /// it leaves neither the clone nor its references; restore raises a
    /// count below the maps it restores in any case (#171).
    pub async fn inc_ref_batch(&mut self, slot_indices: &[u64]) -> DriveResult<()> {
        self.inc_ref_batch_with(slot_indices, None).await
    }

    /// [`inc_ref_batch`](Self::inc_ref_batch) with the entries read before
    /// the caller took its locks (#438), used while the table is unwritten.
    pub async fn inc_ref_batch_with(
        &mut self,
        slot_indices: &[u64],
        pre: Option<&super::slottable::Preread>,
    ) -> DriveResult<()> {
        // Validate everything before mutating, so a bad index cannot leave the
        // batch half-applied.
        if !self.preread_valid(pre) {
            // Only what memory does not hold: a slot just taken is there,
            // and reading its table page would be a read for nothing (#723).
            let read: Vec<u64> = {
                let p = self.pending.lock().unwrap_or_else(|e| e.into_inner());
                slot_indices.iter().copied().filter(|i| !p.entries.contains_key(i)).collect()
            };
            if !read.is_empty() {
                self.table.prefetch(read).await;
            }
        }
        let mut now: Vec<(u64, Slot)> = Vec::with_capacity(slot_indices.len());
        for &slot_idx in slot_indices {
            self.in_range(slot_idx)?;
            let slot = self.slot_with(slot_idx, pre).await?;
            if !slot.state.is_owned() {
                return Err(DriveError::Other(anyhow::anyhow!(
                    "cannot inc_ref on free slot {slot_idx}"
                )));
            }
            now.push((slot_idx, slot));
        }

        // A slot named twice is bumped twice.
        let mut bumped: HashMap<u64, Slot> = HashMap::new();
        for (idx, slot) in now {
            bumped.entry(idx).or_insert(slot).ref_count += 1;
        }
        let mut p = self.pending.lock().unwrap_or_else(|e| e.into_inner());
        for (idx, slot) in bumped {
            p.entries.insert(idx, slot);
            p.ready.insert(idx);
        }
        Ok(())
    }

    /// Decrement reference counts on many slots at once, freeing any that
    /// reach zero. Returns the number freed.
    ///
    /// The header is written once at the end rather than once per freed slot.
    pub async fn dec_ref_batch(&mut self, slot_indices: &[u64]) -> DriveResult<DecRefOutcome> {
        self.dec_ref_batch_with(slot_indices, None).await
    }

    /// [`dec_ref_batch`](Self::dec_ref_batch) with the entries read before
    /// the caller took its locks (#438), used while the table is unwritten.
    pub async fn dec_ref_batch_with(
        &mut self,
        slot_indices: &[u64],
        pre: Option<&super::slottable::Preread>,
    ) -> DriveResult<DecRefOutcome> {
        if !self.preread_valid(pre) {
            self.table.prefetch(slot_indices.iter().copied()).await;
        }
        let mut out = DecRefOutcome::default();
        let mut seen: HashSet<u64> = HashSet::with_capacity(slot_indices.len());
        let mut touched: Vec<u64> = Vec::with_capacity(slot_indices.len());
        let mut freed_slots: Vec<u64> = Vec::new();

        for &slot_idx in slot_indices {
            let idx = slot_idx as usize;

            // A repeat inside one batch would decrement a slot an earlier pass
            // may already have freed, underflowing ref_count to u32::MAX.
            if !seen.insert(slot_idx) {
                out.rejected.push((slot_idx, DecRefReject::Duplicate));
                continue;
            }
            if slot_idx >= self.commit.committed() {
                out.rejected.push((slot_idx, DecRefReject::OutOfRange));
                continue;
            }
            let mut slot = self.slot_with(slot_idx, pre).await?;
            if !slot.state.is_owned() || slot.ref_count == 0 {
                out.rejected.push((slot_idx, DecRefReject::AlreadyFree));
                continue;
            }

            slot.ref_count -= 1;
            if slot.ref_count > 0 {
                // Written at the next `sync`, as `dec_ref` does (#171, #438):
                // a count too high on disk leaks a share until restore
                // recounts; nothing here is written page by page with the
                // registry held.
                self.set_slot(slot_idx, slot);
                self.pending.lock().unwrap_or_else(|e| e.into_inner()).ready.insert(slot_idx);
                out.retained += 1;
                continue;
            }
            touched.push(slot_idx);

            // Last reference: same bookkeeping as `free`, but the write is
            // deferred to the coalesced flush below.
            if !self.retire(idx).await? {
                // Never published: nothing to write for it.
                touched.retain(|&t| t != slot_idx);
            }
            freed_slots.push(slot_idx);
            out.freed += 1;
        }

        if !out.rejected.is_empty() {
            // The extent map and the slot table disagree. That is a real
            // accounting fault worth surfacing, but it is not a reason to
            // strand the extents this batch *can* release.
            tracing::warn!(
                slab = %self.slab_id(),
                rejected = out.rejected.len(),
                freed = out.freed,
                retained = out.retained,
                "dec_ref_batch skipped slots: {}",
                out.rejected
                    .iter()
                    .map(|(s, r)| format!("{s}({r})"))
                    .collect::<Vec<_>>()
                    .join(" ")
            );
        }

        if !touched.is_empty() {
            self.persist_slots(&touched).await?;
        }
        // An erasing slot is discarded by the eraser, after its passes.
        freed_slots.retain(|&s| !self.is_erasing(s));
        if !freed_slots.is_empty() {
            // Give the space back to the device, not just to the slab —
            // otherwise reclaim happens on the single-slot route only and a
            // dropped clone still leaks its backing store.
            self.discard_slots(&freed_slots).await;
        }
        Ok(out)
    }

    /// [`dec_ref_batch_with`](Self::dec_ref_batch_with) with nothing written
    /// or discarded (#761): the counts and states change in memory, and what
    /// the device must be told is returned for the caller to
    /// [`finish`](FreeFinisher::finish) once it has let go of its locks. A
    /// table page not in `pre` is still read here.
    pub async fn dec_ref_batch_deferred(
        &mut self,
        slot_indices: &[u64],
        pre: Option<&super::slottable::Preread>,
    ) -> DriveResult<(DecRefOutcome, FreeFinisher)> {
        if !self.preread_valid(pre) {
            self.table.prefetch(slot_indices.iter().copied()).await;
        }
        let mut slots = HashMap::new();
        for &idx in slot_indices {
            if idx < self.commit.committed() && !slots.contains_key(&idx) {
                slots.insert(idx, self.slot_with(idx, pre).await?);
            }
        }
        self.dec_ref_batch_deferred_prepared(slot_indices, &slots)
    }

    /// Apply a release from entries prepared before global guards were taken.
    /// The returned finisher performs all table writes and discards afterward.
    pub fn dec_ref_batch_deferred_prepared(
        &mut self,
        slot_indices: &[u64],
        slots: &HashMap<u64, Slot>,
    ) -> DriveResult<(DecRefOutcome, FreeFinisher)> {
        let mut out = DecRefOutcome::default();
        let mut fin = FreeFinisher {
            pending: self.pending.clone(),
            table: self.table.clone(),
            discarder: self.discarder(),
            freed: Vec::new(),
            erasing: Vec::new(),
        };
        let mut seen: HashSet<u64> = HashSet::with_capacity(slot_indices.len());
        let level = self.erase_now.unwrap_or(self.erase).max(self.erase);
        for &slot_idx in slot_indices {
            if !seen.insert(slot_idx) {
                out.rejected.push((slot_idx, DecRefReject::Duplicate));
                continue;
            }
            if slot_idx >= self.commit.committed() {
                out.rejected.push((slot_idx, DecRefReject::OutOfRange));
                continue;
            }
            let mut slot = self.pending.lock().unwrap_or_else(|e| e.into_inner())
                .entries.get(&slot_idx).cloned()
                .or_else(|| slots.get(&slot_idx).cloned())
                .ok_or_else(|| DriveError::Other(anyhow::anyhow!("missing prepared slot {slot_idx}")))?;
            if !slot.state.is_owned() || slot.ref_count == 0 {
                out.rejected.push((slot_idx, DecRefReject::AlreadyFree));
                continue;
            }
            slot.ref_count -= 1;
            if slot.ref_count > 0 {
                self.set_slot(slot_idx, slot);
                self.pending.lock().unwrap_or_else(|e| e.into_inner()).ready.insert(slot_idx);
                out.retained += 1;
                continue;
            }
            out.freed += 1;
            let mut p = self.pending.lock().unwrap_or_else(|e| e.into_inner());
            p.ready.remove(&slot_idx);
            if level != super::erase::EraseLevel::None {
                // Its bytes may be on the media, published or not: erased.
                p.unpublished.remove(&slot_idx);
                p.entries.insert(
                    slot_idx,
                    Slot {
                        state: SlotState::Erasing,
                        volume_id: slot.volume_id,
                        virtual_extent_idx: slot.virtual_extent_idx,
                        ref_count: level.code(),
                        generation: slot.generation,
                    },
                );
                drop(p);
                fin.erasing.push((slot_idx, level, slot.volume_id));
                self.retired_for_erase += 1;
            } else if p.unpublished.remove(&slot_idx) {
                // Never published: the device already says free.
                p.entries.remove(&slot_idx);
                drop(p);
                self.free_bitmap.set(slot_idx as usize, true);
                self.free_count += 1;
            } else {
                p.entries.insert(slot_idx, Slot::free());
                drop(p);
                fin.freed.push(slot_idx);
            }
        }
        if !out.rejected.is_empty() {
            tracing::warn!(
                slab = %self.slab_id(),
                rejected = out.rejected.len(),
                freed = out.freed,
                retained = out.retained,
                "dec_ref_batch skipped slots: {}",
                out.rejected.iter().map(|(s, r)| format!("{s}({r})")).collect::<Vec<_>>().join(" ")
            );
        }
        Ok((out, fin))
    }

    /// Decrement the reference count on a slot. Returns true if freed (hit 0).
    pub async fn dec_ref(&mut self, slot_idx: u64) -> DriveResult<bool> {
        self.in_range(slot_idx)?;
        let mut slot = self.slot_now(slot_idx).await?;
        if !slot.state.is_owned() || slot.ref_count == 0 {
            return Err(DriveError::Other(anyhow::anyhow!(
                "cannot dec_ref on free/zero-ref slot {slot_idx}"
            )));
        }
        slot.ref_count -= 1;
        if slot.ref_count == 0 {
            self.set_slot(slot_idx, slot);
            self.free(slot_idx).await?;
            Ok(true)
        } else {
            self.set_slot(slot_idx, slot);
            // Written at the next `sync`, after the entry of whatever took
            // this share's place (#171): a count on disk that is too high
            // leaks a share until restore recounts; one that is too low lets
            // a write land in place in a slot another volume still reads.
            self.pending.lock().unwrap_or_else(|e| e.into_inner()).ready.insert(slot_idx);
            Ok(false)
        }
    }

    /// Raise a slot's share count to at least `count`, in memory, written at
    /// the next `sync`. Restore uses it to make the count agree with the
    /// mappings it restored (#171); it never lowers one.
    pub async fn raise_ref(&mut self, slot_idx: u64, count: u32) -> bool {
        if self.in_range(slot_idx).is_err() {
            return false;
        }
        match self.slot_now(slot_idx).await {
            Ok(mut slot) if slot.state.is_owned() && slot.ref_count < count => {
                slot.ref_count = count;
                self.set_slot(slot_idx, slot);
                self.pending.lock().unwrap_or_else(|e| e.into_inner()).ready.insert(slot_idx);
                true
            }
            _ => false,
        }
    }

    /// Find the slot a volume's virtual extent was allocated in, by reading
    /// the table (#155: there is no resident index of it; for tests and
    /// diagnostics).
    pub async fn find_slot(&self, volume_id: VolumeId, vext_idx: u64) -> Option<u64> {
        self.slots_in_use()
            .await
            .ok()?
            .into_iter()
            .filter(|(_, s)| s.state.is_owned() && s.volume_id == volume_id && s.virtual_extent_idx == vext_idx)
            .max_by_key(|(_, s)| s.generation)
            .map(|(i, _)| i)
    }

    /// Every slot that is not free, with its entry as the engine has it now:
    /// the table read in one pass, with the entries changed in memory
    /// applied (#155).
    pub async fn slots_in_use(&self) -> DriveResult<Vec<(u64, Slot)>> {
        self.view_source().read().await
    }

    /// What reading this slab's table needs, to read it with no lock held
    /// (#155, #269): see [`ViewSource::read`].
    pub fn view_source(&self) -> ViewSource {
        ViewSource {
            slab: self.id,
            table: self.table.clone(),
            total: self.commit.committed(),
            pending: self.pending.clone(),
            opened_view: self.opened_view.clone(),
            sums: self.sums.clone(),
        }
    }

    /// The table pages of `slots` read into the cache, holding nothing:
    /// call before taking the registry to change them (#155, #269).
    pub fn table(&self) -> Arc<super::slottable::SlotTable> {
        self.table.clone()
    }

    /// Re-point a slot at a different volume and virtual extent, without
    /// touching the bytes in it.
    ///
    /// This is what a fence-free commit does (#50): a writer fills scratch
    /// extents, and the commit moves their *identity* to the addresses the
    /// reader uses. Moving the identity rather than copying the bytes is the
    /// whole point — it is what makes the swap cheap enough to be atomic.
    ///
    /// The slot table records which extent owns each slot, and that record is
    /// what `GlobalExtentMap::rebuild_from_slabs` reads when there is nothing
    /// better; leaving it naming the scratch address would make the recovery
    /// path disagree with the map. The generation moves too, so a reader
    /// holding an older `ExtentLocation` can tell its copy is stale.
    pub async fn reassign_slot(
        &mut self,
        slot_idx: u64,
        volume_id: VolumeId,
        vext_idx: u64,
    ) -> DriveResult<()> {
        self.in_range(slot_idx)?;
        let mut slot = self.slot_now(slot_idx).await?;
        if !slot.state.is_owned() {
            return Err(DriveError::Other(anyhow::anyhow!(
                "cannot reassign free slot {slot_idx}"
            )));
        }
        slot.volume_id = volume_id;
        slot.virtual_extent_idx = vext_idx;
        slot.generation += 1;
        self.set_slot(slot_idx, slot);
        self.persist_slot(slot_idx).await
    }

    /// Repoint an entry already prepared outside global guards. Its table
    /// write is queued for a registered sync after the map swap releases
    /// those guards.
    pub fn reassign_slot_prepared(
        &self,
        slot_idx: u64,
        volume_id: VolumeId,
        vext_idx: u64,
        slots: &HashMap<u64, Slot>,
    ) -> DriveResult<()> {
        self.in_range(slot_idx)?;
        let mut pending = self.pending.lock().unwrap_or_else(|e| e.into_inner());
        let mut slot = pending.entries.get(&slot_idx).or_else(|| slots.get(&slot_idx))
            .cloned().ok_or_else(|| DriveError::Other(anyhow::anyhow!("missing prepared slot {slot_idx}")))?;
        if !slot.state.is_owned() {
            return Err(DriveError::Other(anyhow::anyhow!("cannot reassign free slot {slot_idx}")));
        }
        slot.volume_id = volume_id;
        slot.virtual_extent_idx = vext_idx;
        slot.generation += 1;
        pending.entries.insert(slot_idx, slot);
        pending.ready.insert(slot_idx);
        Ok(())
    }

    /// Restore a golden's slot owner or minimum share count using a slot
    /// entry read before the registry guard. The next registered sync writes
    /// it with no global lock held (#825).
    pub fn repair_golden_slot_pending(
        &self,
        slot_idx: u64,
        expected: &Slot,
        table_epoch: u64,
        owner: Option<(VolumeId, u64)>,
        minimum_refs: u32,
    ) -> bool {
        if self.table.epoch() != table_epoch {
            return false;
        }
        let mut p = self.pending.lock().unwrap_or_else(|e| e.into_inner());
        let current = p.entries.get(&slot_idx).unwrap_or(expected);
        if !current.state.is_owned()
            || current.volume_id != expected.volume_id
            || current.virtual_extent_idx != expected.virtual_extent_idx
            || current.ref_count != expected.ref_count
            || current.generation != expected.generation
        {
            return false;
        }
        let mut updated = current.clone();
        if let Some((volume_id, vext_idx)) = owner {
            updated.volume_id = volume_id;
            updated.virtual_extent_idx = vext_idx;
            updated.generation += 1;
        }
        updated.ref_count = updated.ref_count.max(minimum_refs);
        p.entries.insert(slot_idx, updated);
        p.ready.insert(slot_idx);
        true
    }

    /// The (volume, recorded virtual extent) that owns an allocated slot,
    /// as its slot entry says: the owner a share count belongs to (#155).
    pub async fn owner(&self, slot_idx: u64) -> Option<(VolumeId, u64)> {
        self.in_range(slot_idx).ok()?;
        match self.slot_now(slot_idx).await {
            Ok(s) if s.state.is_owned() => Some((s.volume_id, s.virtual_extent_idx)),
            _ => None,
        }
    }

    /// How many references a slot has: 0 for one that is free or being
    /// erased (whose share-count field holds its erase level, #286).
    pub async fn shares(&self, slot_idx: u64) -> u32 {
        if self.in_range(slot_idx).is_err() {
            return 0;
        }
        match self.slot_now(slot_idx).await {
            Ok(s) if s.state.is_owned() => s.ref_count,
            _ => 0,
        }
    }

    /// The entry of a slot as the engine has it now (read from the table
    /// when it has not changed in memory).
    pub async fn get_slot(&self, slot_idx: u64) -> Option<Slot> {
        self.in_range(slot_idx).ok()?;
        self.slot_now(slot_idx).await.ok()
    }

    /// The current slot without device I/O, using a table entry read before
    /// the caller took its publish locks. `None` asks the caller to read and
    /// retry after a concurrent table write (#825).
    pub fn get_slot_preread(&self, slot_idx: u64, pre: &super::slottable::Preread) -> Option<Slot> {
        self.in_range(slot_idx).ok()?;
        if let Some(slot) = self.pending.lock().unwrap_or_else(|e| e.into_inner()).entries.get(&slot_idx) {
            return Some(slot.clone());
        }
        (pre.epoch == self.table.epoch() && pre.epoch % 2 == 0)
            .then(|| pre.entries.get(&slot_idx).cloned()).flatten()
    }

    /// Slab UUID.
    pub fn slab_id(&self) -> SlabId {
        self.id
    }

    /// Storage tier.
    pub fn tier(&self) -> StorageTier {
        self.tier
    }

    /// What the slab is for — see [`SlabRole`].
    pub fn role(&self) -> SlabRole {
        self.header.role
    }

    /// Whether only volumes pinned to this slab may allocate on it (#150).
    pub fn is_dedicated(&self) -> bool {
        self.header.flags & FLAG_DEDICATED != 0
    }

    /// The slab this one is paired with (#402): on a system slab with a
    /// drive of its own, the node's data slab on the other drive.
    pub fn partner(&self) -> Option<SlabId> {
        (!self.header.partner.is_nil()).then_some(SlabId(self.header.partner))
    }

    /// Record the slab this one is paired with (#402), in the header (a
    /// format-2 slab only: a format-1 header has no room for it, and says
    /// so). The header is the only write.
    pub async fn set_partner(&mut self, partner: Option<SlabId>) -> DriveResult<()> {
        if self.header.version != SLAB_VERSION_2 {
            return Err(DriveError::Other(anyhow::anyhow!(
                "slab {} is format 1: its header has no room for a partner",
                self.id
            )));
        }
        // With the step lock: a step writes the header too (#363).
        let _g = self.commit.lock.lock().await;
        let mut h = self.header_now();
        h.partner = partner.map(|p| p.0).unwrap_or_default();
        self.device.write(0, &h.to_bytes()).await?;
        self.device.flush().await?;
        self.header = h;
        Ok(())
    }

    /// The data slab this node's system moved to off this drive (#350).
    pub fn moved_to(&self) -> Option<SlabId> {
        (!self.header.moved_to.is_nil()).then_some(SlabId(self.header.moved_to))
    }

    /// Record where the system moved (#350), in the header; and its partner
    /// cleared, so this drive is no longer one of the node's pair. Format 2
    /// only. The header is the only write.
    pub async fn set_moved_to(&mut self, to: Option<SlabId>) -> DriveResult<()> {
        if self.header.version != SLAB_VERSION_2 {
            return Err(DriveError::Other(anyhow::anyhow!(
                "slab {} is format 1: its header has no room for where the system moved",
                self.id
            )));
        }
        let _g = self.commit.lock.lock().await;
        let mut h = self.header_now();
        h.moved_to = to.map(|p| p.0).unwrap_or_default();
        if to.is_some() {
            h.partner = Uuid::nil();
        }
        self.device.write(0, &h.to_bytes()).await?;
        self.device.flush().await?;
        self.header = h;
        Ok(())
    }

    /// Whether this slab holds identity and state rather than goldens, and so
    /// must survive every reimage and every flow-over (#88).
    pub fn is_data(&self) -> bool {
        self.header.role == SlabRole::Data
    }

    /// Slot size in bytes.
    pub fn slot_size(&self) -> u64 {
        self.header.slot_size
    }

    /// Total number of slots: all the device holds, committed or not (#363).
    pub fn total_slots(&self) -> u64 {
        self.commit.span.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Slots whose table entries are zeroed and read (#363); the rest are
    /// committed a step at a time as the slab fills.
    pub fn committed_slots(&self) -> u64 {
        self.commit.committed()
    }

    /// Slots the table has room for: how far this slab can grow in place.
    pub fn table_capacity(&self) -> u64 {
        self.commit.room
    }

    /// Commit the slot table `entries` at a time from now on (#363): for
    /// tests, which cannot fill a terabyte to see a step taken.
    pub fn set_commit_step(&self, entries: u64) {
        self.commit.step.store(entries.div_ceil(64).max(1) * 64, std::sync::atomic::Ordering::SeqCst);
    }

    /// Take in whatever the device has gained, up to the table's room.
    ///
    /// The device is asked for its length now, so the caller grows the device
    /// first — extends the partition, or the file — and then calls this. New
    /// slots are free; nothing existing moves, because the data region starts
    /// where it always did and the slot table already has their entries,
    /// zeroed at format. The header is the only write.
    ///
    /// Returns how many slots were added: 0 when the device has not grown by a
    /// whole slot, or the table has no room left.
    pub async fn grow(&mut self) -> DriveResult<u64> {
        use std::sync::atomic::Ordering::SeqCst;
        let slot_size = self.header.slot_size;
        let fits = self.device.capacity_bytes().saturating_sub(self.header.data_offset) / slot_size;
        let new_total = fits.min(self.commit.room);
        let old_total = self.commit.span.load(SeqCst);
        if new_total <= old_total {
            return Ok(0);
        }
        let added = new_total - old_total;
        {
            // With the step lock: a step writes the header too (#363).
            let _g = self.commit.lock.lock().await;
            self.commit.span.store(new_total, SeqCst);
            let mut h = self.header_now();
            h.free_slots = self.free_count + added;
            h.update_time = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs();
            self.device.write(0, &h.to_bytes()).await?;
            self.device.flush().await?;
            self.header = h;
        }
        // Slots in a part already zeroed are free now; the rest come with
        // the steps that zero them.
        self.take_committed();
        Ok(added)
    }

    /// What a slot freed here is overwritten with (#286).
    pub fn erase_level(&self) -> super::erase::EraseLevel {
        self.erase
    }

    /// Set what a slot freed here is overwritten with. Slots already
    /// waiting keep the level they were marked with.
    pub fn set_erase_level(&mut self, level: super::erase::EraseLevel) {
        self.erase = level;
    }

    /// For the frees until it is cleared, overwrite with at least `level`
    /// (a delete that asked for more than the node's default, #286). The
    /// caller holds the registry's write lock across the frees and clears it.
    pub fn set_erase_override(&mut self, level: Option<super::erase::EraseLevel>) {
        self.erase_now = level;
    }

    /// Slots marked `Erasing` since the last call, and the count reset
    /// (#313).
    pub fn take_retired_for_erase(&mut self) -> u64 {
        std::mem::take(&mut self.retired_for_erase)
    }

    /// Slots waiting to be overwritten or being overwritten.
    pub fn erasing_slots(&self) -> u64 {
        let p = self.pending.lock().unwrap_or_else(|e| e.into_inner());
        (p.erasing.len() + p.erasing_now.len()) as u64
    }

    /// Up to `max` slots waiting to be overwritten, handed to the eraser:
    /// what to overwrite, where, and with what. Each is the eraser's until
    /// [`finish_erase`](Self::finish_erase) or [`return_erase`](Self::return_erase).
    pub fn take_erasing(&self, max: usize) -> Vec<EraseJob> {
        let mut p = self.pending.lock().unwrap_or_else(|e| e.into_inner());
        let picked: Vec<u64> = p.erasing.keys().copied().take(max).collect();
        let mut out = Vec::with_capacity(picked.len());
        for idx in picked {
            let Some((level, volume)) = p.erasing.remove(&idx) else { continue };
            p.erasing_now.insert(idx, (level, volume));
            out.push(EraseJob {
                slab: self.id,
                slot: idx,
                device: self.device.clone(),
                offset: self.header.data_offset + idx * self.header.slot_size,
                len: self.header.slot_size,
                level,
                volume,
            });
        }
        out
    }

    /// Slots of `volume` waiting to be overwritten or being overwritten.
    pub fn erasing_for(&self, volume: VolumeId) -> u64 {
        self.pending.lock().unwrap_or_else(|e| e.into_inner()).erasing_by_volume.get(&volume).copied().unwrap_or(0)
    }

    /// An erase that did not finish goes back in the queue.
    pub fn return_erase(&self, slot_idx: u64) {
        let mut p = self.pending.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(job) = p.erasing_now.remove(&slot_idx) {
            p.erasing.insert(slot_idx, job);
        }
    }

    /// The slot is overwritten: free it the ordinary way (its free entry
    /// written now, reusable once that is durable). See [`EraseFinisher`].
    pub async fn finish_erase(&self, slot_idx: u64) -> DriveResult<()> {
        self.erase_finisher().finish(&[slot_idx]).await.map(|_| ())
    }

    /// What freeing overwritten slots needs, to do it with no slab or
    /// registry lock held (#521).
    pub fn erase_finisher(&self) -> EraseFinisher {
        EraseFinisher { pending: self.pending.clone(), table: self.table.clone() }
    }

    /// Where the slots begin, in bytes from the start of the device. Slot
    /// `n` is at `data_offset + n * slot_size`.
    pub fn data_offset(&self) -> u64 {
        self.header.data_offset
    }

    /// Number of free slots.
    pub fn free_slots(&self) -> u64 {
        // Slots whose free is not yet durable count: the next allocation that
        // needs one flushes and takes it.
        let p = self.pending.lock().unwrap_or_else(|e| e.into_inner());
        // And every slot not yet in the free map: committed since, or not
        // yet committed (#363). All of them are free.
        let beyond = self.total_slots().saturating_sub(self.free_bitmap.len() as u64);
        self.free_count + (p.freeing.len() + p.released.len()) as u64 + beyond
    }

    /// Number of allocated slots, without those that hold the slab's
    /// checksums.
    pub fn allocated_slots(&self) -> u64 {
        let own = self.sums.as_ref().map(|s| s.layout().slots()).unwrap_or(0);
        self.total_slots().saturating_sub(self.free_slots()).saturating_sub(own)
    }

    /// Get a reference to the underlying device.
    pub fn device(&self) -> &Arc<dyn BlockDevice> {
        &self.device
    }

    /// Get the device and physical offset for a slot + offset within slot.
    /// Useful for extracting I/O target before dropping registry lock.
    pub fn slot_device_and_offset(
        &self,
        slot_idx: u64,
        offset_in_slot: u64,
    ) -> DriveResult<(Arc<dyn BlockDevice>, u64)> {
        self.in_range(slot_idx)?;
        // An offset at or past the end of the slot would resolve into the
        // *next* slot, which belongs to a different extent and very likely a
        // different volume. Silently returning that address is how a volume
        // layer configured with the wrong extent size corrupts its neighbours
        // one megabyte at a time; refusing it turns the same mistake into a
        // failed write the caller reports.
        if offset_in_slot >= self.header.slot_size {
            return Err(DriveError::Other(anyhow::anyhow!(
                "offset {offset_in_slot} is past the end of a {}-byte slot \
                 (slot {slot_idx}): the caller's extent size does not match \
                 this slab's slot size",
                self.header.slot_size
            )));
        }
        let phys_offset = self.header.data_offset
            + slot_idx * self.header.slot_size
            + offset_in_slot;
        Ok((Arc::clone(&self.device), phys_offset))
    }

    /// Persist a single slot entry to disk.
    ///
    /// Slot entries are 64 bytes, but the device may have a larger block size
    /// (e.g., 512 bytes for iSCSI). We do a read-modify-write of the aligned
    /// sector to handle devices that require block-aligned I/O.
    /// Persist several slot entries, coalescing those that share a sector.
    ///
    /// A slot entry is 64 bytes while a sector is 512 or 4096, so 8-64
    /// consecutive entries live in one sector. Clone and delete touch runs of
    /// slots, so grouping turns one read-modify-write per slot into one write
    /// per sector — and a sector the batch fills completely needs no read at
    /// all.
    async fn persist_slots(&self, slot_indices: &[u64]) -> DriveResult<()> {
        if slot_indices.is_empty() {
            return Ok(());
        }
        let mut idxs: Vec<u64> = slot_indices.to_vec();
        idxs.sort_unstable();
        idxs.dedup();
        let mut entries = Vec::with_capacity(idxs.len());
        for &idx in &idxs {
            entries.push((idx, self.entry_bytes(idx).await?));
        }
        self.table.write(&entries).await?;
        // On the device now: what memory held for them is what the table
        // says, except a slot still unpublished (the device says free).
        let mut p = self.pending.lock().unwrap_or_else(|e| e.into_inner());
        for idx in idxs {
            if !p.unpublished.contains(&idx) {
                p.entries.remove(&idx);
            }
        }
        Ok(())
    }

    // ------------------------------------------------- embedded metadata

    /// The slab's format: [`SLAB_VERSION`] or [`SLAB_VERSION_2`] (#158).
    pub fn format_version(&self) -> u32 {
        self.header.version
    }

    /// Migrate this slab's metadata to format v2 in place (#158): `record`
    /// is the slab's v1 record as it is now, `entries` the same in v2.
    ///
    /// 1. the record into both v1 copies (the second copy, in the region's
    ///    second half, is then current whatever happens next);
    /// 2. the v2 store into the region's first half only, flushed;
    /// 3. the slab header, version 2, last, flushed.
    ///
    /// A cut before 3 leaves a v1 slab whose second copy is its record; after
    /// it, a v2 slab. Refused for a slab with no region, one already v2, or
    /// a region too small to hold the store in half of it.
    pub async fn upgrade_to_v2(
        &mut self,
        record: &[u8],
        entries: Vec<(crate::volume::metav2::Key, Vec<u8>)>,
    ) -> DriveResult<()> {
        self.prepare_v2(record, entries).await?;
        self.commit_v2().await
    }

    /// Steps 1 and 2 of [`upgrade_to_v2`](Self::upgrade_to_v2).
    pub async fn prepare_v2(
        &self,
        record: &[u8],
        entries: Vec<(crate::volume::metav2::Key, Vec<u8>)>,
    ) -> DriveResult<()> {
        if self.header.version == SLAB_VERSION_2 {
            return Err(DriveError::Other(anyhow::anyhow!("slab {} is already format 2", self.id.0)));
        }
        let Some((dev, off, size)) = self.metadata_region() else {
            return Err(DriveError::Other(anyhow::anyhow!("slab {} keeps no volume metadata", self.id.0)));
        };
        // The v1 record into both copies, for an older engine after a
        // rollback, and the v2 store in the first half beside copy B. A
        // record that no longer fits a copy (#428: forge's hot slab, 107 MB
        // against 104.8 MB reserved, its records unwritten since 10-10) has no
        // v1 copy to keep: the v2 store takes the whole region instead, and an
        // older engine cannot read this slab's records either way.
        let fits = record.len() as u64 <= self.metadata_capacity();
        if fits {
            self.write_metadata(record).await?;
            self.write_metadata(record).await?;
        } else {
            tracing::warn!(
                "slab {}: the v1 record ({} bytes) does not fit a copy ({} bytes): migrating to format 2 \
                 with no v1 copy kept (an older engine cannot read these records)",
                self.id.0,
                record.len(),
                self.metadata_capacity()
            );
        }
        let other = |e: std::io::Error| DriveError::Other(anyhow::anyhow!("slab {}: {e}", self.id.0));
        let within = if fits { size / 2 } else { size };
        let mut store = crate::volume::metav2::MetaV2::format_within(dev, off, size, within).await.map_err(other)?;
        store.replace_all(entries).await.map_err(other)?;
        Ok(())
    }

    /// Step 3 of [`upgrade_to_v2`](Self::upgrade_to_v2): the header.
    pub async fn commit_v2(&mut self) -> DriveResult<()> {
        self.header = self.header_now();
        self.header.version = SLAB_VERSION_2;
        self.device.write(0, &self.header.to_bytes()).await?;
        self.device.flush().await?;
        tracing::info!("slab {}: metadata migrated to format 2", self.id.0);
        Ok(())
    }

    /// The device, offset and size of the metadata region, when there is one.
    pub fn metadata_region(&self) -> Option<(Arc<dyn BlockDevice>, u64, u64)> {
        self.has_metadata_region().then(|| (self.device.clone(), self.header.meta_offset, self.header.meta_size))
    }

    /// Whether this slab reserves room for its own volume metadata.
    pub fn has_metadata_region(&self) -> bool {
        self.header.meta_size >= 2 * META_ALIGN && self.header.meta_offset > 0
    }

    /// The largest metadata payload this slab can hold.
    pub fn metadata_capacity(&self) -> u64 {
        if !self.has_metadata_region() {
            return 0;
        }
        self.header.meta_size / 2 - META_COPY_HEADER
    }

    /// Write the slab's own copy of `volumes.dat`.
    ///
    /// Two copies, written alternately by generation: a slab that loses power
    /// mid-write still has the previous one intact, which is the whole reason
    /// a self-describing slab can be trusted without a filesystem underneath
    /// it. The payload is opaque here — its own envelope carries the CRC that
    /// says whether it decodes — but the copy header carries a second one, so
    /// a torn write is caught before the payload is ever parsed.
    pub async fn write_metadata(&self, payload: &[u8]) -> DriveResult<()> {
        self.metadata_writer().write(payload).await
    }

    /// What [`write_metadata`](Self::write_metadata) needs, to write with no
    /// lock on this slab held (#269).
    pub fn metadata_writer(&self) -> MetadataWriter {
        MetadataWriter {
            id: self.id,
            device: self.device.clone(),
            meta_offset: self.header.meta_offset,
            meta_size: self.header.meta_size,
            version: self.header.version,
        }
    }
}

impl MetadataWriter {
    fn has_metadata_region(&self) -> bool {
        self.meta_size >= 2 * META_ALIGN && self.meta_offset > 0
    }

    fn metadata_capacity(&self) -> u64 {
        if !self.has_metadata_region() {
            return 0;
        }
        self.meta_size / 2 - META_COPY_HEADER
    }

    fn meta_copy_offset(&self, copy: u8) -> u64 {
        self.meta_offset + (copy as u64) * (self.meta_size / 2)
    }

    /// The generation and payload length of one copy, if its header is valid.
    async fn meta_copy(&self, copy: u8) -> Option<(u64, u64)> {
        let bs = self.device.block_size().max(1) as usize;
        let mut buf = vec![0u8; (META_COPY_HEADER as usize).max(bs)];
        self.device.read(self.meta_copy_offset(copy), &mut buf).await.ok()?;
        if buf[0..8] != SLAB_META_MAGIC {
            return None;
        }
        if u32::from_le_bytes(buf[8..12].try_into().unwrap()) != SLAB_META_VERSION {
            return None;
        }
        let gen = u64::from_le_bytes(buf[12..20].try_into().unwrap());
        let len = u64::from_le_bytes(buf[20..28].try_into().unwrap());
        if len > self.metadata_capacity() {
            return None;
        }
        Some((gen, len))
    }

    /// See [`Slab::write_metadata`].
    pub async fn write(&self, payload: &[u8]) -> DriveResult<()> {
        if self.version == SLAB_VERSION_2 {
            return Err(DriveError::Other(anyhow::anyhow!(
                "slab {} keeps its metadata in format v2: written through volume::metav2",
                self.id.0
            )));
        }
        if !self.has_metadata_region() {
            return Err(DriveError::Other(anyhow::anyhow!(
                "slab {} has no metadata region; format it with one to keep \
                 volume metadata in the slab",
                self.id.0
            )));
        }
        let capacity = self.metadata_capacity();
        if payload.len() as u64 > capacity {
            return Err(DriveError::Other(anyhow::anyhow!(
                "volume metadata is {} bytes and this slab reserves {capacity} per copy; \
                 format the slab with a larger metadata region",
                payload.len()
            )));
        }
        // Said long before it is full (#428): forge's record grew past its
        // reserve unwarned and was not written for four days.
        if payload.len() as u64 > capacity / 10 * 8 {
            static SAID: std::sync::Mutex<Option<std::collections::HashMap<SlabId, std::time::Instant>>> =
                std::sync::Mutex::new(None);
            let mut said = SAID.lock().unwrap_or_else(|e| e.into_inner());
            let m = said.get_or_insert_with(Default::default);
            if m.get(&self.id).is_none_or(|t| t.elapsed() > std::time::Duration::from_secs(600)) {
                m.insert(self.id, std::time::Instant::now());
                tracing::warn!(
                    "slab {}: volume metadata is {} bytes, {}% of the {capacity} this slab reserves per copy; \
                     past it nothing new is written (migrate to format 2: `stormblock slab upgrade`)",
                    self.id.0,
                    payload.len(),
                    payload.len() as u64 * 100 / capacity.max(1)
                );
            }
        }

        let (a, b) = (self.meta_copy(0).await, self.meta_copy(1).await);
        let gen = a.map(|(g, _)| g).unwrap_or(0).max(b.map(|(g, _)| g).unwrap_or(0)) + 1;
        // Write the copy that is invalid, or the older of the two.
        let target = match (a, b) {
            (None, _) => 0,
            (_, None) => 1,
            (Some((ga, _)), Some((gb, _))) => {
                if ga <= gb {
                    0
                } else {
                    1
                }
            }
        };

        let bs = self.device.block_size().max(1) as usize;
        let total = META_COPY_HEADER as usize + payload.len();
        let mut buf = vec![0u8; total.div_ceil(bs) * bs];
        buf[0..8].copy_from_slice(&SLAB_META_MAGIC);
        buf[8..12].copy_from_slice(&SLAB_META_VERSION.to_le_bytes());
        buf[12..20].copy_from_slice(&gen.to_le_bytes());
        buf[20..28].copy_from_slice(&(payload.len() as u64).to_le_bytes());
        buf[META_COPY_HEADER as usize..total].copy_from_slice(payload);
        let mut crc_input = Vec::with_capacity(28 + payload.len());
        crc_input.extend_from_slice(&buf[0..28]);
        crc_input.extend_from_slice(payload);
        let crc = crc32c::crc32c(&crc_input);
        buf[28..32].copy_from_slice(&crc.to_le_bytes());

        self.device.write(self.meta_copy_offset(target), &buf).await?;
        self.device.flush().await?;
        Ok(())
    }
}

impl Slab {
    /// Read back the newest valid copy of the slab's volume metadata.
    ///
    /// `None` means there is nothing to read — no region, or neither copy has
    /// ever been written. A region whose copies are both corrupt is an error,
    /// not an empty slab: losing the volume list is not the same as never
    /// having had one.
    pub async fn read_metadata(&self) -> DriveResult<Option<Vec<u8>>> {
        if !self.has_metadata_region() {
            return Ok(None);
        }
        if self.header.version == SLAB_VERSION_2 {
            // Never "nothing here": a v2 region read as v1 would look empty.
            return Err(DriveError::Other(anyhow::anyhow!(
                "slab {} keeps its metadata in format v2: read it with volume::metav2",
                self.id.0
            )));
        }
        // Newest first, then the other one: a copy that fails its checksum is
        // a write that did not finish, and the previous generation is exactly
        // what the second copy is for.
        let mut copies: Vec<(u8, u64, u64)> = Vec::new();
        for copy in [0u8, 1] {
            if let Some((gen, len)) = self.meta_copy(copy).await {
                copies.push((copy, gen, len));
            }
        }
        if copies.is_empty() {
            return Ok(None);
        }
        copies.sort_by_key(|&(_, gen, _)| std::cmp::Reverse(gen));

        for &(copy, gen, len) in &copies {
            match self.read_meta_copy(copy, len).await {
                Ok(payload) => return Ok(Some(payload)),
                Err(e) => tracing::warn!(
                    "slab {}: metadata copy {copy} (generation {gen}) is unreadable: {e}",
                    self.id.0
                ),
            }
        }
        Err(DriveError::Other(anyhow::anyhow!(
            "slab {}: every copy of the embedded volume metadata failed its checksum",
            self.id.0
        )))
    }

    async fn read_meta_copy(&self, copy: u8, len: u64) -> DriveResult<Vec<u8>> {
        let bs = self.device.block_size().max(1) as u64;
        let want = META_COPY_HEADER + len;
        let mut buf = vec![0u8; (want.div_ceil(bs) * bs) as usize];
        self.device.read(self.meta_copy_offset(copy), &mut buf).await?;

        let stored = u32::from_le_bytes(buf[28..32].try_into().unwrap());
        let mut crc_input = Vec::with_capacity(want as usize);
        crc_input.extend_from_slice(&buf[0..28]);
        crc_input.extend_from_slice(&buf[META_COPY_HEADER as usize..want as usize]);
        if crc32c::crc32c(&crc_input) != stored {
            return Err(DriveError::Other(anyhow::anyhow!("checksum mismatch")));
        }
        Ok(buf[META_COPY_HEADER as usize..want as usize].to_vec())
    }

    fn meta_copy_offset(&self, copy: u8) -> u64 {
        self.header.meta_offset + (copy as u64) * (self.header.meta_size / 2)
    }

    /// The generation and payload length of one copy, if its header is valid.
    /// The payload's own checksum is left to `read_metadata`.
    async fn meta_copy(&self, copy: u8) -> Option<(u64, u64)> {
        let bs = self.device.block_size().max(1) as usize;
        let mut buf = vec![0u8; (META_COPY_HEADER as usize).max(bs)];
        self.device
            .read(self.meta_copy_offset(copy), &mut buf)
            .await
            .ok()?;
        if buf[0..8] != SLAB_META_MAGIC {
            return None;
        }
        if u32::from_le_bytes(buf[8..12].try_into().unwrap()) != SLAB_META_VERSION {
            return None;
        }
        let gen = u64::from_le_bytes(buf[12..20].try_into().unwrap());
        let len = u64::from_le_bytes(buf[20..28].try_into().unwrap());
        if len > self.metadata_capacity() {
            return None;
        }
        Some((gen, len))
    }

    async fn persist_slot(&self, slot_idx: u64) -> DriveResult<()> {
        self.persist_slots(&[slot_idx]).await
    }
}

/// Align a value up to the given alignment.
fn align_up(value: u64, alignment: u64) -> u64 {
    if alignment == 0 {
        return value;
    }
    let remainder = value % alignment;
    if remainder == 0 {
        value
    } else {
        value + alignment - remainder
    }
}

#[cfg(test)]
mod slot_bounds_tests {
    use super::*;
    use crate::drive::filedev::FileDevice;

    /// An offset past the end of a slot must be refused, not resolved into
    /// the next slot.
    ///
    /// This is the shape of the corruption it prevents: a volume layer built
    /// with a 4 MiB extent size against a slab formatted with 1 MiB slots
    /// asks for offsets up to 4 MiB inside "its" slot, and the arithmetic
    /// happily hands back an address three slots downstream. Nothing errors,
    /// every write is acknowledged, and the volume reads back with whole
    /// megabytes of another extent's data — or of zeros, where the neighbour
    /// overwrote what was there.
    #[tokio::test]
    async fn an_offset_past_the_slot_is_refused_not_aliased() {
        let dir = std::env::temp_dir().join("stormblock-slot-bounds-test");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(format!("{}.bin", uuid::Uuid::new_v4().simple()));
        let path_str = path.to_str().unwrap().to_string();

        let slot_size = 1024 * 1024;
        let dev = FileDevice::open_with_capacity(&path_str, 64 * slot_size).await.unwrap();
        let dev: Arc<dyn BlockDevice> = Arc::new(dev);
        let slab = Slab::format_with(dev, SlabFormat::new(slot_size, StorageTier::Hot))
            .await
            .unwrap();

        // Inside the slot: an address inside that slot, and nowhere else.
        let (_, at_zero) = slab.slot_device_and_offset(1, 0).unwrap();
        let (_, near_end) = slab.slot_device_and_offset(1, slot_size - 4096).unwrap();
        assert_eq!(near_end - at_zero, slot_size - 4096);

        // At the boundary and beyond: refused. Without this, `slot 1 +
        // slot_size` and `slot 2 + 0` are the same address.
        assert!(slab.slot_device_and_offset(1, slot_size).is_err());
        assert!(slab.slot_device_and_offset(1, 4 * slot_size - 4096).is_err());

        let _ = std::fs::remove_file(&path_str);
    }
}

#[cfg(test)]
mod tests {

    /// A slab written before `table_capacity` existed reads as having room
    /// for exactly its slots, and one that cannot grow writes the same header
    /// it always did.
    #[test]
    fn table_capacity_reads_legacy_headers_as_exact() {
        let mut h = SlabHeader {
            slab_uuid: Uuid::new_v4(), device_uuid: Uuid::new_v4(), slot_size: 1 << 20,
            total_slots: 100, free_slots: 100, data_offset: 1 << 20, table_offset: 4096,
            create_time: 1, update_time: 1, tier: StorageTier::Hot, flags: 0,
            role: SlabRole::Data, meta_offset: 0, meta_size: 0, table_capacity: 100, table_room: 100, span: 100, partner: Uuid::nil(), moved_to: Uuid::nil(), sums_slot: 0, sums_id: 0, checksum: 0, version: 1,
        };
        let b = h.to_bytes();
        assert_eq!(&b[120..124], &[0, 0, 0, 0], "no room beyond total_slots writes zero");
        assert_eq!(SlabHeader::from_bytes(&b).unwrap().table_capacity, 100);
        h.table_capacity = 400;
        let back = SlabHeader::from_bytes(&h.to_bytes()).unwrap();
        assert_eq!(back.table_capacity, 400);
        assert_eq!(back.total_slots, 100);
    }
    use super::*;
    use crate::drive::filedev::FileDevice;

    async fn create_slab_device(size: u64) -> (Arc<dyn BlockDevice>, String) {
        let dir = std::env::temp_dir().join("stormblock-slab-test");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(format!("cont-{}.bin", Uuid::new_v4().simple()));
        let path_str = path.to_str().unwrap().to_string();
        let _ = std::fs::remove_file(&path);
        let dev = FileDevice::open_with_capacity(&path_str, size).await.unwrap();
        (Arc::new(dev), path_str)
    }

    fn cleanup(path: &str) {
        let _ = std::fs::remove_file(path);
    }

    #[tokio::test]
    async fn pending_rebuild_shares_can_follow_a_changed_map() {
        let (dev, path) = create_slab_device(64 * 1024 * 1024).await;
        let mut slab = Slab::format(dev, 64 * 1024, StorageTier::Hot).await.unwrap();
        let slot = slab.allocate_deferred(VolumeId::new(), 0, 1).await.unwrap();
        slab.carry_shares_pending(slot, 4).unwrap();
        assert_eq!(slab.shares(slot).await, 4);
        slab.set_pending_shares(slot, 2).unwrap();
        assert_eq!(slab.shares(slot).await, 2);
        assert!(slab.set_pending_shares(slot, 0).is_err());
        assert_eq!(slab.shares(slot).await, 2);
        cleanup(&path);
    }

    #[tokio::test]
    async fn open_view_falls_back_when_the_table_changes_before_restore() {
        let (dev, path) = create_slab_device(64 * 1024 * 1024).await;
        let mut slab = Slab::format(dev.clone(), 64 * 1024, StorageTier::Hot).await.unwrap();
        let slot = slab.allocate(VolumeId::new(), 0).await.unwrap();
        drop(slab);
        let mut reopened = Slab::open(dev).await.unwrap();
        let view = reopened.view_source();
        reopened.inc_ref(slot).await.unwrap();
        let entries = view.read().await.unwrap();
        assert_eq!(entries.iter().find(|(idx, _)| *idx == slot).unwrap().1.ref_count, 2);
        cleanup(&path);
    }

    /// The batched refcount path must land on disk exactly like the per-slot
    /// path — it coalesces sector writes and skips reads for fully-covered
    /// sectors, both of which could corrupt neighbouring table entries.
    #[tokio::test]
    async fn batched_refcounts_match_disk_after_reopen() {
        let (dev, path) = create_slab_device(64 * 1024 * 1024).await;
        // 64 KB slots so the device holds ~1000 of them: enough for the slot
        // table to span several sectors, which is what the batching groups by.
        let mut slab = Slab::format(dev.clone(), 64 * 1024, StorageTier::Hot)
            .await
            .unwrap();

        // Enough slots to span more than one sector of slot table
        // (4096-byte sector / 64-byte entry = 64 entries per sector).
        let vol = VolumeId::new();
        let mut slots = Vec::new();
        for vext in 0..100u64 {
            slots.push(slab.allocate(vol, vext).await.unwrap());
        }

        // Bump a run that crosses a sector boundary, plus a stray one well
        // past it, so both the coalesced and single-entry paths are used.
        let bumped: Vec<u64> = slots[60..70].to_vec();
        slab.inc_ref_batch(&bumped).await.unwrap();
        slab.inc_ref_batch(&[slots[99]]).await.unwrap();
        slab.sync().await.unwrap();

        let free_before = slab.free_slots();
        drop(slab);

        let reopened = Slab::open(dev.clone()).await.unwrap();
        assert_eq!(reopened.free_slots(), free_before);
        for (i, &s) in slots.iter().enumerate() {
            let expected = if bumped.contains(&s) || i == 99 { 2 } else { 1 };
            assert_eq!(
                reopened.get_slot(s).await.unwrap().ref_count,
                expected,
                "slot {s} (index {i}) refcount"
            );
            // Neighbours in a rewritten sector must keep their identity.
            assert_eq!(reopened.get_slot(s).await.unwrap().volume_id, vol);
            assert_eq!(reopened.get_slot(s).await.unwrap().virtual_extent_idx, i as u64);
        }

        cleanup(&path);
    }

    /// Dropping a clone must return only the slots that hit zero, and leave
    /// the ones its source still holds — the container restart cycle does
    /// this constantly.
    #[tokio::test]
    async fn batched_dec_ref_frees_only_last_reference() {
        let (dev, path) = create_slab_device(64 * 1024 * 1024).await;
        // 64 KB slots so the device holds ~1000 of them: enough for the slot
        // table to span several sectors, which is what the batching groups by.
        let mut slab = Slab::format(dev.clone(), 64 * 1024, StorageTier::Hot)
            .await
            .unwrap();

        let vol = VolumeId::new();
        let mut slots = Vec::new();
        for vext in 0..80u64 {
            slots.push(slab.allocate(vol, vext).await.unwrap());
        }
        let free_after_alloc = slab.free_slots();

        // Clone: every slot now has two references.
        slab.inc_ref_batch(&slots).await.unwrap();

        // Dropping the clone releases one reference from each — none freed.
        let out = slab.dec_ref_batch(&slots).await.unwrap();
        assert_eq!(out.freed, 0, "source still holds every slot");
        assert_eq!(out.retained, slots.len());
        assert!(out.rejected.is_empty());
        assert_eq!(slab.free_slots(), free_after_alloc);

        // Dropping the source too frees them all.
        let out = slab.dec_ref_batch(&slots).await.unwrap();
        assert_eq!(out.freed, slots.len());
        assert_eq!(slab.free_slots(), free_after_alloc + slots.len() as u64);

        drop(slab);
        let reopened = Slab::open(dev.clone()).await.unwrap();
        assert_eq!(reopened.free_slots(), free_after_alloc + slots.len() as u64);
        for &s in &slots {
            assert_eq!(reopened.get_slot(s).await.unwrap().state, SlotState::Free);
        }

        cleanup(&path);
    }

    /// Rewriting a partially-covered sector must preserve the entries the
    /// batch did not touch.
    #[tokio::test]
    async fn batched_persist_preserves_untouched_neighbours() {
        let (dev, path) = create_slab_device(64 * 1024 * 1024).await;
        // 64 KB slots so the device holds ~1000 of them: enough for the slot
        // table to span several sectors, which is what the batching groups by.
        let mut slab = Slab::format(dev.clone(), 64 * 1024, StorageTier::Hot)
            .await
            .unwrap();

        let vol_a = VolumeId::new();
        let vol_b = VolumeId::new();
        // Interleave two volumes so neighbours in the same sector differ.
        let mut a_slots = Vec::new();
        let mut b_slots = Vec::new();
        for vext in 0..40u64 {
            a_slots.push(slab.allocate(vol_a, vext).await.unwrap());
            b_slots.push(slab.allocate(vol_b, vext).await.unwrap());
        }

        // Touch only vol_a's slots; vol_b's share the same sectors.
        slab.inc_ref_batch(&a_slots).await.unwrap();
        slab.sync().await.unwrap();
        drop(slab);

        let reopened = Slab::open(dev.clone()).await.unwrap();
        for (i, &s) in b_slots.iter().enumerate() {
            let slot = reopened.get_slot(s).await.unwrap();
            assert_eq!(slot.ref_count, 1, "untouched neighbour {s} refcount");
            assert_eq!(slot.volume_id, vol_b, "untouched neighbour {s} volume");
            assert_eq!(slot.virtual_extent_idx, i as u64);
        }
        for &s in &a_slots {
            assert_eq!(reopened.get_slot(s).await.unwrap().ref_count, 2);
        }

        cleanup(&path);
    }

    #[tokio::test]
    async fn batched_refcounts_reject_bad_slots_without_mutating() {
        let (dev, path) = create_slab_device(64 * 1024 * 1024).await;
        // 64 KB slots so the device holds ~1000 of them: enough for the slot
        // table to span several sectors, which is what the batching groups by.
        let mut slab = Slab::format(dev.clone(), 64 * 1024, StorageTier::Hot)
            .await
            .unwrap();

        let vol = VolumeId::new();
        let good = slab.allocate(vol, 0).await.unwrap();

        // An out-of-range index anywhere in the batch fails it whole, leaving
        // the valid entries alone rather than half-applied.
        assert!(slab.inc_ref_batch(&[good, u64::MAX]).await.is_err());
        assert_eq!(slab.get_slot(good).await.unwrap().ref_count, 1);

        // Same for a free slot.
        let free_idx = slab.allocate(vol, 1).await.unwrap();
        slab.free(free_idx).await.unwrap();
        assert!(slab.inc_ref_batch(&[good, free_idx]).await.is_err());
        assert_eq!(slab.get_slot(good).await.unwrap().ref_count, 1);

        // Release is deliberately *not* all-or-nothing: the stale entry costs
        // itself, and the healthy slot is still released.
        let out = slab.dec_ref_batch(&[good, free_idx]).await.unwrap();
        assert_eq!(out.freed, 1);
        assert_eq!(out.rejected, vec![(free_idx, DecRefReject::AlreadyFree)]);
        assert_eq!(slab.get_slot(good).await.unwrap().state, SlotState::Free);

        cleanup(&path);
    }

    /// Regression for #37: one stale extent-map entry must not strand every
    /// other extent of the volume being deleted.
    ///
    /// The old `dec_ref_batch` validated the whole batch first and returned
    /// `Err` on the first already-free slot, so nothing was decremented at
    /// all — and the caller discarded that error, leaving the slots allocated
    /// with an owner that no longer existed and no way to reclaim them.
    #[tokio::test]
    async fn one_stale_entry_does_not_strand_the_whole_batch() {
        let (dev, path) = create_slab_device(64 * 1024 * 1024).await;
        let mut slab = Slab::format(dev.clone(), 64 * 1024, StorageTier::Hot)
            .await
            .unwrap();

        let vol = VolumeId::new();
        let mut slots = Vec::new();
        for vext in 0..12u64 {
            slots.push(slab.allocate(vol, vext).await.unwrap());
        }
        let free_before = slab.free_slots();

        // Simulate the divergence: one slot is already free, but the volume's
        // extent map still names it.
        let stale = slots[5];
        slab.free(stale).await.unwrap();

        let out = slab.dec_ref_batch(&slots).await.unwrap();

        assert_eq!(out.rejected, vec![(stale, DecRefReject::AlreadyFree)]);
        assert_eq!(out.freed, slots.len() - 1, "every healthy extent released");
        assert_eq!(
            slab.free_slots(),
            free_before + slots.len() as u64,
            "all 12 slots are back, not zero of them"
        );
        for &s in &slots {
            assert_eq!(slab.get_slot(s).await.unwrap().state, SlotState::Free);
        }

        cleanup(&path);
    }

    /// A slot repeated inside one batch used to underflow `ref_count` to
    /// `u32::MAX` on the second decrement (panic in debug, silent corruption
    /// in release).
    #[tokio::test]
    async fn duplicate_slot_in_batch_does_not_underflow() {
        let (dev, path) = create_slab_device(64 * 1024 * 1024).await;
        let mut slab = Slab::format(dev.clone(), 64 * 1024, StorageTier::Hot)
            .await
            .unwrap();

        let vol = VolumeId::new();
        let slot = slab.allocate(vol, 0).await.unwrap();
        let free_before = slab.free_slots();

        let out = slab.dec_ref_batch(&[slot, slot, slot]).await.unwrap();

        assert_eq!(out.freed, 1, "released once, not three times");
        assert_eq!(
            out.rejected,
            vec![
                (slot, DecRefReject::Duplicate),
                (slot, DecRefReject::Duplicate)
            ]
        );
        assert_eq!(slab.get_slot(slot).await.unwrap().ref_count, 0);
        assert_eq!(slab.free_slots(), free_before + 1);

        cleanup(&path);
    }

    /// Counts writes reaching the device, to prove the batching actually
    /// collapses per-slot round trips rather than merely looking tidier.
    struct WriteCounter {
        inner: Arc<dyn BlockDevice>,
        writes: Arc<std::sync::atomic::AtomicUsize>,
        reads: Arc<std::sync::atomic::AtomicUsize>,
    }

    #[async_trait::async_trait]
    impl BlockDevice for WriteCounter {
        fn id(&self) -> &super::super::DeviceId { self.inner.id() }
        fn capacity_bytes(&self) -> u64 { self.inner.capacity_bytes() }
        fn block_size(&self) -> u32 { self.inner.block_size() }
        fn optimal_io_size(&self) -> u32 { self.inner.optimal_io_size() }
        fn device_type(&self) -> super::super::DriveType { self.inner.device_type() }
        async fn read(&self, offset: u64, buf: &mut [u8]) -> DriveResult<usize> {
            self.reads.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            self.inner.read(offset, buf).await
        }
        async fn write(&self, offset: u64, buf: &[u8]) -> DriveResult<usize> {
            self.writes.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            self.inner.write(offset, buf).await
        }
        async fn flush(&self) -> DriveResult<()> { self.inner.flush().await }
        async fn discard(&self, offset: u64, len: u64) -> DriveResult<()> {
            self.inner.discard(offset, len).await
        }
        fn smart_status(&self) -> DriveResult<super::super::SmartData> {
            self.inner.smart_status()
        }
    }

    /// Writes wait while `armed`: a device whose table write is in flight
    /// for as long as the test wants (#364).
    struct Gated {
        inner: Arc<dyn BlockDevice>,
        armed: Arc<std::sync::atomic::AtomicBool>,
        blocked: Arc<std::sync::atomic::AtomicUsize>,
    }

    #[async_trait::async_trait]
    impl BlockDevice for Gated {
        fn id(&self) -> &super::super::DeviceId { self.inner.id() }
        fn capacity_bytes(&self) -> u64 { self.inner.capacity_bytes() }
        fn block_size(&self) -> u32 { self.inner.block_size() }
        fn optimal_io_size(&self) -> u32 { self.inner.optimal_io_size() }
        fn device_type(&self) -> super::super::DriveType { self.inner.device_type() }
        async fn read(&self, offset: u64, buf: &mut [u8]) -> DriveResult<usize> {
            self.inner.read(offset, buf).await
        }
        async fn write(&self, offset: u64, buf: &[u8]) -> DriveResult<usize> {
            use std::sync::atomic::Ordering::SeqCst;
            if self.armed.load(SeqCst) {
                self.blocked.fetch_add(1, SeqCst);
                while self.armed.load(SeqCst) {
                    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
                }
            }
            self.inner.write(offset, buf).await
        }
        async fn flush(&self) -> DriveResult<()> { self.inner.flush().await }
        async fn discard(&self, offset: u64, len: u64) -> DriveResult<()> {
            self.inner.discard(offset, len).await
        }
        fn smart_status(&self) -> DriveResult<super::super::SmartData> {
            self.inner.smart_status()
        }
    }

    /// #364: a sync writes its slot table with no registry lock held, and a
    /// slot freed while that write is in flight comes out free on the device.
    #[tokio::test]
    async fn a_sync_writes_its_table_with_no_registry_held_and_a_free_meanwhile_wins() {
        use std::sync::atomic::Ordering::SeqCst;
        let (dev, path) = create_slab_device(64 * 1024 * 1024).await;
        let armed = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let blocked = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let gated: Arc<dyn BlockDevice> =
            Arc::new(Gated { inner: dev.clone(), armed: armed.clone(), blocked: blocked.clone() });
        let mut slab = Slab::format(gated, 64 * 1024, StorageTier::Hot).await.unwrap();
        let vol = VolumeId::new();
        let kept = slab.allocate_deferred(vol, 0, 1).await.unwrap();
        let freed = slab.allocate_deferred(vol, 1, 1).await.unwrap();
        slab.confirm(kept);
        slab.confirm(freed);
        let id = slab.slab_id();
        let mut reg = super::super::slab_registry::SlabRegistry::new();
        reg.add(slab);
        let registry = Arc::new(crate::lockwatch::TrackedRwLock::new(reg));

        armed.store(true, SeqCst);
        let r = registry.clone();
        let sync = tokio::spawn(async move { sync_registered(&r, id).await });
        while blocked.load(SeqCst) == 0 {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        // The table write is in flight: the registry is free to write.
        let got_write = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (r, g) = (registry.clone(), got_write.clone());
        let free = tokio::spawn(async move {
            let mut w = r.write().await;
            g.store(true, SeqCst);
            w.get_mut(&id).unwrap().dec_ref_batch(&[freed]).await.map(|o| o.freed)
        });
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !got_write.load(SeqCst) {
            assert!(std::time::Instant::now() < deadline, "the registry was held across the table write");
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        armed.store(false, SeqCst);
        sync.await.unwrap().unwrap();
        assert_eq!(free.await.unwrap().unwrap(), 1);
        sync_registered(&registry, id).await.unwrap();
        drop(registry);

        let reopened = Slab::open(dev.clone()).await.unwrap();
        assert_eq!(reopened.get_slot(kept).await.unwrap().state, SlotState::Allocated);
        assert_eq!(reopened.get_slot(freed).await.unwrap().state, SlotState::Free, "the free written last wins");
        cleanup(&path);
    }

    /// #364: a clone's ref counts change in memory, are read back at once,
    /// and reach the device with the next sync, not before.
    #[tokio::test]
    async fn a_clones_ref_counts_wait_for_the_sync() {
        let (dev, path) = create_slab_device(64 * 1024 * 1024).await;
        let mut slab = Slab::format(dev.clone(), 64 * 1024, StorageTier::Hot).await.unwrap();
        let vol = VolumeId::new();
        let s = slab.allocate(vol, 0).await.unwrap();
        slab.inc_ref_batch(&[s]).await.unwrap();
        assert_eq!(slab.get_slot(s).await.unwrap().ref_count, 2, "memory has it at once");
        assert_eq!(Slab::open(dev.clone()).await.unwrap().get_slot(s).await.unwrap().ref_count, 1, "not yet on the device");
        slab.sync().await.unwrap();
        assert_eq!(Slab::open(dev.clone()).await.unwrap().get_slot(s).await.unwrap().ref_count, 2);
        cleanup(&path);
    }

    /// Bytes written, for what a format costs (#363).
    struct Bytes {
        inner: Arc<dyn BlockDevice>,
        written: Arc<std::sync::atomic::AtomicU64>,
    }

    #[async_trait::async_trait]
    impl BlockDevice for Bytes {
        fn id(&self) -> &super::super::DeviceId { self.inner.id() }
        fn capacity_bytes(&self) -> u64 { self.inner.capacity_bytes() }
        fn block_size(&self) -> u32 { self.inner.block_size() }
        fn optimal_io_size(&self) -> u32 { self.inner.optimal_io_size() }
        fn device_type(&self) -> super::super::DriveType { self.inner.device_type() }
        async fn read(&self, offset: u64, buf: &mut [u8]) -> DriveResult<usize> {
            self.inner.read(offset, buf).await
        }
        async fn write(&self, offset: u64, buf: &[u8]) -> DriveResult<usize> {
            self.written.fetch_add(buf.len() as u64, std::sync::atomic::Ordering::Relaxed);
            self.inner.write(offset, buf).await
        }
        async fn flush(&self) -> DriveResult<()> { self.inner.flush().await }
        async fn discard(&self, offset: u64, len: u64) -> DriveResult<()> {
            self.inner.discard(offset, len).await
        }
        fn smart_status(&self) -> DriveResult<super::super::SmartData> {
            self.inner.smart_status()
        }
    }

    /// A drive that held something before: every byte a pattern that, read
    /// as a slot entry, is not free.
    async fn used_drive(size: u64) -> (Arc<dyn BlockDevice>, String) {
        let (dev, path) = create_slab_device(size).await;
        let junk = vec![0xA5u8; 1 << 20];
        let mut at = 0;
        while at < size {
            dev.write(at, &junk[..(size - at).min(1 << 20) as usize]).await.unwrap();
            at += 1 << 20;
        }
        dev.flush().await.unwrap();
        (dev, path)
    }

    /// #363: a format zeroes one step of the slot table whatever the drive's
    /// size, and reports the whole drive.
    #[tokio::test]
    async fn a_format_writes_one_step_of_the_table_whatever_the_drive() {
        // 2 TiB, sparse: 32 Mi slots of 64 KiB, a 2 GiB table. A step of
        // 4096 entries is 256 KiB of it.
        let (dev, path) = create_slab_device(2 << 40).await;
        let written = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let counted: Arc<dyn BlockDevice> = Arc::new(Bytes { inner: dev.clone(), written: written.clone() });
        let t = std::time::Instant::now();
        let slab = Slab::format_with(
            counted,
            SlabFormat::new(64 * 1024, StorageTier::Hot).with_version(SLAB_VERSION_2).with_commit_step(4096),
        )
        .await
        .unwrap();
        let w = written.load(std::sync::atomic::Ordering::Relaxed);
        println!("2 TiB: {} slots, {} committed, {w} bytes written in {:.2} s", slab.total_slots(), slab.committed_slots(), t.elapsed().as_secs_f64());
        assert!(slab.total_slots() > 30_000_000, "{}", slab.total_slots());
        assert_eq!(slab.committed_slots(), 4096);
        assert_eq!(slab.free_slots(), slab.total_slots(), "the whole drive is free");
        assert!(w < 4 << 20, "a format wrote {w} bytes: more than one step and a header");
        let total = slab.total_slots();
        drop(slab);
        let reopened = Slab::open(dev.clone()).await.unwrap();
        assert_eq!(reopened.total_slots(), total);
        assert_eq!(reopened.committed_slots(), 4096, "open reads the committed part only");
        cleanup(&path);
    }

    /// #363: a slab on a used drive fills past several steps, nothing the
    /// drive held reads as a slot, and a reopen finds exactly what was
    /// allocated. What an older engine reads stays the committed part.
    #[tokio::test]
    async fn a_slab_on_a_used_drive_fills_past_its_steps_and_reopens() {
        let (dev, path) = used_drive(96 << 20).await;
        let mut slab = Slab::format_with(
            dev.clone(),
            SlabFormat::new(64 * 1024, StorageTier::Hot).with_version(SLAB_VERSION_2).with_commit_step(128),
        )
        .await
        .unwrap();
        let total = slab.total_slots();
        assert!(total > 1000, "{total}");
        assert_eq!(slab.committed_slots(), 128);

        // The header as an older engine reads it: the committed part only,
        // and no room to grow into.
        let mut h = vec![0u8; 4096];
        dev.read(0, &mut h).await.unwrap();
        assert_eq!(u64::from_le_bytes(h[52..60].try_into().unwrap()), 128, "total_slots on disk");
        let old_cap = u64::from_le_bytes(h[128..136].try_into().unwrap());
        assert!(old_cap == 0 || old_cap == 128, "table_capacity on disk: {old_cap}");

        let vol = VolumeId::new();
        let mut slots = std::collections::HashSet::new();
        for v in 0..700u64 {
            assert!(slots.insert(slab.allocate(vol, v).await.unwrap()));
        }
        assert!(slab.committed_slots() >= 700);
        assert_eq!(slab.allocated_slots(), 700);
        assert_eq!(slab.free_slots(), total - 700);
        slab.sync().await.unwrap();
        drop(slab);

        let reopened = Slab::open(dev.clone()).await.unwrap();
        assert_eq!(reopened.total_slots(), total);
        assert_eq!(reopened.allocated_slots(), 700, "nothing the drive held reads as a slot");
        let in_use = reopened.slots_in_use().await.unwrap();
        assert_eq!(in_use.len(), 700);
        assert!(in_use.iter().all(|(i, s)| slots.contains(i) && s.volume_id == vol));
        let mut h = vec![0u8; 4096];
        dev.read(0, &mut h).await.unwrap();
        let on_disk = u64::from_le_bytes(h[52..60].try_into().unwrap());
        assert_eq!(on_disk, reopened.committed_slots(), "an older engine reads the committed part");
        cleanup(&path);
    }

    /// #363: the sync path commits the next step ahead of need, with no lock
    /// held, so an allocation rarely waits for one.
    #[tokio::test]
    async fn the_sync_path_commits_ahead_of_need() {
        let (dev, path) = used_drive(64 << 20).await;
        let mut slab = Slab::format_with(
            dev.clone(),
            SlabFormat::new(64 * 1024, StorageTier::Hot).with_version(SLAB_VERSION_2).with_commit_step(256),
        )
        .await
        .unwrap();
        let vol = VolumeId::new();
        for v in 0..250u64 {
            let s = slab.allocate_deferred(vol, v, 1).await.unwrap();
            slab.confirm(s);
        }
        assert_eq!(slab.committed_slots(), 256);
        let id = slab.slab_id();
        let mut reg = super::super::slab_registry::SlabRegistry::new();
        reg.add(slab);
        let registry = Arc::new(crate::lockwatch::TrackedRwLock::new(reg));
        sync_registered(&registry, id).await.unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while registry.read().await.get(&id).unwrap().committed_slots() < 512 {
            assert!(std::time::Instant::now() < deadline, "no step was taken ahead of need");
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        drop(registry);
        let reopened = Slab::open(dev.clone()).await.unwrap();
        assert_eq!(reopened.committed_slots(), 512);
        assert_eq!(reopened.allocated_slots(), 250);
        cleanup(&path);
    }

    /// #363: a format-1 slab is still zeroed whole: engines before the steps
    /// read all of it.
    #[tokio::test]
    async fn a_format_1_slab_is_zeroed_whole() {
        let (dev, path) = used_drive(32 << 20).await;
        let slab = Slab::format_with(
            dev.clone(),
            SlabFormat::new(64 * 1024, StorageTier::Hot).with_version(SLAB_VERSION).with_commit_step(64),
        )
        .await
        .unwrap();
        assert_eq!(slab.committed_slots(), slab.total_slots());
        drop(slab);
        assert_eq!(Slab::open(dev.clone()).await.unwrap().allocated_slots(), 0);
        cleanup(&path);
    }

    /// A clone of an N-extent image must cost sectors touched, not N round
    /// trips — that is the whole point of the batching, and it is what keeps
    /// clone latency flat as VM images grow.
    #[tokio::test]
    async fn batched_refcounts_collapse_device_writes() {
        let (dev, path) = create_slab_device(64 * 1024 * 1024).await;
        let writes = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let reads = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counting: Arc<dyn BlockDevice> = Arc::new(WriteCounter {
            inner: dev.clone(),
            writes: writes.clone(),
            reads: reads.clone(),
        });

        let mut slab = Slab::format(counting, 64 * 1024, StorageTier::Hot)
            .await
            .unwrap();

        let vol = VolumeId::new();
        let mut slots = Vec::new();
        for vext in 0..256u64 {
            slots.push(slab.allocate(vol, vext).await.unwrap());
        }

        // 4096-byte sectors hold 64 entries each, so 256 contiguous slots are
        // 4 sectors: 4 writes, and no reads because each is fully covered.
        writes.store(0, std::sync::atomic::Ordering::Relaxed);
        reads.store(0, std::sync::atomic::Ordering::Relaxed);
        slab.inc_ref_batch(&slots).await.unwrap();
        assert_eq!(writes.load(std::sync::atomic::Ordering::Relaxed), 0, "counts wait for the sync (#364)");
        slab.sync().await.unwrap();

        let w = writes.load(std::sync::atomic::Ordering::Relaxed);
        let r = reads.load(std::sync::atomic::Ordering::Relaxed);
        assert_eq!(w, 4, "256 slots over 64-entry sectors should be 4 writes, got {w}");
        assert_eq!(r, 0, "fully covered sectors need no read, got {r}");

        // Per-slot would have been 256 writes and 256 reads.
        assert!(w < slots.len() / 10);

        cleanup(&path);
    }

    #[tokio::test]
    async fn prepared_refcounts_never_read_or_write_under_the_caller_guard() {
        use std::sync::atomic::Ordering::Relaxed;
        let (dev, path) = create_slab_device(64 * 1024 * 1024).await;
        let writes = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let reads = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counting: Arc<dyn BlockDevice> = Arc::new(WriteCounter {
            inner: dev,
            writes: writes.clone(),
            reads: reads.clone(),
        });
        let mut slab = Slab::format(counting, 64 * 1024, StorageTier::Hot).await.unwrap();
        let slot = slab.allocate(VolumeId::new(), 0).await.unwrap();
        slab.sync().await.unwrap();
        let pre = slab.table().read_many(&[slot]).await.unwrap();
        let mut stale = pre.clone();
        stale.epoch = u64::MAX;
        assert!(slab.prepared_slots(&[slot], Some(&stale)).unwrap().is_none());
        let prepared = slab.prepared_slots(&[slot], Some(&pre)).unwrap().unwrap();
        reads.store(0, Relaxed);
        writes.store(0, Relaxed);
        slab.inc_ref_batch_prepared(&[slot], &prepared).unwrap();
        let (_, retained) = slab.dec_ref_batch_deferred_prepared(&[slot], &prepared).unwrap();
        assert!(retained.is_empty());
        let (_, finish) = slab.dec_ref_batch_deferred_prepared(&[slot], &prepared).unwrap();
        assert_eq!(reads.load(Relaxed), 0);
        assert_eq!(writes.load(Relaxed), 0);
        finish.finish().await.unwrap();
        assert!(writes.load(Relaxed) > 0);
        cleanup(&path);
    }

    /// Freeing a slot must hand the space back to the *device*, not just mark
    /// it free inside the slab. Without this a clone-per-container workload
    /// grows forever: allocation was measured going 72 -> 116 MB live and
    /// never coming down (#28).
    ///
    /// Measured by allocated blocks (`du`), not apparent size — hole punching
    /// deliberately keeps the length so slab offsets stay valid.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn freeing_slots_punches_holes_in_the_backing_file() {
        use std::os::unix::fs::MetadataExt;

        let (dev, path) = create_slab_device(64 * 1024 * 1024).await;
        let mut slab = Slab::format(dev.clone(), 1024 * 1024, StorageTier::Hot)
            .await
            .unwrap();

        let blocks = |p: &str| std::fs::metadata(p).map(|m| m.blocks()).unwrap_or(0);
        let baseline = blocks(&path);

        // Fill 16 slots with real data so they occupy blocks on disk.
        let vol = VolumeId::new();
        let mut slots = Vec::new();
        let payload = vec![0xA5u8; 1024 * 1024];
        for vext in 0..16u64 {
            let s = slab.allocate(vol, vext).await.unwrap();
            slab.write_slot(s, 0, &payload).await.unwrap();
            slots.push(s);
        }
        slab.device().flush().await.unwrap();
        let filled = blocks(&path);
        assert!(
            filled > baseline,
            "writing should allocate blocks: {baseline} -> {filled}"
        );

        // Release them through the batched path (what dropping a clone uses).
        let out = slab.dec_ref_batch(&slots).await.unwrap();
        assert_eq!(out.freed, slots.len());
        slab.device().flush().await.unwrap();

        let after = blocks(&path);
        assert!(
            after < filled,
            "freed slots must return blocks to the filesystem: {filled} -> {after}"
        );

        // The file keeps its length, so slab offsets remain valid.
        let len = std::fs::metadata(&path).unwrap().len();
        assert_eq!(len, 64 * 1024 * 1024, "punching must not truncate the slab");

        cleanup(&path);
    }

    /// The single-slot route must reclaim too, not only the batched one.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn single_slot_free_also_punches() {
        use std::os::unix::fs::MetadataExt;

        let (dev, path) = create_slab_device(32 * 1024 * 1024).await;
        let mut slab = Slab::format(dev.clone(), 1024 * 1024, StorageTier::Hot)
            .await
            .unwrap();

        let vol = VolumeId::new();
        let s = slab.allocate(vol, 0).await.unwrap();
        slab.write_slot(s, 0, &vec![0x5Au8; 1024 * 1024]).await.unwrap();
        slab.device().flush().await.unwrap();
        let filled = std::fs::metadata(&path).unwrap().blocks();

        slab.free(s).await.unwrap();
        slab.device().flush().await.unwrap();
        let after = std::fs::metadata(&path).unwrap().blocks();

        assert!(after < filled, "free() must discard: {filled} -> {after}");
        cleanup(&path);
    }

    #[tokio::test]
    async fn format_and_open_roundtrip() {
        let (dev, path) = create_slab_device(100 * 1024 * 1024).await;
        let cont = Slab::format(dev.clone(), DEFAULT_SLOT_SIZE, StorageTier::Hot)
            .await
            .unwrap();
        let id = cont.id;
        let total = cont.total_slots();
        let free = cont.free_slots();
        assert!(total > 0);
        assert_eq!(total, free);

        // Re-open
        let cont2 = Slab::open(dev).await.unwrap();
        assert_eq!(cont2.id, id);
        assert_eq!(cont2.total_slots(), total);
        assert_eq!(cont2.free_slots(), free);
        assert_eq!(cont2.tier(), StorageTier::Hot);

        cleanup(&path);
    }

    #[tokio::test]
    async fn allocate_and_free() {
        let (dev, path) = create_slab_device(10 * 1024 * 1024).await;
        let mut cont = Slab::format(dev, DEFAULT_SLOT_SIZE, StorageTier::Warm)
            .await
            .unwrap();
        let total = cont.total_slots();
        let vol = VolumeId::new();

        let slot0 = cont.allocate(vol, 0).await.unwrap();
        assert_eq!(cont.free_slots(), total - 1);
        assert_eq!(cont.allocated_slots(), 1);

        let slot1 = cont.allocate(vol, 1).await.unwrap();
        assert_ne!(slot0, slot1);
        assert_eq!(cont.free_slots(), total - 2);

        // Find
        assert_eq!(cont.find_slot(vol, 0).await, Some(slot0));
        assert_eq!(cont.find_slot(vol, 1).await, Some(slot1));
        assert_eq!(cont.find_slot(vol, 999).await, None);

        // Free
        cont.free(slot0).await.unwrap();
        assert_eq!(cont.free_slots(), total - 1);
        assert_eq!(cont.find_slot(vol, 0).await, None);

        cleanup(&path);
    }

    #[tokio::test]
    async fn read_write_slot() {
        let (dev, path) = create_slab_device(10 * 1024 * 1024).await;
        let mut cont = Slab::format(dev, DEFAULT_SLOT_SIZE, StorageTier::Hot)
            .await
            .unwrap();
        let vol = VolumeId::new();

        let slot = cont.allocate(vol, 0).await.unwrap();

        // Write
        let data = vec![0xDE_u8; 4096];
        cont.write_slot(slot, 0, &data).await.unwrap();

        // Read back
        let mut buf = vec![0u8; 4096];
        cont.read_slot(slot, 0, &mut buf).await.unwrap();
        assert_eq!(buf, data);

        // Write at offset within slot
        let data2 = vec![0xAB_u8; 512];
        cont.write_slot(slot, 8192, &data2).await.unwrap();
        let mut buf2 = vec![0u8; 512];
        cont.read_slot(slot, 8192, &mut buf2).await.unwrap();
        assert_eq!(buf2, data2);

        cleanup(&path);
    }

    #[tokio::test]
    async fn ref_count_inc_dec() {
        let (dev, path) = create_slab_device(10 * 1024 * 1024).await;
        let mut cont = Slab::format(dev, DEFAULT_SLOT_SIZE, StorageTier::Hot)
            .await
            .unwrap();
        let vol = VolumeId::new();
        let total = cont.total_slots();

        let slot = cont.allocate(vol, 0).await.unwrap();
        assert_eq!(cont.get_slot(slot).await.unwrap().ref_count, 1);

        cont.inc_ref(slot).await.unwrap();
        assert_eq!(cont.get_slot(slot).await.unwrap().ref_count, 2);

        cont.inc_ref(slot).await.unwrap();
        assert_eq!(cont.get_slot(slot).await.unwrap().ref_count, 3);

        // dec_ref doesn't free until 0
        let freed = cont.dec_ref(slot).await.unwrap();
        assert!(!freed);
        assert_eq!(cont.get_slot(slot).await.unwrap().ref_count, 2);

        let freed = cont.dec_ref(slot).await.unwrap();
        assert!(!freed);
        assert_eq!(cont.get_slot(slot).await.unwrap().ref_count, 1);

        // Final dec_ref frees the slot
        let freed = cont.dec_ref(slot).await.unwrap();
        assert!(freed);
        assert_eq!(cont.free_slots(), total);

        cleanup(&path);
    }

    #[tokio::test]
    async fn bitmap_exhaustion() {
        // Small device: only fits a few slots
        let slot_size = DEFAULT_SLOT_SIZE;
        // 3 MB = header + table + ~2 data slots
        let (dev, path) = create_slab_device(3 * 1024 * 1024).await;
        let mut cont = Slab::format(dev, slot_size, StorageTier::Cold)
            .await
            .unwrap();
        let total = cont.total_slots();
        let vol = VolumeId::new();

        // Allocate all slots
        for i in 0..total {
            cont.allocate(vol, i).await.unwrap();
        }
        assert_eq!(cont.free_slots(), 0);

        // Next allocation should fail
        let result = cont.allocate(vol, total);
        assert!(result.await.is_err());

        cleanup(&path);
    }

    #[tokio::test]
    async fn multi_volume_slots() {
        let (dev, path) = create_slab_device(10 * 1024 * 1024).await;
        let mut cont = Slab::format(dev, DEFAULT_SLOT_SIZE, StorageTier::Warm)
            .await
            .unwrap();

        let vol_a = VolumeId::new();
        let vol_b = VolumeId::new();

        let slot_a0 = cont.allocate(vol_a, 0).await.unwrap();
        let slot_b0 = cont.allocate(vol_b, 0).await.unwrap();
        let slot_a1 = cont.allocate(vol_a, 1).await.unwrap();

        assert_ne!(slot_a0, slot_b0);
        assert_ne!(slot_a0, slot_a1);
        assert_eq!(cont.find_slot(vol_a, 0).await, Some(slot_a0));
        assert_eq!(cont.find_slot(vol_b, 0).await, Some(slot_b0));
        assert_eq!(cont.find_slot(vol_a, 1).await, Some(slot_a1));

        // Free vol_a slot 0, vol_b slot 0 should still be there
        cont.free(slot_a0).await.unwrap();
        assert_eq!(cont.find_slot(vol_a, 0).await, None);
        assert_eq!(cont.find_slot(vol_b, 0).await, Some(slot_b0));

        cleanup(&path);
    }

    #[tokio::test]
    async fn persistence_across_reopen() {
        let (dev, path) = create_slab_device(10 * 1024 * 1024).await;
        let vol = VolumeId::new();

        // Format and allocate
        let slot_idx;
        {
            let mut cont = Slab::format(dev.clone(), DEFAULT_SLOT_SIZE, StorageTier::Hot)
                .await
                .unwrap();
            slot_idx = cont.allocate(vol, 42).await.unwrap();
            cont.write_slot(slot_idx, 0, &[0xFF; 4096]).await.unwrap();
            cont.device.flush().await.unwrap();
        }

        // Re-open and verify
        let cont2 = Slab::open(dev).await.unwrap();
        assert_eq!(cont2.find_slot(vol, 42).await, Some(slot_idx));
        let slot = cont2.get_slot(slot_idx).await.unwrap();
        assert_eq!(slot.state, SlotState::Allocated);
        assert_eq!(slot.volume_id, vol);
        assert_eq!(slot.virtual_extent_idx, 42);
        assert_eq!(slot.ref_count, 1);

        let mut buf = vec![0u8; 4096];
        cont2.read_slot(slot_idx, 0, &mut buf).await.unwrap();
        assert!(buf.iter().all(|&b| b == 0xFF));

        cleanup(&path);
    }

    #[test]
    fn slot_entry_roundtrip() {
        let slot = Slot {
            state: SlotState::Allocated,
            volume_id: VolumeId::new(),
            virtual_extent_idx: 42,
            ref_count: 3,
            generation: 7,
        };
        let bytes = slot.to_bytes();
        let decoded = Slot::from_bytes(&bytes).unwrap();
        assert_eq!(decoded.state, SlotState::Allocated);
        assert_eq!(decoded.volume_id, slot.volume_id);
        assert_eq!(decoded.virtual_extent_idx, 42);
        assert_eq!(decoded.ref_count, 3);
        assert_eq!(decoded.generation, 7);
    }

    #[test]
    fn slot_entry_crc_detects_corruption() {
        let slot = Slot {
            state: SlotState::Allocated,
            volume_id: VolumeId::new(),
            virtual_extent_idx: 1,
            ref_count: 1,
            generation: 1,
        };
        let mut bytes = slot.to_bytes();
        bytes[5] ^= 0xFF; // corrupt a byte
        assert!(Slot::from_bytes(&bytes).is_none());
    }

    /// v2 (#158): the table's capacity past 4 Gi, a checksum over the
    /// extended header; v1 code would refuse the version.
    #[test]
    fn a_v2_header_keeps_a_capacity_past_four_gi() {
        let h = SlabHeader {
            slab_uuid: Uuid::new_v4(), device_uuid: Uuid::new_v4(), slot_size: 4096,
            total_slots: 5_000_000_000, free_slots: 5_000_000_000, data_offset: 1 << 40, table_offset: 4096,
            create_time: 1, update_time: 1, tier: StorageTier::Cold, flags: 0,
            role: SlabRole::Data, meta_offset: 4096, meta_size: 1 << 30, table_capacity: 9_000_000_000,
            table_room: 9_000_000_000, span: 5_000_000_000, partner: Uuid::from_u128(0x402), moved_to: Uuid::from_u128(0x350), sums_slot: 7, sums_id: 0x869, checksum: 0, version: SLAB_VERSION_2,
        };
        let mut b = h.to_bytes();
        assert_eq!(u32::from_le_bytes(b[8..12].try_into().unwrap()), 2);
        let back = SlabHeader::from_bytes(&b).unwrap();
        assert_eq!(back.version, SLAB_VERSION_2);
        assert_eq!(back.table_capacity, 9_000_000_000);
        assert_eq!(back.total_slots, 5_000_000_000);
        assert_eq!(back.partner, Uuid::from_u128(0x402), "the partner (#402) round-trips");
        assert_eq!(back.moved_to, Uuid::from_u128(0x350), "where the system moved (#350) round-trips");
        assert_eq!((back.sums_slot, back.sums_id), (7, 0x869), "where the checksums are (#869) round-trips");
        b[160] ^= 1;
        assert!(SlabHeader::from_bytes(&b).is_err(), "the partner is checksummed");
        b[160] ^= 1;
        b[130] ^= 1;
        assert!(SlabHeader::from_bytes(&b).is_err(), "the extended header is checksummed");
    }

    /// #158 at the scale it is for: a v2 slab of 4.25 Gi slots (17 TiB in
    /// 4 KiB slots, emulated), one slot taken where its index needs 64 bits,
    /// its entry and its data read back after a reopen. Ignored: minutes, and
    /// ~0.6 GiB of free map; `cargo nextest run --run-ignored only past_four_gi`.
    #[tokio::test]
    #[ignore]
    async fn a_v2_slab_past_four_gi_slots_addresses_every_slot() {
        let uri = format!("emulated://past4gi-{}?size=17T", Uuid::new_v4().simple());
        let dev = crate::drive::open_path(&uri, false).await.unwrap();
        let t = std::time::Instant::now();
        let mut slab =
            Slab::format_with(dev.clone(), SlabFormat::new(4096, StorageTier::Cold).with_version(SLAB_VERSION_2))
                .await
                .unwrap();
        println!("format: {} slots in {:.1} s", slab.total_slots(), t.elapsed().as_secs_f64());
        assert!(slab.total_slots() > u32::MAX as u64);
        let idx = u32::MAX as u64 + 7;
        let vol = VolumeId(Uuid::new_v4());
        let slot = Slot { state: SlotState::Allocated, volume_id: vol, virtual_extent_idx: 42, ref_count: 1, generation: 3 };
        slab.write_slot(idx, 0, &[0xAB; 4096]).await.unwrap();
        slab.table.write(&[(idx, slot.to_bytes())]).await.unwrap();
        slab.free_bitmap.set(idx as usize, false);
        slab.free_count -= 1;
        dev.flush().await.unwrap();
        drop(slab);

        let t = std::time::Instant::now();
        let slab = Slab::open(dev).await.unwrap();
        println!("open: {:.1} s", t.elapsed().as_secs_f64());
        assert_eq!(slab.format_version(), SLAB_VERSION_2);
        assert_eq!(slab.allocated_slots(), 1);
        let got = slab.get_slot(idx).await.expect("the slot past 4 Gi");
        assert_eq!((got.volume_id, got.virtual_extent_idx, got.generation), (vol, 42, 3));
        let mut buf = vec![0u8; 4096];
        slab.read_slot(idx, 0, &mut buf).await.unwrap();
        assert!(buf.iter().all(|&b| b == 0xAB));
        assert_eq!(slab.owner(idx).await, Some((vol, 42)));
    }

    #[tokio::test]
    async fn a_v2_slab_formats_an_empty_store_and_refuses_v1_metadata() {
        let dev = crate::drive::open_path(&format!("emulated://v2slab-{}?size=1G", Uuid::new_v4()), false).await.unwrap();
        let slab = Slab::format_with(
            dev.clone(),
            SlabFormat::new(1 << 20, StorageTier::Hot).with_version(SLAB_VERSION_2).with_auto_metadata(1 << 30),
        )
        .await
        .unwrap();
        assert_eq!(slab.format_version(), SLAB_VERSION_2);
        assert!(slab.read_metadata().await.is_err());
        assert!(slab.metadata_writer().write(b"x").await.is_err());
        let (d, off, size) = slab.metadata_region().unwrap();
        assert!(size >= 1 << 20);
        let mut store = crate::volume::metav2::MetaV2::open(d, off, size).await.unwrap().unwrap();
        assert!(store.scan().await.unwrap().is_empty());
        let reopened = Slab::open(dev).await.unwrap();
        assert_eq!(reopened.format_version(), SLAB_VERSION_2);
    }

    #[test]
    fn header_roundtrip() {
        let header = SlabHeader {
            slab_uuid: Uuid::new_v4(),
            device_uuid: Uuid::new_v4(),
            slot_size: DEFAULT_SLOT_SIZE,
            total_slots: 100,
            free_slots: 95,
            data_offset: 2 * 1024 * 1024,
            table_offset: HEADER_SIZE,
            create_time: 1234567890,
            update_time: 1234567900,
            tier: StorageTier::Warm,
            flags: 0,
            role: SlabRole::Data,
            meta_offset: HEADER_SIZE,
            meta_size: 128 * 1024,
            table_capacity: 0,
            table_room: 0,
            span: 0,
            partner: Uuid::nil(), moved_to: Uuid::nil(), sums_slot: 0, sums_id: 0,
            checksum: 0,
            version: 1,
        };
        let bytes = header.to_bytes();
        let decoded = SlabHeader::from_bytes(&bytes).unwrap();
        assert_eq!(decoded.slab_uuid, header.slab_uuid);
        assert_eq!(decoded.device_uuid, header.device_uuid);
        assert_eq!(decoded.slot_size, DEFAULT_SLOT_SIZE);
        assert_eq!(decoded.total_slots, 100);
        assert_eq!(decoded.free_slots, 95);
        assert_eq!(decoded.tier, StorageTier::Warm);
        assert_eq!(decoded.role, SlabRole::Data);
        assert_eq!(decoded.meta_offset, HEADER_SIZE);
        assert_eq!(decoded.meta_size, 128 * 1024);
    }

    /// The role byte lives where v1 wrote padding, so a slab formatted before
    /// roles existed reads as `System` — which is what every one of them is.
    #[test]
    fn a_header_with_a_zero_role_byte_reads_as_system() {
        let header = SlabHeader {
            slab_uuid: Uuid::new_v4(),
            device_uuid: Uuid::new_v4(),
            slot_size: DEFAULT_SLOT_SIZE,
            total_slots: 8,
            free_slots: 8,
            data_offset: 2 * 1024 * 1024,
            table_offset: HEADER_SIZE,
            create_time: 0,
            update_time: 0,
            tier: StorageTier::Hot,
            flags: 0,
            role: SlabRole::System,
            meta_offset: 0,
            meta_size: 0,
            table_capacity: 0,
            table_room: 0,
            span: 0,
            partner: Uuid::nil(), moved_to: Uuid::nil(), sums_slot: 0, sums_id: 0,
            checksum: 0,
            version: 1,
        };
        let bytes = header.to_bytes();
        assert_eq!(bytes[102], 0, "system is the zero value, so v1 padding decodes to it");
        assert_eq!(SlabHeader::from_bytes(&bytes).unwrap().role, SlabRole::System);
    }

    #[tokio::test]
    async fn a_data_slab_says_so_after_a_reopen() {
        let (dev, path) = create_slab_device(8 * 1024 * 1024).await;
        let slab = Slab::format_with(
            dev.clone(),
            SlabFormat::new(64 * 1024, StorageTier::Hot).with_role(SlabRole::Data),
        )
        .await
        .unwrap();
        assert!(slab.is_data());
        drop(slab);
        let reopened = Slab::open(dev).await.unwrap();
        assert_eq!(reopened.role(), SlabRole::Data);
        assert!(reopened.is_data());
        let _ = std::fs::remove_file(path);
    }

    /// A slab formatted before the metadata region existed has zeros where
    /// its offset and size now live, and must read as "no region" rather than
    /// as a region at offset 0 — which is the header itself.
    #[tokio::test]
    async fn slab_without_a_region_reads_as_having_none() {
        let (dev, path) = create_slab_device(8 * 1024 * 1024).await;
        let slab = Slab::format(dev.clone(), 64 * 1024, StorageTier::Hot).await.unwrap();
        assert!(!slab.has_metadata_region());
        assert_eq!(slab.metadata_capacity(), 0);
        assert!(slab.read_metadata().await.unwrap().is_none());
        assert!(slab.write_metadata(b"anything").await.is_err());
        cleanup(&path);
    }

    #[tokio::test]
    async fn embedded_metadata_survives_reopen() {
        let (dev, path) = create_slab_device(8 * 1024 * 1024).await;
        let slab = Slab::format_with(
            dev.clone(),
            SlabFormat::new(64 * 1024, StorageTier::Hot).with_version(SLAB_VERSION).with_metadata(64 * 1024),
        )
        .await
        .unwrap();
        assert!(slab.has_metadata_region());
        assert!(slab.read_metadata().await.unwrap().is_none());

        slab.write_metadata(b"first").await.unwrap();
        assert_eq!(slab.read_metadata().await.unwrap().unwrap(), b"first");
        // The second write lands in the other copy; the newest generation wins.
        slab.write_metadata(b"second").await.unwrap();
        assert_eq!(slab.read_metadata().await.unwrap().unwrap(), b"second");
        slab.write_metadata(b"third").await.unwrap();

        let total = slab.total_slots();
        drop(slab);
        let reopened = Slab::open(dev.clone()).await.unwrap();
        assert_eq!(reopened.total_slots(), total);
        assert_eq!(reopened.read_metadata().await.unwrap().unwrap(), b"third");
        cleanup(&path);
    }

    /// The region is two copies for one reason: a write that never finished
    /// must leave the previous one readable.
    #[tokio::test]
    async fn a_torn_copy_falls_back_to_the_other() {
        let (dev, path) = create_slab_device(8 * 1024 * 1024).await;
        let slab = Slab::format_with(
            dev.clone(),
            SlabFormat::new(64 * 1024, StorageTier::Hot).with_version(SLAB_VERSION).with_metadata(64 * 1024),
        )
        .await
        .unwrap();
        slab.write_metadata(b"good").await.unwrap();
        slab.write_metadata(b"newer").await.unwrap();

        // Scribble over the copy the last write went to.
        let target = slab.meta_copy_offset(1);
        let mut buf = vec![0u8; 4096];
        dev.read(target, &mut buf).await.unwrap();
        buf[META_COPY_HEADER as usize + 1] ^= 0xFF;
        dev.write(target, &buf).await.unwrap();

        assert_eq!(slab.read_metadata().await.unwrap().unwrap(), b"good");
        cleanup(&path);
    }

    #[tokio::test]
    async fn metadata_larger_than_the_region_is_refused() {
        let (dev, path) = create_slab_device(8 * 1024 * 1024).await;
        let slab = Slab::format_with(
            dev.clone(),
            SlabFormat::new(64 * 1024, StorageTier::Hot).with_version(SLAB_VERSION).with_metadata(16 * 1024),
        )
        .await
        .unwrap();
        let big = vec![7u8; slab.metadata_capacity() as usize + 1];
        assert!(slab.write_metadata(&big).await.is_err());
        // …and the region is still readable, not half-written.
        assert!(slab.read_metadata().await.unwrap().is_none());
        cleanup(&path);
    }
}

/// Secure delete (#286): a freed slot is `Erasing` until it is overwritten.
#[cfg(test)]
mod erase_tests {
    use super::*;
    use crate::drive::erase::EraseLevel;
    use crate::drive::filedev::FileDevice;

    const SLOT: u64 = 64 * 1024;

    async fn device(dir: &tempfile::TempDir) -> Arc<dyn BlockDevice> {
        let p = dir.path().join("slab.bin");
        Arc::new(FileDevice::open_with_capacity(p.to_str().unwrap(), 1024 * 1024).await.unwrap())
    }

    async fn raw(dev: &Arc<dyn BlockDevice>, slab: &Slab, idx: u64) -> Vec<u8> {
        let mut b = vec![0u8; SLOT as usize];
        dev.read(slab.data_offset() + idx * SLOT, &mut b).await.unwrap();
        b
    }

    #[tokio::test]
    async fn a_freed_slot_is_never_handed_out_until_it_is_overwritten() {
        let dir = tempfile::tempdir().unwrap();
        let dev = device(&dir).await;
        let mut slab = Slab::format(dev.clone(), SLOT, StorageTier::Hot).await.unwrap();
        slab.set_erase_level(EraseLevel::Once);
        let vol = VolumeId::new();
        let mut slots = Vec::new();
        while let Ok(s) = slab.allocate(vol, slots.len() as u64).await {
            slots.push(s);
        }
        let secret = slots[0];
        slab.write_slot(secret, 0, &vec![0xAB; SLOT as usize]).await.unwrap();
        slab.free(secret).await.unwrap();

        assert_eq!(slab.get_slot(secret).await.unwrap().state, SlotState::Erasing);
        assert_eq!(slab.shares(secret).await, 0);
        assert_eq!(slab.erasing_slots(), 1);
        assert_eq!(slab.erasing_for(vol), 1);
        assert!(slab.allocate(vol, 999).await.is_err(), "an erasing slot was handed out");
        assert!(slab.free(secret).await.is_err(), "an erasing slot freed twice");

        // A stop before the eraser ran: the erase is still owed after it.
        slab.sync().await.unwrap();
        drop(slab);
        let mut slab = Slab::open(dev.clone()).await.unwrap();
        assert_eq!(slab.get_slot(secret).await.unwrap().state, SlotState::Erasing);
        assert_eq!(slab.erasing_for(vol), 1);
        assert!(slab.allocate(vol, 999).await.is_err());
        assert!(raw(&dev, &slab, secret).await.iter().all(|&b| b == 0xAB));

        let jobs = slab.take_erasing(8);
        assert_eq!(jobs.len(), 1);
        assert_eq!((jobs[0].slot, jobs[0].level, jobs[0].volume), (secret, EraseLevel::Once, vol));
        assert!(slab.take_erasing(8).is_empty(), "a slot taken by the eraser was taken twice");
        crate::volume::erase::erase_one(&jobs[0]).await.unwrap();
        slab.finish_erase(secret).await.unwrap();

        assert!(raw(&dev, &slab, secret).await.iter().all(|&b| b == 0), "not overwritten");
        assert_eq!(slab.erasing_slots(), 0);
        assert_eq!(slab.erasing_for(vol), 0);
        assert_eq!(slab.allocate(vol, 999).await.unwrap(), secret);
    }

    #[tokio::test]
    async fn a_delete_asking_for_more_gets_dod3_with_its_last_pass_read_back() {
        let dir = tempfile::tempdir().unwrap();
        let dev = device(&dir).await;
        let mut slab = Slab::format(dev.clone(), SLOT, StorageTier::Hot).await.unwrap();
        let vol = VolumeId::new();
        let a = slab.allocate(vol, 0).await.unwrap();
        let b = slab.allocate(vol, 1).await.unwrap();
        slab.write_slot(a, 0, &vec![0xAB; SLOT as usize]).await.unwrap();

        slab.set_erase_override(Some(EraseLevel::Dod3));
        let out = slab.dec_ref_batch(&[a]).await.unwrap();
        slab.set_erase_override(None);
        assert_eq!(out.freed, 1);
        assert_eq!(slab.get_slot(a).await.unwrap().state, SlotState::Erasing);
        let job = slab.take_erasing(8).pop().unwrap();
        assert_eq!(job.level, EraseLevel::Dod3);
        crate::volume::erase::erase_one(&job).await.unwrap();
        slab.finish_erase(a).await.unwrap();
        let after = raw(&dev, &slab, a).await;
        assert!(!after.windows(16).any(|w| w.iter().all(|&x| x == 0xAB)), "dod3 left the data");

        // No level, no override: freed as before #286.
        slab.free(b).await.unwrap();
        assert_eq!(slab.get_slot(b).await.unwrap().state, SlotState::Free);
        assert_eq!(slab.erasing_slots(), 0);
    }

    #[test]
    fn an_erasing_entry_round_trips_and_is_not_owned() {
        let s = Slot { state: SlotState::Erasing, volume_id: VolumeId::new(), virtual_extent_idx: 7, ref_count: 7, generation: 3 };
        let back = Slot::from_bytes(&s.to_bytes()).unwrap();
        assert_eq!(back.state, SlotState::Erasing);
        assert_eq!(EraseLevel::from_code(back.ref_count), EraseLevel::Dod7);
        assert!(!SlotState::Erasing.is_owned() && !SlotState::Free.is_owned());
        assert!(SlotState::Allocated.is_owned() && SlotState::Moving.is_owned());
    }
}
