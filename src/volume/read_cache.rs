//! A content read cache below the clones (#673; owner, 2026-11-18: "Do we
//! need a read cache as well?").
//!
//! The kernel's page cache keeps a mounted filesystem's reads per volume, so
//! per clone: ten containers from one golden hold ten copies of the same
//! blocks, and O_DIRECT readers (VMs, the NVMe/TCP export) get nothing. This
//! cache is keyed by **where the bytes are** — a slab, a slot, a 64 KiB chunk
//! of it — so every clone that shares a golden's slot reads the one copy:
//!
//! - **what is cached**: a read of a sealed volume, or of an extent a clone
//!   shares with another volume (`ref_count > 1`). A volume's own private
//!   extents are not (no read amplification for a VM's random I/O, and no RAM
//!   for data only it reads). A read fills the whole chunk it falls in, so a
//!   golden's sequential reads (a build's read-back, a seal's check, the
//!   boot's read-ahead, #484) are served from RAM after the first;
//! - **never stale**: a slot's bytes change only when it is allocated again
//!   (a shared or sealed slot is never written in place: a clone's write
//!   copies it first) or written in place by its own volume. Both forget the
//!   slot: the slab's allocation (`Slab::take_slot`) and the volume's leg
//!   write (before and after the write). A read in flight while that happens
//!   does not put what it read in: each slot has a generation, taken before
//!   the read and compared when it is put;
//! - **sized** from the node's memory: `[read_cache] percent` of it (default
//!   25 %, none under [`MIN_MEMORY`]), or `max_bytes`; evicted by a clock
//!   (a slot read again since the hand last passed stays);
//! - **dropped under memory pressure**: while the node's available memory is
//!   under [`LOW_PERCENT`] of its total, the budget is halved each
//!   [`TICK`] (to nothing at worst), and grows back once it is over
//!   [`OK_PERCENT`]. The node engine is OOM-exempt and locks its memory
//!   (#685), so the cache gives way rather than the node's pods.
//!
//! Health's `read_cache` and `/metrics` (`stormblock_read_cache_*`) say its
//! size, budget, hits, misses, hit ratio and the bytes it served.

use std::collections::{HashMap, VecDeque};
use std::hash::{Hash, Hasher};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::drive::slab::SlabId;

/// The unit read and kept.
pub const CHUNK: u64 = 64 << 10;
/// How far a miss reads ahead in its slot (#579): this chunk and the next
/// ones not held, to the slot's end, at most this many bytes in one read. A
/// guest's grub reads its kernel and initrd through a clone in small
/// sequential requests; on a spinning disk each was a seek (5.35 s on the
/// Dell against 1.10 s on pve, stormvm#111).
pub const READ_AHEAD: u64 = 1 << 20;
/// A node with less memory caches nothing unless `max_bytes` says so.
pub const MIN_MEMORY: u64 = 8 << 30;
/// Under this much of its memory available, the node is short of it.
pub const LOW_PERCENT: u64 = 10;
/// Over this much, the cache may grow back.
pub const OK_PERCENT: u64 = 25;
/// How often memory is looked at and the gauges set.
pub const TICK: Duration = Duration::from_secs(5);

const SHARDS: usize = 16;
const GENS: usize = 1 << 14;

/// `[read_cache]`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct ReadCacheConfig {
    /// Percent of the node's memory (default 25; 0 turns it off).
    pub percent: Option<u64>,
    /// A size in bytes, over `percent`.
    pub max_bytes: Option<u64>,
}

/// The budget `c` gives on a node with `mem_total` bytes of memory.
pub fn budget_for(c: &ReadCacheConfig, mem_total: u64) -> u64 {
    if let Some(b) = c.max_bytes {
        return b;
    }
    let pct = c.percent.unwrap_or(25).min(90);
    if c.percent.is_none() && mem_total < MIN_MEMORY {
        return 0;
    }
    (mem_total as u128 * pct as u128 / 100) as u64
}

