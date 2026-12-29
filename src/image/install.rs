//! An install keeps the node's data half (#311).
//!
//! The owner's rule for installs (2026-10-06): **an install touches the
//! system drive only, and only its system half.** The data slab and every data
//! volume on it are adopted, not recreated; the release's per-volume policy
//! (`/etc/stormblock/data-volumes`, #122) decides what happens to each data
//! volume it names; and a failure never falls back to a wipe — the install
//! stops and says why, and the data is untouched.
//!
//! The boot that installs runs from a fresh claim of the release (an
//! appliance clone), whose data half holds the release's own data volumes:
//! fresh clones of its blanks. The node's disk holds the node's. So two
//! volumes may answer to one name, and this decides which is the node's from
//! here on:
//!
//! | the name is … | and the release says | the node's volume | the release's |
//! |---|---|---|---|
//! | a golden in the release (sealed) | — | renamed `<name>@<old>` (its clones still name it by id) | keeps the name |
//! | a data volume the node has | keep (or nothing) | keeps the name, id and bytes | deleted (it was this boot's fresh clone) |
//! | | replace | renamed `<name>@<old>`, kept | keeps the name |
//! | | migrate `<hook>` | renamed `<name>@<old>`, kept; the migration listed | keeps the name |
//! | only in the release | — | — | keeps the name |
//! | only on the node (a PVC, a VM disk) | — | adopted as it is | — |
//! | the same id on both (the release the disk held, installed again) | — | keeps the name, id and bytes, whatever the policy | its copy deleted before the node's is adopted (#244) |
//!
//! Nothing of the node's is deleted. What the release keeps of its own moves
//! onto the node's data slab in the background (`FlowOver::data_flow`), as on
//! a fresh install (#285).
//!
//! **Checked before anything is written** ([`plan`]): the data slab's records
//! must read, and every leg of every volume they name must be in the data
//! half (the data slab or the bulk slab beside it). A data volume with an
//! extent in the system half — a clone sharing a golden's slot there — would
//! lose that extent when the system half is laid again; the install refuses
//! instead, before the system half is touched.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use serde::{Deserialize, Serialize};

use crate::drive::partition::PartitionDevice;
use crate::drive::slab::{Slab, SlabId, SlabRole};
use crate::drive::BlockDevice;
use crate::image::stage::{generation_name, Migration, Policy};
use crate::pallet::gpt::Gpt;
use crate::volume::gem::Leg;
use crate::volume::{VolumeId, VolumeManager};

/// What the node's data half holds, read before the install writes anything.
#[derive(Debug, Clone)]
pub struct Plan {
    pub data_slab: SlabId,
    pub bulk_slab: Option<SlabId>,
    /// Every volume the data half records: `(id, name, sealed)`.
    pub volumes: Vec<(VolumeId, String, bool)>,
    /// Volumes of the system half the release does not bring back that the
    /// node made (or that say nothing of where they came from): carried into
    /// the data half before the system half is laid again (#349).
    #[allow(dead_code)]
    pub carry: Vec<(VolumeId, String)>,
    /// The old release's own system volumes this release no longer names:
    /// dropped with the system half, as an install drops them (#349).
    pub dropped: Vec<String>,
    /// Release volumes the data half records with extents outside it (#369):
    /// system class, laid again with the system half — never kept as data,
    /// never a reason to refuse. Dropped from the data half after it is
    /// adopted.
    pub release_strays: Vec<(VolumeId, String)>,
    /// Slabs the data half's records name that are in neither half of this
    /// disk (#451): an earlier boot's appliance clone, its flow-over cut
    /// short. Each with the volumes that had extents on it and how many.
    pub missing: HashMap<SlabId, Vec<(String, usize)>>,
    /// The system half's own records do not read (#756): why. The install
    /// lays the system half again all the same (it is laid again on every
    /// install, and what its records hold cannot be carried when they cannot
    /// be read); the data half, whose records read, is kept. Nothing of the
    /// system half's records is in `carry` or `dropped`.
    pub system_unreadable: Option<String>,
    /// The other system legs' slabs (#573) a carried volume is read from
    /// (#880): linked to this node's slabs, their records read.
    pub carry_legs: HashSet<SlabId>,
    /// Slabs a write of a carried volume failed on: what is there is old, and
    /// is read only when no other copy is (#880).
    pub stale: HashMap<VolumeId, HashSet<SlabId>>,
    /// Volumes the node made that this install does not carry, each with why
    /// (#880): said by name and counted, never left out in silence.
    pub not_carried: Vec<(String, String)>,
    /// What was found on the other system legs that the console must say
    /// (#880): records that do not read, another layout's leg.
    pub leg_findings: Vec<String>,
}

impl Plan {
    /// The console lines for what the install leaves behind (#880): each
    /// finding on a leg, each volume of the node's not carried, how many.
    pub fn left_behind_lines(&self) -> Vec<String> {
        let mut out: Vec<String> = self.leg_findings.iter().map(|f| format!("Install: FINDING: {f} (#880)")).collect();
        for (name, why) in &self.not_carried {
            out.push(format!("Install: NOT CARRIED: {name} - the node's, goes with the old system half: {why} (#880)"));
        }
        if !self.not_carried.is_empty() {
            out.push(format!("Install: {} volume(s) of the node's not carried, named above (#880)", self.not_carried.len()));
        }
        out
    }

    /// After a carry the plan is made again: anything still to carry did not
    /// move, and laying the system half again would lose it (#880).
    pub fn nothing_left_to_carry(&self) -> anyhow::Result<()> {
        if self.carry.is_empty() {
            return Ok(());
        }
        anyhow::bail!(
            "{} volume(s) of the node's are still in the system half after the carry: {}",
            self.carry.len(),
            self.carry.iter().map(|(_, n)| n.as_str()).collect::<Vec<_>>().join(", ")
        )
    }

    /// The console line for a system half laid again over records that do
    /// not read (#756), `None` when they read.
    pub fn system_relaid_line(&self, disk: &str) -> Option<String> {
        self.system_unreadable.as_ref().map(|why| {
            format!(
                "Install: {disk}: system half re-laid: records unreadable ({why}); what the node made there, \
                 if anything, cannot be told or carried; the data half's records read and it is kept (#756)"
            )
        })
    }
}

