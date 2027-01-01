//! One GPT partition as the engine's drive (#894).
//!
//! StormCOS Lite installs beside other partitions of one disk, so what the
//! engine has there is a partition and not a drive. The kernel's partition
//! device is opened like a drive, and the kernel keeps every read and write
//! inside it. This module is what a partition needs besides:
//! - **its name**: `PARTLABEL=`, `PARTUUID=` or `PARTTYPE=` wherever a device
//!   path is taken, read from the disks' own tables, so no udev is needed;
//!   `/dev/disk/by-partlabel/…` and `by-partuuid/…` are read the same way
//!   where the link is not there. More than one match is an error;
//! - **what may be formatted** ([`format_check`]);
//! - **what it has from its disk, and what it has not** ([`PartitionMember`]).
//!
//! The disk's table, its two copies and every other partition are never
//! written by any of it.

use std::path::{Path, PathBuf};

use serde::Serialize;
use uuid::Uuid;

use super::{DriveError, DriveResult};
use crate::pallet::gpt::Gpt;

/// How a partition is named other than by its device.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Named {
    Label(String),
    Partuuid(Uuid),
    Type(Uuid),
}

impl std::fmt::Display for Named {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Named::Label(l) => write!(f, "PARTLABEL={l}"),
            Named::Partuuid(u) => write!(f, "PARTUUID={u}"),
            Named::Type(u) => write!(f, "PARTTYPE={u}"),
        }
    }
}

impl Named {
    /// `None`: a path like any other.
    pub fn parse(path: &str) -> Option<Result<Named, String>> {
        let uuid = |s: &str| s.parse::<Uuid>().map_err(|_| format!("{path}: {s:?} is no UUID"));
        if let Some(l) = path.strip_prefix("PARTLABEL=") {
            return Some(if l.is_empty() { Err(format!("{path}: no name")) } else { Ok(Named::Label(l.into())) });
        }
        if let Some(u) = path.strip_prefix("PARTUUID=") {
            return Some(uuid(u).map(Named::Partuuid));
        }
        if let Some(u) = path.strip_prefix("PARTTYPE=") {
            return Some(uuid(u).map(Named::Type));
        }
        None
    }

    /// udev's link, where udev has not made it. A name udev would have
    /// escaped (`\x20`) is left to udev.
    fn of_link(path: &str) -> Option<Named> {
        if let Some(l) = path.strip_prefix("/dev/disk/by-partlabel/") {
            return (!l.is_empty() && !l.contains(['\\', '/'])).then(|| Named::Label(l.into()));
        }
        path.strip_prefix("/dev/disk/by-partuuid/")?.parse().ok().map(Named::Partuuid)
    }

    fn is(&self, e: &crate::pallet::gpt::GptEntry) -> bool {
        match self {
            Named::Label(l) => e.name == *l,
            Named::Partuuid(u) => e.uuid() == *u,
            Named::Type(u) => Uuid::from_bytes_le(e.type_guid) == *u,
        }
    }
}

/// The device `path` names: itself, or for a partition's name the partition's
/// device. A path under `/dev` that is not there is an error here, so that
/// nothing later makes a file of it.
pub async fn resolve(path: &str) -> DriveResult<String> {
    let named = match Named::parse(path) {
        Some(n) => Some(n.map_err(|e| DriveError::Other(anyhow::anyhow!(e)))?),
        None if Path::new(path).exists() => None,
        None => Named::of_link(path),
    };
    if let Some(n) = named {
        return find(&n, Path::new("/sys"), Path::new("/dev"))
            .await
            .map_err(|e| DriveError::Io(std::io::Error::new(std::io::ErrorKind::NotFound, e)));
    }
    if path.starts_with("/dev/") && !path.starts_with("/dev/shm/") && !Path::new(path).exists() {
        return Err(DriveError::Io(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            format!("{path} does not exist"),
        )));
    }
    Ok(path.to_string())
}

/// At start: wait up to `budget` for a partition named by `path`, whose disk
/// may still be coming. Any other path is not waited for.
pub async fn wait_for(path: &str, budget: std::time::Duration) {
    if Named::parse(path).is_none() && !path.starts_with("/dev/disk/by-part") {
        return;
    }
    let until = std::time::Instant::now() + budget;
    while resolve(path).await.is_err() && std::time::Instant::now() < until {
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
    }
}

