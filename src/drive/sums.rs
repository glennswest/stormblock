//! Checksums under a slab (#869): crc32c of every 4 KiB block of its slots,
//! checked on every read, so a copy the drive returns wrong is known to be.
//!
//! [`Summed`] is a [`BlockDevice`] over the slab's drive, and the slab hands
//! it out as its device: leg I/O, moves, rebuilds, erases and copies all go
//! through it. What is below the data region passes through unchanged.
//!
//! **On disk.** Slots of the slab itself, owned by [`OWNER`] and named by the
//! slab header (`Slab::make_sums`), taken from its free slots; nothing moves
//! and nothing is reformatted. In order: a directory (which slots), the state
//! map (a byte a region) and the pages. A page is 4 KiB: its own crc32c, its
//! number and the store's id, then [`PER_PAGE`] checksums. 0 is *not known*:
//! what was written before the checksums were made, until a write or a scrub
//! that finds the copies equal says it.
//!
//! **Power cuts.** A region ([`REGION_BLOCKS`], ~64 MiB) is `CLEAN` (its
//! pages on disk are right), `DIRTY` (they may be behind) or `NONE` (never
//! written). It is marked `DIRTY`, and that flushed, before its first write;
//! its pages are written later, when it has been idle ([`Summed::tidy`]) or
//! the cache is full. So a FLUSH costs nothing more than before. After a
//! stop, the regions still `DIRTY` are *suspect*: a mismatch there is an old
//! checksum, not a bad block, and [`Summed::settle`] works them out again.
//!
//! **Races.** Writers lock the blocks they write. A reader checks with no
//! lock; what does not match is read again under the lock before it is
//! called bad.

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicU8, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use async_trait::async_trait;

use super::{write_exact, BlockDevice, DeviceId, DriveError, DriveResult, DriveType, SmartData};

/// Bytes a checksum covers.
pub const BLOCK: u64 = 4096;
const PAGE: u64 = 4096;
const PAGE_HEAD: usize = 16;
/// Checksums in a page.
pub const PER_PAGE: u64 = (PAGE - PAGE_HEAD as u64) / 4;
const REGION_PAGES: u64 = 16;
/// Blocks in a region: what one state byte covers.
pub const REGION_BLOCKS: u64 = PER_PAGE * REGION_PAGES;

/// The owner of the slots that hold checksums, in the slot table.
pub const OWNER: uuid::Uuid = uuid::Uuid::from_u128(0x5354_524d_5355_4d53_8869_0000_0000_0001);

const MAGIC: [u8; 8] = *b"STRMSUMS";
const VERSION: u32 = 1;
const DIR_HEAD: usize = 48;

const NONE: u8 = 0;
const CLEAN: u8 = 1;
const DIRTY: u8 = 2;

/// Pages kept in memory by default: 64 MiB, the checksums of ~64 GiB.
/// `STORMBLOCK_SUMS_CACHE_MB` overrides it.
const DEFAULT_CACHE_MB: u64 = 64;

/// Writes of checksum pages in flight at once.
const WRITES_AT_ONCE: usize = 16;

static CREATE: AtomicBool = AtomicBool::new(false);

/// `[checksums] create`: whether the engine makes checksums on the slabs it
/// adopts that have none.
pub fn set_create(on: bool) {
    CREATE.store(on, Ordering::Relaxed);
}

pub fn create() -> bool {
    CREATE.load(Ordering::Relaxed)
}

/// A block's checksum; never 0, which means not known.
pub fn sum(block: &[u8]) -> u32 {
    crc32c::crc32c(block).max(1)
}

fn zero_sum() -> u32 {
    static Z: std::sync::OnceLock<u32> = std::sync::OnceLock::new();
    *Z.get_or_init(|| sum(&[0u8; BLOCK as usize]))
}

