//! `GET/POST /api/v1/releases` — what this appliance publishes, and how to get it.
//!
//! An image on a shelf is not a release. A release is a version somebody can
//! find, a link they can pull it from, a manifest saying what went into it, and
//! notes saying what changed. All four or none: a download with no manifest is
//! a file of unknown provenance, and a manifest with no download is a promise.
//!
//! The bytes are not copied to publish them. A release names a volume the
//! engine already holds, and the download streams straight out of it — so
//! publishing costs a record, and the image that is served is by construction
//! the image that was built.

use std::path::PathBuf;
use std::sync::Arc;

use axum::{
    body::Body,
    extract::{Path, State},
    http::{header, StatusCode},
    response::{Html, IntoResponse, Response},
    routing::get,
    Json, Router,
};
use serde::{Deserialize, Serialize};
use crate::drive::BlockDevice;

use super::ApiError;
use crate::mgmt::config::human_size;
use crate::mgmt::AppState;
use crate::volume::VolumeId;
use crate::volume::catalog::VolumeView;

pub use super::release_stage::StageJob;

/// How much is read from the volume per chunk while streaming a download.
const CHUNK: u64 = 4 * 1024 * 1024;

/// One thing that went into a release.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ManifestEntry {
    /// `binary`, `golden`, `kernel` — whatever the build called it.
    pub kind: String,
    pub name: String,
    /// Content digest. The point of the entry: a name without one says nothing.
    pub digest: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size_bytes: Option<u64>,
    /// Where it came from — a commit, a package version.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provenance: Option<String>,
    /// The component's own version, as it releases itself: `13.4.0`.
    ///
    /// Separate from the digest and from the commit because they answer
    /// different questions. The digest says whether the bytes changed, the
    /// commit says which source produced them, and the version is the only one
    /// a person reads and compares.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    /// What changed in this component since the last release that carried it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notes: Option<String>,
    /// Not in the release's image: a golden a node takes only when asked
    /// (#383, stormcos#276), such as the kernel set's `gpu` and `misc`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub optional: bool,
    /// The image it is, as a node asks for it: `gpu`, `misc`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image: Option<String>,
    /// The kernel it was built for, as `uname -r` says it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kernel: Option<String>,
}

/// A published version.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Release {
    /// `10.21`. Unique here, and what the download URL is keyed on.
    pub version: String,
    /// The volume holding the image. Named rather than copied.
    pub volume: String,
    pub volume_id: uuid::Uuid,
    /// What the whole image hashes to, when the publisher recorded it. Absent
    /// is honest; wrong would not be, so it is never computed on a guess.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub digest: Option<String>,
    /// Seconds since the epoch, as the publisher stated it.
    pub created_unix: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notes: Option<String>,
    #[serde(default)]
    pub manifest: Vec<ManifestEntry>,
}

#[derive(Debug, Deserialize)]
pub struct PublishRequest {
    pub version: String,
    /// Volume id or name.
    pub volume: String,
    #[serde(default)]
    pub digest: Option<String>,
    #[serde(default)]
    pub created_unix: Option<u64>,
    #[serde(default)]
    pub notes: Option<String>,
    #[serde(default)]
    pub manifest: Vec<ManifestEntry>,
    /// Move the release this one replaces down to a tier — `cool`, `cold`.
    ///
    /// The policy lives with whoever publishes, because only they know
    /// whether this build supersedes the last one or sits beside it. Absent,
    /// nothing is demoted and the tiers are left as they are.
    #[serde(default)]
    pub demote_previous: Option<String>,
}

fn releases_path(state: &AppState) -> Option<PathBuf> {
    state
        .config
        .management
        .data_dir
        .as_ref()
        .map(|d| PathBuf::from(d).join("releases.json"))
}

pub(crate) async fn load(state: &AppState) -> Vec<Release> {
    let Some(path) = releases_path(state) else { return Vec::new() };
    let Ok(bytes) = std::fs::read(&path) else { return Vec::new() };
    match serde_json::from_slice(&bytes) {
        Ok(r) => r,
        Err(e) => {
            tracing::warn!("failed to parse {}: {e}", path.display());
            Vec::new()
        }
    }
}

async fn save(state: &AppState, releases: &[Release]) -> Result<(), String> {
    let Some(path) = releases_path(state) else {
        return Err("no management.data_dir configured, so a release cannot be recorded".into());
    };
    let bytes = serde_json::to_vec_pretty(releases).map_err(|e| e.to_string())?;
    // Temp file and rename: a crash mid-write must not leave a truncated index
    // behind, because the index is how anyone finds any of this.
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, &bytes).map_err(|e| format!("{}: {e}", tmp.display()))?;
    std::fs::rename(&tmp, &path).map_err(|e| format!("{}: {e}", path.display()))?;
    Ok(())
}

/// A date, so the index reads like a release page rather than a log line.
fn civil_date(unix: u64) -> String {
    let days = (unix / 86_400) as i64;
    let secs = unix % 86_400;
    // Howard Hinnant's civil_from_days.
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    format!(
        "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}Z",
        secs / 3600,
        (secs % 3600) / 60,
        secs % 60
    )
}

#[derive(Debug, Serialize)]
struct ReleaseSummary {
    version: String,
    volume: String,
    size_bytes: u64,
    size_human: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    digest: Option<String>,
    /// `available` — the image can be downloaded. `archived` — the record
    /// stands, the bytes are gone, and `image.img` answers 410 (#106).
    state: &'static str,
    created: String,
    components: usize,
    has_notes: bool,
    image_url: String,
    manifest_url: String,
    notes_url: String,
}

