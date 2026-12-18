//! JSONL / single-JSON document abstraction and incremental SIMD line indexer.
//!
//! Features:
//! - Auto-detection of line-delimited JSONL vs single-document (including pretty-printed) JSON.
//! - Fast SIMD newline scanning (`memchr::memchr_iter`) producing a compact `Vec<u64>` index
//!   (8 bytes per record) that skips empty lines and handles `\r\n` and missing trailing newlines.
//! - Incremental background indexing with lock-free atomic progress reporting and cancellation.
//! - Resilience to malformed lines (every line is addressable regardless of JSON validity).

use std::io;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, RwLock};
use std::thread;

use memchr::{memchr, memchr_iter};

use super::scanner::{is_json_ws, skip_container_cursor, trim_json_span};
use super::source::{ByteSource, ByteSpan, SourceCursor};

/// Chunk size (256 KiB) for incremental background newline scanning.
/// Fits comfortably inside L2 cache for SIMD `memchr` while keeping peak scratch
/// RAM small and avoiding large glibc arena growth.
const INDEX_CHUNK_BYTES: usize = 256 * 1024;

/// Initial synchronous pre-index cap (256 KiB) for instant first-frame rows in background mode.
const INITIAL_SYNC_PREINDEX_BYTES: usize = 256 * 1024;

/// Maximum first-line length for full balanced-brace check during mode auto-detection.
const DETECT_BALANCED_LIMIT: u64 = 64 * 1024;

/// Document parsing mode requested by the caller.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum DocumentMode {
    /// Automatically detect whether the source is JSONL or a single JSON document.
    #[default]
    Auto,
    /// Force line-delimited JSONL mode.
    Jsonl,
    /// Force single-document JSON mode.
    SingleJson,
}

/// Resolved document mode after auto-detection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DetectedMode {
    Jsonl,
    SingleJson,
}

/// Lock-free snapshot of background line-indexing progress.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IndexProgress {
    pub indexed_lines: u64,
    pub indexed_bytes: u64,
    pub total_bytes: u64,
    pub is_complete: bool,
    pub cancelled: bool,
}

impl IndexProgress {
    /// Progress fraction in `0.0..=1.0`.
    pub fn fraction(&self) -> f64 {
        if self.is_complete || self.total_bytes == 0 {
            1.0
        } else {
            (self.indexed_bytes as f64 / self.total_bytes as f64).clamp(0.0, 1.0)
        }
    }
}

struct LineIndexData {
    /// Byte offsets where each non-empty record begins (8 bytes per line).
    starts: Vec<u64>,
    /// Exclusive byte offset covering all committed records in `starts`.
    committed_end: u64,
}

struct DocumentInner {
    source: ByteSource,
    mode: DetectedMode,
    index: RwLock<LineIndexData>,
    indexed_lines: AtomicU64,
    indexed_bytes: AtomicU64,
    total_bytes: u64,
    is_complete: AtomicBool,
    cancelled: Arc<AtomicBool>,
    error: Mutex<Option<String>>,
    completion_lock: Mutex<bool>,
    completion_cv: Condvar,
}

impl Drop for DocumentInner {
    fn drop(&mut self) {
        self.cancelled.store(true, Ordering::Relaxed);
    }
}

/// Thread-safe, cheaply cloneable JSON / JSONL document with lazy line access
/// and optional incremental background indexing.
#[derive(Clone)]
pub struct JsonDocument {
    inner: Arc<DocumentInner>,
}

impl std::fmt::Debug for JsonDocument {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("JsonDocument")
            .field("mode", &self.inner.mode)
            .field("progress", &self.progress())
            .finish()
    }
}

