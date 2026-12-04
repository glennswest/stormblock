//! The install-config's `erase:` word (#788, stormcos#1711): one volume,
//! `stormcert-data`, laid again empty by `boot-local`, once.
//!
//! The owner, 2026-12-03: "Can stormbootx empty your stormcert-data? that
//! would be the way" / "Just to erase stormcert data", and "I like the
//! install-config - looks good for both triggers." So there is one channel
//! and one code path, whichever way the word arrives:
//! - **live**: written into the running node's install-config
//!   (`/state/config/install-config.yaml`, in `stormcos-state`), then the
//!   node reboots;
//! - **a stormbootx maintenance boot**, or forge's claim: in that boot's
//!   install-config (`/run/stormblock/install-config.yaml`, the media's, or
//!   `install-config.forge.yaml`, forge's).
//!
//! ```yaml
//! erase:
//!   volume: stormcert-data   # the only volume it takes
//!   id: c2nr0q2-1711-3       # run once: a later boot with the same id does nothing
//!   appliance: allowed       # the owner's word, needed on an appliance
//! ```
//!
//! **When**: on a boot from the node's own disk, after the slabs are opened
//! and the volumes read, right after a release ticket (#291), before
//! anything is resolved, exported or mounted. Never on a boot from the
//! appliance's claim, never `--check`.
//!
//! **What**: as a release lays a volume again: the volume is deleted, its
//! freed slots queued for overwrite (`Erasing`, the successor's eraser), and
//! a fresh clone of the sealed golden it was cloned from is laid under the
//! same name with a new filesystem identity, of the same origin. Empty: that
//! golden is stormcos's blank (`blank_golden stormcert-data 64M`).
//!
//! **Once**: each id's outcome is kept in `stormblock-state`
//! (`erase-words.json`). The record is written `running`, with the golden,
//! before the delete: a boot cut part-way lays the volume on the next boot,
//! never leaves it missing. A word whose id is recorded `done` is said and
//! left.
//!
//! **Guards** (said on the console, nothing erased, the boot goes on, and
//! nothing recorded, so a corrected word under the same id runs):
//! - any volume but `stormcert-data`: refused (the owner's scope);
//! - no `id`: refused (it could not be run only once);
//! - an **appliance** (its state holds boothost records: it serves other
//!   machines' boot claims, as forge and forge1 do) without `appliance:
//!   allowed`: refused. Erasing stormcert-data there loses the forge CA;
//! - a volume with no sealed golden to lay it from: refused.

use std::sync::Arc;

use serde::{Deserialize, Serialize};

use crate::drive::erase::EraseLevel;
use crate::image::storage::{top_level, Yaml};

/// The only volume the word takes.
pub const VOLUME: &str = "stormcert-data";
/// Each id's outcome, in `stormblock-state`.
pub const RECORD: &str = "erase-words.json";
/// The owner's word on an appliance.
pub const APPLIANCE_ALLOWED: &str = "allowed";

/// The boot's install-configs, in the order they are read: the boot media's,
/// forge's claim.
pub const STAGED: [&str; 2] = ["/run/stormblock/install-config.yaml", "/run/stormblock/install-config.forge.yaml"];
/// The node's own, inside `stormcos-state`.
pub const NODE_STATE_VOLUME: &str = "stormcos-state";
pub const NODE_CONFIG: &str = "/config/install-config.yaml";

/// The word as written.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Word {
    pub volume: String,
    pub id: Option<String>,
    pub appliance: Option<String>,
}

/// The `erase:` word of an install-config: `Ok(None)` when it has none.
pub fn parse(doc: &str) -> Result<Option<Word>, String> {
    let Some(v) = top_level(doc, "erase")? else { return Ok(None) };
    let s = |v: &Yaml, what: &str| match v {
        Yaml::Str(s) => Ok(s.trim().to_string()),
        _ => Err(format!("erase.{what} is not a value")),
    };
    match v {
        Yaml::Map(m) => {
            let mut w = Word { volume: String::new(), id: None, appliance: None };
            for (k, v) in &m {
                match k.as_str() {
                    "volume" => w.volume = s(v, "volume")?,
                    "id" => w.id = Some(s(v, "id")?).filter(|x| !x.is_empty()),
                    "appliance" => w.appliance = Some(s(v, "appliance")?),
                    o => return Err(format!("erase has '{o}', which is none of: volume, id, appliance")),
                }
            }
            if w.volume.is_empty() {
                return Err("erase has no volume".into());
            }
            Ok(Some(w))
        }
        Yaml::Str(x) if x.trim().is_empty() => Ok(None),
        _ => Err("erase is not a mapping (volume, id, appliance)".into()),
    }
}

/// One id's outcome.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Outcome {
    pub volume: String,
    /// `running` (saved before the delete), `done`, or `absent` (no such
    /// volume when the word came).
    pub state: String,
    /// Where the word was read.
    pub source: String,
    /// The golden it is laid from (its id).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from: Option<String>,
    /// Slots and bytes queued for overwrite.
    #[serde(default)]
    pub slots: u64,
    #[serde(default)]
    pub bytes: u64,
    /// Seconds since the epoch.
    pub at: u64,
}

