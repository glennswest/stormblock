//! How full each volume's filesystem is, and the grow its policy asks (#690;
//! stormcos#1049; owner, 2026-11-19: "We need the ability to enlarge space").
//!
//! Every [`PERIOD`], each volume this engine serves as a ublk device and that
//! is mounted somewhere on the node (any mount namespace, #658) is
//! `statfs`ed through `/proc/<pid>/root`. What is read goes on its Volume
//! object:
//!
//! - `status.filesystem` (`mountedAt`, `sizeBytes`, `usedBytes`,
//!   `availBytes`, `usedPercent`, `readAt`) and `status.usedBytes`;
//! - `status.conditions`: `VolumeFilling` (used ≥ [`FILLING_PERCENT`]) and
//!   `VolumeFull` (≥ [`FULL_PERCENT`]), each `True` or `False` with a reason,
//!   a message saying used of size, and `lastTransitionTime`;
//! - metrics `storm_volume_fs_size_bytes`, `storm_volume_fs_used_bytes`,
//!   `storm_volume_fs_used_ratio`, `storm_volume_grows_total`.
//!
//! **The grow** (`spec.grow: {max, step}`, [`GrowPolicy`]): a volume past
//! [`GrowPolicy::AT_PERCENT`] is grown by a step, up to `max`, at most once
//! per [`GROW_EVERY`], within its pool's free bytes less a margin (1 GiB or
//! 5 % of what the pool promises), through the same grow as `spec.sizeBytes`
//! (#655: the volume, its ublk device, its mounted ext4). Each grow is in
//! `status.grown` (the last [`GROWN_KEPT`]); one that could not be made says
//! why in `status.growBlocked`. No policy, no grow.
//!
//! **What is grown is the filesystem** (#883). A step is counted from its
//! length, not the volume's: when the volume is already larger (a grow that
//! never reached a boot device, for weeks), the filesystem takes a step into
//! it and the volume is left alone. So a filesystem that does not follow stops
//! the volume after one step, and one far behind is never grown to all of its
//! volume at once. Every volume whose filesystem is far behind says so, policy
//! or not, in `status.filesystem.behind`.
//!
//! A volume not mounted where the engine sees it (an iSCSI or NVMe/TCP
//! export, a raw device) has no filesystem to read: no conditions.

use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use crate::drive::BlockDevice;
use crate::mgmt::AppState;
use crate::volume::metadata::GrowPolicy;
use crate::volume::VolumeId;

/// How often each mounted volume is read.
pub const PERIOD: Duration = Duration::from_secs(30);
/// `VolumeFilling` from here.
pub const FILLING_PERCENT: u64 = 80;
/// `VolumeFull` from here.
pub const FULL_PERCENT: u64 = 95;
/// One grow a volume at most this often: the filesystem's own resize and
/// what it reports after it settle in between.
pub const GROW_EVERY: Duration = Duration::from_secs(300);
/// Grows kept in `status.grown`.
pub const GROWN_KEPT: usize = 10;

/// A filesystem's numbers, as `df` gives them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct FsUsage {
    pub size: u64,
    pub used: u64,
    pub avail: u64,
    /// Mounted read-only (`ST_RDONLY`), or the volume is sealed (#698): its
    /// fill is the golden's, fixed when it was built. No condition is set on
    /// it; nothing can act on one (the modules volume warned at 85 % on every
    /// boot of every node).
    pub read_only: bool,
}

impl FsUsage {
    /// Used, in percent of what a user can have (`df`'s Use%: the blocks
    /// reserved for root are not counted as room), rounded up.
    pub fn percent(&self) -> u64 {
        let of = self.used + self.avail;
        if of == 0 {
            return 0;
        }
        (self.used * 100).div_ceil(of)
    }
}

