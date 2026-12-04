//! Hot/cold SQLite trace storage with a dedicated background batch writer.
//!
//! Design highlights (see `DESIGN.md` §5):
//! - Hot `traces` table holds indexed metadata for fast queries.
//! - Cold `trace_bodies` table holds full, zstd-compressed headers/bodies.
//! - A dedicated OS thread owns the writer connection and consumes a bounded
//!   `tokio::sync::mpsc` channel, committing batches in single transactions so
//!   proxy handlers never block on the database.
//! - Queries open their own short-lived connection per call (rusqlite
//!   `Connection` is `Send` but not `Sync`), which is safe thanks to WAL mode.
//! - A periodic pruner enforces the retention window and relies on
//!   `ON DELETE CASCADE` to remove cold rows.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rusqlite::{params, params_from_iter, types::Value, Connection, OptionalExtension, Row};
use serde::{Deserialize, Serialize};
use thiserror::Error;
use tokio::sync::{mpsc, oneshot};
use tracing::{debug, error};

/// Current schema version stored in `PRAGMA user_version`.
const SCHEMA_VERSION: i64 = 1;
/// zstd compression level used for cold payloads.
const COMPRESSION_LEVEL: i32 = 3;
/// SQLite busy timeout for every connection.
const BUSY_TIMEOUT: Duration = Duration::from_millis(5_000);
/// Milliseconds in a day (retention math).
const MS_PER_DAY: i64 = 86_400_000;
/// Maximum time `Drop` waits for the writer to drain and exit.
const DROP_JOIN_TIMEOUT: Duration = Duration::from_secs(5);

/// Ordered list of the hot `traces` columns, shared by all read queries.
const HOT_COLUMNS: &str = "id, created_at, route_name, api_type, path, model, \
     status_code, outcome, error, is_stream, duration_ms, ttfb_ms, \
     prompt_tokens, completion_tokens, total_tokens, throughput_tps, cost";

// ---------------------------------------------------------------------------
// Errors
// ---------------------------------------------------------------------------

/// Errors produced by trace storage.
#[derive(Debug, Error)]
pub enum StorageError {
    /// I/O failure (filesystem, thread spawn, zstd framing).
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    /// SQLite failure.
    #[error("sqlite error: {0}")]
    Sqlite(#[from] rusqlite::Error),
    /// The bounded enqueue queue is full; the proxy must not block.
    #[error("trace queue full")]
    QueueFull,
    /// The storage writer is gone or shutting down.
    #[error("storage closed")]
    Closed,
    /// zstd (de)compression failure.
    #[error("zstd error: {0}")]
    Zstd(String),
    /// An unknown outcome string was encountered while reading the database.
    #[error("invalid outcome: {0}")]
    InvalidOutcome(String),
    /// A background task failed to join.
    #[error("background task join error: {0}")]
    Join(String),
}

// ---------------------------------------------------------------------------
// Outcome
// ---------------------------------------------------------------------------

/// Terminal outcome of a proxied request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    /// Request completed successfully.
    #[default]
    Ok,
    /// Upstream returned a 4xx/5xx response.
    UpstreamError,
    /// Request timed out.
    Timeout,
    /// Client disconnected / request cancelled.
    Cancelled,
    /// Connection, DNS or other proxy failure.
    ProxyError,
}

impl Outcome {
    /// Canonical lowercase string used in the database and JSON APIs.
    pub fn as_str(&self) -> &'static str {
        match self {
            Outcome::Ok => "ok",
            Outcome::UpstreamError => "upstream_error",
            Outcome::Timeout => "timeout",
            Outcome::Cancelled => "cancelled",
            Outcome::ProxyError => "proxy_error",
        }
    }

    /// Parse an outcome from its canonical string representation.
    #[allow(clippy::should_implement_trait)]
    pub fn from_str(value: &str) -> Result<Outcome, StorageError> {
        match value {
            "ok" => Ok(Outcome::Ok),
            "upstream_error" => Ok(Outcome::UpstreamError),
            "timeout" => Ok(Outcome::Timeout),
            "cancelled" => Ok(Outcome::Cancelled),
            "proxy_error" => Ok(Outcome::ProxyError),
            other => Err(StorageError::InvalidOutcome(other.to_string())),
        }
    }
}