/// What an install did with the node's data half, for the console, the
/// handover record and the node's release generations.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Report {
    /// The release installed (its root's `VERSION_ID`).
    pub version: String,
    /// The release the disk held before (`VERSION_ID`), or `previous`.
    pub previous: String,
    /// Every volume of the node's data half, adopted: how many.
    pub adopted: usize,
    /// Data volumes the node keeps by name (the release's fresh one deleted).
    #[serde(default)]
    pub kept: Vec<String>,
    /// The node's volumes renamed aside: `(name, now called)`.
    #[serde(default)]
    pub aside: Vec<(String, String)>,
    /// Migrations for stormupdate to run: the node's data is under
    /// `node_volume`, the release's under `volume`.
    #[serde(default)]
    pub migrations: Vec<InstallMigration>,
    /// Volumes the node made in the system half, carried into the data half
    /// (#349): a registry golden, held media, a volume made with no role.
    #[serde(default)]
    pub carried: Vec<String>,
    /// The old release's volumes the data half recorded with extents outside
    /// it (#369), dropped from it: they come back with the release.
    #[serde(default)]
    pub release_dropped: Vec<String>,
    /// The release's goldens the data half recorded half-moved by an install
    /// cut short (#451), taken from the release instead.
    #[serde(default)]
    pub relaid: Vec<String>,
}

/// A migration an install leaves for stormupdate (#122's `migrate`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstallMigration {
    /// The release's volume, under the plain name.
    pub volume: String,
    /// The node's data, renamed aside.
    pub node_volume: String,
    pub hook: String,
}

impl InstallMigration {
    /// As a generation's migration: the release's volume under the plain name
    /// (`staged` = `volume`), the node's in `node`.
    pub fn as_migration(&self) -> Migration {
        Migration {
            volume: self.volume.clone(),
            hook: self.hook.clone(),
            staged: self.volume.clone(),
            node: Some(self.node_volume.clone()),
        }
    }
}

/// The data and bulk partitions of a node layout, as slabs, and the system
/// slab (when it opens).
async fn halves(device: &Arc<dyn BlockDevice>) -> anyhow::Result<(Slab, Option<Slab>, Option<Slab>)> {
    halves_split(device, None).await
}

/// A drive's data half as slabs (data, bulk), and the system slab — on the
/// same drive, or on `system` when the system half has a drive of its own
/// (#402) — when it opens.
pub async fn halves_split(
    device: &Arc<dyn BlockDevice>,
    system: Option<&Arc<dyn BlockDevice>>,
) -> anyhow::Result<(Slab, Option<Slab>, Option<Slab>)> {
    let data_i = crate::image::local::halves_on(device)
        .await
        .0
        .ok_or_else(|| anyhow::anyhow!("the drive carries no data half"))?;
    let part = |dev: &Arc<dyn BlockDevice>, gpt: &Gpt, i: usize| -> anyhow::Result<Arc<dyn BlockDevice>> {
        let e = &gpt.entries[i];
        Ok(Arc::new(
            PartitionDevice::new(dev.clone(), e.start_bytes(gpt.block_size), e.size_bytes(gpt.block_size))
                .map_err(|err| anyhow::anyhow!("partition {}: {err}", i + 1))?,
        ))
    };
    let gpt = Gpt::read(device).await.map_err(|e| anyhow::anyhow!("reading the table: {e}"))?;
    let data = Slab::open(part(device, &gpt, data_i)?).await.map_err(|e| anyhow::anyhow!("the data slab will not open: {e}"))?;
    let bulk = match crate::image::local::bulk_partition(device).await {
        Some(i) => Some(Slab::open(part(device, &gpt, i)?).await.map_err(|e| anyhow::anyhow!("the bulk slab will not open: {e}"))?),
        None => None,
    };
    let sys_dev = system.unwrap_or(device);
    let system = match crate::image::local::halves_on(sys_dev).await.1 {
        Some(i) => match Gpt::read(sys_dev).await {
            Ok(g) => Slab::open(part(sys_dev, &g, i)?).await.ok(),
            Err(_) => None,
        },
        None => None,
    };
    Ok((data, bulk, system))
}

/// One of the other system legs' slabs, and what it records (#880).
struct LegSlab {
    slab: Slab,
    doc: Option<crate::volume::metadata::VolumeMetadata>,
}

/// The System slabs on the other system legs (#573), records read, and what
/// must be said of those whose records do not read. Writes nothing.
async fn leg_slabs(legs: &[Arc<dyn BlockDevice>]) -> (Vec<LegSlab>, Vec<String>) {
    let (mut out, mut findings) = (Vec::new(), Vec::new());
    for dev in legs {
        for f in crate::drive::discover::slabs_in_partitions(dev).await {
            if f.slab.role() != SlabRole::System {
                continue;
            }
            match crate::volume::metav2::read_slab(&f.slab).await {
                Ok(doc) => out.push(LegSlab { slab: f.slab, doc }),
                Err(e) => findings.push(format!(
                    "system leg {} (slab {}): its records do not read ({e}); what the node made there alone, if \
                     anything, cannot be told or carried",
                    dev.id().path,
                    f.slab.slab_id()
                )),
            }
        }
    }
    (out, findings)
}

/// How many extents of `v` have no leg on any slab of `readable`: copied
/// without them, the volume would come back with holes (#880).
fn extents_out_of_reach(v: &crate::volume::metadata::VolumeRecord, readable: &HashSet<SlabId>) -> usize {
    v.extents.values().filter(|l| !l.legs().any(|g| readable.contains(&g.slab_id))).count()
}

/// Read the node's data half and check this install may keep it. Writes
/// nothing; an error here means the install must not go on (the data is
/// untouched, and the caller boots from the appliance).
///
/// `release` is every volume name the release being installed carries. The
/// system half is laid again, so a volume in it that the release does not
/// bring back is lost: one the node made there itself (a volume created with
/// no role on a node with both halves lands in the system half) is
/// application data. An unsealed volume in the system half that the release
/// does not name stops the install, named; a release's own previous
/// generation (`<name>@<version>`, #122) and sealed goldens do not.
pub async fn plan(device: &Arc<dyn BlockDevice>, release: &HashSet<String>) -> anyhow::Result<Plan> {
    plan_split(device, None, release, &[]).await
}

