//! An NVMe drive's own answers through its admin queue (#612): Identify
//! Controller and Namespace, the SMART / health log (0x02), the error log
//! (0x01) and the self-test log (0x06). Read only: nothing here changes the
//! drive. On Linux through `NVME_IOCTL_ADMIN_CMD` on `/dev/nvmeN`.

use serde::Serialize;

/// An admin command that reads `buf` from the drive.
pub trait Admin {
    fn read(&self, opcode: u8, nsid: u32, cdw10: u32, cdw11: u32, buf: &mut [u8]) -> std::io::Result<()>;
}

/// What an NVMe drive says of itself.
#[derive(Debug, Clone, Default, Serialize, PartialEq)]
pub struct NvmeDetails {
    pub device: String,
    pub read_at: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub controller: Option<Controller>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub namespace: Option<Namespace>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub health: Option<Health>,
    /// The error log's entries with a non-zero count, newest first.
    pub error_log: Vec<ErrorEntry>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub self_test: Option<SelfTestLog>,
    /// What did not answer.
    pub errors: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize, PartialEq)]
pub struct Controller {
    pub vendor_id: u16,
    pub serial: String,
    pub model: String,
    pub firmware: String,
    /// Maximum data transfer size, as a power of two of the minimum page.
    pub mdts: u8,
    pub controller_id: u16,
    pub version: String,
    /// Error log entries the drive keeps, less one.
    pub elpe: u8,
    /// Device self-test supported (OACS bit 4).
    pub self_test: bool,
    /// Namespaces it can hold.
    pub namespaces: u32,
    /// Total and unallocated NVM capacity, bytes (0 when not reported).
    pub total_bytes: u128,
    pub unallocated_bytes: u128,
}

#[derive(Debug, Clone, Default, Serialize, PartialEq)]
pub struct Namespace {
    pub nsid: u32,
    /// Size and capacity in logical blocks.
    pub size_blocks: u64,
    pub capacity_blocks: u64,
    pub utilization_blocks: u64,
    pub block_size: u32,
    /// Metadata bytes per block (where PI lives).
    pub metadata_size: u16,
    /// End-to-end protection type in use (0: none).
    pub pi_type: u8,
    pub formats: Vec<LbaFormat>,
}

#[derive(Debug, Clone, Default, Serialize, PartialEq)]
pub struct LbaFormat {
    pub index: u8,
    pub block_size: u32,
    pub metadata_size: u16,
    /// 0 best … 3 degraded, as the drive rates it.
    pub performance: u8,
    pub in_use: bool,
}

#[derive(Debug, Clone, Default, Serialize, PartialEq)]
pub struct Health {
    pub critical_warning: u8,
    /// What the warning bits say.
    pub warnings: Vec<&'static str>,
    pub temperature_c: i32,
    pub spare_pct: u8,
    pub spare_threshold_pct: u8,
    pub used_pct: u8,
    /// Units of 1000 512-byte blocks, as the drive counts them.
    pub data_units_read: u128,
    pub data_units_written: u128,
    pub power_cycles: u128,
    pub power_on_hours: u128,
    pub unsafe_shutdowns: u128,
    pub media_errors: u128,
    pub error_log_entries: u128,
    pub warning_temp_minutes: u32,
    pub critical_temp_minutes: u32,
}

#[derive(Debug, Clone, Default, Serialize, PartialEq)]
pub struct ErrorEntry {
    pub count: u64,
    pub sqid: u16,
    pub cid: u16,
    /// The status field (without the phase bit).
    pub status: u16,
    pub lba: u64,
    pub nsid: u32,
}

#[derive(Debug, Clone, Default, Serialize, PartialEq)]
pub struct SelfTestLog {
    /// The test running now (0: none, 1 short, 2 extended, 0xE vendor).
    pub current: u8,
    /// Its completion, percent.
    pub current_pct: u8,
    pub results: Vec<SelfTestResult>,
}

#[derive(Debug, Clone, Default, Serialize, PartialEq)]
pub struct SelfTestResult {
    /// 1 short, 2 extended.
    pub code: u8,
    pub result: u8,
    pub said: &'static str,
    pub power_on_hours: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub failing_lba: Option<u64>,
}

