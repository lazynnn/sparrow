//! Upstream HTTP client, request/response header filtering, model rewriting and
//! the `/v1/models` payload.
//!
//! Everything here is deliberately streaming-agnostic: the proxy forwards raw
//! bytes, so this module only decides *where* requests go, *which* headers are
//! legal to forward, and *what* the `"model"` field should look like.

use std::borrow::Cow;
use std::collections::HashSet;
use std::time::Duration;

use http::header::{HeaderValue, AUTHORIZATION, CONNECTION, CONTENT_LENGTH, HOST};
use http::HeaderMap;

use crate::config::{Config, RouteConfig};
use crate::parsers::ApiType;

/// Error type for upstream client construction and URL/body rewriting.
#[derive(Debug, thiserror::Error)]
pub enum UpstreamError {
    /// Building the HTTP client failed.
    #[error("failed to build upstream client: {0}")]
    Client(String),

    /// The TLS backend could not be initialised.
    #[error("TLS configuration error: {0}")]
    Tls(String),

    /// The configured proxy URL is not usable.
    #[error("invalid upstream proxy URL: {0}")]
    InvalidProxyUrl(String),

    /// A base URL or joined upstream URL was not parseable.
    #[error("invalid upstream URL: {0}")]
    InvalidUrl(String),

    /// Re-serialising the rewritten request body failed.
    #[error("failed to encode request body: {0}")]
    Json(#[from] serde_json::Error),
}

/// Installs the process-wide rustls crypto provider (`ring`) exactly once.
///
/// `reqwest` is built with `rustls-no-provider`, so it will panic when a client
/// is constructed unless a provider has been installed. `CryptoProvider::install_default`
/// is deprecated on newer rustls releases in favour of provider plumbing at the
/// TLS config level; installing it here is still the supported way to make
/// `reqwest`'s internally built configs work, hence the narrowly scoped
/// `#[allow(deprecated)]`.
pub fn install_crypto_provider() {
    #[allow(deprecated)]
    {
        // `Err` just means another provider (or this one) is already installed.
        let _ = rustls::crypto::ring::default_provider().install_default();
    }
}

/// Cached HTTP clients: one direct, one proxied.
///
/// The clients deliberately carry **no total request deadline**: `reqwest`'s
/// client-wide `.timeout(..)` would also cap response body / SSE stream reads,
/// truncating long-lived streams and turning body-phase stalls into generic
/// client errors. Phase-level deadlines (headers phase and per-chunk idle)
/// belong to the proxy, which can map them to `504`/`timeout`. Only connection
/// establishment is bounded here.
#[derive(Debug, Clone)]
pub struct UpstreamClient {
    direct: reqwest::Client,
    proxied: Option<reqwest::Client>,
    timeout: Duration,
    no_proxy: Vec<String>,
}

impl UpstreamClient {
    /// Builds the direct client and, when configured, the proxied client.
    pub fn build(config: &Config) -> Result<UpstreamClient, UpstreamError> {
        install_crypto_provider();

        let timeout = Duration::from_secs(config.request_timeout_secs.max(1));
        let direct = build_http_client(timeout, None)?;

        let proxy_url = config.upstream_proxy.url.trim();
        let proxied = if proxy_url.is_empty() {
            None
        } else {
            Some(build_http_client(timeout, Some(proxy_url))?)
        };

        Ok(UpstreamClient {
            direct,
            proxied,
            timeout,
            no_proxy: config.upstream_proxy.no_proxy.clone(),
        })
    }

    /// Configured upstream request timeout.
    ///
    /// This is the deadline budget the proxy applies at phase level (headers
    /// phase and per-chunk idle); it is not installed as a client-wide total
    /// timeout, so a healthy long stream is never cut off by it.
    pub fn timeout(&self) -> Duration {
        self.timeout
    }

    /// Selects the proxied client unless the host is covered by `no_proxy`.
    pub fn client_for_host(&self, host: &str) -> &reqwest::Client {
        match &self.proxied {
            Some(proxied) if !self.proxy_bypassed(host) => proxied,
            _ => &self.direct,
        }
    }

    /// Convenience wrapper around [`UpstreamClient::client_for_host`].
    pub fn client_for_url(&self, url: &reqwest::Url) -> &reqwest::Client {
        self.client_for_host(url.host_str().unwrap_or_default())
    }

