//! Hermetic real-HTTP tests: mock upstreams and the proxy run on ephemeral
//! loopback ports, and traces are asserted through a temporary SQLite store.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::body::{Body, Bytes};
use axum::extract::{Request, State};
use axum::response::Response;
use axum::Router;
use futures_util::StreamExt;
use http::header::{HeaderName, AUTHORIZATION, CONTENT_TYPE};
use http::{HeaderValue, StatusCode};
use reqwest::Client;
use tempfile::TempDir;
use tokio::sync::broadcast;
use tokio::time::sleep;

use sparrow::config::{Config, RouteConfig, StorageConfig, UpstreamProxyConfig};
use sparrow::proxy::{self, AppState, TraceEvent, TraceEventKind};
use sparrow::storage::{Outcome, TraceDetail, TraceStore, TraceSummary};

#[derive(Clone)]
enum MockBehavior {
    Json {
        status: u16,
        headers: Vec<(String, String)>,
        body: Vec<u8>,
    },
    Sse {
        chunks: Vec<Vec<u8>>,
        delay: Duration,
    },
    /// Non-SSE chunked body for the non-streaming proxy path.
    ChunkedJson {
        chunks: Vec<Vec<u8>>,
        delays: Vec<Duration>,
    },
    /// SSE body with per-chunk delays for idle/stall scenarios.
    SseDelays {
        chunks: Vec<Vec<u8>>,
        delays: Vec<Duration>,
    },
    DelayJson {
        delay: Duration,
        status: u16,
        body: Vec<u8>,
    },
}

#[derive(Clone, Debug)]
struct CapturedRequest {
    method: String,
    path: String,
    query: Option<String>,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

#[derive(Clone)]
struct MockState {
    behavior: MockBehavior,
    captured: Arc<Mutex<Vec<CapturedRequest>>>,
}

async fn mock_handler(State(state): State<MockState>, request: Request) -> Response {
    let (parts, body) = request.into_parts();
    let body = axum::body::to_bytes(body, 16 * 1024 * 1024)
        .await
        .expect("mock reads request body")
        .to_vec();
    let captured = CapturedRequest {
        method: parts.method.as_str().to_string(),
        path: parts.uri.path().to_string(),
        query: parts.uri.query().map(str::to_string),
        headers: parts
            .headers
            .iter()
            .map(|(name, value)| {
                (
                    name.as_str().to_string(),
                    String::from_utf8_lossy(value.as_bytes()).into_owned(),
                )
            })
            .collect(),
        body,
    };
    state.captured.lock().unwrap().push(captured);

    match &state.behavior {
        MockBehavior::Json {
            status,
            headers,
            body,
        } => json_response(*status, headers, body),
        MockBehavior::DelayJson {
            delay,
            status,
            body,
        } => {
            sleep(*delay).await;
            json_response(*status, &[], body)
        }
        MockBehavior::Sse { chunks, delay } => {
            let delays = vec![*delay; chunks.len()];
            chunked_response(chunks.clone(), delays, "text/event-stream")
        }
        MockBehavior::ChunkedJson { chunks, delays } => {
            chunked_response(chunks.clone(), delays.clone(), "application/json")
        }
        MockBehavior::SseDelays { chunks, delays } => {
            chunked_response(chunks.clone(), delays.clone(), "text/event-stream")
        }
    }
}

/// Builds a chunked response body, sleeping `delays[i]` before chunk `i`.
fn chunked_response(
    chunks: Vec<Vec<u8>>,
    delays: Vec<Duration>,
    content_type: &'static str,
) -> Response {
    let chunks: Arc<Vec<Bytes>> = Arc::new(chunks.into_iter().map(Bytes::from).collect());
    let delays: Arc<Vec<Duration>> = Arc::new(delays);
    let stream = futures_util::stream::unfold(
        (chunks, delays, 0usize),
        move |(chunks, delays, index)| async move {
            if index >= chunks.len() {
                return None;
            }
            let delay = delays.get(index).copied().unwrap_or_default();
            if !delay.is_zero() {
                sleep(delay).await;
            }
            let chunk = chunks[index].clone();
            Some((
                Ok::<Bytes, std::io::Error>(chunk),
                (chunks, delays, index + 1),
            ))
        },
    );
    let mut response = Response::new(Body::from_stream(stream));
    response
        .headers_mut()
        .insert(CONTENT_TYPE, HeaderValue::from_static(content_type));
    response
        .headers_mut()
        .insert("x-mock", HeaderValue::from_static("yes"));
    response
}

fn json_response(status: u16, headers: &[(String, String)], body: &[u8]) -> Response {
    let mut response = Response::new(Body::from(body.to_vec()));
    *response.status_mut() = StatusCode::from_u16(status).expect("valid status");
    for (name, value) in headers {
        response.headers_mut().append(
            HeaderName::from_bytes(name.as_bytes()).expect("valid header name"),
            HeaderValue::from_str(value).expect("valid header value"),
        );
    }
    response
}

async fn start_mock(behavior: MockBehavior) -> (SocketAddr, Arc<Mutex<Vec<CapturedRequest>>>) {
    let captured = Arc::new(Mutex::new(Vec::new()));
    let state = MockState {
        behavior,
        captured: Arc::clone(&captured),
    };
    let app = Router::new().fallback(mock_handler).with_state(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind mock");
    let addr = listener.local_addr().expect("mock addr");
    tokio::spawn(async move {
        axum::serve(listener, app).await.expect("mock serve");
    });
    (addr, captured)
}

fn captured_header<'a>(request: &'a CapturedRequest, name: &str) -> Option<&'a str> {
    request
        .headers
        .iter()
        .find(|(header, _)| header.eq_ignore_ascii_case(name))
        .map(|(_, value)| value.as_str())
}

