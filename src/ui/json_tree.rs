//! Reusable virtualized lazy JSON/JSONL tree widget (`JsonTreeView`).
//!
//! Styled to the JLine minimalist technical design system (`Light` default + `Dark` mode)
//! with live [`ThemeGlobal`] synchronization, strict single-line virtualized rows,
//! bounded inline syntax coloring, emerald search-match highlighting, hover row actions,
//! and Neovim-inspired keyboard navigation.

use std::io;
use std::ops::Range;

use gpui::{
    div, prelude::*, px, uniform_list, AnyElement, App, AsyncApp, ClipboardItem, Context,
    EventEmitter, FocusHandle, Focusable, FontWeight, KeyDownEvent, Render, Rgba, ScrollStrategy,
    SharedString, Task, UniformListScrollHandle, WeakEntity, Window,
};

use crate::json::{
    container_summary, inline_preview, read_value_full, ByteSource, ByteSpan, ChildKey,
    DetectedMode, DocumentMode, JsonDocument, LazyJsonTree, NodeId, NodeKind, ReadMode, RowKind,
    VisibleRow,
};

use super::preview::{open_preview_window, PreviewRequest};
use super::scrollbar::{vertical_scrollbar, ScrollbarState};
use super::theme::{
    classify_scalar_tone, current_theme_mode, format_bytes, format_count, format_node_path,
    ScalarTone, Theme, ThemeGlobal, DEFAULT_PREVIEW_CHARS, DEFAULT_SUMMARY_CHARS, INDENT_PX,
    MAX_COPY_BYTES, MONO_FONT, ROW_HEIGHT,
};

/// Width of the byte-offset column in the root gutter (fits `"999.99 KB"` / `"12.34 GB"` without truncation).
const BYTE_OFFSET_COL_WIDTH: f32 = 72.0;

/// Computes the exact pixel width needed for the line-number column given the
/// highest indexed line number so multi-million-line files never clip leading digits
/// while small files stay compact.
pub fn line_number_column_width(max_line_count: usize) -> f32 {
    let chars = format_count(max_line_count.max(1)).len();
    ((chars as f32) * 7.8 + 6.0).max(32.0)
}

/// Number of rows moved by `PageUp` / `PageDown`.
const PAGE_JUMP_ROWS: usize = 20;

/// Minimum byte length of an untruncated leaf value to still display a subtle Preview button.
const SUBTLE_PREVIEW_MIN_BYTES: u64 = 64;

/// Maximum byte length of a string node for `Copy` to unescape it instead of copying raw JSON.
const SMALL_STRING_UNESCAPE_COPY_LIMIT: u64 = 64 * 1024;

/// Events emitted by [`JsonTreeView`] for host shells (toolbar toast, `/` search focus, jump bar).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JsonTreeEvent {
    /// A node's JSON/value was copied to the clipboard with a short status message.
    Copied(String),
    /// User pressed `/` inside the tree to focus the toolbar search input.
    FocusSearch,
    /// User pressed `:` inside the tree to open Jump to Line.
    JumpToLine,
}

impl EventEmitter<JsonTreeEvent> for JsonTreeView {}

/// Visibility & emphasis level for a row's inline **Preview** button.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PreviewButtonStyle {
    /// Do not show the button (tiny scalar/string fully visible inline).
    Hidden,
    /// Subtle button (containers or moderate-length leaves).
    Subtle,
    /// High-contrast accent button (truncated inline value or malformed line).
    Prominent,
}

/// Determines whether and how prominently to show the inline **Preview** button for a node row.
pub fn preview_button_style(
    kind: NodeKind,
    value_span: ByteSpan,
    truncated: bool,
) -> PreviewButtonStyle {
    if truncated || kind == NodeKind::Invalid {
        PreviewButtonStyle::Prominent
    } else if kind.is_container() || value_span.len() >= SUBTLE_PREVIEW_MIN_BYTES {
        PreviewButtonStyle::Subtle
    } else {
        PreviewButtonStyle::Hidden
    }
}

/// Syntax category for a bounded collapsed JSON container snippet token.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SnippetTokenKind {
    Key,
    String,
    Number,
    Boolean,
    Null,
    Punctuation,
}

/// A rendered slice of a collapsed container snippet with syntax tone and search highlight flag.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StyledSnippetRun<'a> {
    pub text: &'a str,
    pub kind: SnippetTokenKind,
    pub is_match: bool,
}

/// Tokenizes a bounded single-line JSON container snippet (~120 chars) into non-overlapping
/// UTF-8 byte ranges for lightweight inline syntax coloring without full-line scanning.
pub fn tokenize_json_snippet_spans(snippet: &str) -> Vec<(Range<usize>, SnippetTokenKind)> {
    let bytes = snippet.as_bytes();
    let len = bytes.len();
    let mut tokens: Vec<(Range<usize>, SnippetTokenKind)> = Vec::new();
    let mut i = 0usize;
    let mut punct_start: Option<usize> = None;

    let flush_punct = |tokens: &mut Vec<(Range<usize>, SnippetTokenKind)>,
                       punct_start: &mut Option<usize>,
                       end: usize| {
        if let Some(start) = punct_start.take() {
            if start < end {
                tokens.push((start..end, SnippetTokenKind::Punctuation));
            }
        }
    };

    while i < len {
        let b = bytes[i];
        if b == b'"' {
            flush_punct(&mut tokens, &mut punct_start, i);
            let start = i;
            i += 1;
            while i < len {
                if bytes[i] == b'\\' {
                    // Advance past escape sequence; if truncated right after `\`, stop at `len`.
                    i = (i + 2).min(len);
                } else if bytes[i] == b'"' {
                    i += 1;
                    break;
                } else {
                    i += 1;
                }
            }
            // Look ahead past ASCII whitespace to distinguish object keys (`"k":`) from string values.
            let mut peek = i;
            while peek < len && bytes[peek].is_ascii_whitespace() {
                peek += 1;
            }
            let kind = if peek < len && bytes[peek] == b':' {
                SnippetTokenKind::Key
            } else {
                SnippetTokenKind::String
            };
            tokens.push((start..i, kind));
            continue;
        }

        if b.is_ascii_digit()
            || (b == b'-' && i + 1 < len && bytes[i + 1].is_ascii_digit())
        {
            flush_punct(&mut tokens, &mut punct_start, i);
            let start = i;
            i += 1;
            while i < len
                && (bytes[i].is_ascii_digit()
                    || matches!(bytes[i], b'.' | b'e' | b'E' | b'+' | b'-'))
            {
                i += 1;
            }
            tokens.push((start..i, SnippetTokenKind::Number));
            continue;
        }

        let prev_is_ident = i > 0 && (bytes[i - 1].is_ascii_alphanumeric() || bytes[i - 1] == b'_');
        if !prev_is_ident {
            if let Some((kw_len, kw_kind)) = match_json_keyword(&bytes[i..]) {
                flush_punct(&mut tokens, &mut punct_start, i);
                tokens.push((i..i + kw_len, kw_kind));
                i += kw_len;
                continue;
            }
        }

        if punct_start.is_none() {
            punct_start = Some(i);
        }
        // Advance cleanly by one UTF-8 character so ranges stay on valid char boundaries.
        let ch_len = snippet[i..].chars().next().map_or(1, char::len_utf8);
        i += ch_len;
    }

    flush_punct(&mut tokens, &mut punct_start, len);
    tokens
}

