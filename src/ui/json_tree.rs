//! Reusable virtualized lazy JSON/JSONL tree widget (`JsonTreeView`).
//!
//! Designed to be embedded both in the standalone `sparrow-jsonl` desktop app and
//! in future Sparrow gateway UI views for inspecting disk-backed or in-memory JSON payloads.

use std::io;
use std::ops::Range;

use gpui::{
    div, prelude::*, px, uniform_list, AnyElement, App, Context, FocusHandle, Focusable,
    FontWeight, KeyDownEvent, Render, ScrollStrategy, UniformListScrollHandle, Window,
};

use crate::json::{
    container_summary, inline_preview, ByteSource, ByteSpan, ChildKey, DetectedMode, DocumentMode,
    JsonDocument, LazyJsonTree, NodeId, NodeKind, ReadMode, RowKind, VisibleRow,
};

use super::preview::{open_preview_window, PreviewRequest};
use super::theme::{
    classify_scalar_tone, format_bytes, format_count, format_node_path, ScalarTone, Theme,
    DEFAULT_PREVIEW_CHARS, DEFAULT_SUMMARY_CHARS, INDENT_PX, LINE_GUTTER_WIDTH, MONO_FONT,
    ROW_HEIGHT,
};

/// Number of rows moved by `PageUp` / `PageDown`.
const PAGE_JUMP_ROWS: usize = 20;

/// Minimum byte length of an untruncated leaf value to still display a subtle Preview button.
const SUBTLE_PREVIEW_MIN_BYTES: u64 = 64;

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
pub fn preview_button_style(kind: NodeKind, value_span: ByteSpan, truncated: bool) -> PreviewButtonStyle {
    if truncated || kind == NodeKind::Invalid {
        PreviewButtonStyle::Prominent
    } else if kind.is_container() || value_span.len() >= SUBTLE_PREVIEW_MIN_BYTES {
        PreviewButtonStyle::Subtle
    } else {
        PreviewButtonStyle::Hidden
    }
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
    scroll_handle: UniformListScrollHandle,
    focus_handle: FocusHandle,
    last_error: Option<String>,
}

