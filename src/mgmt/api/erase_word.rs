//! `/api/v1/erase-word` (#791): the erase word (#788) delivered to a running
//! node with no shell, and what boot-local did with it, readable from
//! outside.
//!
//! A node rebooted onto its own disk stages no forge claim, and its own
//! install-config sits on a filesystem the node has mounted, which the engine
//! does not write under it. So the word asked here is kept in the engine's
//! state, written to `stormblock-state` before the answer, as a release
//! ticket is (#291). `boot-local` reads it at the next boot from the node's
//! own disk, after the staged install-configs and before the node's own
//! install-config, and runs it on the same path and the same terms.
//!
//! - `PUT {volume: "stormcert-data", id, appliance?: "allowed"}`
//!   (destructive): 202, the word kept for the next boot. 400 for a word the
//!   boot would refuse (another volume, no id, an id not of `A-Za-z0-9._-`);
//!   409 `appliance` on a node with boothost records and no `appliance:
//!   allowed`, `already_run` for an id recorded `done`, `not_a_node` with no
//!   state volume.
//! - `GET`: the word waiting (`pending`), each id's outcome
//!   (`erase-words.json`: running, done, absent, refused and why), and what
//!   the last boot did, a word or none (`erase-word-last.json`: the outcome,
//!   the source, why, every place it looked).
//! - `GET /last`: open recovery verdict (`at`, `outcome`) from the durable
//!   state volume, with no word text or bearer review (#821).
//! - `DELETE` (destructive): the waiting word cancelled.

use std::sync::{Arc, OnceLock};