struct ProxyEnv {
    addr: SocketAddr,
    db_path: std::path::PathBuf,
    events: broadcast::Sender<TraceEvent>,
}

impl ProxyEnv {
    async fn start(config: Config, dir: &TempDir) -> Self {
        let db_path = dir.path().join("traces.db");
        let store = TraceStore::open(&db_path).await.expect("open store");
        let state = AppState::new(config, store).expect("build app state");
        let events = state.events.clone();
        let app = proxy::router(state);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind proxy");
        let addr = listener.local_addr().expect("proxy addr");
        tokio::spawn(async move {
            axum::serve(listener, app).await.expect("proxy serve");
        });
        Self {
            addr,
            db_path,
            events,
        }
    }

    fn url(&self, path: &str) -> String {
        format!("http://{}{}", self.addr, path)
    }

    /// Second handle to the same SQLite file, used for assertions.
    async fn reader(&self) -> TraceStore {
        TraceStore::open(&self.db_path).await.expect("open reader")
    }
}

fn route(base_url: &str, api_key: Option<&str>, models: &[(&str, &str)]) -> RouteConfig {
    RouteConfig {
        base_url: base_url.to_string(),
        api_key: api_key.map(str::to_string),
        models: models
            .iter()
            .map(|(alias, target)| (alias.to_string(), target.to_string()))
            .collect(),
    }
}

fn config(
    default_route: &str,
    request_timeout_secs: u64,
    routes: Vec<(&str, RouteConfig)>,
) -> Config {
    Config {
        listen: "127.0.0.1:0".to_string(),
        default_route: default_route.to_string(),
        request_timeout_secs,
        storage: StorageConfig::default(),
        upstream_proxy: UpstreamProxyConfig::default(),
        routes: routes
            .into_iter()
            .map(|(name, route)| (name.to_string(), route))
            .collect::<HashMap<_, _>>(),
    }
}

fn client() -> Client {
    Client::builder().no_proxy().build().expect("http client")
}

async fn wait_for_traces(store: &TraceStore, count: usize) -> Vec<TraceSummary> {
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        let traces = store.list_traces(100).await.expect("list traces");
        if traces.len() >= count {
            return traces;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for {count} traces (saw {})",
            traces.len()
        );
        sleep(Duration::from_millis(20)).await;
    }
}

async fn trace_detail(store: &TraceStore, id: &str) -> TraceDetail {
    store
        .get_trace(id)
        .await
        .expect("read trace")
        .expect("trace exists")
}

fn assert_throughput(trace: &TraceSummary) {
    let expected = if trace.duration_ms > 0.0 && trace.completion_tokens > 0 {
        trace.completion_tokens as f64 / (trace.duration_ms / 1000.0)
    } else {
        0.0
    };
    assert!(
        (trace.throughput_tps - expected).abs() < 1e-9,
        "throughput {} != {expected}",
        trace.throughput_tps
    );
}

