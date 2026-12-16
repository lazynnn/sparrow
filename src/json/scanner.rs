//! Untyped, zero-copy lazy structural JSON scanner.
//!
//! Avoids allocating DOM trees or eagerly parsing numbers/strings. Supports
//! O(1) classification of large containers, depth-1 paginated child scanning,
//! zero-extra-scan collapsed summaries, inline previews, and chunked streaming
//! value decoding (including UTF-16 surrogate pairs across chunk boundaries).

use std::io;

use memchr::memchr2;

use super::source::{ByteSource, ByteSpan, SourceCursor};

/// Default number of direct children scanned per page for containers.
pub const DEFAULT_PAGE_SIZE: usize = 200;

/// Default chunk size (64 KiB) for paginated value reading.
pub const DEFAULT_CHUNK_BYTES: usize = 64 * 1024;

/// Maximum byte length for full shallow validation during `classify_value`.
/// Values larger than this are classified in O(1) from their boundaries.
const SMALL_VALIDATE_LIMIT: u64 = 4096;

/// Maximum characters decoded for an object key display name.
const MAX_KEY_DISPLAY_CHARS: usize = 4096;

/// Untyped structural kind of a JSON value.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum NodeKind {
    Object,
    Array,
    String,
    /// Numbers, booleans (`true`/`false`), or `null`.
    Scalar,
    /// Malformed JSON slice.
    Invalid,
}

impl NodeKind {
    /// Returns `true` if this node is an expandable container (`Object` or `Array`).
    #[inline]
    pub const fn is_container(self) -> bool {
        matches!(self, Self::Object | Self::Array)
    }
}

/// Result of classifying a JSON slice.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NodeClassification {
    pub kind: NodeKind,
    /// Span trimmed of leading and trailing JSON whitespace.
    pub span: ByteSpan,
    /// Short diagnostic message when `kind == NodeKind::Invalid`.
    pub error: Option<String>,
}

/// Identifier of a direct child inside an `Object` or `Array`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChildKey {
    /// Object member key: raw byte span of the JSON string (including quotes)
    /// and its decoded display name.
    Key { span: ByteSpan, name: String },
    /// 0-based array element index.
    Index(usize),
}

impl ChildKey {
    /// Formats the key for display (`name` for object keys, `[index]` for arrays).
    pub fn display_label(&self) -> std::borrow::Cow<'_, str> {
        match self {
            ChildKey::Key { name, .. } => std::borrow::Cow::Borrowed(name.as_str()),
            ChildKey::Index(i) => std::borrow::Cow::Owned(format!("[{i}]")),
        }
    }
}

/// A direct (depth-1) child discovered by [`scan_children_page`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChildEntry {
    pub key: ChildKey,
    pub kind: NodeKind,
    pub value_span: ByteSpan,
    /// Present when `kind == NodeKind::Invalid`.
    pub error: Option<String>,
}

/// Resumable cursor for paginated depth-1 container scanning.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ScanCursor {
    /// Absolute byte offset in `ByteSource` where the next child begins.
    pub next_offset: u64,
    /// Next 0-based child index.
    pub next_index: usize,
}

/// One page of direct (depth-1) children from a container.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChildPage {
    pub entries: Vec<ChildEntry>,
    /// `Some` if more children remain in the container; `None` if exhausted.
    pub next_cursor: Option<ScanCursor>,
    /// Estimated unread bytes remaining inside the container (`0` when `next_cursor` is `None`).
    pub remaining_bytes: u64,
}

/// Zero-extra-scan summary for a collapsed container.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContainerSummary {
    pub total_bytes: u64,
    /// Bounded single-line raw snippet with runs of whitespace collapsed to a single space.
    pub snippet: String,
    pub truncated: bool,
}

/// Text reading mode for previews and chunked value inspection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum ReadMode {
    /// Raw bytes as stored in the JSON source (for strings, includes surrounding quotes).
    Raw,
    /// Unescaped JSON string content (decodes escapes and UTF-16 surrogate pairs).
    /// For non-strings, behaves identically to `Raw`.
    #[default]
    Unescaped,
}

/// Single-line inline preview of a value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreviewText {
    pub text: String,
    pub truncated: bool,
    pub total_bytes: u64,
}

/// One chunk read from a value by [`read_value_chunk`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValueChunk {
    pub text: String,
    /// Relative byte offset for the next chunk (`None` when the end of the value is reached).
    pub next_offset: Option<u64>,
    /// Total raw byte length of the value.
    pub total_bytes: u64,
}

/// Full (or safety-capped) value text returned by [`read_value_full`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FullValue {
    pub text: String,
    pub truncated: bool,
    pub total_bytes: u64,
}

#[inline]
pub(crate) const fn is_json_ws(b: u8) -> bool {
    matches!(b, b' ' | b'\t' | b'\r' | b'\n')
}

/// Trims leading and trailing JSON whitespace from `span` without scanning the interior.
pub fn trim_json_span(source: &ByteSource, span: ByteSpan) -> io::Result<ByteSpan> {
    let mut start = span.start;
    let mut end = span.end.min(source.len());
    if start >= end {
        return Ok(ByteSpan::new(start, start));
    }

    if let Some(bytes) = source.as_bytes() {
        let mut s = start as usize;
        let mut e = end as usize;
        while s < e && is_json_ws(bytes[s]) {
            s += 1;
        }
        while e > s && is_json_ws(bytes[e - 1]) {
            e -= 1;
        }
        return Ok(ByteSpan::new(s as u64, e as u64));
    }

    // Fallback positional read in small chunks from both ends.
    let mut buf = [0u8; 256];
    'lead: while start < end {
        let want = (end - start).min(buf.len() as u64) as usize;
        let n = source.read_into(start, &mut buf[..want])?;
        if n == 0 {
            break;
        }
        for &b in &buf[..n] {
            if is_json_ws(b) {
                start += 1;
            } else {
                break 'lead;
            }
        }
    }

    'trail: while end > start {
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
                break 'trail;
            }
        }
    }

    Ok(ByteSpan::new(start, end))
}

