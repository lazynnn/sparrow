#![cfg_attr(
    all(not(debug_assertions), target_os = "windows"),
    windows_subsystem = "windows"
)]

//! Standalone native GPUI desktop JSONL / JSON viewer (`sparrow-jsonl`).
//!
//! Opens multi-GB JSONL and large single-JSON files instantaneously via mmap +
//! background line indexing, renders a virtualized level-by-level lazy tree,
//! supports streaming SIMD search (`Ctrl+F`), instant jump-to-line (`Ctrl+G`),
//! drag-and-drop / native file picker (`Ctrl+O`), and separate floating OS
//! preview windows for long values.

use std::path::PathBuf;
use std::sync::mpsc::TryRecvError;
use std::time::Duration;

use gpui::{
    actions, div, prelude::*, px, size, App, AsyncApp, AsyncWindowContext, Context, Entity,
    ExternalPaths, FocusHandle, Focusable, FontWeight, KeyBinding, KeyDownEvent,
    PathPromptOptions, QuitMode, Render, SharedString, Task, TitlebarOptions, WeakEntity, Window,
    WindowBounds, WindowOptions,
};

use sparrow::json::{
    spawn_search, ByteSource, DetectedMode, DocumentMode, JsonDocument, SearchEvent, SearchHandle,
    SearchMatch, SearchOptions, SearchProgress,
};
use sparrow::ui::{
    format_bytes, format_count, parse_line_number, JsonTreeView, Theme,
};

actions!(
    sparrow_jsonl,
    [Quit, OpenFile, OpenPath, ToggleSearch, ToggleJump, CollapseAll]
);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ActiveBar {
    None,
    OpenPath,
    Jump,
    Search,
}

struct SparrowJsonlApp {
    theme: Theme,
    focus_handle: FocusHandle,
    file_path: Option<PathBuf>,
    tree_view: Option<Entity<JsonTreeView>>,
    open_error: Option<String>,
    picker_pending: bool,
    index_poll_task: Option<Task<()>>,

    active_bar: ActiveBar,

    path_input: String,
    path_select_all: bool,
    path_focus: FocusHandle,

    jump_input: String,
    jump_select_all: bool,
    jump_error: Option<String>,
    jump_focus: FocusHandle,

    search_query: String,
    search_select_all: bool,
    search_case_sensitive: bool,
    search_matches: Vec<SearchMatch>,
    search_current: Option<usize>,
    search_progress: Option<SearchProgress>,
    search_error: Option<String>,
    search_handle: Option<SearchHandle>,
    search_poll_task: Option<Task<()>>,
    search_focus: FocusHandle,
}

impl SparrowJsonlApp {
    fn new(
        initial_path: Option<PathBuf>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let focus_handle = cx.focus_handle();
        let path_focus = cx.focus_handle();
        let jump_focus = cx.focus_handle();
        let search_focus = cx.focus_handle();

        let mut app = Self {
            theme: Theme::dark(),
            focus_handle,
            file_path: None,
            tree_view: None,
            open_error: None,
            picker_pending: false,
            index_poll_task: None,
            active_bar: ActiveBar::None,
            path_input: String::new(),
            path_select_all: false,
            path_focus,
            jump_input: String::new(),
            jump_select_all: false,
            jump_error: None,
            jump_focus,
            search_query: String::new(),
            search_select_all: false,
            search_case_sensitive: false,
            search_matches: Vec::new(),
            search_current: None,
            search_progress: None,
            search_error: None,
            search_handle: None,
            search_poll_task: None,
            search_focus,
        };

        if let Some(path) = initial_path {
            app.open_file(path, window, cx);
        } else {
            window.focus(&app.focus_handle, cx);
        }

        app
    }

    fn current_document(&self, cx: &App) -> Option<JsonDocument> {
        self.tree_view
            .as_ref()
            .map(|tv| tv.read(cx).document().clone())
    }

    fn focus_primary(&self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(tv) = &self.tree_view {
            tv.update(cx, |view, cx| view.focus_tree(window, cx));
        } else {
            window.focus(&self.focus_handle, cx);
        }
    }

    fn open_file(&mut self, path: PathBuf, window: &mut Window, cx: &mut Context<Self>) {
        // Cancel any previous search or background indexing cleanly.
        self.cancel_search();
        self.index_poll_task = None;
        if let Some(prev_doc) = self.current_document(cx) {
            prev_doc.cancel_indexing();
        }
        self.open_error = None;
        self.jump_error = None;

        let source = match ByteSource::from_file(&path) {
            Ok(s) => s,
            Err(err) => {
                self.open_error = Some(format!("Failed to open {}: {err}", path.display()));
                cx.notify();
                return;
            }
        };

        let doc = match JsonDocument::open_background(source, DocumentMode::Auto) {
            Ok(d) => d,
            Err(err) => {
                self.open_error = Some(format!("Failed to index {}: {err}", path.display()));
                cx.notify();
                return;
            }
        };

        let file_name = path
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_else(|| path.display().to_string());
        window.set_window_title(&format!("{file_name} — Sparrow JSONL"));

        let needs_poll = !doc.progress().is_complete;
        let doc_for_poll = doc.clone();

        if let Some(tv) = &self.tree_view {
            tv.update(cx, |view, cx| {
                view.set_document(doc, cx);
                view.focus_tree(window, cx);
            });
        } else {
            let tv = cx.new(|cx| JsonTreeView::new(doc, cx));
            tv.update(cx, |view, cx| view.focus_tree(window, cx));
            self.tree_view = Some(tv);
        }

        self.file_path = Some(path);
        self.active_bar = ActiveBar::None;
        self.search_matches.clear();
        self.search_current = None;
        self.search_progress = None;
        self.search_error = None;

        if needs_poll {
            self.start_index_polling(doc_for_poll, cx);
        }

        cx.notify();
    }

    fn start_index_polling(&mut self, doc: JsonDocument, cx: &mut Context<Self>) {
        self.index_poll_task = Some(cx.spawn(
            async move |this: WeakEntity<Self>, cx: &mut AsyncApp| loop {
                cx.background_executor()
                    .timer(Duration::from_millis(50))
                    .await;
                let prog = doc.progress();
                let done = prog.is_complete || prog.cancelled || doc.error().is_some();
                let updated = this.update(cx, |this, cx| {
                    if let Some(tv) = &this.tree_view {
                        tv.update(cx, |_view, cx| cx.notify());
                    }
                    if done {
                        this.index_poll_task = None;
                    }
                    cx.notify();
                });
                if updated.is_err() || done {
                    break;
                }
            },
        ));
    }