#[tokio::test]
async fn non_streaming_chat_completion_rewrites_only_model() {
    let dir = tempfile::tempdir().unwrap();
    let upstream_body = br#"{"id":"chatcmpl-1","object":"chat.completion","choices":[],"usage":{"prompt_tokens":11,"completion_tokens":22,"total_tokens":33,"cost":0.125}}"#.to_vec();
    let (mock_addr, captured) = start_mock(MockBehavior::Json {
        status: 200,
        headers: vec![
            ("content-type".to_string(), "application/json".to_string()),
            ("x-mock".to_string(), "yes".to_string()),
        ],
        body: upstream_body.clone(),
    })
    .await;
    let base = format!("http://{mock_addr}/v1");
    let cfg = config(
        "local",
        30,
        vec![
            (
                "local",
                route(&base, Some("sk-local"), &[("qwen3", "qwen3-32b")]),
            ),
            (
                "other",
                route(&base, Some("sk-other"), &[("deepseek", "deepseek-chat")]),
            ),
        ],
    );
    let env = ProxyEnv::start(cfg, &dir).await;
    let store = env.reader().await;

    let request_json = serde_json::json!({
        "model": "qwen3",
        "temperature": 0.7,
        "messages": [{"role": "user", "content": "héllo ✓"}],
        "nested": {"a": [1, 2, {"b": true}], "c": null},
        "max_tokens": 64
    });

    let response = client()
        .post(env.url("/v1/chat/completions"))
        .header(AUTHORIZATION, "Bearer client-token")
        .header("x-custom", "kept")
        .json(&request_json)
        .send()
        .await
        .expect("proxy request");
    assert_eq!(response.status(), reqwest::StatusCode::OK);
    assert_eq!(response.headers().get("x-mock").unwrap(), "yes");
    assert_eq!(
        response.headers().get(CONTENT_TYPE).unwrap(),
        "application/json"
    );
    let response_bytes = response.bytes().await.unwrap();
    assert_eq!(response_bytes.as_ref(), upstream_body.as_slice());

    let first = captured.lock().unwrap()[0].clone();
    assert_eq!(first.method, "POST");
    assert_eq!(first.path, "/v1/chat/completions");
    let forwarded: serde_json::Value = serde_json::from_slice(&first.body).unwrap();
    assert_eq!(forwarded["model"], serde_json::json!("qwen3-32b"));
    let mut expected = request_json.clone();
    let mut got = forwarded;
    expected.as_object_mut().unwrap().remove("model");
    got.as_object_mut().unwrap().remove("model");
    assert_eq!(got, expected, "only model may change");
    assert_eq!(
        captured_header(&first, "authorization"),
        Some("Bearer sk-local")
    );
    assert_eq!(captured_header(&first, "x-custom"), Some("kept"));

    let response = client()
        .post(env.url("/v1/chat/completions"))
        .json(&serde_json::json!({"model": "other/deepseek", "messages": []}))
        .send()
        .await
        .expect("proxy request");
    assert_eq!(response.status(), reqwest::StatusCode::OK);
    let second = captured.lock().unwrap()[1].clone();
    let forwarded: serde_json::Value = serde_json::from_slice(&second.body).unwrap();
    assert_eq!(forwarded["model"], serde_json::json!("deepseek-chat"));
    assert_eq!(
        captured_header(&second, "authorization"),
        Some("Bearer sk-other")
    );

    let traces = wait_for_traces(&store, 2).await;
    let trace = traces
        .iter()
        .find(|trace| trace.model == "qwen3-32b")
        .expect("trace for bare alias");
    assert_eq!(trace.route_name, "local");
    assert_eq!(trace.api_type, "chat_completions");
    assert_eq!(trace.path, "/v1/chat/completions");
    assert_eq!(trace.status_code, Some(200));
    assert_eq!(trace.outcome, Outcome::Ok);
    assert!(!trace.is_stream);
    assert_eq!(trace.prompt_tokens, 11);
    assert_eq!(trace.completion_tokens, 22);
    assert_eq!(trace.total_tokens, 33);
    assert!((trace.cost - 0.125).abs() < 1e-12);
    assert!(trace.duration_ms >= 0.0);
    assert!(trace.ttfb_ms.unwrap() >= 0.0);
    assert!(trace.duration_ms >= trace.ttfb_ms.unwrap());
    assert_throughput(trace);

    let detail = trace_detail(&store, &trace.id).await;
    let stored_request: serde_json::Value =
        serde_json::from_slice(detail.request_body.as_deref().unwrap()).unwrap();
    assert_eq!(stored_request["model"], serde_json::json!("qwen3-32b"));
    assert_eq!(
        detail.response_body.as_deref(),
        Some(upstream_body.as_slice())
    );
    let request_headers = String::from_utf8_lossy(detail.request_headers.as_deref().unwrap());
    assert!(request_headers.contains("authorization: [REDACTED]\r\n"));
    assert!(!request_headers.contains("client-token"));
    let response_headers = String::from_utf8_lossy(detail.response_headers.as_deref().unwrap());
    assert!(response_headers.contains("x-mock: yes\r\n"));
    assert!(response_headers.contains("content-type: application/json\r\n"));

    let models: serde_json::Value = client()
        .get(env.url("/v1/models"))
        .send()
        .await
        .expect("models request")
        .json()
        .await
        .expect("models JSON");
    assert_eq!(models["object"], serde_json::json!("list"));
    let ids: Vec<&str> = models["data"]
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| entry["id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, vec!["qwen3", "other/deepseek"]);
    assert_eq!(models["data"][1]["owned_by"], serde_json::json!("other"));
}

#[tokio::test]
async fn messages_auth_uses_x_api_key_and_passthrough_keeps_client_auth() {
    let dir = tempfile::tempdir().unwrap();
    let (mock_addr, captured) = start_mock(MockBehavior::Json {
        status: 200,
        headers: vec![("content-type".to_string(), "application/json".to_string())],
        body: br#"{"usage":{"input_tokens":3,"output_tokens":4}}"#.to_vec(),
    })
    .await;
    let base = format!("http://{mock_addr}/v1");
    let cfg = config(
        "anthropic",
        30,
        vec![
            (
                "anthropic",
                route(&base, Some("sk-ant"), &[("claude", "claude-3-haiku")]),
            ),
            ("passthru", route(&base, None, &[("qwen3", "qwen3-32b")])),
        ],
    );
    let env = ProxyEnv::start(cfg, &dir).await;
    let store = env.reader().await;

    let response = client()
        .post(env.url("/v1/messages"))
        .header(AUTHORIZATION, "Bearer client-token")
        .header("x-api-key", "client-key")
        .json(&serde_json::json!({"model": "claude", "messages": []}))
        .send()
        .await
        .expect("messages request");
    assert_eq!(response.status(), reqwest::StatusCode::OK);

    let injected = captured.lock().unwrap()[0].clone();
    assert_eq!(captured_header(&injected, "x-api-key"), Some("sk-ant"));
    assert_eq!(captured_header(&injected, "authorization"), None);

    let response = client()
        .post(env.url("/v1/messages"))
        .header(AUTHORIZATION, "Bearer client-token")
        .header("x-api-key", "client-key")
        .json(&serde_json::json!({"model": "passthru/qwen3", "messages": []}))
        .send()
        .await
        .expect("passthrough request");
    assert_eq!(response.status(), reqwest::StatusCode::OK);

    let passed = captured.lock().unwrap()[1].clone();
    assert_eq!(
        captured_header(&passed, "authorization"),
        Some("Bearer client-token")
    );
    assert_eq!(captured_header(&passed, "x-api-key"), Some("client-key"));

    let traces = wait_for_traces(&store, 2).await;
    assert!(traces.iter().all(|trace| trace.api_type == "messages"));
    assert!(traces.iter().all(|trace| trace.outcome == Outcome::Ok));
}

#[tokio::test]
async fn streaming_sse_is_forwarded_verbatim_and_fully_traced() {
    let dir = tempfile::tempdir().unwrap();
    let chunks: Vec<Vec<u8>> = vec![
        b"data: {\"choices\":[{\"delta\":{\"content\":\"Hel\"}}]}\n\n".to_vec(),
        b"data: {\"choices\":[{\"delta\":{\"content\":\"lo\"}}]}\n\n".to_vec(),
        b": keep-alive\n\n".to_vec(),
        b"data: {\"choices\":[],\"usage\":{\"prompt_tokens\":5,\"completion_tokens\":7,\"total_tokens\":12,\"cost\":0.001}}\n\n".to_vec(),
        b"data: [DONE]\n\n".to_vec(),
    ];
    let expected: Vec<u8> = chunks.concat();
    let (mock_addr, captured) = start_mock(MockBehavior::Sse {
        chunks,
        delay: Duration::from_millis(25),
    })
    .await;
    let base = format!("http://{mock_addr}/v1");
    let cfg = config(
        "local",
        30,
        vec![(
            "local",
            route(&base, Some("sk-local"), &[("qwen3", "qwen3-32b")]),
        )],
    );
    let env = ProxyEnv::start(cfg, &dir).await;
    let store = env.reader().await;

    let response = client()
        .post(env.url("/v1/chat/completions"))
        .json(&serde_json::json!({"model": "qwen3", "stream": true, "messages": []}))
        .send()
        .await
        .expect("streaming request");
    assert_eq!(response.status(), reqwest::StatusCode::OK);
    assert!(response
        .headers()
        .get(CONTENT_TYPE)
        .unwrap()
        .to_str()
        .unwrap()
        .contains("text/event-stream"));
    let body = response.bytes().await.expect("stream body");
    assert_eq!(body.as_ref(), expected.as_slice());

    assert_eq!(captured.lock().unwrap().len(), 1);

    let traces = wait_for_traces(&store, 1).await;
    let trace = &traces[0];
    assert!(trace.is_stream);
    assert_eq!(trace.outcome, Outcome::Ok);
    assert_eq!(trace.status_code, Some(200));
    assert_eq!(trace.prompt_tokens, 5);
    assert_eq!(trace.completion_tokens, 7);
    assert_eq!(trace.total_tokens, 12);
    assert!((trace.cost - 0.001).abs() < 1e-12);
    assert_throughput(trace);

    let ttfb = trace.ttfb_ms.expect("ttfb recorded");
    assert!(ttfb > 0.0);
    assert!(
        ttfb < trace.duration_ms,
        "ttfb {ttfb} should be below duration {}",
        trace.duration_ms
    );

    let detail = trace_detail(&store, &trace.id).await;
    assert_eq!(detail.response_body.as_deref(), Some(expected.as_slice()));
    let response_headers = String::from_utf8_lossy(detail.response_headers.as_deref().unwrap());
    assert!(response_headers.contains("content-type: text/event-stream"));
}

#[tokio::test]
async fn upstream_500_is_forwarded_exactly_and_traced_as_upstream_error() {
    let dir = tempfile::tempdir().unwrap();
    let error_body = b"boom\x00\xffraw".to_vec();
    let (mock_addr, _captured) = start_mock(MockBehavior::Json {
        status: 500,
        headers: vec![(
            "content-type".to_string(),
            "application/octet-stream".to_string(),
        )],
        body: error_body.clone(),
    })
    .await;
    let base = format!("http://{mock_addr}/v1");
    let cfg = config(
        "local",
        30,
        vec![(
            "local",
            route(&base, Some("sk-local"), &[("qwen3", "qwen3-32b")]),
        )],
    );
    let env = ProxyEnv::start(cfg, &dir).await;
    let store = env.reader().await;

    let response = client()
        .post(env.url("/v1/chat/completions"))
        .json(&serde_json::json!({"model": "qwen3", "messages": []}))
        .send()
        .await
        .expect("proxy request");
    assert_eq!(
        response.status(),
        reqwest::StatusCode::INTERNAL_SERVER_ERROR
    );
    assert_eq!(
        response.headers().get(CONTENT_TYPE).unwrap(),
        "application/octet-stream"
    );
    let body = response.bytes().await.unwrap();
    assert_eq!(body.as_ref(), error_body.as_slice());

    let traces = wait_for_traces(&store, 1).await;
    let trace = &traces[0];
    assert_eq!(trace.outcome, Outcome::UpstreamError);
    assert_eq!(trace.status_code, Some(500));
    assert!(trace.error.as_deref().unwrap().contains("500"));
    assert_eq!(trace.prompt_tokens, 0);
}

#[tokio::test]
async fn unreachable_upstream_returns_502_and_proxy_error_trace() {
    let dir = tempfile::tempdir().unwrap();
    // Reserve and release a port so nothing is listening on it.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let closed_addr = listener.local_addr().unwrap();
    drop(listener);

    let base = format!("http://{closed_addr}/v1");
    let cfg = config(
        "local",
        30,
        vec![(
            "local",
            route(&base, Some("sk-local"), &[("qwen3", "qwen3-32b")]),
        )],
    );
    let env = ProxyEnv::start(cfg, &dir).await;
    let store = env.reader().await;

    let response = client()
        .post(env.url("/v1/chat/completions"))
        .json(&serde_json::json!({"model": "qwen3", "messages": []}))
        .send()
        .await
        .expect("proxy request");
    assert_eq!(response.status(), reqwest::StatusCode::BAD_GATEWAY);
    let body: serde_json::Value = response.json().await.expect("error JSON");
    assert_eq!(body["error"]["type"], serde_json::json!("proxy_error"));
    assert!(!body["error"]["message"].as_str().unwrap().is_empty());

    let traces = wait_for_traces(&store, 1).await;
    let trace = &traces[0];
    assert_eq!(trace.outcome, Outcome::ProxyError);
    assert_eq!(trace.status_code, None);
    assert!(trace.error.is_some());
}

#[tokio::test]
async fn upstream_timeout_returns_504_and_timeout_trace() {
    let dir = tempfile::tempdir().unwrap();
    let (mock_addr, _captured) = start_mock(MockBehavior::DelayJson {
        delay: Duration::from_millis(2500),
        status: 200,
        body: br#"{"ok":true}"#.to_vec(),
    })
    .await;
    let base = format!("http://{mock_addr}/v1");
    let cfg = config(
        "local",
        1,
        vec![(
            "local",
            route(&base, Some("sk-local"), &[("qwen3", "qwen3-32b")]),
        )],
    );
    let env = ProxyEnv::start(cfg, &dir).await;
    let store = env.reader().await;

    let started = Instant::now();
    let response = client()
        .post(env.url("/v1/chat/completions"))
        .json(&serde_json::json!({"model": "qwen3", "messages": []}))
        .send()
        .await
        .expect("proxy request");
    let elapsed = started.elapsed();
    assert_eq!(response.status(), reqwest::StatusCode::GATEWAY_TIMEOUT);
    assert!(
        elapsed < Duration::from_millis(2200),
        "proxy should time out around 1s, took {elapsed:?}"
    );
    let body: serde_json::Value = response.json().await.expect("error JSON");
    assert_eq!(body["error"]["type"], serde_json::json!("timeout"));

    let traces = wait_for_traces(&store, 1).await;
    let trace = &traces[0];
    assert_eq!(trace.outcome, Outcome::Timeout);
    assert_eq!(trace.status_code, Some(504));
    assert!(trace.duration_ms < 2200.0);
}

#[tokio::test]
async fn client_disconnect_mid_stream_records_one_cancelled_trace() {
    let dir = tempfile::tempdir().unwrap();
    let chunks: Vec<Vec<u8>> = (0..20)
        .map(|i| format!("data: {{\"i\":{i}}}\n\n").into_bytes())
        .collect();
    let full_stream: Vec<u8> = chunks.concat();
    let (mock_addr, captured) = start_mock(MockBehavior::Sse {
        chunks,
        delay: Duration::from_millis(50),
    })
    .await;
    let base = format!("http://{mock_addr}/v1");
    let cfg = config(
        "local",
        30,
        vec![(
            "local",
            route(&base, Some("sk-local"), &[("qwen3", "qwen3-32b")]),
        )],
    );
    let env = ProxyEnv::start(cfg, &dir).await;
    let store = env.reader().await;

    let http = client();
    let response = http
        .post(env.url("/v1/chat/completions"))
        .json(&serde_json::json!({"model": "qwen3", "stream": true, "messages": []}))
        .send()
        .await
        .expect("streaming request");
    assert_eq!(response.status(), reqwest::StatusCode::OK);
    let mut stream = response.bytes_stream();
    let first = stream.next().await.expect("first chunk").expect("chunk ok");
    assert!(!first.is_empty());

    drop(stream);
    drop(http);

    let traces = wait_for_traces(&store, 1).await;
    let trace = &traces[0];
    assert_eq!(trace.outcome, Outcome::Cancelled);
    assert!(trace.is_stream);
    assert_eq!(captured.lock().unwrap().len(), 1);

    let detail = trace_detail(&store, &trace.id).await;
    let partial = detail
        .response_body
        .as_deref()
        .expect("partial response body captured");
    assert!(!partial.is_empty(), "partial body must not be empty");
    assert!(
        full_stream.starts_with(partial),
        "partial body must be a prefix of the full stream"
    );
    assert!(
        partial.len() < full_stream.len(),
        "client cancelled before the stream ended"
    );

    // Cancel and normal completion must be mutually exclusive.
    sleep(Duration::from_millis(500)).await;
    let traces = store.list_traces(100).await.unwrap();
    assert_eq!(traces.len(), 1, "no second trace may be written");
    assert_eq!(traces[0].id, trace.id);
}

#[tokio::test]
async fn started_and_completed_events_share_the_trace_id() {
    let dir = tempfile::tempdir().unwrap();
    let (mock_addr, _captured) = start_mock(MockBehavior::Json {
        status: 200,
        headers: vec![("content-type".to_string(), "application/json".to_string())],
        body: br#"{"usage":{"prompt_tokens":1,"completion_tokens":2,"total_tokens":3}}"#.to_vec(),
    })
    .await;
    let base = format!("http://{mock_addr}/v1");
    let cfg = config(
        "local",
        30,
        vec![(
            "local",
            route(&base, Some("sk-local"), &[("qwen3", "qwen3-32b")]),
        )],
    );
    let env = ProxyEnv::start(cfg, &dir).await;

    let mut events = env.events.subscribe();
    let response = client()
        .post(env.url("/v1/chat/completions"))
        .json(&serde_json::json!({"model": "qwen3", "messages": []}))
        .send()
        .await
        .expect("proxy request");
    assert_eq!(response.status(), reqwest::StatusCode::OK);

    let deadline = Instant::now() + Duration::from_secs(3);
    let mut started: Option<TraceEvent> = None;
    let mut completed: Option<TraceEvent> = None;
    while started.is_none() || completed.is_none() {
        let remaining = deadline.saturating_duration_since(Instant::now());
        let event = tokio::time::timeout(remaining, events.recv())
            .await
            .expect("event timeout")
            .expect("event bus open");
        match event.kind {
            TraceEventKind::Started => started = Some(event),
            TraceEventKind::Completed => completed = Some(event),
        }
    }

    let started = started.unwrap();
    let completed = completed.unwrap();
    assert_eq!(started.trace.id, completed.trace.id);
    assert_eq!(started.trace.route_name, "local");
    assert_eq!(started.trace.model, "qwen3-32b");
    assert_eq!(started.trace.path, "/v1/chat/completions");
    assert_eq!(started.trace.api_type, "chat_completions");
    assert_eq!(started.trace.status_code, None);
    assert!(!started.trace.is_stream);

    assert_eq!(completed.trace.status_code, Some(200));
    assert_eq!(completed.trace.outcome, Outcome::Ok);
    assert_eq!(completed.trace.prompt_tokens, 1);
    assert_eq!(completed.trace.completion_tokens, 2);
    assert_eq!(completed.trace.total_tokens, 3);
}

#[tokio::test]
async fn catch_all_v1_path_preserves_method_path_and_query() {
    let dir = tempfile::tempdir().unwrap();
    let (mock_addr, captured) = start_mock(MockBehavior::Json {
        status: 200,
        headers: vec![("content-type".to_string(), "application/json".to_string())],
        body: br#"{"ok":true}"#.to_vec(),
    })
    .await;
    let base = format!("http://{mock_addr}/v1");
    let cfg = config(
        "local",
        30,
        vec![(
            "local",
            route(&base, Some("sk-local"), &[("qwen3", "qwen3-32b")]),
        )],
    );
    let env = ProxyEnv::start(cfg, &dir).await;
    let store = env.reader().await;

    let response = client()
        .put(env.url("/v1/whatever/sub?alpha=1&beta=two"))
        .json(&serde_json::json!({"model": "qwen3", "payload": 1}))
        .send()
        .await
        .expect("catch-all request");
    assert_eq!(response.status(), reqwest::StatusCode::OK);

    let request = captured.lock().unwrap()[0].clone();
    assert_eq!(request.method, "PUT");
    assert_eq!(request.path, "/v1/whatever/sub");
    assert_eq!(request.query.as_deref(), Some("alpha=1&beta=two"));

    let traces = wait_for_traces(&store, 1).await;
    let trace = &traces[0];
    assert_eq!(trace.path, "/v1/whatever/sub");
    assert_eq!(trace.api_type, "other");
    assert_eq!(trace.outcome, Outcome::Ok);
}

#[tokio::test]
async fn non_streaming_ttfb_is_measured_at_first_body_chunk() {
    let dir = tempfile::tempdir().unwrap();
    let chunks: Vec<Vec<u8>> = vec![
        br#"{"usage":{"prompt_tokens":2,"#.to_vec(),
        br#""completion_tokens":3,"total_tokens":5}}"#.to_vec(),
    ];
    let expected: Vec<u8> = chunks.concat();
    let (mock_addr, _captured) = start_mock(MockBehavior::ChunkedJson {
        chunks,
        delays: vec![Duration::ZERO, Duration::from_millis(300)],
    })
    .await;
    let base = format!("http://{mock_addr}/v1");
    let cfg = config(
        "local",
        30,
        vec![(
            "local",
            route(&base, Some("sk-local"), &[("qwen3", "qwen3-32b")]),
        )],
    );
    let env = ProxyEnv::start(cfg, &dir).await;
    let store = env.reader().await;

    let response = client()
        .post(env.url("/v1/chat/completions"))
        .json(&serde_json::json!({"model": "qwen3", "messages": []}))
        .send()
        .await
        .expect("proxy request");
    assert_eq!(response.status(), reqwest::StatusCode::OK);
    let body = response.bytes().await.unwrap();
    assert_eq!(body.as_ref(), expected.as_slice());

    let traces = wait_for_traces(&store, 1).await;
    let trace = &traces[0];
    assert_eq!(trace.outcome, Outcome::Ok);
    assert!(!trace.is_stream);
    assert_eq!(trace.prompt_tokens, 2);
    assert_eq!(trace.completion_tokens, 3);
    assert_eq!(trace.total_tokens, 5);
    let ttfb = trace.ttfb_ms.expect("ttfb recorded");
    assert!(
        trace.duration_ms > 250.0,
        "duration should include the delayed chunk: {}",
        trace.duration_ms
    );
    assert!(
        ttfb < trace.duration_ms / 2.0,
        "ttfb {ttfb} must be measured at the first chunk, duration {}",
        trace.duration_ms
    );
}

#[tokio::test]
async fn non_streaming_body_phase_timeout_returns_504() {
    let dir = tempfile::tempdir().unwrap();
    let (mock_addr, _captured) = start_mock(MockBehavior::ChunkedJson {
        chunks: vec![b"{\"a\":1}".to_vec(), b"{\"b\":2}".to_vec()],
        delays: vec![Duration::ZERO, Duration::from_millis(1500)],
    })
    .await;
    let base = format!("http://{mock_addr}/v1");
    let cfg = config(
        "local",
        1,
        vec![(
            "local",
            route(&base, Some("sk-local"), &[("qwen3", "qwen3-32b")]),
        )],
    );
    let env = ProxyEnv::start(cfg, &dir).await;
    let store = env.reader().await;

    let started = Instant::now();
    let response = client()
        .post(env.url("/v1/chat/completions"))
        .json(&serde_json::json!({"model": "qwen3", "messages": []}))
        .send()
        .await
        .expect("proxy request");
    let elapsed = started.elapsed();
    assert_eq!(response.status(), reqwest::StatusCode::GATEWAY_TIMEOUT);
    assert!(
        elapsed < Duration::from_millis(1400),
        "body-phase timeout should fire around 1s, took {elapsed:?}"
    );
    let body: serde_json::Value = response.json().await.expect("error JSON");
    assert_eq!(body["error"]["type"], serde_json::json!("timeout"));

    let traces = wait_for_traces(&store, 1).await;
    let trace = &traces[0];
    assert_eq!(trace.outcome, Outcome::Timeout);
    assert_eq!(trace.status_code, Some(504));
}

#[tokio::test]
async fn long_sse_stream_is_not_truncated_by_request_timeout() {
    let dir = tempfile::tempdir().unwrap();
    let chunks: Vec<Vec<u8>> = (0..8)
        .map(|i| format!("data: {{\"i\":{i}}}\n\n").into_bytes())
        .collect();
    let expected: Vec<u8> = chunks.concat();
    // 8 * 200ms = 1.6s total: longer than the timeout, gaps shorter.
    let (mock_addr, _captured) = start_mock(MockBehavior::Sse {
        chunks,
        delay: Duration::from_millis(200),
    })
    .await;
    let base = format!("http://{mock_addr}/v1");
    let cfg = config(
        "local",
        1,
        vec![(
            "local",
            route(&base, Some("sk-local"), &[("qwen3", "qwen3-32b")]),
        )],
    );
    let env = ProxyEnv::start(cfg, &dir).await;
    let store = env.reader().await;

    let response = client()
        .post(env.url("/v1/chat/completions"))
        .json(&serde_json::json!({"model": "qwen3", "stream": true, "messages": []}))
        .send()
        .await
        .expect("streaming request");
    assert_eq!(response.status(), reqwest::StatusCode::OK);
    let body = response.bytes().await.expect("full stream body");
    assert_eq!(body.as_ref(), expected.as_slice());

    let traces = wait_for_traces(&store, 1).await;
    let trace = &traces[0];
    assert_eq!(trace.outcome, Outcome::Ok);
    assert_eq!(trace.status_code, Some(200));
    assert!(trace.is_stream);
    assert!(
        trace.duration_ms > 1500.0,
        "stream should run past the 1s request timeout: {}",
        trace.duration_ms
    );
}

#[tokio::test]
async fn sse_mid_stream_idle_timeout_ends_stream_and_traces_timeout() {
    let dir = tempfile::tempdir().unwrap();
    let chunks: Vec<Vec<u8>> = (0..3)
        .map(|i| format!("data: {{\"i\":{i}}}\n\n").into_bytes())
        .collect();
    let full_stream: Vec<u8> = chunks.concat();
    let partial: Vec<u8> = chunks[0..2].concat();
    let (mock_addr, _captured) = start_mock(MockBehavior::SseDelays {
        chunks,
        delays: vec![
            Duration::ZERO,
            Duration::from_millis(50),
            Duration::from_millis(1500),
        ],
    })
    .await;
    let base = format!("http://{mock_addr}/v1");
    let cfg = config(
        "local",
        1,
        vec![(
            "local",
            route(&base, Some("sk-local"), &[("qwen3", "qwen3-32b")]),
        )],
    );
    let env = ProxyEnv::start(cfg, &dir).await;
    let store = env.reader().await;

    let response = client()
        .post(env.url("/v1/chat/completions"))
        .json(&serde_json::json!({"model": "qwen3", "stream": true, "messages": []}))
        .send()
        .await
        .expect("streaming request");
    assert_eq!(response.status(), reqwest::StatusCode::OK);
    // Idle timeout ends the stream cleanly with the partial body.
    let body = response.bytes().await.expect("partial stream body");
    assert_eq!(body.as_ref(), partial.as_slice());
    assert!(partial.len() < full_stream.len());

    let traces = wait_for_traces(&store, 1).await;
    let trace = &traces[0];
    assert_eq!(trace.outcome, Outcome::Timeout);
    assert_eq!(trace.status_code, Some(200));
    assert!(trace.is_stream);
    assert!(trace.error.as_deref().unwrap().contains("idle"));

    let detail = trace_detail(&store, &trace.id).await;
    assert_eq!(detail.response_body.as_deref(), Some(partial.as_slice()));

    // The idle-timeout path must not also enqueue a cancelled trace.
    sleep(Duration::from_millis(500)).await;
    assert_eq!(store.list_traces(100).await.unwrap().len(), 1);
}

#[tokio::test]
async fn stored_request_headers_redact_credentials_while_forwarding_is_unchanged() {
    let dir = tempfile::tempdir().unwrap();
    let (mock_addr, captured) = start_mock(MockBehavior::Json {
        status: 200,
        headers: vec![("content-type".to_string(), "application/json".to_string())],
        body: br#"{"usage":{"prompt_tokens":1,"completion_tokens":2,"total_tokens":3}}"#.to_vec(),
    })
    .await;
    let base = format!("http://{mock_addr}/v1");
    let cfg = config(
        "secure",
        30,
        vec![
            (
                "secure",
                route(&base, Some("sk-route-secret"), &[("qwen3", "qwen3-32b")]),
            ),
            ("open", route(&base, None, &[("qwen3", "qwen3-32b")])),
        ],
    );
    let env = ProxyEnv::start(cfg, &dir).await;
    let store = env.reader().await;
    let http = client();

    let response = http
        .post(env.url("/v1/chat/completions"))
        .header(AUTHORIZATION, "Bearer client-secret")
        .header("x-api-key", "client-x-key")
        .header("api-key", "client-api-key")
        .json(&serde_json::json!({"model": "qwen3", "messages": []}))
        .send()
        .await
        .expect("secure chat request");
    assert_eq!(response.status(), reqwest::StatusCode::OK);

    let response = http
        .post(env.url("/v1/messages"))
        .header(AUTHORIZATION, "Bearer messages-secret")
        .header("x-api-key", "messages-x-key")
        .json(&serde_json::json!({"model": "qwen3", "messages": []}))
        .send()
        .await
        .expect("secure messages request");
    assert_eq!(response.status(), reqwest::StatusCode::OK);

    let response = http
        .post(env.url("/v1/chat/completions"))
        .header(AUTHORIZATION, "Bearer open-secret")
        .header("x-api-key", "open-x-key")
        .header("api-key", "open-api-key")
        .json(&serde_json::json!({"model": "open/qwen3", "messages": []}))
        .send()
        .await
        .expect("passthrough chat request");
    assert_eq!(response.status(), reqwest::StatusCode::OK);

    let caps = captured.lock().unwrap().clone();
    assert_eq!(caps.len(), 3);
    assert_eq!(
        captured_header(&caps[0], "authorization"),
        Some("Bearer sk-route-secret")
    );
    assert_eq!(captured_header(&caps[0], "x-api-key"), None);
    assert_eq!(captured_header(&caps[0], "api-key"), Some("client-api-key"));
    assert_eq!(
        captured_header(&caps[1], "x-api-key"),
        Some("sk-route-secret")
    );
    assert_eq!(captured_header(&caps[1], "authorization"), None);
    assert_eq!(
        captured_header(&caps[2], "authorization"),
        Some("Bearer open-secret")
    );
    assert_eq!(captured_header(&caps[2], "x-api-key"), Some("open-x-key"));
    assert_eq!(captured_header(&caps[2], "api-key"), Some("open-api-key"));

    let traces = wait_for_traces(&store, 3).await;
    let secure_chat = traces
        .iter()
        .find(|trace| trace.route_name == "secure" && trace.api_type == "chat_completions")
        .expect("secure chat trace");
    let secure_messages = traces
        .iter()
        .find(|trace| trace.route_name == "secure" && trace.api_type == "messages")
        .expect("secure messages trace");
    let open_chat = traces
        .iter()
        .find(|trace| trace.route_name == "open")
        .expect("passthrough trace");

    let stored = |detail: TraceDetail| {
        String::from_utf8(detail.request_headers.expect("stored headers")).unwrap()
    };

    let text = stored(trace_detail(&store, &secure_chat.id).await);
    for redacted in [
        "authorization: [REDACTED]\r\n",
        "x-api-key: [REDACTED]\r\n",
        "api-key: [REDACTED]\r\n",
    ] {
        assert!(text.contains(redacted), "missing {redacted}: {text}");
    }
    for secret in [
        "sk-route-secret",
        "client-secret",
        "client-x-key",
        "client-api-key",
    ] {
        assert!(!text.contains(secret), "stored headers leaked {secret}");
    }

    let text = stored(trace_detail(&store, &secure_messages.id).await);
    assert!(text.contains("x-api-key: [REDACTED]\r\n"));
    for secret in ["sk-route-secret", "messages-secret", "messages-x-key"] {
        assert!(!text.contains(secret), "stored headers leaked {secret}");
    }

    let text = stored(trace_detail(&store, &open_chat.id).await);
    for redacted in [
        "authorization: [REDACTED]\r\n",
        "x-api-key: [REDACTED]\r\n",
        "api-key: [REDACTED]\r\n",
    ] {
        assert!(text.contains(redacted), "missing {redacted}: {text}");
    }
    for secret in ["open-secret", "open-x-key", "open-api-key"] {
        assert!(!text.contains(secret), "stored headers leaked {secret}");
    }
}
