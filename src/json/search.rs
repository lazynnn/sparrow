//! Streaming, cancellable SIMD substring search over [`JsonDocument`] / [`ByteSource`].
//!
//! Uses `memchr::memmem` (case-sensitive & caseless non-ASCII) and SIMD `memchr`/`memchr2`
//! (ASCII case-insensitive) across bounded 256 KiB chunks with boundary overlap, mapping
//! matched byte offsets to 0-based line indices via binary search on the document's
//! line-offset index.
//!
//! Background searches run on a reusable persistent worker thread with bounded channel
//! backpressure so repeated or restarted searches do not spawn fresh OS threads or leak
//! per-thread allocator arenas.

use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender, TrySendError};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

use memchr::memmem::Finder;
use memchr::{memchr, memchr2};

use super::jsonl::JsonDocument;
use super::source::{ByteSource, ByteSpan};

/// Chunk size (256 KiB) per search iteration: fits inside L2 cache for fast SIMD
/// scanning while keeping cancellation sub-millisecond and scratch RAM tiny.
const SEARCH_CHUNK_BYTES: usize = 256 * 1024;

/// Maximum queued events in flight between a background search worker and its consumer.
const SEARCH_CHANNEL_BOUND: usize = 8;

/// Maximum time [`spawn_search`] waits for a just-cancelled worker to park before
/// spawning an overflow thread (in practice cancellation takes < 0.2 ms at 256 KiB chunks).
const CANCELLED_WORKER_HANDOFF_TIMEOUT: Duration = Duration::from_millis(15);

/// Configuration for streaming search.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchOptions {
    /// If `true`, perform exact byte-level case-sensitive matching.
    pub case_sensitive: bool,
    /// Optional cap on total matches returned (prevents unbounded RAM on huge files).
    pub max_results: Option<usize>,
    /// Number of matches buffered before emitting a [`SearchEvent::Batch`].
    pub batch_size: usize,
    /// Maximum Unicode characters for each match's single-line context snippet (`0` disables snippets).
    pub snippet_chars: usize,
    /// If `true`, emit at most one [`SearchMatch`] per line/record and skip the rest
    /// of the matched line immediately (ideal for line-based JSONL navigation).
    pub one_match_per_line: bool,
}

impl Default for SearchOptions {
    fn default() -> Self {
        Self {
            case_sensitive: true,
            max_results: Some(10_000),
            batch_size: 64,
            snippet_chars: 120,
            one_match_per_line: false,
        }
    }
}

/// A single substring match located in the document.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchMatch {
    /// 0-based record/line index in [`JsonDocument`] (compatible with `LazyJsonTree::row_index_for_line`).
    pub line_index: usize,
    /// Absolute byte offset in the underlying [`ByteSource`].
    pub byte_offset: u64,
    /// Length of the matched slice in bytes.
    pub byte_len: usize,
    /// Short single-line context snippet around the match (empty if `snippet_chars == 0`).
    pub snippet: String,
}

/// Progress snapshot emitted during and at the end of a search.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SearchProgress {
    pub scanned_bytes: u64,
    pub total_bytes: u64,
    pub total_matches: usize,
    pub is_complete: bool,
    pub cancelled: bool,
}

impl SearchProgress {
    /// Progress fraction in `0.0..=1.0`.
    pub fn fraction(&self) -> f64 {
        if self.is_complete || self.total_bytes == 0 {
            1.0
        } else {
            (self.scanned_bytes as f64 / self.total_bytes as f64).clamp(0.0, 1.0)
        }
    }
}

/// Event streamed by [`search_with_callback`] or [`spawn_search`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SearchEvent {
    /// A batch of matches discovered so far.
    Batch {
        matches: Vec<SearchMatch>,
        progress: SearchProgress,
    },
    /// Periodic progress update when scanning large regions without matches.
    Progress(SearchProgress),
    /// Final completion (or cancellation / max-results reached) event.
    Finished(SearchProgress),
    /// An I/O error aborted the search.
    Error(String),
}

/// Handle returned by [`spawn_search`]. Dropping it automatically cancels the search.
pub struct SearchHandle {
    pub receiver: Receiver<SearchEvent>,
    cancel: Arc<AtomicBool>,
}

impl SearchHandle {
    /// Signals the background search thread to stop promptly.
    #[inline]
    pub fn cancel(&self) {
        self.cancel.store(true, Ordering::Relaxed);
    }

    /// Returns a clone of the cancellation token.
    #[inline]
    pub fn cancel_token(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.cancel)
    }
}

impl Drop for SearchHandle {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}

/// Reusable scratch buffers kept on a persistent search worker thread so repeated
/// searches do not churn allocator arenas or reallocate chunk buffers.
#[derive(Default)]
struct SearchScratch {
    file_buf: Vec<u8>,
    lower_buf: String,
    orig_offsets: Vec<u32>,
}

impl SearchScratch {
    fn ensure_file_buf(&mut self, needed: usize) -> &mut [u8] {
        if self.file_buf.len() < needed {
            self.file_buf.resize(needed, 0);
        }
        &mut self.file_buf[..needed]
    }

    /// Drops Unicode scratch buffers and any oversized file buffer after a search
    /// finishes while retaining a compact `file_buf` for zero-allocation reuse.
    /// Returns `true` if any large temporary buffer was freed.
    fn release_after_search(&mut self) -> bool {
        let mut released_large =
            self.lower_buf.capacity() > 0 || self.orig_offsets.capacity() > 0;
        self.lower_buf = String::new();
        self.orig_offsets = Vec::new();
        if self.file_buf.capacity() > SEARCH_CHUNK_BYTES + 4096 {
            self.file_buf = Vec::new();
            released_large = true;
        }
        released_large
    }
}

fn trim_allocator_after_large_release() {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    {
        unsafe extern "C" {
            fn malloc_trim(pad: usize) -> std::ffi::c_int;
        }
        // SAFETY: `malloc_trim(0)` is thread-safe in glibc and takes no pointers.
        unsafe {
            let _ = malloc_trim(0);
        }
    }
}

struct SearchJob {
    doc: JsonDocument,
    query: String,
    options: SearchOptions,
    cancel: Arc<AtomicBool>,
    tx: SyncSender<SearchEvent>,
}

#[derive(Default)]
struct WorkerPoolState {
    idle: Vec<mpsc::Sender<SearchJob>>,
    active_cancels: Vec<Arc<AtomicBool>>,
}

fn worker_pool() -> &'static (Mutex<WorkerPoolState>, Condvar) {
    static POOL: OnceLock<(Mutex<WorkerPoolState>, Condvar)> = OnceLock::new();
    POOL.get_or_init(|| (Mutex::new(WorkerPoolState::default()), Condvar::new()))
}

