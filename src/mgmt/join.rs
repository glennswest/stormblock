//! A drive offered for the node's `storage:` layout, joined to it (#599,
//! #593 step 2; owner on #593: "Whether it joins without a person is the
//! layout policy's call, read from settings, not code. A replacement for a
//! missing member of the set is the case to do first.").
//!
//! [`crate::mgmt::hotplug`] offers a blank or NOT READY drive outside the
//! layout as a `replacement` (the node-data set misses a member), a `spare`
//! (it is whole) or a `system_leg`. A join makes it one, in /init's order:
//!
//! 1. **check**: nothing of this node uses it (`drive_busy`), and a drive
//!    that reads holds nothing (its first and last MiB zeros);
//! 2. **format** to what the install asked (`asked`: block size and PI),
//!    through #621's jobs on a SAS card (a drive already at it is skipped),
//!    else taken at its block size when that is the one asked;
//! 3. **find** it again by serial: a card format can give it a new name;
//! 4. **lay** its GPT at the install's region sizes (`regions`: boot area,
//!    system region, data region; `image::local::lay_storage_drive`), a
//!    System slab in the system region when it is to be a leg;
//! 5. **spare**: the data region handed to the node's stormraid, which owns
//!    the set after switch_root and refuses changes but through the
//!    apiserver (`--kube`): the region's path added to the node's
//!    `RaidSpares` object `stormblock-<node>`. A set with a missing slot
//!    takes a host spare within seconds, so a replacement is a spare that is
//!    taken (stormraid README, host spare pool);
//! 6. **leg** (a system leg, or a replacement while a leg is missing): its
//!    System slab given to the engine, the leg added to the handover
//!    record's `system_legs`, every system volume mirrored onto it (the legs
//!    mend, `pair::legs_up_unlocked`) and its ESP and boot pallets laid.
//!
//! **Policy** (`[storage]`): `hotplug = "offer"` (the default) joins only
//! when a person asks, `POST /api/v1/storage/candidates/{name}/join {"as",
//! "confirm": "<serial>"}` (admin, #274); `"replace"` joins a replacement by
//! itself as it arrives. A spare and a leg are a person's call either way.
//! A drive the install's own plan left out (`not_laid`, forge1's sdb with
//! an EIO history) is refused unless `join_left_out = true`.
//!
//! Each join is a job, `GET /api/v1/storage/joins`: its steps, lines and
//! end. Nothing is joined twice at once.

use std::sync::{Arc, Mutex, OnceLock};

use async_trait::async_trait;
use serde::Serialize;
use serde_json::{json, Value};

use crate::image::local::StorageRegions;
use crate::mgmt::format_job::Want;
use crate::mgmt::hotplug::Candidate;

/// What a drive joins as.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum As {
    Replacement,
    Spare,
    SystemLeg,
}

impl As {
    pub fn parse(s: &str) -> Result<As, String> {
        match s.trim() {
            "replacement" => Ok(As::Replacement),
            "spare" => Ok(As::Spare),
            "system_leg" => Ok(As::SystemLeg),
            o => Err(format!("as {o:?}: replacement, spare or system_leg")),
        }
    }
    /// As hotplug offers it.
    pub fn word(self) -> &'static str {
        match self {
            As::Replacement => "replacement",
            As::Spare => "spare",
            As::SystemLeg => "system_leg",
        }
    }
}

/// `[storage] hotplug`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Hotplug {
    Offer,
    Replace,
}

/// The layout policy, from settings.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Policy {
    pub hotplug: Hotplug,
    pub join_left_out: bool,
}

impl Policy {
    /// From `[storage]`; an unknown `hotplug` word is `offer`, and said.
    pub fn from_config(c: &crate::mgmt::config::StorageSection) -> Policy {
        let hotplug = match c.hotplug.as_deref().map(str::trim) {
            None | Some("") | Some("offer") => Hotplug::Offer,
            Some("replace") => Hotplug::Replace,
            Some(o) => {
                tracing::warn!("[storage] hotplug = {o:?}: offer or replace; taken as offer (#599)");
                Hotplug::Offer
            }
        };
        Policy { hotplug, join_left_out: c.join_left_out }
    }
}

/// A refusal: the HTTP status and why.
pub type Refusal = (u16, String);

/// The device a candidate is asked by: `sdb` or `/dev/sdb`.
fn named(c: &Candidate, name: &str) -> bool {
    let name = name.trim_start_matches("/dev/");
    c.device.trim_start_matches("/dev/") == name
}

