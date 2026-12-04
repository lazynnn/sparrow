//! Pass-through HTTP proxy: model-based routing, byte-exact forwarding,
//! full-body tracing and live trace events.
//!
//! `GET /v1/models` is served locally; all other `/v1/*` requests are forwarded
//! verbatim except for the top-level `"model"` field. Responses (JSON or SSE)
//! are streamed back byte-for-byte while being accumulated for the trace.
//! Client disconnects cancel the upstream request and persist a `cancelled`
//! trace. Stored header bytes use `name: value\r\n` lines (lossy UTF-8).

use std::borrow::Cow;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::body::{Body, Bytes};
use axum::extract::{Request, State};
use axum::response::{IntoResponse, Response};
use axum::routing::{any, get};
use axum::Router;
use futures_util::{Stream, StreamExt};
use http::header::CONTENT_TYPE;
use http::{HeaderMap, HeaderValue, Method, StatusCode};
use http_body_util::{BodyExt, LengthLimitError, Limited};
use serde::Serialize;
use tokio::sync::broadcast;
use tokio::task::AbortHandle;
use tracing::{debug, info, warn};
use uuid::Uuid;

use crate::config::Config;
use crate::parsers::{api_type_for_path, ApiType, UsageParser};
use crate::storage::{Outcome, TraceRecord, TraceStore, TraceSummary};
use crate::upstream::{self, UpstreamClient, UpstreamError};

/// Capacity of the trace event broadcast channel.
pub const EVENT_CHANNEL_CAPACITY: usize = 1024;

/// Ceiling for reqwest's per-request deadline, so a client-wide total timeout
/// cannot cut long SSE streams. Phase-level bounds live in [`proxy_handler`].
const UPSTREAM_DEADLINE_CEILING: Duration = Duration::from_secs(7 * 24 * 60 * 60);

/// Maximum request body size buffered by the proxy (128 MiB). Larger bodies
/// are rejected with `413` and are not proxied or traced.
pub const MAX_REQUEST_BODY_BYTES: usize = 128 * 1024 * 1024;

/// Kinds of trace events published on the shared [`event_bus`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TraceEventKind {
    /// The request was accepted and proxying started.
    Started,
    /// The trace was finalized (success, upstream error, timeout, ...).
    Completed,
}

/// One live trace event.
#[derive(Debug, Clone, Serialize)]
pub struct TraceEvent {
    /// Event kind.
    pub kind: TraceEventKind,
    /// Trace summary at the time of the event.
    pub trace: TraceSummary,
}

/// Shared state for the proxy router.
pub struct AppState {
    /// Fully resolved configuration.
    pub config: Arc<Config>,
    /// Trace storage handle.
    pub store: TraceStore,
    /// Cached upstream HTTP clients.
    pub upstream: Arc<UpstreamClient>,
    /// Broadcast sender for live trace events.
    pub events: broadcast::Sender<TraceEvent>,
}

impl AppState {
    /// Build state with a fresh [`event_bus`].
    pub fn new(config: Config, store: TraceStore) -> Result<Self, UpstreamError> {
        Self::with_events(config, store, event_bus())
    }

    /// Build state sharing an existing event bus.
    pub fn with_events(
        config: Config,
        store: TraceStore,
        events: broadcast::Sender<TraceEvent>,
    ) -> Result<Self, UpstreamError> {
        let upstream = Arc::new(UpstreamClient::build(&config)?);
        Ok(Self {
            config: Arc::new(config),
            store,
            upstream,
            events,
        })
    }
}

/// Creates a fresh broadcast channel for trace events.
pub fn event_bus() -> broadcast::Sender<TraceEvent> {
    broadcast::channel(EVENT_CHANNEL_CAPACITY).0
}

/// Builds the ready-to-serve proxy router (state already attached), so
/// additional routes such as the debug UI can be merged in later.
pub fn router(state: AppState) -> Router {
    router_with_state(Arc::new(state))
}

/// Builds the proxy router from an already-shared [`AppState`], for callers
/// that also merge other routers using the same state.
pub fn router_with_state(state: Arc<AppState>) -> Router {
    Router::new()
        .route("/v1/models", get(models_handler))
        .route("/v1/{*path}", any(proxy_handler))
        .with_state(state)
}

/// Binds `listen` and serves the proxy until the process ends.
pub async fn serve(state: AppState, listen: &str) -> anyhow::Result<()> {
    let listener = tokio::net::TcpListener::bind(listen)
        .await
        .map_err(|err| anyhow::anyhow!("failed to bind {listen}: {err}"))?;
    let addr = listener.local_addr()?;
    info!(%addr, "sparrow proxy listening");
    axum::serve(listener, router(state)).await?;
    Ok(())
}