fn send_event_cancellable(
    tx: &SyncSender<SearchEvent>,
    event: SearchEvent,
    cancel: &AtomicBool,
) -> bool {
    let mut pending = event;
    loop {
        match tx.try_send(pending) {
            Ok(()) => return true,
            Err(TrySendError::Disconnected(_)) => return false,
            Err(TrySendError::Full(ev)) => {
                if cancel.load(Ordering::Relaxed) {
                    return false;
                }
                pending = ev;
                thread::sleep(Duration::from_millis(1));
            }
        }
    }
}

fn run_search_worker_loop(
    first_job: SearchJob,
    self_tx: mpsc::Sender<SearchJob>,
    job_rx: Receiver<SearchJob>,
) {
    let mut scratch = SearchScratch::default();
    let mut current_job = Some(first_job);

    while let Some(job) = current_job.take() {
        let cancel_token = Arc::clone(&job.cancel);
        let cancel_for_send = Arc::clone(&job.cancel);
        let tx = job.tx;

        let res = search_with_scratch(
            &job.doc,
            &job.query,
            job.options,
            Arc::clone(&job.cancel),
            &mut scratch,
            |event| send_event_cancellable(&tx, event, &cancel_for_send),
        );
        if let Err(err) = res {
            let _ = send_event_cancellable(&tx, SearchEvent::Error(err.to_string()), &cancel_for_send);
        }

        // Release job references and large temporary buffers before parking.
        drop(tx);
        drop(job.doc);
        drop(job.query);
        if scratch.release_after_search() {
            trim_allocator_after_large_release();
        }

        let (lock, cvar) = worker_pool();
        let should_park = {
            let mut state = lock.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(pos) = state
                .active_cancels
                .iter()
                .position(|c| Arc::ptr_eq(c, &cancel_token))
            {
                state.active_cancels.swap_remove(pos);
            }
            if state.idle.is_empty() {
                state.idle.push(self_tx.clone());
                cvar.notify_one();
                true
            } else {
                cvar.notify_one();
                false
            }
        };

        if !should_park {
            break;
        }

        match job_rx.recv() {
            Ok(next_job) => {
                current_job = Some(next_job);
            }
            Err(_) => break,
        }
    }
}

/// Spawns a streaming background search on a reusable worker thread with bounded
/// event backpressure.
pub fn spawn_search(doc: JsonDocument, query: String, options: SearchOptions) -> SearchHandle {
    let cancel = Arc::new(AtomicBool::new(false));
    let (tx, rx) = mpsc::sync_channel(SEARCH_CHANNEL_BOUND);
    let tx_err = tx.clone();

    let mut pending_job = Some(SearchJob {
        doc,
        query,
        options,
        cancel: Arc::clone(&cancel),
        tx,
    });

    let (lock, cvar) = worker_pool();
    let deadline = Instant::now() + CANCELLED_WORKER_HANDOFF_TIMEOUT;

    {
        let mut state = lock.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if let Some(worker_tx) = state.idle.pop() {
                let job = pending_job.take().expect("pending search job present");
                state.active_cancels.push(Arc::clone(&job.cancel));
                match worker_tx.send(job) {
                    Ok(()) => break,
                    Err(mpsc::SendError(returned)) => {
                        if let Some(pos) = state
                            .active_cancels
                            .iter()
                            .position(|c| Arc::ptr_eq(c, &returned.cancel))
                        {
                            state.active_cancels.swap_remove(pos);
                        }
                        pending_job = Some(returned);
                        continue;
                    }
                }
            }

            let has_cancelled_worker = state
                .active_cancels
                .iter()
                .any(|c| c.load(Ordering::Relaxed));
            if !has_cancelled_worker {
                break;
            }

            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                break;
            };
            let (guard, timeout_res) = cvar
                .wait_timeout(state, remaining)
                .unwrap_or_else(|e| e.into_inner());
            state = guard;
            if timeout_res.timed_out() && state.idle.is_empty() {
                break;
            }
        }
    }

    if let Some(job) = pending_job {
        let cancel_for_reg = Arc::clone(&job.cancel);
        {
            let mut state = lock.lock().unwrap_or_else(|e| e.into_inner());
            state.active_cancels.push(Arc::clone(&cancel_for_reg));
        }

        let (self_tx, job_rx) = mpsc::channel();
        let spawn_res = thread::Builder::new()
            .name("sparrow-jsonl-search".to_string())
            .spawn(move || {
                run_search_worker_loop(job, self_tx, job_rx);
            });

        if let Err(err) = spawn_res {
            let mut state = lock.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(pos) = state
                .active_cancels
                .iter()
                .position(|c| Arc::ptr_eq(c, &cancel_for_reg))
            {
                state.active_cancels.swap_remove(pos);
            }
            let _ = tx_err.try_send(SearchEvent::Error(format!(
                "failed to spawn search thread: {err}"
            )));
        }
    }

    SearchHandle {
        receiver: rx,
        cancel,
    }
}

/// Returns `true` for non-ASCII characters in caseless scripts (CJK ideographs,
/// Hiragana/Katakana, Hangul, CJK punctuation, emoji) that neither change case
/// themselves nor are produced by lowercasing/uppercasing any other Unicode scalar.
#[inline]
fn is_caseless_non_ascii(c: char) -> bool {
    matches!(
        c,
        '\u{2E80}'..='\u{30FF}'
            | '\u{3100}'..='\u{9FFF}'
            | '\u{AC00}'..='\u{D7AF}'
            | '\u{F900}'..='\u{FAFF}'
            | '\u{1F000}'..='\u{1FAFF}'
            | '\u{20000}'..='\u{3FFFF}'
    )
}

/// Executes a streaming substring search over `doc`, delivering batched matches
/// and progress events to `on_event`.
///
/// Return `false` from `on_event` (or set `cancel` to `true`) to stop early.
pub fn search_with_callback<F>(
    doc: &JsonDocument,
    query: &str,
    options: SearchOptions,
    cancel: Arc<AtomicBool>,
    on_event: F,
) -> io::Result<SearchProgress>
where
    F: FnMut(SearchEvent) -> bool,
{
    let mut scratch = SearchScratch::default();
    search_with_scratch(doc, query, options, cancel, &mut scratch, on_event)
}

