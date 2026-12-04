//! Protocol usage/token/cost extraction.
//!
//! Sparrow forwards upstream response bodies verbatim, so token accounting has
//! to be recovered from whatever the upstream protocol emits:
//!
//! * `chat_completions` — OpenAI-compatible JSON / `data:` SSE.
//! * `responses` — OpenAI Responses API, usage nested under `response.usage`.
//! * `messages` — Anthropic Messages API, usage split across
//!   `message_start` / `message_delta` events.
//! * `systemone` — chat-completions-like shape (both naming conventions).
//! * `other` — best-effort generic scan for any `usage` object.
//!
//! [`UsageParser`] is incremental: raw bytes can be fed in arbitrary chunks
//! (SSE lines, CRLF sequences and JSON objects may be split across chunks) and
//! the accumulated value is returned by [`UsageParser::finish`].
//!
//! Extraction is deliberately forgiving: malformed stream lines are ignored
//! (logged at trace level) and a response without usage yields all zeros.

use std::fmt;

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Upstream response protocol inferred from the request path.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ApiType {
    #[serde(rename = "chat_completions")]
    ChatCompletions,
    #[serde(rename = "responses")]
    Responses,
    #[serde(rename = "messages")]
    Messages,
    #[serde(rename = "systemone")]
    SystemOne,
    #[serde(rename = "other")]
    Other,
}

impl ApiType {
    /// Stable snake-case identifier used in storage and the debug UI.
    pub fn as_str(&self) -> &'static str {
        match self {
            ApiType::ChatCompletions => "chat_completions",
            ApiType::Responses => "responses",
            ApiType::Messages => "messages",
            ApiType::SystemOne => "systemone",
            ApiType::Other => "other",
        }
    }
}

impl fmt::Display for ApiType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Map a request path to its protocol.
///
/// The query string and any trailing slashes are ignored; only exact matches of
/// the four known prefixes produce a non-`Other` result.
pub fn api_type_for_path(path: &str) -> ApiType {
    let path = path
        .split(['?', '#'])
        .next()
        .unwrap_or(path)
        .trim_end_matches('/');

    match path {
        "/v1/chat/completions" => ApiType::ChatCompletions,
        "/v1/responses" => ApiType::Responses,
        "/v1/messages" => ApiType::Messages,
        "/v1/systemone" => ApiType::SystemOne,
        _ => ApiType::Other,
    }
}

/// Token/cost accounting for one upstream exchange.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct Usage {
    pub prompt_tokens: i64,
    pub completion_tokens: i64,
    pub total_tokens: i64,
    pub cost: f64,
}

impl Usage {
    /// Clamp negative counters and derive `total_tokens` when upstream omitted
    /// it. Costs are left untouched (upstreams may legitimately omit them).
    pub fn normalize(&mut self) {
        self.prompt_tokens = self.prompt_tokens.max(0);
        self.completion_tokens = self.completion_tokens.max(0);
        self.total_tokens = self.total_tokens.max(0);
        if self.total_tokens == 0 {
            let sum = self.prompt_tokens.saturating_add(self.completion_tokens);
            if sum > 0 {
                self.total_tokens = sum;
            }
        }
    }

    /// Output tokens per second, including time-to-first-token.
    pub fn throughput_tps(&self, duration_ms: f64) -> f64 {
        if !duration_ms.is_finite() || duration_ms <= 0.0 || self.completion_tokens <= 0 {
            return 0.0;
        }
        self.completion_tokens as f64 / (duration_ms / 1000.0)
    }
}