/// Auto-detects whether `source` is JSONL or a single JSON document.
///
/// Heuristic:
/// - Skips optional UTF-8 BOM and leading blank lines to inspect the first non-empty line.
/// - If line 1 starts with `{` or `[` and does **not** complete a balanced top-level
///   value on line 1, checks that the document closes with the matching delimiter and
///   that line 1 -> line 2 forms a valid JSON continuation (distinguishing pretty-printed
///   JSON from a malformed line 1 in a JSONL file). If so, returns [`DetectedMode::SingleJson`].
/// - Otherwise returns [`DetectedMode::Jsonl`].
pub fn detect_document_mode(source: &ByteSource) -> io::Result<DetectedMode> {
    let total = source.len();
    if total == 0 {
        return Ok(DetectedMode::Jsonl);
    }

    let bom_start = skip_utf8_bom(source)?;
    let Some((first_line_span, after_first_nl)) = find_next_non_empty_line(source, bom_start)?
    else {
        return Ok(DetectedMode::Jsonl);
    };

    let trimmed = trim_json_span(source, first_line_span)?;
    if trimmed.is_empty() {
        return Ok(DetectedMode::Jsonl);
    }

    let first_byte = source.read_byte(trimmed.start)?.unwrap_or(0);
    if first_byte != b'{' && first_byte != b'[' {
        return Ok(DetectedMode::Jsonl);
    }

    let expected_close = if first_byte == b'{' { b'}' } else { b']' };

    // Check if line 1 already completes a top-level value on its own.
    let completes_on_line_1 = if trimmed.len() <= DETECT_BALANCED_LIMIT {
        let mut sc = SourceCursor::new(source, trimmed.end);
        matches!(skip_container_cursor(&mut sc, trimmed.start)?, Ok(end) if end == trimmed.end)
    } else {
        source.read_byte(trimmed.end - 1)? == Some(expected_close)
    };

    if completes_on_line_1 {
        return Ok(DetectedMode::Jsonl);
    }

    // Line 1 started `{` or `[` and did NOT complete on line 1.
    // Find the next non-empty line (if any).
    let Some((second_line_span, _)) = find_next_non_empty_line(source, after_first_nl)? else {
        // Single incomplete line in the whole file -> treat as JSONL (renders as Invalid line 1).
        return Ok(DetectedMode::Jsonl);
    };

    // Check that the whole document's last non-whitespace byte matches the closing delimiter.
    let doc_trimmed = trim_json_span(source, ByteSpan::new(bom_start, total))?;
    let doc_last = source.read_byte(doc_trimmed.end.saturating_sub(1))?;
    if doc_last != Some(expected_close) {
        return Ok(DetectedMode::Jsonl);
    }

    // Verify line 1 -> line 2 looks like valid multi-line JSON continuation
    // (rather than e.g. `{"broken": 1\n{"ok": 2}`).
    let line1_last = source.read_byte(trimmed.end - 1)?.unwrap_or(0);
    let second_trimmed = trim_json_span(source, second_line_span)?;
    let line2_first = source.read_byte(second_trimmed.start)?.unwrap_or(0);

    let valid_continuation = matches!(line1_last, b'{' | b'[' | b',' | b':')
        || matches!(line2_first, b'}' | b']' | b',' | b':');

    if valid_continuation {
        Ok(DetectedMode::SingleJson)
    } else {
        Ok(DetectedMode::Jsonl)
    }
}