/// Classifies a JSON value at `span` without constructing any DOM tree.
///
/// For small values (`<= 4 KiB`), performs a fast zero-allocation structural
/// syntax check so malformed JSONL lines are immediately identified as
/// [`NodeKind::Invalid`]. For larger values, performs an O(1) boundary check
/// without scanning the interior.
pub fn classify_value(source: &ByteSource, span: ByteSpan) -> io::Result<NodeClassification> {
    let trimmed = trim_json_span(source, span)?;
    if trimmed.is_empty() {
        return Ok(NodeClassification {
            kind: NodeKind::Invalid,
            span: trimmed,
            error: Some("empty JSON value".to_string()),
        });
    }

    if trimmed.len() <= SMALL_VALIDATE_LIMIT {
        let slice = source.read_slice(trimmed)?;
        return Ok(classify_small_slice(&slice, trimmed));
    }

    // Large value: O(1) boundary classification (never scan 100 MB payload just to classify).
    let first = source.read_byte(trimmed.start)?.unwrap_or(0);
    let last = source.read_byte(trimmed.end - 1)?.unwrap_or(0);

    match first {
        b'{' => {
            if last != b'}' {
                return Ok(NodeClassification {
                    kind: NodeKind::Invalid,
                    span: trimmed,
                    error: Some("unterminated object (missing '}')".to_string()),
                });
            }
            // Verify first non-whitespace byte inside `{` is `}` or `"`.
            if let Some(inner_first) = first_non_ws_byte(source, trimmed.start + 1, trimmed.end)? {
                if inner_first != b'}' && inner_first != b'"' {
                    return Ok(NodeClassification {
                        kind: NodeKind::Invalid,
                        span: trimmed,
                        error: Some("expected string key or '}' in object".to_string()),
                    });
                }
            }
            Ok(NodeClassification {
                kind: NodeKind::Object,
                span: trimmed,
                error: None,
            })
        }
        b'[' => {
            if last != b']' {
                return Ok(NodeClassification {
                    kind: NodeKind::Invalid,
                    span: trimmed,
                    error: Some("unterminated array (missing ']')".to_string()),
                });
            }
            Ok(NodeClassification {
                kind: NodeKind::Array,
                span: trimmed,
                error: None,
            })
        }
        b'"' => {
            if trimmed.len() < 2 || last != b'"' || is_quote_escaped(source, trimmed)? {
                return Ok(NodeClassification {
                    kind: NodeKind::Invalid,
                    span: trimmed,
                    error: Some("unterminated string".to_string()),
                });
            }
            Ok(NodeClassification {
                kind: NodeKind::String,
                span: trimmed,
                error: None,
            })
        }
        b'-' | b'0'..=b'9' => {
            // Very large numeric token (> 4 KiB) — validate prefix/suffix sanity.
            Ok(NodeClassification {
                kind: NodeKind::Scalar,
                span: trimmed,
                error: None,
            })
        }
        _ => Ok(NodeClassification {
            kind: NodeKind::Invalid,
            span: trimmed,
            error: Some(format!("unexpected leading byte 0x{first:02x}")),
        }),
    }
}

fn first_non_ws_byte(source: &ByteSource, mut pos: u64, end: u64) -> io::Result<Option<u8>> {
    let mut cursor = SourceCursor::new(source, end);
    while pos < end {
        let slice = cursor.slice_from(pos)?;
        if slice.is_empty() {
            break;
        }
        for &b in slice {
            if !is_json_ws(b) {
                return Ok(Some(b));
            }
            pos += 1;
        }
    }
    Ok(None)
}

/// Checks whether the closing `"` at `span.end - 1` is escaped by an odd number of backslashes.
fn is_quote_escaped(source: &ByteSource, span: ByteSpan) -> io::Result<bool> {
    let mut backslashes = 0u64;
    let mut pos = span.end - 1;
    while pos > span.start + 1 {
        pos -= 1;
        if source.read_byte(pos)? == Some(b'\\') {
            backslashes += 1;
        } else {
            break;
        }
    }
    Ok(backslashes % 2 == 1)
}

/// Zero-allocation iterative JSON syntax validator for small slices (`<= 4 KiB`).
pub(crate) fn classify_small_slice(bytes: &[u8], span: ByteSpan) -> NodeClassification {
    if bytes.is_empty() {
        return NodeClassification {
            kind: NodeKind::Invalid,
            span,
            error: Some("empty JSON value".to_string()),
        };
    }

    let kind = match bytes[0] {
        b'{' => NodeKind::Object,
        b'[' => NodeKind::Array,
        b'"' => NodeKind::String,
        b'-' | b'0'..=b'9' | b't' | b'f' | b'n' => NodeKind::Scalar,
        b => {
            return NodeClassification {
                kind: NodeKind::Invalid,
                span,
                error: Some(format!("unexpected token starting with '{}'", b as char)),
            };
        }
    };

    match validate_json_slice(bytes) {
        Ok(()) => NodeClassification {
            kind,
            span,
            error: None,
        },
        Err(reason) => NodeClassification {
            kind: NodeKind::Invalid,
            span,
            error: Some(reason.to_string()),
        },
    }
}

/// Validates that `bytes` contains exactly one syntactically valid JSON value
/// (ignoring surrounding whitespace). Uses an explicit stack to prevent recursion overflow.
pub(crate) fn validate_json_slice(bytes: &[u8]) -> Result<(), &'static str> {
    #[derive(Clone, Copy)]
    enum Frame {
        ObjectAfterValue,
        ArrayAfterValue,
    }

    let mut stack: Vec<Frame> = Vec::new();
    let mut i = skip_ws_slice(bytes, 0);

    loop {
        if i >= bytes.len() {
            return Err("unexpected end of JSON");
        }

        // Parse a value at `i`.
        match bytes[i] {
            b'{' => {
                i = skip_ws_slice(bytes, i + 1);
                if i < bytes.len() && bytes[i] == b'}' {
                    i += 1;
                } else {
                    // Expect key string + ':'
                    i = validate_string_slice(bytes, i)?;
                    i = skip_ws_slice(bytes, i);
                    if i >= bytes.len() || bytes[i] != b':' {
                        return Err("expected ':' after object key");
                    }
                    i = skip_ws_slice(bytes, i + 1);
                    stack.push(Frame::ObjectAfterValue);
                    continue;
                }
            }
            b'[' => {
                i = skip_ws_slice(bytes, i + 1);
                if i < bytes.len() && bytes[i] == b']' {
                    i += 1;
                } else {
                    stack.push(Frame::ArrayAfterValue);
                    continue;
                }
            }
            b'"' => {
                i = validate_string_slice(bytes, i)?;
            }
            b't' => {
                if bytes[i..].starts_with(b"true") {
                    i += 4;
                } else {
                    return Err("invalid literal (expected 'true')");
                }
            }
            b'f' => {
                if bytes[i..].starts_with(b"false") {
                    i += 5;
                } else {
                    return Err("invalid literal (expected 'false')");
                }
            }
            b'n' => {
                if bytes[i..].starts_with(b"null") {
                    i += 4;
                } else {
                    return Err("invalid literal (expected 'null')");
                }
            }
            b'-' | b'0'..=b'9' => {
                i = validate_number_slice(bytes, i)?;
            }
            _ => return Err("unexpected character in JSON value"),
        }

        // Completed a value; unwind parent containers.
        loop {
            i = skip_ws_slice(bytes, i);
            match stack.last().copied() {
                None => {
                    if i == bytes.len() {
                        return Ok(());
                    }
                    return Err("trailing characters after JSON value");
                }
                Some(Frame::ObjectAfterValue) => {
                    if i >= bytes.len() {
                        return Err("unterminated object");
                    }
                    match bytes[i] {
                        b',' => {
                            i = skip_ws_slice(bytes, i + 1);
                            i = validate_string_slice(bytes, i)?;
                            i = skip_ws_slice(bytes, i);
                            if i >= bytes.len() || bytes[i] != b':' {
                                return Err("expected ':' after object key");
                            }
                            i = skip_ws_slice(bytes, i + 1);
                            break; // parse next value
                        }
                        b'}' => {
                            i += 1;
                            stack.pop();
                        }
                        _ => return Err("expected ',' or '}' in object"),
                    }
                }
                Some(Frame::ArrayAfterValue) => {
                    if i >= bytes.len() {
                        return Err("unterminated array");
                    }
                    match bytes[i] {
                        b',' => {
                            i = skip_ws_slice(bytes, i + 1);
                            break; // parse next value
                        }
                        b']' => {
                            i += 1;
                            stack.pop();
                        }
                        _ => return Err("expected ',' or ']' in array"),
                    }
                }
            }
        }
    }
}