/// The size of a release's image, or `None` when there is no volume behind it
/// any more.
///
/// The distinction is the whole of #106: eight releases stood in the index
/// with manifests, digests and download links for bytes that had been
/// reclaimed. Nothing said which of those a consumer could actually fetch.
fn size_of(state: &AppState, r: &Release) -> Option<u64> {
    // The download route resolves this same handle. A release made just
    // before this GET must not be reported archived while the background
    // listing publisher is still building its next generation.
    state.volume_catalog.latest()?
        .get_volume_handle(&VolumeId(r.volume_id))
        .map(|handle| handle.capacity_bytes())
}

/// What a release is: something that can be downloaded, or a record of one
/// that could.
///
/// Derived from the current volume catalog. A stored flag
/// would be a second copy of a fact the engine already holds, and it would
/// be wrong after the volume went. On a node whose slab is not attached yet,
/// the release is archived until the bytes are back.
pub const STATE_AVAILABLE: &str = "available";
pub const STATE_ARCHIVED: &str = "archived";

fn state_of(size: Option<u64>) -> &'static str {
    if size.is_some() { STATE_AVAILABLE } else { STATE_ARCHIVED }
}

/// Which published releases name `volume_id`.
///
/// Asked by the shared "what is still using this volume" guard: a release with
/// no volume is a manifest promising a download that cannot happen, so
/// deleting the volume is refused while the release stands. Withdraw the
/// release first — `DELETE /api/v1/releases/{version}` — which is the
/// deliberate act the guard exists to require (#106).
pub async fn naming_volume(state: &AppState, volume_id: uuid::Uuid) -> Vec<String> {
    load(state)
        .await
        .into_iter()
        .filter(|r| r.volume_id == volume_id)
        .map(|r| r.version)
        .collect()
}

/// Every volume a published release names.
pub async fn published_volumes(state: &AppState) -> std::collections::HashSet<uuid::Uuid> {
    load(state).await.into_iter().map(|r| r.volume_id).collect()
}

async fn summarise(state: &AppState, r: &Release) -> ReleaseSummary {
    let size = size_of(state, r);
    let bytes = size.unwrap_or(0);
    ReleaseSummary {
        version: r.version.clone(),
        volume: r.volume.clone(),
        size_bytes: bytes,
        size_human: if size.is_some() { human_size(bytes) } else { "—".to_string() },
        digest: r.digest.clone(),
        state: state_of(size),
        created: civil_date(r.created_unix),
        components: r.manifest.len(),
        has_notes: r.notes.is_some(),
        image_url: format!("/api/v1/releases/{}/image.img", r.version),
        manifest_url: format!("/api/v1/releases/{}/manifest", r.version),
        notes_url: format!("/api/v1/releases/{}/notes", r.version),
    }
}

/// Newest first, which is the order anyone asking "what is current" wants.
fn sorted(mut releases: Vec<Release>) -> Vec<Release> {
    releases.sort_by_key(|r| std::cmp::Reverse(r.created_unix));
    releases
}

async fn index(State(state): State<Arc<AppState>>) -> Response {
    metrics::counter!("stormblock_api_requests_total", "endpoint" => "releases", "method" => "index").increment(1);
    let releases = sorted(load(&state).await);
    let mut items = Vec::with_capacity(releases.len());
    for r in &releases {
        items.push(summarise(&state, r).await);
    }
    let count = items.len();
    Json(serde_json::json!({ "items": items, "count": count })).into_response()
}

/// The same index for a browser, because a download link nobody can click is
/// not much of a download link.
async fn index_html(State(state): State<Arc<AppState>>) -> Response {
    let releases = sorted(load(&state).await);
    let mut rows = String::new();
    for r in &releases {
        let s = summarise(&state, r).await;
        // An archived release keeps its row — the history is the point — but
        // it must not offer a link that 410s. A download nobody can take is
        // exactly the promise #106 is about.
        let image = if s.state == STATE_ARCHIVED {
            "<span class=archived>archived</span>".to_string()
        } else {
            format!("<a href=\"{}\">image.img</a>", s.image_url)
        };
        rows.push_str(&format!(
            "<tr><td><strong>{}</strong></td><td>{}</td><td>{}</td><td>{}</td>\
             <td>{}</td>\
             <td><a href=\"{}.html\">table</a> · <a href=\"{}\">json</a></td>\
             <td>{}</td></tr>",
            html_escape(&s.version),
            s.created,
            s.size_human,
            s.components,
            image,
            s.manifest_url,
            s.manifest_url,
            if s.has_notes {
                format!("<a href=\"{}\">notes</a>", s.notes_url)
            } else {
                "—".to_string()
            },
        ));
    }
    if rows.is_empty() {
        rows = "<tr><td colspan=7><em>nothing published yet</em></td></tr>".into();
    }
    Html(format!(
        "<!doctype html><meta charset=utf-8><title>stormcos releases</title>\
         <style>body{{font:14px/1.5 system-ui,sans-serif;margin:2rem;max-width:60rem}}\
         table{{border-collapse:collapse;width:100%}}\
         th,td{{text-align:left;padding:.4rem .8rem;border-bottom:1px solid #ddd}}\
         th{{font-weight:600;border-bottom:2px solid #999}}\
         .archived{{color:#888;font-style:italic}}</style>\
         <h1>stormcos releases</h1>\
         <table><tr><th>version<th>published<th>size<th>components<th>image<th>manifest<th>notes</tr>\
         {rows}</table>"
    ))
    .into_response()
}