/// [`plan`], the system half on `system` when it has a drive of its own
/// (#402): where it is now, which an install lays again (an update of a split
/// node) or retires (a system half moving to its own drive).
pub async fn plan_split(
    device: &Arc<dyn BlockDevice>,
    system: Option<&Arc<dyn BlockDevice>>,
    release: &HashSet<String>,
    legs: &[Arc<dyn BlockDevice>],
) -> anyhow::Result<Plan> {
    plan_paired(device, system, release, &[], &[], legs).await
}

/// [`plan_split`] for a system pair (#350): `twin_data` are the other
/// drive's data (and bulk) slabs, part of the node's data half (a volume's
/// mirror legs are there); `twin_system` its system slab, laid again with
/// this drive's. `legs` are the drives carrying the node's other system legs
/// (#573), laid again with the system half too. A slab records only the
/// volumes with an extent on it, so one that lies on a leg alone is in no
/// other slab's records (#880, forge1: 63 sealed blobs of the registry's gone
/// after an install, nothing said): each leg's records are read here, into
/// this plan only, never beside the claim (#700).
pub async fn plan_paired(
    device: &Arc<dyn BlockDevice>,
    system: Option<&Arc<dyn BlockDevice>>,
    release: &HashSet<String>,
    twin_data: &[SlabId],
    twin_system: &[SlabId],
    legs: &[Arc<dyn BlockDevice>],
) -> anyhow::Result<Plan> {
    let (data, bulk, system) = halves_split(device, system).await?;
    let (legs, mut leg_findings) = leg_slabs(legs).await;
    if !data.is_data() {
        anyhow::bail!("the partition typed as the data slab says it is a system slab");
    }
    let half: HashSet<SlabId> = std::iter::once(data.slab_id())
        .chain(bulk.as_ref().map(|b| b.slab_id()))
        .chain(twin_data.iter().copied())
        .collect();
    let mut volumes = Vec::new();
    let mut seen = HashSet::new();
    let mut outside: Vec<String> = Vec::new();
    let mut release_strays: Vec<(VolumeId, String)> = Vec::new();
    let mut carry_from_data: Vec<(VolumeId, String)> = Vec::new();
    let mut missing: HashMap<SlabId, Vec<(String, usize)>> = Default::default();
    let sys_id = system.as_ref().map(|s| s.slab_id());
    // This node's slabs, and every slab their records name: what tells a leg
    // of this node's from one an older layout left (#768).
    let own_ids: HashSet<SlabId> = half.iter().copied().chain(sys_id).collect();
    let mut own_named: HashSet<SlabId> = HashSet::new();
    let system_doc = match system.as_ref().filter(|s| s.has_metadata_region()) {
        Some(s) => crate::volume::metav2::read_slab(s).await,
        None => Ok(None),
    };
    if let Ok(Some(d)) = &system_doc {
        own_named.extend(crate::cli::records_name(d));
    }
    let mut data_docs = Vec::new();
    for slab in std::iter::once(&data).chain(bulk.as_ref()) {
        if !slab.has_metadata_region() {
            anyhow::bail!("slab {} keeps no volume records: what it holds cannot be told, so it is not installed over", slab.slab_id());
        }
        let doc = match crate::volume::metav2::read_slab(slab).await {
            Ok(Some(d)) => d,
            Ok(None) => continue,
            Err(e) => anyhow::bail!("the records of slab {} do not read ({e}); not installing over them", slab.slab_id()),
        };
        own_named.extend(crate::cli::records_name(&doc));
        data_docs.push(doc);
    }
    let (legs, strangers): (Vec<LegSlab>, Vec<LegSlab>) = legs.into_iter().partition(|l| {
        let named = l.doc.as_ref().map(crate::cli::records_name).unwrap_or_default();
        crate::cli::leg_belongs(&own_ids, &own_named, &[l.slab.slab_id()], &named)
    });
    let leg_ids: HashSet<SlabId> = legs.iter().map(|l| l.slab.slab_id()).collect();
    // What a carry can read from: the data half, the system slab, the legs.
    let readable: HashSet<SlabId> = own_ids.iter().chain(leg_ids.iter()).copied().collect();
    let mut out_of_reach: Vec<String> = Vec::new();
    let mut carry_legs: HashSet<SlabId> = HashSet::new();
    let mut stale: HashMap<VolumeId, HashSet<SlabId>> = HashMap::new();
    let mut to_carry = |v: &crate::volume::metadata::VolumeRecord| {
        let n = extents_out_of_reach(v, &readable);
        if n > 0 {
            out_of_reach.push(format!("{} ({n} extent(s))", v.name));
        }
        if !v.failed_slabs.is_empty() {
            stale.insert(v.id, v.failed_slabs.iter().copied().collect());
        }
        carry_legs.extend(v.extents.values().flat_map(|l| l.legs().map(|g| g.slab_id).collect::<Vec<_>>()).filter(|s| leg_ids.contains(s)));
    };
    for doc in data_docs {
        for v in doc.volumes {
            if !seen.insert(v.id) {
                continue;
            }
            // A mirrored extent with a leg in the data half loses nothing
            // when its other legs are elsewhere (#350: a system pair's other
            // drive, or one missing): it is degraded, not away. Parity legs
            // count one by one.
            let away: Vec<SlabId> = v
                .extents
                .values()
                .filter(|l| !l.legs().any(|g| half.contains(&g.slab_id)))
                .flat_map(|l| l.legs().map(|g| g.slab_id).collect::<Vec<_>>())
                .chain(v.parity.values().flat_map(|g| g.legs.iter().map(|l| l.slab_id).collect::<Vec<_>>()))
                .filter(|s| !half.contains(s))
                .collect();
            {
                let mut gone: HashMap<SlabId, usize> = HashMap::new();
                for s in away
                    .iter()
                    .filter(|s| Some(**s) != sys_id && !twin_system.contains(s) && !leg_ids.contains(s))
                {
                    *gone.entry(*s).or_default() += 1;
                }
                for (s, n) in gone {
                    missing.entry(s).or_default().push((v.name.clone(), n));
                }
            }
            if away.is_empty() {
                volumes.push((v.id, v.name, v.sealed));
                continue;
            }
            // The release's own (#369): cilium, coredns and the rest, laid
            // by an earlier install and recorded here too. System class:
            // the system half they live in is laid again, and they come
            // back with the release. A record written before origins were
            // (#349) says nothing: the release being installed naming it
            // (or its `.golden`) is what tells then.
            use crate::volume::metadata::Origin;
            let named = release.contains(&v.name)
                || v.name.strip_suffix(".golden").is_some_and(|b| release.contains(b));
            if v.origin == Origin::Release || (v.origin == Origin::Unmarked && named) {
                release_strays.push((v.id, v.name));
                continue;
            }
            // Anything else whose stray extents are all in this disk's own
            // system half loses nothing: it is carried into the data half
            // first (#349's carry), and kept.
            if away.iter().all(|s| Some(*s) == sys_id || twin_system.contains(s) || leg_ids.contains(s)) {
                to_carry(&v);
                carry_from_data.push((v.id, v.name.clone()));
                volumes.push((v.id, v.name, v.sealed));
                continue;
            }
            outside.push(format!("{} ({} extent(s))", v.name, away.len()));
            volumes.push((v.id, v.name, v.sealed));
        }
    }
    if !outside.is_empty() {
        anyhow::bail!(
            "data volume(s) with extents outside the data half, which laying the system half again would lose: {}",
            outside.join(", ")
        );
    }
    // The system half: what laying it again would lose that the release does
    // not bring back. Its slab on the system drive first, then each other
    // leg's (#880): a volume on several is one volume, the first record of it
    // taken, as a restore takes it.
    //
    // Records that do not read (#756: server7, `metadata page 5 is named
    // twice`) are no reason to refuse the drive: the system half is laid
    // again by every install, and what its records hold could not be carried
    // anyway. The data half read above is what is kept.
    let (system_doc, system_unreadable) = match system_doc {
        Ok(d) => (d, None),
        Err(e) => (None, Some(e.to_string())),
    };
    // Owner (#349): an install drops old system volumes, never a partner's
    // or a user's. What the old release laid and this one does not name goes
    // with the system half; what the node made - or what says nothing of
    // where it came from, recorded before origins were - is carried into the
    // data half, sealed or not.
    use crate::volume::metadata::Origin;
    let mut carry = carry_from_data;
    let mut dropped = Vec::new();
    let mut not_carried: Vec<(String, String)> = Vec::new();
    for v in system_doc.into_iter().chain(legs.into_iter().filter_map(|l| l.doc)).flat_map(|d| d.volumes) {
        if !seen.insert(v.id) {
            continue;
        }
        let named = release.contains(&v.name);
        if named || v.name.contains('@') {
            if v.origin == Origin::Node {
                let why = if named { "the release brings its own of that name" } else { "a copy set aside, `<name>@<release>`" };
                not_carried.push((v.name, why.to_string()));
            }
            continue;
        }
        match v.origin {
            Origin::Release => dropped.push(v.name),
            _ => {
                to_carry(&v);
                carry.push((v.id, v.name));
            }
        }
    }
    if !out_of_reach.is_empty() {
        anyhow::bail!(
            "the node's own volume(s) in the system half with extents on no drive this install can read, which \
             laying it again would lose: {} (nothing written). Bring the drive back, or delete them on the node (#880)",
            out_of_reach.join(", ")
        );
    }
    // Another layout's leg (#768): never read into this node, and said.
    for l in strangers {
        let theirs: Vec<String> = l
            .doc
            .map(|d| d.volumes)
            .unwrap_or_default()
            .into_iter()
            .filter(|v| v.origin == Origin::Node && !seen.contains(&v.id))
            .map(|v| v.name)
            .collect();
        if !theirs.is_empty() {
            leg_findings.push(format!(
                "slab {} on {} is another layout's, linked to none of this node's slabs: laid again, and {} volume(s) \
                 a node made there go with it: {}",
                l.slab.slab_id(),
                l.slab.device().id().path,
                theirs.len(),
                theirs.join(", ")
            ));
        }
    }
    carry.sort_by(|a, b| a.1.cmp(&b.1));
    dropped.sort();
    not_carried.sort();
    Ok(Plan {
        data_slab: data.slab_id(),
        bulk_slab: bulk.as_ref().map(|b| b.slab_id()),
        volumes,
        carry,
        dropped,
        release_strays,
        missing,
        system_unreadable,
        carry_legs,
        stale,
        not_carried,
        leg_findings,
    })
}