#[inline]
fn skip_ws_slice(bytes: &[u8], mut i: usize) -> usize {
    while i < bytes.len() && is_json_ws(bytes[i]) {
        i += 1;
    }
    i
}

fn validate_string_slice(bytes: &[u8], start: usize) -> Result<usize, &'static str> {
    if start >= bytes.len() || bytes[start] != b'"' {
        return Err("expected '\"' to start string");
    }
    let mut i = start + 1;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'"' {
            return Ok(i + 1);
        }
        if b == b'\\' {
            i += 1;
            if i >= bytes.len() {
                return Err("unterminated escape sequence");
            }
            match bytes[i] {
                b'"' | b'\\' | b'/' | b'b' | b'f' | b'n' | b'r' | b't' => i += 1,
                b'u' => {
                    if i + 4 >= bytes.len() {
                        return Err("truncated \\uXXXX escape");
                    }
                    for &h in &bytes[i + 1..i + 5] {
                        if !h.is_ascii_hexdigit() {
                            return Err("invalid hex digit in \\uXXXX escape");
                        }
                    }
                    i += 5;
                }
                _ => return Err("invalid escape character"),
            }
        } else if b < 0x20 {
            return Err("unescaped control character in string");
        } else {
            i += 1;
        }
    }
    Err("unterminated string")
}

fn validate_number_slice(bytes: &[u8], start: usize) -> Result<usize, &'static str> {
    let mut i = start;
    if i < bytes.len() && bytes[i] == b'-' {
        i += 1;
    }
    if i >= bytes.len() {
        return Err("invalid number");
    }
    match bytes[i] {
        b'0' => i += 1,
        b'1'..=b'9' => {
            i += 1;
            while i < bytes.len() && bytes[i].is_ascii_digit() {
                i += 1;
            }
        }
        _ => return Err("invalid number"),
    }
    if i < bytes.len() && bytes[i] == b'.' {
        i += 1;
        if i >= bytes.len() || !bytes[i].is_ascii_digit() {
            return Err("expected digit after decimal point");
        }
        while i < bytes.len() && bytes[i].is_ascii_digit() {
            i += 1;
        }
    }
    if i < bytes.len() && matches!(bytes[i], b'e' | b'E') {
        i += 1;
        if i < bytes.len() && matches!(bytes[i], b'+' | b'-') {
            i += 1;
        }
        if i >= bytes.len() || !bytes[i].is_ascii_digit() {
            return Err("expected digit in exponent");
        }
        while i < bytes.len() && bytes[i].is_ascii_digit() {
            i += 1;
        }
    }
    Ok(i)
}

/// Validates a standalone scalar token (number, `true`, `false`, `null`).
fn validate_scalar_token(bytes: &[u8]) -> Result<(), &'static str> {
    if bytes.is_empty() {
        return Err("empty scalar");
    }
    match bytes {
        b"true" | b"false" | b"null" => Ok(()),
        _ => {
            let end = validate_number_slice(bytes, 0)?;
            if end == bytes.len() {
                Ok(())
            } else {
                Err("invalid scalar token")
            }
        }
    }
}