fn match_json_keyword(slice: &[u8]) -> Option<(usize, SnippetTokenKind)> {
    const KEYWORDS: [(&[u8], SnippetTokenKind); 3] = [
        (b"true", SnippetTokenKind::Boolean),
        (b"false", SnippetTokenKind::Boolean),
        (b"null", SnippetTokenKind::Null),
    ];

    for (kw, kind) in KEYWORDS {
        if slice.starts_with(kw) {
            let boundary_ok = slice
                .get(kw.len())
                .is_none_or(|b| !b.is_ascii_alphanumeric() && *b != b'_');
            if boundary_ok {
                return Some((kw.len(), kind));
            }
        }
    }
    None
}

/// Finds all non-overlapping UTF-8 byte ranges in `text` matching `query`.
///
/// Panic-free for arbitrary UTF-8 including characters whose lowercase form changes byte length.
pub fn find_search_match_ranges(
    text: &str,
    query: Option<&str>,
    case_sensitive: bool,
) -> Vec<Range<usize>> {
    let Some(q) = query else {
        return Vec::new();
    };
    if q.is_empty() || text.is_empty() {
        return Vec::new();
    }

    if case_sensitive {
        return text
            .match_indices(q)
            .map(|(start, m)| start..start + m.len())
            .collect();
    }

    // Fast zero-allocation path for ASCII text + ASCII query.
    if text.is_ascii() && q.is_ascii() {
        let haystack = text.as_bytes();
        let needle = q.as_bytes();
        let nlen = needle.len();
        if nlen > haystack.len() {
            return Vec::new();
        }
        let mut ranges = Vec::new();
        let mut i = 0usize;
        while i + nlen <= haystack.len() {
            if haystack[i..i + nlen].eq_ignore_ascii_case(needle) {
                ranges.push(i..i + nlen);
                i += nlen;
            } else {
                i += 1;
            }
        }
        return ranges;
    }

    // General Unicode case-insensitive path with exact original UTF-8 boundary mapping.
    let lower_q = q.to_lowercase();
    if lower_q.is_empty() {
        return Vec::new();
    }
    let mut lower_text = String::with_capacity(text.len());
    let mut byte_map: Vec<(usize, usize)> = Vec::with_capacity(text.len());
    for (orig_start, ch) in text.char_indices() {
        let orig_end = orig_start + ch.len_utf8();
        for lc in ch.to_lowercase() {
            let before = lower_text.len();
            lower_text.push(lc);
            let added = lower_text.len() - before;
            for _ in 0..added {
                byte_map.push((orig_start, orig_end));
            }
        }
    }

    let mut ranges: Vec<Range<usize>> = Vec::new();
    for (m_start, matched) in lower_text.match_indices(&lower_q) {
        if matched.is_empty() {
            continue;
        }
        let orig_start = byte_map[m_start].0;
        let orig_end = byte_map[m_start + matched.len() - 1].1;
        if ranges.last().is_none_or(|prev| orig_start >= prev.end) {
            ranges.push(orig_start..orig_end);
        }
    }
    ranges
}

/// Splits `text` into contiguous `(slice, is_match)` segments for search match highlighting.
pub fn split_search_highlights<'a>(
    text: &'a str,
    query: Option<&str>,
    case_sensitive: bool,
) -> Vec<(&'a str, bool)> {
    let matches = find_search_match_ranges(text, query, case_sensitive);
    if matches.is_empty() {
        return vec![(text, false)];
    }

    let mut out = Vec::with_capacity(matches.len() * 2 + 1);
    let mut cursor = 0usize;
    for r in matches {
        if r.start > cursor {
            out.push((&text[cursor..r.start], false));
        }
        if r.start < r.end {
            out.push((&text[r.start..r.end], true));
        }
        cursor = r.end;
    }
    if cursor < text.len() {
        out.push((&text[cursor..], false));
    }
    out
}

/// Combines syntax token spans and search match ranges into contiguous styled runs for a
/// collapsed container snippet. Adjacent highlighted slices are coalesced into a single pill
/// so cross-token queries (e.g. `"status":"shipped"`) highlight seamlessly.
pub fn build_highlighted_snippet_runs<'a>(
    snippet: &'a str,
    query: Option<&str>,
    case_sensitive: bool,
) -> Vec<StyledSnippetRun<'a>> {
    if snippet.is_empty() {
        return Vec::new();
    }
    let token_spans = tokenize_json_snippet_spans(snippet);
    let match_ranges = find_search_match_ranges(snippet, query, case_sensitive);

    if match_ranges.is_empty() {
        return token_spans
            .into_iter()
            .map(|(range, kind)| StyledSnippetRun {
                text: &snippet[range],
                kind,
                is_match: false,
            })
            .collect();
    }

    // Track byte ranges so consecutive `is_match` slices can be merged into one pill.
    let mut raw_runs: Vec<(Range<usize>, SnippetTokenKind, bool)> =
        Vec::with_capacity(token_spans.len() + match_ranges.len() * 2);
    let mut mi = 0usize;

    for (t_range, kind) in token_spans {
        while mi < match_ranges.len() && match_ranges[mi].end <= t_range.start {
            mi += 1;
        }
        let mut cursor = t_range.start;
        while mi < match_ranges.len() && match_ranges[mi].start < t_range.end {
            let m = &match_ranges[mi];
            if m.start > cursor {
                raw_runs.push((cursor..m.start, kind, false));
            }
            let hi_start = cursor.max(m.start);
            let hi_end = t_range.end.min(m.end);
            if hi_start < hi_end {
                if let Some(last) = raw_runs.last_mut() {
                    if last.2 && last.0.end == hi_start {
                        last.0.end = hi_end;
                    } else {
                        raw_runs.push((hi_start..hi_end, kind, true));
                    }
                } else {
                    raw_runs.push((hi_start..hi_end, kind, true));
                }
            }
            cursor = hi_end;
            if m.end <= t_range.end {
                mi += 1;
            } else {
                break;
            }
        }
        if cursor < t_range.end {
            raw_runs.push((cursor..t_range.end, kind, false));
        }
    }

    raw_runs
        .into_iter()
        .map(|(range, kind, is_match)| StyledSnippetRun {
            text: &snippet[range],
            kind,
            is_match,
        })
        .collect()
}

