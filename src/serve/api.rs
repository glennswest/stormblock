//! The mk management surface: `/mk/v1`, plus the bearer-auth gate that now
//! covers the *whole* management port.
//!
//! Authentication (issue #6). The engine's own router only guards `/v1`;
//! `/api/v1/{drives,arrays,volumes,exports,slabs,luns}` has no auth at all,
//! and this profile deliberately binds the container IP so sbregistry and
//! mkube can reach it. That left every volume behind a container rootfs or a
//! PVC creatable, snapshottable and deletable by anything on the bridge. mk
//! therefore composes the engine's routers itself instead of calling
//! `start_management_server`, and wraps the lot in one bearer gate — with an
//! optional second token required for the destructive verbs.
//!
//! Everything else here is the consumer-facing half of issues #2, #3, #4 and
//! #7: exact attach parameters, trim and readiness. Filesystem templates
//! moved into the engine in stormblock v8.1.0 and are served on this same
//! port at `/api/v1/fstemplates`, behind this same gate.

use crate::mgmt::nvme_creds::Want;
use std::collections::HashMap;
use std::sync::Arc;

use axum::{
    body::Body,
    extract::{DefaultBodyLimit, Path, Query, Request, State},
    http::{
        header::{AUTHORIZATION, CONTENT_TYPE},
        HeaderValue, Method, StatusCode,
    },
    middleware::Next,
    response::{IntoResponse, Response},
    routing::{delete, get, post},
    Json, Router,
};
use futures_util::{StreamExt, TryStreamExt};
use serde::Deserialize;
use serde_json::{json, Value};
use uuid::Uuid;

use crate::drive::BlockDevice;
use crate::mgmt::{ExportEntry, ExportProtocol, ExportStatus};
use crate::fs::template::{self, CloneSpec};
use crate::volume::{VolumeId, DEFAULT_EXTENT_SIZE};

use super::ctx::ServeContext;
use super::netstat;
use super::tarfs;
use super::trim;
use super::wiring::{WireProto, WireState};

// ---------------------------------------------------------------------------
// Errors
// ---------------------------------------------------------------------------

/// `Debug` so a test may `.unwrap()` an `MkResult`. Without it every
/// `parse_protocol(...).unwrap()` in the test module fails to compile — which
/// is exactly what happened to the tests added in v0.3.0, a version that was
/// tagged but never built.
#[derive(Debug)]
pub struct MkError(StatusCode, String);

impl MkError {
    fn bad(msg: impl Into<String>) -> Self {
        MkError(StatusCode::BAD_REQUEST, msg.into())
    }
    fn not_found(msg: impl Into<String>) -> Self {
        MkError(StatusCode::NOT_FOUND, msg.into())
    }
    fn conflict(msg: impl Into<String>) -> Self {
        MkError(StatusCode::CONFLICT, msg.into())
    }
    fn internal(msg: impl Into<String>) -> Self {
        MkError(StatusCode::INTERNAL_SERVER_ERROR, msg.into())
    }
}

impl IntoResponse for MkError {
    fn into_response(self) -> Response {
        (self.0, Json(json!({ "error": self.1, "code": self.0.as_u16() }))).into_response()
    }
}

impl From<anyhow::Error> for MkError {
    fn from(e: anyhow::Error) -> Self {
        MkError::internal(e.to_string())
    }
}

type MkResult = Result<Response, MkError>;

fn ok(v: Value) -> MkResult {
    Ok(Json(v).into_response())
}

// ---------------------------------------------------------------------------
// Auth
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct AuthConfig {
    /// Accepted for everything. `None` means authentication is disabled
    /// (`[management] require_auth = false`).
    pub api_token: Option<String>,
    /// When set, destructive verbs require THIS token; the api token is not
    /// enough. When unset, the api token covers them.
    pub admin_token: Option<String>,
    /// `admin_gate = "audit"` (#274): the api token still covers destructive
    /// verbs, and the engine logs each such call as one `enforce` refuses.
    pub audit_only: bool,
}

/// Endpoints reachable without a token: liveness, readiness and telemetry, so
/// a supervisor probe never needs a credential.
///
/// `/api/v1/health` is here for a reason that is not convenience. It is the
/// question "is the thing at this address an appliance at all", and an
/// initramfs asks it of every candidate address DHCP gave it *before* it has
/// any credential — a 401 there is indistinguishable from "not an appliance"
/// and drops the node to a shell. It answers a constant: name, version, and
/// whether authentication is on. Nothing about this node's volumes.
///
/// `/metrics` is deliberately *not* here, and that predates #107: a scrape
/// names this node's volumes and says how full it is, which is a read of the
/// node's state rather than a question about whether it is alive. A scraper
/// presents the token like any other client.
/// What a node forge enrolled may read with its certificate alone (#383,
/// the owner's decision on it): a sealed volume's content and a release's
/// manifest, by GET. Nothing it could change, nothing that names another
/// node's state.
pub fn forge_node_read(method: &Method, path: &str) -> bool {
    if method != Method::GET {
        return false;
    }
    let seg: Vec<&str> = path.trim_end_matches('/').split('/').collect();
    matches!(seg.as_slice(), ["", "api", "v1", "volumes", _, "content"] | ["", "api", "v1", "releases", _, "manifest"])
}

fn is_public(path: &str) -> bool {
    matches!(
        path,
        "/serve/v1/ready"
            | "/serve/v1/health"
            | "/mk/v1/ready"
            | "/mk/v1/health"
            | "/api/v1/health"
            // Which build this is (#466): the version and the commit, both
            // already on health.
            | "/api/v1/version"
            // What the engine is doing when its API stops answering (#269):
            // read-only, no volume data, asked by a supervisor that holds
            // no node token.
            | "/debug/stalls"
            | "/debug/locks"
            // The install's page and record (#616; owner: "on host"): drive
            // models, serials, progress and the install's console lines,
            // what health's `storage_layout` already shows openly. GET only:
            // nothing else is routed there.
            | "/"
            | "/install"
            | "/api/v1/install/progress"
    )
}

/// What a machine may ask of this API with no credential: claim its own boot
/// image, `POST /api/v1/synonyms/boothost/<tag>/claim` (#107); read its boot
/// intent, `GET …/boothost/<tag>/intent`; report an install finished,
/// `POST …/boothost/<tag>/installed` (#148); read its pending command and
/// report it done, `GET …/<tag>/command`, `POST …/<tag>/command/done`
/// (#494: the done can only clear the command it names).
///
/// Firmware has nowhere to keep a token, and neither has a node's engine for
/// the appliance it booted from, so these are open — and made safe by what
/// they cannot do rather than by who calls them. The claim takes no options
/// and only ever hands tag X a fresh clone of X's own sealed golden
/// (`mgmt::api::synonyms::claim_boothost`); the intent read answers one word
/// about the tag asked; the install report can only lower `install` to
/// `local`, and only for the clone a claim handed out under it. Matched
/// exactly: one method each, one namespace, one path segment for the tag, so
/// `boothost/<tag>` itself — the re-point that decides what a machine boots —
/// and the intent's `PUT` stay guarded.
pub fn is_boot_claim(method: &Method, path: &str) -> bool {
    let verb = match *method {
        Method::POST => ["/claim", "/installed", "/command/done"].as_slice(),
        Method::GET => ["/intent", "/command"].as_slice(),
        _ => return false,
    };
    let Some(rest) = path.strip_prefix("/api/v1/synonyms/boothost/") else {
        return false;
    };
    verb.iter()
        .filter_map(|v| rest.strip_suffix(v))
        .any(|tag| !tag.is_empty() && !tag.contains('/') && tag != "." && tag != "..")
}

/// Verbs that can destroy data. Everything that deletes, plus the ones that
/// mutate irreversibly: applying a trim, sealing a template, collecting
/// extents.
///
/// The two reclaim endpoints spell their preview mode oppositely, so each is
/// read on its own terms: mk's `trim` reports unless `apply` is given, while
/// the engine's `POST /api/v1/slabs/gc` frees unless `dry_run` is given. Both
/// are classified by what the request will actually *do*.
fn is_destructive(method: &Method, path: &str, query: Option<&str>) -> bool {
    if *method == Method::DELETE {
        return true;
    }
    if path.ends_with("/seal") {
        return true;
    }
    if *method == Method::PUT && path.starts_with("/api/v1/volumes/") && path.trim_end_matches('/').ends_with("/secret") {
        // Marking a volume secret is one way and takes away every copy of
        // it (#74): the admin's.
        return true;
    }
    if path.starts_with("/api/v1/synonyms/boothost/") && path.trim_end_matches('/').ends_with("/install-config") {
        // A machine's install-config carries its secrets (#459): every verb,
        // the read included, is the admin's.
        return true;
    }
    if *method == Method::PUT && path.starts_with("/api/v1/synonyms/boothost/") && path.trim_end_matches('/').ends_with("/command") {
        // A machine's next command (#494): `install` and `format` among
        // them, done by firmware that trusts what it is told once signed.
        return true;
    }
    if *method == Method::PUT && path.starts_with("/api/v1/synonyms/boothost/") && path.ends_with("/intent") {
        // `install` takes the machine's disk whatever it carries — the
        // node's identity included (#148).
        return true;
    }
    if *method == Method::PUT && path.trim_end_matches('/') == "/api/v1/forge" {
        // Makes this node its site's forge: an NVMe/TCP target serving
        // goldens and boot clones to other machines, `allow_any_host`
        // included (#272).
        return true;
    }
    if *method == Method::POST && path.ends_with("/tar") {
        // `POST /mk/v1/volumes/{id}/tar` unpacks an archive straight into a
        // volume's filesystem — it overwrites whatever an entry's path already
        // names, and with `whiteouts=true` it *deletes* by design. `GET` on the
        // same path only reads the tree out and stays on the ordinary token.
        return true;
    }
    if *method == Method::POST && path.ends_with("/files") {
        // The engine's `POST /api/v1/volumes/{id}/files` writes into a
        // volume's filesystem in userspace — no mount, no loop device, no
        // export, so none of the guards that normally stand between a caller
        // and a filesystem's contents apply. A file already at that path is
        // replaced. `GET` on the same path reads a file or lists a directory
        // and stays on the ordinary token.
        return true;
    }
    let q = query.unwrap_or("");
    let has = |key: &str| {
        q.split('&').any(|kv| kv == key || kv.starts_with(&format!("{key}=")))
    };
    if path.ends_with("/gc") {
        // Frees by default — only an explicit dry run is non-destructive.
        return !q.split('&').any(|kv| kv == "dry_run=true" || kv == "dry_run=1" || kv == "dry_run");
    }
    if path.ends_with("/trim") {
        // Any mention of `apply` counts: erring towards "needs the admin
        // token" is free, erring the other way discards blocks.
        return has("apply");
    }
    if path.ends_with("/fsck") {
        // The engine's `POST /api/v1/volumes/{id}/fsck` (v8.2.0) is read-only
        // until `repair=true`, which rewrites filesystem metadata in place.
        return has("repair");
    }
    false
}

/// What a request is, for who may make it (#274, owner's B).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Class {
    /// Open: probes and a machine's boot claim.
    Public,
    /// The node token covers it.
    Ordinary,
    /// Needs the admin token, or a Kubernetes bearer a SubjectAccessReview
    /// allows.
    Destructive,
    /// Deleting a volume: ordinary for a volume that is unsealed and is no
    /// template or golden, destructive otherwise. Decided by the engine,
    /// which can look the volume up.
    VolumeDelete(String),
    /// `GET /api/v1/boothost/{name}/attestation` (#216): the node or admin
    /// token, or a Kubernetes bearer a SubjectAccessReview allows `get` on
    /// `storage.storm.io` `boothost` `{name}` — so stormcert reads it with its
    /// own ServiceAccount rather than a copy of the node's token.
    Attestation(String),
}

/// The boothost a request names, when it is one of the three things a
/// machine's own host secret may do (#247): re-point that boothost (`PUT
/// /api/v1/synonyms/boothost/<tag>`), roll it back (`POST …/<tag>/rollback`),
/// or set its intent (`PUT …/<tag>/intent`; the handler allows only
/// `local`). The handlers hold the rest: a sealed volume, no URI.
pub fn host_scoped(method: &Method, path: &str) -> Option<String> {
    let seg: Vec<&str> = path.trim_end_matches('/').split('/').collect();
    if seg.len() < 6 || seg[1] != "api" || seg[2] != "v1" || seg[3] != "synonyms" || seg[4] != "boothost" {
        return None;
    }
    let tag = seg[5];
    if tag.is_empty() || tag == "." || tag == ".." {
        return None;
    }
    let ok = matches!((method, &seg[6..]), (&Method::PUT, []) | (&Method::POST, ["rollback"]) | (&Method::PUT, ["intent"]));
    ok.then(|| tag.to_string())
}

