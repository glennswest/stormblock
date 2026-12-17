//! Provenance on a sealed volume (#816, stormcentral#2232; owner,
//! 2026-12-16: every image built on forge1 must prove its own origin
//! without stormcentral's database).
//!
//! A builder that seals through the volume path (create, write over
//! NVMe/TCP, `POST /api/v1/volumes/{id}/seal`) records where the bytes came
//! from on the engine itself: `{repo, commit, build_id, build_vm, template,
//! template_sha256, stormcentral_version, crates_csv_sha256}`, or whatever
//! string map it says. Two ways, the same record:
//! - `provenance` in the seal's body, recorded with the seal;
//! - `PUT /api/v1/volumes/{id}/provenance {provenance}` on a sealed volume,
//!   **once**, by the identity that sealed it (a named forge client by its
//!   name, so a renewed certificate is still it; a Kubernetes user; the
//!   admin token or an admin certificate). A volume sealed before the
//!   sealer was recorded takes it from an admin only. The same map again is
//!   200, a different one 409: a record that can be rewritten proves
//!   nothing.
//!
//! `GET /api/v1/volumes/{id}` and the listing carry it as `provenance`,
//! beside `seal` and `sealed_by`. Unsealing a volume forgets it (its bytes
//! may change), as does deleting it. Kept in `<data_dir>/provenance.json`,
//! with the engine's other records (the state volume on a stormcos node).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use uuid::Uuid;

pub const FILE: &str = "provenance.json";
/// At most this many keys, each 1–64 of `[A-Za-z0-9_.-]`, each value at
/// most [`MAX_VALUE`] bytes.
pub const MAX_KEYS: usize = 64;
pub const MAX_KEY: usize = 64;
pub const MAX_VALUE: usize = 4096;

fn now() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

/// What is kept of one sealed volume.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Record {
    /// Who sealed it, as [`identity`] names them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sealed_by: Option<String>,
    #[serde(default)]
    pub sealed_at: u64,
    /// The builder's map; empty until recorded.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub provenance: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recorded_by: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recorded_at: Option<u64>,
}

/// Why a record was refused: an HTTP status and a sentence.
#[derive(Debug, Clone, PartialEq)]
pub struct Refused(pub u16, pub String);

/// Every sealed volume's record, by id.
#[derive(Default)]
pub struct Store {
    path: Option<PathBuf>,
    map: BTreeMap<Uuid, Record>,
}

impl Store {
    pub fn load(data_dir: Option<&Path>) -> Self {
        let path = data_dir.map(|d| d.join(FILE));
        let map = path
            .as_ref()
            .and_then(|p| std::fs::read(p).ok())
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default();
        Store { path, map }
    }

    pub fn get(&self, id: &Uuid) -> Option<&Record> {
        self.map.get(id)
    }

    /// `id` was sealed now by `who`: a new record, with the seal's own
    /// provenance when it carried one.
    pub fn sealed(&mut self, id: Uuid, who: &str, provenance: BTreeMap<String, String>) -> Result<Record, String> {
        let t = now();
        let r = Record {
            sealed_by: Some(who.to_string()),
            sealed_at: t,
            recorded_by: (!provenance.is_empty()).then(|| who.to_string()),
            recorded_at: (!provenance.is_empty()).then_some(t),
            provenance,
        };
        self.map.insert(id, r.clone());
        self.save()?;
        Ok(r)
    }

    /// The builder's map on sealed volume `id`, from `who` (`admin`: an
    /// admin identity). Once: the same map again is no change.
    pub fn record(&mut self, id: Uuid, who: &str, admin: bool, provenance: BTreeMap<String, String>) -> Result<Record, Refused> {
        check(&provenance).map_err(|e| Refused(400, e))?;
        let r = self.map.get(&id).cloned().unwrap_or_default();
        if !r.provenance.is_empty() {
            if r.provenance == provenance {
                return Ok(r);
            }
            return Err(Refused(
                409,
                format!(
                    "volume {id} has its provenance already, recorded by {} at {}: it is set once",
                    r.recorded_by.as_deref().unwrap_or("?"),
                    r.recorded_at.unwrap_or(0)
                ),
            ));
        }
        match r.sealed_by.as_deref() {
            Some(s) if s == who => {}
            Some(s) => return Err(Refused(403, format!("volume {id} was sealed by {s}: only it records the provenance, not {who}"))),
            None if admin => {}
            None => {
                return Err(Refused(
                    403,
                    format!("volume {id} was sealed before its sealer was recorded (#816): only an admin records its provenance, not {who}"),
                ))
            }
        }
        let n = Record { provenance, recorded_by: Some(who.to_string()), recorded_at: Some(now()), ..r };
        self.map.insert(id, n.clone());
        self.save().map_err(|e| Refused(500, e))?;
        Ok(n)
    }

    /// `id` was unsealed or deleted: its record goes.
    pub fn forget(&mut self, id: &Uuid) {
        if self.map.remove(id).is_some() {
            if let Err(e) = self.save() {
                tracing::warn!("provenance record not written (#816): {e}");
            }
        }
    }