fn le16(b: &[u8], o: usize) -> u16 {
    b.get(o..o + 2).map(|x| u16::from_le_bytes([x[0], x[1]])).unwrap_or(0)
}
fn le32(b: &[u8], o: usize) -> u32 {
    b.get(o..o + 4).map(|x| u32::from_le_bytes(x.try_into().unwrap())).unwrap_or(0)
}
fn le64(b: &[u8], o: usize) -> u64 {
    b.get(o..o + 8).map(|x| u64::from_le_bytes(x.try_into().unwrap())).unwrap_or(0)
}
fn le128(b: &[u8], o: usize) -> u128 {
    b.get(o..o + 16).map(|x| u128::from_le_bytes(x.try_into().unwrap())).unwrap_or(0)
}
fn text(b: &[u8], from: usize, to: usize) -> String {
    b.get(from..to).map(|s| String::from_utf8_lossy(s).trim().trim_matches('\0').to_string()).unwrap_or_default()
}

/// Identify Controller (CNS 1), 4096 bytes.
pub fn parse_controller(b: &[u8]) -> Controller {
    let ver = le32(b, 80);
    Controller {
        vendor_id: le16(b, 0),
        serial: text(b, 4, 24),
        model: text(b, 24, 64),
        firmware: text(b, 64, 72),
        mdts: b.get(77).copied().unwrap_or(0),
        controller_id: le16(b, 78),
        version: if ver == 0 { String::new() } else { format!("{}.{}.{}", ver >> 16, (ver >> 8) & 0xFF, ver & 0xFF) },
        elpe: b.get(262).copied().unwrap_or(0),
        self_test: le16(b, 256) & (1 << 4) != 0,
        namespaces: le32(b, 516),
        total_bytes: le128(b, 280),
        unallocated_bytes: le128(b, 296),
    }
}

/// Identify Namespace (CNS 0), 4096 bytes.
pub fn parse_namespace(nsid: u32, b: &[u8]) -> Namespace {
    let flbas = b.get(26).copied().unwrap_or(0);
    // Bits 3:0, and 6:5 as the high bits when there are more than 16 formats.
    let cur = (flbas & 0x0F) | ((flbas >> 1) & 0x30);
    let nlbaf = b.get(25).copied().unwrap_or(0) as usize;
    let formats: Vec<LbaFormat> = (0..=nlbaf.min(63))
        .map(|i| {
            let f = le32(b, 128 + i * 4);
            LbaFormat {
                index: i as u8,
                metadata_size: (f & 0xFFFF) as u16,
                block_size: 1u32.checked_shl((f >> 16) & 0xFF).unwrap_or(0),
                performance: ((f >> 24) & 0x3) as u8,
                in_use: i as u8 == cur,
            }
        })
        .filter(|f| f.block_size >= 512)
        .collect();
    let now = formats.iter().find(|f| f.in_use);
    Namespace {
        nsid,
        size_blocks: le64(b, 0),
        capacity_blocks: le64(b, 8),
        utilization_blocks: le64(b, 16),
        block_size: now.map(|f| f.block_size).unwrap_or(0),
        metadata_size: now.map(|f| f.metadata_size).unwrap_or(0),
        pi_type: b.get(29).copied().unwrap_or(0) & 0x07,
        formats,
    }
}

/// SMART / health information (log 0x02), 512 bytes.
pub fn parse_health(b: &[u8]) -> Health {
    let cw = b.first().copied().unwrap_or(0);
    let names = [
        "spare below threshold",
        "temperature past a threshold",
        "reliability degraded",
        "read only",
        "volatile backup failed",
        "persistent memory read only",
    ];
    Health {
        critical_warning: cw,
        warnings: names.iter().enumerate().filter(|(i, _)| cw & (1 << i) != 0).map(|(_, n)| *n).collect(),
        temperature_c: le16(b, 1) as i32 - 273,
        spare_pct: b.get(3).copied().unwrap_or(0),
        spare_threshold_pct: b.get(4).copied().unwrap_or(0),
        used_pct: b.get(5).copied().unwrap_or(0),
        data_units_read: le128(b, 32),
        data_units_written: le128(b, 48),
        power_cycles: le128(b, 112),
        power_on_hours: le128(b, 128),
        unsafe_shutdowns: le128(b, 144),
        media_errors: le128(b, 160),
        error_log_entries: le128(b, 176),
        warning_temp_minutes: le32(b, 192),
        critical_temp_minutes: le32(b, 196),
    }
}

