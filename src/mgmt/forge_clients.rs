//! Named forge client certificates (#772, stormcentral#1996, stormcos#1709).
//!
//! stormcentral issues a tool (the owner's drive tool, ktest, later the
//! installer) a client certificate from the node's own CA:
//! `CN=forge-client:<name>`, one O per scope it was granted,
//! `stormcentral:forge-client:read`, `…:map`, `…:seal`. Its key stays with
//! the tool. On this engine such a certificate is **never** the node token's
//! tier (`tls::named_client`): every request it makes is put to the one scope
//! it needs ([`scope`]), and a SubjectAccessReview asks the node's apiserver
//! whether that user and those groups may `<scope>` the synthetic
//! `storage.storm.io` resource `forge-clients`. stormcos binds each O to just
//! its verb, so the review is what the certificate says, enforced by RBAC.
//!
//! | scope | what it reaches |
//! |---|---|
//! | `read` | `GET` `/api/v1/volumes`, `/api/v1/volumes/{id}`, its `health`, `lineage`, `legs`, `attach`, `digest` (#816); `/api/v1/exports`, `/api/v1/exports/{id}` |
//! | `map` | `POST /api/v1/volumes` (create), `POST …/{id}/clone`, `POST`/`DELETE …/{id}/attach`; `POST /api/v1/exports`, `DELETE /api/v1/exports/{id}` |
//! | `seal` | `POST /api/v1/volumes/{id}/seal`, `PUT /api/v1/volumes/{id}/provenance` (#816) |
//!
//! Anything else (any other route, any other surface) is in no scope: 403,
//! before any review. No apiserver named (`[management.kubernetes]`): 403.
//! `admin_gate = audit` loosens none of it.
//!
//! **Revoked.** The node CA's CRL (`tls_client_crl`, re-read when it changes)
//! is checked at the handshake (`tls::Classifier`); a certificate it lists,
//! or one it cannot say is not listed, is no credential: 401. With no CRL
//! configured, or configured and not there yet, no named client is a
//! credential. Expired: refused at the handshake, as any certificate is.
//!
//! **Last used.** Every request a named certificate makes is noted here by its
//! serial ([`ForgeClients`], `<data_dir>/forge-clients.json`, 0600): name,
//! scopes, fingerprint, expiry, first and last use, last allowed and
//! refused, what it last asked. No certificate material. `GET
//! /api/v1/forge-clients` lists them; `GET /api/v1/forge-clients/{name}` one
//! name's serials (a renewal is a new serial).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use axum::{
    extract::{Path as UrlPath, Request, State},
    http::{Method, StatusCode},
    middleware::Next,
    response::{IntoResponse, Response},
    routing::get,
    Json, Router,
};
use serde::{Deserialize, Serialize};
use serde_json::json;

use super::tls::NamedClient;
use super::AppState;

const FILE: &str = "forge-clients.json";
/// The synthetic `storage.storm.io` resource a scope is reviewed on
/// (stormcos#1709).
pub const RESOURCE: &str = "forge-clients";
/// How often a use alone is written to the record (kept in memory between).
const SAVE_USE_EVERY: u64 = 60;
/// Most records kept: the oldest last use goes first.
const KEEP: usize = 1024;

fn now() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

