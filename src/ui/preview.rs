//! Separate OS floating preview window for inspecting long JSON values, strings,
//! containers, or malformed lines without soft-wrapping or blocking the main tree.

use std::time::Duration;

use gpui::{
    div, point, prelude::*, px, size, App, AsyncApp, ClipboardItem, Context, FocusHandle,
    Focusable, FontWeight, KeyDownEvent, Render, ScrollHandle, SharedString, Task,
    TitlebarOptions, WeakEntity, Window, WindowBounds, WindowKind, WindowOptions,
};

use crate::json::{
    read_value_chunk, read_value_full, ByteSource, ByteSpan, NodeKind, ReadMode,
    DEFAULT_CHUNK_BYTES,
};

use super::theme::{
    format_bytes, format_preview_window_title, node_kind_label, Theme, LOAD_STEP_LARGE_BYTES,
    LOAD_STEP_SMALL_BYTES, MAX_COPY_BYTES, MONO_FONT,
};

/// Payload identifying a JSON node to inspect in a standalone floating OS window.
#[derive(Clone, Debug)]
pub struct PreviewRequest {
    pub source: ByteSource,
    pub span: ByteSpan,
    pub kind: NodeKind,
    pub path: String,
    pub error: Option<String>,
}

impl PreviewRequest {
    /// Creates a new preview request for a node span.
    pub fn new(
        source: ByteSource,
        span: ByteSpan,
        kind: NodeKind,
        path: impl Into<String>,
        error: Option<String>,
    ) -> Self {
        Self {
            source,
            span,
            kind,
            path: path.into(),
            error,
        }
    }

    /// Default reading mode: `Unescaped` for JSON strings (so `\n`, `\t`, `\"` render cleanly),
    /// `Raw` for containers, scalars, and invalid slices.
    pub fn default_read_mode(&self) -> ReadMode {
        match self.kind {
            NodeKind::String => ReadMode::Unescaped,
            _ => ReadMode::Raw,
        }
    }
}

/// Computes the loaded byte count from `next_offset` and `total_bytes`.
pub fn loaded_bytes_for_state(next_offset: Option<u64>, total_bytes: u64) -> u64 {
    match next_offset {
        Some(off) => off.min(total_bytes),
        None => total_bytes,
    }
}

/// Formats the chunked-loading progress summary for the preview footer bar.
pub fn format_loaded_progress(next_offset: Option<u64>, total_bytes: u64) -> String {
    let loaded = loaded_bytes_for_state(next_offset, total_bytes);
    if next_offset.is_none() || total_bytes == 0 {
        format!("Loaded all {}", format_bytes(total_bytes))
    } else {
        let pct = ((loaded as f64 / total_bytes as f64) * 100.0).clamp(0.0, 99.9);
        format!(
            "Loaded {} / {} ({pct:.0}%)",
            format_bytes(loaded),
            format_bytes(total_bytes)
        )
    }
}

/// Opens a new independent, resizable, movable OS window displaying the requested JSON value.
///
/// Multiple preview windows can be open side-by-side. Press `Esc` or `Ctrl+W` (`Cmd+W` on macOS)
/// inside the preview window to close it.
pub fn open_preview_window(request: PreviewRequest, cx: &mut App) {
    let title = format_preview_window_title(&request.path, request.span.len());
    let bounds = WindowBounds::centered(None, size(px(820.0), px(580.0)), cx);

    cx.open_window(
        WindowOptions {
            window_bounds: Some(bounds),
            titlebar: Some(TitlebarOptions {
                title: Some(SharedString::from(title)),
                ..Default::default()
            }),
            kind: WindowKind::Normal,
            window_min_size: Some(size(px(420.0), px(280.0))),
            is_movable: true,
            is_resizable: true,
            is_minimizable: true,
            ..Default::default()
        },
        |window, cx| {
            cx.new(|cx| {
                let view = PreviewWindowView::new(request, cx);
                window.focus(&view.focus_handle, cx);
                view
            })
        },
    )
    .detach_and_log_err(cx);
}