/// `GET /api/v1/releases/{version}/manifest.html` — the manifest as a table,
/// with what changed since the release before it.
///
/// The JSON manifest is the record; this is the thing a person reads. Fifty-four
/// components is too many to diff by eye across two `curl`s, and the question
/// actually being asked at a release is never "what is in it" but "what moved".
/// So every row carries its status against the previous release and the page
/// opens filtered to nothing — type to narrow, or click a status to see only
/// those.
async fn manifest_html(
    State(state): State<Arc<AppState>>,
    Path(version): Path<String>,
) -> Response {
    metrics::counter!("stormblock_api_requests_total", "endpoint" => "releases", "method" => "manifest_html").increment(1);

    let releases = sorted(load(&state).await);
    let Some(this) = releases.iter().find(|r| r.version == version) else {
        return ApiError::not_found(format!("no release {version}"));
    };
    let previous = releases.iter().skip_while(|r| r.version != version).nth(1);

    // Keyed by kind *and* name, for the reason `changes` documents: the same
    // name appears as a binary and as the golden built around it, and keyed by
    // name alone one masks the other.
    let before: std::collections::HashMap<(&str, &str), &ManifestEntry> = previous
        .map(|p| {
            p.manifest
                .iter()
                .map(|m| ((m.kind.as_str(), m.name.as_str()), m))
                .collect()
        })
        .unwrap_or_default();

    let mut entries: Vec<&ManifestEntry> = this.manifest.iter().collect();
    entries.sort_by(|a, b| a.kind.cmp(&b.kind).then(a.name.cmp(&b.name)));

    let mut rows = String::new();
    let (mut n_new, mut n_changed) = (0usize, 0usize);
    for m in &entries {
        let prev = before.get(&(m.kind.as_str(), m.name.as_str()));
        let (status, cls) = match prev {
            None if previous.is_some() => {
                n_new += 1;
                ("new", "new")
            }
            None => ("—", "same"),
            Some(p) if p.digest != m.digest => {
                n_changed += 1;
                ("changed", "changed")
            }
            Some(_) => ("same", "same"),
        };
        // What it changed *from* is the useful half of "changed".
        let was = match prev {
            Some(p) if p.digest != m.digest => {
                let pv = p.version.clone().unwrap_or_else(|| p.digest[..12].to_string());
                format!("<div class=was>was {}</div>", html_escape(&pv))
            }
            _ => String::new(),
        };
        rows.push_str(&format!(
            "<tr class={cls} data-s=\"{cls}\"><td>{}</td><td>{}</td><td>{}{}</td>\
             <td class=num>{}</td><td><code title=\"{}\">{}</code></td><td class=prov>{}</td></tr>",
            html_escape(&m.kind),
            html_escape(&m.name),
            html_escape(m.version.as_deref().unwrap_or("—")),
            was,
            m.size_bytes.map(human_size).unwrap_or_else(|| "—".to_string()),
            html_escape(&m.digest),
            html_escape(&m.digest[..m.digest.len().min(12)]),
            html_escape(m.provenance.as_deref().unwrap_or("—")),
        ));
        let _ = status;
    }

    let since = match previous {
        Some(p) => format!(
            "{} changed, {} new since <strong>{}</strong>",
            n_changed,
            n_new,
            html_escape(&p.version)
        ),
        None => "first release — everything in it is new".to_string(),
    };

    Html(format!(
        "<!doctype html><meta charset=utf-8><title>stormcos {v} manifest</title>\
         <style>body{{font:14px/1.5 system-ui,sans-serif;margin:2rem;max-width:72rem}}\
         table{{border-collapse:collapse;width:100%}}\
         th,td{{text-align:left;padding:.35rem .7rem;border-bottom:1px solid #ddd;vertical-align:top}}\
         th{{font-weight:600;border-bottom:2px solid #999}}\
         code{{font:12px/1.4 ui-monospace,monospace;color:#555}}\
         .num{{text-align:right;white-space:nowrap}}\
         .prov{{color:#666;font-size:12px;word-break:break-all;max-width:22rem}}\
         .was{{color:#a60;font-size:12px}}\
         tr.changed td:first-child{{box-shadow:inset 3px 0 #d80}}\
         tr.new td:first-child{{box-shadow:inset 3px 0 #0a0}}\
         .bar{{margin:.8rem 0;display:flex;gap:.5rem;align-items:center;flex-wrap:wrap}}\
         input,button{{font:inherit;padding:.25rem .5rem}}\
         button{{cursor:pointer}} button.on{{background:#333;color:#fff}}\
         .muted{{color:#666}}</style>\
         <h1>stormcos {v} <span class=muted>manifest</span></h1>\
         <p class=muted>{n} components · {since} · \
         <a href=\"/api/v1/releases/index.html\">all releases</a> · \
         <a href=\"/api/v1/releases/{v}/manifest\">json</a> · \
         <a href=\"/api/v1/releases/{v}/notes\">notes</a></p>\
         <div class=bar><input id=q placeholder=\"filter by name, kind, version or digest\" size=44>\
         <button data-f=all class=on>all</button>\
         <button data-f=changed>changed</button>\
         <button data-f=new>new</button></div>\
         <table><tr><th>kind<th>name<th>version<th class=num>size<th>digest<th>provenance</tr>\
         {rows}</table>\
         <script>\
         var f='all';\
         function apply(){{var t=document.getElementById('q').value.toLowerCase();\
         document.querySelectorAll('tbody tr').forEach(function(r){{\
         var okf=(f=='all'||r.dataset.s==f);\
         var okt=(!t||r.textContent.toLowerCase().indexOf(t)>=0);\
         r.style.display=(okf&&okt)?'':'none';}});}}\
         document.getElementById('q').addEventListener('input',apply);\
         document.querySelectorAll('button[data-f]').forEach(function(b){{\
         b.addEventListener('click',function(){{f=b.dataset.f;\
         document.querySelectorAll('button[data-f]').forEach(function(x){{x.classList.remove('on')}});\
         b.classList.add('on');apply();}});}});\
         </script>",
        v = html_escape(&this.version),
        n = entries.len(),
        since = since,
        rows = rows,
    ))
    .into_response()
}

fn html_escape(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}