    /// Whether requests to `host` skip the configured upstream proxy.
    ///
    /// Without a configured proxy every host bypasses it.
    pub fn proxy_bypassed(&self, host: &str) -> bool {
        if self.proxied.is_none() {
            return true;
        }
        host_matches_no_proxy(host, &self.no_proxy)
    }
}

/// Connect-level deadline derived from the configured request timeout.
///
/// Clamped to `1s..=10s`: connecting should be quick, but tiny request
/// timeouts must not produce an unusably small handshake budget. Response
/// bodies/streams are intentionally not bounded here — see [`UpstreamClient`].
fn connect_timeout(request_timeout: Duration) -> Duration {
    request_timeout
        .min(Duration::from_secs(10))
        .max(Duration::from_secs(1))
}

/// Builds one client; `proxy = None` disables environment proxies entirely.
///
/// Only a connect timeout is installed. A client-wide total timeout would also
/// cover body/stream reads, which the proxy must own so it can distinguish
/// headers-phase timeouts, idle-stream stalls and long healthy SSE streams.
fn build_http_client(
    request_timeout: Duration,
    proxy: Option<&str>,
) -> Result<reqwest::Client, UpstreamError> {
    let mut builder = reqwest::Client::builder().connect_timeout(connect_timeout(request_timeout));

    match proxy {
        Some(raw) => {
            validate_proxy_url(raw)?;
            let proxy = reqwest::Proxy::all(raw)
                .map_err(|err| UpstreamError::InvalidProxyUrl(format!("{raw}: {err}")))?;
            builder = builder.proxy(proxy);
        }
        // We do our own per-host proxy selection; environment proxies would
        // silently defeat that.
        None => builder = builder.no_proxy(),
    }

    builder
        .build()
        .map_err(|err| UpstreamError::Client(err.to_string()))
}

/// Validates that a proxy URL has a supported scheme and a host.
fn validate_proxy_url(raw: &str) -> Result<(), UpstreamError> {
    let url = reqwest::Url::parse(raw)
        .map_err(|err| UpstreamError::InvalidProxyUrl(format!("{raw}: {err}")))?;

    match url.scheme() {
        "http" | "https" | "socks4" | "socks4a" | "socks5" | "socks5h" => {}
        other => {
            return Err(UpstreamError::InvalidProxyUrl(format!(
                "{raw}: unsupported scheme `{other}`"
            )));
        }
    }

    if url.host_str().unwrap_or_default().is_empty() {
        return Err(UpstreamError::InvalidProxyUrl(format!(
            "{raw}: missing host"
        )));
    }

    Ok(())
}

/// Returns true when `host` matches any entry of a NO_PROXY-style list.
///
/// Matching is case-insensitive and one list entry may itself be a
/// comma-separated list. Supported forms:
///
/// * `*` — matches everything.
/// * `example.com` — exact host match.
/// * `.example.com` — `example.com` and any subdomain.
/// * `*.example.com` — suffix match (`example.com` and subdomains).
/// * `example.com:8080` / `[::1]:8080` — host part is compared (the caller
///   only passes a bare host).
/// * IP literals — exact match.
pub fn host_matches_no_proxy(host: &str, no_proxy: &[String]) -> bool {
    let host = host.trim().trim_end_matches('.').to_ascii_lowercase();
    let host = host
        .strip_prefix('[')
        .and_then(|h| h.strip_suffix(']'))
        .unwrap_or(&host);
    if host.is_empty() {
        return false;
    }

    no_proxy.iter().any(|entry| {
        entry
            .split(',')
            .map(str::trim)
            .filter(|token| !token.is_empty())
            .any(|token| entry_matches_host(host, token))
    })
}

/// Matches a single (already trimmed) NO_PROXY entry against a lowercase host.
fn entry_matches_host(host: &str, entry: &str) -> bool {
    let entry = entry.to_ascii_lowercase();
    if entry == "*" {
        return true;
    }

    if let Some(suffix) = entry.strip_prefix("*.") {
        return suffix_matches(host, suffix);
    }

    let (entry_host, _port) = split_host_port(&entry);
    if entry_host.is_empty() {
        return false;
    }

    if let Some(suffix) = entry_host.strip_prefix('.') {
        suffix_matches(host, suffix)
    } else {
        host == entry_host.trim_end_matches('.')
    }
}

/// `host` equals `suffix` or is a dot-separated subdomain of it.
fn suffix_matches(host: &str, suffix: &str) -> bool {
    let suffix = suffix.trim_matches('.').trim_end_matches('.');
    if suffix.is_empty() {
        return false;
    }
    host == suffix || host.ends_with(&format!(".{suffix}"))
}

/// Splits `host:port` / `[v6]:port` entries; bracketed and bare IPv6 literals
/// are returned without a port.
fn split_host_port(entry: &str) -> (&str, Option<&str>) {
    if let Some(rest) = entry.strip_prefix('[') {
        if let Some(close) = rest.find(']') {
            let host = &rest[..close];
            let tail = &rest[close + 1..];
            let port = tail
                .strip_prefix(':')
                .map(str::trim)
                .filter(|p| !p.is_empty());
            return (host, port);
        }
        return (entry, None);
    }

    match entry.rsplit_once(':') {
        Some((host, port))
            if !host.is_empty()
                && !host.contains(':')
                && !port.is_empty()
                && port.chars().all(|c| c.is_ascii_digit()) =>
        {
            (host, Some(port))
        }
        _ => (entry, None),
    }
}

/// Joins a route's `base_url` with an incoming request path and optional query.
///
/// The only special case is a base URL ending in `/v1` combined with a path
/// starting with `/v1/`: the duplicate prefix is collapsed so that
/// `http://h:3000/v1` + `/v1/chat/completions` becomes
/// `http://h:3000/v1/chat/completions`.
pub fn upstream_url(
    base_url: &str,
    path: &str,
    query: Option<&str>,
) -> Result<reqwest::Url, UpstreamError> {
    let base = base_url.trim().trim_end_matches('/');
    if base.is_empty() {
        return Err(UpstreamError::InvalidUrl(
            "base_url must not be empty".to_string(),
        ));
    }

    let joined = if base.ends_with("/v1") && path.starts_with("/v1/") {
        format!("{}{}", &base[..base.len() - "/v1".len()], path)
    } else if path.is_empty() || path.starts_with('/') {
        format!("{base}{path}")
    } else {
        format!("{base}/{path}")
    };

    let joined = match query {
        None => joined,
        Some(query) => {
            let query = query.strip_prefix('?').unwrap_or(query);
            if joined.contains('?') {
                if query.is_empty() {
                    joined
                } else {
                    format!("{joined}&{query}")
                }
            } else {
                format!("{joined}?{query}")
            }
        }
    };

    reqwest::Url::parse(&joined)
        .map_err(|err| UpstreamError::InvalidUrl(format!("{joined}: {err}")))
}

/// Rewrites the top-level `"model"` field of a JSON object body.
///
/// * Non-JSON bodies, non-object JSON, and objects without a string `"model"`
///   are returned untouched (`Cow::Borrowed`) rather than rejected: the
///   upstream decides what to do with them.
/// * If the model already matches, the original bytes are returned untouched.
/// * Otherwise the object is re-serialised with only `"model"` changed; all
///   other fields and values are semantically identical.
pub fn rewrite_model<'a>(
    body: &'a [u8],
    resolved_model: &str,
) -> Result<Cow<'a, [u8]>, UpstreamError> {
    let value: serde_json::Value = match serde_json::from_slice(body) {
        Ok(value) => value,
        Err(_) => return Ok(Cow::Borrowed(body)),
    };
    let serde_json::Value::Object(mut object) = value else {
        return Ok(Cow::Borrowed(body));
    };

    match object.get("model") {
        Some(serde_json::Value::String(current)) if current == resolved_model => {
            Ok(Cow::Borrowed(body))
        }
        Some(serde_json::Value::String(_)) => {
            object.insert(
                "model".to_string(),
                serde_json::Value::String(resolved_model.to_string()),
            );
            let encoded = serde_json::to_vec(&serde_json::Value::Object(object))?;
            Ok(Cow::Owned(encoded))
        }
        // No `model`, or a non-string `model`: leave it for the upstream.
        _ => Ok(Cow::Borrowed(body)),
    }
}