/// What a join needs to name: the drive's serial, else its device.
pub fn confirmation(c: &Candidate) -> String {
    c.serial.clone().filter(|s| !s.is_empty()).unwrap_or_else(|| c.device.clone())
}

/// Whether `name` may join as `as_` now. `confirm`: a person's word (the
/// drive's serial); `None` for the policy's own join.
pub fn check(cands: &[Candidate], name: &str, as_: As, confirm: Option<Option<&str>>, policy: &Policy) -> Result<Candidate, Refusal> {
    let Some(c) = cands.iter().find(|c| named(c, name)) else {
        return Err((404, format!("{name} is not offered for this node's layout (GET /api/v1/storage/layout: candidates)")));
    };
    if !c.offered.contains(&as_.word()) {
        return Err((409, format!("{} is offered as {}, not {}", c.device, c.offered.join(", "), as_.word())));
    }
    if c.left_out && !policy.join_left_out {
        return Err((
            409,
            format!("{}: the install's own plan left it out (not_laid); [storage] join_left_out = true lets it join", c.device),
        ));
    }
    if let Some(word) = confirm {
        let want = confirmation(c);
        if word.map(str::trim) != Some(want.as_str()) {
            return Err((
                412,
                format!(
                    "a join formats and lays {} ({}): every byte on it is lost; confirm with {want}",
                    c.device,
                    c.serial.as_deref().map(|s| format!("serial {s}")).unwrap_or_else(|| "no serial".into())
                ),
            ));
        }
    }
    Ok(c.clone())
}

/// What a join does to one drive.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Plan {
    pub device: String,
    pub serial: Option<String>,
    #[serde(rename = "as")]
    pub as_: As,
    /// The format the install asked; `None`: taken as it is.
    pub want: Option<Want>,
    #[serde(skip)]
    pub regions: StorageRegions,
    /// A System slab in its system region.
    pub leg: bool,
    /// Its data region a host spare of the node-data set.
    pub spare: bool,
    /// It reads (not NOT READY): checked to hold nothing first.
    pub ready: bool,
}

fn num(v: &Value, k: &str) -> Option<u64> {
    v.get(k).and_then(Value::as_u64)
}

/// The join of `c` as `as_` over the layout report (with the install's
/// words, `hotplug::layout_now`).
pub fn plan(layout: &Value, c: &Candidate, as_: As) -> Result<Plan, String> {
    let r = layout.get("regions").filter(|r| r.is_object()).ok_or("the layout report names no region sizes (regions): this node was laid before #573's report kept them")?;
    let regions = match (num(r, "boot_area"), num(r, "system"), num(r, "data")) {
        (Some(b), Some(s), Some(d)) if d > 0 => StorageRegions { boot_bytes: b, system_bytes: s, member_bytes: d },
        _ => return Err(format!("the layout's regions are not whole: {r}")),
    };
    let asked = layout.get("asked");
    let want = asked.and_then(|a| num(a, "block_size")).map(|bs| -> Result<Want, String> {
        let block_size = u32::try_from(bs).ok().filter(|b| matches!(b, 512 | 4096)).ok_or_else(|| format!("the layout asked {bs}-byte blocks"))?;
        let pi = asked.and_then(|a| a.get("protection")).and_then(Value::as_str) == Some("type1");
        Ok(Want { block_size, pi_type: u8::from(pi) })
    });
    let want = want.transpose()?;
    let set = layout.get("set").is_some_and(Value::is_object);
    if matches!(as_, As::Replacement | As::Spare) && !set {
        return Err(format!("{}: this node's layout has no node-data set to be a {} of", c.device, as_.word()));
    }
    let legs_missing = layout.get("legs_missing").and_then(Value::as_array).is_some_and(|a| !a.is_empty());
    Ok(Plan {
        device: c.device.clone(),
        serial: c.serial.clone(),
        as_,
        want,
        regions,
        leg: as_ == As::SystemLeg || (as_ == As::Replacement && legs_missing),
        spare: set,
        ready: c.holds != "not_ready",
    })
}

/// The name of this engine's `RaidSpares` object on `node`.
pub fn spares_name(node: &str) -> String {
    format!("stormblock-{node}")
}