/// `statvfs` of `path`.
#[cfg(target_os = "linux")]
pub fn statfs(path: &str) -> std::io::Result<FsUsage> {
    let c = std::ffi::CString::new(path).map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidInput, e))?;
    let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
    // SAFETY: `c` is a NUL-terminated path and `st` a statvfs to fill.
    if unsafe { libc::statvfs(c.as_ptr(), &mut st) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    let f = st.f_frsize as u64;
    let size = st.f_blocks as u64 * f;
    let free = st.f_bfree as u64 * f;
    Ok(FsUsage {
        size,
        used: size.saturating_sub(free),
        avail: st.f_bavail as u64 * f,
        read_only: st.f_flag & libc::ST_RDONLY != 0,
    })
}

#[cfg(not(target_os = "linux"))]
pub fn statfs(_path: &str) -> std::io::Result<FsUsage> {
    Err(std::io::Error::new(std::io::ErrorKind::Unsupported, "statfs is read on Linux"))
}

/// One condition's state and since when.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Cond {
    on: bool,
    since: u64,
}

/// What is known of one volume's filesystem.
#[derive(Debug, Clone)]
struct VolFill {
    usage: FsUsage,
    mounted_at: String,
    read_at: u64,
    filling: Cond,
    full: Cond,
    last_grow: Option<Instant>,
    grown: VecDeque<Value>,
    blocked: Option<Value>,
    /// The volume's bytes and its filesystem's, when far apart (#883).
    behind: Option<(u64, u64)>,
}

/// Every volume's fill, kept between passes.
#[derive(Debug, Default)]
pub struct Fill {
    vols: HashMap<VolumeId, VolFill>,
}

impl Fill {
    /// A reading of `id` at `now` (unix seconds): conditions change state
    /// (and their transition time) only when they cross.
    fn read(&mut self, id: VolumeId, usage: FsUsage, mounted_at: String, now: u64) -> &mut VolFill {
        let p = usage.percent();
        let (filling, full) = if usage.read_only { (false, false) } else { (p >= FILLING_PERCENT, p >= FULL_PERCENT) };
        let v = self.vols.entry(id).or_insert_with(|| VolFill {
            usage,
            mounted_at: mounted_at.clone(),
            read_at: now,
            filling: Cond { on: filling, since: now },
            full: Cond { on: full, since: now },
            last_grow: None,
            grown: VecDeque::new(),
            blocked: None,
            behind: None,
        });
        for (c, on) in [(&mut v.filling, filling), (&mut v.full, full)] {
            if c.on != on {
                *c = Cond { on, since: now };
            }
        }
        v.usage = usage;
        v.mounted_at = mounted_at;
        v.read_at = now;
        v
    }

    /// Volumes no longer read (gone, or no longer mounted) are dropped.
    fn keep_only(&mut self, ids: &std::collections::HashSet<VolumeId>) {
        self.vols.retain(|k, _| ids.contains(k));
    }

    /// What goes on the volume's object status, when its filesystem is read.
    pub fn status(&self, id: &VolumeId) -> Option<Value> {
        let v = self.vols.get(id)?;
        let u = v.usage;
        let p = u.percent();
        let said = format!("{} of {} used ({p} %) on {}", gib(u.used), gib(u.used + u.avail), v.mounted_at);
        let cond = |kind: &str, c: Cond, at: u64, below: &str| {
            json!({
                "type": kind,
                "status": if c.on { "True" } else { "False" },
                "reason": if c.on { format!("UsedAtLeast{at}Percent") } else { below.to_string() },
                "message": if c.on { format!("{said}: at least {at} %") } else { format!("{said}: under {at} %") },
                "lastTransitionTime": rfc3339(c.since),
            })
        };
        let mut s = json!({
            "usedBytes": u.used,
            "filesystem": {
                "mountedAt": v.mounted_at,
                "sizeBytes": u.size,
                "usedBytes": u.used,
                "availBytes": u.avail,
                "usedPercent": p,
                "readAt": rfc3339(v.read_at),
            },
            "conditions": [
                cond("VolumeFilling", v.filling, FILLING_PERCENT, "Room"),
                cond("VolumeFull", v.full, FULL_PERCENT, "Room"),
            ],
        });
        if let Some((volume, fs)) = v.behind {
            s["filesystem"]["behind"] = json!({
                "volumeBytes": volume,
                "filesystemBytes": fs,
                "message": format!("the volume is {} and its filesystem {}: the rest is not used. {BEHIND_WAY}", gib(volume), gib(fs)),
            });
        }
        if !v.grown.is_empty() {
            s["grown"] = Value::Array(v.grown.iter().cloned().collect());
        }
        if let Some(b) = &v.blocked {
            s["growBlocked"] = b.clone();
        }
        Some(s)
    }
}