/// The record: id → outcome.
pub type Record = std::collections::BTreeMap<String, Outcome>;

fn now() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

/// Whether the engine's state says this node serves other machines' boot
/// claims: any boothost record (`synonyms.json`). That is an appliance.
pub fn serves_boot_claims(synonyms_json: Option<&[u8]>) -> bool {
    let Some(b) = synonyms_json else { return false };
    serde_json::from_slice::<crate::volume::synonym::SynonymStore>(b).map(|s| !s.hosts().is_empty()).unwrap_or(false)
}

/// The word this boot carries, and where it was read: the staged
/// install-configs first, then the node's own in `stormcos-state`.
async fn find(m: &crate::volume::VolumeManager, staged: &[&str]) -> Option<(String, Result<Option<Word>, String>)> {
    for p in staged {
        if let Ok(doc) = std::fs::read_to_string(p) {
            let w = parse(&doc);
            if !matches!(w, Ok(None)) {
                return Some((p.to_string(), w));
            }
        }
    }
    let id = m.find_volume(NODE_STATE_VOLUME).await?;
    let dev = m.get_volume(&id)?;
    if !matches!(crate::fs::files::exists(&dev, NODE_CONFIG).await, Ok(true)) {
        return None;
    }
    let doc = String::from_utf8(crate::fs::files::read_file(&dev, NODE_CONFIG).await.ok()?).ok()?;
    let w = parse(&doc);
    (!matches!(w, Ok(None))).then(|| (format!("{NODE_STATE_VOLUME}:{NODE_CONFIG}"), w))
}

/// What a boot did with the word.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Ran {
    /// No word.
    None,
    /// Not run, and why (said; nothing erased).
    Refused(String),
    /// Run before, under this id.
    AlreadyDone,
    /// Laid again empty, or absent.
    Done(Outcome),
}

/// Run the word, if this boot carries one, on a manager nothing serves yet.
/// An error is a step that did not go as planned after the record said
/// `running`: the boot stops, and the next one finishes it.
pub async fn run(mgr: crate::volume::VolumeManager, staged: &[&str]) -> anyhow::Result<(crate::volume::VolumeManager, Ran)> {
    let Some((source, word)) = find(&mgr, staged).await else { return Ok((mgr, Ran::None)) };
    let refuse = |mgr, why: String| {
        println!("ERASE: the install-config's erase word ({source}) is not run: {why}; nothing erased (#788)");
        tracing::warn!("erase word ({source}) not run: {why} (#788)");
        Ok((mgr, Ran::Refused(why)))
    };
    let w = match word {
        Ok(Some(w)) => w,
        Ok(None) => return Ok((mgr, Ran::None)),
        Err(e) => return refuse(mgr, format!("it does not read: {e}")),
    };
    if w.volume != VOLUME {
        return refuse(mgr, format!("it names {}, and the word erases {VOLUME} alone", w.volume));
    }
    let Some(id) = w.id.clone() else {
        return refuse(mgr, "it has no id, so it could not be run only once".into());
    };
    let Some(store) = state_store(&mgr).await else {
        return refuse(mgr, "this node has no stormblock-state to record it in".into());
    };
    let mut record: Record =
        store.get(RECORD).await.and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default();
    let prior = record.get(&id).cloned();
    if let Some(o) = prior.as_ref().filter(|o| o.state != "running") {
        println!("ERASE: word {id} ({}) was run at {} ({}): not again (#788)", o.volume, o.at, o.state);
        return Ok((mgr, Ran::AlreadyDone));
    }
    if prior.is_none() {
        if serves_boot_claims(store.get("synonyms.json").await.as_deref())
            && w.appliance.as_deref() != Some(APPLIANCE_ALLOWED)
        {
            return refuse(
                mgr,
                format!(
                    "this node is an appliance (it serves other machines' boot claims) and the word has no \
                     'appliance: {APPLIANCE_ALLOWED}', the owner's word; erasing {VOLUME} here loses its CA"
                ),
            );
        }
    }

    let vm = Arc::new(crate::fs::template::VmLock::new(mgr));
    let ran = lay_again(&vm, &store, &mut record, &id, &source, prior).await;
    let mgr = Arc::try_unwrap(vm)
        .ok()
        .and_then(crate::lockwatch::TrackedMutex::into_inner)
        .ok_or_else(|| anyhow::anyhow!("erase word: the volume manager is still held"))?;
    Ok((mgr, ran?))
}

async fn state_store(m: &crate::volume::VolumeManager) -> Option<crate::state::StateStore> {
    let id = m.find_volume(crate::release_erase::STATE_VOLUME).await?;
    let dev = m.get_volume(&id)?;
    Some(crate::state::StateStore::open_volume(dev).await)
}

async fn save(store: &crate::state::StateStore, record: &Record) -> anyhow::Result<()> {
    store
        .put(RECORD, serde_json::to_vec_pretty(record)?)
        .await
        .map_err(|e| anyhow::anyhow!("{RECORD} not written: {e}"))
}

