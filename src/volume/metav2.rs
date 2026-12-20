//! Metadata format v2 (#158, with #157): `docs/metadata-v2.md`.
//!
//! A metadata region (a slab's, or `metadata.v2` in the data directory) is:
//!
//! ```text
//! | superblock A | superblock B | log (ring)            | pages (4 KiB each)   |
//! ```
//!
//! * **Pages** hold one copy-on-write B-tree of `(key → value)`, keys being
//!   `(volume, kind, index)`: the document (extent size, arrays), each
//!   volume's header, its extents and its parity groups. A checkpoint writes
//!   new pages for what changed, flushes, then writes the other superblock
//!   naming the new root: a cut leaves the previous root whole.
//! * **The log** is where a persist goes: the changes since the last persist,
//!   one record, one flush (#157). O(changes), where v1 rewrote every
//!   volume's whole record into both copies of every metadata slab.
//! * **Recovery**: the newer superblock that checks, its tree, then the log
//!   records after its checkpoint in sequence, stopping at the first that
//!   fails its checksum (a torn tail) or is out of sequence (a record of an
//!   earlier lap of the ring).
//!
//! Pages freed by a checkpoint are reused only once the superblock that no
//! longer names them is durable, so the older superblock's tree stays whole
//! until the newer one is: the pair is what makes a torn superblock safe.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io;
use std::sync::Arc;

use serde::{Deserialize, Serialize};

use crate::drive::BlockDevice;

pub const PAGE: u64 = 4096;
const SB_MAGIC: [u8; 8] = *b"SMV2SUPR";
const SB_VERSION: u32 = 1;
const LOG_MAGIC: [u8; 8] = *b"SMV2LOG\0";
const LOG_HEADER: usize = 40;
const PAGE_MAGIC: u32 = u32::from_le_bytes(*b"SMPG");
const PAGE_HEADER: usize = 16;
const LEAF: u8 = 1;
const INTERNAL: u8 = 2;
/// No tree: the store holds nothing.
const EMPTY: u64 = u64::MAX;
/// Bytes of one key: volume (16), kind (1), index big-endian (8).
pub const KEY_LEN: usize = 25;
/// The largest value one entry holds; a volume header is chunked to this.
pub const MAX_VALUE: usize = 1536;
/// A leaf entry: key, value length, value.
const LEAF_ENTRY: usize = KEY_LEN + 2;
/// An internal entry: separator key, child page.
const INTERNAL_ENTRY: usize = KEY_LEN + 8;
const MAX_CHILDREN: usize = 1 + (PAGE as usize - PAGE_HEADER - 8) / INTERNAL_ENTRY;
/// Overlay entries (logged, not yet in the tree) before a checkpoint.
const CHECKPOINT_ENTRIES: usize = 256 * 1024;

/// What a key names.
pub mod kind {
    /// The document: extent size and arrays. Volume nil, index 0.
    pub const DOC: u8 = 0;
    /// A volume's header (its record without extents and parity), in chunks.
    pub const HEADER: u8 = 1;
    pub const EXTENT: u8 = 2;
    pub const PARITY: u8 = 3;
    /// A run of consecutive extents (#580): see [`ExtentRun`](super::ExtentRun).
    /// Read since #580 step 1; not written until no node can roll back to
    /// an engine that skips it (one would read the run's extents as zeros).
    pub const EXTENT_RUN: u8 = 4;
}

/// The value of a [`kind::EXTENT_RUN`] key (#580): `count` consecutive
/// extents from the key's index, the first at `first`. Extent `first_vext +
/// i` is at slot `slot_idx + i` on every leg (the primary and each mirror),
/// with `first`'s share count and generation. A clone maps every extent it
/// shares, one entry each, so a slab of clones held ~15 entries a slot
/// (forge's hot slab); a run is one entry for a clone of a golden laid out
/// in order.
///
/// A run's extents are never also named by an extent key or another run:
/// a writer changing one extent of a run splits it. A store where they
/// overlap is refused, never read either way.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExtentRun {
    pub count: u64,
    pub first: super::gem::ExtentLocation,
}

/// The longest run a reader takes (#580): 1 Mi extents (1 TiB of 1 MiB
/// extents). A writer splits a longer one; a bigger count is refused, so a
/// damaged value cannot make a reader expand billions of extents.
pub const MAX_RUN: u64 = 1 << 20;

impl ExtentRun {
    /// Each extent of the run that starts at `first_vext`, refused when the
    /// run is empty, longer than [`MAX_RUN`], or would pass the end of an
    /// index or a slot number.
    pub fn extents(&self, first_vext: u64) -> io::Result<impl Iterator<Item = (u64, super::gem::ExtentLocation)> + '_> {
        if self.count == 0 || self.count > MAX_RUN {
            return Err(err(format!("extent run at {first_vext}: {} extents (1 to {MAX_RUN})", self.count)));
        }
        let last = self.count - 1;
        if first_vext.checked_add(last).is_none() || self.first.legs().any(|l| l.slot_idx.checked_add(last).is_none()) {
            return Err(err(format!("extent run at {first_vext}: {} extents pass the end of an index", self.count)));
        }
        Ok((0..self.count).map(move |i| {
            let mut loc = self.first.clone();
            loc.slot_idx += i;
            for m in &mut loc.mirrors {
                m.slot_idx += i;
            }
            (first_vext + i, loc)
        }))
    }
}

pub fn extent_run_entry(vol: VolumeId, first_vext: u64, run: &ExtentRun) -> (Key, Vec<u8>) {
    (
        Key::new(*vol.0.as_bytes(), kind::EXTENT_RUN, first_vext),
        bincode::serde::encode_to_vec(run, bincode::config::standard()).unwrap_or_default(),
    )
}

/// A run's extents into a volume's map (#580), refusing one already mapped.
fn insert_run(
    vol: VolumeId,
    first_vext: u64,
    v: &[u8],
    mut insert: impl FnMut(u64, super::gem::ExtentLocation) -> bool,
) -> io::Result<()> {
    let (run, _): (ExtentRun, _) = bincode::serde::decode_from_slice(v, bincode::config::standard())
        .map_err(|e| err(format!("volume {} extent run {first_vext}: {e}", vol.0)))?;
    for (vext, loc) in run.extents(first_vext).map_err(|e| err(format!("volume {}: {e}", vol.0)))? {
        if !insert(vext, loc) {
            return Err(err(format!(
                "volume {}: extent {vext} is named twice (run at {first_vext}): the store is refused",
                vol.0
            )));
        }
    }
    Ok(())
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct Key(pub [u8; KEY_LEN]);

impl std::fmt::Debug for Key {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}/{}/{}", uuid::Uuid::from_bytes(self.vol()), self.kind(), self.idx())
    }
}

impl Key {
    pub fn new(vol: [u8; 16], kind: u8, idx: u64) -> Key {
        let mut k = [0u8; KEY_LEN];
        k[..16].copy_from_slice(&vol);
        k[16] = kind;
        k[17..].copy_from_slice(&idx.to_be_bytes());
        Key(k)
    }
    pub fn vol(&self) -> [u8; 16] {
        self.0[..16].try_into().unwrap()
    }
    pub fn kind(&self) -> u8 {
        self.0[16]
    }
    pub fn idx(&self) -> u64 {
        u64::from_be_bytes(self.0[17..].try_into().unwrap())
    }
    fn first_of(vol: [u8; 16]) -> Key {
        Key::new(vol, 0, 0)
    }
    fn last_of(vol: [u8; 16]) -> Key {
        Key::new(vol, u8::MAX, u64::MAX)
    }
}

/// One change, as the log keeps it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum Op {
    Put(Key, Vec<u8>),
    Del(Key),
    /// Every key of a volume.
    DropVolume([u8; 16]),
}

fn err(msg: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, msg.into())
}

fn dev_err(e: crate::drive::DriveError) -> io::Error {
    io::Error::other(e.to_string())
}

async fn read_full(dev: &dyn BlockDevice, offset: u64, buf: &mut [u8]) -> io::Result<()> {
    let n = dev.read(offset, buf).await.map_err(dev_err)?;
    if n != buf.len() {
        return Err(io::Error::new(io::ErrorKind::UnexpectedEof, format!(
            "short metadata read at {offset}: read {n} of {} bytes", buf.len()
        )));
    }
    Ok(())
}

async fn write_full(dev: &dyn BlockDevice, offset: u64, buf: &[u8]) -> io::Result<()> {
    crate::drive::write_exact(dev, offset, buf).await.map_err(dev_err)
}

/// Where the region's parts are.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Layout {
    log_off: u64,
    log_len: u64,
    page_off: u64,
    page_count: u64,
}

impl Layout {
    fn for_size(size: u64) -> io::Result<Layout> {
        let size = size / PAGE * PAGE;
        if size < 64 * PAGE {
            return Err(err(format!("metadata region of {size} bytes is too small for format v2 (256 KiB)")));
        }
        let log_len = (size / 8).clamp(16 * PAGE, 64 << 20) / PAGE * PAGE;
        let page_off = 2 * PAGE + log_len;
        Ok(Layout { log_off: 2 * PAGE, log_len, page_off, page_count: (size - page_off) / PAGE })
    }
}

#[derive(Debug, Clone, Copy)]
struct Superblock {
    gen: u64,
    root: u64,
    log_start: u64,
    log_seq: u64,
    layout: Layout,
    nonce: u64,
}

impl Superblock {
    fn to_bytes(self) -> Vec<u8> {
        let mut b = vec![0u8; PAGE as usize];
        b[0..8].copy_from_slice(&SB_MAGIC);
        b[8..12].copy_from_slice(&SB_VERSION.to_le_bytes());
        b[16..24].copy_from_slice(&self.gen.to_le_bytes());
        b[24..32].copy_from_slice(&self.root.to_le_bytes());
        b[32..40].copy_from_slice(&self.log_start.to_le_bytes());
        b[40..48].copy_from_slice(&self.log_seq.to_le_bytes());
        b[48..56].copy_from_slice(&self.layout.log_len.to_le_bytes());
        b[56..64].copy_from_slice(&self.layout.page_off.to_le_bytes());
        b[64..72].copy_from_slice(&self.layout.page_count.to_le_bytes());
        b[72..80].copy_from_slice(&self.nonce.to_le_bytes());
        let crc = crc32c::crc32c(&b[..80]);
        b[80..84].copy_from_slice(&crc.to_le_bytes());
        b
    }

    fn from_bytes(b: &[u8]) -> Option<Superblock> {
        if b[0..8] != SB_MAGIC || u32::from_le_bytes(b[8..12].try_into().unwrap()) != SB_VERSION {
            return None;
        }
        if crc32c::crc32c(&b[..80]) != u32::from_le_bytes(b[80..84].try_into().unwrap()) {
            return None;
        }
        let u = |o: usize| u64::from_le_bytes(b[o..o + 8].try_into().unwrap());
        Some(Superblock {
            gen: u(16),
            root: u(24),
            log_start: u(32),
            log_seq: u(40),
            layout: Layout { log_off: 2 * PAGE, log_len: u(48), page_off: u(56), page_count: u(64) },
            nonce: u(72),
        })
    }
}

/// Whether a region holds a v2 store (a superblock that checks).
pub async fn is_formatted(dev: &Arc<dyn BlockDevice>, base: u64) -> bool {
    let mut b = vec![0u8; PAGE as usize];
    for i in 0..2 {
        if read_full(dev.as_ref(), base + i * PAGE, &mut b).await.is_ok() && Superblock::from_bytes(&b).is_some() {
            return true;
        }
    }
    false
}

/// One page of the tree, decoded.
#[derive(Debug, Clone)]
enum Node {
    Leaf(Vec<(Key, Vec<u8>)>),
    /// `level` ≥ 1 (1: the children are leaves). Children with the lowest
    /// key each may hold; the first one's is `None` (anything below the
    /// second's).
    Internal { level: u8, children: Vec<(Option<Key>, u64)> },
}

impl Node {
    fn encode(&self) -> Vec<u8> {
        let mut b = vec![0u8; PAGE as usize];
        b[0..4].copy_from_slice(&PAGE_MAGIC.to_le_bytes());
        let mut o = PAGE_HEADER;
        match self {
            Node::Leaf(entries) => {
                b[4] = LEAF;
                b[6..8].copy_from_slice(&(entries.len() as u16).to_le_bytes());
                for (k, v) in entries {
                    b[o..o + KEY_LEN].copy_from_slice(&k.0);
                    b[o + KEY_LEN..o + LEAF_ENTRY].copy_from_slice(&(v.len() as u16).to_le_bytes());
                    o += LEAF_ENTRY;
                    b[o..o + v.len()].copy_from_slice(v);
                    o += v.len();
                }
            }
            Node::Internal { level, children } => {
                b[4] = INTERNAL;
                b[5] = *level;
                b[6..8].copy_from_slice(&(children.len() as u16).to_le_bytes());
                b[o..o + 8].copy_from_slice(&children[0].1.to_le_bytes());
                o += 8;
                for (k, c) in &children[1..] {
                    b[o..o + KEY_LEN].copy_from_slice(&k.expect("a separator").0);
                    b[o + KEY_LEN..o + INTERNAL_ENTRY].copy_from_slice(&c.to_le_bytes());
                    o += INTERNAL_ENTRY;
                }
            }
        }
        let crc = crc32c::crc32c(&b);
        b[8..12].copy_from_slice(&crc.to_le_bytes());
        b
    }

    fn decode(page: u64, b: &[u8]) -> io::Result<Node> {
        let bad = |why: &str| err(format!("metadata page {page}: {why}"));
        if u32::from_le_bytes(b[0..4].try_into().unwrap()) != PAGE_MAGIC {
            return Err(bad("not a page"));
        }
        let stored = u32::from_le_bytes(b[8..12].try_into().unwrap());
        let mut c = b.to_vec();
        c[8..12].fill(0);
        if crc32c::crc32c(&c) != stored {
            return Err(bad("checksum"));
        }
        let count = u16::from_le_bytes(b[6..8].try_into().unwrap()) as usize;
        let mut o = PAGE_HEADER;
        let key = |o: usize| Key(b[o..o + KEY_LEN].try_into().unwrap());
        match b[4] {
            LEAF => {
                let mut entries = Vec::with_capacity(count);
                for _ in 0..count {
                    if o + LEAF_ENTRY > b.len() {
                        return Err(bad("leaf overruns"));
                    }
                    let k = key(o);
                    let len = u16::from_le_bytes(b[o + KEY_LEN..o + LEAF_ENTRY].try_into().unwrap()) as usize;
                    o += LEAF_ENTRY;
                    if o + len > b.len() {
                        return Err(bad("leaf overruns"));
                    }
                    entries.push((k, b[o..o + len].to_vec()));
                    o += len;
                }
                Ok(Node::Leaf(entries))
            }
            INTERNAL => {
                if count == 0 || count > MAX_CHILDREN {
                    return Err(bad("internal page count"));
                }
                let mut children = Vec::with_capacity(count);
                children.push((None, u64::from_le_bytes(b[o..o + 8].try_into().unwrap())));
                o += 8;
                for _ in 1..count {
                    let k = key(o);
                    let c = u64::from_le_bytes(b[o + KEY_LEN..o + INTERNAL_ENTRY].try_into().unwrap());
                    children.push((Some(k), c));
                    o += INTERNAL_ENTRY;
                }
                Ok(Node::Internal { level: b[5], children })
            }
            _ => Err(bad("unknown page type")),
        }
    }
}

/// Changes logged and not yet in the tree.
#[derive(Default, Debug, Clone)]
struct Overlay {
    dropped: BTreeSet<[u8; 16]>,
    puts: BTreeMap<Key, Option<Vec<u8>>>,
}

impl Overlay {
    fn apply(&mut self, op: Op) {
        match op {
            Op::Put(k, v) => {
                self.puts.insert(k, Some(v));
            }
            Op::Del(k) => {
                self.puts.insert(k, None);
            }
            Op::DropVolume(v) => {
                let keys: Vec<Key> = self.puts.range(Key::first_of(v)..=Key::last_of(v)).map(|(k, _)| *k).collect();
                for k in keys {
                    self.puts.remove(&k);
                }
                self.dropped.insert(v);
            }
        }
    }
    fn is_empty(&self) -> bool {
        self.dropped.is_empty() && self.puts.is_empty()
    }
    fn touches(&self, lo: Option<Key>, hi: Option<Key>) -> bool {
        let lo_k = lo.unwrap_or(Key([0; KEY_LEN]));
        let puts = match hi {
            Some(h) => self.puts.range(lo_k..h).next().is_some(),
            None => self.puts.range(lo_k..).next().is_some(),
        };
        puts || self.dropped.iter().any(|v| {
            let (a, b) = (Key::first_of(*v), Key::last_of(*v));
            // The volume's range [a, b] meets [lo, hi).
            lo.is_none_or(|l| b >= l) && hi.is_none_or(|h| a < h)
        })
    }
    /// Whether every key in [lo, hi) is of a dropped volume and no put lands
    /// there: the subtree goes without being read.
    fn drops_whole(&self, lo: Option<Key>, hi: Option<Key>) -> bool {
        let (Some(lo), Some(hi)) = (lo, hi) else { return false };
        let v = lo.vol();
        if !self.dropped.contains(&v) {
            return false;
        }
        // [lo, hi) inside [first_of(v), first_of(v + 1)).
        let within = hi.vol() == v || next_vol(v).is_some_and(|n| hi == Key::first_of(n));
        within && self.puts.range(lo..hi).next().is_none()
    }
}

