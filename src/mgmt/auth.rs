//! Who may call this node's management API, and how the node comes by a token.
//!
//! The mechanism was already written — `serve::api::require_token`, with a
//! read token, an admin token for destructive verbs and a public-path
//! exemption. What #107 found is that nothing ever wired it to the engine's
//! own router and nothing minted a token, so `management.api_token` was a
//! setting that guarded `/v1` and left `/api/v1` open on `0.0.0.0:9090`:
//! create, clone, seal, **delete** a volume, withdraw an export, re-point
//! `boothost/<tag>` and so choose what a machine boots at its next power
//! cycle — all of it, from anywhere that could reach the port, with no
//! credential.
//!
//! Three things live here:
//!
//! * **Resolution** — where a token comes from: the config, the environment,
//!   a token file, or minted on the spot into that file. A token cannot be
//!   baked into an image, because every node booting that image would carry
//!   the same one; it has to be made on the node, at boot, and written where
//!   something else on that machine can read it.
//! * **The middleware** the engine's whole router is wrapped in, so one
//!   answer covers `/api/v1`, `/v1`, `/serve/v1` and the kube surface.
//! * **The boot line.** A node that is open says so every time it starts.
//!   Silence is what let this last: nothing fails while it is wrong.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use axum::{
    extract::{Request, State},
    middleware::Next,
    response::{IntoResponse, Response},
    http::StatusCode,
    Json,
};
use serde_json::json;

use super::config::ManagementConfig;
use super::AppState;
pub use crate::serve::api::AuthConfig;

/// Where the token in force came from, for the one line the node logs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Source {
    /// `management.api_token`.
    Config,
    /// `$STORMBLOCK_API_TOKEN`.
    Env,
    /// An existing token file, read at startup.
    File(PathBuf),
    /// Minted at this boot and written to a token file.
    Minted(PathBuf),
    /// Minted at this boot with nowhere to keep it: held in memory only. The
    /// API is closed, and nothing else can present the token — the node says
    /// so. Closed and unusable beats open (#107).
    Ephemeral,
    /// No token: the API is open.
    None,
    /// No token, and the config says that is deliberate.
    Disabled,
}

impl Source {
    /// Is a credential required?
    pub fn enforced(&self) -> bool {
        !matches!(self, Source::None | Source::Disabled)
    }
}

/// The outcome of resolution: what to enforce, and where it came from.
#[derive(Debug, Clone)]
pub struct Resolved {
    pub auth: AuthConfig,
    pub source: Source,
    /// True when a distinct admin token guards destructive verbs.
    pub admin: bool,
    /// Where the admin token came from (#274).
    pub admin_source: Source,
}

/// Where a minted admin token is kept (#274): its own directory, never one
/// a service mounts.
pub fn admin_token_file(mgmt: &ManagementConfig) -> PathBuf {
    mgmt.admin_token_file
        .clone()
        .or_else(|| non_empty(std::env::var("STORMBLOCK_ADMIN_TOKEN_FILE").ok()))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/run/stormblock-admin/admin_token"))
}

/// `admin_gate`: `audit` lets the node token through destructive verbs
/// (logged); anything else enforces (#274).
pub fn audit_only(mgmt: &ManagementConfig) -> bool {
    let gate = non_empty(std::env::var("STORMBLOCK_ADMIN_GATE").ok()).or_else(|| mgmt.admin_gate.clone());
    matches!(gate.as_deref().map(str::trim), Some("audit"))
}

/// A fresh token: 244 bits of randomness as 64 hex characters.
///
/// Two v4 uuids rather than a new dependency — `uuid`'s v4 is already here and
/// already reads the OS random source. Hex because this ends up in a shell
/// variable, an HTTP header and a TOML file, and anything that needs quoting
/// in one of those will eventually be pasted without them.
pub fn mint() -> String {
    format!(
        "{}{}",
        uuid::Uuid::new_v4().simple(),
        uuid::Uuid::new_v4().simple()
    )
}

/// Where a minted token is kept: the configured path, else `<data_dir>`, else
/// the config directory a packaged node already has.
pub fn token_file(mgmt: &ManagementConfig) -> Option<PathBuf> {
    if let Some(p) = mgmt.token_file.as_deref() {
        return Some(PathBuf::from(p));
    }
    if let Some(d) = mgmt.data_dir.as_deref() {
        return Some(Path::new(d).join("api_token"));
    }
    let etc = Path::new("/etc/stormblock");
    etc.is_dir().then(|| etc.join("api_token"))
}

fn read_token_file(path: &Path) -> Option<String> {
    let t = std::fs::read_to_string(path).ok()?;
    let t = t.trim().to_string();
    (!t.is_empty()).then_some(t)
}

/// Write a token where only this node's own processes can read it.
///
/// The mode is set before the token is written, not after: a file that is
/// world-readable for the width of one `write` is world-readable, and the
/// window is exactly when something is watching the directory it appeared in.
fn write_token_file(path: &Path, token: &str) -> std::io::Result<()> {
    use std::io::Write;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut f = opts.open(path)?;
    // An existing file keeps its old mode through `create`, so say it again.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = f.set_permissions(std::fs::Permissions::from_mode(0o600));
    }
    writeln!(f, "{token}")?;
    f.flush()
}