/// GPUI view backing a standalone floating preview OS window.
pub struct PreviewWindowView {
    request: PreviewRequest,
    theme: Theme,
    mode: ReadMode,
    soft_wrap: bool,
    loaded_text: String,
    next_offset: Option<u64>,
    total_bytes: u64,
    loading: bool,
    load_error: Option<String>,
    copy_status: Option<String>,
    copy_task: Option<Task<()>>,
    load_task: Option<Task<()>>,
    scroll_handle: ScrollHandle,
    focus_handle: FocusHandle,
}

impl PreviewWindowView {
    /// Creates a new preview view and loads the initial 64 KiB chunk.
    pub fn new(request: PreviewRequest, cx: &mut Context<Self>) -> Self {
        let mode = request.default_read_mode();
        let total_bytes = request.span.len();
        let focus_handle = cx.focus_handle();

        let (loaded_text, next_offset, load_error) = match read_value_chunk(
            &request.source,
            request.span,
            request.kind,
            mode,
            0,
            DEFAULT_CHUNK_BYTES,
        ) {
            Ok(chunk) => (chunk.text, chunk.next_offset, None),
            Err(err) => (String::new(), None, Some(err.to_string())),
        };

        Self {
            request,
            theme: Theme::dark(),
            mode,
            soft_wrap: false,
            loaded_text,
            next_offset,
            total_bytes,
            loading: false,
            load_error,
            copy_status: None,
            copy_task: None,
            load_task: None,
            scroll_handle: ScrollHandle::new(),
            focus_handle,
        }
    }

    fn set_mode(&mut self, mode: ReadMode, cx: &mut Context<Self>) {
        if self.mode == mode {
            return;
        }
        self.mode = mode;
        self.load_task = None;
        self.loading = false;
        self.load_error = None;
        self.scroll_handle.set_offset(point(px(0.0), px(0.0)));

        match read_value_chunk(
            &self.request.source,
            self.request.span,
            self.request.kind,
            self.mode,
            0,
            DEFAULT_CHUNK_BYTES,
        ) {
            Ok(chunk) => {
                self.loaded_text = chunk.text;
                self.next_offset = chunk.next_offset;
                self.total_bytes = chunk.total_bytes;
            }
            Err(err) => {
                self.loaded_text.clear();
                self.next_offset = None;
                self.load_error = Some(err.to_string());
            }
        }
        cx.notify();
    }

    fn load_more_chunk(&mut self, chunk_bytes: usize, cx: &mut Context<Self>) {
        let Some(offset) = self.next_offset else {
            return;
        };
        if self.loading {
            return;
        }
        self.loading = true;
        self.load_error = None;
        cx.notify();

        let source = self.request.source.clone();
        let span = self.request.span;
        let kind = self.request.kind;
        let mode = self.mode;

        self.load_task = Some(cx.spawn(async move |this: WeakEntity<Self>, cx: &mut AsyncApp| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    read_value_chunk(&source, span, kind, mode, offset, chunk_bytes)
                })
                .await;

            let _ = this.update(cx, |this, cx| {
                this.loading = false;
                this.load_task = None;
                match result {
                    Ok(chunk) => {
                        this.loaded_text.push_str(&chunk.text);
                        this.next_offset = chunk.next_offset;
                        this.total_bytes = chunk.total_bytes;
                    }
                    Err(err) => {
                        this.load_error = Some(err.to_string());
                    }
                }
                cx.notify();
            });
        }));
    }

    fn copy_value(&mut self, cx: &mut Context<Self>) {
        self.copy_status = Some("Copying…".to_string());
        cx.notify();

        let source = self.request.source.clone();
        let span = self.request.span;
        let kind = self.request.kind;
        let mode = self.mode;

        self.copy_task = Some(cx.spawn(async move |this: WeakEntity<Self>, cx: &mut AsyncApp| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    read_value_full(&source, span, kind, mode, Some(MAX_COPY_BYTES))
                })
                .await;

            let clear_delay = match result {
                Ok(full) => {
                    let notice = if full.truncated {
                        format!(
                            "Copied first {} (capped)",
                            format_bytes(MAX_COPY_BYTES as u64)
                        )
                    } else {
                        "Copied!".to_string()
                    };
                    let _ = this.update(cx, |this, cx| {
                        cx.write_to_clipboard(ClipboardItem::new_string(full.text));
                        this.copy_status = Some(notice);
                        cx.notify();
                    });
                    Duration::from_secs(2)
                }
                Err(err) => {
                    let _ = this.update(cx, |this, cx| {
                        this.copy_status = Some(format!("Copy failed: {err}"));
                        cx.notify();
                    });
                    Duration::from_secs(3)
                }
            };

            cx.background_executor().timer(clear_delay).await;
            let _ = this.update(cx, |this, cx| {
                this.copy_status = None;
                this.copy_task = None;
                cx.notify();
            });
        }));
    }

    fn handle_key_down(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let key = event.keystroke.key.as_str();
        let mods = &event.keystroke.modifiers;
        let secondary = mods.control || mods.platform;

        if key == "escape" || (secondary && key.eq_ignore_ascii_case("w")) {
            window.remove_window();
            return;
        }
        if secondary && key.eq_ignore_ascii_case("c") {
            self.copy_value(cx);
        }
    }
}