fn next_vol(v: [u8; 16]) -> Option<[u8; 16]> {
    let n = u128::from_be_bytes(v).checked_add(1)?;
    Some(n.to_be_bytes())
}

/// The changes from what a store holds to what it should, for
/// [`MetaV2::reconcile`]: fed the store's entries in key order.
struct Diff<I: Iterator<Item = (Key, Vec<u8>)>> {
    target: std::iter::Peekable<I>,
    /// The volumes `target` names.
    wanted: BTreeSet<[u8; 16]>,
    ops: Vec<Op>,
    /// Volumes the store holds that `target` names nowhere: dropped whole.
    dropped: BTreeSet<[u8; 16]>,
}

impl<I: Iterator<Item = (Key, Vec<u8>)>> Diff<I> {
    fn current(&mut self, k: Key, v: &[u8]) {
        while let Some((tk, tv)) = self.target.next_if(|(tk, _)| *tk < k) {
            self.ops.push(Op::Put(tk, tv));
        }
        match self.target.next_if(|(tk, _)| *tk == k) {
            Some((_, tv)) if tv == v => {}
            Some((tk, tv)) => self.ops.push(Op::Put(tk, tv)),
            None if !self.wanted.contains(&k.vol()) => {
                self.dropped.insert(k.vol());
            }
            None => self.ops.push(Op::Del(k)),
        }
    }

    fn finish(mut self) -> Vec<Op> {
        self.ops.extend(self.target.map(|(k, v)| Op::Put(k, v)));
        // Drops first: a drop clears the overlay's puts of its volume, and
        // no put here is of a dropped volume.
        let mut out: Vec<Op> = self.dropped.into_iter().map(Op::DropVolume).collect();
        out.extend(self.ops);
        out
    }
}

/// What a store holds, for the pressure report.
#[derive(Debug, Clone, Copy, Default)]
pub struct Usage {
    pub pages_used: u64,
    pub pages_total: u64,
    pub log_used: u64,
    pub log_len: u64,
    pub pending: usize,
}

/// A v2 metadata store over one region. See the module documentation.
/// Who named a tree page, for the refusal's evidence (#809).
#[derive(Debug, Clone, Copy)]
enum Namer {
    Superblock,
    Page { page: u64, level: u8 },
}

impl std::fmt::Display for Namer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Namer::Superblock => write!(f, "the superblock (the root)"),
            Namer::Page { page, level } => write!(f, "page {page} (level {level})"),
        }
    }
}

/// The superblock slot a generation is written to: `A` (the region's first
/// page) for an even one, `B` for an odd one.
fn slot_of(gen: u64) -> char {
    if gen % 2 == 0 {
        'A'
    } else {
        'B'
    }
}

pub struct MetaV2 {
    dev: Arc<dyn BlockDevice>,
    base: u64,
    layout: Layout,
    nonce: u64,
    sb_gen: u64,
    root: u64,
    /// Pages the durable tree uses, one bit each.
    used: Vec<u64>,
    /// Pages written for the next checkpoint (also set in `used`).
    fresh: Vec<u64>,
    /// Pages the next checkpoint stops naming: free once its superblock is.
    retired: Vec<u64>,
    /// Where the log the superblock names starts, and its first sequence.
    log_start: u64,
    /// Where the next record goes, and its sequence.
    log_tail: u64,
    next_seq: u64,
    /// Bytes of the ring from the start to the tail.
    log_used: u64,
    overlay: Overlay,
    /// Internal pages, decoded (about one in a hundred of the tree's).
    internal: HashMap<u64, Arc<Node>>,
    /// The first word of `used` that may have a free page.
    hint: usize,
    /// Pages past this are not used (a migration keeps the region's second
    /// half, where a v1 copy still is, untouched until it is done).
    limit: u64,
}

impl MetaV2 {
    /// [`format`](Self::format), touching nothing of the region past
    /// `within` bytes: what a migration from v1 writes while the v1 copy in
    /// the region's second half is still the record (#158).
    pub async fn format_within(dev: Arc<dyn BlockDevice>, base: u64, size: u64, within: u64) -> io::Result<MetaV2> {
        let mut s = Self::format(dev, base, size).await?;
        let page_off = s.layout.page_off;
        if within < page_off + PAGE {
            return Err(err(format!("metadata region of {size} bytes has no room for a v2 store in its first half")));
        }
        s.limit = ((within - page_off) / PAGE).min(s.layout.page_count);
        Ok(s)
    }

    /// Lay an empty store over the region: both superblocks, the log's first
    /// page. Whatever the region held is gone.
    pub async fn format(dev: Arc<dyn BlockDevice>, base: u64, size: u64) -> io::Result<MetaV2> {
        let layout = Layout::for_size(size)?;
        let nonce = rand::random::<u64>() | 1;
        let sb = Superblock { gen: 1, root: EMPTY, log_start: 0, log_seq: 1, layout, nonce };
        let zero = vec![0u8; PAGE as usize];
        write_full(dev.as_ref(), base + PAGE, &zero).await?;
        write_full(dev.as_ref(), base + layout.log_off, &zero).await?;
        write_full(dev.as_ref(), base, &sb.to_bytes()).await?;
        dev.flush().await.map_err(dev_err)?;
        Ok(MetaV2 {
            dev,
            base,
            layout,
            nonce,
            sb_gen: 1,
            root: EMPTY,
            used: vec![0; (layout.page_count as usize).div_ceil(64)],
            fresh: Vec::new(),
            retired: Vec::new(),
            log_start: 0,
            log_tail: 0,
            next_seq: 1,
            log_used: 0,
            overlay: Overlay::default(),
            internal: HashMap::new(),
            hint: 0,
            limit: layout.page_count,
        })
    }

    /// Open the store in the region: the newer superblock that checks, then
    /// the log after it. `None` when both superblocks are readable but
    /// neither checks (a region never formatted for v2).
    pub async fn open(dev: Arc<dyn BlockDevice>, base: u64, size: u64) -> io::Result<Option<MetaV2>> {
        let layout = Layout::for_size(size)?;
        let mut best: Option<Superblock> = None;
        let mut other: Option<Superblock> = None;
        let mut read_error = None;
        let mut b = vec![0u8; PAGE as usize];
        for i in 0..2 {
            if let Err(e) = read_full(dev.as_ref(), base + i * PAGE, &mut b).await {
                read_error.get_or_insert(e);
                continue;
            }
            if let Some(sb) = Superblock::from_bytes(&b) {
                if sb.layout != layout {
                    return Err(err(format!(
                        "metadata v2 superblock describes another region ({:?}, here {:?})",
                        sb.layout, layout
                    )));
                }
                if best.is_none_or(|x| sb.gen > x.gen) {
                    other = best.take();
                    best = Some(sb);
                } else {
                    other = Some(sb);
                }
            }
        }
        let Some(sb) = best else {
            return read_error.map_or(Ok(None), Err);
        };
        let mut s = MetaV2::at(dev.clone(), base, layout, sb);
        if s.root != EMPTY {
            if let Err(e) = s.mark_reachable().await {
                // The older superblock's tree, said beside the refusal (#809):
                // whether the records an engine wrote before still read. The
                // store is refused either way: the older tree lacks what was
                // written since, and its pages may be reused by the newer one.
                let older = match other {
                    None => "no other superblock checks".to_string(),
                    Some(o) if o.root == EMPTY => format!("superblock {} generation {} names an empty tree", slot_of(o.gen), o.gen),
                    Some(o) => match MetaV2::at(dev, base, layout, o).mark_reachable().await {
                        Ok(()) => format!("superblock {} generation {} (older): its tree reads", slot_of(o.gen), o.gen),
                        Err(e2) => format!(
                            "superblock {} generation {} (older) is refused too: {}",
                            slot_of(o.gen),
                            o.gen,
                            e2.to_string().split_once(": ").map_or(e2.to_string(), |(_, w)| w.to_string())
                        ),
                    },
                };
                return Err(err(format!("{e}; {older}")));
            }
        }
        s.replay().await?;
        Ok(Some(s))
    }

    /// A store as `sb` names it, nothing read yet.
    fn at(dev: Arc<dyn BlockDevice>, base: u64, layout: Layout, sb: Superblock) -> MetaV2 {
        MetaV2 {
            dev,
            base,
            layout,
            nonce: sb.nonce,
            sb_gen: sb.gen,
            root: sb.root,
            used: vec![0; (layout.page_count as usize).div_ceil(64)],
            fresh: Vec::new(),
            retired: Vec::new(),
            log_start: sb.log_start,
            log_tail: sb.log_start,
            next_seq: sb.log_seq,
            log_used: 0,
            overlay: Overlay::default(),
            internal: HashMap::new(),
            hint: 0,
            limit: layout.page_count,
        }
    }

    /// Every entry this tree still names, read past its faults (#775): a
    /// page named twice is read once, a page that does not decode is said
    /// and skipped, the log replayed as far as it reads. Read-only, for
    /// `slab salvage`: what it returns may be short, never is it written.
    async fn salvage_scan(&mut self, notes: &mut Vec<String>) -> Vec<(Key, Vec<u8>)> {
        let mut out: BTreeMap<Key, Vec<u8>> = BTreeMap::new();
        if self.root != EMPTY {
            let mut seen: std::collections::HashSet<u64> = std::collections::HashSet::new();
            let mut twice = 0usize;
            let mut stack = vec![self.root];
            while let Some(p) = stack.pop() {
                if p >= self.layout.page_count {
                    notes.push(format!("page {p} is past the region ({} pages): skipped", self.layout.page_count));
                    continue;
                }
                if !seen.insert(p) {
                    twice += 1;
                    if twice <= 8 {
                        notes.push(format!("page {p} is named twice: read once"));
                    }
                    continue;
                }
                match self.read_page(p).await {
                    Ok(Node::Leaf(entries)) => {
                        for (k, v) in entries {
                            out.entry(k).or_insert(v);
                        }
                    }
                    Ok(Node::Internal { children, .. }) => {
                        for (_, c) in children.iter().rev() {
                            stack.push(*c);
                        }
                    }
                    Err(e) => notes.push(format!("page {p} does not read ({e}): skipped")),
                }
            }
            if twice > 8 {
                notes.push(format!("{twice} pages named twice in all"));
            }
        }
        if let Err(e) = self.replay().await {
            notes.push(format!("the log replays only in part: {e}"));
        }
        // As `scan`: the tree's entries less the volumes the log dropped,
        // then the log's puts (a volume made again after its drop stays).
        out.retain(|k, _| !self.overlay.dropped.contains(&k.vol()));
        for (k, v) in &self.overlay.puts {
            match v {
                Some(v) => {
                    out.insert(*k, v.clone());
                }
                None => {
                    out.remove(k);
                }
            }
        }
        out.into_iter().collect()
    }

    pub fn usage(&self) -> Usage {
        Usage {
            pages_used: self.used.iter().map(|w| w.count_ones() as u64).sum(),
            pages_total: self.layout.page_count,
            log_used: self.log_used,
            log_len: self.layout.log_len,
            pending: self.overlay.puts.len() + self.overlay.dropped.len(),
        }
    }

    // ------------------------------------------------------------ pages

    fn is_used(&self, p: u64) -> bool {
        self.used[(p / 64) as usize] & (1 << (p % 64)) != 0
    }
    fn set_used(&mut self, p: u64, on: bool) {
        let (w, b) = ((p / 64) as usize, 1u64 << (p % 64));
        if on {
            self.used[w] |= b;
        } else {
            self.used[w] &= !b;
            self.hint = self.hint.min(w);
        }
    }

    fn alloc_page(&mut self) -> io::Result<u64> {
        for (w, word) in self.used.iter().enumerate().skip(self.hint) {
            if *word != u64::MAX {
                self.hint = w;
                let p = w as u64 * 64 + (!word).trailing_zeros() as u64;
                if p >= self.layout.page_count || p >= self.limit {
                    break;
                }
                self.set_used(p, true);
                self.fresh.push(p);
                return Ok(p);
            }
        }
        Err(err(format!(
            "metadata region full: {} pages of {} KiB in use; format the slab with a larger metadata region",
            self.layout.page_count,
            PAGE / 1024
        )))
    }

    async fn read_page(&self, p: u64) -> io::Result<Node> {
        if p >= self.layout.page_count {
            return Err(err(format!("metadata page {p} is past the region ({} pages)", self.layout.page_count)));
        }
        let mut b = vec![0u8; PAGE as usize];
        read_full(self.dev.as_ref(), self.base + self.layout.page_off + p * PAGE, &mut b).await?;
        Node::decode(p, &b)
    }

    async fn node(&mut self, p: u64) -> io::Result<Arc<Node>> {
        if let Some(n) = self.internal.get(&p) {
            return Ok(n.clone());
        }
        let n = Arc::new(self.read_page(p).await?);
        if matches!(*n, Node::Internal { .. }) {
            self.internal.insert(p, n.clone());
        }
        Ok(n)
    }

    async fn write_node(&mut self, node: Node) -> io::Result<u64> {
        let p = self.alloc_page()?;
        let b = node.encode();
        write_full(self.dev.as_ref(), self.base + self.layout.page_off + p * PAGE, &b).await?;
        if matches!(node, Node::Internal { .. }) {
            self.internal.insert(p, Arc::new(node));
        }
        Ok(p)
    }

    fn retire(&mut self, p: u64) {
        self.retired.push(p);
        self.internal.remove(&p);
    }

    /// Mark every page the tree names; leaves are named by their parents, so
    /// only internal pages are read.
    async fn mark_reachable(&mut self) -> io::Result<()> {
        let root_node = self.node(self.root).await?;
        if matches!(*root_node, Node::Leaf(_)) {
            self.set_used(self.root, true);
            return Ok(());
        }
        // A page named twice is said with both parents, one past the region
        // with its parent (#809), so the fault can be told from a format the
        // reader does not know. Who named it is found once, on the refusal.
        let mut stack = vec![(self.root, Namer::Superblock)];
        while let Some((p, by)) = stack.pop() {
            if p >= self.layout.page_count || self.is_used(p) {
                return Err(self.unreadable(p, by).await);
            }
            self.set_used(p, true);
            let n = self.node(p).await?;
            if let Node::Internal { level, children } = &*n {
                for (_, c) in children {
                    let by = Namer::Page { page: p, level: *level };
                    if *level == 1 {
                        if *c >= self.layout.page_count || self.is_used(*c) {
                            return Err(self.unreadable(*c, by).await);
                        }
                        self.set_used(*c, true);
                    } else {
                        stack.push((*c, by));
                    }
                }
            }
        }
        Ok(())
    }

    /// Every name `p` has in the tree (#809): each internal page that lists
    /// it, once for each time it does (a page listing it twice is there
    /// twice), the superblock when it is the root. At most 8. Only internal
    /// pages are read; one that does not read is passed over.
    async fn namers(&mut self, p: u64) -> Vec<Namer> {
        let mut out = Vec::new();
        if p == self.root {
            out.push(Namer::Superblock);
        }
        let mut seen: std::collections::HashSet<u64> = std::collections::HashSet::new();
        let mut stack = vec![self.root];
        while let Some(q) = stack.pop() {
            if q >= self.layout.page_count || !seen.insert(q) || out.len() >= 8 {
                continue;
            }
            let Ok(n) = self.node(q).await else { continue };
            if let Node::Internal { level, children } = &*n {
                for (_, c) in children {
                    if *c == p && out.len() < 8 {
                        out.push(Namer::Page { page: q, level: *level });
                    }
                }
                if *level > 1 {
                    stack.extend(children.iter().map(|(_, c)| *c));
                }
            }
        }
        out
    }

    /// The refusal of a tree whose page `p` is named twice or past the
    /// region, with the evidence (#809): who named it, where it is on the
    /// device, the region's bound and the superblock read. The words before
    /// the colon are the ones /init and the install match (#756, #775).
    async fn unreadable(&mut self, p: u64, again: Namer) -> io::Error {
        let n = self.layout.page_count;
        let first_page = self.base + self.layout.page_off;
        let at = |q: u64| {
            let b = first_page + q * PAGE;
            format!("byte {b} of the device (4 KiB block {})", b / PAGE)
        };
        let what = if p >= n {
            format!("page {p} is past the region's {n} pages (they end at {}), named by {again}", at(n))
        } else {
            let names = self.namers(p).await;
            if names.len() >= 2 {
                let list: Vec<String> = names.iter().map(|n| n.to_string()).collect();
                format!("page {p} at {} is named by {}", at(p), list.join(", "))
            } else {
                format!("page {p} at {} is named again by {again}", at(p))
            }
        };
        err(format!(
            "metadata page {p} is named twice or past the region: {what}; superblock {} generation {}, root page {}, \
             the region's pages from {} ({n} pages)",
            slot_of(self.sb_gen),
            self.sb_gen,
            self.root,
            at(0)
        ))
    }