/// Decide what this node enforces.
///
/// Order for the ordinary token: `management.api_token`, `$STORMBLOCK_API_TOKEN`,
/// an existing token file. With `require_auth = true` and none of those, one is
/// minted into the token file — and if there is nowhere to write it, startup
/// fails rather than quietly falling back to open, which is the failure mode
/// this whole module exists to end.
pub fn resolve(mgmt: &ManagementConfig) -> anyhow::Result<Resolved> {
    if mgmt.require_auth == Some(false) {
        return Ok(Resolved {
            auth: AuthConfig { api_token: None, admin_token: None, audit_only: false },
            source: Source::Disabled,
            admin: false,
            admin_source: Source::Disabled,
        });
    }

    // The admin token (#274): configured, else from the environment, else
    // the one kept in its own file, else minted there. There is always one
    // on an enforcing node: without it, the node token would cover the
    // destructive verbs, which is the hole stormcos#250 closes.
    let admin_path = admin_token_file(mgmt);
    let (admin_token, admin_source) = if let Some(t) = non_empty(mgmt.admin_token.clone()) {
        (t, Source::Config)
    } else if let Some(t) = non_empty(std::env::var("STORMBLOCK_ADMIN_TOKEN").ok()) {
        (t, Source::Env)
    } else if let Some(t) = read_token_file(&admin_path) {
        (t, Source::File(admin_path.clone()))
    } else {
        let t = mint();
        let dir_ok = admin_path.parent().map(|d| {
            std::fs::create_dir_all(d).is_ok() && {
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    let _ = std::fs::set_permissions(d, std::fs::Permissions::from_mode(0o700));
                }
                true
            }
        });
        match (dir_ok, write_token_file(&admin_path, &t)) {
            (Some(true), Ok(())) => (t, Source::Minted(admin_path.clone())),
            (_, r) => {
                if let Err(e) = r {
                    tracing::warn!("cannot write the admin token file {}: {e}", admin_path.display());
                }
                (t, Source::Ephemeral)
            }
        }
    };
    let admin_token = Some(admin_token);

    let path = token_file(mgmt);
    let (token, source) = if let Some(t) = non_empty(mgmt.api_token.clone()) {
        (Some(t), Source::Config)
    } else if let Some(t) = non_empty(std::env::var("STORMBLOCK_API_TOKEN").ok()) {
        (Some(t), Source::Env)
    } else if let Some(t) = path.as_deref().and_then(read_token_file) {
        (Some(t), Source::File(path.clone().unwrap()))
    } else if mgmt.require_auth == Some(true) {
        let path = path.clone().ok_or_else(|| {
            anyhow::anyhow!(
                "management.require_auth is set but there is nowhere to keep a token: \
                 set management.token_file, or management.data_dir, or management.api_token"
            )
        })?;
        let token = mint();
        write_token_file(&path, &token)
            .map_err(|e| anyhow::anyhow!("cannot write token file {}: {e}", path.display()))?;
        (Some(token), Source::Minted(path))
    } else {
        // **Unset means required** (#107). The default used to be open, on
        // the reasoning that a machine claims its boot image before it has a
        // credential; that one verb is now open by itself
        // (`serve::api::is_boot_claim`), so nothing is left that needs the
        // rest open. Mint where the node can keep it; where it cannot, close
        // anyway with a token only this process holds, and say so. Failing
        // startup would stop a node booting over its own config, and falling
        // back to open is the thing this default exists to end.
        let token = mint();
        match path.as_deref().map(|p| (p, write_token_file(p, &token))) {
            Some((p, Ok(()))) => (Some(token), Source::Minted(p.to_path_buf())),
            Some((p, Err(e))) => {
                tracing::warn!("cannot write token file {}: {e}", p.display());
                (Some(token), Source::Ephemeral)
            }
            None => (Some(token), Source::Ephemeral),
        }
    };

    Ok(Resolved {
        admin: token.is_some() && admin_token.is_some(),
        auth: AuthConfig {
            api_token: token,
            // An admin token without an ordinary one guards nothing: with
            // `api_token` unset the middleware lets everything through.
            admin_token: admin_token.filter(|_| source.enforced()),
            audit_only: audit_only(mgmt),
        },
        source,
        admin_source,
    })
}

fn non_empty(v: Option<String>) -> Option<String> {
    v.map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
}

/// The credential this node presents when it calls **another** node's API:
/// cluster replication, a migration handoff.
///
/// Deliberately only a *shared* token — one named in the config or the
/// environment. A minted token identifies this node to things on this node;
/// presenting it to a peer would authenticate nothing, because the peer minted
/// its own. A cluster therefore shares one `management.api_token`, which is
/// how a cluster is configured anyway, and a standalone node mints.
static FLEET_TOKEN: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();

/// Record what to present to peers. Called once, at startup.
pub fn set_fleet_token(token: Option<String>) {
    let _ = FLEET_TOKEN.set(token);
}

/// What to present to peers, if anything.
pub fn fleet_token() -> Option<String> {
    FLEET_TOKEN
        .get()
        .cloned()
        .flatten()
        .or_else(|| non_empty(std::env::var("STORMBLOCK_API_TOKEN").ok()))
}

/// The credential for calling an engine at `url`: the shared token when
/// there is one, else — when the engine is on this machine — the token this
/// node minted, read from where it keeps it.
///
/// For the CLI and scripts running on the node itself (`image build
/// --engine http://127.0.0.1:9090` on an appliance). A minted token means
/// nothing to a peer, so it is never presented to anything that is not local.
pub fn token_for(url: &str) -> Option<String> {
    if let Some(t) = fleet_token() {
        return Some(t);
    }
    let host = url
        .split("://")
        .nth(1)
        .unwrap_or(url)
        .split(['/', '?'])
        .next()
        .unwrap_or("");
    let host = host.rsplit_once(':').map(|(h, _)| h).unwrap_or(host).trim_matches(['[', ']']);
    let local = matches!(host, "localhost" | "127.0.0.1" | "::1" | "");
    if !local {
        return None;
    }
    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Some(p) = non_empty(std::env::var("STORMBLOCK_TOKEN_FILE").ok()) {
        candidates.push(PathBuf::from(p));
    }
    candidates.push(PathBuf::from("/etc/stormblock/api_token"));
    candidates.push(PathBuf::from("/var/lib/stormblock/api_token"));
    candidates.iter().find_map(|p| read_token_file(p))
}