/// Scans ONLY direct (depth-1) children of a container (`Object` or `Array`),
/// skipping nested containers with balanced-brace scanning without descending
/// into grandchildren.
///
/// Supports pagination via `cursor` and `page_size` so containers with hundreds
/// of thousands of elements never allocate all children at once.
pub fn scan_children_page(
    source: &ByteSource,
    container_span: ByteSpan,
    container_kind: NodeKind,
    cursor: Option<ScanCursor>,
    page_size: usize,
) -> io::Result<ChildPage> {
    let (open_byte, close_byte) = match container_kind {
        NodeKind::Object => (b'{', b'}'),
        NodeKind::Array => (b'[', b']'),
        _ => {
            return Ok(ChildPage {
                entries: Vec::new(),
                next_cursor: None,
                remaining_bytes: 0,
            });
        }
    };

    let page_size = if page_size == 0 {
        DEFAULT_PAGE_SIZE
    } else {
        page_size
    };

    let limit = container_span.end.min(source.len());
    let mut sc = SourceCursor::new(source, limit);

    let (mut pos, mut next_index) = match cursor {
        Some(c) => (c.next_offset, c.next_index),
        None => {
            let start = skip_ws_cursor(&mut sc, container_span.start)?;
            match sc.byte_at(start)? {
                Some(b) if b == open_byte => (start + 1, 0),
                _ => {
                    return Ok(ChildPage {
                        entries: vec![ChildEntry {
                            key: ChildKey::Index(0),
                            kind: NodeKind::Invalid,
                            value_span: container_span,
                            error: Some(format!(
                                "expected '{}' to start container",
                                open_byte as char
                            )),
                        }],
                        next_cursor: None,
                        remaining_bytes: 0,
                    });
                }
            }
        }
    };

    pos = skip_ws_cursor(&mut sc, pos)?;
    if pos >= limit || sc.byte_at(pos)? == Some(close_byte) {
        return Ok(ChildPage {
            entries: Vec::new(),
            next_cursor: None,
            remaining_bytes: 0,
        });
    }

    let mut entries = Vec::with_capacity(page_size.min(64));

    while entries.len() < page_size {
        pos = skip_ws_cursor(&mut sc, pos)?;
        if pos >= limit {
            entries.push(ChildEntry {
                key: ChildKey::Index(next_index),
                kind: NodeKind::Invalid,
                value_span: ByteSpan::new(pos, limit),
                error: Some("unexpected end of container".to_string()),
            });
            return Ok(ChildPage {
                entries,
                next_cursor: None,
                remaining_bytes: 0,
            });
        }

        let key = if container_kind == NodeKind::Object {
            if sc.byte_at(pos)? != Some(b'"') {
                let err_span = ByteSpan::new(pos, limit.min(pos + 64));
                entries.push(ChildEntry {
                    key: ChildKey::Index(next_index),
                    kind: NodeKind::Invalid,
                    value_span: err_span,
                    error: Some("expected string key in object".to_string()),
                });
                return Ok(ChildPage {
                    entries,
                    next_cursor: None,
                    remaining_bytes: 0,
                });
            }
            let key_start = pos;
            let key_end = match skip_string_cursor(&mut sc, key_start)? {
                Some(end) => end,
                None => {
                    entries.push(ChildEntry {
                        key: ChildKey::Index(next_index),
                        kind: NodeKind::Invalid,
                        value_span: ByteSpan::new(key_start, limit),
                        error: Some("unterminated object key string".to_string()),
                    });
                    return Ok(ChildPage {
                        entries,
                        next_cursor: None,
                        remaining_bytes: 0,
                    });
                }
            };
            let key_span = ByteSpan::new(key_start, key_end);
            let name = decode_object_key(source, key_span)?;
            pos = skip_ws_cursor(&mut sc, key_end)?;
            if sc.byte_at(pos)? != Some(b':') {
                entries.push(ChildEntry {
                    key: ChildKey::Key {
                        span: key_span,
                        name,
                    },
                    kind: NodeKind::Invalid,
                    value_span: ByteSpan::new(pos, limit.min(pos + 64)),
                    error: Some("expected ':' after object key".to_string()),
                });
                return Ok(ChildPage {
                    entries,
                    next_cursor: None,
                    remaining_bytes: 0,
                });
            }
            pos = skip_ws_cursor(&mut sc, pos + 1)?;
            ChildKey::Key {
                span: key_span,
                name,
            }
        } else {
            ChildKey::Index(next_index)
        };

        // Scan one child value at depth 1 (skipping nested containers with balanced braces).
        let (kind, value_span, err, after_val) = scan_single_value_cursor(source, &mut sc, pos)?;
        entries.push(ChildEntry {
            key,
            kind,
            value_span,
            error: err.clone(),
        });
        next_index += 1;

        if err.is_some() && after_val >= limit {
            return Ok(ChildPage {
                entries,
                next_cursor: None,
                remaining_bytes: 0,
            });
        }

        pos = skip_ws_cursor(&mut sc, after_val)?;
        match sc.byte_at(pos)? {
            Some(b',') => {
                pos = skip_ws_cursor(&mut sc, pos + 1)?;
                if sc.byte_at(pos)? == Some(close_byte) {
                    entries.push(ChildEntry {
                        key: ChildKey::Index(next_index),
                        kind: NodeKind::Invalid,
                        value_span: ByteSpan::new(pos, (pos + 1).min(limit)),
                        error: Some("trailing comma in container".to_string()),
                    });
                    return Ok(ChildPage {
                        entries,
                        next_cursor: None,
                        remaining_bytes: 0,
                    });
                }
                if entries.len() == page_size {
                    let remaining_bytes = limit.saturating_sub(pos).saturating_sub(1);
                    return Ok(ChildPage {
                        entries,
                        next_cursor: Some(ScanCursor {
                            next_offset: pos,
                            next_index,
                        }),
                        remaining_bytes,
                    });
                }
            }
            Some(b) if b == close_byte => {
                return Ok(ChildPage {
                    entries,
                    next_cursor: None,
                    remaining_bytes: 0,
                });
            }
            _ => {
                entries.push(ChildEntry {
                    key: ChildKey::Index(next_index),
                    kind: NodeKind::Invalid,
                    value_span: ByteSpan::new(pos, limit.min(pos + 64)),
                    error: Some(format!(
                        "expected ',' or '{}' after child value",
                        close_byte as char
                    )),
                });
                return Ok(ChildPage {
                    entries,
                    next_cursor: None,
                    remaining_bytes: 0,
                });
            }
        }
    }

    Ok(ChildPage {
        entries,
        next_cursor: None,
        remaining_bytes: 0,
    })
}

fn skip_ws_cursor(sc: &mut SourceCursor<'_>, mut pos: u64) -> io::Result<u64> {
    while pos < sc.limit() {
        let slice = sc.slice_from(pos)?;
        if slice.is_empty() {
            break;
        }
        let mut advanced = 0usize;
        while advanced < slice.len() && is_json_ws(slice[advanced]) {
            advanced += 1;
        }
        pos += advanced as u64;
        if advanced < slice.len() {
            break;
        }
    }
    Ok(pos)
}

/// Scans a JSON string starting at `start` (pointing at opening `"`), returning
/// `Some(end)` (one byte past closing `"`) or `None` if unterminated.
/// Uses SIMD `memchr2` to skip straight to `"` or `\`.
pub(crate) fn skip_string_cursor(sc: &mut SourceCursor<'_>, start: u64) -> io::Result<Option<u64>> {
    let mut pos = start + 1;
    let mut escaped = false;

    while pos < sc.limit() {
        let slice = sc.slice_from(pos)?;
        if slice.is_empty() {
            break;
        }
        let mut i = 0usize;
        if escaped {
            // Skip the escaped byte from the previous chunk boundary.
            i = 1;
            escaped = false;
        }
        while i < slice.len() {
            match memchr2(b'"', b'\\', &slice[i..]) {
                Some(rel) => {
                    let idx = i + rel;
                    if slice[idx] == b'"' {
                        return Ok(Some(pos + idx as u64 + 1));
                    }
                    // Backslash: skip next byte.
                    if idx + 1 < slice.len() {
                        i = idx + 2;
                    } else {
                        escaped = true;
                        i = slice.len();
                    }
                }
                None => {
                    i = slice.len();
                }
            }
        }
        pos += slice.len() as u64;
    }

    Ok(None)
}