    /// Every page of a subtree, for a drop that does not read its leaves.
    async fn subtree_pages(&mut self, p: u64, out: &mut Vec<u64>) -> io::Result<()> {
        let n = self.node(p).await?;
        out.push(p);
        if let Node::Internal { level, children } = &*n {
            for (_, c) in children {
                if *level == 1 {
                    out.push(*c);
                } else {
                    Box::pin(self.subtree_pages(*c, out)).await?;
                }
            }
        }
        Ok(())
    }

    // -------------------------------------------------------------- log

    fn rec_size(payload: usize) -> u64 {
        ((LOG_HEADER + payload) as u64).div_ceil(PAGE) * PAGE
    }

    fn record(&self, seq: u64, kind: u8, payload: &[u8]) -> Vec<u8> {
        let mut b = vec![0u8; Self::rec_size(payload.len()) as usize];
        b[0..8].copy_from_slice(&LOG_MAGIC);
        b[8..16].copy_from_slice(&self.nonce.to_le_bytes());
        b[16..24].copy_from_slice(&seq.to_le_bytes());
        b[24..28].copy_from_slice(&(payload.len() as u32).to_le_bytes());
        b[28] = kind;
        b[LOG_HEADER..LOG_HEADER + payload.len()].copy_from_slice(payload);
        let mut c = b[0..32].to_vec();
        c.extend_from_slice(payload);
        b[32..36].copy_from_slice(&crc32c::crc32c(&c).to_le_bytes());
        b
    }

    async fn replay(&mut self) -> io::Result<()> {
        let mut pos = self.log_start;
        let mut seq = self.next_seq;
        let mut used = 0u64;
        let mut replayed = 0usize;
        let mut b = vec![0u8; PAGE as usize];
        loop {
            if pos >= self.layout.log_len {
                used += self.layout.log_len - pos;
                pos = 0;
            }
            if used >= self.layout.log_len {
                break;
            }
            read_full(self.dev.as_ref(), self.base + self.layout.log_off + pos, &mut b).await?;
            if b[0..8] != LOG_MAGIC
                || u64::from_le_bytes(b[8..16].try_into().unwrap()) != self.nonce
                || u64::from_le_bytes(b[16..24].try_into().unwrap()) != seq
            {
                break;
            }
            let len = u32::from_le_bytes(b[24..28].try_into().unwrap()) as usize;
            let size = Self::rec_size(len);
            if pos + size > self.layout.log_len {
                break;
            }
            let mut rec = b.clone();
            if size > PAGE {
                rec = vec![0u8; size as usize];
                read_full(self.dev.as_ref(), self.base + self.layout.log_off + pos, &mut rec).await?;
            }
            let mut c = rec[0..32].to_vec();
            c.extend_from_slice(&rec[LOG_HEADER..LOG_HEADER + len]);
            if crc32c::crc32c(&c) != u32::from_le_bytes(rec[32..36].try_into().unwrap()) {
                break;
            }
            let kind = rec[28];
            if kind == 1 {
                // A wrap: the rest of the ring was skipped.
                used += self.layout.log_len - pos;
                pos = 0;
                seq += 1;
                continue;
            }
            let (ops, _): (Vec<Op>, _) =
                bincode::serde::decode_from_slice(&rec[LOG_HEADER..LOG_HEADER + len], bincode::config::standard())
                    .map_err(|e| err(format!("metadata log record {seq}: {e}")))?;
            for op in ops {
                self.overlay.apply(op);
            }
            replayed += 1;
            pos += size;
            used += size;
            seq += 1;
        }
        self.log_tail = pos;
        self.next_seq = seq;
        self.log_used = used;
        if replayed > 0 {
            tracing::debug!("metadata v2: {replayed} log record(s) replayed");
        }
        Ok(())
    }

    /// Make `ops` durable: one log record and one flush, or a checkpoint
    /// when the log has no room for it.
    pub async fn append(&mut self, ops: Vec<Op>) -> io::Result<()> {
        if ops.is_empty() {
            return Ok(());
        }
        for op in &ops {
            if let Op::Put(k, v) = op {
                if v.len() > MAX_VALUE {
                    return Err(err(format!("metadata value for {k:?} is {} bytes (most {MAX_VALUE})", v.len())));
                }
            }
        }
        let payload = bincode::serde::encode_to_vec(&ops, bincode::config::standard())
            .map_err(|e| err(format!("encode: {e}")))?;
        let size = Self::rec_size(payload.len());
        if size > self.layout.log_len / 4 {
            // Bigger than the log is for: straight into the tree.
            for op in ops {
                self.overlay.apply(op);
            }
            return self.checkpoint().await;
        }
        if !self.fits(size) {
            self.checkpoint().await?;
        }
        let mut writes: Vec<(u64, Vec<u8>)> = Vec::new();
        let mut tail = self.log_tail;
        let mut used = self.log_used;
        let mut seq = self.next_seq;
        if tail + size > self.layout.log_len {
            if tail + PAGE <= self.layout.log_len {
                writes.push((tail, self.record(seq, 1, &[])));
                seq += 1;
            }
            used += self.layout.log_len - tail;
            tail = 0;
        }
        writes.push((tail, self.record(seq, 0, &payload)));
        for (at, b) in &writes {
            write_full(self.dev.as_ref(), self.base + self.layout.log_off + at, b).await?;
        }
        self.dev.flush().await.map_err(dev_err)?;
        self.log_tail = tail + size;
        self.log_used = used + size;
        self.next_seq = seq + 1;
        for op in ops {
            self.overlay.apply(op);
        }
        if self.overlay.puts.len() > CHECKPOINT_ENTRIES || self.log_used > self.layout.log_len / 2 {
            self.checkpoint().await?;
        }
        Ok(())
    }

    /// Whether a record of `size` fits behind the tail, wrapping if it has
    /// to, with a page to spare so the tail never meets the start.
    fn fits(&self, size: u64) -> bool {
        let wasted = if self.log_tail + size > self.layout.log_len { self.layout.log_len - self.log_tail } else { 0 };
        self.log_used + wasted + size + PAGE <= self.layout.log_len
    }

    // ------------------------------------------------------- checkpoint

    /// Fold what the log holds into the tree: new pages, flush, the other
    /// superblock, flush; then the pages no longer named are free.
    pub async fn checkpoint(&mut self) -> io::Result<()> {
        if self.overlay.is_empty() && self.log_used == 0 {
            return Ok(());
        }
        let overlay = std::mem::take(&mut self.overlay);
        match self.write_tree(&overlay).await {
            Ok(root) => {
                let sb = Superblock {
                    gen: self.sb_gen + 1,
                    root,
                    log_start: self.log_tail,
                    log_seq: self.next_seq,
                    layout: self.layout,
                    nonce: self.nonce,
                };
                let at = self.base + (sb.gen % 2) * PAGE;
                let r = async {
                    self.dev.flush().await.map_err(dev_err)?;
                    write_full(self.dev.as_ref(), at, &sb.to_bytes()).await?;
                    self.dev.flush().await.map_err(dev_err)
                }
                .await;
                if let Err(e) = r {
                    self.undo_fresh();
                    self.overlay = overlay;
                    return Err(e);
                }
                self.sb_gen = sb.gen;
                self.root = root;
                self.log_start = self.log_tail;
                self.log_used = 0;
                self.fresh.clear();
                for p in std::mem::take(&mut self.retired) {
                    self.set_used(p, false);
                }
                Ok(())
            }
            Err(e) => {
                self.undo_fresh();
                self.overlay = overlay;
                Err(e)
            }
        }
    }

    fn undo_fresh(&mut self) {
        for p in std::mem::take(&mut self.fresh) {
            self.set_used(p, false);
            self.internal.remove(&p);
        }
        self.retired.clear();
    }

    /// Replace everything the store holds with `entries` (sorted by key), as
    /// one checkpoint. What a first persist after a restart writes.
    pub async fn replace_all(&mut self, entries: Vec<(Key, Vec<u8>)>) -> io::Result<()> {
        // Every page of the old tree goes, and so does what the log holds.
        let mut old = Vec::new();
        if self.root != EMPTY {
            let r = self.root;
            let n = self.node(r).await?;
            if matches!(*n, Node::Leaf(_)) {
                old.push(r);
            } else {
                self.subtree_pages(r, &mut old).await?;
            }
        }
        let saved = std::mem::take(&mut self.overlay);
        let built = async {
            let leaves = self.pack_leaves(entries).await?;
            self.build_up(leaves, 1).await
        }
        .await;
        let root = match built {
            Ok(r) => r,
            Err(e) => {
                self.undo_fresh();
                self.overlay = saved;
                return Err(e);
            }
        };
        for p in old {
            self.retire(p);
        }
        // An empty overlay over the new tree, and the log emptied.
        let sb = Superblock {
            gen: self.sb_gen + 1,
            root,
            log_start: self.log_tail,
            log_seq: self.next_seq,
            layout: self.layout,
            nonce: self.nonce,
        };
        let at = self.base + (sb.gen % 2) * PAGE;
        let r = async {
            self.dev.flush().await.map_err(dev_err)?;
            write_full(self.dev.as_ref(), at, &sb.to_bytes()).await?;
            self.dev.flush().await.map_err(dev_err)
        }
        .await;
        if let Err(e) = r {
            self.undo_fresh();
            self.overlay = saved;
            return Err(e);
        }
        self.sb_gen = sb.gen;
        self.root = root;
        self.log_start = self.log_tail;
        self.log_used = 0;
        self.fresh.clear();
        for p in std::mem::take(&mut self.retired) {
            self.set_used(p, false);
        }
        Ok(())
    }

    /// Make the store hold exactly `entries` (sorted by key, no key twice)
    /// by writing only what differs, as one checkpoint (#546). What a first
    /// persist after a restart, or after a failed write, does.
    ///
    /// [`replace_all`](Self::replace_all) built a second tree beside the
    /// first, so it needed room for both: a region past half full could
    /// never be written whole again, and since a failed write is followed by
    /// a whole write, one failure stopped every persist after it (forge,
    /// 2026-11-11). This reads the tree once, leaf by leaf, and copies on
    /// write only the leaves whose entries change: a restart that changed
    /// nothing writes nothing, and a delete frees its pages.
    ///
    /// The number of changes made.
    pub async fn reconcile(&mut self, entries: Vec<(Key, Vec<u8>)>) -> io::Result<usize> {
        let wanted: BTreeSet<[u8; 16]> = entries.iter().map(|(k, _)| k.vol()).collect();
        let mut diff = Diff { target: entries.into_iter().peekable(), wanted, ops: Vec::new(), dropped: BTreeSet::new() };
        // What the store holds now: the tree, less the dropped volumes, with
        // the overlay's puts over it, in key order.
        let mut ov = self.overlay.puts.iter().map(|(k, v)| (*k, v.clone())).collect::<Vec<_>>().into_iter().peekable();
        if self.root != EMPTY {
            let mut stack = vec![self.root];
            while let Some(p) = stack.pop() {
                match &*self.node(p).await? {
                    Node::Leaf(leaf) => {
                        for (k, v) in leaf {
                            if self.overlay.dropped.contains(&k.vol()) {
                                continue;
                            }
                            while let Some((ok, ov_v)) = ov.next_if(|(ok, _)| ok < k) {
                                if let Some(v) = ov_v {
                                    diff.current(ok, &v);
                                }
                            }
                            match ov.next_if(|(ok, _)| ok == k) {
                                Some((_, Some(v))) => diff.current(*k, &v),
                                Some((_, None)) => {}
                                None => diff.current(*k, v),
                            }
                        }
                    }
                    Node::Internal { children, .. } => {
                        for (_, c) in children.iter().rev() {
                            stack.push(*c);
                        }
                    }
                }
            }
        }
        for (ok, ov_v) in ov {
            if let Some(v) = ov_v {
                diff.current(ok, &v);
            }
        }
        let ops = diff.finish();
        let n = ops.len();
        if n == 0 && self.overlay.is_empty() && self.log_used == 0 {
            return Ok(0);
        }
        let saved = self.overlay.clone();
        for op in ops {
            self.overlay.apply(op);
        }
        // Folded into the tree with the log, so the store is the tree alone
        // again; on failure it is as it was (the log still names `saved`).
        if let Err(e) = self.checkpoint().await {
            self.overlay = saved;
            return Err(e);
        }
        Ok(n)
    }

    /// Leaves for `entries`, written; each with its lowest key.
    async fn pack_leaves(&mut self, entries: Vec<(Key, Vec<u8>)>) -> io::Result<Vec<(Option<Key>, u64)>> {
        let mut out = Vec::new();
        let mut cur: Vec<(Key, Vec<u8>)> = Vec::new();
        let mut bytes = PAGE_HEADER;
        for (k, v) in entries {
            let need = LEAF_ENTRY + v.len();
            if bytes + need > PAGE as usize && !cur.is_empty() {
                let first = cur[0].0;
                let p = self.write_node(Node::Leaf(std::mem::take(&mut cur))).await?;
                out.push((Some(first), p));
                bytes = PAGE_HEADER;
            }
            bytes += need;
            cur.push((k, v));
        }
        if !cur.is_empty() {
            let first = cur[0].0;
            let p = self.write_node(Node::Leaf(cur)).await?;
            out.push((Some(first), p));
        }
        Ok(out)
    }

    /// Internal nodes of `level` over `children`, written.
    async fn pack_internal(&mut self, level: u8, children: Vec<(Option<Key>, u64)>) -> io::Result<Vec<(Option<Key>, u64)>> {
        let mut out = Vec::new();
        // Even chunks, so no node is left with a single child.
        let n = children.len().div_ceil(MAX_CHILDREN).max(1);
        let per = children.len().div_ceil(n);
        let mut it = children.into_iter().peekable();
        while it.peek().is_some() {
            let mut chunk: Vec<(Option<Key>, u64)> = it.by_ref().take(per).collect();
            let first = chunk[0].0;
            chunk[0].0 = None;
            let p = self.write_node(Node::Internal { level, children: chunk }).await?;
            out.push((first, p));
        }
        Ok(out)
    }

    /// The root over `nodes` of `level - 1`.
    async fn build_up(&mut self, mut nodes: Vec<(Option<Key>, u64)>, mut level: u8) -> io::Result<u64> {
        if nodes.is_empty() {
            return Ok(EMPTY);
        }
        while nodes.len() > 1 {
            nodes = self.pack_internal(level, nodes).await?;
            level += 1;
        }
        Ok(nodes[0].1)
    }

    async fn write_tree(&mut self, ov: &Overlay) -> io::Result<u64> {
        if self.root == EMPTY {
            let entries: Vec<(Key, Vec<u8>)> =
                ov.puts.iter().filter_map(|(k, v)| v.clone().map(|v| (*k, v))).collect();
            let leaves = self.pack_leaves(entries).await?;
            return self.build_up(leaves, 1).await;
        }
        let root = self.root;
        let root_level = match &*self.node(root).await? {
            Node::Leaf(_) => 0,
            Node::Internal { level, .. } => *level,
        };
        let nodes = self.apply_node(root, None, None, ov).await?;
        let mut root = self.build_up(nodes, root_level + 1).await?;
        // A root with one child is that child.
        while root != EMPTY {
            let n = self.node(root).await?;
            match &*n {
                Node::Internal { children, .. } if children.len() == 1 => {
                    let only = children[0].1;
                    self.retire(root);
                    // The page was written by this checkpoint: give it back.
                    if let Some(i) = self.fresh.iter().position(|p| *p == root) {
                        self.fresh.swap_remove(i);
                        self.retired.pop();
                        self.set_used(root, false);
                    }
                    root = only;
                }
                _ => break,
            }
        }
        Ok(root)
    }