use axum::extract::{Extension, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::json;

use crate::erase_word::{self as ew, Last, Pending, Record, Word};
use crate::mgmt::auth::Caller;
use crate::mgmt::AppState;

pub fn router(state: Arc<AppState>) -> Router {
    Router::new()
        .route("/", get(status).put(ask).delete(cancel))
        .route("/last", get(last_outcome))
        .with_state(state)
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AskRequest {
    pub volume: String,
    pub id: String,
    #[serde(default)]
    pub appliance: Option<String>,
}

fn answer(code: StatusCode, c: &str, message: String) -> Response {
    (code, Json(json!({"code": c, "message": message}))).into_response()
}

fn read_json<T: serde::de::DeserializeOwned>(state: &AppState, name: &str) -> Option<T> {
    let dir = state.config.management.data_dir.as_deref()?;
    serde_json::from_slice(&std::fs::read(std::path::Path::new(dir).join(name)).ok()?).ok()
}

fn write_gate() -> &'static tokio::sync::Mutex<()> {
    static GATE: OnceLock<tokio::sync::Mutex<()>> = OnceLock::new();
    GATE.get_or_init(|| tokio::sync::Mutex::new(()))
}

async fn write_pending_unlocked(state: &AppState, p: &Pending) -> Result<(), String> {
    let dir = state.config.management.data_dir.as_deref().ok_or("no data directory")?;
    let store = state.state_store.get().ok_or("no state volume")?;
    ew::keep(std::path::Path::new(dir), store, p).await
}

async fn durable_pending(state: &AppState) -> Result<Option<Pending>, String> {
    let store = state.state_store.get().ok_or("no state volume")?;
    store.try_get(ew::PENDING).await.map_err(|e| e.to_string())?.map(|bytes|
        serde_json::from_slice(&bytes).map_err(|e| format!("reading durable erase word: {e}"))
    ).transpose()
}

enum PersistWordError {
    Io(String),
    Conflict(String),
}

async fn persist_or_repeat(state: &AppState, mut p: Pending) -> Result<(Pending, Option<String>), PersistWordError> {
    let _gate = write_gate().lock().await;
    let existing = durable_pending(state).await.map_err(PersistWordError::Io)?;
    if let Some(saved) = &existing {
        if saved.id == p.id {
            if saved.pending() && saved.volume == p.volume && saved.appliance == p.appliance {
                return Ok((saved.clone(), None));
            }
            return Err(PersistWordError::Conflict(format!(
                "erase word id {} is already recorded as {}; use a new id", p.id, saved.state
            )));
        }
        if saved.retired_ids.contains(&p.id) {
            return Err(PersistWordError::Conflict(format!(
                "erase word id {} was replaced by a later request; use a new id", p.id
            )));
        }
        p.retired_ids = saved.retired_ids.clone();
        p.retired_ids.push(saved.id.clone());
    }
    let replaced = existing.filter(|saved| saved.pending() && saved.id != p.id).map(|saved| saved.id);
    write_pending_unlocked(state, &p).await.map_err(PersistWordError::Io)?;
    Ok((p, replaced))
}

async fn cancel_pending(state: &AppState) -> Result<Option<Pending>, String> {
    let _gate = write_gate().lock().await;
    let Some(mut p) = durable_pending(state).await?.filter(Pending::pending) else {
        return Ok(None);
    };
    p.state = "cancelled".into();
    write_pending_unlocked(state, &p).await?;
    Ok(Some(p))
}

fn accepted(p: Pending, replaced: Option<String>) -> Response {
    (StatusCode::ACCEPTED,
        Json(json!({"word": p, "replaced": replaced, "runs": "at the next boot from this node's disk"})))
        .into_response()
}

async fn appliance(state: &AppState) -> bool {
    !state.synonyms.read().await.hosts().is_empty()
}

async fn status(State(state): State<Arc<AppState>>) -> Response {
    // The local file is staged before the state-volume write. Only the
    // latter is what the next boot will read and what GET may call pending.
    let word = if state.state_store.get().is_some() {
        match durable_pending(&state).await {
            Ok(word) => word,
            Err(e) => return answer(StatusCode::INTERNAL_SERVER_ERROR, "word", format!("durable erase-word status is unreadable: {e}")),
        }
    } else {
        None
    };
    let record: Record = read_json(&state, ew::RECORD).unwrap_or_default();
    let last: Option<Last> = read_json(&state, ew::LAST);
    Json(json!({
        "pending": word.as_ref().is_some_and(Pending::pending),
        "word": word,
        "record": record,
        "last": last,
        "runs_here": state.state_store.get().is_some(),
        "appliance": appliance(&state).await,
    }))
    .into_response()
}

/// Open, deliberately smaller than `GET /api/v1/erase-word`: only the last
/// boot's verdict and time. Read the state volume itself because a recovered
/// node may have no usable apiserver or local staging copy (#821).
async fn last_outcome(State(state): State<Arc<AppState>>) -> Response {
    let Some(store) = state.state_store.get() else {
        return answer(StatusCode::NOT_FOUND, "no_outcome", "this engine has no state volume".into());
    };
    let bytes = match store.try_get(ew::LAST).await {
        Ok(Some(bytes)) => bytes,
        Ok(None) => return answer(StatusCode::NOT_FOUND, "no_outcome", "no erase-word boot outcome is recorded".into()),
        Err(e) => return answer(StatusCode::INTERNAL_SERVER_ERROR, "outcome", format!("reading durable erase-word outcome: {e}")),
    };
    match serde_json::from_slice::<Last>(&bytes) {
        Ok(last) => Json(json!({"at": last.at, "outcome": last.outcome})).into_response(),
        Err(e) => {
            tracing::error!("reading durable erase-word outcome: {e}");
            answer(StatusCode::INTERNAL_SERVER_ERROR, "outcome", "the saved erase-word outcome is unreadable".into())
        }
    }
}

async fn ask(
    State(state): State<Arc<AppState>>,
    caller: Option<Extension<Caller>>,
    Json(req): Json<AskRequest>,
) -> Response {
    let w = Word { volume: req.volume, id: Some(req.id), appliance: req.appliance };
    let id = match ew::check(&w) {
        Ok(id) => id,
        Err(why) => return answer(StatusCode::BAD_REQUEST, "invalid", format!("the boot would refuse this word: {why}")),
    };
    if state.state_store.get().is_none() {
        return answer(
            StatusCode::CONFLICT,
            "not_a_node",
            format!(
                "the word runs at the next boot of a stormcos node from its own disk; this engine has no {} volume",
                crate::release_erase::STATE_VOLUME
            ),
        );
    }
    let record: Record = read_json(&state, ew::RECORD).unwrap_or_default();
    if let Some(o) = record.get(&id).filter(|o| matches!(o.state.as_str(), "done" | "absent")) {
        return answer(
            StatusCode::CONFLICT,
            "already_run",
            format!("word {id} was run at {} ({}); a word runs once: ask with a new id", o.at, o.state),
        );
    }
    if appliance(&state).await && w.appliance.as_deref() != Some(ew::APPLIANCE_ALLOWED) {
        return answer(StatusCode::CONFLICT, "appliance", ew::appliance_refusal());
    }
    let p = Pending {
        volume: w.volume,
        id: id.clone(),
        appliance: w.appliance,
        state: "pending".into(),
        asked_at: std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0),
        asked_by: caller.map(|Extension(c)| c.0).unwrap_or_else(|| "admin".into()),
        retired_ids: Vec::new(),
    };
    let started = std::time::Instant::now();
    let saving = state.clone();
    let saved = tokio::spawn(async move { persist_or_repeat(&saving, p).await }).await;
    tracing::info!(id = %id, elapsed_ms = started.elapsed().as_millis(), "erase word durable write finished (#820)");
    let (p, replaced) = match saved.unwrap_or_else(|e| Err(PersistWordError::Io(format!("erase word save task: {e}")))) {
        Ok(result) => result,
        Err(PersistWordError::Conflict(e)) => return answer(StatusCode::CONFLICT, "id_conflict", e),
        Err(PersistWordError::Io(e)) => return answer(StatusCode::INTERNAL_SERVER_ERROR, "word", e),
    };
    tracing::warn!("erase word {id} ({}) asked by {}: runs at the next boot (#791)", p.volume, p.asked_by);
    accepted(p, replaced)
}

async fn cancel(State(state): State<Arc<AppState>>) -> Response {
    let saving = state.clone();
    let result = tokio::spawn(async move { cancel_pending(&saving).await }).await
        .unwrap_or_else(|e| Err(format!("erase word cancel task: {e}")));
    match result {
        Ok(Some(p)) => Json(json!({"word": p})).into_response(),
        Ok(None) => answer(StatusCode::NOT_FOUND, "no_word", "no erase word is waiting".into()),
        Err(e) => answer(StatusCode::INTERNAL_SERVER_ERROR, "word", e),
    }
}
