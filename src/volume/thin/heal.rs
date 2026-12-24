//! One bad block of one leg, put right (#869).
//!
//! A leg whose read fails on a checksum, or that the drive cannot read at
//! all (a medium error, a T10 PI check), has one bad place, not a dead drive.
//! It is read a block at a time, and what does not read is written again
//! from another leg of the mirror, or from the rest of the stripe, then read
//! back. The slab is marked failed only when that does not work.
//!
//! What may be written:
//! - A block whose checksum says what it was: the bytes that match it, on a
//!   sealed volume too, since they are the bytes that were sealed (#828).
//! - A mirror's block no copy matches: another leg's good copy, unless the
//!   volume is sealed.
//! - A data block of a stripe only as its checksum says. When the parity
//!   gives anything else, the parity is not this data's: nothing is written
//!   and the read fails.
//! - A parity block: computed again from data blocks that all read.

use super::*;
use crate::drive::sums::{sum, Summed, BLOCK};

/// Blocks a slab may have written again after read *errors* for one volume,
/// since the engine started, before the drive itself is the problem.
const MAX_READ_ERRORS: u32 = 32;

/// What healing did.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Healed {
    /// Blocks that did not read, or read wrong.
    pub bad: u64,
    pub healed: u64,
    /// Blocks nothing could say the content of.
    pub lost: u64,
}

impl Healed {
    pub(super) fn add(&mut self, o: Healed) {
        self.bad += o.bad;
        self.healed += o.healed;
        self.lost += o.lost;
    }
}

/// Where the right bytes of a bad block come from.
pub(super) enum Source {
    /// The extent's other legs.
    Mirror(Vec<Leg>),
    Stripe(Arc<StripeLegs>, Target),
}

/// A stripe's slots: `None` for a member that is not mapped (zeros).
pub(super) struct StripeLegs {
    pub members: Vec<Option<Leg>>,
    pub parity: Vec<Leg>,
}

#[derive(Clone, Copy, PartialEq)]
pub(super) enum Target {
    Member(usize),
    Parity(usize),
}

impl ThinVolumeHandle {
    /// Whether a leg's read error is about the blocks read, on a volume that
    /// has them elsewhere: healed, rather than the slab marked failed.
    pub(super) fn is_healable(&self, e: &DriveError) -> bool {
        !self.redundancy().is_none()
            && match e {
                DriveError::Checksum { .. } => true,
                DriveError::Io(_) => e.is_media_failure() && !e.is_transport(),
                _ => false,
            }
    }

    /// The checksums under a leg and where its slot begins there.
    pub(super) async fn leg_sums(&self, leg: Leg) -> Option<(Arc<Summed>, u64)> {
        let reg = self.registry.read().await;
        let slab = reg.get(&leg.slab_id)?;
        let sums = slab.sums()?.clone();
        let (_, at) = slab.slot_device_and_offset(leg.slot_idx, 0).ok()?;
        Some((sums, at))
    }

    /// Heal a mirrored extent: every leg read, every bad block put right.
    pub(super) async fn heal_extent(&self, vext: u64) -> Healed {
        let _e = self.shard(vext).lock().await;
        let (loc, _held) = self.fenced_lookup(vext).await;
        let mut out = Healed::default();
        let Some(loc) = loc else { return out };
        let legs = self.usable_legs(&loc, vext);
        for leg in &legs {
            let others = legs.iter().copied().filter(|l| l != leg).collect();
            out.add(self.heal_leg(*leg, &Source::Mirror(others)).await);
        }
        out
    }

    pub(super) async fn stripe_legs(&self, stripe: u64, width: usize) -> Arc<StripeLegs> {
        let gem = self.gem.read().await;
        Arc::new(StripeLegs {
            members: (stripe * width as u64..(stripe + 1) * width as u64)
                .map(|v| gem.lookup(self.id, v).map(|l| l.primary()))
                .collect(),
            parity: gem.lookup_parity(self.id, stripe).map(|g| g.legs.clone()).unwrap_or_default(),
        })
    }

    /// Heal a stripe, data and parity. The caller holds the stripe's lock
    /// and its fence.
    pub(super) async fn heal_stripe_locked(&self, stripe: u64, width: usize) -> Healed {
        let legs = self.stripe_legs(stripe, width).await;
        let mut out = Healed::default();
        let members = legs.members.iter().enumerate().filter_map(|(i, l)| l.map(|l| (l, Target::Member(i))));
        let parity = legs.parity.iter().enumerate().map(|(i, l)| (*l, Target::Parity(i)));
        for (leg, target) in members.chain(parity) {
            if !self.is_failed(leg.slab_id) {
                out.add(self.heal_leg(leg, &Source::Stripe(legs.clone(), target)).await);
            }
        }
        out
    }