/// Say, on every boot, whether this node's API is open. See the module note:
/// an insecure default survives because nothing fails while it is wrong.
pub fn log_mode(r: &Resolved, listen_addr: &str, mgmt: &ManagementConfig) {
    match &r.source {
        Source::Config => tracing::info!(
            "Management API on {listen_addr} requires a bearer token (management.api_token){}",
            admin_note(r)
        ),
        Source::Env => tracing::info!(
            "Management API on {listen_addr} requires a bearer token ($STORMBLOCK_API_TOKEN){}",
            admin_note(r)
        ),
        Source::File(p) => tracing::info!(
            "Management API on {listen_addr} requires a bearer token, read from {}{}",
            p.display(),
            admin_note(r)
        ),
        Source::Minted(p) => tracing::info!(
            "Management API on {listen_addr} requires a bearer token, minted this boot into {} (mode 0600){}",
            p.display(),
            admin_note(r)
        ),
        Source::Ephemeral => {
            tracing::warn!(
                "SECURITY: the management API on {listen_addr} is closed with a token minted this \
                 boot and kept in memory only — there was nowhere to write it, so nothing else \
                 on this node can call the API"
            );
            tracing::warn!(
                "SECURITY: set management.data_dir or management.token_file so the token can be \
                 kept and read ({}), or management.api_token to name one",
                token_file(mgmt)
                    .map(|p| p.display().to_string())
                    .unwrap_or_else(|| "no token file configured".to_string())
            );
        }
        Source::Disabled | Source::None => {
            let chosen = r.source == Source::Disabled;
            tracing::warn!(
                "SECURITY: the management API on {listen_addr} is UNAUTHENTICATED{}",
                if chosen { " (management.require_auth = false)" } else { "" }
            );
            tracing::warn!(
                "SECURITY: anyone who can reach that address can create, clone, seal and DELETE \
                 volumes, add and withdraw exports, re-point synonyms and publish releases — \
                 which includes choosing what a machine boots at its next power cycle"
            );
            if !chosen {
                tracing::warn!(
                    "SECURITY: remove management.require_auth = false to require a bearer token; \
                     the node will mint one into {} and keep it across restarts",
                    token_file(mgmt)
                        .map(|p| p.display().to_string())
                        .unwrap_or_else(|| "management.token_file (unset — set it, or management.data_dir)".to_string())
                );
            }
        }
    }
}

fn admin_note(r: &Resolved) -> String {
    if !r.admin {
        return String::new();
    }
    let from = match &r.admin_source {
        Source::Config => "management.admin_token".to_string(),
        Source::Env => "$STORMBLOCK_ADMIN_TOKEN".to_string(),
        Source::File(p) => p.display().to_string(),
        Source::Minted(p) => format!("minted this boot into {} (0600)", p.display()),
        Source::Ephemeral => "held in memory only: nothing on this node can present it".to_string(),
        _ => String::new(),
    };
    if r.auth.audit_only {
        format!("; destructive verbs: admin_gate = audit, the node token still covers them and each such call is logged (admin token: {from})")
    } else {
        format!("; destructive verbs require the admin token ({from}) or a Kubernetes bearer or node-CA client certificate a SubjectAccessReview allows")
    }
}

/// Marks a request whose caller may see the whole of an open route's answer
/// (#283): the node or admin token, a node-CA client certificate, or any
/// caller of a node that enforces no token. `/debug` shows others counts and
/// timings only.
#[derive(Debug, Clone, Copy)]
pub struct FullView;

/// The admin's or the node's tier an ordinary call was let through on
/// (#816): `admin-token`, `client-cert-admin:<name>`, `node-token` or
/// `client-cert:<fingerprint>`. A destructive call has its [`Caller`]
/// instead; a provenance record compares the sealer by one or the other.
#[derive(Debug, Clone)]
pub struct Tier(pub String);

/// Who a destructive call was allowed for, as the audit log names them
/// (`admin-token`, `kubernetes:<user>`, …), for a handler that records it
/// (#143: a golden's `made_by`).
#[derive(Debug, Clone)]
pub struct Caller(pub String);

/// A request made with a machine's own host secret (#247): the host it
/// covers. The handlers it may reach (re-point, rollback, intent) narrow it
/// further: a sealed volume and no URI, intent `local` only.
#[derive(Debug, Clone)]
pub struct HostCredential {
    pub host: String,
}