    fn prompt_open_file(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.picker_pending {
            return;
        }
        self.picker_pending = true;
        self.open_error = None;
        cx.notify();

        let rx = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some("Open".into()),
        });

        cx.spawn_in(
            window,
            async move |this: WeakEntity<Self>, cx: &mut AsyncWindowContext| {
                enum PickerOutcome {
                    Selected(PathBuf),
                    Cancelled,
                    Failed(String),
                }

                let portal_outcome = match rx.await {
                    Ok(Ok(Some(paths))) => match paths.into_iter().next() {
                        Some(path) => PickerOutcome::Selected(path),
                        None => PickerOutcome::Cancelled,
                    },
                    Ok(Ok(None)) => PickerOutcome::Cancelled,
                    Ok(Err(err)) => PickerOutcome::Failed(err.to_string()),
                    Err(_) => {
                        PickerOutcome::Failed("system file picker channel closed".to_string())
                    }
                };

                let final_outcome = match portal_outcome {
                    PickerOutcome::Failed(portal_err) => {
                        #[cfg(target_os = "linux")]
                        {
                            let fallback = cx
                                .background_executor()
                                .spawn(async move { try_linux_cli_file_picker() })
                                .await;
                            match fallback {
                                Some(Ok(Some(path))) => PickerOutcome::Selected(path),
                                Some(Ok(None)) => PickerOutcome::Cancelled,
                                _ => PickerOutcome::Failed(portal_err),
                            }
                        }
                        #[cfg(not(target_os = "linux"))]
                        {
                            PickerOutcome::Failed(portal_err)
                        }
                    }
                    other => other,
                };

                let _ = this.update_in(cx, |this, window, cx| {
                    this.picker_pending = false;
                    match final_outcome {
                        PickerOutcome::Selected(path) => {
                            this.open_file(path, window, cx);
                        }
                        PickerOutcome::Cancelled => {
                            cx.notify();
                        }
                        PickerOutcome::Failed(err) => {
                            eprintln!("sparrow-jsonl: file picker failed: {err}");
                            this.open_error = Some(format!(
                                "System file picker unavailable ({err}). Enter a file path below or drag & drop a file."
                            ));
                            this.open_path_bar(window, cx);
                        }
                    }
                });
            },
        )
        .detach();
    }

    fn open_path_bar(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.cancel_search();
        if self.path_input.is_empty() {
            if let Some(current) = &self.file_path {
                self.path_input = current.display().to_string();
            }
        }
        self.active_bar = ActiveBar::OpenPath;
        self.path_select_all = !self.path_input.is_empty();
        window.focus(&self.path_focus, cx);
        cx.notify();
    }

    fn toggle_path_bar(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.active_bar == ActiveBar::OpenPath {
            self.close_active_bar(window, cx);
        } else {
            self.open_path_bar(window, cx);
        }
    }

    fn submit_open_path(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        match parse_input_path(&self.path_input) {
            Some(path) => {
                self.open_file(path, window, cx);
            }
            None => {
                self.open_error = Some("Enter a file path to open.".to_string());
                cx.notify();
            }
        }
    }

    fn handle_path_key_down(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let key = event.keystroke.key.as_str();
        let mods = &event.keystroke.modifiers;
        let secondary = mods.control || mods.platform;

        if key == "escape" {
            cx.stop_propagation();
            self.close_active_bar(window, cx);
            return;
        }
        if key == "enter" {
            cx.stop_propagation();
            self.submit_open_path(window, cx);
            return;
        }
        if secondary && key.eq_ignore_ascii_case("a") {
            cx.stop_propagation();
            self.path_select_all = !self.path_input.is_empty();
            cx.notify();
            return;
        }
        if secondary && key.eq_ignore_ascii_case("u") {
            cx.stop_propagation();
            self.path_input.clear();
            self.path_select_all = false;
            cx.notify();
            return;
        }
        if secondary && key.eq_ignore_ascii_case("v") {
            cx.stop_propagation();
            if let Some(text) = cx.read_from_clipboard().and_then(|item| item.text()) {
                let single_line = text.lines().next().unwrap_or("").trim();
                if self.path_select_all {
                    self.path_input.clear();
                    self.path_select_all = false;
                }
                self.path_input.push_str(single_line);
                cx.notify();
            }
            return;
        }
        if key == "backspace" {
            cx.stop_propagation();
            if self.path_select_all {
                self.path_input.clear();
                self.path_select_all = false;
            } else {
                self.path_input.pop();
            }
            cx.notify();
            return;
        }

        if !secondary && !mods.alt {
            if let Some(ch_str) = event.keystroke.key_char.as_deref() {
                let printable: String = ch_str.chars().filter(|c| !c.is_control()).collect();
                if !printable.is_empty() {
                    cx.stop_propagation();
                    if self.path_select_all {
                        self.path_input.clear();
                        self.path_select_all = false;
                    }
                    self.path_input.push_str(&printable);
                    cx.notify();
                }
            }
        }
    }

    fn toggle_jump_bar(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.tree_view.is_none() {
            return;
        }
        if self.active_bar == ActiveBar::Jump {
            self.close_active_bar(window, cx);
        } else {
            self.cancel_search();
            self.active_bar = ActiveBar::Jump;
            self.jump_error = None;
            self.jump_select_all = !self.jump_input.is_empty();
            window.focus(&self.jump_focus, cx);
            cx.notify();
        }
    }

    fn toggle_search_bar(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.tree_view.is_none() {
            return;
        }
        if self.active_bar == ActiveBar::Search {
            self.close_active_bar(window, cx);
        } else {
            self.active_bar = ActiveBar::Search;
            self.search_select_all = !self.search_query.is_empty();
            window.focus(&self.search_focus, cx);
            if !self.search_query.is_empty() && self.search_handle.is_none() {
                self.restart_search(cx);
            }
            cx.notify();
        }
    }

    fn close_active_bar(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.active_bar == ActiveBar::Search {
            self.cancel_search();
        }
        self.active_bar = ActiveBar::None;
        self.jump_error = None;
        self.focus_primary(window, cx);
        cx.notify();
    }

    fn collapse_all(&mut self, cx: &mut Context<Self>) {
        if let Some(tv) = &self.tree_view {
            tv.update(cx, |view, cx| view.collapse_all(cx));
            cx.notify();
        }
    }

    fn submit_jump(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(doc) = self.current_document(cx) else {
            return;
        };
        let line_count = doc.line_count();
        match parse_line_number(&self.jump_input, line_count) {
            Ok(line_index) => {
                if let Some(tv) = &self.tree_view {
                    tv.update(cx, |view, cx| {
                        view.jump_to_line(line_index, cx);
                    });
                }
                self.jump_error = None;
                self.active_bar = ActiveBar::None;
                self.focus_primary(window, cx);
                cx.notify();
            }
            Err(msg) => {
                self.jump_error = Some(msg);
                cx.notify();
            }
        }
    }

    fn handle_jump_key_down(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let key = event.keystroke.key.as_str();
        let mods = &event.keystroke.modifiers;
        let secondary = mods.control || mods.platform;

        if key == "escape" {
            cx.stop_propagation();
            self.close_active_bar(window, cx);
            return;
        }
        if key == "enter" {
            cx.stop_propagation();
            self.submit_jump(window, cx);
            return;
        }
        if secondary && key.eq_ignore_ascii_case("a") {
            cx.stop_propagation();
            self.jump_select_all = !self.jump_input.is_empty();
            cx.notify();
            return;
        }
        if secondary && key.eq_ignore_ascii_case("u") {
            cx.stop_propagation();
            self.jump_input.clear();
            self.jump_select_all = false;
            self.jump_error = None;
            cx.notify();
            return;
        }
        if secondary && key.eq_ignore_ascii_case("v") {
            cx.stop_propagation();
            if let Some(text) = cx.read_from_clipboard().and_then(|item| item.text()) {
                if self.jump_select_all {
                    self.jump_input.clear();
                    self.jump_select_all = false;
                }
                for ch in text.chars() {
                    if ch.is_ascii_digit() {
                        self.jump_input.push(ch);
                    }
                }
                self.jump_error = None;
                cx.notify();
            }
            return;
        }
        if key == "backspace" {
            cx.stop_propagation();
            if self.jump_select_all {
                self.jump_input.clear();
                self.jump_select_all = false;
            } else {
                self.jump_input.pop();
            }
            self.jump_error = None;
            cx.notify();
            return;
        }

        if !secondary && !mods.alt {
            if let Some(ch_str) = event.keystroke.key_char.as_deref() {
                let digits: String = ch_str.chars().filter(|c| c.is_ascii_digit()).collect();
                if !digits.is_empty() {
                    cx.stop_propagation();
                    if self.jump_select_all {
                        self.jump_input.clear();
                        self.jump_select_all = false;
                    }
                    self.jump_input.push_str(&digits);
                    self.jump_error = None;
                    cx.notify();
                }
            }
        }
    }

    fn cancel_search(&mut self) {
        if let Some(handle) = self.search_handle.take() {
            handle.cancel();
        }
        self.search_poll_task = None;
    }

    fn restart_search(&mut self, cx: &mut Context<Self>) {
        self.cancel_search();
        self.search_matches.clear();
        self.search_current = None;
        self.search_progress = None;
        self.search_error = None;

        if self.search_query.is_empty() {
            cx.notify();
            return;
        }

        let Some(doc) = self.current_document(cx) else {
            cx.notify();
            return;
        };

        let options = SearchOptions {
            case_sensitive: self.search_case_sensitive,
            max_results: Some(10_000),
            batch_size: 64,
            snippet_chars: 120,
        };
        let handle = spawn_search(doc, self.search_query.clone(), options);
        self.search_handle = Some(handle);
        self.search_poll_task = Some(cx.spawn(
            async move |this: WeakEntity<Self>, cx: &mut AsyncApp| loop {
                cx.background_executor()
                    .timer(Duration::from_millis(30))
                    .await;

                let keep_going = this.update(cx, |this, cx| this.drain_search_events(cx));
                match keep_going {
                    Ok(true) => {}
                    _ => break,
                }
            },
        ));
        cx.notify();
    }

    /// Drains all currently queued `SearchEvent`s without blocking.
    /// Returns `true` while the search is still active, `false` when finished/cancelled.
    fn drain_search_events(&mut self, cx: &mut Context<Self>) -> bool {
        let mut finished = false;
        let mut changed = false;
        let mut jump_to_first = false;

        if let Some(handle) = &self.search_handle {
            loop {
                match handle.receiver.try_recv() {
                    Ok(SearchEvent::Batch { matches, progress }) => {
                        let was_empty = self.search_matches.is_empty();
                        self.search_matches.extend(matches);
                        self.search_progress = Some(progress);
                        if was_empty && !self.search_matches.is_empty() {
                            self.search_current = Some(0);
                            jump_to_first = true;
                        }
                        changed = true;
                    }
                    Ok(SearchEvent::Progress(progress)) => {
                        self.search_progress = Some(progress);
                        changed = true;
                    }
                    Ok(SearchEvent::Finished(progress)) => {
                        self.search_progress = Some(progress);
                        finished = true;
                        changed = true;
                        break;
                    }
                    Ok(SearchEvent::Error(err)) => {
                        self.search_error = Some(err);
                        finished = true;
                        changed = true;
                        break;
                    }
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => {
                        finished = true;
                        break;
                    }
                }
            }
        } else {
            return false;
        }

        if finished {
            self.search_handle = None;
            self.search_poll_task = None;
        }
        if jump_to_first {
            self.jump_to_current_match(cx);
        }
        if changed || finished {
            cx.notify();
        }
        !finished
    }

    fn jump_to_current_match(&mut self, cx: &mut Context<Self>) {
        let Some(idx) = self.search_current else {
            return;
        };
        let Some(m) = self.search_matches.get(idx) else {
            return;
        };
        let line_index = m.line_index;
        if let Some(tv) = &self.tree_view {
            tv.update(cx, |view, cx| {
                view.jump_to_line(line_index, cx);
            });
        }
    }

    fn step_search_match(&mut self, forward: bool, cx: &mut Context<Self>) {
        let total = self.search_matches.len();
        if total == 0 {
            return;
        }
        let next = match self.search_current {
            Some(cur) => {
                if forward {
                    (cur + 1) % total
                } else {
                    (cur + total - 1) % total
                }
            }
            None => 0,
        };
        self.search_current = Some(next);
        self.jump_to_current_match(cx);
        cx.notify();
    }

    fn handle_search_key_down(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let key = event.keystroke.key.as_str();
        let mods = &event.keystroke.modifiers;
        let secondary = mods.control || mods.platform;

        if key == "escape" {
            cx.stop_propagation();
            self.close_active_bar(window, cx);
            return;
        }
        if key == "enter" {
            cx.stop_propagation();
            self.step_search_match(!mods.shift, cx);
            return;
        }
        if secondary && key.eq_ignore_ascii_case("a") {
            cx.stop_propagation();
            self.search_select_all = !self.search_query.is_empty();
            cx.notify();
            return;
        }
        if secondary && key.eq_ignore_ascii_case("u") {
            cx.stop_propagation();
            self.search_query.clear();
            self.search_select_all = false;
            self.restart_search(cx);
            return;
        }
        if secondary && key.eq_ignore_ascii_case("v") {
            cx.stop_propagation();
            if let Some(text) = cx.read_from_clipboard().and_then(|item| item.text()) {
                let single_line = text.replace(['\r', '\n'], " ");
                if self.search_select_all {
                    self.search_query.clear();
                    self.search_select_all = false;
                }
                self.search_query.push_str(&single_line);
                self.restart_search(cx);
            }
            return;
        }
        if key == "backspace" {
            cx.stop_propagation();
            if self.search_select_all {
                self.search_query.clear();
                self.search_select_all = false;
                self.restart_search(cx);
            } else if self.search_query.pop().is_some() {
                self.restart_search(cx);
            }
            return;
        }

        if !secondary && !mods.alt {
            if let Some(ch_str) = event.keystroke.key_char.as_deref() {
                let printable: String = ch_str.chars().filter(|c| !c.is_control()).collect();
                if !printable.is_empty() {
                    cx.stop_propagation();
                    if self.search_select_all {
                        self.search_query.clear();
                        self.search_select_all = false;
                    }
                    self.search_query.push_str(&printable);
                    self.restart_search(cx);
                }
            }
        }
    }

    fn render_toolbar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let t = self.theme;
        let doc = self.current_document(cx);
        let has_doc = doc.is_some();

        let file_label = self
            .file_path
            .as_ref()
            .and_then(|p| p.file_name())
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_else(|| "Sparrow JSONL".to_string());

        let (mode_badge, size_badge, lines_badge, indexing_badge) = match doc {
            Some(ref d) => {
                let mode = match d.detected_mode() {
                    DetectedMode::Jsonl => "JSONL",
                    DetectedMode::SingleJson => "JSON",
                };
                let prog = d.progress();
                let size_str = format_bytes(d.source().len());
                let count = d.line_count();
                let lines_str = if count == 1 {
                    "1 line".to_string()
                } else {
                    format!("{} lines", format_count(count))
                };
                let idx_str = if !prog.is_complete && !prog.cancelled && d.error().is_none() {
                    Some(format!("Indexing {:.0}%…", prog.fraction() * 100.0))
                } else {
                    None
                };
                (Some(mode), Some(size_str), Some(lines_str), idx_str)
            }
            None => (None, None, None, None),
        };

        div()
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
                            .truncate()
                            .text_size(px(13.5))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(t.text_primary)
                            .child(file_label),
                    )
                    .when_some(mode_badge, |row, mode| {
                        row.child(
                            div()
                                .flex_shrink_0()
                                .px(px(6.0))
                                .py(px(2.0))
                                .rounded(px(4.0))
                                .bg(t.bg_badge)
                                .text_size(px(10.5))
                                .font_weight(FontWeight::BOLD)
                                .text_color(t.accent)
                                .child(mode),
                        )
                    })
                    .when_some(size_badge, |row, sz| {
                        row.child(
                            div()
                                .flex_shrink_0()
                                .text_size(px(11.5))
                                .text_color(t.text_secondary)
                                .child(sz),
                        )
                    })
                    .when_some(lines_badge, |row, lines| {
                        row.child(
                            div()
                                .flex_shrink_0()
                                .text_size(px(11.5))
                                .text_color(t.text_muted)
                                .child(format!("· {lines}")),
                        )
                    })
                    .when_some(indexing_badge, |row, status| {
                        row.child(
                            div()
                                .flex_shrink_0()
                                .px(px(7.0))
                                .py(px(2.0))
                                .rounded(px(4.0))
                                .bg(t.bg_button_accent)
                                .text_size(px(11.0))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(t.text_primary)
                                .child(status),
                        )
                    }),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .flex_shrink_0()
                    .child(
                        div()
                            .id("toolbar-open-btn")
                            .px(px(10.0))
                            .py(px(4.0))
                            .rounded(px(5.0))
                            .cursor_pointer()
                            .bg(t.bg_button_accent)
                            .hover(|s| s.bg(t.bg_button_accent_hover))
                            .text_size(px(12.0))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(t.text_primary)
                            .on_click(cx.listener(|this, _ev, window, cx| {
                                this.prompt_open_file(window, cx);
                            }))
                            .child(if self.picker_pending {
                                "Opening…"
                            } else {
                                "Open File"
                            }),
                    )
                    .child(
                        div()
                            .id("toolbar-open-path-btn")
                            .px(px(9.0))
                            .py(px(4.0))
                            .rounded(px(5.0))
                            .cursor_pointer()
                            .border_1()
                            .border_color(if self.active_bar == ActiveBar::OpenPath {
                                t.border_focus
                            } else {
                                t.border_default
                            })
                            .bg(if self.active_bar == ActiveBar::OpenPath {
                                t.bg_button_accent
                            } else {
                                t.bg_button
                            })
                            .hover(|s| s.bg(t.bg_button_hover))
                            .text_size(px(11.5))
                            .text_color(t.text_primary)
                            .on_click(cx.listener(|this, _ev, window, cx| {
                                this.toggle_path_bar(window, cx);
                            }))
                            .child("Path (Ctrl+L)"),
                    )
                    .when(has_doc, |btns| {
                        let jump_active = self.active_bar == ActiveBar::Jump;
                        let search_active = self.active_bar == ActiveBar::Search;
                        btns.child(
                            div()
                                .id("toolbar-jump-btn")
                                .px(px(9.0))
                                .py(px(4.0))
                                .rounded(px(5.0))
                                .cursor_pointer()
                                .border_1()
                                .border_color(if jump_active {
                                    t.border_focus
                                } else {
                                    t.border_default
                                })
                                .bg(if jump_active {
                                    t.bg_button_accent
                                } else {
                                    t.bg_button
                                })
                                .hover(|s| s.bg(t.bg_button_hover))
                                .text_size(px(11.5))
                                .text_color(t.text_primary)
                                .on_click(cx.listener(|this, _ev, window, cx| {
                                    this.toggle_jump_bar(window, cx);
                                }))
                                .child("Jump (Ctrl+G)"),
                        )
                        .child(
                            div()
                                .id("toolbar-search-btn")
                                .px(px(9.0))
                                .py(px(4.0))
                                .rounded(px(5.0))
                                .cursor_pointer()
                                .border_1()
                                .border_color(if search_active {
                                    t.border_focus
                                } else {
                                    t.border_default
                                })
                                .bg(if search_active {
                                    t.bg_button_accent
                                } else {
                                    t.bg_button
                                })
                                .hover(|s| s.bg(t.bg_button_hover))
                                .text_size(px(11.5))
                                .text_color(t.text_primary)
                                .on_click(cx.listener(|this, _ev, window, cx| {
                                    this.toggle_search_bar(window, cx);
                                }))
                                .child("Search (Ctrl+F)"),
                        )
                        .child(
                            div()
                                .id("toolbar-collapse-btn")
                                .px(px(9.0))
                                .py(px(4.0))
                                .rounded(px(5.0))
                                .cursor_pointer()
                                .border_1()
                                .border_color(t.border_default)
                                .bg(t.bg_button)
                                .hover(|s| s.bg(t.bg_button_hover))
                                .text_size(px(11.5))
                                .text_color(t.text_secondary)
                                .on_click(cx.listener(|this, _ev, _window, cx| {
                                    this.collapse_all(cx);
                                }))
                                .child("Collapse All"),
                        )
                    }),
            )
    }

    fn render_open_path_bar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let t = self.theme;

        div()
            .id("open-path-bar")
            .track_focus(&self.path_focus)
            .on_key_down(cx.listener(Self::handle_path_key_down))
            .flex()
            .items_center()
            .gap_2()
            .px_3()
            .py(px(6.0))
            .bg(t.bg_elevated)
            .border_b_1()
            .border_color(t.border_default)
            .child(
                div()
                    .text_size(px(12.0))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(t.text_secondary)
                    .child("File Path:"),
            )
            .child(
                div()
                    .id("open-path-input-box")
                    .flex_1()
                    .min_w_0()
                    .h(px(26.0))
                    .px_2()
                    .flex()
                    .items_center()
                    .rounded(px(4.0))
                    .bg(t.bg_input)
                    .border_1()
                    .border_color(t.border_focus)
                    .font_family("monospace")
                    .text_size(px(12.5))
                    .overflow_hidden()
                    .on_click(cx.listener(|this, _ev, window, cx| {
                        window.focus(&this.path_focus, cx);
                    }))
                    .child(if self.path_input.is_empty() {
                        div()
                            .truncate()
                            .text_color(t.text_muted)
                            .child("/path/to/file.jsonl (Ctrl+V to paste, ~ supported)")
                    } else {
                        div()
                            .truncate()
                            .px(px(2.0))
                            .rounded(px(2.0))
                            .bg(if self.path_select_all {
                                t.bg_button_accent
                            } else {
                                t.bg_input
                            })
                            .text_color(t.text_primary)
                            .child(format!("{}|", self.path_input))
                    }),
            )
            .child(
                div()
                    .id("open-path-go-btn")
                    .px(px(10.0))
                    .py(px(4.0))
                    .rounded(px(4.0))
                    .cursor_pointer()
                    .bg(t.bg_button_accent)
                    .hover(|s| s.bg(t.bg_button_accent_hover))
                    .text_size(px(11.5))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(t.text_primary)
                    .on_click(cx.listener(|this, _ev, window, cx| {
                        this.submit_open_path(window, cx);
                    }))
                    .child("Open"),
            )
            .child(
                div()
                    .text_size(px(11.0))
                    .text_color(t.text_muted)
                    .child("Enter to open · Esc to close"),
            )
            .child(
                div()
                    .id("open-path-close-btn")
                    .px(px(7.0))
                    .py(px(2.0))
                    .rounded(px(4.0))
                    .cursor_pointer()
                    .bg(t.bg_button)
                    .hover(|s| s.bg(t.bg_button_hover))
                    .text_size(px(12.0))
                    .text_color(t.text_secondary)
                    .on_click(cx.listener(|this, _ev, window, cx| {
                        this.close_active_bar(window, cx);
                    }))
                    .child("×"),
            )
    }

    fn render_jump_bar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let t = self.theme;
        let max_lines = self
            .current_document(cx)
            .map(|d| d.line_count())
            .unwrap_or(0);

        div()
            .id("jump-bar")
            .track_focus(&self.jump_focus)
            .on_key_down(cx.listener(Self::handle_jump_key_down))
            .flex()
            .items_center()
            .gap_2()
            .px_3()
            .py(px(6.0))
            .bg(t.bg_elevated)
            .border_b_1()
            .border_color(t.border_default)
            .child(
                div()
                    .text_size(px(12.0))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(t.text_secondary)
                    .child("Go to Line:"),
            )
            .child(
                div()
                    .id("jump-input-box")
                    .w(px(180.0))
                    .h(px(26.0))
                    .px_2()
                    .flex()
                    .items_center()
                    .rounded(px(4.0))
                    .bg(t.bg_input)
                    .border_1()
                    .border_color(if self.jump_error.is_some() {
                        t.border_invalid
                    } else {
                        t.border_focus
                    })
                    .font_family("monospace")
                    .text_size(px(12.5))
                    .on_click(cx.listener(|this, _ev, window, cx| {
                        window.focus(&this.jump_focus, cx);
                    }))
                    .child(if self.jump_input.is_empty() {
                        div()
                            .text_color(t.text_muted)
                            .child(format!("1..{}", format_count(max_lines.max(1))))
                    } else {
                        div()
                            .px(px(2.0))
                            .rounded(px(2.0))
                            .bg(if self.jump_select_all {
                                t.bg_button_accent
                            } else {
                                t.bg_input
                            })
                            .text_color(t.text_primary)
                            .child(format!("{}|", self.jump_input))
                    }),
            )
            .child(
                div()
                    .id("jump-go-btn")
                    .px(px(10.0))
                    .py(px(4.0))
                    .rounded(px(4.0))
                    .cursor_pointer()
                    .bg(t.bg_button_accent)
                    .hover(|s| s.bg(t.bg_button_accent_hover))
                    .text_size(px(11.5))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(t.text_primary)
                    .on_click(cx.listener(|this, _ev, window, cx| {
                        this.submit_jump(window, cx);
                    }))
                    .child("Go"),
            )
            .when_some(self.jump_error.clone(), |bar, err| {
                bar.child(
                    div()
                        .text_size(px(11.5))
                        .text_color(t.invalid_text)
                        .child(err),
                )
            })
            .child(div().flex_1())
            .child(
                div()
                    .text_size(px(11.0))
                    .text_color(t.text_muted)
                    .child("Enter to jump · Esc to close"),
            )
            .child(
                div()
                    .id("jump-close-btn")
                    .px(px(7.0))
                    .py(px(2.0))
                    .rounded(px(4.0))
                    .cursor_pointer()
                    .bg(t.bg_button)
                    .hover(|s| s.bg(t.bg_button_hover))
                    .text_size(px(12.0))
                    .text_color(t.text_secondary)
                    .on_click(cx.listener(|this, _ev, window, cx| {
                        this.close_active_bar(window, cx);
                    }))
                    .child("×"),
            )
    }

    fn render_search_bar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let t = self.theme;
        let total = self.search_matches.len();

        let status_text = if let Some(err) = &self.search_error {
            format!("Error: {err}")
        } else if self.search_query.is_empty() {
            "Type to search…".to_string()
        } else {
            let count_part = if total > 0 {
                let cur = self.search_current.map(|c| c + 1).unwrap_or(0);
                format!("{} / {} matches", format_count(cur), format_count(total))
            } else if self
                .search_progress
                .is_some_and(|p| p.is_complete && !p.cancelled)
            {
                "No matches".to_string()
            } else {
                "Searching…".to_string()
            };

            match self.search_progress {
                Some(p) if !p.is_complete => {
                    format!("{count_part} · {:.0}%", p.fraction() * 100.0)
                }
                _ => count_part,
            }
        };

        let status_color = if self.search_error.is_some() {
            t.invalid_text
        } else if total > 0 {
            t.success
        } else {
            t.text_secondary
        };

        div()
            .id("search-bar")
            .track_focus(&self.search_focus)
            .on_key_down(cx.listener(Self::handle_search_key_down))
            .flex()
            .items_center()
            .gap_2()
            .px_3()
            .py(px(6.0))
            .bg(t.bg_elevated)
            .border_b_1()
            .border_color(t.border_default)
            .child(
                div()
                    .text_size(px(12.0))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(t.text_secondary)
                    .child("Search:"),
            )
            .child(
                div()
                    .id("search-input-box")
                    .w(px(320.0))
                    .h(px(26.0))
                    .px_2()
                    .flex()
                    .items_center()
                    .justify_between()
                    .rounded(px(4.0))
                    .bg(t.bg_input)
                    .border_1()
                    .border_color(t.border_focus)
                    .font_family("monospace")
                    .text_size(px(12.5))
                    .overflow_hidden()
                    .on_click(cx.listener(|this, _ev, window, cx| {
                        window.focus(&this.search_focus, cx);
                    }))
                    .child(if self.search_query.is_empty() {
                        div()
                            .truncate()
                            .text_color(t.text_muted)
                            .child("Substring search across file…")
                    } else {
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .px(px(2.0))
                            .rounded(px(2.0))
                            .bg(if self.search_select_all {
                                t.bg_button_accent
                            } else {
                                t.bg_input
                            })
                            .text_color(t.text_primary)
                            .child(format!("{}|", self.search_query))
                    })
                    .when(!self.search_query.is_empty(), |box_div| {
                        box_div.child(
                            div()
                                .id("search-clear-btn")
                                .flex_shrink_0()
                                .pl_1()
                                .cursor_pointer()
                                .text_color(t.text_muted)
                                .hover(|s| s.text_color(t.text_primary))
                                .on_click(cx.listener(|this, _ev, window, cx| {
                                    cx.stop_propagation();
                                    this.search_query.clear();
                                    this.search_select_all = false;
                                    this.restart_search(cx);
                                    window.focus(&this.search_focus, cx);
                                }))
                                .child("×"),
                        )
                    }),
            )
            .child(
                div()
                    .id("search-case-btn")
                    .px(px(7.0))
                    .py(px(3.0))
                    .rounded(px(4.0))
                    .cursor_pointer()
                    .border_1()
                    .border_color(if self.search_case_sensitive {
                        t.border_focus
                    } else {
                        t.border_default
                    })
                    .bg(if self.search_case_sensitive {
                        t.bg_button_accent
                    } else {
                        t.bg_button
                    })
                    .hover(|s| s.bg(t.bg_button_hover))
                    .font_family("monospace")
                    .text_size(px(11.5))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(t.text_primary)
                    .on_click(cx.listener(|this, _ev, window, cx| {
                        this.search_case_sensitive = !this.search_case_sensitive;
                        this.restart_search(cx);
                        window.focus(&this.search_focus, cx);
                    }))
                    .child("Aa"),
            )
            .child(
                div()
                    .id("search-prev-btn")
                    .px(px(8.0))
                    .py(px(3.0))
                    .rounded(px(4.0))
                    .cursor_pointer()
                    .border_1()
                    .border_color(t.border_default)
                    .bg(t.bg_button)
                    .hover(|s| s.bg(t.bg_button_hover))
                    .text_size(px(11.5))
                    .text_color(t.text_primary)
                    .on_click(cx.listener(|this, _ev, _window, cx| {
                        this.step_search_match(false, cx);
                    }))
                    .child("Prev"),
            )
            .child(
                div()
                    .id("search-next-btn")
                    .px(px(8.0))
                    .py(px(3.0))
                    .rounded(px(4.0))
                    .cursor_pointer()
                    .border_1()
                    .border_color(t.border_default)
                    .bg(t.bg_button)
                    .hover(|s| s.bg(t.bg_button_hover))
                    .text_size(px(11.5))
                    .text_color(t.text_primary)
                    .on_click(cx.listener(|this, _ev, _window, cx| {
                        this.step_search_match(true, cx);
                    }))
                    .child("Next"),
            )
            .child(
                div()
                    .text_size(px(11.5))
                    .text_color(status_color)
                    .child(status_text),
            )
            .child(div().flex_1())
            .child(
                div()
                    .text_size(px(11.0))
                    .text_color(t.text_muted)
                    .child("Enter: Next · Shift+Enter: Prev · Esc: Close"),
            )
            .child(
                div()
                    .id("search-close-btn")
                    .px(px(7.0))
                    .py(px(2.0))
                    .rounded(px(4.0))
                    .cursor_pointer()
                    .bg(t.bg_button)
                    .hover(|s| s.bg(t.bg_button_hover))
                    .text_size(px(12.0))
                    .text_color(t.text_secondary)
                    .on_click(cx.listener(|this, _ev, window, cx| {
                        this.close_active_bar(window, cx);
                    }))
                    .child("×"),
            )
    }

    fn render_empty_state(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let t = self.theme;
        div()
            .flex_1()
            .min_h_0()
            .w_full()
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .gap_4()
            .p_6()
            .child(
                div()
                    .flex()
                    .flex_col()
                    .items_center()
                    .gap_2()
                    .px_8()
                    .py_6()
                    .rounded(px(10.0))
                    .bg(t.bg_surface)
                    .border_1()
                    .border_color(t.border_default)
                    .child(
                        div()
                            .text_size(px(20.0))
                            .font_weight(FontWeight::BOLD)
                            .text_color(t.text_primary)
                            .child("Sparrow JSONL Viewer"),
                    )
                    .child(
                        div()
                            .text_size(px(13.0))
                            .text_color(t.text_secondary)
                            .child(
                                "Drop a .jsonl or .json file here, or press Ctrl+O / click Open File",
                            ),
                    )
                    .child(
                        div()
                            .mt_2()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(
                                div()
                                    .id("empty-open-btn")
                                    .px(px(16.0))
                                    .py(px(8.0))
                                    .rounded(px(6.0))
                                    .cursor_pointer()
                                    .bg(t.bg_button_accent)
                                    .hover(|s| s.bg(t.bg_button_accent_hover))
                                    .text_size(px(13.0))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(t.text_primary)
                                    .on_click(cx.listener(|this, _ev, window, cx| {
                                        this.prompt_open_file(window, cx);
                                    }))
                                    .child(if self.picker_pending {
                                        "Opening File Picker…"
                                    } else {
                                        "Open File…"
                                    }),
                            )
                            .child(
                                div()
                                    .id("empty-open-path-btn")
                                    .px(px(14.0))
                                    .py(px(8.0))
                                    .rounded(px(6.0))
                                    .cursor_pointer()
                                    .border_1()
                                    .border_color(t.border_default)
                                    .bg(t.bg_button)
                                    .hover(|s| s.bg(t.bg_button_hover))
                                    .text_size(px(13.0))
                                    .text_color(t.text_primary)
                                    .on_click(cx.listener(|this, _ev, window, cx| {
                                        this.open_path_bar(window, cx);
                                    }))
                                    .child("Enter Path (Ctrl+L)"),
                            ),
                    )
                    .child(
                        div()
                            .mt_3()
                            .flex()
                            .items_center()
                            .gap_4()
                            .text_size(px(11.5))
                            .text_color(t.text_muted)
                            .child("Ctrl+O Open")
                            .child("·")
                            .child("Ctrl+F Search")
                            .child("·")
                            .child("Ctrl+G Jump to Line")
                            .child("·")
                            .child("↑/↓/←/→ Navigate")
                            .child("·")
                            .child("P Preview"),
                    ),
            )
    }

    fn render_status_bar(&self, cx: &App) -> impl IntoElement {
        let t = self.theme;
        let left_text = if self.picker_pending {
            "Opening system file picker…".to_string()
        } else {
            self.file_path
                .as_ref()
                .map(|p| p.display().to_string())
                .unwrap_or_else(|| "Ready — drop a .jsonl or .json file".to_string())
        };

        let right_text = if let Some(tv) = &self.tree_view {
            let view = tv.read(cx);
            let tree = view.tree();
            let sel = view
                .selected_row()
                .map(|r| format!("Row {} / {}", format_count(r + 1), format_count(tree.visible_count())))
                .unwrap_or_else(|| format!("{} rows", format_count(tree.visible_count())));
            let expanded = tree.expanded_node_count();
            if expanded > 0 {
                format!("{sel} · {expanded} expanded · P: Preview")
            } else {
                format!("{sel} · Enter/→: Expand · P: Preview")
            }
        } else {
            "Ctrl+O to open · Ctrl+Q to quit".to_string()
        };

        div()
            .flex()
            .items_center()
            .justify_between()
            .gap_3()
            .px_3()
            .py(px(4.0))
            .bg(t.bg_toolbar)
            .border_t_1()
            .border_color(t.border_subtle)
            .text_size(px(11.0))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_color(t.text_muted)
                    .child(left_text),
            )
            .child(
                div()
                    .flex_shrink_0()
                    .text_color(t.text_secondary)
                    .child(right_text),
            )
    }
}