impl JsonDocument {
    /// Opens a document and indexes all lines synchronously before returning.
    pub fn open_sync(source: ByteSource, mode: DocumentMode) -> io::Result<Self> {
        let detected = resolve_mode(&source, mode)?;
        let total_bytes = source.len();
        let cancel = Arc::new(AtomicBool::new(false));

        if detected == DetectedMode::SingleJson {
            return Self::build_single_json(source, cancel);
        }

        let bom_start = skip_utf8_bom(&source)?;
        let mut scanner = LineChunkScanner::new(bom_start);
        let mut starts = Vec::new();
        let mut offset = bom_start;
        let mut read_buf = if source.is_file_backed() {
            vec![0u8; INDEX_CHUNK_BYTES]
        } else {
            Vec::new()
        };

        let mut batch = Vec::new();
        while offset < total_bytes {
            batch.clear();
            let next_offset =
                scan_one_chunk(&source, offset, INDEX_CHUNK_BYTES, &mut read_buf, &mut scanner, &mut batch)?;
            starts.extend_from_slice(&batch);
            offset = next_offset;
        }
        scanner.finish(total_bytes, &mut starts);

        let line_count = starts.len() as u64;
        let inner = Arc::new(DocumentInner {
            source,
            mode: DetectedMode::Jsonl,
            index: RwLock::new(LineIndexData {
                starts,
                committed_end: total_bytes,
            }),
            indexed_lines: AtomicU64::new(line_count),
            indexed_bytes: AtomicU64::new(total_bytes),
            total_bytes,
            is_complete: AtomicBool::new(true),
            cancelled: cancel,
            error: Mutex::new(None),
            completion_lock: Mutex::new(true),
            completion_cv: Condvar::new(),
        });

        Ok(Self { inner })
    }

    /// Opens a document immediately and indexes lines incrementally on a background thread.
    ///
    /// Indexes a small initial prefix synchronously (256 KiB) so callers can display
    /// initial rows on frame 1 while multi-GB files continue indexing in the background.
    pub fn open_background(source: ByteSource, mode: DocumentMode) -> io::Result<Self> {
        Self::open_background_with_cancel(source, mode, Arc::new(AtomicBool::new(false)))
    }

    /// Same as [`Self::open_background`], using a caller-supplied cancellation token.
    pub fn open_background_with_cancel(
        source: ByteSource,
        mode: DocumentMode,
        cancel: Arc<AtomicBool>,
    ) -> io::Result<Self> {
        let detected = resolve_mode(&source, mode)?;
        let total_bytes = source.len();

        if detected == DetectedMode::SingleJson {
            return Self::build_single_json(source, cancel);
        }

        let bom_start = skip_utf8_bom(&source)?;
        let mut scanner = LineChunkScanner::new(bom_start);
        let mut initial_starts = Vec::new();
        let mut read_buf = if source.is_file_backed() {
            vec![0u8; INITIAL_SYNC_PREINDEX_BYTES]
        } else {
            Vec::new()
        };

        let mut offset = bom_start;
        if offset < total_bytes {
            offset = scan_one_chunk(
                &source,
                offset,
                INITIAL_SYNC_PREINDEX_BYTES,
                &mut read_buf,
                &mut scanner,
                &mut initial_starts,
            )?;
        }

        let done_immediately = offset >= total_bytes;
        let committed_end = if done_immediately {
            scanner.finish(total_bytes, &mut initial_starts);
            total_bytes
        } else {
            scanner.committed_end()
        };

        let initial_lines = initial_starts.len() as u64;
        let inner = Arc::new(DocumentInner {
            source,
            mode: DetectedMode::Jsonl,
            index: RwLock::new(LineIndexData {
                starts: initial_starts,
                committed_end,
            }),
            indexed_lines: AtomicU64::new(initial_lines),
            indexed_bytes: AtomicU64::new(offset),
            total_bytes,
            is_complete: AtomicBool::new(done_immediately),
            cancelled: cancel,
            error: Mutex::new(None),
            completion_lock: Mutex::new(done_immediately),
            completion_cv: Condvar::new(),
        });

        if !done_immediately {
            let bg = Arc::clone(&inner);
            thread::Builder::new()
                .name("sparrow-jsonl-indexer".to_string())
                .spawn(move || {
                    run_background_indexer(bg, offset, scanner);
                })
                .map_err(io::Error::other)?;
        }

        Ok(Self { inner })
    }