/// What makes `path` one of `node`'s host spares, given the engine's
/// `RaidSpares` object as it is (`None`: there is none yet): a create, a
/// merge patch of `spec.drives` with it added, or nothing when it is named.
pub fn spares_change(existing: Option<&Value>, node: &str, path: &str) -> Option<(&'static str, Value)> {
    let Some(o) = existing else {
        return Some((
            "POST",
            json!({
                "apiVersion": "storage.storm.io/v1alpha1",
                "kind": "RaidSpares",
                "metadata": {
                    "name": spares_name(node),
                    "labels": { "storm.io/node": node, "app.kubernetes.io/managed-by": "stormblock" }
                },
                "spec": { "node": node, "drives": [ { "path": path } ] }
            }),
        ));
    };
    let mut drives: Vec<Value> = o["spec"]["drives"].as_array().cloned().unwrap_or_default();
    if drives.iter().any(|d| d["path"].as_str() == Some(path)) {
        return None;
    }
    drives.push(json!({ "path": path }));
    Some(("PATCH", json!({ "spec": { "drives": drives } })))
}

/// Each step's effect: the running engine's, or a test's.
#[async_trait]
pub trait Steps: Send + Sync {
    /// Nothing uses it, and (when it reads) it holds nothing.
    async fn check(&self, device: &str, ready: bool) -> Result<(), String>;
    async fn format(&self, device: &str, want: Want) -> Result<String, String>;
    /// Its block device now, by serial (a format may have renamed it).
    async fn find(&self, device: &str, serial: Option<&str>) -> Result<String, String>;
    /// Its GPT laid; its data region's partition.
    async fn lay(&self, device: &str, regions: StorageRegions, leg: bool) -> Result<String, String>;
    /// `member` a host spare of the node-data set.
    async fn spare(&self, member: &str) -> Result<String, String>;
    /// `device`'s System slab a system leg of the node.
    async fn leg(&self, device: &str) -> Result<String, String>;
}

/// A join, in order; `step(name, detail)` as each starts. What each step
/// said, or which step stopped it and why.
pub async fn run(s: &dyn Steps, p: &Plan, step: &(dyn Fn(&str, &str) + Send + Sync)) -> Result<Vec<String>, String> {
    let mut said = Vec::new();
    let stop = |name: &str, e: String| format!("{name}: {e}");
    step("check", &p.device);
    s.check(&p.device, p.ready).await.map_err(|e| stop("check", e))?;
    if let Some(want) = p.want {
        step("format", &want.said());
        said.push(s.format(&p.device, want).await.map_err(|e| stop("format", e))?);
    }
    step("find", p.serial.as_deref().unwrap_or(&p.device));
    let device = s.find(&p.device, p.serial.as_deref()).await.map_err(|e| stop("find", e))?;
    if device != p.device {
        said.push(format!("{} is {device} now", p.device));
    }
    step("lay", if p.leg { "with a system leg" } else { "no system leg" });
    let member = s.lay(&device, p.regions, p.leg).await.map_err(|e| stop("lay", e))?;
    said.push(format!("{device} laid: data region {member}{}", if p.leg { ", a system slab" } else { "" }));
    if p.spare {
        step("spare", &member);
        said.push(s.spare(&member).await.map_err(|e| stop("spare", e))?);
    }
    if p.leg {
        step("leg", &device);
        said.push(s.leg(&device).await.map_err(|e| stop("leg", e))?);
    }
    Ok(said)
}

/// One join, as `GET /api/v1/storage/joins` shows it.
#[derive(Debug, Clone, Serialize)]
pub struct Job {
    pub device: String,
    pub serial: Option<String>,
    #[serde(rename = "as")]
    pub as_: As,
    /// `person` or `policy`.
    pub by: &'static str,
    /// `running`, `done` or `failed`.
    pub state: &'static str,
    pub step: String,
    pub lines: Vec<String>,
    pub error: Option<String>,
    pub started: u64,
    pub ended: Option<u64>,
}

/// How many ended joins are kept.
pub const KEEP: usize = 32;

static JOBS: Mutex<Vec<Job>> = Mutex::new(Vec::new());
static RT: OnceLock<tokio::runtime::Handle> = OnceLock::new();

fn jobs_mut() -> std::sync::MutexGuard<'static, Vec<Job>> {
    JOBS.lock().unwrap_or_else(|e| e.into_inner())
}

fn now() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

/// Every join, newest first.
pub fn jobs() -> Vec<Job> {
    let mut v = jobs_mut().clone();
    v.reverse();
    v
}

/// The runtime a join started from a plain thread (hotplug's) runs on.
pub fn runtime_here() {
    if let Ok(h) = tokio::runtime::Handle::try_current() {
        let _ = RT.set(h);
    }
}