/// The scope a request needs, and the route as the record says it (method
/// and path, an id as `{id}`). `None`: in no scope.
pub fn scope(method: &Method, path: &str) -> Option<(&'static str, String)> {
    let p = path.trim_end_matches('/');
    let seg: Vec<&str> = p.split('/').collect();
    let read = *method == Method::GET || *method == Method::HEAD;
    let m = method.as_str();
    // Words under /api/v1/volumes that are not a volume.
    let not_a_volume = |s: &str| matches!(s, "import" | "pull" | "snapshots" | "compose" | "unowned");
    let found = match seg.as_slice() {
        ["", "api", "v1", "volumes"] if read => ("read", "/api/v1/volumes".to_string()),
        ["", "api", "v1", "volumes"] if *method == Method::POST => ("map", "/api/v1/volumes".to_string()),
        ["", "api", "v1", "volumes", id] if read && !id.is_empty() && !not_a_volume(id) => {
            ("read", "/api/v1/volumes/{id}".to_string())
        }
        ["", "api", "v1", "volumes", id, sub] if !id.is_empty() && !not_a_volume(id) => match (*sub, read) {
            ("health" | "lineage" | "legs" | "attach" | "digest", true) => ("read", format!("/api/v1/volumes/{{id}}/{sub}")),
            ("clone", false) if *method == Method::POST => ("map", "/api/v1/volumes/{id}/clone".to_string()),
            ("attach", false) if *method == Method::POST || *method == Method::DELETE => {
                ("map", "/api/v1/volumes/{id}/attach".to_string())
            }
            ("seal", false) if *method == Method::POST => ("seal", "/api/v1/volumes/{id}/seal".to_string()),
            // The sealer's record of where the bytes came from (#816).
            ("provenance", false) if *method == Method::PUT => ("seal", "/api/v1/volumes/{id}/provenance".to_string()),
            _ => return None,
        },
        ["", "api", "v1", "exports"] if read => ("read", "/api/v1/exports".to_string()),
        ["", "api", "v1", "exports"] if *method == Method::POST => ("map", "/api/v1/exports".to_string()),
        ["", "api", "v1", "exports", id] if read && !id.is_empty() => ("read", "/api/v1/exports/{id}".to_string()),
        ["", "api", "v1", "exports", id] if *method == Method::DELETE && !id.is_empty() => {
            ("map", "/api/v1/exports/{id}".to_string())
        }
        _ => return None,
    };
    Some((found.0, format!("{m} {}", found.1)))
}

/// One certificate, as kept: never the certificate.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Entry {
    /// The subject's CN (`forge-client:drive-tool`).
    pub name: String,
    /// Lowercase hex.
    pub serial: String,
    /// `sha256:<16 hex>`, as the audit log names it.
    pub fingerprint: String,
    /// The scopes its O values name.
    pub scopes: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub not_after: Option<u64>,
    pub first_seen_at: u64,
    /// The last request it made that reached the engine's check, allowed or
    /// not.
    pub last_used_at: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_allowed_at: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_refused_at: Option<u64>,
    /// What it last asked (`POST /api/v1/volumes/{id}/seal`).
    #[serde(default)]
    pub last_request: String,
    /// `allowed`, or why not (`revoked`, `no scope`, the review's reason).
    #[serde(default)]
    pub last_decision: String,
    #[serde(default)]
    pub uses: u64,
    #[serde(default)]
    pub refused: u64,
    /// When it was last presented revoked (the node CA's CRL lists it).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revoked_seen_at: Option<u64>,
}

/// The record, by serial.
#[derive(Default)]
pub struct ForgeClients {
    path: Option<PathBuf>,
    map: BTreeMap<String, Entry>,
    saved_at: u64,
}

impl ForgeClients {
    pub fn load(data_dir: Option<&Path>) -> Self {
        let path = data_dir.map(|d| d.join(FILE));
        let map = path
            .as_ref()
            .and_then(|p| std::fs::read(p).ok())
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default();
        ForgeClients { path, map, saved_at: 0 }
    }

    /// Note one request of `c`: `decision` is `allowed` or why not.
    pub fn note(&mut self, c: &NamedClient, fingerprint: &str, request: &str, decision: &str) {
        let t = now();
        let key = if c.serial.is_empty() { fingerprint.to_string() } else { c.serial.clone() };
        let new = !self.map.contains_key(&key);
        let e = self.map.entry(key).or_insert_with(|| Entry {
            name: c.name.clone(),
            serial: c.serial.clone(),
            fingerprint: fingerprint.to_string(),
            scopes: c.scopes.clone(),
            not_after: c.not_after,
            first_seen_at: t,
            last_used_at: t,
            last_allowed_at: None,
            last_refused_at: None,
            last_request: String::new(),
            last_decision: String::new(),
            uses: 0,
            refused: 0,
            revoked_seen_at: None,
        });
        e.last_used_at = t;
        e.uses += 1;
        e.last_request = request.to_string();
        e.last_decision = decision.to_string();
        if decision == "allowed" {
            e.last_allowed_at = Some(t);
        } else {
            e.last_refused_at = Some(t);
            e.refused += 1;
        }
        if matches!(c.refused, Some("revoked") | Some("revoked-list")) {
            e.revoked_seen_at = Some(t);
        }
        let changed_state = new || decision != "allowed";
        if self.map.len() > KEEP {
            if let Some(oldest) = self.map.iter().min_by_key(|(_, e)| e.last_used_at).map(|(k, _)| k.clone()) {
                self.map.remove(&oldest);
            }
        }
        if changed_state || t.saturating_sub(self.saved_at) >= SAVE_USE_EVERY {
            self.saved_at = t;
            if let Err(e) = self.save() {
                tracing::warn!("forge clients' record not written (#772): {e}");
            }
        }
    }