async fn models_handler(State(state): State<Arc<AppState>>) -> Response {
    axum::Json(upstream::models_payload(&state.config)).into_response()
}

/// Proxies one `/v1/*` request: resolves and rewrites `model`, forwards the
/// request with the route's credentials, and streams the response back while
/// recording a trace. Timeouts are enforced per phase (headers, first chunk,
/// body) so long SSE streams are not cut, and the status line is committed only
/// after the first streaming chunk arrives so an initial stall can still be a
/// `504`. If the client disconnects mid-stream, the response stream's drop
/// guard aborts the upstream request and records a `cancelled` trace.
async fn proxy_handler(State(state): State<Arc<AppState>>, request: Request) -> Response {
    let started = Instant::now();
    let (parts, body) = request.into_parts();
    let method = parts.method;
    let path = parts.uri.path().to_string();
    let query = parts.uri.query().map(str::to_string);
    let incoming_headers = parts.headers;
    let api_type = api_type_for_path(&path);

    let request_headers = serialize_headers_for_storage(&incoming_headers);

    let body_bytes = match read_request_body(body).await {
        Ok(bytes) => bytes.to_vec(),
        Err(BodyReadError::TooLarge) => {
            warn!(
                path = %path,
                limit = MAX_REQUEST_BODY_BYTES,
                "request body exceeds the proxy limit"
            );
            return error_response(
                StatusCode::PAYLOAD_TOO_LARGE,
                "proxy_error",
                &format!("request body exceeds {MAX_REQUEST_BODY_BYTES} bytes"),
            );
        }
        Err(BodyReadError::Other(message)) => {
            warn!(path = %path, error = %message, "failed to read request body");
            return error_response(
                StatusCode::BAD_REQUEST,
                "proxy_error",
                "failed to read request body",
            );
        }
    };

    let meta = request_meta(&body_bytes);
    let (route_name, resolved_model) = match meta.model.as_deref() {
        Some(model) => state.config.resolve_model(model),
        None => (state.config.default_route.clone(), String::new()),
    };

    let mut init = TraceInit {
        id: Uuid::new_v4().to_string(),
        created_at: now_ms(),
        route_name: route_name.clone(),
        api_type,
        path: path.clone(),
        model: resolved_model.clone(),
        is_stream: meta.stream,
        request_headers: Some(request_headers),
        request_body: None,
        started,
    };
    emit_started(&state.events, &init);

    let Some(route) = state.config.routes.get(&route_name) else {
        init.request_body = Some(body_bytes);
        return finish_error(
            &state,
            init,
            Some(StatusCode::BAD_GATEWAY),
            Outcome::ProxyError,
            "proxy_error",
            format!("no configured route named `{route_name}`"),
        );
    };

    let forward_body: Vec<u8> = match meta.model.as_deref() {
        Some(_) => match upstream::rewrite_model(&body_bytes, &resolved_model) {
            Ok(Cow::Borrowed(bytes)) => bytes.to_vec(),
            Ok(Cow::Owned(bytes)) => bytes,
            Err(err) => {
                init.request_body = Some(body_bytes);
                return finish_error(
                    &state,
                    init,
                    Some(StatusCode::BAD_GATEWAY),
                    Outcome::ProxyError,
                    "proxy_error",
                    format!("failed to rewrite request model: {err}"),
                );
            }
        },
        None => body_bytes,
    };
    init.request_body = Some(forward_body.clone());

    let url = match upstream::upstream_url(&route.base_url, &path, query.as_deref()) {
        Ok(url) => url,
        Err(err) => {
            return finish_error(
                &state,
                init,
                Some(StatusCode::BAD_GATEWAY),
                Outcome::ProxyError,
                "proxy_error",
                format!("invalid upstream URL: {err}"),
            );
        }
    };

    let forward_headers = upstream::forward_request_headers(&incoming_headers, api_type, route);
    let client = state.upstream.client_for_url(&url).clone();
    let send_body =
        !forward_body.is_empty() || matches!(method, Method::POST | Method::PUT | Method::PATCH);

    let send = async move {
        let builder = client
            .request(method, url)
            .headers(forward_headers)
            .timeout(UPSTREAM_DEADLINE_CEILING);
        let builder = if send_body {
            builder.body(forward_body)
        } else {
            builder
        };
        builder.send().await
    };
    let mut task = tokio::spawn(send);
    let mut send_guard = AbortOnDrop(Some(task.abort_handle()));

    let timeout = state.upstream.timeout();
    let response = match tokio::time::timeout(timeout, &mut task).await {
        Ok(Ok(Ok(response))) => {
            send_guard.disarm();
            response
        }
        Ok(Ok(Err(err))) => {
            if err.is_timeout() {
                return finish_error(
                    &state,
                    init,
                    Some(StatusCode::GATEWAY_TIMEOUT),
                    Outcome::Timeout,
                    "timeout",
                    format!(
                        "upstream request timed out after {} ms",
                        timeout.as_millis()
                    ),
                );
            }
            return finish_error(
                &state,
                init,
                None,
                Outcome::ProxyError,
                "proxy_error",
                format!("upstream request failed: {err}"),
            );
        }
        Ok(Err(join_err)) => {
            return finish_error(
                &state,
                init,
                None,
                Outcome::ProxyError,
                "proxy_error",
                format!("upstream task failed: {join_err}"),
            );
        }
        Err(_) => {
            task.abort();
            return finish_error(
                &state,
                init,
                Some(StatusCode::GATEWAY_TIMEOUT),
                Outcome::Timeout,
                "timeout",
                format!(
                    "upstream request timed out after {} ms",
                    timeout.as_millis()
                ),
            );
        }
    };
    let abort = task.abort_handle();
    drop(task);

    let status = response.status();
    let upstream_headers = response.headers().clone();
    let is_stream = meta.stream || is_event_stream(&upstream_headers);
    let forward_response_headers = upstream::forward_response_headers(&upstream_headers);
    let trace_response_headers = serialize_headers(&forward_response_headers);

    let mut pending = PendingTrace::new(Arc::clone(&state), init, is_stream);
    pending.status_code = Some(i64::from(status.as_u16()));
    pending.response_headers = Some(trace_response_headers);
    if status.is_client_error() || status.is_server_error() {
        pending.outcome = Outcome::UpstreamError;
        pending.error = Some(format!("upstream returned status {}", status.as_u16()));
    }

    if is_stream {
        let mut upstream_stream = response.bytes_stream();
        let first = tokio::time::timeout(timeout, upstream_stream.next()).await;
        let first = match first {
            Err(_) => {
                let message = format!(
                    "upstream stream timed out waiting for the first chunk after {} ms",
                    timeout.as_millis()
                );
                pending.outcome = Outcome::Timeout;
                pending.status_code = Some(504);
                pending.error = Some(message.clone());
                pending.finalize();
                return error_response(StatusCode::GATEWAY_TIMEOUT, "timeout", &message);
            }
            Ok(None) => {
                pending.finalize();
                return build_response(status, forward_response_headers, Body::empty());
            }
            Ok(Some(Ok(chunk))) => {
                pending.on_chunk(&chunk);
                chunk
            }
            Ok(Some(Err(err))) if err.is_timeout() => {
                let message = format!(
                    "upstream stream timed out waiting for the first chunk after {} ms",
                    timeout.as_millis()
                );
                pending.outcome = Outcome::Timeout;
                pending.status_code = Some(504);
                pending.error = Some(message.clone());
                pending.finalize();
                return error_response(StatusCode::GATEWAY_TIMEOUT, "timeout", &message);
            }
            Ok(Some(Err(err))) => {
                pending.outcome = Outcome::ProxyError;
                pending.error = Some(format!("upstream stream error: {err}"));
                pending.finalize();
                return error_response(
                    StatusCode::BAD_GATEWAY,
                    "proxy_error",
                    "failed to read upstream response stream",
                );
            }
        };

        let body = stream_body(
            Arc::new(Mutex::new(pending)),
            upstream_stream,
            first,
            abort,
            timeout,
        );
        build_response(status, forward_response_headers, body)
    } else {
        let mut stream = response.bytes_stream();
        let remaining = timeout.saturating_sub(started.elapsed());
        let read = tokio::time::timeout(remaining, async {
            while let Some(chunk) = stream.next().await {
                match chunk {
                    Ok(chunk) => pending.on_chunk(&chunk),
                    Err(err) => return Err(err),
                }
            }
            Ok::<(), reqwest::Error>(())
        })
        .await;

        let timed_out = |pending: &mut PendingTrace| {
            pending.outcome = Outcome::Timeout;
            pending.status_code = Some(504);
            pending.error = Some(format!(
                "upstream response timed out after {} ms",
                timeout.as_millis()
            ));
            pending.finalize();
            error_response(
                StatusCode::GATEWAY_TIMEOUT,
                "timeout",
                &format!(
                    "upstream response timed out after {} ms",
                    timeout.as_millis()
                ),
            )
        };

        match read {
            Ok(Ok(())) => {
                let bytes = pending.body.clone();
                pending.finalize();
                build_response(status, forward_response_headers, Body::from(bytes))
            }
            Ok(Err(err)) if err.is_timeout() => timed_out(&mut pending),
            Ok(Err(err)) => {
                pending.outcome = Outcome::ProxyError;
                pending.error = Some(format!("failed to read upstream body: {err}"));
                pending.finalize();
                error_response(
                    StatusCode::BAD_GATEWAY,
                    "proxy_error",
                    "failed to read upstream response body",
                )
            }
            Err(_) => timed_out(&mut pending),
        }
    }
}