/// The host named by an attestation read, when this is one.
fn attestation_read(method: &Method, path: &str) -> Option<String> {
    if *method != Method::GET {
        return None;
    }
    let seg: Vec<&str> = path.trim_end_matches('/').split('/').collect();
    (seg.len() == 6 && seg[1] == "api" && seg[2] == "v1" && seg[3] == "boothost" && seg[5] == "attestation")
        .then(|| seg[4].to_string())
}

/// DELETEs that take nothing away: a detach, an export withdrawn, a job
/// cancelled, a pin released (#274). Everything else that deletes stays
/// destructive, as before.
fn is_detach_like(path: &str) -> bool {
    let p = path.trim_end_matches('/');
    let seg: Vec<&str> = p.split('/').collect();
    // /api/v1/blobs/{digest}, /api/v1/blobs/uploads/{id} (#732): the
    // registry's garbage collection deletes blobs as a CSI controller
    // deletes volumes, and aborts its own uploads; content-addressed, a blob
    // deleted is put again by the next push of it. The node's token, as the
    // issue asks.
    if seg.len() >= 5 && seg.len() <= 6 && seg[1] == "api" && seg[2] == "v1" && seg[3] == "blobs" {
        return seg.len() == 5 || seg[4] == "uploads";
    }
    // /api/v1/volumes/{id}/attach, /api/v1/drives/{id}/drain,
    // /api/v1/arrays/{id}/scrub
    if seg.len() == 6 && seg[1] == "api" && seg[2] == "v1" {
        return matches!((seg[3], seg[5]), ("volumes", "attach") | ("drives", "drain") | ("arrays", "scrub"));
    }
    if seg.len() == 5 && seg[1] == "api" && seg[2] == "v1" {
        // /api/v1/exports/{id}, /api/v1/luns/{id}, /api/v1/rebuilds/{id}
        return matches!(seg[3], "exports" | "luns" | "rebuilds");
    }
    // /api/v1/stormfs/pins/{id}
    if p.starts_with("/api/v1/stormfs/pins/") {
        return true;
    }
    // /serve/v1/exports/{id}, /mk/v1/exports/{id}
    if seg.len() == 5 && matches!(seg[1], "serve" | "mk") && seg[3] == "exports" {
        return true;
    }
    // /v1: the CSI contract's own volumes, snapshots and group snapshots,
    // which a CSI controller deletes as a PVC or a VolumeSnapshot goes.
    seg.len() == 4 && seg[1] == "v1" && matches!(seg[2], "volumes" | "snapshots" | "group-snapshots")
}

/// The id a volume DELETE names: `/api/v1/volumes/{id}`, `/serve/v1/volumes/{id}`.
fn volume_delete(path: &str) -> Option<String> {
    let seg: Vec<&str> = path.trim_end_matches('/').split('/').collect();
    match seg.as_slice() {
        ["", "api", "v1", "volumes", id] | ["", "serve" | "mk", "v1", "volumes", id] => Some((*id).to_string()),
        _ => None,
    }
}

/// Verbs destructive since #274 that `is_destructive` did not already name:
/// formatting a slab, building or changing an array, taking a spare, forge
/// on or off, the pallet verbs that write a partition table, an emulated
/// drive's fault.
fn is_destructive_274(method: &Method, path: &str) -> bool {
    let p = path.trim_end_matches('/');
    let seg: Vec<&str> = p.split('/').collect();
    // A task dump pauses the runtime it traces and a thread dump reads every
    // thread's kernel stack: on demand, by the admin only, never open and
    // never on a timer (#365).
    if matches!(p, "/debug/tasks" | "/debug/threads") {
        return true;
    }
    // A Replication (#656) writes volumes here from wherever its spec
    // points: making, changing or stopping one is the admin's.
    if *method != Method::GET && *method != Method::HEAD && (p == "/apis/storage.storm.io/v1/replications" || p.starts_with("/apis/storage.storm.io/v1/replications/")) {
        return true;
    }
    // A Volume patched on the kube surface (#709, finding d893aaefa0ff): its
    // spec seals, unseals (a golden opened again) or makes a volume
    // writable, as the REST `…/seal` and `PATCH /api/v1/volumes/{id}` do,
    // and those are the admin's. Every patch of a Volume here, then, as the
    // REST PATCH is. (A spec changed on the cluster's apiserver reaches the
    // engine through `kube_publish`, behind the apiserver's own RBAC.)
    if *method == Method::PATCH && seg.len() >= 6 && seg[1] == "apis" && seg[2] == "storage.storm.io" && seg[4] == "volumes" {
        return true;
    }
    // A host's NVMe/TCP keys, made (and answered) or taken away (#822).
    if *method != Method::GET && *method != Method::HEAD && (p == "/api/v1/nvme-hosts" || p.starts_with("/api/v1/nvme-hosts/")) {
        return true;
    }
    // Minting a backup credential (#693): a bearer that writes this store.
    // (Revoking is a DELETE, the admin's already.)
    if *method == Method::POST && p == "/api/v1/backup-credentials" {
        return true;
    }
    if *method == Method::POST {
        // A golden from a VM's disk, and a ticket to pull it (#143).
        if p == "/api/v1/goldens" || (seg.len() == 6 && seg[3] == "goldens" && seg[5] == "ticket") {
            return true;
        }
        if matches!(p, "/api/v1/slabs" | "/api/v1/arrays" | "/api/v1/spares") {
            return true;
        }
        // A ship sends a snapshot's bytes to another engine (#400), as a
        // live mirror does (#295).
        if seg.len() == 5 && seg[1] == "v1" && seg[2] == "snapshots" && seg[4] == "ship" {
            return true;
        }
        // A live mirror sends a volume's bytes to another engine (#295).
        if seg.len() == 6 && seg[3] == "volumes" && seg[5] == "mirror" {
            return true;
        }
        // Handing an array to another engine (#296), or growing it into its
        // members (#318: it zeroes their new room and rewrites superblocks).
        if seg.len() == 6 && seg[3] == "arrays" && (seg[5] == "release" || seg[5] == "grow") {
            return true;
        }
        if seg.len() >= 6 && seg[3] == "arrays" && seg[5] == "members" {
            // add a member; `{m}/fail`, `{m}/replace`
            return seg.len() == 6 || matches!(seg.last(), Some(&"fail") | Some(&"replace"));
        }
        // Moving the system to another drive (#350): what the node boots from.
        if p == "/api/v1/system/move" {
            return true;
        }
        if matches!(p, "/api/v1/pallets/gpt" | "/api/v1/pallets/convert" | "/api/v1/pallets/prune" | "/api/v1/pallets/adopt") {
            return true;
        }
        // Deleting what an install set aside to roll back with (#565).
        if p == "/api/v1/rollback/prune" {
            return true;
        }
        // An image build or conversion writes a file, or an attached
        // device, as the engine's own user (#393): the admin's, like a
        // partition table.
        if matches!(p, "/api/v1/images/build" | "/api/v1/images/convert") {
            return true;
        }
        if seg.len() == 6 && seg[3] == "drives" && matches!(seg[5], "emulate" | "format") {
            return true;
        }
        // A metadata migration (#158): older engines cannot open it after.
        if seg.len() == 6 && seg[3] == "slabs" && seg[5] == "upgrade" {
            return true;
        }
        // A scrub's repairs an operator asks for (#160): a chosen leg written
        // over an extent's others, or parity rewritten from the data.
        if seg.len() == 7 && seg[3] == "volumes" && seg[5] == "scrub" && matches!(seg[6], "repair" | "repair-parity") {
            return true;
        }
    }
    // A volume's rename (#219): tools that go by name follow it or break.
    if *method == Method::PATCH && seg.len() == 5 && seg[1] == "api" && seg[2] == "v1" && seg[3] == "volumes" {
        return true;
    }
    if matches!(*method, Method::PUT | Method::DELETE) && p == "/api/v1/forge" {
        return true;
    }
    // Back to the node's default forge (#290): turns it on, as a PUT does.
    if *method == Method::POST && p == "/api/v1/forge/default" {
        return true;
    }
    // A release erase (#291): everything the node holds for its cluster,
    // erased at the next boot.
    if matches!(*method, Method::POST | Method::DELETE) && p == "/api/v1/release" {
        return true;
    }
    // The erase word (#788, #791): stormcert-data laid again empty at the
    // next boot.
    if matches!(*method, Method::PUT | Method::DELETE) && p == "/api/v1/erase-word" {
        return true;
    }
    // Forge's CA and bootstrap token, which every node that boots from it is
    // handed (#381): set by forge's stormcert, never by a node.
    if matches!(*method, Method::PUT | Method::DELETE) && p == "/api/v1/forge/trust" {
        return true;
    }
    // Staging, activating or rolling back a release on this node (#122): it
    // rewrites what the node boots.
    if seg.len() >= 4 && seg[3] == "releases" {
        let stage = seg.len() == 6 && matches!(seg[5], "stage" | "activate") && *method != Method::GET;
        let rollback = seg.len() == 5 && seg[4] == "rollback" && *method == Method::POST;
        if stage || rollback {
            return true;
        }
    }
    // stormdist (#442): a restore writes and publishes goldens; roots and
    // catalogues are what a backup keeps.
    if *method != Method::GET && *method != Method::HEAD && (p == "/api/v1/stormdist" || p.starts_with("/api/v1/stormdist/")) {
        return true;
    }
    // A host record's removal (#416): its creator (#422, `mgmt::auth`) or
    // the admin.
    if *method == Method::DELETE && seg.len() == 5 && seg[1] == "api" && seg[2] == "v1" && seg[3] == "boothost" {
        return true;
    }
    // A namespace's quota (#408): what a family may make on this node.
    if *method == Method::PUT && seg.len() == 6 && seg[3] == "namespaces" && seg[5] == "quota" {
        return true;
    }
    // A machine's TPM mark (#216): `none` downgrades its attestation.
    if matches!(*method, Method::PUT | Method::DELETE) && seg.len() == 6 && seg[3] == "boothost" && seg[5] == "tpm" {
        return true;
    }
    // An action on a card's drive row (#611): a format, a spin-down, a
    // self-test on a drive that may carry the node's data.
    if *method == Method::POST && seg.len() == 7 && seg[3] == "storage" && seg[4] == "hba" && seg[6] == "action" {
        return true;
    }
    // A raw SCSI command (#612): read-only by its allowlist, still the
    // admin's.
    if *method == Method::POST && seg.len() == 7 && seg[3] == "storage" && seg[4] == "hba" && seg[6] == "scsi" {
        return true;
    }
    // The write-test matrix (#627): it overwrites two blocks of the drive.
    if *method == Method::POST && seg.len() == 7 && seg[3] == "storage" && seg[4] == "hba" && seg[6] == "write-test" {
        return true;
    }
    // A join of an offered drive to the layout (#599): it is formatted and
    // laid.
    if *method == Method::POST && seg.len() == 7 && seg[3] == "storage" && seg[4] == "candidates" && seg[6] == "join" {
        return true;
    }
    // The runtime format and the firmware download (#621): a drive's or a
    // shelf's every byte, a drive's microcode.
    if *method == Method::POST && seg.len() == 7 && seg[3] == "storage" && matches!(seg[4], "hba" | "enclosures") && matches!(seg[6], "format" | "firmware") {
        return true;
    }
    false
}

const CONTAINER_STORAGE: &str = "/api/v1/container-storage";

/// Classify a request (#274). See [`Class`].
pub fn classify(method: &Method, path: &str, query: Option<&str>) -> Class {
    // A recovery can leave the apiserver down. Expose only this verdict,
    // never the word or a write verb, without a bearer review (#821).
    if *method == Method::GET && path == "/api/v1/erase-word/last" {
        return Class::Public;
    }
    if is_public(path) || is_boot_claim(method, path) || is_golden_content(method, path) {
        return Class::Public;
    }
    // Container storage (#877): a runtime seals, writes and deletes the roots,
    // layers and images it made there with the node's token, as the registry
    // deletes its blobs. It reaches no volume the surface did not make.
    if path == CONTAINER_STORAGE || path.strip_prefix(CONTAINER_STORAGE).is_some_and(|r| r.starts_with('/')) {
        return Class::Ordinary;
    }
    if *method == Method::DELETE {
        if let Some(id) = volume_delete(path) {
            return Class::VolumeDelete(id);
        }
        if is_detach_like(path) {
            return Class::Ordinary;
        }
    }
    if is_destructive(method, path, query) || is_destructive_274(method, path) || is_ui_change(method, path) {
        return Class::Destructive;
    }
    if let Some(host) = attestation_read(method, path) {
        return Class::Attestation(host);
    }
    Class::Ordinary
}