/// A checksum the block does not have: a write into part of a block that is
/// already bad must not make the rest of it look right.
fn wrong_on_purpose(s: u32) -> u32 {
    (!s).max(1)
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn other(why: String) -> DriveError {
    DriveError::Other(anyhow::anyhow!(why))
}

fn joined(r: Result<DriveResult<()>, tokio::task::JoinError>) -> DriveResult<()> {
    r.unwrap_or_else(|e| Err(other(format!("the write of the checksums ended: {e}"))))
}

/// Where a slab's checksums are.
#[derive(Debug, Clone, PartialEq)]
pub struct Layout {
    pub id: u64,
    pub slot_size: u64,
    pub data_offset: u64,
    /// Blocks covered, from the start of the data region.
    pub blocks: u64,
    /// `(first slot, slots)`, in the store's order.
    pub runs: Vec<(u64, u64)>,
}

impl Layout {
    fn regions_of(blocks: u64) -> u64 {
        blocks.div_ceil(REGION_BLOCKS)
    }

    fn map_bytes(blocks: u64) -> u64 {
        Self::regions_of(blocks).div_ceil(PAGE) * PAGE
    }

    /// Slots the checksums of `slots` slots take.
    pub fn slots_needed(slots: u64, slot_size: u64) -> u64 {
        let blocks = slots * (slot_size / BLOCK);
        let pages = Self::regions_of(blocks) * REGION_PAGES;
        1 + (Self::map_bytes(blocks) + pages * PAGE).div_ceil(slot_size)
    }

    /// The layout over `slots`, taken for it in order.
    pub fn new(id: u64, slot_size: u64, data_offset: u64, covered: u64, slots: &[u64]) -> Layout {
        let mut runs: Vec<(u64, u64)> = Vec::new();
        for &s in slots {
            match runs.last_mut() {
                Some((at, n)) if *at + *n == s => *n += 1,
                _ => runs.push((s, 1)),
            }
        }
        Layout { id, slot_size, data_offset, blocks: covered * (slot_size / BLOCK), runs }
    }

    pub fn holds(&self, slot: u64) -> bool {
        self.runs.iter().any(|(at, n)| (*at..at + n).contains(&slot))
    }

    pub fn slots(&self) -> u64 {
        self.runs.iter().map(|(_, n)| n).sum()
    }

    /// Where byte `at` of the store is on the device, and how many bytes
    /// follow it there.
    fn phys(&self, at: u64) -> DriveResult<(u64, u64)> {
        let mut left = at;
        for (first, n) in &self.runs {
            let len = n * self.slot_size;
            if left < len {
                return Ok((self.data_offset + first * self.slot_size + left, len - left));
            }
            left -= len;
        }
        Err(other(format!("byte {at} is past the end of the checksum store")))
    }

    fn map_at(&self, page: u64) -> u64 {
        self.slot_size + page * PAGE
    }

    fn page_at(&self, page: u64) -> u64 {
        self.slot_size + Self::map_bytes(self.blocks) + page * PAGE
    }

    /// The directory, or why it does not fit its slot.
    fn to_bytes(&self) -> DriveResult<Vec<u8>> {
        let len = DIR_HEAD + self.runs.len() * 16;
        if len as u64 > self.slot_size {
            return Err(other(format!(
                "the free slots are in {} pieces, more than a {}-byte directory names",
                self.runs.len(), self.slot_size
            )));
        }
        let mut b = vec![0u8; len.div_ceil(PAGE as usize) * PAGE as usize];
        b[0..8].copy_from_slice(&MAGIC);
        b[8..12].copy_from_slice(&VERSION.to_le_bytes());
        b[16..24].copy_from_slice(&self.id.to_le_bytes());
        b[24..32].copy_from_slice(&self.blocks.to_le_bytes());
        b[32..40].copy_from_slice(&(self.runs.len() as u64).to_le_bytes());
        for (i, (at, n)) in self.runs.iter().enumerate() {
            let o = DIR_HEAD + i * 16;
            b[o..o + 8].copy_from_slice(&at.to_le_bytes());
            b[o + 8..o + 16].copy_from_slice(&n.to_le_bytes());
        }
        let crc = crc32c::crc32c(&b[..len]);
        b[12..16].copy_from_slice(&crc.to_le_bytes());
        Ok(b)
    }

    /// Read the directory in `slot`. `Ok(None)`: not the one `id` names, or
    /// it does not check. A version this engine does not know is an error:
    /// writing past checksums it cannot keep would make good data look bad.
    pub async fn read(
        dev: &dyn BlockDevice, slot: u64, id: u64, slot_size: u64, data_offset: u64,
    ) -> DriveResult<Option<Layout>> {
        let at = data_offset + slot * slot_size;
        let mut b = vec![0u8; PAGE as usize];
        dev.read(at, &mut b).await?;
        let u64_at = |b: &[u8], o: usize| u64::from_le_bytes(b[o..o + 8].try_into().unwrap());
        let u32_at = |b: &[u8], o: usize| u32::from_le_bytes(b[o..o + 4].try_into().unwrap());
        if b[0..8] != MAGIC || u64_at(&b, 16) != id {
            return Ok(None);
        }
        if u32_at(&b, 8) != VERSION {
            return Err(other(format!(
                "the slab's checksums are in format {}, this engine reads {VERSION}", u32_at(&b, 8)
            )));
        }
        let n = u64_at(&b, 32);
        if n > (slot_size - DIR_HEAD as u64) / 16 {
            return Ok(None);
        }
        let len = DIR_HEAD + n as usize * 16;
        if len > b.len() {
            b = vec![0u8; len.div_ceil(PAGE as usize) * PAGE as usize];
            dev.read(at, &mut b).await?;
        }
        let crc = u32_at(&b, 12);
        b[12..16].fill(0);
        if crc32c::crc32c(&b[..len]) != crc {
            return Ok(None);
        }
        let runs = (0..n as usize)
            .map(|i| (u64_at(&b, DIR_HEAD + i * 16), u64_at(&b, DIR_HEAD + i * 16 + 8)))
            .collect();
        Ok(Some(Layout { id, slot_size, data_offset, blocks: u64_at(&b, 24), runs }))
    }

    /// Write an empty store: the directory and a state map of `NONE`. The
    /// pages need no writing: a region's are made when it is first written.
    pub async fn write_new(&self, dev: &dyn BlockDevice) -> DriveResult<()> {
        let (at, _) = self.phys(0)?;
        write_exact(dev, at, &self.to_bytes()?).await?;
        let zero = vec![0u8; PAGE as usize];
        for p in 0..Self::map_bytes(self.blocks) / PAGE {
            write_exact(dev, self.phys(self.map_at(p))?.0, &zero).await?;
        }
        Ok(())
    }
}

struct Page {
    sums: Box<[AtomicU32]>,
    dirty: AtomicBool,
}

impl Page {
    fn unknown(dirty: bool) -> Page {
        Page { sums: (0..PER_PAGE).map(|_| AtomicU32::new(0)).collect(), dirty: dirty.into() }
    }

    fn to_bytes(&self, id: u64, no: u64) -> Vec<u8> {
        let mut b = vec![0u8; PAGE as usize];
        b[4..8].copy_from_slice(&(no as u32).to_le_bytes());
        b[8..16].copy_from_slice(&id.to_le_bytes());
        for (s, o) in self.sums.iter().zip(b[PAGE_HEAD..].chunks_exact_mut(4)) {
            o.copy_from_slice(&s.load(Ordering::SeqCst).to_le_bytes());
        }
        let crc = crc32c::crc32c(&b[4..]);
        b[..4].copy_from_slice(&crc.to_le_bytes());
        b
    }

    fn from_bytes(b: &[u8], id: u64, no: u64) -> Option<Page> {
        let ok = crc32c::crc32c(&b[4..]).to_le_bytes() == b[..4]
            && b[4..8] == (no as u32).to_le_bytes()
            && b[8..16] == id.to_le_bytes();
        ok.then(|| Page {
            sums: b[PAGE_HEAD..].chunks_exact(4)
                .map(|c| AtomicU32::new(u32::from_le_bytes(c.try_into().unwrap())))
                .collect(),
            dirty: false.into(),
        })
    }

    fn get(&self, block: u64) -> u32 {
        self.sums[(block % PER_PAGE) as usize].load(Ordering::SeqCst)
    }

    fn set(&self, block: u64, s: u32) {
        self.sums[(block % PER_PAGE) as usize].store(s, Ordering::SeqCst);
        // After the value: a write-back that took the page before it leaves
        // the page dirty.
        self.dirty.store(true, Ordering::SeqCst);
    }
}

struct Cache {
    pages: HashMap<u64, Arc<Page>>,
    order: VecDeque<u64>,
    cap: usize,
}

impl Cache {
    fn put(&mut self, no: u64, p: Arc<Page>) {
        if self.pages.insert(no, p).is_none() {
            self.order.push_back(no);
        }
        self.trim(16);
    }

    /// Past the bound: mostly dirty pages, some to be written out.
    fn is_over(&self) -> bool {
        self.pages.len() > self.cap + (self.cap / 8).min(256)
    }

    /// So far past it that whoever adds a page waits for room.
    fn is_full(&self) -> bool {
        self.pages.len() > self.cap + self.cap / 4
    }

    /// Down to the bound, looking at `most` pages and keeping what is dirty
    /// or in use.
    fn trim(&mut self, most: usize) {
        let mut tries = self.order.len().min(most);
        while self.pages.len() > self.cap && tries > 0 {
            tries -= 1;
            let Some(no) = self.order.pop_front() else { return };
            self.let_go(no);
        }
    }

    /// Drop a page taken off `order`, or put it back at the end: what is
    /// dirty or in use (being written is) stays.
    fn let_go(&mut self, no: u64) {
        let keep = self.pages.get(&no)
            .is_some_and(|p| p.dirty.load(Ordering::SeqCst) || Arc::strong_count(p) > 1);
        if keep {
            self.order.push_back(no);
        } else {
            self.pages.remove(&no);
        }
    }
}

/// Pages taken off the cache's order to be written and let go. Dropped, also
/// by a caller that went away, each is let go or back in the order.
struct Leaving<'a> {
    of: &'a Mutex<Cache>,
    pages: Vec<u64>,
}

impl Drop for Leaving<'_> {
    fn drop(&mut self) {
        let mut c = lock(self.of);
        for no in self.pages.drain(..) {
            c.let_go(no);
        }
    }
}

/// A region marked `DIRTY`.
struct Marked {
    /// Writes in it now.
    busy: u32,
    /// Writes begun in it, ever.
    writes: u64,
    last: Instant,
    /// Marked by a run that did not end cleanly: see the module.
    suspect: bool,
}

#[derive(Default)]
struct Ranges {
    held: Mutex<BTreeMap<u64, u64>>,
    freed: tokio::sync::Notify,
}

struct RangeGuard<'a> {
    of: &'a Ranges,
    first: u64,
}

impl Drop for RangeGuard<'_> {
    fn drop(&mut self) {
        lock(&self.of.held).remove(&self.first);
        self.of.freed.notify_waiters();
    }
}

impl Ranges {
    /// Blocks `first..=last`, alone.
    async fn hold(&self, first: u64, last: u64) -> RangeGuard<'_> {
        loop {
            let freed = self.freed.notified();
            tokio::pin!(freed);
            freed.as_mut().enable();
            {
                let mut held = lock(&self.held);
                // The ranges held do not overlap, so only the last one that
                // begins at or before `last` can reach `first`.
                if held.range(..=last).next_back().is_none_or(|(_, end)| *end < first) {
                    held.insert(first, last);
                    return RangeGuard { of: self, first };
                }
            }
            freed.await;
        }
    }
}

struct Entered<'a> {
    of: &'a Summed,
    region: u64,
}

impl Drop for Entered<'_> {
    fn drop(&mut self) {
        if let Some(m) = lock(&self.of.marked).get_mut(&self.region) {
            m.busy -= 1;
            m.last = Instant::now();
        }
    }
}

/// Blocks being written: their regions marked, their range held, their
/// pages in memory. Dropped before [`finish`](Self::finish) (an error, or a
/// caller that went away) their checksums are not known.
struct Writing<'a> {
    pages: Vec<Arc<Page>>,
    first: u64,
    last: u64,
    finished: bool,
    _range: RangeGuard<'a>,
    _regions: Vec<Entered<'a>>,
}