impl std::fmt::Display for Outcome {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

// ---------------------------------------------------------------------------
// Records
// ---------------------------------------------------------------------------

/// A single trace to be persisted. The caller supplies `id` (UUID v4) and
/// `created_at` (Unix epoch milliseconds).
#[derive(Debug, Clone, Default)]
pub struct TraceRecord {
    /// Caller-supplied UUID (primary key).
    pub id: String,
    /// Creation time in Unix epoch milliseconds.
    pub created_at: i64,
    /// Route that handled the request.
    pub route_name: String,
    /// Derived API type (`chat_completions`, `responses`, ...).
    pub api_type: String,
    /// Request path.
    pub path: String,
    /// Resolved upstream model.
    pub model: String,
    /// Upstream HTTP status, when one was received.
    pub status_code: Option<i64>,
    /// Terminal outcome.
    pub outcome: Outcome,
    /// Error message, if any.
    pub error: Option<String>,
    /// Whether the response was streamed.
    pub is_stream: bool,
    /// Total request duration in milliseconds.
    pub duration_ms: f64,
    /// Time to first byte in milliseconds.
    pub ttfb_ms: Option<f64>,
    /// Prompt token count.
    pub prompt_tokens: i64,
    /// Completion token count.
    pub completion_tokens: i64,
    /// Total token count.
    pub total_tokens: i64,
    /// Output tokens per second.
    pub throughput_tps: f64,
    /// Upstream-reported cost.
    pub cost: f64,
    /// Raw request headers (stored compressed).
    pub request_headers: Option<Vec<u8>>,
    /// Raw response headers (stored compressed).
    pub response_headers: Option<Vec<u8>>,
    /// Raw request body (stored compressed, never truncated).
    pub request_body: Option<Vec<u8>>,
    /// Raw response body (stored compressed, never truncated).
    pub response_body: Option<Vec<u8>>,
}

impl TraceRecord {
    /// Convenience constructor: set the identity fields, default the rest.
    pub fn new(id: impl Into<String>, created_at: i64) -> Self {
        Self {
            id: id.into(),
            created_at,
            ..Self::default()
        }
    }
}

/// Hydrated hot metadata returned by list/detail queries.
#[derive(Debug, Clone, Serialize)]
pub struct TraceSummary {
    /// Trace UUID.
    pub id: String,
    /// Creation time in Unix epoch milliseconds.
    pub created_at: i64,
    /// Route that handled the request.
    pub route_name: String,
    /// Derived API type.
    pub api_type: String,
    /// Request path.
    pub path: String,
    /// Resolved upstream model.
    pub model: String,
    /// Upstream HTTP status.
    pub status_code: Option<i64>,
    /// Terminal outcome.
    pub outcome: Outcome,
    /// Error message.
    pub error: Option<String>,
    /// Whether the response was streamed.
    pub is_stream: bool,
    /// Total duration in milliseconds.
    pub duration_ms: f64,
    /// Time to first byte in milliseconds.
    pub ttfb_ms: Option<f64>,
    /// Prompt token count.
    pub prompt_tokens: i64,
    /// Completion token count.
    pub completion_tokens: i64,
    /// Total token count.
    pub total_tokens: i64,
    /// Output tokens per second.
    pub throughput_tps: f64,
    /// Upstream-reported cost.
    pub cost: f64,
}

/// A trace summary plus decompressed cold payloads.
#[derive(Debug, Clone, Serialize)]
pub struct TraceDetail {
    /// Hot metadata.
    pub summary: TraceSummary,
    /// Decompressed request headers.
    pub request_headers: Option<Vec<u8>>,
    /// Decompressed response headers.
    pub response_headers: Option<Vec<u8>>,
    /// Decompressed request body.
    pub request_body: Option<Vec<u8>>,
    /// Decompressed response body.
    pub response_body: Option<Vec<u8>>,
}

/// Simple aggregate statistics for `/_api/stats`.
#[derive(Debug, Clone, Serialize)]
pub struct StorageStats {
    /// Number of retained traces.
    pub total_traces: u64,
    /// Oldest retained `created_at`, if any.
    pub oldest_created_at: Option<i64>,
    /// Newest retained `created_at`, if any.
    pub newest_created_at: Option<i64>,
    /// Sum of `cost` across retained traces.
    pub total_cost: f64,
}

/// Exact-match filters for trace listing. Each field is optional; `None` (or
/// an empty string, which is canonicalized to `None`) means "no constraint".
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TraceFilter {
    /// Restrict to one route name.
    pub route_name: Option<String>,
    /// Restrict to one derived API type.
    pub api_type: Option<String>,
    /// Restrict to one resolved model.
    pub model: Option<String>,
    /// Restrict to one terminal outcome.
    pub outcome: Option<Outcome>,
}

// ---------------------------------------------------------------------------
// Options
// ---------------------------------------------------------------------------

/// Tunables for opening a [`TraceStore`].
#[derive(Debug, Clone)]
pub struct StorageOptions {
    /// SQLite database file path.
    pub path: PathBuf,
    /// Retention window in days. `0` disables pruning.
    pub retention_days: u32,
    /// Bounded enqueue channel capacity.
    pub channel_capacity: usize,
    /// Maximum records per write transaction.
    pub batch_size: usize,
    /// Maximum time between commits of a partial batch.
    pub flush_interval_ms: u64,
    /// Pruner cadence in seconds. `0` disables the background pruner.
    pub prune_interval_secs: u64,
}

impl Default for StorageOptions {
    fn default() -> Self {
        Self {
            path: PathBuf::from("sparrow.db"),
            retention_days: 15,
            channel_capacity: 4096,
            batch_size: 128,
            flush_interval_ms: 200,
            prune_interval_secs: 3600,
        }
    }
}

// ---------------------------------------------------------------------------
// zstd helpers
// ---------------------------------------------------------------------------

/// Compress bytes with zstd. Compression is effectively infallible for
/// in-memory slices; on the improbable error path an empty blob is returned
/// and the failure is logged (callers still see the trace, just without body).
pub fn compress(data: &[u8]) -> Vec<u8> {
    match zstd::bulk::compress(data, COMPRESSION_LEVEL) {
        Ok(compressed) => compressed,
        Err(err) => {
            error!(error = %err, "zstd compression failed");
            Vec::new()
        }
    }
}

/// Decompress a zstd blob previously produced by [`compress`].
pub fn decompress(data: &[u8]) -> Result<Vec<u8>, StorageError> {
    zstd::stream::decode_all(data).map_err(|err| StorageError::Zstd(err.to_string()))
}

// ---------------------------------------------------------------------------
// Store internals
// ---------------------------------------------------------------------------

/// Messages consumed by the dedicated writer thread.
enum WriterMsg {
    Record(Box<TraceRecord>),
    Flush(oneshot::Sender<Result<(), StorageError>>),
    Shutdown(oneshot::Sender<Result<(), StorageError>>),
}

/// Handle to the storage subsystem.
pub struct TraceStore {
    path: PathBuf,
    tx: mpsc::Sender<WriterMsg>,
    writer: Option<std::thread::JoinHandle<()>>,
    pruner: Option<tokio::task::JoinHandle<()>>,
    stop: Arc<AtomicBool>,
}

impl std::fmt::Debug for TraceStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TraceStore")
            .field("path", &self.path)
            .finish_non_exhaustive()
    }
}

impl std::ops::Drop for TraceStore {
    fn drop(&mut self) {
        // Best-effort graceful teardown: stop the pruner, close the writer
        // channel so the writer drains its queue and commits a final batch,
        // then join it with a bounded wait. This prevents silent record loss
        // when a caller forgets to call `shutdown()`.
        self.stop.store(true, Ordering::SeqCst);

        if let Some(handle) = self.pruner.take() {
            handle.abort();
        }

        if let Some(handle) = self.writer.take() {
            // Replace the live sender with one whose receiver is already gone,
            // then drop it so the writer sees `Disconnected` and drains.
            let (dead_tx, dead_rx) = mpsc::channel(1);
            drop(dead_rx);
            let live_tx = std::mem::replace(&mut self.tx, dead_tx);
            drop(live_tx);

            join_writer_bounded(handle, DROP_JOIN_TIMEOUT);
        }
    }
}