enum BodyReadError {
    TooLarge,
    Other(String),
}

async fn read_request_body(body: Body) -> Result<Bytes, BodyReadError> {
    let collected = Limited::new(body, MAX_REQUEST_BODY_BYTES)
        .collect()
        .await
        .map_err(|err| {
            if err.downcast_ref::<LengthLimitError>().is_some() {
                BodyReadError::TooLarge
            } else {
                BodyReadError::Other(err.to_string())
            }
        })?;
    Ok(collected.to_bytes())
}

/// The two request-body fields the proxy itself cares about.
#[derive(Debug, Default, PartialEq, Eq)]
struct RequestMeta {
    model: Option<String>,
    stream: bool,
}

/// Extracts `"model"` and `"stream"` from a JSON object; non-JSON bodies and
/// wrong-typed fields are treated as absent.
fn request_meta(body: &[u8]) -> RequestMeta {
    let Ok(serde_json::Value::Object(object)) = serde_json::from_slice(body) else {
        return RequestMeta::default();
    };
    RequestMeta {
        model: object
            .get("model")
            .and_then(serde_json::Value::as_str)
            .map(str::to_string),
        stream: object
            .get("stream")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false),
    }
}

/// True when the upstream declared an SSE response.
fn is_event_stream(headers: &HeaderMap) -> bool {
    headers
        .get(CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .map(|value| value.to_ascii_lowercase().contains("text/event-stream"))
        .unwrap_or(false)
}

fn build_response(status: StatusCode, headers: HeaderMap, body: Body) -> Response {
    let mut response = Response::new(body);
    *response.status_mut() = status;
    *response.headers_mut() = headers;
    response
}

fn error_json(kind: &str, message: &str) -> Vec<u8> {
    serde_json::to_vec(&serde_json::json!({
        "error": {
            "type": kind,
            "message": message,
        }
    }))
    .unwrap_or_else(|_| br#"{"error":{"type":"proxy_error","message":"internal error"}}"#.to_vec())
}

fn error_response(status: StatusCode, kind: &str, message: &str) -> Response {
    let body = error_json(kind, message);
    let mut headers = HeaderMap::new();
    headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    build_response(status, headers, Body::from(body))
}

/// Header names whose values must never be persisted verbatim.
const SENSITIVE_STORAGE_HEADERS: &[&str] = &[
    "authorization",
    "proxy-authorization",
    "x-api-key",
    "api-key",
];

fn is_sensitive_storage_header(name: &str) -> bool {
    SENSITIVE_STORAGE_HEADERS
        .iter()
        .any(|sensitive| name.eq_ignore_ascii_case(sensitive))
}

/// Serialises headers as `name: value\r\n` lines (lossy UTF-8, stable format).
fn serialize_headers(headers: &HeaderMap) -> Vec<u8> {
    serialize_header_lines(headers, false)
}

/// Serialises request headers for persistence, replacing credential values with
/// `[REDACTED]`. Forwarding always uses the unredacted header map.
fn serialize_headers_for_storage(headers: &HeaderMap) -> Vec<u8> {
    serialize_header_lines(headers, true)
}

fn serialize_header_lines(headers: &HeaderMap, redact_credentials: bool) -> Vec<u8> {
    let mut out = Vec::new();
    for (name, value) in headers.iter() {
        out.extend_from_slice(name.as_str().as_bytes());
        out.extend_from_slice(b": ");
        if redact_credentials && is_sensitive_storage_header(name.as_str()) {
            out.extend_from_slice(b"[REDACTED]");
        } else {
            out.extend_from_slice(String::from_utf8_lossy(value.as_bytes()).as_bytes());
        }
        out.extend_from_slice(b"\r\n");
    }
    out
}

/// Immutable fields captured when a request is accepted.
struct TraceInit {
    id: String,
    created_at: i64,
    route_name: String,
    api_type: ApiType,
    path: String,
    model: String,
    is_stream: bool,
    request_headers: Option<Vec<u8>>,
    request_body: Option<Vec<u8>>,
    started: Instant,
}

impl TraceInit {
    fn skeleton_summary(&self) -> TraceSummary {
        TraceSummary {
            id: self.id.clone(),
            created_at: self.created_at,
            route_name: self.route_name.clone(),
            api_type: self.api_type.as_str().to_string(),
            path: self.path.clone(),
            model: self.model.clone(),
            status_code: None,
            outcome: Outcome::Ok,
            error: None,
            is_stream: self.is_stream,
            duration_ms: 0.0,
            ttfb_ms: None,
            prompt_tokens: 0,
            completion_tokens: 0,
            total_tokens: 0,
            throughput_tps: 0.0,
            cost: 0.0,
        }
    }
}

fn emit_started(events: &broadcast::Sender<TraceEvent>, init: &TraceInit) {
    debug!(
        trace_id = %init.id,
        route = %init.route_name,
        model = %init.model,
        path = %init.path,
        "proxy request accepted"
    );
    let _ = events.send(TraceEvent {
        kind: TraceEventKind::Started,
        trace: init.skeleton_summary(),
    });
}

/// Mutable state of one in-flight trace, shared with the response stream's drop
/// guard. [`PendingTrace::finalize`] is idempotent, so exactly one trace is
/// written regardless of which path gets there first.
struct PendingTrace {
    state: Arc<AppState>,
    id: String,
    created_at: i64,
    route_name: String,
    api_type: ApiType,
    path: String,
    model: String,
    is_stream: bool,
    outcome: Outcome,
    error: Option<String>,
    status_code: Option<i64>,
    request_headers: Option<Vec<u8>>,
    request_body: Option<Vec<u8>>,
    response_headers: Option<Vec<u8>>,
    started: Instant,
    parser: UsageParser,
    body: Vec<u8>,
    ttfb_ms: Option<f64>,
    finished: bool,
}

impl PendingTrace {
    fn new(state: Arc<AppState>, init: TraceInit, is_stream: bool) -> Self {
        Self {
            state,
            id: init.id,
            created_at: init.created_at,
            route_name: init.route_name,
            api_type: init.api_type,
            path: init.path,
            model: init.model,
            is_stream,
            outcome: Outcome::Ok,
            error: None,
            status_code: None,
            request_headers: init.request_headers,
            request_body: init.request_body,
            response_headers: None,
            started: init.started,
            parser: UsageParser::new(init.api_type, is_stream),
            body: Vec::new(),
            ttfb_ms: None,
            finished: false,
        }
    }

    /// Appends one response chunk and records TTFB on the first non-empty one.
    fn on_chunk(&mut self, chunk: &[u8]) {
        if !chunk.is_empty() && self.ttfb_ms.is_none() {
            self.ttfb_ms = Some(elapsed_ms(self.started));
        }
        self.parser.push(chunk);
        self.body.extend_from_slice(chunk);
    }

    /// Writes the trace record and emits `completed`, at most once; safe from
    /// `Drop`.
    fn finalize(&mut self) {
        if self.finished {
            return;
        }
        self.finished = true;

        let duration_ms = elapsed_ms(self.started);
        let usage = self.parser.finish();
        let record = TraceRecord {
            id: self.id.clone(),
            created_at: self.created_at,
            route_name: self.route_name.clone(),
            api_type: self.api_type.as_str().to_string(),
            path: self.path.clone(),
            model: self.model.clone(),
            status_code: self.status_code,
            outcome: self.outcome,
            error: self.error.clone(),
            is_stream: self.is_stream,
            duration_ms,
            ttfb_ms: self.ttfb_ms,
            prompt_tokens: usage.prompt_tokens,
            completion_tokens: usage.completion_tokens,
            total_tokens: usage.total_tokens,
            throughput_tps: usage.throughput_tps(duration_ms),
            cost: usage.cost,
            request_headers: self.request_headers.clone(),
            response_headers: self.response_headers.clone(),
            request_body: self.request_body.clone(),
            response_body: if self.body.is_empty() {
                None
            } else {
                Some(self.body.clone())
            },
        };

        let summary = record_summary(&record);
        let _ = self.state.events.send(TraceEvent {
            kind: TraceEventKind::Completed,
            trace: summary,
        });

        if let Err(err) = self.state.store.enqueue(record) {
            warn!(trace_id = %self.id, error = %err, "failed to enqueue trace record");
        }

        info!(
            trace_id = %self.id,
            route = %self.route_name,
            model = %self.model,
            api_type = %self.api_type.as_str(),
            outcome = %self.outcome,
            status = ?self.status_code,
            duration_ms,
            ttfb_ms = ?self.ttfb_ms,
            "proxy request traced"
        );
    }
}

fn record_summary(record: &TraceRecord) -> TraceSummary {
    TraceSummary {
        id: record.id.clone(),
        created_at: record.created_at,
        route_name: record.route_name.clone(),
        api_type: record.api_type.clone(),
        path: record.path.clone(),
        model: record.model.clone(),
        status_code: record.status_code,
        outcome: record.outcome,
        error: record.error.clone(),
        is_stream: record.is_stream,
        duration_ms: record.duration_ms,
        ttfb_ms: record.ttfb_ms,
        prompt_tokens: record.prompt_tokens,
        completion_tokens: record.completion_tokens,
        total_tokens: record.total_tokens,
        throughput_tps: record.throughput_tps,
        cost: record.cost,
    }
}

/// Builds a proxy-generated error trace (no upstream response) and its response.
fn finish_error(
    state: &Arc<AppState>,
    init: TraceInit,
    status: Option<StatusCode>,
    outcome: Outcome,
    error_kind: &str,
    message: String,
) -> Response {
    let body = error_json(error_kind, &message);
    let is_stream = init.is_stream;
    let mut pending = PendingTrace::new(Arc::clone(state), init, is_stream);
    pending.status_code = status.map(|status| i64::from(status.as_u16()));
    pending.outcome = outcome;
    pending.error = Some(message);
    let mut headers = HeaderMap::new();
    headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    pending.response_headers = Some(serialize_headers(&headers));
    pending.body = body.clone();
    pending.parser.push(&body);
    pending.finalize();
    build_response(
        status.unwrap_or(StatusCode::BAD_GATEWAY),
        headers,
        Body::from(body),
    )
}

/// Aborts a spawned task on drop unless disarmed; covers a client disconnect
/// while awaiting the upstream response headers.
struct AbortOnDrop(Option<AbortHandle>);

impl AbortOnDrop {
    fn disarm(&mut self) {
        self.0 = None;
    }
}

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        if let Some(abort) = self.0.take() {
            abort.abort();
        }
    }
}