    fn build_single_json(source: ByteSource, cancel: Arc<AtomicBool>) -> io::Result<Self> {
        let total_bytes = source.len();
        let bom_start = skip_utf8_bom(&source)?;
        let trimmed = trim_json_span(&source, ByteSpan::new(bom_start, total_bytes))?;
        let starts = if trimmed.is_empty() {
            Vec::new()
        } else {
            vec![trimmed.start]
        };
        let line_count = starts.len() as u64;
        let committed_end = if trimmed.is_empty() {
            total_bytes
        } else {
            trimmed.end
        };

        Ok(Self {
            inner: Arc::new(DocumentInner {
                source,
                mode: DetectedMode::SingleJson,
                index: RwLock::new(LineIndexData {
                    starts,
                    committed_end,
                }),
                indexed_lines: AtomicU64::new(line_count),
                indexed_bytes: AtomicU64::new(total_bytes),
                total_bytes,
                is_complete: AtomicBool::new(true),
                cancelled: cancel,
                error: Mutex::new(None),
                completion_lock: Mutex::new(true),
                completion_cv: Condvar::new(),
            }),
        })
    }

    /// Underlying read-only [`ByteSource`].
    #[inline]
    pub fn source(&self) -> &ByteSource {
        &self.inner.source
    }

    /// Resolved document mode (`Jsonl` or `SingleJson`).
    #[inline]
    pub fn detected_mode(&self) -> DetectedMode {
        self.inner.mode
    }

    /// Lock-free indexing progress snapshot.
    #[inline]
    pub fn progress(&self) -> IndexProgress {
        IndexProgress {
            indexed_lines: self.inner.indexed_lines.load(Ordering::Acquire),
            indexed_bytes: self.inner.indexed_bytes.load(Ordering::Acquire),
            total_bytes: self.inner.total_bytes,
            is_complete: self.inner.is_complete.load(Ordering::Acquire),
            cancelled: self.inner.cancelled.load(Ordering::Relaxed),
        }
    }

    /// Returns any I/O error encountered during background indexing.
    pub fn error(&self) -> Option<String> {
        self.inner.error.lock().ok().and_then(|g| g.clone())
    }

    /// Number of currently indexed top-level records (lines in JSONL mode, `0` or `1` in SingleJson mode).
    #[inline]
    pub fn line_count(&self) -> usize {
        self.inner.indexed_lines.load(Ordering::Acquire) as usize
    }

    /// Returns the trimmed byte span for the 0-based `line_index`, in O(1) time.
    ///
    /// Returns `None` if `line_index >= self.line_count()`.
    pub fn line_span(&self, line_index: usize) -> Option<ByteSpan> {
        let (start, raw_end) = {
            let guard = self.inner.index.read().ok()?;
            let start = *guard.starts.get(line_index)?;
            let raw_end = guard
                .starts
                .get(line_index + 1)
                .copied()
                .unwrap_or(guard.committed_end);
            (start, raw_end)
        };

        let end = trim_trailing_ws(&self.inner.source, start, raw_end).unwrap_or(raw_end);
        Some(ByteSpan::new(start, end))
    }

    /// Returns the byte offset where `line_index + 1` starts (or `total_bytes`
    /// if `line_index` is the final line and indexing is complete), without
    /// touching the underlying file or mmap.
    ///
    /// Returns `None` if background indexing has not yet indexed past `line_index`.
    pub fn next_line_start(&self, line_index: usize) -> Option<u64> {
        let guard = self.inner.index.read().ok()?;
        if let Some(&next_start) = guard.starts.get(line_index + 1) {
            return Some(next_start);
        }
        if self.inner.is_complete.load(Ordering::Acquire) && line_index < guard.starts.len() {
            return Some(self.inner.total_bytes);
        }
        None
    }

    /// Maps a `byte_offset` in the underlying [`ByteSource`] to its 0-based
    /// line/record index via binary search (`O(log N)`).
    ///
    /// Returns `None` if no lines are indexed or if `byte_offset` lies in the
    /// still-unindexed tail while background indexing is in progress.
    pub fn line_for_offset(&self, byte_offset: u64) -> Option<usize> {
        let guard = self.inner.index.read().ok()?;
        if guard.starts.is_empty() {
            return None;
        }
        let is_complete = self.inner.is_complete.load(Ordering::Acquire);
        if !is_complete && byte_offset >= guard.committed_end {
            return None;
        }
        let pos = guard.starts.partition_point(|&s| s <= byte_offset);
        Some(pos.saturating_sub(1))
    }

