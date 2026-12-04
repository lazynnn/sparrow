//! Debug UI and admin APIs (`/_ui`, `/_api/*`).
//!
//! The admin router is independent of the proxy router: both are built from the
//! same [`Arc<AppState>`](crate::proxy::AppState) and merged into the single
//! listening port (see `src/main.rs`).
//!
//! # Endpoints
//!
//! * `GET /_ui`, `GET /_ui/` — embedded single-file HTML debug UI
//!   ([`UI_HTML`]). No build step, no external assets.
//! * `GET /_api/traces` — newest-first trace list with exact-match filters
//!   (`route_name`, `api_type`, `model`, `outcome`) and `limit`/`offset`
//!   pagination. Responds with
//!   `{"traces": [...], "total": N, "limit": L, "offset": O}` where `total` is
//!   the number of traces matching the filters *before* pagination.
//! * `GET /_api/traces/{id}` — one trace with decompressed headers/bodies.
//! * `GET /_api/traces/stream` — live `trace` events (SSE) from the proxy's
//!   broadcast bus. Slow consumers that lag are skipped rather than
//!   disconnected; the stream ends when the bus closes.
//! * `GET /_api/stats` — storage totals plus per-outcome counts, process
//!   uptime and the crate version.
//! * `DELETE /_api/traces` — delete every trace (cold bodies cascade) and
//!   return the number deleted. Idempotent.
//!
//! Every error response is JSON of the shape
//! `{"error": {"type": "...", "message": "..."}}`. Internal storage details
//! (paths, SQL) are logged via `tracing` but never returned to clients.

use std::collections::HashMap;
use std::convert::Infallible;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use axum::extract::rejection::QueryRejection;
use axum::extract::{Path, Query, State};
use axum::http::{header, HeaderValue, StatusCode};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::Router;
use futures_util::StreamExt;
use serde::Serialize;
use tokio_stream::wrappers::BroadcastStream;
use tracing::warn;

use crate::proxy::{AppState, TraceEvent};
use crate::storage::{Outcome, TraceFilter};

/// Number of route entries registered by [`router`] (used for startup logs).
pub const ROUTE_COUNT: usize = 6;

/// The embedded debug UI (single file, no external assets).
pub const UI_HTML: &str = include_str!("ui.html");

/// Default page size for `GET /_api/traces`.
const DEFAULT_LIMIT: u32 = 100;
/// Maximum page size for `GET /_api/traces`.
const MAX_LIMIT: u32 = 500;

/// Process start reference used for `uptime_secs`.
///
/// The standard library does not expose the process start time, so the clock
/// is anchored when the admin router is first built (immediately before the
/// listener is bound in `src/main.rs`). Tests build a router per environment,
/// so uptime in tests is measured from that environment's construction.
static PROCESS_START: OnceLock<Instant> = OnceLock::new();

fn process_start() -> Instant {
    *PROCESS_START.get_or_init(Instant::now)
}

/// Builds the admin/debug router from already-shared proxy state.
///
/// The returned router is `Router<()>`: state is attached, so it can be merged
/// into [`crate::proxy::router_with_state`].
pub fn router(state: Arc<AppState>) -> Router {
    // Anchor the uptime clock as early as possible.
    let _ = process_start();

    Router::new()
        .route("/_ui", get(ui_handler))
        .route("/_ui/", get(ui_handler))
        .route("/_api/traces", get(list_traces).delete(delete_traces))
        .route("/_api/traces/stream", get(trace_stream))
        .route("/_api/traces/{id}", get(trace_detail))
        .route("/_api/stats", get(stats))
        .with_state(state)
}

