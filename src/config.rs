//! Configuration loading for Sparrow.
//!
//! Configuration is TOML (`sparrow.toml`), with `${ENV_VAR}` interpolation for
//! string values, plus a small CLI surface (`--config`, `--listen`).

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use clap::Parser;
use serde::Deserialize;

/// Default listen address for the single proxy/admin port.
pub const DEFAULT_LISTEN: &str = "127.0.0.1:8080";
/// Default trace retention window.
pub const DEFAULT_RETENTION_DAYS: u32 = 15;
/// Default upstream request timeout.
pub const DEFAULT_REQUEST_TIMEOUT_SECS: u64 = 300;
/// Example configuration, embedded from `sparrow.example.toml`.
pub const EXAMPLE_TOML: &str = include_str!("../sparrow.example.toml");

/// Command line arguments.
#[derive(Debug, Clone, Parser)]
#[command(
    name = "sparrow",
    version,
    about = "High-concurrency LLM gateway with hot/cold trace storage"
)]
pub struct Cli {
    /// Path to the TOML configuration file.
    #[arg(long, default_value = "sparrow.toml")]
    pub config: PathBuf,

    /// Listen address, overrides `listen` from the config file.
    #[arg(long)]
    pub listen: Option<String>,
}

/// Trace storage settings (`[storage]`).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StorageConfig {
    /// Path to the SQLite database file.
    #[serde(default = "default_storage_path")]
    pub path: String,

    /// Retention window in days; traces older than this are pruned.
    #[serde(default = "default_retention_days")]
    pub retention_days: u32,
}

impl Default for StorageConfig {
    fn default() -> Self {
        Self {
            path: default_storage_path(),
            retention_days: DEFAULT_RETENTION_DAYS,
        }
    }
}

/// Upstream proxy settings (`[upstream_proxy]`).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UpstreamProxyConfig {
    /// Optional HTTP/HTTPS/SOCKS5 proxy URL; empty means direct connections.
    #[serde(default)]
    pub url: String,

    /// Hosts that bypass the upstream proxy.
    #[serde(default = "default_no_proxy")]
    pub no_proxy: Vec<String>,
}

impl Default for UpstreamProxyConfig {
    fn default() -> Self {
        Self {
            url: String::new(),
            no_proxy: default_no_proxy(),
        }
    }
}

/// One upstream route (`[routes.<name>]`).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RouteConfig {
    /// Upstream API base URL, e.g. `https://openrouter.ai/api/v1`.
    pub base_url: String,

    /// Upstream API key. `None` means the client's auth header is forwarded.
    #[serde(default)]
    pub api_key: Option<String>,

    /// Public model alias -> upstream model name.
    #[serde(default)]
    pub models: HashMap<String, String>,
}

/// Default route used when the incoming model has no configured route prefix.
pub const DEFAULT_ROUTE: &str = "openrouter";

/// Fully resolved Sparrow configuration.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    /// Address the single proxy/admin port binds to.
    #[serde(default = "default_listen")]
    pub listen: String,

    /// Route used when the incoming model has no configured route prefix.
    #[serde(default = "default_default_route")]
    pub default_route: String,

    /// Upstream request timeout in seconds.
    #[serde(default = "default_request_timeout_secs")]
    pub request_timeout_secs: u64,

    /// Trace storage settings.
    #[serde(default)]
    pub storage: StorageConfig,

    /// Upstream proxy settings.
    #[serde(default)]
    pub upstream_proxy: UpstreamProxyConfig,

    /// Configured upstream routes, keyed by route name.
    #[serde(default)]
    pub routes: HashMap<String, RouteConfig>,
}

