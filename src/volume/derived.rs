//! Boot-time repair of explicitly disposable clones (#241).
//! The image builder owns the policy: only names passed as `--derived` may
//! lose their writes. The golden's sealed hash is the reference for both.

use std::path::Path;
use std::sync::{Mutex, Once, atomic::{AtomicU64, Ordering}};

use serde::{Deserialize, Serialize};

use super::VolumeManager;

const REPORT: &str = "/run/stormblock/derived-reseeds.json";
static LOAD: Once = Once::new();
static COUNT: AtomicU64 = AtomicU64::new(0);
static LAST: Mutex<Option<String>> = Mutex::new(None);

#[derive(Default, Serialize, Deserialize)]
pub struct Report {
    pub count: u64,
    pub last: Option<String>,
}

pub fn report() -> Report {
    Report { count: COUNT.load(Ordering::Relaxed), last: LAST.try_lock().ok().and_then(|v| v.clone()) }
}

/// Called before starting the node API, so health never reads `/run`.
pub fn init() {
    LOAD.call_once(|| {
        let saved = read_report(Path::new(REPORT));
        COUNT.store(saved.count, Ordering::Relaxed);
        *LAST.lock().unwrap_or_else(|e| e.into_inner()) = saved.last;
    });
}

fn read_report(path: &Path) -> Report {
    std::fs::read(path).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default()
}

fn record(path: &Path, name: &str) -> anyhow::Result<()> {
    use std::io::Write;
    init();
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut report = read_report(path);
    report.count = report.count.saturating_add(1);
    report.last = Some(name.to_owned());
    let tmp = path.with_extension("tmp");
    let mut file = std::fs::OpenOptions::new().create(true).truncate(true).write(true).open(&tmp)?;
    file.write_all(&serde_json::to_vec(&report)?)?;
    file.sync_all()?;
    std::fs::rename(&tmp, path)?;
    COUNT.store(report.count, Ordering::Relaxed);
    *LAST.lock().unwrap_or_else(|e| e.into_inner()) = report.last;
    Ok(())
}

/// Called after flow-over/install has selected the node's actual volumes and
/// before any export. A mismatch is repaired and checked again; an unreadable
/// or mismatched golden is never used to seed a replacement.
pub async fn check_and_reseed(mgr: &mut VolumeManager, names: &[String]) -> anyhow::Result<()> {
    check_and_reseed_at(mgr, names, Path::new(REPORT)).await
}