    /// Requests cancellation of background indexing.
    #[inline]
    pub fn cancel_indexing(&self) {
        self.inner.cancelled.store(true, Ordering::Relaxed);
    }

    /// Returns a clone of the cancellation flag used by background indexing.
    #[inline]
    pub fn cancel_token(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.inner.cancelled)
    }

    /// Blocks until background indexing finishes or is cancelled.
    pub fn wait_for_indexing(&self) {
        if self.inner.is_complete.load(Ordering::Acquire) {
            return;
        }
        let Ok(mut done) = self.inner.completion_lock.lock() else {
            return;
        };
        while !*done {
            done = match self.inner.completion_cv.wait(done) {
                Ok(g) => g,
                Err(_) => return,
            };
        }
    }
}

fn resolve_mode(source: &ByteSource, mode: DocumentMode) -> io::Result<DetectedMode> {
    match mode {
        DocumentMode::Auto => detect_document_mode(source),
        DocumentMode::Jsonl => Ok(DetectedMode::Jsonl),
        DocumentMode::SingleJson => Ok(DetectedMode::SingleJson),
    }
}

fn run_background_indexer(inner: Arc<DocumentInner>, mut offset: u64, mut scanner: LineChunkScanner) {
    let total = inner.total_bytes;
    let mut read_buf = if inner.source.is_file_backed() {
        vec![0u8; INDEX_CHUNK_BYTES]
    } else {
        Vec::new()
    };

    let mut batch = Vec::new();
    while offset < total {
        if inner.cancelled.load(Ordering::Relaxed) {
            break;
        }

        batch.clear();
        match scan_one_chunk(
            &inner.source,
            offset,
            INDEX_CHUNK_BYTES,
            &mut read_buf,
            &mut scanner,
            &mut batch,
        ) {
            Ok(next_offset) => {
                offset = next_offset;
                let reached_eof = offset >= total;
                if reached_eof {
                    scanner.finish(total, &mut batch);
                }
                let committed_end = if reached_eof {
                    total
                } else {
                    scanner.committed_end()
                };

                let new_total_lines = {
                    let mut guard = inner.index.write().unwrap_or_else(|e| e.into_inner());
                    if !batch.is_empty() {
                        guard.starts.extend_from_slice(&batch);
                    }
                    guard.committed_end = committed_end;
                    guard.starts.len() as u64
                };

                inner.indexed_lines.store(new_total_lines, Ordering::Release);
                inner.indexed_bytes.store(offset, Ordering::Release);
            }
            Err(err) => {
                if let Ok(mut e) = inner.error.lock() {
                    *e = Some(err.to_string());
                }
                break;
            }
        }
    }

    let completed = offset >= total && !inner.cancelled.load(Ordering::Relaxed);
    inner.is_complete.store(completed, Ordering::Release);

    if let Ok(mut done) = inner.completion_lock.lock() {
        *done = true;
        inner.completion_cv.notify_all();
    }
}

/// Stateful chunked newline scanner that uses `memchr::memchr_iter(b'\n', ...)`
/// and skips empty / whitespace-only lines cleanly across chunk boundaries.
struct LineChunkScanner {
    cur_line_start: u64,
    cur_line_has_non_ws: bool,
    committed_end: u64,
}

impl LineChunkScanner {
    fn new(start_offset: u64) -> Self {
        Self {
            cur_line_start: start_offset,
            cur_line_has_non_ws: false,
            committed_end: start_offset,
        }
    }

    #[inline]
    fn committed_end(&self) -> u64 {
        self.committed_end
    }

