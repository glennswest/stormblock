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

// ---- the shelf's other elements, from SES diagnostic pages (#612) ----

/// One element type of the enclosure, from the Configuration page (0x01).
#[derive(Debug, Clone, PartialEq)]
pub struct TypeDesc {
    pub code: u8,
    pub count: u8,
    pub subenclosure: u8,
    /// The type descriptor text the enclosure gives (`Power Supply`).
    pub text: String,
}

/// One element's state, from the Enclosure Status page (0x02).
#[derive(Debug, Clone, Default, Serialize, PartialEq)]
pub struct Element {
    /// `power supply`, `cooling`, `temperature`, `voltage`, `current`, …
    #[serde(rename = "type")]
    pub kind: String,
    /// Its index among the elements of its type, from 0.
    pub index: u32,
    pub subenclosure: u8,
    /// The type's descriptor text, when the enclosure gives one.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub text: String,
    /// `ok`, `critical`, `noncritical`, `unrecoverable`, `not installed`,
    /// `unknown`, `not available`, `no access`, `unsupported`.
    pub status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub celsius: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rpm: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub volts: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub amps: Option<f64>,
    /// What its status bits say (`fail`, `over temperature warning`,
    /// `ac fail`, `off`, `ident`, …).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub flags: Vec<String>,
}

/// The enclosure's words for the whole shelf (page 2's byte 1).
#[derive(Debug, Clone, Default, Serialize, PartialEq)]
pub struct ShelfState {
    pub critical: bool,
    pub noncritical: bool,
    pub unrecoverable: bool,
    pub info: bool,
}

/// An enclosure's elements other than its slots.
#[derive(Debug, Clone, Default, Serialize, PartialEq)]
pub struct Elements {
    pub enclosure: String,
    pub enclosure_addr: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sg: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub vendor: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub product: Option<String>,
    pub state: ShelfState,
    pub elements: Vec<Element>,
    /// Why they could not be read, when they could not.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// SES-3's element type codes.
pub fn type_name(code: u8) -> &'static str {
    match code {
        0x00 => "unspecified",
        0x01 => "device slot",
        0x02 => "power supply",
        0x03 => "cooling",
        0x04 => "temperature",
        0x05 => "door",
        0x06 => "audible alarm",
        0x07 => "enclosure services controller",
        0x08 => "scc controller",
        0x09 => "nonvolatile cache",
        0x0A => "invalid operation reason",
        0x0B => "ups",
        0x0C => "display",
        0x0D => "key pad",
        0x0E => "enclosure",
        0x0F => "scsi port/transceiver",
        0x10 => "language",
        0x11 => "communication port",
        0x12 => "voltage",
        0x13 => "current",
        0x14 => "scsi target port",
        0x15 => "scsi initiator port",
        0x16 => "simple subenclosure",
        0x17 => "array device slot",
        0x18 => "sas expander",
        0x19 => "sas connector",
        _ => "vendor specific",
    }
}

fn status_word(code: u8) -> &'static str {
    match code & 0x0F {
        0 => "unsupported",
        1 => "ok",
        2 => "critical",
        3 => "noncritical",
        4 => "unrecoverable",
        5 => "not installed",
        6 => "unknown",
        7 => "not available",
        8 => "no access",
        _ => "reserved",
    }
}

/// The Configuration page: every element type, in page 2's order.
pub fn parse_config(p: &[u8]) -> Result<Vec<TypeDesc>, String> {
    if p.len() < 8 || p[0] != 0x01 {
        return Err("not a Configuration diagnostic page".into());
    }
    let end = (4 + u16::from_be_bytes([p[2], p[3]]) as usize).min(p.len());
    let subs = p[1] as usize + 1;
    let mut at = 8;
    let mut n_types = 0usize;
    for _ in 0..subs {
        if at + 4 > end {
            return Err("the page ends inside an enclosure descriptor".into());
        }
        n_types += p[at + 2] as usize;
        at += 4 + p[at + 3] as usize;
    }
    let heads = at;
    let texts = heads + 4 * n_types;
    if texts > end {
        return Err("the page ends inside the type descriptor headers".into());
    }
    let mut t = texts;
    let mut out = Vec::with_capacity(n_types);
    for i in 0..n_types {
        let h = &p[heads + 4 * i..heads + 4 * i + 4];
        let len = h[3] as usize;
        let text = p.get(t..(t + len).min(end)).map(|b| String::from_utf8_lossy(b).trim().trim_matches('\0').to_string()).unwrap_or_default();
        t += len;
        out.push(TypeDesc { code: h[0], count: h[1], subenclosure: h[2], text });
    }
    Ok(out)
}