/// A join entered as running, unless one of the same drive runs.
fn begin(p: &Plan, by: &'static str) -> Result<(), String> {
    let mut j = jobs_mut();
    let same = |x: &Job| x.device == p.device || (p.serial.is_some() && x.serial == p.serial);
    if let Some(x) = j.iter().find(|x| x.state == "running" && same(x)) {
        return Err(format!("{} is being joined already (as {}, step {})", x.device, x.as_.word(), x.step));
    }
    j.push(Job {
        device: p.device.clone(),
        serial: p.serial.clone(),
        as_: p.as_,
        by,
        state: "running",
        step: String::new(),
        lines: Vec::new(),
        error: None,
        started: now(),
        ended: None,
    });
    let ended = j.iter().filter(|x| x.state != "running").count();
    if ended > KEEP {
        if let Some(i) = j.iter().position(|x| x.state != "running") {
            j.remove(i);
        }
    }
    Ok(())
}

fn update(device: &str, f: impl FnOnce(&mut Job)) {
    let mut j = jobs_mut();
    if let Some(x) = j.iter_mut().rev().find(|x| x.device == device) {
        f(x);
    }
}

/// Start `p` as a job on the engine (`by`: `person` or `policy`).
pub fn start(state: &Arc<crate::mgmt::AppState>, p: Plan, by: &'static str) -> Result<(), String> {
    let handle = tokio::runtime::Handle::try_current().ok().or_else(|| RT.get().cloned()).ok_or("no runtime to run the join on")?;
    begin(&p, by)?;
    tracing::warn!(
        "join: {} ({}) joins this node's layout as {}, asked by {by}{} (#599)",
        p.device,
        p.serial.as_deref().map(|s| format!("serial {s}")).unwrap_or_else(|| "no serial".into()),
        p.as_.word(),
        p.want.map(|w| format!(", at {}", w.said())).unwrap_or_default()
    );
    let steps = live(state);
    handle.spawn(async move {
        let device = p.device.clone();
        let on_step = {
            let device = device.clone();
            move |name: &str, detail: &str| {
                tracing::info!("join: {device}: {name} {detail} (#599)");
                update(&device, |x| x.step = name.to_string());
            }
        };
        let r = run(&*steps, &p, &on_step).await;
        let ok = r.is_ok();
        match &r {
            Ok(lines) => tracing::warn!("join: {device} joined as {}: {} (#599)", p.as_.word(), lines.join("; ")),
            Err(e) => tracing::warn!("join: {device} did not join as {}: {e} (#599)", p.as_.word()),
        }
        update(&device, |x| {
            x.state = if ok { "done" } else { "failed" };
            x.ended = Some(now());
            match r {
                Ok(lines) => x.lines = lines,
                Err(e) => x.error = Some(e),
            }
        });
        if ok {
            crate::mgmt::hotplug::forget(&device);
        }
    });
    Ok(())
}

/// The policy's own join of a candidate that just came (`hotplug =
/// "replace"`). `None`: joining, or nothing to say (`offer`); else why not.
pub fn auto(state: &Arc<crate::mgmt::AppState>, c: &Candidate) -> Option<String> {
    let policy = Policy::from_config(&state.config.storage);
    if policy.hotplug != Hotplug::Replace {
        return None;
    }
    if c.offered.first() != Some(&"replacement") {
        return Some(format!("offered as {}: a spare or a system leg is a person's call", c.offered.join(", ")));
    }
    let checked = match check(std::slice::from_ref(c), &c.device, As::Replacement, None, &policy) {
        Ok(c) => c,
        Err((_, why)) => return Some(why),
    };
    let layout = crate::mgmt::hotplug::layout_now()?;
    match plan(&layout, &checked, As::Replacement).and_then(|p| start(state, p, "policy")) {
        Ok(()) => None,
        Err(e) => Some(e),
    }
}

#[cfg(all(target_os = "linux", target_pointer_width = "64"))]
fn live(state: &Arc<crate::mgmt::AppState>) -> Box<dyn Steps> {
    Box::new(Live { state: state.clone(), sys: "/sys".into(), poll: std::time::Duration::from_secs(10) })
}

#[cfg(not(all(target_os = "linux", target_pointer_width = "64")))]
fn live(_state: &Arc<crate::mgmt::AppState>) -> Box<dyn Steps> {
    Box::new(NoLive)
}

#[cfg(not(all(target_os = "linux", target_pointer_width = "64")))]
struct NoLive;

