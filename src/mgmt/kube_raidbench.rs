//! Scratch volumes for stormraid's write benches (#728, stormraid#81).
//!
//! A `RaidBench` (stormraid's CRD, `storage.storm.io/v1alpha1`) with
//! `spec.set`, `mode: write` and `destroyData: true` benches a set in
//! service. It never writes the set's own device, only `spec.scratchDevice`,
//! and stays `Pending` until that is named. A scratch volume is what this
//! engine makes for it:
//!
//! 1. a bench of this node's set, not yet run and with no scratch device,
//!    gets a volume `raidbench-<bench>` of [`SCRATCH_BYTES`], every extent
//!    on the slab the set backs (the RaidSet's `status.device`), exposed as
//!    a ublk device here;
//! 2. its path is merge-patched into the bench's `spec.scratchDevice`, which
//!    stormraid's controller runs on its next pass;
//! 3. the volume goes once the bench is `Succeeded`, `Failed` or `Refused`,
//!    or is gone.
//!
//! Nothing is kept between passes: the volumes are found by their name, so
//! an engine restarted during a bench still deletes its scratch after it.
//! The role allowing `get/list/watch` on raidbenches and raidsets and
//! `patch` on raidbenches is stormcos's (`deploy/rbac.yaml` there).

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use serde_json::{json, Value};

use crate::mgmt::kube_publish::{call, Summary};
use crate::mgmt::AppState;
use crate::volume::VolumeId;

/// stormraid's API group and version.
pub const GROUP_PATH: &str = "/apis/storage.storm.io/v1alpha1";
/// A scratch volume's size: the bench writes at most its seconds times the
/// set's rate, synced, and 2 GiB is a minute at 30 MB/s.
pub const SCRATCH_BYTES: u64 = 2 << 30;
/// Its name before the bench's.
pub const PREFIX: &str = "raidbench-";
/// Phases after which a bench writes nothing more.
pub const ENDED: [&str; 3] = ["Succeeded", "Failed", "Refused"];

/// What is said once between passes.
#[derive(Default)]
pub struct Benches {
    said: BTreeSet<String>,
}

/// Whether a bench asks this engine for a scratch volume now.
pub fn wants_scratch(bench: &Value) -> bool {
    let spec = &bench["spec"];
    let phase = bench["status"]["phase"].as_str().unwrap_or("");
    spec["set"].as_str().is_some_and(|s| !s.is_empty())
        && spec["mode"].as_str() == Some("write")
        && spec["destroyData"].as_bool() == Some(true)
        && spec["scratchDevice"].as_str().is_none_or(str::is_empty)
        && (phase.is_empty() || phase == "Pending")
}

/// Whether a bench is done with its scratch volume (or gone: `None`).
pub fn scratch_done(bench: Option<&Value>) -> bool {
    match bench {
        None => true,
        Some(b) => ENDED.contains(&b["status"]["phase"].as_str().unwrap_or("")),
    }
}

/// Whether `path` is the device `set_device` or a partition of it: `p` and
/// a number after a name that ends in a digit (`ublkb65535p1`), a number
/// after one that does not (`sda3`).
pub fn on_device(path: &str, set_device: &str) -> bool {
    let Some(rest) = path.strip_prefix(set_device) else { return false };
    if rest.is_empty() {
        return true;
    }
    let num = if set_device.ends_with(|c: char| c.is_ascii_digit()) { rest.strip_prefix('p') } else { Some(rest) };
    num.is_some_and(|n| !n.is_empty() && n.chars().all(|c| c.is_ascii_digit()))
}

fn items(v: &Value) -> BTreeMap<String, Value> {
    let mut out = BTreeMap::new();
    for it in v["items"].as_array().into_iter().flatten() {
        if let Some(n) = it["metadata"]["name"].as_str() {
            out.insert(n.to_string(), it.clone());
        }
    }
    out
}

