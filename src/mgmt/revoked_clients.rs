//! Node-CA client certificates revoked by a live list (#773,
//! stormcentral#1996).
//!
//! stormcentral issues a tool a credential through the apiserver's CSR API:
//! `CN=sc-cred-<name>`, `O=stormcentral:credential`, signed by the node CA.
//! It is a named client (#772), but the apiserver's signer issued it, not
//! stormcert, so stormcert's CRL (`tls_client_crl`) never lists it, and a
//! Kubernetes client certificate cannot be revoked at the apiserver. On
//! `forge credential revoke` stormcentral writes the certificate's SHA-256
//! (of its DER) into a ConfigMap instead:
//!
//! ```yaml
//! apiVersion: v1
//! kind: ConfigMap
//! metadata: {name: stormblock-revoked-clients, namespace: storm-block}
//! data:
//!   3f2a…c901: "drive-tool, revoked by gwest 2026-12-03T22:10Z"
//! ```
//!
//! Keys are the lowercase hex digest (any case is taken), values free text.
//! It is `storm-block/stormblock-revoked-clients` unless `[management.kubernetes]
//! revoked_clients = "<namespace>/<name>"` says otherwise. The engine reads it
//! through `[management.kubernetes]` every 30 s, so a
//! revocation takes effect within a minute. A node-CA certificate it lists is
//! no credential: dropped before any tier is decided, so a request with
//! nothing else answers 401.
//!
//! When the list cannot be read (no apiserver configured, the apiserver not
//! answering, no good read for [`KNOWN_FOR`]):
//! - a **credential** certificate (`O=stormcentral:credential` or a CN
//!   `sc-cred-…`) or a named forge client (#772) fails closed: no credential,
//!   since whether it was revoked cannot be told;
//! - any other node-CA certificate (the node's own stormcert pairs, the
//!   kubelet's) is checked against the last list read and otherwise taken:
//!   on a stormcos node the apiserver runs on volumes this engine serves, and
//!   refusing them would keep it from coming up. A missing ConfigMap (404) is
//!   a good read of an empty list.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use super::AppState;

/// Where the list is, unless `[management.kubernetes] revoked_clients` says:
/// stormblock's own namespace on stormcos (stormcos#1240).
pub const DEFAULT_PLACE: &str = "storm-block/stormblock-revoked-clients";
/// How often the list is read again.
pub const REFRESH: Duration = Duration::from_secs(30);
/// How long a good read is trusted while the next ones fail: past it a
/// credential certificate fails closed.
pub const KNOWN_FOR: Duration = Duration::from_secs(90);
/// The O a stormcentral credential carries (stormcentral#1996).
pub const CREDENTIAL_GROUP: &str = "stormcentral:credential";
/// Most entries taken from one read: a list past it is said and cut.
const MOST: usize = 100_000;

/// The list as last read.
#[derive(Default)]
pub struct RevokedClients {
    inner: Mutex<Inner>,
}

/// `(namespace, name)` of a `<namespace>/<name>`; `None` when it is not one.
pub fn parse_place(s: &str) -> Option<(String, String)> {
    let (ns, name) = s.trim().split_once('/')?;
    let ok = |p: &str| !p.is_empty() && p.len() <= 253 && p.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'.');
    (ok(ns) && ok(name)).then(|| (ns.to_string(), name.to_string()))
}

/// Where this node's list is.
pub fn place_of(cfg: Option<&super::config::KubeAuthConfig>) -> String {
    cfg.and_then(|k| k.revoked_clients.clone()).unwrap_or_else(|| DEFAULT_PLACE.to_string())
}

#[derive(Default)]
struct Inner {
    /// Digest (lowercase hex) → the list's note on it.
    listed: BTreeMap<String, String>,
    /// The last good read.
    read_at: Option<Instant>,
    /// The last failure, said once until a read succeeds again.
    error: Option<String>,
}

/// What the list says of one certificate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    /// Not listed (or, for a certificate that need not be told, the list
    /// unknown).
    Clear,
    /// Listed: the list's note on it.
    Revoked(String),
    /// A certificate that fails closed, and the list cannot be read.
    Unknown(String),
}