/// RFC 7230 hop-by-hop headers (plus the legacy `Trailers` spelling).
pub fn is_hop_by_hop(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        "connection"
            | "keep-alive"
            | "proxy-authenticate"
            | "proxy-authorization"
            | "te"
            | "trailer"
            | "trailers"
            | "transfer-encoding"
            | "upgrade"
    )
}

/// Filters incoming request headers and injects route credentials.
///
/// Drops hop-by-hop headers (including any header named by the incoming
/// `Connection` header), `Host` and `Content-Length` (the HTTP client sets
/// them), and replaces client auth when the route configures an API key.
pub fn forward_request_headers(
    incoming: &HeaderMap,
    api_type: ApiType,
    route: &RouteConfig,
) -> HeaderMap {
    let listed = connection_listed_headers(incoming);
    let mut out = HeaderMap::with_capacity(incoming.len());

    for (name, value) in incoming.iter() {
        if is_hop_by_hop(name.as_str())
            || name == HOST
            || name == CONTENT_LENGTH
            || listed.contains(name.as_str())
        {
            continue;
        }
        out.append(name.clone(), value.clone());
    }

    if let Some(key) = route.api_key.as_deref() {
        out.remove(AUTHORIZATION);
        out.remove("x-api-key");

        if matches!(api_type, ApiType::Messages) {
            match HeaderValue::from_str(key) {
                Ok(value) => {
                    out.insert("x-api-key", value);
                }
                Err(_) => {
                    tracing::warn!(
                        route = %route.base_url,
                        "configured api_key is not a valid header value; not injecting x-api-key"
                    );
                }
            }
        } else {
            match HeaderValue::from_str(&format!("Bearer {key}")) {
                Ok(value) => {
                    out.insert(AUTHORIZATION, value);
                }
                Err(_) => {
                    tracing::warn!(
                        route = %route.base_url,
                        "configured api_key is not a valid header value; not injecting Authorization"
                    );
                }
            }
        }
    }

    out
}

/// Filters upstream response headers, keeping representation metadata such as
/// `Content-Type`, `Content-Encoding` and `Content-Length` as received.
pub fn forward_response_headers(upstream: &HeaderMap) -> HeaderMap {
    let listed = connection_listed_headers(upstream);
    let mut out = HeaderMap::with_capacity(upstream.len());

    for (name, value) in upstream.iter() {
        if is_hop_by_hop(name.as_str()) || listed.contains(name.as_str()) {
            continue;
        }
        out.append(name.clone(), value.clone());
    }

    out
}