/// One pass. A cluster without stormraid's CRDs (a 404) is no error.
pub async fn pass(state: &Arc<AppState>, b: &mut Benches, s: &mut Summary) -> Result<(), String> {
    let benches = match call(state, "GET", &format!("{GROUP_PATH}/raidbenches"), None).await {
        Ok(v) => items(&v),
        Err((404, _)) => BTreeMap::new(),
        Err((_, e)) => return Err(e),
    };
    // Scratch volumes whose bench has ended or gone.
    let scratch: Vec<(VolumeId, String)> = state
        .volume_manager
        .lock()
        .await
        .list_volumes()
        .await
        .into_iter()
        .filter_map(|(id, name, ..)| name.strip_prefix(PREFIX).map(|bench| (id, bench.to_string())))
        .collect();
    for (id, bench) in &scratch {
        if scratch_done(benches.get(bench)) {
            delete_scratch(state, *id, bench).await;
            s.deleted += 1;
        }
    }
    let wanted: Vec<(&String, &Value)> = benches.iter().filter(|(_, v)| wants_scratch(v)).collect();
    if wanted.is_empty() {
        return Ok(());
    }
    let sets = match call(state, "GET", &format!("{GROUP_PATH}/raidsets"), None).await {
        Ok(v) => items(&v),
        Err((_, e)) => return Err(e),
    };
    let node = state.local_node_name();
    for (name, bench) in wanted {
        let set_name = bench["spec"]["set"].as_str().unwrap_or_default();
        let Some(set) = sets.get(set_name) else {
            if b.said.insert(format!("{name}:noset")) {
                tracing::info!("raidbench {name}: no RaidSet {set_name} (#728)");
            }
            continue;
        };
        // This node's bench: its own node, else its set's.
        let bench_node = bench["spec"]["node"].as_str().filter(|n| !n.is_empty()).or(set["spec"]["node"].as_str());
        if bench_node.is_some_and(|n| n != node) {
            continue;
        }
        let Some(device) = set["status"]["device"].as_str().filter(|d| !d.is_empty()) else {
            if b.said.insert(format!("{name}:nodevice")) {
                tracing::info!("raidbench {name}: RaidSet {set_name} is not served yet (no status.device) (#728)");
            }
            continue;
        };
        match scratch_for(state, name, device, scratch.iter().find(|(_, n)| n == name).map(|(id, _)| *id)).await {
            Ok(path) => {
                let patch = json!({ "spec": { "scratchDevice": path } });
                call(state, "PATCH", &format!("{GROUP_PATH}/raidbenches/{name}"), Some(&patch))
                    .await
                    .map_err(|(_, e)| e)?;
                tracing::info!("raidbench {name}: scratch volume {PREFIX}{name} on {device}'s slab, at {path} (#728)");
                s.applied += 1;
            }
            Err(why) => {
                if b.said.insert(format!("{name}:{why}")) {
                    tracing::warn!("raidbench {name}: no scratch volume: {why} (#728)");
                }
                s.refused += 1;
            }
        }
    }
    Ok(())
}

/// The bench's scratch volume, made on the set's slab when it is not there
/// yet, and its ublk device's path.
async fn scratch_for(state: &Arc<AppState>, bench: &str, set_device: &str, have: Option<VolumeId>) -> Result<String, String> {
    let id = match have {
        Some(id) => id,
        None => {
            let slab = {
                let reg = state.volume_manager.lock().await.registry().clone();
                let reg = reg.read().await;
                let mut found = None;
                for (id, s) in reg.iter() {
                    if on_device(&s.device().id().path, set_device) {
                        found = Some(*id);
                        break;
                    }
                }
                found
            };
            let slab = slab.ok_or_else(|| format!("no slab of this engine is on {set_device}"))?;
            let name = format!("{PREFIX}{bench}");
            state
                .volume_manager
                .lock()
                .await
                .create_volume_with(&name, SCRATCH_BYTES, crate::volume::CreateOptions::pinned_to(slab))
                .await
                .map_err(|e| format!("{name} on slab {}: {e}", slab.0))?
        }
    };
    let device = state
        .volume_manager
        .lock()
        .await
        .get_volume(&id)
        .ok_or_else(|| format!("volume {id} vanished as it was made"))?;
    crate::mgmt::ublk_export::attach_local(state, &id.0.to_string(), id.0, device)
        .await
        .map_err(|e| match e {
            crate::mgmt::ublk_export::LocalAttachError::Deleted(w) | crate::mgmt::ublk_export::LocalAttachError::NoDevice(w) => w,
        })
}