impl Writing<'_> {
    fn page(&self, block: u64) -> &Page {
        &self.pages[(block / PER_PAGE - self.first / PER_PAGE) as usize]
    }

    fn finish(mut self, sum_of: impl Fn(u64) -> u32) {
        for b in self.first..=self.last {
            self.page(b).set(b, sum_of(b));
        }
        self.finished = true;
    }
}

impl Drop for Writing<'_> {
    fn drop(&mut self) {
        if !self.finished {
            for b in self.first..=self.last {
                self.page(b).set(b, 0);
            }
        }
    }
}

/// What `/api/v1/health` and `/metrics` say of a slab's checksums.
#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct Stats {
    /// Bytes of the data region covered.
    pub covered_bytes: u64,
    pub regions: u64,
    /// Regions whose checksums on disk may be behind memory.
    pub dirty_regions: u64,
    /// Regions a stop left marked, not yet worked out again.
    pub suspect_regions: u64,
    /// Blocks read that did not match, since the engine started.
    pub mismatches: u64,
    /// Pages of checksums that would not read or did not check.
    pub bad_pages: u64,
    pub cached_bytes: u64,
}

/// See the module documentation.
pub struct Summed {
    inner: Arc<dyn BlockDevice>,
    layout: Layout,
    states: Vec<AtomicU8>,
    /// Every `DIRTY` region. A region's state changes with this held.
    marked: Mutex<HashMap<u64, Marked>>,
    /// One write of the state map at a time.
    map_io: tokio::sync::Mutex<()>,
    /// Regions asked to be marked, so one flush marks many.
    wanted: Mutex<BTreeSet<u64>>,
    cache: Mutex<Cache>,
    /// One read of a page at a time, so none is put back older than it was.
    loads: Vec<tokio::sync::Mutex<()>>,
    /// One write-back at a time, so none lands over a later one.
    page_io: Arc<tokio::sync::Mutex<()>>,
    /// Who makes room in the cache.
    evict: tokio::sync::Mutex<()>,
    ranges: Ranges,
    mismatches: AtomicU64,
    bad_pages: AtomicU64,
}

impl Summed {
    /// Over `inner`, whose store `layout` names. Reads the state map and
    /// writes nothing.
    pub async fn open(inner: Arc<dyn BlockDevice>, layout: Layout) -> DriveResult<Summed> {
        let regions = Layout::regions_of(layout.blocks);
        let mut states = Vec::with_capacity(regions as usize);
        let mut marked = HashMap::new();
        for p in 0..Layout::map_bytes(layout.blocks) / PAGE {
            let mut b = vec![0u8; PAGE as usize];
            if let Err(e) = inner.read(layout.phys(layout.map_at(p))?.0, &mut b).await {
                // Which regions are right is lost: all of them are looked at.
                tracing::warn!(device = %inner.id().path, "part of the checksums' state map does not read: {e}");
                b.fill(DIRTY);
            }
            for s in b {
                let r = states.len() as u64;
                if r == regions {
                    break;
                }
                // A byte that is no state is a region nothing is known of.
                let s = if s > DIRTY { DIRTY } else { s };
                if s == DIRTY {
                    marked.insert(r, Marked { busy: 0, writes: 0, last: Instant::now(), suspect: true });
                }
                states.push(AtomicU8::new(s));
            }
        }
        let mb = std::env::var("STORMBLOCK_SUMS_CACHE_MB").ok()
            .and_then(|v| v.parse::<u64>().ok()).unwrap_or(DEFAULT_CACHE_MB);
        Ok(Summed {
            inner,
            layout,
            states,
            marked: Mutex::new(marked),
            map_io: Default::default(),
            wanted: Default::default(),
            cache: Mutex::new(Cache {
                pages: HashMap::new(),
                order: VecDeque::new(),
                cap: ((mb << 20) / PAGE).max(REGION_PAGES) as usize,
            }),
            loads: (0..64).map(|_| Default::default()).collect(),
            page_io: Default::default(),
            evict: Default::default(),
            ranges: Default::default(),
            mismatches: 0.into(),
            bad_pages: 0.into(),
        })
    }

    pub fn layout(&self) -> &Layout {
        &self.layout
    }

    pub fn stats(&self) -> Stats {
        let (dirty, suspect) = {
            let m = lock(&self.marked);
            (m.len() as u64, m.values().filter(|m| m.suspect).count() as u64)
        };
        Stats {
            covered_bytes: self.layout.blocks * BLOCK,
            regions: self.states.len() as u64,
            dirty_regions: dirty,
            suspect_regions: suspect,
            mismatches: self.mismatches.load(Ordering::Relaxed),
            bad_pages: self.bad_pages.load(Ordering::Relaxed),
            cached_bytes: lock(&self.cache).pages.len() as u64 * PAGE,
        }
    }

    fn at(&self, block: u64) -> u64 {
        self.layout.data_offset + block * BLOCK
    }

    fn state(&self, region: u64) -> u8 {
        self.states[region as usize].load(Ordering::SeqCst)
    }

    fn is_suspect(&self, region: u64) -> bool {
        lock(&self.marked).get(&region).is_some_and(|m| m.suspect)
    }

    /// The covered blocks `off..off+len` touches, or `None` when it touches
    /// none. The caller has split off what is below the data region.
    fn blocks_of(&self, off: u64, len: u64) -> Option<(u64, u64)> {
        let first = (off - self.layout.data_offset) / BLOCK;
        if len == 0 || first >= self.layout.blocks {
            return None;
        }
        let last = (off + len - 1 - self.layout.data_offset) / BLOCK;
        Some((first, last.min(self.layout.blocks - 1)))
    }

    // ── The state map ──────────────────────────────────────────────────

    /// Write the map's pages that hold `regions`, `as_dirty` ones as `DIRTY`.
    /// The caller holds `map_io`.
    async fn write_states(&self, regions: &BTreeSet<u64>, as_dirty: bool) -> DriveResult<()> {
        let pages: BTreeSet<u64> = regions.iter().map(|r| r / PAGE).collect();
        for p in pages {
            let mut b = vec![0u8; PAGE as usize];
            for (i, o) in b.iter_mut().enumerate() {
                let r = p * PAGE + i as u64;
                if r >= self.states.len() as u64 {
                    break;
                }
                *o = if as_dirty && regions.contains(&r) { DIRTY } else { self.state(r) };
            }
            write_exact(self.inner.as_ref(), self.layout.phys(self.layout.map_at(p))?.0, &b).await?;
        }
        Ok(())
    }

    /// Mark `region` on disk, and every other one asked for meanwhile, with
    /// one flush.
    async fn mark(&self, region: u64) -> DriveResult<()> {
        lock(&self.wanted).insert(region);
        let _io = self.map_io.lock().await;
        if self.state(region) == DIRTY {
            return Ok(());
        }
        let mut now = std::mem::take(&mut *lock(&self.wanted));
        now.insert(region);
        now.retain(|r| self.state(*r) != DIRTY);
        for r in now.iter().filter(|r| self.state(**r) == NONE) {
            // Never written: its pages on disk are whatever was there.
            let mut c = lock(&self.cache);
            for no in r * REGION_PAGES..(r + 1) * REGION_PAGES {
                c.put(no, Arc::new(Page::unknown(true)));
            }
        }
        self.write_states(&now, true).await?;
        self.inner.flush().await?;
        let mut m = lock(&self.marked);
        for r in now {
            m.insert(r, Marked { busy: 0, writes: 0, last: Instant::now(), suspect: false });
            self.states[r as usize].store(DIRTY, Ordering::SeqCst);
        }
        Ok(())
    }