/// Binds `listen` and serves only the admin router (convenience helper).
///
/// Production uses [`router`] merged into the proxy router on one port; this
/// helper exists for tools and tests that want the admin surface alone.
pub async fn serve(state: Arc<AppState>, listen: &str) -> anyhow::Result<()> {
    let listener = tokio::net::TcpListener::bind(listen)
        .await
        .map_err(|err| anyhow::anyhow!("failed to bind {listen}: {err}"))?;
    let addr = listener.local_addr()?;
    tracing::info!(%addr, "sparrow admin listening");
    axum::serve(listener, router(state)).await?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Errors
// ---------------------------------------------------------------------------

#[derive(Serialize)]
struct ErrorBody {
    error: ErrorInner,
}

#[derive(Serialize)]
struct ErrorInner {
    #[serde(rename = "type")]
    kind: String,
    message: String,
}

/// Builds a JSON error response (never leaks internals to the client).
fn api_error(status: StatusCode, kind: &str, message: &str) -> Response {
    let body = ErrorBody {
        error: ErrorInner {
            kind: kind.to_string(),
            message: message.to_string(),
        },
    };
    (status, axum::Json(body)).into_response()
}

fn bad_request(message: &str) -> Response {
    api_error(StatusCode::BAD_REQUEST, "bad_request", message)
}

fn storage_failure(context: &str, err: impl std::fmt::Display) -> Response {
    warn!(error = %err, context, "admin storage operation failed");
    api_error(
        StatusCode::INTERNAL_SERVER_ERROR,
        "internal",
        &format!("storage error while {context}"),
    )
}

// ---------------------------------------------------------------------------
// UI
// ---------------------------------------------------------------------------

async fn ui_handler() -> Response {
    (
        [(
            header::CONTENT_TYPE,
            HeaderValue::from_static("text/html; charset=utf-8"),
        )],
        UI_HTML,
    )
        .into_response()
}

// ---------------------------------------------------------------------------
// GET /_api/traces
// ---------------------------------------------------------------------------

#[derive(Serialize)]
struct ListResponse {
    traces: Vec<crate::storage::TraceSummary>,
    total: u64,
    limit: u32,
    offset: u32,
}

async fn list_traces(
    State(state): State<Arc<AppState>>,
    params: Result<Query<HashMap<String, String>>, QueryRejection>,
) -> Response {
    let Query(params) = match params {
        Ok(params) => params,
        Err(err) => return bad_request(&format!("invalid query string: {err}")),
    };

    let outcome = match non_empty(&params, "outcome") {
        Some(raw) => match Outcome::from_str(raw) {
            Ok(outcome) => Some(outcome),
            Err(_) => {
                return bad_request(
                    "invalid `outcome`; expected one of: ok, upstream_error, timeout, cancelled, proxy_error",
                )
            }
        },
        None => None,
    };

    let limit = match parse_u32(&params, "limit") {
        Ok(None) => DEFAULT_LIMIT,
        Ok(Some(limit)) => limit.clamp(1, MAX_LIMIT),
        Err(()) => return bad_request("`limit` must be a non-negative integer"),
    };
    let offset = match parse_u32(&params, "offset") {
        Ok(None) => 0,
        Ok(Some(offset)) => offset,
        Err(()) => return bad_request("`offset` must be a non-negative integer"),
    };

    let filter = TraceFilter {
        route_name: non_empty(&params, "route_name").map(str::to_string),
        api_type: non_empty(&params, "api_type").map(str::to_string),
        model: non_empty(&params, "model").map(str::to_string),
        outcome,
    };

    let total = match state.store.count_filtered(&filter).await {
        Ok(total) => total,
        Err(err) => return storage_failure("counting traces", err),
    };
    let traces = match state
        .store
        .list_traces_filtered(&filter, limit, offset)
        .await
    {
        Ok(traces) => traces,
        Err(err) => return storage_failure("listing traces", err),
    };

    axum::Json(ListResponse {
        traces,
        total,
        limit,
        offset,
    })
    .into_response()
}

/// Returns a trimmed, non-empty query parameter (empty/unknown = no filter).
fn non_empty<'a>(params: &'a HashMap<String, String>, key: &str) -> Option<&'a str> {
    params
        .get(key)
        .map(|value| value.trim())
        .filter(|value| !value.is_empty())
}

/// Parses an optional `u32` query parameter; `Err(())` means malformed.
fn parse_u32(params: &HashMap<String, String>, key: &str) -> Result<Option<u32>, ()> {
    match non_empty(params, key) {
        None => Ok(None),
        Some(raw) => raw.parse::<u32>().map(Some).map_err(|_| ()),
    }
}