/// Errors from strict (non-streaming) body parsing.
#[derive(Debug, thiserror::Error)]
pub enum ParseError {
    #[error("invalid JSON response body: {0}")]
    InvalidJson(#[from] serde_json::Error),
}

const PROMPT_KEYS: &[&str] = &[
    "prompt_tokens",
    "input_tokens",
    "promptTokens",
    "inputTokens",
];
const COMPLETION_KEYS: &[&str] = &[
    "completion_tokens",
    "output_tokens",
    "completionTokens",
    "outputTokens",
];
const TOTAL_KEYS: &[&str] = &["total_tokens", "totalTokens"];
const COST_KEYS: &[&str] = &["cost", "total_cost", "totalCost"];

/// Fields recovered from a single `usage` object.
#[derive(Debug, Clone, Copy, Default)]
struct UsageParts {
    prompt: Option<i64>,
    completion: Option<i64>,
    total: Option<i64>,
    cost: Option<f64>,
}

impl UsageParts {
    fn from_obj(obj: &Value) -> Self {
        Self {
            prompt: first_i64(obj, PROMPT_KEYS),
            completion: first_i64(obj, COMPLETION_KEYS),
            total: first_i64(obj, TOTAL_KEYS),
            cost: first_f64(obj, COST_KEYS),
        }
    }
}

fn first_i64(obj: &Value, keys: &[&str]) -> Option<i64> {
    keys.iter()
        .find_map(|key| obj.get(*key).and_then(as_i64_value))
}

fn first_f64(obj: &Value, keys: &[&str]) -> Option<f64> {
    keys.iter()
        .find_map(|key| obj.get(*key).and_then(as_f64_value))
}

fn as_i64_value(value: &Value) -> Option<i64> {
    match value {
        Value::Number(number) => number
            .as_i64()
            .or_else(|| number.as_u64().and_then(|n| i64::try_from(n).ok()))
            .or_else(|| number.as_f64().map(|n| n.round() as i64)),
        Value::String(text) => text
            .trim()
            .parse::<i64>()
            .ok()
            .or_else(|| text.trim().parse::<f64>().ok().map(|n| n.round() as i64)),
        _ => None,
    }
}

fn as_f64_value(value: &Value) -> Option<f64> {
    let number = match value {
        Value::Number(number) => number.as_f64(),
        Value::String(text) => text.trim().parse::<f64>().ok(),
        _ => None,
    };
    number.filter(|n| n.is_finite())
}

/// Assign every field that upstream actually provided.
fn apply_direct(usage: &mut Usage, parts: &UsageParts, derive_total: bool) {
    if let Some(value) = parts.prompt {
        usage.prompt_tokens = value.max(0);
    }
    if let Some(value) = parts.completion {
        usage.completion_tokens = value.max(0);
    }
    if let Some(value) = parts.total {
        usage.total_tokens = value.max(0);
    } else if derive_total {
        usage.total_tokens = usage.prompt_tokens.saturating_add(usage.completion_tokens);
    }
    if let Some(value) = parts.cost {
        usage.cost = value;
    }
}

/// Streaming variant of [`apply_direct`]: only non-zero values replace the
/// accumulator so a chunk that only carries `completion_tokens` does not wipe
/// a previously seen prompt count ("last non-zero usage wins").
fn merge_positive(usage: &mut Usage, parts: &UsageParts) {
    if let Some(value) = parts.prompt {
        if value != 0 {
            usage.prompt_tokens = value.max(0);
        }
    }
    if let Some(value) = parts.completion {
        if value != 0 {
            usage.completion_tokens = value.max(0);
        }
    }
    if let Some(value) = parts.total {
        if value != 0 {
            usage.total_tokens = value.max(0);
        }
    }
    if let Some(value) = parts.cost {
        if value != 0.0 {
            usage.cost = value;
        }
    }
}

fn looks_like_usage(object: &serde_json::Map<String, Value>) -> bool {
    PROMPT_KEYS
        .iter()
        .chain(COMPLETION_KEYS)
        .chain(TOTAL_KEYS)
        .chain(COST_KEYS)
        .any(|key| object.contains_key(*key))
}

/// Collect every `usage` object in a JSON tree (best effort, bounded depth).
fn collect_usage_objects<'a>(value: &'a Value, out: &mut Vec<&'a Value>, depth: usize) {
    if depth > 16 {
        return;
    }
    match value {
        Value::Object(object) => {
            if let Some(usage) = object.get("usage").filter(|usage| usage.is_object()) {
                out.push(usage);
            }
            if looks_like_usage(object) {
                out.push(value);
            }
            for (key, child) in object {
                if key == "usage" {
                    continue;
                }
                collect_usage_objects(child, out, depth + 1);
            }
        }
        Value::Array(items) => {
            for item in items {
                collect_usage_objects(item, out, depth + 1);
            }
        }
        _ => {}
    }
}