    /// Read a leg whole and put right the blocks that do not read. The
    /// caller holds what keeps the leg from being written.
    pub(super) async fn heal_leg(&self, leg: Leg, from: &Source) -> Healed {
        let mut out = Healed::default();
        let mut whole = vec![0u8; self.slot_size as usize];
        match self.read_leg_with_cache(leg, 0, &mut whole, false).await {
            Ok(()) => return out,
            Err(e) if self.is_healable(&e) => {}
            Err(e) => {
                self.mark_failed(leg.slab_id, &e);
                return out;
            }
        }
        let sums = self.leg_sums(leg).await;
        let len = BLOCK.min(self.slot_size);
        let mut off = 0;
        while off < self.slot_size {
            let at = off;
            off += len;
            let mut b = vec![0u8; len.min(self.slot_size - at) as usize];
            let Err(e) = self.read_leg_with_cache(leg, at, &mut b, false).await else { continue };
            if !self.is_healable(&e) {
                self.mark_failed(leg.slab_id, &e);
                return out;
            }
            out.bad += 1;
            let read_wrong = matches!(e, DriveError::Checksum { .. });
            if !read_wrong && self.read_errors_spent(leg.slab_id) {
                tracing::warn!(volume = %self.id, slab = %leg.slab_id, "{MAX_READ_ERRORS} blocks of this slab have needed writing again after read errors: the drive, not a block");
                self.mark_failed(leg.slab_id, &e);
                return out;
            }
            let expected = match &sums {
                Some((s, base)) => s.expected(base + at).await,
                None => None,
            };
            let Some(good) = self.right_block(leg, from, at, b.len(), expected).await else {
                out.lost += 1;
                if !read_wrong {
                    // Nothing to write there: as a read error always was.
                    self.mark_failed(leg.slab_id, &e);
                    return out;
                }
                tracing::error!(
                    volume = %self.id, slab = %leg.slab_id, slot = leg.slot_idx, at,
                    "a bad block that no copy or parity gives back: reads of it fail"
                );
                continue;
            };
            if let Err(e) = self.write_leg(leg, at, &good).await {
                self.mark_failed(leg.slab_id, &e);
                return out;
            }
            match self.read_leg_with_cache(leg, at, &mut b, false).await {
                Ok(()) if b == good => out.healed += 1,
                r => {
                    let why = r.err().filter(|e| e.is_media_failure()).unwrap_or_else(|| {
                        DriveError::Io(std::io::Error::other("a block written again still reads back wrong"))
                    });
                    self.mark_failed(leg.slab_id, &why);
                    return out;
                }
            }
            tracing::warn!(
                volume = %self.id, slab = %leg.slab_id, slot = leg.slot_idx, at,
                "a bad block written again from {}: {e}",
                match from {
                    Source::Mirror(_) => "another copy",
                    Source::Stripe(..) => "the rest of its stripe",
                }
            );
        }
        if out.healed > 0 {
            if let Err(e) = self.flush_leg(leg).await {
                self.mark_failed(leg.slab_id, &e);
            }
        }
        metrics::counter!("stormblock_blocks_healed_total").increment(out.healed);
        metrics::counter!("stormblock_blocks_lost_total").increment(out.lost);
        out
    }

    /// Count a read error on `slab`; whether it has had its share.
    fn read_errors_spent(&self, slab: SlabId) -> bool {
        let mut m = self.read_errors.lock().unwrap_or_else(|e| e.into_inner());
        let n = m.entry(slab).or_default();
        *n += 1;
        *n > MAX_READ_ERRORS
    }

