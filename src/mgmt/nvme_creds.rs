//! What each host proves itself with over NVMe/TCP, kept (#822).
//!
//! A host gets its keys in one of two ways:
//!
//! - **Enrolled**: `POST /api/v1/nvme-hosts {host_nqn}` (the admin's) makes a
//!   DH-HMAC-CHAP secret and a TLS PSK, answers them once, and keeps them
//!   until they are made again or `DELETE`d. An attach never repeats them.
//! - **With an attach**: `dhchap` / `tls` on any door that serves a volume to
//!   a named host. The reply carries the keys, as every later attach's does,
//!   and they go with the host's last volume.
//!
//! Either way a key held is a key asked for, on every subsystem this node
//! serves but firmware's, and on discovery ([`Credentials`] is what the
//! targets read). Losing the record would open those doors, so it is written
//! before a key is handed out, and a record that does not parse closes every
//! door but firmware's.
//!
//! `<data_dir>/nvme_credentials.json`, 0600. It also holds the keys other
//! engines gave this one (`targets`), so a copy that resumes after a restart
//! can still answer for itself.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use axum::extract::{Path as UrlPath, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get};
use axum::{Json, Router};
use serde::{Deserialize, Serialize};
use serde_json::json;
use uuid::Uuid;

use super::api::ApiError;
use super::AppState;
use crate::drive::nvmeof_dev::{NvmeTcpSpec, NvmeofDevice};
use crate::drive::DriveResult;
use crate::target::nvmeof::access::{Credential, Credentials, CryptoProfile, Rules};
use crate::target::nvmeof::auth::DhchapKey;
use crate::target::nvmeof::psk::TlsKey;

const FILE: &str = "nvme_credentials.json";

/// The keys an attach asks for.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Want {
    pub dhchap: bool,
    pub tls: bool,
}

/// The keys an attach's reply carries: none for an enrolled host, which was
/// given its own.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Keys {
    pub dhchap_secret: Option<String>,
    pub tls_psk: Option<String>,
}

/// One host's record.
#[derive(Clone, Default, Serialize, Deserialize)]
struct Record {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    dhchap_secret: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    tls_psk: Option<String>,
    #[serde(default)]
    enrolled: bool,
    /// The `/serve/v1` exports and claims the keys are for, beside what
    /// `nvme_hosts.json` serves the host.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    exports: BTreeSet<Uuid>,
    #[serde(default)]
    created_at: u64,
}

impl Record {
    /// As the targets read it. A stored key that does not parse is replaced
    /// by one nobody knows: the door stays shut, and says so.
    fn credential(&self, host: &str) -> Credential {
        fn key<T>(host: &str, what: &str, s: &Option<String>, parse: impl Fn(&str) -> Result<T, String>, other: fn() -> T) -> Option<T> {
            s.as_deref().map(|s| {
                parse(s).unwrap_or_else(|e| {
                    tracing::error!("nvme host {host}: its stored {what} is unusable ({e}); enrol it again");
                    other()
                })
            })
        }
        Credential {
            dhchap: key(host, "DH-HMAC-CHAP secret", &self.dhchap_secret, DhchapKey::parse, DhchapKey::generate),
            tls: key(host, "TLS key", &self.tls_psk, TlsKey::parse, TlsKey::generate),
        }
    }
}

#[derive(Clone, Default, Serialize, Deserialize)]
struct Store {
    #[serde(default)]
    hosts: BTreeMap<String, Record>,
    /// Keys other engines gave this one, by their subsystem's NQN.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    targets: BTreeMap<String, Record>,
}

/// This node's record, and the table its targets read.
pub struct NvmeCreds {
    store: Mutex<Store>,
    live: Arc<Credentials>,
    path: Option<PathBuf>,
    /// The record is there and does not parse.
    broken: Option<String>,
}

fn now() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