/// Aborts the upstream request and records a `cancelled` trace if the response
/// stream is dropped before [`PendingTrace::finalize`] has run.
struct StreamGuard {
    shared: Arc<Mutex<PendingTrace>>,
    abort: Option<AbortHandle>,
}

impl Drop for StreamGuard {
    fn drop(&mut self) {
        let Ok(mut pending) = self.shared.lock() else {
            return;
        };
        if pending.finished {
            return;
        }
        if let Some(abort) = self.abort.take() {
            abort.abort();
        }
        pending.outcome = Outcome::Cancelled;
        pending.error = Some("client disconnected before the response completed".to_string());
        pending.finalize();
    }
}

struct StreamState<S> {
    inner: Pin<Box<S>>,
    shared: Arc<Mutex<PendingTrace>>,
    first: Option<Bytes>,
    idle: Duration,
    _guard: StreamGuard,
}

/// Replays `first` and continues the upstream stream with a per-chunk idle
/// deadline (no total cap), finalizing the trace normally, on idle timeout, or
/// through the drop guard if the client disconnects.
fn stream_body<S>(
    shared: Arc<Mutex<PendingTrace>>,
    upstream: S,
    first: Bytes,
    abort: AbortHandle,
    idle: Duration,
) -> Body
where
    S: Stream<Item = reqwest::Result<Bytes>> + Send + 'static,
{
    let guard = StreamGuard {
        shared: Arc::clone(&shared),
        abort: Some(abort),
    };
    let state = StreamState {
        inner: Box::pin(upstream),
        shared,
        first: Some(first),
        idle,
        _guard: guard,
    };

    let stream = futures_util::stream::unfold(state, |mut state| async move {
        if let Some(first) = state.first.take() {
            return Some((Ok::<Bytes, std::io::Error>(first), state));
        }

        match tokio::time::timeout(state.idle, state.inner.next()).await {
            Ok(Some(Ok(chunk))) => {
                if let Ok(mut pending) = state.shared.lock() {
                    pending.on_chunk(&chunk);
                }
                Some((Ok::<Bytes, std::io::Error>(chunk), state))
            }
            Ok(Some(Err(err))) => {
                if let Ok(mut pending) = state.shared.lock() {
                    if !pending.finished {
                        if err.is_timeout() {
                            pending.outcome = Outcome::Timeout;
                            pending.error = Some(format!("upstream stream timed out: {err}"));
                        } else {
                            pending.outcome = Outcome::ProxyError;
                            pending.error = Some(format!("upstream stream error: {err}"));
                        }
                        pending.finalize();
                    }
                }
                Some((Err(std::io::Error::other("upstream stream error")), state))
            }
            Ok(None) => {
                if let Ok(mut pending) = state.shared.lock() {
                    pending.finalize();
                }
                None
            }
            Err(_) => {
                if let Ok(mut pending) = state.shared.lock() {
                    if !pending.finished {
                        pending.outcome = Outcome::Timeout;
                        pending.error = Some(format!(
                            "upstream stream idle for more than {} ms",
                            state.idle.as_millis()
                        ));
                        pending.finalize();
                    }
                }
                None
            }
        }
    });

    Body::from_stream(stream)
}