/// Free slots in a node disk's data half, by slot size (data slab, bulk
/// slab) (#172).
pub async fn data_half_free(device: &Arc<dyn BlockDevice>) -> anyhow::Result<std::collections::BTreeMap<u64, u64>> {
    let (data, bulk, _) = halves(device).await?;
    let mut free: std::collections::BTreeMap<u64, u64> = Default::default();
    for s in std::iter::once(&data).chain(bulk.as_ref()) {
        *free.entry(s.slot_size()).or_default() += s.free_slots();
    }
    Ok(free)
}

/// Whether a data half with `free` slots (by slot size) can take `need`
/// more, with headroom (5 % and 64 slots) for the writes that come while it
/// moves (#172). `Some(why)` when it cannot.
pub fn short_of_room(
    need: &std::collections::BTreeMap<u64, u64>,
    free: &std::collections::BTreeMap<u64, u64>,
) -> Option<String> {
    let mut short = Vec::new();
    for (&size, &n) in need.iter().filter(|(_, n)| **n > 0) {
        let want = n + n / 20 + 64;
        let have = free.get(&size).copied().unwrap_or(0);
        if have < want {
            short.push(format!(
                "the release brings {n} slot(s) of {} into the data half, which has {have} free \
                 ({want} needed with headroom)",
                crate::mgmt::config::human_size(size)
            ));
        }
    }
    (!short.is_empty()).then(|| {
        format!(
            "{}; installed anyway the flow-over would stop on a full slab and, after a power cycle, \
             no new write on the node would land (#172). Free space on the data half or use a larger disk",
            short.join("; ")
        )
    })
}