/// Error information (log 0x01): 64 bytes an entry; empty ones dropped.
pub fn parse_error_log(b: &[u8]) -> Vec<ErrorEntry> {
    let mut v: Vec<ErrorEntry> = b
        .chunks_exact(64)
        .map(|e| ErrorEntry {
            count: le64(e, 0),
            sqid: le16(e, 8),
            cid: le16(e, 10),
            status: le16(e, 12) >> 1,
            lba: le64(e, 16),
            nsid: le32(e, 24),
        })
        .filter(|e| e.count != 0)
        .collect();
    v.sort_by_key(|e| std::cmp::Reverse(e.count));
    v
}

fn self_test_said(r: u8) -> &'static str {
    match r {
        0 => "completed without error",
        1 => "aborted by a self-test command",
        2 => "aborted by a controller reset",
        3 => "aborted by a namespace removal",
        4 => "aborted by a format",
        5 => "a fatal or unknown error",
        6 => "a segment failed (unknown which)",
        7 => "a segment failed",
        8 => "aborted",
        9 => "aborted by a sanitize",
        _ => "unknown",
    }
}

/// Device self-test (log 0x06), 564 bytes: the running test and 20 results
/// of 28 bytes; result 0xF is an unused entry.
pub fn parse_self_test(b: &[u8]) -> SelfTestLog {
    SelfTestLog {
        current: b.first().copied().unwrap_or(0) & 0x0F,
        current_pct: b.get(1).copied().unwrap_or(0) & 0x7F,
        results: (0..20)
            .filter_map(|i| {
                let e = b.get(4 + i * 28..4 + (i + 1) * 28)?;
                let result = e[0] & 0x0F;
                (result != 0xF).then(|| SelfTestResult {
                    code: e[0] >> 4,
                    result,
                    said: self_test_said(result),
                    power_on_hours: le64(e, 4),
                    // Valid diagnostic information, bit 1: the failing LBA.
                    failing_lba: (e[2] & 0x02 != 0).then(|| le64(e, 16)),
                })
            })
            .collect(),
    }
}

/// Get Log Page's dwords: the id, and the dword count less one.
fn log_cdw10(id: u8, len: usize) -> u32 {
    id as u32 | (((len / 4 - 1) as u32) << 16)
}

/// Every page this module reads, read now.
pub fn details(t: &dyn Admin, device: &str, nsid: u32) -> NvmeDetails {
    let mut d = NvmeDetails { device: device.to_string(), read_at: crate::drive::scsi::now_secs(), ..Default::default() };
    let mut ask = |what: &str, opcode: u8, ns: u32, cdw10: u32, len: usize| -> Option<Vec<u8>> {
        let mut b = vec![0u8; len];
        match t.read(opcode, ns, cdw10, 0, &mut b) {
            Ok(()) => Some(b),
            Err(e) => {
                d.errors.push(format!("{what}: {e}"));
                None
            }
        }
    };
    let ctrl = ask("Identify Controller", 0x06, 0, 1, 4096).map(|b| parse_controller(&b));
    let ns = ask("Identify Namespace", 0x06, nsid, 0, 4096).map(|b| parse_namespace(nsid, &b));
    let health = ask("SMART / health log", 0x02, 0xFFFF_FFFF, log_cdw10(0x02, 512), 512).map(|b| parse_health(&b));
    let entries = ctrl.as_ref().map(|c| c.elpe as usize + 1).unwrap_or(1).min(256);
    let errs = ask("error log", 0x02, 0xFFFF_FFFF, log_cdw10(0x01, entries * 64), entries * 64).map(|b| parse_error_log(&b));
    let st = if ctrl.as_ref().is_some_and(|c| c.self_test) {
        ask("self-test log", 0x02, 0xFFFF_FFFF, log_cdw10(0x06, 564), 564).map(|b| parse_self_test(&b))
    } else {
        None
    };
    d.controller = ctrl;
    d.namespace = ns;
    d.health = health;
    d.error_log = errs.unwrap_or_default();
    d.self_test = st;
    d
}

