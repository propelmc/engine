//! The v1 HTTP/JSON API (spec §5.2) over a [`Backend`]: routing, request parsing, the error
//! body and status map, and NDJSON streaming.
//!
//! Every handler runs its backend call on tokio's blocking pool. Every response carries
//! `Propel-Api: 1`; every error is the `{"error":{…}}` body with the code's status (and
//! `Retry-After` on 503). Long operations stream `application/x-ndjson` when asked to: a build's
//! progress (with a keepalive event every [`KEEPALIVE`], so a client that went away is noticed by
//! the next write and its build cancelled), and the Paper log. A keepalive is sent only while
//! nothing else waits to be written: a client that stops reading never fills the stream with
//! them, so a line the operation sends (a build's while it waits in the capacity gate) never
//! waits behind keepalives.

use super::{Backend, OpenBlob};
use crate::PropelError;
use crate::digest::Sha256Hex;
use axum::body::{Body, Bytes};
use axum::extract::{DefaultBodyLimit, FromRequest, FromRequestParts, Path, Query, Request, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{any, get, post, put};
use axum::{Json, Router};
use futures_util::StreamExt;
use propel_proto::api::{
    API_HEADER, BuildEvent, BuildPhase, CheckpointRequest, CreateInstanceRequest, CreateNetworkRequest,
    CreateSnapshotRequest, CreateVolumeRequest, ExecRequest, HibernateEvent, HibernatePhase,
    HibernateRequest, LoadPluginsRequest, MAX_SPAWN_COUNT, NDJSON, PruneRequest, PullRequest, PushRequest,
    ResetRequest, ResolvePluginsRequest, SHA256_HEADER, WakePolicy, WakeRequest,
};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use std::io::Read;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::mpsc;

/// How often a streaming build repeats its phase while nothing else happens.
pub const KEEPALIVE: Duration = if cfg!(test) {
    Duration::from_millis(100)
} else {
    Duration::from_secs(2)
};
/// How long a followed log may be silent before an empty keepalive line.
pub const LOG_KEEPALIVE: Duration = if cfg!(test) {
    Duration::from_millis(100)
} else {
    Duration::from_secs(10)
};
/// The most of a blob read at once for its response.
const BLOB_READ: usize = 256 << 10;
/// How long a log request waits for its first line (or error) before it starts streaming.
const LOG_FIRST_WAIT: Duration = Duration::from_millis(500);

/// Requests in flight and when the last one ended: what idle exit watches.
#[derive(Debug)]
pub struct Activity {
    in_flight: AtomicUsize,
    last: Mutex<Instant>,
}

impl Default for Activity {
    fn default() -> Self {
        Activity {
            in_flight: AtomicUsize::new(0),
            last: Mutex::new(Instant::now()),
        }
    }
}

impl Activity {
    /// Nothing in flight and nothing for at least `idle`.
    pub fn idle_for(&self, idle: Duration) -> bool {
        self.in_flight.load(Ordering::SeqCst) == 0
            && self.last.lock().unwrap_or_else(|p| p.into_inner()).elapsed() >= idle
    }

    fn touch(&self) {
        *self.last.lock().unwrap_or_else(|p| p.into_inner()) = Instant::now();
    }
}

/// Counts a request (and its streamed body) as in flight until dropped.
#[derive(Debug)]
struct InFlight(Arc<Activity>);

impl InFlight {
    fn new(a: &Arc<Activity>) -> InFlight {
        a.in_flight.fetch_add(1, Ordering::SeqCst);
        a.touch();
        InFlight(a.clone())
    }
}

impl Drop for InFlight {
    fn drop(&mut self) {
        self.0.touch();
        self.0.in_flight.fetch_sub(1, Ordering::SeqCst);
    }
}

#[derive(Clone)]
struct App {
    backend: Arc<dyn Backend>,
    activity: Arc<Activity>,
}

/// An error response: the body, the status of its code, `Retry-After` when it has one.
#[derive(Debug)]
pub struct ApiError(pub PropelError);

impl From<PropelError> for ApiError {
    fn from(e: PropelError) -> Self {
        ApiError(e)
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let e = self.0;
        let status = StatusCode::from_u16(e.http_status()).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
        let mut r = (status, Json(e.to_body())).into_response();
        if status == StatusCode::SERVICE_UNAVAILABLE
            && let Some(s) = e.retry_after_s()
        {
            r.headers_mut().insert(header::RETRY_AFTER, HeaderValue::from(s));
        }
        r
    }
}

fn invalid(m: impl Into<String>) -> ApiError {
    ApiError(PropelError::InvalidArgument(m.into()))
}

/// A JSON body; malformed or mistyped is `invalid_argument` (400), and an empty body is `{}`
/// (every optional body has defaults).
struct ApiJson<T>(T);

impl<S: Send + Sync, T: DeserializeOwned> FromRequest<S> for ApiJson<T> {
    type Rejection = ApiError;

    async fn from_request(req: Request, state: &S) -> Result<Self, ApiError> {
        let bytes = Bytes::from_request(req, state)
            .await
            .map_err(|e| invalid(format!("request body: {}", e.body_text())))?;
        let body: &[u8] = if bytes.iter().all(u8::is_ascii_whitespace) {
            b"{}"
        } else {
            &bytes
        };
        serde_json::from_slice(body)
            .map(ApiJson)
            .map_err(|e| invalid(format!("request body: {e}")))
    }
}

/// Query parameters; a bad one is `invalid_argument` (400).
struct ApiQuery<T>(T);

impl<S: Send + Sync, T: DeserializeOwned> FromRequestParts<S> for ApiQuery<T> {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut axum::http::request::Parts, state: &S) -> Result<Self, ApiError> {
        Query::<T>::from_request_parts(parts, state)
            .await
            .map(|Query(q)| ApiQuery(q))
            .map_err(|e| invalid(format!("query: {}", e.body_text())))
    }
}