impl RevokedClients {
    /// Take a read's answer: `Ok(data)` (a 404 is `Ok` of nothing), or why
    /// it failed.
    pub fn take(&self, read: Result<BTreeMap<String, String>, String>, now: Instant) {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        match read {
            Ok(data) => {
                if g.error.take().is_some() {
                    tracing::info!("revoked clients: the list read again ({} listed) (#773)", data.len());
                }
                let mut listed: BTreeMap<String, String> = data
                    .into_iter()
                    .map(|(k, v)| (k.trim().trim_start_matches("sha256:").to_ascii_lowercase(), v))
                    .filter(|(k, _)| k.len() == 64 && k.bytes().all(|b| b.is_ascii_hexdigit()))
                    .collect();
                if listed.len() > MOST {
                    tracing::warn!("revoked clients: {} listed, only the first {MOST} kept (#773)", listed.len());
                    listed = listed.into_iter().take(MOST).collect();
                }
                let added = listed.keys().filter(|k| !g.listed.contains_key(*k)).count();
                if added > 0 {
                    tracing::info!("revoked clients: {added} certificate(s) newly listed, {} in all (#773)", listed.len());
                }
                g.listed = listed;
                g.read_at = Some(now);
            }
            Err(e) => {
                if g.error.as_deref() != Some(e.as_str()) {
                    tracing::warn!("revoked clients: the list not read: {e}; credential certificates refused until it is (#773)");
                }
                g.error = Some(e);
            }
        }
    }

    /// What the list says of the certificate whose DER digest is `sha256`;
    /// `strict`: one that fails closed when the list is unknown.
    pub fn verdict(&self, sha256: &str, strict: bool, now: Instant) -> Verdict {
        let g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(note) = g.listed.get(sha256) {
            return Verdict::Revoked(note.clone());
        }
        let known = g.read_at.is_some_and(|t| now.saturating_duration_since(t) <= KNOWN_FOR);
        if strict && !known {
            return Verdict::Unknown(
                g.error.clone().unwrap_or_else(|| "the list has not been read yet".to_string()),
            );
        }
        Verdict::Clear
    }

    /// Entries listed now, and whether the list is known: for health.
    pub fn status(&self, now: Instant) -> (usize, bool, Option<String>) {
        let g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let known = g.read_at.is_some_and(|t| now.saturating_duration_since(t) <= KNOWN_FOR);
        (g.listed.len(), known, g.error.clone())
    }
}

/// Whether a node-CA certificate fails closed: a stormcentral credential,
/// or a named forge client (#772).
pub fn strict(c: &super::tls::ClientCert) -> bool {
    c.named.is_some()
        || c.kube.as_ref().is_some_and(|k| {
            k.username.starts_with("sc-cred-") || k.groups.iter().any(|g| g == CREDENTIAL_GROUP)
        })
}

/// The ConfigMap's `data` from the apiserver's answer: a 404 is an empty
/// list, anything else not a 200 an error.
pub fn data_of(status: u16, body: &serde_json::Value) -> Result<BTreeMap<String, String>, String> {
    match status {
        200 => Ok(body
            .get("data")
            .and_then(|d| d.as_object())
            .map(|m| m.iter().map(|(k, v)| (k.clone(), v.as_str().unwrap_or_default().to_string())).collect())
            .unwrap_or_default()),
        404 => Ok(BTreeMap::new()),
        s => Err(format!(
            "HTTP {s}: {}",
            body.get("message").and_then(|m| m.as_str()).unwrap_or("no message")
        )),
    }
}

/// Read the list once, through the node's apiserver, and take it.
pub async fn refresh_once(state: &AppState) {
    let read = match state.kube_auth.clone() {
        None => Err("no apiserver configured ([management.kubernetes])".to_string()),
        Some(k) => {
            let place = place_of(state.config.management.kubernetes.as_ref());
            match parse_place(&place) {
                None => Err(format!("revoked_clients = {place:?} is no <namespace>/<name>")),
                Some((ns, name)) => {
                    let path = format!("/api/v1/namespaces/{ns}/configmaps/{name}");
                    match tokio::time::timeout(Duration::from_secs(10), k.call("GET", &path, None)).await {
                        Err(_) => Err(format!("{place}: no answer in 10s")),
                        Ok(Err(e)) => Err(format!("{place}: {e}")),
                        Ok(Ok((status, body))) => data_of(status, &body).map_err(|e| format!("{place}: {e}")),
                    }
                }
            }
        }
    };
    state.revoked_clients.take(read, Instant::now());
}

