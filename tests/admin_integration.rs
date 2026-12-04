//! Real-HTTP integration tests for the debug UI and admin APIs.
//!
//! Each test starts the admin router (and, for the end-to-end test, the merged
//! proxy + admin router) on an ephemeral loopback port with a temporary SQLite
//! store, seeds traces directly through [`TraceStore`], and drives the HTTP
//! surface with `reqwest`. No test touches the external network.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::response::IntoResponse;
use axum::Router;
use futures_util::StreamExt;
use reqwest::Client;
use serde_json::{json, Value};
use tempfile::TempDir;
use tokio::time::sleep;

use sparrow::admin;
use sparrow::config::Config;
use sparrow::proxy::{self, AppState, TraceEvent, TraceEventKind};
use sparrow::storage::{Outcome, TraceRecord, TraceStore, TraceSummary};

// ---------------------------------------------------------------------------
// Harness
// ---------------------------------------------------------------------------

fn config_toml(base_url: &str) -> String {
    format!(
        r#"
listen = "127.0.0.1:0"
default_route = "mock"
request_timeout_secs = 10

[storage]
path = "unused.db"
retention_days = 15

[routes.mock]
base_url = "{base_url}"
[routes.mock.models]
alias = "upstream-model"
"#
    )
}

struct TestEnv {
    addr: SocketAddr,
    db_path: PathBuf,
    state: Arc<AppState>,
    client: Client,
    _dir: TempDir,
}

impl TestEnv {
    async fn start(merged: bool, base_url: &str) -> Self {
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("admin.db");
        let config = Config::from_toml_str(&config_toml(base_url)).expect("valid config");
        let store = TraceStore::open(&db_path).await.expect("open store");
        let state = Arc::new(AppState::new(config, store).expect("build app state"));

        let app = if merged {
            proxy::router_with_state(Arc::clone(&state)).merge(admin::router(Arc::clone(&state)))
        } else {
            admin::router(Arc::clone(&state))
        };

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind admin");
        let addr = listener.local_addr().expect("admin addr");
        tokio::spawn(async move {
            axum::serve(listener, app).await.expect("serve admin");
        });

        Self {
            addr,
            db_path,
            state,
            client: Client::builder().no_proxy().build().expect("http client"),
            _dir: dir,
        }
    }

    fn url(&self, path: &str) -> String {
        format!("http://{}{}", self.addr, path)
    }

    async fn seed(&self, records: Vec<TraceRecord>) {
        for record in records {
            self.state.store.enqueue(record).expect("enqueue trace");
        }
        self.state.store.flush().await.expect("flush traces");
    }

    async fn get_json(&self, path: &str) -> (reqwest::StatusCode, Value) {
        let response = self.client.get(self.url(path)).send().await.expect("GET");
        let status = response.status();
        let body = response.text().await.expect("body");
        let value: Value = serde_json::from_str(&body)
            .unwrap_or_else(|err| panic!("invalid JSON from {path}: {err}: {body}"));
        (status, value)
    }
}

const EMPTY_HEADERS: &[u8] = b"x-seed: 1\r\n";