/// Wait up to `timeout` for the writer thread to finish, then detach if it is
/// still busy. Records already committed are safe; a slow disk must not hang
/// process teardown forever.
fn join_writer_bounded(handle: std::thread::JoinHandle<()>, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    while !handle.is_finished() {
        if Instant::now() >= deadline {
            tracing::warn!(
                ?timeout,
                "storage writer did not finish before drop timeout; detaching"
            );
            return;
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    let _ = handle.join();
}

impl TraceStore {
    /// Open (creating if necessary) a store with default options.
    pub async fn open(path: impl AsRef<Path>) -> Result<TraceStore, StorageError> {
        Self::open_with_options(StorageOptions {
            path: path.as_ref().to_path_buf(),
            ..StorageOptions::default()
        })
        .await
    }

    /// Open (creating if necessary) a store with explicit options.
    pub async fn open_with_options(opts: StorageOptions) -> Result<TraceStore, StorageError> {
        if let Some(parent) = opts.path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)?;
            }
        }

        // The writer connection is created here so schema/setup errors surface
        // synchronously, then moved onto the dedicated writer thread.
        let conn = open_conn(&opts.path)?;
        init_schema(&conn)?;

        let (tx, rx) = mpsc::channel(opts.channel_capacity.max(1));
        let batch_size = opts.batch_size.max(1);
        let flush_interval = Duration::from_millis(opts.flush_interval_ms);

        let writer = std::thread::Builder::new()
            .name("sparrow-storage-writer".to_string())
            .spawn(move || writer_loop(conn, rx, batch_size, flush_interval))?;

        let stop = Arc::new(AtomicBool::new(false));
        let pruner = if opts.prune_interval_secs == 0 {
            None
        } else {
            Some(spawn_pruner(
                opts.path.clone(),
                opts.retention_days,
                opts.prune_interval_secs,
                stop.clone(),
            ))
        };

        Ok(TraceStore {
            path: opts.path,
            tx,
            writer: Some(writer),
            pruner,
            stop,
        })
    }

    /// Non-blocking enqueue; returns [`StorageError::QueueFull`] when saturated.
    pub fn enqueue(&self, rec: TraceRecord) -> Result<(), StorageError> {
        match self.tx.try_send(WriterMsg::Record(Box::new(rec))) {
            Ok(()) => Ok(()),
            Err(mpsc::error::TrySendError::Full(_)) => Err(StorageError::QueueFull),
            Err(mpsc::error::TrySendError::Closed(_)) => Err(StorageError::Closed),
        }
    }

    /// Enqueue, awaiting channel capacity instead of failing.
    pub async fn enqueue_wait(&self, rec: TraceRecord) -> Result<(), StorageError> {
        self.tx
            .send(WriterMsg::Record(Box::new(rec)))
            .await
            .map_err(|_| StorageError::Closed)
    }

    /// Flush all currently queued records and wait for the commit to complete.
    pub async fn flush(&self) -> Result<(), StorageError> {
        let (ack_tx, ack_rx) = oneshot::channel();
        self.tx
            .send(WriterMsg::Flush(ack_tx))
            .await
            .map_err(|_| StorageError::Closed)?;
        match ack_rx.await {
            Ok(result) => result,
            Err(_) => Err(StorageError::Closed),
        }
    }

    /// Delete traces older than `retention_days` and return the row count.
    ///
    /// `0` is treated as "delete nothing" so a misconfiguration can never
    /// wipe the store. Cold rows are removed via `ON DELETE CASCADE`.
    pub async fn prune_now(&self, retention_days: u32) -> Result<u64, StorageError> {
        let path = self.path.clone();
        tokio::task::spawn_blocking(move || {
            let conn = open_conn(&path)?;
            prune_conn(&conn, retention_days)
        })
        .await
        .map_err(join_error)?
    }

    /// Path of the backing SQLite file.
    pub fn db_path(&self) -> &Path {
        &self.path
    }

    /// Fetch one trace with decompressed cold payloads.
    pub async fn get_trace(&self, id: &str) -> Result<Option<TraceDetail>, StorageError> {
        let path = self.path.clone();
        let id = id.to_string();
        tokio::task::spawn_blocking(move || get_trace_blocking(&path, &id))
            .await
            .map_err(join_error)?
    }

    /// List the newest traces first (hot columns only).
    pub async fn list_traces(&self, limit: usize) -> Result<Vec<TraceSummary>, StorageError> {
        let path = self.path.clone();
        tokio::task::spawn_blocking(move || list_traces_blocking(&path, limit))
            .await
            .map_err(join_error)?
    }

    /// Count retained traces.
    pub async fn count(&self) -> Result<u64, StorageError> {
        let path = self.path.clone();
        tokio::task::spawn_blocking(move || {
            let conn = open_conn(&path)?;
            let count: i64 = conn.query_row("SELECT COUNT(*) FROM traces", [], |row| row.get(0))?;
            Ok(count as u64)
        })
        .await
        .map_err(join_error)?
    }

    /// List traces matching all provided filters, newest first.
    ///
    /// Ordering is `created_at DESC, id DESC` for deterministic ties.
    /// `limit == 0` returns no rows; `offset` is a plain SQL OFFSET.
    pub async fn list_traces_filtered(
        &self,
        filter: &TraceFilter,
        limit: u32,
        offset: u32,
    ) -> Result<Vec<TraceSummary>, StorageError> {
        let path = self.path.clone();
        let filter = filter.clone();
        tokio::task::spawn_blocking(move || {
            list_traces_filtered_blocking(&path, &filter, limit, offset)
        })
        .await
        .map_err(join_error)?
    }

    /// Count traces matching all provided filters (same semantics as
    /// [`TraceStore::list_traces_filtered`]).
    pub async fn count_filtered(&self, filter: &TraceFilter) -> Result<u64, StorageError> {
        let path = self.path.clone();
        let filter = filter.clone();
        tokio::task::spawn_blocking(move || count_filtered_blocking(&path, &filter))
            .await
            .map_err(join_error)?
    }

    /// Delete every trace (cold bodies cascade) and return the deleted count.
    ///
    /// Runs on its own connection with the standard busy timeout, so it is
    /// safe alongside the background writer/pruner. The DELETE is committed
    /// before this call returns; it is idempotent (0 on an empty store).
    pub async fn delete_all(&self) -> Result<u64, StorageError> {
        let path = self.path.clone();
        tokio::task::spawn_blocking(move || {
            let conn = open_conn(&path)?;
            // `foreign_keys = ON` (set by `open_conn`) cascades to trace_bodies.
            let deleted = conn.execute("DELETE FROM traces", [])?;
            Ok(deleted as u64)
        })
        .await
        .map_err(join_error)?
    }

    /// Aggregate statistics over retained traces.
    pub async fn stats(&self) -> Result<StorageStats, StorageError> {
        let path = self.path.clone();
        tokio::task::spawn_blocking(move || stats_blocking(&path))
            .await
            .map_err(join_error)?
    }

    /// Flush pending records, stop background tasks and join the writer.
    pub async fn shutdown(mut self) -> Result<(), StorageError> {
        self.stop.store(true, Ordering::SeqCst);

        let mut first_error = None;
        let (ack_tx, ack_rx) = oneshot::channel();
        if self.tx.send(WriterMsg::Shutdown(ack_tx)).await.is_err() {
            first_error = Some(StorageError::Closed);
        } else {
            match ack_rx.await {
                Ok(Ok(())) => {}
                Ok(Err(err)) => first_error = Some(err),
                Err(_) => first_error = Some(StorageError::Closed),
            }
        }

        if let Some(handle) = self.writer.take() {
            if let Err(err) = tokio::task::spawn_blocking(move || handle.join())
                .await
                .map_err(join_error)?
            {
                if first_error.is_none() {
                    first_error = Some(StorageError::Join(format!(
                        "storage writer thread panicked: {err:?}"
                    )));
                }
            }
        }

        if let Some(handle) = self.pruner.take() {
            handle.abort();
            let _ = handle.await;
        }

        match first_error {
            Some(err) => Err(err),
            None => Ok(()),
        }
    }
}

// ---------------------------------------------------------------------------
// Connection / schema setup
// ---------------------------------------------------------------------------

fn open_conn(path: &Path) -> Result<Connection, StorageError> {
    let conn = Connection::open(path)?;
    configure_conn(&conn)?;
    Ok(conn)
}

fn configure_conn(conn: &Connection) -> Result<(), StorageError> {
    conn.busy_timeout(BUSY_TIMEOUT)?;
    conn.pragma_update(None, "journal_mode", "WAL")?;
    conn.pragma_update(None, "synchronous", "NORMAL")?;
    // `foreign_keys` is per-connection; enable it everywhere so cascades fire.
    conn.pragma_update(None, "foreign_keys", true)?;
    Ok(())
}

fn init_schema(conn: &Connection) -> Result<(), StorageError> {
    conn.execute_batch(&format!(
        "CREATE TABLE IF NOT EXISTS traces (
             id                TEXT PRIMARY KEY,
             created_at        INTEGER NOT NULL,
             route_name        TEXT NOT NULL,
             api_type          TEXT NOT NULL,
             path              TEXT NOT NULL,
             model             TEXT NOT NULL,
             status_code       INTEGER,
             outcome           TEXT NOT NULL,
             error             TEXT,
             is_stream         INTEGER NOT NULL,
             duration_ms       REAL NOT NULL,
             ttfb_ms           REAL,
             prompt_tokens     INTEGER NOT NULL DEFAULT 0,
             completion_tokens INTEGER NOT NULL DEFAULT 0,
             total_tokens      INTEGER NOT NULL DEFAULT 0,
             throughput_tps    REAL NOT NULL DEFAULT 0,
             cost              REAL NOT NULL DEFAULT 0
         );

         CREATE TABLE IF NOT EXISTS trace_bodies (
             trace_id               TEXT PRIMARY KEY
                                    REFERENCES traces(id) ON DELETE CASCADE,
             request_headers_zstd   BLOB,
             response_headers_zstd  BLOB,
             request_body_zstd      BLOB,
             response_body_zstd     BLOB
         );

         CREATE INDEX IF NOT EXISTS idx_traces_created_at ON traces(created_at);
         CREATE INDEX IF NOT EXISTS idx_traces_route_name ON traces(route_name);
         CREATE INDEX IF NOT EXISTS idx_traces_api_type   ON traces(api_type);
         CREATE INDEX IF NOT EXISTS idx_traces_model      ON traces(model);
         CREATE INDEX IF NOT EXISTS idx_traces_outcome    ON traces(outcome);

         PRAGMA user_version = {SCHEMA_VERSION};"
    ))?;
    Ok(())
}