async fn get_one(State(state): State<Arc<AppState>>, Path(version): Path<String>) -> Response {
    let releases = load(&state).await;
    match releases.iter().find(|r| r.version == version) {
        Some(r) => {
            let size = size_of(&state, r);
            Json(serde_json::json!({
                "release": r,
                "state": state_of(size),
                "size_bytes": size.unwrap_or(0),
                "size_human": size.map(human_size).unwrap_or_else(|| "\u{2014}".to_string()),
                "created": civil_date(r.created_unix),
                "image_url": format!("/api/v1/releases/{version}/image.img"),
            }))
            .into_response()
        }
        None => ApiError::not_found(format!("no release {version}")),
    }
}

async fn manifest(State(state): State<Arc<AppState>>, Path(version): Path<String>) -> Response {
    let releases = load(&state).await;
    match releases.iter().find(|r| r.version == version) {
        Some(r) => Json(serde_json::json!({
            "version": r.version,
            "count": r.manifest.len(),
            "items": r.manifest,
        }))
        .into_response(),
        None => ApiError::not_found(format!("no release {version}")),
    }
}

#[derive(Debug, Serialize)]
struct ComponentChange {
    kind: String,
    name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    from_version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    to_version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    from_provenance: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    to_provenance: Option<String>,
    from_digest: String,
    to_digest: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    notes: Option<String>,
}

/// `GET /api/v1/releases/{version}/changes[?since=X]` — what moved.
///
/// The manifest says what a release is made of; this says how it differs from
/// the one before it, which is the question anyone actually asks of a release.
/// Comparison is by content digest, so a component rebuilt from the same source
/// with the same result is *not* a change — a rebuild is not news, and a list
/// that says otherwise is one nobody reads twice.
///
/// `since` names a specific release to compare against; without it the
/// comparison is against the release published immediately before this one.
async fn changes(
    State(state): State<Arc<AppState>>,
    Path(version): Path<String>,
    axum::extract::Query(q): axum::extract::Query<std::collections::HashMap<String, String>>,
) -> Response {
    metrics::counter!("stormblock_api_requests_total", "endpoint" => "releases", "method" => "changes").increment(1);

    let releases = sorted(load(&state).await);
    let Some(this) = releases.iter().find(|r| r.version == version) else {
        return ApiError::not_found(format!("no release {version}"));
    };

    let previous = match q.get("since") {
        Some(want) => match releases.iter().find(|r| &r.version == want) {
            Some(r) => Some(r),
            None => return ApiError::not_found(format!("no release {want} to compare against")),
        },
        // `sorted` is newest first, so the one after this is the one before it.
        None => releases
            .iter()
            .skip_while(|r| r.version != version)
            .nth(1),
    };

    let Some(previous) = previous else {
        // The first release changed everything, and saying so beats an empty
        // diff that reads as "nothing happened".
        return Json(serde_json::json!({
            "version": this.version,
            "since": serde_json::Value::Null,
            "first_release": true,
            "added": this.manifest.iter().map(|m| serde_json::json!({
                "kind": m.kind, "name": m.name,
                "version": m.version, "provenance": m.provenance, "digest": m.digest,
            })).collect::<Vec<_>>(),
            "removed": Vec::<String>::new(),
            "changed": Vec::<String>::new(),
            "unchanged": 0,
        }))
        .into_response();
    };

    // Keyed by kind *and* name. A name alone is not unique: the same component
    // appears as the binary that was compiled and as the golden built around
    // it — `binary stormpump` and `golden stormpump` are two different things
    // that change for different reasons, and eight of the names in a stormcos
    // manifest are like that. Keyed by name only, one silently masks the other
    // and the diff compares the wrong pair.
    let before: std::collections::HashMap<(&str, &str), &ManifestEntry> = previous
        .manifest
        .iter()
        .map(|m| ((m.kind.as_str(), m.name.as_str()), m))
        .collect();
    let after: std::collections::HashMap<(&str, &str), &ManifestEntry> = this
        .manifest
        .iter()
        .map(|m| ((m.kind.as_str(), m.name.as_str()), m))
        .collect();

    let mut changed = Vec::new();
    let mut added = Vec::new();
    let mut unchanged = 0usize;
    for m in &this.manifest {
        match before.get(&(m.kind.as_str(), m.name.as_str())) {
            None => added.push(serde_json::json!({
                "kind": m.kind, "name": m.name,
                "version": m.version, "provenance": m.provenance, "digest": m.digest,
            })),
            Some(old) if old.digest != m.digest => changed.push(ComponentChange {
                kind: m.kind.clone(),
                name: m.name.clone(),
                from_version: old.version.clone(),
                to_version: m.version.clone(),
                from_provenance: old.provenance.clone(),
                to_provenance: m.provenance.clone(),
                from_digest: old.digest.clone(),
                to_digest: m.digest.clone(),
                notes: m.notes.clone(),
            }),
            Some(_) => unchanged += 1,
        }
    }
    let removed: Vec<_> = previous
        .manifest
        .iter()
        .filter(|m| !after.contains_key(&(m.kind.as_str(), m.name.as_str())))
        .map(|m| serde_json::json!({
            "kind": m.kind, "name": m.name,
            "version": m.version, "provenance": m.provenance, "digest": m.digest,
        }))
        .collect();

    changed.sort_by(|a, b| (a.name.as_str(), a.kind.as_str()).cmp(&(b.name.as_str(), b.kind.as_str())));
    Json(serde_json::json!({
        "version": this.version,
        "since": previous.version,
        "changed": changed,
        "added": added,
        "removed": removed,
        "unchanged": unchanged,
    }))
    .into_response()
}

async fn notes(State(state): State<Arc<AppState>>, Path(version): Path<String>) -> Response {
    let releases = load(&state).await;
    match releases.iter().find(|r| r.version == version) {
        Some(r) => match &r.notes {
            Some(n) => (
                [(header::CONTENT_TYPE, "text/markdown; charset=utf-8")],
                n.clone(),
            )
                .into_response(),
            None => ApiError::not_found(format!("release {version} has no notes")),
        },
        None => ApiError::not_found(format!("no release {version}")),
    }
}