/// Runs `f` against the backend on the blocking pool.
async fn blocking<T: Send + 'static>(
    app: &App,
    f: impl FnOnce(&dyn Backend) -> crate::Result<T> + Send + 'static,
) -> Result<T, ApiError> {
    let b = app.backend.clone();
    // A blocking call runs on after its client goes away (a `warm`; a build or a spawn only
    // until it sees its cancel flag), and counts as activity until it returns, so idle exit
    // never cuts it short.
    let work = InFlight::new(&app.activity);
    tokio::task::spawn_blocking(move || {
        let _work = work;
        f(&*b)
    })
    .await
    .map_err(|e| ApiError(PropelError::Internal(format!("handler: {e}"))))?
    .map_err(ApiError)
}

fn wants_ndjson(h: &HeaderMap) -> bool {
    h.get_all(header::ACCEPT)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .any(|v| v.split(',').any(|t| t.trim().starts_with(NDJSON)))
}

fn ndjson_line<T: serde::Serialize>(v: &T) -> Bytes {
    let mut b = serde_json::to_vec(v).expect("API types serialise");
    b.push(b'\n');
    Bytes::from(b)
}

/// Nothing waits to be written on `tx`: a keepalive is due.
fn idle(tx: &mpsc::Sender<Bytes>) -> bool {
    tx.capacity() == tx.max_capacity()
}

fn ndjson_response(rx: mpsc::Receiver<Bytes>, guard: InFlight) -> Response {
    let stream = futures_util::stream::unfold((rx, guard), |(mut rx, guard)| async move {
        rx.recv()
            .await
            .map(|b| (Ok::<_, std::convert::Infallible>(b), (rx, guard)))
    });
    let mut r = Response::new(Body::from_stream(stream));
    r.headers_mut()
        .insert(header::CONTENT_TYPE, HeaderValue::from_static(NDJSON));
    r
}

fn created<T: serde::Serialize>(v: &T) -> Response {
    (StatusCode::CREATED, Json(v)).into_response()
}