/// Lowercased tokens named by the `Connection` header(s).
fn connection_listed_headers(headers: &HeaderMap) -> HashSet<String> {
    let mut listed = HashSet::new();
    for value in headers.get_all(CONNECTION).iter() {
        if let Ok(value) = value.to_str() {
            for token in value.split(',') {
                let token = token.trim();
                if !token.is_empty() {
                    listed.insert(token.to_ascii_lowercase());
                }
            }
        }
    }
    listed
}

/// Builds the OpenAI-compatible `GET /v1/models` payload from all alias maps.
///
/// The default route exposes bare aliases; other routes expose
/// `<route>/<alias>`. Routes are sorted by name and aliases by key so the
/// payload is deterministic.
pub fn models_payload(config: &Config) -> serde_json::Value {
    let mut route_names: Vec<&String> = config.routes.keys().collect();
    route_names.sort();

    let mut data = Vec::new();

    for route_name in route_names {
        let Some(route) = config.routes.get(route_name) else {
            continue;
        };
        if route.models.is_empty() {
            continue;
        }

        let mut aliases: Vec<&String> = route.models.keys().collect();
        aliases.sort();

        for alias in aliases {
            let id = if *route_name == config.default_route {
                alias.clone()
            } else {
                format!("{route_name}/{alias}")
            };

            data.push(serde_json::json!({
                "id": id,
                "object": "model",
                "created": 0,
                "owned_by": route_name,
            }));
        }
    }

    serde_json::json!({
        "object": "list",
        "data": data,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    use crate::config::{StorageConfig, UpstreamProxyConfig};

    // ---- helpers -----------------------------------------------------------

    fn route(api_key: Option<&str>, models: &[(&str, &str)]) -> RouteConfig {
        RouteConfig {
            base_url: "http://127.0.0.1:3000/v1".to_string(),
            api_key: api_key.map(str::to_string),
            models: models
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
        }
    }

    fn tiny_config(proxy_url: &str, no_proxy: &[&str]) -> Config {
        Config {
            listen: "127.0.0.1:8080".to_string(),
            default_route: "local".to_string(),
            request_timeout_secs: 42,
            storage: StorageConfig::default(),
            upstream_proxy: UpstreamProxyConfig {
                url: proxy_url.to_string(),
                no_proxy: no_proxy.iter().map(|s| s.to_string()).collect(),
            },
            routes: HashMap::new(),
        }
    }

    fn strings(entries: &[&str]) -> Vec<String> {
        entries.iter().map(|s| s.to_string()).collect()
    }

    // ---- host_matches_no_proxy --------------------------------------------

    #[test]
    fn no_proxy_exact_and_case_insensitive() {
        assert!(host_matches_no_proxy(
            "example.com",
            &strings(&["example.com"])
        ));
        assert!(host_matches_no_proxy(
            "API.Example.COM",
            &strings(&["api.example.com"])
        ));
        assert!(host_matches_no_proxy(
            "example.com",
            &strings(&["EXAMPLE.com"])
        ));
        assert!(!host_matches_no_proxy(
            "example.com",
            &strings(&["example.org"])
        ));
    }

    #[test]
    fn no_proxy_leading_dot_matches_domain_and_subdomains() {
        let list = strings(&[".example.com"]);
        assert!(host_matches_no_proxy("example.com", &list));
        assert!(host_matches_no_proxy("api.example.com", &list));
        assert!(host_matches_no_proxy("deep.api.example.com", &list));
        assert!(!host_matches_no_proxy("notexample.com", &list));
        assert!(!host_matches_no_proxy("example.com.evil.org", &list));
    }

    #[test]
    fn no_proxy_star_dot_suffix() {
        let list = strings(&["*.example.com"]);
        assert!(host_matches_no_proxy("api.example.com", &list));
        assert!(host_matches_no_proxy("a.b.example.com", &list));
        assert!(host_matches_no_proxy("example.com", &list));
        assert!(!host_matches_no_proxy("notexample.com", &list));
    }

    #[test]
    fn no_proxy_host_with_port() {
        assert!(host_matches_no_proxy(
            "example.com",
            &strings(&["example.com:8080"])
        ));
        assert!(host_matches_no_proxy(
            "example.com",
            &strings(&["EXAMPLE.com:443"])
        ));
        assert!(!host_matches_no_proxy(
            "example.org",
            &strings(&["example.com:8080"])
        ));
    }

    #[test]
    fn no_proxy_ip_literals() {
        assert!(host_matches_no_proxy("127.0.0.1", &strings(&["127.0.0.1"])));
        assert!(host_matches_no_proxy(
            "127.0.0.1",
            &strings(&["127.0.0.1:3128"])
        ));
        assert!(host_matches_no_proxy("[::1]", &strings(&["[::1]"])));
        assert!(host_matches_no_proxy("::1", &strings(&["::1"])));
        assert!(!host_matches_no_proxy(
            "127.0.0.2",
            &strings(&["127.0.0.1"])
        ));
    }

    #[test]
    fn no_proxy_wildcard_all() {
        assert!(host_matches_no_proxy("anything.example", &strings(&["*"])));
        assert!(host_matches_no_proxy(
            "127.0.0.1",
            &strings(&["localhost", "*"])
        ));
    }

    #[test]
    fn no_proxy_empty_list_never_matches() {
        assert!(!host_matches_no_proxy("example.com", &[]));
        assert!(!host_matches_no_proxy("example.com", &strings(&["", "  "])));
        assert!(!host_matches_no_proxy("", &strings(&["*"])));
    }

    #[test]
    fn no_proxy_no_false_positive_on_suffix_lookalikes() {
        assert!(!host_matches_no_proxy(
            "notexample.com",
            &strings(&["example.com"])
        ));
        assert!(!host_matches_no_proxy(
            "example.com.evil",
            &strings(&["example.com"])
        ));
    }

    #[test]
    fn no_proxy_comma_separated_entry() {
        let list = strings(&["localhost, example.com ,.internal"]);
        assert!(host_matches_no_proxy("localhost", &list));
        assert!(host_matches_no_proxy("example.com", &list));
        assert!(host_matches_no_proxy("svc.internal", &list));
        assert!(!host_matches_no_proxy("other.org", &list));
    }

    // ---- upstream_url ------------------------------------------------------

    #[test]
    fn upstream_url_collapses_duplicate_v1_prefix() {
        let url = upstream_url("http://h:3000/v1", "/v1/chat/completions", None).unwrap();
        assert_eq!(url.as_str(), "http://h:3000/v1/chat/completions");

        let url = upstream_url("https://openrouter.ai/api/v1", "/v1/messages", None).unwrap();
        assert_eq!(url.as_str(), "https://openrouter.ai/api/v1/messages");
    }

    #[test]
    fn upstream_url_appends_when_base_has_no_v1() {
        let url = upstream_url("http://h:3000", "/v1/messages", None).unwrap();
        assert_eq!(url.as_str(), "http://h:3000/v1/messages");

        let url = upstream_url("http://h/api", "/v1/x", None).unwrap();
        assert_eq!(url.as_str(), "http://h/api/v1/x");
    }

    #[test]
    fn upstream_url_appends_other_paths_even_after_v1_base() {
        let url = upstream_url("http://h:3000/v1", "/other", None).unwrap();
        assert_eq!(url.as_str(), "http://h:3000/v1/other");
    }

    #[test]
    fn upstream_url_trims_trailing_slashes() {
        assert_eq!(
            upstream_url("http://h:3000/v1/", "/v1/x", None)
                .unwrap()
                .as_str(),
            "http://h:3000/v1/x"
        );
        assert_eq!(
            upstream_url("http://h:3000/", "/v1/x", None)
                .unwrap()
                .as_str(),
            "http://h:3000/v1/x"
        );
        assert_eq!(
            upstream_url("http://h:3000///", "/x", None)
                .unwrap()
                .as_str(),
            "http://h:3000/x"
        );
    }

    #[test]
    fn upstream_url_preserves_query() {
        let url = upstream_url("http://h/v1", "/v1/models", Some("a=1&b=2")).unwrap();
        assert_eq!(url.as_str(), "http://h/v1/models?a=1&b=2");
        assert_eq!(url.query(), Some("a=1&b=2"));

        let url = upstream_url("http://h", "/x", Some("")).unwrap();
        assert_eq!(url.query(), Some(""));
        assert_eq!(url.as_str(), "http://h/x?");

        // A leading `?` on the query must not produce a double separator.
        let url = upstream_url("http://h", "/x", Some("?q=1")).unwrap();
        assert_eq!(url.as_str(), "http://h/x?q=1");
    }

    #[test]
    fn upstream_url_rejects_invalid_base() {
        assert!(matches!(
            upstream_url("not a url", "/v1/x", None),
            Err(UpstreamError::InvalidUrl(_))
        ));
        assert!(matches!(
            upstream_url("", "/v1/x", None),
            Err(UpstreamError::InvalidUrl(_))
        ));
    }

    // ---- rewrite_model -----------------------------------------------------

    #[test]
    fn rewrite_model_unchanged_returns_borrowed_identical_bytes() {
        let body = br#"{"model":"m","n":1}"#;
        let out = rewrite_model(body, "m").unwrap();
        assert!(matches!(out, Cow::Borrowed(_)));
        assert_eq!(out.as_ref(), body.as_slice());
    }

    #[test]
    fn rewrite_model_non_json_returns_borrowed() {
        let body = b"not json at all";
        let out = rewrite_model(body, "m").unwrap();
        assert!(matches!(out, Cow::Borrowed(_)));
        assert_eq!(out.as_ref(), body.as_slice());

        let body = b"";
        assert!(matches!(
            rewrite_model(body, "m").unwrap(),
            Cow::Borrowed(_)
        ));
    }

    #[test]
    fn rewrite_model_non_object_or_missing_model_returns_borrowed() {
        let array = br#"[{"model":"a"}]"#;
        assert!(matches!(
            rewrite_model(array, "b").unwrap(),
            Cow::Borrowed(_)
        ));

        let no_model = br#"{"messages":[]}"#;
        assert!(matches!(
            rewrite_model(no_model, "b").unwrap(),
            Cow::Borrowed(_)
        ));

        // Non-string model values are left for the upstream to reject.
        let numeric_model = br#"{"model":42}"#;
        assert!(matches!(
            rewrite_model(numeric_model, "b").unwrap(),
            Cow::Borrowed(_)
        ));
    }

    #[test]
    fn rewrite_model_changes_only_model() {
        let body = r#"{
            "model": "old",
            "temperature": 0.7,
            "nested": {"a": [1, 2, {"b": true}], "c": null},
            "big": 12345678901234567890,
            "unicode": "héllo ✓",
            "arr": [1, "two", 3.5]
        }"#
        .as_bytes();
        let out = rewrite_model(body, "new-model").unwrap();
        assert!(matches!(out, Cow::Owned(_)));

        let before: serde_json::Value = serde_json::from_slice(body).unwrap();
        let after: serde_json::Value = serde_json::from_slice(&out).unwrap();

        assert_eq!(after["model"], serde_json::json!("new-model"));

        let mut before = before;
        let mut after = after;
        before.as_object_mut().unwrap().remove("model");
        after.as_object_mut().unwrap().remove("model");
        assert_eq!(before, after);
    }

    #[test]
    fn rewrite_model_preserves_nested_arrays_and_numbers() {
        let body = br#"{"model":"m","a":{"b":[{"c":1e-9},{"d":"x"}]}}"#;
        let out = rewrite_model(body, "n").unwrap();
        let before: serde_json::Value = serde_json::from_slice(body).unwrap();
        let after: serde_json::Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(before["a"], after["a"]);
    }

    #[test]
    fn rewrite_model_handles_unicode_and_escapes() {
        let model = "模型-ü-\"quoted\"-\\slash";
        let body = br#"{"model":"old","x":1}"#;
        let out = rewrite_model(body, model).unwrap();
        let parsed: serde_json::Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(parsed["model"], serde_json::json!(model));
        assert_eq!(parsed["x"], serde_json::json!(1));
        // The encoded bytes must be valid UTF-8 JSON, not a raw byte splice.
        assert!(std::str::from_utf8(&out).is_ok());
    }

    // ---- header filtering --------------------------------------------------

    #[test]
    fn is_hop_by_hop_matches_rfc_list_case_insensitively() {
        for name in [
            "connection",
            "Connection",
            "keep-alive",
            "proxy-authenticate",
            "proxy-authorization",
            "te",
            "trailer",
            "trailers",
            "Transfer-Encoding",
            "upgrade",
        ] {
            assert!(is_hop_by_hop(name), "{name} should be hop-by-hop");
        }
        for name in ["content-type", "authorization", "x-api-key", "host"] {
            assert!(!is_hop_by_hop(name), "{name} should not be hop-by-hop");
        }
    }

    fn incoming_headers() -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(HOST, HeaderValue::from_static("client.example"));
        headers.insert(CONTENT_LENGTH, HeaderValue::from_static("12"));
        headers.insert("transfer-encoding", HeaderValue::from_static("chunked"));
        headers.insert(CONNECTION, HeaderValue::from_static("x-custom, keep-alive"));
        headers.insert("x-custom", HeaderValue::from_static("drop-me"));
        headers.insert("x-kept", HeaderValue::from_static("keep-me"));
        headers.insert("content-type", HeaderValue::from_static("application/json"));
        headers.insert(
            AUTHORIZATION,
            HeaderValue::from_static("Bearer client-token"),
        );
        headers.insert("x-api-key", HeaderValue::from_static("client-key"));
        headers
    }

    #[test]
    fn forward_request_headers_strips_hop_by_hop_and_connection_listed() {
        let out = forward_request_headers(
            &incoming_headers(),
            ApiType::ChatCompletions,
            &route(None, &[]),
        );

        assert!(out.get(HOST).is_none());
        assert!(out.get(CONTENT_LENGTH).is_none());
        assert!(out.get("transfer-encoding").is_none());
        assert!(out.get(CONNECTION).is_none());
        assert!(out.get("keep-alive").is_none());
        assert!(out.get("x-custom").is_none());
        assert_eq!(out.get("x-kept").unwrap(), "keep-me");
        assert_eq!(out.get("content-type").unwrap(), "application/json");
    }

    #[test]
    fn forward_request_headers_injects_bearer_for_chat() {
        let out = forward_request_headers(
            &incoming_headers(),
            ApiType::ChatCompletions,
            &route(Some("sk-route"), &[]),
        );

        assert_eq!(out.get(AUTHORIZATION).unwrap(), "Bearer sk-route");
        assert!(out.get("x-api-key").is_none());
        assert_eq!(out.get_all(AUTHORIZATION).iter().count(), 1);
    }

    #[test]
    fn forward_request_headers_injects_x_api_key_for_messages() {
        let out = forward_request_headers(
            &incoming_headers(),
            ApiType::Messages,
            &route(Some("sk-ant"), &[]),
        );

        assert_eq!(out.get("x-api-key").unwrap(), "sk-ant");
        assert!(out.get(AUTHORIZATION).is_none());
        assert_eq!(out.get_all("x-api-key").iter().count(), 1);
    }

    #[test]
    fn forward_request_headers_passes_auth_through_without_api_key() {
        let out =
            forward_request_headers(&incoming_headers(), ApiType::Messages, &route(None, &[]));

        assert_eq!(out.get(AUTHORIZATION).unwrap(), "Bearer client-token");
        assert_eq!(out.get("x-api-key").unwrap(), "client-key");
    }

    #[test]
    fn forward_request_headers_keeps_duplicate_values() {
        let mut incoming = HeaderMap::new();
        incoming.append("x-dup", HeaderValue::from_static("one"));
        incoming.append("x-dup", HeaderValue::from_static("two"));
        incoming.insert(CONNECTION, HeaderValue::from_static("x-dropped"));
        incoming.insert("x-dropped", HeaderValue::from_static("gone"));

        let out = forward_request_headers(&incoming, ApiType::Other, &route(None, &[]));

        let values: Vec<_> = out.get_all("x-dup").iter().collect();
        assert_eq!(values.len(), 2);
        assert_eq!(values[0], "one");
        assert_eq!(values[1], "two");
        assert!(out.get("x-dropped").is_none());
    }

    #[test]
    fn forward_response_headers_strips_hop_by_hop_keeps_representation() {
        let mut upstream = HeaderMap::new();
        upstream.insert(
            "content-type",
            HeaderValue::from_static("text/event-stream"),
        );
        upstream.insert(CONTENT_LENGTH, HeaderValue::from_static("1024"));
        upstream.insert("content-encoding", HeaderValue::from_static("identity"));
        upstream.insert("transfer-encoding", HeaderValue::from_static("chunked"));
        upstream.insert(CONNECTION, HeaderValue::from_static("x-hop"));
        upstream.insert("x-hop", HeaderValue::from_static("drop"));
        upstream.insert("x-request-id", HeaderValue::from_static("abc"));
        upstream.append("set-cookie", HeaderValue::from_static("a=1; Path=/"));
        upstream.append("set-cookie", HeaderValue::from_static("b=2; Path=/"));

        let out = forward_response_headers(&upstream);

        assert!(out.get(CONNECTION).is_none());
        assert!(out.get("transfer-encoding").is_none());
        assert!(out.get("x-hop").is_none());
        assert_eq!(out.get("content-type").unwrap(), "text/event-stream");
        assert_eq!(out.get(CONTENT_LENGTH).unwrap(), "1024");
        assert_eq!(out.get("content-encoding").unwrap(), "identity");
        assert_eq!(out.get("x-request-id").unwrap(), "abc");
        assert_eq!(out.get_all("set-cookie").iter().count(), 2);
    }

    // ---- models_payload ----------------------------------------------------

    fn models_config() -> Config {
        let mut routes = HashMap::new();
        routes.insert(
            "openrouter".to_string(),
            route(Some("k"), &[("zeta", "z"), ("alpha", "a")]),
        );
        routes.insert("local".to_string(), route(None, &[("qwen3", "qwen3-32b")]));
        routes.insert("empty".to_string(), route(None, &[]));
        routes.insert("aaa".to_string(), route(None, &[("b", "bb"), ("a", "aa")]));

        Config {
            listen: "127.0.0.1:8080".to_string(),
            default_route: "openrouter".to_string(),
            request_timeout_secs: 42,
            storage: StorageConfig::default(),
            upstream_proxy: UpstreamProxyConfig::default(),
            routes,
        }
    }

    #[test]
    fn models_payload_exact_shape_ordering_and_ownership() {
        let payload = models_payload(&models_config());

        let expected = serde_json::json!({
            "object": "list",
            "data": [
                {"id": "aaa/a", "object": "model", "created": 0, "owned_by": "aaa"},
                {"id": "aaa/b", "object": "model", "created": 0, "owned_by": "aaa"},
                {"id": "local/qwen3", "object": "model", "created": 0, "owned_by": "local"},
                {"id": "alpha", "object": "model", "created": 0, "owned_by": "openrouter"},
                {"id": "zeta", "object": "model", "created": 0, "owned_by": "openrouter"}
            ]
        });

        assert_eq!(payload, expected);
    }

    #[test]
    fn models_payload_skips_empty_alias_maps() {
        let config = models_config();
        let payload = models_payload(&config);
        let ids: Vec<String> = payload["data"]
            .as_array()
            .unwrap()
            .iter()
            .map(|entry| entry["id"].as_str().unwrap().to_string())
            .collect();

        assert!(!ids.iter().any(|id| id.contains("empty")));
        assert!(ids.contains(&"local/qwen3".to_string()));
        assert!(!ids.contains(&"openrouter/alpha".to_string()));
    }

    #[test]
    fn models_payload_ignores_missing_default_route() {
        let mut routes = HashMap::new();
        routes.insert("local".to_string(), route(None, &[("qwen3", "qwen3-32b")]));

        let config = Config {
            listen: "127.0.0.1:8080".to_string(),
            default_route: "ghost".to_string(),
            request_timeout_secs: 42,
            storage: StorageConfig::default(),
            upstream_proxy: UpstreamProxyConfig::default(),
            routes,
        };

        let payload = models_payload(&config);
        assert_eq!(payload["data"].as_array().unwrap().len(), 1);
        assert_eq!(payload["data"][0]["id"], serde_json::json!("local/qwen3"));
        assert_eq!(payload["data"][0]["owned_by"], serde_json::json!("local"));
    }

    // ---- UpstreamClient::build --------------------------------------------

    #[test]
    fn connect_timeout_is_bounded() {
        assert_eq!(
            connect_timeout(Duration::from_secs(0)),
            Duration::from_secs(1)
        );
        assert_eq!(
            connect_timeout(Duration::from_secs(1)),
            Duration::from_secs(1)
        );
        assert_eq!(
            connect_timeout(Duration::from_secs(5)),
            Duration::from_secs(5)
        );
        assert_eq!(
            connect_timeout(Duration::from_secs(300)),
            Duration::from_secs(10)
        );
    }

    #[test]
    fn upstream_client_builds_with_short_and_long_timeouts() {
        for secs in [1u64, 300] {
            let mut config = tiny_config("", &[]);
            config.request_timeout_secs = secs;
            let client = UpstreamClient::build(&config).unwrap();
            assert_eq!(client.timeout(), Duration::from_secs(secs));
            assert!(client.proxy_bypassed("api.example.com"));
        }

        // The proxied client uses the same connect-only policy.
        let mut config = tiny_config("http://127.0.0.1:3128", &[]);
        config.request_timeout_secs = 1;
        let client = UpstreamClient::build(&config).unwrap();
        assert_eq!(client.timeout(), Duration::from_secs(1));
        assert!(!client.proxy_bypassed("api.example.com"));
    }

    #[test]
    fn upstream_client_without_proxy_bypasses_everything() {
        let client = UpstreamClient::build(&tiny_config("", &["localhost"])).unwrap();

        assert_eq!(client.timeout(), Duration::from_secs(42));
        assert!(client.proxy_bypassed("api.example.com"));
        assert!(client.proxy_bypassed("localhost"));

        let url = reqwest::Url::parse("https://api.example.com/v1/models").unwrap();
        let direct = client.client_for_host("api.example.com");
        assert!(std::ptr::eq(direct, client.client_for_url(&url)));
    }

    #[test]
    fn upstream_client_selects_proxied_vs_bypassed_per_host() {
        let config = tiny_config("http://127.0.0.1:3128", &["localhost", "127.0.0.1"]);
        let client = UpstreamClient::build(&config).unwrap();

        assert!(client.proxy_bypassed("localhost"));
        assert!(client.proxy_bypassed("127.0.0.1"));
        assert!(!client.proxy_bypassed("api.example.com"));

        let direct = client.client_for_host("localhost");
        let proxied = client.client_for_host("api.example.com");
        assert!(!std::ptr::eq(direct, proxied));
        // The same host always gets the cached client, not a fresh one.
        assert!(std::ptr::eq(
            proxied,
            client.client_for_host("api.example.com")
        ));
    }

    #[test]
    fn upstream_client_builds_socks5_proxy() {
        let client = UpstreamClient::build(&tiny_config("socks5://127.0.0.1:1080", &[])).unwrap();
        assert!(!client.proxy_bypassed("api.example.com"));
        assert!(std::ptr::eq(
            client.client_for_host("api.example.com"),
            client.client_for_host("api.example.com")
        ));

        assert!(UpstreamClient::build(&tiny_config("socks5h://proxy.internal:1080", &[])).is_ok());
    }

    #[test]
    fn upstream_client_rejects_invalid_proxy_url() {
        for bad in ["not a url", "http://", "ftp://proxy.internal:21", "://"] {
            let err = UpstreamClient::build(&tiny_config(bad, &[])).unwrap_err();
            assert!(
                matches!(err, UpstreamError::InvalidProxyUrl(_)),
                "expected InvalidProxyUrl for {bad:?}, got {err:?}"
            );
        }
    }

    #[test]
    fn upstream_client_url_selection_uses_host() {
        let config = tiny_config("http://127.0.0.1:3128", &[".internal"]);
        let client = UpstreamClient::build(&config).unwrap();

        let internal = reqwest::Url::parse("http://svc.internal/v1/models").unwrap();
        let external = reqwest::Url::parse("https://api.example.com/v1/models").unwrap();

        assert!(client.proxy_bypassed("svc.internal"));
        assert!(std::ptr::eq(
            client.client_for_url(&internal),
            client.client_for_host("svc.internal")
        ));
        assert!(!std::ptr::eq(
            client.client_for_url(&external),
            client.client_for_host("svc.internal")
        ));
    }
}