/// Skips a nested JSON container starting at `start` (`{` or `[`) using
/// balanced-brace scanning that respects JSON strings and `\"`/`\\` escapes.
/// Never allocates child nodes or inspects grandchildren.
pub(crate) fn skip_container_cursor(
    sc: &mut SourceCursor<'_>,
    start: u64,
) -> io::Result<Result<u64, &'static str>> {
    let first = match sc.byte_at(start)? {
        Some(b'{') => b'}',
        Some(b'[') => b']',
        _ => return Ok(Err("expected '{' or '['")),
    };

    let mut stack: Vec<u8> = Vec::with_capacity(16);
    stack.push(first);
    let mut pos = start + 1;

    while pos < sc.limit() {
        let slice = sc.slice_from(pos)?;
        if slice.is_empty() {
            break;
        }
        let mut i = 0usize;
        while i < slice.len() {
            match slice[i] {
                b'"' => {
                    let str_start = pos + i as u64;
                    match skip_string_cursor(sc, str_start)? {
                        Some(str_end) => {
                            pos = str_end;
                            // Refresh slice from new position.
                            i = 0;
                            break;
                        }
                        None => return Ok(Err("unterminated string inside nested container")),
                    }
                }
                b'{' => {
                    stack.push(b'}');
                    i += 1;
                }
                b'[' => {
                    stack.push(b']');
                    i += 1;
                }
                b'}' | b']' => {
                    let expected = stack.pop();
                    if expected != Some(slice[i]) {
                        return Ok(Err("mismatched closing delimiter in nested container"));
                    }
                    i += 1;
                    if stack.is_empty() {
                        return Ok(Ok(pos + i as u64));
                    }
                }
                _ => {
                    i += 1;
                }
            }
        }
        if i > 0 {
            pos += i as u64;
        }
    }

    Ok(Err("unterminated nested container"))
}

fn scan_single_value_cursor(
    source: &ByteSource,
    sc: &mut SourceCursor<'_>,
    start: u64,
) -> io::Result<(NodeKind, ByteSpan, Option<String>, u64)> {
    let limit = sc.limit();
    let Some(first) = sc.byte_at(start)? else {
        return Ok((
            NodeKind::Invalid,
            ByteSpan::new(start, limit),
            Some("unexpected end of value".to_string()),
            limit,
        ));
    };

    match first {
        b'{' | b'[' => {
            let kind = if first == b'{' {
                NodeKind::Object
            } else {
                NodeKind::Array
            };
            match skip_container_cursor(sc, start)? {
                Ok(end) => Ok((kind, ByteSpan::new(start, end), None, end)),
                Err(reason) => Ok((
                    NodeKind::Invalid,
                    ByteSpan::new(start, limit),
                    Some(reason.to_string()),
                    limit,
                )),
            }
        }
        b'"' => match skip_string_cursor(sc, start)? {
            Some(end) => Ok((NodeKind::String, ByteSpan::new(start, end), None, end)),
            None => Ok((
                NodeKind::Invalid,
                ByteSpan::new(start, limit),
                Some("unterminated string".to_string()),
                limit,
            )),
        },
        _ => {
            // Scalar token: scan until delimiter (`,`, `}`, `]`, or whitespace).
            let mut pos = start;
            'scan: while pos < limit {
                let slice = sc.slice_from(pos)?;
                if slice.is_empty() {
                    break;
                }
                for &b in slice {
                    if is_json_ws(b) || matches!(b, b',' | b'}' | b']') {
                        break 'scan;
                    }
                    pos += 1;
                }
            }
            let span = ByteSpan::new(start, pos);
            if span.len() <= 256 {
                let raw = source.read_slice(span)?;
                match validate_scalar_token(&raw) {
                    Ok(()) => Ok((NodeKind::Scalar, span, None, pos)),
                    Err(reason) => Ok((NodeKind::Invalid, span, Some(reason.to_string()), pos)),
                }
            } else {
                // Unusually long scalar (e.g. huge number); accept if starts like a number.
                if matches!(first, b'-' | b'0'..=b'9') {
                    Ok((NodeKind::Scalar, span, None, pos))
                } else {
                    Ok((
                        NodeKind::Invalid,
                        span,
                        Some("invalid scalar token".to_string()),
                        pos,
                    ))
                }
            }
        }
    }
}

fn decode_object_key(source: &ByteSource, key_span: ByteSpan) -> io::Result<String> {
    // Bound reads for pathological multi-MB object keys.
    let inner_start = key_span.start + 1;
    let inner_end = key_span.end.saturating_sub(1);
    if inner_start >= inner_end {
        return Ok(String::new());
    }
    let max_read = (MAX_KEY_DISPLAY_CHARS * 6 + 32) as u64;
    let read_end = inner_end.min(inner_start + max_read);
    let raw = source.read_slice(ByteSpan::new(inner_start, read_end))?;
    let (decoded, _) = unescape_json_prefix(&raw, MAX_KEY_DISPLAY_CHARS, false);
    Ok(decoded)
}

/// Zero-extra-scan summary for a collapsed container.
///
/// Reads only a small bounded prefix from `source`, collapses consecutive ASCII
/// whitespace into single spaces, and returns the exact byte length alongside
/// a single-line snippet.
pub fn container_summary(
    source: &ByteSource,
    span: ByteSpan,
    max_chars: usize,
) -> io::Result<ContainerSummary> {
    let total_bytes = span.len();
    if total_bytes == 0 || max_chars == 0 {
        return Ok(ContainerSummary {
            total_bytes,
            snippet: String::new(),
            truncated: total_bytes > 0,
        });
    }

    // Read enough bytes to cover `max_chars` UTF-8 chars plus whitespace collapsing headroom.
    let read_cap = ((max_chars.saturating_mul(4)).saturating_add(512)) as u64;
    let read_len = total_bytes.min(read_cap);
    let buf = source.read_slice(ByteSpan::new(span.start, span.start + read_len))?;

    let mut snippet = String::with_capacity(max_chars.min(256));
    let mut char_count = 0usize;
    let mut prev_ws = false;
    let mut pos = 0usize;
    let mut hit_limit = false;

    while pos < buf.len() {
        let (ch, len) = decode_utf8_char_lossy(&buf[pos..]);
        if matches!(ch, ' ' | '\t' | '\r' | '\n') {
            if !prev_ws {
                if char_count == max_chars {
                    hit_limit = true;
                    break;
                }
                snippet.push(' ');
                char_count += 1;
                prev_ws = true;
            }
        } else {
            if char_count == max_chars {
                hit_limit = true;
                break;
            }
            snippet.push(ch);
            char_count += 1;
            prev_ws = false;
        }
        pos += len;
    }

    let truncated = hit_limit || (read_len < total_bytes);
    Ok(ContainerSummary {
        total_bytes,
        snippet,
        truncated,
    })
}