async fn lay_again(
    vm: &Arc<crate::fs::template::VmLock>,
    store: &crate::state::StateStore,
    record: &mut Record,
    id: &str,
    source: &str,
    prior: Option<Outcome>,
) -> anyhow::Result<Ran> {
    let (current, golden, origin) = {
        let m = vm.lock().await;
        let current = m.find_volume(VOLUME).await;
        let golden = current.and_then(|v| m.parent(&v)).filter(|p| m.get_volume_handle(p).is_some() && m.is_sealed(p));
        let origin = current.map(|v| m.origin(&v)).unwrap_or(crate::volume::metadata::Origin::Release);
        (current, golden, origin)
    };
    // The golden: this run's, or the one a cut run saved.
    let from = match (golden, prior.as_ref().and_then(|o| o.from.clone())) {
        (Some(g), _) => Some(g.0.to_string()),
        (None, saved) => saved,
    };
    let mut out = Outcome {
        volume: VOLUME.into(),
        state: "running".into(),
        source: source.into(),
        from: from.clone(),
        slots: prior.as_ref().map(|o| o.slots).unwrap_or(0),
        bytes: prior.as_ref().map(|o| o.bytes).unwrap_or(0),
        at: now(),
    };
    if current.is_none() && from.is_none() {
        out.state = "absent".into();
        record.insert(id.into(), out.clone());
        save(store, record).await?;
        println!("ERASE: word {id}: this node has no {VOLUME}; nothing to erase (#788)");
        return Ok(Ran::Done(out));
    }
    let Some(from) = from else {
        let why = format!("{VOLUME} was cloned from no sealed golden here, so it cannot be laid again empty");
        println!("ERASE: the install-config's erase word ({source}) is not run: {why}; nothing erased (#788)");
        return Ok(Ran::Refused(why));
    };
    println!("ERASE: word {id} ({source}): {VOLUME} is erased and laid again empty from its golden (#788)");
    // Before the delete: a cut from here on is finished by the next boot.
    record.insert(id.into(), out.clone());
    save(store, record).await?;
    if let Some(v) = current {
        let mut m = vm.lock().await;
        let s = m
            .delete_volume_erasing(v, Some(EraseLevel::Once))
            .await
            .map_err(|e| anyhow::anyhow!("{VOLUME}: not deleted: {e}; the next boot runs word {id} again"))?;
        out.slots += s.slots;
        out.bytes += s.bytes;
        m.persist_checked().await.map_err(|e| anyhow::anyhow!("{VOLUME}'s delete not recorded: {e}"))?;
    }
    let src = crate::volume::VolumeId(from.parse().map_err(|e| anyhow::anyhow!("the golden {from}: {e}"))?);
    let c = crate::fs::template::clone_volume(vm, src, &crate::fs::template::CloneSpec::new(VOLUME))
        .await
        .map_err(|e| anyhow::anyhow!("{VOLUME}: not laid again from {from}: {e}; the next boot runs word {id} again"))?;
    {
        let mut m = vm.lock().await;
        m.set_origin(c.volume_id, origin);
        m.persist_checked().await.map_err(|e| anyhow::anyhow!("{VOLUME} laid again, not recorded: {e}"))?;
    }
    out.state = "done".into();
    out.at = now();
    record.insert(id.into(), out.clone());
    save(store, record).await?;
    println!(
        "ERASE: done: {VOLUME} laid again empty from {from} (word {id}), {} slot(s) ({}) to overwrite (#788)",
        out.slots,
        crate::mgmt::config::human_size(out.bytes)
    );
    tracing::warn!("erase word {id}: {VOLUME} laid again empty, {} slot(s) to overwrite (#788)", out.slots);
    Ok(Ran::Done(out))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_word_reads() {
        assert_eq!(parse("apiToken: x\n").unwrap(), None);
        let w = parse("erase:\n  volume: stormcert-data\n  id: c2-1711\n").unwrap().unwrap();
        assert_eq!(w, Word { volume: VOLUME.into(), id: Some("c2-1711".into()), appliance: None });
        let w = parse("erase: {volume: stormcert-data, id: a, appliance: allowed}\n").unwrap().unwrap();
        assert_eq!(w.appliance.as_deref(), Some("allowed"));
        assert!(parse("erase:\n  id: a\n").unwrap_err().contains("no volume"));
        assert!(parse("erase:\n  volume: x\n  force: yes\n").unwrap_err().contains("force"));
        assert!(parse("erase: [stormcert-data]\n").is_err());
    }

    #[test]
    fn an_appliance_is_a_node_with_boot_hosts() {
        assert!(!serves_boot_claims(None));
        assert!(!serves_boot_claims(Some(b"not json")));
        let mut s = crate::volume::synonym::SynonymStore::in_memory();
        let none = serde_json::to_vec(&s).unwrap();
        assert!(!serves_boot_claims(Some(&none)), "no host: a node");
        s.set_aliases("server7", &[]).unwrap();
        let one = serde_json::to_vec(&s).unwrap();
        assert!(serves_boot_claims(Some(&one)), "a host it boots: an appliance");
    }
}