/// A change made through the web UI (feature `ui`, #166): its forms create
/// and delete arrays, volumes, exports and cluster members, so every one of
/// them is held to the admin gate (#274), never only the node token. Its
/// pages (GET) are ordinary reads.
fn is_ui_change(method: &Method, path: &str) -> bool {
    (path == "/ui" || path.starts_with("/ui/")) && *method != Method::GET && *method != Method::HEAD
}

/// `GET /api/v1/goldens/{name}/content`: open to the request, guarded by the
/// ticket its handler checks (#143). Forge pulls a golden with it and holds
/// no credential for this node; a ticket reads one sealed golden, until it
/// expires.
fn is_golden_content(method: &Method, path: &str) -> bool {
    if *method != Method::GET && *method != Method::HEAD {
        return false;
    }
    let seg: Vec<&str> = path.trim_end_matches('/').split('/').collect();
    matches!(seg.as_slice(), ["", "api", "v1", "goldens", n, "content"] if !n.is_empty())
}

/// The `storage.storm.io` resource and name a SubjectAccessReview asks about:
/// the first path segment after `api/v1/` (or the serving surface's, `/v1/`,
/// or the kube surface's `apis/storage.storm.io/v1/`), and the next one.
fn review_target(path: &str) -> (String, Option<String>) {
    let p = path.trim_end_matches('/');
    let rest = p
        .strip_prefix("/api/v1/")
        .or_else(|| p.strip_prefix("/apis/storage.storm.io/v1/"))
        .or_else(|| p.strip_prefix("/serve/v1/"))
        .or_else(|| p.strip_prefix("/mk/v1/"))
        .or_else(|| p.strip_prefix("/v1/"))
        .unwrap_or(p.trim_start_matches('/'));
    let mut parts = rest.split('/');
    let resource = parts.next().unwrap_or("").to_string();
    let name = parts.next().filter(|n| !n.is_empty()).map(str::to_string);
    (resource, name)
}

/// The verb a **destructive** call is reviewed with (#382): `destroy`, which
/// no role holds but one granted all of `storage.storm.io` (stormcos's
/// `storage-admin`, `*`). So a role that may create, update, delete its own
/// volumes or clone can never reach a format, a sealed golden's delete or a
/// forge switch. One exception, owner's #143: making a golden from a VM's
/// disk and a ticket for it are reviewed as `create` on `goldens`, the one
/// permission a golden builder's ServiceAccount holds; neither destroys
/// anything.
///
/// A second exception, #555: giving forge its trust is reviewed as
/// [`SET_TRUST`] on `forge`, so forge's stormcert can do that and neither turn
/// forge off nor take the trust away.
pub const DESTROY: &str = "destroy";

/// The verb `PUT /api/v1/forge/trust` is reviewed with (#555). Not `update`:
/// `storage-user` holds `update` on all of `storage.storm.io`, and this sets
/// the CA and the bootstrap token every booting node is handed. Only
/// `storage-admin` (`*`) and a role that names this verb hold it.
pub const SET_TRUST: &str = "settrust";

/// The resource, verb and name a destructive call is reviewed with (#274,
/// #382).
pub fn review_attributes(method: &Method, path: &str) -> (String, String, Option<String>) {
    let (resource, name) = review_target(path);
    let verb = if resource == "goldens" && *method == Method::POST {
        "create"
    } else if *method == Method::PUT && path.trim_end_matches('/') == "/api/v1/forge/trust" {
        SET_TRUST
    } else {
        DESTROY
    };
    (resource, verb.to_string(), name)
}

/// The resource, verb and name an **ordinary** call is reviewed with, for a
/// Kubernetes bearer (#382): `get` for a read of an item, `list` of a
/// collection, `watch` with `?watch`; `create` for a POST to a collection,
/// `delete` for a DELETE (a detach, a volume that is no golden), `update`
/// otherwise.
pub fn ordinary_review_attributes(method: &Method, path: &str, query: Option<&str>) -> (String, String, Option<String>) {
    let (resource, name) = review_target(path);
    let watch = query.is_some_and(|q| q.split('&').any(|kv| matches!(kv, "watch" | "watch=1" | "watch=true")));
    let verb = match *method {
        Method::GET | Method::HEAD if watch => "watch",
        Method::GET | Method::HEAD if name.is_some() => "get",
        Method::GET | Method::HEAD => "list",
        Method::POST if name.is_none() => "create",
        Method::DELETE => "delete",
        _ => "update",
    };
    (resource, verb.to_string(), name)
}

fn bearer(req: &Request) -> Option<&str> {
    req.headers().get(AUTHORIZATION)?.to_str().ok()?.strip_prefix("Bearer ")
}

/// Why a request was refused. One sentence, because it is the whole body a
/// caller gets: saying which token is wanted is not a leak — the token itself
/// is the secret, not its existence.
pub const MISSING_TOKEN: &str = "missing or invalid bearer token";
pub const NEEDS_ADMIN: &str = "admin token required for destructive operations";

/// The decision, on its own, so every surface answers the same way.
///
/// Separate from the middleware because there are two of them — this one, and
/// the engine-wide layer in `mgmt::auth` that covers `/api/v1`, `/v1` and the
/// kube surface. Two implementations of "may this caller do this" drift, and
/// the drift is not visible until something that should have been refused was
/// not.
///
/// `Ok(())` means let it through. `Err(msg)` is the message to return with a
/// 401.
pub fn decide(
    auth: &AuthConfig,
    method: &Method,
    path: &str,
    query: Option<&str>,
    presented: Option<&str>,
) -> Result<(), &'static str> {
    let Some(expected) = auth.api_token.as_deref() else {
        return Ok(()); // explicit insecure mode
    };
    // The serving layer on its own has no volume to look up: a volume delete
    // is destructive here. The engine's layer (`mgmt::auth`) decides it.
    let destructive = match classify(method, path, query) {
        Class::Public => return Ok(()),
        Class::Ordinary | Class::Attestation(_) => false,
        Class::Destructive | Class::VolumeDelete(_) => true,
    };
    // Audit mode: the api token covers a destructive verb too, for now.
    let destructive = destructive && !auth.audit_only;
    let accepted: Vec<&str> = match (&auth.admin_token, destructive) {
        // A distinct admin token, on a destructive verb: only that token.
        (Some(admin), true) => vec![admin.as_str()],
        (Some(admin), false) => vec![expected, admin.as_str()],
        (None, _) => vec![expected],
    };

    match presented {
        Some(t) if accepted.contains(&t) => Ok(()),
        _ if destructive && auth.admin_token.is_some() => Err(NEEDS_ADMIN),
        _ => Err(MISSING_TOKEN),
    }
}

/// One warning a minute for refused requests (#243).
///
/// stormstorage polling without its token put `unauthorized GET …` on every
/// console every 15 s. The first refusal in a minute is said; the rest are
/// counted, and the count is said with the first refusal of the next minute
/// ("N more … in the last 60s, the last …"). Each one is in the record at
/// DEBUG.
pub struct RefusalLimiter {
    window: std::time::Duration,
    started: Option<std::time::Instant>,
    counted: u64,
    last: String,
}

impl RefusalLimiter {
    pub const fn new(window: std::time::Duration) -> Self {
        RefusalLimiter { window, started: None, counted: 0, last: String::new() }
    }

    /// A refusal of `what` at `now`: the lines to warn.
    pub fn note(&mut self, now: std::time::Instant, what: &str) -> Vec<String> {
        match self.started {
            Some(t) if now.duration_since(t) < self.window => {
                self.counted += 1;
                self.last = what.to_string();
                Vec::new()
            }
            _ => {
                let mut out = Vec::new();
                if self.counted > 0 {
                    out.push(format!(
                        "{} more unauthorized request(s) in the last {}s, the last {}",
                        self.counted,
                        self.window.as_secs(),
                        self.last
                    ));
                }
                out.push(format!("unauthorized {what}"));
                self.started = Some(now);
                self.counted = 0;
                out
            }
        }
    }
}

/// Say a refused request, at most once a minute (see [`RefusalLimiter`]).
pub fn note_unauthorized(what: &str) {
    static LIMITER: std::sync::Mutex<RefusalLimiter> =
        std::sync::Mutex::new(RefusalLimiter::new(std::time::Duration::from_secs(60)));
    tracing::debug!("unauthorized {what}");
    let lines = LIMITER.lock().unwrap_or_else(|e| e.into_inner()).note(std::time::Instant::now(), what);
    for l in lines {
        tracing::warn!("{l}");
    }
}

pub async fn require_token(
    State(auth): State<Arc<AuthConfig>>,
    req: Request,
    next: Next,
) -> Response {
    let path = req.uri().path().to_string();
    let presented = bearer(&req).map(|s| s.to_string());
    match decide(&auth, req.method(), &path, req.uri().query(), presented.as_deref()) {
        Ok(()) => next.run(req).await,
        Err(msg) => {
            note_unauthorized(&format!("{} {}", req.method(), path));
            (StatusCode::UNAUTHORIZED, Json(json!({ "error": msg, "code": 401 })))
                .into_response()
        }
    }
}

// ---------------------------------------------------------------------------
// Router
// ---------------------------------------------------------------------------

/// The serving API.
///
/// Mounted at `/serve/v1`. The old `/mk/v1` prefix is served alongside it and
/// is deprecated: "mk" named the RouterOS profile, and this surface is no
/// longer part of it — a stormos node serves exactly these routes. Both are
/// registered from one route table, so the two prefixes cannot drift; drop
/// the alias once mkube and sbregistry have moved.
pub fn router(ctx: Arc<ServeContext>) -> Router {
    routes(SERVE_PREFIX).merge(routes(LEGACY_PREFIX))
        .layer(axum::middleware::from_fn_with_state(ctx.clone(), publish_after_write))
        .with_state(ctx)
}

async fn publish_after_write(
    State(ctx): State<Arc<ServeContext>>,
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    let write = request.method() != axum::http::Method::GET && request.method() != axum::http::Method::HEAD;
    let response = next.run(request).await;
    if write && response.status().is_success() {
        crate::mgmt::api::volumes::queue_read_table_publish(ctx.state.clone());
    }
    response
}

/// Where the serving API lives.
pub const SERVE_PREFIX: &str = "/serve/v1";
/// The RouterOS-era prefix, kept until every consumer has moved.
pub const LEGACY_PREFIX: &str = "/mk/v1";

/// Kept for the profile that still calls it by its old name.
pub fn mk_router(ctx: Arc<ServeContext>) -> Router {
    router(ctx)
}

fn routes(p: &str) -> Router<Arc<ServeContext>> {
    Router::new()
        .route(&format!("{p}/health"), get(health))
        .route(&format!("{p}/ready"), get(ready))
        .route(&format!("{p}/status"), get(status))
        .route(&format!("{p}/exports"), get(list_exports).post(create_export))
        .route(&format!("{p}/exports/{{id}}"), get(get_export).delete(delete_export))
        .route(&format!("{p}/volumes"), get(list_volumes).post(create_volume))
        .route(&format!("{p}/volumes/{{id}}"), delete(delete_volume))
        .route(&format!("{p}/volumes/{{id}}/trim"), post(trim_volume))
        // Container layers are hundreds of megabytes and axum's default body
        // cap is 2 MiB. Nothing is buffered here — the body is consumed as a
        // stream — so the cap has no memory to protect and would only reject
        // every real layer.
        .route(
            &format!("{p}/volumes/{{id}}/tar"),
            get(pack_volume).post(unpack_volume).layer(DefaultBodyLimit::disable()),
        )
        // A pre-built filesystem image, written in as blocks. Same reason the
        // body limit goes: a golden is streamed, never buffered.
        .route(
            &format!("{p}/volumes/{{id}}/raw"),
            post(write_raw_volume).layer(DefaultBodyLimit::disable()),
        )
}

fn flag(q: &HashMap<String, String>, key: &str) -> bool {
    q.get(key).map(|v| matches!(v.as_str(), "1" | "true" | "yes" | "")).unwrap_or(false)
}

// ---------------------------------------------------------------------------
// Health, readiness, status  (issue #7)
// ---------------------------------------------------------------------------

/// Open, so it says nothing about volumes; `allow_any_host` is the node's
/// policy for exports that name no host (#212), a fact a check can read
/// without a token.
async fn health(State(ctx): State<Arc<ServeContext>>) -> Response {
    Json(json!({
        "status": "ok",
        "version": crate::version::VERSION,
        "commit": crate::version::COMMIT,
        "allow_any_host": ctx.cfg.allow_any_host,
    }))
    .into_response()
}