#[cfg(not(all(target_os = "linux", target_pointer_width = "64")))]
#[async_trait]
impl Steps for NoLive {
    async fn check(&self, _: &str, _: bool) -> Result<(), String> {
        Err("a join needs Linux".into())
    }
    async fn format(&self, _: &str, _: Want) -> Result<String, String> {
        Err("a join needs Linux".into())
    }
    async fn find(&self, _: &str, _: Option<&str>) -> Result<String, String> {
        Err("a join needs Linux".into())
    }
    async fn lay(&self, _: &str, _: StorageRegions, _: bool) -> Result<String, String> {
        Err("a join needs Linux".into())
    }
    async fn spare(&self, _: &str) -> Result<String, String> {
        Err("a join needs Linux".into())
    }
    async fn leg(&self, _: &str) -> Result<String, String> {
        Err("a join needs Linux".into())
    }
}

/// The running engine's steps.
#[cfg(all(target_os = "linux", target_pointer_width = "64"))]
struct Live {
    state: Arc<crate::mgmt::AppState>,
    sys: std::path::PathBuf,
    poll: std::time::Duration,
}

/// How long a formatted drive is waited for under its serial.
#[cfg(all(target_os = "linux", target_pointer_width = "64"))]
const FIND_WAIT: std::time::Duration = std::time::Duration::from_secs(300);

#[cfg(all(target_os = "linux", target_pointer_width = "64"))]
#[async_trait]
impl Steps for Live {
    async fn check(&self, device: &str, ready: bool) -> Result<(), String> {
        let busy = crate::mgmt::drive_busy::reasons(&self.state, device).await;
        if !busy.is_empty() {
            return Err(format!("{device} is in use: {}", busy.join("; ")));
        }
        if ready {
            let name = device.trim_start_matches("/dev/");
            let bytes = std::fs::read_to_string(self.sys.join("block").join(name).join("size"))
                .ok()
                .and_then(|s| s.trim().parse::<u64>().ok())
                .map(|s| s * 512)
                .unwrap_or(0);
            let d = device.to_string();
            let blank = tokio::task::spawn_blocking(move || crate::mgmt::hotplug::blank_on_disk(&d, bytes)).await.ok().flatten();
            match blank {
                Some(true) => {}
                Some(false) => return Err(format!("{device} holds something now (its first or last MiB is not zeros)")),
                None => return Err(format!("{device} cannot be read (an I/O error is no blank drive)")),
            }
        }
        Ok(())
    }

    async fn format(&self, device: &str, want: Want) -> Result<String, String> {
        crate::mgmt::node_install::format_to(&self.sys, &[device.to_string()], want, self.poll).await.map(|l| l.join("; "))
    }

    async fn find(&self, device: &str, serial: Option<&str>) -> Result<String, String> {
        let Some(serial) = serial.filter(|s| !s.is_empty()) else {
            let name = device.trim_start_matches("/dev/");
            return if self.sys.join("block").join(name).exists() {
                Ok(device.to_string())
            } else {
                Err(format!("{device} has no serial to be found by, and no block device"))
            };
        };
        let t = std::time::Instant::now();
        loop {
            let present = tokio::task::spawn_blocking(|| crate::drive::uevent::Sys::default().present()).await.unwrap_or_default();
            if let Some(d) = present.iter().find(|d| d.serial.as_deref() == Some(serial) && d.ready && !d.device.starts_with("/dev/sg")) {
                return Ok(d.device.clone());
            }
            if t.elapsed() > FIND_WAIT {
                return Err(format!("no block device with serial {serial} after {} s", FIND_WAIT.as_secs()));
            }
            tokio::time::sleep(std::time::Duration::from_secs(2)).await;
        }
    }

    async fn lay(&self, device: &str, regions: StorageRegions, leg: bool) -> Result<String, String> {
        use crate::image::local;
        let dev = crate::drive::open_path(device, false).await.map_err(|e| format!("cannot open {device}: {e}"))?;
        let r = local::lay_storage_drive(dev, regions, leg, crate::drive::slab::DEFAULT_SLOT_SIZE, crate::placement::topology::StorageTier::Hot)
            .await
            .map_err(|e| format!("laying {device}: {e}"))?;
        if let Err(e) = local::reread_partitions(device) {
            tracing::warn!("join: {device}: the kernel did not re-read its table ({e}) (#599)");
        }
        let member = local::partition_path(device, r.member_partition);
        // Its partition's node, for stormraid to find.
        for _ in 0..50 {
            if std::path::Path::new(&member).exists() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        }
        Ok(member)
    }