/// Merge what is known of `id`'s filesystem into its object's status.
pub fn annotate(state: &AppState, id: VolumeId, obj: &mut Value) {
    let st = state.fill.lock().unwrap_or_else(|e| e.into_inner()).status(&id);
    if let (Some(Value::Object(add)), Some(have)) = (st, obj["status"].as_object_mut()) {
        have.extend(add);
    }
}

fn gib(b: u64) -> String {
    if b >= 1 << 30 {
        format!("{:.1} GiB", b as f64 / (1u64 << 30) as f64)
    } else {
        format!("{:.1} MiB", b as f64 / (1u64 << 20) as f64)
    }
}

fn now_secs() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

/// Unix seconds as Kubernetes writes a time: `2026-11-19T19:08:26Z`.
pub fn rfc3339(secs: u64) -> String {
    // Days to a civil date (Howard Hinnant's algorithm).
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!("{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}Z", rem / 3600, rem / 60 % 60, rem % 60)
}

/// Start reading every mounted volume, every [`PERIOD`].
pub fn spawn(state: Arc<AppState>) {
    tokio::spawn(async move {
        loop {
            pass(&state).await;
            tokio::time::sleep(PERIOD).await;
        }
    });
}

/// How a filesystem far behind its volume is grown.
const BEHIND_WAY: &str = "spec.grow grows it into the volume, a step each time it fills, up to its max";

/// A filesystem this close to its volume's size fills it: an ext4 leaves out
/// a last group too short for its own tables (128 MiB at 4 KiB blocks).
const FILLS_WITHIN: u64 = 128 << 20;

/// What one grow does.
#[derive(Debug, PartialEq, Eq)]
enum Step {
    AtMax,
    NoRoom,
    /// The filesystem to `fs`, in a volume of `volume` bytes (the size it
    /// has, when that is enough).
    To { fs: u64, volume: u64 },
}

/// One step of `p` for a filesystem of `fs` bytes on a volume of `capacity`,
/// whose pool can still give `room` (#883).
fn step(p: GrowPolicy, fs: u64, capacity: u64, room: u64) -> Step {
    let base = if capacity.saturating_sub(fs) < FILLS_WITHIN { capacity } else { fs };
    if base >= p.max {
        return Step::AtMax;
    }
    let want = base.saturating_add(p.step).min(p.max);
    if want <= capacity {
        return Step::To { fs: want, volume: capacity };
    }
    // The room in whole GiB: a step cut by `max` may end off a GiB, one cut
    // by the room never does.
    let to = capacity + (want - capacity).min(room / GrowPolicy::GIB * GrowPolicy::GIB);
    match to {
        to if to > capacity => Step::To { fs: to, volume: to },
        _ if capacity > base => Step::To { fs: capacity, volume: capacity },
        _ => Step::NoRoom,
    }
}

/// The volume and its filesystem, in bytes, when the filesystem is so far
/// behind that it is said (#883): by over a tenth and a GiB.
fn far_behind(capacity: u64, fs: u64) -> Option<(u64, u64)> {
    let by = capacity.saturating_sub(fs);
    (by > GrowPolicy::GIB && by > capacity / 10).then_some((capacity, fs))
}

/// One volume read this pass.
struct Read {
    id: VolumeId,
    device: String,
    /// Its mount, as this process reaches it.
    reach: String,
    /// Keyed by the engine's own id: a grow can tell its device.
    own_device: bool,
    usage: FsUsage,
    mounted_at: String,
}