/// The engine-wide middleware. Reads whatever the node resolved at startup, so
/// a router built in a test with no resolution stays open and the served one
/// never is.
///
/// Since #274 (owner's B) a destructive call needs the admin token, or a
/// Kubernetes bearer that a SubjectAccessReview allows for the
/// `storage.storm.io` resource the path names; the node token covers the
/// ordinary verbs, including deleting an unsealed volume that is no template
/// or golden. A node-CA client certificate with a subject CN is reviewed the
/// same way, as the apiserver reads it (user CN, groups O, #731). Every
/// destructive call is recorded in the audit log, refusals included.
pub async fn require_token(
    State(state): State<Arc<AppState>>,
    mut req: Request,
    next: Next,
) -> Response {
    use crate::serve::api::Class;
    let auth = state.auth();
    let path = req.uri().path().to_string();
    let method = req.method().clone();
    let presented = req
        .headers()
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .map(|s| s.to_string());

    // Who is calling, for the request's log line (#365).
    let slot = req.extensions().get::<crate::mgmt::debug::CallerSlot>().cloned();
    // Open node: nothing is enforced (and nothing to audit against).
    let Some(api_token) = auth.api_token.as_deref() else {
        if let Some(s) = &slot {
            s.set("open");
        }
        req.extensions_mut().insert(FullView);
        return next.run(req).await;
    };
    let class = crate::serve::api::classify(&method, &path, req.uri().query());
    // A client certificate the node CA verified (#203) is the node token's
    // tier: ordinary verbs, not destructive ones. One forge's CA issued to a
    // listed admin identity (#379) is the admin token's.
    let mut cert = req.extensions().get::<super::tls::ClientCert>().cloned();
    // The live revocation list (#773): a node-CA certificate it lists is no
    // credential; a credential certificate, when the list cannot be read,
    // neither. A named client keeps its certificate on, refused, so its
    // record notes the use and its answer says why.
    if let Some(c) = cert.as_mut().filter(|c| c.node || c.named.is_some()) {
        let strict = super::revoked_clients::strict(c);
        let refused = match state.revoked_clients.verdict(&c.sha256, strict, std::time::Instant::now()) {
            super::revoked_clients::Verdict::Clear => None,
            super::revoked_clients::Verdict::Revoked(note) => {
                tracing::warn!(
                    "client certificate {} ({}) is on {}: no credential ({note}) (#773)",
                    c.fingerprint,
                    c.kube.as_ref().map(|k| k.username.as_str()).unwrap_or("-"),
                    super::revoked_clients::place_of(state.config.management.kubernetes.as_ref())
                );
                Some("revoked-list")
            }
            super::revoked_clients::Verdict::Unknown(why) => {
                tracing::warn!(
                    "client certificate {} ({}): whether it is revoked cannot be told ({why}): no credential (#773)",
                    c.fingerprint,
                    c.kube.as_ref().map(|k| k.username.as_str()).unwrap_or("-")
                );
                Some("list-unknown")
            }
        };
        if let Some(why) = refused {
            match c.named.as_mut() {
                Some(n) => n.refused = Some(why),
                None => cert = None,
            }
        }
    }
    match &cert {
        Some(c) => {
            req.extensions_mut().insert(c.clone());
        }
        None => {
            req.extensions_mut().remove::<super::tls::ClientCert>();
        }
    }
    let cert_admin = cert.as_ref().and_then(|c| c.admin.clone());
    let is_admin = (presented.is_some() && presented.as_deref() == auth.admin_token.as_deref()) || cert_admin.is_some();
    let is_node = presented.as_deref() == Some(api_token) || cert.as_ref().is_some_and(|c| c.node);
    if let Some(s) = &slot {
        s.set(if is_admin {
            "admin"
        } else if presented.as_deref() == Some(api_token) {
            "node"
        } else if cert.is_some() {
            "client-cert"
        } else if presented.is_some() {
            "bearer"
        } else {
            "anonymous"
        });
    }
    // A named forge client's certificate (#772): its scopes' calls, each
    // reviewed, and nothing else; never the node token's tier. A caller that
    // presents a bearer beside it is judged by the bearer.
    if let Some(named) = cert.as_ref().and_then(|c| c.named.clone()) {
        if presented.is_none() && class != Class::Public {
            if let Some(s) = &slot {
                s.set("forge-client");
            }
            let fp = cert.as_ref().map(|c| c.fingerprint.clone()).unwrap_or_default();
            return super::forge_clients::serve(&state, named, fp, req, next).await;
        }
    }
    // A machine's own host secret (#247): only on its own boothost's
    // re-point, rollback and intent, and only when it is the secret its last
    // claim was handed. Anything else it is presented for is an unknown
    // bearer, as before.
    if !is_admin && !is_node && class != Class::Public {
        if let (Some(bearer), Some(tag)) = (presented.as_deref(), crate::serve::api::host_scoped(&method, &path)) {
            let holder = state.synonyms.read().await.host_secret_holder(&tag, bearer);
            if let Some(host) = holder {
                if let Some(s) = &slot {
                    s.set("host-secret");
                }
                let (resource, verb, target) = crate::serve::api::review_attributes(&method, &path);
                let mut rec = super::kubeauth::AuditRecord {
                    at: std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map(|d| d.as_secs())
                        .unwrap_or(0),
                    who: format!("host-secret:{host}"),
                    method: method.to_string(),
                    path: path.clone(),
                    resource,
                    verb,
                    target,
                    decision: "allowed".into(),
                    reason: None,
                    status: None,
                };
                req.extensions_mut().insert(HostCredential { host });
                let resp = next.run(req).await;
                rec.status = Some(resp.status().as_u16());
                super::kubeauth::audit(state.audit_log.as_deref(), &rec);
                return resp;
            }
        }
    }
    // A node's backup credential, minted by this engine as its store (#693):
    // its own backups and nothing else (`mgmt::backup_creds`).
    if !is_admin && !is_node && class != Class::Public {
        if let Some(bearer) = presented.as_deref() {
            let holder = state.backup_creds.lock().unwrap_or_else(|e| e.into_inner()).holder(bearer);
            if let Some(node) = holder {
                if let Some(s) = &slot {
                    s.set("backup");
                }
                return super::backup_creds::serve(&state, node, req, next).await;
            }
        }
    }
    // A node forge enrolled (#383): its certificate reads a sealed volume's
    // content and a release's manifest, and nothing else.
    if !is_admin
        && !is_node
        && cert.as_ref().is_some_and(|c| c.forge_node)
        && crate::serve::api::forge_node_read(&method, &path)
    {
        if let Some(s) = &slot {
            s.set("forge-node");
        }
        let fp = cert.as_ref().map(|c| c.fingerprint.clone()).unwrap_or_default();
        req.extensions_mut().insert(Caller(format!("forge-node:{fp}")));
        return next.run(req).await;
    }
    // A Kubernetes bearer's delete, detach, synonym delete or host delete
    // (#422): of an object it created, reviewed as `delete`; of anything
    // else (every object with no record included), as `destroy`, which only
    // storage-admin holds. Node and admin tokens are not touched by this.
    let owned_key = if !is_admin && !is_node && presented.is_some() && method == axum::http::Method::DELETE {
        owned_delete_key(&state, &path).await
    } else {
        None
    };
    let owned_creator =
        owned_key.as_ref().and_then(|k| state.creators.lock().unwrap_or_else(|e| e.into_inner()).get(k).cloned());
    let destructive = match class {
        Class::Public => {
            // An open route answers anyone; one holding a token sees more
            // of it (`/debug`, #283).
            if is_admin || is_node {
                req.extensions_mut().insert(FullView);
            }
            return next.run(req).await;
        }
        Class::Ordinary => false,
        Class::Destructive => true,
        Class::VolumeDelete(id) => volume_delete_is_destructive(&state, &id, req.uri().query()).await,
        Class::Attestation(host) => {
            if is_admin || is_node {
                return next.run(req).await;
            }
            return attestation_reader(&state, presented.as_deref(), &host, &path, req, next).await;
        }
    };
    let destructive = destructive || owned_key.is_some();

    if !destructive {
        if is_admin || is_node {
            let tier = match (&cert_admin, &cert, presented.as_deref() == Some(api_token)) {
                (Some(name), _, _) if is_admin => format!("client-cert-admin:{name}"),
                (_, _, _) if is_admin => "admin-token".to_string(),
                (_, _, true) => "node-token".to_string(),
                (_, Some(c), false) => format!("client-cert:{}", c.fingerprint),
                (_, None, false) => "node".to_string(),
            };
            req.extensions_mut().insert(Tier(tier));
            return next.run(req).await;
        }
        // A Kubernetes bearer for an ordinary verb (#382, owner's (A) on
        // stormcos#241): a caller from another node presents its own
        // ServiceAccount's token, reviewed like a destructive one but with
        // the ordinary verb (`get`, `list`, `create`, `update`, `delete`).
        if let (Some(bearer), Some(kube)) = (presented.as_deref(), state.kube_auth.as_ref()) {
            let (resource, verb, target) =
                crate::serve::api::ordinary_review_attributes(&method, &path, req.uri().query());
            use super::kubeauth::Review;
            // In the volume's namespace (#408).
            let (req, ns) = review_namespace(&state, req, &method, &path).await;
            let mut review = kube.review_in(bearer, &resource, &verb, target.as_deref(), ns.as_deref()).await;
            // A list of every namespace a bearer may not list cluster-wide:
            // the namespaces it may list, each asked (#408).
            let mut only = None;
            // Only the REST collection listing, which filters by
            // ListNamespaces (finding 4dbf706d9a2b): an item, a mutation or
            // the Kubernetes surface's list, denied, stays denied.
            let listing = method == axum::http::Method::GET && path.trim_end_matches('/') == "/api/v1/volumes";
            if let (Review::Denied(..), true) = (&review, resource == "volumes" && ns.is_none() && verb == "list" && listing) {
                let names: Vec<String> = crate::mgmt::api::volumes::published_rows(&state).await
                    .map(|table| table.rows.iter().filter_map(|row| row["namespace"].as_str().map(str::to_string))
                        .collect::<std::collections::BTreeSet<_>>().into_iter().collect())
                    .unwrap_or_default();
                let mut may = Vec::new();
                let mut first = None;
                for n in names {
                    if let Review::Allowed(u) = kube.review_in(bearer, &resource, &verb, None, Some(&n)).await {
                        first.get_or_insert(u);
                        may.push(n);
                    }
                }
                if let Some(u) = first {
                    review = Review::Allowed(u);
                    only = Some(ListNamespaces(may));
                }
            }
            return match review {
                Review::Allowed(u) => {
                    if let Some(s) = &slot {
                        s.set("kubernetes");
                    }
                    let mut req = req;
                    req.extensions_mut().insert(Caller(format!("kubernetes:{}", u.username)));
                    if let Some(o) = only {
                        req.extensions_mut().insert(o);
                    }
                    next.run(req).await
                }
                Review::Denied(u, why) => {
                    tracing::warn!("refused {method} {path}: {} may not {verb} storage.storm.io {resource}: {why}", u.username);
                    refused(&path, StatusCode::FORBIDDEN, &format!("{} may not {verb} storage.storm.io {resource}: {why}", u.username))
                }
                Review::Unauthenticated(why) => {
                    crate::serve::api::note_unauthorized(&format!("{method} {path}"));
                    refused(&path, StatusCode::UNAUTHORIZED, &format!("the bearer is not a valid token: {why}"))
                }
                Review::Unavailable(why) => refused(
                    &path,
                    StatusCode::SERVICE_UNAVAILABLE,
                    &format!("cannot review the bearer with {}: {why}", kube.api_url()),
                ),
            };
        }
        crate::serve::api::note_unauthorized(&format!("{method} {path}"));
        return unauthorized(&path, crate::serve::api::MISSING_TOKEN);
    }

    // A destructive call: who is asking, and may they?
    let (resource, verb, target) = crate::serve::api::review_attributes(&method, &path);
    let mut rec = super::kubeauth::AuditRecord {
        at: std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0),
        who: String::new(),
        method: method.to_string(),
        path: path.clone(),
        resource: resource.clone(),
        verb: verb.clone(),
        target: target.clone(),
        decision: String::new(),
        reason: None,
        status: None,
    };
    let refuse = |mut rec: super::kubeauth::AuditRecord, code: StatusCode, why: String| {
        rec.decision = "refused".into();
        rec.reason = Some(why.clone());
        super::kubeauth::audit(state.audit_log.as_deref(), &rec);
        tracing::warn!("refused {} {}: {why}", rec.method, rec.path);
        refused(&rec.path, code, &why)
    };
    let node_who = match (&cert, presented.as_deref() == Some(api_token)) {
        (_, true) => "node-token".to_string(),
        (Some(c), false) => format!("client-cert:{}", c.fingerprint),
        (None, false) => String::new(),
    };
    let other_bearer = presented.is_some() && !is_admin && presented.as_deref() != Some(api_token);
    // A node-CA certificate with a Kubernetes identity (#731): its
    // destructive call is reviewed as the apiserver would review that user,
    // so RBAC (`storage-admin` bound to its group) makes it admin.
    let cert_user = if !is_admin && !other_bearer && state.kube_auth.is_some() {
        cert.as_ref().and_then(|c| c.kube.clone())
    } else {
        None
    };
    // The namespace a bearer's or a certificate's review is in (#408).
    let (req, review_ns) = if (other_bearer || cert_user.is_some()) && state.kube_auth.is_some() {
        review_namespace(&state, req, &method, &path).await
    } else {
        (req, None)
    };
    if is_admin {
        rec.who = match (&cert_admin, &cert) {
            (Some(name), Some(c)) => format!("client-cert-admin:{name}:{}", c.fingerprint),
            _ => "admin-token".into(),
        };
        rec.decision = "allowed".into();
    } else if let (Some(user), Some(kube)) = (cert_user.as_ref(), state.kube_auth.as_ref()) {
        use super::kubeauth::Review;
        let fp = cert.as_ref().map(|c| c.fingerprint.clone()).unwrap_or_default();
        rec.who = format!("client-cert-kubernetes:{}:{fp}", user.username);
        let (code, why) = match kube.review_identity(user, &resource, &verb, target.as_deref(), review_ns.as_deref()).await {
            Review::Allowed(_) => (None, String::new()),
            Review::Denied(u, why) => {
                (Some(StatusCode::FORBIDDEN), format!("{} may not {verb} storage.storm.io {resource}: {why}", u.username))
            }
            Review::Unauthenticated(why) => (Some(StatusCode::UNAUTHORIZED), why),
            Review::Unavailable(why) => (
                Some(StatusCode::SERVICE_UNAVAILABLE),
                format!("cannot review client certificate {} with {}: {why}", user.username, kube.api_url()),
            ),
        };
        match code {
            None => {
                if let Some(s) = &slot {
                    s.set("client-cert-kubernetes");
                }
                rec.decision = "allowed".into();
            }
            // Not allowed: as the node token's tier, which audit mode lets
            // through and enforce refuses.
            Some(_) if auth.audit_only => {
                rec.decision = "allowed-audit-only".into();
                rec.reason = Some(format!("admin_gate = audit: enforce would refuse: {why}"));
            }
            Some(code) => return refuse(rec, code, why),
        }
    } else if is_node && !other_bearer {
        rec.who = node_who;
        if !auth.audit_only {
            return refuse(rec, StatusCode::UNAUTHORIZED, crate::serve::api::NEEDS_ADMIN.to_string());
        }
        rec.decision = "allowed-audit-only".into();
        rec.reason = Some("admin_gate = audit: enforce would refuse the node token here".into());
    } else if let Some(bearer) = presented.as_deref() {
        let Some(kube) = state.kube_auth.as_ref() else {
            rec.who = "unknown-bearer".into();
            return refuse(
                rec,
                StatusCode::UNAUTHORIZED,
                // Only when no apiserver is named: a CA not written yet is a 503
                // from the review (#430), never this.
                "admin token required: this node reviews no Kubernetes bearer (no apiserver is named: \
                 [management.kubernetes] api_url and $STORMBLOCK_KUBE_API are not set)"
                    .into(),
            );
        };
        use super::kubeauth::Review;
        // Its own object (#422): `delete` is enough.
        let mut own = false;
        if let Some(c) = owned_creator.as_ref() {
            match kube.review_in(bearer, &resource, "delete", target.as_deref(), review_ns.as_deref()).await {
                Review::Allowed(u) if c.is(&u.username) => {
                    rec.who = format!("kubernetes:{}", u.username);
                    rec.verb = "delete".into();
                    rec.decision = "allowed".into();
                    rec.reason = Some(format!("its own: created by {} (#422)", c.who));
                    own = true;
                }
                Review::Denied(u, why) if c.is(&u.username) => {
                    rec.who = format!("kubernetes:{}", u.username);
                    rec.verb = "delete".into();
                    return refuse(
                        rec,
                        StatusCode::FORBIDDEN,
                        format!("{} may not delete storage.storm.io {resource}: {why}", u.username),
                    );
                }
                _ => {}
            }
        }
        if own {
        } else {
        let review_started = std::time::Instant::now();
        let review = if path == "/api/v1/erase-word" {
            tokio::time::timeout(std::time::Duration::from_secs(8),
                kube.review_in(bearer, &resource, &verb, target.as_deref(), review_ns.as_deref()))
                .await.unwrap_or_else(|_| Review::Unavailable("authorization review exceeded 8 s".into()))
        } else {
            kube.review_in(bearer, &resource, &verb, target.as_deref(), review_ns.as_deref()).await
        };
        if path == "/api/v1/erase-word" {
            tracing::info!(elapsed_ms = review_started.elapsed().as_millis(), "erase word bearer review finished (#820)");
        }
        match review {
            Review::Allowed(u) => {
                rec.who = format!("kubernetes:{}", u.username);
                rec.decision = "allowed".into();
            }
            Review::Denied(u, why) => {
                rec.who = format!("kubernetes:{}", u.username);
                return refuse(
                    rec,
                    StatusCode::FORBIDDEN,
                    format!("{} may not {verb} storage.storm.io {resource}: {why}", u.username),
                );
            }
            Review::Unauthenticated(why) => {
                rec.who = "unknown-bearer".into();
                return refuse(rec, StatusCode::UNAUTHORIZED, format!("the bearer is not a valid token: {why}"));
            }
            Review::Unavailable(why) => {
                rec.who = "unknown-bearer".into();
                return refuse(rec, StatusCode::SERVICE_UNAVAILABLE, format!("cannot review the bearer with {}: {why}", kube.api_url()));
            }
        }
        }
    } else {
        rec.who = "none".into();
        return refuse(rec, StatusCode::UNAUTHORIZED, crate::serve::api::MISSING_TOKEN.to_string());
    }

    let mut req = req;
    req.extensions_mut().insert(Caller(rec.who.clone()));
    let resp = next.run(req).await;
    rec.status = Some(resp.status().as_u16());
    super::kubeauth::audit(state.audit_log.as_deref(), &rec);
    resp
}