/// The partitions the kernel has of disk `name`: number and device name.
fn partitions_of(sys: &Path, name: &str) -> Vec<(u32, String)> {
    let mut out: Vec<(u32, String)> = std::fs::read_dir(sys.join("block").join(name))
        .map(|rd| {
            rd.flatten()
                .filter_map(|e| {
                    let n = std::fs::read_to_string(e.path().join("partition")).ok()?.trim().parse().ok()?;
                    Some((n, e.file_name().to_string_lossy().into_owned()))
                })
                .collect()
        })
        .unwrap_or_default();
    out.sort();
    out
}

/// The one partition `named` names, on any disk of this machine. Our own
/// exports are not looked at: a volume may hold a whole disk's image, with a
/// partition of the same name.
pub async fn find(named: &Named, sys: &Path, devdir: &Path) -> Result<String, String> {
    let mut disks: Vec<String> = std::fs::read_dir(sys.join("block"))
        .map(|rd| rd.flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect())
        .unwrap_or_default();
    disks.sort();
    let mut found = Vec::new();
    let mut unread = Vec::new();
    for disk in disks.iter().filter(|d| !["ublkb", "zram", "ram"].iter().any(|p| d.starts_with(p))) {
        let parts = partitions_of(sys, disk);
        if parts.is_empty() {
            continue;
        }
        let path = devdir.join(disk).to_string_lossy().into_owned();
        let gpt = match super::open_device(&path, true).await {
            Ok(dev) => Gpt::read(&dev).await.map_err(|e| e.to_string()),
            Err(e) => Err(e.to_string()),
        };
        let gpt = match gpt {
            Ok(g) => g,
            Err(e) => {
                unread.push(format!("{path}: {e}"));
                continue;
            }
        };
        for (i, e) in gpt.partitions().filter(|(_, e)| named.is(e)) {
            let Some((_, part)) = parts.iter().find(|(n, _)| *n as usize == i + 1) else {
                unread.push(format!("{path}: partition {} is in the table and the kernel has none", i + 1));
                continue;
            };
            let start = std::fs::read_to_string(sys.join("block").join(disk).join(part).join("start"))
                .ok()
                .and_then(|s| s.trim().parse::<u64>().ok());
            if start.is_some_and(|s| s * 512 != e.start_bytes(gpt.block_size)) {
                return Err(format!("{named}: the kernel has {part} where the table no longer has it: read the table again (partx -u {path})"));
            }
            found.push(devdir.join(part).to_string_lossy().into_owned());
        }
    }
    match found.len() {
        1 => Ok(found.remove(0)),
        0 if unread.is_empty() => Err(format!("{named}: no partition of this machine is named so")),
        0 => Err(format!("{named}: no partition found; not read: {}", unread.join("; "))),
        _ => Err(format!("{named} names {} partitions ({}): name one by PARTUUID=", found.len(), found.join(", "))),
    }
}

/// A partition opened as a drive, and what that means.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PartitionMember {
    /// Its disk's device, and the disk's size.
    pub disk: String,
    pub disk_bytes: u64,
    pub number: u32,
    /// Its name in the table, when the kernel says it.
    pub name: String,
    pub start_bytes: u64,
    pub size_bytes: u64,
    /// Read from the disk it is on.
    pub from_disk: &'static [&'static str],
    /// What a whole drive has and a partition has not: the disk's owner has it.
    pub not_applicable: &'static [&'static str],
}

const FROM_DISK: &[&str] = &["serial", "model", "wwn", "rotational", "smart", "sector size"];
const NOT_APPLICABLE: &[&str] = &[
    "the partition table and its copies",
    "boot files (ESP, boot pallets)",
    "discard of the whole disk",
    "low-level format, firmware",
];

/// The partition at `path`; `None` for anything else.
pub fn info(path: &str) -> Option<PartitionMember> {
    let name = std::fs::canonicalize(path).ok()?.file_name()?.to_str()?.to_string();
    info_in(Path::new("/sys"), &name)
}