fn record(
    id: &str,
    created_at: i64,
    route: &str,
    api_type: &str,
    model: &str,
    outcome: Outcome,
) -> TraceRecord {
    TraceRecord {
        id: id.to_string(),
        created_at,
        route_name: route.to_string(),
        api_type: api_type.to_string(),
        path: "/v1/chat/completions".to_string(),
        model: model.to_string(),
        status_code: Some(200),
        outcome,
        error: None,
        is_stream: false,
        duration_ms: 12.5,
        ttfb_ms: Some(3.25),
        prompt_tokens: 10,
        completion_tokens: 5,
        total_tokens: 15,
        throughput_tps: 400.0,
        cost: 0.001,
        request_headers: Some(EMPTY_HEADERS.to_vec()),
        response_headers: Some(b"content-type: application/json\r\n".to_vec()),
        request_body: Some(format!(r#"{{"model":"{model}"}}"#).into_bytes()),
        response_body: Some(b"{\"ok\":true}".to_vec()),
    }
}

/// Five traces covering all filter dimensions; `t5` is newest.
fn standard_records() -> Vec<TraceRecord> {
    vec![
        record(
            "t1",
            1_000,
            "local",
            "chat_completions",
            "model-a",
            Outcome::Ok,
        ),
        record(
            "t2",
            2_000,
            "local",
            "messages",
            "model-b",
            Outcome::UpstreamError,
        ),
        record(
            "t3",
            3_000,
            "openrouter",
            "chat_completions",
            "model-a",
            Outcome::Timeout,
        ),
        record(
            "t4",
            4_000,
            "openrouter",
            "responses",
            "model-c",
            Outcome::ProxyError,
        ),
        record(
            "t5",
            5_000,
            "local",
            "chat_completions",
            "model-a",
            Outcome::Ok,
        ),
    ]
}

fn ids(value: &Value) -> Vec<String> {
    value["traces"]
        .as_array()
        .expect("traces array")
        .iter()
        .map(|trace| trace["id"].as_str().expect("id string").to_string())
        .collect()
}

/// Minimal standard base64 decoder used to prove lossless round-trips.
fn base64_decode(input: &str) -> Vec<u8> {
    fn sextet(byte: u8) -> Option<u32> {
        match byte {
            b'A'..=b'Z' => Some(u32::from(byte - b'A')),
            b'a'..=b'z' => Some(u32::from(byte - b'a') + 26),
            b'0'..=b'9' => Some(u32::from(byte - b'0') + 52),
            b'+' => Some(62),
            b'/' => Some(63),
            _ => None,
        }
    }

    let mut out = Vec::with_capacity(input.len() / 4 * 3);
    let mut accumulator: u32 = 0;
    let mut bits = 0;
    for byte in input.bytes() {
        if byte == b'=' {
            break;
        }
        let value = sextet(byte).unwrap_or_else(|| panic!("invalid base64 character {byte}"));
        accumulator = (accumulator << 6) | value;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push(((accumulator >> bits) & 0xff) as u8);
        }
    }
    out
}

fn assert_json_error(status: reqwest::StatusCode, expected: u16, value: &Value, kind: &str) {
    assert_eq!(status.as_u16(), expected, "unexpected status: {value}");
    assert_eq!(value["error"]["type"], kind, "unexpected error: {value}");
    assert!(
        value["error"]["message"].as_str().is_some(),
        "missing error message: {value}"
    );
}

// ---------------------------------------------------------------------------
// UI
// ---------------------------------------------------------------------------

#[tokio::test]
async fn ui_page_is_embedded_and_self_contained() {
    let env = TestEnv::start(false, "http://127.0.0.1:1/v1").await;

    for path in ["/_ui", "/_ui/"] {
        let response = env.client.get(env.url(path)).send().await.expect("GET ui");
        assert_eq!(response.status().as_u16(), 200, "path {path}");
        let content_type = response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default()
            .to_string();
        assert!(
            content_type.starts_with("text/html") && content_type.contains("charset=utf-8"),
            "unexpected content-type: {content_type}"
        );
        let body = response.text().await.expect("ui body");
        assert_eq!(body, admin::UI_HTML, "UI must be served verbatim");
    }

    let html = admin::UI_HTML;
    for id in [
        "stats-total",
        "stats-cost",
        "stats-uptime",
        "stats-outcomes",
        "filter-route",
        "filter-api-type",
        "filter-model",
        "filter-outcome",
        "filter-clear",
        "trace-table",
        "trace-table-body",
        "pause-toggle",
        "delete-all",
        "conn-status",
        "detail-drawer",
        "detail-body",
    ] {
        assert!(
            html.contains(&format!("id=\"{id}\"")),
            "UI is missing element id {id}"
        );
    }

    assert!(
        !html.contains("http://") && !html.contains("https://"),
        "UI must not reference external assets"
    );
    assert!(
        !html.contains("onclick=") && !html.contains("onsubmit="),
        "UI must not use inline event handlers"
    );
}

// ---------------------------------------------------------------------------
// GET /_api/traces
// ---------------------------------------------------------------------------

#[tokio::test]
async fn trace_list_default_filters_and_pagination() {
    let env = TestEnv::start(false, "http://127.0.0.1:1/v1").await;
    env.seed(standard_records()).await;

    let (status, body) = env.get_json("/_api/traces").await;
    assert_eq!(status.as_u16(), 200);
    assert_eq!(body["total"], 5);
    assert_eq!(body["limit"], 100);
    assert_eq!(body["offset"], 0);
    assert_eq!(ids(&body), ["t5", "t4", "t3", "t2", "t1"]);

    // Empty and unknown parameters are ignored.
    for path in [
        "/_api/traces?route_name=&api_type=&model=&outcome=&unknown=1",
        "/_api/traces?limit=&offset=",
    ] {
        let (status, body) = env.get_json(path).await;
        assert_eq!(status.as_u16(), 200, "path {path}");
        assert_eq!(body["total"], 5, "path {path}");
    }

    // Each filter individually.
    let cases: &[(&str, &[&str])] = &[
        ("route_name=local", &["t5", "t2", "t1"]),
        ("route_name=openrouter", &["t4", "t3"]),
        ("api_type=chat_completions", &["t5", "t3", "t1"]),
        ("api_type=messages", &["t2"]),
        ("model=model-a", &["t5", "t3", "t1"]),
        ("outcome=ok", &["t5", "t1"]),
        ("outcome=upstream_error", &["t2"]),
        ("outcome=timeout", &["t3"]),
        ("outcome=cancelled", &[]),
    ];
    for (query, expected) in cases {
        let (status, body) = env.get_json(&format!("/_api/traces?{query}")).await;
        assert_eq!(status.as_u16(), 200, "query {query}");
        assert_eq!(ids(&body), *expected, "query {query}");
        assert_eq!(
            body["total"].as_u64().expect("total"),
            expected.len() as u64,
            "query {query}"
        );
    }

    // Combined filters are AND-ed.
    let (_, body) = env
        .get_json(
            "/_api/traces?route_name=local&api_type=chat_completions&model=model-a&outcome=ok",
        )
        .await;
    assert_eq!(ids(&body), ["t5", "t1"]);
    assert_eq!(body["total"], 2);

    let (_, body) = env
        .get_json("/_api/traces?route_name=openrouter&outcome=ok")
        .await;
    assert!(ids(&body).is_empty());
    assert_eq!(body["total"], 0);

    // Pagination and ordering (newest first).
    let (_, body) = env.get_json("/_api/traces?limit=2&offset=0").await;
    assert_eq!(ids(&body), ["t5", "t4"]);
    assert_eq!(body["limit"], 2);
    let (_, body) = env.get_json("/_api/traces?limit=2&offset=2").await;
    assert_eq!(ids(&body), ["t3", "t2"]);
    let (_, body) = env.get_json("/_api/traces?limit=2&offset=4").await;
    assert_eq!(ids(&body), ["t1"]);
    assert_eq!(body["total"], 5);
    let (_, body) = env.get_json("/_api/traces?limit=2&offset=10").await;
    assert!(ids(&body).is_empty());
    assert_eq!(body["total"], 5);

    // `limit` is clamped into 1..=500.
    let (_, body) = env.get_json("/_api/traces?limit=0").await;
    assert_eq!(body["limit"], 1);
    assert_eq!(ids(&body), ["t5"]);
    let (_, body) = env.get_json("/_api/traces?limit=9999").await;
    assert_eq!(body["limit"], 500);
    assert_eq!(ids(&body).len(), 5);
}

#[tokio::test]
async fn trace_list_rejects_invalid_parameters_as_json() {
    let env = TestEnv::start(false, "http://127.0.0.1:1/v1").await;
    env.seed(standard_records()).await;

    for query in ["outcome=bogus", "outcome=OK"] {
        let (status, body) = env.get_json(&format!("/_api/traces?{query}")).await;
        assert_json_error(status, 400, &body, "bad_request");
        assert!(
            body["error"]["message"]
                .as_str()
                .unwrap_or_default()
                .contains("outcome"),
            "message should mention outcome: {body}"
        );
    }

    for query in ["limit=abc", "offset=abc", "limit=-5", "offset=1.5"] {
        let (status, body) = env.get_json(&format!("/_api/traces?{query}")).await;
        assert_json_error(status, 400, &body, "bad_request");
    }

    // The failed requests did not disturb the data.
    let (_, body) = env.get_json("/_api/traces").await;
    assert_eq!(body["total"], 5);
}

// ---------------------------------------------------------------------------
// GET /_api/traces/{id}
// ---------------------------------------------------------------------------

#[tokio::test]
async fn trace_detail_round_trips_binary_payloads() {
    let env = TestEnv::start(false, "http://127.0.0.1:1/v1").await;

    let binary_headers: Vec<u8> = vec![
        0xff, 0xfe, b'x', b'-', b't', b'e', b's', b't', b':', b' ', 0x80, b'\r', b'\n',
    ];
    let binary_request: Vec<u8> = vec![0x00, 0xff, 0xfe, 0x80, 0x01, 0x00, b'{', b'}'];
    let mut large_response: Vec<u8> = vec![0x00; 64 * 1024];
    large_response.extend_from_slice(&[0xff, 0xfe, 0xfd, 0x00, 0x01]);
    large_response.extend(std::iter::repeat_n(0x00, 1024));

    let mut binary = record(
        "bin-1",
        9_000,
        "local",
        "chat_completions",
        "model-bin",
        Outcome::Ok,
    );
    binary.request_headers = Some(binary_headers.clone());
    binary.response_headers = Some(vec![0xff, 0x00, 0xfe]);
    binary.request_body = Some(binary_request.clone());
    binary.response_body = Some(large_response.clone());

    let mut absent = record(
        "absent-1",
        8_000,
        "local",
        "chat_completions",
        "model-empty",
        Outcome::Ok,
    );
    absent.request_headers = None;
    absent.response_headers = None;
    absent.request_body = None;
    absent.response_body = None;

    env.seed(vec![binary, absent]).await;

    let (status, body) = env.get_json("/_api/traces/bin-1").await;
    assert_eq!(status.as_u16(), 200);
    assert_eq!(body["summary"]["id"], "bin-1");
    assert_eq!(body["summary"]["route_name"], "local");

    // The embedded summary is byte-for-byte the list summary.
    let (_, list) = env.get_json("/_api/traces").await;
    let listed = list["traces"]
        .as_array()
        .expect("traces array")
        .iter()
        .find(|trace| trace["id"] == "bin-1")
        .expect("bin-1 in list");
    assert_eq!(
        &body["summary"], listed,
        "detail summary must match the list"
    );

    let cases: &[(&str, &[u8])] = &[
        ("request_headers", &binary_headers),
        ("request_body", &binary_request),
        ("response_body", &large_response),
        ("response_headers", &[0xff, 0x00, 0xfe]),
    ];
    for (field, original) in cases {
        let payload = &body[field];
        assert_eq!(
            payload["bytes"].as_u64().expect("byte count") as usize,
            original.len(),
            "byte count for {field}"
        );
        let encoded = payload["base64"]
            .as_str()
            .unwrap_or_else(|| panic!("{field} base64"));
        assert_eq!(
            &base64_decode(encoded),
            original,
            "base64 round-trip for {field}"
        );
        assert!(
            payload["text"].as_str().is_some(),
            "text rendering missing for {field}"
        );
    }

    // The raw NUL bytes survive the JSON round-trip exactly.
    assert!(
        base64_decode(body["response_body"]["base64"].as_str().expect("base64")).contains(&0x00)
    );

    // Absent payloads are null with a zero byte count.
    let (status, body) = env.get_json("/_api/traces/absent-1").await;
    assert_eq!(status.as_u16(), 200);
    for field in [
        "request_headers",
        "response_headers",
        "request_body",
        "response_body",
    ] {
        assert!(body[field]["text"].is_null(), "{field}.text");
        assert!(body[field]["base64"].is_null(), "{field}.base64");
        assert_eq!(body[field]["bytes"], 0, "{field}.bytes");
    }

    // Unknown ids are a JSON 404, not a panic or HTML page.
    let (status, body) = env.get_json("/_api/traces/does-not-exist").await;
    assert_json_error(status, 404, &body, "not_found");
}

// ---------------------------------------------------------------------------
// GET /_api/stats
// ---------------------------------------------------------------------------

#[tokio::test]
async fn stats_report_totals_and_outcomes() {
    let env = TestEnv::start(false, "http://127.0.0.1:1/v1").await;

    let mut records = standard_records();
    for record in &mut records {
        record.cost = 0.25;
    }
    env.seed(records).await;

    let (status, body) = env.get_json("/_api/stats").await;
    assert_eq!(status.as_u16(), 200);
    assert_eq!(body["total_traces"], 5);
    assert_eq!(body["oldest_created_at"], 1_000);
    assert_eq!(body["newest_created_at"], 5_000);
    let cost = body["total_cost"].as_f64().expect("total cost");
    assert!((cost - 1.25).abs() < 1e-9, "total cost was {cost}");
    assert_eq!(body["outcomes"]["ok"], 2);
    assert_eq!(body["outcomes"]["upstream_error"], 1);
    assert_eq!(body["outcomes"]["timeout"], 1);
    assert_eq!(body["outcomes"]["cancelled"], 0);
    assert_eq!(body["outcomes"]["proxy_error"], 1);
    assert!(body["uptime_secs"].as_u64().is_some());
    assert_eq!(body["version"], env!("CARGO_PKG_VERSION"));
}

// ---------------------------------------------------------------------------
// DELETE /_api/traces
// ---------------------------------------------------------------------------

#[tokio::test]
async fn delete_all_is_durable_and_idempotent() {
    let env = TestEnv::start(false, "http://127.0.0.1:1/v1").await;
    env.seed(standard_records()).await;

    let response = env
        .client
        .delete(env.url("/_api/traces"))
        .send()
        .await
        .expect("DELETE traces");
    assert_eq!(response.status().as_u16(), 200);
    let body: Value = response.json().await.expect("delete body");
    assert_eq!(body["deleted"], 5);

    let (_, body) = env.get_json("/_api/traces").await;
    assert_eq!(body["total"], 0);
    assert!(ids(&body).is_empty());

    let (_, body) = env.get_json("/_api/stats").await;
    assert_eq!(body["total_traces"], 0);
    assert_eq!(body["outcomes"]["ok"], 0);

    let response = env
        .client
        .delete(env.url("/_api/traces"))
        .send()
        .await
        .expect("second DELETE");
    let body: Value = response.json().await.expect("delete body");
    assert_eq!(body["deleted"], 0);

    // Unsupported methods on the collection are rejected by the router.
    let response = env
        .client
        .post(env.url("/_api/traces"))
        .send()
        .await
        .expect("POST traces");
    assert_eq!(response.status().as_u16(), 405);
}

// ---------------------------------------------------------------------------
// SSE: GET /_api/traces/stream
// ---------------------------------------------------------------------------

fn parse_sse_blocks(buffer: &mut String) -> Vec<(String, Value)> {
    let mut events = Vec::new();
    while let Some(index) = buffer.find("\n\n") {
        let block = buffer[..index].to_string();
        buffer.drain(..index + 2);

        let mut name = "message".to_string();
        let mut data = String::new();
        for line in block.lines() {
            if let Some(value) = line.strip_prefix("event:") {
                name = value.trim().to_string();
            } else if let Some(value) = line.strip_prefix("data:") {
                if !data.is_empty() {
                    data.push('\n');
                }
                data.push_str(value.trim_start());
            }
        }
        if data.is_empty() {
            continue;
        }
        if let Ok(value) = serde_json::from_str::<Value>(&data) {
            events.push((name, value));
        }
    }
    events
}

async fn collect_sse(
    response: reqwest::Response,
    want: usize,
    timeout: Duration,
) -> Vec<(String, Value)> {
    let mut stream = response.bytes_stream();
    let mut buffer = String::new();
    let future = async {
        let mut events = Vec::new();
        while events.len() < want {
            match stream.next().await {
                Some(Ok(chunk)) => {
                    buffer.push_str(&String::from_utf8_lossy(&chunk));
                    events.extend(parse_sse_blocks(&mut buffer));
                }
                Some(Err(err)) => panic!("SSE stream error: {err}"),
                None => panic!("SSE stream ended after {} event(s)", events.len()),
            }
        }
        events
    };
    tokio::time::timeout(timeout, future)
        .await
        .expect("timed out waiting for SSE events")
}

fn summary(id: &str, kind: &str) -> TraceSummary {
    TraceSummary {
        id: id.to_string(),
        created_at: 1_000,
        route_name: "local".to_string(),
        api_type: "chat_completions".to_string(),
        path: format!("/v1/{kind}"),
        model: "model-a".to_string(),
        status_code: Some(200),
        outcome: Outcome::Ok,
        error: None,
        is_stream: false,
        duration_ms: 1.0,
        ttfb_ms: Some(0.5),
        prompt_tokens: 1,
        completion_tokens: 2,
        total_tokens: 3,
        throughput_tps: 2_000.0,
        cost: 0.0,
    }
}

#[tokio::test]
async fn trace_stream_is_not_shadowed_by_the_id_route() {
    let env = TestEnv::start(false, "http://127.0.0.1:1/v1").await;

    // Static route vs. `/{id}` precedence: this must be 200 SSE, not 404.
    let response = env
        .client
        .get(env.url("/_api/traces/stream"))
        .send()
        .await
        .expect("connect SSE");
    assert_eq!(response.status().as_u16(), 200);
    let content_type = response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_string();
    assert!(
        content_type.starts_with("text/event-stream"),
        "unexpected content-type: {content_type}"
    );

    // Publish one Started and one Completed event for the same trace.
    env.state
        .events
        .send(TraceEvent {
            kind: TraceEventKind::Started,
            trace: summary("evt-1", "started"),
        })
        .expect("publish started");
    env.state
        .events
        .send(TraceEvent {
            kind: TraceEventKind::Completed,
            trace: summary("evt-1", "completed"),
        })
        .expect("publish completed");

    let events = collect_sse(response, 2, Duration::from_secs(3)).await;
    assert_eq!(events.len(), 2);
    assert_eq!(events[0].0, "trace");
    assert_eq!(events[0].1["kind"], "started");
    assert_eq!(events[0].1["trace"]["id"], "evt-1");
    assert_eq!(events[1].0, "trace");
    assert_eq!(events[1].1["kind"], "completed");
    assert_eq!(events[1].1["trace"]["id"], "evt-1");
}

#[tokio::test]
async fn trace_stream_survives_no_subscribers() {
    // Publishing with no subscribers must never fail a request path.
    let env = TestEnv::start(false, "http://127.0.0.1:1/v1").await;
    let _ = env.state.events.send(TraceEvent {
        kind: TraceEventKind::Started,
        trace: summary("evt-2", "started"),
    });
    let _ = env.state.events.send(TraceEvent {
        kind: TraceEventKind::Completed,
        trace: summary("evt-2", "completed"),
    });

    // The stream still works for a subscriber that arrives afterwards.
    let response = env
        .client
        .get(env.url("/_api/traces/stream"))
        .send()
        .await
        .expect("connect SSE");
    env.state
        .events
        .send(TraceEvent {
            kind: TraceEventKind::Completed,
            trace: summary("evt-3", "completed"),
        })
        .expect("publish");
    let events = collect_sse(response, 1, Duration::from_secs(3)).await;
    assert_eq!(events[0].1["trace"]["id"], "evt-3");
}

// ---------------------------------------------------------------------------
// End-to-end: merged proxy + admin router
// ---------------------------------------------------------------------------

async fn start_mock_upstream() -> SocketAddr {
    async fn handler() -> axum::response::Response {
        axum::Json(json!({
            "id": "chatcmpl-admin",
            "object": "chat.completion",
            "choices": [{"index": 0, "message": {"role": "assistant", "content": "hi"}}],
            "usage": {"prompt_tokens": 7, "completion_tokens": 3, "total_tokens": 10, "cost": 0.0005}
        }))
        .into_response()
    }

    let app = Router::new().fallback(handler);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind mock upstream");
    let addr = listener.local_addr().expect("mock addr");
    tokio::spawn(async move {
        axum::serve(listener, app).await.expect("serve mock");
    });
    addr
}

async fn wait_for_total(env: &TestEnv, expected: u64) -> Value {
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        let (_, body) = env.get_json("/_api/traces").await;
        if body["total"].as_u64() == Some(expected) {
            return body;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for {expected} traces, last body: {body}"
        );
        sleep(Duration::from_millis(25)).await;
    }
}