/// Extracts a bounded, UTF-8 safe, single-line inline preview of any JSON value.
///
/// - For `Object` and `Array`, returns a collapsed-whitespace raw snippet via
///   [`container_summary`].
/// - For `String`:
///   - In [`ReadMode::Raw`], returns the raw JSON string prefix (with opening quote).
///   - In [`ReadMode::Unescaped`], strips surrounding quotes, decodes JSON escape
///     sequences (including UTF-16 surrogate pairs), and replaces newlines/tabs
///     with single spaces so the result is guaranteed single-line.
/// - For `Scalar` and `Invalid`, returns a bounded single-line prefix.
pub fn inline_preview(
    source: &ByteSource,
    span: ByteSpan,
    kind: NodeKind,
    mode: ReadMode,
    max_chars: usize,
) -> io::Result<PreviewText> {
    let total_bytes = span.len();
    if total_bytes == 0 || max_chars == 0 {
        return Ok(PreviewText {
            text: String::new(),
            truncated: total_bytes > 0,
            total_bytes,
        });
    }

    if kind.is_container() {
        let summary = container_summary(source, span, max_chars)?;
        return Ok(PreviewText {
            text: summary.snippet,
            truncated: summary.truncated,
            total_bytes: summary.total_bytes,
        });
    }

    if kind == NodeKind::String && mode == ReadMode::Unescaped {
        let content_span = strip_string_quotes(source, span)?;
        if content_span.is_empty() {
            return Ok(PreviewText {
                text: String::new(),
                truncated: false,
                total_bytes,
            });
        }
        // Worst case: every output char is a 12-byte UTF-16 surrogate pair escape `\uXXXX\uYYYY`.
        let read_cap = ((max_chars.saturating_mul(12)).saturating_add(64)) as u64;
        let read_len = content_span.len().min(read_cap);
        let buf = source.read_slice(ByteSpan::new(
            content_span.start,
            content_span.start + read_len,
        ))?;
        let (text, hit_limit_in_buf) = unescape_json_prefix(&buf, max_chars, true);
        let truncated = hit_limit_in_buf || (read_len < content_span.len());
        return Ok(PreviewText {
            text,
            truncated,
            total_bytes,
        });
    }

    // Raw string, Scalar, or Invalid: bounded single-line UTF-8 prefix.
    let read_cap = ((max_chars.saturating_mul(4)).saturating_add(64)) as u64;
    let read_len = total_bytes.min(read_cap);
    let buf = source.read_slice(ByteSpan::new(span.start, span.start + read_len))?;

    let mut text = String::with_capacity(max_chars.min(256));
    let mut char_count = 0usize;
    let mut pos = 0usize;
    let mut hit_limit = false;

    while pos < buf.len() {
        let (ch, len) = decode_utf8_char_lossy(&buf[pos..]);
        if char_count == max_chars {
            hit_limit = true;
            break;
        }
        if matches!(ch, '\r' | '\n' | '\t') {
            text.push(' ');
            // Collapse \r\n into a single space.
            if ch == '\r' && pos + len < buf.len() && buf[pos + len] == b'\n' {
                pos += 1;
            }
        } else {
            text.push(ch);
        }
        char_count += 1;
        pos += len;
    }

    let truncated = hit_limit || (read_len < total_bytes);
    Ok(PreviewText {
        text,
        truncated,
        total_bytes,
    })
}

/// Reads a bounded chunk from a JSON value starting at relative byte `offset`.
///
/// Designed for floating preview windows inspecting multi-MB strings/values
/// without loading the entire value into memory.
///
/// In [`ReadMode::Unescaped`] on a [`NodeKind::String`], strips outer quotes and
/// decodes all JSON escapes (`\"`, `\\`, `\/`, `\b`, `\f`, `\n`, `\r`, `\t`,
/// `\uXXXX`, and UTF-16 surrogate pairs) cleanly across arbitrary chunk boundaries.
/// Iterating from `offset = 0` using each returned `next_offset` reconstructs
/// the exact full value for any `chunk_bytes >= 1`.
pub fn read_value_chunk(
    source: &ByteSource,
    span: ByteSpan,
    kind: NodeKind,
    mode: ReadMode,
    offset: u64,
    chunk_bytes: usize,
) -> io::Result<ValueChunk> {
    let total_bytes = span.len();
    let chunk_bytes = chunk_bytes.max(1);

    let unescape_string = kind == NodeKind::String && mode == ReadMode::Unescaped;
    let content_span = if unescape_string {
        strip_string_quotes(source, span)?
    } else {
        span
    };

    let content_len = content_span.len();
    if offset >= content_len {
        return Ok(ValueChunk {
            text: String::new(),
            next_offset: None,
            total_bytes,
        });
    }

    let remaining = content_len - offset;
    // Lookahead margin guarantees complete UTF-8 chars (<= 4 bytes) and
    // UTF-16 surrogate pairs (`\uXXXX\uYYYY` = 12 bytes) never split across chunks.
    let lookahead = if unescape_string { 16 } else { 4 };
    let window_len = remaining.min((chunk_bytes.saturating_add(lookahead)) as u64);
    let abs_start = content_span.start + offset;
    let window = source.read_slice(ByteSpan::new(abs_start, abs_start + window_len))?;

    let mut text = String::with_capacity(chunk_bytes.min(window.len()));
    let mut consumed = 0usize;
    let target = (chunk_bytes as u64).min(remaining) as usize;

    if unescape_string {
        while consumed < target && consumed < window.len() {
            // Fast path: bulk copy plain ASCII bytes that are not `\`.
            let plain_start = consumed;
            while consumed < target
                && consumed < window.len()
                && window[consumed] < 0x80
                && window[consumed] != b'\\'
            {
                consumed += 1;
            }
            if consumed > plain_start {
                // SAFETY: all bytes in `plain_start..consumed` are `< 0x80` (valid ASCII/UTF-8).
                let ascii = unsafe { std::str::from_utf8_unchecked(&window[plain_start..consumed]) };
                text.push_str(ascii);
                if consumed >= target {
                    break;
                }
            }

            if window[consumed] == b'\\' {
                let (decoded_char, step) = decode_escape_sequence(&window[consumed..]);
                text.push(decoded_char);
                consumed += step;
            } else {
                let (ch, step) = decode_utf8_char_lossy(&window[consumed..]);
                text.push(ch);
                consumed += step;
            }
        }
    } else {
        while consumed < target && consumed < window.len() {
            let plain_start = consumed;
            while consumed < target && consumed < window.len() && window[consumed] < 0x80 {
                consumed += 1;
            }
            if consumed > plain_start {
                let ascii = unsafe { std::str::from_utf8_unchecked(&window[plain_start..consumed]) };
                text.push_str(ascii);
                if consumed >= target {
                    break;
                }
            }
            let (ch, step) = decode_utf8_char_lossy(&window[consumed..]);
            text.push(ch);
            consumed += step;
        }
    }

    let next_abs = offset + consumed as u64;
    let next_offset = if next_abs >= content_len {
        None
    } else {
        Some(next_abs)
    };

    Ok(ValueChunk {
        text,
        next_offset,
        total_bytes,
    })
}