// ---------------------------------------------------------------------------
// GET /_api/traces/{id}
// ---------------------------------------------------------------------------

/// One decompressed cold payload.
///
/// `text` is a lossy UTF-8 rendering for display; `base64` is the exact
/// standard-alphabet (padded) encoding so binary payloads round-trip
/// losslessly. Both are `null` when the payload was absent.
#[derive(Serialize)]
struct PayloadDto {
    text: Option<String>,
    base64: Option<String>,
    bytes: usize,
}

#[derive(Serialize)]
struct TraceDetailResponse {
    summary: crate::storage::TraceSummary,
    request_headers: PayloadDto,
    response_headers: PayloadDto,
    request_body: PayloadDto,
    response_body: PayloadDto,
}

async fn trace_detail(State(state): State<Arc<AppState>>, Path(id): Path<String>) -> Response {
    match state.store.get_trace(&id).await {
        Ok(Some(detail)) => axum::Json(TraceDetailResponse {
            summary: detail.summary,
            request_headers: PayloadDto::from_bytes(detail.request_headers.as_deref()),
            response_headers: PayloadDto::from_bytes(detail.response_headers.as_deref()),
            request_body: PayloadDto::from_bytes(detail.request_body.as_deref()),
            response_body: PayloadDto::from_bytes(detail.response_body.as_deref()),
        })
        .into_response(),
        Ok(None) => api_error(StatusCode::NOT_FOUND, "not_found", "trace not found"),
        Err(err) => storage_failure("reading trace", err),
    }
}

impl PayloadDto {
    fn from_bytes(bytes: Option<&[u8]>) -> Self {
        match bytes {
            None => Self {
                text: None,
                base64: None,
                bytes: 0,
            },
            Some(bytes) => Self {
                text: Some(String::from_utf8_lossy(bytes).into_owned()),
                base64: Some(base64_encode(bytes)),
                bytes: bytes.len(),
            },
        }
    }
}

/// Standard base64 (RFC 4648, `+/` alphabet, `=` padding).
///
/// Implemented locally because no base64 crate is a declared dependency.
fn base64_encode(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b0 = u32::from(chunk[0]);
        let b1 = u32::from(chunk.get(1).copied().unwrap_or(0));
        let b2 = u32::from(chunk.get(2).copied().unwrap_or(0));
        let triple = (b0 << 16) | (b1 << 8) | b2;

        out.push(char::from(ALPHABET[((triple >> 18) & 0x3f) as usize]));
        out.push(char::from(ALPHABET[((triple >> 12) & 0x3f) as usize]));
        if chunk.len() > 1 {
            out.push(char::from(ALPHABET[((triple >> 6) & 0x3f) as usize]));
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(char::from(ALPHABET[(triple & 0x3f) as usize]));
        } else {
            out.push('=');
        }
    }
    out
}

// ---------------------------------------------------------------------------
// GET /_api/traces/stream (SSE)
// ---------------------------------------------------------------------------

/// Streams [`TraceEvent`]s as SSE `trace` events.
///
/// Static route vs. `/_api/traces/{id}`: axum's router (matchit) gives static
/// segments precedence over dynamic ones, so `stream` is never captured as a
/// trace id. `admin_integration.rs` asserts this with a real request.
async fn trace_stream(
    State(state): State<Arc<AppState>>,
) -> Sse<impl futures_util::Stream<Item = Result<Event, Infallible>>> {
    let receiver = state.events.subscribe();

    // `BroadcastStream` yields `Lagged(n)` as an error item and keeps going, so
    // skipping errors drops only the missed events and never ends the stream.
    // It ends when the broadcast channel is closed.
    let stream = BroadcastStream::new(receiver).filter_map(|item| async move {
        match item {
            Ok(event) => encode_sse_event(&event),
            Err(err) => {
                warn!(error = %err, "trace stream lagged; skipping missed events");
                None
            }
        }
    });

    Sse::new(stream).keep_alive(KeepAlive::new().interval(Duration::from_secs(15)))
}