/// Incremental usage parser for a single upstream response.
#[derive(Debug)]
pub struct UsageParser {
    api_type: ApiType,
    is_stream: bool,
    buffer: Vec<u8>,
    usage: Usage,
    finished: bool,
}

impl UsageParser {
    pub fn new(api_type: ApiType, is_stream: bool) -> Self {
        Self {
            api_type,
            is_stream,
            buffer: Vec::new(),
            usage: Usage::default(),
            finished: false,
        }
    }

    /// Feed raw response bytes in arrival order.
    ///
    /// Streaming parsers consume complete lines as they appear and buffer any
    /// partial trailing line for the next chunk. Non-streaming parsers simply
    /// buffer everything until [`UsageParser::finish`].
    pub fn push(&mut self, chunk: &[u8]) {
        if self.finished {
            return;
        }
        self.buffer.extend_from_slice(chunk);
        if !self.is_stream {
            return;
        }
        while let Some(position) = self.buffer.iter().position(|&byte| byte == b'\n') {
            let line: Vec<u8> = self.buffer.drain(..=position).collect();
            let line = strip_line_ending(&line);
            self.process_sse_line(line);
        }
    }

    /// Current accumulated value (not yet normalized).
    pub fn usage(&self) -> Usage {
        self.usage
    }

    /// Flush buffered bytes, normalize, and return the final value.
    ///
    /// Idempotent; subsequent calls return the same value.
    pub fn finish(&mut self) -> Usage {
        if self.finished {
            return self.usage;
        }
        self.finished = true;

        if self.is_stream {
            if !self.buffer.is_empty() {
                let line = std::mem::take(&mut self.buffer);
                let line = strip_line_ending(&line);
                self.process_sse_line(line);
            }
        } else if !self.buffer.is_empty() {
            let body = std::mem::take(&mut self.buffer);
            if !body.iter().all(|byte| byte.is_ascii_whitespace()) {
                match serde_json::from_slice::<Value>(&body) {
                    Ok(value) => self.apply_body_value(&value),
                    Err(error) => {
                        tracing::debug!(
                            target: "sparrow::parsers",
                            %error,
                            "failed to parse non-streaming response body"
                        );
                    }
                }
            }
        }

        self.usage.normalize();
        self.usage
    }

    pub fn api_type(&self) -> ApiType {
        self.api_type
    }

    pub fn is_stream(&self) -> bool {
        self.is_stream
    }

    fn process_sse_line(&mut self, line: &[u8]) {
        let text = String::from_utf8_lossy(line);
        let text = text.trim();
        if text.is_empty() {
            return;
        }

        let payload = if let Some(rest) = text.strip_prefix("data:") {
            rest.trim()
        } else if text.starts_with("event:")
            || text.starts_with("id:")
            || text.starts_with("retry:")
            || text.starts_with(':')
        {
            return;
        } else if text.starts_with('{') || text.starts_with('[') {
            // Some upstreams emit bare JSON lines instead of `data:` frames.
            text
        } else {
            tracing::trace!(
                target: "sparrow::parsers",
                "ignoring unrecognized SSE line"
            );
            return;
        };

        if payload.is_empty() || payload == "[DONE]" {
            return;
        }

        match serde_json::from_str::<Value>(payload) {
            Ok(value) => {
                if self.is_stream {
                    self.apply_stream_value(&value);
                } else {
                    self.apply_body_value(&value);
                }
            }
            Err(error) => {
                tracing::trace!(
                    target: "sparrow::parsers",
                    %error,
                    "ignoring malformed SSE payload"
                );
            }
        }
    }