pub fn info_in(sys: &Path, name: &str) -> Option<PartitionMember> {
    let class = sys.join("class/block").join(name);
    let node: PathBuf = std::fs::canonicalize(&class).unwrap_or(class);
    let num = |p: &Path| std::fs::read_to_string(p).ok().and_then(|s| s.trim().parse::<u64>().ok());
    let number = num(&node.join("partition"))? as u32;
    let disk = node.parent()?;
    let uevent = std::fs::read_to_string(node.join("uevent")).unwrap_or_default();
    Some(PartitionMember {
        disk: format!("/dev/{}", disk.file_name()?.to_str()?),
        // sysfs counts 512-byte sectors whatever the disk's are.
        disk_bytes: num(&disk.join("size")).unwrap_or(0) * 512,
        number,
        name: uevent.lines().find_map(|l| l.strip_prefix("PARTNAME=")).unwrap_or_default().to_string(),
        start_bytes: num(&node.join("start")).unwrap_or(0) * 512,
        size_bytes: num(&node.join("size")).unwrap_or(0) * 512,
        from_disk: FROM_DISK,
        not_applicable: NOT_APPLICABLE,
    })
}

impl PartitionMember {
    /// What its slab leaves room to grow to: four times its size, as a
    /// node's data half does, and never more than the disk.
    pub fn growth(&self) -> u64 {
        self.size_bytes.saturating_mul(4).min(self.disk_bytes).max(self.size_bytes)
    }
}

/// What a block device holds and who has it, for [`may_format`].
#[derive(Debug, Default)]
pub struct Found {
    pub member: Option<PartitionMember>,
    /// The partitions of a whole disk.
    pub partitions: Vec<String>,
    /// Why it is in use: a mount, another engine.
    pub in_use: Option<String>,
    /// What a partition holds that a format would destroy.
    pub holds: Option<String>,
}

/// The rule. In use is refused whatever is said; the rest wants `force`.
pub fn may_format(path: &str, f: &Found, force: bool) -> Result<(), String> {
    if let Some(why) = &f.in_use {
        return Err(format!("refusing to format {path}: {why}"));
    }
    if let Some(m) = &f.member {
        if m.start_bytes % 4096 != 0 {
            return Err(format!(
                "refusing to format {path}: it starts at byte {} of {}, not on 4096: every 4096-byte write would cross two of the disk's blocks. Lay it on 1 MiB",
                m.start_bytes, m.disk
            ));
        }
    }
    if force {
        return Ok(());
    }
    if !f.partitions.is_empty() {
        return Err(format!(
            "refusing to format {path}: it is a whole disk with partitions ({}), and a format overwrites its partition table. \
             Name one partition, or say force (--force) to take the disk",
            f.partitions.join(", ")
        ));
    }
    if let Some(what) = &f.holds {
        return Err(format!("refusing to format {path}: it holds {what}. Say force (--force) to destroy that"));
    }
    Ok(())
}

/// Whether `path` (a device, as [`resolve`] gives it) may be formatted as a
/// slab, and the partition it is. Anything but a block device may.
pub async fn format_check(path: &str, force: bool) -> Result<Option<PartitionMember>, String> {
    if !super::is_block_device(path) {
        return Ok(None);
    }
    let name = std::fs::canonicalize(path)
        .ok()
        .and_then(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()))
        .unwrap_or_default();
    let member = info_in(Path::new("/sys"), &name);
    let mut found = Found {
        in_use: in_use(path, &name),
        partitions: partitions_of(Path::new("/sys"), &name).into_iter().map(|(_, p)| p).collect(),
        ..Default::default()
    };
    if member.is_some() {
        found.holds = held_by(path).await?;
    }
    found.member = member;
    may_format(path, &found, force)?;
    Ok(found.member)
}

/// A mount, swap, or another storm engine with the device open. A process of
/// any other name is not counted: udev opens a new partition to look at it.
fn in_use(path: &str, name: &str) -> Option<String> {
    crate::mgmt::ublk_export::in_use(path).map(|w| format!("it {w}")).or_else(|| engine_on(name))
}

/// Another storm process that has device `name`, or a partition of it, open.
pub fn engine_on(name: &str) -> Option<String> {
    crate::mgmt::drive_busy::process_reasons(Path::new("/proc"), Path::new("/dev"), Path::new("/sys"), name)
        .into_iter()
        .find(|r| r.contains("(storm"))
}