/// Stream the image straight out of the volume.
///
/// Nothing is staged: the bytes a caller downloads are read from the volume the
/// release names, so the file they get is the image the engine is serving over
/// NVMe/TCP at the same moment, not a copy that may have drifted from it.
async fn download(
    State(state): State<Arc<AppState>>,
    Path(version): Path<String>,
    headers: axum::http::HeaderMap,
) -> Response {
    metrics::counter!("stormblock_api_requests_total", "endpoint" => "releases", "method" => "download").increment(1);

    let releases = load(&state).await;
    let Some(release) = releases.into_iter().find(|r| r.version == version) else {
        return ApiError::not_found(format!("no release {version}"));
    };

    let device = state.volume_catalog.latest()
        .and_then(|c| c.get_volume_handle(&VolumeId(release.volume_id)));
    let Some(device) = device else {
        // **410, not 404.** The release exists — its manifest, notes and
        // digests are right here — and what is gone is the image. A 404 says
        // "no such release", which sends a consumer looking for a typo in a
        // version that is on the index page in front of them (#106). Gone
        // says what actually happened and that retrying will not help.
        return (
            StatusCode::GONE,
            Json(serde_json::json!({
                "error": format!(
                    "release {version} is archived: the volume it names ({}) is no longer on \
                     this node, so there is nothing to download. Its manifest and notes stand \
                     as the record of what it contained.",
                    release.volume
                ),
                "code": 410,
                "state": STATE_ARCHIVED,
                "version": version,
                "manifest_url": format!("/api/v1/releases/{version}/manifest"),
            })),
        )
            .into_response();
    };

    serve_device(device, &headers, release.version.clone(), format!("stormcos-{version}.img"))
}

/// Stream a volume's bytes, honouring one `Range` (a release image, #106; a
/// golden's content to forge, #143). `label` names it in a read error's log
/// line; `filename` is the attachment's name.
pub(crate) fn serve_device(
    device: Arc<crate::volume::thin::ThinVolumeHandle>,
    headers: &axum::http::HeaderMap,
    label: String,
    filename: String,
) -> Response {
    if !device.is_sealed() {
        return (StatusCode::CONFLICT, "volume is no longer sealed").into_response();
    }
    let seal_epoch = device.seal_epoch();
    let capacity = device.capacity_bytes();

    // A 32 GB download that cannot resume is one dropped connection away from
    // starting over, so a range is honoured rather than ignored. Ignoring it is
    // legal — the client gets 200 and the whole image — but it is legal in the
    // way that is worst for the caller: they asked for a slice and are handed
    // thirty-two gigabytes.
    let (start, end) = match headers
        .get(header::RANGE)
        .and_then(|v| v.to_str().ok())
        .map(|raw| parse_range(raw, capacity))
    {
        None | Some(RangeSpec::Whole) => (0, capacity.saturating_sub(1)),
        Some(RangeSpec::Partial { start, end }) => (start, end),
        Some(RangeSpec::Unsatisfiable) => {
            return (
                StatusCode::RANGE_NOT_SATISFIABLE,
                [(header::CONTENT_RANGE, format!("bytes */{capacity}"))],
                format!("the image is {capacity} bytes"),
            )
                .into_response();
        }
    };
    let partial = (start, end) != (0, capacity.saturating_sub(1));
    let length = end.saturating_sub(start) + 1;

    let stream = futures_util::stream::unfold((device, start), move |(dev, offset)| {
        let label = label.clone();
        async move {
            if offset > end {
                return None;
            }
            // Deletion takes this gate exclusively before it frees the
            // volume's slots. Keep it for the physical read so a streamed
            // chunk cannot come from slots reclaimed midway through I/O.
            let _seal = dev.hold_seal_stable().await;
            if dev.refused().is_some() || !dev.is_sealed() || dev.seal_epoch() != seal_epoch {
                let error = format!("{label}: seal changed during download");
                return Some((Err(std::io::Error::other(error)), (dev, end + 1)));
            }
            let len = CHUNK.min(end - offset + 1) as usize;
            // Read an aligned window and hand back the slice that was asked
            // for. The volume underneath may be a device opened O_DIRECT,
            // where an offset, a length or a buffer address that is not a
            // multiple of the block size is EINVAL — and a byte range from
            // an HTTP client is arbitrary on all three counts. Serving a
            // range is not a reason to issue an I/O no device would accept.
            let bs = dev.block_size().max(1) as u64;
            let aligned_start = offset - (offset % bs);
            let skip = (offset - aligned_start) as usize;
            let span = ((skip + len) as u64).div_ceil(bs) * bs;
            let mut buf = crate::drive::dma::DmaBuf::zeroed(span as usize);
            match dev.read_uncached(aligned_start, &mut buf).await {
                Ok(n) if n >= skip + len && dev.refused().is_none() && dev.is_sealed() && dev.seal_epoch() == seal_epoch => Some((
                    Ok::<_, std::io::Error>(bytes::Bytes::copy_from_slice(
                        &buf[skip..skip + len],
                    )),
                    (dev, offset + len as u64),
                )),
                Ok(_) if dev.refused().is_some() || !dev.is_sealed() || dev.seal_epoch() != seal_epoch => {
                    let error = format!("{label}: seal changed during download");
                    Some((Err(std::io::Error::other(error)), (dev, end + 1)))
                }
                Ok(n) => {
                    let error = format!("short download read at {aligned_start}: wanted {} bytes, got {n}", skip + len);
                    tracing::error!(what = %label, offset, "{error}");
                    Some((Err(std::io::Error::other(error)), (dev, end + 1)))
                }
                Err(e) => {
                    // Ending the body early is the only signal available
                    // mid-stream; say why on the way out so it is not a silent
                    // truncation.
                    tracing::error!(
                        what = %label, offset,
                        "download failed while reading the volume: {e}"
                    );
                    Some((Err(std::io::Error::other(e.to_string())), (dev, end + 1)))
                }
            }
        }
    });

    let mut hdrs = axum::http::HeaderMap::new();
    let set = |h: &mut axum::http::HeaderMap, k: header::HeaderName, v: String| {
        if let Ok(val) = axum::http::HeaderValue::from_str(&v) {
            h.insert(k, val);
        }
    };
    set(&mut hdrs, header::CONTENT_TYPE, "application/octet-stream".into());
    set(&mut hdrs, header::CONTENT_LENGTH, length.to_string());
    set(&mut hdrs, header::ACCEPT_RANGES, "bytes".into());
    set(
        &mut hdrs,
        header::CONTENT_DISPOSITION,
        format!("attachment; filename=\"{filename}\""),
    );
    let status = if partial {
        set(
            &mut hdrs,
            header::CONTENT_RANGE,
            format!("bytes {start}-{end}/{capacity}"),
        );
        StatusCode::PARTIAL_CONTENT
    } else {
        StatusCode::OK
    };

    (status, hdrs, Body::from_stream(stream)).into_response()
}