/// The namespaces a Kubernetes bearer's volume listing is narrowed to
/// (#408): it may not list volumes cluster-wide, and may in these.
#[derive(Debug, Clone)]
pub struct ListNamespaces(pub Vec<String>);

/// The namespace a bearer's request is reviewed in (#408), with the request
/// back: a create's, clone's or import's JSON body is read for its
/// `namespace` when it says its length and that is at most 1 MiB, and handed
/// on as it was.
async fn review_namespace(
    state: &AppState,
    req: Request,
    method: &axum::http::Method,
    path: &str,
) -> (Request, Option<String>) {
    if !path.starts_with("/api/v1/volumes") {
        return (req, None);
    }
    let len = req
        .headers()
        .get(axum::http::header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<usize>().ok());
    let query = req.uri().query().map(str::to_string);
    if *method == axum::http::Method::POST && len.is_some_and(|l| l <= 1 << 20) {
        let (parts, body) = req.into_parts();
        let bytes = axum::body::to_bytes(body, 1 << 20).await.unwrap_or_default();
        let ns = super::namespaces::for_review(state, path, query.as_deref(), Some(&bytes), false).await;
        return (Request::from_parts(parts, axum::body::Body::from(bytes)), ns);
    }
    let ns = super::namespaces::for_review(state, path, query.as_deref(), None,
        method == &axum::http::Method::GET || method == &axum::http::Method::HEAD).await;
    (req, ns)
}