    pub fn entries(&self) -> impl Iterator<Item = &Entry> {
        self.map.values()
    }

    fn save(&self) -> Result<(), String> {
        let Some(p) = &self.path else { return Ok(()) };
        let b = serde_json::to_vec_pretty(&self.map).map_err(|e| format!("{FILE}: {e}"))?;
        crate::serve::wiring::write_atomic(p, &b).map_err(|e| format!("{}: {e}", p.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o600));
        }
        Ok(())
    }
}

fn answer(code: StatusCode, msg: &str) -> Response {
    (code, Json(json!({ "error": msg, "code": code.as_u16() }))).into_response()
}

/// A request made with a named client's certificate (`mgmt::auth`): refused
/// when revoked, out of every scope, or not allowed by the review; served
/// otherwise, as `forge-client:<name>`. Non-reads and refusals are in the
/// audit log.
pub async fn serve(state: &Arc<AppState>, c: NamedClient, fingerprint: String, mut req: Request, next: Next) -> Response {
    let method = req.method().clone();
    let path = req.uri().path().to_string();
    // `forge-client:<name>:sha256:<16 hex>`, as the audit log names it.
    let who = if c.name.starts_with(super::tls::NAMED_CN_PREFIX) {
        format!("{}:{fingerprint}", c.name)
    } else {
        format!("forge-client:{}:{fingerprint}", c.name)
    };
    let (scope_of, route) = match scope(&method, &path) {
        Some((s, r)) => (Some(s), r),
        None => (None, format!("{method} {}", super::debug::route_family(&path))),
    };
    let mut rec = super::kubeauth::AuditRecord {
        at: now(),
        who: who.clone(),
        method: method.to_string(),
        path: path.clone(),
        resource: RESOURCE.into(),
        verb: scope_of.unwrap_or("none").into(),
        target: None,
        decision: String::new(),
        reason: None,
        status: None,
    };
    let refuse = |mut rec: super::kubeauth::AuditRecord, code: StatusCode, why: String, noted: &str| {
        state.forge_clients.lock().unwrap_or_else(|e| e.into_inner()).note(&c, &fingerprint, &route, noted);
        rec.decision = "refused".into();
        rec.reason = Some(why.clone());
        rec.status = Some(code.as_u16());
        super::kubeauth::audit(state.audit_log.as_deref(), &rec);
        tracing::warn!("refused {method} {path} for named client {}: {why}", c.name);
        answer(code, &why)
    };
    if let Some(why) = c.refused {
        crate::serve::api::note_unauthorized(&format!("{method} {path}"));
        let msg = match why {
            "revoked" => format!("client certificate {} (serial {}) is revoked by the node CA's CRL", c.name, c.serial),
            "revoked-list" => format!(
                "client certificate {} (serial {}) is revoked: it is on {} (#773)",
                c.name,
                c.serial,
                super::revoked_clients::place_of(state.config.management.kubernetes.as_ref())
            ),
            "list-unknown" => format!(
                "client certificate {}: the revocation list {} cannot be read, so whether it is revoked cannot be told (#773)",
                c.name,
                super::revoked_clients::place_of(state.config.management.kubernetes.as_ref())
            ),
            "crl-missing" => format!(
                "client certificate {}: the node CA's CRL is not there yet, so whether it is revoked cannot be told",
                c.name
            ),
            _ => format!("client certificate {}: this node checks no CRL for the node CA (tls_client_crl), so a named client is no credential here", c.name),
        };
        return refuse(rec, StatusCode::UNAUTHORIZED, msg, why);
    }
    let Some(scope_of) = scope_of else {
        return refuse(
            rec,
            StatusCode::FORBIDDEN,
            format!("{} may make only its scopes' calls (read, map, seal): {route} is in none of them", c.name),
            "no scope",
        );
    };
    let Some(kube) = state.kube_auth.as_ref() else {
        return refuse(
            rec,
            StatusCode::FORBIDDEN,
            format!(
                "{}'s scope {scope_of} cannot be reviewed: this node names no apiserver ([management.kubernetes])",
                c.name
            ),
            "no apiserver",
        );
    };
    let Some(user) = c.identity.clone() else {
        return refuse(
            rec,
            StatusCode::FORBIDDEN,
            format!("{}: the certificate does not carry one CN and string O values to be reviewed by", c.name),
            "no identity",
        );
    };
    use super::kubeauth::Review;
    match kube.review_identity(&user, RESOURCE, scope_of, None, None).await {
        Review::Allowed(_) => {}
        Review::Denied(u, why) => {
            let msg = format!("{} may not {scope_of} storage.storm.io {RESOURCE}: {why}", u.username);
            return refuse(rec, StatusCode::FORBIDDEN, msg, &format!("not granted {scope_of}"));
        }
        Review::Unauthenticated(why) => return refuse(rec, StatusCode::UNAUTHORIZED, why, "unauthenticated"),
        Review::Unavailable(why) => {
            let msg = format!("cannot review client certificate {} with {}: {why}", c.name, kube.api_url());
            return refuse(rec, StatusCode::SERVICE_UNAVAILABLE, msg, "review unavailable");
        }
    }
    state.forge_clients.lock().unwrap_or_else(|e| e.into_inner()).note(&c, &fingerprint, &route, "allowed");
    req.extensions_mut().insert(super::auth::Caller(who.clone()));
    let read = method == Method::GET || method == Method::HEAD;
    let resp = next.run(req).await;
    if !read {
        rec.decision = "allowed".into();
        rec.status = Some(resp.status().as_u16());
        super::kubeauth::audit(state.audit_log.as_deref(), &rec);
    }
    resp
}