impl Focusable for SparrowJsonlApp {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for SparrowJsonlApp {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = self.theme;

        let banner_error = self.open_error.clone().or_else(|| {
            self.current_document(cx)
                .and_then(|d| d.error().map(|e| format!("Indexing error: {e}")))
        });

        div()
            .id("sparrow-jsonl-root")
            .track_focus(&self.focus_handle)
            .size_full()
            .flex()
            .flex_col()
            .bg(t.bg_base)
            .text_color(t.text_primary)
            .drag_over::<ExternalPaths>(move |style, _paths, _window, _cx| {
                style.bg(t.bg_drop_overlay)
            })
            .on_drop(cx.listener(|this, paths: &ExternalPaths, window, cx| {
                if let Some(path) = paths.paths().first() {
                    this.open_file(path.clone(), window, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &OpenFile, window, cx| {
                this.prompt_open_file(window, cx);
            }))
            .on_action(cx.listener(|this, _: &OpenPath, window, cx| {
                this.toggle_path_bar(window, cx);
            }))
            .on_action(cx.listener(|this, _: &ToggleSearch, window, cx| {
                this.toggle_search_bar(window, cx);
            }))
            .on_action(cx.listener(|this, _: &ToggleJump, window, cx| {
                this.toggle_jump_bar(window, cx);
            }))
            .on_action(cx.listener(|this, _: &CollapseAll, _window, cx| {
                this.collapse_all(cx);
            }))
            .child(self.render_toolbar(cx))
            .when_some(banner_error, |root, err| {
                root.child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap_2()
                        .px_3()
                        .py(px(6.0))
                        .bg(t.bg_invalid_row)
                        .border_b_1()
                        .border_color(t.border_invalid)
                        .text_size(px(12.0))
                        .text_color(t.invalid_text)
                        .child(div().flex_1().min_w_0().child(err))
                        .child(
                            div()
                                .id("dismiss-error-btn")
                                .flex_shrink_0()
                                .px(px(7.0))
                                .py(px(1.0))
                                .rounded(px(4.0))
                                .cursor_pointer()
                                .hover(|s| s.bg(t.bg_button_hover))
                                .on_click(cx.listener(|this, _ev, _window, cx| {
                                    this.open_error = None;
                                    cx.notify();
                                }))
                                .child("×"),
                        ),
                )
            })
            .when(self.active_bar == ActiveBar::OpenPath, |root| {
                root.child(self.render_open_path_bar(cx))
            })
            .when(self.active_bar == ActiveBar::Jump, |root| {
                root.child(self.render_jump_bar(cx))
            })
            .when(self.active_bar == ActiveBar::Search, |root| {
                root.child(self.render_search_bar(cx))
            })
            .child(match &self.tree_view {
                Some(tv) => div()
                    .flex_1()
                    .min_h_0()
                    .min_w_0()
                    .w_full()
                    .flex()
                    .flex_col()
                    .child(tv.clone())
                    .into_any_element(),
                None => self.render_empty_state(cx).into_any_element(),
            })
            .child(self.render_status_bar(cx))
    }
}

fn main() {
    let initial_path = std::env::args_os().nth(1).map(PathBuf::from);

    gpui_platform::application()
        .with_quit_mode(QuitMode::LastWindowClosed)
        .run(move |cx: &mut App| {
            cx.on_action(|_: &Quit, cx| cx.quit());
            cx.bind_keys([
                KeyBinding::new("ctrl-q", Quit, None),
                KeyBinding::new("cmd-q", Quit, None),
                KeyBinding::new("ctrl-o", OpenFile, None),
                KeyBinding::new("cmd-o", OpenFile, None),
                KeyBinding::new("ctrl-l", OpenPath, None),
                KeyBinding::new("cmd-l", OpenPath, None),
                KeyBinding::new("ctrl-f", ToggleSearch, None),
                KeyBinding::new("cmd-f", ToggleSearch, None),
                KeyBinding::new("ctrl-g", ToggleJump, None),
                KeyBinding::new("cmd-g", ToggleJump, None),
                KeyBinding::new("ctrl-shift-c", CollapseAll, None),
                KeyBinding::new("cmd-shift-c", CollapseAll, None),
            ]);

            let bounds = WindowBounds::centered(None, size(px(1240.0), px(820.0)), cx);
            cx.open_window(
                WindowOptions {
                    window_bounds: Some(bounds),
                    titlebar: Some(TitlebarOptions {
                        title: Some(SharedString::from("Sparrow JSONL")),
                        ..Default::default()
                    }),
                    window_min_size: Some(size(px(640.0), px(420.0))),
                    ..Default::default()
                },
                |window, cx| cx.new(|cx| SparrowJsonlApp::new(initial_path, window, cx)),
            )
            .detach_and_log_err(cx);

            cx.activate(true);
        });
}

/// Parses a user-entered or clipboard-pasted file path (strips quotes,
/// decodes `file://` URIs, and expands leading `~`).
fn parse_input_path(raw: &str) -> Option<PathBuf> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }

    let unquoted = trimmed
        .strip_prefix('"')
        .and_then(|s| s.strip_suffix('"'))
        .or_else(|| trimmed.strip_prefix('\'').and_then(|s| s.strip_suffix('\'')))
        .unwrap_or(trimmed)
        .trim();

    if unquoted.is_empty() {
        return None;
    }

    if let Some(uri_rest) = unquoted.strip_prefix("file://") {
        let path_part = uri_rest.strip_prefix("localhost").unwrap_or(uri_rest);
        let mut decoded = percent_decode(path_part);
        // Strip leading `/` before a Windows drive letter (`file:///C:/...`).
        let bytes = decoded.as_bytes();
        if bytes.len() >= 3
            && bytes[0] == b'/'
            && bytes[1].is_ascii_alphabetic()
            && bytes[2] == b':'
        {
            decoded.remove(0);
        }
        return if decoded.is_empty() {
            None
        } else {
            Some(PathBuf::from(decoded))
        };
    }

    if unquoted == "~" {
        if let Some(home) = home_dir() {
            return Some(home);
        }
    } else if let Some(rest) = unquoted
        .strip_prefix("~/")
        .or_else(|| unquoted.strip_prefix("~\\"))
    {
        if let Some(mut home) = home_dir() {
            home.push(rest);
            return Some(home);
        }
    }