/// Errors produced while loading or validating configuration.
#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    /// The config file could not be read.
    #[error("failed to read config file: {0}")]
    Io(#[from] std::io::Error),

    /// The config was not valid TOML or did not match the schema.
    #[error("failed to parse config: {0}")]
    Parse(#[from] toml::de::Error),

    /// A `${VAR}` placeholder referenced an unset environment variable.
    #[error("environment variable `{var}` is not set")]
    MissingEnvVar {
        /// Name of the missing environment variable.
        var: String,
    },

    /// The config parsed but is semantically invalid.
    #[error("invalid configuration: {0}")]
    Validation(String),
}

/// Expands `${VAR}` placeholders from the process environment.
///
/// * `${VAR}` is replaced by the value of `VAR` anywhere in the string.
/// * An unset variable produces [`ConfigError::MissingEnvVar`].
/// * `$${VAR}` escapes interpolation and yields the literal `${VAR}`.
/// * Substituted values are never re-expanded.
pub fn expand_env(input: &str) -> Result<String, ConfigError> {
    let mut out = String::with_capacity(input.len());
    let bytes = input.as_bytes();
    let mut i = 0;

    while i < input.len() {
        if bytes[i] != b'$' {
            let ch = input[i..].chars().next().expect("valid char boundary");
            out.push(ch);
            i += ch.len_utf8();
            continue;
        }

        match (bytes.get(i + 1), bytes.get(i + 2)) {
            // `$${VAR}` -> literal `${VAR}` (only the escape is consumed).
            (Some(b'$'), Some(b'{')) => {
                out.push('$');
                i += 2;
            }
            // `${VAR}` -> environment lookup.
            (Some(b'{'), _) => match input[i + 2..].find('}') {
                Some(close_rel) => {
                    let close = i + 2 + close_rel;
                    let var = &input[i + 2..close];
                    if var.is_empty() {
                        // `${}` is not a valid placeholder; keep it verbatim.
                        out.push_str(&input[i..=close]);
                    } else {
                        match std::env::var(var) {
                            Ok(value) => out.push_str(&value),
                            Err(std::env::VarError::NotPresent) => {
                                return Err(ConfigError::MissingEnvVar {
                                    var: var.to_string(),
                                });
                            }
                            Err(std::env::VarError::NotUnicode(_)) => {
                                return Err(ConfigError::Validation(format!(
                                    "environment variable `{var}` is not valid unicode"
                                )));
                            }
                        }
                    }
                    i = close + 1;
                }
                // Unterminated `${`: keep it verbatim.
                None => {
                    out.push('$');
                    i += 1;
                }
            },
            _ => {
                out.push('$');
                i += 1;
            }
        }
    }

    Ok(out)
}

impl Config {
    /// Parses, env-expands and validates a TOML document.
    pub fn from_toml_str(raw: &str) -> Result<Config, ConfigError> {
        let mut value: toml::Value = toml::from_str(raw)?;
        expand_value(&mut value)?;
        let config: Config = value.try_into()?;
        config.validate()?;
        Ok(config)
    }

    /// Reads a TOML file, then parses, env-expands and validates it.
    pub fn load(path: &Path) -> Result<Config, ConfigError> {
        let raw = std::fs::read_to_string(path)?;
        Config::from_toml_str(&raw)
    }

    /// Applies CLI overrides; `--listen` wins over the config file value.
    pub fn apply_cli_overrides(&mut self, cli: &Cli) {
        if let Some(listen) = cli.listen.as_deref() {
            let listen = listen.trim();
            if !listen.is_empty() {
                self.listen = listen.to_string();
            }
        }
    }

    /// Semantic validation (run automatically by [`Config::from_toml_str`]).
    pub fn validate(&self) -> Result<(), ConfigError> {
        if !is_valid_listen(&self.listen) {
            return Err(ConfigError::Validation(format!(
                "listen `{}` must be a non-empty SocketAddr or host:port",
                self.listen
            )));
        }

        if self.request_timeout_secs < 1 {
            return Err(ConfigError::Validation(
                "request_timeout_secs must be >= 1".to_string(),
            ));
        }

        if self.storage.retention_days < 1 {
            return Err(ConfigError::Validation(
                "storage.retention_days must be >= 1".to_string(),
            ));
        }

        if !self.routes.contains_key(&self.default_route) {
            return Err(ConfigError::Validation(format!(
                "default_route `{}` is not a configured route",
                self.default_route
            )));
        }

        for (name, route) in &self.routes {
            if route.base_url.trim().is_empty() {
                return Err(ConfigError::Validation(format!(
                    "routes.{name}.base_url must not be empty"
                )));
            }
        }

        Ok(())
    }

    /// Resolves an incoming model string to `(route_name, upstream_model)`.
    ///
    /// * `"<route>/<key>"` with a configured `<route>` resolves `<key>` through
    ///   that route's alias map.
    /// * Anything else falls back to `default_route`, resolving the whole
    ///   incoming string through its alias map.
    /// * Unmapped aliases fall back to the original model string.
    pub fn resolve_model(&self, incoming: &str) -> (String, String) {
        if let Some((prefix, model_key)) = incoming.split_once('/') {
            if let Some(route) = self.routes.get(prefix) {
                let resolved = route
                    .models
                    .get(model_key)
                    .cloned()
                    .unwrap_or_else(|| model_key.to_string());
                return (prefix.to_string(), resolved);
            }
        }

        if let Some(route) = self.routes.get(&self.default_route) {
            let resolved = route
                .models
                .get(incoming)
                .cloned()
                .unwrap_or_else(|| incoming.to_string());
            return (self.default_route.clone(), resolved);
        }

        (self.default_route.clone(), incoming.to_string())
    }
}

/// Recursively expands `${VAR}` placeholders in every TOML string value.
fn expand_value(value: &mut toml::Value) -> Result<(), ConfigError> {
    match value {
        toml::Value::String(s) => {
            *s = expand_env(s)?;
        }
        toml::Value::Array(items) => {
            for item in items.iter_mut() {
                expand_value(item)?;
            }
        }
        toml::Value::Table(table) => {
            for (_, item) in table.iter_mut() {
                expand_value(item)?;
            }
        }
        toml::Value::Integer(_)
        | toml::Value::Float(_)
        | toml::Value::Boolean(_)
        | toml::Value::Datetime(_) => {}
    }
    Ok(())
}

/// Accepts either a `SocketAddr` or a `host:port` pair.
fn is_valid_listen(addr: &str) -> bool {
    let addr = addr.trim();
    if addr.is_empty() {
        return false;
    }
    if addr.parse::<std::net::SocketAddr>().is_ok() {
        return true;
    }
    match addr.rsplit_once(':') {
        Some((host, port)) => !host.trim().is_empty() && port.parse::<u16>().is_ok(),
        None => false,
    }
}

fn default_listen() -> String {
    DEFAULT_LISTEN.to_string()
}

fn default_default_route() -> String {
    DEFAULT_ROUTE.to_string()
}

fn default_storage_path() -> String {
    "sparrow.db".to_string()
}

fn default_retention_days() -> u32 {
    DEFAULT_RETENTION_DAYS
}

fn default_request_timeout_secs() -> u64 {
    DEFAULT_REQUEST_TIMEOUT_SECS
}

fn default_no_proxy() -> Vec<String> {
    vec!["127.0.0.1".to_string(), "localhost".to_string()]
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    fn set_var(key: &str, value: &str) {
        std::env::set_var(key, value);
    }

    fn unset_var(key: &str) {
        std::env::remove_var(key);
    }

    fn minimal_toml(extra: &str) -> String {
        format!(
            r#"
listen = "127.0.0.1:9999"
default_route = "local"

[routes.local]
base_url = "http://127.0.0.1:3000/v1"

{extra}
"#
        )
    }

    #[test]
    fn expand_env_simple() {
        set_var("SPARROW_TEST_EXPAND_SIMPLE", "alpha");
        let out = expand_env("prefix-${SPARROW_TEST_EXPAND_SIMPLE}-suffix").unwrap();
        unset_var("SPARROW_TEST_EXPAND_SIMPLE");
        assert_eq!(out, "prefix-alpha-suffix");
    }

    #[test]
    fn expand_env_multiple_vars() {
        set_var("SPARROW_TEST_EXPAND_HOST", "api.example.com");
        set_var("SPARROW_TEST_EXPAND_PATH", "v1/chat");
        let out =
            expand_env("https://${SPARROW_TEST_EXPAND_HOST}/${SPARROW_TEST_EXPAND_PATH}").unwrap();
        unset_var("SPARROW_TEST_EXPAND_HOST");
        unset_var("SPARROW_TEST_EXPAND_PATH");
        assert_eq!(out, "https://api.example.com/v1/chat");
    }

    #[test]
    fn expand_env_embedded() {
        set_var("SPARROW_TEST_EXPAND_EMBED", "value");
        let out =
            expand_env("a${SPARROW_TEST_EXPAND_EMBED}b${SPARROW_TEST_EXPAND_EMBED}c").unwrap();
        unset_var("SPARROW_TEST_EXPAND_EMBED");
        assert_eq!(out, "avaluebvaluec");
    }

    #[test]
    fn expand_env_missing_var_errors() {
        unset_var("SPARROW_TEST_EXPAND_MISSING");
        let err = expand_env("${SPARROW_TEST_EXPAND_MISSING}").unwrap_err();
        match err {
            ConfigError::MissingEnvVar { var } => {
                assert_eq!(var, "SPARROW_TEST_EXPAND_MISSING");
            }
            other => panic!("expected MissingEnvVar, got {other:?}"),
        }
    }

    #[test]
    fn expand_env_escaped_placeholder_stays_literal() {
        set_var("SPARROW_TEST_EXPAND_ESCAPE", "should-not-appear");
        let out = expand_env("$${SPARROW_TEST_EXPAND_ESCAPE}").unwrap();
        unset_var("SPARROW_TEST_EXPAND_ESCAPE");
        assert_eq!(out, "${SPARROW_TEST_EXPAND_ESCAPE}");
    }

    #[test]
    fn expand_env_does_not_re_expand_substituted_values() {
        set_var("SPARROW_TEST_EXPAND_OUTER", "final");
        // The inner value is itself a placeholder; it must be inserted verbatim.
        set_var("SPARROW_TEST_EXPAND_INNER", "${SPARROW_TEST_EXPAND_OUTER}");
        let out = expand_env("${SPARROW_TEST_EXPAND_INNER}").unwrap();
        unset_var("SPARROW_TEST_EXPAND_INNER");
        unset_var("SPARROW_TEST_EXPAND_OUTER");
        assert_eq!(out, "${SPARROW_TEST_EXPAND_OUTER}");
    }

    #[test]
    fn example_toml_parses_with_env_expansion() {
        set_var("OPENROUTER_API_KEY", "sk-test-123");
        let result = Config::from_toml_str(EXAMPLE_TOML);
        unset_var("OPENROUTER_API_KEY");

        let config = result.expect("example TOML should parse");
        assert_eq!(config.listen, DEFAULT_LISTEN);
        assert_eq!(config.default_route, "openrouter");
        assert_eq!(config.request_timeout_secs, 300);
        assert_eq!(config.storage.path, "sparrow.db");
        assert_eq!(config.storage.retention_days, DEFAULT_RETENTION_DAYS);
        assert_eq!(config.upstream_proxy.url, "");
        assert_eq!(
            config.upstream_proxy.no_proxy,
            vec!["127.0.0.1", "localhost"]
        );

        let local = config.routes.get("local").expect("local route");
        assert_eq!(local.base_url, "http://127.0.0.1:3000/v1");
        assert_eq!(local.api_key, None);
        assert_eq!(
            local.models.get("qwen3").map(String::as_str),
            Some("qwen3-32b")
        );

        let openrouter = config.routes.get("openrouter").expect("openrouter route");
        assert_eq!(openrouter.base_url, "https://openrouter.ai/api/v1");
        assert_eq!(openrouter.api_key.as_deref(), Some("sk-test-123"));
        assert_eq!(
            openrouter.models.get("deepseek").map(String::as_str),
            Some("deepseek/deepseek-chat")
        );
    }

    #[test]
    fn omitted_sections_use_defaults() {
        let config = Config::from_toml_str(&minimal_toml("")).expect("defaults should apply");
        assert_eq!(config.listen, "127.0.0.1:9999");
        assert_eq!(config.request_timeout_secs, DEFAULT_REQUEST_TIMEOUT_SECS);
        assert_eq!(config.storage, StorageConfig::default());
        assert_eq!(config.storage.path, "sparrow.db");
        assert_eq!(config.storage.retention_days, 15);
        assert_eq!(config.upstream_proxy, UpstreamProxyConfig::default());
        assert_eq!(config.upstream_proxy.url, "");
        assert_eq!(
            config.upstream_proxy.no_proxy,
            vec!["127.0.0.1", "localhost"]
        );
    }

    #[test]
    fn omitted_default_route_defaults_to_openrouter() {
        let raw = r#"
[routes.openrouter]
base_url = "https://openrouter.ai/api/v1"
[routes.openrouter.models]
deepseek = "deepseek/deepseek-chat"
"#;
        let config = Config::from_toml_str(raw).expect("default_route should default");
        assert_eq!(config.default_route, DEFAULT_ROUTE);
        assert_eq!(config.default_route, "openrouter");
    }

    #[test]
    fn omitted_default_route_without_openrouter_route_is_validation_error() {
        // The default still has to name a configured route; without an
        // `openrouter` route this must fail loudly rather than silently.
        let raw = r#"
[routes.local]
base_url = "http://127.0.0.1:3000/v1"
"#;
        match Config::from_toml_str(raw).unwrap_err() {
            ConfigError::Validation(msg) => {
                assert!(msg.contains("openrouter"), "unexpected message: {msg}");
            }
            other => panic!("expected Validation, got {other:?}"),
        }
    }

    #[test]
    fn missing_default_route_is_validation_error() {
        let raw = r#"
default_route = "nope"

[routes.local]
base_url = "http://127.0.0.1:3000/v1"
"#;
        match Config::from_toml_str(raw).unwrap_err() {
            ConfigError::Validation(msg) => {
                assert!(msg.contains("nope"), "unexpected message: {msg}");
            }
            other => panic!("expected Validation, got {other:?}"),
        }
    }

    #[test]
    fn unknown_field_is_parse_error() {
        let raw = minimal_toml(
            r#"
[storage]
path = "sparrow.db"
retention_day = 7
"#,
        );
        match Config::from_toml_str(&raw).unwrap_err() {
            ConfigError::Parse(_) => {}
            other => panic!("expected Parse, got {other:?}"),
        }
    }

    #[test]
    fn validation_rejects_bad_values() {
        let empty_base_url = r#"
default_route = "local"

[routes.local]
base_url = ""
"#;
        assert!(matches!(
            Config::from_toml_str(empty_base_url),
            Err(ConfigError::Validation(_))
        ));

        let zero_retention = minimal_toml(
            r#"
[storage]
retention_days = 0
"#,
        );
        assert!(matches!(
            Config::from_toml_str(&zero_retention),
            Err(ConfigError::Validation(_))
        ));

        let zero_timeout = r#"
request_timeout_secs = 0
default_route = "local"

[routes.local]
base_url = "http://127.0.0.1:3000/v1"
"#;
        assert!(matches!(
            Config::from_toml_str(zero_timeout),
            Err(ConfigError::Validation(_))
        ));

        let bad_listen = r#"
listen = "not-an-address"
default_route = "local"

[routes.local]
base_url = "http://127.0.0.1:3000/v1"
"#;
        assert!(matches!(
            Config::from_toml_str(bad_listen),
            Err(ConfigError::Validation(_))
        ));
    }

    #[test]
    fn resolve_model_prefers_configured_route_prefix() {
        let config = Config::from_toml_str(
            r#"
default_route = "local"

[routes.local]
base_url = "http://127.0.0.1:3000/v1"
[routes.local.models]
qwen3 = "qwen3-32b"

[routes.openrouter]
base_url = "https://openrouter.ai/api/v1"
[routes.openrouter.models]
deepseek = "deepseek/deepseek-chat"
"#,
        )
        .unwrap();

        assert_eq!(
            config.resolve_model("openrouter/deepseek"),
            (
                "openrouter".to_string(),
                "deepseek/deepseek-chat".to_string()
            )
        );
        // Unmapped key under a configured route passes through unchanged.
        assert_eq!(
            config.resolve_model("openrouter/unknown-model"),
            ("openrouter".to_string(), "unknown-model".to_string())
        );
    }

    #[test]
    fn resolve_model_unknown_prefix_falls_back_to_default_route_alias() {
        // `weird/qwen3` does not name a configured route, so the whole incoming
        // string is looked up in the default route's alias map.
        let config = Config::from_toml_str(
            r#"
default_route = "local"

[routes.local]
base_url = "http://127.0.0.1:3000/v1"
[routes.local.models]
qwen3 = "qwen3-32b"
"weird/qwen3" = "qwen3-via-default"
"#,
        )
        .unwrap();

        assert_eq!(
            config.resolve_model("weird/qwen3"),
            ("local".to_string(), "qwen3-via-default".to_string())
        );
    }

    #[test]
    fn resolve_model_bare_model_uses_default_route_alias_and_passthrough() {
        let config = Config::from_toml_str(
            r#"
default_route = "local"

[routes.local]
base_url = "http://127.0.0.1:3000/v1"
[routes.local.models]
qwen3 = "qwen3-32b"

[routes.openrouter]
base_url = "https://openrouter.ai/api/v1"
"#,
        )
        .unwrap();

        assert_eq!(
            config.resolve_model("qwen3"),
            ("local".to_string(), "qwen3-32b".to_string())
        );
        // Bare model with no alias mapping is passed through untouched.
        assert_eq!(
            config.resolve_model("some-raw-model"),
            ("local".to_string(), "some-raw-model".to_string())
        );
    }

    #[test]
    fn cli_parse_defaults() {
        let cli = Cli::parse_from(["sparrow"]);
        assert_eq!(cli.config, PathBuf::from("sparrow.toml"));
        assert_eq!(cli.listen, None);
    }

    #[test]
    fn cli_override_of_listen_wins() {
        let mut config = Config::from_toml_str(&minimal_toml("")).unwrap();
        let cli = Cli::parse_from(["sparrow", "--listen", "0.0.0.0:9090"]);
        config.apply_cli_overrides(&cli);
        assert_eq!(config.listen, "0.0.0.0:9090");

        // Without `--listen` the file value is preserved.
        let mut untouched = Config::from_toml_str(&minimal_toml("")).unwrap();
        let cli = Cli::parse_from(["sparrow"]);
        untouched.apply_cli_overrides(&cli);
        assert_eq!(untouched.listen, "127.0.0.1:9999");
    }

    #[test]
    fn example_toml_constant_is_non_empty() {
        assert!(EXAMPLE_TOML.contains("default_route"));
        assert!(EXAMPLE_TOML.contains("${OPENROUTER_API_KEY}"));
    }
}