#[tokio::test]
async fn merged_router_proxies_requests_and_feeds_the_admin_api() {
    let mock_addr = start_mock_upstream().await;
    let env = TestEnv::start(true, &format!("http://{mock_addr}/v1")).await;

    // Subscribe before the request so both events are observed.
    let stream = env
        .client
        .get(env.url("/_api/traces/stream"))
        .send()
        .await
        .expect("connect SSE");

    let response = env
        .client
        .post(env.url("/v1/chat/completions"))
        .header("authorization", "Bearer test-token")
        .json(&json!({
            "model": "alias",
            "messages": [{"role": "user", "content": "hello"}]
        }))
        .send()
        .await
        .expect("proxy request");
    assert_eq!(response.status().as_u16(), 200);
    let proxy_body: Value = response.json().await.expect("proxy JSON");
    assert_eq!(proxy_body["id"], "chatcmpl-admin");

    let events = collect_sse(stream, 2, Duration::from_secs(3)).await;
    assert_eq!(events[0].1["kind"], "started");
    assert_eq!(events[1].1["kind"], "completed");
    let trace_id = events[1].1["trace"]["id"]
        .as_str()
        .expect("trace id")
        .to_string();
    assert_eq!(events[0].1["trace"]["id"], trace_id.as_str());

    let body = wait_for_total(&env, 1).await;
    assert_eq!(body["traces"][0]["id"], trace_id.as_str());
    assert_eq!(body["traces"][0]["route_name"], "mock");
    // The proxy rewrites the alias to the configured upstream model.
    assert_eq!(body["traces"][0]["model"], "upstream-model");
    assert_eq!(body["traces"][0]["outcome"], "ok");
    assert_eq!(body["traces"][0]["total_tokens"], 10);

    let (status, detail) = env.get_json(&format!("/_api/traces/{trace_id}")).await;
    assert_eq!(status.as_u16(), 200);
    assert_eq!(detail["summary"]["id"], trace_id.as_str());
    let response_body = detail["response_body"]["text"]
        .as_str()
        .expect("response body text");
    assert!(response_body.contains("chatcmpl-admin"));
    let request_body = detail["request_body"]["text"]
        .as_str()
        .expect("request body text");
    assert!(request_body.contains("upstream-model"));

    // The admin surface is on the same port as the proxy.
    let (status, _) = env.get_json("/_api/stats").await;
    assert_eq!(status.as_u16(), 200);
    assert_eq!(env.db_path, env.state.store.db_path());
}