/// The budget after one look at memory: halved while short, grown back
/// (by a quarter of the configured one) once there is room, never over it.
pub fn under_pressure(now: u64, configured: u64, mem_total: u64, mem_available: u64) -> u64 {
    if mem_total == 0 {
        return now;
    }
    let pct = mem_available.saturating_mul(100) / mem_total;
    if pct < LOW_PERCENT {
        now / 2
    } else if pct > OK_PERCENT {
        now.saturating_add(configured / 4).min(configured)
    } else {
        now
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
struct SlotKey {
    slab: SlabId,
    slot: u64,
}

struct SlotEntry {
    chunks: HashMap<u32, Arc<[u8]>>,
    bytes: u64,
    referenced: bool,
}

#[derive(Default)]
struct Shard {
    map: HashMap<SlotKey, SlotEntry>,
    clock: VecDeque<SlotKey>,
    bytes: u64,
}

impl Shard {
    fn remove(&mut self, k: &SlotKey) -> u64 {
        match self.map.remove(k) {
            Some(e) => {
                self.bytes -= e.bytes;
                e.bytes
            }
            None => 0,
        }
    }

    /// Down to `budget`, the clock's way. What it let go.
    fn evict_to(&mut self, budget: u64) -> u64 {
        let mut gone = 0;
        let mut spins = self.clock.len() * 2 + 1;
        while self.bytes > budget && spins > 0 {
            spins -= 1;
            let Some(k) = self.clock.pop_front() else { break };
            match self.map.get_mut(&k) {
                Some(e) if e.referenced => {
                    e.referenced = false;
                    self.clock.push_back(k);
                }
                Some(_) => gone += self.remove(&k),
                None => {}
            }
        }
        // Keys of slots already forgotten, past twice what is held.
        if self.clock.len() > self.map.len() * 2 + 1024 {
            let map = &self.map;
            self.clock.retain(|k| map.contains_key(k));
        }
        gone
    }
}

/// What health and `/metrics` say.
#[derive(Debug, Clone, Default, Serialize, PartialEq)]
pub struct Stats {
    pub budget_bytes: u64,
    pub configured_bytes: u64,
    pub bytes: u64,
    pub slots: u64,
    pub hits: u64,
    pub misses: u64,
    /// Hits over reads, 0 with none.
    pub hit_ratio: f64,
    pub bytes_served: u64,
    pub evicted_bytes: u64,
    /// The times the budget was cut for the node's memory.
    pub shrunk_for_memory: u64,
}

/// The cache.
pub struct ReadCache {
    shards: Vec<Mutex<Shard>>,
    gens: Box<[AtomicU64]>,
    budget: AtomicU64,
    configured: AtomicU64,
    hits: AtomicU64,
    misses: AtomicU64,
    served: AtomicU64,
    evicted: AtomicU64,
    shrunk: AtomicU64,
}

fn hash_of(k: &SlotKey) -> u64 {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    k.hash(&mut h);
    h.finish()
}

impl ReadCache {
    /// An empty cache with no budget: nothing is kept until [`resize`](Self::resize).
    pub fn new() -> ReadCache {
        ReadCache {
            shards: (0..SHARDS).map(|_| Mutex::new(Shard::default())).collect(),
            gens: (0..GENS).map(|_| AtomicU64::new(0)).collect(),
            budget: AtomicU64::new(0),
            configured: AtomicU64::new(0),
            hits: AtomicU64::new(0),
            misses: AtomicU64::new(0),
            served: AtomicU64::new(0),
            evicted: AtomicU64::new(0),
            shrunk: AtomicU64::new(0),
        }
    }

    fn shard(&self, k: &SlotKey) -> std::sync::MutexGuard<'_, Shard> {
        self.shards[(hash_of(k) as usize) % SHARDS].lock().unwrap_or_else(|e| e.into_inner())
    }

    fn gen(&self, k: &SlotKey) -> &AtomicU64 {
        &self.gens[((hash_of(k) >> 8) as usize) % GENS]
    }

    /// Whether anything is kept.
    pub fn enabled(&self) -> bool {
        self.budget.load(Ordering::Relaxed) > 0
    }

    /// The configured budget, set at start.
    pub fn configure(&self, bytes: u64) {
        self.configured.store(bytes, Ordering::Relaxed);
        self.resize(bytes);
    }

    /// The budget now; what is over it is let go at once.
    pub fn resize(&self, bytes: u64) {
        self.budget.store(bytes, Ordering::Relaxed);
        let per = bytes / SHARDS as u64;
        for s in &self.shards {
            let gone = s.lock().unwrap_or_else(|e| e.into_inner()).evict_to(per);
            self.evicted.fetch_add(gone, Ordering::Relaxed);
        }
    }

    /// A slot's generation: taken before a read, given back to [`put`](Self::put).
    pub fn generation(&self, slab: SlabId, slot: u64) -> u64 {
        self.gen(&SlotKey { slab, slot }).load(Ordering::Acquire)
    }

    /// The slot's bytes are changing, or it belongs to someone else now:
    /// what is kept of it goes, and a read in flight keeps nothing.
    pub fn forget(&self, slab: SlabId, slot: u64) {
        let k = SlotKey { slab, slot };
        self.gen(&k).fetch_add(1, Ordering::AcqRel);
        // A cache never sized holds nothing: no lock on the write path.
        if self.configured.load(Ordering::Relaxed) == 0 {
            return;
        }
        self.shard(&k).remove(&k);
    }

    /// A chunk, if it is kept.
    pub fn get(&self, slab: SlabId, slot: u64, chunk: u32) -> Option<Arc<[u8]>> {
        let k = SlotKey { slab, slot };
        let mut s = self.shard(&k);
        let e = s.map.get_mut(&k)?;
        let d = e.chunks.get(&chunk)?.clone();
        e.referenced = true;
        Some(d)
    }

    /// Whether a chunk is held, without counting it as used (#579: where a
    /// read-ahead stops).
    pub fn holds(&self, slab: SlabId, slot: u64, chunk: u32) -> bool {
        let k = SlotKey { slab, slot };
        self.shard(&k).map.get(&k).is_some_and(|e| e.chunks.contains_key(&chunk))
    }

    /// Keep a chunk read at generation `gen` (none if the slot moved on).
    pub fn put(&self, slab: SlabId, slot: u64, chunk: u32, data: Arc<[u8]>, gen: u64) {
        let budget = self.budget.load(Ordering::Relaxed);
        if budget == 0 {
            return;
        }
        let k = SlotKey { slab, slot };
        let mut guard = self.shard(&k);
        // Compared under the shard's lock: a forget after this point
        // removes what is put now.
        if self.gen(&k).load(Ordering::Acquire) != gen {
            return;
        }
        let s: &mut Shard = &mut guard;
        let n = data.len() as u64;
        let fresh = !s.map.contains_key(&k);
        let e = s.map.entry(k).or_insert_with(|| SlotEntry { chunks: HashMap::new(), bytes: 0, referenced: false });
        let old = e.chunks.insert(chunk, data).map(|o| o.len() as u64).unwrap_or(0);
        e.bytes = e.bytes - old + n;
        s.bytes = s.bytes - old + n;
        if fresh {
            s.clock.push_back(k);
        }
        let gone = s.evict_to(budget / SHARDS as u64);
        drop(guard);
        self.evicted.fetch_add(gone, Ordering::Relaxed);
    }

    pub fn hit(&self, n: u64) {
        self.hits.fetch_add(1, Ordering::Relaxed);
        self.served.fetch_add(n, Ordering::Relaxed);
    }

    pub fn miss(&self) {
        self.misses.fetch_add(1, Ordering::Relaxed);
    }

    pub fn stats(&self) -> Stats {
        let (mut bytes, mut slots) = (0, 0);
        for s in &self.shards {
            let s = s.lock().unwrap_or_else(|e| e.into_inner());
            bytes += s.bytes;
            slots += s.map.len() as u64;
        }
        let hits = self.hits.load(Ordering::Relaxed);
        let misses = self.misses.load(Ordering::Relaxed);
        Stats {
            budget_bytes: self.budget.load(Ordering::Relaxed),
            configured_bytes: self.configured.load(Ordering::Relaxed),
            bytes,
            slots,
            hits,
            misses,
            hit_ratio: if hits + misses == 0 { 0.0 } else { hits as f64 / (hits + misses) as f64 },
            bytes_served: self.served.load(Ordering::Relaxed),
            evicted_bytes: self.evicted.load(Ordering::Relaxed),
            shrunk_for_memory: self.shrunk.load(Ordering::Relaxed),
        }
    }

    /// One look at the node's memory.
    pub fn tick(&self, mem_total: u64, mem_available: u64) {
        let now = self.budget.load(Ordering::Relaxed);
        let next = under_pressure(now, self.configured.load(Ordering::Relaxed), mem_total, mem_available);
        if next < now {
            self.shrunk.fetch_add(1, Ordering::Relaxed);
            tracing::warn!(
                "read cache: the node has {} MiB of {} MiB available: its budget {} MiB -> {} MiB (#673)",
                mem_available >> 20,
                mem_total >> 20,
                now >> 20,
                next >> 20
            );
        }
        if next != now {
            self.resize(next);
        }
    }
}

impl Default for ReadCache {
    fn default() -> Self {
        Self::new()
    }
}

static CACHE: OnceLock<ReadCache> = OnceLock::new();

/// The engine's cache (empty and off until [`start`]).
pub fn global() -> &'static ReadCache {
    CACHE.get_or_init(ReadCache::new)
}