/// 200 only when a consumer attaching right now would get what it expects —
/// slab open, metadata restored, targets listening, every persisted export
/// wired. 503 with the list of blockers otherwise.
async fn ready(State(ctx): State<Arc<ServeContext>>) -> Response {
    let body = ctx.status.json();
    let code =
        if ctx.status.ready() { StatusCode::OK } else { StatusCode::SERVICE_UNAVAILABLE };
    (code, Json(body)).into_response()
}

async fn status(State(ctx): State<Arc<ServeContext>>) -> MkResult {
    super::reconcile::refresh_counters(&ctx).await;
    let exports: Vec<Value> = {
        let w = ctx.wiring.lock().await;
        w.exports.iter().map(|r| ctx.wiring_json(r)).collect()
    };
    // Templates are the engine's since stormblock v8.1.0 — reported here so
    // one GET still describes the whole instance, but managed through
    // `/api/v1/fstemplates` on this same port.
    let templates: Vec<Value> =
        ctx.state.fstemplates.lock().await.templates.iter().map(|t| t.json()).collect();
    let mut body = ctx.status.json();
    if let Some(obj) = body.as_object_mut() {
        obj.insert("version".into(), json!(crate::version::VERSION));
        obj.insert("commit".into(), json!(crate::version::COMMIT));
        obj.insert("advertise_addr".into(), json!(ctx.cfg.advertise_addr));
        obj.insert("default_protocol".into(), json!(WireProto::default().api_name()));
        obj.insert("shared_nqn".into(), json!(ctx.cfg.nqn));
        // Only mention the shared iSCSI target when there is one to connect to.
        if ctx.cfg.iscsi_enabled {
            obj.insert("shared_iqn".into(), json!(ctx.cfg.iqn));
        }
        obj.insert("exports".into(), json!(exports));
        obj.insert("fstemplates".into(), json!(templates));
    }
    ok(body)
}

// ---------------------------------------------------------------------------
// Exports  (issues #1, #2, #7)
// ---------------------------------------------------------------------------

async fn list_exports(State(ctx): State<Arc<ServeContext>>) -> MkResult {
    let w = ctx.wiring.lock().await;
    let items: Vec<Value> = w.exports.iter().map(|r| ctx.wiring_json(r)).collect();
    let count = items.len();
    ok(json!({ "items": items, "count": count }))
}

async fn get_export(State(ctx): State<Arc<ServeContext>>, Path(id): Path<String>) -> MkResult {
    let id = id.parse::<Uuid>().map_err(|_| MkError::bad(format!("invalid uuid {id}")))?;
    let w = ctx.wiring.lock().await;
    match w.get(&id) {
        Some(row) => ok(ctx.wiring_json(row)),
        None => Err(MkError::not_found(format!("export {id}"))),
    }
}

/// Map an API protocol name onto a transport.
///
/// **The default is NVMe-TCP**: attach is sub-second where iSCSI measures in
/// seconds, and it is the only transport this profile serves unless
/// `[serve] iscsi_enabled` is true. `nvme-tcp` is the canonical name (what
/// mkube sends and what attach blocks report); `nvmeof` is accepted as an
/// alias because wiring.json and the engine's export table persist that
/// spelling.
///
/// Asking for iSCSI while the stack is off is a 400, not a silently
/// substituted NVMe export and not a row that sits `pending` forever: the
/// caller is about to hand an initiator an IQN that will never answer.
fn parse_protocol(p: Option<&str>, iscsi_enabled: bool) -> Result<WireProto, MkError> {
    match p {
        None | Some("nvme-tcp") | Some("nvmeof") => Ok(WireProto::Nvmeof),
        Some("iscsi") if iscsi_enabled => Ok(WireProto::Iscsi),
        Some("iscsi") => Err(MkError::bad(
            "iSCSI is not served by this instance — use protocol \"nvme-tcp\" (the default), \
             or turn the legacy stack on with `[serve] iscsi_enabled = true`",
        )),
        Some(other) => Err(MkError::bad(format!(
            "unknown protocol \"{other}\" — expected \"nvme-tcp\" or \"iscsi\""
        ))),
    }
}

#[derive(Debug, Deserialize)]
struct CreateExportRequest {
    volume_id: Uuid,
    /// Export protocol: "nvme-tcp" (default) or "iscsi" (only when the legacy
    /// stack is enabled).
    #[serde(default)]
    protocol: Option<String>,
    /// Delete the volume once the export is withdrawn and drained. Set this
    /// for per-instance clones so they are actually garbage-collected.
    #[serde(default)]
    ephemeral: bool,
    /// The host this export is for (#212): its subsystem admits that NQN and
    /// no other, and discovery on its portal shows it to that host only.
    /// NVMe only.
    #[serde(default)]
    host_nqn: Option<String>,
    /// Give that host a DH-HMAC-CHAP secret, answered as `dhchap_secret`
    /// (#822).
    #[serde(default)]
    dhchap: bool,
    /// Give it a TLS PSK, answered as `tls_psk`, and refuse it in the clear.
    #[serde(default)]
    tls: bool,
}

async fn create_export(
    State(ctx): State<Arc<ServeContext>>,
    Json(req): Json<CreateExportRequest>,
) -> MkResult {
    let proto = parse_protocol(req.protocol.as_deref(), ctx.cfg.iscsi_enabled)?;
    let host = check_host(&ctx, proto, req.host_nqn.as_deref())?;
    let want = check_keys(&ctx, host.as_deref(), Want { dhchap: req.dhchap, tls: req.tls }, proto)?;
    let attach = export_volume(&ctx, req.volume_id, proto, req.ephemeral, host, want).await?;
    Ok((StatusCode::CREATED, Json(attach)).into_response())
}

/// The host an export is bound to (#212), checked before anything is made: an
/// NQN for an NVMe export; none at all when `[serve] allow_any_host = false`
/// is refused; iSCSI takes none.
fn check_host(ctx: &ServeContext, proto: WireProto, host: Option<&str>) -> Result<Option<String>, MkError> {
    let host = host.map(str::trim).filter(|h| !h.is_empty());
    match (proto, host) {
        (WireProto::Iscsi, Some(_)) => Err(MkError::bad("host_nqn is for an nvme-tcp export")),
        (WireProto::Iscsi, None) => Ok(None),
        (WireProto::Nvmeof, Some(h)) if !h.starts_with("nqn.") || h.len() > 223 => {
            Err(MkError::bad(format!("host_nqn {h:?} is not an NQN")))
        }
        (WireProto::Nvmeof, Some(h)) => Ok(Some(h.to_string())),
        (WireProto::Nvmeof, None) if !ctx.cfg.allow_any_host => Err(MkError::bad(
            "this node admits no host to an export that names none ([serve] allow_any_host = false): \
             give host_nqn",
        )),
        (WireProto::Nvmeof, None) => Ok(None),
    }
}

/// The keys an export's host is to have (#822): what the request and the
/// node ask for, checked before anything is made.
fn check_keys(ctx: &ServeContext, host: Option<&str>, want: Want, proto: WireProto) -> Result<Want, MkError> {
    if want != Want::default() && host.is_none() {
        return Err(MkError::bad("dhchap and tls are for the host an nvme-tcp export names: give host_nqn"));
    }
    if proto != WireProto::Nvmeof {
        return Ok(Want::default());
    }
    if let Some(h) = host {
        crate::mgmt::nvme_creds::check_host_nqn(h).map_err(MkError::bad)?;
    }
    crate::mgmt::nvme_creds::wanted(&ctx.state, want).map_err(MkError::conflict)
}

/// Declare an export and pin its wiring in one step, so the LUN id and portal
/// exist before the caller is told about them.
async fn export_volume(
    ctx: &Arc<ServeContext>,
    volume_id: Uuid,
    proto: WireProto,
    ephemeral: bool,
    host_nqn: Option<String>,
    want: Want,
) -> Result<Value, MkError> {
    let export_id = Uuid::new_v4();
    // The host's keys are in force before its subsystem is there (#822).
    let mut keys = Default::default();
    if let Some(h) = &host_nqn {
        let holds = (want != Want::default()).then_some(export_id);
        keys = ctx.state.nvme_creds.issue(h, want, holds).map_err(MkError::conflict)?;
    }
    let made = declare_export(ctx, export_id, volume_id, proto, ephemeral, host_nqn.clone()).await;
    match made {
        Ok(mut v) => {
            if let Some(o) = v.as_object_mut() {
                for (name, key) in [("dhchap_secret", keys.dhchap_secret), ("tls_psk", keys.tls_psk)] {
                    o.extend(key.map(|k| (name.to_string(), json!(k))));
                }
            }
            Ok(v)
        }
        Err(e) => {
            if let Some(h) = &host_nqn {
                crate::mgmt::nvme_hosts::release_export(&ctx.state, h, export_id).await;
            }
            Err(e)
        }
    }
}

async fn declare_export(
    ctx: &Arc<ServeContext>,
    export_id: Uuid,
    volume_id: Uuid,
    proto: WireProto,
    ephemeral: bool,
    host_nqn: Option<String>,
) -> Result<Value, MkError> {
    {
        let vm = ctx.state.volume_manager.lock().await;
        if vm.get_volume(&VolumeId(volume_id)).is_none() {
            return Err(MkError::not_found(format!("volume {volume_id}")));
        }
        // A secret volume is never served over the network (#74).
        if let Err(e) = vm.refuse_secret(&VolumeId(volume_id), "export") {
            return Err(MkError::conflict(e.to_string()));
        }
    }

    // The wiring row and the export entry must become visible together: a
    // reconciler pass that saw the row without the entry would treat it as an
    // orphan and start draining it. Holding the wiring lock across both is
    // what makes that impossible — the reconciler reads the export table
    // under the same lock.
    let row = {
        let mut w = ctx.wiring.lock().await;
        let row = w
            .insert(
                export_id,
                volume_id,
                proto,
                None, // mk-declared: the reconciler attaches and records the id
                &ctx.cfg.iqn_prefix,
                &ctx.cfg.nqn_prefix,
                ctx.cfg.portal_base,
                ctx.cfg.portal_span,
                ephemeral,
            )
            .map_err(|e| MkError::conflict(e.to_string()))?;
        let row = match w.get_mut(&export_id) {
            Some(r) => {
                r.host_nqn = host_nqn.clone();
                r.clone()
            }
            None => row,
        };
        let mut ex = ctx.state.exports.write().await;
        ex.push(ExportEntry {
            id: export_id,
            volume_id,
            protocol: match proto {
                WireProto::Iscsi => ExportProtocol::Iscsi,
                WireProto::Nvmeof => ExportProtocol::Nvmeof,
            },
            target_id: match proto {
                WireProto::Iscsi => row.iqn.clone(),
                WireProto::Nvmeof => row.nqn.clone().unwrap_or_default(),
            },
            status: ExportStatus::PendingRestart,
            lun_id: None,
            // The reconciler wires an NVMe export as namespace 1 of its own
            // subsystem — record that here so the entry matches what a
            // consumer will find.
            nsid: match proto {
                WireProto::Iscsi => None,
                WireProto::Nvmeof => Some(1),
            },
            host_nqn: host_nqn.clone(),
            subsystem: None,
            serve: true,
        });
        drop(ex);
        if let Err(e) = w.persist() {
            // Nothing half-made (#174): the row and the entry go again.
            w.remove(&export_id);
            ctx.state.exports.write().await.retain(|e| e.id != export_id);
            return Err(e.into());
        }
        row
    };
    if let Err(e) = ctx.persist_exports().await {
        // The caller is told it failed, so it must not exist: a retry would
        // otherwise make a second export of the volume (#174).
        let mut w = ctx.wiring.lock().await;
        w.remove(&export_id);
        ctx.state.exports.write().await.retain(|x| x.id != export_id);
        if let Err(e2) = w.persist() {
            tracing::warn!("export {export_id}: rolled back in memory, wiring table not rewritten: {e2}");
        }
        return Err(e.into());
    }

    // Wire it now rather than at the next tick, so the attach parameters in
    // the response are usable the moment the caller receives them.
    if let Err(e) = super::reconcile::pass(ctx).await {
        tracing::warn!("immediate reconcile after export {export_id}: {e}");
    }

    let w = ctx.wiring.lock().await;
    let row = w.get(&export_id).cloned().unwrap_or(row);
    Ok(ctx.wiring_json(&row))
}