    /// Apply the overlay to the subtree at `page` holding keys in [lo, hi):
    /// the nodes that replace it (none when it ends up empty).
    async fn apply_node(
        &mut self,
        page: u64,
        lo: Option<Key>,
        hi: Option<Key>,
        ov: &Overlay,
    ) -> io::Result<Vec<(Option<Key>, u64)>> {
        let node = self.node(page).await?;
        match &*node {
            Node::Leaf(entries) => {
                let mut merged: BTreeMap<Key, Vec<u8>> = entries
                    .iter()
                    .filter(|(k, _)| !ov.dropped.contains(&k.vol()))
                    .map(|(k, v)| (*k, v.clone()))
                    .collect();
                let lo_k = lo.unwrap_or(Key([0; KEY_LEN]));
                let range: Vec<(Key, Option<Vec<u8>>)> = match hi {
                    Some(h) => ov.puts.range(lo_k..h).map(|(k, v)| (*k, v.clone())).collect(),
                    None => ov.puts.range(lo_k..).map(|(k, v)| (*k, v.clone())).collect(),
                };
                for (k, v) in range {
                    match v {
                        Some(v) => {
                            merged.insert(k, v);
                        }
                        None => {
                            merged.remove(&k);
                        }
                    }
                }
                self.retire(page);
                let mut out = self.pack_leaves(merged.into_iter().collect()).await?;
                if let Some(first) = out.first_mut() {
                    // Keep the bound the parent placed this subtree by.
                    first.0 = lo;
                }
                Ok(out)
            }
            Node::Internal { level, children } => {
                let level = *level;
                let children = children.clone();
                let mut out: Vec<(Option<Key>, u64)> = Vec::with_capacity(children.len() + 1);
                let mut changed = false;
                for (i, (sep, child)) in children.iter().enumerate() {
                    let c_lo = if i == 0 { lo } else { *sep };
                    let c_hi = children.get(i + 1).and_then(|(s, _)| *s).or(hi);
                    if !ov.touches(c_lo, c_hi) {
                        out.push((c_lo, *child));
                        continue;
                    }
                    changed = true;
                    if ov.drops_whole(c_lo, c_hi) {
                        let mut pages = Vec::new();
                        if level == 1 {
                            pages.push(*child);
                        } else {
                            self.subtree_pages(*child, &mut pages).await?;
                        }
                        for p in pages {
                            self.retire(p);
                        }
                        continue;
                    }
                    let mut repl = Box::pin(self.apply_node(*child, c_lo, c_hi, ov)).await?;
                    if let Some(first) = repl.first_mut() {
                        first.0 = c_lo;
                    }
                    // A level-1 child came back as leaves; a deeper one as
                    // nodes of its level, or of a level above (a split root
                    // of the subtree is just more children here).
                    out.extend(repl);
                }
                if !changed {
                    return Ok(vec![(lo, page)]);
                }
                self.retire(page);
                if out.is_empty() {
                    return Ok(Vec::new());
                }
                let mut nodes = self.pack_internal(level, out).await?;
                if let Some(first) = nodes.first_mut() {
                    first.0 = lo;
                }
                Ok(nodes)
            }
        }
    }

    // ------------------------------------------------------------ read

    /// Every entry, in key order: the tree with the log applied.
    pub async fn scan(&mut self) -> io::Result<Vec<(Key, Vec<u8>)>> {
        let mut out = Vec::new();
        if self.root != EMPTY {
            let mut stack = vec![self.root];
            // Depth first, children pushed right to left.
            while let Some(p) = stack.pop() {
                let n = self.node(p).await?;
                match &*n {
                    Node::Leaf(entries) => {
                        out.extend(entries.iter().filter(|(k, _)| !self.overlay.dropped.contains(&k.vol())).cloned())
                    }
                    Node::Internal { children, .. } => {
                        for (_, c) in children.iter().rev() {
                            stack.push(*c);
                        }
                    }
                }
            }
        }
        if self.overlay.puts.is_empty() {
            return Ok(out);
        }
        let mut merged: BTreeMap<Key, Vec<u8>> = out.into_iter().collect();
        for (k, v) in &self.overlay.puts {
            match v {
                Some(v) => {
                    merged.insert(*k, v.clone());
                }
                None => {
                    merged.remove(k);
                }
            }
        }
        Ok(merged.into_iter().collect())
    }

    /// The entries with keys in `lo..=hi`, the log applied: only the pages
    /// whose range meets it are read.
    pub async fn scan_range(&mut self, lo: Key, hi: Key) -> io::Result<Vec<(Key, Vec<u8>)>> {
        let mut out = Vec::new();
        if self.root != EMPTY {
            // (page, the lowest key it may hold, the lowest key past it)
            let mut stack: Vec<(u64, Option<Key>, Option<Key>)> = vec![(self.root, None, None)];
            while let Some((p, p_lo, p_hi)) = stack.pop() {
                let n = self.node(p).await?;
                match &*n {
                    Node::Leaf(entries) => out.extend(
                        entries
                            .iter()
                            .filter(|(k, _)| *k >= lo && *k <= hi && !self.overlay.dropped.contains(&k.vol()))
                            .cloned(),
                    ),
                    Node::Internal { children, .. } => {
                        for (i, (sep, c)) in children.iter().enumerate().rev() {
                            let c_lo = if i == 0 { p_lo } else { *sep };
                            let c_hi = children.get(i + 1).and_then(|(s, _)| *s).or(p_hi);
                            // [c_lo, c_hi) meets [lo, hi]?
                            if c_lo.is_some_and(|l| l > hi) || c_hi.is_some_and(|h| h <= lo) {
                                continue;
                            }
                            stack.push((*c, c_lo, c_hi));
                        }
                    }
                }
            }
            out.sort_by_key(|e| e.0);
        }
        let puts: Vec<(Key, Option<Vec<u8>>)> =
            self.overlay.puts.range(lo..=hi).map(|(k, v)| (*k, v.clone())).collect();
        if puts.is_empty() {
            return Ok(out);
        }
        let mut merged: BTreeMap<Key, Vec<u8>> = out.into_iter().collect();
        for (k, v) in puts {
            match v {
                Some(v) => {
                    merged.insert(k, v);
                }
                None => {
                    merged.remove(&k);
                }
            }
        }
        Ok(merged.into_iter().collect())
    }

    /// One volume's entries: its header, extents and parity groups.
    pub async fn scan_volume(&mut self, vol: [u8; 16]) -> io::Result<Vec<(Key, Vec<u8>)>> {
        self.scan_range(Key::first_of(vol), Key::last_of(vol)).await
    }

    /// Tree depth and the page counts, for tests and the pressure report.
    #[cfg(test)]
    async fn check(&mut self) -> io::Result<usize> {
        // Every key in order, every page named once.
        let all = self.scan().await?;
        for w in all.windows(2) {
            assert!(w[0].0 < w[1].0, "keys out of order: {:?} {:?}", w[0].0, w[1].0);
        }
        Ok(all.len())
    }
}

// ----------------------------------------------------- the volume document

/// The volume document a slab keeps, in either format. `None`: the slab keeps
/// none (no region), or keeps one that was never written.
pub async fn read_slab(slab: &crate::drive::slab::Slab) -> io::Result<Option<VolumeMetadata>> {
    if slab.format_version() != crate::drive::slab::SLAB_VERSION_2 {
        return match slab.read_metadata().await {
            Ok(Some(bytes)) => super::metadata::MetadataStore::decode(&bytes).map(Some),
            Ok(None) => Ok(None),
            Err(e) => Err(io::Error::other(e.to_string())),
        };
    }
    let Some((dev, off, size)) = slab.metadata_region() else { return Ok(None) };
    read_region(dev, off, size, &slab.slab_id().to_string()).await
}

/// A v2 slab's record from its metadata region alone (#688): read with no
/// slab or registry lock held, the region's device and place taken first.
pub async fn read_region(
    dev: std::sync::Arc<dyn crate::drive::BlockDevice>,
    off: u64,
    size: u64,
    slab: &str,
) -> io::Result<Option<VolumeMetadata>> {
    let Some(mut store) = MetaV2::open(dev, off, size).await? else {
        return Err(err(format!("slab {slab}: no metadata v2 superblock checks")));
    };
    let entries = store.scan().await?;
    if entries.is_empty() {
        return Ok(None);
    }
    document_of(entries).map(Some)
}

/// What one superblock of a v2 region still names (#775), read only.
pub struct Salvaged {
    /// `A` or `B`: the region's first or second superblock.
    pub which: char,
    pub generation: u64,
    /// The newer of the two that check: what an engine opens.
    pub newest: bool,
    /// Whether its tree reads as the engine reads it, and if not, why.
    pub strict: Result<(), String>,
    /// The document read past the tree's faults.
    pub doc: Result<VolumeMetadata, String>,
    /// What was skipped or read once on the way.
    pub notes: Vec<String>,
}

/// Each superblock of a slab's v2 metadata region, and what its tree still
/// names (#775: forge1's data half, `metadata page 4 is named twice`). Read
/// only: nothing on the device is written. An engine opens only the newest
/// superblock and refuses a tree with a fault; this reads both, past faults,
/// so what the records still say can be told and a volume copied off.
pub async fn salvage_slab(slab: &crate::drive::slab::Slab) -> io::Result<Vec<Salvaged>> {
    if slab.format_version() != crate::drive::slab::SLAB_VERSION_2 {
        return Err(err("not a format v2 slab: its records are two whole copies, read by `slab volumes`"));
    }
    let Some((dev, base, size)) = slab.metadata_region() else {
        return Err(err("the slab keeps no volume records"));
    };
    let layout = Layout::for_size(size)?;
    let mut sbs = Vec::new();
    let mut b = vec![0u8; PAGE as usize];
    for (i, which) in ['A', 'B'].into_iter().enumerate() {
        if read_full(dev.as_ref(), base + i as u64 * PAGE, &mut b).await.is_err() {
            continue;
        }
        if let Some(sb) = Superblock::from_bytes(&b).filter(|sb| sb.layout == layout) {
            sbs.push((which, sb));
        }
    }
    let newest = sbs.iter().map(|(_, sb)| sb.gen).max();
    let mut out = Vec::new();
    for (which, sb) in sbs {
        let mut strict = MetaV2::at(dev.clone(), base, layout, sb);
        let strict = if strict.root == EMPTY { Ok(()) } else { strict.mark_reachable().await.map_err(|e| e.to_string()) };
        let mut s = MetaV2::at(dev.clone(), base, layout, sb);
        let mut notes = Vec::new();
        let entries = s.salvage_scan(&mut notes).await;
        let doc = document_of(entries).map_err(|e| e.to_string());
        out.push(Salvaged { which, generation: sb.gen, newest: Some(sb.gen) == newest, strict, doc, notes });
    }
    Ok(out)
}

/// Take these volumes' records out of a slab's document, in either format
/// (#451): what an install drops before it adopts a data half whose record of
/// a volume is not to be believed. Returns how many it held.
pub async fn drop_volumes(slab: &crate::drive::slab::Slab, ids: &[super::extent::VolumeId]) -> io::Result<usize> {
    if ids.is_empty() {
        return Ok(0);
    }
    if slab.format_version() != crate::drive::slab::SLAB_VERSION_2 {
        let Some(bytes) = slab.read_metadata().await.map_err(|e| io::Error::other(e.to_string()))? else { return Ok(0) };
        let mut doc = super::metadata::MetadataStore::decode(&bytes)?;
        let before = doc.volumes.len();
        doc.volumes.retain(|v| !ids.contains(&v.id));
        let held = before - doc.volumes.len();
        if held > 0 {
            let out = super::metadata::MetadataStore::encode(&doc)?;
            slab.write_metadata(&out).await.map_err(|e| io::Error::other(e.to_string()))?;
        }
        return Ok(held);
    }
    let Some((dev, off, size)) = slab.metadata_region() else { return Ok(0) };
    let Some(mut store) = MetaV2::open(dev, off, size).await? else { return Ok(0) };
    let mut ops = Vec::new();
    for id in ids {
        if !store.scan_volume(*id.0.as_bytes()).await?.is_empty() {
            ops.push(Op::DropVolume(*id.0.as_bytes()));
        }
    }
    let held = ops.len();
    if held > 0 {
        store.append(ops).await?;
        store.checkpoint().await?;
    }
    Ok(held)
}

use super::metadata::{ArrayRecord, VolumeMetadata, VolumeRecord};
use super::extent::VolumeId;

/// The shape of a volume header in v2: a version, then [`Header`].
const HEADER_VERSION: u32 = 10;

/// A volume's header: its record without extents or parity, and the size of
/// its extents (#156: per volume, fixed at creation; one size per node until
/// stage D builds pools of each).
#[derive(Serialize, Deserialize)]
struct Header {
    extent_size: u64,
    record: VolumeRecord,
}

#[derive(Serialize, Deserialize)]
struct DocValue {
    extent_size: u64,
    arrays: Vec<ArrayRecord>,
}

pub fn doc_entry(extent_size: u64, arrays: &[ArrayRecord]) -> (Key, Vec<u8>) {
    let v = DocValue { extent_size, arrays: arrays.to_vec() };
    (Key::new([0; 16], kind::DOC, 0), bincode::serde::encode_to_vec(&v, bincode::config::standard()).unwrap_or_default())
}

/// A volume's header bytes: its record with no extents or parity, and its
/// extent size.
pub fn header_bytes(rec: &VolumeRecord, extent_size: u64) -> Vec<u8> {
    // The volume's own size when it says one; else the document's.
    let extent_size = if rec.extent_size != 0 { rec.extent_size } else { extent_size };
    let mut record = rec.clone();
    record.extents.clear();
    record.parity.clear();
    let origin = record.origin;
    let tier = record.tier;
    let digest = record.digest;
    let scheme = record.scheme;
    let spread = record.layout == crate::volume::thin::Layout::Spread;
    let secret = record.secret;
    let rollback = record.rollback.take();
    let grow = record.grow.take();
    // A Pod root's container (#651): never in the bincode owner.
    let container = rec.owner.as_ref().and_then(|o| o.container.clone()).filter(|c| !c.is_empty() && c.len() <= 255);
    // The default namespace is not written: a stormcos volume's header is
    // byte for byte what it was (#408).
    let namespace = record
        .namespace
        .take()
        .filter(|n| n != super::metadata::DEFAULT_NAMESPACE && n.len() <= 63);
    let mut out = HEADER_VERSION.to_le_bytes().to_vec();
    out.extend(
        bincode::serde::encode_to_vec(Header { extent_size, record }, bincode::config::standard()).unwrap_or_default(),
    );
    // Fields after the header (#349): a tag and their bytes. Every reader
    // decodes the header with `decode_from_slice`, which leaves trailing
    // bytes alone, so an engine that knows none of them reads the header as
    // it always did. Written only when there is something to say, so an
    // unmarked volume's header is byte for byte what it was.
    // Then the tier a claim asked for (#151), when not hot: a reader before
    // it reads the origin and ignores the byte after.
    // Then a sealed volume's digest (#384): `D`, the sha256, the verdict and
    // when it was given. A reader before it reads the origin and the tier and
    // ignores what follows, so it needs no new key kind and an older engine
    // opens the disk as before. The tier byte is written whenever a digest
    // follows (0 for hot, which every reader reads as hot).
    let tier = tier.filter(|t| *t != crate::placement::topology::StorageTier::Hot);
    // Then a scheme the record does not say (#159): `S`, the code, K, M;
    // then a single-copy volume's spread layout (#153): `L`, 1 (affine, the
    // default, writes nothing). After the digest, so a reader of #384 finds
    // its digest where it looks. Then a secret volume (#74): `X`, 1. Last,
    // the namespace (#408): `N`, a length byte, the name. A reader before
    // either stops at the tag it does not know, so it reads everything
    // before: an engine of #74 still knows a secret is one, and reads the
    // volume as `stormcos`'s.
    // After the namespace, a rollback copy's mark (#565): `R`, the
    // generation, when, then `from` and `of` each a length byte and bytes.
    let rollback = rollback.filter(|r| r.from.len() <= 255 && r.of.len() <= 255);
    let later = tier.is_some()
        || digest.is_some()
        || scheme.is_some()
        || spread
        || secret
        || namespace.is_some()
        || rollback.is_some()
        || grow.is_some()
        || container.is_some();
    if origin != super::metadata::Origin::Unmarked || later {
        out.extend_from_slice(HEADER_EXT_TAG);
        out.push(origin.code());
        if later {
            out.push(tier.map(|t| t as u8).unwrap_or(0));
        }
        if let Some(d) = digest {
            out.push(DIGEST_TAG);
            out.extend_from_slice(&d.sha256);
            out.push(d.verdict.code());
            out.extend_from_slice(&d.checked_at.to_le_bytes());
        }
        if let Some(sc) = scheme {
            out.push(SCHEME_TAG);
            out.extend_from_slice(&[sc.code, sc.data, sc.parity]);
        }
        if spread {
            out.extend_from_slice(&[LAYOUT_TAG, 1]);
        }
        if secret {
            out.extend_from_slice(&[SECRET_TAG, 1]);
        }
        if let Some(n) = namespace {
            out.push(NAMESPACE_TAG);
            out.push(n.len() as u8);
            out.extend_from_slice(n.as_bytes());
        }
        if let Some(r) = rollback {
            out.push(ROLLBACK_TAG);
            out.extend_from_slice(&r.generation.to_le_bytes());
            out.extend_from_slice(&r.set_aside_at.to_le_bytes());
            for t in [&r.from, &r.of] {
                out.push(t.len() as u8);
                out.extend_from_slice(t.as_bytes());
            }
        }
        // Last, a grow policy (#690): `G`, max, step.
        if let Some(g) = grow {
            out.push(GROW_TAG);
            out.extend_from_slice(&g.max.to_le_bytes());
            out.extend_from_slice(&g.step.to_le_bytes());
        }
        // After the grow policy, the owner's container (#651): `C`, a
        // length byte, the name.
        if let Some(c) = container {
            out.push(CONTAINER_TAG);
            out.push(c.len() as u8);
            out.extend_from_slice(c.as_bytes());
        }
    }
    out
}