/// The router: every v1 route, the reserved v0.2 ones (501), and a JSON 404/405 for the rest.
pub fn router(backend: Arc<dyn Backend>, activity: Arc<Activity>) -> Router {
    let app = App { backend, activity };
    Router::new()
        .route("/v1/health", get(health))
        .route("/v1/blobs/{blob}", get(get_blob))
        .route("/v1/blobs", post(put_blob).layer(DefaultBodyLimit::disable()))
        .route("/v1/plugins/resolve", post(resolve_plugins))
        .route("/v1/snapshots", post(create_snapshot).get(list_snapshots))
        .route("/v1/snapshots/prune", post(prune))
        .route("/v1/snapshots/pull", post(pull_snapshot))
        .route("/v1/snapshots/{id}", get(get_snapshot).delete(delete_snapshot))
        .route("/v1/snapshots/{id}/warm", post(warm))
        .route("/v1/snapshots/{id}/cool", post(cool))
        .route("/v1/snapshots/{id}/push", post(push_snapshot))
        .route("/v1/instances", post(spawn).get(list_instances))
        .route("/v1/instances/{id}", get(get_instance).delete(kill))
        .route("/v1/instances/{id}/reset", post(reset))
        .route("/v1/instances/{id}/checkpoint", post(checkpoint))
        .route("/v1/instances/{id}/metadata", put(set_metadata))
        .route("/v1/instances/{id}/plugins", post(load_plugins))
        .route("/v1/instances/{id}/exec", post(exec))
        .route("/v1/instances/{id}/logs", get(logs))
        .route("/v1/instances/{id}/hibernate", post(hibernate))
        .route("/v1/instances/{id}/wake", post(wake).put(set_wake_policy))
        .route("/v1/volumes", post(create_volume).get(list_volumes))
        .route("/v1/volumes/{id}", get(get_volume).delete(delete_volume))
        .route("/v1/networks", post(create_network).get(list_networks))
        .route("/v1/networks/{id}", get(get_network).delete(delete_network))
        .route("/v1/proxies", any(reserved))
        .route("/v1/proxies/{*rest}", any(reserved))
        .fallback(not_found)
        .method_not_allowed_fallback(method_not_allowed)
        .layer(axum::middleware::map_response(api_header))
        .with_state(app)
}

async fn api_header(mut r: Response) -> Response {
    r.headers_mut()
        .insert(API_HEADER, HeaderValue::from(propel_proto::API_VERSION));
    r
}

async fn not_found(method: Method, uri: axum::http::Uri) -> ApiError {
    ApiError(PropelError::NotFound {
        kind: "route".into(),
        id: format!("{method} {}", uri.path()),
    })
}

async fn method_not_allowed(method: Method, uri: axum::http::Uri) -> Response {
    let mut r = invalid(format!("{method} is not allowed on {}", uri.path())).into_response();
    *r.status_mut() = StatusCode::METHOD_NOT_ALLOWED;
    r
}

async fn reserved(method: Method, uri: axum::http::Uri) -> ApiError {
    ApiError(PropelError::NotImplemented {
        feature: format!("{method} {}", uri.path()),
        available_in: Some("v0.2".into()),
    })
}

async fn health(State(app): State<App>) -> Result<Response, ApiError> {
    let _g = InFlight::new(&app.activity);
    let h = blocking(&app, |b| Ok(b.health())).await?;
    Ok(Json(h).into_response())
}

/// `sha256:<hex>` (or bare hex) → the digest.
fn parse_sha(s: &str) -> Result<Sha256Hex, ApiError> {
    Sha256Hex::from_api(s).map_err(invalid)
}

/// `GET`, and `HEAD` too: axum answers that with the same status and headers, and no body.
async fn get_blob(State(app): State<App>, Path(blob): Path<String>) -> Result<Response, ApiError> {
    let guard = InFlight::new(&app.activity);
    let sha = parse_sha(&blob)?;
    let blob = blocking(&app, move |b| b.open_blob(&sha)).await?;
    Ok(blob_response(blob, guard))
}