/// `MemTotal` and `MemAvailable` from `/proc/meminfo`, in bytes.
pub fn meminfo(text: &str) -> (u64, u64) {
    let kb = |key: &str| {
        text.lines()
            .find_map(|l| l.strip_prefix(key))
            .and_then(|r| r.trim().trim_end_matches("kB").trim().parse::<u64>().ok())
            .unwrap_or(0)
            * 1024
    };
    (kb("MemTotal:"), kb("MemAvailable:"))
}

/// Size the cache from `c` and the node's memory, and look at memory every
/// [`TICK`] for as long as the engine runs.
pub fn start(c: &ReadCacheConfig) {
    let (total, _) = meminfo(&std::fs::read_to_string("/proc/meminfo").unwrap_or_default());
    let budget = budget_for(c, total);
    global().configure(budget);
    tracing::info!("read cache: {} MiB of the node's {} MiB (#673)", budget >> 20, total >> 20);
    if budget == 0 {
        return;
    }
    let Ok(rt) = tokio::runtime::Handle::try_current() else { return };
    rt.spawn(async {
        loop {
            tokio::time::sleep(TICK).await;
            let (t, a) = meminfo(&std::fs::read_to_string("/proc/meminfo").unwrap_or_default());
            let c = global();
            c.tick(t, a);
            publish(&c.stats());
        }
    });
}