/// What a `Range` header asked for, once resolved against the real size.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum RangeSpec {
    /// No usable range, or one covering everything: serve 200.
    Whole,
    /// Inclusive byte offsets, both already clamped to the image.
    Partial { start: u64, end: u64 },
    /// Asked for something that is not there: 416.
    Unsatisfiable,
}

/// Parse a single `bytes=` range.
///
/// Only one range is honoured. Multi-range replies are a multipart body that
/// nothing downloading a disk image asks for, and answering the first range of
/// several would be a quiet lie about what was sent — so a multi-range request
/// falls back to the whole image, which is what RFC 9110 permits and what a
/// caller can actually use.
pub(crate) fn parse_range(raw: &str, total: u64) -> RangeSpec {
    if total == 0 {
        return RangeSpec::Unsatisfiable;
    }
    let Some(spec) = raw.trim().strip_prefix("bytes=") else {
        return RangeSpec::Whole;
    };
    if spec.contains(',') {
        return RangeSpec::Whole;
    }
    let Some((from, to)) = spec.split_once('-') else {
        return RangeSpec::Whole;
    };
    let (from, to) = (from.trim(), to.trim());

    let (start, end) = if from.is_empty() {
        // `bytes=-N`: the last N bytes. N of 0 asks for nothing.
        let Ok(n) = to.parse::<u64>() else { return RangeSpec::Whole };
        if n == 0 {
            return RangeSpec::Unsatisfiable;
        }
        (total.saturating_sub(n), total - 1)
    } else {
        let Ok(start) = from.parse::<u64>() else { return RangeSpec::Whole };
        if start >= total {
            return RangeSpec::Unsatisfiable;
        }
        let end = if to.is_empty() {
            total - 1
        } else {
            match to.parse::<u64>() {
                Ok(e) => e.min(total - 1),
                Err(_) => return RangeSpec::Whole,
            }
        };
        if end < start {
            return RangeSpec::Unsatisfiable;
        }
        (start, end)
    };

    if start == 0 && end == total - 1 {
        RangeSpec::Whole
    } else {
        RangeSpec::Partial { start, end }
    }
}

/// Whether a version can be a version.
///
/// It ends up in a URL path and in a filename, so the things that would make it
/// stop being one path segment are refused here rather than discovered later by
/// whatever is asked to serve it.
fn check_version(version: &str) -> Result<(), &'static str> {
    let v = version.trim();
    if v.is_empty() {
        return Err("a release needs a version");
    }
    if v != version {
        return Err("a version may not begin or end with whitespace");
    }
    if v.contains('/') || v.contains('\\') || v.contains("..") {
        return Err("a version may not contain '/', '\\' or '..'");
    }
    if v.starts_with('.') {
        return Err("a version may not begin with '.'");
    }
    if v.chars().any(|c| c.is_control()) {
        return Err("a version may not contain control characters");
    }
    Ok(())
}