fn search_with_scratch<F>(
    doc: &JsonDocument,
    query: &str,
    options: SearchOptions,
    cancel: Arc<AtomicBool>,
    scratch: &mut SearchScratch,
    mut on_event: F,
) -> io::Result<SearchProgress>
where
    F: FnMut(SearchEvent) -> bool,
{
    let source = doc.source();
    let total_bytes = source.len();

    if query.is_empty() || total_bytes == 0 || options.max_results == Some(0) {
        let done = SearchProgress {
            scanned_bytes: total_bytes,
            total_bytes,
            total_matches: 0,
            is_complete: true,
            cancelled: false,
        };
        let _ = on_event(SearchEvent::Finished(done));
        return Ok(done);
    }

    let batch_size = options.batch_size.max(1);
    let max_results = options.max_results;
    let one_match_per_line = options.one_match_per_line;

    let all_non_ascii_caseless = query
        .chars()
        .all(|c| c.is_ascii() || is_caseless_non_ascii(c));
    let has_ascii_alpha = query.bytes().any(|b| b.is_ascii_alphabetic());

    if options.case_sensitive || (all_non_ascii_caseless && !has_ascii_alpha) {
        search_case_sensitive(
            doc,
            query.as_bytes(),
            batch_size,
            max_results,
            options.snippet_chars,
            one_match_per_line,
            &cancel,
            scratch,
            &mut on_event,
        )
    } else if all_non_ascii_caseless {
        search_ascii_case_insensitive(
            doc,
            query.as_bytes(),
            batch_size,
            max_results,
            options.snippet_chars,
            one_match_per_line,
            &cancel,
            scratch,
            &mut on_event,
        )
    } else {
        search_unicode_case_insensitive(
            doc,
            query,
            batch_size,
            max_results,
            options.snippet_chars,
            one_match_per_line,
            &cancel,
            scratch,
            &mut on_event,
        )
    }
}

enum LineSkipAction {
    ContinueAt(usize),
    JumpToOffset(u64),
    NextChunk,
}

fn skip_rest_of_line_bytes(
    doc: &JsonDocument,
    line_index: usize,
    abs_offset: u64,
    chunk_offset: u64,
    chunk: &[u8],
    after_match: usize,
    non_overlap_limit: usize,
) -> LineSkipAction {
    if let Some(next_start) = doc.next_line_start(line_index) {
        if next_start > abs_offset {
            if next_start < chunk_offset + non_overlap_limit as u64 {
                return LineSkipAction::ContinueAt((next_start - chunk_offset) as usize);
            }
            return LineSkipAction::JumpToOffset(next_start);
        }
    }
    if after_match < non_overlap_limit {
        if let Some(nl) = memchr(b'\n', &chunk[after_match..non_overlap_limit]) {
            return LineSkipAction::ContinueAt(after_match + nl + 1);
        }
    }
    LineSkipAction::NextChunk
}

#[allow(clippy::too_many_arguments)]
fn skip_rest_of_line_unicode(
    doc: &JsonDocument,
    line_index: usize,
    abs_offset: u64,
    chunk_offset: u64,
    step: usize,
    orig_offsets: &[u32],
    lower_bytes: &[u8],
    after_match_lower: usize,
) -> LineSkipAction {
    if let Some(next_start) = doc.next_line_start(line_index) {
        if next_start > abs_offset {
            if next_start < chunk_offset + step as u64 {
                let target_rel = (next_start - chunk_offset) as u32;
                let next_lower = orig_offsets.partition_point(|&o| o < target_rel);
                if next_lower < lower_bytes.len() {
                    return LineSkipAction::ContinueAt(next_lower);
                }
            }
            return LineSkipAction::JumpToOffset(next_start);
        }
    }
    if after_match_lower < lower_bytes.len() {
        if let Some(nl) = memchr(b'\n', &lower_bytes[after_match_lower..]) {
            return LineSkipAction::ContinueAt(after_match_lower + nl + 1);
        }
    }
    LineSkipAction::NextChunk
}

#[allow(clippy::too_many_arguments)]
fn search_case_sensitive<F>(
    doc: &JsonDocument,
    needle: &[u8],
    batch_size: usize,
    max_results: Option<usize>,
    snippet_chars: usize,
    one_match_per_line: bool,
    cancel: &AtomicBool,
    scratch: &mut SearchScratch,
    on_event: &mut F,
) -> io::Result<SearchProgress>
where
    F: FnMut(SearchEvent) -> bool,
{
    let source = doc.source();
    let total_bytes = source.len();
    let finder = Finder::new(needle);
    let overlap = needle.len().saturating_sub(1);

    let mut batch: Vec<SearchMatch> = Vec::with_capacity(batch_size.min(256));
    let mut total_matches = 0usize;
    let mut offset = 0u64;
    let mut stopped_early = false;
    let mut reached_max = false;
    let mut last_matched_line: Option<usize> = None;

    let file_buf_len = if source.is_file_backed() {
        SEARCH_CHUNK_BYTES + overlap
    } else {
        0
    };
    let file_buf = scratch.ensure_file_buf(file_buf_len);

    while offset < total_bytes {
        if cancel.load(Ordering::Relaxed) {
            stopped_early = true;
            break;
        }

        let step = ((total_bytes - offset).min(SEARCH_CHUNK_BYTES as u64)) as usize;
        let window_end = (offset + step as u64 + overlap as u64).min(total_bytes);
        let window_len = (window_end - offset) as usize;

        let chunk: &[u8] = if !source.is_file_backed() {
            let bytes = source.as_bytes().expect("in-memory source exposes bytes");
            &bytes[offset as usize..window_end as usize]
        } else {
            let n = read_exact_up_to(source, offset, &mut file_buf[..window_len])?;
            &file_buf[..n]
        };

        let non_overlap_limit = step.min(chunk.len());
        let mut scan_pos = 0usize;
        let mut next_chunk_offset: Option<u64> = None;

        while scan_pos < non_overlap_limit {
            if let Some(rel) = finder.find(&chunk[scan_pos..]) {
                let match_start = scan_pos + rel;
                if match_start >= non_overlap_limit {
                    break;
                }
                let abs_offset = offset + match_start as u64;
                let Some(line_index) = resolve_line_for_offset(doc, abs_offset, cancel) else {
                    stopped_early = true;
                    break;
                };
                let after_match = match_start + needle.len().max(1);

                if one_match_per_line && last_matched_line == Some(line_index) {
                    match skip_rest_of_line_bytes(
                        doc,
                        line_index,
                        abs_offset,
                        offset,
                        chunk,
                        after_match,
                        non_overlap_limit,
                    ) {
                        LineSkipAction::ContinueAt(pos) => {
                            scan_pos = pos;
                            continue;
                        }
                        LineSkipAction::JumpToOffset(next_off) => {
                            next_chunk_offset = Some(next_off);
                            break;
                        }
                        LineSkipAction::NextChunk => break,
                    }
                }

                let snippet = if snippet_chars > 0 {
                    extract_match_snippet(source, abs_offset, needle.len(), snippet_chars)
                } else {
                    String::new()
                };

                batch.push(SearchMatch {
                    line_index,
                    byte_offset: abs_offset,
                    byte_len: needle.len(),
                    snippet,
                });
                total_matches += 1;
                last_matched_line = Some(line_index);

                if max_results.is_some_and(|cap| total_matches >= cap) {
                    reached_max = true;
                    break;
                }

                if batch.len() >= batch_size {
                    if cancel.load(Ordering::Relaxed) {
                        stopped_early = true;
                        break;
                    }
                    let progress = SearchProgress {
                        scanned_bytes: abs_offset + needle.len() as u64,
                        total_bytes,
                        total_matches,
                        is_complete: false,
                        cancelled: false,
                    };
                    let keep_going = on_event(SearchEvent::Batch {
                        matches: std::mem::take(&mut batch),
                        progress,
                    });
                    if !keep_going {
                        stopped_early = true;
                        break;
                    }
                }

                if one_match_per_line {
                    match skip_rest_of_line_bytes(
                        doc,
                        line_index,
                        abs_offset,
                        offset,
                        chunk,
                        after_match,
                        non_overlap_limit,
                    ) {
                        LineSkipAction::ContinueAt(pos) => {
                            scan_pos = pos;
                            continue;
                        }
                        LineSkipAction::JumpToOffset(next_off) => {
                            next_chunk_offset = Some(next_off);
                            break;
                        }
                        LineSkipAction::NextChunk => break,
                    }
                }

                scan_pos = after_match;
            } else {
                break;
            }
        }

        if stopped_early || reached_max {
            break;
        }

        offset = next_chunk_offset.unwrap_or(offset + step as u64);
        if batch.is_empty() && offset < total_bytes {
            let progress = SearchProgress {
                scanned_bytes: offset,
                total_bytes,
                total_matches,
                is_complete: false,
                cancelled: false,
            };
            if !on_event(SearchEvent::Progress(progress)) {
                stopped_early = true;
                break;
            }
        }
    }

    finalize_search(
        batch,
        offset.min(total_bytes),
        total_bytes,
        total_matches,
        stopped_early,
        reached_max,
        on_event,
    )
}