/// Its device down, then the volume.
async fn delete_scratch(state: &Arc<AppState>, id: VolumeId, bench: &str) {
    let wait = state.ublk_exports.lock().await.remove(&id.0.to_string());
    let left = wait.settle(std::time::Duration::from_secs(10)).await;
    if !left.is_empty() {
        tracing::warn!("raidbench {bench}: the scratch device {} is still stopping; the volume is deleted on a later pass (#728)", left.join(", "));
        return;
    }
    match state.volume_manager.lock().await.delete_volume(id).await {
        Ok(()) => tracing::info!("raidbench {bench}: scratch volume {PREFIX}{bench} deleted (#728)"),
        Err(e) => tracing::warn!("raidbench {bench}: scratch volume {PREFIX}{bench}: {e} (#728)"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// #728: which benches get a scratch volume, and when it goes.
    #[test]
    fn a_write_bench_of_a_set_not_yet_run_wants_scratch() {
        let b = |spec: Value, phase: Option<&str>| json!({ "spec": spec, "status": phase.map(|p| json!({"phase": p})) });
        let w = json!({"set": "node-data", "mode": "write", "destroyData": true});
        assert!(wants_scratch(&b(w.clone(), None)));
        assert!(wants_scratch(&b(w.clone(), Some("Pending"))));
        assert!(!wants_scratch(&b(w.clone(), Some("Running"))), "under way");
        assert!(!wants_scratch(&b(w.clone(), Some("Succeeded"))));
        let mut named = w.clone();
        named["scratchDevice"] = json!("/dev/ublkb7");
        assert!(!wants_scratch(&b(named, None)), "named already");
        let mut empty = w.clone();
        empty["scratchDevice"] = json!("");
        assert!(wants_scratch(&b(empty, None)), "an empty name is none");
        assert!(!wants_scratch(&b(json!({"set": "node-data", "mode": "read", "destroyData": true}), None)));
        assert!(!wants_scratch(&b(json!({"set": "node-data", "mode": "write"}), None)), "destroyData must be said");
        assert!(!wants_scratch(&b(json!({"drives": [], "mode": "write", "destroyData": true}), None)), "a drives bench makes its own set");

        assert!(scratch_done(None), "the bench is gone");
        for p in ENDED {
            assert!(scratch_done(Some(&json!({"status": {"phase": p}}))));
        }
        assert!(!scratch_done(Some(&json!({"status": {"phase": "Running"}}))));
        assert!(!scratch_done(Some(&json!({}))));
    }

    #[test]
    fn a_slab_is_on_the_set_device_or_a_partition_of_it() {
        assert!(on_device("/dev/ublkb65535", "/dev/ublkb65535"));
        assert!(on_device("/dev/ublkb65535p1", "/dev/ublkb65535"));
        assert!(!on_device("/dev/ublkb655350", "/dev/ublkb65535"), "another device, not a partition");
        assert!(on_device("/dev/sdb3", "/dev/sdb"));
        assert!(!on_device("/dev/sdbp3", "/dev/sdb"));
        assert!(!on_device("/dev/ublkb6553", "/dev/ublkb65535"));
        assert!(!on_device("/dev/sda3", "/dev/ublkb65535"));
        assert!(on_device("/dev/md0p2", "/dev/md0"));
    }
}