/// The blob's bytes, read as its client takes them: never whole in memory, and no thread waits on a
/// slow client. A read that fails cuts the response short of its `Content-Length`.
fn blob_response(blob: OpenBlob, guard: InFlight) -> Response {
    let stream = futures_util::stream::try_unfold((blob.data, guard), |(mut data, guard)| async move {
        tokio::task::spawn_blocking(move || {
            let mut buf = Vec::with_capacity(BLOB_READ);
            data.by_ref().take(BLOB_READ as u64).read_to_end(&mut buf)?;
            Ok::<_, std::io::Error>((!buf.is_empty()).then(|| (Bytes::from(buf), (data, guard))))
        })
        .await
        .map_err(std::io::Error::other)?
    });
    let mut r = Response::new(Body::from_stream(stream));
    let h = r.headers_mut();
    h.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/octet-stream"),
    );
    h.insert(header::CONTENT_LENGTH, HeaderValue::from(blob.bytes));
    r
}

async fn resolve_plugins(
    State(app): State<App>,
    ApiJson(req): ApiJson<ResolvePluginsRequest>,
) -> Result<Response, ApiError> {
    let _g = InFlight::new(&app.activity);
    Ok(Json(blocking(&app, move |b| b.resolve_plugins(&req)).await?).into_response())
}

async fn put_blob(State(app): State<App>, headers: HeaderMap, body: Body) -> Result<Response, ApiError> {
    let _g = InFlight::new(&app.activity);
    let sha = headers
        .get(SHA256_HEADER)
        .and_then(|v| v.to_str().ok())
        .ok_or_else(|| invalid(format!("missing the {SHA256_HEADER} header")))
        .and_then(parse_sha)?;
    let stream = body.into_data_stream().map(|r| r.map_err(std::io::Error::other));
    let mut reader = tokio_util::io::SyncIoBridge::new(tokio_util::io::StreamReader::new(stream));
    let created_blob = blocking(&app, move |b| b.put_blob(sha, &mut reader)).await?;
    Ok(created(&created_blob))
}

/// Sets `cancel` when dropped unarmed: a blocking build, spawn or reset whose request future went away.
struct CancelOnDrop(Arc<AtomicBool>, bool);

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        if !self.1 {
            self.0.store(true, Ordering::SeqCst);
        }
    }
}