/// What the pass needs of a volume it read.
struct Facts {
    name: String,
    capacity: u64,
    policy: Option<GrowPolicy>,
    role: String,
    /// A blank's policy is for its clones: a sealed volume is never grown.
    sealed: bool,
}

/// One pass: read, publish, grow.
pub async fn pass(state: &Arc<AppState>) {
    let devices = crate::mgmt::api::usage::ublk_devices(state).await;
    let mut reads: Vec<Read> = Vec::new();
    for (id, dev, own_device) in devices {
        let r = tokio::task::spawn_blocking(move || {
            let (at, path) = crate::mgmt::ublk_export::reach_of(&dev)?;
            statfs(&path).ok().map(|u| (at, u, dev, path))
        })
        .await
        .ok()
        .flatten();
        if let Some((mounted_at, usage, device, reach)) = r {
            reads.push(Read { id: VolumeId(id), device, reach, own_device, usage, mounted_at });
        }
    }
    // Handles and policies, the manager held only to take them; names after.
    let held: Vec<(VolumeId, Arc<crate::volume::thin::ThinVolumeHandle>, Option<GrowPolicy>)> = {
        let vm = state.volume_manager.lock().await;
        reads.iter().filter_map(|r| Some((r.id, vm.get_volume_handle(&r.id)?, vm.grow_policy(&r.id)))).collect()
    };
    let mut facts: HashMap<VolumeId, Facts> = HashMap::new();
    for (id, h, policy) in held {
        facts.insert(
            id,
            Facts { name: h.name().await, capacity: h.capacity_bytes(), policy, role: h.placement_role().to_string(), sealed: h.is_sealed() },
        );
    }
    // Far behind by `statfs` (which leaves an ext4's own tables out): asked
    // exactly before it is said (#883).
    let mut behind: HashMap<VolumeId, (u64, u64)> = HashMap::new();
    for r in &reads {
        let Some(f) = facts.get(&r.id) else { continue };
        if f.sealed || r.usage.read_only || far_behind(f.capacity, r.usage.size).is_none() {
            continue;
        }
        let fs = length_of(&r.reach, &r.device).await.map_or(r.usage.size, |e| e.bytes);
        if let Some(b) = far_behind(f.capacity, fs) {
            behind.insert(r.id, b);
        }
    }
    let now = now_secs();
    let ids: std::collections::HashSet<VolumeId> = reads.iter().map(|r| r.id).collect();
    let mut to_grow: Vec<(&Read, GrowPolicy)> = Vec::new();
    {
        let mut fill = state.fill.lock().unwrap_or_else(|e| e.into_inner());
        fill.keep_only(&ids);
        for r in &reads {
            let Some(f) = facts.get(&r.id) else { continue };
            let name = f.name.clone();
            let before = fill.vols.get(&r.id).map(|v| (v.filling.on, v.full.on));
            let usage = FsUsage { read_only: r.usage.read_only || f.sealed, ..r.usage };
            let v = fill.read(r.id, usage, r.mounted_at.clone(), now);
            let b = behind.get(&r.id).copied();
            if let (Some((volume, fs)), None) = (b, v.behind) {
                tracing::warn!(
                    "volume {name} ({}): it is {} and its filesystem on {} {}: the rest is not used. {BEHIND_WAY} (#883)",
                    r.id,
                    gib(volume),
                    r.mounted_at,
                    gib(fs)
                );
            }
            v.behind = b;
            let p = r.usage.percent();
            if before != Some((v.filling.on, v.full.on)) && (v.filling.on || before.is_some()) {
                let what = if v.full.on { "VolumeFull" } else if v.filling.on { "VolumeFilling" } else { "room again" };
                tracing::warn!(
                    "volume {name} ({}): {what}: {} of {} used ({p} %) on {} (#690)",
                    r.id,
                    gib(r.usage.used),
                    gib(r.usage.used + r.usage.avail),
                    r.mounted_at
                );
            }
            let key = r.id.0.to_string();
            metrics::gauge!("storm_volume_fs_size_bytes", "volume" => key.clone(), "name" => name.clone()).set(r.usage.size as f64);
            metrics::gauge!("storm_volume_fs_used_bytes", "volume" => key.clone(), "name" => name.clone()).set(r.usage.used as f64);
            metrics::gauge!("storm_volume_fs_used_ratio", "volume" => key, "name" => name.clone()).set(p as f64 / 100.0);
            let (Some(policy), false) = (f.policy, f.sealed) else { continue };
            if p < GrowPolicy::AT_PERCENT || v.last_grow.is_some_and(|t| t.elapsed() < GROW_EVERY) {
                continue;
            }
            if r.usage.read_only {
                v.blocked = Some(json!({ "at": rfc3339(now), "reason": "ReadOnly", "message": format!("{p} % used, and {} is mounted read-only: its filesystem cannot be grown", r.mounted_at) }));
                continue;
            }
            if !r.own_device {
                v.blocked = Some(json!({ "at": rfc3339(now), "reason": "NotTheEngines", "message": "its device is a /v1 attach's: grown by its claim (CSI expansion), not here" }));
                continue;
            }
            // Tried now, whatever comes of it: never more than once per GROW_EVERY.
            v.last_grow = Some(Instant::now());
            to_grow.push((r, policy));
        }
    }
    for (r, policy) in to_grow {
        if let Some(f) = facts.get(&r.id) {
            grow_one(state, r, policy, f, now).await;
        }
    }
}