fn elapsed_ms(started: Instant) -> f64 {
    started.elapsed().as_secs_f64() * 1000.0
}

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn request_meta_extracts_model_and_stream() {
        let meta = request_meta(br#"{"model":"qwen3","stream":true,"messages":[]}"#);
        assert_eq!(meta.model.as_deref(), Some("qwen3"));
        assert!(meta.stream);

        let meta = request_meta(br#"{"model":"qwen3","stream":false}"#);
        assert_eq!(meta.model.as_deref(), Some("qwen3"));
        assert!(!meta.stream);

        // `stream` must be a JSON boolean, not a truthy value.
        let meta = request_meta(br#"{"model":"qwen3","stream":1}"#);
        assert_eq!(meta.model.as_deref(), Some("qwen3"));
        assert!(!meta.stream);
    }

    #[test]
    fn request_meta_tolerates_non_json_and_wrong_types() {
        assert_eq!(request_meta(b""), RequestMeta::default());
        assert_eq!(request_meta(b"not json"), RequestMeta::default());
        assert_eq!(request_meta(b"[]"), RequestMeta::default());
        assert_eq!(request_meta(br#"{"model":42}"#), RequestMeta::default());
        assert_eq!(
            request_meta(br#"{"model":null,"stream":true}"#),
            RequestMeta {
                model: None,
                stream: true
            }
        );
    }

    #[test]
    fn is_event_stream_detects_case_insensitive_content_type() {
        let mut headers = HeaderMap::new();
        assert!(!is_event_stream(&headers));

        headers.insert(
            CONTENT_TYPE,
            HeaderValue::from_static("text/event-stream; charset=utf-8"),
        );
        assert!(is_event_stream(&headers));

        headers.insert(CONTENT_TYPE, HeaderValue::from_static("TEXT/EVENT-STREAM"));
        assert!(is_event_stream(&headers));

        headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
        assert!(!is_event_stream(&headers));
    }

    #[test]
    fn serialize_headers_uses_stable_crlf_format() {
        let mut headers = HeaderMap::new();
        headers.insert("content-type", HeaderValue::from_static("application/json"));
        headers.append("x-multi", HeaderValue::from_static("one"));
        headers.append("x-multi", HeaderValue::from_static("two"));

        let serialized = serialize_headers(&headers);
        let text = String::from_utf8(serialized).unwrap();
        assert!(text.contains("content-type: application/json\r\n"));
        assert!(text.contains("x-multi: one\r\n"));
        assert!(text.contains("x-multi: two\r\n"));
        assert!(text.ends_with("\r\n"));
    }

    #[test]
    fn serialize_headers_is_lossy_for_non_utf8() {
        let mut headers = HeaderMap::new();
        headers.insert(
            "x-binary",
            HeaderValue::from_bytes(b"a\xffb").expect("opaque header value"),
        );
        let text = String::from_utf8(serialize_headers(&headers)).expect("valid utf8 output");
        assert!(text.starts_with("x-binary: a"));
        assert!(text.ends_with("\r\n"));
    }

    #[test]
    fn storage_serializer_redacts_each_sensitive_name_case_insensitively() {
        for name in [
            "authorization",
            "Authorization",
            "AUTHORIZATION",
            "proxy-authorization",
            "Proxy-Authorization",
            "x-api-key",
            "X-Api-Key",
            "api-key",
            "Api-Key",
        ] {
            let mut headers = HeaderMap::new();
            headers.insert(name, HeaderValue::from_static("secret-value"));
            let text = String::from_utf8(serialize_headers_for_storage(&headers)).unwrap();
            assert_eq!(
                text,
                format!("{}: [REDACTED]\r\n", name.to_ascii_lowercase()),
                "case {name} was not redacted"
            );
        }
    }

    #[test]
    fn storage_serializer_preserves_non_sensitive_headers() {
        let mut headers = HeaderMap::new();
        headers.insert("content-type", HeaderValue::from_static("application/json"));
        headers.insert("x-request-id", HeaderValue::from_static("req-1"));
        headers.insert("cookie", HeaderValue::from_static("session=abc"));

        let stored = serialize_headers_for_storage(&headers);
        assert_eq!(stored, serialize_headers(&headers));
        let text = String::from_utf8(stored).unwrap();
        assert!(text.contains("cookie: session=abc\r\n"));
    }

    #[test]
    fn storage_serializer_redacts_multiple_credentials() {
        let mut headers = HeaderMap::new();
        headers.insert("authorization", HeaderValue::from_static("Bearer one"));
        headers.insert("x-api-key", HeaderValue::from_static("two"));
        headers.insert("api-key", HeaderValue::from_static("three"));
        headers.insert("x-request-id", HeaderValue::from_static("keep"));

        let text = String::from_utf8(serialize_headers_for_storage(&headers)).unwrap();
        assert_eq!(text.matches("[REDACTED]").count(), 3);
        assert!(!text.contains("one"));
        assert!(!text.contains("two"));
        assert!(!text.contains("three"));
        assert!(text.contains("x-request-id: keep\r\n"));
    }

    #[test]
    fn storage_serializer_empty_and_non_utf8_credentials() {
        assert!(serialize_headers_for_storage(&HeaderMap::new()).is_empty());

        let mut headers = HeaderMap::new();
        headers.insert(
            "authorization",
            HeaderValue::from_bytes(b"\xff\xfe").expect("opaque header value"),
        );
        assert_eq!(
            serialize_headers_for_storage(&headers),
            b"authorization: [REDACTED]\r\n"
        );
    }

    #[test]
    fn error_json_shape_and_kinds() {
        let value: serde_json::Value = serde_json::from_slice(&error_json(
            "proxy_error",
            "upstream request failed: connection refused",
        ))
        .unwrap();
        assert_eq!(value["error"]["type"], serde_json::json!("proxy_error"));
        assert_eq!(
            value["error"]["message"],
            serde_json::json!("upstream request failed: connection refused")
        );

        let value: serde_json::Value =
            serde_json::from_slice(&error_json("timeout", "too slow")).unwrap();
        assert_eq!(value["error"]["type"], serde_json::json!("timeout"));
    }

    #[test]
    fn trace_init_skeleton_summary_is_empty_metrics() {
        let init = TraceInit {
            id: "id-1".to_string(),
            created_at: 42,
            route_name: "local".to_string(),
            api_type: ApiType::ChatCompletions,
            path: "/v1/chat/completions".to_string(),
            model: "qwen3-32b".to_string(),
            is_stream: true,
            request_headers: None,
            request_body: None,
            started: Instant::now(),
        };
        let summary = init.skeleton_summary();
        assert_eq!(summary.id, "id-1");
        assert_eq!(summary.api_type, "chat_completions");
        assert_eq!(summary.outcome, Outcome::Ok);
        assert_eq!(summary.status_code, None);
        assert_eq!(summary.duration_ms, 0.0);
        assert_eq!(summary.ttfb_ms, None);
        assert_eq!(summary.prompt_tokens, 0);
        assert_eq!(summary.cost, 0.0);
        assert!(summary.is_stream);
    }

    #[test]
    fn trace_event_serializes_snake_case_kinds() {
        let init = TraceInit {
            id: "id-1".to_string(),
            created_at: 42,
            route_name: "local".to_string(),
            api_type: ApiType::Other,
            path: "/v1/x".to_string(),
            model: "m".to_string(),
            is_stream: false,
            request_headers: None,
            request_body: None,
            started: Instant::now(),
        };
        for (kind, expected) in [
            (TraceEventKind::Started, "started"),
            (TraceEventKind::Completed, "completed"),
        ] {
            let event = TraceEvent {
                kind,
                trace: init.skeleton_summary(),
            };
            let value = serde_json::to_value(&event).unwrap();
            assert_eq!(value["kind"], serde_json::json!(expected));
            assert_eq!(value["trace"]["id"], serde_json::json!("id-1"));
        }
    }

    #[tokio::test]
    async fn app_state_and_router_build() {
        let dir = tempfile::tempdir().unwrap();
        let store = TraceStore::open(dir.path().join("router.db"))
            .await
            .unwrap();
        let config = crate::config::Config {
            listen: "127.0.0.1:0".to_string(),
            default_route: "local".to_string(),
            request_timeout_secs: 5,
            storage: crate::config::StorageConfig::default(),
            upstream_proxy: crate::config::UpstreamProxyConfig::default(),
            routes: std::collections::HashMap::from([(
                "local".to_string(),
                crate::config::RouteConfig {
                    base_url: "http://127.0.0.1:1/v1".to_string(),
                    api_key: None,
                    models: std::collections::HashMap::new(),
                },
            )]),
        };
        let state = AppState::new(config, store).unwrap();
        let events = state.events.clone();
        let _router = router(state);
        let _rx = events.subscribe();
    }
}
