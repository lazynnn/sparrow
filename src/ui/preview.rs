//! Separate OS floating preview window for inspecting long JSON values, strings,
//! containers, or malformed lines without soft-wrapping or blocking the main tree.
//!
//! Styled to the JLine minimalist technical design system (`modal-standard`) with
//! live Light/Dark synchronization via [`ThemeGlobal`].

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

use super::scrollbar::{
    horizontal_scrollbar, vertical_scrollbar, ScrollbarState, SCROLLBAR_THICKNESS,
};
use super::theme::{
    current_theme_mode, format_bytes, format_preview_window_title, node_kind_label,
    reclaim_unused_allocator_memory, Theme, ThemeGlobal, LOAD_STEP_LARGE_BYTES,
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

    /// Default reading mode: `Unescaped` so `\n`, `\t`, and escaped quotes
    /// render cleanly out of the box (toggleable back to `Raw` in the header).
    pub fn default_read_mode(&self) -> ReadMode {
        ReadMode::Unescaped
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

/// Expands embedded `\n`, `\t`, and `\r` whitespace escape sequences for non-string
/// JSON values (e.g. Objects/Arrays containing multi-line string fields) while
/// preserving `\\` and all other escape sequences (`\"`, `\uXXXX`, etc.).
///
/// Tracks `pending_backslash` across chunk boundaries so streaming chunks never
/// misinterpret an escape split across two chunks.
pub fn unescape_embedded_escapes_streaming(
    input: &str,
    pending_backslash: &mut bool,
    is_final_chunk: bool,
) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();

    while let Some(ch) = chars.next() {
        if *pending_backslash {
            *pending_backslash = false;
            match ch {
                '\\' => out.push_str("\\\\"),
                'n' => out.push('\n'),
                't' => out.push('\t'),
                'r' => {
                    // Collapse `\r\n` into a single newline when adjacent in the stream.
                    let mut look = chars.clone();
                    if look.next() == Some('\\') && look.next() == Some('n') {
                        chars.next();
                        chars.next();
                    }
                    out.push('\n');
                }
                other => {
                    out.push('\\');
                    out.push(other);
                }
            }
            continue;
        }

        if ch == '\\' {
            *pending_backslash = true;
        } else {
            out.push(ch);
        }
    }

    if is_final_chunk && *pending_backslash {
        *pending_backslash = false;
        out.push('\\');
    }

    out
}

/// Expands embedded `\n`, `\t`, and `\r` escape sequences in a complete non-string JSON slice.
pub fn unescape_embedded_escapes(input: &str) -> String {
    let mut pending = false;
    unescape_embedded_escapes_streaming(input, &mut pending, true)
}

/// Opens a new independent, resizable, movable OS window displaying the requested JSON value.
///
/// Multiple preview windows can be open side-by-side. Press `Esc` or `Ctrl+W` (`Cmd+W` on macOS)
/// inside the preview window to close it.
pub fn open_preview_window(request: PreviewRequest, cx: &mut App) {
    let title = format_preview_window_title(&request.path, request.span.len());
    let bounds = WindowBounds::centered(None, size(px(860.0), px(600.0)), cx);

    cx.open_window(
        WindowOptions {
            window_bounds: Some(bounds),
            titlebar: Some(TitlebarOptions {
                title: Some(SharedString::from(title)),
                ..Default::default()
            }),
            kind: WindowKind::Normal,
            window_min_size: Some(size(px(460.0), px(300.0))),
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
    pending_backslash: bool,
    next_offset: Option<u64>,
    total_bytes: u64,
    loading: bool,
    load_error: Option<String>,
    copy_status: Option<String>,
    copy_task: Option<Task<()>>,
    load_task: Option<Task<()>>,
    scroll_handle: ScrollHandle,
    v_scrollbar: ScrollbarState,
    h_scrollbar: ScrollbarState,
    focus_handle: FocusHandle,
}

impl PreviewWindowView {
    /// Creates a new preview view and loads the initial 64 KiB chunk.
    pub fn new(request: PreviewRequest, cx: &mut Context<Self>) -> Self {
        let theme = Theme::for_mode(current_theme_mode(cx));
        cx.observe_global::<ThemeGlobal>(|this, cx| {
            this.theme = Theme::for_mode(current_theme_mode(cx));
            cx.notify();
        })
        .detach();

        let mode = request.default_read_mode();
        let total_bytes = request.span.len();
        let focus_handle = cx.focus_handle();
        let mut pending_backslash = false;

        let (loaded_text, next_offset, load_error) = match read_value_chunk(
            &request.source,
            request.span,
            request.kind,
            mode,
            0,
            DEFAULT_CHUNK_BYTES,
        ) {
            Ok(chunk) => {
                let text = format_chunk_for_display(
                    request.kind,
                    mode,
                    chunk.text,
                    &mut pending_backslash,
                    chunk.next_offset.is_none(),
                );
                (text, chunk.next_offset, None)
            }
            Err(err) => (String::new(), None, Some(err.to_string())),
        };

        Self {
            request,
            theme,
            mode,
            soft_wrap: true,
            loaded_text,
            pending_backslash,
            next_offset,
            total_bytes,
            loading: false,
            load_error,
            copy_status: None,
            copy_task: None,
            load_task: None,
            scroll_handle: ScrollHandle::new(),
            v_scrollbar: ScrollbarState::new(),
            h_scrollbar: ScrollbarState::new(),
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
        self.pending_backslash = false;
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
                self.loaded_text = format_chunk_for_display(
                    self.request.kind,
                    self.mode,
                    chunk.text,
                    &mut self.pending_backslash,
                    chunk.next_offset.is_none(),
                );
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

    fn toggle_unescaped(&mut self, cx: &mut Context<Self>) {
        let next = match self.mode {
            ReadMode::Unescaped => ReadMode::Raw,
            ReadMode::Raw => ReadMode::Unescaped,
        };
        self.set_mode(next, cx);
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
                        let piece = format_chunk_for_display(
                            this.request.kind,
                            this.mode,
                            chunk.text,
                            &mut this.pending_backslash,
                            chunk.next_offset.is_none(),
                        );
                        this.loaded_text.push_str(&piece);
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
                    let mut full =
                        read_value_full(&source, span, kind, mode, Some(MAX_COPY_BYTES))?;
                    if kind != NodeKind::String && mode == ReadMode::Unescaped {
                        full.text = unescape_embedded_escapes(&full.text);
                    }
                    Ok::<_, std::io::Error>(full)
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

fn format_chunk_for_display(
    kind: NodeKind,
    mode: ReadMode,
    chunk: String,
    pending_backslash: &mut bool,
    is_final_chunk: bool,
) -> String {
    if kind != NodeKind::String && mode == ReadMode::Unescaped {
        unescape_embedded_escapes_streaming(&chunk, pending_backslash, is_final_chunk)
    } else {
        chunk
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
        let kind_tag = node_kind_label(self.request.kind);
        let size_badge = format_bytes(self.total_bytes);
        let progress_label = format_loaded_progress(self.next_offset, self.total_bytes);
        let has_more = self.next_offset.is_some();
        let is_invalid = self.request.kind == NodeKind::Invalid;
        let unescaped_active = self.mode == ReadMode::Unescaped;

        let kind_bg = if is_invalid {
            t.bg_invalid_badge
        } else {
            t.bg_chip
        };
        let kind_border = if is_invalid {
            t.border_invalid
        } else {
            t.border_default
        };
        let kind_fg = if is_invalid {
            t.invalid_text
        } else {
            t.accent
        };

        let header = div()
            .flex()
            .items_center()
            .justify_between()
            .gap_3()
            .px_4()
            .py_2()
            .bg(t.bg_elevated)
            .border_b_1()
            .border_color(t.border_default)
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .flex_1()
                    .min_w_0()
                    .child(
                        div()
                            .flex_shrink_0()
                            .px_2()
                            .py(px(2.0))
                            .rounded(px(2.0))
                            .bg(kind_bg)
                            .border_1()
                            .border_color(kind_border)
                            .font_family(MONO_FONT)
                            .text_size(px(12.0))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(kind_fg)
                            .child(kind_tag),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_color(t.text_primary)
                            .text_size(px(15.0))
                            .font_weight(FontWeight::BOLD)
                            .child(self.request.path.clone()),
                    ),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(6.0))
                    .flex_shrink_0()
                    .child(
                        div()
                            .px_2()
                            .py(px(3.0))
                            .rounded(px(2.0))
                            .bg(t.bg_chip)
                            .border_1()
                            .border_color(t.border_default)
                            .font_family(MONO_FONT)
                            .text_size(px(12.0))
                            .text_color(t.text_secondary)
                            .child(size_badge),
                    )
                    .child(
                        div()
                            .id("toggle-wrap")
                            .px_2()
                            .py(px(3.0))
                            .rounded(px(2.0))
                            .cursor_pointer()
                            .border_1()
                            .border_color(if self.soft_wrap {
                                t.border_focus
                            } else {
                                t.border_default
                            })
                            .bg(if self.soft_wrap {
                                t.bg_row_selected
                            } else {
                                t.bg_surface
                            })
                            .hover(|s| s.bg(t.bg_chip))
                            .text_size(px(12.0))
                            .font_weight(FontWeight::BOLD)
                            .text_color(t.text_primary)
                            .on_click(cx.listener(|this, _ev, _window, cx| {
                                this.soft_wrap = !this.soft_wrap;
                                if this.soft_wrap {
                                    let mut off = this.scroll_handle.offset();
                                    off.x = px(0.0);
                                    this.scroll_handle.set_offset(off);
                                }
                                cx.notify();
                            }))
                            .child(if self.soft_wrap { "Wrap: On" } else { "Wrap: Off" }),
                    )
                    .child(
                        div()
                            .id("toggle-unescaped")
                            .px_2()
                            .py(px(3.0))
                            .rounded(px(2.0))
                            .cursor_pointer()
                            .border_1()
                            .border_color(if unescaped_active {
                                t.border_focus
                            } else {
                                t.border_default
                            })
                            .bg(if unescaped_active {
                                t.bg_row_selected
                            } else {
                                t.bg_surface
                            })
                            .hover(|s| s.bg(t.bg_chip))
                            .text_size(px(12.0))
                            .font_weight(FontWeight::BOLD)
                            .text_color(t.text_primary)
                            .on_click(cx.listener(|this, _ev, _window, cx| {
                                this.toggle_unescaped(cx);
                            }))
                            .child("Unescaped"),
                    )
                    .child(
                        div()
                            .id("copy-value-btn")
                            .px_3()
                            .py(px(3.0))
                            .rounded(px(2.0))
                            .cursor_pointer()
                            .bg(t.bg_button_primary)
                            .hover(|s| s.bg(t.bg_button_primary_hover))
                            .text_size(px(12.0))
                            .font_weight(FontWeight::BOLD)
                            .text_color(t.text_on_primary)
                            .on_click(cx.listener(|this, _ev, _window, cx| {
                                this.copy_value(cx);
                            }))
                            .child(
                                self.copy_status
                                    .clone()
                                    .unwrap_or_else(|| "Copy".to_string()),
                            ),
                    )
                    .child(
                        div()
                            .id("close-preview-btn")
                            .w(px(28.0))
                            .h(px(28.0))
                            .flex()
                            .items_center()
                            .justify_center()
                            .rounded(px(2.0))
                            .cursor_pointer()
                            .text_size(px(16.0))
                            .text_color(t.text_secondary)
                            .hover(|s| s.bg(t.bg_chip).text_color(t.text_primary))
                            .on_click(|_ev, window, _cx| {
                                window.remove_window();
                            })
                            .child("×"),
                    ),
            );

        let body_text = if self.loaded_text.is_empty() && self.load_error.is_none() {
            div()
                .font_family(MONO_FONT)
                .text_color(t.text_muted)
                .text_size(px(12.5))
                .child("(empty value)")
        } else {
            let mut text_div = div()
                .font_family(MONO_FONT)
                .text_size(px(12.5))
                .line_height(px(20.0))
                .text_color(t.text_primary);
            if self.soft_wrap {
                text_div = text_div.w_full().min_w_0().whitespace_normal();
            } else {
                text_div = text_div.flex_shrink_0().whitespace_nowrap();
            }
            text_div.child(self.loaded_text.clone())
        };

        let footer = div()
            .flex()
            .items_center()
            .justify_between()
            .gap_3()
            .px_4()
            .py(if has_more { px(7.0) } else { px(5.0) })
            .bg(t.bg_elevated)
            .border_t_1()
            .border_color(t.border_default)
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .font_family(MONO_FONT)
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
                    .gap(px(6.0))
                    .when(has_more, |d| {
                        d.child(
                            div()
                                .id("load-64kb")
                                .px_2()
                                .py(px(3.0))
                                .rounded(px(2.0))
                                .cursor_pointer()
                                .bg(t.bg_surface)
                                .hover(|s| s.bg(t.bg_chip))
                                .border_1()
                                .border_color(t.border_default)
                                .text_size(px(11.5))
                                .font_weight(FontWeight::BOLD)
                                .text_color(t.text_primary)
                                .on_click(cx.listener(|this, _ev, _window, cx| {
                                    this.load_more_chunk(LOAD_STEP_SMALL_BYTES, cx);
                                }))
                                .child("Load +64 KB"),
                        )
                        .child(
                            div()
                                .id("load-256kb")
                                .px_2()
                                .py(px(3.0))
                                .rounded(px(2.0))
                                .cursor_pointer()
                                .bg(t.bg_button_primary)
                                .hover(|s| s.bg(t.bg_button_primary_hover))
                                .text_size(px(11.5))
                                .font_weight(FontWeight::BOLD)
                                .text_color(t.text_on_primary)
                                .on_click(cx.listener(|this, _ev, _window, cx| {
                                    this.load_more_chunk(LOAD_STEP_LARGE_BYTES, cx);
                                }))
                                .child("Load +256 KB"),
                        )
                    })
                    .child(
                        div()
                            .font_family(MONO_FONT)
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
            .bg(t.bg_surface)
            .text_color(t.text_primary)
            .child(header)
            .when_some(self.request.error.clone(), |root, err| {
                root.child(
                    div()
                        .px_4()
                        .py(px(6.0))
                        .bg(t.bg_invalid_row)
                        .border_b_1()
                        .border_color(t.border_invalid)
                        .font_family(MONO_FONT)
                        .text_size(px(12.0))
                        .text_color(t.invalid_text)
                        .child(format!("Parse error: {err}")),
                )
            })
            .when_some(self.load_error.clone(), |root, err| {
                root.child(
                    div()
                        .px_4()
                        .py(px(6.0))
                        .bg(t.bg_invalid_row)
                        .border_b_1()
                        .border_color(t.border_invalid)
                        .font_family(MONO_FONT)
                        .text_size(px(12.0))
                        .text_color(t.invalid_text)
                        .child(format!("I/O error: {err}")),
                )
            })
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .child(
                        div()
                            .flex_1()
                            .min_h_0()
                            .min_w_0()
                            .flex()
                            .child(
                                div()
                                    .id("preview-scroll-pane")
                                    .flex_1()
                                    .min_h_0()
                                    .min_w_0()
                                    .bg(t.bg_surface)
                                    .when(self.soft_wrap, |pane| {
                                        pane.overflow_y_scroll().overflow_x_hidden()
                                    })
                                    .when(!self.soft_wrap, |pane| {
                                        pane.overflow_scroll()
                                            .flex()
                                            .flex_col()
                                            .items_start()
                                    })
                                    .track_scroll(&self.scroll_handle)
                                    .p_4()
                                    .child(body_text),
                            )
                            .child(vertical_scrollbar(
                                self.scroll_handle.clone(),
                                self.v_scrollbar.clone(),
                                t,
                            )),
                    )
                    .when(!self.soft_wrap, |body| {
                        body.child(
                            div()
                                .w_full()
                                .h(px(SCROLLBAR_THICKNESS))
                                .flex()
                                .flex_shrink_0()
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .h_full()
                                        .child(horizontal_scrollbar(
                                            self.scroll_handle.clone(),
                                            self.h_scrollbar.clone(),
                                            t,
                                        )),
                                )
                                .child(
                                    div()
                                        .w(px(SCROLLBAR_THICKNESS))
                                        .h(px(SCROLLBAR_THICKNESS))
                                        .flex_shrink_0()
                                        .bg(t.bg_elevated)
                                        .border_l_1()
                                        .border_t_1()
                                        .border_color(t.border_subtle),
                                ),
                        )
                    }),
            )
            .child(footer)
    }
}

impl Drop for PreviewWindowView {
    fn drop(&mut self) {
        let had_large_buffer = self.loaded_text.capacity() >= 64 * 1024;
        self.loaded_text = String::new();
        if had_large_buffer {
            reclaim_unused_allocator_memory();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_read_mode_is_unescaped_for_all_node_kinds() {
        let src = ByteSource::from_slice(br#""hello\nworld""#);
        let req_str =
            PreviewRequest::new(src.clone(), src.full_span(), NodeKind::String, "a", None);
        assert_eq!(req_str.default_read_mode(), ReadMode::Unescaped);

        let req_obj =
            PreviewRequest::new(src.clone(), src.full_span(), NodeKind::Object, "b", None);
        assert_eq!(req_obj.default_read_mode(), ReadMode::Unescaped);

        let req_inv =
            PreviewRequest::new(src.clone(), src.full_span(), NodeKind::Invalid, "c", None);
        assert_eq!(req_inv.default_read_mode(), ReadMode::Unescaped);
    }

    #[test]
    fn loaded_bytes_and_progress_label_handle_partial_and_complete_states() {
        assert_eq!(loaded_bytes_for_state(Some(65_536), 1_048_576), 65_536);
        assert_eq!(loaded_bytes_for_state(Some(2_000_000), 1_048_576), 1_048_576);
        assert_eq!(loaded_bytes_for_state(None, 1_048_576), 1_048_576);

        assert_eq!(format_loaded_progress(None, 2048), "Loaded all 2.00 KB");
        assert_eq!(
            format_loaded_progress(Some(65_536), 262_144),
            "Loaded 64.00 KB / 256.00 KB (25%)"
        );
    }

    #[test]
    fn unescape_embedded_escapes_decodes_newlines_tabs_and_preserves_backslashes() {
        let raw = r#"{"note":"line1\nline2\tindented\\nliteral\"q"}"#;
        let expected = "{\"note\":\"line1\nline2\tindented\\\\nliteral\\\"q\"}";
        assert_eq!(unescape_embedded_escapes(raw), expected);

        let crlf = r#"{"a":"x\r\ny"}"#;
        assert_eq!(unescape_embedded_escapes(crlf), "{\"a\":\"x\ny\"}");
    }

    #[test]
    fn unescape_embedded_escapes_streaming_handles_split_escape_across_chunks() {
        let mut pending = false;
        let p1 = unescape_embedded_escapes_streaming("hello\\", &mut pending, false);
        assert_eq!(p1, "hello");
        assert!(pending);
        let p2 = unescape_embedded_escapes_streaming("nworld\\", &mut pending, true);
        assert_eq!(p2, "\nworld\\");
        assert!(!pending);
    }
}
