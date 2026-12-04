//! Sparrow — high-concurrency LLM gateway.
//!
//! * [`config`] — TOML + `${ENV}` + CLI configuration.
//! * [`storage`] — hot/cold SQLite trace storage.
//! * [`parsers`] — protocol usage/token/cost extraction (JSON + SSE).
//! * [`upstream`] — upstream HTTP client, model rewrite, headers, `/v1/models`.
//! * [`proxy`] — axum router, pass-through proxying, tracing and events.
//! * [`admin`] — `/_ui` debug page and `/_api/*` admin endpoints.

pub mod admin;
pub mod config;
pub mod parsers;
pub mod proxy;
pub mod storage;
pub mod upstream;