async fn delete_export(
    State(ctx): State<Arc<ServeContext>>,
    Path(id): Path<String>,
    Query(q): Query<HashMap<String, String>>,
) -> MkResult {
    let id = id.parse::<Uuid>().map_err(|_| MkError::bad(format!("invalid uuid {id}")))?;

    if flag(&q, "delete_volume") {
        let mut w = ctx.wiring.lock().await;
        if let Some(row) = w.get_mut(&id) {
            row.ephemeral = true;
        }
        w.persist()?;
    }

    let removed = {
        let mut ex = ctx.state.exports.write().await;
        let before = ex.len();
        ex.retain(|e| e.id != id);
        before != ex.len()
    };
    if !removed && ctx.wiring.lock().await.get(&id).is_none() {
        return Err(MkError::not_found(format!("export {id}")));
    }
    ctx.persist_exports().await?;

    // Teardown is ordered: the reconciler moves the export to `draining` and
    // only pulls the LUN once the initiator has gone (or the grace period
    // expires), so 202, not 204.
    if let Err(e) = super::reconcile::pass(&ctx).await {
        tracing::warn!("immediate reconcile after delete of export {id}: {e}");
    }
    let state = ctx
        .wiring
        .lock()
        .await
        .get(&id)
        .map(|r| r.state.as_str())
        .unwrap_or("withdrawn");
    Ok((
        StatusCode::ACCEPTED,
        Json(json!({
            "export_id": id,
            "state": state,
            "drain_grace_secs": ctx.cfg.drain_grace_secs,
        })),
    )
        .into_response())
}

// ---------------------------------------------------------------------------
// Volumes  (issues #3, #4, #7)
// ---------------------------------------------------------------------------

async fn list_volumes(State(ctx): State<Arc<ServeContext>>) -> MkResult {
    let vols = crate::mgmt::api::volumes::published_rows(&ctx.state).await
        .ok_or_else(|| MkError::internal("volume read table has not been published"))?;
    let exports: std::collections::HashMap<Uuid, Value> = {
        let w = ctx.wiring.lock().await;
        let mut exports = std::collections::HashMap::new();
        for row in &w.exports {
            exports.entry(row.volume_id).or_insert_with(|| ctx.wiring_json(row));
        }
        exports
    };
    let items: Vec<Value> = vols
        .rows.iter()
        .map(|volume| {
            let id = volume["id"].as_str().and_then(|s| s.parse::<Uuid>().ok());
            let row = id.and_then(|id| exports.get(&id));
            json!({
                "id": volume["id"],
                "name": volume["name"],
                "virtual_bytes": volume["virtual_size_bytes"],
                "allocated_bytes": volume["allocated_bytes"],
                "slot_size": DEFAULT_EXTENT_SIZE,
                "export": row,
            })
        })
        .collect();
    let count = items.len();
    ok(json!({ "items": items, "count": count }))
}

#[derive(Debug, Deserialize)]
struct CreateVolumeRequest {
    name: String,
    #[serde(default)]
    size_bytes: Option<u64>,
    /// Template id or name to clone from — the mkfs-once path.
    #[serde(default)]
    from_template: Option<String>,
    /// Export the new volume immediately and return attach parameters.
    #[serde(default)]
    export: bool,
    /// Export protocol: "nvme-tcp" (default) or "iscsi" (only when the legacy
    /// stack is enabled). Only meaningful with `export: true`.
    #[serde(default)]
    protocol: Option<String>,
    /// Delete the volume when its export is withdrawn.
    #[serde(default)]
    ephemeral: bool,
    /// The host the export is for (#212). With `export: true` only.
    #[serde(default)]
    host_nqn: Option<String>,
    /// Give that host a DH-HMAC-CHAP secret, answered as `dhchap_secret`
    /// (#822).
    #[serde(default)]
    dhchap: bool,
    /// Give it a TLS PSK, answered as `tls_psk`, and refuse it in the clear.
    #[serde(default)]
    tls: bool,
}

async fn create_volume(
    State(ctx): State<Arc<ServeContext>>,
    Json(req): Json<CreateVolumeRequest>,
) -> MkResult {
    // Validate before creating anything: a bad or unserved protocol must 400
    // without leaving an orphan volume behind.
    let proto = parse_protocol(req.protocol.as_deref(), ctx.cfg.iscsi_enabled)?;
    let host = if req.export { check_host(&ctx, proto, req.host_nqn.as_deref())? } else { None };
    let want = if req.export {
        check_keys(&ctx, host.as_deref(), Want { dhchap: req.dhchap, tls: req.tls }, proto)?
    } else {
        Want::default()
    };
    let volume_id = match &req.from_template {
        // The engine owns cloning as of stormblock v8.1.0. Going through it
        // rather than snapshotting the sealed volume here is what gets every
        // clone its own filesystem UUID (stormblockmk#12): clones of one
        // template used to be byte-identical, so two on a single host collided
        // on mount-by-UUID and in the blkid cache. The stamp has to live in the
        // engine because every consumer clones *through* it — one applied in
        // this layer would miss the clones that never come through this layer.
        Some(key) => {
            let spec = CloneSpec {
                name: req.name.clone(),
                size_bytes: req.size_bytes,
                ..CloneSpec::new(req.name.clone())
            };
            // The locks go in un-held: v8.2.0 takes the volume-manager and
            // template-store mutexes itself, in short windows, so formats and
            // clones no longer queue behind one another. Handing it guards
            // would serialise exactly what that change set out to unblock.
            // Before-picture for the failed-clone cleanup below. Cheap: one
            // listing of ids under a lock mk takes for the clone anyway.
            let before = super::reap::volume_ids(&ctx).await;

            let outcome = template::clone_template(
                &ctx.state.volume_manager,
                &ctx.state.fstemplates,
                key,
                &spec,
            )
            .await;

            let cloned = match outcome {
                Ok(c) => c,
                Err(e) => {
                    // The engine discards a clone that fails verify — but with
                    // `let _ = delete_volume(...)`, so a delete that itself
                    // fails leaves the volume behind while the error says it
                    // was discarded. Anything left carrying the name we asked
                    // for is ours to clean up, and nothing else will: a clone
                    // wears the consumer's name, so the background template
                    // reaper deliberately never considers it.
                    let removed = super::reap::sweep_failed_clone(&ctx, &before, &req.name).await;
                    if !removed.is_empty() {
                        tracing::warn!(
                            "clone of {key} as {} failed and left {} volume(s) behind; removed them",
                            req.name,
                            removed.len()
                        );
                    }
                    return Err(match e {
                        template::TemplateError::NotFound(_) => {
                            MkError::not_found(format!("fstemplate {key}"))
                        }
                        // Cloning an unsealed template, or one with descendants
                        // — the caller's sequencing, not a server fault.
                        template::TemplateError::Conflict(m) => MkError::conflict(m),
                        template::TemplateError::Invalid(m) => MkError::bad(m),
                        other => MkError::internal(other.to_string()),
                    });
                }
            };
            cloned.volume_id.0
        }
        None => {
            let size = req
                .size_bytes
                .ok_or_else(|| MkError::bad("size_bytes is required without from_template"))?;
            if size == 0 {
                return Err(MkError::bad("size_bytes must be > 0"));
            }
            let mut vm = ctx.state.volume_manager.lock().await;
            vm.create_volume_any(&req.name, size)
                .await
                .map_err(|e| MkError::internal(format!("creating volume: {e}")))?
                .0
        }
    };

    let mut body = json!({
        "id": volume_id,
        "name": req.name,
        "from_template": req.from_template,
    });
    if req.export {
        let attach = match export_volume(&ctx, volume_id, proto, req.ephemeral, host, want).await {
            Ok(a) => a,
            Err(e) => {
                // The volume was made for this export, and the caller is told
                // neither happened: so neither did (#174). A 500 for a volume
                // that exists is how a caller leaks it.
                if let Err(d) = ctx.state.volume_manager.lock().await.delete_volume(VolumeId(volume_id)).await {
                    tracing::warn!("volume {volume_id}: its export failed and it could not be removed: {d}");
                }
                return Err(e);
            }
        };
        if let Some(obj) = body.as_object_mut() {
            obj.insert("export".into(), attach);
        }
    }
    Ok((StatusCode::CREATED, Json(body)).into_response())
}

async fn delete_volume(
    State(ctx): State<Arc<ServeContext>>,
    Path(id): Path<String>,
    Query(q): Query<HashMap<String, String>>,
) -> MkResult {
    let id = id.parse::<Uuid>().map_err(|_| MkError::bad(format!("invalid uuid {id}")))?;
    let force = flag(&q, "force");

    // Never delete a volume out from under a wired export: that is exactly
    // the "disk vanished underneath the consumer" failure ordered teardown
    // exists to prevent. Withdraw the export first.
    if let Some(row) = ctx.wiring.lock().await.exports.iter().find(|r| r.volume_id == id) {
        if !force {
            return Err(MkError::conflict(format!(
                "volume {id} is exported ({}, state {}) — DELETE the export first, or pass force=true",
                row.export_id,
                row.state.as_str()
            )));
        }
    }

    // `scrub=used` (#313): at least one pass over what this volume was the
    // last user of. The node's default applies without it.
    let scrub = crate::mgmt::api::volumes::scrub_level(q.get("scrub").map(String::as_str))
        .map_err(MkError::bad)?;
    let mut vm = ctx.state.volume_manager.lock().await;
    let scrubbed = vm.delete_volume_erasing(VolumeId(id), scrub).await.map_err(|e| match e {
        // Even with force: the node has it as a device (#267).
        crate::volume::thin::VolumeError::InUse { .. } => {
            MkError::conflict(format!("deleting volume {id}: {e}"))
        }
        e => MkError::not_found(format!("deleting volume {id}: {e}")),
    })?;
    drop(vm);
    ctx.state.eraser.kick();

    // The volume is gone, so any export naming it must go too. Leaving the
    // entry behind strands its wiring row `Pending` forever — un-wireable,
    // never cleaned up, and holding readiness down permanently (#15). Only
    // reachable via `force`, since the guard above refuses otherwise.
    let withdrawn = ctx.withdraw_exports_for_volume(id).await;
    if !withdrawn.is_empty() {
        ctx.persist_exports().await?;
        tracing::warn!(
            "volume {id} force-deleted with {} export(s) still declared — withdrew {:?};              the reconciler will drain and drop their wiring rows",
            withdrawn.len(),
            withdrawn
        );
    }
    ok(json!({ "deleted": id, "exports_withdrawn": withdrawn, "scrub": scrubbed }))
}

/// Refuse to write to a volume an initiator is currently holding.
///
/// Two operations need this and for the same reason: the filesystem's on-disk
/// state is only authoritative while nothing else is changing it. A trim reads
/// free-block bitmaps that a live mount is actively editing; an unpack edits
/// the very structures a live mount has cached and will write back over. Both
/// corrupt the filesystem, silently, some time after the request returns 200.
///
/// An unreadable `/proc/net/tcp` is treated as "sessions may exist" — the
/// cheap wrong answer here destroys data.
async fn no_live_sessions(
    ctx: &Arc<ServeContext>,
    volume_id: Uuid,
    verb: &str,
) -> Result<(), MkError> {
    let row = ctx.wiring.lock().await.exports.iter().find(|r| r.volume_id == volume_id).cloned();
    let Some(row) = row else { return Ok(()) };
    if row.state != WireState::Active {
        return Ok(());
    }
    match netstat::established_on_port(row.portal_port) {
        Some(0) => Ok(()),
        Some(n) => Err(MkError::conflict(format!(
            "volume {volume_id} has {n} attached session(s) on port {} — detach before {verb}",
            row.portal_port
        ))),
        None => Err(MkError::conflict(format!(
            "cannot determine attached sessions (/proc/net/tcp unreadable) — refusing {verb}"
        ))),
    }
}

/// Resolve a volume's block device, or 404.
async fn volume_device(
    ctx: &Arc<ServeContext>,
    volume_id: Uuid,
) -> Result<Arc<dyn BlockDevice>, MkError> {
    let dev = { ctx.state.volume_manager.lock().await.get_volume(&VolumeId(volume_id)) };
    dev.ok_or_else(|| MkError::not_found(format!("volume {volume_id}")))
}

/// Thin allocation for a volume right now, 0 if it has gone. The volume-manager
/// guard is released before the handle is asked, so the count is never taken
/// while the manager is locked.
async fn allocated_bytes(ctx: &Arc<ServeContext>, volume_id: Uuid) -> u64 {
    let handle = { ctx.state.volume_manager.lock().await.get_volume_handle(&VolumeId(volume_id)) };
    match handle {
        Some(h) => h.allocated().await,
        None => 0,
    }
}

/// Unpack a tar archive into a volume's filesystem — no mount, no loop device,
/// no export, no initiator.
///
/// Query: `into` (default `/`), `compression` (`auto` | `none` | `gzip`,
/// default `auto`), `whiteouts` (OCI layer semantics, default off), `force`
/// (skip the live-session guard).
///
/// The body is the archive and is never buffered: it is handed to the walker
/// as a stream, so a multi-hundred-megabyte layer costs a pipe, not RAM.
/// The unit an image is streamed and zero-tested in.
///
/// Thin volumes allocate in slots — 4 MiB on this engine — so testing finer
/// than that saves I/O but not space. A megabyte is small enough that four
/// consecutive zero units leave a slot unallocated, and large enough that a
/// 256 MiB image is 256 writes rather than 65,536.
const RAW_UNIT: usize = 1024 * 1024;