    fn apply_body_value(&mut self, value: &Value) {
        match self.api_type {
            ApiType::ChatCompletions | ApiType::SystemOne => {
                if let Some(usage) = value.get("usage").filter(|usage| usage.is_object()) {
                    apply_direct(&mut self.usage, &UsageParts::from_obj(usage), false);
                }
            }
            ApiType::Responses => {
                if let Some(usage) = value
                    .get("response")
                    .and_then(|response| response.get("usage"))
                    .filter(|usage| usage.is_object())
                {
                    apply_direct(&mut self.usage, &UsageParts::from_obj(usage), false);
                }
                if let Some(usage) = value.get("usage").filter(|usage| usage.is_object()) {
                    apply_direct(&mut self.usage, &UsageParts::from_obj(usage), false);
                }
            }
            ApiType::Messages => {
                if let Some(usage) = value.get("usage").filter(|usage| usage.is_object()) {
                    apply_direct(&mut self.usage, &UsageParts::from_obj(usage), true);
                }
            }
            ApiType::Other => {
                let mut objects = Vec::new();
                collect_usage_objects(value, &mut objects, 0);
                for usage in objects {
                    merge_positive(&mut self.usage, &UsageParts::from_obj(usage));
                }
            }
        }
    }

    fn apply_stream_value(&mut self, value: &Value) {
        match self.api_type {
            ApiType::ChatCompletions | ApiType::SystemOne => {
                if let Some(usage) = value.get("usage").filter(|usage| usage.is_object()) {
                    merge_positive(&mut self.usage, &UsageParts::from_obj(usage));
                }
            }
            ApiType::Responses => {
                if let Some(usage) = value
                    .get("response")
                    .and_then(|response| response.get("usage"))
                    .filter(|usage| usage.is_object())
                {
                    merge_positive(&mut self.usage, &UsageParts::from_obj(usage));
                }
                if let Some(usage) = value.get("usage").filter(|usage| usage.is_object()) {
                    merge_positive(&mut self.usage, &UsageParts::from_obj(usage));
                }
            }
            ApiType::Messages => self.apply_messages_stream(value),
            ApiType::Other => {
                let mut objects = Vec::new();
                collect_usage_objects(value, &mut objects, 0);
                for usage in objects {
                    merge_positive(&mut self.usage, &UsageParts::from_obj(usage));
                }
            }
        }
    }

    fn apply_messages_stream(&mut self, value: &Value) {
        if value.get("type").and_then(Value::as_str) == Some("message_start") {
            if let Some(usage) = value
                .get("message")
                .and_then(|message| message.get("usage"))
                .filter(|usage| usage.is_object())
            {
                self.apply_messages_parts(&UsageParts::from_obj(usage));
            }
        }
        if let Some(usage) = value.get("usage").filter(|usage| usage.is_object()) {
            self.apply_messages_parts(&UsageParts::from_obj(usage));
        }
    }

    fn apply_messages_parts(&mut self, parts: &UsageParts) {
        if let Some(prompt) = parts.prompt {
            // Keep the `message_start` prompt count unless a later event
            // explicitly reports a positive replacement.
            if prompt > 0 || self.usage.prompt_tokens == 0 {
                self.usage.prompt_tokens = prompt.max(0);
            }
        }
        if let Some(completion) = parts.completion {
            // Anthropic's `message_delta` usage is cumulative final output;
            // assign (do not add) so repeated deltas cannot double count.
            self.usage.completion_tokens = completion.max(0);
        }
        self.usage.total_tokens = match parts.total {
            Some(total) => total.max(0),
            None => self
                .usage
                .prompt_tokens
                .saturating_add(self.usage.completion_tokens),
        };
        if let Some(cost) = parts.cost {
            if cost != 0.0 {
                self.usage.cost = cost;
            }
        }
    }
}