    async fn enter(&self, region: u64) -> DriveResult<Entered<'_>> {
        loop {
            if let Some(m) = lock(&self.marked).get_mut(&region) {
                m.busy += 1;
                m.writes += 1;
                m.last = Instant::now();
                return Ok(Entered { of: self, region });
            }
            self.mark(region).await?;
            // A region's first write brings all its pages at once: many of
            // them must not outgrow the cache until they are idle.
            let over = lock(&self.cache).is_over();
            if over {
                self.shrink().await;
            }
        }
    }

    /// Write the pages of the regions no write has touched for `idle`, and
    /// mark them clean. How many were.
    pub async fn tidy(&self, idle: Duration) -> DriveResult<usize> {
        let quiet: HashMap<u64, u64> = lock(&self.marked).iter()
            .filter(|(_, m)| m.busy == 0 && !m.suspect && m.last.elapsed() >= idle)
            .map(|(r, m)| (*r, m.writes))
            .collect();
        if quiet.is_empty() {
            return Ok(0);
        }
        self.write_back(|no| quiet.contains_key(&(no / REGION_PAGES))).await?;
        // The data and the pages, before the map says the pages are right.
        self.inner.flush().await?;
        let _io = self.map_io.lock().await;
        let mut clean = BTreeSet::new();
        {
            let mut m = lock(&self.marked);
            for (r, writes) in quiet {
                if m.get(&r).is_some_and(|m| m.busy == 0 && m.writes == writes) {
                    m.remove(&r);
                    self.states[r as usize].store(CLEAN, Ordering::SeqCst);
                    clean.insert(r);
                }
            }
        }
        self.write_states(&clean, false).await?;
        Ok(clean.len())
    }

    /// Work out the checksums of one suspect region from its data. `false`:
    /// there is none.
    pub async fn settle(&self) -> DriveResult<bool> {
        let Some(region) = lock(&self.marked).iter().find(|(_, m)| m.suspect).map(|(r, _)| *r) else {
            return Ok(false);
        };
        let end = ((region + 1) * REGION_BLOCKS).min(self.layout.blocks);
        let mut b = region * REGION_BLOCKS;
        while b < end {
            let last = (b + 255).min(end - 1);
            let w = self.writing(b, last).await?;
            let mut buf = vec![0u8; ((last - b + 1) * BLOCK) as usize];
            let mut sums: Vec<u32> = Vec::with_capacity(256);
            if self.inner.read_uncached(self.at(b), &mut buf).await.is_ok() {
                sums.extend(buf.chunks_exact(BLOCK as usize).map(sum));
            } else {
                // One that does not read is not known; its neighbours are.
                for (i, c) in buf.chunks_exact_mut(BLOCK as usize).enumerate() {
                    let ok = self.inner.read_uncached(self.at(b + i as u64), c).await.is_ok();
                    sums.push(if ok { sum(c) } else { 0 });
                }
            }
            w.finish(|x| sums[(x - b) as usize]);
            b = last + 1;
        }
        if let Some(m) = lock(&self.marked).get_mut(&region) {
            m.suspect = false;
        }
        Ok(true)
    }

    // ── The pages ──────────────────────────────────────────────────────

    async fn page(&self, no: u64) -> Arc<Page> {
        if let Some(p) = lock(&self.cache).pages.get(&no) {
            return p.clone();
        }
        let (page, full) = {
            let _one = self.loads[(no % 64) as usize].lock().await;
            if let Some(p) = lock(&self.cache).pages.get(&no) {
                return p.clone();
            }
            let read = async {
                let mut b = vec![0u8; PAGE as usize];
                self.inner.read(self.layout.phys(self.layout.page_at(no))?.0, &mut b).await?;
                Page::from_bytes(&b, self.layout.id, no).ok_or_else(|| other("it does not check".into()))
            };
            let page = Arc::new(match read.await {
                Ok(p) => p,
                Err(e) => {
                    // Not known, rather than an error for ~4 MiB of good
                    // data. In a suspect region it was never written.
                    if !self.is_suspect(no / REGION_PAGES) {
                        self.bad_pages.fetch_add(1, Ordering::Relaxed);
                        tracing::warn!(device = %self.inner.id().path, page = no, "a page of checksums is lost, its blocks are not checked until written or scrubbed: {e}");
                    }
                    Page::unknown(false)
                }
            });
            let mut c = lock(&self.cache);
            c.put(no, page.clone());
            (page, c.is_over())
        };
        if full {
            self.shrink().await;
        }
        page
    }

    /// Bring the cache back to its bound, its oldest pages first, writing
    /// only those that go. One caller does it; the others go on until the
    /// cache is full.
    async fn shrink(&self) {
        let _one = match self.evict.try_lock() {
            Ok(g) => g,
            Err(_) if !lock(&self.cache).is_full() => return,
            Err(_) => self.evict.lock().await,
        };
        if !lock(&self.cache).is_over() {
            return;
        }
        loop {
            let (before, leaving) = {
                let mut c = lock(&self.cache);
                let len = c.pages.len();
                if len <= c.cap {
                    return;
                }
                let n = (len - c.cap).max(16).min(c.order.len());
                (len, Leaving { of: &self.cache, pages: c.order.drain(..n).collect() })
            };
            let these: BTreeSet<u64> = leaving.pages.iter().copied().collect();
            let wrote = self.write_back(|no| these.contains(&no)).await;
            drop(leaving);
            if let Err(e) = wrote {
                tracing::warn!(device = %self.inner.id().path, "writing checksums back: {e}");
                return;
            }
            if lock(&self.cache).pages.len() >= before {
                // All of them in use: the next page that comes tries again.
                return;
            }
        }
    }

    /// Write the dirty pages that `wanted` names. Their regions are `DIRTY`
    /// on disk, so any order will do, and several are written at once. It is
    /// a task of its own: a caller that goes away must not leave a page
    /// called written that is not, or a write that lands over a later one.
    async fn write_back(&self, wanted: impl Fn(u64) -> bool) -> DriveResult<()> {
        let io = self.page_io.clone().lock_owned().await;
        let mut dirty: Vec<(u64, Arc<Page>)> = lock(&self.cache).pages.iter()
            .filter(|(no, p)| p.dirty.load(Ordering::SeqCst) && wanted(**no))
            .map(|(no, p)| (*no, p.clone()))
            .collect();
        if dirty.is_empty() {
            return Ok(());
        }
        dirty.sort_unstable_by_key(|(no, _)| *no);
        // Pages beside each other on the device, in one write.
        let mut runs: Vec<(u64, Vec<(u64, Arc<Page>)>)> = Vec::new();
        for (no, p) in dirty {
            let (at, _) = self.layout.phys(self.layout.page_at(no))?;
            match runs.last_mut() {
                Some((first, run)) if run.len() < 256 && *first + run.len() as u64 * PAGE == at => run.push((no, p)),
                _ => runs.push((at, vec![(no, p)])),
            }
        }
        let (inner, id) = (self.inner.clone(), self.layout.id);
        let all = tokio::spawn(async move {
            let _io = io;
            let mut going = tokio::task::JoinSet::new();
            let mut result = Ok(());
            for (at, run) in runs {
                if going.len() == WRITES_AT_ONCE {
                    if let Some(r) = going.join_next().await {
                        result = result.and(joined(r));
                    }
                }
                let inner = inner.clone();
                going.spawn(async move {
                    let mut b = Vec::with_capacity(run.len() * PAGE as usize);
                    for (no, p) in &run {
                        p.dirty.store(false, Ordering::SeqCst);
                        b.extend_from_slice(&p.to_bytes(id, *no));
                    }
                    let r = write_exact(inner.as_ref(), at, &b).await;
                    if r.is_err() {
                        for (_, p) in &run {
                            p.dirty.store(true, Ordering::SeqCst);
                        }
                    }
                    r
                });
            }
            while let Some(r) = going.join_next().await {
                result = result.and(joined(r));
            }
            result
        });
        joined(all.await)
    }

    // ── Writing ────────────────────────────────────────────────────────

    async fn writing(&self, first: u64, last: u64) -> DriveResult<Writing<'_>> {
        let mut regions = Vec::new();
        for r in first / REGION_BLOCKS..=last / REGION_BLOCKS {
            regions.push(self.enter(r).await?);
        }
        let range = self.ranges.hold(first, last).await;
        let mut pages = Vec::new();
        for no in first / PER_PAGE..=last / PER_PAGE {
            pages.push(self.page(no).await);
        }
        Ok(Writing { pages, first, last, finished: false, _range: range, _regions: regions })
    }

    /// The checksum of `block` once `new` is written at `at` in it: the rest
    /// of the block read and checked.
    async fn merged(&self, w: &Writing<'_>, block: u64, at: usize, new: &[u8]) -> DriveResult<u32> {
        let mut b = vec![0u8; BLOCK as usize];
        self.inner.read_uncached(self.at(block), &mut b).await?;
        let old = w.page(block).get(block);
        let bad = old != 0 && old != sum(&b) && !self.is_suspect(block / REGION_BLOCKS);
        b[at..at + new.len()].copy_from_slice(new);
        Ok(if bad { wrong_on_purpose(sum(&b)) } else { sum(&b) })
    }

    async fn write_summed(&self, off: u64, buf: &[u8], fua: bool) -> DriveResult<usize> {
        let base = self.layout.data_offset;
        if off < base {
            // The header, the metadata, the slot table.
            let head = ((base - off) as usize).min(buf.len());
            let n = self.write_plain(off, &buf[..head], fua).await?;
            if n < head || head == buf.len() {
                return Ok(n);
            }
            return Ok(n + self.write_above(base, &buf[head..], fua).await?);
        }
        self.write_above(off, buf, fua).await
    }

    /// A write wholly in the data region.
    async fn write_above(&self, off: u64, buf: &[u8], fua: bool) -> DriveResult<usize> {
        let Some((first, last)) = self.blocks_of(off, buf.len() as u64) else {
            return self.write_plain(off, buf, fua).await;
        };
        let w = self.writing(first, last).await?;
        // The part of `buf` in a block, and where in the block it goes.
        let part = |b: u64| -> (usize, &[u8]) {
            let start = self.at(b).max(off);
            let end = (self.at(b) + BLOCK).min(off + buf.len() as u64);
            ((start - self.at(b)) as usize, &buf[(start - off) as usize..(end - off) as usize])
        };
        let mut sums = Vec::with_capacity((last - first + 1) as usize);
        for b in first..=last {
            let (at, p) = part(b);
            sums.push(if p.len() as u64 == BLOCK { sum(p) } else { self.merged(&w, b, at, p).await? });
        }
        let n = self.write_plain(off, buf, fua).await?;
        if n == buf.len() {
            w.finish(|b| sums[(b - first) as usize]);
        }
        Ok(n)
    }

    async fn write_plain(&self, off: u64, buf: &[u8], fua: bool) -> DriveResult<usize> {
        if fua {
            self.inner.write_fua(off, buf).await
        } else {
            self.inner.write(off, buf).await
        }
    }

    /// `[off, off+len)` in pieces: each inside one region, or wholly outside
    /// what is covered (`None`).
    fn pieces(&self, off: u64, len: u64) -> Vec<(u64, u64, Option<u64>)> {
        let base = self.layout.data_offset;
        let covered = self.at(self.layout.blocks);
        let end = off + len;
        let mut out = Vec::new();
        let mut at = off;
        while at < end {
            let (stop, region) = if at < base {
                (base, None)
            } else if at >= covered {
                (end, None)
            } else {
                let r = (at - base) / (REGION_BLOCKS * BLOCK);
                ((base + (r + 1) * REGION_BLOCKS * BLOCK).min(covered), Some(r))
            };
            let stop = stop.min(end);
            out.push((at, stop - at, region));
            at = stop;
        }
        out
    }

    // ── Reading ────────────────────────────────────────────────────────

    async fn read_summed(&self, off: u64, buf: &mut [u8], uncached: bool) -> DriveResult<usize> {
        let base = self.layout.data_offset;
        if off < base {
            let head = ((base - off) as usize).min(buf.len());
            let n = self.read_plain(off, &mut buf[..head], uncached).await?;
            if n < head || head == buf.len() {
                return Ok(n);
            }
            return Ok(n + self.read_above(base, &mut buf[head..], uncached).await?);
        }
        self.read_above(off, buf, uncached).await
    }

    /// A read wholly in the data region.
    async fn read_above(&self, off: u64, buf: &mut [u8], uncached: bool) -> DriveResult<usize> {
        let Some((first, last)) = self.blocks_of(off, buf.len() as u64) else {
            return self.read_plain(off, buf, uncached).await;
        };
        let end = off + buf.len() as u64;
        let from = self.at(first);
        let to = end.max(self.at(last) + BLOCK);
        if from != off || to != end {
            // Part of a block: the whole of it is read, to be checked.
            let mut whole = vec![0u8; (to - from) as usize];
            let n = self.read_plain(from, &mut whole, uncached).await?;
            if n != whole.len() {
                return self.read_plain(off, buf, uncached).await;
            }
            self.check(first, last, &mut whole).await?;
            let at = (off - from) as usize;
            buf.copy_from_slice(&whole[at..at + buf.len()]);
            return Ok(buf.len());
        }
        let n = self.read_plain(off, buf, uncached).await?;
        if n == buf.len() {
            self.check(first, last, buf).await?;
        }
        Ok(n)
    }

    async fn read_plain(&self, off: u64, buf: &mut [u8], uncached: bool) -> DriveResult<usize> {
        if uncached {
            self.inner.read_uncached(off, buf).await
        } else {
            self.inner.read(off, buf).await
        }
    }

    /// `buf` is blocks `first..=last` as just read. What does not match is
    /// looked at again; the first bad one is the error.
    async fn check(&self, first: u64, last: u64, buf: &mut [u8]) -> DriveResult<()> {
        let mut page: Option<(u64, Arc<Page>)> = None;
        let mut bad = Vec::new();
        for (b, c) in (first..=last).zip(buf.chunks_exact_mut(BLOCK as usize)) {
            if self.state(b / REGION_BLOCKS) == NONE {
                continue;
            }
            let no = b / PER_PAGE;
            if page.as_ref().is_none_or(|(n, _)| *n != no) {
                page = Some((no, self.page(no).await));
            }
            let want = page.as_ref().map(|(_, p)| p.get(b)).unwrap_or(0);
            if want != 0 && want != sum(c) && !self.look_again(b, c).await? {
                bad.push(b);
            }
        }
        let Some(b) = bad.first() else { return Ok(()) };
        self.mismatches.fetch_add(bad.len() as u64, Ordering::Relaxed);
        metrics::counter!("stormblock_checksum_mismatches_total").increment(bad.len() as u64);
        Err(DriveError::Checksum { offset: self.at(*b), blocks: bad.len() as u64 })
    }

    /// A block that did not match, read again with its writers held off:
    /// whether `out` now holds it right.
    async fn look_again(&self, block: u64, out: &mut [u8]) -> DriveResult<bool> {
        let region = block / REGION_BLOCKS;
        let _alone = self.ranges.hold(block, block).await;
        let n = self.inner.read_uncached(self.at(block), out).await?;
        if n != out.len() {
            return Err(other(format!("short read of block {block}: {n} bytes")));
        }
        let page = self.page(block / PER_PAGE).await;
        let (want, have) = (page.get(block), sum(out));
        if want == 0 || want == have {
            return Ok(true);
        }
        if self.is_suspect(region) {
            page.set(block, have);
            return Ok(true);
        }
        if self.state(region) == DIRTY {
            return Ok(false);
        }
        // Clean as far as this process knows. Another may be serving the
        // slab (a hand-over, a tool looking at it): what the disk says now.
        let mut map = vec![0u8; PAGE as usize];
        self.inner.read_uncached(self.layout.phys(self.layout.map_at(region / PAGE))?.0, &mut map).await?;
        if map[(region % PAGE) as usize] == DIRTY {
            return Ok(true);
        }
        let no = block / PER_PAGE;
        let mut b = vec![0u8; PAGE as usize];
        self.inner.read_uncached(self.layout.phys(self.layout.page_at(no))?.0, &mut b).await?;
        let now = Page::from_bytes(&b, self.layout.id, no).map(|p| p.get(block)).unwrap_or(want);
        Ok(now == 0 || now == have)
    }

    // ── For the volume above ───────────────────────────────────────────

    /// The checksum the block at device offset `off` should have; `None`
    /// when nothing certain is known of it.
    pub async fn expected(&self, off: u64) -> Option<u32> {
        if off < self.layout.data_offset {
            return None;
        }
        let (b, _) = self.blocks_of(off, 1)?;
        let r = b / REGION_BLOCKS;
        if self.state(r) == NONE || self.is_suspect(r) {
            return None;
        }
        let s = self.page(b / PER_PAGE).await.get(b);
        (s != 0).then_some(s)
    }

    /// `data` at `off` is known to be right (its copies agree): give the
    /// blocks that have no checksum theirs. The caller keeps writers off.
    /// How many were given one.
    pub async fn learn(&self, off: u64, data: &[u8]) -> DriveResult<u64> {
        if off < self.layout.data_offset || off % BLOCK != 0 {
            return Ok(0);
        }
        let Some((first, last)) = self.blocks_of(off, data.len() as u64) else { return Ok(0) };
        let mut unknown = false;
        for no in first / PER_PAGE..=last / PER_PAGE {
            if self.state(no / REGION_PAGES) == NONE {
                unknown = true;
                break;
            }
            let p = self.page(no).await;
            let (a, z) = (first.max(no * PER_PAGE), last.min((no + 1) * PER_PAGE - 1));
            if (a..=z).any(|b| p.get(b) == 0) {
                unknown = true;
                break;
            }
        }
        if !unknown {
            return Ok(0);
        }
        let w = self.writing(first, last).await?;
        let mut n = 0;
        let sums: Vec<u32> = (first..=last).zip(data.chunks_exact(BLOCK as usize)).map(|(b, c)| {
            match w.page(b).get(b) {
                0 => {
                    n += 1;
                    sum(c)
                }
                s => s,
            }
        }).collect();
        w.finish(|b| sums.get((b - first) as usize).copied().unwrap_or(0));
        Ok(n)
    }
}