/// [`crate::fs::grow::extent_of`], off the runtime's threads.
async fn length_of(reach: &str, device: &str) -> Option<crate::fs::grow::Extent> {
    let (reach, device) = (reach.to_string(), device.to_string());
    tokio::task::spawn_blocking(move || crate::fs::grow::extent_of(&reach, &device)).await.ok().flatten()
}

/// The room a role's pool can still give, less a margin: 1 GiB or 5 % of
/// what it promises, whichever is more.
async fn room_of(state: &AppState, role: &str) -> Option<(u64, u64)> {
    let acc = crate::mgmt::capacity::account_now(state).await;
    let pool = acc.pools.iter().find(|p| p.pool == role)?;
    let margin = GrowPolicy::GIB.max(pool.promisable_bytes / 20);
    Some((pool.free_bytes.saturating_sub(margin), margin))
}

async fn grow_one(state: &Arc<AppState>, r: &Read, policy: GrowPolicy, f: &Facts, now: u64) {
    let (id, name, capacity) = (r.id, &f.name, f.capacity);
    let was = length_of(&r.reach, &r.device).await.map_or(r.usage.size, |e| e.bytes);
    let (room, margin) = room_of(state, &f.role).await.unwrap_or((0, 0));
    let (to, volume) = match step(policy, was, capacity, room) {
        Step::To { fs, volume } => (fs, volume),
        Step::AtMax => {
            blocked(state, id, "AtMax", &format!("{} % used, and it is at its spec.grow.max ({} bytes)", r.usage.percent(), policy.max));
            // Nothing was tried: a higher max is taken at the next pass.
            if let Some(v) = state.fill.lock().unwrap_or_else(|e| e.into_inner()).vols.get_mut(&id) {
                v.last_grow = None;
            }
            return;
        }
        Step::NoRoom => {
            let why = format!("the {} pool has {} free past its margin of {}: not a GiB to grow by", f.role, gib(room), gib(margin));
            tracing::warn!("volume {name} ({id}): not grown: {why} (#690)");
            blocked(state, id, "NoRoom", &why);
            return;
        }
    };
    let done = if volume > capacity {
        match crate::mgmt::api::kube::grow_volume(state, id, volume).await {
            Ok(done) => done,
            Err(e) => {
                tracing::warn!("volume {name} ({id}): spec.grow refused: {} (#690)", e.message);
                let why = if e.reason == crate::mgmt::api::kube::DEVICE_CANNOT_FOLLOW { e.reason } else { "Refused" };
                blocked(state, id, why, &e.message);
                return;
            }
        }
    } else {
        // Room in the volume already (#883): its device brought to the
        // volume's size, should a grow have missed it, then the filesystem.
        let device = match crate::mgmt::grow::volume_and_device(state, id, capacity).await {
            Ok(p) => format!("{} is at least {capacity} bytes", p.unwrap_or_default()),
            Err(e) => {
                tracing::warn!("volume {name} ({id}): its filesystem is not grown: {e} (#883)");
                blocked(state, id, crate::mgmt::api::kube::DEVICE_CANNOT_FOLLOW, &e.to_string());
                return;
            }
        };
        let fs = crate::mgmt::grow::filesystem(state, id, to).await.unwrap_or_else(|e| e);
        json!({ "from": capacity, "to": capacity, "device": device, "filesystem": fs })
    };
    // Judged by the filesystem's length, not by what was said (#883).
    let is = length_of(&r.reach, &r.device).await.map_or(0, |e| e.bytes);
    let followed = is > was;
    tracing::warn!("volume {name} ({id}): grown by its spec.grow, its filesystem from {was} to {is} bytes: {done} (#690)");
    if volume > capacity || followed {
        metrics::counter!("storm_volume_grows_total", "volume" => id.0.to_string(), "name" => name.clone()).increment(1);
        let mut fill = state.fill.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(v) = fill.vols.get_mut(&id) {
            let mut g = done.clone();
            g["at"] = json!(rfc3339(now));
            g["by"] = json!("spec.grow");
            g["filesystemBytes"] = json!(is);
            v.grown.push_back(g);
            while v.grown.len() > GROWN_KEPT {
                v.grown.pop_front();
            }
            v.blocked = None;
        }
    }
    if !followed {
        let why = format!("its filesystem did not grow, so its volume is not grown further: {}", done["filesystem"].as_str().unwrap_or_default());
        blocked(state, id, "FilesystemDidNotFollow", &why);
    }
}