/// What a partition holds: a slab of ours, opening or not, or a signature.
async fn held_by(path: &str) -> Result<Option<String>, String> {
    let dev = super::open_device(path, true).await.map_err(|e| format!("{path}: {e}"))?;
    let mut head = vec![0u8; dev.capacity_bytes().min(1 << 20) as usize];
    dev.read(0, &mut head).await.map_err(|e| format!("{path} cannot be read: {e}"))?;
    if head.starts_with(&super::slab::SLAB_MAGIC) {
        return Ok(Some(match super::slab::Slab::open(dev).await {
            Ok(s) => format!("a StormBlock slab ({}, {} of {} slots used)", s.slab_id(), s.allocated_slots(), s.total_slots()),
            Err(e) => format!("a StormBlock slab that does not open ({e})"),
        }));
    }
    let signs = crate::mgmt::drive_offer::signatures(&head);
    Ok((!signs.is_empty()).then(|| signs.join(", ")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::drive::{filedev::FileDevice, BlockDevice};
    use std::sync::Arc;

    const MIB: u64 = 1 << 20;

    /// A disk file with an ESP and one partition named `stormblock`, and the
    /// sysfs tree the kernel would show for it. Its table is given back.
    async fn disk(root: &Path, name: &str) -> Gpt {
        let (sys, dev) = (root.join("sys"), root.join("dev"));
        std::fs::create_dir_all(&dev).unwrap();
        let d: Arc<dyn BlockDevice> =
            Arc::new(FileDevice::open_with_capacity(dev.join(name).to_str().unwrap(), 64 * MIB).await.unwrap());
        let mut g = Gpt::create_with_lba(&d, 512);
        g.allocate("EFI", crate::image::type_guid::ESP, 8 * MIB, 0).unwrap();
        g.allocate("stormblock", crate::image::type_guid::SLAB_DATA, 16 * MIB, 0).unwrap();
        g.write(&d).await.unwrap();
        let b = sys.join("block").join(name);
        for (i, e) in g.partitions() {
            let p = b.join(format!("{name}{}", i + 1));
            std::fs::create_dir_all(&p).unwrap();
            std::fs::write(p.join("partition"), format!("{}\n", i + 1)).unwrap();
            std::fs::write(p.join("start"), format!("{}\n", e.first_lba)).unwrap();
            std::fs::write(p.join("size"), format!("{}\n", e.block_count())).unwrap();
            std::fs::write(p.join("uevent"), format!("DEVTYPE=partition\nPARTN={}\nPARTNAME={}\n", i + 1, e.name)).unwrap();
            std::fs::create_dir_all(sys.join("class/block")).unwrap();
            std::os::unix::fs::symlink(&p, sys.join("class/block").join(format!("{name}{}", i + 1))).unwrap();
        }
        std::fs::write(b.join("size"), format!("{}\n", 64 * MIB / 512)).unwrap();
        g
    }

    #[tokio::test]
    async fn a_partition_is_found_by_its_name_its_uuid_and_its_type() {
        let t = tempfile::TempDir::new().unwrap();
        let (sys, dev) = (t.path().join("sys"), t.path().join("dev"));
        let g = disk(t.path(), "sda").await;
        let want = dev.join("sda2").to_string_lossy().into_owned();
        let e = &g.entries[1];
        let label = Named::parse("PARTLABEL=stormblock").unwrap().unwrap();
        for n in [label.clone(), Named::Partuuid(e.uuid()), Named::Type(Uuid::from_bytes_le(crate::image::type_guid::SLAB_DATA))] {
            assert_eq!(find(&n, &sys, &dev).await.unwrap(), want, "{n}");
        }
        assert!(find(&Named::Label("pods".into()), &sys, &dev).await.unwrap_err().contains("no partition"));

        let m = info_in(&sys, "sda2").unwrap();
        assert_eq!((m.disk.as_str(), m.number, m.name.as_str()), ("/dev/sda", 2, "stormblock"));
        assert_eq!((m.start_bytes, m.size_bytes, m.disk_bytes), (e.start_bytes(512), 16 * MIB, 64 * MIB));
        assert_eq!(m.growth(), 64 * MIB);
        assert!(info_in(&sys, "sda").is_none(), "a disk is no partition");

        // Our own export with such a disk inside is not looked at; a second
        // disk with one is, and then nothing says which.
        disk(t.path(), "ublkb4").await;
        assert_eq!(find(&label, &sys, &dev).await.unwrap(), want);
        disk(t.path(), "sdb").await;
        let e = find(&label, &sys, &dev).await.unwrap_err();
        assert!(e.contains("names 2 partitions") && e.contains("sdb2"), "{e}");
    }

    /// The kernel still has the table from before: the device is not where
    /// the table says, and writing there would be writing elsewhere.
    #[tokio::test]
    async fn a_partition_the_kernel_has_elsewhere_is_refused() {
        let t = tempfile::TempDir::new().unwrap();
        disk(t.path(), "sda").await;
        std::fs::write(t.path().join("sys/block/sda/sda2/start"), "4096\n").unwrap();
        let e = find(&Named::Label("stormblock".into()), &t.path().join("sys"), &t.path().join("dev")).await.unwrap_err();
        assert!(e.contains("partx -u"), "{e}");
    }

    #[test]
    fn names_are_told_from_paths() {
        assert!(Named::parse("/dev/sda4").is_none());
        assert!(Named::parse("PARTUUID=x").unwrap().is_err());
        assert!(Named::parse("PARTLABEL=").unwrap().is_err());
        assert_eq!(Named::of_link("/dev/disk/by-partlabel/stormblock"), Some(Named::Label("stormblock".into())));
        assert_eq!(Named::of_link("/dev/disk/by-partlabel/a\\x20b"), None);
        assert_eq!(Named::of_link("/dev/sda4"), None);
    }

    #[tokio::test]
    async fn nothing_is_made_of_a_device_that_is_not_there() {
        let p = "/dev/no-such-drive-894";
        assert!(resolve(p).await.is_err());
        assert!(crate::drive::open_one_drive(p).await.is_err());
        assert!(!Path::new(p).exists());
    }

    /// The partition made longer: its slab takes the room and keeps what it
    /// has. Made shorter than its slab: it does not open, and is not changed.
    #[tokio::test]
    async fn a_slab_follows_a_longer_partition_and_refuses_a_shorter_one() {
        use crate::drive::slab::{Slab, SlabFormat};
        let t = tempfile::TempDir::new().unwrap();
        let p = t.path().join("part");
        let path = p.to_str().unwrap();
        let open = || async { Arc::new(FileDevice::open(path).await.unwrap()) as Arc<dyn BlockDevice> };
        let len = |n: u64| std::fs::OpenOptions::new().write(true).open(&p).unwrap().set_len(n).unwrap();
        std::fs::File::create(&p).unwrap();
        len(64 * MIB);
        let fmt = SlabFormat::new(MIB, crate::placement::topology::StorageTier::Hot).with_metadata(2 * MIB).with_growth(256 * MIB);
        let was = Slab::format_with(open().await, fmt).await.unwrap().total_slots();

        len(128 * MIB);
        let mut s = Slab::open(open().await).await.unwrap();
        assert_eq!(s.grow().await.unwrap(), 64);
        drop(s);
        assert_eq!(Slab::open(open().await).await.unwrap().total_slots(), was + 64);

        len(100 * MIB);
        let before = std::fs::read(&p).unwrap();
        let e = Slab::open(open().await).await.err().expect("refused").to_string();
        assert!(e.contains("made smaller"), "{e}");
        assert!(std::fs::read(&p).unwrap() == before, "and not changed");
        len(128 * MIB);
        assert_eq!(Slab::open(open().await).await.unwrap().total_slots(), was + 64, "given its length back, it opens");
    }

    #[test]
    fn what_may_be_formatted() {
        let m = |start| PartitionMember {
            disk: "/dev/sda".into(),
            disk_bytes: 1 << 40,
            number: 4,
            name: "stormblock".into(),
            start_bytes: start,
            size_bytes: 1 << 35,
            from_disk: FROM_DISK,
            not_applicable: NOT_APPLICABLE,
        };
        let f = Found { member: Some(m(MIB)), ..Default::default() };
        assert!(may_format("/dev/sda4", &f, false).is_ok());
        let f = Found { member: Some(m(MIB)), holds: Some("an XFS filesystem".into()), ..Default::default() };
        assert!(may_format("/dev/sda4", &f, false).unwrap_err().contains("XFS"));
        assert!(may_format("/dev/sda4", &f, true).is_ok());
        let f = Found { member: Some(m(MIB)), in_use: Some("it is mounted at /".into()), ..Default::default() };
        assert!(may_format("/dev/sda4", &f, true).unwrap_err().contains("mounted at /"), "never with force");
        let f = Found { member: Some(m(512)), ..Default::default() };
        assert!(may_format("/dev/sda4", &f, true).unwrap_err().contains("4096"));
        let f = Found { partitions: vec!["sda1".into(), "sda2".into()], ..Default::default() };
        assert!(may_format("/dev/sda", &f, false).unwrap_err().contains("partition table"));
        assert!(may_format("/dev/sda", &f, true).is_ok());
        assert!(may_format("/dev/sdb", &Found::default(), false).is_ok());
    }
}