fn bit(b: u8, n: u8) -> bool {
    b & (1 << n) != 0
}

/// One element's status bytes, read by its type.
pub fn decode_element(t: &TypeDesc, index: u32, e: &[u8; 4]) -> Element {
    let mut x = Element {
        kind: type_name(t.code).to_string(),
        index,
        subenclosure: t.subenclosure,
        text: t.text.clone(),
        status: status_word(e[0]).to_string(),
        ..Default::default()
    };
    let mut flag = |on: bool, w: &str| {
        if on {
            x.flags.push(w.to_string());
        }
    };
    if bit(e[0], 6) {
        flag(true, "predicted failure");
    }
    if bit(e[0], 4) {
        flag(true, "swapped");
    }
    match t.code {
        0x02 => {
            flag(bit(e[1], 7), "ident");
            flag(bit(e[2], 3), "dc overvoltage");
            flag(bit(e[2], 2), "dc undervoltage");
            flag(bit(e[2], 1), "dc overcurrent");
            flag(bit(e[3], 6), "fail");
            flag(bit(e[3], 4), "off");
            flag(bit(e[3], 3), "over temperature failure");
            flag(bit(e[3], 2), "over temperature warning");
            flag(bit(e[3], 1), "ac fail");
            flag(bit(e[3], 0), "dc fail");
        }
        0x03 => {
            flag(bit(e[1], 7), "ident");
            flag(bit(e[3], 6), "fail");
            flag(bit(e[3], 4), "off");
            let speed = (u32::from(e[1] & 0x07) << 8) | u32::from(e[2]);
            if x.status != "not installed" {
                x.rpm = Some(speed * 10);
            }
        }
        0x04 => {
            flag(bit(e[1], 7), "ident");
            flag(bit(e[1], 6), "fail");
            flag(bit(e[3], 3), "over temperature failure");
            flag(bit(e[3], 2), "over temperature warning");
            flag(bit(e[3], 1), "under temperature failure");
            flag(bit(e[3], 0), "under temperature warning");
            // 0 is reserved: no reading.
            if e[2] != 0 {
                x.celsius = Some(i32::from(e[2]) - 20);
            }
        }
        0x12 => {
            flag(bit(e[1], 7), "ident");
            flag(bit(e[1], 6), "fail");
            flag(bit(e[1], 3), "over voltage warning");
            flag(bit(e[1], 2), "under voltage warning");
            flag(bit(e[1], 1), "over voltage critical");
            flag(bit(e[1], 0), "under voltage critical");
            x.volts = Some(f64::from(i16::from_be_bytes([e[2], e[3]])) / 100.0);
        }
        0x13 => {
            flag(bit(e[1], 7), "ident");
            flag(bit(e[1], 6), "fail");
            flag(bit(e[1], 3), "over current warning");
            flag(bit(e[1], 1), "over current critical");
            x.amps = Some(f64::from(i16::from_be_bytes([e[2], e[3]])) / 100.0);
        }
        0x07 | 0x0E | 0x18 | 0x0F | 0x19 => {
            flag(bit(e[1], 7), "ident");
            flag(bit(e[1], 6), "fail");
        }
        _ => {}
    }
    x
}

/// The Enclosure Status page against its types: each type's overall
/// element is skipped, each individual element decoded. Slots are left
/// out (the sysfs slots have them, with their drives).
pub fn parse_status(p: &[u8], types: &[TypeDesc]) -> Result<(ShelfState, Vec<Element>), String> {
    if p.len() < 8 || p[0] != 0x02 {
        return Err("not an Enclosure Status diagnostic page".into());
    }
    let end = (4 + u16::from_be_bytes([p[2], p[3]]) as usize).min(p.len());
    let state = ShelfState { info: bit(p[1], 3), noncritical: bit(p[1], 2), critical: bit(p[1], 1), unrecoverable: bit(p[1], 0) };
    let mut at = 8;
    let mut out = Vec::new();
    for t in types {
        // The overall element.
        at += 4;
        for i in 0..t.count as u32 {
            let Some(e) = p.get(at..at + 4).filter(|_| at + 4 <= end) else {
                return Err(format!("the page ends inside the {} elements", type_name(t.code)));
            };
            at += 4;
            if matches!(t.code, 0x01 | 0x17) {
                continue;
            }
            out.push(decode_element(t, i, &[e[0], e[1], e[2], e[3]]));
        }
    }
    Ok((state, out))
}