#[cfg(test)]
mod room_tests {
    use super::short_of_room;
    use std::collections::BTreeMap;

    #[test]
    fn an_install_without_room_for_the_release_s_data_is_refused() {
        const MIB: u64 = 1 << 20;
        let m = |v: &[(u64, u64)]| v.iter().copied().collect::<BTreeMap<u64, u64>>();
        assert_eq!(short_of_room(&m(&[(MIB, 1000)]), &m(&[(MIB, 2000)])), None);
        // pvetest2: 13589 to bring, a full data half.
        let why = short_of_room(&m(&[(MIB, 13589)]), &m(&[(MIB, 120)])).unwrap();
        assert!(why.contains("13589") && why.contains("120 free"), "{why}");
        // Headroom: exactly the need is not enough.
        assert!(short_of_room(&m(&[(MIB, 1000)]), &m(&[(MIB, 1000)])).is_some());
        // Bulk slots are counted apart.
        assert!(short_of_room(&m(&[(MIB, 10), (8 * MIB, 500)]), &m(&[(MIB, 5000), (8 * MIB, 10)])).is_some());
        assert_eq!(short_of_room(&m(&[]), &m(&[])), None);
    }
}

/// A free name for the node's `name` set aside: `<name>@<previous>`, or with
/// `.2`, `.3`… when an earlier install already used it.
async fn aside_name(mgr: &VolumeManager, name: &str, previous: &str) -> String {
    let base = generation_name(name, previous);
    if mgr.find_volume(&base).await.is_none() {
        return base;
    }
    let mut n = 2;
    loop {
        let candidate = format!("{base}.{n}");
        if mgr.find_volume(&candidate).await.is_none() {
            return candidate;
        }
        n += 1;
    }
}

/// Rename the node's `name` aside and say so in the report.
async fn set_aside(
    mgr: &mut VolumeManager,
    report: &mut Report,
    id: VolumeId,
    name: &str,
    previous: &str,
) -> anyhow::Result<String> {
    let to = aside_name(mgr, name, previous).await;
    // A rollback copy (#565): marked, so the prune after a good boot keeps
    // the newest and lets the older go.
    let namespace = mgr.namespace(&id).to_string();
    let generation = crate::volume::rollback::next_generation(mgr, &namespace, name).await;
    mgr.rename_volume(id, &to)
        .await
        .map_err(|e| anyhow::anyhow!("renaming the node's {name} aside: {e}"))?;
    let mark = crate::volume::metadata::RollbackMark {
        of: name.to_string(),
        from: previous.to_string(),
        generation,
        set_aside_at: crate::volume::rollback::now(),
    };
    mgr.set_rollback(id, Some(mark)).map_err(|e| anyhow::anyhow!("marking the node's {name} as a rollback copy: {e}"))?;
    report.aside.push((name.to_string(), to.clone()));
    Ok(to)
}