async fn publish(State(state): State<Arc<AppState>>, Json(req): Json<PublishRequest>) -> Response {
    metrics::counter!("stormblock_api_requests_total", "endpoint" => "releases", "method" => "publish").increment(1);

    if let Err(why) = check_version(&req.version) {
        return ApiError::bad_request(why);
    }

    let (volume_id, handle) = {
        let vm = state.volume_manager.lock().await;
        match vm.find_volume(&req.volume).await {
            Some(id) => {
                (id, vm.get_volume_handle(&id))
            }
            None => return ApiError::not_found(format!("no volume {}", req.volume)),
        }
    };
    let volume_name = match handle {
        Some(h) => h.name().await,
        None => req.volume.clone(),
    };

    let created_unix = req.created_unix.unwrap_or_else(|| {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0)
    });

    let demote_previous = req.demote_previous.clone();
    let release = Release {
        version: req.version.clone(),
        volume: volume_name,
        volume_id: volume_id.0,
        digest: req.digest,
        created_unix,
        notes: req.notes,
        manifest: req.manifest,
    };

    let mut releases = load(&state).await;
    // Republishing a version replaces its record rather than adding a second:
    // two rows with one version is an index nobody can read.
    releases.retain(|r| r.version != release.version);
    releases.push(release.clone());
    if let Err(e) = save(&state, &releases).await {
        return ApiError::internal(format!("failed to record the release: {e}"));
    }

    tracing::info!(
        version = %release.version, volume = %release.volume,
        components = release.manifest.len(), "published a release"
    );

    // Demote what this one replaces, if the publisher asked for it. Shared
    // extents are copied rather than moved, so what the new image still uses
    // stays on the fast tier and what only the old one used gives its space
    // back — which is the whole point of doing it here rather than by hand.
    let mut demoting = serde_json::Value::Null;
    if let Some(ref tier_name) = demote_previous {
        let Some(tier) = super::slabs::parse_tier(tier_name) else {
            return ApiError::bad_request(format!(
                "invalid demote_previous tier '{tier_name}' (hot, warm, cool, cold)"
            ));
        };
        let previous = sorted(releases.clone())
            .into_iter()
            .find(|r| r.version != release.version && r.volume_id != release.volume_id);
        if let Some(prev) = previous {
            demoting = serde_json::json!({
                "version": prev.version,
                "volume": prev.volume,
                "to_tier": tier.to_string(),
            });
            tracing::info!(
                superseded = %prev.version, by = %release.version, tier = %tier,
                "demoting the release this one replaces"
            );
            let vm_handle = state.volume_manager.clone();
            let prev_id = VolumeId(prev.volume_id);
            tokio::spawn(async move {
                let mut vm = vm_handle.lock().await;
                if let Err(e) = vm.retier_volume(prev_id, tier).await {
                    tracing::error!(volume = %prev_id, "demotion failed: {e}");
                }
            });
        }
    }

    let mut body = serde_json::to_value(summarise(&state, &release).await)
        .unwrap_or_else(|_| serde_json::json!({}));
    if let Some(obj) = body.as_object_mut() {
        obj.insert("demoting".into(), demoting);
    }
    (StatusCode::CREATED, Json(body)).into_response()
}

async fn unpublish(State(state): State<Arc<AppState>>, Path(version): Path<String>) -> Response {
    let mut releases = load(&state).await;
    let before = releases.len();
    releases.retain(|r| r.version != version);
    if releases.len() == before {
        return ApiError::not_found(format!("no release {version}"));
    }
    if let Err(e) = save(&state, &releases).await {
        return ApiError::internal(format!("failed to update the index: {e}"));
    }
    // The volume is left alone. Withdrawing a release says "stop offering
    // this", not "destroy it": the two are different decisions and only one of
    // them is reversible.
    tracing::info!(version = %version, "withdrew a release; its volume is untouched");
    StatusCode::NO_CONTENT.into_response()
}