/// RECEIVE DIAGNOSTIC RESULTS of one page.
pub fn cdb_receive_diagnostic(page: u8, alloc: u16) -> [u8; 6] {
    let [hi, lo] = alloc.to_be_bytes();
    [0x1C, 0x01, page, hi, lo, 0]
}

fn read_page(t: &dyn super::scsi::Transport, page: u8) -> Result<Vec<u8>, String> {
    let mut buf = vec![0u8; 16 << 10];
    let r = t.run(&cdb_receive_diagnostic(page, buf.len() as u16), super::scsi::Dir::In, &mut buf, 30).map_err(|e| format!("page {page:#04x}: {e}"))?;
    if !r.good() {
        return Err(format!("page {page:#04x}: {}", r.said()));
    }
    buf.truncate(r.len.min(buf.len()));
    Ok(buf)
}

/// The elements an enclosure's SES device reports.
pub fn read_elements(t: &dyn super::scsi::Transport) -> Result<(ShelfState, Vec<Element>), String> {
    let types = parse_config(&read_page(t, 0x01)?)?;
    parse_status(&read_page(t, 0x02)?, &types)
}

/// Every enclosure's elements: each one's sg node from sysfs, read with
/// two RECEIVE DIAGNOSTIC RESULTS. Read-only.
pub fn elements() -> Vec<Elements> {
    elements_under(&sys_root(), &open_sg)
}

#[cfg(target_os = "linux")]
fn open_sg(sg: &str) -> Result<Box<dyn super::scsi::Transport>, String> {
    let dev = std::env::var("STORMBLOCK_DEV").unwrap_or_else(|_| "/dev".into());
    super::scsi::Sg::open(&Path::new(&dev).join(sg)).map(|s| Box::new(s) as Box<dyn super::scsi::Transport>).map_err(|e| format!("{sg}: {e}"))
}

#[cfg(not(target_os = "linux"))]
fn open_sg(sg: &str) -> Result<Box<dyn super::scsi::Transport>, String> {
    Err(format!("{sg}: SG_IO is Linux's"))
}

type Opener<'a> = dyn Fn(&str) -> Result<Box<dyn super::scsi::Transport>, String> + 'a;