/// Write `body` to `path`, readable by this process's user alone.
pub(crate) fn write_private(path: &Path, body: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let tmp = path.with_extension("json.tmp");
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut f = opts.open(&tmp)?;
    f.write_all(body)?;
    f.sync_all()?;
    std::fs::rename(&tmp, path)
}

impl NvmeCreds {
    pub fn load(data_dir: Option<&Path>) -> Self {
        let path = data_dir.map(|d| d.join(FILE));
        let mut broken = None;
        let mut store = Store::default();
        if let Some(raw) = path.as_deref().and_then(|p| std::fs::read(p).ok()) {
            match serde_json::from_slice(&raw) {
                Ok(s) => store = s,
                Err(e) => {
                    let why = format!("{FILE} does not parse ({e}): no host but firmware is admitted until it does");
                    tracing::error!("nvme hosts: {why}");
                    broken = Some(why);
                }
            }
        }
        // Secrets from before this record (#210) are in the host table.
        if let Some(old) = data_dir
            .and_then(|d| std::fs::read(d.join("nvme_hosts.json")).ok())
            .and_then(|b| serde_json::from_slice::<super::nvme_hosts::NvmeHosts>(&b).ok())
        {
            for h in old.subsystems.into_values().flat_map(|s| s.hosts) {
                if h.dhchap_secret.is_some() {
                    let r = store.hosts.entry(h.nqn).or_default();
                    if r.dhchap_secret.is_none() {
                        r.dhchap_secret = h.dhchap_secret;
                    }
                }
            }
        }
        let live = Arc::new(Credentials::default());
        for (h, r) in &store.hosts {
            live.set(h, r.credential(h));
        }
        NvmeCreds { store: Mutex::new(store), live, path, broken }
    }

    /// What this node's targets read.
    pub fn live(&self) -> &Arc<Credentials> {
        &self.live
    }

    pub fn set_rules(&self, mut rules: Rules) {
        if self.broken.is_some() {
            (rules.require_dhchap, rules.require_tls) = (true, true);
        }
        self.live.set_rules(rules);
    }

    /// Change the record: written down, then in force. Nothing changes when
    /// it cannot be written.
    fn change<T>(&self, f: impl FnOnce(&mut Store) -> Result<T, String>) -> Result<T, String> {
        if let Some(why) = &self.broken {
            return Err(why.clone());
        }
        let mut store = self.store.lock().unwrap_or_else(|e| e.into_inner());
        let mut next = store.clone();
        let out = f(&mut next)?;
        if let Some(p) = &self.path {
            serde_json::to_vec_pretty(&next)
                .map_err(std::io::Error::other)
                .and_then(|b| write_private(p, &b))
                .map_err(|e| format!("keeping the NVMe host keys in {}: {e}", p.display()))?;
        }
        *store = next;
        Ok(out)
    }

    /// The host's keys for an attach, made where it asked for one it does
    /// not have. A key it has stays: leaving `dhchap` or `tls` out would
    /// otherwise be a downgrade any caller could ask for. `export`: what
    /// holds them beside the host table.
    pub fn issue(&self, host: &str, want: Want, export: Option<Uuid>) -> Result<Keys, String> {
        let have = {
            let s = self.store.lock().unwrap_or_else(|e| e.into_inner());
            s.hosts.get(host).cloned()
        };
        let profile = self.live.rules().profile;
        // A key of a kind the profile does not use is no key: a host from
        // before the profile changed is given another.
        let usable = |r: &Record| {
            r.tls_psk.as_deref().is_some_and(|s| TlsKey::parse(s).is_ok_and(|k| profile.takes(&k)))
        };
        let missing = |r: &Record| (want.dhchap && r.dhchap_secret.is_none()) || (want.tls && !usable(r));
        let settled = match &have {
            None => want == Want::default(),
            Some(r) if r.enrolled => {
                if missing(r) {
                    return Err(format!(
                        "{host} is enrolled without the key this attach asks for: enrol it again \
                         (POST /api/v1/nvme-hosts)"
                    ));
                }
                true
            }
            Some(r) => !missing(r) && export.is_none_or(|e| r.exports.contains(&e)),
        };
        let rec = if settled {
            have.unwrap_or_default()
        } else {
            self.change(|s| {
                let r = s.hosts.entry(host.to_string()).or_insert_with(|| Record { created_at: now(), ..Default::default() });
                if want.dhchap && r.dhchap_secret.is_none() {
                    r.dhchap_secret = Some(DhchapKey::generate().to_secret());
                }
                if want.tls && !usable(r) {
                    r.tls_psk = Some(profile.new_tls_key().to_secret());
                }
                r.exports.extend(export);
                self.live.set(host, r.credential(host));
                Ok(r.clone())
            })?
        };
        if rec.enrolled {
            return Ok(Keys::default());
        }
        // Nor is a secret the profile has no use for handed out.
        let dhchap_secret = rec.dhchap_secret.filter(|_| profile.refuses_dhchap().is_none());
        Ok(Keys { dhchap_secret, tls_psk: rec.tls_psk })
    }