/// Adopt the node's data half into `mgr` (which holds the release's claimed
/// image) and settle each name as the module documents. `data`/`bulk` are the
/// slabs `update_system_slab` returned; `plan` was read before it ran.
pub async fn adopt(
    mgr: &mut VolumeManager,
    data: Slab,
    bulk: Option<Slab>,
    plan: &Plan,
    policy: &HashMap<String, Policy>,
    version: &str,
    previous: &str,
) -> anyhow::Result<Report> {
    if data.slab_id() != plan.data_slab {
        anyhow::bail!("the data slab changed between the plan and the install");
    }
    // The release's data volumes, by name, before the node's arrive.
    let mut release: HashMap<String, (VolumeId, bool)> = HashMap::new();
    for (id, name, _, _) in mgr.list_volumes().await {
        if mgr.volume_role(&id) == Some(SlabRole::Data) {
            release.insert(name, (id, mgr.is_sealed(&id)));
        }
    }

    // The same id on both sides (#244): the release the disk already held,
    // installed again — a root that would not come up, an install ticket
    // over the same release. One id is one volume, and adopting keeps the
    // record already known, the claim's fresh copy: the node's bytes would
    // be left unmapped, and freed by the next GC. So the claim's copy goes
    // first and the node's record is the one adopted. A sealed one (a
    // golden) is the same bytes on both sides and stays one volume. Two
    // volumes cannot share an id, so the policy cannot set the node's aside
    // here: re-installing the release it runs is a repair, and the node's
    // data is kept.
    let mut same_id: HashSet<VolumeId> = HashSet::new();
    for (node_id, name, sealed) in &plan.volumes {
        if *sealed || mgr.get_volume(node_id).is_none() || mgr.is_sealed(node_id) {
            continue;
        }
        mgr.delete_volume(*node_id)
            .await
            .map_err(|e| anyhow::anyhow!("the claim's copy of the node's {name} ({}) could not be dropped: {e}", node_id.0))?;
        same_id.insert(*node_id);
    }

    // A release stray the claim holds itself (same id) is the claim's; the
    // others are dropped once the data half is adopted (#369).
    let strays: Vec<(VolumeId, String)> = plan
        .release_strays
        .iter()
        .filter(|(id, _)| mgr.get_volume(id).is_none())
        .cloned()
        .collect();

    // A release stray the claim holds under the same id (#451): an unchanged
    // golden, composed in by id, so the release before and this one share
    // it. The data half's record of it is what an install cut short left (an
    // earlier boot's flow-over: some extents moved, the rest on a clone
    // that is never attached again). The claim's copy is the whole golden
    // and flows in; the data half's record goes, before it is adopted, so
    // no restore can ever read it instead (the first record of an id wins).
    let stale: Vec<VolumeId> = plan
        .release_strays
        .iter()
        .filter(|(id, _)| mgr.get_volume(id).is_some())
        .map(|(id, _)| *id)
        .collect();
    let mut data = data;
    let mut bulk = bulk;
    if !stale.is_empty() {
        let (records, slots) = release_stale(&mut data, bulk.as_mut(), &stale).await?;
        tracing::info!(
            "install: {records} stale record(s) of the release's own goldens dropped from the data half, \
             {slots} of their slot(s) let go there (#451)"
        );
    }

    let mut found = vec![crate::drive::discover::FoundSlab { label: "data".into(), slab: data }];
    if let Some(b) = bulk {
        found.push(crate::drive::discover::FoundSlab { label: "bulk".into(), slab: b });
    }
    // The strays go once adopted: what their records name on an earlier
    // release's appliance slab, never attached again, is theirs, not a loss
    // (#500).
    let going: HashSet<VolumeId> = strays.iter().map(|(id, _)| *id).collect();
    let adopted = mgr
        .adopt_slabs_going(found, &going)
        .await
        .map_err(|e| anyhow::anyhow!("adopting the node's data half: {e}"))?;

    let mut report = Report {
        version: version.to_string(),
        previous: previous.to_string(),
        adopted: adopted.volumes.len() + adopted.already_known,
        ..Default::default()
    };
    for (_, name) in plan.release_strays.iter().filter(|(id, _)| stale.contains(id)) {
        report.relaid.push(name.clone());
    }
    for (id, name) in strays {
        if mgr.get_volume(&id).is_none() {
            continue;
        }
        match mgr.delete_volume(id).await {
            Ok(()) => {
                tracing::info!("install: {name} is the old release's (#369): laid again with the system half, its data-half record dropped");
                report.release_dropped.push(name);
            }
            Err(e) => tracing::warn!("install: the old release's {name} could not be dropped from the data half: {e}"),
        }
    }
    for (node_id, name, _) in &plan.volumes {
        if same_id.contains(node_id) {
            report.kept.push(name.clone());
            continue;
        }
        let Some(&(rel_id, rel_sealed)) = release.get(name) else { continue };
        if rel_id == *node_id {
            // One volume: the release's and the node's are the same id.
            continue;
        }
        if rel_sealed {
            // A golden of the release keeps its name: `slab holds` and the
            // release's clones go by it. The node's own is kept aside.
            set_aside(mgr, &mut report, *node_id, name, previous).await?;
            continue;
        }
        match policy.get(name).cloned().unwrap_or(Policy::Keep) {
            Policy::Keep => {
                // The node's stays, at its own size (#689), and takes the
                // grow policy the release's copy of it carries (#690: one
                // the release declares reaches a volume made before it).
                if let Some(g) = mgr.grow_policy(&rel_id) {
                    if mgr.grow_policy(node_id) != Some(g) {
                        let _ = mgr.set_grow_policy(*node_id, Some(g));
                        tracing::info!("install: {name} kept, and grows as the release says: up to {} bytes, {} a step (#690)", g.max, g.step);
                    }
                }
                // And its owner (#670), when it has none: a volume made
                // before releases said whose it is is claimed by the release
                // that does. One claimed already keeps its claim.
                if mgr.owner(node_id).is_none() {
                    if let Some(o) = mgr.owner(&rel_id).cloned() {
                        let (kind, owner) = (o.kind.clone(), o.name.clone());
                        if mgr.set_owner(*node_id, Some(o)).await.is_ok() {
                            tracing::info!("install: {name} kept, and claimed as the release says: {kind} {owner} (#670)");
                        }
                    }
                }
                // The release's was this boot's fresh clone of its blank,
                // and nothing has used it.
                if let Err(e) = mgr.delete_volume(rel_id).await {
                    let to = generation_name(name, version);
                    tracing::warn!("install: the release's fresh {name} could not be deleted ({e}); renamed {to}");
                    mgr.rename_volume(rel_id, &to)
                        .await
                        .map_err(|e| anyhow::anyhow!("setting the release's {name} aside: {e}"))?;
                }
                report.kept.push(name.clone());
            }
            Policy::Replace => {
                set_aside(mgr, &mut report, *node_id, name, previous).await?;
            }
            Policy::Migrate { hook } => {
                let node_volume = set_aside(mgr, &mut report, *node_id, name, previous).await?;
                report.migrations.push(InstallMigration { volume: name.clone(), node_volume, hook });
            }
        }
    }
    mgr.persist().await;
    Ok(report)
}

/// Take the release's stale goldens out of the data half (#451): their
/// records, and the slots the slot tables still give them. A moved slot's
/// generation is one higher than its source's (#277), so a slot left owned by
/// the stale golden looks newer than the claim's own copy, and the restore
/// takes it from the slot table even with no record naming it. A slot that
/// only the stale golden used is freed. One a volume of the node's shares (a
/// clone of that golden) is handed to that volume, which keeps every byte.
/// Returns the records dropped and the slots let go.
async fn release_stale(data: &mut Slab, bulk: Option<&mut Slab>, stale: &[VolumeId]) -> anyhow::Result<(usize, usize)> {
    use crate::volume::metav2;
    // Who else maps each slot of the data half, from the records as they are
    // before the stale ones go.
    let mut users: HashMap<(SlabId, u64), (VolumeId, u64)> = HashMap::new();
    let mut parity: HashSet<(SlabId, u64)> = HashSet::new();
    let mut slabs: Vec<&mut Slab> = vec![data];
    if let Some(b) = bulk {
        slabs.push(b);
    }
    for slab in slabs.iter() {
        let Some(doc) = metav2::read_slab(slab).await.map_err(|e| anyhow::anyhow!("reading slab {}'s records: {e}", slab.slab_id()))? else {
            continue;
        };
        for v in doc.volumes.iter().filter(|v| !stale.contains(&v.id)) {
            for (vext, loc) in &v.extents {
                for l in loc.legs() {
                    users.entry((l.slab_id, l.slot_idx)).or_insert((v.id, *vext));
                }
            }
            for g in v.parity.values() {
                for l in &g.legs {
                    parity.insert((l.slab_id, l.slot_idx));
                }
            }
        }
    }
    let mut records = 0;
    let mut slots = 0;
    for slab in slabs.iter_mut() {
        records += metav2::drop_volumes(slab, stale)
            .await
            .map_err(|e| anyhow::anyhow!("dropping the data half's stale records of the release's goldens: {e}"))?;
        let id = slab.slab_id();
        let in_use = slab.slots_in_use().await.map_err(|e| anyhow::anyhow!("reading slab {id}'s slot table: {e}"))?;
        for (idx, slot) in in_use {
            if !stale.contains(&slot.volume_id) {
                continue;
            }
            if let Some((vol, vext)) = users.get(&(id, idx)) {
                slab.reassign_slot(idx, *vol, *vext).await.map_err(|e| anyhow::anyhow!("slab {id} slot {idx}: {e}"))?;
            } else if parity.contains(&(id, idx)) {
                continue;
            } else {
                slab.free(idx).await.map_err(|e| anyhow::anyhow!("slab {id} slot {idx}: {e}"))?;
            }
            slots += 1;
        }
        slab.sync().await.map_err(|e| anyhow::anyhow!("slab {id}: {e}"))?;
    }
    Ok((records, slots))
}