fn publish(s: &Stats) {
    metrics::gauge!("stormblock_read_cache_bytes").set(s.bytes as f64);
    metrics::gauge!("stormblock_read_cache_budget_bytes").set(s.budget_bytes as f64);
    metrics::gauge!("stormblock_read_cache_hit_ratio").set(s.hit_ratio);
    metrics::counter!("stormblock_read_cache_hits_total").absolute(s.hits);
    metrics::counter!("stormblock_read_cache_misses_total").absolute(s.misses);
    metrics::counter!("stormblock_read_cache_served_bytes_total").absolute(s.bytes_served);
}

/// Health's `read_cache`, `None` while it is off and has served nothing.
pub fn health() -> Option<Stats> {
    let s = global().stats();
    (s.configured_bytes > 0 || s.hits > 0).then_some(s)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn slab(n: u8) -> SlabId {
        SlabId(uuid::Uuid::from_bytes([n; 16]))
    }

    fn bytes(b: u8, n: usize) -> Arc<[u8]> {
        vec![b; n].into()
    }

    /// #673: a chunk put is got back; a forget of its slot drops it, and a
    /// read taken before the forget puts nothing.
    #[test]
    fn a_slot_forgotten_is_never_served_again() {
        let c = ReadCache::new();
        c.configure(64 << 20);
        let g = c.generation(slab(1), 7);
        c.put(slab(1), 7, 0, bytes(0xAA, 4096), g);
        assert_eq!(c.get(slab(1), 7, 0).unwrap()[0], 0xAA);
        assert!(c.get(slab(1), 7, 1).is_none());
        assert!(c.get(slab(2), 7, 0).is_none(), "another slab's slot 7");

        // A read begun before a write: what it read is not kept.
        let before = c.generation(slab(1), 7);
        c.forget(slab(1), 7);
        assert!(c.get(slab(1), 7, 0).is_none());
        c.put(slab(1), 7, 0, bytes(0xBB, 4096), before);
        assert!(c.get(slab(1), 7, 0).is_none(), "a read across a forget keeps nothing");
        let after = c.generation(slab(1), 7);
        c.put(slab(1), 7, 0, bytes(0xCC, 4096), after);
        assert_eq!(c.get(slab(1), 7, 0).unwrap()[0], 0xCC);
    }

    /// Off (no budget): nothing kept.
    #[test]
    fn with_no_budget_nothing_is_kept() {
        let c = ReadCache::new();
        let g = c.generation(slab(1), 1);
        c.put(slab(1), 1, 0, bytes(1, 4096), g);
        assert!(c.get(slab(1), 1, 0).is_none());
        assert!(!c.enabled());
    }

    /// The clock: over budget, a slot read again since the hand passed
    /// stays and one not read goes.
    #[test]
    fn eviction_keeps_what_is_read_again() {
        let c = ReadCache::new();
        // 16 shards: room for about two 64 KiB slots in each.
        c.configure(SHARDS as u64 * 2 * CHUNK);
        for slot in 0..200u64 {
            let g = c.generation(slab(3), slot);
            c.put(slab(3), slot, 0, bytes(slot as u8, CHUNK as usize), g);
            // Slot 0 is read between every put.
            let _ = c.get(slab(3), 0, 0);
        }
        let s = c.stats();
        assert!(s.bytes <= s.budget_bytes, "{s:?}");
        assert!(s.evicted_bytes > 0);
        assert!(c.get(slab(3), 0, 0).is_some(), "the slot read again stayed");
        c.resize(0);
        assert_eq!(c.stats().bytes, 0, "a budget of nothing lets everything go");
    }

    #[test]
    fn the_budget_follows_memory_and_settings() {
        let d = ReadCacheConfig::default();
        assert_eq!(budget_for(&d, 128 << 30), 32 << 30, "a quarter of a blade's 128 GiB");
        assert_eq!(budget_for(&d, 4 << 30), 0, "a small node keeps nothing by default");
        let p = ReadCacheConfig { percent: Some(10), max_bytes: None };
        assert_eq!(budget_for(&p, 4 << 30), (4u64 << 30) / 10, "asked for, it is given");
        let off = ReadCacheConfig { percent: Some(0), max_bytes: None };
        assert_eq!(budget_for(&off, 128 << 30), 0);
        let m = ReadCacheConfig { percent: None, max_bytes: Some(1 << 30) };
        assert_eq!(budget_for(&m, 2 << 30), 1 << 30);

        let gib = 1u64 << 30;
        assert_eq!(under_pressure(8 * gib, 8 * gib, 32 * gib, gib), 4 * gib, "short of memory: halved");
        assert_eq!(under_pressure(4 * gib, 8 * gib, 32 * gib, 5 * gib), 4 * gib, "between: kept");
        assert_eq!(under_pressure(4 * gib, 8 * gib, 32 * gib, 16 * gib), 6 * gib, "room: grows back by a quarter");
        assert_eq!(under_pressure(8 * gib, 8 * gib, 32 * gib, 16 * gib), 8 * gib, "never past what was set");

        let c = ReadCache::new();
        c.configure(8 * gib);
        c.tick(32 * gib, gib);
        assert_eq!(c.stats().budget_bytes, 4 * gib);
        assert_eq!(c.stats().shrunk_for_memory, 1);
    }

    #[test]
    fn meminfo_is_read_in_bytes() {
        let t = "MemTotal:       32768000 kB\nMemFree:  100 kB\nMemAvailable:   1024000 kB\n";
        assert_eq!(meminfo(t), (32768000 * 1024, 1024000 * 1024));
        assert_eq!(meminfo(""), (0, 0));
    }

    /// Hits, misses and the ratio.
    #[test]
    fn the_hit_ratio_is_hits_over_reads() {
        let c = ReadCache::new();
        assert_eq!(c.stats().hit_ratio, 0.0);
        c.miss();
        for _ in 0..9 {
            c.hit(4096);
        }
        let s = c.stats();
        assert_eq!((s.hits, s.misses, s.bytes_served), (9, 1, 9 * 4096));
        assert!((s.hit_ratio - 0.9).abs() < 1e-9);
    }
}