    /// An export or a claim is gone, or (`None`) the host table serves this
    /// host nothing any more: its keys go when nothing holds them. An
    /// enrolled host's stay.
    pub fn release(&self, host: &str, export: Option<Uuid>, served: bool) {
        let held = |r: &Record| export.is_some_and(|e| r.exports.contains(&e)) || (export.is_none() && !r.enrolled);
        if !self.store.lock().unwrap_or_else(|e| e.into_inner()).hosts.get(host).is_some_and(held) {
            return;
        }
        let done = self.change(|s| {
            let Some(r) = s.hosts.get_mut(host) else { return Ok(false) };
            if let Some(e) = export {
                r.exports.remove(&e);
            }
            let gone = !r.enrolled && !served && r.exports.is_empty();
            if gone {
                s.hosts.remove(host);
                self.live.remove(host);
            }
            Ok(gone)
        });
        match done {
            Ok(true) => tracing::info!("nvme host {host}: nothing is served to it any more; its keys are gone"),
            Ok(false) => {}
            Err(e) => tracing::warn!("nvme host {host}: its keys are kept: {e}"),
        }
    }

    /// New keys for a host, whatever it had.
    fn enrol(&self, host: &str, want: Want) -> Result<Keys, String> {
        self.change(|s| {
            let r = s.hosts.entry(host.to_string()).or_default();
            r.dhchap_secret = want.dhchap.then(|| DhchapKey::generate().to_secret());
            r.tls_psk = want.tls.then(|| self.live.rules().profile.new_tls_key().to_secret());
            (r.enrolled, r.created_at) = (true, now());
            self.live.set(host, r.credential(host));
            Ok(Keys { dhchap_secret: r.dhchap_secret.clone(), tls_psk: r.tls_psk.clone() })
        })
    }

    fn forget(&self, host: &str) -> Result<bool, String> {
        self.change(|s| {
            self.live.remove(host);
            Ok(s.hosts.remove(host).is_some())
        })
    }

    /// Keep the keys another engine gave this one for its subsystem `nqn`.
    pub fn remember_target(&self, nqn: &str, keys: &Keys) {
        if *keys == Keys::default() {
            return;
        }
        let kept = self.change(|s| {
            s.targets.insert(
                nqn.to_string(),
                Record {
                    dhchap_secret: keys.dhchap_secret.clone(),
                    tls_psk: keys.tls_psk.clone(),
                    created_at: now(),
                    ..Default::default()
                },
            );
            Ok(())
        });
        if let Err(e) = kept {
            tracing::warn!("nvme target {nqn}: {e}");
        }
    }

    fn target_keys(&self, nqn: &str) -> Option<Keys> {
        let s = self.store.lock().unwrap_or_else(|e| e.into_inner());
        s.targets.get(nqn).map(|r| Keys { dhchap_secret: r.dhchap_secret.clone(), tls_psk: r.tls_psk.clone() })
    }
}