#[allow(clippy::too_many_arguments)]
fn search_ascii_case_insensitive<F>(
    doc: &JsonDocument,
    needle: &[u8],
    batch_size: usize,
    max_results: Option<usize>,
    snippet_chars: usize,
    one_match_per_line: bool,
    cancel: &AtomicBool,
    scratch: &mut SearchScratch,
    on_event: &mut F,
) -> io::Result<SearchProgress>
where
    F: FnMut(SearchEvent) -> bool,
{
    let source = doc.source();
    let total_bytes = source.len();
    let needle_lower: Vec<u8> = needle.iter().map(|b| b.to_ascii_lowercase()).collect();
    let b0_lower = needle_lower[0];
    let b0_upper = b0_lower.to_ascii_uppercase();
    let overlap = needle_lower.len().saturating_sub(1);

    let mut batch: Vec<SearchMatch> = Vec::with_capacity(batch_size.min(256));
    let mut total_matches = 0usize;
    let mut offset = 0u64;
    let mut stopped_early = false;
    let mut reached_max = false;
    let mut last_matched_line: Option<usize> = None;

    let file_buf_len = if source.is_file_backed() {
        SEARCH_CHUNK_BYTES + overlap
    } else {
        0
    };
    let file_buf = scratch.ensure_file_buf(file_buf_len);

    while offset < total_bytes {
        if cancel.load(Ordering::Relaxed) {
            stopped_early = true;
            break;
        }

        let step = ((total_bytes - offset).min(SEARCH_CHUNK_BYTES as u64)) as usize;
        let window_end = (offset + step as u64 + overlap as u64).min(total_bytes);
        let window_len = (window_end - offset) as usize;

        let chunk: &[u8] = if !source.is_file_backed() {
            let bytes = source.as_bytes().expect("in-memory source exposes bytes");
            &bytes[offset as usize..window_end as usize]
        } else {
            let n = read_exact_up_to(source, offset, &mut file_buf[..window_len])?;
            &file_buf[..n]
        };

        let non_overlap_limit = step.min(chunk.len());
        let mut scan_pos = 0usize;
        let mut next_chunk_offset: Option<u64> = None;

        while scan_pos < non_overlap_limit {
            let candidate = if b0_lower == b0_upper {
                memchr(b0_lower, &chunk[scan_pos..non_overlap_limit])
            } else {
                memchr2(b0_lower, b0_upper, &chunk[scan_pos..non_overlap_limit])
            };

            let Some(rel) = candidate else {
                break;
            };
            let match_start = scan_pos + rel;
            let match_end = match_start + needle_lower.len();
            if match_end <= chunk.len()
                && chunk[match_start..match_end].eq_ignore_ascii_case(&needle_lower)
            {
                let abs_offset = offset + match_start as u64;
                let Some(line_index) = resolve_line_for_offset(doc, abs_offset, cancel) else {
                    stopped_early = true;
                    break;
                };

                if one_match_per_line && last_matched_line == Some(line_index) {
                    match skip_rest_of_line_bytes(
                        doc,
                        line_index,
                        abs_offset,
                        offset,
                        chunk,
                        match_end,
                        non_overlap_limit,
                    ) {
                        LineSkipAction::ContinueAt(pos) => {
                            scan_pos = pos;
                            continue;
                        }
                        LineSkipAction::JumpToOffset(next_off) => {
                            next_chunk_offset = Some(next_off);
                            break;
                        }
                        LineSkipAction::NextChunk => break,
                    }
                }

                let snippet = if snippet_chars > 0 {
                    extract_match_snippet(source, abs_offset, needle_lower.len(), snippet_chars)
                } else {
                    String::new()
                };

                batch.push(SearchMatch {
                    line_index,
                    byte_offset: abs_offset,
                    byte_len: needle_lower.len(),
                    snippet,
                });
                total_matches += 1;
                last_matched_line = Some(line_index);

                if max_results.is_some_and(|cap| total_matches >= cap) {
                    reached_max = true;
                    break;
                }

                if batch.len() >= batch_size {
                    if cancel.load(Ordering::Relaxed) {
                        stopped_early = true;
                        break;
                    }
                    let progress = SearchProgress {
                        scanned_bytes: abs_offset + needle_lower.len() as u64,
                        total_bytes,
                        total_matches,
                        is_complete: false,
                        cancelled: false,
                    };
                    if !on_event(SearchEvent::Batch {
                        matches: std::mem::take(&mut batch),
                        progress,
                    }) {
                        stopped_early = true;
                        break;
                    }
                }

                if one_match_per_line {
                    match skip_rest_of_line_bytes(
                        doc,
                        line_index,
                        abs_offset,
                        offset,
                        chunk,
                        match_end,
                        non_overlap_limit,
                    ) {
                        LineSkipAction::ContinueAt(pos) => {
                            scan_pos = pos;
                            continue;
                        }
                        LineSkipAction::JumpToOffset(next_off) => {
                            next_chunk_offset = Some(next_off);
                            break;
                        }
                        LineSkipAction::NextChunk => break,
                    }
                }

                scan_pos = match_end;
            } else {
                scan_pos = match_start + 1;
            }
        }

        if stopped_early || reached_max {
            break;
        }

        offset = next_chunk_offset.unwrap_or(offset + step as u64);
        if batch.is_empty() && offset < total_bytes {
            let progress = SearchProgress {
                scanned_bytes: offset,
                total_bytes,
                total_matches,
                is_complete: false,
                cancelled: false,
            };
            if !on_event(SearchEvent::Progress(progress)) {
                stopped_early = true;
                break;
            }
        }
    }

    finalize_search(
        batch,
        offset.min(total_bytes),
        total_bytes,
        total_matches,
        stopped_early,
        reached_max,
        on_event,
    )
}

