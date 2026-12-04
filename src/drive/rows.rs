//! Drive rows outside the mpt card (#612): every NVMe controller
//! (`/sys/class/nvme`) and every SATA port of an AHCI or other libata host
//! (`/sys/class/ata_port`), with the drive on each. Read from sysfs only;
//! `$STORMBLOCK_SYSFS` stands in for `/sys`.

use std::path::{Path, PathBuf};

use serde::Serialize;

/// One NVMe controller.
#[derive(Debug, Clone, Default, Serialize, PartialEq)]
pub struct NvmeRow {
    pub controller: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub serial: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub firmware: Option<String>,
    /// `pcie`, `tcp`, `rdma`, `fc` or `loop`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub transport: Option<String>,
    /// Its PCI address, or a fabric controller's `traddr=…,trsvcid=…`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub address: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub state: Option<String>,
    /// The namespaces' block devices.
    pub namespaces: Vec<String>,
}

/// One libata port.
#[derive(Debug, Clone, Default, Serialize, PartialEq)]
pub struct AtaRow {
    pub port: String,
    /// The SCSI host it is.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
    /// The link's negotiated speed (`6.0 Gbps`, `<unknown>` when nothing is
    /// linked).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub link_speed: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub link_limit: Option<String>,
    /// The block devices behind it.
    pub devices: Vec<String>,
}

fn sys_root() -> PathBuf {
    PathBuf::from(std::env::var("STORMBLOCK_SYSFS").unwrap_or_else(|_| "/sys".into()))
}

fn read(p: &Path) -> Option<String> {
    std::fs::read_to_string(p).ok().map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
}

fn names(p: &Path) -> Vec<String> {
    let mut v: Vec<String> = std::fs::read_dir(p).map(|d| d.flatten().map(|e| e.file_name().to_string_lossy().to_string()).collect()).unwrap_or_default();
    v.sort();
    v
}

/// The number in `nvme12` or `ata3`, for ordering.
fn num(s: &str) -> u64 {
    s.trim_start_matches(|c: char| !c.is_ascii_digit()).parse().unwrap_or(u64::MAX)
}

pub fn nvme_rows() -> Vec<NvmeRow> {
    nvme_rows_under(&sys_root())
}

pub fn nvme_rows_under(sys: &Path) -> Vec<NvmeRow> {
    let base = sys.join("class/nvme");
    let mut v: Vec<NvmeRow> = names(&base)
        .into_iter()
        .filter(|n| n.starts_with("nvme"))
        .map(|n| {
            let c = base.join(&n);
            // A namespace is `nvme0n1`, or `nvme0c0n1` under a multipath head.
            let namespaces = names(&c).into_iter().filter(|x| x.starts_with(&format!("{n}n")) || x.starts_with(&format!("{n}c"))).collect();
            NvmeRow {
                model: read(&c.join("model")),
                serial: read(&c.join("serial")),
                firmware: read(&c.join("firmware_rev")),
                transport: read(&c.join("transport")),
                address: read(&c.join("address")),
                state: read(&c.join("state")),
                namespaces,
                controller: n,
            }
        })
        .collect();
    v.sort_by_key(|r| num(&r.controller));
    v
}

pub fn ata_rows() -> Vec<AtaRow> {
    ata_rows_under(&sys_root())
}