/// `nvme0`, or `nvme0n1` and its namespace: the controller's name and the
/// namespace to identify (1 when none is named).
pub fn split_name(name: &str) -> Option<(String, u32)> {
    let n = name.trim_start_matches("/dev/");
    let rest = n.strip_prefix("nvme")?;
    let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
    if digits.is_empty() {
        return None;
    }
    let tail = &rest[digits.len()..];
    let nsid = if tail.is_empty() {
        1
    } else {
        let ns = tail.strip_prefix('n')?;
        if ns.is_empty() || !ns.chars().all(|c| c.is_ascii_digit()) {
            return None;
        }
        ns.parse().ok().filter(|v| *v > 0)?
    };
    Some((format!("nvme{digits}"), nsid))
}

/// The admin queue of `/dev/nvmeN`.
#[cfg(target_os = "linux")]
pub struct Ioctl(std::fs::File);

#[cfg(target_os = "linux")]
impl Ioctl {
    pub fn open(ctrl: &str) -> std::io::Result<Self> {
        let dir = std::env::var("STORMBLOCK_DEV").unwrap_or_else(|_| "/dev".into());
        std::fs::File::open(format!("{dir}/{ctrl}")).map(Ioctl)
    }
}

#[cfg(target_os = "linux")]
impl Admin for Ioctl {
    fn read(&self, opcode: u8, nsid: u32, cdw10: u32, cdw11: u32, buf: &mut [u8]) -> std::io::Result<()> {
        use std::os::fd::AsRawFd;
        #[repr(C)]
        #[derive(Default)]
        struct Cmd {
            opcode: u8,
            flags: u8,
            rsvd1: u16,
            nsid: u32,
            cdw2: u32,
            cdw3: u32,
            metadata: u64,
            addr: u64,
            metadata_len: u32,
            data_len: u32,
            cdw10: u32,
            cdw11: u32,
            cdw12: u32,
            cdw13: u32,
            cdw14: u32,
            cdw15: u32,
            timeout_ms: u32,
            result: u32,
        }
        // _IOWR('N', 0x41, struct nvme_admin_cmd), 72 bytes.
        const NVME_IOCTL_ADMIN_CMD: u32 = (3u32 << 30) | (72u32 << 16) | ((b'N' as u32) << 8) | 0x41;
        let mut c = Cmd {
            opcode,
            nsid,
            addr: buf.as_mut_ptr() as u64,
            data_len: buf.len() as u32,
            cdw10,
            cdw11,
            timeout_ms: 10_000,
            ..Default::default()
        };
        // SAFETY: an ioctl on a file this process opened, with a buffer it owns
        // that outlives the call.
        let rc = unsafe { libc::ioctl(self.0.as_raw_fd(), NVME_IOCTL_ADMIN_CMD as _, &mut c) };
        match rc {
            0 => Ok(()),
            r if r > 0 => Err(std::io::Error::other(format!("NVMe status 0x{r:x}"))),
            _ => Err(std::io::Error::last_os_error()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fake;
    impl Admin for Fake {
        fn read(&self, opcode: u8, nsid: u32, cdw10: u32, _cdw11: u32, b: &mut [u8]) -> std::io::Result<()> {
            match (opcode, cdw10 & 0xFF) {
                (0x06, 1) => {
                    b[0..2].copy_from_slice(&0x144du16.to_le_bytes());
                    b[4..12].copy_from_slice(b"S5GXNG0N");
                    b[24..40].copy_from_slice(b"SAMSUNG MZQL2960");
                    b[64..72].copy_from_slice(b"GDC5302Q");
                    b[77] = 9;
                    b[80..84].copy_from_slice(&0x0001_0400u32.to_le_bytes());
                    b[256..258].copy_from_slice(&0x0016u16.to_le_bytes());
                    b[262] = 63;
                    b[516..520].copy_from_slice(&32u32.to_le_bytes());
                    b[280..296].copy_from_slice(&960_197_124_096u128.to_le_bytes());
                }
                (0x06, 0) => {
                    assert_eq!(nsid, 1);
                    b[0..8].copy_from_slice(&234_423_315u64.to_le_bytes());
                    b[8..16].copy_from_slice(&234_423_315u64.to_le_bytes());
                    b[25] = 1;
                    b[26] = 1;
                    b[29] = 1;
                    b[128..132].copy_from_slice(&(9u32 << 16).to_le_bytes());
                    b[132..136].copy_from_slice(&((12u32 << 16) | 8).to_le_bytes());
                }
                (0x02, 0x02) => {
                    b[0] = 0x05;
                    b[1..3].copy_from_slice(&310u16.to_le_bytes());
                    b[3] = 100;
                    b[4] = 10;
                    b[5] = 3;
                    b[128..144].copy_from_slice(&21_000u128.to_le_bytes());
                    b[160..176].copy_from_slice(&2u128.to_le_bytes());
                }
                (0x02, 0x01) => {
                    assert_eq!(b.len(), 64 * 64, "the controller keeps elpe + 1 entries");
                    b[0..8].copy_from_slice(&7u64.to_le_bytes());
                    b[12..14].copy_from_slice(&(0x0281u16 << 1).to_le_bytes());
                    b[16..24].copy_from_slice(&4096u64.to_le_bytes());
                    b[64..72].copy_from_slice(&9u64.to_le_bytes());
                }
                (0x02, 0x06) => {
                    b[0] = 2;
                    b[1] = 40;
                    b[4] = 0x17; // short, a segment failed
                    b[6] = 0x02;
                    b[8..16].copy_from_slice(&20_900u64.to_le_bytes());
                    b[20..28].copy_from_slice(&123u64.to_le_bytes());
                    for i in 1..20 {
                        b[4 + i * 28] = 0x0F;
                    }
                }
                _ => return Err(std::io::Error::other("not this one")),
            }
            Ok(())
        }
    }

    #[test]
    fn an_nvme_drive_says_itself_through_its_admin_queue() {
        let d = details(&Fake, "nvme0", 1);
        assert!(d.errors.is_empty(), "{:?}", d.errors);
        let c = d.controller.unwrap();
        assert_eq!((c.vendor_id, c.serial.as_str(), c.model.as_str(), c.firmware.as_str()), (0x144d, "S5GXNG0N", "SAMSUNG MZQL2960", "GDC5302Q"));
        assert_eq!((c.version.as_str(), c.mdts, c.namespaces, c.self_test), ("1.4.0", 9, 32, true));
        assert_eq!(c.total_bytes, 960_197_124_096);
        let n = d.namespace.unwrap();
        assert_eq!((n.size_blocks, n.block_size, n.metadata_size, n.pi_type), (234_423_315, 4096, 8, 1));
        assert_eq!(n.formats.len(), 2);
        let h = d.health.unwrap();
        assert_eq!((h.temperature_c, h.spare_pct, h.used_pct, h.power_on_hours, h.media_errors), (37, 100, 3, 21_000, 2));
        assert_eq!(h.warnings, vec!["spare below threshold", "reliability degraded"]);
        assert_eq!(d.error_log.iter().map(|e| e.count).collect::<Vec<_>>(), vec![9, 7], "newest first");
        assert_eq!((d.error_log[1].status, d.error_log[1].lba), (0x0281, 4096));
        let st = d.self_test.unwrap();
        assert_eq!((st.current, st.current_pct, st.results.len()), (2, 40, 1));
        assert_eq!((st.results[0].code, st.results[0].said, st.results[0].failing_lba), (1, "a segment failed", Some(123)));
    }

    #[test]
    fn names_of_a_controller_and_a_namespace() {
        assert_eq!(split_name("nvme0"), Some(("nvme0".into(), 1)));
        assert_eq!(split_name("/dev/nvme12n3"), Some(("nvme12".into(), 3)));
        assert_eq!(split_name("nvme0n"), None);
        assert_eq!(split_name("nvme0n0"), None);
        assert_eq!(split_name("nvme0p1"), None);
        assert_eq!(split_name("nvme/../sda"), None);
        assert_eq!(split_name("sda"), None);
    }
}