#[allow(clippy::too_many_arguments)]
fn search_unicode_case_insensitive<F>(
    doc: &JsonDocument,
    query: &str,
    batch_size: usize,
    max_results: Option<usize>,
    snippet_chars: usize,
    one_match_per_line: bool,
    cancel: &AtomicBool,
    scratch: &mut SearchScratch,
    on_event: &mut F,
) -> io::Result<SearchProgress>
where
    F: FnMut(SearchEvent) -> bool,
{
    let source = doc.source();
    let total_bytes = source.len();
    let needle_lower = query.to_lowercase();
    let finder = Finder::new(needle_lower.as_bytes());
    let overlap_bytes = query.chars().count().saturating_mul(4).saturating_add(16);

    let mut batch: Vec<SearchMatch> = Vec::with_capacity(batch_size.min(256));
    let mut total_matches = 0usize;
    let mut offset = 0u64;
    let mut stopped_early = false;
    let mut reached_max = false;
    let mut last_matched_line: Option<usize> = None;
    let file_buf_len = if source.is_file_backed() {
        SEARCH_CHUNK_BYTES + overlap_bytes + 8
    } else {
        0
    };
    if scratch.file_buf.len() < file_buf_len {
        scratch.file_buf.resize(file_buf_len, 0);
    }

    while offset < total_bytes {
        if cancel.load(Ordering::Relaxed) {
            stopped_early = true;
            break;
        }

        let step_raw = ((total_bytes - offset).min(SEARCH_CHUNK_BYTES as u64)) as usize;
        let window_end = (offset + step_raw as u64 + overlap_bytes as u64).min(total_bytes);
        let window_len = (window_end - offset) as usize;

        let raw_chunk: &[u8] = if !source.is_file_backed() {
            let bytes = source.as_bytes().expect("in-memory source exposes bytes");
            &bytes[offset as usize..window_end as usize]
        } else {
            let n = read_exact_up_to(source, offset, &mut scratch.file_buf[..window_len])?;
            &scratch.file_buf[..n]
        };

        // Snap step cleanly to a UTF-8 char boundary when possible.
        let step = if offset + step_raw as u64 >= total_bytes {
            raw_chunk.len()
        } else {
            snap_to_utf8_boundary(raw_chunk, step_raw.min(raw_chunk.len())).max(1)
        };

        // Lowercase chunk into reusable scratch buffers while mapping every lowered
        // byte back to its exact byte index in `raw_chunk` (avoiding `+2` drift from
        // `from_utf8_lossy` replacing single invalid bytes with 3-byte U+FFFD).
        let lower_buf = &mut scratch.lower_buf;
        let orig_offsets = &mut scratch.orig_offsets;
        lower_buf.clear();
        orig_offsets.clear();
        if lower_buf.capacity() < raw_chunk.len() {
            lower_buf.reserve(raw_chunk.len() - lower_buf.capacity());
        }
        if orig_offsets.capacity() < raw_chunk.len() + 1 {
            orig_offsets.reserve(raw_chunk.len() + 1 - orig_offsets.capacity());
        }
        let mut raw_pos = 0usize;
        while raw_pos < raw_chunk.len() {
            match std::str::from_utf8(&raw_chunk[raw_pos..]) {
                Ok(valid) => {
                    for (rel_idx, ch) in valid.char_indices() {
                        let orig_byte_idx = (raw_pos + rel_idx) as u32;
                        for lc in ch.to_lowercase() {
                            let before = lower_buf.len();
                            lower_buf.push(lc);
                            for _ in before..lower_buf.len() {
                                orig_offsets.push(orig_byte_idx);
                            }
                        }
                    }
                    break;
                }
                Err(err) => {
                    let valid_len = err.valid_up_to();
                    if valid_len > 0 {
                        let valid = std::str::from_utf8(&raw_chunk[raw_pos..raw_pos + valid_len])
                            .expect("valid_up_to guarantees valid UTF-8");
                        for (rel_idx, ch) in valid.char_indices() {
                            let orig_byte_idx = (raw_pos + rel_idx) as u32;
                            for lc in ch.to_lowercase() {
                                let before = lower_buf.len();
                                lower_buf.push(lc);
                                for _ in before..lower_buf.len() {
                                    orig_offsets.push(orig_byte_idx);
                                }
                            }
                        }
                        raw_pos += valid_len;
                    }
                    let invalid_len = err.error_len().unwrap_or(raw_chunk.len() - raw_pos).max(1);
                    let before = lower_buf.len();
                    lower_buf.push('\u{FFFD}');
                    for _ in before..lower_buf.len() {
                        orig_offsets.push(raw_pos as u32);
                    }
                    raw_pos += invalid_len;
                }
            }
        }
        orig_offsets.push(raw_chunk.len() as u32);

        let lower_bytes = lower_buf.as_bytes();
        let mut scan_pos = 0usize;
        let mut next_chunk_offset: Option<u64> = None;
        while scan_pos < lower_bytes.len() {
            let Some(rel) = finder.find(&lower_bytes[scan_pos..]) else {
                break;
            };
            let match_start_lower = scan_pos + rel;
            let match_end_lower = match_start_lower + needle_lower.len();
            let orig_start = orig_offsets[match_start_lower] as usize;
            if orig_start >= step {
                break;
            }
            let orig_end = orig_offsets
                .get(match_end_lower)
                .map(|&v| v as usize)
                .unwrap_or(raw_chunk.len());
            let byte_len = orig_end.saturating_sub(orig_start).max(1);
            let abs_offset = offset + orig_start as u64;
            let Some(line_index) = resolve_line_for_offset(doc, abs_offset, cancel) else {
                stopped_early = true;
                break;
            };
            let after_match_lower = match_end_lower.max(match_start_lower + 1);

            if one_match_per_line && last_matched_line == Some(line_index) {
                match skip_rest_of_line_unicode(
                    doc,
                    line_index,
                    abs_offset,
                    offset,
                    step,
                    orig_offsets,
                    lower_bytes,
                    after_match_lower,
                ) {
                    LineSkipAction::ContinueAt(pos) => {
                        scan_pos = pos;
                        continue;
                    }
                    LineSkipAction::JumpToOffset(next_off) => {
                        next_chunk_offset = Some(next_off);
                        break;
                    }
                    LineSkipAction::NextChunk => break,
                }
            }

            let snippet = if snippet_chars > 0 {
                extract_match_snippet(source, abs_offset, byte_len, snippet_chars)
            } else {
                String::new()
            };

            batch.push(SearchMatch {
                line_index,
                byte_offset: abs_offset,
                byte_len,
                snippet,
            });
            total_matches += 1;
            last_matched_line = Some(line_index);

            if max_results.is_some_and(|cap| total_matches >= cap) {
                reached_max = true;
                break;
            }
            if batch.len() >= batch_size {
                if cancel.load(Ordering::Relaxed) {
                    stopped_early = true;
                    break;
                }
                let progress = SearchProgress {
                    scanned_bytes: abs_offset + byte_len as u64,
                    total_bytes,
                    total_matches,
                    is_complete: false,
                    cancelled: false,
                };
                if !on_event(SearchEvent::Batch {
                    matches: std::mem::take(&mut batch),
                    progress,
                }) {
                    stopped_early = true;
                    break;
                }
            }

            if one_match_per_line {
                match skip_rest_of_line_unicode(
                    doc,
                    line_index,
                    abs_offset,
                    offset,
                    step,
                    orig_offsets,
                    lower_bytes,
                    after_match_lower,
                ) {
                    LineSkipAction::ContinueAt(pos) => {
                        scan_pos = pos;
                        continue;
                    }
                    LineSkipAction::JumpToOffset(next_off) => {
                        next_chunk_offset = Some(next_off);
                        break;
                    }
                    LineSkipAction::NextChunk => break,
                }
            }

            scan_pos = after_match_lower;
        }

        if stopped_early || reached_max {
            break;
        }
        offset = next_chunk_offset.unwrap_or(offset + step as u64);
        if batch.is_empty() && offset < total_bytes {
            let progress = SearchProgress {
                scanned_bytes: offset,
                total_bytes,
                total_matches,
                is_complete: false,
                cancelled: false,
            };
            if !on_event(SearchEvent::Progress(progress)) {
                stopped_early = true;
                break;
            }
        }
    }

    finalize_search(
        batch,
        offset.min(total_bytes),
        total_bytes,
        total_matches,
        stopped_early,
        reached_max,
        on_event,
    )
}