/// `VERSION_ID` from an os-release file's bytes.
pub fn version_id(os_release: &[u8]) -> Option<String> {
    String::from_utf8_lossy(os_release).lines().find_map(|l| {
        l.strip_prefix("VERSION_ID=").map(|v| v.trim().trim_matches('"').to_string()).filter(|v| !v.is_empty())
    })
}

/// Carry the node's own volumes out of the system half into the data half
/// before the system half is laid again (#349): every extent of each one
/// still on the system slab moves to the data slab, its id, its sharing
/// (a slot every map names follows for all of them) and its record kept.
/// The data half then holds them, and `adopt` keeps them like any data
/// volume. Refused before anything moves when the data slab has no room.
pub async fn carry(device: &Arc<dyn BlockDevice>, plan: &Plan) -> anyhow::Result<Vec<String>> {
    carry_split(device, None, plan, &[]).await
}

/// [`carry`], out of a system half on `system` (#402) and off the other
/// system legs, on `legs` (#880): an extent is read from the system slab where
/// it has a leg there, else from the leg that holds it; a copy the volume's
/// record says is old ([`Plan::stale`]) only when there is no other.
pub async fn carry_split(
    device: &Arc<dyn BlockDevice>,
    system: Option<&Arc<dyn BlockDevice>>,
    plan: &Plan,
    legs: &[Arc<dyn BlockDevice>],
) -> anyhow::Result<Vec<String>> {
    if plan.carry.is_empty() {
        return Ok(Vec::new());
    }
    let started = std::time::Instant::now();
    let (data, bulk, system) = halves_split(device, system).await?;
    let data_id = data.slab_id();
    // Where the carried extents are read from, the system slab first.
    let mut from: Vec<crate::drive::discover::FoundSlab> =
        system.into_iter().map(|slab| crate::drive::discover::FoundSlab { label: "system".into(), slab }).collect();
    let (leg_slabs, _) = leg_slabs(legs).await;
    from.extend(
        leg_slabs
            .into_iter()
            .filter(|l| plan.carry_legs.contains(&l.slab.slab_id()))
            .map(|l| crate::drive::discover::FoundSlab { label: "system leg".into(), slab: l.slab }),
    );
    let plan_system = from.first().filter(|f| f.label == "system").map(|f| f.slab.slab_id());
    let sources: Vec<SlabId> = from.iter().map(|f| f.slab.slab_id()).collect();
    if let Some(gone) = plan.carry_legs.iter().find(|s| !sources.contains(s)) {
        anyhow::bail!("system leg slab {gone} no longer opens: its volumes cannot be carried (nothing moved)");
    }
    let Some(slot_size) = from.first().map(|f| f.slab.slot_size()) else {
        anyhow::bail!("the system half does not open: its volumes cannot be carried");
    };
    let mut mgr = VolumeManager::new(slot_size);
    let mut found = vec![crate::drive::discover::FoundSlab { label: "data".into(), slab: data }];
    found.append(&mut from);
    if let Some(b) = bulk {
        found.push(crate::drive::discover::FoundSlab { label: "bulk".into(), slab: b });
    }
    mgr.adopt_slabs(found).await.map_err(|e| anyhow::anyhow!("opening the halves: {e}"))?;
    let gem = mgr.gem().clone();
    let registry = mgr.registry().clone();
    let _pin = crate::volume::gem::pin_resident(&gem).await.map_err(|e| anyhow::anyhow!("loading extent maps: {e}"))?;
    let ids: Vec<VolumeId> = plan.carry.iter().map(|(id, _)| *id).collect();
    // What moves, and whether it fits: each system-half slot once (a slot a
    // golden shares with its clones is named by every map, and one move
    // rewrites all of them), in the order it lies on the disk.
    let mut todo: Vec<(VolumeId, u64, Leg)> = Vec::new();
    {
        let g = gem.read().await;
        let reg = registry.read().await;
        let mut seen: HashSet<Leg> = HashSet::new();
        for id in &ids {
            let Some(m) = g.get_volume_map(id) else { continue };
            if m.parity.values().any(|grp| grp.legs.iter().any(|l| sources.contains(&l.slab_id))) {
                anyhow::bail!("{} keeps parity in the system half: not carried automatically, move it by hand", id.0);
            }
            for (v, loc) in m.extents.iter() {
                // One leg moves; the extent's others in the system half are
                // laid again with it. One the data half holds already needs
                // no leg's copy.
                let old = |s: &SlabId| plan.stale.get(id).is_some_and(|f| f.contains(s));
                let Some(leg) = sources
                    .iter()
                    .filter(|s| !old(s))
                    .chain(sources.iter().filter(|s| old(s)))
                    .find_map(|s| loc.leg_on(*s))
                else {
                    continue;
                };
                if Some(leg.slab_id) != plan_system && loc.legs().any(|l| !sources.contains(&l.slab_id)) {
                    continue;
                }
                // Never two legs of one extent on one domain: refused here,
                // before anything moves, not half-way through.
                let others: Vec<_> = loc.legs().filter(|l| !sources.contains(&l.slab_id)).map(|l| reg.domain_of(&l.slab_id)).collect();
                if reg.collides(&data_id, &others, crate::placement::domain::DEFAULT_RUNG) {
                    anyhow::bail!(
                        "{} extent {v}: the data half shares a failure domain with its other leg; not carried \
                         automatically (nothing moved), move it by hand",
                        id.0
                    );
                }
                if seen.insert(leg) {
                    todo.push((*id, v, leg));
                }
            }
        }
    }
    todo.sort_by_key(|(_, _, l)| (sources.iter().position(|s| *s == l.slab_id), l.slot_idx));
    let free = registry.read().await.get(&data_id).map(|s| s.free_slots()).unwrap_or(0);
    if todo.len() as u64 > free {
        anyhow::bail!(
            "the data half has room for {free} extent(s) and the node's volumes in the system half need {}: \
             not installing over this disk (nothing moved); make room or move them by hand",
            todo.len()
        );
    }
    let slot_size = slot_size.max(1);
    let total = todo.len() as u64;
    let opened = started.elapsed();
    println!(
        "Install: carrying {} volume(s) of the node's out of the system half: {total} slot(s), {} MiB, \
         written in slot order (#723)",
        ids.len(),
        (total * slot_size) >> 20
    );
    // A window of sources read together, written as long runs in the data
    // half's slot order and read back, the maps rewritten once a window
    // (#723: on a drive-managed SMR disk an extent at a time, with a table
    // write for each of its shares, took a minute for a node's clones).
    let engine = crate::placement::PlacementEngine::new();
    let rotational = registry.read().await.get(&data_id).is_some_and(|s| s.device().rotational());
    let run_bytes: u64 = if rotational { CARRY_RUN_BYTES_ROTATIONAL } else { CARRY_RUN_BYTES };
    let per_window = ((2 * run_bytes) / slot_size).max(1) as usize;
    let copy_started = std::time::Instant::now();
    let mut said = std::time::Instant::now();
    let (mut done, mut moved, mut zeroed) = (0u64, 0u64, 0u64);
    for window in todo.chunks(per_window) {
        let mut held = Vec::with_capacity(window.len());
        for (id, v, leg) in window {
            let Some(f) = crate::volume::fence::try_exclusive(*leg) else {
                anyhow::bail!("carrying {} extent {v}: its slot is in use by an I/O", id.0);
            };
            held.push((*id, *v, *leg, f));
        }
        let items: Vec<_> = held.iter().map(|(id, v, l, f)| (*id, *v, *l, f)).collect();
        let (outs, _) = engine
            .migrate_window_unlocked(&gem, &registry, &items, data_id, run_bytes, CARRY_READS_AT_ONCE, true)
            .await;
        for ((id, v, _, _), res) in items.iter().zip(outs) {
            match res {
                Ok(crate::placement::WindowMove::Moved { .. }) => moved += 1,
                Ok(crate::placement::WindowMove::Zeroed) => zeroed += 1,
                // Another carried map shares the slot and it moved already.
                Err(crate::placement::PlacementError::ExtentNotFound { .. }) => {}
                Err(e) => anyhow::bail!("carrying {} extent {v}: {e}", id.0),
            }
        }
        drop(held);
        done += window.len() as u64;
        if said.elapsed() >= CARRY_SAY_EVERY && done < total {
            said = std::time::Instant::now();
            let secs = copy_started.elapsed().as_secs_f64().max(0.001);
            println!(
                "Install: carrying: {done} of {total} slot(s), {} of {} MiB, {:.1} MB/s",
                (moved * slot_size) >> 20,
                (total * slot_size) >> 20,
                (moved * slot_size) as f64 / secs / 1e6
            );
        }
    }
    let copied = copy_started.elapsed();
    drop(_pin);
    mgr.keep_metadata_in_first(&[data_id]);
    let record_started = std::time::Instant::now();
    mgr.persist_checked().await.map_err(|e| anyhow::anyhow!("recording the carried volumes: {e}"))?;
    let secs = copied.as_secs_f64().max(0.001);
    println!(
        "Install: carried {} volume(s) into the data half: {moved} slot(s) copied ({} MiB, {:.1} MB/s), \
         {zeroed} all-zero slot(s) unmapped; {:.1}s in all (opening {:.1}s, copying {:.1}s, recording {:.1}s) (#723)",
        ids.len(),
        (moved * slot_size) >> 20,
        (moved * slot_size) as f64 / secs / 1e6,
        started.elapsed().as_secs_f64(),
        opened.as_secs_f64(),
        copied.as_secs_f64(),
        record_started.elapsed().as_secs_f64(),
    );
    Ok(plan.carry.iter().map(|(_, n)| n.clone()).collect())
}