fn join_error(err: tokio::task::JoinError) -> StorageError {
    StorageError::Join(err.to_string())
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as i64)
        .unwrap_or(0)
}

// ---------------------------------------------------------------------------
// Writer thread
// ---------------------------------------------------------------------------

const HOT_INSERT: &str = "INSERT INTO traces (
     id, created_at, route_name, api_type, path, model,
     status_code, outcome, error, is_stream, duration_ms, ttfb_ms,
     prompt_tokens, completion_tokens, total_tokens, throughput_tps, cost
 ) VALUES (
     ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17
 )";

const COLD_INSERT: &str = "INSERT INTO trace_bodies (
     trace_id, request_headers_zstd, response_headers_zstd,
     request_body_zstd, response_body_zstd
 ) VALUES (?1, ?2, ?3, ?4, ?5)";

/// Dedicated writer thread body. Runs until the channel closes or a
/// `Shutdown` message arrives, always committing the final batch.
fn writer_loop(
    mut conn: Connection,
    mut rx: mpsc::Receiver<WriterMsg>,
    batch_size: usize,
    flush_interval: Duration,
) {
    let mut batch: Vec<TraceRecord> = Vec::with_capacity(batch_size);

    loop {
        let Some(msg) = rx.blocking_recv() else {
            // Sender dropped (including store drop): drain what we have.
            commit_or_log(&mut conn, &mut batch);
            return;
        };

        match msg {
            WriterMsg::Record(rec) => {
                batch.push(*rec);
                let started = Instant::now();

                // Drain until the batch is full, a control message arrives,
                // the flush interval elapses, or the channel closes.
                loop {
                    if batch.len() >= batch_size {
                        commit_or_log(&mut conn, &mut batch);
                        break;
                    }

                    match rx.try_recv() {
                        Ok(WriterMsg::Record(rec)) => batch.push(*rec),
                        Ok(WriterMsg::Flush(ack)) => {
                            let result = commit(&mut conn, &mut batch);
                            let _ = ack.send(result);
                            break;
                        }
                        Ok(WriterMsg::Shutdown(ack)) => {
                            let result = commit(&mut conn, &mut batch);
                            let _ = ack.send(result);
                            return;
                        }
                        Err(mpsc::error::TryRecvError::Empty) => {
                            let elapsed = started.elapsed();
                            if elapsed >= flush_interval {
                                commit_or_log(&mut conn, &mut batch);
                                break;
                            }
                            let remaining = flush_interval - elapsed;
                            std::thread::sleep(remaining.min(Duration::from_millis(5)));
                        }
                        Err(mpsc::error::TryRecvError::Disconnected) => {
                            commit_or_log(&mut conn, &mut batch);
                            return;
                        }
                    }
                }
            }
            WriterMsg::Flush(ack) => {
                let _ = ack.send(Ok(()));
            }
            WriterMsg::Shutdown(ack) => {
                let _ = ack.send(Ok(()));
                return;
            }
        }
    }
}

fn commit_or_log(conn: &mut Connection, batch: &mut Vec<TraceRecord>) {
    if let Err(err) = commit(conn, batch) {
        error!(error = %err, "storage batch commit failed; batch dropped");
    }
}

/// Commit one batch in a single transaction. The batch is always cleared
/// afterwards (on error, to avoid unbounded retry memory).
fn commit(conn: &mut Connection, batch: &mut Vec<TraceRecord>) -> Result<(), StorageError> {
    if batch.is_empty() {
        return Ok(());
    }
    let result = write_batch(conn, batch);
    batch.clear();
    result
}

fn write_batch(conn: &mut Connection, batch: &[TraceRecord]) -> Result<(), StorageError> {
    let tx = conn.transaction()?;
    {
        let mut hot = tx.prepare_cached(HOT_INSERT)?;
        let mut cold = tx.prepare_cached(COLD_INSERT)?;

        for rec in batch {
            hot.execute(params![
                rec.id,
                rec.created_at,
                rec.route_name,
                rec.api_type,
                rec.path,
                rec.model,
                rec.status_code,
                rec.outcome.as_str(),
                rec.error,
                rec.is_stream,
                rec.duration_ms,
                rec.ttfb_ms,
                rec.prompt_tokens,
                rec.completion_tokens,
                rec.total_tokens,
                rec.throughput_tps,
                rec.cost,
            ])?;

            let request_headers = rec.request_headers.as_deref().map(compress);
            let response_headers = rec.response_headers.as_deref().map(compress);
            let request_body = rec.request_body.as_deref().map(compress);
            let response_body = rec.response_body.as_deref().map(compress);

            cold.execute(params![
                rec.id,
                request_headers,
                response_headers,
                request_body,
                response_body,
            ])?;
        }
    }
    tx.commit()?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Pruner
// ---------------------------------------------------------------------------

fn spawn_pruner(
    path: PathBuf,
    retention_days: u32,
    interval_secs: u64,
    stop: Arc<AtomicBool>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let period = Duration::from_secs(interval_secs.max(1));
        // First tick after one full period, never immediately, so freshly
        // opened stores do not race their first writes against a prune.
        let start = tokio::time::Instant::now() + period;
        let mut interval = tokio::time::interval_at(start, period);

        loop {
            interval.tick().await;
            if stop.load(Ordering::SeqCst) {
                break;
            }
            if retention_days == 0 {
                continue;
            }

            let prune_path = path.clone();
            let result = tokio::task::spawn_blocking(move || {
                let conn = open_conn(&prune_path)?;
                prune_conn(&conn, retention_days)
            })
            .await;

            match result {
                Ok(Ok(0)) => {}
                Ok(Ok(deleted)) => debug!(deleted, "pruned expired traces"),
                Ok(Err(err)) => tracing::warn!(error = %err, "trace pruner failed"),
                Err(err) => tracing::warn!(error = %err, "trace pruner task failed"),
            }
        }
    })
}

/// Delete rows older than the retention window. `retention_days == 0` is a
/// no-op so a zero value can never erase the database.
fn prune_conn(conn: &Connection, retention_days: u32) -> Result<u64, StorageError> {
    if retention_days == 0 {
        return Ok(0);
    }
    let cutoff = now_ms() - i64::from(retention_days) * MS_PER_DAY;
    let deleted = conn.execute("DELETE FROM traces WHERE created_at < ?1", params![cutoff])?;
    Ok(deleted as u64)
}

// ---------------------------------------------------------------------------
// Read paths (each call opens its own short-lived connection)
// ---------------------------------------------------------------------------