/// Resolves `abs_offset` to its 0-based line index, waiting briefly if
/// background indexing has not yet reached `abs_offset`. Returns `None` only
/// when `cancel` is set while waiting.
fn resolve_line_for_offset(
    doc: &JsonDocument,
    abs_offset: u64,
    cancel: &AtomicBool,
) -> Option<usize> {
    loop {
        if let Some(line) = doc.line_for_offset(abs_offset) {
            return Some(line);
        }
        if cancel.load(Ordering::Relaxed) {
            return None;
        }
        let prog = doc.progress();
        if prog.is_complete || prog.cancelled || doc.error().is_some() {
            return Some(doc.line_count().saturating_sub(1));
        }
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
}

fn finalize_search<F>(
    batch: Vec<SearchMatch>,
    scanned_bytes: u64,
    total_bytes: u64,
    total_matches: usize,
    stopped_early: bool,
    reached_max: bool,
    on_event: &mut F,
) -> io::Result<SearchProgress>
where
    F: FnMut(SearchEvent) -> bool,
{
    let is_complete = !stopped_early && (scanned_bytes >= total_bytes || reached_max);
    let progress = SearchProgress {
        scanned_bytes: if is_complete && !reached_max {
            total_bytes
        } else {
            scanned_bytes
        },
        total_bytes,
        total_matches,
        is_complete,
        cancelled: stopped_early,
    };

    if !batch.is_empty() && !stopped_early {
        let _ = on_event(SearchEvent::Batch {
            matches: batch,
            progress,
        });
    }
    let _ = on_event(SearchEvent::Finished(progress));
    Ok(progress)
}

fn read_exact_up_to(source: &ByteSource, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
    let mut filled = 0;
    while filled < buf.len() {
        let n = source.read_sequential_into(offset + filled as u64, &mut buf[filled..])?;
        if n == 0 {
            break;
        }
        filled += n;
    }
    Ok(filled)
}

fn snap_to_utf8_boundary(bytes: &[u8], mut idx: usize) -> usize {
    if idx >= bytes.len() {
        return bytes.len();
    }
    // Walk back past UTF-8 continuation bytes (10xxxxxx).
    while idx > 0 && (bytes[idx] & 0xC0) == 0x80 {
        idx -= 1;
    }
    idx
}

/// Extracts a bounded single-line context snippet around `[match_offset, match_offset + match_len)`.
fn extract_match_snippet(
    source: &ByteSource,
    match_offset: u64,
    match_len: usize,
    max_chars: usize,
) -> String {
    let total = source.len();
    let half = (max_chars / 2).max(16);
    let before_bytes = (half * 2) as u64;
    let after_bytes = ((max_chars.saturating_mul(4)).saturating_add(match_len)) as u64;

    let win_start = match_offset.saturating_sub(before_bytes);
    let win_end = match_offset
        .saturating_add(match_len as u64)
        .saturating_add(after_bytes)
        .min(total);

    let Ok(raw) = source.read_slice(ByteSpan::new(win_start, win_end)) else {
        return String::new();
    };

    let rel_match = (match_offset - win_start) as usize;
    let rel_match_end = (rel_match + match_len).min(raw.len());

    // Clip to the current physical line so snippets never cross newline boundaries.
    let line_start = raw[..rel_match]
        .iter()
        .rposition(|&b| b == b'\n' || b == b'\r')
        .map(|i| i + 1)
        .unwrap_or(0);
    let line_end = raw[rel_match_end..]
        .iter()
        .position(|&b| b == b'\n' || b == b'\r')
        .map(|i| rel_match_end + i)
        .unwrap_or(raw.len());

    let mut slice_start = line_start;
    while slice_start < line_end && (raw[slice_start] & 0xC0) == 0x80 {
        slice_start += 1;
    }

    let text = String::from_utf8_lossy(&raw[slice_start..line_end]);
    let mut out = String::with_capacity(max_chars.min(text.len()));
    for ch in text.chars().take(max_chars) {
        if ch == '\t' {
            out.push(' ');
        } else {
            out.push(ch);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::json::jsonl::DocumentMode;

    #[test]
    fn case_sensitive_and_insensitive_search() {
        let data = concat!(
            "{\"id\":0,\"msg\":\"Hello World\"}\n",
            "{\"id\":1,\"msg\":\"goodbye world\"}\n",
            "{\"id\":2,\"msg\":\"HELLO sparrow\"}\n",
            "{\"id\":3,\"msg\":\"Café München\"}\n",
        );
        let doc = JsonDocument::open_sync(ByteSource::from_slice(data.as_bytes()), DocumentMode::Jsonl)
            .unwrap();

        let mut cs_matches = Vec::new();
        let prog = search_with_callback(
            &doc,
            "Hello",
            SearchOptions {
                case_sensitive: true,
                ..Default::default()
            },
            Arc::new(AtomicBool::new(false)),
            |ev| {
                if let SearchEvent::Batch { matches, .. } = ev {
                    cs_matches.extend(matches);
                }
                true
            },
        )
        .unwrap();
        assert!(prog.is_complete);
        assert_eq!(cs_matches.len(), 1);
        assert_eq!(cs_matches[0].line_index, 0);

        let mut ci_matches = Vec::new();
        search_with_callback(
            &doc,
            "hello",
            SearchOptions {
                case_sensitive: false,
                ..Default::default()
            },
            Arc::new(AtomicBool::new(false)),
            |ev| {
                if let SearchEvent::Batch { matches, .. } = ev {
                    ci_matches.extend(matches);
                }
                true
            },
        )
        .unwrap();
        assert_eq!(ci_matches.len(), 2);
        assert_eq!(ci_matches[0].line_index, 0);
        assert_eq!(ci_matches[1].line_index, 2);

        // Non-ASCII case-insensitive search.
        let mut uni_matches = Vec::new();
        search_with_callback(
            &doc,
            "café",
            SearchOptions {
                case_sensitive: false,
                ..Default::default()
            },
            Arc::new(AtomicBool::new(false)),
            |ev| {
                if let SearchEvent::Batch { matches, .. } = ev {
                    uni_matches.extend(matches);
                }
                true
            },
        )
        .unwrap();
        assert_eq!(uni_matches.len(), 1);
        assert_eq!(uni_matches[0].line_index, 3);
    }

    #[test]
    fn search_respects_max_results_and_cancellation() {
        let mut raw = Vec::new();
        for i in 0..5_000 {
            raw.extend_from_slice(format!("{{\"i\":{i},\"tag\":\"needle\"}}\n").as_bytes());
        }
        let doc = JsonDocument::open_sync(ByteSource::from_vec(raw), DocumentMode::Jsonl).unwrap();

        let mut found = Vec::new();
        let prog = search_with_callback(
            &doc,
            "needle",
            SearchOptions {
                case_sensitive: true,
                max_results: Some(25),
                batch_size: 10,
                snippet_chars: 40,
                ..Default::default()
            },
            Arc::new(AtomicBool::new(false)),
            |ev| {
                if let SearchEvent::Batch { matches, .. } = ev {
                    found.extend(matches);
                }
                true
            },
        )
        .unwrap();
        assert_eq!(found.len(), 25);
        assert_eq!(prog.total_matches, 25);
        assert!(prog.is_complete);

        // Cancellation via callback returning false after first batch.
        let cancel = Arc::new(AtomicBool::new(false));
        let mut early = Vec::new();
        let prog2 = search_with_callback(
            &doc,
            "needle",
            SearchOptions {
                case_sensitive: true,
                max_results: None,
                batch_size: 10,
                snippet_chars: 0,
                ..Default::default()
            },
            cancel,
            |ev| {
                if let SearchEvent::Batch { matches, .. } = ev {
                    early.extend(matches);
                    return false;
                }
                true
            },
        )
        .unwrap();
        assert!(prog2.cancelled);
        assert_eq!(early.len(), 10);
    }

    #[test]
    fn unicode_case_insensitive_preserves_exact_offsets_after_invalid_utf8() {
        let mut raw = Vec::new();
        raw.extend_from_slice(b"{\"bad\":\"");
        raw.extend_from_slice(&[0xff, 0xfe, 0x80]); // 3 invalid UTF-8 bytes
        raw.extend_from_slice(b"\"}\n{\"title\":\"");
        let expected_offset = raw.len() as u64;
        let expected_needle = "CAFÉ".as_bytes();
        raw.extend_from_slice(expected_needle);
        raw.extend_from_slice(b"\"}\n");

        let doc = JsonDocument::open_sync(ByteSource::from_vec(raw), DocumentMode::Jsonl).unwrap();
        let mut matches = Vec::new();
        search_with_callback(
            &doc,
            "café",
            SearchOptions {
                case_sensitive: false,
                ..Default::default()
            },
            Arc::new(AtomicBool::new(false)),
            |ev| {
                if let SearchEvent::Batch { matches: batch, .. } = ev {
                    matches.extend(batch);
                }
                true
            },
        )
        .unwrap();

        assert_eq!(matches.len(), 1);
        assert_eq!(matches[0].line_index, 1);
        assert_eq!(matches[0].byte_offset, expected_offset);
        assert_eq!(matches[0].byte_len, expected_needle.len());
    }

    #[test]
    fn caseless_non_ascii_classification_is_exhaustive() {
        for c in '\0'..=char::MAX {
            if is_caseless_non_ascii(c) {
                assert!(!c.is_ascii());
                assert!(
                    c.to_lowercase().eq([c]),
                    "caseless char U+{:04X} changed under to_lowercase()",
                    c as u32
                );
                assert!(
                    c.to_uppercase().eq([c]),
                    "caseless char U+{:04X} changed under to_uppercase()",
                    c as u32
                );
            } else {
                for lc in c.to_lowercase() {
                    if lc != c {
                        assert!(
                            !is_caseless_non_ascii(lc),
                            "char U+{:04X} lowercases to caseless U+{:04X}",
                            c as u32,
                            lc as u32
                        );
                    }
                }
                for uc in c.to_uppercase() {
                    if uc != c {
                        assert!(
                            !is_caseless_non_ascii(uc),
                            "char U+{:04X} uppercases to caseless U+{:04X}",
                            c as u32,
                            uc as u32
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn cjk_and_mixed_ascii_cjk_case_insensitive_search() {
        let data = concat!(
            "{\"id\":0,\"msg\":\"你好世界\"}\n",
            "{\"id\":1,\"msg\":\"HELLO 世界\"}\n",
            "{\"id\":2,\"msg\":\"hello 世界\"}\n",
        );
        let doc = JsonDocument::open_sync(ByteSource::from_slice(data.as_bytes()), DocumentMode::Jsonl)
            .unwrap();

        let mut cjk_matches = Vec::new();
        search_with_callback(
            &doc,
            "你好世界",
            SearchOptions {
                case_sensitive: false,
                ..Default::default()
            },
            Arc::new(AtomicBool::new(false)),
            |ev| {
                if let SearchEvent::Batch { matches, .. } = ev {
                    cjk_matches.extend(matches);
                }
                true
            },
        )
        .unwrap();
        assert_eq!(cjk_matches.len(), 1);
        assert_eq!(cjk_matches[0].line_index, 0);
        assert_eq!(
            &data.as_bytes()[cjk_matches[0].byte_offset as usize
                ..cjk_matches[0].byte_offset as usize + cjk_matches[0].byte_len],
            "你好世界".as_bytes()
        );

        let mut mixed_matches = Vec::new();
        search_with_callback(
            &doc,
            "hello 世界",
            SearchOptions {
                case_sensitive: false,
                ..Default::default()
            },
            Arc::new(AtomicBool::new(false)),
            |ev| {
                if let SearchEvent::Batch { matches, .. } = ev {
                    mixed_matches.extend(matches);
                }
                true
            },
        )
        .unwrap();
        assert_eq!(mixed_matches.len(), 2);
        assert_eq!(mixed_matches[0].line_index, 1);
        assert_eq!(mixed_matches[1].line_index, 2);
    }

    #[test]
    fn spawn_search_reuses_worker_across_repeated_and_cancelled_searches() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("reuse.jsonl");
        let mut raw = Vec::with_capacity(2 * 1024 * 1024);
        for i in 0..20_000 {
            raw.extend_from_slice(
                format!("{{\"i\":{i},\"status\":\"shipped\",\"msg\":\"payload_{i}\"}}\n").as_bytes(),
            );
        }
        std::fs::write(&path, &raw).expect("write temp jsonl");

        let source = ByteSource::from_file(&path).expect("open file");
        let doc = JsonDocument::open_sync(source, DocumentMode::Jsonl).expect("index jsonl");

        // Cancel several dense searches without draining the bounded channel (must not deadlock).
        for _ in 0..8 {
            let handle = spawn_search(
                doc.clone(),
                "shipped".to_string(),
                SearchOptions {
                    case_sensitive: false,
                    max_results: Some(10_000),
                    batch_size: 16,
                    snippet_chars: 0,
                    ..Default::default()
                },
            );
            // Explicitly test cancel-before-drop so bounded `try_send` must observe `cancel`.
            handle.cancel();
            thread::sleep(Duration::from_millis(2));
            drop(handle);
        }

        // Now run several full searches sequentially and verify exact counts.
        for iter in 0..6 {
            let query = format!("payload_{iter}");
            let handle = spawn_search(
                doc.clone(),
                query,
                SearchOptions {
                    case_sensitive: false,
                    max_results: Some(10_000),
                    batch_size: 64,
                    snippet_chars: 0,
                    ..Default::default()
                },
            );
            let mut found = Vec::new();
            while let Ok(ev) = handle.receiver.recv() {
                match ev {
                    SearchEvent::Batch { matches, .. } => found.extend(matches),
                    SearchEvent::Finished(_) => break,
                    SearchEvent::Error(e) => panic!("unexpected search error: {e}"),
                    SearchEvent::Progress(_) => {}
                }
            }
            assert!(!found.is_empty());
            assert_eq!(found[0].line_index, iter);
        }

        // Wait briefly for the worker to park and ensure pool retains at most 1 idle worker.
        thread::sleep(Duration::from_millis(10));
        let (lock, _) = worker_pool();
        let state = lock.lock().unwrap_or_else(|e| e.into_inner());
        assert!(
            state.idle.len() <= 1,
            "expected at most 1 idle search worker, found {}",
            state.idle.len()
        );
    }

    #[test]
    fn one_match_per_line_deduplicates_across_all_modes_and_chunk_boundaries() {
        // Line 0: "alpha" 3 times, "café" 3 times
        // Line 1: no match
        // Line 2: > 300 KiB huge line spanning > 1 search chunk with matches near start & end
        // Line 3: final line with "alpha" 2 times, "CAFÉ" 2 times
        let big_pad = "x".repeat(SEARCH_CHUNK_BYTES + 32 * 1024);
        let data = format!(
            "{{\"id\":0,\"a\":\"alpha alpha alpha\",\"u\":\"café CAFÉ café\"}}\n\
             {{\"id\":1,\"a\":\"nothing here\"}}\n\
             {{\"id\":2,\"a\":\"ALPHA\",\"u\":\"CAFÉ\",\"pad\":\"{big_pad}\",\"tail\":\"alpha café\"}}\n\
             {{\"id\":3,\"a\":\"alpha alpha\",\"u\":\"CAFÉ café\"}}\n"
        );
        let doc = JsonDocument::open_sync(ByteSource::from_slice(data.as_bytes()), DocumentMode::Jsonl)
            .unwrap();

        let collect_lines = |query: &str, case_sensitive: bool, one_per_line: bool| -> Vec<usize> {
            let mut lines = Vec::new();
            let prog = search_with_callback(
                &doc,
                query,
                SearchOptions {
                    case_sensitive,
                    max_results: Some(100),
                    batch_size: 2,
                    snippet_chars: 0,
                    one_match_per_line: one_per_line,
                },
                Arc::new(AtomicBool::new(false)),
                |ev| {
                    if let SearchEvent::Batch { matches, .. } = ev {
                        lines.extend(matches.into_iter().map(|m| m.line_index));
                    }
                    true
                },
            )
            .unwrap();
            assert!(prog.is_complete);
            lines
        };

        // Case-sensitive: line 0 (3x), line 2 (tail 1x), line 3 (2x)
        assert_eq!(collect_lines("alpha", true, false), vec![0, 0, 0, 2, 3, 3]);
        assert_eq!(collect_lines("alpha", true, true), vec![0, 2, 3]);

        // ASCII case-insensitive: line 0 (3x), line 2 (2x across chunk boundary), line 3 (2x)
        assert_eq!(collect_lines("alpha", false, false), vec![0, 0, 0, 2, 2, 3, 3]);
        assert_eq!(collect_lines("alpha", false, true), vec![0, 2, 3]);

        // Cased Unicode case-insensitive: line 0 (3x), line 2 (2x across chunk boundary), line 3 (2x)
        assert_eq!(collect_lines("café", false, false), vec![0, 0, 0, 2, 2, 3, 3]);
        assert_eq!(collect_lines("café", false, true), vec![0, 2, 3]);
    }
}