/// Write a pre-built filesystem image straight into a volume.
///
/// # Why this exists alongside `/tar`
///
/// `/tar` unpacks an archive into a filesystem that is already there: it
/// formats nothing and it walks every entry. A golden built on a build box is
/// not an archive — it is a finished filesystem — and putting it on a volume
/// is a block copy. Doing it through `/tar` would mean formatting on the
/// device and then writing the files back one at a time, which is the work
/// the build box already did.
///
/// That is what lets an appliance ship with its goldens pre-made: the device
/// imports bytes it can verify and seals them, with no mkfs, no unpack and no
/// network.
///
/// # Sparse by default
///
/// A golden is mostly holes — 25 MB of program in a 64 MiB filesystem — and a
/// thin volume that is written end to end allocates every slot for zeros
/// nobody will read. Zero units are skipped unless `sparse=0`, so the volume
/// allocates what the image *contains* rather than what it spans. An
/// unwritten slot already reads back as zeros, which is the same thing the
/// formatter relies on.
///
/// # Verifying
///
/// `sha256=<hex>` is checked over the whole stream as it is written, and a
/// mismatch is an error *after* the bytes have landed — deliberately. The
/// volume is left as it is rather than half-reverted, and the caller decides
/// whether to rewrite or discard it; silently keeping an image whose digest
/// did not match is the one option not on offer.
async fn write_raw_volume(
    State(ctx): State<Arc<ServeContext>>,
    Path(id): Path<String>,
    Query(q): Query<HashMap<String, String>>,
    body: Body,
) -> MkResult {
    use sha2::{Digest, Sha256};

    let id = id.parse::<Uuid>().map_err(|_| MkError::bad(format!("invalid uuid {id}")))?;
    if !flag(&q, "force") {
        no_live_sessions(&ctx, id, "writing an image into it").await?;
    }
    let dev = volume_device(&ctx, id).await?;
    let capacity = dev.capacity_bytes();
    let sector = dev.block_size() as usize;
    let sparse = !matches!(q.get("sparse").map(|s| s.as_str()), Some("0") | Some("false"));
    let expect = q.get("sha256").map(|s| s.trim().to_ascii_lowercase());

    let allocated_before = allocated_bytes(&ctx, id).await;

    let mut stream = body.into_data_stream();
    let mut unit = vec![0u8; RAW_UNIT];
    let mut filled = 0usize;
    let mut offset = 0u64;
    let mut written = 0u64;
    let mut skipped = 0u64;
    let mut hasher = Sha256::new();

    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|e| MkError::bad(format!("reading the image: {e}")))?;
        hasher.update(&chunk);
        let mut rest: &[u8] = &chunk;
        while !rest.is_empty() {
            let take = (RAW_UNIT - filled).min(rest.len());
            unit[filled..filled + take].copy_from_slice(&rest[..take]);
            filled += take;
            rest = &rest[take..];
            if filled == RAW_UNIT {
                put_unit(&dev, offset, &unit, capacity, sparse, &mut written, &mut skipped).await?;
                offset += RAW_UNIT as u64;
                filled = 0;
            }
        }
    }

    // The tail, padded to a whole sector: a device will not take less, and the
    // volume already reads as zeros where the padding goes.
    if filled > 0 {
        let end = filled.div_ceil(sector) * sector;
        unit[filled..end].fill(0);
        put_unit(&dev, offset, &unit[..end], capacity, sparse, &mut written, &mut skipped).await?;
        offset += filled as u64;
    }

    dev.flush().await.map_err(|e| MkError::internal(format!("flushing volume {id}: {e}")))?;
    let allocated_after = allocated_bytes(&ctx, id).await;
    super::reconcile::refresh_counters(&ctx).await;

    let digest = format!("sha256:{}", hex::encode(hasher.finalize()));
    tracing::info!(
        "raw import into volume {id}: {offset} byte(s), {written} written, {skipped} skipped as \
         holes; allocation {allocated_before} -> {allocated_after}; {digest}"
    );

    if let Some(want) = expect {
        let want = want.strip_prefix("sha256:").unwrap_or(&want).to_string();
        let got = digest.trim_start_matches("sha256:");
        if want != got {
            return Err(MkError::bad(format!(
                "image digest sha256:{got} does not match the expected sha256:{want} — \
                 {offset} byte(s) were written and the volume is NOT trustworthy; rewrite it \
                 or discard it"
            )));
        }
    }

    ok(json!({
        "volume_id": id,
        "bytes": offset,
        "written": written,
        "skipped": skipped,
        "sparse": sparse,
        "sha256": digest,
        "allocated_before": allocated_before,
        "allocated_after": allocated_after,
    }))
}

/// Write one unit, or skip it when it is a hole.
async fn put_unit(
    dev: &Arc<dyn BlockDevice>,
    offset: u64,
    buf: &[u8],
    capacity: u64,
    sparse: bool,
    written: &mut u64,
    skipped: &mut u64,
) -> Result<(), MkError> {
    if offset + buf.len() as u64 > capacity {
        return Err(MkError::bad(format!(
            "image is larger than volume: {} bytes would write past a {capacity}-byte volume",
            offset + buf.len() as u64
        )));
    }
    if sparse && buf.iter().all(|&b| b == 0) {
        *skipped += buf.len() as u64;
        return Ok(());
    }
    dev.write(offset, buf)
        .await
        .map_err(|e| MkError::internal(format!("writing at {offset}: {e}")))?;
    *written += buf.len() as u64;
    Ok(())
}

async fn unpack_volume(
    State(ctx): State<Arc<ServeContext>>,
    Path(id): Path<String>,
    Query(q): Query<HashMap<String, String>>,
    body: Body,
) -> MkResult {
    let id = id.parse::<Uuid>().map_err(|_| MkError::bad(format!("invalid uuid {id}")))?;
    let compression = tarfs::parse_compression(q.get("compression").map(|s| s.as_str()))
        .map_err(MkError::bad)?;
    let into = q.get("into").map(|s| s.as_str()).unwrap_or("/").to_string();
    let whiteouts = flag(&q, "whiteouts");

    if !flag(&q, "force") {
        no_live_sessions(&ctx, id, "unpacking into it").await?;
    }
    let dev = volume_device(&ctx, id).await?;

    // `axum::Error` is not an `io::Error`, so the body stream is re-typed
    // before it can be read as one. Boxing it pinned is what makes the reader
    // `Unpin`, which the walker requires.
    let stream = body.into_data_stream().map_err(std::io::Error::other);
    let reader = tokio_util::io::StreamReader::new(Box::pin(stream));

    let allocated_before = allocated_bytes(&ctx, id).await;

    // A filesystem that will not open is the caller's sequencing (an unformatted
    // volume, or one cloned from a template that never sealed), not a server
    // fault — 400 rather than 500.
    let report = tarfs::unpack(&dev, reader, &into, compression, whiteouts)
        .await
        .map_err(|e| MkError::bad(e.to_string()))?;

    let allocated_after = allocated_bytes(&ctx, id).await;

    tracing::info!(
        "unpack volume {id} into {into} (whiteouts={whiteouts}): {} file(s), {} dir(s), {} byte(s), {} removed; allocation {} -> {}",
        report.files,
        report.directories,
        report.bytes,
        report.removed,
        allocated_before,
        allocated_after,
    );
    super::reconcile::refresh_counters(&ctx).await;

    let mut out = tarfs::unpack_json(&report);
    if let Some(obj) = out.as_object_mut() {
        obj.insert("volume_id".into(), json!(id));
        obj.insert("into".into(), json!(into));
        obj.insert("whiteouts".into(), json!(whiteouts));
        obj.insert("allocated_before".into(), json!(allocated_before));
        obj.insert("allocated_after".into(), json!(allocated_after));
    }
    ok(out)
}

/// Pack a subtree of a volume's filesystem out as a tar archive.
///
/// Query: `from` (default `/`), `compression` (`none` | `gzip`, default
/// `none`). Streamed — the archive is produced as the response is read, so
/// neither end holds the whole thing.
async fn pack_volume(
    State(ctx): State<Arc<ServeContext>>,
    Path(id): Path<String>,
    Query(q): Query<HashMap<String, String>>,
) -> MkResult {
    let id = id.parse::<Uuid>().map_err(|_| MkError::bad(format!("invalid uuid {id}")))?;
    let compression = tarfs::parse_compression(q.get("compression").map(|s| s.as_str()))
        .map_err(MkError::bad)?;
    let from = q.get("from").map(|s| s.as_str()).unwrap_or("/").to_string();

    let dev = volume_device(&ctx, id).await?;
    let reader = tarfs::pack_stream(&dev, id, &from, compression)
        .await
        .map_err(|e| MkError::bad(e.to_string()))?;

    let mut resp =
        Body::from_stream(tokio_util::io::ReaderStream::new(reader)).into_response();
    resp.headers_mut().insert(
        CONTENT_TYPE,
        HeaderValue::from_static(tarfs::content_type(compression)),
    );
    Ok(resp)
}

/// Offline trim. Reports by default; `apply=true` actually discards.
async fn trim_volume(
    State(ctx): State<Arc<ServeContext>>,
    Path(id): Path<String>,
    Query(q): Query<HashMap<String, String>>,
) -> MkResult {
    let id = id.parse::<Uuid>().map_err(|_| MkError::bad(format!("invalid uuid {id}")))?;
    let apply = flag(&q, "apply");
    let force = flag(&q, "force");

    // Rule 1: never trim underneath a live session.
    if apply && !force {
        no_live_sessions(&ctx, id, "trimming").await?;
    }

    let (dev, handle) = {
        let vm = ctx.state.volume_manager.lock().await;
        (vm.get_volume(&VolumeId(id)), vm.get_volume_handle(&VolumeId(id)))
    };
    let (Some(dev), Some(handle)) = (dev, handle) else {
        return Err(MkError::not_found(format!("volume {id}")));
    };

    let before = handle.allocated().await;
    let mut report = trim::trim(&dev, DEFAULT_EXTENT_SIZE, before, apply, !force)
        .await
        .map_err(|e| MkError::bad(e.to_string()))?;
    report.allocated_after = handle.allocated().await;

    if report.applied {
        tracing::info!(
            "trim volume {id}: discarded {} bytes in {} slots, allocation {} -> {}",
            report.discarded_bytes,
            report.slots,
            report.allocated_before,
            report.allocated_after
        );
        super::reconcile::refresh_counters(&ctx).await;
    }
    ok(report.json())
}

#[cfg(test)]
mod tests {
    #[test]
    fn refusals_are_said_once_a_minute_then_counted() {
        let t0 = std::time::Instant::now();
        let mut l = super::RefusalLimiter::new(std::time::Duration::from_secs(60));
        assert_eq!(l.note(t0, "GET /api/v1/volumes"), vec!["unauthorized GET /api/v1/volumes".to_string()]);
        for i in 1..=3u64 {
            assert!(l.note(t0 + std::time::Duration::from_secs(15 * i), "GET /api/v1/arrays").is_empty());
        }
        assert_eq!(
            l.note(t0 + std::time::Duration::from_secs(61), "GET /api/v1/drives"),
            vec![
                "3 more unauthorized request(s) in the last 60s, the last GET /api/v1/arrays".to_string(),
                "unauthorized GET /api/v1/drives".to_string(),
            ]
        );
        // A quiet minute after a single one: no count to say.
        assert_eq!(
            l.note(t0 + std::time::Duration::from_secs(200), "POST /x"),
            vec!["unauthorized POST /x".to_string()]
        );
    }

    use super::*;

    /// Liveness and readiness must answer without a token under *both*
    /// prefixes. Miss the new one and every supervisor probe starts failing
    /// closed the moment a consumer moves over.
    #[test]
    fn probes_are_public_under_either_prefix() {
        for p in [SERVE_PREFIX, LEGACY_PREFIX] {
            assert!(is_public(&format!("{p}/ready")), "{p}/ready must be public");
            assert!(is_public(&format!("{p}/health")), "{p}/health must be public");
            assert!(
                !is_public(&format!("{p}/volumes")),
                "{p}/volumes must still need a token"
            );
        }
    }

    /// The alias exists to be removed. If someone changes the prefixes, this
    /// says out loud that two are still being served.
    #[test]
    fn the_legacy_prefix_is_still_served() {
        assert_eq!(SERVE_PREFIX, "/serve/v1");
        assert_eq!(LEGACY_PREFIX, "/mk/v1");
        assert_ne!(SERVE_PREFIX, LEGACY_PREFIX);
    }