    /// What `len` bytes at `off` of `leg` should be, by the module's rules.
    async fn right_block(
        &self, leg: Leg, from: &Source, off: u64, len: usize, expected: Option<u32>,
    ) -> Option<Vec<u8>> {
        let proven = |b: &[u8]| expected.is_some_and(|s| s == sum(b));
        match from {
            Source::Mirror(others) => {
                let mut second = None;
                for o in others.iter().filter(|o| **o != leg && !self.is_failed(o.slab_id)) {
                    let mut b = vec![0u8; len];
                    if self.read_leg_with_cache(*o, off, &mut b, false).await.is_err() {
                        continue;
                    }
                    if proven(&b) {
                        return Some(b);
                    }
                    second.get_or_insert(b);
                }
                second.filter(|_| expected.is_none() || !self.is_sealed())
            }
            Source::Stripe(legs, target) => {
                let mut members = Vec::with_capacity(legs.members.len());
                for (i, m) in legs.members.iter().enumerate() {
                    members.push(match m {
                        _ if *target == Target::Member(i) => None,
                        None => Some(vec![0u8; len]),
                        Some(l) => self.block_of(*l, off, len).await,
                    });
                }
                let mut parity = Vec::with_capacity(legs.parity.len());
                for (i, l) in legs.parity.iter().enumerate() {
                    parity.push(match target {
                        Target::Parity(t) if *t == i => None,
                        _ => self.block_of(*l, off, len).await,
                    });
                }
                let n = legs.parity.len() as u8;
                let refs: Vec<Option<&[u8]>> = parity.iter().map(|p| p.as_deref()).collect();
                stripe::reconstruct_legs(&mut members, &refs, n, len).ok()?;
                match target {
                    Target::Member(i) => members[*i].take().filter(|b| expected.is_none() || proven(b)),
                    Target::Parity(i) => {
                        let refs: Vec<Option<&[u8]>> = members.iter().map(|m| m.as_deref()).collect();
                        stripe::compute_parity(&refs, len, n).into_iter().nth(*i)
                    }
                }
            }
        }
    }

    async fn block_of(&self, leg: Leg, off: u64, len: usize) -> Option<Vec<u8>> {
        if self.is_failed(leg.slab_id) {
            return None;
        }
        let mut b = vec![0u8; len];
        self.read_leg_with_cache(leg, off, &mut b, false).await.ok().map(|_| b)
    }

    /// `data` is what every copy or the stripe's parity says this leg holds:
    /// its blocks without a checksum get theirs.
    pub(super) async fn learn_leg(&self, leg: Leg, data: &[u8]) -> u64 {
        let Some((sums, at)) = self.leg_sums(leg).await else { return 0 };
        sums.learn(at, data).await.unwrap_or_else(|e| {
            tracing::warn!(volume = %self.id, slab = %leg.slab_id, "checksums not recorded: {e}");
            0
        })
    }
}

#[cfg(test)]
mod tests {
    use super::scrub::{ScrubOptions, ScrubReport};
    use super::*;
    use crate::drive::crashdev::CrashDevice;
    use crate::drive::slab::Slab;

    type Shared<T> = Arc<crate::lockwatch::TrackedRwLock<T>>;
    const SLOT: u64 = 16 * 1024;

    /// A drive with bad sectors: reads of them fail until they are written.
    struct BadSectors {
        id: DeviceId,
        inner: CrashDevice,
        bad: std::sync::Mutex<HashSet<u64>>,
        /// Writes do not mend them.
        for_good: std::sync::atomic::AtomicBool,
    }

    #[async_trait]
    impl BlockDevice for BadSectors {
        fn id(&self) -> &DeviceId {
            &self.id
        }
        fn capacity_bytes(&self) -> u64 {
            self.inner.capacity_bytes()
        }
        fn block_size(&self) -> u32 {
            4096
        }
        fn optimal_io_size(&self) -> u32 {
            4096
        }
        fn device_type(&self) -> DriveType {
            DriveType::File
        }
        async fn read(&self, offset: u64, buf: &mut [u8]) -> DriveResult<usize> {
            let end = offset + buf.len() as u64;
            if self.bad.lock().unwrap().iter().any(|b| *b < end && b + BLOCK > offset) {
                return Err(DriveError::Io(std::io::Error::from_raw_os_error(libc::EIO)));
            }
            self.inner.read(offset, buf).await
        }
        async fn write(&self, offset: u64, buf: &[u8]) -> DriveResult<usize> {
            if !self.for_good.load(Ordering::SeqCst) {
                let end = offset + buf.len() as u64;
                self.bad.lock().unwrap().retain(|b| !(*b >= offset && b + BLOCK <= end));
            }
            self.inner.write(offset, buf).await
        }
        async fn flush(&self) -> DriveResult<()> {
            self.inner.flush().await
        }
        async fn discard(&self, offset: u64, len: u64) -> DriveResult<()> {
            self.inner.discard(offset, len).await
        }
    }

    struct Node {
        gem: Shared<GlobalExtentMap>,
        reg: Shared<SlabRegistry>,
        raw: HashMap<SlabId, Arc<BadSectors>>,
    }