/// The owner's container in a header's extension (#651): after the grow
/// policy; the tag, a length, the name.
const CONTAINER_TAG: u8 = b'C';

/// A volume's grow policy in a header's extension (#690): last.
const GROW_TAG: u8 = b'G';
/// The tag, max, step.
const GROW_LEN: usize = 1 + 8 + 8;

/// A rollback copy's mark in a header's extension (#565): after the namespace.
const ROLLBACK_TAG: u8 = b'R';

/// `R`, a generation, a time, two strings each a length byte and bytes.
fn read_rollback(d: &[u8]) -> Option<(super::metadata::RollbackMark, usize)> {
    if d.len() < 13 || d[0] != ROLLBACK_TAG {
        return None;
    }
    let generation = u32::from_le_bytes(d[1..5].try_into().ok()?);
    let set_aside_at = u64::from_le_bytes(d[5..13].try_into().ok()?);
    let mut at = 13;
    let mut text = || -> Option<String> {
        let n = *d.get(at)? as usize;
        let t = std::str::from_utf8(d.get(at + 1..at + 1 + n)?).ok()?.to_string();
        at += 1 + n;
        Some(t)
    };
    let from = text()?;
    let of = text()?;
    Some((super::metadata::RollbackMark { of, from, generation, set_aside_at }, at))
}

/// A secret volume in a header's extension (#74): last.
const SECRET_TAG: u8 = b'X';
/// The tag and 1.
const SECRET_LEN: usize = 2;

/// A scheme's place in a header's extension (#159): after the digest.
const SCHEME_TAG: u8 = b'S';
/// The tag, the code, K, M.
const SCHEME_LEN: usize = 4;
/// A single-copy volume's layout in a header's extension (#153).
const LAYOUT_TAG: u8 = b'L';
/// The tag and the layout (1 = spread).
const LAYOUT_LEN: usize = 2;
/// A volume's namespace in a header's extension (#408): the tag, a length,
/// the name.
const NAMESPACE_TAG: u8 = b'N';

/// The digest's place in a header's extension (#384): after the tier.
const DIGEST_TAG: u8 = b'D';
/// The tag, the sha256, the verdict, when.
const DIGEST_LEN: usize = 1 + 32 + 1 + 8;

/// The tag of the fields after a volume header (#349).
const HEADER_EXT_TAG: &[u8; 4] = b"SBX1";

/// The fields after a header, from the bytes the header left (#349).
fn header_ext(rest: &[u8], rec: &mut VolumeRecord) {
    if rest.len() >= 5 && &rest[..4] == HEADER_EXT_TAG {
        rec.origin = super::metadata::Origin::from_code(rest[4]);
        if rest.len() >= 6 {
            use crate::placement::topology::StorageTier;
            // 0 (and a byte no tier has) is hot, written as no tier (#151);
            // 4 is `fast` (#672), which a reader before it takes as hot.
            rec.tier = StorageTier::from_byte(rest[5]).filter(|t| *t != StorageTier::Hot);
        }
        // Tagged blocks after the tier, in order; a tag not known here ends
        // the walk (its length is not known).
        let mut d = &rest[rest.len().min(6)..];
        loop {
            if d.len() >= DIGEST_LEN && d[0] == DIGEST_TAG {
                rec.digest = Some(super::metadata::SealDigest {
                    sha256: d[1..33].try_into().unwrap(),
                    verdict: super::metadata::Verdict::from_code(d[33]),
                    checked_at: u64::from_le_bytes(d[34..42].try_into().unwrap()),
                });
                d = &d[DIGEST_LEN..];
            } else if d.len() >= SCHEME_LEN && d[0] == SCHEME_TAG {
                rec.scheme = Some(super::metadata::SchemeExt { code: d[1], data: d[2], parity: d[3] });
                d = &d[SCHEME_LEN..];
            } else if d.len() >= LAYOUT_LEN && d[0] == LAYOUT_TAG {
                if d[1] == 1 {
                    rec.layout = crate::volume::thin::Layout::Spread;
                }
                d = &d[LAYOUT_LEN..];
            } else if d.len() >= SECRET_LEN && d[0] == SECRET_TAG {
                rec.secret = d[1] == 1;
                d = &d[SECRET_LEN..];
            } else if d.len() >= 2 && d[0] == NAMESPACE_TAG && d.len() >= 2 + d[1] as usize {
                let n = d[1] as usize;
                if let Ok(name) = std::str::from_utf8(&d[2..2 + n]) {
                    if super::metadata::valid_namespace(name) {
                        rec.namespace = Some(name.to_string());
                    }
                }
                d = &d[2 + n..];
            } else if let Some((mark, used)) = read_rollback(d) {
                rec.rollback = Some(mark);
                d = &d[used..];
            } else if d.len() >= GROW_LEN && d[0] == GROW_TAG {
                rec.grow = Some(super::metadata::GrowPolicy {
                    max: u64::from_le_bytes(d[1..9].try_into().unwrap()),
                    step: u64::from_le_bytes(d[9..17].try_into().unwrap()),
                });
                d = &d[GROW_LEN..];
            } else if d.len() >= 2 && d[0] == CONTAINER_TAG && d.len() >= 2 + d[1] as usize {
                let n = d[1] as usize;
                if let (Ok(c), Some(o)) = (std::str::from_utf8(&d[2..2 + n]), rec.owner.as_mut()) {
                    o.container = Some(c.to_string());
                }
                d = &d[2 + n..];
            } else {
                break;
            }
        }
    }
}

/// The header's entries: chunks of at most [`MAX_VALUE`], the last one
/// shorter (empty when the bytes divide evenly), which is how a reader knows
/// where the header ends.
pub fn header_entries(vol: VolumeId, bytes: &[u8]) -> Vec<(Key, Vec<u8>)> {
    let n = bytes.len() / MAX_VALUE + 1;
    (0..n)
        .map(|i| {
            let c = &bytes[(i * MAX_VALUE).min(bytes.len())..((i + 1) * MAX_VALUE).min(bytes.len())];
            (Key::new(*vol.0.as_bytes(), kind::HEADER, i as u64), c.to_vec())
        })
        .collect()
}

/// How many entries [`header_entries`] makes of `len` bytes.
pub fn header_chunks(len: usize) -> u64 {
    (len / MAX_VALUE + 1) as u64
}

pub fn extent_entry(vol: VolumeId, vext: u64, loc: &super::gem::ExtentLocation) -> (Key, Vec<u8>) {
    (
        Key::new(*vol.0.as_bytes(), kind::EXTENT, vext),
        bincode::serde::encode_to_vec(loc, bincode::config::standard()).unwrap_or_default(),
    )
}

pub fn parity_entry(vol: VolumeId, stripe: u64, g: &super::gem::ParityGroup) -> (Key, Vec<u8>) {
    (
        Key::new(*vol.0.as_bytes(), kind::PARITY, stripe),
        bincode::serde::encode_to_vec(g, bincode::config::standard()).unwrap_or_default(),
    )
}

/// Every entry of one volume.
pub fn volume_entries(rec: &VolumeRecord, extent_size: u64) -> Vec<(Key, Vec<u8>)> {
    let mut out = header_entries(rec.id, &header_bytes(rec, extent_size));
    out.extend(rec.extents.iter().map(|(v, l)| extent_entry(rec.id, *v, l)));
    out.extend(rec.parity.iter().map(|(s, g)| parity_entry(rec.id, *s, g)));
    out
}

/// One volume's map from its entries ([`MetaV2::scan_volume`]); `None` when
/// they hold no header (the store does not hold the volume).
pub fn map_of(entries: Vec<(Key, Vec<u8>)>) -> io::Result<Option<super::gem::VolumeExtentMap>> {
    let cfg = bincode::config::standard();
    let mut map = super::gem::VolumeExtentMap::new();
    let mut header = false;
    for (k, v) in entries {
        match k.kind() {
            kind::HEADER => header = true,
            kind::EXTENT => {
                let (l, _): (super::gem::ExtentLocation, _) =
                    bincode::serde::decode_from_slice(&v, cfg).map_err(|e| err(format!("extent {}: {e}", k.idx())))?;
                map.extents.insert(k.idx(), l);
            }
            kind::PARITY => {
                let (g, _) =
                    bincode::serde::decode_from_slice(&v, cfg).map_err(|e| err(format!("stripe {}: {e}", k.idx())))?;
                map.parity.insert(k.idx(), g);
            }
            kind::EXTENT_RUN => {
                let vol = VolumeId(uuid::Uuid::from_bytes(k.vol()));
                insert_run(vol, k.idx(), &v, |vext, loc| map.extents.insert(vext, loc).is_none())?;
            }
            _ => {}
        }
    }
    Ok(header.then_some(map))
}

/// Every entry of a document, in key order.
pub fn document_entries(doc: &VolumeMetadata) -> Vec<(Key, Vec<u8>)> {
    let mut out = vec![doc_entry(doc.extent_size, &doc.arrays)];
    for v in &doc.volumes {
        out.extend(volume_entries(v, doc.extent_size));
    }
    out.sort_by_key(|e| e.0);
    out
}

/// The document the entries describe.
pub fn document_of(entries: Vec<(Key, Vec<u8>)>) -> io::Result<VolumeMetadata> {
    let cfg = bincode::config::standard();
    let mut doc = VolumeMetadata { extent_size: 0, arrays: Vec::new(), volumes: Vec::new() };
    // The volume being read: its header bytes so far, and its record once
    // the header is complete.
    let mut cur: Option<(VolumeId, Vec<u8>, Option<VolumeRecord>)> = None;
    for (k, v) in entries {
        let vol = VolumeId(uuid::Uuid::from_bytes(k.vol()));
        if k.kind() == kind::DOC {
            let (d, _): (DocValue, _) =
                bincode::serde::decode_from_slice(&v, cfg).map_err(|e| err(format!("document: {e}")))?;
            doc.extent_size = d.extent_size;
            doc.arrays = d.arrays;
            continue;
        }
        // A key kind this engine does not know is a newer engine's (#245):
        // skipped, so a node rolled back to this release still opens a disk
        // a newer one wrote. Before the volume's bookkeeping: an older
        // engine's delete can leave a newer one's key with no header beside
        // it, and that must not read as a volume.
        if !matches!(k.kind(), kind::HEADER | kind::EXTENT | kind::PARITY | kind::EXTENT_RUN) {
            continue;
        }
        if cur.as_ref().is_none_or(|(id, _, _)| *id != vol) {
            if let Some((id, _, rec)) = cur.take() {
                doc.volumes.push(rec.ok_or_else(|| err(format!("volume {}: header incomplete", id.0)))?);
            }
            cur = Some((vol, Vec::new(), None));
        }
        let (_, buf, rec) = cur.as_mut().unwrap();
        match k.kind() {
            kind::HEADER => {
                if rec.is_some() || k.idx() != buf.len() as u64 / MAX_VALUE as u64 {
                    // A chunk past the end (left by a longer header) or out
                    // of place: not part of this header.
                    continue;
                }
                buf.extend_from_slice(&v);
                if v.len() < MAX_VALUE {
                    if buf.len() < 4 {
                        return Err(err(format!("volume {}: header too short", vol.0)));
                    }
                    let ver = u32::from_le_bytes(buf[..4].try_into().unwrap());
                    if ver != HEADER_VERSION {
                        return Err(err(format!("volume {}: header version {ver}", vol.0)));
                    }
                    let (h, used): (Header, _) = bincode::serde::decode_from_slice(&buf[4..], cfg)
                        .map_err(|e| err(format!("volume {} header: {e}", vol.0)))?;
                    let mut r = h.record;
                    r.extent_size = h.extent_size;
                    header_ext(&buf[4 + used..], &mut r);
                    *rec = Some(r);
                }
            }
            kind::EXTENT_RUN => {
                let Some(rec) = rec.as_mut() else {
                    return Err(err(format!("volume {}: extents before its header", vol.0)));
                };
                insert_run(vol, k.idx(), &v, |vext, loc| rec.extents.insert(vext, loc).is_none())?;
            }
            kind::EXTENT | kind::PARITY => {
                let Some(rec) = rec.as_mut() else {
                    return Err(err(format!("volume {}: extents before its header", vol.0)));
                };
                if k.kind() == kind::EXTENT {
                    let (l, _) = bincode::serde::decode_from_slice(&v, cfg)
                        .map_err(|e| err(format!("volume {} extent {}: {e}", vol.0, k.idx())))?;
                    rec.extents.insert(k.idx(), l);
                } else {
                    let (g, _) = bincode::serde::decode_from_slice(&v, cfg)
                        .map_err(|e| err(format!("volume {} stripe {}: {e}", vol.0, k.idx())))?;
                    rec.parity.insert(k.idx(), g);
                }
            }
            _ => unreachable!("kinds this engine does not know were skipped above"),
        }
    }
    if let Some((id, _, rec)) = cur.take() {
        doc.volumes.push(rec.ok_or_else(|| err(format!("volume {}: header incomplete", id.0)))?);
    }
    Ok(doc)
}