// ---------------------------------------------------------------------------
// Graceful shutdown (spawns the real binary)
// ---------------------------------------------------------------------------

#[cfg(unix)]
#[tokio::test]
async fn sigterm_flushes_traces_and_exits_cleanly() {
    use std::process::{Command, Stdio};

    // The binary installs this itself, but the test process needs a provider
    // before building its own `reqwest` client.
    sparrow::upstream::install_crypto_provider();
    let mock_addr = start_mock_upstream().await;

    // Pick a free port, then release it for the child process.
    let probe = std::net::TcpListener::bind("127.0.0.1:0").expect("probe listener");
    let port = probe.local_addr().expect("probe addr").port();
    drop(probe);

    let dir = tempfile::tempdir().expect("tempdir");
    let db_path = dir.path().join("shutdown.db");
    let config_path = dir.path().join("sparrow.toml");
    let stderr_path = dir.path().join("stderr.log");
    let toml = format!(
        r#"
listen = "127.0.0.1:{port}"
default_route = "mock"
request_timeout_secs = 10

[storage]
path = "{}"
retention_days = 15

[routes.mock]
base_url = "http://{mock_addr}/v1"
[routes.mock.models]
alias = "upstream-model"
"#,
        db_path.display()
    );
    std::fs::write(&config_path, toml).expect("write config");

    let stderr = std::fs::File::create(&stderr_path).expect("create log");
    let mut child = Command::new(env!("CARGO_BIN_EXE_sparrow"))
        .arg("--config")
        .arg(&config_path)
        .env("RUST_LOG", "warn")
        .stdout(Stdio::null())
        .stderr(Stdio::from(stderr))
        .spawn()
        .expect("spawn sparrow binary");

    let client = Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(2))
        .build()
        .expect("http client");
    let base = format!("http://127.0.0.1:{port}");

    // Wait for the server to accept requests.
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        match client.get(format!("{base}/_ui")).send().await {
            Ok(response) if response.status().as_u16() == 200 => break,
            _ => {}
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let log = std::fs::read_to_string(&stderr_path).unwrap_or_default();
            panic!("sparrow did not become ready in time; stderr:\n{log}");
        }
        sleep(Duration::from_millis(50)).await;
    }

    let response = client
        .post(format!("{base}/v1/chat/completions"))
        .header("authorization", "Bearer test-token")
        .json(&json!({
            "model": "alias",
            "messages": [{"role": "user", "content": "shutdown"}]
        }))
        .send()
        .await
        .expect("proxy request through the binary");
    assert_eq!(response.status().as_u16(), 200);

    // Wait until the trace is visible over the admin API.
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let response = client
            .get(format!("{base}/_api/traces"))
            .send()
            .await
            .expect("list traces");
        let body: Value = response.json().await.expect("list JSON");
        if body["total"].as_u64().unwrap_or(0) >= 1 {
            break;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let log = std::fs::read_to_string(&stderr_path).unwrap_or_default();
            panic!("trace never appeared; stderr:\n{log}");
        }
        sleep(Duration::from_millis(50)).await;
    }

    let pid = child.id();
    let kill = Command::new("kill")
        .arg("-TERM")
        .arg(pid.to_string())
        .status();
    let sent = matches!(kill, Ok(status) if status.success());
    if !sent {
        // Platform without a usable `kill`: clean up and skip gracefully.
        let _ = child.kill();
        let _ = child.wait();
        eprintln!("skipping SIGTERM assertion: `kill` is unavailable");
        return;
    }

    let status = tokio::time::timeout(
        Duration::from_secs(10),
        tokio::task::spawn_blocking(move || child.wait()),
    )
    .await
    .expect("child did not exit after SIGTERM")
    .expect("wait task")
    .expect("child wait");
    assert!(status.success(), "binary exited with {status:?}");

    // Reopen the temp database in this process: the trace must have been
    // flushed before exit.
    let reader = TraceStore::open(&db_path).await.expect("reopen store");
    let traces = reader.list_traces(10).await.expect("list persisted traces");
    assert_eq!(traces.len(), 1, "expected exactly one persisted trace");
    assert_eq!(traces[0].route_name, "mock");
    assert_eq!(traces[0].model, "upstream-model");
    assert_eq!(traces[0].outcome, Outcome::Ok);
    reader.shutdown().await.expect("shutdown reader");
}
