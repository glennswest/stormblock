//! Enclosure slots as Linux's `ses` driver gives them (#612):
//! `/sys/class/enclosure/<scsi addr>/<component>/` with `type`, `slot`,
//! `status`, `locate`, `fault`, `active` and a `device` link to the drive
//! in it. The locate LED is set by writing `locate`. Nothing else is
//! changed: the shelf's temperature, fan, PSU and voltage elements are not
//! in sysfs (SES page 2 through sg would be needed for those).

use std::path::{Path, PathBuf};

use serde::Serialize;

/// One slot (an array device or device slot component).
#[derive(Debug, Clone, Default, Serialize, PartialEq)]
pub struct Slot {
    /// The enclosure's logical identifier (`id`), as the card names it.
    pub enclosure: String,
    /// The enclosure's SCSI address in sysfs.
    pub enclosure_addr: String,
    /// The component's name in sysfs (the slot's descriptor, or its index).
    pub component: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub slot: Option<u32>,
    #[serde(rename = "type")]
    pub kind: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub locate: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fault: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub active: Option<bool>,
    /// The block devices of the drive in it.
    pub devices: Vec<String>,
}

fn sys_root() -> PathBuf {
    PathBuf::from(std::env::var("STORMBLOCK_SYSFS").unwrap_or_else(|_| "/sys".into()))
}

fn read(p: &Path) -> Option<String> {
    std::fs::read_to_string(p).ok().map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
}

fn flag(p: &Path) -> Option<bool> {
    read(p).and_then(|s| s.parse::<u8>().ok()).map(|v| v != 0)
}

/// Every slot of every enclosure, ordered by enclosure and slot.
pub fn slots() -> Vec<Slot> {
    slots_under(&sys_root())
}

pub fn slots_under(sys: &Path) -> Vec<Slot> {
    let mut out = Vec::new();
    let Ok(encs) = std::fs::read_dir(sys.join("class/enclosure")) else { return out };
    for e in encs.flatten() {
        let ep = e.path();
        let addr = e.file_name().to_string_lossy().to_string();
        let id = read(&ep.join("id")).unwrap_or_else(|| addr.clone());
        let Ok(comps) = std::fs::read_dir(&ep) else { continue };
        for c in comps.flatten() {
            let cp = c.path();
            let Some(kind) = read(&cp.join("type")) else { continue };
            let devices = std::fs::read_dir(cp.join("device/block"))
                .map(|d| d.flatten().map(|b| b.file_name().to_string_lossy().to_string()).collect::<Vec<_>>())
                .unwrap_or_default();
            out.push(Slot {
                enclosure: id.clone(),
                enclosure_addr: addr.clone(),
                component: c.file_name().to_string_lossy().to_string(),
                slot: read(&cp.join("slot")).and_then(|s| s.parse().ok()),
                kind,
                status: read(&cp.join("status")),
                locate: flag(&cp.join("locate")),
                fault: flag(&cp.join("fault")),
                active: flag(&cp.join("active")),
                devices,
            });
        }
    }
    out.sort_by(|a, b| (&a.enclosure, a.slot, &a.component).cmp(&(&b.enclosure, b.slot, &b.component)));
    out
}

/// A component name is one directory entry, never a path.
fn plain(s: &str) -> bool {
    !s.is_empty() && s != "." && s != ".." && !s.contains('/') && !s.contains('\0')
}

/// Light or put out a slot's locate LED. `enclosure` is its `id` or its
/// SCSI address; `component` its name.
pub fn set_locate(enclosure: &str, component: &str, on: bool) -> Result<Slot, String> {
    set_locate_under(&sys_root(), enclosure, component, on)
}

pub fn set_locate_under(sys: &Path, enclosure: &str, component: &str, on: bool) -> Result<Slot, String> {
    if !plain(component) {
        return Err(format!("{component:?} is no component name"));
    }
    let s = slots_under(sys)
        .into_iter()
        .find(|s| (s.enclosure.eq_ignore_ascii_case(enclosure) || s.enclosure_addr == enclosure) && s.component == component)
        .ok_or_else(|| format!("no slot {component} in enclosure {enclosure}"))?;
    if s.locate.is_none() {
        return Err(format!("slot {component} of {enclosure} has no locate LED"));
    }
    let p = sys.join("class/enclosure").join(&s.enclosure_addr).join(component).join("locate");
    std::fs::write(&p, if on { "1" } else { "0" }).map_err(|e| format!("{}: {e}", p.display()))?;
    slots_under(sys)
        .into_iter()
        .find(|x| x.enclosure_addr == s.enclosure_addr && x.component == component)
        .ok_or_else(|| "the slot left as it was set".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tree() -> tempfile::TempDir {
        let d = tempfile::TempDir::new().unwrap();
        let e = d.path().join("class/enclosure/0:0:12:0");
        std::fs::create_dir_all(&e).unwrap();
        std::fs::write(e.join("id"), "0x500a098012345678\n").unwrap();
        std::fs::write(e.join("components"), "2\n").unwrap();
        for (name, slot, dev) in [("Slot 01", 1, Some("sdb")), ("Slot 00", 0, Some("sda")), ("Slot 02", 2, None)] {
            let c = e.join(name);
            std::fs::create_dir_all(&c).unwrap();
            std::fs::write(c.join("type"), "array device\n").unwrap();
            std::fs::write(c.join("slot"), format!("{slot}\n")).unwrap();
            std::fs::write(c.join("status"), if dev.is_some() { "OK\n" } else { "not installed\n" }).unwrap();
            std::fs::write(c.join("locate"), "0\n").unwrap();
            std::fs::write(c.join("fault"), "0\n").unwrap();
            if let Some(b) = dev {
                std::fs::create_dir_all(c.join("device/block").join(b)).unwrap();
            }
        }
        d
    }

    #[test]
    fn an_enclosures_slots_and_their_drives() {
        let d = tree();
        let s = slots_under(d.path());
        assert_eq!(s.iter().map(|x| (x.slot, x.devices.clone())).collect::<Vec<_>>(), vec![(Some(0), vec!["sda".to_string()]), (Some(1), vec!["sdb".into()]), (Some(2), vec![])]);
        assert_eq!(s[0].enclosure, "0x500a098012345678");
        assert_eq!((s[2].status.as_deref(), s[2].locate, s[2].active), (Some("not installed"), Some(false), None));
    }

    #[test]
    fn a_slots_locate_led_is_set_by_name() {
        let d = tree();
        let s = set_locate_under(d.path(), "0x500A098012345678", "Slot 01", true).unwrap();
        assert_eq!(s.locate, Some(true));
        assert_eq!(std::fs::read_to_string(d.path().join("class/enclosure/0:0:12:0/Slot 01/locate")).unwrap(), "1");
        assert_eq!(set_locate_under(d.path(), "0:0:12:0", "Slot 01", false).unwrap().locate, Some(false));
        assert!(set_locate_under(d.path(), "0:0:12:0", "../0:0:12:0/Slot 01", true).is_err());
        assert!(set_locate_under(d.path(), "0:0:12:0", "Slot 09", true).is_err());
    }
}