impl Keys {
    /// As a request gave them.
    pub fn given(dhchap: Option<super::config::Secret>, tls: Option<super::config::Secret>) -> Self {
        Keys { dhchap_secret: dhchap.map(|s| s.0), tls_psk: tls.map(|s| s.0) }
    }

    /// Put these in `spec`. An error never carries a key.
    pub fn apply(&self, spec: &mut NvmeTcpSpec) -> Result<(), String> {
        if let Some(s) = &self.dhchap_secret {
            spec.dhchap = Some(DhchapKey::parse(s).map_err(|e| format!("dhchap_secret: {e}"))?);
        }
        if let Some(s) = &self.tls_psk {
            spec.tls = Some(TlsKey::parse(s).map_err(|e| format!("tls_psk: {e}"))?);
        }
        Ok(())
    }
}

/// Connect to a target a caller named. With keys given, by those alone.
/// Without, as asked; and where the target wants a proof this engine was
/// given earlier (an attach through [`super::peers`]), with that one.
pub async fn connect(state: &AppState, spec: &NvmeTcpSpec) -> DriveResult<NvmeofDevice> {
    let first = NvmeofDevice::connect(spec).await;
    if first.is_ok() || spec.dhchap.is_some() || spec.tls.is_some() {
        return first;
    }
    let mut again = spec.clone();
    match state.nvme_creds.target_keys(&spec.nqn).map(|k| k.apply(&mut again)) {
        Some(Ok(())) => NvmeofDevice::connect(&again).await,
        _ => first,
    }
}

/// The rules the node's settings make, put in force on every listener.
pub fn apply_rules(state: &AppState) {
    let n = state.nvmeof_settings();
    state.nvme_creds.set_rules(Rules {
        require_dhchap: n.as_ref().is_some_and(|n| n.require_dhchap),
        require_tls: n.as_ref().is_some_and(|n| n.require_tls),
        profile: state.config.management.crypto_profile,
    });
}

/// What an attach asks for, with what the node requires of every host.
/// Refused where the crypto profile has no conforming transport.
pub fn wanted(state: &AppState, want: Want) -> Result<Want, String> {
    let r = state.nvme_creds.live().rules();
    if let Some(why) = r.profile.refuses_nvme() {
        return Err(why.to_string());
    }
    let dhchap = want.dhchap || r.require_dhchap;
    if let Some(why) = r.profile.refuses_dhchap().filter(|_| dhchap) {
        return Err(why.to_string());
    }
    Ok(Want { dhchap, tls: want.tls || r.require_tls || r.profile.tls_only() })
}

/// Whether a volume may be served to a machine's firmware, which has no key.
pub fn firmware(state: &AppState) -> Result<(), String> {
    match state.nvme_creds.live().rules().profile.refuses_firmware() {
        Some(why) => Err(why.to_string()),
        None => Ok(()),
    }
}

/// Whether `s` is an NQN a host may present.
pub fn check_host_nqn(s: &str) -> Result<(), String> {
    let printable = s.bytes().all(|b| b.is_ascii_graphic());
    if s.len() > 223 || !s.starts_with("nqn.") || !printable {
        return Err(format!("{s:?} is not a host NQN (nqn.…, at most 223 bytes, no spaces)"));
    }
    Ok(())
}

// ---------------------------------------------------------------- the API