    Some(PathBuf::from(unquoted))
}

fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) {
                out.push((hi << 4) | lo);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

#[cfg(target_os = "linux")]
fn try_linux_cli_file_picker() -> Option<Result<Option<PathBuf>, String>> {
    use std::process::Command;

    let candidates: &[(&str, &[&str])] = &[
        (
            "zenity",
            &["--file-selection", "--title=Open JSONL or JSON file"],
        ),
        ("kdialog", &["--getopenfilename", "."]),
    ];

    for (program, args) in candidates {
        match Command::new(program).args(*args).output() {
            Ok(output) => {
                if output.status.success() {
                    let chosen = String::from_utf8_lossy(&output.stdout).trim().to_string();
                    return if chosen.is_empty() {
                        Some(Ok(None))
                    } else {
                        Some(Ok(Some(PathBuf::from(chosen))))
                    };
                }
                // Exit code 1 with empty stderr is standard user cancel for zenity/kdialog.
                if output.status.code() == Some(1)
                    && String::from_utf8_lossy(&output.stderr).trim().is_empty()
                {
                    return Some(Ok(None));
                }
                let err = String::from_utf8_lossy(&output.stderr).trim().to_string();
                return Some(Err(format!("{program} exited with {}: {err}", output.status)));
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
            Err(err) => return Some(Err(format!("{program}: {err}"))),
        }
    }

    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_input_path_handles_quotes_and_file_uris() {
        assert_eq!(parse_input_path("   "), None);
        assert_eq!(
            parse_input_path("  \"/tmp/my file.jsonl\" "),
            Some(PathBuf::from("/tmp/my file.jsonl"))
        );
        assert_eq!(
            parse_input_path("'/tmp/test.json'"),
            Some(PathBuf::from("/tmp/test.json"))
        );
        assert_eq!(
            parse_input_path("file:///tmp/my%20trace.jsonl"),
            Some(PathBuf::from("/tmp/my trace.jsonl"))
        );
        assert_eq!(
            parse_input_path("file:///C:/Users/test/my%20log.jsonl"),
            Some(PathBuf::from("C:/Users/test/my log.jsonl"))
        );
    }
}