/// A carry's write run on a rotating data half (#723), as the flow-over's
/// (`flow_run_bytes`): long enough that a drive-managed SMR disk sees a
/// stream, not scattered writes.
const CARRY_RUN_BYTES_ROTATIONAL: u64 = 64 << 20;
/// … and on an SSD.
const CARRY_RUN_BYTES: u64 = 32 << 20;
/// Sources read at once: the system half is on the same disk, in slot order.
const CARRY_READS_AT_ONCE: usize = 8;
/// How often a carry says how far it is.
const CARRY_SAY_EVERY: std::time::Duration = std::time::Duration::from_secs(10);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_id_reads_quoted_and_bare() {
        assert_eq!(version_id(b"NAME=x\nVERSION_ID=\"11.91\"\n").as_deref(), Some("11.91"));
        assert_eq!(version_id(b"VERSION_ID=11.90").as_deref(), Some("11.90"));
        assert_eq!(version_id(b"NAME=x\n"), None);
    }
}

/// The node's release generations after an install (#311): the release is
/// current, complete, with what it kept and what is left to migrate. Nothing
/// staged survives an install (it was staged against the release replaced),
/// and there is no previous one to roll back to: the system half it lived in
/// was laid again.
pub fn generations_after(report: &Report, at: u64) -> crate::image::stage::Generations {
    crate::image::stage::Generations {
        current: Some(crate::image::stage::Generation {
            version: report.version.clone(),
            volumes: Vec::new(),
            complete: true,
            pallet: None,
            migrations: report.migrations.iter().map(|m| m.as_migration()).collect(),
            kept: report.kept.clone(),
            source: Some("install".into()),
            at,
        }),
        staged: None,
        previous: None,
    }
}