/// Say on `id`'s object why it was not grown (when its filesystem is read).
pub fn blocked(state: &AppState, id: VolumeId, reason: &str, message: &str) {
    set_blocked(state, id, Some(json!({ "at": rfc3339(now_secs()), "reason": reason, "message": message })));
}

/// It was grown: nothing is in the way.
pub fn unblocked(state: &AppState, id: VolumeId) {
    set_blocked(state, id, None);
}

fn set_blocked(state: &AppState, id: VolumeId, b: Option<Value>) {
    if let Some(v) = state.fill.lock().unwrap_or_else(|e| e.into_inner()).vols.get_mut(&id) {
        v.blocked = b;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn u(used: u64, avail: u64) -> FsUsage {
        FsUsage { size: used + avail + 3, used, avail, read_only: false }
    }

    #[test]
    fn percent_is_dfs_use_rounded_up() {
        assert_eq!(u(0, 100).percent(), 0);
        assert_eq!(u(80, 20).percent(), 80);
        assert_eq!(u(801, 199).percent(), 81);
        assert_eq!(FsUsage::default().percent(), 0);
    }

    #[test]
    fn conditions_turn_at_80_and_95_and_keep_their_transition_time() {
        let id = VolumeId(uuid::Uuid::new_v4());
        let mut f = Fill::default();
        f.read(id, u(50, 50), "/d/registry".into(), 1_000);
        let s = f.status(&id).unwrap();
        assert_eq!(s["conditions"][0]["type"], "VolumeFilling");
        assert_eq!(s["conditions"][0]["status"], "False");
        assert_eq!(s["conditions"][1]["status"], "False");
        assert_eq!(s["filesystem"]["usedPercent"], 50);
        // Filling: the time it crossed.
        f.read(id, u(90, 10), "/d/registry".into(), 2_000);
        f.read(id, u(91, 9), "/d/registry".into(), 3_000);
        let s = f.status(&id).unwrap();
        assert_eq!(s["conditions"][0]["status"], "True");
        assert_eq!(s["conditions"][0]["reason"], "UsedAtLeast80Percent");
        assert_eq!(s["conditions"][0]["lastTransitionTime"], rfc3339(2_000));
        assert_eq!(s["conditions"][1]["status"], "False");
        assert_eq!(s["usedBytes"], 91);
        assert!(s["conditions"][0]["message"].as_str().unwrap().contains("(91 %) on /d/registry"), "{s}");
        // Full.
        f.read(id, u(96, 4), "/d/registry".into(), 4_000);
        let s = f.status(&id).unwrap();
        assert_eq!((s["conditions"][0]["status"].as_str(), s["conditions"][1]["status"].as_str()), (Some("True"), Some("True")));
        assert_eq!(s["conditions"][1]["lastTransitionTime"], rfc3339(4_000));
        // Room again: both turn, at that time.
        f.read(id, u(10, 90), "/d/registry".into(), 5_000);
        let s = f.status(&id).unwrap();
        assert_eq!(s["conditions"][0]["status"], "False");
        assert_eq!(s["conditions"][0]["lastTransitionTime"], rfc3339(5_000));
        // Gone from the reads: gone from the status.
        f.keep_only(&Default::default());
        assert!(f.status(&id).is_none());
    }

    /// #698: the read-only modules volume at 85 % (a sealed golden's fill)
    /// is read and counted, never VolumeFilling.
    #[test]
    fn a_read_only_filesystem_is_never_filling() {
        let id = VolumeId(uuid::Uuid::new_v4());
        let mut f = Fill::default();
        let ro = FsUsage { read_only: true, ..u(1839, 340) };
        assert_eq!(ro.percent(), 85);
        let v = f.read(id, ro, "/usr/lib/kernel".into(), 1_000);
        assert!(!v.filling.on && !v.full.on);
        let s = f.status(&id).unwrap();
        assert_eq!(s["conditions"][0]["status"], "False");
        assert_eq!(s["conditions"][1]["status"], "False");
        assert_eq!(s["filesystem"]["usedPercent"], 85);
        // Writable again (a remount): the condition comes back.
        assert!(f.read(id, u(1839, 340), "/usr/lib/kernel".into(), 2_000).filling.on);
    }

    #[test]
    fn rfc3339_is_kubernetes_time() {
        assert_eq!(rfc3339(0), "1970-01-01T00:00:00Z");
        assert_eq!(rfc3339(951_782_400), "2000-02-29T00:00:00Z");
        assert_eq!(rfc3339(1_795_115_306), "2026-11-19T19:08:26Z");
    }

    #[test]
    fn a_policy_grows_by_its_step_to_its_max_within_the_room() {
        const G: u64 = GrowPolicy::GIB;
        let p = GrowPolicy { max: 8 * G, step: 2 * G };
        // The filesystem fills its volume, or all but a short last group.
        let next = |p, cap: u64, room| match step(p, cap - (100 << 10), cap, room) {
            Step::To { fs, volume } => {
                assert_eq!(fs, volume);
                Some(volume)
            }
            _ => None,
        };
        assert_eq!(next(p, 4 * G, 100 * G), Some(6 * G));
        assert_eq!(next(p, 7 * G, 100 * G), Some(8 * G), "the last step stops at max");
        assert_eq!(step(p, 8 * G, 8 * G, 100 * G), Step::AtMax);
        assert_eq!(next(p, 4 * G, G + G / 2), Some(5 * G), "the room, in whole GiB");
        assert_eq!(step(p, 4 * G, 4 * G, G / 2), Step::NoRoom, "no GiB of room");
        let small = GrowPolicy { max: 64 << 20, step: G };
        assert_eq!(next(small, 32 << 20, 10 * G), Some(64 << 20), "a step past max stops at max");
        assert_eq!(step(small, 64 << 20, 64 << 20, 10 * G), Step::AtMax);
    }

    /// #883: forge1's ironprom-data, 24 TB of volume under a 512 MiB ext4:
    /// the filesystem takes a step into it, whatever the pool has left, and
    /// the volume is not touched; past the volume, both grow.
    #[test]
    fn a_filesystem_behind_its_volume_takes_a_step_and_the_volume_none() {
        const G: u64 = GrowPolicy::GIB;
        const M: u64 = 1 << 20;
        let p = GrowPolicy { max: 64 * G, step: 8 * G };
        let far = 24 << 40;
        assert_eq!(step(p, 512 * M, far, 0), Step::To { fs: 8 * G + 512 * M, volume: far });
        assert_eq!(step(p, 60 * G, far, 0), Step::To { fs: 64 * G, volume: far }, "stops at max, not at the volume");
        assert_eq!(step(p, 64 * G, far, 0), Step::AtMax);
        // Room for part of a step in the volume, the rest from the pool.
        assert_eq!(step(p, 10 * G, 12 * G, 100 * G), Step::To { fs: 18 * G, volume: 18 * G });
        assert_eq!(step(p, 10 * G, 12 * G, 0), Step::To { fs: 12 * G, volume: 12 * G }, "what the volume has, when the pool has none");
        // One that never follows: the volume grew once and no more.
        assert_eq!(step(p, 10 * G, 18 * G, 100 * G), Step::To { fs: 18 * G, volume: 18 * G });
        assert_eq!(far_behind(far, 512 * M), Some((far, 512 * M)));
        assert_eq!(far_behind(8 * G, 8 * G - 400 * M), None, "an ext4's own tables are not behind");
        assert_eq!(far_behind(100 * G, 95 * G), None);
    }

    #[test]
    fn a_filesystem_behind_its_volume_is_said() {
        let id = VolumeId(uuid::Uuid::new_v4());
        let mut f = Fill::default();
        f.read(id, u(10, 90), "/data".into(), 1_000);
        assert!(f.status(&id).unwrap()["filesystem"]["behind"].is_null());
        f.vols.get_mut(&id).unwrap().behind = Some((24 << 40, 512 << 20));
        let s = f.status(&id).unwrap();
        assert_eq!(s["filesystem"]["behind"]["filesystemBytes"], 512u64 << 20);
        assert!(s["filesystem"]["behind"]["message"].as_str().unwrap().contains("spec.grow"), "{s}");
    }

    #[test]
    fn spec_grow_is_parsed_as_asked() {
        use serde_json::json;
        const G: u64 = GrowPolicy::GIB;
        assert_eq!(GrowPolicy::parse(&json!("64G"), Some(&json!("1G"))).unwrap(), GrowPolicy { max: 64 * G, step: G });
        assert_eq!(GrowPolicy::parse(&json!("64Gi"), None).unwrap(), GrowPolicy { max: 64 * G, step: G }, "a step is 1 GiB unsaid");
        assert_eq!(GrowPolicy::parse(&json!(10 * G), Some(&json!(G + 1))).unwrap().step, 2 * G, "whole GiB, rounded up");
        assert!(GrowPolicy::parse(&json!("512M"), None).is_err(), "max under a step");
        assert!(GrowPolicy::parse(&json!("8G"), Some(&json!(0))).is_err());
        assert!(GrowPolicy::parse(&json!(true), None).is_err());
        assert_eq!(crate::mgmt::api::kube::grow_policy_of(&json!(null)).unwrap(), None);
        assert!(crate::mgmt::api::kube::grow_policy_of(&json!({ "step": "1G" })).is_err(), "max is required");
        assert!(crate::mgmt::api::kube::grow_policy_of(&json!({ "max": "8G", "every": 3 })).is_err(), "an unknown field");
        assert_eq!(
            crate::mgmt::api::kube::grow_policy_of(&json!({ "max": "8G" })).unwrap(),
            Some(GrowPolicy { max: 8 * G, step: G })
        );
    }
}