#[async_trait]
impl BlockDevice for Summed {
    fn id(&self) -> &DeviceId {
        self.inner.id()
    }

    fn drive_id(&self) -> DeviceId {
        self.inner.drive_id()
    }

    fn drive_offset(&self) -> u64 {
        self.inner.drive_offset()
    }

    fn fabric_path(&self) -> Option<super::nvmeof_dev::FabricPath> {
        self.inner.fabric_path()
    }

    fn fabric_paths(&self) -> Vec<super::nvmeof_dev::PathStats> {
        self.inner.fabric_paths()
    }

    fn capacity_bytes(&self) -> u64 {
        self.inner.capacity_bytes()
    }

    async fn refresh_capacity(&self) -> DriveResult<u64> {
        self.inner.refresh_capacity().await
    }

    fn block_size(&self) -> u32 {
        self.inner.block_size()
    }

    fn optimal_io_size(&self) -> u32 {
        self.inner.optimal_io_size()
    }

    fn write_grid(&self) -> u32 {
        self.inner.write_grid()
    }

    fn discard_granularity(&self) -> u32 {
        self.inner.discard_granularity()
    }

    fn device_type(&self) -> DriveType {
        self.inner.device_type()
    }

    fn rotational(&self) -> bool {
        self.inner.rotational()
    }