/// What the list says of one.
#[derive(Debug, Clone, Serialize)]
struct Item {
    #[serde(flatten)]
    entry: Entry,
    /// Past `not_after` now.
    expired: bool,
}

fn items(state: &AppState, name: Option<&str>) -> Vec<Item> {
    let t = now();
    let mut v: Vec<Item> = state
        .forge_clients
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .entries()
        .filter(|e| name.is_none_or(|n| e.name == n || e.name.strip_prefix(super::tls::NAMED_CN_PREFIX) == Some(n)))
        .map(|e| Item { expired: e.not_after.is_some_and(|na| na <= t), entry: e.clone() })
        .collect();
    v.sort_by(|a, b| a.entry.name.cmp(&b.entry.name).then(b.entry.last_used_at.cmp(&a.entry.last_used_at)));
    v
}

/// `GET /api/v1/forge-clients`: every named client certificate seen, by
/// serial, with when it was last used.
async fn list(State(state): State<Arc<AppState>>) -> Json<serde_json::Value> {
    Json(json!({ "items": items(&state, None) }))
}

/// `GET /api/v1/forge-clients/{name}`: one name's (`drive-tool` or
/// `forge-client:drive-tool`), each serial it has held.
async fn one(State(state): State<Arc<AppState>>, UrlPath(name): UrlPath<String>) -> Response {
    let v = items(&state, Some(&name));
    if v.is_empty() {
        return answer(StatusCode::NOT_FOUND, &format!("no named client {name} has been seen on this engine"));
    }
    Json(json!({ "items": v })).into_response()
}