pub fn router(state: Arc<AppState>) -> Router {
    Router::new()
        .route("/", get(index).post(publish))
        .route("/index.html", get(index_html))
        .route("/{version}", get(get_one).delete(unpublish))
        .route("/{version}/manifest", get(manifest))
        .route("/{version}/manifest.html", get(manifest_html))
        .route("/{version}/notes", get(notes))
        .route("/{version}/changes", get(changes))
        .route("/{version}/image.img", get(download))
        // Staging the next release on this node (#122).
        .route("/generations", get(super::release_stage::get_generations))
        .route("/rollback", axum::routing::post(super::release_stage::post_rollback))
        .route(
            "/{version}/stage",
            get(super::release_stage::get_stage)
                .post(super::release_stage::post_stage)
                .delete(super::release_stage::delete_stage),
        )
        .route("/{version}/activate", axum::routing::post(super::release_stage::post_activate))
        .with_state(state)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The index shows a date, not a number of seconds, and the conversion is
    /// the one place that could quietly be wrong for years.
    #[test]
    fn dates_render() {
        assert_eq!(civil_date(0), "1970-01-01T00:00:00Z");
        assert_eq!(civil_date(1_756_800_000), "2025-09-02T08:00:00Z");
        // A leap day, which is where a hand-rolled calendar goes wrong.
        assert_eq!(civil_date(1_709_164_800), "2024-02-29T00:00:00Z");
    }

    /// A release is what it can still do, not what it was recorded as. The
    /// eight orphans on forge were `available` by their records and archived
    /// in fact, and nothing reconciled the two because nothing derived it
    /// (#106).
    #[test]
    fn a_release_with_no_volume_is_archived() {
        assert_eq!(state_of(Some(34_359_738_368)), STATE_AVAILABLE);
        // Zero bytes is still a volume — an empty image is a build that
        // produced nothing, which is a different problem and not this one.
        assert_eq!(state_of(Some(0)), STATE_AVAILABLE);
        assert_eq!(state_of(None), STATE_ARCHIVED);
    }

    const TOTAL: u64 = 34_359_738_368;

    /// The ordinary cases a downloader sends.
    #[test]
    fn ranges_resolve() {
        assert_eq!(
            parse_range("bytes=0-99", TOTAL),
            RangeSpec::Partial { start: 0, end: 99 }
        );
        // Open-ended: resume from where the last attempt stopped.
        assert_eq!(
            parse_range("bytes=1048576-", TOTAL),
            RangeSpec::Partial { start: 1_048_576, end: TOTAL - 1 }
        );
        // Suffix: the last N bytes, which is how a backup GPT gets read.
        assert_eq!(
            parse_range("bytes=-512", TOTAL),
            RangeSpec::Partial { start: TOTAL - 512, end: TOTAL - 1 }
        );
        // An end past the image is clamped, not refused.
        assert_eq!(
            parse_range("bytes=0-99999999999999", TOTAL),
            RangeSpec::Whole
        );
        assert_eq!(
            parse_range("bytes=10-99999999999999", TOTAL),
            RangeSpec::Partial { start: 10, end: TOTAL - 1 }
        );
    }

    /// A range covering the whole thing is served as 200, not as a 206 that
    /// claims to be a slice of itself.
    #[test]
    fn a_range_over_everything_is_not_partial() {
        assert_eq!(parse_range("bytes=0-", TOTAL), RangeSpec::Whole);
        assert_eq!(parse_range(&format!("bytes=0-{}", TOTAL - 1), TOTAL), RangeSpec::Whole);
        assert_eq!(parse_range(&format!("bytes=-{TOTAL}"), TOTAL), RangeSpec::Whole);
    }

    /// Asking for something that is not there earns a 416, and everything the
    /// parser cannot make sense of falls back to the whole image rather than
    /// to a guess.
    #[test]
    fn unsatisfiable_and_unparseable_are_different() {
        assert_eq!(parse_range("bytes=34359738368-", TOTAL), RangeSpec::Unsatisfiable);
        assert_eq!(parse_range("bytes=99-10", TOTAL), RangeSpec::Unsatisfiable);
        assert_eq!(parse_range("bytes=-0", TOTAL), RangeSpec::Unsatisfiable);
        assert_eq!(parse_range("bytes=0-99", 0), RangeSpec::Unsatisfiable);

        for junk in ["", "items=0-99", "bytes=abc-def", "bytes=", "bytes=1-2-3"] {
            assert_eq!(parse_range(junk, TOTAL), RangeSpec::Whole, "{junk:?}");
        }
        // Several ranges at once: answered whole rather than with the first of
        // them, which would be a quiet lie about what was sent.
        assert_eq!(parse_range("bytes=0-99,200-299", TOTAL), RangeSpec::Whole);
    }

    fn entry(name: &str, digest: &str, version: &str) -> ManifestEntry {
        ManifestEntry {
            kind: "binary".into(),
            name: name.into(),
            digest: digest.into(),
            size_bytes: None,
            provenance: Some(format!("{name}@abc1234")),
            version: Some(version.into()),
            notes: None,
            optional: false,
            image: None,
            kernel: None,
        }
    }

    /// The same name under two kinds is two components, not one.
    ///
    /// A stormcos manifest has eight of these — `stormblock`, `stormpump` and
    /// six more each appear as the binary that was compiled and as the golden
    /// built around it. They change for different reasons and at different
    /// times. Keyed by name alone one masks the other, and a diff reports the
    /// wrong pair while looking perfectly reasonable.
    #[test]
    fn a_name_under_two_kinds_is_two_components() {
        let mut bin_old = entry("stormpump", "aaaa", "0.1.0");
        bin_old.kind = "binary".into();
        let mut gold_old = entry("stormpump", "bbbb", "0.1.0");
        gold_old.kind = "golden".into();

        let mut bin_new = entry("stormpump", "cccc", "0.2.0");
        bin_new.kind = "binary".into();
        let mut gold_new = entry("stormpump", "bbbb", "0.1.0");
        gold_new.kind = "golden".into();

        let old = [bin_old, gold_old];
        let new = [bin_new, gold_new];

        let before: std::collections::HashMap<(&str, &str), &ManifestEntry> = old
            .iter()
            .map(|m| ((m.kind.as_str(), m.name.as_str()), m))
            .collect();
        assert_eq!(before.len(), 2, "both rows must survive being indexed");

        let changed: Vec<&str> = new
            .iter()
            .filter(|m| {
                before
                    .get(&(m.kind.as_str(), m.name.as_str()))
                    .is_some_and(|o| o.digest != m.digest)
            })
            .map(|m| m.kind.as_str())
            .collect();
        assert_eq!(
            changed,
            vec!["binary"],
            "the binary moved and the golden did not; keyed by name, one hides the other"
        );
    }

    /// A rebuild is not news. Comparison is by digest, so a component built
    /// again from the same source with the same bytes must not appear in a
    /// change list — a release note padded with things that did not change is
    /// one nobody reads twice.
    #[test]
    fn only_a_different_digest_counts_as_a_change() {
        let old = [
            entry("stormblock", "aaaa", "13.3.0"),
            entry("rustkube", "bbbb", "0.7.35"),
            entry("gone", "cccc", "1.0.0"),
        ];
        let new = [
            entry("stormblock", "dddd", "13.4.0"),
            entry("rustkube", "bbbb", "0.7.35"),
            entry("arrived", "eeee", "0.1.0"),
        ];

        let before: std::collections::HashMap<&str, &ManifestEntry> =
            old.iter().map(|m| (m.name.as_str(), m)).collect();
        let after: std::collections::HashMap<&str, &ManifestEntry> =
            new.iter().map(|m| (m.name.as_str(), m)).collect();

        let changed: Vec<&str> = new
            .iter()
            .filter(|m| before.get(m.name.as_str()).is_some_and(|o| o.digest != m.digest))
            .map(|m| m.name.as_str())
            .collect();
        let added: Vec<&str> = new
            .iter()
            .filter(|m| !before.contains_key(m.name.as_str()))
            .map(|m| m.name.as_str())
            .collect();
        let removed: Vec<&str> = old
            .iter()
            .filter(|m| !after.contains_key(m.name.as_str()))
            .map(|m| m.name.as_str())
            .collect();
        let unchanged = new
            .iter()
            .filter(|m| before.get(m.name.as_str()).is_some_and(|o| o.digest == m.digest))
            .count();

        assert_eq!(changed, vec!["stormblock"], "only the one whose bytes moved");
        assert_eq!(added, vec!["arrived"]);
        assert_eq!(removed, vec!["gone"]);
        assert_eq!(unchanged, 1, "rustkube was rebuilt to the same bytes");
    }

    /// A version is a path segment and a filename, so anything that would stop
    /// it being one is refused where it is published rather than wherever it is
    /// later interpreted.
    #[test]
    fn a_version_cannot_escape_its_url() {
        for good in ["10.21", "10.21-rc1", "2026.09.02"] {
            assert!(check_version(good).is_ok(), "{good} should be allowed");
        }
        for bad in ["", "  ", "..", "../etc/passwd", "10/21", ".hidden", "10.21 ", "a\u{7f}b"] {
            assert!(check_version(bad).is_err(), "{bad:?} should be refused");
        }
    }
}