/// Computes the next selected row index after a relative keyboard move, clamped to `0..row_count`.
pub fn step_selection(current: Option<usize>, delta: isize, row_count: usize) -> Option<usize> {
    if row_count == 0 {
        return None;
    }
    let last = row_count - 1;
    let base = match current {
        Some(ix) => ix.min(last),
        None => {
            return Some(if delta >= 0 { 0 } else { last });
        }
    };
    let next = if delta >= 0 {
        base.saturating_add(delta as usize).min(last)
    } else {
        base.saturating_sub(delta.unsigned_abs())
    };
    Some(next)
}

/// Finds the nearest visible ancestor row above `row_index` whose depth is strictly less than `depth`.
pub fn find_parent_row(tree: &LazyJsonTree, row_index: usize, depth: usize) -> Option<usize> {
    if depth == 0 || row_index == 0 {
        return None;
    }
    let target_depth = depth - 1;
    let mut cursor = row_index;
    while cursor > 0 {
        cursor -= 1;
        if let Some(row) = tree.visible_row(cursor) {
            if row.depth <= target_depth {
                return Some(cursor);
            }
        }
    }
    None
}

/// Virtualized, lazy-expanding GPUI JSON/JSONL tree view.
pub struct JsonTreeView {
    tree: LazyJsonTree,
    theme: Theme,
    selected_row: Option<usize>,
    search_query: Option<String>,
    search_case_sensitive: bool,
    scroll_handle: UniformListScrollHandle,
    v_scrollbar: ScrollbarState,
    focus_handle: FocusHandle,
    copy_task: Option<Task<()>>,
    last_error: Option<String>,
}

impl JsonTreeView {
    /// Creates a new tree view wrapping an opened [`JsonDocument`].
    pub fn new(doc: JsonDocument, cx: &mut Context<Self>) -> Self {
        let theme = Theme::for_mode(current_theme_mode(cx));
        cx.observe_global::<ThemeGlobal>(|this, cx| {
            this.theme = Theme::for_mode(current_theme_mode(cx));
            cx.notify();
        })
        .detach();

        let selected_row = if doc.line_count() > 0 { Some(0) } else { None };
        Self {
            tree: LazyJsonTree::new(doc),
            theme,
            selected_row,
            search_query: None,
            search_case_sensitive: false,
            scroll_handle: UniformListScrollHandle::new(),
            v_scrollbar: ScrollbarState::new(),
            focus_handle: cx.focus_handle(),
            copy_task: None,
            last_error: None,
        }
    }

    /// Convenience constructor for in-memory JSON/JSONL payloads (e.g. gateway trace bodies).
    pub fn from_bytes(
        bytes: impl Into<Vec<u8>>,
        mode: DocumentMode,
        cx: &mut Context<Self>,
    ) -> io::Result<Self> {
        let source = ByteSource::from_vec(bytes.into());
        let doc = JsonDocument::open_sync(source, mode)?;
        Ok(Self::new(doc, cx))
    }

    /// Replaces the currently displayed document and resets selection & scroll position.
    pub fn set_document(&mut self, doc: JsonDocument, cx: &mut Context<Self>) {
        self.selected_row = if doc.line_count() > 0 { Some(0) } else { None };
        self.tree = LazyJsonTree::new(doc);
        self.copy_task = None;
        self.last_error = None;
        self.scroll_handle.scroll_to_item(0, ScrollStrategy::Top);
        cx.notify();
    }

    /// Returns a reference to the underlying [`JsonDocument`].
    pub fn document(&self) -> &JsonDocument {
        self.tree.document()
    }

    /// Returns a reference to the underlying [`LazyJsonTree`].
    pub fn tree(&self) -> &LazyJsonTree {
        &self.tree
    }

    /// Returns the currently selected visible row index, if any.
    pub fn selected_row(&self) -> Option<usize> {
        self.selected_row
    }

    /// Focuses this tree view so keyboard navigation events go to it.
    pub fn focus_tree(&self, window: &mut Window, cx: &mut Context<Self>) {
        window.focus(&self.focus_handle, cx);
    }

    /// Updates the active search highlight query rendered inside visible rows.
    pub fn set_search_query(
        &mut self,
        query: Option<String>,
        case_sensitive: bool,
        cx: &mut Context<Self>,
    ) {
        self.search_query = query.filter(|q| !q.is_empty());
        self.search_case_sensitive = case_sensitive;
        cx.notify();
    }

    /// Selects a visible row and scrolls it into view with the requested strategy.
    pub fn select_and_scroll(
        &mut self,
        row_index: usize,
        strategy: ScrollStrategy,
        cx: &mut Context<Self>,
    ) {
        let count = self.tree.visible_count();
        if count == 0 {
            self.selected_row = None;
            return;
        }
        let clamped = row_index.min(count - 1);
        self.selected_row = Some(clamped);
        self.scroll_handle.scroll_to_item_strict(clamped, strategy);
        cx.notify();
    }

    /// Jumps to a 0-based line/record index in O(log E), selects its row, and centers it.
    pub fn jump_to_line(&mut self, line_index: usize, cx: &mut Context<Self>) -> bool {
        let Some(row_index) = self.tree.row_index_for_line(line_index) else {
            return false;
        };
        self.select_and_scroll(row_index, ScrollStrategy::Center, cx);
        true
    }

    /// Collapses all expanded containers and frees materialized children.
    pub fn collapse_all(&mut self, cx: &mut Context<Self>) {
        let target_line = self
            .selected_row
            .and_then(|ix| self.tree.visible_row(ix))
            .map(|row| match row.kind {
                RowKind::Node { root_line, .. } | RowKind::LoadMore { root_line, .. } => root_line,
            });
        self.tree.collapse_all();
        self.last_error = None;
        if let Some(line) = target_line {
            if let Some(row_ix) = self.tree.row_index_for_line(line) {
                self.selected_row = Some(row_ix);
                self.scroll_handle
                    .scroll_to_item(row_ix, ScrollStrategy::Nearest);
            }
        }
        cx.notify();
    }

    /// Opens a standalone floating OS preview window for the currently selected node row.
    pub fn open_preview_for_selected(&self, cx: &mut Context<Self>) {
        let Some(ix) = self.selected_row else {
            return;
        };
        let Some(row) = self.tree.visible_row(ix) else {
            return;
        };
        if let RowKind::Node {
            node_id,
            root_line,
            kind,
            value_span,
            error,
            ..
        } = row.kind
        {
            self.open_preview_for_node(node_id, root_line, kind, value_span, error, cx);
        }
    }

    /// Copies the currently selected node's JSON (or unescaped string if small) to the clipboard.
    pub fn copy_selected(&mut self, cx: &mut Context<Self>) {
        let Some(ix) = self.selected_row else {
            return;
        };
        let Some(row) = self.tree.visible_row(ix) else {
            return;
        };
        if let RowKind::Node {
            kind, value_span, ..
        } = row.kind
        {
            self.copy_node_value(kind, value_span, cx);
        }
    }