    impl Node {
        async fn new(slabs: usize, sums: bool) -> Node {
            let mut registry = SlabRegistry::new();
            let mut raw = HashMap::new();
            for i in 0..slabs {
                // A path of its own: two legs never share a drive.
                let dev = Arc::new(BadSectors {
                    id: DeviceId {
                        uuid: uuid::Uuid::new_v4(),
                        serial: format!("BAD{i}"),
                        model: "bad-sectors".into(),
                        path: format!("bad://{i}"),
                        wwn: String::new(),
                    },
                    inner: CrashDevice::new(8 << 20),
                    bad: Default::default(),
                    for_good: false.into(),
                });
                let mut s = Slab::format(dev.clone(), SLOT, StorageTier::Hot).await.unwrap();
                if sums {
                    s.make_sums().await.unwrap();
                }
                raw.insert(s.slab_id(), dev);
                registry.add(s);
            }
            Node {
                gem: Arc::new(crate::lockwatch::TrackedRwLock::new(GlobalExtentMap::new())),
                reg: Arc::new(crate::lockwatch::TrackedRwLock::new(registry)),
                raw,
            }
        }

        fn volume(&self, policy: &str) -> ThinVolumeHandle {
            ThinVolumeHandle::with_redundancy(
                ThinVolume::new("v".into(), 64 << 20, SLOT),
                self.gem.clone(),
                self.reg.clone(),
                PlacementPolicy::default(),
                RedundancyPolicy::parse(policy).unwrap(),
            )
        }

        async fn at(&self, leg: Leg) -> (Arc<BadSectors>, u64) {
            let reg = self.reg.read().await;
            (self.raw[&leg.slab_id].clone(), reg.get(&leg.slab_id).unwrap().data_offset() + leg.slot_idx * SLOT)
        }

        /// One bit of the drive's copy, under the engine.
        async fn flip(&self, leg: Leg, off: u64) {
            let (dev, at) = self.at(leg).await;
            let block = at + off / BLOCK * BLOCK;
            let mut b = vec![0u8; BLOCK as usize];
            dev.inner.read(block, &mut b).await.unwrap();
            b[(off % BLOCK) as usize] ^= 1;
            dev.inner.write(block, &b).await.unwrap();
        }

        async fn on_drive(&self, leg: Leg) -> Vec<u8> {
            let (dev, at) = self.at(leg).await;
            let mut b = vec![0u8; SLOT as usize];
            dev.inner.read(at, &mut b).await.unwrap();
            b
        }

        async fn legs(&self, v: &ThinVolumeHandle, vext: u64) -> Vec<Leg> {
            self.gem.read().await.lookup(v.volume_id(), vext).unwrap().legs().collect()
        }

        async fn parity(&self, v: &ThinVolumeHandle) -> Leg {
            self.gem.read().await.lookup_parity(v.volume_id(), 0).unwrap().legs[0]
        }
    }

    fn data(seed: u8) -> Vec<u8> {
        (0..SLOT as usize).map(|i| (i as u8).wrapping_mul(31).wrapping_add(seed)).collect()
    }

    async fn read(v: &ThinVolumeHandle, vext: u64) -> DriveResult<Vec<u8>> {
        let mut b = vec![0u8; SLOT as usize];
        v.read(vext * SLOT, &mut b).await.map(|_| b)
    }

    async fn scrub(v: &ThinVolumeHandle) -> ScrubReport {
        v.scrub(&ScrubOptions::default(), || false, |_, _| {}).await
    }

    /// #869's proof at `mirror:2`: whichever leg has the flipped bit, the
    /// read is right and the leg is put right.
    #[tokio::test]
    async fn at_mirror_2_a_flipped_bit_reads_right_and_is_repaired() {
        for which in 0..2 {
            let n = Node::new(2, true).await;
            let v = n.volume("mirror:2");
            v.write(0, &data(3)).await.unwrap();
            let legs = n.legs(&v, 0).await;
            n.flip(legs[which], 5000).await;
            assert_ne!(n.on_drive(legs[which]).await, data(3));
            assert_eq!(read(&v, 0).await.unwrap(), data(3));
            // The read may have gone to the good leg; the scrub reads both.
            let r = scrub(&v).await;
            assert_eq!(r.blocks_bad, r.blocks_healed, "{r:?}");
            assert_eq!((r.mirror_mismatches, r.unreadable), (0, 0), "{r:?}");
            assert_eq!(n.on_drive(legs[which]).await, data(3));
            assert!(v.failed_slabs().is_empty(), "one block, not the drive");
            assert!(scrub(&v).await.clean());
        }
    }