/// Each port's host from its device path (`…/ata3/host2`), and the block
/// devices whose device path runs through `/ataN/`.
pub fn ata_rows_under(sys: &Path) -> Vec<AtaRow> {
    let base = sys.join("class/ata_port");
    let blocks: Vec<(String, String)> = names(&sys.join("block"))
        .into_iter()
        .filter_map(|b| {
            let real = std::fs::canonicalize(sys.join("block").join(&b).join("device")).ok()?;
            Some((b, real.to_string_lossy().to_string()))
        })
        .collect();
    let mut v: Vec<AtaRow> = names(&base)
        .into_iter()
        .filter(|n| n.starts_with("ata"))
        .map(|n| {
            let dev = std::fs::canonicalize(base.join(&n).join("device")).ok();
            let host = dev.as_ref().and_then(|d| names(d).into_iter().find(|x| x.starts_with("host")));
            // The port's first link (link3, or link3.0 behind a port multiplier).
            let link = dev.as_ref().and_then(|d| names(d).into_iter().find(|x| x.starts_with("link")));
            let lp = link.as_ref().map(|l| sys.join("class/ata_link").join(l));
            let marker = format!("/{n}/");
            AtaRow {
                host,
                link_speed: lp.as_ref().and_then(|p| read(&p.join("sata_spd"))),
                link_limit: lp.as_ref().and_then(|p| read(&p.join("sata_spd_limit"))),
                devices: blocks.iter().filter(|(_, p)| p.contains(&marker)).map(|(b, _)| b.clone()).collect(),
                port: n,
            }
        })
        .collect();
    v.sort_by_key(|r| num(&r.port));
    v
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    #[test]
    fn nvme_controllers_and_their_namespaces() {
        let d = tempfile::TempDir::new().unwrap();
        for (n, model, tr) in [("nvme10", "fabric", "tcp"), ("nvme2", "SAMSUNG MZQL2960", "pcie")] {
            let c = d.path().join("class/nvme").join(n);
            std::fs::create_dir_all(c.join(format!("{n}n1"))).unwrap();
            std::fs::write(c.join("model"), format!("{model}   \n")).unwrap();
            std::fs::write(c.join("transport"), format!("{tr}\n")).unwrap();
            std::fs::write(c.join("state"), "live\n").unwrap();
        }
        let r = nvme_rows_under(d.path());
        assert_eq!(r.iter().map(|x| x.controller.as_str()).collect::<Vec<_>>(), vec!["nvme2", "nvme10"], "by number");
        assert_eq!((r[0].model.as_deref(), r[0].transport.as_deref()), (Some("SAMSUNG MZQL2960"), Some("pcie")));
        assert_eq!(r[1].namespaces, vec!["nvme10n1".to_string()]);
    }

    #[test]
    fn ata_ports_their_link_and_drive() {
        let d = tempfile::TempDir::new().unwrap();
        let s = d.path();
        let pci = s.join("devices/pci0000:00/0000:00:17.0");
        for (n, h, spd) in [("ata1", "host0", "6.0 Gbps"), ("ata2", "host1", "<unknown>")] {
            let port = pci.join(n);
            std::fs::create_dir_all(port.join(h)).unwrap();
            std::fs::create_dir_all(port.join(format!("link{}", &n[3..]))).unwrap();
            std::fs::create_dir_all(s.join("class/ata_port").join(n)).unwrap();
            symlink(&port, s.join("class/ata_port").join(n).join("device")).unwrap();
            let l = s.join("class/ata_link").join(format!("link{}", &n[3..]));
            std::fs::create_dir_all(&l).unwrap();
            std::fs::write(l.join("sata_spd"), format!("{spd}\n")).unwrap();
        }
        let disk = pci.join("ata1/host0/target0:0:0/0:0:0:0");
        std::fs::create_dir_all(&disk).unwrap();
        std::fs::create_dir_all(s.join("block/sda")).unwrap();
        symlink(&disk, s.join("block/sda/device")).unwrap();
        let r = ata_rows_under(s);
        assert_eq!(r.len(), 2);
        assert_eq!((r[0].port.as_str(), r[0].host.as_deref(), r[0].link_speed.as_deref()), ("ata1", Some("host0"), Some("6.0 Gbps")));
        assert_eq!(r[0].devices, vec!["sda".to_string()]);
        assert!(r[1].devices.is_empty());
        assert_eq!(r[1].link_speed.as_deref(), Some("<unknown>"));
    }
}