    fn copy_node_value(&mut self, kind: NodeKind, value_span: ByteSpan, cx: &mut Context<Self>) {
        let source = self.tree.document().source().clone();
        let mode = if kind == NodeKind::String && value_span.len() <= SMALL_STRING_UNESCAPE_COPY_LIMIT
        {
            ReadMode::Unescaped
        } else {
            ReadMode::Raw
        };

        self.copy_task = Some(cx.spawn(async move |this: WeakEntity<Self>, cx: &mut AsyncApp| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    read_value_full(&source, value_span, kind, mode, Some(MAX_COPY_BYTES))
                })
                .await;

            let _ = this.update(cx, |this, cx| {
                this.copy_task = None;
                match result {
                    Ok(full) => {
                        cx.write_to_clipboard(ClipboardItem::new_string(full.text));
                        let msg = if full.truncated {
                            format!(
                                "Copied first {} (capped)",
                                format_bytes(MAX_COPY_BYTES as u64)
                            )
                        } else {
                            "Copied JSON to clipboard".to_string()
                        };
                        cx.emit(JsonTreeEvent::Copied(msg));
                    }
                    Err(err) => {
                        this.last_error = Some(format!("Copy failed: {err}"));
                        cx.notify();
                    }
                }
            });
        }));
    }

    fn open_preview_for_node(
        &self,
        node_id: NodeId,
        root_line: usize,
        kind: NodeKind,
        value_span: ByteSpan,
        error: Option<String>,
        cx: &mut Context<Self>,
    ) {
        let path_segments = self.tree.node_path(node_id);
        let mode = self.tree.document().detected_mode();
        let path = format_node_path(root_line, mode, &path_segments);
        let req = PreviewRequest::new(
            self.tree.document().source().clone(),
            value_span,
            kind,
            path,
            error,
        );
        open_preview_window(req, cx);
    }

    fn toggle_node(&mut self, node_id: NodeId, cx: &mut Context<Self>) {
        match self.tree.toggle(node_id) {
            Ok(_) => {
                self.last_error = None;
                self.clamp_selection();
            }
            Err(err) => {
                self.last_error = Some(err.to_string());
            }
        }
        cx.notify();
    }

    fn expand_node(&mut self, node_id: NodeId, cx: &mut Context<Self>) -> bool {
        match self.tree.expand(node_id) {
            Ok(changed) => {
                self.last_error = None;
                if changed {
                    cx.notify();
                }
                changed
            }
            Err(err) => {
                self.last_error = Some(err.to_string());
                cx.notify();
                false
            }
        }
    }

    fn collapse_node(&mut self, node_id: NodeId, cx: &mut Context<Self>) -> bool {
        let changed = self.tree.collapse(node_id);
        if changed {
            self.last_error = None;
            self.clamp_selection();
            cx.notify();
        }
        changed
    }

    fn load_more_children(&mut self, parent_id: NodeId, cx: &mut Context<Self>) {
        match self.tree.load_more(parent_id) {
            Ok(_) => {
                self.last_error = None;
                self.clamp_selection();
            }
            Err(err) => {
                self.last_error = Some(err.to_string());
            }
        }
        cx.notify();
    }

    fn clamp_selection(&mut self) {
        let count = self.tree.visible_count();
        if count == 0 {
            self.selected_row = None;
        } else if let Some(sel) = self.selected_row {
            if sel >= count {
                self.selected_row = Some(count - 1);
            }
        }
    }

    fn move_selection(&mut self, delta: isize, cx: &mut Context<Self>) {
        let count = self.tree.visible_count();
        if let Some(next) = step_selection(self.selected_row, delta, count) {
            self.selected_row = Some(next);
            self.scroll_handle
                .scroll_to_item(next, ScrollStrategy::Nearest);
            cx.notify();
        }
    }

    fn handle_key_down(
        &mut self,
        event: &KeyDownEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let mods = &event.keystroke.modifiers;
        if mods.control || mods.platform || mods.alt {
            return;
        }

        let key = event.keystroke.key.as_str();
        let key_char = event.keystroke.key_char.as_deref();

        if key == "/" || key_char == Some("/") {
            cx.emit(JsonTreeEvent::FocusSearch);
            return;
        }
        if key == ":" || (key == ";" && mods.shift) || key_char == Some(":") {
            cx.emit(JsonTreeEvent::JumpToLine);
            return;
        }

        let count = self.tree.visible_count();
        if count == 0 {
            return;
        }

        match (key, mods.shift) {
            ("up", _) | ("k", false) => self.move_selection(-1, cx),
            ("down", _) | ("j", false) => self.move_selection(1, cx),
            ("pageup", _) => self.move_selection(-(PAGE_JUMP_ROWS as isize), cx),
            ("pagedown", _) => self.move_selection(PAGE_JUMP_ROWS as isize, cx),
            ("home", _) | ("g", false) => {
                self.selected_row = Some(0);
                self.scroll_handle.scroll_to_item(0, ScrollStrategy::Top);
                cx.notify();
            }
            ("end", _) | ("g", true) | ("G", _) => {
                let last = count - 1;
                self.selected_row = Some(last);
                self.scroll_handle
                    .scroll_to_item(last, ScrollStrategy::Bottom);
                cx.notify();
            }
            ("right", _) | ("l", false) => {
                let Some(sel) = self.selected_row else {
                    return;
                };
                let Some(row) = self.tree.visible_row(sel) else {
                    return;
                };
                match row.kind {
                    RowKind::Node {
                        node_id,
                        kind,
                        is_expanded,
                        ..
                    } => {
                        if kind.is_container() {
                            if !is_expanded {
                                self.expand_node(node_id, cx);
                            } else if sel + 1 < self.tree.visible_count() {
                                self.move_selection(1, cx);
                            }
                        }
                    }
                    RowKind::LoadMore { parent_id, .. } => {
                        self.load_more_children(parent_id, cx);
                    }
                }
            }
            ("left", _) | ("h", false) => {
                let Some(sel) = self.selected_row else {
                    return;
                };
                let Some(row) = self.tree.visible_row(sel) else {
                    return;
                };
                match row.kind {
                    RowKind::Node {
                        node_id,
                        is_expanded,
                        ..
                    } if is_expanded => {
                        self.collapse_node(node_id, cx);
                    }
                    _ => {
                        if let Some(parent_row) = find_parent_row(&self.tree, sel, row.depth) {
                            self.selected_row = Some(parent_row);
                            self.scroll_handle
                                .scroll_to_item(parent_row, ScrollStrategy::Nearest);
                            cx.notify();
                        }
                    }
                }
            }
            ("enter", _) | ("space", _) => {
                let Some(sel) = self.selected_row else {
                    return;
                };
                let Some(row) = self.tree.visible_row(sel) else {
                    return;
                };
                match row.kind {
                    RowKind::Node {
                        node_id,
                        root_line,
                        kind,
                        value_span,
                        error,
                        ..
                    } => {
                        if kind.is_container() {
                            self.toggle_node(node_id, cx);
                        } else {
                            self.open_preview_for_node(
                                node_id, root_line, kind, value_span, error, cx,
                            );
                        }
                    }
                    RowKind::LoadMore { parent_id, .. } => {
                        self.load_more_children(parent_id, cx);
                    }
                }
            }
            ("p", false) => {
                self.open_preview_for_selected(cx);
            }
            ("y", false) => {
                self.copy_selected(cx);
            }
            _ => {}
        }
    }

    fn render_rows(&mut self, range: Range<usize>, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let mut out = Vec::with_capacity(range.len());
        let mode = self.tree.document().detected_mode();
        for row_index in range {
            if let Some(row) = self.tree.visible_row(row_index) {
                out.push(self.render_row(row, mode, cx));
            }
        }
        out
    }

    fn render_row(
        &self,
        row: VisibleRow,
        mode: DetectedMode,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let t = self.theme;
        let row_index = row.row_index;
        let depth = row.depth;
        let is_selected = self.selected_row == Some(row_index);

        match row.kind {
            RowKind::LoadMore {
                parent_id,
                loaded_count,
                remaining_bytes,
                ..
            } => {
                let base_bg = if is_selected {
                    t.bg_row_selected
                } else {
                    t.bg_surface
                };

                let label = format!(
                    "+ Load next {} items ({} loaded, ~{} remaining)",
                    self.tree.page_size(),
                    format_count(loaded_count),
                    format_bytes(remaining_bytes)
                );

                div()
                    .id(("load-more-row", row_index))
                    .h(px(ROW_HEIGHT))
                    .w_full()
                    .flex()
                    .items_center()
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .bg(base_bg)
                    .hover(|s| s.bg(if is_selected { t.bg_row_selected } else { t.bg_row_hover }))
                    .cursor_pointer()
                    .on_click(cx.listener(move |this, _ev, window, cx| {
                        window.focus(&this.focus_handle, cx);
                        this.selected_row = Some(row_index);
                        this.load_more_children(parent_id, cx);
                    }))
                    .child(self.render_left_strip(is_selected, false, base_bg))
                    .child(self.render_indent_guides(depth))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .pr_3()
                            .flex()
                            .items_center()
                            .child(
                                div()
                                    .px_2()
                                    .py(px(2.0))
                                    .rounded(px(2.0))
                                    .bg(t.bg_surface)
                                    .border_1()
                                    .border_color(t.border_default)
                                    .hover(|s| s.bg(t.bg_chip))
                                    .font_family(MONO_FONT)
                                    .text_size(px(11.5))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(t.accent)
                                    .child(label),
                            ),
                    )
                    .into_any_element()
            }
            RowKind::Node {
                node_id,
                root_line,
                key,
                kind,
                value_span,
                is_expanded,
                error,
            } => {
                let is_invalid = kind == NodeKind::Invalid;
                let base_bg = if is_selected {
                    t.bg_row_selected
                } else if is_invalid {
                    t.bg_invalid_row
                } else {
                    t.bg_surface
                };

                let source = self.tree.document().source();
                let (value_el, _preview_truncated) = self.render_value_content(
                    source,
                    kind,
                    value_span,
                    is_expanded,
                    depth == 0,
                    error.as_deref(),
                );

                let error_for_preview = error.clone();
                let group_name = SharedString::from(format!("row-{row_index}"));

                let chevron = if kind.is_container() {
                    if is_expanded {
                        "▾"
                    } else {
                        "▸"
                    }
                } else {
                    ""
                };

                let line_num = if mode == DetectedMode::Jsonl {
                    root_line + 1
                } else {
                    1
                };

                let mut row_div = div()
                    .id(("json-row", row_index))
                    .group(group_name.clone())
                    .h(px(ROW_HEIGHT))
                    .w_full()
                    .flex()
                    .items_center()
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .bg(base_bg)
                    .hover(|s| s.bg(if is_selected { t.bg_row_selected } else { t.bg_row_hover }))
                    .cursor(if kind.is_container() {
                        gpui::CursorStyle::PointingHand
                    } else {
                        gpui::CursorStyle::Arrow
                    })
                    .on_click(cx.listener(move |this, _ev, window, cx| {
                        window.focus(&this.focus_handle, cx);
                        this.selected_row = Some(row_index);
                        if kind.is_container() {
                            this.toggle_node(node_id, cx);
                        } else {
                            cx.notify();
                        }
                    }));

                // Crisp 1px top hairline between top-level JSONL records.
                if depth == 0 && row_index > 0 {
                    row_div = row_div.border_t_1().border_color(t.border_subtle);
                }

                row_div = row_div.child(self.render_left_strip(is_selected, is_invalid, base_bg));

                if depth == 0 {
                    row_div = row_div.child(self.render_root_gutter(
                        line_num,
                        chevron,
                        value_span.len(),
                        is_expanded,
                        is_selected,
                    ));
                } else {
                    row_div = row_div.child(self.render_indent_guides(depth));
                }

                // Middle content column (strict single line, clipped cleanly before right action buttons).
                let content_col = div()
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .pr_2()
                    .flex()
                    .items_center()
                    .gap_1()
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .font_family(MONO_FONT)
                    .text_size(px(12.5))
                    .when(depth > 0, |d| {
                        d.child(
                            div()
                                .w(px(14.0))
                                .flex_shrink_0()
                                .flex()
                                .items_center()
                                .justify_center()
                                .text_size(px(11.0))
                                .text_color(if is_expanded {
                                    t.text_primary
                                } else {
                                    t.text_secondary
                                })
                                .child(chevron),
                        )
                    })
                    .when_some(key, |d, k| d.child(self.render_key(k)))
                    .child(value_el);

                // Right hover / selected action cluster: outlined Copy + high-contrast monochrome Preview.
                let copy_btn = div()
                    .id(("copy-btn", row_index))
                    .px_2()
                    .py(px(2.0))
                    .rounded(px(2.0))
                    .cursor_pointer()
                    .bg(t.bg_button)
                    .border_1()
                    .border_color(t.border_default)
                    .hover(|s| s.bg(t.bg_button_hover))
                    .text_size(px(11.0))
                    .font_weight(FontWeight::BOLD)
                    .text_color(t.text_primary)
                    .on_click(cx.listener(move |this, _ev, _window, cx| {
                        cx.stop_propagation();
                        this.selected_row = Some(row_index);
                        this.copy_node_value(kind, value_span, cx);
                        cx.notify();
                    }))
                    .child("Copy");

                let preview_btn = div()
                    .id(("preview-btn", row_index))
                    .px_2()
                    .py(px(2.0))
                    .rounded(px(2.0))
                    .cursor_pointer()
                    .bg(t.bg_button_primary)
                    .hover(|s| s.bg(t.bg_button_primary_hover))
                    .text_size(px(11.0))
                    .font_weight(FontWeight::BOLD)
                    .text_color(t.text_on_primary)
                    .on_click(cx.listener(move |this, _ev, _window, cx| {
                        cx.stop_propagation();
                        this.selected_row = Some(row_index);
                        this.open_preview_for_node(
                            node_id,
                            root_line,
                            kind,
                            value_span,
                            error_for_preview.clone(),
                            cx,
                        );
                        cx.notify();
                    }))
                    .child("Preview");

                let actions_col = div()
                    .flex_shrink_0()
                    .flex()
                    .items_center()
                    .gap(px(4.0))
                    .pl_2()
                    .pr_3()
                    .opacity(0.0)
                    .group_hover(group_name, |s| s.opacity(1.0))
                    .child(copy_btn)
                    .child(preview_btn);

                row_div
                    .child(content_col)
                    .child(actions_col)
                    .into_any_element()
            }
        }
    }

    fn render_left_strip(&self, is_selected: bool, is_invalid: bool, base_bg: Rgba) -> impl IntoElement {
        let t = self.theme;
        let color = if is_selected {
            t.accent
        } else if is_invalid {
            t.border_invalid
        } else {
            base_bg
        };
        div().w(px(2.0)).h_full().flex_shrink_0().bg(color)
    }

    fn render_root_gutter(
        &self,
        line_num: usize,
        chevron: &'static str,
        line_bytes: u64,
        is_expanded: bool,
        is_selected: bool,
    ) -> impl IntoElement {
        let t = self.theme;
        let line_color = if is_expanded || is_selected {
            t.text_primary
        } else {
            t.line_number
        };
        let chevron_color = if is_expanded {
            t.text_primary
        } else {
            t.text_secondary
        };
        let offset_color = if is_expanded || is_selected {
            t.text_secondary
        } else {
            t.text_muted
        };

        let line_num_w = line_number_column_width(self.tree.document().line_count());

        div()
            .flex_shrink_0()
            .h_full()
            .pl(px(6.0))
            .pr(px(6.0))
            .flex()
            .items_center()
            .gap(px(4.0))
            .font_family(MONO_FONT)
            .text_size(px(12.0))
            .child(
                div()
                    .w(px(line_num_w))
                    .flex_shrink_0()
                    .flex()
                    .justify_end()
                    .whitespace_nowrap()
                    .text_color(line_color)
                    .child(format_count(line_num)),
            )
            .child(
                div()
                    .w(px(14.0))
                    .flex_shrink_0()
                    .flex()
                    .items_center()
                    .justify_center()
                    .text_size(px(12.0))
                    .text_color(chevron_color)
                    .child(chevron),
            )
            .child(
                div()
                    .w(px(BYTE_OFFSET_COL_WIDTH))
                    .flex_shrink_0()
                    .whitespace_nowrap()
                    .text_size(px(11.5))
                    .text_color(offset_color)
                    .child(format_bytes(line_bytes)),
            )
    }

    fn render_indent_guides(&self, depth: usize) -> impl IntoElement {
        let t = self.theme;
        let mut guides = div().pl(px(14.0)).flex().items_center().h_full().flex_shrink_0();
        if depth == 0 {
            return guides;
        }
        // `(depth - 1)` full-width indent guide columns, plus the active level's vertical guide.
        for _ in 0..depth.saturating_sub(1) {
            guides = guides.child(
                div()
                    .w(px(INDENT_PX))
                    .h_full()
                    .flex_shrink_0()
                    .border_l_1()
                    .border_color(t.border_subtle),
            );
        }
        guides.child(
            div()
                .w(px(8.0))
                .h_full()
                .flex_shrink_0()
                .border_l_1()
                .border_color(t.border_subtle),
        )
    }

    fn render_key(&self, key: ChildKey) -> impl IntoElement {
        let t = self.theme;
        match key {
            ChildKey::Key { name, .. } => {
                let quoted = format!("\"{name}\"");
                div()
                    .flex_shrink_0()
                    .flex()
                    .items_center()
                    .child(self.render_highlighted_text(&quoted, t.key_color, FontWeight::MEDIUM))
                    .child(div().text_color(t.text_secondary).mr_1().child(":"))
            }
            ChildKey::Index(idx) => div()
                .flex_shrink_0()
                .mr_1()
                .text_color(t.index_color)
                .font_weight(FontWeight::MEDIUM)
                .child(format!("[{idx}]")),
        }
    }

    fn render_highlighted_text(
        &self,
        text: &str,
        base_color: Rgba,
        weight: FontWeight,
    ) -> AnyElement {
        let t = self.theme;
        let query = self.search_query.as_deref();
        let segments = split_search_highlights(text, query, self.search_case_sensitive);

        if segments.len() == 1 && !segments[0].1 {
            return div()
                .text_color(base_color)
                .font_weight(weight)
                .child(text.to_string())
                .into_any_element();
        }

        let mut row = div()
            .flex()
            .items_center()
            .whitespace_nowrap()
            .font_weight(weight);
        for (seg, is_match) in segments {
            if is_match {
                row = row.child(
                    div()
                        .flex_shrink_0()
                        .px(px(2.0))
                        .rounded(px(2.0))
                        .bg(t.bg_secondary_container)
                        .text_color(t.text_on_secondary_container)
                        .child(seg.to_string()),
                );
            } else {
                row = row.child(
                    div()
                        .flex_shrink_0()
                        .text_color(base_color)
                        .child(seg.to_string()),
                );
            }
        }
        row.into_any_element()
    }

    fn render_syntax_snippet(&self, snippet: &str, truncated: bool) -> AnyElement {
        let t = self.theme;
        let query = self.search_query.as_deref();
        let runs = build_highlighted_snippet_runs(snippet, query, self.search_case_sensitive);

        let mut row = div()
            .flex_1()
            .min_w_0()
            .flex()
            .items_center()
            .overflow_hidden()
            .whitespace_nowrap();

        for run in runs {
            if run.is_match {
                row = row.child(
                    div()
                        .flex_shrink_0()
                        .px(px(2.0))
                        .rounded(px(2.0))
                        .bg(t.bg_secondary_container)
                        .text_color(t.text_on_secondary_container)
                        .child(run.text.to_string()),
                );
            } else {
                let color = match run.kind {
                    SnippetTokenKind::Key => t.key_color,
                    SnippetTokenKind::String => t.string_color,
                    SnippetTokenKind::Number => t.number_color,
                    SnippetTokenKind::Boolean => t.bool_color,
                    SnippetTokenKind::Null => t.null_color,
                    SnippetTokenKind::Punctuation => t.text_secondary,
                };
                row = row.child(
                    div()
                        .flex_shrink_0()
                        .text_color(color)
                        .child(run.text.to_string()),
                );
            }
        }

        if truncated {
            row = row.child(div().flex_shrink_0().text_color(t.text_muted).child("…"));
        }

        row.into_any_element()
    }

    fn render_value_content(
        &self,
        source: &ByteSource,
        kind: NodeKind,
        value_span: ByteSpan,
        is_expanded: bool,
        is_root: bool,
        error: Option<&str>,
    ) -> (AnyElement, bool) {
        let t = self.theme;
        match kind {
            NodeKind::Object | NodeKind::Array => {
                if is_expanded {
                    let open_tok = if kind == NodeKind::Object { "{" } else { "[" };
                    let el = div()
                        .text_color(t.text_secondary)
                        .child(open_tok)
                        .into_any_element();
                    (el, false)
                } else {
                    let summary = container_summary(source, value_span, DEFAULT_SUMMARY_CHARS);
                    let (bytes, snippet_str, truncated) = match summary {
                        Ok(s) => (s.total_bytes, s.snippet, s.truncated),
                        Err(_) => (value_span.len(), String::new(), false),
                    };

                    let show_size_pill = !is_root && (truncated || bytes >= 1024);
                    let snippet_el = self.render_syntax_snippet(&snippet_str, truncated);

                    let el = div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .items_center()
                        .gap_2()
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .child(snippet_el)
                        .when(show_size_pill, |d| {
                            d.child(
                                div()
                                    .flex_shrink_0()
                                    .px(px(5.0))
                                    .py(px(1.0))
                                    .rounded(px(2.0))
                                    .bg(t.bg_chip)
                                    .text_size(px(10.5))
                                    .text_color(t.text_muted)
                                    .child(format_bytes(bytes)),
                            )
                        })
                        .into_any_element();
                    (el, false)
                }
            }
            NodeKind::String => {
                let preview = inline_preview(
                    source,
                    value_span,
                    NodeKind::String,
                    ReadMode::Unescaped,
                    DEFAULT_PREVIEW_CHARS,
                );
                let (display, truncated, total_bytes) = match preview {
                    Ok(p) => {
                        let text = if p.truncated {
                            format!("\"{}…\"", p.text)
                        } else {
                            format!("\"{}\"", p.text)
                        };
                        (text, p.truncated, p.total_bytes)
                    }
                    Err(err) => (format!("<read error: {err}>"), false, value_span.len()),
                };

                let el = div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .items_center()
                    .gap_2()
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .child(self.render_highlighted_text(
                                &display,
                                t.string_color,
                                FontWeight::NORMAL,
                            )),
                    )
                    .when(truncated, |d| {
                        d.child(
                            div()
                                .flex_shrink_0()
                                .px(px(5.0))
                                .py(px(1.0))
                                .rounded(px(2.0))
                                .bg(t.bg_tertiary_container)
                                .text_size(px(10.5))
                                .text_color(t.text_on_tertiary_container)
                                .child(format_bytes(total_bytes)),
                        )
                    })
                    .into_any_element();
                (el, truncated)
            }
            NodeKind::Scalar => {
                let preview = inline_preview(
                    source,
                    value_span,
                    NodeKind::Scalar,
                    ReadMode::Raw,
                    DEFAULT_PREVIEW_CHARS,
                );
                let (display, truncated) = match preview {
                    Ok(p) => {
                        let text = if p.truncated {
                            format!("{}…", p.text)
                        } else {
                            p.text
                        };
                        (text, p.truncated)
                    }
                    Err(err) => (format!("<read error: {err}>"), false),
                };

                let color = match classify_scalar_tone(&display) {
                    ScalarTone::Boolean => t.bool_color,
                    ScalarTone::Null => t.null_color,
                    ScalarTone::Number => t.number_color,
                    ScalarTone::Other => t.text_primary,
                };

                let el = div()
                    .flex_1()
                    .min_w_0()
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .child(self.render_highlighted_text(&display, color, FontWeight::NORMAL))
                    .into_any_element();
                (el, truncated)
            }
            NodeKind::Invalid => {
                let preview = inline_preview(
                    source,
                    value_span,
                    NodeKind::Invalid,
                    ReadMode::Raw,
                    DEFAULT_PREVIEW_CHARS,
                );
                let (snippet, truncated) = match preview {
                    Ok(p) => {
                        let text = if p.truncated {
                            format!("{}…", p.text)
                        } else {
                            p.text
                        };
                        (text, p.truncated)
                    }
                    Err(err) => (format!("<read error: {err}>"), false),
                };
                let reason = error.unwrap_or("malformed JSON");

                let el = div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .items_center()
                    .gap_2()
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .child(
                        div()
                            .flex_shrink_0()
                            .px(px(5.0))
                            .py(px(1.0))
                            .rounded(px(2.0))
                            .bg(t.bg_invalid_badge)
                            .border_1()
                            .border_color(t.border_invalid)
                            .text_size(px(10.0))
                            .font_weight(FontWeight::BOLD)
                            .text_color(t.invalid_text)
                            .child("INVALID"),
                    )
                    .child(
                        div()
                            .flex_shrink_0()
                            .text_size(px(11.5))
                            .text_color(t.invalid_text)
                            .child(reason.to_string()),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .child(self.render_highlighted_text(
                                &snippet,
                                t.text_muted,
                                FontWeight::NORMAL,
                            )),
                    )
                    .into_any_element();
                (el, truncated)
            }
        }
    }
}