impl JsonTreeView {
    /// Creates a new tree view wrapping an opened [`JsonDocument`].
    pub fn new(doc: JsonDocument, cx: &mut Context<Self>) -> Self {
        let selected_row = if doc.line_count() > 0 { Some(0) } else { None };
        Self {
            tree: LazyJsonTree::new(doc),
            theme: Theme::dark(),
            selected_row,
            scroll_handle: UniformListScrollHandle::new(),
            focus_handle: cx.focus_handle(),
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
        let count = self.tree.visible_count();
        if count == 0 {
            return;
        }

        match event.keystroke.key.as_str() {
            "up" | "k" => self.move_selection(-1, cx),
            "down" | "j" => self.move_selection(1, cx),
            "pageup" => self.move_selection(-(PAGE_JUMP_ROWS as isize), cx),
            "pagedown" => self.move_selection(PAGE_JUMP_ROWS as isize, cx),
            "home" => {
                self.selected_row = Some(0);
                self.scroll_handle.scroll_to_item(0, ScrollStrategy::Top);
                cx.notify();
            }
            "end" => {
                let last = count - 1;
                self.selected_row = Some(last);
                self.scroll_handle
                    .scroll_to_item(last, ScrollStrategy::Bottom);
                cx.notify();
            }
            "right" | "l" => {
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
            "left" | "h" => {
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
            "enter" | "space" => {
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
            "p" => {
                self.open_preview_for_selected(cx);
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
                } else if row_index % 2 == 1 {
                    t.bg_row_alt
                } else {
                    t.bg_base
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
                    .hover(|s| s.bg(t.bg_row_hover))
                    .cursor_pointer()
                    .border_l_2()
                    .border_color(if is_selected { t.accent } else { base_bg })
                    .on_click(cx.listener(move |this, _ev, window, cx| {
                        window.focus(&this.focus_handle, cx);
                        this.selected_row = Some(row_index);
                        this.load_more_children(parent_id, cx);
                    }))
                    .child(self.render_gutter(None))
                    .child(
                        div()
                            .pl(px(depth as f32 * INDENT_PX + 18.0))
                            .pr_3()
                            .flex()
                            .items_center()
                            .child(
                                div()
                                    .px(px(8.0))
                                    .py(px(2.0))
                                    .rounded(px(4.0))
                                    .bg(t.bg_button)
                                    .border_1()
                                    .border_color(t.border_default)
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
                } else if row_index % 2 == 1 {
                    t.bg_row_alt
                } else {
                    t.bg_base
                };

                let gutter_num = if depth == 0 && mode == DetectedMode::Jsonl {
                    Some(root_line + 1)
                } else if depth == 0 {
                    Some(1)
                } else {
                    None
                };

                let source = self.tree.document().source();
                let (value_el, preview_truncated) =
                    self.render_value_content(source, kind, value_span, is_expanded, error.as_deref());

                let btn_style = preview_button_style(kind, value_span, preview_truncated);
                let error_for_preview = error.clone();

                let chevron = if kind.is_container() {
                    if is_expanded { "▾" } else { "▸" }
                } else {
                    ""
                };

                div()
                    .id(("json-row", row_index))
                    .h(px(ROW_HEIGHT))
                    .w_full()
                    .flex()
                    .items_center()
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .bg(base_bg)
                    .hover(|s| s.bg(t.bg_row_hover))
                    .border_l_2()
                    .border_color(if is_selected {
                        t.accent
                    } else if is_invalid {
                        t.border_invalid
                    } else {
                        base_bg
                    })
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
                    }))
                    .child(self.render_gutter(gutter_num))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .h_full()
                            .pl(px(depth as f32 * INDENT_PX))
                            .pr_2()
                            .flex()
                            .items_center()
                            .gap_1()
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .font_family(MONO_FONT)
                            .text_size(px(12.5))
                            .child(
                                div()
                                    .w(px(16.0))
                                    .flex_shrink_0()
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .text_size(px(11.0))
                                    .text_color(t.text_secondary)
                                    .child(chevron),
                            )
                            .when_some(key, |row_div, k| row_div.child(self.render_key(k)))
                            .child(value_el),
                    )
                    .when(btn_style != PreviewButtonStyle::Hidden, |row_div| {
                        let prominent = btn_style == PreviewButtonStyle::Prominent;
                        row_div.child(
                            div()
                                .id(("preview-btn", row_index))
                                .flex_shrink_0()
                                .mr_2()
                                .px(px(7.0))
                                .py(px(2.0))
                                .rounded(px(4.0))
                                .cursor_pointer()
                                .border_1()
                                .border_color(if prominent {
                                    t.border_focus
                                } else {
                                    t.border_default
                                })
                                .bg(if prominent {
                                    t.bg_button_accent
                                } else {
                                    t.bg_button
                                })
                                .hover(|s| {
                                    s.bg(if prominent {
                                        t.bg_button_accent_hover
                                    } else {
                                        t.bg_button_hover
                                    })
                                })
                                .text_size(px(10.5))
                                .font_weight(if prominent {
                                    FontWeight::SEMIBOLD
                                } else {
                                    FontWeight::NORMAL
                                })
                                .text_color(if prominent {
                                    t.text_primary
                                } else {
                                    t.text_secondary
                                })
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
                                .child("Preview"),
                        )
                    })
                    .into_any_element()
            }
        }
    }

    fn render_gutter(&self, line_num: Option<usize>) -> impl IntoElement {
        let t = self.theme;
        let label = line_num.map(|n| n.to_string()).unwrap_or_default();
        div()
            .w(px(LINE_GUTTER_WIDTH))
            .flex_shrink_0()
            .h_full()
            .pr_2()
            .flex()
            .items_center()
            .justify_end()
            .border_r_1()
            .border_color(t.border_subtle)
            .font_family(MONO_FONT)
            .text_size(px(11.0))
            .text_color(t.line_number)
            .child(label)
    }

    fn render_key(&self, key: ChildKey) -> impl IntoElement {
        let t = self.theme;
        match key {
            ChildKey::Key { name, .. } => div()
                .flex_shrink_0()
                .flex()
                .items_center()
                .child(
                    div()
                        .text_color(t.key_color)
                        .font_weight(FontWeight::MEDIUM)
                        .child(name),
                )
                .child(div().text_color(t.text_muted).mr_1().child(":")),
            ChildKey::Index(idx) => div()
                .flex_shrink_0()
                .mr_1()
                .text_color(t.index_color)
                .font_weight(FontWeight::MEDIUM)
                .child(format!("[{idx}]")),
        }
    }

    fn render_value_content(
        &self,
        source: &ByteSource,
        kind: NodeKind,
        value_span: ByteSpan,
        is_expanded: bool,
        error: Option<&str>,
    ) -> (AnyElement, bool) {
        let t = self.theme;
        match kind {
            NodeKind::Object | NodeKind::Array => {
                if is_expanded {
                    let open_tok = if kind == NodeKind::Object { "{" } else { "[" };
                    let el = div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .child(
                            div()
                                .text_color(t.container_badge)
                                .font_weight(FontWeight::SEMIBOLD)
                                .child(open_tok),
                        )
                        .child(
                            div()
                                .px(px(5.0))
                                .py(px(1.0))
                                .rounded(px(3.0))
                                .bg(t.bg_badge)
                                .text_size(px(10.5))
                                .text_color(t.text_muted)
                                .child(format_bytes(value_span.len())),
                        )
                        .into_any_element();
                    (el, false)
                } else {
                    let badge = if kind == NodeKind::Object { "{…}" } else { "[…]" };
                    let summary = container_summary(source, value_span, DEFAULT_SUMMARY_CHARS);
                    let (bytes_str, snippet_str) = match summary {
                        Ok(s) => (format_bytes(s.total_bytes), s.snippet),
                        Err(_) => (format_bytes(value_span.len()), String::new()),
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
                                .flex_shrink_0()
                                .px(px(5.0))
                                .py(px(1.0))
                                .rounded(px(3.0))
                                .bg(t.bg_badge)
                                .text_color(t.container_badge)
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_size(px(11.5))
                                .child(badge),
                        )
                        .child(
                            div()
                                .flex_shrink_0()
                                .text_size(px(11.0))
                                .text_color(t.text_muted)
                                .child(bytes_str),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .truncate()
                                .text_color(t.container_summary)
                                .child(snippet_str),
                        )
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
                            .truncate()
                            .text_color(t.string_color)
                            .child(display),
                    )
                    .when(truncated, |d| {
                        d.child(
                            div()
                                .flex_shrink_0()
                                .px(px(5.0))
                                .py(px(1.0))
                                .rounded(px(3.0))
                                .bg(t.bg_badge)
                                .text_size(px(10.5))
                                .text_color(t.warning)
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
                    .truncate()
                    .text_color(color)
                    .child(display)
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
                            .rounded(px(3.0))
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
                            .truncate()
                            .text_color(t.text_muted)
                            .child(snippet),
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
            .bg(t.bg_base)
            .when_some(self.last_error.clone(), |d, err| {
                d.child(
                    div()
                        .px_3()
                        .py(px(5.0))
                        .bg(t.bg_invalid_row)
                        .border_b_1()
                        .border_color(t.border_invalid)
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
                    .text_color(t.text_muted)
                    .text_size(px(13.0))
                    .child("Document has no JSON records.")
                    .into_any_element()
            } else {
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
                .w_full()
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
}