    #[tokio::test]
    async fn at_mirror_2_the_scrub_repairs_and_reports_the_bad_copy() {
        let n = Node::new(2, true).await;
        let v = n.volume("mirror:2");
        v.write(0, &data(3)).await.unwrap();
        let legs = n.legs(&v, 0).await;
        n.flip(legs[1], 9000).await;
        let r = scrub(&v).await;
        assert_eq!((r.blocks_bad, r.blocks_healed, r.blocks_lost, r.mirror_reported), (1, 1, 0, 0), "{r:?}");
        assert_eq!(r.findings[0].kind, "block");
        assert!(r.findings[0].legs[0].starts_with(&legs[1].slab_id.0.to_string()), "{:?}", r.findings);
        assert!(r.findings[0].action.starts_with("repaired"), "{:?}", r.findings);
        assert_eq!(n.on_drive(legs[1]).await, data(3));
        assert!(!r.clean() && scrub(&v).await.clean());
    }

    /// Each leg bad in another place: no leg reads whole, the volume does.
    #[tokio::test]
    async fn legs_bad_in_different_places_mend_each_other() {
        let n = Node::new(2, true).await;
        let v = n.volume("mirror:2");
        v.write(0, &data(4)).await.unwrap();
        let legs = n.legs(&v, 0).await;
        n.flip(legs[0], 10).await;
        n.flip(legs[1], 3 * BLOCK + 10).await;
        assert_eq!(read(&v, 0).await.unwrap(), data(4));
        assert_eq!(n.on_drive(legs[0]).await, data(4));
        assert_eq!(n.on_drive(legs[1]).await, data(4));
        // The same block on both: nothing has it, and that is an error.
        n.flip(legs[0], 10).await;
        n.flip(legs[1], 11).await;
        assert!(matches!(read(&v, 0).await, Err(DriveError::Checksum { .. })));
        assert_eq!(scrub(&v).await.blocks_lost, 2);
        v.write(0, &data(5)).await.unwrap();
        assert_eq!(read(&v, 0).await.unwrap(), data(5), "written over, it is right again");
    }

    /// #869's proof at parity 1, on a data strip and on the parity.
    #[tokio::test]
    async fn at_parity_1_a_flipped_bit_reads_right_and_is_repaired() {
        let n = Node::new(3, true).await;
        let v = n.volume("raid5:2+1");
        v.write(0, &data(5)).await.unwrap();
        v.write(SLOT, &data(6)).await.unwrap();
        let (a, p) = (n.legs(&v, 0).await[0], n.parity(&v).await);
        let parity = n.on_drive(p).await;

        n.flip(a, 7000).await;
        assert_eq!(read(&v, 0).await.unwrap(), data(5));
        assert_eq!(n.on_drive(a).await, data(5), "the read put it right, in place");
        assert_eq!(n.legs(&v, 0).await[0], a);

        n.flip(a, 7000).await;
        n.flip(p, 1).await;
        let r = scrub(&v).await;
        assert_eq!((r.blocks_bad, r.blocks_healed, r.parity_mismatches), (2, 2, 0), "{r:?}");
        assert_eq!(n.on_drive(a).await, data(5));
        assert_eq!(n.on_drive(p).await, parity);
        assert!(v.failed_slabs().is_empty());
        assert!(scrub(&v).await.clean());

        // The same block of both: gone, and said, not guessed.
        n.flip(a, 7000).await;
        n.flip(p, 7000).await;
        assert!(read(&v, 0).await.is_err());
        assert_eq!(read(&v, 1).await.unwrap(), data(6));
    }

    /// A write to a stripe whose parity has a bad block leaves the parity
    /// right everywhere.
    #[tokio::test]
    async fn a_write_over_bad_parity_leaves_it_right() {
        let n = Node::new(3, true).await;
        let v = n.volume("raid5:2+1");
        v.write(0, &data(5)).await.unwrap();
        v.write(SLOT, &data(6)).await.unwrap();
        let p = n.parity(&v).await;
        n.flip(p, BLOCK + 3).await;
        v.write(0, &data(7)).await.unwrap();
        let want: Vec<u8> = data(7).iter().zip(&data(6)).map(|(a, b)| a ^ b).collect();
        assert_eq!(n.on_drive(p).await, want);
        assert!(scrub(&v).await.clean());
        // And a write whose own old bytes are bad.
        let a = n.legs(&v, 0).await[0];
        n.flip(a, 100).await;
        v.write(512, &[1u8; 512]).await.unwrap();
        let mut want = data(7);
        want[512..1024].fill(1);
        assert_eq!(read(&v, 0).await.unwrap(), want);
        assert!(scrub(&v).await.clean());
    }