/// Damage a store as server7's was (#756): a new root, one level up, that
/// names the old root twice, under a newer superblock that checks. Every
/// reader then refuses the store with `metadata page {root} is named twice or
/// past the region`. Returns the page named twice. Tests only.
#[cfg(test)]
pub(crate) async fn name_a_page_twice(dev: Arc<dyn BlockDevice>, base: u64, size: u64) -> io::Result<u64> {
    let mut s = MetaV2::open(dev.clone(), base, size).await?.ok_or_else(|| err("no store to damage"))?;
    if s.root == EMPTY {
        return Err(err("an empty store has no page to name twice"));
    }
    let old = s.root;
    let level = match &*s.node(old).await? {
        Node::Leaf(_) => 1,
        Node::Internal { level, .. } => level + 1,
    };
    let at = s.layout.page_count - 1;
    let node = Node::Internal { level, children: vec![(None, old), (Some(Key::new([0xFF; 16], 0, 0)), old)] };
    dev.write(base + s.layout.page_off + at * PAGE, &node.encode()).await.map_err(dev_err)?;
    let sb = Superblock {
        gen: s.sb_gen + 1,
        root: at,
        log_start: s.log_start,
        log_seq: s.next_seq,
        layout: s.layout,
        nonce: s.nonce,
    };
    dev.write(base + (sb.gen % 2) * PAGE, &sb.to_bytes()).await.map_err(dev_err)?;
    dev.flush().await.map_err(dev_err)?;
    Ok(old)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::drive::{DeviceId, DriveResult, DriveType};
    use async_trait::async_trait;
    use std::sync::atomic::{AtomicU64, Ordering};

    struct ShortTransfer {
        inner: Arc<dyn BlockDevice>,
        short_write_at: AtomicU64,
        short_read_at: AtomicU64,
    }

    #[async_trait]
    impl BlockDevice for ShortTransfer {
        fn id(&self) -> &DeviceId { self.inner.id() }
        fn capacity_bytes(&self) -> u64 { self.inner.capacity_bytes() }
        fn block_size(&self) -> u32 { self.inner.block_size() }
        fn optimal_io_size(&self) -> u32 { self.inner.optimal_io_size() }
        fn device_type(&self) -> DriveType { self.inner.device_type() }
        async fn read(&self, offset: u64, buf: &mut [u8]) -> DriveResult<usize> {
            if self.short_read_at.load(Ordering::Relaxed) == offset {
                return Ok(buf.len() - 1);
            }
            self.inner.read(offset, buf).await
        }
        async fn write(&self, offset: u64, buf: &[u8]) -> DriveResult<usize> {
            let short_at = self.short_write_at.load(Ordering::Relaxed);
            if short_at == offset || short_at == u64::MAX - 1 {
                return Ok(buf.len() - 1);
            }
            self.inner.write(offset, buf).await
        }
        async fn flush(&self) -> DriveResult<()> { self.inner.flush().await }
        async fn discard(&self, offset: u64, len: u64) -> DriveResult<()> {
            self.inner.discard(offset, len).await
        }
    }

    #[tokio::test]
    async fn short_metadata_writes_never_publish_a_store_or_log_record() {
        let size = 4 << 20;
        let inner = mem(size).await;
        let dev = Arc::new(ShortTransfer {
            inner,
            short_write_at: AtomicU64::new(0),
            short_read_at: AtomicU64::new(u64::MAX),
        });
        let failure = MetaV2::format(dev.clone(), 0, size).await.err().expect("short superblock write fails");
        assert!(failure.to_string().contains("short write"));
        dev.short_write_at.store(u64::MAX, Ordering::Relaxed);
        let mut store = MetaV2::format(dev.clone(), 0, size).await.unwrap();
        dev.short_read_at.store(0, Ordering::Relaxed);
        let block_dev: Arc<dyn BlockDevice> = dev.clone();
        assert!(!is_formatted(&block_dev, 0).await);
        let failure = MetaV2::open(dev.clone(), 0, size).await.err().expect("short superblock read fails");
        assert!(failure.to_string().contains("short metadata read"));
        dev.short_read_at.store(u64::MAX, Ordering::Relaxed);
        dev.short_write_at.store(store.layout.log_off, Ordering::Relaxed);
        assert!(store.append(vec![Op::Put(k(1, 1), vec![1])]).await.unwrap_err().to_string().contains("short write"));
        assert!(store.overlay.is_empty(), "failed log append cannot become visible");
        dev.short_write_at.store(u64::MAX, Ordering::Relaxed);
        store.append(vec![Op::Put(k(1, 1), vec![1])]).await.unwrap();
        dev.short_read_at.store(store.layout.log_off, Ordering::Relaxed);
        let failure = MetaV2::open(dev.clone(), 0, size).await.err().expect("short log read fails recovery");
        assert!(failure.to_string().contains("short metadata read"));
        dev.short_read_at.store(u64::MAX, Ordering::Relaxed);
        // Checkpoint allocates a tree page before publishing its next
        // superblock; the page number depends on prior log replay. Fail its
        // first write regardless of that allocation.
        dev.short_write_at.store(u64::MAX - 1, Ordering::Relaxed);
        assert!(store.checkpoint().await.unwrap_err().to_string().contains("short write"));
        assert!(!store.overlay.is_empty(), "failed checkpoint keeps its pending record");
    }

    /// #245, step 1: a key kind a newer engine writes (a sealed volume's
    /// digest) is skipped, beside a volume's own keys and on its own (left by
    /// an older engine's delete), so a rolled-back node still opens the disk.
    #[test]
    fn a_key_kind_this_engine_does_not_know_is_skipped() {
        use crate::volume::metadata::Origin;
        let id = VolumeId(uuid::Uuid::new_v4());
        let rec = VolumeRecord {
            id,
            name: "golden".into(),
            virtual_size: 1 << 20,
            array_id: None,
            extents: Default::default(),
            retention: Default::default(),
            redundancy: Default::default(),
            parity: Default::default(),
            failed_slabs: Vec::new(),
            parent: None,
            sealed: true,
            template: false,
            access: Default::default(),
            fs: None,
            owner: None,
            lba: 4096,
            extent_size: 0,
            origin: Origin::Node,
            tier: None,
            digest: None,
            scheme: None,
            layout: Default::default(),
            secret: false,
            namespace: None,
            rollback: None,
            grow: None,
        };
        let doc = VolumeMetadata { extent_size: 1 << 20, arrays: Vec::new(), volumes: vec![rec] };
        let mut entries = document_entries(&doc);
        entries.push((Key::new(*id.0.as_bytes(), 9, 0), vec![1, 2, 3]));
        let orphan = uuid::Uuid::new_v4();
        entries.push((Key::new(*orphan.as_bytes(), 9, 0), vec![4]));
        entries.sort_by_key(|e| e.0);
        let back = document_of(entries).expect("unknown kinds are skipped");
        assert_eq!(back.volumes.len(), 1, "the orphan key is no volume");
        assert_eq!(back.volumes[0].id, id);
        assert!(back.volumes[0].sealed);
    }

    /// #384: a sealed volume's digest rides after the tier; it reads back,
    /// and the readers before it (the header alone, then origin and tier)
    /// read the record as they always did.
    #[test]
    fn a_digest_rides_after_the_tier_and_older_readers_skip_it() {
        use crate::volume::metadata::{Origin, SealDigest, Verdict};
        let id = VolumeId(uuid::Uuid::new_v4());
        let digest = SealDigest { sha256: [0xAB; 32], verdict: Verdict::Mismatch, checked_at: 1_792_000_000 };
        for (origin, tier) in [
            (Origin::Unmarked, None),
            (Origin::Release, None),
            (Origin::Node, Some(crate::placement::topology::StorageTier::Warm)),
        ] {
            let rec = VolumeRecord {
                id,
                name: "pvc-ext4j-64m.golden".into(),
                virtual_size: 64 << 20,
                array_id: None,
                extents: Default::default(),
                retention: Default::default(),
                redundancy: Default::default(),
                parity: Default::default(),
                failed_slabs: Vec::new(),
                parent: None,
                sealed: true,
                template: false,
                access: Default::default(),
                fs: None,
                owner: None,
                lba: 4096,
                extent_size: 0,
                origin,
                tier,
                digest: Some(digest),
                scheme: None,
                layout: Default::default(),
                secret: false,
                namespace: None,
                rollback: None,
                grow: None,
            };
            let bytes = header_bytes(&rec, 1 << 20);
            let back = document_of(header_entries(id, &bytes)).unwrap();
            let v = &back.volumes[0];
            assert_eq!((v.origin, v.tier, v.digest), (origin, tier, Some(digest)), "{origin:?} {tier:?}");

            // Every v2 reader before #349: the header alone.
            let (h, used): (Header, _) =
                bincode::serde::decode_from_slice(&bytes[4..], bincode::config::standard()).unwrap();
            assert_eq!((h.record.name.as_str(), h.record.sealed), ("pvc-ext4j-64m.golden", true));
            // The readers of #349 and #151: the origin, then the tier byte,
            // the rest ignored.
            let rest = &bytes[4 + used..];
            assert_eq!(&rest[..4], HEADER_EXT_TAG);
            assert_eq!(Origin::from_code(rest[4]), origin);
            let old_tier = match rest[5] {
                1 => Some(crate::placement::topology::StorageTier::Warm),
                2 => Some(crate::placement::topology::StorageTier::Cool),
                3 => Some(crate::placement::topology::StorageTier::Cold),
                _ => None,
            };
            assert_eq!(old_tier, tier, "the tier byte reads as it did, hot as hot");
        }
    }

    /// #159: a scheme rides after the digest; it reads back with the digest
    /// before it, and a reader of #384 (the digest only) still finds its
    /// digest where it looks.
    #[test]
    fn a_scheme_rides_after_the_digest() {
        use crate::volume::metadata::{Origin, SchemeExt, SealDigest, Verdict};
        let id = VolumeId(uuid::Uuid::new_v4());
        let sc = SchemeExt { code: SchemeExt::ERASURE, data: 8, parity: 3 };
        let digest = SealDigest { sha256: [7; 32], verdict: Verdict::Intact, checked_at: 9 };
        for d in [None, Some(digest)] {
            let rec = VolumeRecord {
                id,
                name: "ec".into(),
                virtual_size: 1 << 20,
                array_id: None,
                extents: Default::default(),
                retention: Default::default(),
                redundancy: Default::default(),
                parity: Default::default(),
                failed_slabs: Vec::new(),
                parent: None,
                sealed: false,
                template: false,
                access: Default::default(),
                fs: None,
                owner: None,
                lba: 4096,
                extent_size: 0,
                origin: Origin::Unmarked,
                tier: None,
                digest: d,
                scheme: Some(sc),
                layout: Default::default(),
                secret: false,
                namespace: None,
                rollback: None,
                grow: None,
            };
            let bytes = header_bytes(&rec, 1 << 20);
            let back = &document_of(header_entries(id, &bytes)).unwrap().volumes[0];
            assert_eq!((back.scheme, back.digest), (Some(sc), d));
            // #384's reader: the digest right after the tier, or none.
            let (_, used): (Header, _) = bincode::serde::decode_from_slice(&bytes[4..], bincode::config::standard()).unwrap();
            let after_tier = &bytes[4 + used + 6..];
            assert_eq!(after_tier[0] == DIGEST_TAG, d.is_some(), "the digest first, where #384 reads it");
        }
        assert_eq!(sc.spelling(), "ec:8+3");
        assert!(sc.known(), "step 2 reads ec:8+3 (#159)");
        assert!(!SchemeExt { code: SchemeExt::ERASURE, data: 8, parity: 2 }.known(), "two legs is RAID-6, never a scheme");
        assert!(!SchemeExt { code: 9, data: 8, parity: 3 }.known(), "an unknown code stays refused");
    }

    /// #153: a spread layout rides after the digest (affine writes nothing),
    /// and #384's reader still finds its digest first.
    #[test]
    fn a_spread_layout_rides_after_the_digest() {
        use crate::volume::metadata::{Origin, SealDigest, Verdict};
        use crate::volume::thin::Layout;
        let id = VolumeId(uuid::Uuid::new_v4());
        let digest = SealDigest { sha256: [3; 32], verdict: Verdict::Unchecked, checked_at: 0 };
        for (layout, d) in [(Layout::Spread, None), (Layout::Spread, Some(digest)), (Layout::Affine, None)] {
            let rec = VolumeRecord {
                id,
                name: "scratch".into(),
                virtual_size: 1 << 20,
                array_id: None,
                extents: Default::default(),
                retention: Default::default(),
                redundancy: Default::default(),
                parity: Default::default(),
                failed_slabs: Vec::new(),
                parent: None,
                sealed: false,
                template: false,
                access: Default::default(),
                fs: None,
                owner: None,
                lba: 4096,
                extent_size: 0,
                origin: Origin::Unmarked,
                tier: None,
                digest: d,
                scheme: None,
                layout,
                secret: false,
                namespace: None,
                rollback: None,
                grow: None,
            };
            let bytes = header_bytes(&rec, 1 << 20);
            let back = &document_of(header_entries(id, &bytes)).unwrap().volumes[0];
            assert_eq!((back.layout, back.digest), (layout, d));
            let (_, used): (Header, _) = bincode::serde::decode_from_slice(&bytes[4..], bincode::config::standard()).unwrap();
            if layout == Layout::Affine {
                assert_eq!(used + 4, bytes.len(), "affine and unmarked: the header as it always was");
            } else {
                assert_eq!(bytes[4 + used + 6] == DIGEST_TAG, d.is_some(), "the digest first");
            }
        }
    }

    /// #74: a secret rides after what comes before it, the namespace (#408) after it; a reader
    /// that stops at a tag it does not know (every engine before) still
    /// reads everything before it, and the volume as an ordinary one.
    #[test]
    fn a_secret_rides_after_the_rest_and_an_older_reader_reads_the_rest() {
        use crate::volume::metadata::{Origin, SealDigest, Verdict};
        use crate::volume::thin::Layout;
        let id = VolumeId(uuid::Uuid::new_v4());
        let digest = SealDigest { sha256: [7; 32], verdict: Verdict::Intact, checked_at: 9 };
        for (origin, d, layout) in [
            (Origin::Unmarked, None, Layout::Affine),
            (Origin::Node, Some(digest), Layout::Spread),
        ] {
            let rec = VolumeRecord {
                id,
                name: "stormcert-data".into(),
                virtual_size: 1 << 20,
                array_id: None,
                extents: Default::default(),
                retention: Default::default(),
                redundancy: Default::default(),
                parity: Default::default(),
                failed_slabs: Vec::new(),
                parent: None,
                sealed: false,
                template: false,
                access: Default::default(),
                fs: None,
                owner: None,
                lba: 4096,
                extent_size: 0,
                origin,
                tier: None,
                digest: d,
                scheme: None,
                layout,
                secret: true,
                namespace: None,
                rollback: None,
                grow: None,
            };
            let bytes = header_bytes(&rec, 1 << 20);
            let back = &document_of(header_entries(id, &bytes)).unwrap().volumes[0];
            assert!(back.secret, "read back");
            assert_eq!((back.origin, back.digest, back.layout), (origin, d, layout));
            assert_eq!(&bytes[bytes.len() - 2..], &[SECRET_TAG, 1], "last of what is set");
            // With a namespace (#408): the secret, then the namespace.
            let mut both = rec.clone();
            both.namespace = Some("nana".into());
            let bb = header_bytes(&both, 1 << 20);
            assert!(bb.ends_with(&[SECRET_TAG, 1, NAMESPACE_TAG, 4, b'n', b'a', b'n', b'a']));
            let back = &document_of(header_entries(id, &bb)).unwrap().volumes[0];
            assert!(back.secret && back.namespace.as_deref() == Some("nana"));
            // An engine before #74: the same bytes without what it does not
            // know is what it reads.
            let mut older = rec.clone();
            older.secret = false;
            let before = header_bytes(&older, 1 << 20);
            let ob = &document_of(header_entries(id, &before)).unwrap().volumes[0];
            assert_eq!((ob.origin, ob.digest, ob.layout, ob.secret), (origin, d, layout, false));
        }
    }

    /// #408: a volume's namespace rides last, after the digest, the scheme,
    /// the layout and a secret; the default (`stormcos`) writes nothing, and an
    /// engine that does not know the tag stops there, having read the rest.
    #[test]
    fn a_namespace_rides_last_and_the_default_writes_nothing() {
        use crate::volume::metadata::{Origin, SchemeExt, SealDigest, Verdict};
        use crate::volume::thin::Layout;
        let id = VolumeId(uuid::Uuid::new_v4());
        let digest = SealDigest { sha256: [5; 32], verdict: Verdict::Intact, checked_at: 7 };
        let sc = SchemeExt { code: SchemeExt::ERASURE, data: 8, parity: 3 };
        let make = |ns: Option<&str>, d, scheme, layout| VolumeRecord {
            id,
            name: "golden-x".into(),
            virtual_size: 1 << 20,
            array_id: None,
            extents: Default::default(),
            retention: Default::default(),
            redundancy: Default::default(),
            parity: Default::default(),
            failed_slabs: Vec::new(),
            parent: None,
            sealed: false,
            template: false,
            access: Default::default(),
            fs: None,
            owner: None,
            lba: 4096,
            extent_size: 0,
            origin: Origin::Unmarked,
            tier: None,
            digest: d,
            scheme,
            layout,
            secret: false,
            namespace: ns.map(String::from),
            rollback: None,
            grow: None,
        };
        for (d, scheme, layout) in [(None, None, Layout::Affine), (Some(digest), Some(sc), Layout::Spread)] {
            let rec = make(Some("nana"), d, scheme, layout);
            let bytes = header_bytes(&rec, 1 << 20);
            let back = &document_of(header_entries(id, &bytes)).unwrap().volumes[0];
            assert_eq!(back.namespace.as_deref(), Some("nana"));
            assert_eq!((back.digest, back.scheme, back.layout), (d, scheme, layout));
            assert!(bytes.ends_with(b"N\x04nana"), "the namespace last");
            // A reader that stops at an unknown tag keeps what came before it.
            let mut cut = bytes.clone();
            let at = cut.len() - 6;
            cut[at] = b'?';
            let back = &document_of(header_entries(id, &cut)).unwrap().volumes[0];
            assert_eq!((back.namespace.as_deref(), back.digest, back.scheme), (None, d, scheme));
        }
        let plain = make(None, None, None, Layout::Affine);
        assert_eq!(header_bytes(&make(Some("stormcos"), None, None, Layout::Affine), 1 << 20), header_bytes(&plain, 1 << 20));
        // Not a DNS label: not taken.
        let mut bad = header_bytes(&plain, 1 << 20);
        bad.extend_from_slice(HEADER_EXT_TAG);
        bad.extend_from_slice(&[Origin::Unmarked.code(), 0, NAMESPACE_TAG, 3, b'N', b'_', b'x']);
        assert_eq!(document_of(header_entries(id, &bad)).unwrap().volumes[0].namespace, None);
    }

    /// #651: a Pod root's container rides in the header's extension, after
    /// the grow policy; the bincode owner is what it always was.
    #[test]
    fn a_pod_roots_container_rides_after_the_grow_and_bincode_is_unchanged() {
        use crate::volume::metadata::{Origin, Owner};
        let id = VolumeId(uuid::Uuid::new_v4());
        let owner = |container: Option<&str>| Owner {
            kind: "Pod".into(),
            namespace: "kube-system".into(),
            name: "fastetcd-0".into(),
            uid: Some("u-1".into()),
            container: container.map(str::to_string),
        };
        let rec = VolumeRecord {
            id,
            name: "ctr-ct-1".into(),
            virtual_size: 1 << 20,
            array_id: None,
            extents: Default::default(),
            retention: Default::default(),
            redundancy: Default::default(),
            parity: Default::default(),
            failed_slabs: Vec::new(),
            parent: None,
            sealed: false,
            template: false,
            access: Default::default(),
            fs: None,
            owner: Some(owner(Some("etcd"))),
            lba: 4096,
            extent_size: 0,
            origin: Origin::Unmarked,
            tier: None,
            digest: None,
            scheme: None,
            layout: Default::default(),
            secret: false,
            namespace: None,
            rollback: None,
            grow: None,
        };
        let bytes = header_bytes(&rec, 1 << 20);
        assert!(bytes.ends_with(b"C\x04etcd"), "the container last");
        let back = &document_of(header_entries(id, &bytes)).unwrap().volumes[0];
        assert_eq!(back.owner, Some(owner(Some("etcd"))));
        // The bincode record is the owner as it always was: an engine before
        // #651 reads the same pod, and stops at the tag it does not know.
        let plain = VolumeRecord { owner: Some(owner(None)), ..rec.clone() };
        let plain_bytes = header_bytes(&plain, 1 << 20);
        assert!(bytes.starts_with(&plain_bytes), "the same bincode header, the extension after it");
        let mut older = bytes.clone();
        let at = bytes.len() - 6;
        older[at] = b'?';
        let back = &document_of(header_entries(id, &older)).unwrap().volumes[0];
        assert_eq!(back.owner, Some(owner(None)));
        // JSON (the API, the Volume object) carries it; absent when not set.
        assert!(serde_json::to_string(&owner(Some("etcd"))).unwrap().contains("\"container\":\"etcd\""));
        assert!(!serde_json::to_string(&owner(None)).unwrap().contains("container"));
    }

    /// #565: a rollback copy's mark rides last, after the namespace; a
    /// reader of #408 stops at its tag and reads the rest as before.
    #[test]
    fn a_rollback_copys_mark_rides_last_and_older_readers_keep_the_rest() {
        use crate::volume::metadata::{Origin, RollbackMark};
        let id = VolumeId(uuid::Uuid::new_v4());
        let mark = RollbackMark { of: "cadvisor-data.golden".into(), from: "12.70".into(), generation: 3, set_aside_at: 1_794_000_000 };
        let rec = VolumeRecord {
            id,
            name: "cadvisor-data.golden@12.70".into(),
            virtual_size: 1 << 20,
            array_id: None,
            extents: Default::default(),
            retention: Default::default(),
            redundancy: Default::default(),
            parity: Default::default(),
            failed_slabs: Vec::new(),
            parent: None,
            sealed: true,
            template: false,
            access: Default::default(),
            fs: None,
            owner: None,
            lba: 4096,
            extent_size: 0,
            origin: Origin::Release,
            tier: None,
            digest: None,
            scheme: None,
            layout: Default::default(),
            secret: false,
            namespace: Some("nana".into()),
            rollback: Some(mark.clone()),
            grow: None,
        };
        let bytes = header_bytes(&rec, 1 << 20);
        let back = &document_of(header_entries(id, &bytes)).unwrap().volumes[0];
        assert_eq!(back.rollback.as_ref(), Some(&mark));
        assert_eq!((back.origin, back.namespace.as_deref()), (Origin::Release, Some("nana")));
        // A reader before #565: the tag unknown, everything before it read.
        let at = bytes.len() - (13 + 1 + mark.from.len() + 1 + mark.of.len());
        assert_eq!(bytes[at], b'R', "the mark last");
        let mut older = bytes.clone();
        older[at] = b'?';
        let back = &document_of(header_entries(id, &older)).unwrap().volumes[0];
        assert_eq!((back.rollback.as_ref(), back.namespace.as_deref(), back.origin), (None, Some("nana"), Origin::Release));
        // Unmarked: the header is what it was.
        let plain = VolumeRecord { rollback: None, ..rec.clone() };
        assert!(header_bytes(&plain, 1 << 20).ends_with(b"N\x04nana"));
        // A mark alone, nothing else to say, still rides (and is read back).
        let alone = VolumeRecord { rollback: Some(mark.clone()), namespace: None, origin: Origin::Unmarked, ..rec };
        let back = &document_of(header_entries(id, &header_bytes(&alone, 1 << 20))).unwrap().volumes[0];
        assert_eq!(back.rollback.as_ref(), Some(&mark));
    }

    /// #690: a grow policy rides last, after the rollback mark; a reader
    /// before it stops at its tag and reads the rest; a volume with none
    /// writes the header it did.
    #[test]
    fn a_grow_policy_rides_last_and_older_readers_keep_the_rest() {
        use crate::volume::metadata::{GrowPolicy, Origin};
        let id = VolumeId(uuid::Uuid::new_v4());
        let g = GrowPolicy { max: 64 << 30, step: 1 << 30 };
        let rec = VolumeRecord {
            id,
            name: "registry-data".into(),
            virtual_size: 4 << 30,
            array_id: None,
            extents: Default::default(),
            retention: Default::default(),
            redundancy: Default::default(),
            parity: Default::default(),
            failed_slabs: Vec::new(),
            parent: None,
            sealed: false,
            template: false,
            access: Default::default(),
            fs: None,
            owner: None,
            lba: 4096,
            extent_size: 0,
            origin: Origin::Node,
            tier: None,
            digest: None,
            scheme: None,
            layout: Default::default(),
            secret: false,
            namespace: Some("nana".into()),
            rollback: None,
            grow: Some(g),
        };
        let bytes = header_bytes(&rec, 1 << 20);
        let back = &document_of(header_entries(id, &bytes)).unwrap().volumes[0];
        assert_eq!(back.grow, Some(g));
        assert_eq!((back.origin, back.namespace.as_deref()), (Origin::Node, Some("nana")));
        let at = bytes.len() - GROW_LEN;
        assert_eq!(bytes[at], b'G', "the policy last");
        let mut older = bytes.clone();
        older[at] = b'?';
        let back = &document_of(header_entries(id, &older)).unwrap().volumes[0];
        assert_eq!((back.grow, back.namespace.as_deref(), back.origin), (None, Some("nana"), Origin::Node));
        // No policy: the header is what it was before #690.
        let plain = VolumeRecord { grow: None, ..rec.clone() };
        assert!(header_bytes(&plain, 1 << 20).ends_with(b"N\x04nana"));
        // A policy alone still rides.
        let alone = VolumeRecord { namespace: None, origin: Origin::Unmarked, ..rec };
        let back = &document_of(header_entries(id, &header_bytes(&alone, 1 << 20))).unwrap().volumes[0];
        assert_eq!(back.grow, Some(g));
    }

    /// #349: a volume's origin rides after its header; a reader that knows
    /// only the header (every v2 engine before) decodes it as before.
    #[test]
    fn a_volumes_origin_rides_after_the_header_and_older_readers_skip_it() {
        use crate::volume::metadata::Origin;
        let id = VolumeId(uuid::Uuid::new_v4());
        let mut rec = VolumeRecord {
            id,
            name: "img-0123456789ab-root".into(),
            virtual_size: 1 << 20,
            array_id: None,
            extents: Default::default(),
            retention: Default::default(),
            redundancy: Default::default(),
            parity: Default::default(),
            failed_slabs: Vec::new(),
            parent: None,
            sealed: true,
            template: false,
            access: Default::default(),
            fs: None,
            owner: None,
            lba: 4096,
            extent_size: 0,
            origin: Origin::Node,
            tier: None,
            digest: None,
            scheme: None,
            layout: Default::default(),
            secret: false,
            namespace: None,
            rollback: None,
            grow: None,
        };
        let bytes = header_bytes(&rec, 1 << 20);
        let doc = document_of(header_entries(id, &bytes)).unwrap();
        assert_eq!(doc.volumes[0].origin, Origin::Node);
        // The older reader: the header alone, the trailing bytes ignored.
        let (h, used): (Header, _) =
            bincode::serde::decode_from_slice(&bytes[4..], bincode::config::standard()).unwrap();
        assert_eq!(h.record.name, rec.name);
        assert!(used + 4 < bytes.len(), "the origin follows the header");
        // #151: a tier rides after the origin; the origin still reads, and
        // a reader before the tier stops at the origin's byte.
        rec.tier = Some(crate::placement::topology::StorageTier::Cold);
        let with_tier = header_bytes(&rec, 1 << 20);
        let doc = document_of(header_entries(id, &with_tier)).unwrap();
        assert_eq!(doc.volumes[0].origin, Origin::Node);
        assert_eq!(doc.volumes[0].tier, Some(crate::placement::topology::StorageTier::Cold));
        assert_eq!(with_tier.len(), bytes.len() + 1, "one byte after the origin");
        rec.tier = None;
        // Unmarked: byte for byte the header it always was.
        rec.origin = Origin::Unmarked;
        let plain = header_bytes(&rec, 1 << 20);
        let (_, used): (Header, _) =
            bincode::serde::decode_from_slice(&plain[4..], bincode::config::standard()).unwrap();
        assert_eq!(used + 4, plain.len(), "nothing after an unmarked header");
        assert_eq!(document_of(header_entries(id, &plain)).unwrap().volumes[0].origin, Origin::Unmarked);
    }
    use crate::drive::slab::SlabId;
    use crate::volume::gem::{ExtentLocation, Leg};

    async fn mem(size: u64) -> Arc<dyn BlockDevice> {
        let name = format!("metav2-{}", uuid::Uuid::new_v4());
        crate::drive::open_path(&format!("emulated://{name}?size={size}"), false).await.unwrap()
    }

    fn k(v: u8, i: u64) -> Key {
        Key::new([v; 16], kind::EXTENT, i)
    }

    #[tokio::test]
    async fn a_store_keeps_what_was_logged_and_checkpointed_across_reopens() {
        let size = 4 << 20;
        let dev = mem(size).await;
        let mut s = MetaV2::format(dev.clone(), 0, size).await.unwrap();
        let mut want: BTreeMap<Key, Vec<u8>> = BTreeMap::new();
        for round in 0..40u64 {
            let mut ops = Vec::new();
            for i in 0..200u64 {
                let key = k((i % 5) as u8 + 1, (round * 37 + i * 11) % 3000);
                if (i + round) % 7 == 0 {
                    ops.push(Op::Del(key));
                    want.remove(&key);
                } else {
                    let v = vec![(round as u8) ^ (i as u8); 20 + (i as usize % 60)];
                    ops.push(Op::Put(key, v.clone()));
                    want.insert(key, v);
                }
            }
            if round % 9 == 8 {
                ops.push(Op::DropVolume([3; 16]));
                want.retain(|key, _| key.vol() != [3; 16]);
            }
            s.append(ops).await.unwrap();
            if round % 13 == 12 {
                s.checkpoint().await.unwrap();
            }
            if round % 6 == 5 {
                s = MetaV2::open(dev.clone(), 0, size).await.unwrap().unwrap();
            }
            let got: BTreeMap<Key, Vec<u8>> = s.scan().await.unwrap().into_iter().collect();
            assert_eq!(got, want, "round {round}");
        }
        s.checkpoint().await.unwrap();
        let mut s = MetaV2::open(dev, 0, size).await.unwrap().unwrap();
        assert_eq!(s.check().await.unwrap(), want.len());
        assert!(s.usage().pages_used > 1);
    }

    /// #809 (forge1): a refused tree is said with its evidence: the page,
    /// both of its names, where it is on the device, the superblock read, and
    /// whether the older superblock's tree still reads. The words /init and
    /// the install match come first, unchanged.
    #[tokio::test]
    async fn a_refused_tree_says_who_named_the_page_and_where_it_is() {
        let size = 4 << 20;
        let dev = mem(size).await;
        let mut s = MetaV2::format(dev.clone(), 0, size).await.unwrap();
        for r in 0..4u64 {
            s.append((0..300u64).map(|i| Op::Put(k(1, r * 300 + i), vec![r as u8; 40])).collect()).await.unwrap();
            s.checkpoint().await.unwrap();
        }
        let good_gen = s.sb_gen;
        let page_off = s.layout.page_off;
        let n = s.layout.page_count;
        drop(s);
        let twice = name_a_page_twice(dev.clone(), 0, size).await.unwrap();
        let e = MetaV2::open(dev.clone(), 0, size).await.err().expect("refused").to_string();
        assert!(e.starts_with(&format!("metadata page {twice} is named twice or past the region: ")), "{e}");
        let at = page_off + twice * PAGE;
        assert!(e.contains(&format!("page {twice} at byte {at} of the device (4 KiB block {})", at / PAGE)), "{e}");
        // The damage's new root, the region's last page, names it twice.
        let by = format!("page {} (level ", n - 1);
        assert_eq!(e.matches(&by).count(), 2, "both names: {e}");
        let bad_gen = good_gen + 1;
        assert!(e.contains(&format!("superblock {} generation {bad_gen}, root page {}", slot_of(bad_gen), n - 1)), "{e}");
        assert!(e.contains(&format!("({n} pages)")), "the region's bound: {e}");
        assert!(
            e.contains(&format!("; superblock {} generation {good_gen} (older): its tree reads", slot_of(good_gen))),
            "the older superblock's verdict: {e}"
        );

        // A page past the region: its parent and the bound.
        let mut s = MetaV2::format(dev.clone(), 0, size).await.unwrap();
        s.append(vec![Op::Put(k(2, 1), vec![1; 10])]).await.unwrap();
        s.checkpoint().await.unwrap();
        let (gen, nonce, log_start, log_seq) = (s.sb_gen, s.nonce, s.log_start, s.next_seq);
        let past = n + 5;
        let root = n - 1;
        let node = Node::Internal { level: 1, children: vec![(None, past)] };
        dev.write(page_off + root * PAGE, &node.encode()).await.unwrap();
        let sb = Superblock { gen: gen + 1, root, log_start, log_seq, layout: s.layout, nonce };
        dev.write((sb.gen % 2) * PAGE, &sb.to_bytes()).await.unwrap();
        dev.flush().await.unwrap();
        let e = MetaV2::open(dev.clone(), 0, size).await.err().expect("refused").to_string();
        assert!(e.starts_with(&format!("metadata page {past} is named twice or past the region: page {past} is past the region's {n} pages")), "{e}");
        assert!(e.contains(&format!("named by page {root} (level 1)")), "{e}");
    }

    #[tokio::test]
    async fn a_torn_log_tail_loses_only_the_record_being_written() {
        let size = 1 << 20;
        let dev = mem(size).await;
        let mut s = MetaV2::format(dev.clone(), 0, size).await.unwrap();
        s.append(vec![Op::Put(k(1, 1), vec![1; 10])]).await.unwrap();
        s.append(vec![Op::Put(k(1, 2), vec![2; 10])]).await.unwrap();
        let tail = s.log_tail;
        // A third record whose write tore: its first page has the header,
        // the checksum does not match.
        let mut rec = s.record(s.next_seq, 0, &bincode::serde::encode_to_vec(vec![Op::Put(k(1, 3), vec![3; 10])], bincode::config::standard()).unwrap());
        rec[LOG_HEADER] ^= 0xFF;
        dev.write(s.layout.log_off + tail, &rec).await.unwrap();
        let mut s = MetaV2::open(dev.clone(), 0, size).await.unwrap().unwrap();
        let got: Vec<Key> = s.scan().await.unwrap().into_iter().map(|(k, _)| k).collect();
        assert_eq!(got, vec![k(1, 1), k(1, 2)]);
        // And the next append goes where the torn one was.
        assert_eq!(s.log_tail, tail);
        s.append(vec![Op::Put(k(1, 4), vec![4; 10])]).await.unwrap();
        let mut s = MetaV2::open(dev, 0, size).await.unwrap().unwrap();
        assert_eq!(s.scan().await.unwrap().len(), 3);
    }

    #[tokio::test]
    async fn a_torn_superblock_leaves_the_previous_checkpoint() {
        let size = 1 << 20;
        let dev = mem(size).await;
        let mut s = MetaV2::format(dev.clone(), 0, size).await.unwrap();
        s.append(vec![Op::Put(k(1, 1), vec![1; 10])]).await.unwrap();
        s.checkpoint().await.unwrap();
        s.append(vec![Op::Put(k(1, 2), vec![2; 10])]).await.unwrap();
        s.checkpoint().await.unwrap();
        // The newer superblock torn: the older names a tree with key 1 only,
        // and its log still holds key 2's record.
        let newer = (s.sb_gen % 2) * PAGE;
        dev.write(newer, &vec![0xAB; PAGE as usize]).await.unwrap();
        let mut s = MetaV2::open(dev, 0, size).await.unwrap().unwrap();
        let got: Vec<Key> = s.scan().await.unwrap().into_iter().map(|(k, _)| k).collect();
        assert_eq!(got, vec![k(1, 1), k(1, 2)]);
    }

    #[tokio::test]
    async fn the_log_wraps_and_checkpoints_when_full() {
        let size = 512 * 1024; // log of 16 pages
        let dev = mem(size).await;
        let mut s = MetaV2::format(dev.clone(), 0, size).await.unwrap();
        for i in 0..300u64 {
            s.append(vec![Op::Put(k(2, i), vec![i as u8; 100])]).await.unwrap();
            if i % 50 == 49 {
                s = MetaV2::open(dev.clone(), 0, size).await.unwrap().unwrap();
                assert_eq!(s.scan().await.unwrap().len() as u64, i + 1);
            }
        }
        assert!(s.sb_gen > 2, "checkpointed {} times", s.sb_gen - 1);
    }

    #[tokio::test]
    async fn a_big_tree_splits_and_a_dropped_volume_frees_its_pages() {
        let size = 64 << 20;
        let dev = mem(size).await;
        let mut s = MetaV2::format(dev.clone(), 0, size).await.unwrap();
        let mut entries = Vec::new();
        for v in 1..=3u8 {
            for i in 0..20_000u64 {
                entries.push((k(v, i), vec![v; 30]));
            }
        }
        s.replace_all(entries).await.unwrap();
        let full = s.usage().pages_used;
        assert!(full > 400, "{full} pages");
        s.append(vec![Op::DropVolume([2; 16])]).await.unwrap();
        s.checkpoint().await.unwrap();
        let after = s.usage().pages_used;
        assert!(after < full * 3 / 4, "{after} of {full}");
        let mut s = MetaV2::open(dev, 0, size).await.unwrap().unwrap();
        let all = s.scan().await.unwrap();
        assert_eq!(all.len(), 40_000);
        assert!(all.iter().all(|(k, _)| k.vol() != [2; 16]));
        assert_eq!(s.usage().pages_used, after);
    }

    /// #546: a store past half its region could not be written whole again
    /// (a second tree beside the first), and a whole write is what follows a
    /// restart or any failed write: forge stopped recording for good. A
    /// reconcile writes only what differs, so it fits wherever the result
    /// does, and a drop frees pages.
    #[tokio::test]
    async fn a_store_past_half_its_region_is_brought_up_to_date_by_what_differs() {
        let size = 8 << 20;
        let dev = mem(size).await;
        let mut s = MetaV2::format(dev.clone(), 0, size).await.unwrap();
        let mut bulk = Vec::new();
        for v in 1..=8u8 {
            for i in 0..9_500u64 {
                bulk.push((k(v, i), vec![v ^ (i as u8); 30]));
            }
        }
        s.replace_all(bulk.clone()).await.unwrap();
        let full = s.usage();
        let pct = full.pages_used as f64 / full.pages_total as f64;
        assert!((0.52..0.9).contains(&pct), "filled to {:.0} % of the region", pct * 100.0);

        // The old way, for the record: a second tree does not fit.
        let e = s.replace_all(bulk.clone()).await.unwrap_err();
        assert!(e.to_string().contains("metadata region full"), "{e}");
        assert_eq!(s.usage().pages_used, full.pages_used, "a failed whole write leaves the store as it was");

        // Nothing differs: nothing written.
        assert_eq!(s.reconcile(bulk.clone()).await.unwrap(), 0);
        assert_eq!(s.usage().pages_used, full.pages_used);

        // Some changes still in the log (not in the tree) when it runs.
        s.append(vec![Op::Put(k(2, 5), vec![0xEE; 40]), Op::Del(k(3, 7)), Op::Put(k(9, 1), vec![1; 10])])
            .await
            .unwrap();
        let mut want: BTreeMap<Key, Vec<u8>> = bulk.into_iter().collect();
        want.retain(|key, _| key.vol() != [4; 16]); // a volume deleted
        want.insert(k(1, 100), vec![7; 33]); // changed
        want.remove(&k(5, 200)); // an extent let go
        want.insert(k(6, 99_999), vec![8; 12]); // a new extent
        want.insert(k(3, 7), vec![3; 30]); // back after the log's delete
        // k(2, 5) as the bulk had it (the log's put undone); k(9, *) gone.
        let n = s.reconcile(want.clone().into_iter().collect()).await.unwrap();
        assert_eq!(n, 2 + 4 + 1, "volumes 4 and 9 dropped, four puts, one delete");
        let got: BTreeMap<Key, Vec<u8>> = s.scan().await.unwrap().into_iter().collect();
        assert!(got == want, "the store holds what it was given");
        assert!(s.usage().pages_used < full.pages_used, "the dropped volume's pages are free");
        // And the disk alone says so.
        let mut again = MetaV2::open(dev, 0, size).await.unwrap().unwrap();
        let got: BTreeMap<Key, Vec<u8>> = again.scan().await.unwrap().into_iter().collect();
        assert!(got == want, "reopened");
        assert_eq!(again.usage().pages_used, s.usage().pages_used, "every page in use is named once");
    }

    /// Random puts, deletes and volume drops over a tree three levels deep,
    /// checked against a model; after every checkpoint the pages in use are
    /// exactly the pages a reopen finds named (nothing leaked, nothing named
    /// twice).
    #[tokio::test]
    async fn a_deep_tree_matches_a_model_and_leaks_no_page() {
        use rand::{Rng, SeedableRng};
        let size = 256 << 20;
        let dev = mem(size).await;
        let mut s = MetaV2::format(dev.clone(), 0, size).await.unwrap();
        let mut rng = rand::rngs::StdRng::seed_from_u64(158);
        let mut want: BTreeMap<Key, Vec<u8>> = BTreeMap::new();
        // ~20k entries a volume at ~60 B: ~300 leaves each, two internal levels.
        let mut bulk = Vec::new();
        for v in 1..=8u8 {
            for i in 0..20_000u64 {
                let val = vec![v ^ (i as u8); 30 + (i as usize % 7)];
                bulk.push((k(v, i * 3), val.clone()));
                want.insert(k(v, i * 3), val);
            }
        }
        s.replace_all(bulk).await.unwrap();
        for round in 0..30u32 {
            let mut ops = Vec::new();
            for _ in 0..rng.gen_range(1..3000) {
                let key = k(rng.gen_range(1..=9u8), rng.gen_range(0..70_000u64));
                if rng.gen_bool(0.3) {
                    ops.push(Op::Del(key));
                    want.remove(&key);
                } else {
                    let val = vec![rng.gen(); rng.gen_range(0..200)];
                    ops.push(Op::Put(key, val.clone()));
                    want.insert(key, val);
                }
            }
            if rng.gen_bool(0.2) {
                let v = rng.gen_range(1..=9u8);
                ops.push(Op::DropVolume([v; 16]));
                want.retain(|key, _| key.vol() != [v; 16]);
                // And some of it written again after the drop.
                for i in 0..rng.gen_range(0..500u64) {
                    let val = vec![7; 9];
                    ops.push(Op::Put(k(v, i), val.clone()));
                    want.insert(k(v, i), val);
                }
            }
            s.append(ops).await.unwrap();
            if rng.gen_bool(0.5) {
                s.checkpoint().await.unwrap();
                let used = s.usage().pages_used;
                let mut again = MetaV2::open(dev.clone(), 0, size).await.unwrap().unwrap();
                assert_eq!(again.usage().pages_used, used, "round {round}: pages in use vs named");
                assert_eq!(again.usage().pending, 0);
                let got: BTreeMap<Key, Vec<u8>> = again.scan().await.unwrap().into_iter().collect();
                assert_eq!(got.len(), want.len(), "round {round}");
                assert!(got == want, "round {round}: contents differ");
            }
            if rng.gen_bool(0.3) {
                s = MetaV2::open(dev.clone(), 0, size).await.unwrap().unwrap();
            }
            let got: BTreeMap<Key, Vec<u8>> = s.scan().await.unwrap().into_iter().collect();
            assert!(got == want, "round {round}: contents differ ({} vs {})", got.len(), want.len());
            // One volume, and an arbitrary range, read alone.
            let v = rng.gen_range(1..=9u8);
            let one: BTreeMap<Key, Vec<u8>> = s.scan_volume([v; 16]).await.unwrap().into_iter().collect();
            let want_one: BTreeMap<Key, Vec<u8>> =
                want.iter().filter(|(k, _)| k.vol() == [v; 16]).map(|(k, x)| (*k, x.clone())).collect();
            assert!(one == want_one, "round {round}: volume {v} alone differs");
            let (a, b) = (rng.gen_range(0..70_000u64), rng.gen_range(0..70_000u64));
            let (lo, hi) = (k(v, a.min(b)), k(v, a.max(b)));
            let part: Vec<Key> = s.scan_range(lo, hi).await.unwrap().into_iter().map(|(k, _)| k).collect();
            let want_part: Vec<Key> = want.range(lo..=hi).map(|(k, _)| *k).collect();
            assert_eq!(part, want_part, "round {round}: range");
        }
    }

    #[test]
    fn a_header_that_shrank_ignores_the_chunk_left_behind() {
        let id = VolumeId(uuid::Uuid::new_v4());
        let rec = |name: &str| VolumeRecord {
            id,
            name: name.into(),
            virtual_size: 1,
            array_id: None,
            extents: BTreeMap::new(),
            retention: Default::default(),
            redundancy: Default::default(),
            parity: BTreeMap::new(),
            failed_slabs: vec![],
            parent: None,
            sealed: false,
            template: false,
            access: Default::default(),
            fs: None,
            owner: None,
            lba: 4096,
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
        };
        let long = header_entries(id, &header_bytes(&rec(&"a".repeat(5000)), 1 << 20));
        let short = header_entries(id, &header_bytes(&rec("b"), 1 << 20));
        assert_eq!(long.len(), 4);
        assert_eq!(short.len(), 1);
        let mut store: BTreeMap<Key, Vec<u8>> = long.into_iter().collect();
        store.extend(short);
        let doc = document_of(store.into_iter().collect()).unwrap();
        assert_eq!(doc.volumes[0].name, "b");
        assert_eq!(header_chunks(MAX_VALUE * 2), 3);
    }

    #[test]
    fn a_document_round_trips_through_its_entries() {
        let sid = SlabId(uuid::Uuid::new_v4());
        let mut v = VolumeRecord {
            id: VolumeId(uuid::Uuid::new_v4()),
            name: "x".repeat(4000),
            virtual_size: 1 << 30,
            array_id: None,
            extents: BTreeMap::new(),
            retention: Default::default(),
            redundancy: Default::default(),
            parity: BTreeMap::new(),
            failed_slabs: vec![],
            parent: None,
            sealed: true,
            template: false,
            access: crate::volume::metadata::Access::ReadWrite,
            fs: None,
            owner: None,
            lba: 4096,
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
        };
        v.extents.insert(0, ExtentLocation::with_legs(Leg::new(sid, 5_000_000_000), vec![Leg::new(sid, 7)]));
        v.extents.insert(9, ExtentLocation::new(sid, 3));
        let mut w = v.clone();
        w.id = VolumeId(uuid::Uuid::new_v4());
        w.name = "y".into();
        let doc = VolumeMetadata { extent_size: 1 << 20, arrays: vec![], volumes: vec![v, w] };
        let back = document_of(document_entries(&doc)).unwrap();
        assert_eq!(back.extent_size, 1 << 20);
        assert_eq!(back.volumes.len(), 2);
        for a in &doc.volumes {
            let b = back.volumes.iter().find(|x| x.id == a.id).unwrap();
            assert_eq!(a.name, b.name);
            assert_eq!(a.extents.len(), b.extents.len());
            for (i, l) in &a.extents {
                assert!(l.same_slots(&b.extents[i]));
            }
        }
    }

    fn run_rec(id: VolumeId) -> VolumeRecord {
        VolumeRecord {
            id,
            name: "clone".into(),
            virtual_size: 64 << 20,
            array_id: None,
            extents: BTreeMap::new(),
            retention: Default::default(),
            redundancy: Default::default(),
            parity: BTreeMap::new(),
            failed_slabs: vec![],
            parent: None,
            sealed: false,
            template: false,
            access: crate::volume::metadata::Access::ReadWrite,
            fs: None,
            owner: None,
            lba: 4096,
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
        }
    }

    /// #580 step 1: a run of extents reads as each of its extents, every
    /// leg's slot advancing with the index and the share count and
    /// generation kept, beside single extent entries, from a store's entries
    /// and through a real store reopened from its device; one volume's map
    /// (the cold-map pager's read) the same.
    #[tokio::test]
    async fn an_extent_run_reads_as_its_extents() {
        let sid = SlabId(uuid::Uuid::new_v4());
        let mid = SlabId(uuid::Uuid::new_v4());
        let id = VolumeId(uuid::Uuid::new_v4());
        let mut rec = run_rec(id);
        rec.extents.insert(0, ExtentLocation::new(sid, 900));
        rec.extents.insert(50, ExtentLocation::new(sid, 901));
        let mut first = ExtentLocation::with_legs(Leg::new(sid, 1000), vec![Leg::new(mid, 70)]);
        first.ref_count = 3;
        first.generation = 7;
        let run = ExtentRun { count: 40, first };
        let mut entries = volume_entries(&rec, 1 << 20);
        entries.push(extent_run_entry(id, 10, &run));
        entries.push(doc_entry(1 << 20, &[]));
        entries.sort_by_key(|e| e.0);

        let check = |r: &VolumeRecord| {
            assert_eq!(r.extents.len(), 42);
            assert_eq!(r.extents[&0].slot_idx, 900);
            assert_eq!(r.extents[&50].slot_idx, 901);
            for i in 0..40u64 {
                let l = &r.extents[&(10 + i)];
                assert_eq!((l.slab_id, l.slot_idx, l.ref_count, l.generation), (sid, 1000 + i, 3, 7), "extent {}", 10 + i);
                assert_eq!((l.mirrors[0].slab_id, l.mirrors[0].slot_idx), (mid, 70 + i));
            }
            assert!(!r.extents.contains_key(&9) && !r.extents.contains_key(&51));
        };
        let doc = document_of(entries.clone()).unwrap();
        check(&doc.volumes[0]);
        let map = map_of(entries.iter().filter(|(k, _)| k.vol() == *id.0.as_bytes()).cloned().collect()).unwrap().unwrap();
        assert_eq!(map.extents.len(), 42);
        assert_eq!(map.extents.get(&49).unwrap().slot_idx, 1039);

        // Through a store: logged, checkpointed, reopened.
        let size = 4 << 20;
        let dev = mem(size).await;
        let mut store = MetaV2::format(dev.clone(), 0, size).await.unwrap();
        store.append(entries.iter().map(|(k, v)| Op::Put(*k, v.clone())).collect()).await.unwrap();
        store.checkpoint().await.unwrap();
        let mut store = MetaV2::open(dev, 0, size).await.unwrap().unwrap();
        check(&document_of(store.scan().await.unwrap()).unwrap().volumes[0]);
        let map = map_of(store.scan_volume(*id.0.as_bytes()).await.unwrap()).unwrap().unwrap();
        assert_eq!(map.extents.len(), 42);
    }

    /// #580 step 1: an extent named both by a run and by an extent key, or
    /// by two runs, refuses the store; so do an empty run, one past
    /// [`MAX_RUN`] and one past the end of an index or a slot number. None
    /// is read either way.
    #[test]
    fn an_extent_run_that_overlaps_or_cannot_be_is_refused() {
        let sid = SlabId(uuid::Uuid::new_v4());
        let id = VolumeId(uuid::Uuid::new_v4());
        let read = |extents: &[(u64, u64)], runs: &[(u64, ExtentRun)]| {
            let mut rec = run_rec(id);
            for (v, slot) in extents {
                rec.extents.insert(*v, ExtentLocation::new(sid, *slot));
            }
            let mut e = volume_entries(&rec, 1 << 20);
            e.extend(runs.iter().map(|(v, r)| extent_run_entry(id, *v, r)));
            e.sort_by_key(|x| x.0);
            let vol: Vec<_> = e.clone();
            (document_of(e).map(|d| d.volumes[0].extents.len()), map_of(vol).map(|m| m.map(|m| m.extents.len())))
        };
        let run = |count, slot| ExtentRun { count, first: ExtentLocation::new(sid, slot) };

        let (d, m) = read(&[(0, 1)], &[(1, run(4, 10))]);
        assert_eq!((d.unwrap(), m.unwrap().unwrap()), (5, 5), "adjacent, not overlapping");
        for (extents, runs, what) in [
            (vec![(3u64, 1u64)], vec![(1u64, run(4, 10))], "a run over an extent key"),
            (vec![], vec![(0, run(4, 10)), (2, run(4, 20))], "two runs over each other"),
            (vec![], vec![(0, run(0, 10))], "an empty run"),
            (vec![], vec![(0, run(MAX_RUN + 1, 10))], "a run past MAX_RUN"),
            (vec![], vec![(u64::MAX - 1, run(4, 10))], "a run past the last index"),
            (vec![], vec![(0, run(4, u64::MAX - 1))], "a run past the last slot"),
        ] {
            let (d, m) = read(&extents, &runs);
            assert!(d.is_err(), "{what}: the document was read");
            assert!(m.is_err(), "{what}: the map was read");
        }
        let (d, _) = read(&[], &[(0, run(MAX_RUN, 10))]);
        assert_eq!(d.unwrap() as u64, MAX_RUN, "the longest run is read");
    }
}