impl Focusable for JsonTreeView {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for JsonTreeView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = self.theme;
        let row_count = self.tree.visible_count();

        div()
            .id("json-tree-container")
            .track_focus(&self.focus_handle)
            .on_key_down(cx.listener(Self::handle_key_down))
            .flex_1()
            .min_h_0()
            .min_w_0()
            .w_full()
            .flex()
            .flex_col()
            .bg(t.bg_surface)
            .when_some(self.last_error.clone(), |d, err| {
                d.child(
                    div()
                        .px_3()
                        .py(px(5.0))
                        .bg(t.bg_invalid_row)
                        .border_b_1()
                        .border_color(t.border_invalid)
                        .font_family(MONO_FONT)
                        .text_size(px(11.5))
                        .text_color(t.invalid_text)
                        .child(format!("Tree error: {err}")),
                )
            })
            .child(if row_count == 0 {
                div()
                    .flex_1()
                    .flex()
                    .items_center()
                    .justify_center()
                    .font_family(MONO_FONT)
                    .text_color(t.text_muted)
                    .text_size(px(13.0))
                    .child("Document has no JSON records.")
                    .into_any_element()
            } else {
                let base_scroll = self.scroll_handle.0.borrow().base_handle.clone();
                div()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .flex()
                    .child(
                        uniform_list(
                            "json-tree",
                            row_count,
                            cx.processor(|this, range: Range<usize>, _window, cx| {
                                this.render_rows(range, cx)
                            }),
                        )
                        .track_scroll(&self.scroll_handle)
                        .flex_1()
                        .min_h_0()
                        .min_w_0()
                        .h_full(),
                    )
                    .child(vertical_scrollbar(
                        base_scroll,
                        self.v_scrollbar.clone(),
                        t,
                    ))
                    .into_any_element()
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preview_button_style_highlights_truncated_and_invalid_values() {
        assert_eq!(
            preview_button_style(NodeKind::String, ByteSpan::new(0, 10), false),
            PreviewButtonStyle::Hidden
        );
        assert_eq!(
            preview_button_style(NodeKind::String, ByteSpan::new(0, 80), false),
            PreviewButtonStyle::Subtle
        );
        assert_eq!(
            preview_button_style(NodeKind::String, ByteSpan::new(0, 500), true),
            PreviewButtonStyle::Prominent
        );
        assert_eq!(
            preview_button_style(NodeKind::Object, ByteSpan::new(0, 12), false),
            PreviewButtonStyle::Subtle
        );
        assert_eq!(
            preview_button_style(NodeKind::Invalid, ByteSpan::new(0, 5), false),
            PreviewButtonStyle::Prominent
        );
    }

    #[test]
    fn step_selection_clamps_to_bounds() {
        assert_eq!(step_selection(None, 1, 0), None);
        assert_eq!(step_selection(None, 1, 10), Some(0));
        assert_eq!(step_selection(None, -1, 10), Some(9));
        assert_eq!(step_selection(Some(0), -5, 10), Some(0));
        assert_eq!(step_selection(Some(2), 3, 10), Some(5));
        assert_eq!(step_selection(Some(8), 20, 10), Some(9));
    }

    #[test]
    fn find_parent_row_locates_enclosing_container() {
        let data = br#"{"a":{"b":1,"c":[10,20]}}"#;
        let doc = JsonDocument::open_sync(ByteSource::from_slice(data), DocumentMode::SingleJson)
            .expect("open doc");
        let mut tree = LazyJsonTree::new(doc);

        // Expand root -> row 1 is "a" (depth 1).
        tree.expand(NodeId::Root(0)).expect("expand root");
        let row_a = tree.visible_row(1).expect("row a");
        let RowKind::Node {
            node_id: a_id, ..
        } = row_a.kind
        else {
            panic!("expected node");
        };

        // Expand "a" -> row 2 is "b" (depth 2), row 3 is "c" (depth 2).
        tree.expand(a_id).expect("expand a");
        assert_eq!(find_parent_row(&tree, 0, 0), None);
        assert_eq!(find_parent_row(&tree, 1, 1), Some(0));
        assert_eq!(find_parent_row(&tree, 2, 2), Some(1));
        assert_eq!(find_parent_row(&tree, 3, 2), Some(1));
    }

    #[test]
    fn line_number_column_width_scales_for_large_files_without_clipping() {
        let small = line_number_column_width(100);
        let medium = line_number_column_width(50_000);
        let million = line_number_column_width(1_145_818);
        assert!(small <= 34.0);
        assert!(medium > small);
        assert!(million >= 74.0);
    }

    #[test]
    fn tokenize_json_snippet_classifies_keys_strings_primitives_and_truncation() {
        let snippet = r#"{"order_id":"ord_99","total":-249.50,"ok":true,"nil":null,"note":"trunc"#;
        let tokens: Vec<(&str, SnippetTokenKind)> = tokenize_json_snippet_spans(snippet)
            .into_iter()
            .map(|(r, k)| (&snippet[r], k))
            .collect();

        assert_eq!(
            tokens,
            vec![
                ("{", SnippetTokenKind::Punctuation),
                ("\"order_id\"", SnippetTokenKind::Key),
                (":", SnippetTokenKind::Punctuation),
                ("\"ord_99\"", SnippetTokenKind::String),
                (",", SnippetTokenKind::Punctuation),
                ("\"total\"", SnippetTokenKind::Key),
                (":", SnippetTokenKind::Punctuation),
                ("-249.50", SnippetTokenKind::Number),
                (",", SnippetTokenKind::Punctuation),
                ("\"ok\"", SnippetTokenKind::Key),
                (":", SnippetTokenKind::Punctuation),
                ("true", SnippetTokenKind::Boolean),
                (",", SnippetTokenKind::Punctuation),
                ("\"nil\"", SnippetTokenKind::Key),
                (":", SnippetTokenKind::Punctuation),
                ("null", SnippetTokenKind::Null),
                (",", SnippetTokenKind::Punctuation),
                ("\"note\"", SnippetTokenKind::Key),
                (":", SnippetTokenKind::Punctuation),
                ("\"trunc", SnippetTokenKind::String),
            ]
        );
    }

    #[test]
    fn split_search_highlights_handles_case_sensitivity_and_unicode() {
        assert_eq!(
            split_search_highlights("status: Shipped and shipped", Some("shipped"), false),
            vec![
                ("status: ", false),
                ("Shipped", true),
                (" and ", false),
                ("shipped", true),
            ]
        );
        assert_eq!(
            split_search_highlights("status: Shipped and shipped", Some("shipped"), true),
            vec![("status: Shipped and ", false), ("shipped", true)]
        );
        // Unicode char whose lowercase expands (`İ` -> `i\u{307}`) must never panic.
        let unicode = "İstanbul café CAFÉ";
        let segs = split_search_highlights(unicode, Some("café"), false);
        assert_eq!(
            segs,
            vec![("İstanbul ", false), ("café", true), (" ", false), ("CAFÉ", true)]
        );
    }

    #[test]
    fn build_highlighted_snippet_runs_highlights_within_and_across_tokens() {
        let snippet = r#"{"status":"shipped","n":42}"#;

        // Single-token substring match (`shipped` inside `"shipped"`).
        let runs = build_highlighted_snippet_runs(snippet, Some("shipped"), false);
        let highlighted: Vec<&str> = runs.iter().filter(|r| r.is_match).map(|r| r.text).collect();
        assert_eq!(highlighted, vec!["shipped"]);
        let reconstructed: String = runs.iter().map(|r| r.text).collect();
        assert_eq!(reconstructed, snippet);

        // Cross-token match coalesces into a single seamless highlight pill.
        let cross = build_highlighted_snippet_runs(snippet, Some("\"status\":\"shipped\""), false);
        let cross_hi: Vec<&str> = cross
            .iter()
            .filter(|r| r.is_match)
            .map(|r| r.text)
            .collect();
        assert_eq!(cross_hi, vec!["\"status\":\"shipped\""]);
        let cross_reconstructed: String = cross.iter().map(|r| r.text).collect();
        assert_eq!(cross_reconstructed, snippet);
    }
}