/// Intermediate row with the outcome still stored as text, converted after the
/// rusqlite closure (which can only return `rusqlite::Error`).
struct SummaryRaw {
    id: String,
    created_at: i64,
    route_name: String,
    api_type: String,
    path: String,
    model: String,
    status_code: Option<i64>,
    outcome: String,
    error: Option<String>,
    is_stream: i64,
    duration_ms: f64,
    ttfb_ms: Option<f64>,
    prompt_tokens: i64,
    completion_tokens: i64,
    total_tokens: i64,
    throughput_tps: f64,
    cost: f64,
}

impl SummaryRaw {
    fn into_summary(self) -> Result<TraceSummary, StorageError> {
        Ok(TraceSummary {
            id: self.id,
            created_at: self.created_at,
            route_name: self.route_name,
            api_type: self.api_type,
            path: self.path,
            model: self.model,
            status_code: self.status_code,
            outcome: Outcome::from_str(&self.outcome)?,
            error: self.error,
            is_stream: self.is_stream != 0,
            duration_ms: self.duration_ms,
            ttfb_ms: self.ttfb_ms,
            prompt_tokens: self.prompt_tokens,
            completion_tokens: self.completion_tokens,
            total_tokens: self.total_tokens,
            throughput_tps: self.throughput_tps,
            cost: self.cost,
        })
    }
}

fn map_summary_raw(row: &Row<'_>) -> rusqlite::Result<SummaryRaw> {
    Ok(SummaryRaw {
        id: row.get(0)?,
        created_at: row.get(1)?,
        route_name: row.get(2)?,
        api_type: row.get(3)?,
        path: row.get(4)?,
        model: row.get(5)?,
        status_code: row.get(6)?,
        outcome: row.get(7)?,
        error: row.get(8)?,
        is_stream: row.get(9)?,
        duration_ms: row.get(10)?,
        ttfb_ms: row.get(11)?,
        prompt_tokens: row.get(12)?,
        completion_tokens: row.get(13)?,
        total_tokens: row.get(14)?,
        throughput_tps: row.get(15)?,
        cost: row.get(16)?,
    })
}

fn get_trace_blocking(path: &Path, id: &str) -> Result<Option<TraceDetail>, StorageError> {
    let conn = open_conn(path)?;

    let summary = {
        let sql = format!("SELECT {HOT_COLUMNS} FROM traces WHERE id = ?1");
        let mut stmt = conn.prepare(&sql)?;
        let raw = stmt
            .query_row([id], map_summary_raw)
            .optional()?
            .map(SummaryRaw::into_summary)
            .transpose()?;
        match raw {
            Some(summary) => summary,
            None => return Ok(None),
        }
    };

    let bodies = conn
        .query_row(
            "SELECT request_headers_zstd, response_headers_zstd, \
                    request_body_zstd, response_body_zstd \
             FROM trace_bodies WHERE trace_id = ?1",
            [id],
            |row| {
                Ok((
                    row.get::<_, Option<Vec<u8>>>(0)?,
                    row.get::<_, Option<Vec<u8>>>(1)?,
                    row.get::<_, Option<Vec<u8>>>(2)?,
                    row.get::<_, Option<Vec<u8>>>(3)?,
                ))
            },
        )
        .optional()?
        .unwrap_or((None, None, None, None));

    let (request_headers, response_headers, request_body, response_body) = bodies;
    Ok(Some(TraceDetail {
        summary,
        request_headers: request_headers.map(|b| decompress(&b)).transpose()?,
        response_headers: response_headers.map(|b| decompress(&b)).transpose()?,
        request_body: request_body.map(|b| decompress(&b)).transpose()?,
        response_body: response_body.map(|b| decompress(&b)).transpose()?,
    }))
}

fn list_traces_blocking(path: &Path, limit: usize) -> Result<Vec<TraceSummary>, StorageError> {
    let conn = open_conn(path)?;
    let sql = format!(
        "SELECT {HOT_COLUMNS} FROM traces \
         ORDER BY created_at DESC, rowid DESC LIMIT ?1"
    );
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map([limit as i64], map_summary_raw)?;

    let mut summaries = Vec::new();
    for row in rows {
        summaries.push(row?.into_summary()?);
    }
    Ok(summaries)
}

fn list_traces_filtered_blocking(
    path: &Path,
    filter: &TraceFilter,
    limit: u32,
    offset: u32,
) -> Result<Vec<TraceSummary>, StorageError> {
    let conn = open_conn(path)?;
    let (where_sql, mut values) = build_filter(filter);
    let sql = format!(
        "SELECT {HOT_COLUMNS} FROM traces{where_sql} \
         ORDER BY created_at DESC, id DESC LIMIT ?{} OFFSET ?{}",
        values.len() + 1,
        values.len() + 2
    );
    values.push(Value::Integer(i64::from(limit)));
    values.push(Value::Integer(i64::from(offset)));

    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map(params_from_iter(values.iter()), map_summary_raw)?;

    let mut summaries = Vec::new();
    for row in rows {
        summaries.push(row?.into_summary()?);
    }
    Ok(summaries)
}

fn count_filtered_blocking(path: &Path, filter: &TraceFilter) -> Result<u64, StorageError> {
    let conn = open_conn(path)?;
    let (where_sql, values) = build_filter(filter);
    let sql = format!("SELECT COUNT(*) FROM traces{where_sql}");
    let count: i64 = conn.query_row(&sql, params_from_iter(values.iter()), |row| row.get(0))?;
    Ok(count as u64)
}

/// Build the shared `WHERE` clause for filtered list/count queries. Values are
/// always bound as parameters; empty strings are canonicalized to `None`.
fn build_filter(filter: &TraceFilter) -> (String, Vec<Value>) {
    let mut clauses: Vec<String> = Vec::new();
    let mut values: Vec<Value> = Vec::new();

    {
        let mut push_text = |column: &str, value: Option<&str>| {
            if let Some(value) = value {
                values.push(Value::Text(value.to_string()));
                clauses.push(format!("{column} = ?{}", values.len()));
            }
        };
        push_text("route_name", non_empty(filter.route_name.as_deref()));
        push_text("api_type", non_empty(filter.api_type.as_deref()));
        push_text("model", non_empty(filter.model.as_deref()));
    }

    if let Some(outcome) = filter.outcome {
        values.push(Value::Text(outcome.as_str().to_string()));
        clauses.push(format!("outcome = ?{}", values.len()));
    }

    let where_sql = if clauses.is_empty() {
        String::new()
    } else {
        format!(" WHERE {}", clauses.join(" AND "))
    };
    (where_sql, values)
}

fn non_empty(value: Option<&str>) -> Option<&str> {
    value.filter(|text| !text.is_empty())
}

fn stats_blocking(path: &Path) -> Result<StorageStats, StorageError> {
    let conn = open_conn(path)?;
    let (total, oldest, newest, total_cost) = conn.query_row(
        "SELECT COUNT(*), MIN(created_at), MAX(created_at), \
                COALESCE(SUM(cost), 0.0) \
         FROM traces",
        [],
        |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, Option<i64>>(1)?,
                row.get::<_, Option<i64>>(2)?,
                row.get::<_, f64>(3)?,
            ))
        },
    )?;

    Ok(StorageStats {
        total_traces: total as u64,
        oldest_created_at: oldest,
        newest_created_at: newest,
        total_cost,
    })
}

// ---------------------------------------------------------------------------
// Test-only raw access helpers
// ---------------------------------------------------------------------------