    /// A device that records what was written where, so a test can tell the
    /// difference between "wrote zeros" and "left a hole".
    struct Recorder {
        id: crate::drive::DeviceId,
        capacity: u64,
        writes: std::sync::Mutex<Vec<(u64, usize)>>,
    }

    impl Recorder {
        fn new(capacity: u64) -> Arc<Self> {
            Arc::new(Recorder {
                id: crate::drive::DeviceId {
                    wwn: String::new(),
                    uuid: Uuid::new_v4(),
                    serial: "rec".into(),
                    model: "Recorder".into(),
                    path: "mem:rec".into(),
                },
                capacity,
                writes: std::sync::Mutex::new(Vec::new()),
            })
        }
        fn bytes_written(&self) -> usize {
            self.writes.lock().unwrap().iter().map(|(_, n)| n).sum()
        }
    }

    #[async_trait::async_trait]
    impl crate::drive::BlockDevice for Recorder {
        fn id(&self) -> &crate::drive::DeviceId {
            &self.id
        }
        fn capacity_bytes(&self) -> u64 {
            self.capacity
        }
        fn block_size(&self) -> u32 {
            4096
        }
        fn optimal_io_size(&self) -> u32 {
            4096
        }
        fn device_type(&self) -> crate::drive::DriveType {
            crate::drive::DriveType::NVMe
        }
        async fn read(&self, _o: u64, buf: &mut [u8]) -> crate::drive::DriveResult<usize> {
            buf.fill(0);
            Ok(buf.len())
        }
        async fn write(&self, offset: u64, buf: &[u8]) -> crate::drive::DriveResult<usize> {
            self.writes.lock().unwrap().push((offset, buf.len()));
            Ok(buf.len())
        }
        async fn flush(&self) -> crate::drive::DriveResult<()> {
            Ok(())
        }
        async fn discard(&self, _o: u64, _l: u64) -> crate::drive::DriveResult<()> {
            Ok(())
        }
    }

    /// A golden is mostly holes, and a thin volume that is written end to end
    /// allocates every slot for zeros nobody will read. This is the whole
    /// reason the import is sparse.
    #[tokio::test]
    async fn holes_are_skipped_not_written() {
        let rec = Recorder::new(64 * 1024 * 1024);
        let dev: Arc<dyn BlockDevice> = rec.clone();
        let (mut w, mut sk) = (0u64, 0u64);

        let zeros = vec![0u8; RAW_UNIT];
        put_unit(&dev, 0, &zeros, 64 << 20, true, &mut w, &mut sk).await.unwrap();
        let data = vec![7u8; RAW_UNIT];
        put_unit(&dev, RAW_UNIT as u64, &data, 64 << 20, true, &mut w, &mut sk).await.unwrap();

        assert_eq!(sk, RAW_UNIT as u64, "the zero unit should have been skipped");
        assert_eq!(w, RAW_UNIT as u64, "the data unit should have been written");

        assert_eq!(
            rec.bytes_written(),
            RAW_UNIT,
            "only the non-zero unit should have reached the device"
        );
        assert_eq!(
            rec.writes.lock().unwrap()[0].0,
            RAW_UNIT as u64,
            "and it should land at its own offset, not packed down"
        );
    }

    /// `sparse=0` is for a caller who means it: write the zeros too.
    #[tokio::test]
    async fn sparse_can_be_turned_off() {
        let dev: Arc<dyn BlockDevice> = Recorder::new(64 * 1024 * 1024);
        let (mut w, mut sk) = (0u64, 0u64);
        let zeros = vec![0u8; RAW_UNIT];
        put_unit(&dev, 0, &zeros, 64 << 20, false, &mut w, &mut sk).await.unwrap();
        assert_eq!(sk, 0);
        assert_eq!(w, RAW_UNIT as u64);
    }

    /// An image bigger than the volume is the caller's mistake, and it must be
    /// caught before the write rather than after it runs off the end.
    #[tokio::test]
    async fn an_image_larger_than_the_volume_is_refused() {
        let dev: Arc<dyn BlockDevice> = Recorder::new(RAW_UNIT as u64);
        let (mut w, mut sk) = (0u64, 0u64);
        let data = vec![1u8; RAW_UNIT];
        assert!(put_unit(&dev, 0, &data, RAW_UNIT as u64, true, &mut w, &mut sk).await.is_ok());
        assert!(
            put_unit(&dev, RAW_UNIT as u64, &data, RAW_UNIT as u64, true, &mut w, &mut sk)
                .await
                .is_err(),
            "writing past the end of the volume must be refused"
        );
    }

    #[test]
    fn container_storage_takes_the_node_token() {
        // #877: a runtime deletes and seals what it made there.
        let c = "/api/v1/container-storage";
        for (m, p) in [
            (Method::DELETE, format!("{c}/layers/a")),
            (Method::DELETE, format!("{c}/layers/a/attach")),
            (Method::DELETE, format!("{c}/images/sha256:{}", "a".repeat(64))),
            (Method::POST, format!("{c}/layers/a/seal")),
            (Method::PUT, format!("{c}/layers/a/diff")),
        ] {
            assert_eq!(classify(&m, &p, None), Class::Ordinary, "{m} {p}");
        }
        // Nothing beside it, and no volume, moves.
        assert_eq!(classify(&Method::DELETE, "/api/v1/container-storages/a", None), Class::Destructive);
        assert_eq!(classify(&Method::DELETE, "/api/v1/namespaces/containers", None), Class::Destructive);
    }

    #[test]
    fn a_blob_delete_takes_the_node_token() {
        // #732: the registry's GC deletes blobs and aborts its uploads.
        let d = format!("sha256:{}", "a".repeat(64));
        assert_eq!(classify(&Method::DELETE, &format!("/api/v1/blobs/{d}"), None), Class::Ordinary);
        assert_eq!(classify(&Method::DELETE, "/api/v1/blobs/uploads/0b8c2b5e-8b7a-4c55-9d3e-0d1b2a3c4d5e", None), Class::Ordinary);
        assert_eq!(classify(&Method::PUT, &format!("/api/v1/blobs/{d}"), None), Class::Ordinary);
        // Nothing else under it, nor a volume's delete, moves.
        assert_eq!(classify(&Method::DELETE, "/api/v1/blobs/x/y/z", None), Class::Destructive);
        assert_eq!(classify(&Method::DELETE, "/api/v1/blobstore", None), Class::Destructive);
    }

    #[test]
    fn destructive_verbs_are_classified() {
        // #709: a Volume patched on the kube surface; its reads are not.
        assert_eq!(classify(&Method::PATCH, "/apis/storage.storm.io/v1/volumes/abc", None), Class::Destructive);
        assert_eq!(classify(&Method::GET, "/apis/storage.storm.io/v1/volumes/abc", None), Class::Ordinary);
        assert_eq!(classify(&Method::GET, "/apis/storage.storm.io/v1/volumes", None), Class::Ordinary);
        assert!(is_destructive(&Method::DELETE, "/mk/v1/exports/abc", None));
        assert!(is_destructive(&Method::POST, "/api/v1/fstemplates/abc/seal", None));
        assert!(is_destructive(&Method::POST, "/mk/v1/volumes/abc/trim", Some("apply=true")));
        // The engine's collector frees by default; only a dry run is safe.
        assert!(is_destructive(&Method::POST, "/api/v1/slabs/gc", None));
        assert!(!is_destructive(&Method::POST, "/api/v1/slabs/gc", Some("dry_run=true")));
        // fsck reads until it is asked to repair.
        assert!(is_destructive(&Method::POST, "/api/v1/volumes/abc/fsck", Some("repair=true")));
        assert!(!is_destructive(&Method::POST, "/api/v1/volumes/abc/fsck", None));
        // Writing files into a volume's filesystem replaces what is there;
        // reading one back, or listing a directory, does not.
        assert!(is_destructive(&Method::POST, "/api/v1/volumes/abc/files", None));
        assert!(!is_destructive(&Method::GET, "/api/v1/volumes/abc/files", Some("path=/etc/hostname")));
        // Unpacking an archive overwrites, and with whiteouts it deletes.
        // Packing one out only reads.
        assert!(is_destructive(&Method::POST, "/mk/v1/volumes/abc/tar", None));
        assert!(is_destructive(&Method::POST, "/mk/v1/volumes/abc/tar", Some("whiteouts=true")));
        assert!(!is_destructive(&Method::GET, "/mk/v1/volumes/abc/tar", Some("from=/etc")));
        // The engine's orphan reclamation is a DELETE, so it is already
        // covered by the blanket DELETE rule; its GET inventory is not.
        assert!(is_destructive(&Method::DELETE, "/api/v1/fstemplates/orphans", None));
        assert!(!is_destructive(&Method::GET, "/api/v1/fstemplates/orphans", None));
        assert!(!is_destructive(&Method::POST, "/mk/v1/volumes/abc/trim", None));
        assert!(!is_destructive(&Method::POST, "/mk/v1/volumes/abc/trim", Some("force=true")));
        assert!(!is_destructive(&Method::GET, "/mk/v1/status", None));
        assert!(!is_destructive(&Method::POST, "/mk/v1/volumes", None));
    }

    /// #166: the web UI's forms change arrays, volumes, exports and cluster
    /// members: destructive. Its pages are reads.
    #[test]
    fn a_ui_change_is_destructive_and_its_pages_are_reads() {
        let c = |m: Method, p: &str| classify(&m, p, None);
        for (m, p) in [
            (Method::POST, "/ui/volumes"),
            (Method::DELETE, "/ui/volumes/1234"),
            (Method::POST, "/ui/arrays"),
            (Method::DELETE, "/ui/exports/x"),
            (Method::POST, "/ui/nodes/leave"),
            (Method::POST, "/ui/volumes/snapshot"),
        ] {
            assert!(matches!(c(m.clone(), p), Class::Destructive), "{m} {p}");
        }
        for p in ["/ui", "/ui/", "/ui/volumes", "/ui/volumes/table", "/ui/static/style.css"] {
            assert!(matches!(c(Method::GET, p), Class::Ordinary), "GET {p}");
        }
        assert!(matches!(c(Method::POST, "/uix"), Class::Ordinary), "not the UI");
    }

    /// #122: staging, activating and rolling back a release rewrite what the
    /// node boots; reading about them does not; publishing is unchanged.
    #[test]
    fn release_staging_verbs_are_destructive() {
        let d = |m: Method, p: &str| matches!(classify(&m, p, None), Class::Destructive);
        assert!(d(Method::PUT, "/api/v1/erase-word"));
        assert!(d(Method::DELETE, "/api/v1/erase-word"));
        assert!(!d(Method::GET, "/api/v1/erase-word"));
        assert!(d(Method::POST, "/api/v1/releases/11.91/stage"));
        assert!(d(Method::DELETE, "/api/v1/releases/11.91/stage"));
        assert!(d(Method::POST, "/api/v1/releases/11.91/activate"));
        assert!(d(Method::POST, "/api/v1/releases/rollback"));
        assert!(!d(Method::GET, "/api/v1/releases/11.91/stage"));
        assert!(!d(Method::GET, "/api/v1/releases/generations"));
        assert!(!d(Method::POST, "/api/v1/releases"));
        assert!(!d(Method::GET, "/api/v1/releases/11.91/image.img"));
    }

    /// #599: a join formats and lays a drive; the joins are ordinary.
    #[test]
    fn a_join_is_the_admins() {
        let d = |m: Method, p: &str| matches!(classify(&m, p, None), Class::Destructive);
        assert!(d(Method::POST, "/api/v1/storage/candidates/sdb/join"));
        assert!(!d(Method::GET, "/api/v1/storage/joins"));
    }

    #[test]
    fn a_system_move_is_the_admins() {
        let d = |m: Method, p: &str| matches!(classify(&m, p, None), Class::Destructive);
        assert!(d(Method::POST, "/api/v1/system/move"), "moving the system (#350)");
        assert!(!d(Method::GET, "/api/v1/system/move"), "its state is ordinary");
    }

    #[test]
    fn protocol_names_parse() {
        // No protocol stated ⇒ NVMe-TCP, whether or not iSCSI is served.
        assert_eq!(parse_protocol(None, false).unwrap(), WireProto::Nvmeof);
        assert_eq!(parse_protocol(None, true).unwrap(), WireProto::Nvmeof);
        assert_eq!(parse_protocol(Some("nvme-tcp"), false).unwrap(), WireProto::Nvmeof);
        assert_eq!(parse_protocol(Some("nvmeof"), false).unwrap(), WireProto::Nvmeof);
        assert!(parse_protocol(Some("nvme"), false).is_err());
        assert!(parse_protocol(Some(""), false).is_err());
    }