/// The creator record a delete-like call is about (#422): a volume's delete
/// or detach (by id or name), a synonym's delete, a host record's delete.
async fn owned_delete_key(state: &Arc<AppState>, path: &str) -> Option<String> {
    let seg: Vec<&str> = path.trim_end_matches('/').split('/').collect();
    match seg.as_slice() {
        ["", "api", "v1", "volumes", id] | ["", "api", "v1", "volumes", id, "attach"] => {
            let v = crate::mgmt::api::volumes::volume_key(state, id).await.ok()?;
            Some(super::creators::volume(&v.0))
        }
        ["", "api", "v1", "synonyms", ns, name] => Some(super::creators::synonym(ns, name)),
        ["", "api", "v1", "synonyms", name] => {
            Some(super::creators::synonym(crate::volume::synonym::DEFAULT_NAMESPACE, name))
        }
        ["", "api", "v1", "boothost", name] => Some(super::creators::host(name)),
        _ => None,
    }
}

/// A boot-chain attestation read by something other than the node's own
/// tokens (#216): a Kubernetes bearer whose SubjectAccessReview allows `get`
/// on `storage.storm.io` `boothost` `{host}`.
async fn attestation_reader(
    state: &AppState,
    presented: Option<&str>,
    host: &str,
    path: &str,
    req: Request,
    next: Next,
) -> Response {
    let Some(bearer) = presented else {
        crate::serve::api::note_unauthorized(&format!("GET {path}"));
        return unauthorized(path, crate::serve::api::MISSING_TOKEN);
    };
    let Some(kube) = state.kube_auth.as_ref() else {
        crate::serve::api::note_unauthorized(&format!(
            "GET {path}: not a token of this node, and no Kubernetes bearer is reviewed here"
        ));
        return unauthorized(path, crate::serve::api::MISSING_TOKEN);
    };
    use super::kubeauth::Review;
    match kube.review(bearer, "boothost", "get", Some(host)).await {
        Review::Allowed(u) => {
            tracing::info!(host, who = %u.username, "boot-chain attestation read");
            next.run(req).await
        }
        Review::Denied(u, why) => refused(
            path,
            StatusCode::FORBIDDEN,
            &format!("{} may not get storage.storm.io boothost {host}: {why}", u.username),
        ),
        Review::Unauthenticated(why) => {
            refused(path, StatusCode::UNAUTHORIZED, &format!("the bearer is not a valid token: {why}"))
        }
        Review::Unavailable(why) => refused(
            path,
            StatusCode::SERVICE_UNAVAILABLE,
            &format!("cannot review the bearer with {}: {why}", kube.api_url()),
        ),
    }
}