    // `direct_fd` stays `None`: I/O straight to the drive would go past the
    // checksums. So no ublk zero copy (#505) on a slab that has them.

    fn smart_status(&self) -> DriveResult<SmartData> {
        self.inner.smart_status()
    }

    fn media_errors(&self) -> u64 {
        self.inner.media_errors()
    }

    async fn read(&self, offset: u64, buf: &mut [u8]) -> DriveResult<usize> {
        self.read_summed(offset, buf, false).await
    }

    async fn read_uncached(&self, offset: u64, buf: &mut [u8]) -> DriveResult<usize> {
        self.read_summed(offset, buf, true).await
    }

    async fn write(&self, offset: u64, buf: &[u8]) -> DriveResult<usize> {
        self.write_summed(offset, buf, false).await
    }

    async fn write_fua(&self, offset: u64, buf: &[u8]) -> DriveResult<usize> {
        // The region is marked on disk, so the checksum need not be durable.
        self.write_summed(offset, buf, true).await
    }

    async fn flush(&self) -> DriveResult<()> {
        self.inner.flush().await
    }

    async fn discard(&self, offset: u64, len: u64) -> DriveResult<()> {
        for (at, n, region) in self.pieces(offset, len) {
            match region {
                Some(r) if self.state(r) != NONE => {
                    let Some((first, last)) = self.blocks_of(at, n) else { continue };
                    // Never finished: what a discarded block reads as is the
                    // drive's to say.
                    let _w = self.writing(first, last).await?;
                    self.inner.discard(at, n).await?;
                }
                _ => self.inner.discard(at, n).await?,
            }
        }
        Ok(())
    }