    fn save(&self) -> Result<(), String> {
        let Some(p) = &self.path else { return Ok(()) };
        let b = serde_json::to_vec_pretty(&self.map).map_err(|e| format!("{FILE}: {e}"))?;
        crate::serve::wiring::write_atomic(p, &b).map_err(|e| format!("{}: {e}", p.display()))
    }
}

/// A builder's map is a few short strings.
pub fn check(p: &BTreeMap<String, String>) -> Result<(), String> {
    if p.is_empty() {
        return Err("provenance is empty".into());
    }
    if p.len() > MAX_KEYS {
        return Err(format!("provenance has {} keys: at most {MAX_KEYS}", p.len()));
    }
    for (k, v) in p {
        if k.is_empty() || k.len() > MAX_KEY || !k.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-')) {
            return Err(format!("provenance key {k:?}: 1-{MAX_KEY} of A-Z a-z 0-9 _ . -"));
        }
        if v.len() > MAX_VALUE {
            return Err(format!("provenance {k}: {} bytes, at most {MAX_VALUE}", v.len()));
        }
    }
    Ok(())
}

/// Who is asking, as a record compares them: the middleware's caller
/// (`forge-client:<name>:sha256:<fp>` as `forge-client:<name>`, so a
/// renewed certificate is still the same sealer; `kubernetes:<user>`), or
/// the admin's or node's tier it noted ([`crate::mgmt::auth::Tier`]), or
/// `open` on an engine that checks no token.
pub fn identity(caller: Option<&str>, tier: Option<&str>) -> String {
    let raw = caller.or(tier).unwrap_or("open");
    match raw.find(":sha256:") {
        Some(i) => raw[..i].to_string(),
        None => raw.to_string(),
    }
}

/// An identity that is the admin's (or an engine that checks no token:
/// everyone is).
pub fn is_admin(who: &str) -> bool {
    who == "open" || who == "admin-token" || who.starts_with("client-cert-admin:")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn m(kv: &[(&str, &str)]) -> BTreeMap<String, String> {
        kv.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
    }

    /// #816: recorded once, by the sealer; the same map again is no change;
    /// another identity, another map, an unknown sealer without the admin:
    /// refused. Kept across a load; forgotten on unseal.
    #[test]
    fn provenance_is_recorded_once_by_its_sealer() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = Store::load(Some(dir.path()));
        let (a, b) = (Uuid::new_v4(), Uuid::new_v4());
        let p = m(&[("repo", "glennswest/stormos"), ("commit", "0123abc"), ("crates_csv_sha256", "ab")]);
        s.sealed(a, "forge-client:stormcentral", BTreeMap::new()).unwrap();
        assert_eq!(s.record(a, "kubernetes:x", false, p.clone()).unwrap_err().0, 403, "not its sealer");
        let r = s.record(a, "forge-client:stormcentral", false, p.clone()).unwrap();
        assert_eq!((r.provenance.clone(), r.recorded_by.as_deref()), (p.clone(), Some("forge-client:stormcentral")));
        assert!(s.record(a, "forge-client:stormcentral", false, p.clone()).is_ok(), "the same again");
        let e = s.record(a, "forge-client:stormcentral", false, m(&[("commit", "fff")])).unwrap_err();
        assert_eq!(e.0, 409, "{e:?}");
        assert_eq!(s.record(a, "admin-token", true, m(&[("commit", "fff")])).unwrap_err().0, 409, "once, even for the admin");
        // Sealed before sealers were recorded: the admin only.
        assert_eq!(s.record(b, "forge-client:stormcentral", false, p.clone()).unwrap_err().0, 403);
        assert!(s.record(b, "admin-token", true, p.clone()).is_ok());
        // Bad maps.
        assert_eq!(s.record(Uuid::new_v4(), "open", true, BTreeMap::new()).unwrap_err().0, 400);
        assert_eq!(s.record(Uuid::new_v4(), "open", true, m(&[("a b", "c")])).unwrap_err().0, 400);
        let again = Store::load(Some(dir.path()));
        assert_eq!(again.get(&a).unwrap().provenance, p);
        s.forget(&a);
        assert!(Store::load(Some(dir.path())).get(&a).is_none());
        // With the seal itself.
        let r = s.sealed(a, "admin-token", p.clone()).unwrap();
        assert_eq!((r.recorded_by.as_deref(), r.provenance), (Some("admin-token"), p));
    }

    #[test]
    fn an_identity_outlives_its_certificate() {
        assert_eq!(identity(Some("forge-client:stormcentral:sha256:0011223344556677"), None), "forge-client:stormcentral");
        assert_eq!(identity(None, Some("client-cert-admin:stormcentral:sha256:aa")), "client-cert-admin:stormcentral");
        assert_eq!(identity(Some("kubernetes:system:serviceaccount:a:b"), Some("admin-token")), "kubernetes:system:serviceaccount:a:b");
        assert_eq!(identity(None, None), "open");
        assert!(is_admin("admin-token") && is_admin("client-cert-admin:x") && is_admin("open"));
        assert!(!is_admin("node-token") && !is_admin("forge-client:x"));
    }
}
