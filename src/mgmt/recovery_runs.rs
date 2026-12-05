//! Each array's last recovery runs kept across an engine restart (#588):
//! the last rebuild, scrub and resync-after-a-cut of every array, as their
//! status said it, in `<data_dir>/recovery-runs.json` (captured into the
//! `stormblock-state` volume with the rest of the data directory).
//!
//! A watcher per array writes what changed every few seconds while a run
//! goes and once when it ends. After a restart the API shows the kept run
//! where this engine has none of its own; a kept run that still said
//! `running` was cut short by the restart and is shown so.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Weak};
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::raid::rebuild::{RebuildStatus, ScrubStatus};
use crate::raid::RaidArray;

pub const FILE: &str = "recovery-runs.json";

/// How often a watcher looks.
const EVERY: Duration = Duration::from_secs(5);

/// What a cut-short run says.
pub const CUT_SHORT: &str = "cut short by an engine restart";

/// One array's last runs.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct KeptRuns {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rebuild: Option<RebuildStatus>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scrub: Option<ScrubStatus>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resync: Option<ScrubStatus>,
}

impl KeptRuns {
    fn is_empty(&self) -> bool {
        self.rebuild.is_none() && self.scrub.is_none() && self.resync.is_none()
    }

    /// Each kind this engine ran replaces the kept one; the others stay.
    fn merged(&self, live: &KeptRuns) -> KeptRuns {
        KeptRuns {
            rebuild: live.rebuild.clone().or_else(|| self.rebuild.clone()),
            scrub: live.scrub.clone().or_else(|| self.scrub.clone()),
            resync: live.resync.clone().or_else(|| self.resync.clone()),
        }
    }

    /// As read after a restart: a run that still said `running` stopped
    /// with the engine.
    pub fn as_kept(mut self) -> KeptRuns {
        if let Some(r) = self.rebuild.as_mut().filter(|r| r.running) {
            r.running = false;
            r.eta_seconds = None;
            if r.error.is_none() {
                r.error = Some(CUT_SHORT.to_string());
            }
        }
        for s in [self.scrub.as_mut(), self.resync.as_mut()].into_iter().flatten() {
            if s.running {
                s.running = false;
                s.eta_seconds = None;
                if s.error.is_none() {
                    s.error = Some(CUT_SHORT.to_string());
                }
            }
        }
        self
    }
}

/// Every array's kept runs, by array id.
pub fn load(dir: &Path) -> BTreeMap<String, KeptRuns> {
    std::fs::read(dir.join(FILE)).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default()
}

/// One array's kept runs, as a restart leaves them.
pub fn kept(dir: &Path, array: &str) -> Option<KeptRuns> {
    load(dir).remove(array).map(KeptRuns::as_kept)
}

/// The writes of every watcher, one at a time.
static WRITE: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Merge `live` into the array's entry and write the file (a dot-file
/// renamed over it, so a capture never takes half of one).
pub fn save(dir: &Path, array: &str, live: &KeptRuns) -> std::io::Result<()> {
    let _g = WRITE.lock().unwrap_or_else(|e| e.into_inner());
    let mut all = load(dir);
    let next = all.get(array).cloned().unwrap_or_default().merged(live);
    if all.get(array) == Some(&next) {
        return Ok(());
    }
    all.insert(array.to_string(), next);
    let tmp: PathBuf = dir.join(format!(".{FILE}.tmp"));
    std::fs::write(&tmp, serde_json::to_vec_pretty(&all).map_err(std::io::Error::other)?)?;
    std::fs::rename(&tmp, dir.join(FILE))
}

/// Forget a released array's runs.
pub fn forget(dir: &Path, array: &str) {
    let _g = WRITE.lock().unwrap_or_else(|e| e.into_inner());
    let mut all = load(dir);
    if all.remove(array).is_some() {
        let tmp = dir.join(format!(".{FILE}.tmp"));
        if std::fs::write(&tmp, serde_json::to_vec_pretty(&all).unwrap_or_default()).is_ok() {
            let _ = std::fs::rename(&tmp, dir.join(FILE));
        }
    }
}

/// The array's runs as its status has them now.
pub fn live(a: &RaidArray) -> KeptRuns {
    let s = a.status();
    KeptRuns { rebuild: s.rebuild, scrub: s.scrub, resync: s.resync }
}

/// Keep `array`'s runs in `dir` until it stops or is released.
pub fn watch(dir: PathBuf, array: &Arc<RaidArray>) {
    let id = array.array_id().0.to_string();
    let weak: Weak<RaidArray> = Arc::downgrade(array);
    tokio::spawn(async move {
        let mut last = KeptRuns::default();
        let mut warned = false;
        loop {
            let Some(a) = weak.upgrade() else { break };
            if a.is_released() {
                forget(&dir, &id);
                break;
            }
            let stopped = a.is_stopped();
            let now = live(&a);
            drop(a);
            if !now.is_empty() && now != last {
                match save(&dir, &id, &now) {
                    Ok(()) => last = now,
                    Err(e) if !warned => {
                        warned = true;
                        tracing::warn!("array {id}: its recovery runs not kept in {}: {e}", dir.display());
                    }
                    Err(_) => {}
                }
            }
            if stopped {
                break;
            }
            tokio::time::sleep(EVERY).await;
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scrub(running: bool, done: u64) -> ScrubStatus {
        ScrubStatus {
            done_bytes: done,
            total_bytes: 100,
            percent: done as f64,
            running,
            repair: false,
            mismatches: 1,
            repaired: 0,
            rate_bytes_per_sec: 10,
            eta_seconds: running.then_some(5),
            started_at: 1_000,
            finished_at: (!running).then_some(1_010),
            error: None,
        }
    }

    #[test]
    fn the_last_runs_are_kept_and_a_running_one_reads_cut_short() {
        let d = tempfile::TempDir::new().unwrap();
        let resync = KeptRuns { resync: Some(scrub(false, 100)), ..Default::default() };
        save(d.path(), "a1", &resync).unwrap();
        // A scrub that runs later keeps the resync beside it.
        save(d.path(), "a1", &KeptRuns { scrub: Some(scrub(true, 40)), ..Default::default() }).unwrap();
        let all = load(d.path());
        assert_eq!(all["a1"].resync, resync.resync);
        assert!(all["a1"].scrub.as_ref().unwrap().running, "as written");
        // Read after a restart: the scrub stopped with the engine.
        let k = kept(d.path(), "a1").unwrap();
        let s = k.scrub.unwrap();
        assert!(!s.running);
        assert_eq!((s.done_bytes, s.eta_seconds, s.error.as_deref()), (40, None, Some(CUT_SHORT)));
        assert_eq!(k.resync.unwrap().error, None, "a finished run is as it ended");
        assert!(kept(d.path(), "a2").is_none());
        forget(d.path(), "a1");
        assert!(load(d.path()).is_empty());
        assert!(!d.path().join(format!(".{FILE}.tmp")).exists());
    }
}