    async fn spare(&self, member: &str) -> Result<String, String> {
        use crate::mgmt::kube_publish::call;
        let node = self.state.local_node_name();
        let base = format!("{}/raidspares", crate::mgmt::kube_raidbench::GROUP_PATH);
        let path = format!("{base}/{}", spares_name(&node));
        let existing = match call(&self.state, "GET", &path, None).await {
            Ok(v) => Some(v),
            Err((404, _)) => None,
            Err((code, e)) => return Err(format!("reading RaidSpares {}: {e} ({code})", spares_name(&node))),
        };
        match spares_change(existing.as_ref(), &node, member) {
            None => Ok(format!("{member} is a host spare of {node} already")),
            Some((method, body)) => {
                let at = if method == "POST" { base } else { path };
                call(&self.state, method, &at, Some(&body)).await.map_err(|(code, e)| {
                    format!("{member} not handed to stormraid: RaidSpares {}: {e} ({code})", spares_name(&node))
                })?;
                Ok(format!("{member} a host spare of {node}'s sets (RaidSpares {}): a set missing a member takes it", spares_name(&node)))
            }
        }
    }

    async fn leg(&self, device: &str) -> Result<String, String> {
        use crate::drive::handover::{Record, DEFAULT_PATH};
        let dev = crate::drive::open_path(device, false).await.map_err(|e| format!("cannot open {device}: {e}"))?;
        let found = crate::drive::discover::slabs_in_partitions(&dev).await;
        let registry = self.state.volume_manager.lock().await.registry().clone();
        let mut ids = Vec::new();
        for f in found.into_iter().filter(|f| f.slab.role() == crate::drive::slab::SlabRole::System) {
            ids.push(f.slab.slab_id().0.to_string());
            registry.write().await.add(f.slab);
        }
        if ids.is_empty() {
            return Err(format!("{device} was laid with no system slab found on it"));
        }
        // The record the next start of the engine reads its legs from.
        let path = std::path::Path::new(DEFAULT_PATH);
        let legs = match Record::read(path) {
            Some(mut r) => {
                if !r.system_legs.iter().any(|l| l == device) {
                    r.system_legs.push(device.to_string());
                }
                if !r.slabs.iter().any(|l| l == device) {
                    r.slabs.push(device.to_string());
                }
                if let Err(e) = r.write(path) {
                    tracing::warn!("join: the handover record not written ({e}): a restart of the engine does not know {device} is a leg (#599)");
                }
                r.system_legs.len()
            }
            None => 1,
        };
        let st = self.state.clone();
        let leg = device.to_string();
        tokio::spawn(crate::lockwatch::named("the legs mend (a join)", async move {
            let r = crate::pair::legs_up_unlocked(&st.volume_manager, legs + 1).await;
            tracing::warn!(
                "join: {leg}: {} system volume(s) mirrored onto the legs ({} leg(s) added){} (#599)",
                r.volumes,
                r.legs_added,
                r.problems.first().map(|p| format!("; {p}")).unwrap_or_default()
            );
            match crate::cli::leg_local_boot(&leg).await {
                Ok(true) => {}
                Ok(false) => tracing::info!("join: {leg}: this node names no local boot disk: no ESP laid (#599)"),
                Err(e) => tracing::warn!("join: {leg}: its local boot: {e} (#599)"),
            }
        }));
        Ok(format!("{device}'s system slab {} given to the engine; the system volumes mirror onto it", ids.join(", ")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cand(dev: &str, offered: &[&'static str], left_out: bool) -> Candidate {
        Candidate {
            device: dev.into(),
            serial: Some("2TJ98VMD".into()),
            wwid: None,
            controller: None,
            bay: Some("3".into()),
            bytes: 4 << 40,
            holds: "blank",
            offered: offered.to_vec(),
            left_out,
        }
    }

    fn layout(missing: bool, legs_missing: bool) -> Value {
        let state = if missing { "degraded" } else { "optimal" };
        let gone = if missing { json!(["slot 2 is missing"]) } else { json!([]) };
        let legs = if legs_missing { json!(["/dev/sdc"]) } else { json!([]) };
        json!({
            "asked": {"block_size": 4096, "protection": "type1", "method": "sg"},
            "regions": {"boot_area": 1u64 << 30, "system": 64u64 << 30, "data": 3u64 << 40},
            "set": {"device": "/dev/ublkb65535", "state": state, "missing": gone},
            "legs_missing": legs,
        })
    }

    const OFFER: Policy = Policy { hotplug: Hotplug::Offer, join_left_out: false };

    /// #599: a person's join names an offered drive, as it is offered, with
    /// its serial; a drive the install left out waits for the setting.
    #[test]
    fn a_join_is_of_an_offered_drive_as_offered_and_confirmed_by_serial() {
        let cs = vec![cand("/dev/sdb", &["replacement", "system_leg"], false)];
        assert_eq!(check(&cs, "sdb", As::Replacement, Some(Some("2TJ98VMD")), &OFFER).unwrap().device, "/dev/sdb");
        assert_eq!(check(&cs, "/dev/sdb", As::SystemLeg, Some(Some(" 2TJ98VMD ")), &OFFER).unwrap().device, "/dev/sdb");
        assert_eq!(check(&cs, "sdc", As::Replacement, Some(Some("2TJ98VMD")), &OFFER).unwrap_err().0, 404);
        assert_eq!(check(&cs, "sdb", As::Spare, Some(Some("2TJ98VMD")), &OFFER).unwrap_err().0, 409, "not offered as a spare");
        let e = check(&cs, "sdb", As::Replacement, Some(None), &OFFER).unwrap_err();
        assert_eq!(e.0, 412);
        assert!(e.1.contains("confirm with 2TJ98VMD"), "{}", e.1);
        assert_eq!(check(&cs, "sdb", As::Replacement, Some(Some("sdb")), &OFFER).unwrap_err().0, 412);

        let left = vec![cand("/dev/sdb", &["spare", "system_leg"], true)];
        let e = check(&left, "sdb", As::Spare, Some(Some("2TJ98VMD")), &OFFER).unwrap_err();
        assert_eq!(e.0, 409);
        assert!(e.1.contains("join_left_out"), "{}", e.1);
        let allow = Policy { join_left_out: true, ..OFFER };
        assert!(check(&left, "sdb", As::Spare, Some(Some("2TJ98VMD")), &allow).is_ok());
    }

    /// The install's format and region sizes; a replacement is a leg too
    /// while a leg is missing; a spare needs a set.
    #[test]
    fn a_join_lays_the_drive_as_the_install_laid_the_others() {
        let c = cand("/dev/sdb", &["replacement", "system_leg"], false);
        let p = plan(&layout(true, false), &c, As::Replacement).unwrap();
        assert_eq!(p.want, Some(Want { block_size: 4096, pi_type: 1 }));
        assert_eq!(p.regions, StorageRegions { boot_bytes: 1 << 30, system_bytes: 64 << 30, member_bytes: 3 << 40 });
        assert!(p.spare && !p.leg);
        assert!(plan(&layout(true, true), &c, As::Replacement).unwrap().leg, "a leg is missing: the replacement is one");
        let p = plan(&layout(false, false), &c, As::SystemLeg).unwrap();
        assert!(p.leg && p.spare, "a leg's data region joins the set's spares");

        let mut no_set = layout(false, false);
        no_set["set"] = Value::Null;
        assert!(plan(&no_set, &c, As::Spare).unwrap_err().contains("no node-data set"));
        let p = plan(&no_set, &c, As::SystemLeg).unwrap();
        assert!(p.leg && !p.spare);
        let mut no_regions = layout(false, false);
        no_regions.as_object_mut().unwrap().remove("regions");
        assert!(plan(&no_regions, &c, As::SystemLeg).unwrap_err().contains("region sizes"));
        let mut not_asked = layout(false, false);
        not_asked.as_object_mut().unwrap().remove("asked");
        assert_eq!(plan(&not_asked, &c, As::SystemLeg).unwrap().want, None, "taken as it is");
    }

    /// The region handed to stormraid: the object made, or its drives
    /// patched with it added, once.
    #[test]
    fn the_data_region_is_added_to_the_nodes_raidspares_once() {
        let (m, v) = spares_change(None, "forge1", "/dev/sdb4").unwrap();
        assert_eq!(m, "POST");
        assert_eq!(v["metadata"]["name"], "stormblock-forge1");
        assert_eq!(v["spec"]["node"], "forge1");
        assert_eq!(v["spec"]["drives"], json!([{"path": "/dev/sdb4"}]));
        let have = json!({"spec": {"node": "forge1", "drives": [{"wwn": "0x5000c5"}, {"path": "/dev/sdc4"}]}});
        let (m, v) = spares_change(Some(&have), "forge1", "/dev/sdb4").unwrap();
        assert_eq!(m, "PATCH");
        assert_eq!(v["spec"]["drives"], json!([{"wwn": "0x5000c5"}, {"path": "/dev/sdc4"}, {"path": "/dev/sdb4"}]));
        assert!(spares_change(Some(&have), "forge1", "/dev/sdc4").is_none());
    }

    #[derive(Default)]
    struct Fake {
        calls: Mutex<Vec<String>>,
        fail: Option<&'static str>,
    }

    impl Fake {
        fn did(&self, s: String, step: &str) -> Result<String, String> {
            self.calls.lock().unwrap().push(s);
            if self.fail == Some(step) {
                return Err(format!("{step} refused"));
            }
            Ok(step.to_string())
        }
    }

    #[async_trait]
    impl Steps for Fake {
        async fn check(&self, d: &str, ready: bool) -> Result<(), String> {
            self.did(format!("check {d} {ready}"), "check").map(|_| ())
        }
        async fn format(&self, d: &str, w: Want) -> Result<String, String> {
            self.did(format!("format {d} {}", w.said()), "format")
        }
        async fn find(&self, d: &str, s: Option<&str>) -> Result<String, String> {
            self.did(format!("find {d} {}", s.unwrap_or("-")), "find").map(|_| "/dev/sdf".into())
        }
        async fn lay(&self, d: &str, _: StorageRegions, leg: bool) -> Result<String, String> {
            self.did(format!("lay {d} leg={leg}"), "lay").map(|_| format!("{d}4"))
        }
        async fn spare(&self, m: &str) -> Result<String, String> {
            self.did(format!("spare {m}"), "spare")
        }
        async fn leg(&self, d: &str) -> Result<String, String> {
            self.did(format!("leg {d}"), "leg")
        }
    }

    /// In /init's order, under the name the format left it; a step that
    /// fails stops the join and is named.
    #[tokio::test]
    async fn a_join_runs_in_order_and_stops_at_a_failed_step() {
        let c = cand("/dev/sdb", &["replacement", "system_leg"], false);
        let p = plan(&layout(true, true), &c, As::Replacement).unwrap();
        let f = Fake::default();
        let steps = Mutex::new(Vec::new());
        let said = run(&f, &p, &|n: &str, _: &str| steps.lock().unwrap().push(n.to_string())).await.unwrap();
        assert_eq!(
            *f.calls.lock().unwrap(),
            [
                "check /dev/sdb true",
                "format /dev/sdb 4096 + PI type 1",
                "find /dev/sdb 2TJ98VMD",
                "lay /dev/sdf leg=true",
                "spare /dev/sdf4",
                "leg /dev/sdf"
            ]
        );
        assert_eq!(*steps.lock().unwrap(), ["check", "format", "find", "lay", "spare", "leg"]);
        assert!(said.iter().any(|l| l == "/dev/sdb is /dev/sdf now"), "{said:?}");

        let f = Fake { fail: Some("lay"), ..Default::default() };
        let e = run(&f, &p, &|_: &str, _: &str| {}).await.unwrap_err();
        assert_eq!(e, "lay: lay refused");
        assert!(!f.calls.lock().unwrap().iter().any(|c| c.starts_with("spare")), "nothing after a stop");
    }

    /// One join of a drive at a time, by device or serial.
    #[test]
    fn a_drive_is_never_joined_twice_at_once() {
        let c = cand("/dev/sdz", &["spare"], false);
        let mut p = plan(&layout(false, false), &c, As::Spare).unwrap();
        p.serial = Some("SERIAL-TWICE".into());
        begin(&p, "person").unwrap();
        assert!(begin(&p, "policy").unwrap_err().contains("being joined already"));
        let mut q = p.clone();
        q.device = "/dev/sdy".into();
        assert!(begin(&q, "person").is_err(), "the same serial under another name");
        update("/dev/sdz", |x| x.state = "done");
        assert!(begin(&p, "person").is_ok(), "again once it ended");
        assert!(jobs().iter().any(|j| j.device == "/dev/sdz" && j.state == "running"));
    }

    #[test]
    fn the_policy_is_read_from_settings() {
        let mut c = crate::mgmt::config::StorageSection::default();
        assert_eq!(Policy::from_config(&c), OFFER);
        c.hotplug = Some("replace".into());
        c.join_left_out = true;
        assert_eq!(Policy::from_config(&c), Policy { hotplug: Hotplug::Replace, join_left_out: true });
        c.hotplug = Some("always".into());
        assert_eq!(Policy::from_config(&c).hotplug, Hotplug::Offer);
    }
}
