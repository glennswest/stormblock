//! `/api/v1/container-storage` (#877): what a container runtime (stormpod, a
//! containers/storage driver in podman) calls. `docs/container-storage.md` is
//! the reference; the work is in `mgmt::containers`.
//!
//! - `GET /`: the driver, the filesystem, counts, usage, quota.
//! - `POST /images {reference}`: a pull, `202` with its job (`201` with the
//!   image, asked to `wait`; `200` when a digest is here already). `GET
//!   /images[?reference=]`, `GET|DELETE /images/{digest or name}`,
//!   `GET /pulls`, `GET /pulls/{id}`.
//! - `POST /layers {image|parent, kind}`: a root, a layer or a data volume.
//!   `GET /layers[?kind=]`, `GET|DELETE /layers/{id}`.
//! - `POST|DELETE /layers/{id}/attach`: its block device.
//! - `PUT /layers/{id}/diff`: a layer's tar unpacked into it; `POST
//!   …/seal`; `POST …/commit`; `PUT …/size`.

use std::sync::Arc;

use axum::body::Body;
use axum::extract::{DefaultBodyLimit, Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post, put};
use axum::{Json, Router};
use futures_util::StreamExt;
use serde::Deserialize;
use serde_json::json;

use crate::mgmt::containers::{self, CommitRequest, CreateRequest, Diff, Fail, Kind, PullRequest, Started};
use crate::mgmt::AppState;

type St = State<Arc<AppState>>;

pub fn router(state: Arc<AppState>) -> Router {
    Router::new()
        .route("/", get(info))
        .route("/images", get(images).post(pull))
        .route("/images/{key}", get(image).delete(delete_image))
        .route("/pulls", get(pulls))
        .route("/pulls/{id}", get(pull_job))
        .route("/layers", get(layers).post(create))
        .route("/layers/{id}", get(layer).delete(delete))
        .route("/layers/{id}/attach", post(attach).get(attached).delete(detach))
        .route("/layers/{id}/diff", put(diff).layer(DefaultBodyLimit::disable()))
        .route("/layers/{id}/seal", post(seal))
        .route("/layers/{id}/commit", post(commit))
        .route("/layers/{id}/size", put(size))
        .with_state(state)
}

impl IntoResponse for Fail {
    fn into_response(self) -> Response {
        let code = StatusCode::from_u16(self.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
        (code, Json(json!({ "error": self.message, "code": code.as_u16(), "reason": self.reason }))).into_response()
    }
}

/// Work that goes on to its end when the caller hangs up: a volume half made
/// is nobody's.
async fn whole<T: Send + 'static>(work: impl std::future::Future<Output = Result<T, Fail>> + Send + 'static) -> Result<T, Fail> {
    crate::lockwatch::spawn_whole(work)
        .await
        .unwrap_or_else(|e| Err(Fail { status: 500, reason: "internal", message: e.to_string() }))
}

async fn info(State(state): St) -> Response {
    Json(containers::info(&state).await).into_response()
}

#[derive(Deserialize)]
struct ImagesQuery {
    #[serde(default)]
    reference: Option<String>,
}

async fn images(State(state): St, Query(q): Query<ImagesQuery>) -> Response {
    let found = match &q.reference {
        Some(r) => state.containers.image(r).into_iter().collect(),
        None => containers::images(&state),
    };
    let items: Vec<_> = found.iter().map(|i| containers::image_json(&state, i, false)).collect();
    Json(json!({ "count": items.len(), "items": items })).into_response()
}

async fn image(State(state): St, Path(key): Path<String>) -> Response {
    match state.containers.image(&key) {
        Some(i) => Json(containers::image_json(&state, &i, true)).into_response(),
        None => super::ApiError::not_found(format!("no image {key}")),
    }
}

async fn pull(State(state): St, Json(req): Json<PullRequest>) -> Result<Response, Fail> {
    metrics::counter!("stormblock_api_requests_total", "endpoint" => "container-storage", "method" => "pull").increment(1);
    let wait = req.wait;
    let job = match containers::pull(&state, req).await? {
        Started::Here(i) => return Ok(Json(containers::image_json(&state, &i, true)).into_response()),
        Started::Pull(p) => p,
    };
    if !wait {
        return Ok((StatusCode::ACCEPTED, Json(job)).into_response());
    }
    let gone = || Fail { status: 500, reason: "internal", message: format!("pull {} is not known any more", job.id) };
    let ended = state.containers.pull_ended(&job.id).await.ok_or_else(gone)?;
    if let Some(e) = ended.failure {
        return Err(e);
    }
    let image = ended.image.and_then(|d| state.containers.image(&d)).ok_or_else(gone)?;
    Ok((StatusCode::CREATED, Json(containers::image_json(&state, &image, true))).into_response())
}

async fn pulls(State(state): St) -> Response {
    let items = state.containers.pulls();
    Json(json!({ "count": items.len(), "items": items })).into_response()
}