async fn create_snapshot(
    State(app): State<App>,
    headers: HeaderMap,
    ApiJson(req): ApiJson<CreateSnapshotRequest>,
) -> Result<Response, ApiError> {
    let guard = InFlight::new(&app.activity);
    let cancel = Arc::new(AtomicBool::new(false));
    if !wants_ndjson(&headers) {
        let mut on_drop = CancelOnDrop(cancel.clone(), false);
        let s = blocking(&app, move |b| b.build(req, &mut |_, _| {}, cancel)).await;
        on_drop.1 = true;
        let s = s?;
        let status = if s.cached {
            StatusCode::OK
        } else {
            StatusCode::CREATED
        };
        return Ok((status, Json(s)).into_response());
    }
    let (tx, rx) = mpsc::channel::<Bytes>(64);
    let last = Arc::new(Mutex::new(BuildPhase::Resolve));
    let (done_tx, done_rx) = tokio::sync::oneshot::channel::<()>();
    let backend = app.backend.clone();
    let (worker_tx, worker_cancel, worker_last) = (tx.clone(), cancel.clone(), last.clone());
    // Activity until the build returns, as in [`blocking`]: a client that left cancels it, and
    // idle exit waits for it to stop.
    let work = InFlight::new(&app.activity);
    tokio::task::spawn_blocking(move || {
        let _work = work;
        let r = backend.build(
            req,
            &mut |phase, msg| {
                *worker_last.lock().unwrap_or_else(|p| p.into_inner()) = phase;
                let _ = worker_tx.blocking_send(ndjson_line(&BuildEvent::<()>::Progress {
                    phase,
                    pct: None,
                    msg: Some(msg),
                }));
            },
            worker_cancel,
        );
        let ev = match r {
            Ok(snapshot) => ndjson_line(&BuildEvent::Result { snapshot }),
            Err(e) => ndjson_line(&BuildEvent::<()>::Error { error: e.to_object() }),
        };
        let _ = worker_tx.blocking_send(ev);
        let _ = done_tx.send(());
    });
    // Keepalive and disconnect watch: the next write after the client left fails, the body (and
    // the receiver) is dropped, and the build is cancelled. Ends with the build.
    tokio::spawn(async move {
        let mut done_rx = done_rx;
        let mut tick = tokio::time::interval_at(tokio::time::Instant::now() + KEEPALIVE, KEEPALIVE);
        loop {
            tokio::select! {
                _ = &mut done_rx => break,
                () = tx.closed() => {
                    cancel.store(true, Ordering::SeqCst);
                    break;
                }
                _ = tick.tick() => {
                    if idle(&tx) {
                        let phase = *last.lock().unwrap_or_else(|p| p.into_inner());
                        let _ = tx.try_send(ndjson_line(&BuildEvent::<()>::Progress { phase, pct: None, msg: None }));
                    }
                }
            }
        }
    });
    Ok(ndjson_response(rx, guard))
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct BasesQuery {
    bases: bool,
}

async fn list_snapshots(
    State(app): State<App>,
    ApiQuery(q): ApiQuery<BasesQuery>,
) -> Result<Response, ApiError> {
    let _g = InFlight::new(&app.activity);
    Ok(Json(blocking(&app, move |b| b.list_snapshots(q.bases)).await?).into_response())
}

async fn get_snapshot(State(app): State<App>, Path(id): Path<String>) -> Result<Response, ApiError> {
    let _g = InFlight::new(&app.activity);
    Ok(Json(blocking(&app, move |b| b.get_snapshot(&id)).await?).into_response())
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct ForceQuery {
    force: bool,
}

async fn delete_snapshot(
    State(app): State<App>,
    Path(id): Path<String>,
    ApiQuery(q): ApiQuery<ForceQuery>,
) -> Result<Response, ApiError> {
    let _g = InFlight::new(&app.activity);
    Ok(Json(blocking(&app, move |b| b.delete_snapshot(&id, q.force)).await?).into_response())
}

async fn prune(State(app): State<App>, ApiJson(req): ApiJson<PruneRequest>) -> Result<Response, ApiError> {
    let _g = InFlight::new(&app.activity);
    Ok(Json(blocking(&app, move |b| b.prune(&req)).await?).into_response())
}

async fn push_snapshot(
    State(app): State<App>,
    Path(id): Path<String>,
    ApiJson(req): ApiJson<PushRequest>,
) -> Result<Response, ApiError> {
    let _g = InFlight::new(&app.activity);
    Ok(Json(blocking(&app, move |b| b.push_snapshot(&id, req)).await?).into_response())
}

async fn pull_snapshot(
    State(app): State<App>,
    ApiJson(req): ApiJson<PullRequest>,
) -> Result<Response, ApiError> {
    let _g = InFlight::new(&app.activity);
    if req.remote.is_empty() {
        return Err(invalid("`remote` names the snapshot to pull"));
    }
    let (snap, new) = blocking(&app, move |b| b.pull_snapshot(req)).await?;
    Ok(if new {
        created(&snap)
    } else {
        Json(snap).into_response()
    })
}

async fn warm(State(app): State<App>, Path(id): Path<String>) -> Result<Response, ApiError> {
    let _g = InFlight::new(&app.activity);
    Ok(Json(blocking(&app, move |b| b.warm(&id)).await?).into_response())
}

async fn cool(State(app): State<App>, Path(id): Path<String>) -> Result<Response, ApiError> {
    let _g = InFlight::new(&app.activity);
    Ok(Json(blocking(&app, move |b| b.cool(&id)).await?).into_response())
}

async fn spawn(
    State(app): State<App>,
    ApiJson(req): ApiJson<CreateInstanceRequest>,
) -> Result<Response, ApiError> {
    let _g = InFlight::new(&app.activity);
    if req.count == 0 || req.count > MAX_SPAWN_COUNT {
        return Err(invalid(format!("count must be in 1..={MAX_SPAWN_COUNT}")));
    }
    let count = req.count;
    // A client that goes away (Ctrl-C while queued for capacity) cancels the spawn: whatever
    // it started is killed, nothing is left listed.
    let cancel = Arc::new(AtomicBool::new(false));
    let mut on_drop = CancelOnDrop(cancel.clone(), false);
    let v = blocking(&app, move |b| crate::boot::with_cancel(cancel, || b.spawn(req))).await;
    on_drop.1 = true;
    let v = v?;
    Ok(match v.as_slice() {
        [one] if count == 1 => created(one),
        many => created(&many),
    })
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct AllQuery {
    all: bool,
}

async fn list_instances(
    State(app): State<App>,
    ApiQuery(q): ApiQuery<AllQuery>,
) -> Result<Response, ApiError> {
    let _g = InFlight::new(&app.activity);
    Ok(Json(blocking(&app, move |b| Ok(b.list_instances(q.all))).await?).into_response())
}

async fn get_instance(State(app): State<App>, Path(id): Path<String>) -> Result<Response, ApiError> {
    let _g = InFlight::new(&app.activity);
    Ok(Json(blocking(&app, move |b| b.get_instance(&id)).await?).into_response())
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct KillQuery {
    ignore_missing: bool,
    force: bool,
}

async fn kill(
    State(app): State<App>,
    Path(id): Path<String>,
    ApiQuery(q): ApiQuery<KillQuery>,
) -> Result<Response, ApiError> {
    let _g = InFlight::new(&app.activity);
    Ok(Json(blocking(&app, move |b| b.kill(&id, q.ignore_missing, q.force)).await?).into_response())
}

async fn reset(
    State(app): State<App>,
    Path(id): Path<String>,
    ApiJson(req): ApiJson<ResetRequest>,
) -> Result<Response, ApiError> {
    let _g = InFlight::new(&app.activity);
    // A client that goes away while the reset waits leaves the old instance as it is. Once its players are told
    // to move, the reset is finished.
    let cancel = Arc::new(AtomicBool::new(false));
    let mut on_drop = CancelOnDrop(cancel.clone(), false);
    let i = blocking(&app, move |b| {
        crate::boot::with_cancel(cancel, || b.reset(&id, req))
    })
    .await;
    on_drop.1 = true;
    Ok(Json(i?).into_response())
}

async fn checkpoint(
    State(app): State<App>,
    Path(id): Path<String>,
    ApiJson(req): ApiJson<CheckpointRequest>,
) -> Result<Response, ApiError> {
    let _g = InFlight::new(&app.activity);
    Ok(created(&blocking(&app, move |b| b.checkpoint(&id, req)).await?))
}

/// The body is the metadata itself (any JSON; an empty body is `{}`).
async fn set_metadata(
    State(app): State<App>,
    Path(id): Path<String>,
    ApiJson(metadata): ApiJson<serde_json::Value>,
) -> Result<Response, ApiError> {
    let _g = InFlight::new(&app.activity);
    Ok(Json(blocking(&app, move |b| b.set_metadata(&id, metadata)).await?).into_response())
}

/// Not cancelled by its client leaving: half of the plugins would be worse than all of them.
async fn load_plugins(
    State(app): State<App>,
    Path(id): Path<String>,
    ApiJson(req): ApiJson<LoadPluginsRequest>,
) -> Result<Response, ApiError> {
    let _g = InFlight::new(&app.activity);
    Ok(Json(blocking(&app, move |b| b.load_plugins(&id, req)).await?).into_response())
}

async fn exec(
    State(app): State<App>,
    Path(id): Path<String>,
    ApiJson(req): ApiJson<ExecRequest>,
) -> Result<Response, ApiError> {
    let _g = InFlight::new(&app.activity);
    let kind = req.kind().map_err(invalid)?;
    Ok(Json(blocking(&app, move |b| b.exec(&id, kind)).await?).into_response())
}

/// `hibernate`: one JSON instance, or with `Accept: application/x-ndjson` its phases as they
/// happen (keepalives repeat the last), then `result` or `error`. A hibernate is not cancelled
/// by its client leaving: it runs to its commit (or its rollback) either way.
async fn hibernate(
    State(app): State<App>,
    Path(id): Path<String>,
    headers: HeaderMap,
    ApiJson(req): ApiJson<HibernateRequest>,
) -> Result<Response, ApiError> {
    let guard = InFlight::new(&app.activity);
    if !wants_ndjson(&headers) {
        return Ok(
            Json(blocking(&app, move |b| b.hibernate(&id, req, &mut |_, _| {})).await?).into_response(),
        );
    }
    let (tx, rx) = mpsc::channel::<Bytes>(64);
    // No phase until the instance's thread reports one: its keepalive is an empty line till then.
    let last = Arc::new(Mutex::new(None::<HibernatePhase>));
    let (done_tx, done_rx) = tokio::sync::oneshot::channel::<()>();
    let backend = app.backend.clone();
    let (worker_tx, worker_last) = (tx.clone(), last.clone());
    let work = InFlight::new(&app.activity);
    tokio::task::spawn_blocking(move || {
        let _work = work;
        let r = backend.hibernate(&id, req, &mut |phase, msg| {
            *worker_last.lock().unwrap_or_else(|p| p.into_inner()) = Some(phase);
            let _ = worker_tx.blocking_send(ndjson_line(&HibernateEvent::Progress { phase, msg }));
        });
        let ev = match r {
            Ok(instance) => HibernateEvent::Result {
                instance: Box::new(instance),
            },
            Err(e) => HibernateEvent::Error { error: e.to_object() },
        };
        let _ = worker_tx.blocking_send(ndjson_line(&ev));
        let _ = done_tx.send(());
    });
    tokio::spawn(async move {
        let mut done_rx = done_rx;
        let mut tick = tokio::time::interval_at(tokio::time::Instant::now() + KEEPALIVE, KEEPALIVE);
        loop {
            tokio::select! {
                _ = &mut done_rx => break,
                () = tx.closed() => break,
                _ = tick.tick() => {
                    if idle(&tx) {
                        let line = match *last.lock().unwrap_or_else(|p| p.into_inner()) {
                            Some(phase) => ndjson_line(&HibernateEvent::Progress { phase, msg: None }),
                            None => Bytes::from_static(b"\n"),
                        };
                        let _ = tx.try_send(line);
                    }
                }
            }
        }
    });
    Ok(ndjson_response(rx, guard))
}

async fn wake(
    State(app): State<App>,
    Path(id): Path<String>,
    ApiJson(req): ApiJson<WakeRequest>,
) -> Result<Response, ApiError> {
    let _g = InFlight::new(&app.activity);
    Ok(Json(blocking(&app, move |b| b.wake(&id, req)).await?).into_response())
}

async fn set_wake_policy(
    State(app): State<App>,
    Path(id): Path<String>,
    ApiJson(policy): ApiJson<WakePolicy>,
) -> Result<Response, ApiError> {
    let _g = InFlight::new(&app.activity);
    Ok(Json(blocking(&app, move |b| b.set_wake_policy(&id, policy)).await?).into_response())
}

async fn create_volume(
    State(app): State<App>,
    ApiJson(req): ApiJson<CreateVolumeRequest>,
) -> Result<Response, ApiError> {
    let _g = InFlight::new(&app.activity);
    Ok(created(&blocking(&app, move |b| b.create_volume(req)).await?))
}

async fn list_volumes(State(app): State<App>) -> Result<Response, ApiError> {
    let _g = InFlight::new(&app.activity);
    Ok(Json(blocking(&app, |b| b.list_volumes()).await?).into_response())
}

async fn get_volume(State(app): State<App>, Path(id): Path<String>) -> Result<Response, ApiError> {
    let _g = InFlight::new(&app.activity);
    Ok(Json(blocking(&app, move |b| b.get_volume(&id)).await?).into_response())
}

async fn delete_volume(
    State(app): State<App>,
    Path(id): Path<String>,
    ApiQuery(q): ApiQuery<ForceQuery>,
) -> Result<Response, ApiError> {
    let _g = InFlight::new(&app.activity);
    Ok(Json(blocking(&app, move |b| b.delete_volume(&id, q.force)).await?).into_response())
}

async fn create_network(
    State(app): State<App>,
    ApiJson(req): ApiJson<CreateNetworkRequest>,
) -> Result<Response, ApiError> {
    let _g = InFlight::new(&app.activity);
    Ok(created(&blocking(&app, move |b| b.create_network(req)).await?))
}

async fn list_networks(State(app): State<App>) -> Result<Response, ApiError> {
    let _g = InFlight::new(&app.activity);
    Ok(Json(blocking(&app, |b| b.list_networks()).await?).into_response())
}

async fn get_network(State(app): State<App>, Path(id): Path<String>) -> Result<Response, ApiError> {
    let _g = InFlight::new(&app.activity);
    Ok(Json(blocking(&app, move |b| b.get_network(&id)).await?).into_response())
}

async fn delete_network(State(app): State<App>, Path(id): Path<String>) -> Result<Response, ApiError> {
    let _g = InFlight::new(&app.activity);
    Ok(Json(blocking(&app, move |b| b.delete_network(&id)).await?).into_response())
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct LogsQuery {
    from: Option<u64>,
    follow: bool,
}

/// One message of a log stream's worker: a line, or the end (its error before the first line is
/// the response's).
enum LogMsg {
    Line(propel_proto::api::LogEvent),
    End(crate::Result<()>),
}

async fn logs(
    State(app): State<App>,
    Path(id): Path<String>,
    ApiQuery(q): ApiQuery<LogsQuery>,
) -> Result<Response, ApiError> {
    let guard = InFlight::new(&app.activity);
    let (wtx, mut wrx) = mpsc::channel::<LogMsg>(256);
    let backend = app.backend.clone();
    tokio::task::spawn_blocking(move || {
        let tx = wtx.clone();
        let r = backend.logs(
            &id,
            q.from,
            q.follow,
            &mut |l| tx.blocking_send(LogMsg::Line(l)).is_ok(),
            &|| !wtx.is_closed(),
        );
        let _ = wtx.blocking_send(LogMsg::End(r));
    });
    // The first message decides the status: an error before any line is the response. A quiet
    // follow starts streaming after `LOG_FIRST_WAIT` with nothing yet.
    let first = match tokio::time::timeout(LOG_FIRST_WAIT, wrx.recv()).await {
        Ok(Some(LogMsg::End(Err(e)))) => return Err(ApiError(e)),
        Ok(m) => Some(m),
        Err(_) => None,
    };
    let (tx, rx) = mpsc::channel::<Bytes>(256);
    tokio::spawn(async move {
        let mut next = first;
        loop {
            match next {
                Some(Some(LogMsg::Line(l))) => {
                    if tx.send(ndjson_line(&l)).await.is_err() {
                        return;
                    }
                }
                // An error mid-stream (the instance went away) just ends it.
                Some(Some(LogMsg::End(_)) | None) => return,
                None => {}
            }
            next = Some(loop {
                tokio::select! {
                    m = wrx.recv() => break m,
                    () = tx.closed() => return,
                    // An empty line: NDJSON readers skip it, and a gone client fails the write.
                    () = tokio::time::sleep(LOG_KEEPALIVE) => {
                        if tx.send(Bytes::from_static(b"\n")).await.is_err() {
                            return;
                        }
                    }
                }
            });
        }
        // Dropping `wrx` makes the worker's next send fail: its sink returns false.
    });
    Ok(ndjson_response(rx, guard))
}

#[cfg(test)]
mod tests;