    /// A sealed volume gets back exactly what was sealed.
    #[tokio::test]
    async fn a_sealed_volume_is_repaired_by_its_checksums() {
        let n = Node::new(2, true).await;
        let v = n.volume("mirror:2");
        v.write(0, &data(8)).await.unwrap();
        v.set_sealed(true);
        let legs = n.legs(&v, 0).await;
        n.flip(legs[0], 20).await;
        let r = scrub(&v).await;
        assert_eq!((r.blocks_bad, r.blocks_healed), (1, 1), "{r:?}");
        assert_eq!(n.on_drive(legs[0]).await, data(8));
    }

    /// A single copy has nothing to be put right from: an error, never the
    /// wrong bytes, and the slab is not failed for it.
    #[tokio::test]
    async fn a_single_copy_fails_the_read_not_the_slab() {
        let n = Node::new(1, true).await;
        let v = n.volume("none");
        v.write(0, &data(9)).await.unwrap();
        n.flip(n.legs(&v, 0).await[0], 20).await;
        assert!(matches!(read(&v, 0).await, Err(DriveError::Checksum { .. })));
        assert!(v.failed_slabs().is_empty());
    }

    /// A sector the drive cannot read, with or without checksums: written
    /// again from the other leg, the slab kept. One that stays bad fails it.
    #[tokio::test]
    async fn a_read_error_mends_the_block_or_fails_the_slab() {
        for sums in [false, true] {
            let n = Node::new(2, sums).await;
            let v = n.volume("mirror:2");
            v.write(0, &data(2)).await.unwrap();
            // Extent 0 is read from its first leg.
            let leg = n.legs(&v, 0).await[0];
            let (dev, at) = n.at(leg).await;
            dev.bad.lock().unwrap().insert(at + BLOCK);
            assert_eq!(read(&v, 0).await.unwrap(), data(2));
            assert!(dev.bad.lock().unwrap().is_empty(), "written again");
            assert!(v.failed_slabs().is_empty());

            dev.for_good.store(true, Ordering::SeqCst);
            dev.bad.lock().unwrap().insert(at + BLOCK);
            assert_eq!(read(&v, 0).await.unwrap(), data(2));
            assert_eq!(v.failed_slabs(), vec![leg.slab_id], "the drive does not take it");
        }
    }

    /// Data from before the checksums: the scrub gives them to copies that
    /// agree, and a copy that has one is believed over one that has none.
    #[tokio::test]
    async fn the_scrub_gives_old_data_its_checksums() {
        let n = Node::new(2, false).await;
        let v = n.volume("mirror:2");
        v.write(0, &data(1)).await.unwrap();
        v.write(SLOT, &data(2)).await.unwrap();
        v.flush().await.unwrap();
        // Restarted with checksums: the drives hold what they held.
        let mut reg = SlabRegistry::new();
        for dev in n.raw.values() {
            let mut s = Slab::open(dev.clone()).await.unwrap();
            s.make_sums().await.unwrap();
            reg.add(s);
        }
        let n = Node { reg: Arc::new(crate::lockwatch::TrackedRwLock::new(reg)), gem: n.gem, raw: n.raw };
        let mut v2 = n.volume("mirror:2");
        v2.id = v.id;
        let r = scrub(&v2).await;
        assert!(r.clean(), "{r:?}");
        assert_eq!(r.blocks_learned, 2 * 2 * SLOT / BLOCK);
        assert_eq!(scrub(&v2).await.blocks_learned, 0);

        // One leg without a checksum, and wrong: the other is believed.
        let legs = n.legs(&v2, 1).await;
        let (sums, at) = v2.leg_sums(legs[0]).await.unwrap();
        sums.discard(at, BLOCK).await.unwrap();
        n.flip(legs[0], 5).await;
        let r = scrub(&v2).await;
        assert_eq!((r.blocks_bad, r.blocks_healed, r.mirror_reported), (1, 1, 0), "{r:?}");
        assert_eq!(n.on_drive(legs[0]).await, data(2));
        assert!(scrub(&v2).await.clean());
    }
}