#[cfg(test)]
fn raw_request_body(path: &Path, id: &str) -> Option<Vec<u8>> {
    let conn = open_conn(path).ok()?;
    conn.query_row(
        "SELECT request_body_zstd FROM trace_bodies WHERE trace_id = ?1",
        [id],
        |row| row.get::<_, Option<Vec<u8>>>(0),
    )
    .optional()
    .ok()
    .flatten()
    .flatten()
}

#[cfg(test)]
fn body_row_count(path: &Path) -> i64 {
    let conn = open_conn(path).expect("open connection");
    conn.query_row("SELECT COUNT(*) FROM trace_bodies", [], |row| row.get(0))
        .expect("count trace_bodies")
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    fn sample_record(id: &str, created_at: i64) -> TraceRecord {
        TraceRecord {
            id: id.to_string(),
            created_at,
            route_name: "openrouter".to_string(),
            api_type: "chat_completions".to_string(),
            path: "/v1/chat/completions".to_string(),
            model: "deepseek/deepseek-chat".to_string(),
            status_code: Some(200),
            outcome: Outcome::Ok,
            error: None,
            is_stream: true,
            duration_ms: 1234.5,
            ttfb_ms: Some(120.0),
            prompt_tokens: 11,
            completion_tokens: 22,
            total_tokens: 33,
            throughput_tps: 17.8,
            cost: 0.25,
            request_headers: Some(b"content-type: application/json\r\n".to_vec()),
            response_headers: Some(b"content-type: text/event-stream\r\n".to_vec()),
            request_body: Some(b"{\"model\":\"deepseek\"}".to_vec()),
            response_body: Some(b"data: {}\n\n".to_vec()),
        }
    }

    #[tokio::test]
    async fn schema_creation() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("schema.db");
        let store = TraceStore::open(&path).await.unwrap();

        let conn = open_conn(store.db_path()).unwrap();
        let journal_mode: String = conn
            .query_row("PRAGMA journal_mode", [], |row| row.get(0))
            .unwrap();
        assert_eq!(journal_mode.to_lowercase(), "wal");

        let foreign_keys: i64 = conn
            .query_row("PRAGMA foreign_keys", [], |row| row.get(0))
            .unwrap();
        assert_eq!(foreign_keys, 1);

        let user_version: i64 = conn
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .unwrap();
        assert_eq!(user_version, SCHEMA_VERSION);

        let tables: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master \
                 WHERE type = 'table' AND name IN ('traces', 'trace_bodies')",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(tables, 2);

        let created_at_index: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master \
                 WHERE type = 'index' AND sql LIKE '%traces(created_at)%'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(created_at_index, 1);

        drop(conn);
        store.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn roundtrip_and_ordering() {
        let dir = tempdir().unwrap();
        let store = TraceStore::open(dir.path().join("roundtrip.db"))
            .await
            .unwrap();

        let base = 1_700_000_000_000_i64;

        // Record 0: binary body containing NUL bytes and a ~256 KiB payload.
        let mut big = vec![0u8; 256 * 1024];
        for (i, byte) in big.iter_mut().enumerate() {
            *byte = ((i * 31) % 251) as u8;
        }
        big[0] = 0x00;
        big[1] = 0xFF;
        let mut rec0 = sample_record("id-0", base);
        rec0.request_body = Some(big.clone());
        rec0.response_body = Some(vec![0, 0, 1, 0, 2, 0]);

        let mut rec1 = sample_record("id-1", base + 1_000);
        rec1.request_headers = None;
        rec1.request_body = None;
        rec1.response_headers = Some(vec![0x00, 0x01, 0x02, 0x00]);

        let mut rec2 = sample_record("id-2", base + 2_000);
        rec2.response_body = None;
        rec2.outcome = Outcome::UpstreamError;
        rec2.status_code = Some(502);
        rec2.error = Some("bad gateway".to_string());
        rec2.cost = 1.0;

        store.enqueue_wait(rec0).await.unwrap();
        store.enqueue_wait(rec1).await.unwrap();
        store.enqueue_wait(rec2).await.unwrap();
        store.flush().await.unwrap();

        assert_eq!(store.count().await.unwrap(), 3);

        let detail0 = store.get_trace("id-0").await.unwrap().unwrap();
        assert_eq!(detail0.request_body.as_deref(), Some(big.as_slice()));
        assert_eq!(
            detail0.response_body.as_deref(),
            Some(&[0u8, 0, 1, 0, 2, 0][..])
        );
        assert_eq!(
            detail0.request_headers.as_deref(),
            Some(&b"content-type: application/json\r\n"[..])
        );

        let detail1 = store.get_trace("id-1").await.unwrap().unwrap();
        assert!(detail1.request_headers.is_none());
        assert!(detail1.request_body.is_none());
        assert_eq!(
            detail1.response_headers.as_deref(),
            Some(&[0x00u8, 0x01, 0x02, 0x00][..])
        );

        let detail2 = store.get_trace("id-2").await.unwrap().unwrap();
        assert_eq!(detail2.summary.outcome, Outcome::UpstreamError);
        assert_eq!(detail2.summary.status_code, Some(502));
        assert_eq!(detail2.summary.error.as_deref(), Some("bad gateway"));
        assert!(detail2.response_body.is_none());

        assert!(store.get_trace("missing").await.unwrap().is_none());

        let listed = store.list_traces(10).await.unwrap();
        let ids: Vec<&str> = listed.iter().map(|s| s.id.as_str()).collect();
        assert_eq!(ids, vec!["id-2", "id-1", "id-0"]);

        let stats = store.stats().await.unwrap();
        assert_eq!(stats.total_traces, 3);
        assert_eq!(stats.oldest_created_at, Some(base));
        assert_eq!(stats.newest_created_at, Some(base + 2_000));
        assert_eq!(stats.total_cost, 0.25 + 0.25 + 1.0);

        store.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn pruning_cascades_but_keeps_fresh_rows() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("prune.db");
        let store = TraceStore::open(&path).await.unwrap();

        let mut fresh = sample_record("fresh", now_ms());
        fresh.request_body = Some(b"fresh body".to_vec());
        store.enqueue_wait(fresh).await.unwrap();
        store.flush().await.unwrap();

        // Fresh rows survive a 15-day prune.
        assert_eq!(store.prune_now(15).await.unwrap(), 0);
        assert!(store.get_trace("fresh").await.unwrap().is_some());

        // A 16-day-old row and its cold body are removed.
        let old_id = "old";
        let old = TraceRecord {
            id: old_id.to_string(),
            created_at: now_ms() - 16 * MS_PER_DAY,
            route_name: "openrouter".to_string(),
            api_type: "chat_completions".to_string(),
            path: "/v1/chat/completions".to_string(),
            model: "deepseek/deepseek-chat".to_string(),
            outcome: Outcome::Ok,
            request_body: Some(b"old body".to_vec()),
            ..TraceRecord::default()
        };
        store.enqueue_wait(old).await.unwrap();
        store.flush().await.unwrap();

        assert_eq!(store.prune_now(15).await.unwrap(), 1);
        assert!(store.get_trace(old_id).await.unwrap().is_none());
        assert!(raw_request_body(&path, old_id).is_none());
        assert!(raw_request_body(&path, "fresh").is_some());
        assert_eq!(body_row_count(&path), 1);

        // Retention 0 is a documented no-op, never an erase-all.
        assert_eq!(store.prune_now(0).await.unwrap(), 0);
        assert_eq!(store.count().await.unwrap(), 1);

        store.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn queue_full_is_reported_without_panicking() {
        let dir = tempdir().unwrap();
        let opts = StorageOptions {
            path: dir.path().join("queue.db"),
            channel_capacity: 1,
            batch_size: 1,
            flush_interval_ms: 0,
            prune_interval_secs: 0,
            ..StorageOptions::default()
        };
        let store = TraceStore::open_with_options(opts).await.unwrap();

        // Occupy the writer with a large, poorly compressible body so the
        // capacity-1 channel deterministically fills while it is busy.
        let mut big = vec![0u8; 4 * 1024 * 1024];
        let mut x: u32 = 0x1234_5678;
        for byte in big.iter_mut() {
            x = x.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            *byte = (x >> 24) as u8;
        }
        let mut slow = TraceRecord::new("slow", now_ms());
        slow.request_body = Some(big);
        store.enqueue(slow).unwrap();

        let mut saw_full = false;
        for i in 0..10_000 {
            match store.enqueue(TraceRecord::new(format!("fast-{i}"), now_ms())) {
                Ok(()) => {}
                Err(StorageError::QueueFull) => {
                    saw_full = true;
                    break;
                }
                Err(err) => panic!("unexpected enqueue error: {err}"),
            }
        }
        assert!(saw_full, "queue never reported full");

        store.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn large_batch_flushes_completely() {
        let dir = tempdir().unwrap();
        let store = TraceStore::open(dir.path().join("batch.db")).await.unwrap();

        for i in 0..200 {
            store
                .enqueue_wait(TraceRecord::new(format!("batch-{i}"), now_ms()))
                .await
                .unwrap();
        }
        store.flush().await.unwrap();
        assert_eq!(store.count().await.unwrap(), 200);

        store.shutdown().await.unwrap();
    }

    #[test]
    fn compression_roundtrip_including_empty() {
        for payload in [
            Vec::new(),
            b"hello".to_vec(),
            vec![0u8; 1024],
            (0..4096u32).map(|i| (i % 256) as u8).collect(),
        ] {
            let compressed = compress(&payload);
            let restored = decompress(&compressed).unwrap();
            assert_eq!(restored, payload);
        }

        assert!(decompress(b"definitely not zstd").is_err());
    }

    #[tokio::test]
    async fn concurrent_enqueues_are_all_persisted() {
        let dir = tempdir().unwrap();
        let store = Arc::new(
            TraceStore::open(dir.path().join("concurrent.db"))
                .await
                .unwrap(),
        );

        let mut handles = Vec::new();
        for worker in 0..4 {
            let store = Arc::clone(&store);
            handles.push(tokio::spawn(async move {
                for i in 0..100 {
                    store
                        .enqueue_wait(TraceRecord::new(format!("worker-{worker}-{i}"), now_ms()))
                        .await
                        .unwrap();
                }
            }));
        }
        for handle in handles {
            handle.await.unwrap();
        }

        store.flush().await.unwrap();
        assert_eq!(store.count().await.unwrap(), 400);

        let store = Arc::try_unwrap(store).map_err(|_| ()).unwrap();
        store.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn drop_without_shutdown_flushes_queued_records() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("drop.db");
        {
            let store = TraceStore::open(&path).await.unwrap();
            for i in 0..500 {
                let mut rec = TraceRecord::new(format!("drop-{i}"), now_ms());
                rec.request_body = Some(vec![0u8; 1024]);
                store.enqueue(rec).unwrap();
            }
            // Drop without shutdown: the channel close must drain + commit.
            drop(store);
        }

        let conn = open_conn(&path).unwrap();
        let count: i64 = conn
            .query_row("SELECT COUNT(*) FROM traces", [], |row| row.get(0))
            .unwrap();
        assert_eq!(count, 500);
        let bodies: i64 = conn
            .query_row("SELECT COUNT(*) FROM trace_bodies", [], |row| row.get(0))
            .unwrap();
        assert_eq!(bodies, 500);
    }

    #[tokio::test]
    async fn shutdown_persists_pending_records() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("shutdown.db");
        let store = TraceStore::open(&path).await.unwrap();

        store
            .enqueue(TraceRecord::new("pending", now_ms()))
            .unwrap();
        // No explicit flush: shutdown must flush everything.
        store.shutdown().await.unwrap();

        let conn = open_conn(&path).unwrap();
        let count: i64 = conn
            .query_row("SELECT COUNT(*) FROM traces", [], |row| row.get(0))
            .unwrap();
        assert_eq!(count, 1);
    }

    fn filtered_record(
        id: &str,
        created_at: i64,
        route_name: &str,
        api_type: &str,
        model: &str,
        outcome: Outcome,
    ) -> TraceRecord {
        let mut rec = sample_record(id, created_at);
        rec.route_name = route_name.to_string();
        rec.api_type = api_type.to_string();
        rec.model = model.to_string();
        rec.outcome = outcome;
        rec.request_body = Some(format!("body-{id}").into_bytes());
        rec
    }

    fn summary_ids(summaries: &[TraceSummary]) -> Vec<String> {
        summaries.iter().map(|summary| summary.id.clone()).collect()
    }

    #[tokio::test]
    async fn filtered_listing_and_counts() {
        let dir = tempdir().unwrap();
        let store = TraceStore::open(dir.path().join("filtered.db"))
            .await
            .unwrap();
        let base = 1_700_000_000_000_i64;

        store
            .enqueue_wait(filtered_record(
                "r1",
                base,
                "openrouter",
                "chat_completions",
                "m1",
                Outcome::Ok,
            ))
            .await
            .unwrap();
        store
            .enqueue_wait(filtered_record(
                "r2",
                base + 1,
                "local",
                "messages",
                "m2",
                Outcome::UpstreamError,
            ))
            .await
            .unwrap();
        store
            .enqueue_wait(filtered_record(
                "r3",
                base + 2,
                "openrouter",
                "messages",
                "m1",
                Outcome::Timeout,
            ))
            .await
            .unwrap();
        store
            .enqueue_wait(filtered_record(
                "r4",
                base + 3,
                "local",
                "chat_completions",
                "m2",
                Outcome::Cancelled,
            ))
            .await
            .unwrap();
        store
            .enqueue_wait(filtered_record(
                "r5",
                base + 4,
                "other",
                "other",
                "m3",
                Outcome::ProxyError,
            ))
            .await
            .unwrap();
        store.flush().await.unwrap();

        let all = store
            .list_traces_filtered(&TraceFilter::default(), 10, 0)
            .await
            .unwrap();
        assert_eq!(summary_ids(&all), vec!["r5", "r4", "r3", "r2", "r1"]);
        assert_eq!(
            store.count_filtered(&TraceFilter::default()).await.unwrap(),
            5
        );

        let by_route = TraceFilter {
            route_name: Some("openrouter".to_string()),
            ..TraceFilter::default()
        };
        assert_eq!(
            summary_ids(&store.list_traces_filtered(&by_route, 10, 0).await.unwrap()),
            vec!["r3", "r1"]
        );
        assert_eq!(store.count_filtered(&by_route).await.unwrap(), 2);

        let by_api = TraceFilter {
            api_type: Some("messages".to_string()),
            ..TraceFilter::default()
        };
        assert_eq!(
            summary_ids(&store.list_traces_filtered(&by_api, 10, 0).await.unwrap()),
            vec!["r3", "r2"]
        );
        assert_eq!(store.count_filtered(&by_api).await.unwrap(), 2);

        let by_model = TraceFilter {
            model: Some("m2".to_string()),
            ..TraceFilter::default()
        };
        assert_eq!(
            summary_ids(&store.list_traces_filtered(&by_model, 10, 0).await.unwrap()),
            vec!["r4", "r2"]
        );
        assert_eq!(store.count_filtered(&by_model).await.unwrap(), 2);

        let by_outcome = TraceFilter {
            outcome: Some(Outcome::Timeout),
            ..TraceFilter::default()
        };
        assert_eq!(
            summary_ids(
                &store
                    .list_traces_filtered(&by_outcome, 10, 0)
                    .await
                    .unwrap()
            ),
            vec!["r3"]
        );
        assert_eq!(store.count_filtered(&by_outcome).await.unwrap(), 1);

        let combined = TraceFilter {
            route_name: Some("openrouter".to_string()),
            api_type: Some("messages".to_string()),
            ..TraceFilter::default()
        };
        assert_eq!(
            summary_ids(&store.list_traces_filtered(&combined, 10, 0).await.unwrap()),
            vec!["r3"]
        );

        let combined_three = TraceFilter {
            route_name: Some("local".to_string()),
            model: Some("m2".to_string()),
            outcome: Some(Outcome::Cancelled),
            ..TraceFilter::default()
        };
        assert_eq!(
            summary_ids(
                &store
                    .list_traces_filtered(&combined_three, 10, 0)
                    .await
                    .unwrap()
            ),
            vec!["r4"]
        );
        assert_eq!(store.count_filtered(&combined_three).await.unwrap(), 1);

        let no_match = TraceFilter {
            model: Some("nope".to_string()),
            ..TraceFilter::default()
        };
        assert!(store
            .list_traces_filtered(&no_match, 10, 0)
            .await
            .unwrap()
            .is_empty());
        assert_eq!(store.count_filtered(&no_match).await.unwrap(), 0);

        // Empty strings are canonicalized to "no constraint".
        let empty_strings = TraceFilter {
            route_name: Some(String::new()),
            api_type: Some(String::new()),
            model: Some(String::new()),
            outcome: None,
        };
        assert_eq!(store.count_filtered(&empty_strings).await.unwrap(), 5);

        store.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn pagination_and_ordering() {
        let dir = tempdir().unwrap();
        let store = TraceStore::open(dir.path().join("pagination.db"))
            .await
            .unwrap();
        let base = 1_700_000_000_000_i64;

        for i in 0..5 {
            store
                .enqueue_wait(filtered_record(
                    &format!("p{i}"),
                    base + i,
                    "route",
                    "chat_completions",
                    "model",
                    Outcome::Ok,
                ))
                .await
                .unwrap();
        }
        store.flush().await.unwrap();

        let filter = TraceFilter::default();
        assert_eq!(
            summary_ids(&store.list_traces_filtered(&filter, 2, 0).await.unwrap()),
            vec!["p4", "p3"]
        );
        assert_eq!(
            summary_ids(&store.list_traces_filtered(&filter, 2, 2).await.unwrap()),
            vec!["p2", "p1"]
        );
        assert_eq!(
            summary_ids(&store.list_traces_filtered(&filter, 2, 4).await.unwrap()),
            vec!["p0"]
        );
        assert!(store
            .list_traces_filtered(&filter, 2, 10)
            .await
            .unwrap()
            .is_empty());
        assert!(store
            .list_traces_filtered(&filter, 0, 0)
            .await
            .unwrap()
            .is_empty());

        // Equal created_at values tie-break on id DESC.
        store
            .enqueue_wait(filtered_record(
                "tie-a",
                base + 100,
                "route",
                "chat_completions",
                "model",
                Outcome::Ok,
            ))
            .await
            .unwrap();
        store
            .enqueue_wait(filtered_record(
                "tie-b",
                base + 100,
                "route",
                "chat_completions",
                "model",
                Outcome::Ok,
            ))
            .await
            .unwrap();
        store.flush().await.unwrap();

        let tied = store.list_traces_filtered(&filter, 2, 0).await.unwrap();
        assert_eq!(summary_ids(&tied), vec!["tie-b", "tie-a"]);

        store.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn delete_all_cascades_and_is_idempotent() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("delete_all.db");
        let store = TraceStore::open(&path).await.unwrap();

        for i in 0..3 {
            let mut rec = filtered_record(
                &format!("del-{i}"),
                now_ms() + i,
                "route",
                "chat_completions",
                "model",
                Outcome::Ok,
            );
            rec.response_body = Some(format!("response-{i}").into_bytes());
            store.enqueue_wait(rec).await.unwrap();
        }
        store.flush().await.unwrap();
        assert_eq!(store.count().await.unwrap(), 3);
        assert_eq!(body_row_count(&path), 3);

        assert_eq!(store.delete_all().await.unwrap(), 3);
        assert_eq!(store.count().await.unwrap(), 0);
        assert_eq!(body_row_count(&path), 0);
        assert!(store.get_trace("del-0").await.unwrap().is_none());

        // Idempotent on an empty store.
        assert_eq!(store.delete_all().await.unwrap(), 0);

        // The writer remains usable after a bulk delete.
        store
            .enqueue_wait(filtered_record(
                "after-delete",
                now_ms(),
                "route",
                "chat_completions",
                "model",
                Outcome::Ok,
            ))
            .await
            .unwrap();
        store.flush().await.unwrap();
        assert_eq!(store.count().await.unwrap(), 1);
        assert!(store.get_trace("after-delete").await.unwrap().is_some());

        store.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn outcome_filter_all_variants() {
        let dir = tempdir().unwrap();
        let store = TraceStore::open(dir.path().join("outcomes.db"))
            .await
            .unwrap();
        let base = 1_700_000_000_000_i64;
        let outcomes = [
            (Outcome::Ok, "o-ok"),
            (Outcome::UpstreamError, "o-upstream-error"),
            (Outcome::Timeout, "o-timeout"),
            (Outcome::Cancelled, "o-cancelled"),
            (Outcome::ProxyError, "o-proxy-error"),
        ];

        for (i, (outcome, id)) in outcomes.iter().enumerate() {
            store
                .enqueue_wait(filtered_record(
                    id,
                    base + i as i64,
                    "route",
                    "chat_completions",
                    "model",
                    *outcome,
                ))
                .await
                .unwrap();
        }
        store.flush().await.unwrap();

        for (outcome, id) in outcomes {
            let filter = TraceFilter {
                outcome: Some(outcome),
                ..TraceFilter::default()
            };
            assert_eq!(
                summary_ids(&store.list_traces_filtered(&filter, 10, 0).await.unwrap()),
                vec![id]
            );
            assert_eq!(store.count_filtered(&filter).await.unwrap(), 1);
        }

        store.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn bodies_are_stored_zstd_compressed() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("zstd.db");
        let store = TraceStore::open(&path).await.unwrap();

        let raw = vec![b'A'; 200_000];
        let mut rec = TraceRecord::new("compressible", now_ms());
        rec.request_body = Some(raw.clone());
        store.enqueue_wait(rec).await.unwrap();
        store.flush().await.unwrap();

        let stored = raw_request_body(&path, "compressible").unwrap();
        assert!(stored.len() < raw.len() / 100, "blob was not compressed");
        assert!(!stored.starts_with(&raw[..16]), "blob contains plaintext");
        // zstd frame magic number.
        assert_eq!(&stored[..4], &[0x28, 0xB5, 0x2F, 0xFD]);

        let detail = store.get_trace("compressible").await.unwrap().unwrap();
        assert_eq!(detail.request_body.as_deref(), Some(raw.as_slice()));

        store.shutdown().await.unwrap();
    }
}