fn strip_line_ending(line: &[u8]) -> &[u8] {
    let line = line.strip_suffix(b"\n").unwrap_or(line);
    line.strip_suffix(b"\r").unwrap_or(line)
}

/// Parse a complete non-streaming JSON response body.
///
/// Empty (or whitespace-only) bodies yield [`Usage::default`]; only invalid
/// JSON is an error.
pub fn parse_non_streaming(api_type: ApiType, body: &[u8]) -> Result<Usage, ParseError> {
    if body.iter().all(|byte| byte.is_ascii_whitespace()) {
        return Ok(Usage::default());
    }
    let value: Value = serde_json::from_slice(body)?;
    let mut parser = UsageParser::new(api_type, false);
    parser.apply_body_value(&value);
    Ok(parser.finish())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_usage(got: Usage, prompt: i64, completion: i64, total: i64, cost: f64) {
        assert_eq!(got.prompt_tokens, prompt, "prompt_tokens");
        assert_eq!(got.completion_tokens, completion, "completion_tokens");
        assert_eq!(got.total_tokens, total, "total_tokens");
        assert!(
            (got.cost - cost).abs() < 1e-12,
            "cost {} != {cost}",
            got.cost
        );
    }

    fn feed_in_chunks(parser: &mut UsageParser, data: &str, chunk_size: usize) {
        for chunk in data.as_bytes().chunks(chunk_size.max(1)) {
            parser.push(chunk);
        }
    }

    #[test]
    fn api_type_from_path() {
        assert_eq!(
            api_type_for_path("/v1/chat/completions"),
            ApiType::ChatCompletions
        );
        assert_eq!(api_type_for_path("/v1/responses"), ApiType::Responses);
        assert_eq!(api_type_for_path("/v1/messages"), ApiType::Messages);
        assert_eq!(api_type_for_path("/v1/systemone"), ApiType::SystemOne);

        assert_eq!(
            api_type_for_path("/v1/chat/completions?stream=true"),
            ApiType::ChatCompletions
        );
        assert_eq!(
            api_type_for_path("/v1/chat/completions/"),
            ApiType::ChatCompletions
        );
        assert_eq!(api_type_for_path("/v1/messages/?beta=1"), ApiType::Messages);
        assert_eq!(api_type_for_path("/v1/responses/"), ApiType::Responses);

        assert_eq!(
            api_type_for_path("/v1/chat/completions/extra"),
            ApiType::Other
        );
        assert_eq!(api_type_for_path("/v2/chat/completions"), ApiType::Other);
        assert_eq!(api_type_for_path("/v1/models"), ApiType::Other);
        assert_eq!(api_type_for_path("/"), ApiType::Other);
        assert_eq!(api_type_for_path(""), ApiType::Other);

        assert_eq!(ApiType::ChatCompletions.as_str(), "chat_completions");
        assert_eq!(ApiType::Responses.as_str(), "responses");
        assert_eq!(ApiType::Messages.as_str(), "messages");
        assert_eq!(ApiType::SystemOne.as_str(), "systemone");
        assert_eq!(ApiType::Other.as_str(), "other");
        assert_eq!(ApiType::Messages.to_string(), "messages");
    }

    #[test]
    fn chat_completions_non_streaming() {
        let body = br#"{"id":"chatcmpl-1","choices":[],"usage":{"prompt_tokens":12,"completion_tokens":34,"total_tokens":46,"cost":0.00042}}"#;
        let usage = parse_non_streaming(ApiType::ChatCompletions, body).unwrap();
        assert_usage(usage, 12, 34, 46, 0.00042);

        let fallback = br#"{"id":"chatcmpl-2","usage":{"prompt_tokens":1,"completion_tokens":2,"total_tokens":3,"total_cost":0.5}}"#;
        let usage = parse_non_streaming(ApiType::ChatCompletions, fallback).unwrap();
        assert_usage(usage, 1, 2, 3, 0.5);
    }

    #[test]
    fn responses_non_streaming() {
        let nested = br#"{"id":"resp_1","object":"response","response":{"id":"resp_1","usage":{"input_tokens":10,"output_tokens":20,"total_tokens":30,"cost":0.001}}}"#;
        let usage = parse_non_streaming(ApiType::Responses, nested).unwrap();
        assert_usage(usage, 10, 20, 30, 0.001);

        let top_level =
            br#"{"id":"resp_2","usage":{"input_tokens":4,"output_tokens":6,"total_tokens":10}}"#;
        let usage = parse_non_streaming(ApiType::Responses, top_level).unwrap();
        assert_usage(usage, 4, 6, 10, 0.0);
    }

    #[test]
    fn messages_non_streaming_total_is_sum() {
        let body = br#"{"id":"msg_1","type":"message","role":"assistant","content":[],"usage":{"input_tokens":15,"output_tokens":7}}"#;
        let usage = parse_non_streaming(ApiType::Messages, body).unwrap();
        assert_usage(usage, 15, 7, 22, 0.0);

        let with_total =
            br#"{"id":"msg_2","usage":{"input_tokens":5,"output_tokens":6,"total_tokens":99}}"#;
        let usage = parse_non_streaming(ApiType::Messages, with_total).unwrap();
        assert_usage(usage, 5, 6, 99, 0.0);
    }

    #[test]
    fn systemone_non_streaming() {
        let body = br#"{"id":"sys_1","usage":{"prompt_tokens":8,"completion_tokens":9,"total_tokens":17,"cost":0.004}}"#;
        let usage = parse_non_streaming(ApiType::SystemOne, body).unwrap();
        assert_usage(usage, 8, 9, 17, 0.004);

        let alternate = br#"{"id":"sys_2","usage":{"input_tokens":5,"output_tokens":6}}"#;
        let usage = parse_non_streaming(ApiType::SystemOne, alternate).unwrap();
        assert_usage(usage, 5, 6, 11, 0.0);
    }

    #[test]
    fn chat_completions_sse_split_chunks_crlf() {
        let sse = concat!(
            ": keep-alive\r\n",
            "\r\n",
            "event: message\r\n",
            "data: {\"id\":\"chatcmpl-1\",\"choices\":[{\"delta\":{\"content\":\"Hel\"}}]}\r\n",
            "\r\n",
            "data: {\"id\":\"chatcmpl-1\",\"choices\":[],\"usage\":{\"prompt_tokens\":11,\"completion_tokens\":22,\"total_tokens\":33,\"cost\":0.002}}\r\n",
            "\r\n",
            "data: {\"id\":\"chatcmpl-1\",\"choices\":[],\"usage\":{\"prompt_tokens\":11,\"completion_tokens\":22,\"total_tokens\":33,\"cost\":0.002}}\r\n",
            "\r\n",
            "data: [DONE]\r\n",
            "\r\n",
        );

        let mut parser = UsageParser::new(ApiType::ChatCompletions, true);
        // 3-byte chunks guarantee splits inside `data:`, JSON keys and CRLF.
        feed_in_chunks(&mut parser, sse, 3);
        assert_usage(parser.finish(), 11, 22, 33, 0.002);
    }

    #[test]
    fn responses_sse_completed_split_chunks() {
        let sse = concat!(
            "event: response.created\r\n",
            "data: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_1\"}}\r\n",
            "\r\n",
            "event: response.output_text.delta\r\n",
            "data: {\"type\":\"response.output_text.delta\",\"delta\":\"Hi\"}\r\n",
            "\r\n",
            "event: response.completed\r\n",
            "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_1\",\"usage\":{\"input_tokens\":9,\"output_tokens\":17,\"total_tokens\":26,\"cost\":0.003}}}\r\n",
            "\r\n",
        );

        let mut parser = UsageParser::new(ApiType::Responses, true);
        feed_in_chunks(&mut parser, sse, 4);
        assert_usage(parser.finish(), 9, 17, 26, 0.003);
    }

    #[test]
    fn messages_sse_accumulates_without_doubling() {
        let sse = concat!(
            "event: message_start\r\n",
            "data: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_1\",\"usage\":{\"input_tokens\":25,\"output_tokens\":1}}}\r\n",
            "\r\n",
            "event: content_block_delta\r\n",
            "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"Hi\"}}\r\n",
            "\r\n",
            "event: message_delta\r\n",
            "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":15}}\r\n",
            "\r\n",
            "event: message_stop\r\n",
            "data: {\"type\":\"message_stop\"}\r\n",
            "\r\n",
        );

        let mut parser = UsageParser::new(ApiType::Messages, true);
        feed_in_chunks(&mut parser, sse, 7);
        assert_usage(parser.finish(), 25, 15, 40, 0.0);

        // Byte-at-a-time: every SSE line and JSON payload is split.
        let mut split_parser = UsageParser::new(ApiType::Messages, true);
        feed_in_chunks(&mut split_parser, sse, 1);
        assert_usage(split_parser.finish(), 25, 15, 40, 0.0);
    }

    #[test]
    fn messages_sse_delta_may_replace_input_tokens() {
        let sse = concat!(
            "event: message_start\r\n",
            "data: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":25,\"output_tokens\":1}}}\r\n",
            "\r\n",
            "event: message_delta\r\n",
            "data: {\"type\":\"message_delta\",\"usage\":{\"input_tokens\":30,\"output_tokens\":15}}\r\n",
            "\r\n",
        );

        let mut parser = UsageParser::new(ApiType::Messages, true);
        feed_in_chunks(&mut parser, sse, 5);
        assert_usage(parser.finish(), 30, 15, 45, 0.0);
    }

    #[test]
    fn systemone_sse() {
        let sse = concat!(
            "data: {\"usage\":{\"prompt_tokens\":3,\"completion_tokens\":4,\"total_tokens\":7,\"cost\":0.01}}\r\n",
            "\r\n",
            "data: [DONE]\r\n",
            "\r\n",
        );

        let mut parser = UsageParser::new(ApiType::SystemOne, true);
        feed_in_chunks(&mut parser, sse, 5);
        assert_usage(parser.finish(), 3, 4, 7, 0.01);
    }

    #[test]
    fn missing_usage_and_malformed_input() {
        let body = br#"{"id":"x","choices":[]}"#;
        assert_eq!(
            parse_non_streaming(ApiType::ChatCompletions, body).unwrap(),
            Usage::default()
        );

        let mut parser = UsageParser::new(ApiType::ChatCompletions, true);
        feed_in_chunks(
            &mut parser,
            concat!(
                "data: not-json\r\n",
                "\r\n",
                ": comment\r\n",
                "garbage line\r\n",
                "data: {\"broken\":\r\n",
                "\r\n",
                "data: {\"error\":{\"message\":\"boom\"}}\r\n",
                "\r\n",
                "data: [DONE]\r\n",
                "\r\n",
            ),
            4,
        );
        assert_eq!(parser.finish(), Usage::default());

        // A malformed line must not stop later valid usage from being parsed.
        let mut parser = UsageParser::new(ApiType::ChatCompletions, true);
        parser.push(b"data: not-json\n");
        parser.push(b"garbage\n");
        parser.push(
            b"data: {\"usage\":{\"prompt_tokens\":2,\"completion_tokens\":3,\"total_tokens\":5}}\n",
        );
        parser.push(b"data: [DONE]\n");
        assert_usage(parser.finish(), 2, 3, 5, 0.0);

        assert_eq!(
            parse_non_streaming(ApiType::ChatCompletions, b"").unwrap(),
            Usage::default()
        );
        assert_eq!(
            parse_non_streaming(ApiType::ChatCompletions, b"  \n\t").unwrap(),
            Usage::default()
        );
        assert!(matches!(
            parse_non_streaming(ApiType::ChatCompletions, b"not json"),
            Err(ParseError::InvalidJson(_))
        ));
    }

    #[test]
    fn other_api_generic_usage_scan() {
        let body =
            br#"{"result":{"meta":{"usage":{"input_tokens":6,"output_tokens":7,"cost":0.02}}}}"#;
        let usage = parse_non_streaming(ApiType::Other, body).unwrap();
        assert_usage(usage, 6, 7, 13, 0.02);

        let root_usage = br#"{"prompt_tokens":1,"completion_tokens":2,"cost":0.1}"#;
        let usage = parse_non_streaming(ApiType::Other, root_usage).unwrap();
        assert_usage(usage, 1, 2, 3, 0.1);

        let mut parser = UsageParser::new(ApiType::Other, true);
        parser.push(b"data: {\"result\":{\"usage\":{\"input_tokens\":6,\"output_tokens\":9}}}\n");
        parser.push(b"data: [DONE]\n");
        assert_usage(parser.finish(), 6, 9, 15, 0.0);
    }

    #[test]
    fn throughput_tps() {
        let usage = Usage {
            completion_tokens: 50,
            ..Usage::default()
        };
        assert!((usage.throughput_tps(2000.0) - 25.0).abs() < 1e-12);
        assert_eq!(usage.throughput_tps(0.0), 0.0);
        assert_eq!(usage.throughput_tps(-10.0), 0.0);

        let no_completion = Usage {
            completion_tokens: 0,
            ..Usage::default()
        };
        assert_eq!(no_completion.throughput_tps(1000.0), 0.0);
    }

    #[test]
    fn normalize_derives_and_preserves_total() {
        let mut usage = Usage {
            prompt_tokens: 3,
            completion_tokens: 4,
            total_tokens: 0,
            cost: 0.5,
        };
        usage.normalize();
        assert_eq!(usage.prompt_tokens, 3);
        assert_eq!(usage.completion_tokens, 4);
        assert_eq!(usage.total_tokens, 7);
        assert_eq!(usage.cost, 0.5);

        let mut existing = Usage {
            prompt_tokens: 3,
            completion_tokens: 4,
            total_tokens: 10,
            cost: 0.0,
        };
        existing.normalize();
        assert_eq!(existing.total_tokens, 10);

        let mut negative = Usage {
            prompt_tokens: -1,
            completion_tokens: 5,
            total_tokens: -2,
            cost: -0.25,
        };
        negative.normalize();
        assert_eq!(negative.prompt_tokens, 0);
        assert_eq!(negative.completion_tokens, 5);
        assert_eq!(negative.total_tokens, 5);
        assert_eq!(negative.cost, -0.25);
    }

    #[test]
    fn finish_is_idempotent_and_push_after_finish_is_safe() {
        let mut parser = UsageParser::new(ApiType::ChatCompletions, true);
        parser.push(
            b"data: {\"usage\":{\"prompt_tokens\":1,\"completion_tokens\":2,\"total_tokens\":3}}\n",
        );
        let first = parser.finish();
        let second = parser.finish();
        assert_eq!(first, second);
        assert_usage(first, 1, 2, 3, 0.0);

        // Must not panic and must not mutate the finalized value.
        parser.push(b"data: {\"usage\":{\"prompt_tokens\":100,\"completion_tokens\":200}}\n");
        assert_eq!(parser.finish(), first);
        assert_eq!(parser.usage(), first);
    }

    #[test]
    fn usage_parser_buffers_non_stream_body_across_chunks() {
        let body = br#"{"usage":{"prompt_tokens":7,"completion_tokens":8,"total_tokens":15}}"#;
        let mut parser = UsageParser::new(ApiType::ChatCompletions, false);
        for chunk in body.chunks(5) {
            parser.push(chunk);
        }
        assert_eq!(parser.api_type(), ApiType::ChatCompletions);
        assert!(!parser.is_stream());
        assert_usage(parser.finish(), 7, 8, 15, 0.0);
    }
}