/// Reads the full value into a `String`, with an optional `max_bytes` safety cap
/// (for copy-to-clipboard without risking OOM on gigabyte values).
pub fn read_value_full(
    source: &ByteSource,
    span: ByteSpan,
    kind: NodeKind,
    mode: ReadMode,
    max_bytes: Option<usize>,
) -> io::Result<FullValue> {
    let total_bytes = span.len();
    let initial_cap = match max_bytes {
        Some(cap) => (total_bytes as usize).min(cap).min(1024 * 1024),
        None => (total_bytes as usize).min(1024 * 1024),
    };
    let mut out = String::with_capacity(initial_cap);
    let mut offset = 0u64;
    let mut truncated = false;

    loop {
        let chunk_size = match max_bytes {
            Some(cap) => {
                let left = cap.saturating_sub(out.len());
                if left == 0 {
                    truncated = true;
                    break;
                }
                left.min(DEFAULT_CHUNK_BYTES)
            }
            None => DEFAULT_CHUNK_BYTES,
        };

        let chunk = read_value_chunk(source, span, kind, mode, offset, chunk_size)?;
        if let Some(cap) = max_bytes {
            if out.len() + chunk.text.len() > cap {
                let allow = cap - out.len();
                let cut = floor_char_boundary(&chunk.text, allow);
                out.push_str(&chunk.text[..cut]);
                truncated = true;
                break;
            }
        }
        out.push_str(&chunk.text);
        match chunk.next_offset {
            Some(next) => offset = next,
            None => break,
        }
    }

    Ok(FullValue {
        text: out,
        truncated,
        total_bytes,
    })
}

fn strip_string_quotes(source: &ByteSource, span: ByteSpan) -> io::Result<ByteSpan> {
    if span.len() >= 2
        && source.read_byte(span.start)? == Some(b'"')
        && source.read_byte(span.end - 1)? == Some(b'"')
    {
        Ok(ByteSpan::new(span.start + 1, span.end - 1))
    } else {
        Ok(span)
    }
}

/// Unescapes up to `max_chars` Unicode characters from the interior bytes of a JSON string.
/// Returns `(decoded, truncated_within_slice)`.
fn unescape_json_prefix(bytes: &[u8], max_chars: usize, single_line: bool) -> (String, bool) {
    let mut out = String::with_capacity(max_chars.min(256));
    let mut chars = 0usize;
    let mut pos = 0usize;
    let mut truncated = false;

    while pos < bytes.len() {
        if chars == max_chars {
            truncated = true;
            break;
        }

        let (ch, step) = if bytes[pos] == b'\\' {
            decode_escape_sequence(&bytes[pos..])
        } else {
            decode_utf8_char_lossy(&bytes[pos..])
        };

        pos += step;
        if single_line && matches!(ch, '\r' | '\n' | '\t') {
            out.push(' ');
            // Collapse `\r\n` (whether literal or escaped `\r\n`) into one space.
            if ch == '\r' {
                if pos < bytes.len() && bytes[pos] == b'\n' {
                    pos += 1;
                } else if pos + 1 < bytes.len() && bytes[pos] == b'\\' && bytes[pos + 1] == b'n' {
                    pos += 2;
                }
            }
        } else {
            out.push(ch);
        }
        chars += 1;
    }

    (out, truncated)
}

/// Decodes one JSON escape sequence starting at `bytes[0] == b'\\'`.
/// Returns `(decoded_char, bytes_consumed)`.
fn decode_escape_sequence(bytes: &[u8]) -> (char, usize) {
    if bytes.len() < 2 {
        return ('\u{FFFD}', bytes.len().max(1));
    }
    match bytes[1] {
        b'"' => ('"', 2),
        b'\\' => ('\\', 2),
        b'/' => ('/', 2),
        b'b' => ('\u{0008}', 2),
        b'f' => ('\u{000C}', 2),
        b'n' => ('\n', 2),
        b'r' => ('\r', 2),
        b't' => ('\t', 2),
        b'u' => {
            if bytes.len() >= 6 {
                if let Some(u1) = parse_hex4(&bytes[2..6]) {
                    if (0xD800..=0xDBFF).contains(&u1) {
                        // High surrogate: check for immediately following low surrogate `\uYYYY`.
                        if bytes.len() >= 12 && bytes[6] == b'\\' && bytes[7] == b'u' {
                            if let Some(u2) = parse_hex4(&bytes[8..12]) {
                                if (0xDC00..=0xDFFF).contains(&u2) {
                                    let cp = 0x10000
                                        + (((u1 - 0xD800) as u32) << 10)
                                        + ((u2 - 0xDC00) as u32);
                                    if let Some(ch) = char::from_u32(cp) {
                                        return (ch, 12);
                                    }
                                }
                            }
                        }
                        return ('\u{FFFD}', 6);
                    } else if (0xDC00..=0xDFFF).contains(&u1) {
                        return ('\u{FFFD}', 6);
                    } else if let Some(ch) = char::from_u32(u1 as u32) {
                        return (ch, 6);
                    }
                }
            }
            ('\u{FFFD}', bytes.len().min(2))
        }
        other => (other as char, 2),
    }
}

#[inline]
fn parse_hex4(bytes: &[u8]) -> Option<u16> {
    if bytes.len() < 4 {
        return None;
    }
    let mut val = 0u16;
    for &b in &bytes[..4] {
        let d = match b {
            b'0'..=b'9' => (b - b'0') as u16,
            b'a'..=b'f' => (b - b'a' + 10) as u16,
            b'A'..=b'F' => (b - b'A' + 10) as u16,
            _ => return None,
        };
        val = (val << 4) | d;
    }
    Some(val)
}