/// Whether deleting this volume is destructive (#274, owner's B): a sealed
/// volume (a golden, a blank, a snapshot), or a template's. An unsealed
/// volume that is no template is the node token's to delete; an unknown id is
/// too (the delete answers 404). The path's key is resolved as the delete
/// handler resolves it (a UUID, a name within `?namespace=`, a synonym), so a
/// sealed golden named by its name or a synonym is the admin's as by its id
/// (finding 78ed70cc2493). A key that names no one volume is answered 404 or
/// 409 by the handler, which deletes nothing.
async fn volume_delete_is_destructive(state: &Arc<AppState>, id: &str, query: Option<&str>) -> bool {
    let ns = query
        .and_then(|q| q.split('&').find_map(|kv| kv.strip_prefix("namespace=")))
        .filter(|n| !n.is_empty())
        .map(str::to_string);
    let Ok(vid) = crate::mgmt::api::volumes::volume_key_in(state, id, ns).await else { return false };
    let vm = state.volume_manager.lock().await;
    vm.is_sealed(&vid) || vm.is_template(&vid)
}

/// A refusal in the envelope the surface being called uses.
fn refused(path: &str, code: StatusCode, msg: &str) -> Response {
    let v1 = path == "/v1" || path.starts_with("/v1/");
    let body = if v1 {
        json!({ "code": if code == StatusCode::FORBIDDEN { "forbidden" } else { "unauthorized" }, "message": msg })
    } else {
        json!({ "error": msg, "code": code.as_u16() })
    };
    // A review that could not be had is retried (#749): an own apiserver
    // still starting answers within seconds.
    if code == StatusCode::SERVICE_UNAVAILABLE {
        return (code, [(axum::http::header::RETRY_AFTER, "10")], Json(body)).into_response();
    }
    (code, Json(body)).into_response()
}