    #[test]
    fn iscsi_is_refused_unless_the_stack_is_enabled() {
        let err = parse_protocol(Some("iscsi"), false).unwrap_err();
        assert_eq!(err.0, StatusCode::BAD_REQUEST);
        assert!(err.1.contains("[serve] iscsi_enabled"), "{}", err.1);
        assert_eq!(parse_protocol(Some("iscsi"), true).unwrap(), WireProto::Iscsi);
    }

    #[test]
    fn only_probes_are_public() {
        assert!(is_public("/mk/v1/ready"));
        assert!(is_public("/mk/v1/health"));
        // The question a booting node asks of every address DHCP gave it,
        // before it has any credential (#107).
        assert!(is_public("/api/v1/health"));
        assert_eq!(classify(&Method::GET, "/api/v1/erase-word/last", None), Class::Public);
        assert_ne!(classify(&Method::PUT, "/api/v1/erase-word/last", None), Class::Public);
        assert_ne!(classify(&Method::DELETE, "/api/v1/erase-word", None), Class::Public);
        // The install's page and record (#616): open, and nothing beside them.
        assert!(is_public("/api/v1/install/progress"));
        assert!(is_public("/install"));
        assert!(is_public("/"));
        assert!(!is_public("/api/v1/install"));
        assert!(!is_public("/install/x"));
        assert!(!is_public("/mk/v1/status"));
        assert!(!is_public("/api/v1/volumes"));
        assert!(!is_public("/metrics"));
    }
    /// The boot claim is the only write that needs no token, and only in its
    /// exact shape: the re-point beside it, other namespaces and other verbs
    /// on the same path all stay guarded (#107).
    /// #160: a scrub and its reads are ordinary; the repairs an operator
    /// asks for (a chosen leg written over the others, parity rewritten)
    /// are destructive.
    #[test]
    fn a_scrubs_repairs_are_destructive_and_the_scrub_is_not() {
        let v = "/api/v1/volumes/0e6b3c1a-1111-4222-8333-444455556666";
        assert_eq!(classify(&Method::POST, &format!("{v}/scrub/repair"), None), Class::Destructive);
        assert_eq!(classify(&Method::POST, &format!("{v}/scrub/repair-parity"), None), Class::Destructive);
        assert_eq!(classify(&Method::POST, &format!("{v}/scrub"), None), Class::Ordinary);
        assert_eq!(classify(&Method::GET, &format!("{v}/scrub"), None), Class::Ordinary);
        assert_eq!(classify(&Method::GET, "/api/v1/scrub", None), Class::Ordinary);
    }

    /// #393: an image build or conversion writes as the engine's user.
    #[test]
    fn building_or_converting_an_image_is_destructive_and_inspecting_one_is_not() {
        for p in ["/api/v1/images/build", "/api/v1/images/convert"] {
            assert_eq!(classify(&Method::POST, p, None), Class::Destructive, "{p}");
        }
        assert_eq!(classify(&Method::POST, "/api/v1/images/inspect", None), Class::Ordinary);
        assert_eq!(classify(&Method::GET, "/api/v1/images/formats", None), Class::Ordinary);
    }

    /// #154: formatting a drive is destructive; opening one is not.
    #[test]
    fn formatting_a_drive_is_destructive() {
        assert_eq!(classify(&Method::POST, "/api/v1/drives/0e6b3c1a-1111-4222-8333-444455556666/format", None), Class::Destructive);
        assert_eq!(classify(&Method::POST, "/api/v1/storage/hba/0x5000cca26801b649/action", None), Class::Destructive);
        assert_eq!(classify(&Method::GET, "/api/v1/storage/hba/0x5000cca26801b649/details", None), Class::Ordinary);
        assert_eq!(classify(&Method::GET, "/api/v1/storage/nvme/nvme0n1/details", None), Class::Ordinary);
        assert_eq!(classify(&Method::POST, "/api/v1/storage/hba/0x5000cca26801b649/scsi", None), Class::Destructive);
        assert_eq!(classify(&Method::POST, "/api/v1/storage/enclosures/0x500a098012345678/slots/Slot%2001/locate", None), Class::Ordinary);
        assert_eq!(classify(&Method::POST, "/api/v1/storage/hba/0x5000cca26a819e69/write-test", None), Class::Destructive);
        assert_eq!(classify(&Method::GET, "/api/v1/storage/hba/0x5000cca26a819e69/write-test", None), Class::Ordinary);
        // #400: a ship sends a snapshot's bytes off the engine: the admin's.
        assert_eq!(classify(&Method::POST, "/v1/snapshots/snap-1/ship", None), Class::Destructive);
        assert_eq!(classify(&Method::GET, "/v1/snapshots/snap-1/changes", None), Class::Ordinary);
        assert_eq!(classify(&Method::GET, "/v1/ship-jobs/ship-1", None), Class::Ordinary);
        // #656: a Replication writes volumes from its peer: the admin's.
        assert_eq!(classify(&Method::POST, "/apis/storage.storm.io/v1/replications", None), Class::Destructive);
        assert_eq!(classify(&Method::DELETE, "/apis/storage.storm.io/v1/replications/forge", None), Class::Destructive);
        assert_eq!(classify(&Method::GET, "/apis/storage.storm.io/v1/replications/forge", None), Class::Ordinary);
        // #652: the read test reads only; the node's own token runs it.
        assert_eq!(classify(&Method::POST, "/api/v1/storage/hba/read-test", None), Class::Ordinary);
        assert_eq!(classify(&Method::POST, "/api/v1/storage/hba/0x5000cca26a819e69/format", None), Class::Destructive);
        assert_eq!(classify(&Method::POST, "/api/v1/storage/hba/0x5000cca26a819e69/firmware", None), Class::Destructive);
        assert_eq!(classify(&Method::POST, "/api/v1/storage/enclosures/0x500a098012345678/format", None), Class::Destructive);
        assert_eq!(classify(&Method::GET, "/api/v1/storage/formats", None), Class::Ordinary);
        assert_eq!(classify(&Method::POST, "/api/v1/drives", None), Class::Ordinary);
    }

    #[test]
    fn only_the_boot_claim_is_an_open_write() {
        let auth = AuthConfig { api_token: Some("t".into()), admin_token: None, audit_only: false };
        let open = |m: Method, p: &str| decide(&auth, &m, p, None, None).is_ok();
        assert!(open(Method::POST, "/api/v1/synonyms/boothost/C2NR0Q2/claim"));
        for (m, p) in [
            (Method::GET, "/api/v1/synonyms/boothost/C2NR0Q2/claim"),
            (Method::PUT, "/api/v1/synonyms/boothost/C2NR0Q2"),
            (Method::DELETE, "/api/v1/synonyms/boothost/C2NR0Q2"),
            (Method::POST, "/api/v1/synonyms/boothost/C2NR0Q2/rollback"),
            (Method::POST, "/api/v1/synonyms/images/nginx/claim"),
            (Method::POST, "/api/v1/synonyms/C2NR0Q2/claim"),
            (Method::POST, "/api/v1/synonyms/hostgolden/C2NR0Q2/claim"),
            (Method::POST, "/api/v1/synonyms/boothost/a/b/claim"),
            (Method::POST, "/api/v1/synonyms/boothost//claim"),
            (Method::POST, "/api/v1/synonyms/boothost/../claim"),
            (Method::POST, "/api/v1/synonyms"),
            (Method::GET, "/api/v1/volumes"),
        ] {
            assert!(!open(m.clone(), p), "{m} {p} must need the token");
        }
    }

    /// A machine reads its boot intent and reports an install done with no
    /// token; setting the intent needs the admin token when one is configured
    /// (#148).
    /// #247: the three things a host secret may be presented for.
    #[test]
    fn host_scoped_names_the_boothost_of_three_routes_only() {
        let t = |m: Method, p: &str| host_scoped(&m, p);
        assert_eq!(t(Method::PUT, "/api/v1/synonyms/boothost/server1").as_deref(), Some("server1"));
        assert_eq!(t(Method::POST, "/api/v1/synonyms/boothost/server1/rollback").as_deref(), Some("server1"));
        assert_eq!(t(Method::PUT, "/api/v1/synonyms/boothost/server1/intent").as_deref(), Some("server1"));
        for (m, p) in [
            (Method::GET, "/api/v1/synonyms/boothost/server1"),
            (Method::DELETE, "/api/v1/synonyms/boothost/server1"),
            (Method::PUT, "/api/v1/synonyms/default/server1"),
            (Method::POST, "/api/v1/synonyms/boothost/server1/claim"),
            (Method::GET, "/api/v1/synonyms/boothost/server1/intent"),
            (Method::PUT, "/api/v1/synonyms/boothost/../intent"),
            (Method::PUT, "/api/v1/synonyms/boothost/server1/intent/x"),
            (Method::DELETE, "/api/v1/volumes/x"),
        ] {
            assert_eq!(t(m.clone(), p), None, "{m} {p}");
        }
    }

    #[test]
    fn a_command_is_read_and_reported_open_and_put_by_the_admin() {
        // #494: stormbootx reads its command and reports it done with no
        // credential; putting one is the admin's.
        let auth = AuthConfig { api_token: Some("t".into()), admin_token: Some("a".into()), audit_only: false };
        let as_ = |m: Method, p: &str, tok: Option<&str>| decide(&auth, &m, p, None, tok).is_ok();
        assert!(as_(Method::GET, "/api/v1/synonyms/boothost/server8/command", None));
        assert!(as_(Method::POST, "/api/v1/synonyms/boothost/server8/command/done", None));
        let put = "/api/v1/synonyms/boothost/server8/command";
        assert!(!as_(Method::PUT, put, None));
        assert!(!as_(Method::PUT, put, Some("t")), "the api token is not enough");
        assert!(as_(Method::PUT, put, Some("a")));
        for (m, p) in [
            (Method::POST, "/api/v1/synonyms/boothost/server8/command"),
            (Method::GET, "/api/v1/synonyms/boothost/server8/command/done"),
            (Method::GET, "/api/v1/synonyms/images/nginx/command"),
            (Method::GET, "/api/v1/synonyms/boothost/a/b/command"),
            (Method::POST, "/api/v1/synonyms/boothost/../command/done"),
            (Method::DELETE, "/api/v1/synonyms/boothost/server8/command"),
        ] {
            assert!(!as_(m.clone(), p, None), "{m} {p} must need the token");
        }
    }

    #[test]
    fn the_intent_is_read_open_and_set_by_the_admin() {
        let auth = AuthConfig { api_token: Some("t".into()), admin_token: Some("a".into()), audit_only: false };
        let as_ = |m: Method, p: &str, tok: Option<&str>| decide(&auth, &m, p, None, tok).is_ok();
        assert!(as_(Method::GET, "/api/v1/synonyms/boothost/ac1f6b8aa79c/intent", None));
        assert!(as_(Method::POST, "/api/v1/synonyms/boothost/C2NR0Q2/installed", None));
        let put = "/api/v1/synonyms/boothost/C2NR0Q2/intent";
        assert!(!as_(Method::PUT, put, None));
        assert!(!as_(Method::PUT, put, Some("t")), "the api token is not enough");
        assert!(as_(Method::PUT, put, Some("a")));
        for (m, p) in [
            (Method::POST, "/api/v1/synonyms/boothost/C2NR0Q2/intent"),
            (Method::GET, "/api/v1/synonyms/boothost/C2NR0Q2/installed"),
            (Method::GET, "/api/v1/synonyms/images/nginx/intent"),
            (Method::GET, "/api/v1/synonyms/boothost/a/b/intent"),
            (Method::GET, "/api/v1/synonyms/boothost//intent"),
            (Method::POST, "/api/v1/synonyms/boothost/../installed"),
        ] {
            assert!(!as_(m.clone(), p, None), "{m} {p} must need the token");
        }
    }

    /// Making a node a forge, or stopping it being one, needs the admin token
    /// when one is configured; reading the setting needs the ordinary one
    /// (#272).
    #[test]
    fn forge_mode_is_set_by_the_admin() {
        let auth = AuthConfig { api_token: Some("t".into()), admin_token: Some("a".into()), audit_only: false };
        for path in ["/api/v1/forge", "/api/v1/forge/trust"] {
            let as_ = |m: Method, tok: Option<&str>| decide(&auth, &m, path, None, tok).is_ok();
            assert!(!as_(Method::GET, None));
            assert!(as_(Method::GET, Some("t")));
            for m in [Method::PUT, Method::DELETE] {
                assert!(!as_(m.clone(), Some("t")), "{m} {path}: the api token is not enough");
                assert!(as_(m, Some("a")));
            }
        }
        let p = "/api/v1/forge/default";
        assert!(decide(&auth, &Method::POST, p, None, Some("t")).is_err(), "#290: the api token is not enough");
        assert!(decide(&auth, &Method::POST, p, None, Some("a")).is_ok());
    }
}