    fn feed(&mut self, chunk_base: u64, chunk: &[u8], out_starts: &mut Vec<u64>) {
        let mut seg_start = 0usize;
        for nl_rel in memchr_iter(b'\n', chunk) {
            if !self.cur_line_has_non_ws {
                self.cur_line_has_non_ws = has_non_ws(&chunk[seg_start..nl_rel]);
            }
            let next_line_start = chunk_base + nl_rel as u64 + 1;
            if self.cur_line_has_non_ws {
                out_starts.push(self.cur_line_start);
            }
            self.committed_end = next_line_start;
            self.cur_line_start = next_line_start;
            self.cur_line_has_non_ws = false;
            seg_start = nl_rel + 1;
        }

        if seg_start < chunk.len() && !self.cur_line_has_non_ws {
            self.cur_line_has_non_ws = has_non_ws(&chunk[seg_start..]);
        }
    }

    fn finish(&mut self, total_bytes: u64, out_starts: &mut Vec<u64>) {
        if self.cur_line_has_non_ws {
            out_starts.push(self.cur_line_start);
            self.cur_line_has_non_ws = false;
        }
        self.committed_end = total_bytes;
    }
}

#[inline]
fn has_non_ws(slice: &[u8]) -> bool {
    slice.iter().any(|&b| !is_json_ws(b))
}

fn scan_one_chunk(
    source: &ByteSource,
    offset: u64,
    chunk_size: usize,
    read_buf: &mut [u8],
    scanner: &mut LineChunkScanner,
    out_starts: &mut Vec<u64>,
) -> io::Result<u64> {
    let total = source.len();
    if offset >= total {
        return Ok(total);
    }

    if !source.is_file_backed() {
        if let Some(bytes) = source.as_bytes() {
            let start = offset as usize;
            let end = (start + chunk_size).min(bytes.len());
            scanner.feed(offset, &bytes[start..end], out_starts);
            return Ok(end as u64);
        }
    }

    let want = ((total - offset).min(chunk_size as u64) as usize).min(read_buf.len());
    let n = source.read_sequential_into(offset, &mut read_buf[..want])?;
    if n == 0 {
        return Ok(total);
    }
    scanner.feed(offset, &read_buf[..n], out_starts);
    Ok(offset + n as u64)
}

fn skip_utf8_bom(source: &ByteSource) -> io::Result<u64> {
    if source.len() >= 3 {
        let mut bom = [0u8; 3];
        if source.read_into(0, &mut bom)? == 3 && bom == [0xEF, 0xBB, 0xBF] {
            return Ok(3);
        }
    }
    Ok(0)
}

/// Finds the next non-empty line starting at or after `from`, returning
/// `Some((line_span_without_newline, offset_after_newline))`.
fn find_next_non_empty_line(
    source: &ByteSource,
    mut pos: u64,
) -> io::Result<Option<(ByteSpan, u64)>> {
    let total = source.len();
    let mut sc = SourceCursor::new(source, total);

    while pos < total {
        let line_start = pos;
        let mut has_content = false;
        let mut line_end = total;
        let mut next_pos = total;

        while pos < total {
            let slice = sc.slice_from(pos)?;
            if slice.is_empty() {
                break;
            }
            if let Some(nl_rel) = memchr(b'\n', slice) {
                if !has_content {
                    has_content = has_non_ws(&slice[..nl_rel]);
                }
                line_end = pos + nl_rel as u64;
                next_pos = line_end + 1;
                break;
            } else {
                if !has_content {
                    has_content = has_non_ws(slice);
                }
                pos += slice.len() as u64;
            }
        }

        if has_content {
            // Strip optional trailing `\r`.
            if line_end > line_start && source.read_byte(line_end - 1)? == Some(b'\r') {
                line_end -= 1;
            }
            return Ok(Some((ByteSpan::new(line_start, line_end), next_pos)));
        }
        pos = next_pos;
    }

    Ok(None)
}