/// A 401 in the envelope the surface being called uses. `/v1` is a contract
/// with `{code, message}` and CSI reads `code`; everything else answers
/// `{error, code}`.
fn unauthorized(path: &str, msg: &str) -> Response {
    let v1 = path == "/v1" || path.starts_with("/v1/");
    let body = if v1 {
        json!({ "code": "unauthorized", "message": msg })
    } else {
        json!({ "error": msg, "code": 401 })
    };
    (StatusCode::UNAUTHORIZED, Json(body)).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg() -> ManagementConfig {
        ManagementConfig::default()
    }

    #[test]
    fn minted_tokens_are_long_and_unique() {
        let a = mint();
        let b = mint();
        assert_eq!(a.len(), 64);
        assert_ne!(a, b);
        assert!(a.chars().all(|c| c.is_ascii_hexdigit()));
    }

    /// Unset means required (#107): a node with somewhere to keep a token
    /// mints one, and keeps it.
    #[test]
    fn closed_by_default() {
        let dir = tempfile::tempdir().unwrap();
        let mut m = cfg();
        m.data_dir = Some(dir.path().to_string_lossy().to_string());
        assert_eq!(m.require_auth, None);
        let r = resolve(&m).unwrap();
        assert_eq!(r.source, Source::Minted(dir.path().join("api_token")));
        assert!(r.source.enforced());
        assert!(r.auth.api_token.is_some());
        assert_eq!(resolve(&m).unwrap().auth.api_token, r.auth.api_token, "kept, not re-minted");
    }

    /// With nowhere to keep a token, the default still closes — with one only
    /// this process holds — rather than failing startup or falling open.
    #[test]
    fn closed_by_default_even_with_nowhere_to_keep_a_token() {
        let mut m = cfg();
        m.data_dir = None;
        m.token_file = Some("/proc/stormblock/api_token".into());
        let r = resolve(&m).unwrap();
        assert_eq!(r.source, Source::Ephemeral);
        assert!(r.source.enforced());
        assert!(r.auth.api_token.is_some());
    }

    #[test]
    fn configured_token_is_enforced() {
        let mut m = cfg();
        m.api_token = Some("sekrit".into());
        let r = resolve(&m).unwrap();
        assert_eq!(r.source, Source::Config);
        assert_eq!(r.auth.api_token.as_deref(), Some("sekrit"));
    }

    #[test]
    fn require_auth_mints_and_keeps_the_token() {
        let dir = tempfile::tempdir().unwrap();
        let mut m = cfg();
        m.data_dir = Some(dir.path().to_string_lossy().to_string());
        m.require_auth = Some(true);

        let first = resolve(&m).unwrap();
        let path = dir.path().join("api_token");
        assert_eq!(first.source, Source::Minted(path.clone()));
        let token = first.auth.api_token.clone().unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap().trim(), token);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600, "token file must not be readable by anyone else");
        }

        // A restart reads it back rather than minting a second one: a token
        // that changes every boot is one nothing else on the node can hold.
        let second = resolve(&m).unwrap();
        assert_eq!(second.source, Source::File(path));
        assert_eq!(second.auth.api_token, Some(token));
    }

    #[test]
    fn require_auth_with_nowhere_to_write_fails_startup() {
        let mut m = cfg();
        m.data_dir = None;
        m.token_file = Some("/proc/stormblock/api_token".into());
        m.require_auth = Some(true);
        assert!(resolve(&m).is_err(), "must not fall back to open");
    }

    #[test]
    fn explicitly_disabled_drops_even_a_configured_token() {
        let mut m = cfg();
        m.api_token = Some("sekrit".into());
        m.admin_token = Some("root".into());
        m.require_auth = Some(false);
        let r = resolve(&m).unwrap();
        assert_eq!(r.source, Source::Disabled);
        assert!(r.auth.api_token.is_none());
        assert!(r.auth.admin_token.is_none());
    }

    /// An admin token with no ordinary one no longer leaves the node open:
    /// the default mints the ordinary token beside it, and the admin token
    /// then guards the destructive verbs as it would anywhere (#107).
    #[test]
    fn an_admin_token_alone_sits_beside_a_minted_one() {
        let mut m = cfg();
        m.data_dir = None;
        m.token_file = Some("/proc/stormblock/api_token".into());
        m.admin_token = Some("root".into());
        let r = resolve(&m).unwrap();
        assert_eq!(r.source, Source::Ephemeral);
        assert!(r.auth.api_token.is_some());
        assert_eq!(r.auth.admin_token.as_deref(), Some("root"));
        assert!(r.admin);
    }

    /// Only an explicit `require_auth = false` drops an admin token, because
    /// only then is nothing enforced for it to sit beside.
    #[test]
    fn an_admin_token_on_an_open_node_guards_nothing_and_is_dropped() {
        let mut m = cfg();
        m.require_auth = Some(false);
        m.admin_token = Some("root".into());
        let r = resolve(&m).unwrap();
        assert_eq!(r.source, Source::Disabled);
        assert!(r.auth.admin_token.is_none());
        assert!(!r.admin);
    }

    #[test]
    fn admin_token_covers_destructive_verbs_only() {
        let mut m = cfg();
        m.api_token = Some("read".into());
        m.admin_token = Some("root".into());
        let r = resolve(&m).unwrap();
        assert!(r.admin);
        let get = axum::http::Method::GET;
        let del = axum::http::Method::DELETE;
        let d = |method: &axum::http::Method, tok: Option<&str>| {
            crate::serve::api::decide(&r.auth, method, "/api/v1/volumes/x", None, tok)
        };
        assert!(d(&get, Some("read")).is_ok());
        assert!(d(&del, Some("read")).is_err());
        assert!(d(&del, Some("root")).is_ok());
    }
    #[test]
    fn a_local_token_is_only_for_a_local_engine() {
        let dir = tempfile::tempdir().unwrap();
        let f = dir.path().join("api_token");
        std::fs::write(&f, "localsecret\n").unwrap();
        std::env::set_var("STORMBLOCK_TOKEN_FILE", &f);
        if fleet_token().is_none() {
            assert_eq!(token_for("http://127.0.0.1:9090").as_deref(), Some("localsecret"));
            assert_eq!(token_for("localhost:9090").as_deref(), Some("localsecret"));
            assert_eq!(token_for("http://[::1]:9090/api").as_deref(), Some("localsecret"));
            assert_eq!(token_for("http://forge.g8.lo:9090"), None, "never sent to a peer");
        }
        std::env::remove_var("STORMBLOCK_TOKEN_FILE");
    }
}
