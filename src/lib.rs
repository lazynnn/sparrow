//! Sparrow — high-concurrency LLM gateway.
//!
//! * [`config`] — TOML + `${ENV}` + CLI configuration.
//! * [`storage`] — hot/cold SQLite trace storage.
//! * [`parsers`] — protocol usage/token/cost extraction (JSON + SSE).
//! * [`upstream`] — upstream HTTP client, model rewrite, headers, `/v1/models`.
//! * [`proxy`] — axum router, pass-through proxying, tracing and events.
//! * [`admin`] — `/_ui` debug page and `/_api/*` admin endpoints.
//! * [`json`] — fast, low-memory, untyped lazy JSON and JSONL structural reader.
//! * [`ui`] — optional (`gui` feature) reusable GPUI widgets for inspecting JSON/JSONL.

pub mod admin;
pub mod config;
pub mod json;
pub mod parsers;
pub mod proxy;
pub mod storage;
#[cfg(feature = "gui")]
pub mod ui;
pub mod upstream;