async fn check_and_reseed_at(mgr: &mut VolumeManager, names: &[String], report_path: &Path) -> anyhow::Result<()> {
    for name in names {
        let matches: Vec<_> = mgr.list_volumes().await.into_iter().filter(|(_, n, _, _)| n == name).collect();
        anyhow::ensure!(matches.len() == 1, "derived volume {name}: expected one exact name, found {}", matches.len());
        let id = matches[0].0;
        let source = mgr.parent(&id).ok_or_else(|| anyhow::anyhow!("derived volume {name} has no golden parent"))?;
        anyhow::ensure!(mgr.is_sealed(&source), "derived volume {name}: parent {} is not sealed", source.0);
        anyhow::ensure!(!mgr.is_sealed(&id), "derived volume {name} is sealed, not a writable clone");
        let clone_size = mgr.get_volume(&id).expect("listed volume exists").capacity_bytes();
        let source_size = mgr.get_volume(&source).ok_or_else(|| anyhow::anyhow!("derived volume {name}: golden {} is absent", source.0))?.capacity_bytes();
        anyhow::ensure!(clone_size == source_size, "derived volume {name}: size {clone_size} differs from golden size {source_size}");
        let seal = mgr.seal_digest(&source).ok_or_else(|| anyhow::anyhow!("derived volume {name}: golden {} has no seal digest", source.0))?;
        let source_read = super::digest::compute_at_boot(mgr, source).await
            .map_err(|e| anyhow::anyhow!("derived volume {name}: reading golden {}: {e}", source.0))?;
        anyhow::ensure!(source_read.sha256 == seal.sha256, "derived volume {name}: golden {} differs from its seal; refusing to reseed from damaged source", source.0);

        let clone_read = super::digest::compute_at_boot(mgr, id).await;
        if clone_read.as_ref().is_ok_and(|r| r.sha256 == seal.sha256) {
            continue;
        }
        let why = match clone_read {
            Ok(r) => format!("digest mismatch (expected {}, got {})", hex::encode(seal.sha256), hex::encode(r.sha256)),
            Err(e) => format!("unreadable: {e}"),
        };
        eprintln!("WARNING: derived volume {name} corrupt: {why}; reseeding from golden {} (#241)", source.0);
        tracing::error!(volume = %name, golden = %source.0, reason = %why, "derived volume corrupt; reseeding from golden (#241)");
        mgr.reset_volume(id, source).await
            .map_err(|e| anyhow::anyhow!("derived volume {name}: reseed failed: {e}"))?;
        mgr.persist_checked().await
            .map_err(|e| anyhow::anyhow!("derived volume {name}: saving reseed failed: {e}"))?;
        let verified = super::digest::compute_at_boot(mgr, id).await?;
        anyhow::ensure!(verified.sha256 == seal.sha256, "derived volume {name}: reseed did not restore the golden digest");
        record(report_path, name)?;
        eprintln!("WARNING: derived volume {name} reseeded and verified against golden {} (#241)", source.0);
        tracing::error!(volume = %name, golden = %source.0, "derived volume reseeded and verified (#241)");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use crate::drive::BlockDevice;
    use crate::drive::filedev::FileDevice;
    use crate::drive::slab::{Slab, SlabFormat};
    use crate::placement::topology::StorageTier;
    use crate::volume::metadata::{SealDigest, Verdict};

    #[test]
    fn report_defaults_when_absent_and_reads_a_record() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("reseeds.json");
        assert_eq!(read_report(&path).count, 0);
        std::fs::write(&path, r#"{"count":2,"last":"cni-bin"}"#).unwrap();
        let got = read_report(&path);
        assert_eq!(got.count, 2);
        assert_eq!(got.last.as_deref(), Some("cni-bin"));
    }

    #[tokio::test]
    async fn mismatched_clone_is_reseeded_once_and_golden_must_be_intact() {
        const SLOT: u64 = 1024 * 1024;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("slab.bin").to_string_lossy().to_string();
        let dev: Arc<dyn BlockDevice> = Arc::new(FileDevice::open_with_capacity(&path, 128 * SLOT).await.unwrap());
        let slab = Slab::format_with(dev, SlabFormat::new(SLOT, StorageTier::Hot)).await.unwrap();
        let mut mgr = VolumeManager::new(SLOT);
        mgr.add_slab(slab).await;
        let golden = mgr.create_volume_any("cni-bin.golden", 2 * SLOT).await.unwrap();
        let data = vec![0x5Au8; SLOT as usize];
        mgr.get_volume(&golden).unwrap().write(0, &data).await.unwrap();
        mgr.get_volume(&golden).unwrap().flush().await.unwrap();
        mgr.seal_volume(golden, None).await.unwrap();
        let sha = super::super::digest::compute_at_boot(&mgr, golden).await.unwrap().sha256;
        mgr.set_seal_digest(golden, Some(SealDigest { sha256: sha, verdict: Verdict::Unchecked, checked_at: 0 }));
        let clone = mgr.create_snapshot(golden, "cni-bin").await.unwrap();
        mgr.get_volume(&clone).unwrap().write(4096, &[0xA5; 4096]).await.unwrap();
        mgr.get_volume(&clone).unwrap().flush().await.unwrap();
        let report = dir.path().join("reseeds.json");
        check_and_reseed_at(&mut mgr, &["cni-bin".into()], &report).await.unwrap();
        assert_eq!(read_report(&report).count, 1);
        assert_eq!(super::super::digest::compute_at_boot(&mgr, clone).await.unwrap().sha256, sha);
        check_and_reseed_at(&mut mgr, &["cni-bin".into()], &report).await.unwrap();
        assert_eq!(read_report(&report).count, 1, "an intact clone is not reseeded");
        mgr.set_seal_digest(golden, Some(SealDigest { sha256: [0; 32], verdict: Verdict::Unchecked, checked_at: 0 }));
        assert!(check_and_reseed_at(&mut mgr, &["cni-bin".into()], &report).await.is_err());
        assert_eq!(read_report(&report).count, 1, "a damaged golden is never used");
    }
}