    async fn write_zeroes(&self, offset: u64, len: u64) -> DriveResult<()> {
        for (at, n, region) in self.pieces(offset, len) {
            if region.is_none() {
                self.inner.write_zeroes(at, n).await?;
                continue;
            }
            // Whole blocks by the drive's own zeroing, the edges written.
            let base = self.layout.data_offset;
            let first = (at - base).div_ceil(BLOCK);
            let end = (at + n - base) / BLOCK;
            if first >= end {
                write_exact(self, at, &vec![0u8; n as usize]).await?;
                continue;
            }
            let (head, tail) = (self.at(first) - at, at + n - self.at(end));
            if head > 0 {
                write_exact(self, at, &vec![0u8; head as usize]).await?;
            }
            if tail > 0 {
                write_exact(self, self.at(end), &vec![0u8; tail as usize]).await?;
            }
            let w = self.writing(first, end - 1).await?;
            self.inner.write_zeroes(self.at(first), (end - first) * BLOCK).await?;
            w.finish(|_| zero_sum());
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::drive::crashdev::CrashDevice;
    use crate::drive::slab::Slab;
    use crate::placement::topology::StorageTier;
    use crate::volume::extent::VolumeId;
    use rand::{Rng, SeedableRng};

    const SLOT: u64 = 16 * 1024;
    const SIZE: u64 = 8 << 20;

    async fn summed_slab(dev: &Arc<CrashDevice>) -> Slab {
        let mut s = Slab::format(dev.clone(), SLOT, StorageTier::Hot).await.unwrap();
        s.make_sums().await.unwrap();
        s
    }

    fn data(seed: u8, len: usize) -> Vec<u8> {
        (0..len).map(|i| (i as u8).wrapping_mul(37).wrapping_add(seed)).collect()
    }

    async fn flip(dev: &CrashDevice, at: u64) {
        let block = at / BLOCK * BLOCK;
        let mut b = vec![0u8; BLOCK as usize];
        dev.read(block, &mut b).await.unwrap();
        b[(at - block) as usize] ^= 0x10;
        dev.write(block, &b).await.unwrap();
    }

    #[tokio::test]
    async fn a_flipped_bit_is_an_error_until_the_block_is_written() {
        let raw = Arc::new(CrashDevice::new(SIZE));
        let slab = summed_slab(&raw).await;
        let dev = slab.device().clone();
        let at = slab.data_offset() + 40 * SLOT;
        let d = data(1, SLOT as usize);
        dev.write(at, &d).await.unwrap();
        let mut b = vec![0u8; SLOT as usize];
        dev.read(at, &mut b).await.unwrap();
        assert_eq!(b, d);

        flip(&raw, at + BLOCK + 9).await;
        let e = dev.read(at, &mut b).await.unwrap_err();
        assert!(matches!(e, DriveError::Checksum { offset, blocks: 1 } if offset == at + BLOCK), "{e}");
        assert!(!e.is_media_failure(), "a block, not the drive");
        let mut part = vec![0u8; 512];
        assert!(dev.read(at + BLOCK + 1024, &mut part).await.is_err(), "part of a bad block is bad");
        dev.read(at + 512, &mut part).await.unwrap();
        assert_eq!(part, d[512..1024], "part of a good one reads");

        // A write into part of the bad block does not make the rest good.
        dev.write(at + BLOCK + 1024, &[7u8; 512]).await.unwrap();
        assert!(dev.read(at + BLOCK, &mut part).await.is_err());
        dev.write(at + BLOCK, &d[..BLOCK as usize]).await.unwrap();
        dev.read(at + BLOCK, &mut b[..BLOCK as usize]).await.unwrap();
        assert_eq!(b[..BLOCK as usize], d[..BLOCK as usize]);
        // Nor does one into part of a good block lose it.
        dev.write(at + 512, &[9u8; 512]).await.unwrap();
        dev.read(at, &mut b[..BLOCK as usize]).await.unwrap();
        assert_eq!((b[511], b[512], b[1024]), (d[511], 9, d[1024]));
    }

    #[tokio::test]
    async fn zeroes_are_checked_and_discards_are_not() {
        let raw = Arc::new(CrashDevice::new(SIZE));
        let slab = summed_slab(&raw).await;
        let dev = slab.device().clone();
        let at = slab.data_offset() + 40 * SLOT;
        dev.write(at, &data(3, 2 * SLOT as usize)).await.unwrap();
        // Not on block boundaries: the edges keep their other bytes.
        dev.write_zeroes(at + 512, SLOT).await.unwrap();
        let mut b = vec![0u8; 2 * SLOT as usize];
        dev.read(at, &mut b).await.unwrap();
        assert!(b[512..512 + SLOT as usize].iter().all(|x| *x == 0));
        assert_eq!(b[511], data(3, 512)[511]);
        flip(&raw, at + BLOCK).await;
        assert!(dev.read(at, &mut b).await.is_err(), "a zeroed block is checked");
        dev.discard(at, 2 * SLOT).await.unwrap();
        dev.read(at, &mut b).await.unwrap();
        // What crosses into the data region is split, below it unchecked.
        let edge = slab.data_offset() - BLOCK;
        let mut both = vec![0u8; 2 * BLOCK as usize];
        dev.read(edge, &mut both).await.unwrap();
    }

    /// Clean stop, then a start: nothing to work out, everything checked.
    #[tokio::test]
    async fn checksums_survive_a_restart_and_their_slots_are_nobodys() {
        let raw = Arc::new(CrashDevice::new(SIZE));
        let mut slab = summed_slab(&raw).await;
        let vol = VolumeId(uuid::Uuid::new_v4());
        let slot = slab.allocate(vol, 0).await.unwrap();
        slab.write_slot(slot, 0, &data(5, SLOT as usize)).await.unwrap();
        slab.sync().await.unwrap();
        assert_eq!(slab.sums().unwrap().tidy(Duration::ZERO).await.unwrap(), 1);
        drop(slab);

        let slab = Slab::open(raw.clone()).await.unwrap();
        let s = slab.sums().expect("found by the header").clone();
        assert_eq!((s.stats().dirty_regions, s.stats().suspect_regions), (0, 0));
        assert_eq!(slab.allocated_slots(), 1);
        assert_eq!(slab.slots_in_use().await.unwrap().len(), 1, "only the volume's");
        let mut b = vec![0u8; SLOT as usize];
        slab.read_slot(slot, 0, &mut b).await.unwrap();
        assert_eq!(b, data(5, SLOT as usize));
        flip(&raw, slab.data_offset() + slot * SLOT).await;
        assert!(slab.read_slot(slot, 0, &mut b).await.is_err(), "checked against what was kept");
    }

    /// An engine from before the checksums frees their slots. Whatever it
    /// wrote since, the next start uses none of them.
    #[tokio::test]
    async fn checksums_an_older_engine_ran_over_are_not_used() {
        let raw = Arc::new(CrashDevice::new(SIZE));
        let mut slab = summed_slab(&raw).await;
        let vol = VolumeId(uuid::Uuid::new_v4());
        let slot = slab.allocate(vol, 0).await.unwrap();
        slab.write_slot(slot, 0, &data(5, SLOT as usize)).await.unwrap();
        slab.sync().await.unwrap();
        slab.sums().unwrap().tidy(Duration::ZERO).await.unwrap();
        let one = slab.sums().unwrap().layout().runs[0].0 + 1;
        slab.free(one).await.unwrap();
        slab.sync().await.unwrap();
        raw.write(slab.data_offset() + slot * SLOT, &data(6, SLOT as usize)).await.unwrap();

        let mut slab = Slab::open(raw.clone()).await.unwrap();
        assert!(slab.sums().is_none());
        let mut b = vec![0u8; SLOT as usize];
        slab.read_slot(slot, 0, &mut b).await.unwrap();
        assert_eq!(b, data(6, SLOT as usize));
        slab.prepare_sums().await;
        let mut again = Slab::open(raw.clone()).await.unwrap();
        again.make_sums().await.expect("made again");
        assert!(Slab::open(raw).await.unwrap().sums().is_some());
    }

    #[tokio::test]
    async fn a_slab_without_room_gets_none_and_keeps_its_slots() {
        let raw = Arc::new(CrashDevice::new(SIZE));
        let mut slab = Slab::format(raw, SLOT, StorageTier::Hot).await.unwrap();
        let vol = VolumeId(uuid::Uuid::new_v4());
        let mut n = 0;
        while slab.free_slots() > 8 {
            slab.allocate(vol, n).await.unwrap();
            n += 1;
        }
        assert!(slab.make_sums().await.unwrap_err().to_string().contains("are free"));
        assert_eq!((slab.free_slots(), slab.allocated_slots()), (8, n));
    }

    /// Whatever a power cut keeps, no good block reads as a bad one, what
    /// was flushed is there, and a region worked out again checks.
    #[tokio::test]
    async fn no_power_cut_makes_a_good_block_look_bad() {
        for seed in 0..40u64 {
            let mut rng = rand::rngs::StdRng::seed_from_u64(seed);
            let raw = Arc::new(CrashDevice::new(SIZE));
            let slab = summed_slab(&raw).await;
            let dev = slab.device().clone();
            let base = slab.data_offset() + 40 * SLOT;
            let blocks = 200u64;
            // What each block held at the last flush, and since.
            let mut flushed = vec![0u8; blocks as usize];
            let mut since: Vec<Vec<u8>> = vec![Vec::new(); blocks as usize];
            dev.write(base, &vec![0u8; (blocks * BLOCK) as usize]).await.unwrap();
            dev.flush().await.unwrap();
            for _ in 0..rng.gen_range(1..120) {
                let (b, v) = (rng.gen_range(0..blocks), rng.gen::<u8>());
                let d = vec![v; BLOCK as usize];
                match rng.gen_range(0..10) {
                    0 => {
                        dev.flush().await.unwrap();
                        for (f, s) in flushed.iter_mut().zip(&mut since) {
                            if let Some(v) = s.last() {
                                *f = *v;
                            }
                            s.clear();
                        }
                    }
                    1 => {
                        slab.sums().unwrap().tidy(Duration::ZERO).await.unwrap();
                    }
                    2 => {
                        dev.write_fua(base + b * BLOCK, &d).await.unwrap();
                        flushed[b as usize] = v;
                        since[b as usize].clear();
                    }
                    _ => {
                        dev.write(base + b * BLOCK, &d).await.unwrap();
                        since[b as usize].push(v);
                    }
                }
            }
            let after = Arc::new(raw.crash(seed, 0.5));
            let slab = Slab::open(after.clone()).await.unwrap();
            let sums = slab.sums().expect("still whole").clone();
            for round in 0..2 {
                for b in 0..blocks {
                    let mut d = vec![0u8; BLOCK as usize];
                    slab.device().read(base + b * BLOCK, &mut d).await
                        .unwrap_or_else(|e| panic!("seed {seed} round {round} block {b}: {e}"));
                    assert!(
                        d[0] == flushed[b as usize] || since[b as usize].contains(&d[0]),
                        "seed {seed} block {b}: {} is neither flushed nor written since", d[0]
                    );
                }
                while sums.settle().await.unwrap() {}
                assert_eq!(sums.stats().suspect_regions, 0);
            }
            sums.tidy(Duration::ZERO).await.unwrap();
            flip(&after, base + 3 * BLOCK).await;
            let mut d = vec![0u8; BLOCK as usize];
            assert!(slab.device().read(base + 3 * BLOCK, &mut d).await.is_err(), "worked out again, so checked");
            let e = Slab::open(after).await.unwrap().device().read(base + 3 * BLOCK, &mut d).await;
            assert!(e.is_err(), "and kept");
        }
    }

    /// Writers and readers of the same blocks at once: a reader sees one
    /// write or the other, never a mismatch.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn racing_reads_and_writes_never_mismatch() {
        let raw = Arc::new(CrashDevice::new(SIZE));
        let slab = summed_slab(&raw).await;
        let base = slab.data_offset() + 40 * SLOT;
        let mut tasks = Vec::new();
        for t in 0..6u8 {
            let dev = slab.device().clone();
            let sums = slab.sums().unwrap().clone();
            tasks.push(tokio::spawn(async move {
                for i in 0..400u64 {
                    let at = base + (i * 7 + t as u64) % 8 * BLOCK;
                    if t < 3 {
                        dev.write(at, &vec![t * 50 + i as u8 % 50; 2 * BLOCK as usize]).await.unwrap();
                    } else {
                        let mut b = vec![0u8; 3 * BLOCK as usize];
                        dev.read(at, &mut b).await.unwrap();
                    }
                    if i % 50 == 0 {
                        sums.tidy(Duration::ZERO).await.unwrap();
                    }
                }
            }));
        }
        for t in tasks {
            t.await.unwrap();
        }
        assert_eq!(slab.sums().unwrap().stats().mismatches, 0);
    }

    /// More pages than the cache holds: written out, read back, and right.
    #[tokio::test]
    async fn a_small_cache_loses_nothing() {
        let raw = Arc::new(CrashDevice::new(48 << 20));
        let slab = summed_slab(&raw).await;
        let sums = slab.sums().unwrap();
        lock(&sums.cache).cap = 2;
        let base = slab.data_offset() + 40 * SLOT;
        let step = 1 << 20;
        for i in 0..40u64 {
            slab.device().write(base + i * step, &data(i as u8, BLOCK as usize)).await.unwrap();
        }
        assert!(sums.stats().cached_bytes < 11 * PAGE, "{:?}", sums.stats());
        for i in 0..40u64 {
            let mut b = vec![0u8; BLOCK as usize];
            slab.device().read(base + i * step, &mut b).await.unwrap();
            assert_eq!(b, data(i as u8, BLOCK as usize));
            assert_eq!(sums.expected(base + i * step).await, Some(sum(&b)), "block {i}");
        }
    }

    /// Random writes over more than the cache covers write about a page of
    /// checksums each. (All of the cache was written for every few misses.)
    #[tokio::test]
    async fn a_miss_writes_a_page_and_not_the_cache() {
        const PAGES: u64 = 30;
        let raw = Arc::new(CrashDevice::new((PAGES + 2) * PER_PAGE * BLOCK));
        let slab = summed_slab(&raw).await;
        let sums = slab.sums().unwrap();
        lock(&sums.cache).cap = 8;
        let base = slab.data_offset() + 40 * SLOT;
        let block = data(3, BLOCK as usize);
        // Every region marked first: a mark flushes, and the count starts over.
        for i in 0..PAGES {
            slab.device().write(base + i * PER_PAGE * BLOCK, &block).await.unwrap();
        }
        let (before, flushes) = (raw.cached_writes(), raw.flushes());
        for i in 0..PAGES * 2 {
            slab.device().write(base + i * 7 % PAGES * PER_PAGE * BLOCK, &block).await.unwrap();
        }
        assert_eq!(raw.flushes(), flushes);
        let pages = (raw.cached_writes() - before) as u64 - PAGES * 2;
        assert!(pages <= PAGES * 3, "{pages} writes of checksums for {} writes of data", PAGES * 2);
        assert!(sums.stats().cached_bytes <= 11 * PAGE, "{:?}", sums.stats());
    }

    /// A drive whose writes of checksum pages wait while `held` says so.
    struct Stuck {
        dev: Arc<CrashDevice>,
        pages: std::sync::OnceLock<std::ops::Range<u64>>,
        held: tokio::sync::watch::Sender<bool>,
        waiting: AtomicU64,
    }

    #[async_trait]
    impl BlockDevice for Stuck {
        fn id(&self) -> &DeviceId { self.dev.id() }
        fn capacity_bytes(&self) -> u64 { self.dev.capacity_bytes() }
        fn block_size(&self) -> u32 { self.dev.block_size() }
        fn optimal_io_size(&self) -> u32 { self.dev.optimal_io_size() }
        fn device_type(&self) -> DriveType { self.dev.device_type() }
        async fn read(&self, offset: u64, buf: &mut [u8]) -> DriveResult<usize> {
            self.dev.read(offset, buf).await
        }
        async fn write(&self, offset: u64, buf: &[u8]) -> DriveResult<usize> {
            if self.pages.get().is_some_and(|p| p.contains(&offset)) {
                self.waiting.fetch_add(1, Ordering::SeqCst);
                self.held.subscribe().wait_for(|h| !h).await.unwrap();
            }
            self.dev.write(offset, buf).await
        }
        async fn flush(&self) -> DriveResult<()> { self.dev.flush().await }
        async fn discard(&self, offset: u64, len: u64) -> DriveResult<()> {
            self.dev.discard(offset, len).await
        }
    }

    /// A caller that goes away while checksums are written for it leaves none
    /// of them called written that is not.
    #[tokio::test]
    async fn a_caller_that_goes_away_loses_no_checksum() {
        let dev = Arc::new(Stuck {
            dev: Arc::new(CrashDevice::new(48 << 20)),
            pages: Default::default(),
            held: tokio::sync::watch::channel(false).0,
            waiting: 0.into(),
        });
        let mut slab = Slab::format(dev.clone(), SLOT, StorageTier::Hot).await.unwrap();
        slab.make_sums().await.unwrap();
        let sums = slab.sums().unwrap().clone();
        lock(&sums.cache).cap = 2;
        let l = sums.layout().clone();
        assert_eq!(l.runs.len(), 1, "the pages are in one piece");
        let first = l.phys(l.page_at(0)).unwrap().0;
        dev.pages.set(first..first + (l.slots() - 1) * SLOT).unwrap();
        let at = |i: u64| slab.data_offset() + 40 * SLOT + i * PER_PAGE * BLOCK;
        for i in 0..8 {
            slab.device().write(at(i), &data(1, BLOCK as usize)).await.unwrap();
        }
        dev.held.send_replace(true);
        dev.waiting.store(0, Ordering::SeqCst);
        for i in 0..8 {
            let one = slab.device().clone();
            let (to, new) = (at(i), data(2 + i as u8, BLOCK as usize));
            let task = tokio::spawn(async move { one.write(to, &new).await });
            for _ in 0..200 {
                if task.is_finished() || dev.waiting.load(Ordering::SeqCst) > 0 {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
            task.abort();
            let _ = task.await;
        }
        assert!(dev.waiting.load(Ordering::SeqCst) > 0, "no write of checksums was waited for");
        dev.held.send_replace(false);
        // Every page out of the cache and in again, twice.
        for i in (0..8).chain(0..8) {
            let mut b = vec![0u8; BLOCK as usize];
            slab.device().read(at(i), &mut b).await.unwrap();
            let known = sums.expected(at(i)).await;
            assert!(known.is_none_or(|k| k == sum(&b)), "block {i}: {known:?}");
        }
        assert_eq!(sums.stats().mismatches, 0);
        assert_eq!(sums.stats().bad_pages, 0);
    }

    /// A page of checksums that rots makes nothing look bad.
    #[tokio::test]
    async fn a_bad_page_of_checksums_is_not_bad_data() {
        let raw = Arc::new(CrashDevice::new(SIZE));
        let slab = summed_slab(&raw).await;
        let at = slab.data_offset() + 40 * SLOT;
        slab.device().write(at, &data(1, BLOCK as usize)).await.unwrap();
        slab.sums().unwrap().tidy(Duration::ZERO).await.unwrap();
        let l = slab.sums().unwrap().layout().clone();
        let page = (at - l.data_offset) / BLOCK / PER_PAGE;
        flip(&raw, l.phys(l.page_at(page)).unwrap().0 + 100).await;
        let slab = Slab::open(raw).await.unwrap();
        let mut b = vec![0u8; BLOCK as usize];
        slab.device().read(at, &mut b).await.unwrap();
        assert_eq!(b, data(1, BLOCK as usize));
        assert_eq!(slab.sums().unwrap().stats().bad_pages, 1);
    }
}