fn encode_sse_event(event: &TraceEvent) -> Option<Result<Event, Infallible>> {
    match Event::default().event("trace").json_data(event) {
        Ok(event) => Some(Ok(event)),
        Err(err) => {
            warn!(error = %err, "failed to serialise trace event");
            None
        }
    }
}

// ---------------------------------------------------------------------------
// GET /_api/stats
// ---------------------------------------------------------------------------

#[derive(Serialize)]
struct OutcomeCounts {
    ok: u64,
    upstream_error: u64,
    timeout: u64,
    cancelled: u64,
    proxy_error: u64,
}

#[derive(Serialize)]
struct StatsResponse {
    total_traces: u64,
    oldest_created_at: Option<i64>,
    newest_created_at: Option<i64>,
    total_cost: f64,
    outcomes: OutcomeCounts,
    uptime_secs: u64,
    version: &'static str,
}

async fn stats(State(state): State<Arc<AppState>>) -> Response {
    let storage = match state.store.stats().await {
        Ok(stats) => stats,
        Err(err) => return storage_failure("reading stats", err),
    };

    // Five indexed `COUNT(*)` queries against the outcome index.
    let mut outcomes = OutcomeCounts {
        ok: 0,
        upstream_error: 0,
        timeout: 0,
        cancelled: 0,
        proxy_error: 0,
    };
    for outcome in [
        Outcome::Ok,
        Outcome::UpstreamError,
        Outcome::Timeout,
        Outcome::Cancelled,
        Outcome::ProxyError,
    ] {
        let filter = TraceFilter {
            outcome: Some(outcome),
            ..TraceFilter::default()
        };
        let count = match state.store.count_filtered(&filter).await {
            Ok(count) => count,
            Err(err) => return storage_failure("counting outcomes", err),
        };
        match outcome {
            Outcome::Ok => outcomes.ok = count,
            Outcome::UpstreamError => outcomes.upstream_error = count,
            Outcome::Timeout => outcomes.timeout = count,
            Outcome::Cancelled => outcomes.cancelled = count,
            Outcome::ProxyError => outcomes.proxy_error = count,
        }
    }

    axum::Json(StatsResponse {
        total_traces: storage.total_traces,
        oldest_created_at: storage.oldest_created_at,
        newest_created_at: storage.newest_created_at,
        total_cost: storage.total_cost,
        outcomes,
        uptime_secs: process_start().elapsed().as_secs(),
        version: env!("CARGO_PKG_VERSION"),
    })
    .into_response()
}

// ---------------------------------------------------------------------------
// DELETE /_api/traces
// ---------------------------------------------------------------------------

#[derive(Serialize)]
struct DeleteResponse {
    deleted: u64,
}

async fn delete_traces(State(state): State<Arc<AppState>>) -> Response {
    match state.store.delete_all().await {
        Ok(deleted) => axum::Json(DeleteResponse { deleted }).into_response(),
        Err(err) => storage_failure("deleting traces", err),
    }
}

#[cfg(test)]
mod tests {
    use super::base64_encode;

    #[test]
    fn base64_matches_rfc4648_vectors() {
        let cases: &[(&[u8], &str)] = &[
            (b"", ""),
            (b"f", "Zg=="),
            (b"fo", "Zm8="),
            (b"foo", "Zm9v"),
            (b"foob", "Zm9vYg=="),
            (b"fooba", "Zm9vYmE="),
            (b"foobar", "Zm9vYmFy"),
            (&[0x00], "AA=="),
            (&[0x00, 0xff, 0x80], "AP+A"),
            (&[0xff, 0xfe, 0xfd, 0xfc], "//79/A=="),
        ];
        for (bytes, expected) in cases {
            assert_eq!(base64_encode(bytes), *expected);
        }
    }

    #[test]
    fn base64_covers_all_byte_values() {
        let bytes: Vec<u8> = (0..=255).collect();
        let encoded = base64_encode(&bytes);
        assert_eq!(encoded.len(), bytes.len().div_ceil(3) * 4);
        assert!(encoded
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '+' || c == '/' || c == '='));
    }
}