/// Read the list every [`REFRESH`], for the life of the process.
pub fn start(state: &Arc<AppState>) {
    let state = state.clone();
    tokio::spawn(async move {
        loop {
            refresh_once(&state).await;
            tokio::time::sleep(REFRESH).await;
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    const A: &str = "3f2a000000000000000000000000000000000000000000000000000000c901aa";

    fn map(kv: &[(&str, &str)]) -> BTreeMap<String, String> {
        kv.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
    }

    #[test]
    fn a_listed_certificate_is_revoked_and_unlisted_again_is_clear() {
        let r = RevokedClients::default();
        let t = Instant::now();
        r.take(Ok(map(&[(&A.to_ascii_uppercase(), "drive-tool, revoked")])), t);
        assert_eq!(r.verdict(A, false, t), Verdict::Revoked("drive-tool, revoked".into()), "any case of the key");
        assert_eq!(r.verdict(A, true, t), Verdict::Revoked("drive-tool, revoked".into()));
        r.take(Ok(map(&[])), t);
        assert_eq!(r.verdict(A, true, t), Verdict::Clear, "taken off the list, taken again");
    }

    #[test]
    fn an_unknown_list_refuses_credentials_only() {
        let r = RevokedClients::default();
        let t = Instant::now();
        assert!(matches!(r.verdict(A, true, t), Verdict::Unknown(_)), "never read: a credential fails closed");
        assert_eq!(r.verdict(A, false, t), Verdict::Clear, "the node's own certificates are taken");
        r.take(Ok(map(&[])), t);
        assert_eq!(r.verdict(A, true, t), Verdict::Clear);
        r.take(Err("no answer in 10s".into()), t + Duration::from_secs(30));
        assert_eq!(r.verdict(A, true, t + Duration::from_secs(60)), Verdict::Clear, "a good read is trusted a while");
        assert!(matches!(r.verdict(A, true, t + KNOWN_FOR + Duration::from_secs(1)), Verdict::Unknown(e) if e.contains("10s")));
        // The last list still stands for the others.
        r.take(Ok(map(&[(A, "x")])), t);
        r.take(Err("down".into()), t + Duration::from_secs(200));
        assert_eq!(r.verdict(A, false, t + Duration::from_secs(300)), Verdict::Revoked("x".into()));
    }

    #[test]
    fn keys_that_are_no_digest_are_ignored() {
        let r = RevokedClients::default();
        let t = Instant::now();
        r.take(Ok(map(&[("not-a-digest", "x"), (&format!("sha256:{A}"), "prefixed")])), t);
        assert_eq!(r.status(t).0, 1);
        assert_eq!(r.verdict(A, false, t), Verdict::Revoked("prefixed".into()));
    }

    #[test]
    fn a_place_is_a_namespace_and_a_name() {
        assert_eq!(parse_place(DEFAULT_PLACE), Some(("storm-block".into(), "stormblock-revoked-clients".into())));
        assert_eq!(parse_place("ns/a.b-1"), Some(("ns".into(), "a.b-1".into())));
        for bad in ["", "/x", "x/", "x", "X/y", "a/b/c", "a/b c"] {
            assert_eq!(parse_place(bad), None, "{bad:?}");
        }
        assert_eq!(place_of(None), DEFAULT_PLACE);
    }

    #[test]
    fn the_configmap_answer_is_read() {
        let body = serde_json::json!({"data": {A: "drive-tool"}});
        assert_eq!(data_of(200, &body).unwrap().get(A).map(String::as_str), Some("drive-tool"));
        assert!(data_of(404, &serde_json::json!({})).unwrap().is_empty(), "no ConfigMap: nothing revoked");
        assert!(data_of(403, &serde_json::json!({"message": "forbidden"})).unwrap_err().contains("forbidden"));
        assert!(data_of(200, &serde_json::json!({"metadata": {}})).unwrap().is_empty(), "no data");
    }

    #[test]
    fn credentials_and_named_clients_are_strict() {
        let mut c = super::super::tls::ClientCert::from_der(b"x");
        c.node = true;
        assert!(!strict(&c));
        c.kube = Some(super::super::kubeauth::KubeUser { username: "sc-cred-drive-tool".into(), groups: vec![] });
        assert!(strict(&c));
        c.kube = Some(super::super::kubeauth::KubeUser { username: "x".into(), groups: vec![CREDENTIAL_GROUP.into()] });
        assert!(strict(&c));
        c.kube = Some(super::super::kubeauth::KubeUser { username: "system:node:n1".into(), groups: vec!["system:nodes".into()] });
        assert!(!strict(&c));
    }
}