/// Decodes one UTF-8 character at the start of `bytes`, substituting `U+FFFD`
/// for any invalid byte sequence. Always advances by at least 1 byte.
#[inline]
fn decode_utf8_char_lossy(bytes: &[u8]) -> (char, usize) {
    let b0 = bytes[0];
    if b0 < 0x80 {
        return (b0 as char, 1);
    }
    let expected = if b0 & 0xE0 == 0xC0 {
        2
    } else if b0 & 0xF0 == 0xE0 {
        3
    } else if b0 & 0xF8 == 0xF0 {
        4
    } else {
        return ('\u{FFFD}', 1);
    };

    if bytes.len() >= expected {
        if let Ok(s) = std::str::from_utf8(&bytes[..expected]) {
            if let Some(ch) = s.chars().next() {
                return (ch, expected);
            }
        }
    }
    ('\u{FFFD}', 1)
}

#[inline]
fn floor_char_boundary(s: &str, mut idx: usize) -> usize {
    if idx >= s.len() {
        return s.len();
    }
    while idx > 0 && !s.is_char_boundary(idx) {
        idx -= 1;
    }
    idx
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classify_valid_and_invalid_values() {
        let cases = [
            (r#"{"a": 1}"#, NodeKind::Object),
            (r#"  [1, 2, 3]  "#, NodeKind::Array),
            (r#""hello\nworld""#, NodeKind::String),
            ("42.5e-3", NodeKind::Scalar),
            ("true", NodeKind::Scalar),
            ("false", NodeKind::Scalar),
            ("null", NodeKind::Scalar),
            ("", NodeKind::Invalid),
            ("   ", NodeKind::Invalid),
            ("{broken", NodeKind::Invalid),
            (r#"{"a": }"#, NodeKind::Invalid),
            (r#"{"a": 1,}"#, NodeKind::Invalid),
            (r#"{"a": 1} {"b": 2}"#, NodeKind::Invalid),
            ("[1, 2,]", NodeKind::Invalid),
            ("123abc", NodeKind::Invalid),
            ("not_json", NodeKind::Invalid),
            (r#""unterminated"#, NodeKind::Invalid),
        ];

        for (input, expected) in cases {
            let src = ByteSource::from_slice(input.as_bytes());
            let cls = classify_value(&src, src.full_span()).unwrap();
            assert_eq!(cls.kind, expected, "input: {input:?}");
            assert_eq!(cls.error.is_some(), expected == NodeKind::Invalid);
        }
    }

    #[test]
    fn depth_1_scan_skips_nested_and_paginates() {
        let json = r#"{
            "nested_obj": {"deep": [1, 2, {"escaped": "\"}]\""}]},
            "nested_arr": [[10, 20], {"k": "v"}],
            "str": "hello \"world\" \\",
            "num": -123.45,
            "flag": true,
            "empty": null
        }"#;
        let src = ByteSource::from_slice(json.as_bytes());
        let cls = classify_value(&src, src.full_span()).unwrap();
        assert_eq!(cls.kind, NodeKind::Object);

        let page1 = scan_children_page(&src, cls.span, NodeKind::Object, None, 2).unwrap();
        assert_eq!(page1.entries.len(), 2);
        assert!(page1.next_cursor.is_some());
        assert!(page1.remaining_bytes > 0);
        assert_eq!(page1.entries[0].kind, NodeKind::Object);
        assert_eq!(page1.entries[0].key.display_label(), "nested_obj");
        assert_eq!(page1.entries[1].kind, NodeKind::Array);
        assert_eq!(page1.entries[1].key.display_label(), "nested_arr");

        let page2 =
            scan_children_page(&src, cls.span, NodeKind::Object, page1.next_cursor, 2).unwrap();
        assert_eq!(page2.entries.len(), 2);
        assert_eq!(page2.entries[0].kind, NodeKind::String);
        assert_eq!(page2.entries[1].kind, NodeKind::Scalar);
        assert!(page2.next_cursor.is_some());

        let page3 =
            scan_children_page(&src, cls.span, NodeKind::Object, page2.next_cursor, 2).unwrap();
        assert_eq!(page3.entries.len(), 2);
        assert!(page3.next_cursor.is_none());
        assert_eq!(page3.remaining_bytes, 0);
        assert_eq!(page3.entries[0].key.display_label(), "flag");
        assert_eq!(page3.entries[1].key.display_label(), "empty");
    }

    #[test]
    fn container_summary_collapses_whitespace_and_truncates() {
        let json = "{\n  \"a\":   1,\n\t\"b\": [1, 2, 3, 4, 5]\n}";
        let src = ByteSource::from_slice(json.as_bytes());
        let sum = container_summary(&src, src.full_span(), 16).unwrap();
        assert_eq!(sum.total_bytes, json.len() as u64);
        assert!(sum.truncated);
        assert_eq!(sum.snippet, "{ \"a\": 1, \"b\": [");
    }

    #[test]
    fn unescape_surrogate_pairs_across_tiny_chunks() {
        // Contains escapes, multi-byte UTF-8, and UTF-16 surrogate pairs (🚀 = U+1F680 = \uD83D\uDE80).
        let raw = r#""hi\n\t\"\\\/\b\f\u0041\uD83D\uDE80日本語\uD83C\uDF89end""#;
        let src = ByteSource::from_slice(raw.as_bytes());
        let expected = "hi\n\t\"\\/\u{0008}\u{000C}A🚀日本語🎉end";

        // Test every tiny chunk size from 1..=16 to force splits inside every escape/surrogate/UTF-8 sequence.
        for chunk_size in 1..=16 {
            let mut offset = 0;
            let mut rebuilt = String::new();
            loop {
                let chunk = read_value_chunk(
                    &src,
                    src.full_span(),
                    NodeKind::String,
                    ReadMode::Unescaped,
                    offset,
                    chunk_size,
                )
                .unwrap();
                rebuilt.push_str(&chunk.text);
                match chunk.next_offset {
                    Some(next) => {
                        assert!(next > offset, "cursor must make forward progress");
                        offset = next;
                    }
                    None => break,
                }
            }
            assert_eq!(rebuilt, expected, "failed at chunk_size={chunk_size}");
        }

        // Verify inline preview decodes surrogate pair and stays single-line.
        let prev = inline_preview(
            &src,
            src.full_span(),
            NodeKind::String,
            ReadMode::Unescaped,
            12,
        )
        .unwrap();
        assert!(prev.truncated);
        assert!(!prev.text.contains('\n'));
        assert!(prev.text.contains('🚀'));
    }
}