async fn pull_job(State(state): St, Path(id): Path<uuid::Uuid>) -> Response {
    match state.containers.pull(&id) {
        Some(p) => Json(p).into_response(),
        None => super::ApiError::not_found(format!("no pull {id} (they are not kept across a restart)")),
    }
}

#[derive(Deserialize)]
struct Force {
    #[serde(default)]
    force: bool,
}

async fn delete_image(State(state): St, Path(key): Path<String>, Query(q): Query<Force>) -> Result<Response, Fail> {
    Ok(Json(whole(async move { containers::delete_image(&state, &key, q.force).await }).await?).into_response())
}

#[derive(Deserialize)]
struct LayersQuery {
    #[serde(default)]
    kind: Option<Kind>,
}

async fn layers(State(state): St, Query(q): Query<LayersQuery>) -> Response {
    let items = containers::layer_rows(&state, q.kind).await;
    Json(json!({ "count": items.len(), "items": items })).into_response()
}

async fn create(State(state): St, Json(req): Json<CreateRequest>) -> Result<Response, Fail> {
    metrics::counter!("stormblock_api_requests_total", "endpoint" => "container-storage", "method" => "create").increment(1);
    let (l, made) = whole(async move { containers::create(&state, req).await }).await?;
    Ok((if made { StatusCode::CREATED } else { StatusCode::OK }, Json(l)).into_response())
}

async fn layer(State(state): St, Path(id): Path<String>) -> Result<Response, Fail> {
    Ok(Json(containers::layer_row(&state, &id).await?).into_response())
}

async fn delete(State(state): St, Path(id): Path<String>) -> Result<Response, Fail> {
    whole(async move {
        let pruned = containers::delete(&state, &id).await?;
        Ok(Json(json!({ "deleted": id, "pruned": pruned })).into_response())
    })
    .await
}

/// As `POST /api/v1/volumes/{id}/attach`: a sealed layer read-only, a root
/// read-write unless asked otherwise.
async fn attach(State(state): St, Path(id): Path<String>, body: Option<Json<super::volumes::AttachRequest>>) -> Result<Response, Fail> {
    let l = containers::attachable(&state, &id)?;
    let mut req = body.map(|b| b.0).unwrap_or_default();
    if req.mode.is_none() && state.volume_manager.lock().await.is_sealed(&crate::volume::VolumeId(l.volume)) {
        req.mode = Some("ro".into());
    }
    Ok(super::volumes::attach_volume(State(state), Path(l.volume.to_string()), Some(Json(req))).await)
}

async fn attached(State(state): St, Path(id): Path<String>) -> Result<Response, Fail> {
    let l = containers::attachable(&state, &id)?;
    Ok(super::volumes::get_attach(State(state), Path(l.volume.to_string())).await)
}

async fn detach(State(state): St, Path(id): Path<String>, Query(q): Query<super::volumes::DetachQuery>) -> Result<Response, Fail> {
    let l = state.containers.layer(&id).ok_or_else(|| Fail { status: 404, reason: "not_found", message: format!("no layer {id}") })?;
    Ok(super::volumes::detach_volume(State(state), Path(l.volume.to_string()), Query(q)).await)
}

#[derive(Deserialize)]
struct DiffQuery {
    /// The blob's digest, checked.
    #[serde(default)]
    digest: Option<String>,
    /// The tar's, checked.
    #[serde(default)]
    diff_id: Option<String>,
}

async fn diff(State(state): St, Path(id): Path<String>, Query(q): Query<DiffQuery>, body: Body) -> Result<Response, Fail> {
    let (tx, rx) = crate::oci::channel();
    let send = async move {
        let mut body = body.into_data_stream();
        while let Some(b) = body.next().await {
            let b = b.map_err(|e| Fail::bad(format!("the tar was cut off: {e}")))?;
            if tx.send(b).await.is_err() {
                break;
            }
        }
        Ok(())
    };
    Ok(Json(containers::apply(&state, &id, Diff { digest: q.digest, diff_id: q.diff_id }, rx, send).await?).into_response())
}

async fn seal(State(state): St, Path(id): Path<String>) -> Result<Response, Fail> {
    whole(async move {
        containers::seal(&state, &id).await?;
        Ok(Json(containers::layer_row(&state, &id).await?).into_response())
    })
    .await
}

async fn commit(State(state): St, Path(id): Path<String>, body: Option<Json<CommitRequest>>) -> Result<Response, Fail> {
    metrics::counter!("stormblock_api_requests_total", "endpoint" => "container-storage", "method" => "commit").increment(1);
    let req = body.map(|b| b.0).unwrap_or_default();
    let made = whole(async move { containers::commit(&state, &id, req).await }).await?;
    Ok((StatusCode::CREATED, Json(made)).into_response())
}

#[derive(Deserialize)]
struct SizeRequest {
    size: String,
}

async fn size(State(state): St, Path(id): Path<String>, Json(req): Json<SizeRequest>) -> Result<Response, Fail> {
    Ok(Json(containers::grow(&state, &id, &req.size).await?).into_response())
}