pub fn elements_under(sys: &Path, open: &Opener<'_>) -> Vec<Elements> {
    let mut out = Vec::new();
    let Ok(encs) = std::fs::read_dir(sys.join("class/enclosure")) else { return out };
    let mut encs: Vec<_> = encs.flatten().collect();
    encs.sort_by_key(|e| e.file_name());
    for e in encs {
        let ep = e.path();
        let addr = e.file_name().to_string_lossy().to_string();
        let dev = ep.join("device");
        let sg = std::fs::read_dir(dev.join("scsi_generic")).ok().and_then(|d| d.flatten().next()).map(|x| x.file_name().to_string_lossy().to_string());
        let mut x = Elements {
            enclosure: read(&ep.join("id")).unwrap_or_else(|| addr.clone()),
            enclosure_addr: addr,
            vendor: read(&dev.join("vendor")),
            product: read(&dev.join("model")),
            sg: sg.clone(),
            ..Default::default()
        };
        match sg {
            None => x.error = Some("no sg node for its SES device".into()),
            Some(sg) => match open(&sg).and_then(|t| read_elements(t.as_ref())) {
                Ok((state, el)) => {
                    x.state = state;
                    x.elements = el;
                }
                Err(e) => x.error = Some(e),
            },
        }
        out.push(x);
    }
    out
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

    /// A shelf of 2 PSUs, 2 fans, 1 temperature sensor, 1 voltage sensor
    /// and 2 array slots, as an enclosure answers pages 1 and 2.
    fn pages() -> (Vec<u8>, Vec<u8>) {
        let types: [(u8, u8, &str); 5] = [(0x17, 2, "Drive Slots"), (0x02, 2, "Power Supply"), (0x03, 2, "Cooling"), (0x04, 1, "Temp"), (0x12, 1, "")];
        let mut p1 = vec![0x01, 0, 0, 0, 0, 0, 0, 1];
        // One enclosure descriptor: 5 type headers, 4 bytes of its own.
        p1.extend([0x11, 0x00, types.len() as u8, 4, 0xAA, 0xBB, 0xCC, 0xDD]);
        for (code, n, text) in types {
            p1.extend([code, n, 0, text.len() as u8]);
        }
        for (_, _, text) in types {
            p1.extend(text.as_bytes());
        }
        let l = (p1.len() - 4) as u16;
        p1[2..4].copy_from_slice(&l.to_be_bytes());
        let mut p2 = vec![0x02, 0b0000_0100, 0, 0, 0, 0, 0, 1];
        let mut el = |overall: [u8; 4], items: &[[u8; 4]]| {
            p2.extend(overall);
            for i in items {
                p2.extend(i);
            }
        };
        el([0; 4], &[[0x01, 0, 0, 0], [0x05, 0, 0, 0]]);
        // PSU 0 ok; PSU 1 critical with AC fail.
        el([0; 4], &[[0x01, 0, 0, 0x20], [0x02, 0, 0, 0x02]]);
        // Fan 0 at 5,120 rpm (512 × 10); fan 1 failed.
        el([0; 4], &[[0x01, 0x02, 0x00, 0x05], [0x02, 0, 0, 0x40]]);
        // 38 °C (58 − 20), over-temperature warning.
        el([0; 4], &[[0x03, 0, 58, 0x04]]);
        // 12.05 V.
        el([0; 4], &[[0x01, 0, 0x04, 0xB5]]);
        let l = (p2.len() - 4) as u16;
        p2[2..4].copy_from_slice(&l.to_be_bytes());
        (p1, p2)
    }

    #[test]
    fn a_shelfs_power_fans_temperature_and_voltage_from_ses_pages() {
        let (p1, p2) = pages();
        let t = parse_config(&p1).unwrap();
        assert_eq!(t.iter().map(|x| (x.code, x.count)).collect::<Vec<_>>(), vec![(0x17, 2), (0x02, 2), (0x03, 2), (0x04, 1), (0x12, 1)]);
        assert_eq!((t[1].text.as_str(), t[4].text.as_str()), ("Power Supply", ""));
        let (state, e) = parse_status(&p2, &t).unwrap();
        assert!(state.noncritical && !state.critical);
        assert_eq!(e.len(), 6, "the slots are the sysfs rows' own");
        assert_eq!((e[0].kind.as_str(), e[0].status.as_str(), e[0].index), ("power supply", "ok", 0));
        assert_eq!((e[1].status.as_str(), e[1].flags.clone()), ("critical", vec!["ac fail".to_string()]));
        assert_eq!((e[2].kind.as_str(), e[2].rpm), ("cooling", Some(5120)));
        assert_eq!(e[3].flags, vec!["fail".to_string()]);
        assert_eq!((e[4].celsius, e[4].status.as_str(), e[4].flags.clone()), (Some(38), "noncritical", vec!["over temperature warning".to_string()]));
        assert_eq!(e[5].volts, Some(12.05));
        assert!(parse_status(&p2[..20], &t).is_err(), "a short page is said, not read past");
        assert!(parse_config(&p2).is_err());
        assert_eq!(cdb_receive_diagnostic(2, 16384), [0x1C, 1, 2, 0x40, 0, 0]);
    }

    struct Shelf;
    impl super::super::scsi::Transport for Shelf {
        fn run(&self, cdb: &[u8], _: super::super::scsi::Dir, data: &mut [u8], _: u32) -> std::io::Result<super::super::scsi::Reply> {
            let (p1, p2) = pages();
            let p = if cdb[2] == 1 { p1 } else { p2 };
            data[..p.len()].copy_from_slice(&p);
            Ok(super::super::scsi::Reply { status: 0, sense: vec![], len: p.len(), transport: None })
        }
        fn name(&self) -> String {
            "shelf".into()
        }
    }

    #[test]
    fn each_enclosures_elements_through_its_sg_node() {
        let d = tree();
        let dev = d.path().join("class/enclosure/0:0:12:0/device");
        std::fs::create_dir_all(dev.join("scsi_generic/sg7")).unwrap();
        std::fs::write(dev.join("vendor"), "NETAPP  \n").unwrap();
        let opened = std::cell::RefCell::new(Vec::new());
        let open = |sg: &str| -> Result<Box<dyn super::super::scsi::Transport>, String> {
            opened.borrow_mut().push(sg.to_string());
            Ok(Box::new(Shelf))
        };
        let e = elements_under(d.path(), &open);
        assert_eq!(opened.borrow().clone(), vec!["sg7".to_string()]);
        assert_eq!(e.len(), 1);
        assert_eq!((e[0].enclosure.as_str(), e[0].vendor.as_deref(), e[0].error.as_deref()), ("0x500a098012345678", Some("NETAPP"), None));
        assert_eq!(e[0].elements.len(), 6);
        let none = elements_under(d.path(), &|_: &str| Err("no".into()));
        assert_eq!(none[0].error.as_deref(), Some("no"));
    }
}