pub fn router(state: Arc<AppState>) -> Router {
    Router::new().route("/", get(list).post(enrol)).route("/{host_nqn}", delete(remove)).with_state(state)
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct EnrolRequest {
    host_nqn: String,
    /// Unset: yes, where the crypto profile has it.
    dhchap: Option<bool>,
    #[serde(default = "yes")]
    tls: bool,
}

fn yes() -> bool {
    true
}

/// What the node asks of hosts, who holds which key (never the key), and
/// who connected without.
pub fn summary(state: &AppState) -> serde_json::Value {
    let c = &state.nvme_creds;
    let rules = c.live().rules();
    let hosts: Vec<_> = {
        let s = c.store.lock().unwrap_or_else(|e| e.into_inner());
        s.hosts
            .iter()
            .map(|(h, r)| {
                json!({
                    "host_nqn": h,
                    "dhchap": r.dhchap_secret.is_some(),
                    "tls": r.tls_psk.is_some(),
                    "enrolled": r.enrolled,
                    "created_at": r.created_at,
                })
            })
            .collect()
    };
    json!({
        "require_dhchap": rules.require_dhchap,
        "require_tls": rules.require_tls,
        "crypto_profile": rules.profile.as_str(),
        "refused": rules.profile.refuses_nvme().map(str::to_string).or_else(|| c.broken.clone()),
        "hosts": hosts,
        "unprotected": c.live().bare(),
    })
}

async fn list(State(state): State<Arc<AppState>>) -> Response {
    Json(summary(&state)).into_response()
}

async fn enrol(State(state): State<Arc<AppState>>, Json(req): Json<EnrolRequest>) -> Response {
    let host = req.host_nqn.trim();
    if let Err(e) = check_host_nqn(host) {
        return ApiError::bad_request(e);
    }
    let no_dhchap = state.nvme_creds.live().rules().profile.refuses_dhchap();
    if let (Some(true), Some(why)) = (req.dhchap, no_dhchap) {
        return ApiError::bad_request(why.to_string());
    }
    let dhchap = req.dhchap.unwrap_or(no_dhchap.is_none());
    if !dhchap && !req.tls {
        return ApiError::bad_request("an enrolment makes a dhchap secret, a tls key, or both".to_string());
    }
    match state.nvme_creds.enrol(host, Want { dhchap, tls: req.tls }) {
        Ok(k) => {
            super::nvme_hosts::rekey(&state, host, k.dhchap_secret.as_deref()).await;
            tracing::info!("nvme host {host} enrolled (dhchap {dhchap}, tls {})", req.tls);
            (
                StatusCode::CREATED,
                Json(json!({ "host_nqn": host, "dhchap_secret": k.dhchap_secret, "tls_psk": k.tls_psk })),
            )
                .into_response()
        }
        Err(e) => ApiError::internal(e),
    }
}

async fn remove(State(state): State<Arc<AppState>>, UrlPath(host): UrlPath<String>) -> Response {
    match state.nvme_creds.forget(&host) {
        Ok(true) => {
            super::nvme_hosts::rekey(&state, &host, None).await;
            tracing::info!("nvme host {host}: its keys were removed");
            StatusCode::NO_CONTENT.into_response()
        }
        Ok(false) => ApiError::not_found(format!("no NVMe host {host} holds a key here")),
        Err(e) => ApiError::internal(e),
    }
}

/// The profile named in the configuration, for this process's initiators.
pub fn set_profile(p: CryptoProfile) {
    crate::target::nvmeof::access::set_initiator_profile(p);
}

#[cfg(test)]
mod tests {
    use super::*;

    const H: &str = "nqn.2026-12.lo.storm:host-a";
    const BOTH: Want = Want { dhchap: true, tls: true };

    #[test]
    fn a_key_goes_with_the_last_thing_served_and_an_enrolled_one_stays() {
        let c = NvmeCreds::load(None);
        assert_eq!(c.issue(H, Want::default(), None).unwrap(), Keys::default());
        assert!(c.live().get(H).is_none(), "nothing asked for, nothing kept");

        let k = c.issue(H, BOTH, None).unwrap();
        assert!(k.dhchap_secret.is_some() && k.tls_psk.is_some());
        let export = Uuid::new_v4();
        // A later attach that asks for less gets, and needs, the same.
        assert_eq!(c.issue(H, Want::default(), Some(export)).unwrap(), k);
        c.release(H, None, false);
        assert!(c.live().get(H).is_some(), "the export holds it");
        c.release(H, Some(export), false);
        assert!(c.live().get(H).is_none());

        let first = c.enrol(H, BOTH).unwrap();
        assert_eq!(c.issue(H, BOTH, None).unwrap(), Keys::default(), "an attach does not repeat them");
        assert_ne!(c.enrol(H, BOTH).unwrap(), first, "enrolling again makes new ones");
        c.release(H, None, false);
        assert!(c.live().get(H).is_some());
        c.enrol(H, Want { dhchap: true, tls: false }).unwrap();
        assert!(c.issue(H, BOTH, None).is_err(), "a key it was never given is not made behind its back");
        assert!(c.forget(H).unwrap() && c.live().get(H).is_none());
    }

    #[test]
    fn a_host_from_before_china_sm_is_given_a_key_of_its_kind() {
        let c = NvmeCreds::load(None);
        let old = c.issue(H, BOTH, None).unwrap();
        c.set_rules(Rules { profile: CryptoProfile::ChinaSm, ..Default::default() });
        let tls = Want { dhchap: false, tls: true };
        let new = c.issue(H, tls, None).unwrap();
        assert!(TlsKey::parse(new.tls_psk.as_deref().unwrap()).unwrap().is_sm());
        assert!(new.tls_psk != old.tls_psk && new.dhchap_secret.is_none());
        assert_eq!(c.issue(H, tls, None).unwrap(), new, "and keeps it");
        let e = c.enrol(H, tls).unwrap();
        assert!(e.tls_psk.unwrap().starts_with("StormSM3TLSkey-1:"));
        // Back under the default, an enrolled host's is not made behind its back.
        c.set_rules(Rules::default());
        assert!(c.issue(H, tls, None).is_err());
    }

    #[test]
    fn the_record_is_private_and_comes_back() {
        let dir = tempfile::TempDir::new().unwrap();
        let k = NvmeCreds::load(Some(dir.path())).issue(H, BOTH, None).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(dir.path().join(FILE)).unwrap().permissions().mode();
            assert_eq!(mode & 0o077, 0, "{mode:o}");
        }
        let c = NvmeCreds::load(Some(dir.path()));
        assert_eq!(c.issue(H, Want::default(), None).unwrap(), k);
        c.remember_target("nqn.t", &k);
        assert_eq!(NvmeCreds::load(Some(dir.path())).target_keys("nqn.t"), Some(k));
    }

    #[test]
    fn a_record_that_does_not_parse_closes_the_doors() {
        let dir = tempfile::TempDir::new().unwrap();
        std::fs::write(dir.path().join(FILE), b"{half").unwrap();
        let c = NvmeCreds::load(Some(dir.path()));
        c.set_rules(Rules::default());
        assert!(c.live().rules().require_dhchap && c.live().rules().require_tls);
        assert!(c.issue(H, BOTH, None).is_err());
        assert_eq!(std::fs::read(dir.path().join(FILE)).unwrap(), b"{half", "kept for whoever repairs it");
    }

    #[test]
    fn a_secret_from_before_this_record_is_taken_up() {
        let dir = tempfile::TempDir::new().unwrap();
        let secret = DhchapKey::generate().to_secret();
        let old = json!({"subsystems": {"nqn.s": {"nqn": "nqn.s", "hosts": [{"nqn": H, "dhchap_secret": secret}]}}});
        std::fs::write(dir.path().join("nvme_hosts.json"), old.to_string()).unwrap();
        let c = NvmeCreds::load(Some(dir.path()));
        assert_eq!(c.live().get(H).unwrap().dhchap, Some(DhchapKey::parse(&secret).unwrap()));
    }

    #[test]
    fn a_host_nqn_is_one_word() {
        assert!(check_host_nqn(H).is_ok());
        for bad in ["", "pve", "nqn.a b", "nqn.a\n"] {
            assert!(check_host_nqn(bad).is_err(), "{bad:?}");
        }
        assert!(check_host_nqn(&format!("nqn.{}", "x".repeat(230))).is_err());
    }
}