/// Trims trailing ASCII whitespace backwards from `end` down to `start` in O(trailing_ws).
fn trim_trailing_ws(source: &ByteSource, start: u64, mut end: u64) -> io::Result<u64> {
    if end <= start {
        return Ok(start);
    }
    if let Some(bytes) = source.as_bytes() {
        let s = start as usize;
        let mut e = (end as usize).min(bytes.len());
        while e > s && is_json_ws(bytes[e - 1]) {
            e -= 1;
        }
        return Ok(e as u64);
    }

    let mut buf = [0u8; 128];
    while end > start {
        let want = (end - start).min(buf.len() as u64) as usize;
        let read_start = end - want as u64;
        let n = source.read_into(read_start, &mut buf[..want])?;
        if n == 0 {
            break;
        }
        for &b in buf[..n].iter().rev() {
            if is_json_ws(b) {
                end -= 1;
            } else {
                return Ok(end);
            }
        }
    }
    Ok(end)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn auto_detect_pretty_json_vs_jsonl() {
        let pretty_obj = "{\n  \"a\": 1,\n  \"b\": [1, 2]\n}\n";
        assert_eq!(
            detect_document_mode(&ByteSource::from_slice(pretty_obj.as_bytes())).unwrap(),
            DetectedMode::SingleJson
        );

        let pretty_arr = "[\n  {\"id\": 1},\n  {\"id\": 2}\n]";
        assert_eq!(
            detect_document_mode(&ByteSource::from_slice(pretty_arr.as_bytes())).unwrap(),
            DetectedMode::SingleJson
        );

        let jsonl = "{\"id\": 1}\n{\"id\": 2}\n";
        assert_eq!(
            detect_document_mode(&ByteSource::from_slice(jsonl.as_bytes())).unwrap(),
            DetectedMode::Jsonl
        );

        let broken_first_jsonl = "{\"broken\": 1\n{\"ok\": 2}\n";
        assert_eq!(
            detect_document_mode(&ByteSource::from_slice(broken_first_jsonl.as_bytes())).unwrap(),
            DetectedMode::Jsonl
        );
    }

    #[test]
    fn jsonl_handles_crlf_empty_lines_bom_and_no_trailing_newline() {
        let raw = "\u{FEFF}\r\n  \r\n{\"a\": 1}\r\n\n{\"b\": 2}\n   \n{\"c\": 3}";
        let doc = JsonDocument::open_sync(ByteSource::from_slice(raw.as_bytes()), DocumentMode::Auto)
            .unwrap();
        assert_eq!(doc.detected_mode(), DetectedMode::Jsonl);
        assert_eq!(doc.line_count(), 3);

        let s0 = doc.source().read_slice(doc.line_span(0).unwrap()).unwrap();
        let s1 = doc.source().read_slice(doc.line_span(1).unwrap()).unwrap();
        let s2 = doc.source().read_slice(doc.line_span(2).unwrap()).unwrap();
        assert_eq!(&*s0, br#"{"a": 1}"#);
        assert_eq!(&*s1, br#"{"b": 2}"#);
        assert_eq!(&*s2, br#"{"c": 3}"#);

        // Offset-to-line lookup.
        let sp1 = doc.line_span(1).unwrap();
        assert_eq!(doc.line_for_offset(sp1.start), Some(1));
        assert_eq!(doc.line_for_offset(sp1.start + 3), Some(1));
    }

    #[test]
    fn background_indexing_completes_and_matches_sync() {
        let mut buf = Vec::new();
        for i in 0..20_000 {
            buf.extend_from_slice(format!("{{\"i\":{i},\"msg\":\"row-{i}\"}}\n").as_bytes());
        }
        let src = ByteSource::from_vec(buf);
        let doc = JsonDocument::open_background(src, DocumentMode::Jsonl).unwrap();
        doc.wait_for_indexing();

        let p = doc.progress();
        assert!(p.is_complete);
        assert!(!p.cancelled);
        assert_eq!(p.indexed_lines, 20_000);
        assert_eq!(doc.line_count(), 20_000);
        let last = doc.source().read_slice(doc.line_span(19_999).unwrap()).unwrap();
        assert_eq!(&*last, br#"{"i":19999,"msg":"row-19999"}"#);
    }
}