pub fn router(state: Arc<AppState>) -> Router {
    Router::new().route("/", get(list)).route("/{name}", get(one)).with_state(state)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn m(s: &str) -> Method {
        Method::from_bytes(s.as_bytes()).unwrap()
    }

    #[test]
    fn each_call_is_in_one_scope_and_the_rest_in_none() {
        let yes = [
            ("GET", "/api/v1/volumes", "read", "GET /api/v1/volumes"),
            ("GET", "/api/v1/volumes/", "read", "GET /api/v1/volumes"),
            ("HEAD", "/api/v1/volumes/v1", "read", "HEAD /api/v1/volumes/{id}"),
            ("GET", "/api/v1/volumes/v1/attach", "read", "GET /api/v1/volumes/{id}/attach"),
            ("GET", "/api/v1/volumes/v1/health", "read", "GET /api/v1/volumes/{id}/health"),
            ("GET", "/api/v1/exports", "read", "GET /api/v1/exports"),
            ("GET", "/api/v1/exports/e1", "read", "GET /api/v1/exports/{id}"),
            ("POST", "/api/v1/volumes", "map", "POST /api/v1/volumes"),
            ("POST", "/api/v1/volumes/v1/clone", "map", "POST /api/v1/volumes/{id}/clone"),
            ("POST", "/api/v1/volumes/v1/attach", "map", "POST /api/v1/volumes/{id}/attach"),
            ("DELETE", "/api/v1/volumes/v1/attach", "map", "DELETE /api/v1/volumes/{id}/attach"),
            ("POST", "/api/v1/exports", "map", "POST /api/v1/exports"),
            ("DELETE", "/api/v1/exports/e1", "map", "DELETE /api/v1/exports/{id}"),
            ("POST", "/api/v1/volumes/v1/seal", "seal", "POST /api/v1/volumes/{id}/seal"),
            ("PUT", "/api/v1/volumes/v1/provenance", "seal", "PUT /api/v1/volumes/{id}/provenance"),
            ("GET", "/api/v1/volumes/v1/digest", "read", "GET /api/v1/volumes/{id}/digest"),
        ];
        for (method, path, s, route) in yes {
            assert_eq!(scope(&m(method), path), Some((s, route.to_string())), "{method} {path}");
        }
        let no = [
            ("DELETE", "/api/v1/volumes/v1"),
            ("DELETE", "/api/v1/volumes/v1/seal"),
            ("PATCH", "/api/v1/volumes/v1"),
            ("PATCH", "/api/v1/volumes/v1/resize"),
            ("GET", "/api/v1/volumes/v1/content"),
            ("GET", "/api/v1/volumes/v1/secret"),
            ("GET", "/api/v1/volumes/v1/files"),
            ("POST", "/api/v1/volumes/v1/files"),
            ("PUT", "/api/v1/volumes/v1/owner"),
            ("POST", "/api/v1/volumes/compose"),
            ("POST", "/api/v1/volumes/pull"),
            ("GET", "/api/v1/volumes/import"),
            ("POST", "/api/v1/volumes/snapshots"),
            ("GET", "/api/v1/slabs"),
            ("GET", "/api/v1/drives"),
            ("DELETE", "/api/v1/slabs/s1"),
            ("PUT", "/api/v1/forge/trust"),
            ("GET", "/api/v1/forge-clients"),
            ("GET", "/api/v1/synonyms"),
            ("GET", "/v1/volumes"),
            ("POST", "/v1/volumes/v1/attach"),
            ("GET", "/serve/v1/volumes"),
            ("GET", "/apis/storage.storm.io/v1/volumes"),
            ("GET", "/metrics"),
            ("GET", "/debug/tasks"),
            ("POST", "/api/v1/volumes/v1/seal/extra"),
            ("POST", "/api/v1/volumes/v1/provenance"),
            ("DELETE", "/api/v1/volumes/v1/provenance"),
        ];
        for (method, path) in no {
            assert_eq!(scope(&m(method), path), None, "{method} {path}");
        }
    }

    fn named(serial: &str) -> NamedClient {
        NamedClient {
            name: "forge-client:drive-tool".into(),
            serial: serial.into(),
            not_after: Some(1),
            scopes: vec!["read".into(), "map".into()],
            identity: None,
            refused: None,
        }
    }

    #[test]
    fn the_record_keeps_last_use_by_serial_and_survives_a_restart() {
        let dir = tempfile::TempDir::new().unwrap();
        let mut r = ForgeClients::load(Some(dir.path()));
        r.note(&named("0a"), "sha256:00", "GET /api/v1/volumes", "allowed");
        r.note(&named("0a"), "sha256:00", "GET /api/v1/slabs", "no scope");
        let mut revoked = named("0b");
        revoked.refused = Some("revoked");
        r.note(&revoked, "sha256:01", "GET /api/v1/volumes", "revoked");
        let back = ForgeClients::load(Some(dir.path()));
        let v: Vec<&Entry> = back.entries().collect();
        assert_eq!(v.len(), 2);
        let a = v.iter().find(|e| e.serial == "0a").unwrap();
        assert_eq!((a.uses, a.refused), (2, 1));
        assert!(a.last_allowed_at.is_some() && a.last_refused_at.is_some());
        assert_eq!(a.last_request, "GET /api/v1/slabs");
        assert_eq!(a.last_decision, "no scope");
        assert_eq!(a.scopes, vec!["read", "map"]);
        let b = v.iter().find(|e| e.serial == "0b").unwrap();
        assert!(b.revoked_seen_at.is_some() && b.last_allowed_at.is_none());
        let text = std::fs::read_to_string(dir.path().join(FILE)).unwrap();
        assert!(!text.contains("BEGIN"), "no certificate material: {text}");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(dir.path().join(FILE)).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
    }
}