impl Focusable for PreviewWindowView {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for PreviewWindowView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = self.theme;
        let is_string = self.request.kind == NodeKind::String;
        let kind_tag = node_kind_label(self.request.kind);
        let size_badge = format_bytes(self.total_bytes);
        let progress_label = format_loaded_progress(self.next_offset, self.total_bytes);
        let has_more = self.next_offset.is_some();

        let kind_bg = if self.request.kind == NodeKind::Invalid {
            t.bg_invalid_badge
        } else {
            t.bg_badge
        };
        let kind_fg = match self.request.kind {
            NodeKind::Object | NodeKind::Array => t.container_badge,
            NodeKind::String => t.string_color,
            NodeKind::Scalar => t.number_color,
            NodeKind::Invalid => t.invalid_text,
        };

        let header = div()
            .flex()
            .items_center()
            .justify_between()
            .gap_3()
            .px_3()
            .py_2()
            .bg(t.bg_toolbar)
            .border_b_1()
            .border_color(t.border_subtle)
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .flex_1()
                    .min_w_0()
                    .child(
                        div()
                            .px(px(6.0))
                            .py(px(2.0))
                            .rounded(px(4.0))
                            .bg(kind_bg)
                            .text_color(kind_fg)
                            .text_size(px(11.0))
                            .font_weight(FontWeight::SEMIBOLD)
                            .child(kind_tag),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_color(t.text_primary)
                            .text_size(px(13.0))
                            .font_weight(FontWeight::MEDIUM)
                            .child(self.request.path.clone()),
                    )
                    .child(
                        div()
                            .px(px(6.0))
                            .py(px(2.0))
                            .rounded(px(4.0))
                            .bg(t.bg_badge)
                            .text_color(t.text_secondary)
                            .text_size(px(11.0))
                            .child(size_badge),
                    ),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .when(is_string, |row| {
                        let unescaped_active = self.mode == ReadMode::Unescaped;
                        let raw_active = self.mode == ReadMode::Raw;
                        row.child(
                            div()
                                .flex()
                                .items_center()
                                .rounded(px(5.0))
                                .bg(t.bg_input)
                                .border_1()
                                .border_color(t.border_default)
                                .overflow_hidden()
                                .child(
                                    div()
                                        .id("mode-unescaped")
                                        .px(px(8.0))
                                        .py(px(3.0))
                                        .cursor_pointer()
                                        .text_size(px(11.0))
                                        .font_weight(if unescaped_active {
                                            FontWeight::SEMIBOLD
                                        } else {
                                            FontWeight::NORMAL
                                        })
                                        .bg(if unescaped_active {
                                            t.bg_button_accent
                                        } else {
                                            t.bg_input
                                        })
                                        .text_color(if unescaped_active {
                                            t.text_primary
                                        } else {
                                            t.text_secondary
                                        })
                                        .on_click(cx.listener(|this, _ev, _window, cx| {
                                            this.set_mode(ReadMode::Unescaped, cx);
                                        }))
                                        .child("Unescaped"),
                                )
                                .child(
                                    div()
                                        .id("mode-raw")
                                        .px(px(8.0))
                                        .py(px(3.0))
                                        .cursor_pointer()
                                        .text_size(px(11.0))
                                        .font_weight(if raw_active {
                                            FontWeight::SEMIBOLD
                                        } else {
                                            FontWeight::NORMAL
                                        })
                                        .bg(if raw_active {
                                            t.bg_button_accent
                                        } else {
                                            t.bg_input
                                        })
                                        .text_color(if raw_active {
                                            t.text_primary
                                        } else {
                                            t.text_secondary
                                        })
                                        .on_click(cx.listener(|this, _ev, _window, cx| {
                                            this.set_mode(ReadMode::Raw, cx);
                                        }))
                                        .child("Raw"),
                                ),
                        )
                    })
                    .child(
                        div()
                            .id("toggle-wrap")
                            .px(px(8.0))
                            .py(px(4.0))
                            .rounded(px(5.0))
                            .cursor_pointer()
                            .border_1()
                            .border_color(if self.soft_wrap {
                                t.border_focus
                            } else {
                                t.border_default
                            })
                            .bg(if self.soft_wrap {
                                t.bg_button_accent
                            } else {
                                t.bg_button
                            })
                            .hover(|s| s.bg(t.bg_button_hover))
                            .text_size(px(11.0))
                            .text_color(t.text_primary)
                            .on_click(cx.listener(|this, _ev, _window, cx| {
                                this.soft_wrap = !this.soft_wrap;
                                cx.notify();
                            }))
                            .child(if self.soft_wrap { "Wrap: On" } else { "Wrap: Off" }),
                    )
                    .child(
                        div()
                            .id("copy-value-btn")
                            .px(px(10.0))
                            .py(px(4.0))
                            .rounded(px(5.0))
                            .cursor_pointer()
                            .bg(t.bg_button_accent)
                            .hover(|s| s.bg(t.bg_button_accent_hover))
                            .text_size(px(11.0))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(t.text_primary)
                            .on_click(cx.listener(|this, _ev, _window, cx| {
                                this.copy_value(cx);
                            }))
                            .child(
                                self.copy_status
                                    .clone()
                                    .unwrap_or_else(|| "Copy".to_string()),
                            ),
                    ),
            );

        let body_text = if self.loaded_text.is_empty() && self.load_error.is_none() {
            div()
                .text_color(t.text_muted)
                .text_size(px(12.0))
                .child("(empty value)")
        } else {
            let mut text_div = div()
                .font_family(MONO_FONT)
                .text_size(px(12.5))
                .text_color(t.text_primary);
            if self.soft_wrap {
                text_div = text_div.whitespace_normal();
            } else {
                text_div = text_div.whitespace_nowrap();
            }
            text_div.child(self.loaded_text.clone())
        };

        let footer = div()
            .flex()
            .items_center()
            .justify_between()
            .gap_3()
            .px_3()
            .py_2()
            .bg(t.bg_toolbar)
            .border_t_1()
            .border_color(t.border_subtle)
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .text_size(px(11.5))
                    .text_color(t.text_secondary)
                    .child(progress_label)
                    .when(self.loading, |d| {
                        d.child(div().text_color(t.accent).child("Loading…"))
                    }),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .when(has_more, |d| {
                        d.child(
                            div()
                                .id("load-64kb")
                                .px(px(10.0))
                                .py(px(4.0))
                                .rounded(px(5.0))
                                .cursor_pointer()
                                .bg(t.bg_button)
                                .hover(|s| s.bg(t.bg_button_hover))
                                .border_1()
                                .border_color(t.border_default)
                                .text_size(px(11.5))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(t.text_primary)
                                .on_click(cx.listener(|this, _ev, _window, cx| {
                                    this.load_more_chunk(LOAD_STEP_SMALL_BYTES, cx);
                                }))
                                .child("Load +64 KB"),
                        )
                        .child(
                            div()
                                .id("load-256kb")
                                .px(px(10.0))
                                .py(px(4.0))
                                .rounded(px(5.0))
                                .cursor_pointer()
                                .bg(t.bg_button_accent)
                                .hover(|s| s.bg(t.bg_button_accent_hover))
                                .text_size(px(11.5))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(t.text_primary)
                                .on_click(cx.listener(|this, _ev, _window, cx| {
                                    this.load_more_chunk(LOAD_STEP_LARGE_BYTES, cx);
                                }))
                                .child("Load +256 KB"),
                        )
                    })
                    .child(
                        div()
                            .text_size(px(11.0))
                            .text_color(t.text_muted)
                            .child("Esc / Ctrl+W to close"),
                    ),
            );

        div()
            .id("preview-window-root")
            .track_focus(&self.focus_handle)
            .on_key_down(cx.listener(Self::handle_key_down))
            .size_full()
            .flex()
            .flex_col()
            .bg(t.bg_base)
            .text_color(t.text_primary)
            .child(header)
            .when_some(self.request.error.clone(), |root, err| {
                root.child(
                    div()
                        .px_3()
                        .py(px(6.0))
                        .bg(t.bg_invalid_row)
                        .border_b_1()
                        .border_color(t.border_invalid)
                        .text_size(px(12.0))
                        .text_color(t.invalid_text)
                        .child(format!("Parse error: {err}")),
                )
            })
            .when_some(self.load_error.clone(), |root, err| {
                root.child(
                    div()
                        .px_3()
                        .py(px(6.0))
                        .bg(t.bg_invalid_row)
                        .border_b_1()
                        .border_color(t.border_invalid)
                        .text_size(px(12.0))
                        .text_color(t.invalid_text)
                        .child(format!("I/O error: {err}")),
                )
            })
            .child(
                div()
                    .id("preview-scroll-pane")
                    .flex_1()
                    .min_h_0()
                    .min_w_0()
                    .overflow_y_scroll()
                    .overflow_x_scroll()
                    .track_scroll(&self.scroll_handle)
                    .p_3()
                    .child(body_text),
            )
            .child(footer)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_read_mode_prefers_unescaped_for_strings_only() {
        let src = ByteSource::from_slice(br#""hello\nworld""#);
        let req_str = PreviewRequest::new(src.clone(), src.full_span(), NodeKind::String, "a", None);
        assert_eq!(req_str.default_read_mode(), ReadMode::Unescaped);

        let req_obj = PreviewRequest::new(src.clone(), src.full_span(), NodeKind::Object, "b", None);
        assert_eq!(req_obj.default_read_mode(), ReadMode::Raw);

        let req_inv = PreviewRequest::new(src.clone(), src.full_span(), NodeKind::Invalid, "c", None);
        assert_eq!(req_inv.default_read_mode(), ReadMode::Raw);
    }

    #[test]
    fn loaded_bytes_and_progress_label_handle_partial_and_complete_states() {
        assert_eq!(loaded_bytes_for_state(Some(65_536), 1_048_576), 65_536);
        assert_eq!(loaded_bytes_for_state(Some(2_000_000), 1_048_576), 1_048_576);
        assert_eq!(loaded_bytes_for_state(None, 1_048_576), 1_048_576);

        assert_eq!(
            format_loaded_progress(None, 2048),
            "Loaded all 2.0 KB"
        );
        assert_eq!(
            format_loaded_progress(Some(65_536), 262_144),
            "Loaded 64.0 KB / 256.0 KB (25%)"
        );
    }
}
