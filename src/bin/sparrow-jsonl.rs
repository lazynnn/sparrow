#![cfg_attr(
    all(not(debug_assertions), target_os = "windows"),
    windows_subsystem = "windows"
)]

//! Standalone native GPUI desktop JSONL / JSON viewer (`sparrow-jsonl`),
//! styled with the JLine minimalist technical design system (`Light` default + `Dark`).
//!
//! Opens multi-GB JSONL and large single-JSON files instantaneously via mmap +
//! background line indexing, renders a Neovim-style start page with recent files
//! and a virtualized level-by-level lazy tree, supports streaming SIMD search
//! (`/` / `Ctrl+F`), instant jump-to-line (`:` / `Ctrl+G`), drag-and-drop /
//! native file picker (`Ctrl+O`) / inline path bar (`Ctrl+L`), and separate
//! floating OS preview windows for long values.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::mpsc::TryRecvError;
use std::time::{Duration, Instant};

use gpui::{
    actions, canvas, div, point, prelude::*, px, size, App, AsyncApp, AsyncWindowContext, Context,
    Entity, ExternalPaths, FocusHandle, Focusable, FontWeight, KeyBinding, KeyDownEvent,
    MouseButton, PathBuilder, PathPromptOptions, QuitMode, Render, Rgba, SharedString,
    Subscription, Task, TitlebarOptions, WeakEntity, Window, WindowBounds, WindowOptions,
};
use serde::{Deserialize, Serialize};

use sparrow::json::{
    spawn_search, ByteSource, DetectedMode, DocumentMode, JsonDocument, SearchEvent, SearchHandle,
    SearchMatch, SearchOptions, SearchProgress,
};
use sparrow::ui::{
    current_theme_mode, format_bytes, format_count, format_duration_ms, parse_line_number,
    process_rss_bytes, reclaim_unused_allocator_memory, shorten_home_path, JsonTreeEvent,
    JsonTreeView, Theme, ThemeGlobal, ThemeMode,
};

actions!(
    sparrow_jsonl,
    [Quit, OpenFile, OpenPath, FocusSearch, ToggleJump, CollapseAll]
);

const MAX_RECENT_FILES: usize = 8;
const COPY_TOAST_DURATION: Duration = Duration::from_millis(1800);
const MONO_FONT: &str = "monospace";

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct PersistedState {
    #[serde(default)]
    theme: ThemeMode,
    #[serde(default)]
    recent_files: Vec<PathBuf>,
}

impl PersistedState {
    fn load() -> Self {
        state_file_path()
            .map(|p| Self::load_from(&p))
            .unwrap_or_default()
    }

    fn load_from(path: &Path) -> Self {
        let Ok(raw) = fs::read_to_string(path) else {
            return Self::default();
        };
        let mut parsed: Self = serde_json::from_str(&raw).unwrap_or_default();
        parsed.recent_files.truncate(MAX_RECENT_FILES);
        parsed
    }

    fn save(&self) {
        if let Some(path) = state_file_path() {
            let _ = self.save_to(&path);
        }
    }

    fn save_to(&self, path: &Path) -> io::Result<()> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let json = serde_json::to_string_pretty(self)
            .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
        fs::write(path, json)
    }

    fn record_recent_file(&mut self, path: PathBuf) {
        self.recent_files.retain(|existing| existing != &path);
        self.recent_files.insert(0, path);
        self.recent_files.truncate(MAX_RECENT_FILES);
    }
}

fn state_file_path() -> Option<PathBuf> {
    #[cfg(target_os = "windows")]
    {
        if let Some(appdata) = std::env::var_os("APPDATA").filter(|v| !v.is_empty()) {
            let mut path = PathBuf::from(appdata);
            path.push("sparrow");
            path.push("jsonl_reader.json");
            return Some(path);
        }
        home_dir().map(|mut home| {
            home.push(".config");
            home.push("sparrow");
            home.push("jsonl_reader.json");
            home
        })
    }
    #[cfg(not(target_os = "windows"))]
    {
        if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME").filter(|v| !v.is_empty()) {
            let mut path = PathBuf::from(xdg);
            path.push("sparrow");
            path.push("jsonl_reader.json");
            return Some(path);
        }
        home_dir().map(|mut home| {
            home.push(".config");
            home.push("sparrow");
            home.push("jsonl_reader.json");
            home
        })
    }
}

#[derive(Debug, Clone)]
struct RecentEntry {
    path: PathBuf,
    display_path: String,
    size_label: String,
    exists: bool,
}

fn build_recent_entries(paths: &[PathBuf]) -> Vec<RecentEntry> {
    paths
        .iter()
        .take(MAX_RECENT_FILES)
        .map(|path| {
            let display_path = shorten_home_path(path);
            match fs::metadata(path) {
                Ok(meta) => RecentEntry {
                    path: path.clone(),
                    display_path,
                    size_label: format_bytes(meta.len()),
                    exists: true,
                },
                Err(_) => RecentEntry {
                    path: path.clone(),
                    display_path,
                    size_label: "missing".to_string(),
                    exists: false,
                },
            }
        })
        .collect()
}

fn step_start_index(current: usize, delta: isize, total: usize) -> usize {
    if total == 0 {
        return 0;
    }
    let cur = current.min(total - 1) as isize;
    let total_i = total as isize;
    ((cur + delta).rem_euclid(total_i)) as usize
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ActiveBar {
    None,
    OpenPath,
    Jump,
}

struct SparrowJsonlApp {
    theme: Theme,
    persisted: PersistedState,
    recent_entries: Vec<RecentEntry>,
    start_active_index: usize,

    focus_handle: FocusHandle,
    file_path: Option<PathBuf>,
    tree_view: Option<Entity<JsonTreeView>>,
    _tree_event_sub: Option<Subscription>,
    _tree_observe_sub: Option<Subscription>,
    _theme_observe_sub: Subscription,

    open_error: Option<String>,
    picker_pending: bool,
    index_poll_task: Option<Task<()>>,

    copy_toast: Option<String>,
    copy_toast_task: Option<Task<()>>,

    active_bar: ActiveBar,

    path_input: String,
    path_select_all: bool,
    path_focus: FocusHandle,

    jump_input: String,
    jump_select_all: bool,
    jump_error: Option<String>,
    jump_focus: FocusHandle,

    search_query: String,
    search_submitted_query: Option<String>,
    search_submitted_case_sensitive: bool,
    search_select_all: bool,
    search_case_sensitive: bool,
    search_matches: Vec<SearchMatch>,
    search_current: Option<usize>,
    search_progress: Option<SearchProgress>,
    search_error: Option<String>,
    search_started_at: Option<Instant>,
    search_elapsed: Option<Duration>,
    search_handle: Option<SearchHandle>,
    search_poll_task: Option<Task<()>>,
    search_focus: FocusHandle,
}

impl SparrowJsonlApp {
    fn new(
        initial_path: Option<PathBuf>,
        persisted: PersistedState,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let focus_handle = cx.focus_handle();
        let path_focus = cx.focus_handle();
        let jump_focus = cx.focus_handle();
        let search_focus = cx.focus_handle();

        let theme = Theme::for_mode(persisted.theme);
        let recent_entries = build_recent_entries(&persisted.recent_files);

        let theme_observe_sub = cx.observe_global::<ThemeGlobal>(|this, cx| {
            let mode = current_theme_mode(cx);
            if this.theme.mode != mode {
                this.theme = Theme::for_mode(mode);
                cx.notify();
            }
        });

        let mut app = Self {
            theme,
            persisted,
            recent_entries,
            start_active_index: 1, // Default active row: "Open JSONL File"
            focus_handle,
            file_path: None,
            tree_view: None,
            _tree_event_sub: None,
            _tree_observe_sub: None,
            _theme_observe_sub: theme_observe_sub,
            open_error: None,
            picker_pending: false,
            index_poll_task: None,
            copy_toast: None,
            copy_toast_task: None,
            active_bar: ActiveBar::None,
            path_input: String::new(),
            path_select_all: false,
            path_focus,
            jump_input: String::new(),
            jump_select_all: false,
            jump_error: None,
            jump_focus,
            search_query: String::new(),
            search_submitted_query: None,
            search_submitted_case_sensitive: false,
            search_select_all: false,
            search_case_sensitive: false,
            search_matches: Vec::new(),
            search_current: None,
            search_progress: None,
            search_error: None,
            search_started_at: None,
            search_elapsed: None,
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

    fn persist_state_async(&self, cx: &Context<Self>) {
        let snapshot = self.persisted.clone();
        cx.background_executor()
            .spawn(async move {
                snapshot.save();
            })
            .detach();
    }

    fn toggle_theme(&mut self, cx: &mut Context<Self>) {
        let next = self.theme.mode.toggled();
        self.theme = Theme::for_mode(next);
        self.persisted.theme = next;
        cx.set_global(ThemeGlobal(next));
        self.persist_state_async(cx);
        cx.notify();
    }

    fn show_copy_toast(&mut self, message: String, cx: &mut Context<Self>) {
        self.copy_toast = Some(message);
        self.copy_toast_task = Some(cx.spawn(
            async move |this: WeakEntity<Self>, cx: &mut AsyncApp| {
                cx.background_executor().timer(COPY_TOAST_DURATION).await;
                let _ = this.update(cx, |this, cx| {
                    this.copy_toast = None;
                    this.copy_toast_task = None;
                    cx.notify();
                });
            },
        ));
        cx.notify();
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

    fn start_row_count(&self) -> usize {
        2 + self.recent_entries.len()
    }

    fn activate_start_row(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        match index {
            0 => self.toggle_theme(cx),
            1 => self.prompt_open_file(window, cx),
            n => {
                if let Some(entry) = self.recent_entries.get(n - 2).cloned() {
                    self.open_file(entry.path, window, cx);
                }
            }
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
                self.recent_entries = build_recent_entries(&self.persisted.recent_files);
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

        self.persisted.record_recent_file(path.clone());
        self.recent_entries = build_recent_entries(&self.persisted.recent_files);
        self.start_active_index = self
            .start_active_index
            .min(self.start_row_count().saturating_sub(1));
        self.persist_state_async(cx);

        let file_name = path
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_else(|| path.display().to_string());
        window.set_window_title(&format!("{file_name} — JSONL Reader"));

        let needs_poll = !doc.progress().is_complete;
        let doc_for_poll = doc.clone();

        if let Some(tv) = &self.tree_view {
            tv.update(cx, |view, cx| {
                view.set_document(doc, cx);
                view.set_search_query(None, self.search_case_sensitive, cx);
                view.focus_tree(window, cx);
            });
        } else {
            let tv = cx.new(|cx| JsonTreeView::new(doc, cx));
            let event_sub = cx.subscribe_in(
                &tv,
                window,
                |this, _tv, ev: &JsonTreeEvent, window, cx| match ev {
                    JsonTreeEvent::Copied(msg) => {
                        let toast = if msg.is_empty() {
                            "Copied JSON to clipboard".to_string()
                        } else {
                            msg.clone()
                        };
                        this.show_copy_toast(toast, cx);
                    }
                    JsonTreeEvent::FocusSearch => {
                        this.focus_search(window, cx);
                    }
                    JsonTreeEvent::JumpToLine => {
                        this.open_jump_bar(window, cx);
                    }
                },
            );
            let observe_sub = cx.observe(&tv, |_this, _tv, cx| {
                cx.notify();
            });
            tv.update(cx, |view, cx| view.focus_tree(window, cx));
            self._tree_event_sub = Some(event_sub);
            self._tree_observe_sub = Some(observe_sub);
            self.tree_view = Some(tv);
        }

        self.file_path = Some(path);
        self.active_bar = ActiveBar::None;
        self.search_query.clear();
        self.search_submitted_query = None;
        self.search_submitted_case_sensitive = false;
        self.search_select_all = false;
        self.search_matches = Vec::new();
        self.search_current = None;
        self.search_progress = None;
        self.search_error = None;
        self.search_started_at = None;
        self.search_elapsed = None;
        reclaim_unused_allocator_memory();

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
            let typed = if key == "space" {
                Some(" ")
            } else {
                event.keystroke.key_char.as_deref()
            };
            if let Some(ch_str) = typed {
                let printable: String = ch_str.chars().filter(|c| !c.is_control()).collect();
                if !printable.is_empty() {
                    window.prevent_default();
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

    fn open_jump_bar(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.tree_view.is_none() {
            return;
        }
        self.active_bar = ActiveBar::Jump;
        self.jump_error = None;
        self.jump_select_all = !self.jump_input.is_empty();
        window.focus(&self.jump_focus, cx);
        cx.notify();
    }

    fn toggle_jump_bar(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.tree_view.is_none() {
            return;
        }
        if self.active_bar == ActiveBar::Jump {
            self.close_active_bar(window, cx);
        } else {
            self.open_jump_bar(window, cx);
        }
    }

    fn focus_search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.tree_view.is_none() {
            return;
        }
        self.active_bar = ActiveBar::None;
        self.jump_error = None;
        self.search_select_all = !self.search_query.is_empty();
        window.focus(&self.search_focus, cx);
        cx.notify();
    }

    fn close_active_bar(&mut self, window: &mut Window, cx: &mut Context<Self>) {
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

    fn sync_tree_search_query(&self, cx: &mut Context<Self>) {
        if let Some(tv) = &self.tree_view {
            let query = self.search_submitted_query.clone();
            let case_sensitive = self.search_submitted_case_sensitive;
            tv.update(cx, |view, cx| {
                view.set_search_query(query, case_sensitive, cx);
            });
        }
    }

    fn clear_search(&mut self, cx: &mut Context<Self>) {
        self.cancel_search();
        self.search_submitted_query = None;
        self.search_matches = Vec::new();
        self.search_current = None;
        self.search_progress = None;
        self.search_error = None;
        self.search_started_at = None;
        self.search_elapsed = None;
        reclaim_unused_allocator_memory();
        self.sync_tree_search_query(cx);
        cx.notify();
    }

    fn restart_search(&mut self, cx: &mut Context<Self>) {
        self.cancel_search();
        self.search_matches = Vec::new();
        self.search_current = None;
        self.search_progress = None;
        self.search_error = None;
        self.search_started_at = None;
        self.search_elapsed = None;

        if self.search_query.is_empty() {
            self.search_submitted_query = None;
            self.sync_tree_search_query(cx);
            cx.notify();
            return;
        }

        self.search_submitted_query = Some(self.search_query.clone());
        self.search_submitted_case_sensitive = self.search_case_sensitive;
        self.sync_tree_search_query(cx);

        let Some(doc) = self.current_document(cx) else {
            cx.notify();
            return;
        };

        self.search_started_at = Some(Instant::now());
        let options = SearchOptions {
            case_sensitive: self.search_case_sensitive,
            max_results: Some(10_000),
            batch_size: 64,
            snippet_chars: 0,
            one_match_per_line: true,
        };
        let handle = spawn_search(doc, self.search_query.clone(), options);
        self.search_handle = Some(handle);
        self.search_poll_task = Some(cx.spawn(
            async move |this: WeakEntity<Self>, cx: &mut AsyncApp| loop {
                cx.background_executor()
                    .timer(Duration::from_millis(20))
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
                            if let Some(started) = self.search_started_at {
                                self.search_elapsed = Some(started.elapsed());
                            }
                        }
                        changed = true;
                    }
                    Ok(SearchEvent::Progress(progress)) => {
                        self.search_progress = Some(progress);
                        changed = true;
                    }
                    Ok(SearchEvent::Finished(progress)) => {
                        self.search_progress = Some(progress);
                        if let Some(started) = self.search_started_at {
                            self.search_elapsed = Some(started.elapsed());
                        }
                        finished = true;
                        changed = true;
                        break;
                    }
                    Ok(SearchEvent::Error(err)) => {
                        self.search_error = Some(err);
                        if let Some(started) = self.search_started_at {
                            self.search_elapsed = Some(started.elapsed());
                        }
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
            window.prevent_default();
            cx.stop_propagation();
            self.search_select_all = false;
            self.focus_primary(window, cx);
            cx.notify();
            return;
        }
        if key == "enter" {
            window.prevent_default();
            cx.stop_propagation();
            if self.search_query.is_empty() {
                self.clear_search(cx);
            } else if self.search_submitted_query.as_deref() != Some(self.search_query.as_str())
                || self.search_submitted_case_sensitive != self.search_case_sensitive
            {
                self.restart_search(cx);
            } else {
                self.step_search_match(!mods.shift, cx);
            }
            return;
        }
        if secondary && key.eq_ignore_ascii_case("a") {
            window.prevent_default();
            cx.stop_propagation();
            self.search_select_all = !self.search_query.is_empty();
            cx.notify();
            return;
        }
        if secondary && key.eq_ignore_ascii_case("u") {
            window.prevent_default();
            cx.stop_propagation();
            self.search_query.clear();
            self.search_select_all = false;
            cx.notify();
            return;
        }
        if secondary && key.eq_ignore_ascii_case("v") {
            window.prevent_default();
            cx.stop_propagation();
            if let Some(text) = cx.read_from_clipboard().and_then(|item| item.text()) {
                let single_line = text.replace(['\r', '\n'], " ");
                if self.search_select_all {
                    self.search_query.clear();
                    self.search_select_all = false;
                }
                self.search_query.push_str(&single_line);
                cx.notify();
            }
            return;
        }
        if key == "backspace" {
            window.prevent_default();
            cx.stop_propagation();
            if self.search_select_all {
                self.search_query.clear();
                self.search_select_all = false;
                cx.notify();
            } else if self.search_query.pop().is_some() {
                cx.notify();
            }
            return;
        }

        if !secondary && !mods.alt {
            let typed = if key == "space" {
                Some(" ")
            } else {
                event.keystroke.key_char.as_deref()
            };
            if let Some(ch_str) = typed {
                let printable: String = ch_str.chars().filter(|c| !c.is_control()).collect();
                if !printable.is_empty() {
                    window.prevent_default();
                    cx.stop_propagation();
                    if self.search_select_all {
                        self.search_query.clear();
                        self.search_select_all = false;
                    }
                    self.search_query.push_str(&printable);
                    cx.notify();
                }
            }
        }
    }

    fn handle_root_key_down(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.active_bar != ActiveBar::None {
            return;
        }

        let key = event.keystroke.key.as_str();
        let mods = &event.keystroke.modifiers;
        let secondary = mods.control || mods.platform;
        if secondary || mods.alt {
            return;
        }

        // Start Page Neovim-style keyboard navigation.
        if self.tree_view.is_none() {
            let total = self.start_row_count();
            match key {
                "j" | "down" => {
                    cx.stop_propagation();
                    self.start_active_index = step_start_index(self.start_active_index, 1, total);
                    cx.notify();
                    return;
                }
                "k" | "up" => {
                    cx.stop_propagation();
                    self.start_active_index = step_start_index(self.start_active_index, -1, total);
                    cx.notify();
                    return;
                }
                "enter" => {
                    cx.stop_propagation();
                    self.activate_start_row(self.start_active_index, window, cx);
                    return;
                }
                _ => {}
            }

            if let Some(ch_str) = event.keystroke.key_char.as_deref() {
                if let Some(ch) = ch_str.chars().next() {
                    if ch_str.len() == 1 && ('1'..='8').contains(&ch) {
                        let idx = (ch as u8 - b'1') as usize;
                        if let Some(entry) = self.recent_entries.get(idx).cloned() {
                            cx.stop_propagation();
                            self.start_active_index = 2 + idx;
                            self.open_file(entry.path, window, cx);
                        }
                    }
                }
            }
            return;
        }

        // Reader screen fallback shortcuts when root has focus (tree also emits these).
        if !self.search_focus.is_focused(window) {
            if key == "/" || event.keystroke.key_char.as_deref() == Some("/") {
                cx.stop_propagation();
                self.focus_search(window, cx);
            } else if event.keystroke.key_char.as_deref() == Some(":") {
                cx.stop_propagation();
                self.open_jump_bar(window, cx);
            }
        }
    }

    fn render_reader_toolbar(&self, window: &Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = self.theme;
        let search_focused = self.search_focus.is_focused(window);
        let has_query = !self.search_query.is_empty();
        let has_submitted_search = self.search_submitted_query.is_some();
        let total = self.search_matches.len();

        let (match_text, match_color) = if let Some(err) = &self.search_error {
            (format!("Error: {err}"), t.invalid_text)
        } else if total > 0 {
            let cur = self.search_current.map(|c| c + 1).unwrap_or(0);
            let base = format!("{} / {} matches", format_count(cur), format_count(total));
            let text = match self.search_progress {
                Some(p) if !p.is_complete => format!("{base} · {:.0}%", p.fraction() * 100.0),
                _ => base,
            };
            (text, t.accent)
        } else if self
            .search_progress
            .is_some_and(|p| p.is_complete && !p.cancelled)
        {
            ("No matches".to_string(), t.text_secondary)
        } else {
            let text = match self.search_progress {
                Some(p) if !p.is_complete => format!("Searching… {:.0}%", p.fraction() * 100.0),
                _ => "Searching…".to_string(),
            };
            (text, t.text_secondary)
        };

        let elapsed_label = self.search_elapsed.map(format_duration_ms);

        div()
            .flex()
            .items_center()
            .justify_between()
            .gap_4()
            .px_4()
            .py_2()
            .bg(t.bg_toolbar)
            .border_b_1()
            .border_color(t.border_default)
            // Left group: always-visible Searchbar + Match Counter Pill + Elapsed Timing
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .flex_1()
                    .min_w_0()
                    .child(
                        div()
                            .id("toolbar-search-box")
                            .track_focus(&self.search_focus)
                            .on_key_down(cx.listener(Self::handle_search_key_down))
                            .w(px(360.0))
                            .h(px(34.0))
                            .px_2()
                            .flex()
                            .items_center()
                            .gap(px(6.0))
                            .rounded(px(4.0))
                            .bg(t.bg_input)
                            .border_1()
                            .border_color(if search_focused {
                                t.border_focus
                            } else {
                                t.border_default
                            })
                            .cursor_text()
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(|this, _ev, window, cx| {
                                    if this.search_focus.is_focused(window) {
                                        this.search_select_all = false;
                                        cx.notify();
                                    } else {
                                        this.active_bar = ActiveBar::None;
                                        this.jump_error = None;
                                        this.search_select_all = false;
                                        window.focus(&this.search_focus, cx);
                                        cx.notify();
                                    }
                                }),
                            )
                            .child(render_search_icon(t.text_secondary))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .overflow_hidden()
                                    .font_family(MONO_FONT)
                                    .text_size(px(12.5))
                                    .child(if self.search_query.is_empty() {
                                        div()
                                            .flex()
                                            .items_center()
                                            .truncate()
                                            .when(search_focused, |d| {
                                                d.child(
                                                    div()
                                                        .text_color(t.text_primary)
                                                        .child("|"),
                                                )
                                            })
                                            .child(
                                                div()
                                                    .truncate()
                                                    .text_color(t.text_muted)
                                                    .child("Search keys, values..."),
                                            )
                                    } else {
                                        let display = if search_focused {
                                            format!("{}|", self.search_query)
                                        } else {
                                            self.search_query.clone()
                                        };
                                        div()
                                            .truncate()
                                            .px(px(2.0))
                                            .rounded(px(2.0))
                                            .bg(if self.search_select_all {
                                                t.bg_secondary_container
                                            } else {
                                                t.bg_input
                                            })
                                            .text_color(if self.search_select_all {
                                                t.text_on_secondary_container
                                            } else {
                                                t.text_primary
                                            })
                                            .child(display)
                                    }),
                            )
                            .when(has_query, |box_div| {
                                box_div.child(
                                    div()
                                        .id("toolbar-search-clear-btn")
                                        .flex_shrink_0()
                                        .px(px(4.0))
                                        .py(px(1.0))
                                        .rounded(px(2.0))
                                        .cursor_pointer()
                                        .text_size(px(13.0))
                                        .text_color(t.text_muted)
                                        .hover(|s| s.text_color(t.text_primary).bg(t.bg_chip))
                                        .on_click(cx.listener(|this, _ev, window, cx| {
                                            cx.stop_propagation();
                                            this.search_query.clear();
                                            this.search_select_all = false;
                                            this.clear_search(cx);
                                            window.focus(&this.search_focus, cx);
                                        }))
                                        .child("×"),
                                )
                            })
                            .child(
                                div()
                                    .id("toolbar-search-case-btn")
                                    .flex_shrink_0()
                                    .px(px(5.0))
                                    .py(px(2.0))
                                    .rounded(px(2.0))
                                    .cursor_pointer()
                                    .font_family(MONO_FONT)
                                    .text_size(px(11.0))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .bg(if self.search_case_sensitive {
                                        t.bg_secondary_container
                                    } else {
                                        t.bg_chip
                                    })
                                    .text_color(if self.search_case_sensitive {
                                        t.text_on_secondary_container
                                    } else {
                                        t.text_secondary
                                    })
                                    .hover(|s| s.text_color(t.text_primary))
                                    .on_click(cx.listener(|this, _ev, window, cx| {
                                        cx.stop_propagation();
                                        this.search_case_sensitive = !this.search_case_sensitive;
                                        if this.search_submitted_query.is_some()
                                            && this.search_submitted_query.as_deref()
                                                == Some(this.search_query.as_str())
                                        {
                                            this.restart_search(cx);
                                        } else {
                                            cx.notify();
                                        }
                                        window.focus(&this.search_focus, cx);
                                    }))
                                    .child("Aa"),
                            )
                            .child(
                                div()
                                    .id("toolbar-search-slash-chip")
                                    .flex_shrink_0()
                                    .px(px(6.0))
                                    .py(px(2.0))
                                    .rounded(px(2.0))
                                    .cursor_pointer()
                                    .bg(t.bg_chip)
                                    .hover(|s| s.bg(t.bg_row_selected))
                                    .font_family(MONO_FONT)
                                    .text_size(px(11.5))
                                    .text_color(t.text_secondary)
                                    .on_click(cx.listener(|this, _ev, window, cx| {
                                        cx.stop_propagation();
                                        if this.search_query.is_empty() {
                                            this.focus_search(window, cx);
                                        } else if this.search_submitted_query.as_deref()
                                            != Some(this.search_query.as_str())
                                            || this.search_submitted_case_sensitive
                                                != this.search_case_sensitive
                                        {
                                            this.restart_search(cx);
                                        } else {
                                            this.step_search_match(true, cx);
                                        }
                                    }))
                                    .child("/"),
                            ),
                    )
                    .when(has_submitted_search, |left| {
                        left.child(
                            div()
                                .h(px(34.0))
                                .px_2()
                                .flex()
                                .items_center()
                                .gap_1()
                                .flex_shrink_0()
                                .rounded(px(4.0))
                                .bg(t.bg_surface)
                                .border_1()
                                .border_color(t.border_default)
                                .child(
                                    div()
                                        .pr_1()
                                        .font_family(MONO_FONT)
                                        .text_size(px(12.0))
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(match_color)
                                        .child(match_text),
                                )
                                .child(
                                    div()
                                        .id("toolbar-search-prev-btn")
                                        .w(px(24.0))
                                        .h(px(24.0))
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .rounded(px(2.0))
                                        .cursor_pointer()
                                        .hover(|s| s.bg(t.bg_chip))
                                        .on_click(cx.listener(|this, _ev, _window, cx| {
                                            this.step_search_match(false, cx);
                                        }))
                                        .child(render_chevron_up_icon(t.text_secondary)),
                                )
                                .child(
                                    div()
                                        .id("toolbar-search-next-btn")
                                        .w(px(24.0))
                                        .h(px(24.0))
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .rounded(px(2.0))
                                        .cursor_pointer()
                                        .hover(|s| s.bg(t.bg_chip))
                                        .on_click(cx.listener(|this, _ev, _window, cx| {
                                            this.step_search_match(true, cx);
                                        }))
                                        .child(render_chevron_down_icon(t.text_secondary)),
                                ),
                        )
                        .when_some(elapsed_label, |left, timing| {
                            left.child(
                                div()
                                    .flex_shrink_0()
                                    .font_family(MONO_FONT)
                                    .text_size(px(12.0))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(t.text_primary)
                                    .child(timing),
                            )
                        })
                    }),
            )
            // Right group: Copy Toast + Open + Collapse All + Theme Toggle
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .flex_shrink_0()
                    .when_some(self.copy_toast.clone(), |right, toast| {
                        right.child(
                            div()
                                .px_2()
                                .py_1()
                                .rounded(px(2.0))
                                .bg(t.bg_button_primary)
                                .text_size(px(12.0))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(t.text_on_primary)
                                .child(toast),
                        )
                    })
                    .child(
                        div()
                            .id("toolbar-open-btn")
                            .h(px(34.0))
                            .px_3()
                            .flex()
                            .items_center()
                            .gap(px(6.0))
                            .rounded(px(4.0))
                            .cursor_pointer()
                            .bg(t.bg_surface)
                            .border_1()
                            .border_color(t.border_default)
                            .hover(|s| s.bg(t.bg_button_hover).border_color(t.border_strong))
                            .text_size(px(13.0))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(t.text_primary)
                            .on_click(cx.listener(|this, _ev, window, cx| {
                                this.prompt_open_file(window, cx);
                            }))
                            .child(render_file_icon(t.text_primary))
                            .child(if self.picker_pending {
                                "Opening…"
                            } else {
                                "Open"
                            }),
                    )
                    .child(
                        div()
                            .id("toolbar-collapse-btn")
                            .h(px(34.0))
                            .px_3()
                            .flex()
                            .items_center()
                            .gap(px(6.0))
                            .rounded(px(4.0))
                            .cursor_pointer()
                            .bg(t.bg_surface)
                            .border_1()
                            .border_color(t.border_default)
                            .hover(|s| s.bg(t.bg_button_hover).border_color(t.border_strong))
                            .text_size(px(13.0))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(t.text_primary)
                            .on_click(cx.listener(|this, _ev, _window, cx| {
                                this.collapse_all(cx);
                            }))
                            .child(render_collapse_icon(t.text_primary))
                            .child("Collapse All"),
                    )
                    .child(
                        div()
                            .id("toolbar-theme-btn")
                            .h(px(34.0))
                            .px_3()
                            .flex()
                            .items_center()
                            .gap(px(6.0))
                            .rounded(px(4.0))
                            .cursor_pointer()
                            .bg(t.bg_surface)
                            .border_1()
                            .border_color(t.border_default)
                            .hover(|s| s.bg(t.bg_button_hover).border_color(t.border_strong))
                            .text_size(px(13.0))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(t.text_primary)
                            .on_click(cx.listener(|this, _ev, _window, cx| {
                                this.toggle_theme(cx);
                            }))
                            .child(render_theme_icon(t.accent))
                            .child(t.mode.label()),
                    ),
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
            .px_4()
            .py(px(6.0))
            .bg(t.bg_toolbar)
            .border_b_1()
            .border_color(t.border_default)
            .child(
                div()
                    .text_size(px(12.0))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(t.text_secondary)
                    .child("File Path:"),
            )
            .child(
                div()
                    .id("open-path-input-box")
                    .flex_1()
                    .min_w_0()
                    .h(px(28.0))
                    .px_2()
                    .flex()
                    .items_center()
                    .rounded(px(4.0))
                    .bg(t.bg_input)
                    .border_1()
                    .border_color(t.border_focus)
                    .font_family(MONO_FONT)
                    .text_size(px(12.5))
                    .overflow_hidden()
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, _ev, window, cx| {
                            this.path_select_all = false;
                            window.focus(&this.path_focus, cx);
                            cx.notify();
                        }),
                    )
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
                                t.bg_secondary_container
                            } else {
                                t.bg_input
                            })
                            .text_color(if self.path_select_all {
                                t.text_on_secondary_container
                            } else {
                                t.text_primary
                            })
                            .child(format!("{}|", self.path_input))
                    }),
            )
            .child(
                div()
                    .id("open-path-go-btn")
                    .px(px(12.0))
                    .py(px(4.0))
                    .rounded(px(4.0))
                    .cursor_pointer()
                    .bg(t.bg_button_primary)
                    .hover(|s| s.bg(t.bg_button_primary_hover))
                    .text_size(px(12.0))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(t.text_on_primary)
                    .on_click(cx.listener(|this, _ev, window, cx| {
                        this.submit_open_path(window, cx);
                    }))
                    .child("Open"),
            )
            .child(
                div()
                    .font_family(MONO_FONT)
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
                    .bg(t.bg_surface)
                    .border_1()
                    .border_color(t.border_default)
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
            .px_4()
            .py(px(6.0))
            .bg(t.bg_toolbar)
            .border_b_1()
            .border_color(t.border_default)
            .child(
                div()
                    .text_size(px(12.0))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(t.text_secondary)
                    .child("Go to Line:"),
            )
            .child(
                div()
                    .id("jump-input-box")
                    .w(px(180.0))
                    .h(px(28.0))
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
                    .font_family(MONO_FONT)
                    .text_size(px(12.5))
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, _ev, window, cx| {
                            this.jump_select_all = false;
                            window.focus(&this.jump_focus, cx);
                            cx.notify();
                        }),
                    )
                    .child(if self.jump_input.is_empty() {
                        div()
                            .text_color(t.text_muted)
                            .child(format!("1..{}", format_count(max_lines.max(1))))
                    } else {
                        div()
                            .px(px(2.0))
                            .rounded(px(2.0))
                            .bg(if self.jump_select_all {
                                t.bg_secondary_container
                            } else {
                                t.bg_input
                            })
                            .text_color(if self.jump_select_all {
                                t.text_on_secondary_container
                            } else {
                                t.text_primary
                            })
                            .child(format!("{}|", self.jump_input))
                    }),
            )
            .child(
                div()
                    .id("jump-go-btn")
                    .px(px(12.0))
                    .py(px(4.0))
                    .rounded(px(4.0))
                    .cursor_pointer()
                    .bg(t.bg_button_primary)
                    .hover(|s| s.bg(t.bg_button_primary_hover))
                    .text_size(px(12.0))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(t.text_on_primary)
                    .on_click(cx.listener(|this, _ev, window, cx| {
                        this.submit_jump(window, cx);
                    }))
                    .child("Go"),
            )
            .when_some(self.jump_error.clone(), |bar, err| {
                bar.child(
                    div()
                        .text_size(px(12.0))
                        .text_color(t.invalid_text)
                        .child(err),
                )
            })
            .child(div().flex_1())
            .child(
                div()
                    .font_family(MONO_FONT)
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
                    .bg(t.bg_surface)
                    .border_1()
                    .border_color(t.border_default)
                    .hover(|s| s.bg(t.bg_button_hover))
                    .text_size(px(12.0))
                    .text_color(t.text_secondary)
                    .on_click(cx.listener(|this, _ev, window, cx| {
                        this.close_active_bar(window, cx);
                    }))
                    .child("×"),
            )
    }

    fn render_start_page(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let t = self.theme;
        let has_recents = !self.recent_entries.is_empty();
        let active = self.start_active_index;

        let mut column = div()
            .w_full()
            .max_w(px(512.0))
            .flex()
            .flex_col()
            .items_center()
            .gap(if has_recents { px(16.0) } else { px(24.0) })
            // Geometric Line-Art Logo Mark + Heading
            .child(
                div()
                    .flex()
                    .flex_col()
                    .items_center()
                    .gap_3()
                    .child(render_logo_mark(t))
                    .child(
                        div()
                            .font_family(MONO_FONT)
                            .text_size(px(24.0))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(t.text_primary)
                            .child("JSONL Reader"),
                    ),
            )
            // 1px hairline divider
            .child(div().w_full().h(px(1.0)).bg(t.border_strong))
            // Neovim Actions: Change Theme + Open JSONL File + Drop Hint
            .child(
                div()
                    .w_full()
                    .flex()
                    .flex_col()
                    .gap_3()
                    .child(
                        div()
                            .id("start-change-theme-row")
                            .w_full()
                            .flex()
                            .items_center()
                            .justify_between()
                            .px_3()
                            .py_2()
                            .rounded(px(4.0))
                            .cursor_pointer()
                            .bg(if active == 0 {
                                t.bg_row_selected
                            } else {
                                t.bg_elevated
                            })
                            .hover(|s| s.bg(t.bg_row_selected))
                            .on_click(cx.listener(|this, _ev, _window, cx| {
                                this.start_active_index = 0;
                                this.toggle_theme(cx);
                            }))
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap_2()
                                    .child(render_theme_icon(t.accent))
                                    .child(
                                        div()
                                            .text_size(px(14.0))
                                            .text_color(t.text_primary)
                                            .child("Change Theme"),
                                    ),
                            )
                            .child(
                                div()
                                    .font_family(MONO_FONT)
                                    .text_size(px(12.0))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(t.text_secondary)
                                    .child(t.mode.label()),
                            ),
                    )
                    .child(
                        div()
                            .id("start-open-file-row")
                            .w_full()
                            .flex()
                            .items_center()
                            .justify_between()
                            .px_3()
                            .py_2()
                            .rounded(px(4.0))
                            .cursor_pointer()
                            .bg(if active == 1 {
                                t.bg_row_selected
                            } else {
                                t.bg_elevated
                            })
                            .hover(|s| s.bg(t.bg_row_selected))
                            .on_click(cx.listener(|this, _ev, window, cx| {
                                this.start_active_index = 1;
                                this.prompt_open_file(window, cx);
                            }))
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap_2()
                                    .child(render_file_icon(t.text_primary))
                                    .child(
                                        div()
                                            .text_size(px(14.0))
                                            .text_color(t.text_primary)
                                            .child(if self.picker_pending {
                                                "Opening File Picker…"
                                            } else {
                                                "Open JSONL File"
                                            }),
                                    ),
                            ),
                    )
                    .child(
                        div()
                            .w_full()
                            .flex()
                            .items_center()
                            .px_3()
                            .py_1()
                            .font_family(MONO_FONT)
                            .text_size(px(13.0))
                            .child(
                                div()
                                    .w(px(82.0))
                                    .flex_shrink_0()
                                    .text_color(t.text_secondary)
                                    .child("drop"),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .text_color(t.text_primary)
                                    .child("<file.jsonl>"),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .text_color(t.text_primary)
                                    .child("to open"),
                            ),
                    ),
            );

        if has_recents {
            let mut list = div().w_full().flex().flex_col().gap_1();
            for (idx, entry) in self.recent_entries.iter().enumerate() {
                let nav_idx = 2 + idx;
                let is_selected = active == nav_idx;
                let path_for_click = entry.path.clone();
                let path_color = if entry.exists {
                    t.text_primary
                } else {
                    t.text_muted
                };
                let size_color = if entry.exists {
                    t.text_secondary
                } else {
                    t.text_muted
                };

                list = list.child(
                    div()
                        .id(("start-recent-row", idx))
                        .w_full()
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap_3()
                        .px_3()
                        .py_2()
                        .rounded(px(4.0))
                        .cursor_pointer()
                        .when(is_selected, |row| row.bg(t.bg_row_selected))
                        .hover(|s| s.bg(if is_selected { t.bg_row_selected } else { t.bg_row_hover }))
                        .on_click(cx.listener(move |this, _ev, window, cx| {
                            this.start_active_index = nav_idx;
                            this.open_file(path_for_click.clone(), window, cx);
                        }))
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap_3()
                                .flex_1()
                                .min_w_0()
                                .child(
                                    div()
                                        .w(px(14.0))
                                        .flex_shrink_0()
                                        .font_family(MONO_FONT)
                                        .text_size(px(12.0))
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(t.accent)
                                        .child(format!("{}", idx + 1)),
                                )
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .truncate()
                                        .font_family(MONO_FONT)
                                        .text_size(px(12.0))
                                        .text_color(path_color)
                                        .child(entry.display_path.clone()),
                                ),
                        )
                        .child(
                            div()
                                .flex_shrink_0()
                                .font_family(MONO_FONT)
                                .text_size(px(12.0))
                                .text_color(size_color)
                                .child(entry.size_label.clone()),
                        ),
                );
            }

            column = column
                .child(div().w_full().h(px(1.0)).bg(t.border_strong))
                .child(
                    div()
                        .w_full()
                        .flex()
                        .flex_col()
                        .gap_2()
                        .child(
                            div()
                                .px_2()
                                .font_family(MONO_FONT)
                                .text_size(px(12.0))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(t.text_secondary)
                                .child("Recent Files"),
                        )
                        .child(list),
                );
        }

        div()
            .flex_1()
            .min_h_0()
            .w_full()
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .px_6()
            .py_8()
            .bg(t.bg_base)
            .child(column)
    }

    fn render_status_bar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let t = self.theme;
        let doc = self.current_document(cx);

        let path_text = self
            .file_path
            .as_ref()
            .map(|p| p.display().to_string())
            .unwrap_or_default();

        let (size_text, indexing_badge) = match doc.as_ref() {
            Some(d) => {
                let prog = d.progress();
                let sz = format_bytes(d.source().len());
                let idx_str = if !prog.is_complete && !prog.cancelled && d.error().is_none() {
                    Some(format!("Indexing {:.0}%…", prog.fraction() * 100.0))
                } else {
                    None
                };
                (sz, idx_str)
            }
            None => (String::new(), None),
        };

        let (rows_text, expanded_text) = match (&self.tree_view, doc.as_ref()) {
            (Some(tv), Some(d)) => {
                let view = tv.read(cx);
                let tree = view.tree();
                let row_count = match d.detected_mode() {
                    DetectedMode::Jsonl => d.line_count(),
                    DetectedMode::SingleJson => tree.visible_count(),
                };
                let rows = if row_count == 1 {
                    "1 row".to_string()
                } else {
                    format!("{} rows", format_count(row_count))
                };
                let expanded = format!("{} expanded", format_count(tree.expanded_node_count()));
                (rows, expanded)
            }
            _ => (String::new(), String::new()),
        };

        let ram_text = process_rss_bytes().map(|rss| format!("{} RAM", format_bytes(rss)));

        div()
            .flex()
            .items_center()
            .justify_between()
            .gap_4()
            .px_4()
            .py(px(5.0))
            .bg(t.bg_statusline)
            .border_t_1()
            .border_color(t.border_default)
            .font_family(MONO_FONT)
            .text_size(px(12.0))
            // Left: full path + file size + live indexing badge
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_3()
                    .flex_1()
                    .min_w_0()
                    .child(
                        div()
                            .id("status-file-path")
                            .truncate()
                            .cursor_pointer()
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(t.text_primary)
                            .on_click(cx.listener(|this, _ev, window, cx| {
                                this.toggle_path_bar(window, cx);
                            }))
                            .child(path_text),
                    )
                    .child(
                        div()
                            .flex_shrink_0()
                            .text_color(t.text_secondary)
                            .child(size_text),
                    )
                    .when_some(indexing_badge, |left, status| {
                        left.child(
                            div()
                                .flex_shrink_0()
                                .px(px(6.0))
                                .py(px(1.0))
                                .rounded(px(2.0))
                                .bg(t.bg_secondary_container)
                                .text_size(px(11.0))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(t.text_on_secondary_container)
                                .child(status),
                        )
                    }),
            )
            // Right: rows + expanded + live RAM
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_4()
                    .flex_shrink_0()
                    .child(
                        div()
                            .id("status-row-count")
                            .cursor_pointer()
                            .text_color(t.text_secondary)
                            .hover(|s| s.text_color(t.text_primary))
                            .on_click(cx.listener(|this, _ev, window, cx| {
                                this.toggle_jump_bar(window, cx);
                            }))
                            .child(rows_text),
                    )
                    .child(
                        div()
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(t.text_primary)
                            .child(expanded_text),
                    )
                    .when_some(ram_text, |right, ram| {
                        right.child(div().text_color(t.text_secondary).child(ram))
                    }),
            )
    }
}

impl Focusable for SparrowJsonlApp {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for SparrowJsonlApp {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = self.theme;
        let has_file = self.tree_view.is_some();

        let banner_error = self.open_error.clone().or_else(|| {
            self.current_document(cx)
                .and_then(|d| d.error().map(|e| format!("Indexing error: {e}")))
        });

        div()
            .id("sparrow-jsonl-root")
            .track_focus(&self.focus_handle)
            .on_key_down(cx.listener(Self::handle_root_key_down))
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
            .on_action(cx.listener(|this, _: &FocusSearch, window, cx| {
                this.focus_search(window, cx);
            }))
            .on_action(cx.listener(|this, _: &ToggleJump, window, cx| {
                this.toggle_jump_bar(window, cx);
            }))
            .on_action(cx.listener(|this, _: &CollapseAll, _window, cx| {
                this.collapse_all(cx);
            }))
            .when(has_file, |root| {
                root.child(self.render_reader_toolbar(window, cx))
            })
            .when_some(banner_error, |root, err| {
                root.child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap_2()
                        .px_4()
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
            .when(has_file && self.active_bar == ActiveBar::Jump, |root| {
                root.child(self.render_jump_bar(cx))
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
                None => self.render_start_page(cx).into_any_element(),
            })
            .when(has_file, |root| root.child(self.render_status_bar(cx)))
    }
}

/// Renders the 64×64 geometric line-art JLine logo mark matching the 6 Stitch SVG paths.
fn render_logo_mark(t: Theme) -> impl IntoElement {
    let primary = t.logo_primary;
    let mid = t.logo_mid;
    let accent = t.logo_accent;

    canvas(
        |_bounds, _window, _cx| (),
        move |bounds, (), window, _cx| {
            let ox = bounds.origin.x;
            let oy = bounds.origin.y;
            let sx = f32::from(bounds.size.width) / 64.0;
            let sy = f32::from(bounds.size.height) / 64.0;
            let p = |x: f32, y: f32| point(ox + px(x * sx), oy + px(y * sy));

            // Two vertical bars (M18 8V56, M24 8V56)
            let mut pb_primary = PathBuilder::stroke(px(1.75));
            pb_primary.move_to(p(18.0, 8.0));
            pb_primary.line_to(p(18.0, 56.0));
            pb_primary.move_to(p(24.0, 8.0));
            pb_primary.line_to(p(24.0, 56.0));
            if let Ok(path) = pb_primary.build() {
                window.paint_path(path, primary);
            }

            // Two concentric right-facing semicircular D-arcs
            // M27 8H35A12 12 0 0 1 35 32H27
            // M27 14H35A6 6 0 0 1 35 26H27
            let mut pb_mid = PathBuilder::stroke(px(1.75));
            pb_mid.move_to(p(27.0, 8.0));
            pb_mid.line_to(p(35.0, 8.0));
            pb_mid.arc_to(
                point(px(12.0 * sx), px(12.0 * sy)),
                px(0.0),
                false,
                true,
                p(35.0, 32.0),
            );
            pb_mid.line_to(p(27.0, 32.0));

            pb_mid.move_to(p(27.0, 14.0));
            pb_mid.line_to(p(35.0, 14.0));
            pb_mid.arc_to(
                point(px(6.0 * sx), px(6.0 * sy)),
                px(0.0),
                false,
                true,
                p(35.0, 26.0),
            );
            pb_mid.line_to(p(27.0, 26.0));
            if let Ok(path) = pb_mid.build() {
                window.paint_path(path, mid);
            }

            // Two emerald diagonal legs (M29 35L41 56, M35 35L47 56)
            let mut pb_accent = PathBuilder::stroke(px(1.75));
            pb_accent.move_to(p(29.0, 35.0));
            pb_accent.line_to(p(41.0, 56.0));
            pb_accent.move_to(p(35.0, 35.0));
            pb_accent.line_to(p(47.0, 56.0));
            if let Ok(path) = pb_accent.build() {
                window.paint_path(path, accent);
            }
        },
    )
    .w(px(64.0))
    .h(px(64.0))
    .flex_shrink_0()
}

/// Crisp 16×16 geometric theme/palette glyph in `color`.
fn render_theme_icon(color: Rgba) -> impl IntoElement {
    canvas(
        |_bounds, _window, _cx| (),
        move |bounds, (), window, _cx| {
            let ox = bounds.origin.x;
            let oy = bounds.origin.y;
            let p = |x: f32, y: f32| point(ox + px(x), oy + px(y));

            // Outer ring
            let mut ring = PathBuilder::stroke(px(1.5));
            ring.move_to(p(8.0, 2.0));
            ring.arc_to(point(px(6.0), px(6.0)), px(0.0), false, true, p(8.0, 14.0));
            ring.arc_to(point(px(6.0), px(6.0)), px(0.0), false, true, p(8.0, 2.0));
            if let Ok(path) = ring.build() {
                window.paint_path(path, color);
            }

            // Filled right half-circle for contrast polarity cue
            let mut half = PathBuilder::fill();
            half.move_to(p(8.0, 2.5));
            half.arc_to(point(px(5.5), px(5.5)), px(0.0), false, true, p(8.0, 13.5));
            half.close();
            if let Ok(path) = half.build() {
                window.paint_path(path, color);
            }
        },
    )
    .w(px(16.0))
    .h(px(16.0))
    .flex_shrink_0()
}

/// Crisp 16×16 document outline icon in `color`.
fn render_file_icon(color: Rgba) -> impl IntoElement {
    canvas(
        |_bounds, _window, _cx| (),
        move |bounds, (), window, _cx| {
            let ox = bounds.origin.x;
            let oy = bounds.origin.y;
            let p = |x: f32, y: f32| point(ox + px(x), oy + px(y));

            let mut pb = PathBuilder::stroke(px(1.4));
            // Document body with folded top-right corner
            pb.move_to(p(3.5, 2.0));
            pb.line_to(p(9.5, 2.0));
            pb.line_to(p(12.5, 5.0));
            pb.line_to(p(12.5, 14.0));
            pb.line_to(p(3.5, 14.0));
            pb.close();

            // Corner fold
            pb.move_to(p(9.5, 2.0));
            pb.line_to(p(9.5, 5.0));
            pb.line_to(p(12.5, 5.0));

            // Two text lines
            pb.move_to(p(5.5, 8.0));
            pb.line_to(p(10.5, 8.0));
            pb.move_to(p(5.5, 10.75));
            pb.line_to(p(9.0, 10.75));

            if let Ok(path) = pb.build() {
                window.paint_path(path, color);
            }
        },
    )
    .w(px(16.0))
    .h(px(16.0))
    .flex_shrink_0()
}

/// Crisp 16×16 magnifier search icon in `color`.
fn render_search_icon(color: Rgba) -> impl IntoElement {
    canvas(
        |_bounds, _window, _cx| (),
        move |bounds, (), window, _cx| {
            let ox = bounds.origin.x;
            let oy = bounds.origin.y;
            let p = |x: f32, y: f32| point(ox + px(x), oy + px(y));

            let mut pb = PathBuilder::stroke(px(1.5));
            pb.move_to(p(7.0, 2.5));
            pb.arc_to(point(px(4.5), px(4.5)), px(0.0), false, true, p(7.0, 11.5));
            pb.arc_to(point(px(4.5), px(4.5)), px(0.0), false, true, p(7.0, 2.5));
            pb.move_to(p(10.3, 10.3));
            pb.line_to(p(13.8, 13.8));

            if let Ok(path) = pb.build() {
                window.paint_path(path, color);
            }
        },
    )
    .w(px(16.0))
    .h(px(16.0))
    .flex_shrink_0()
}

/// Crisp 16×16 unfold-less / collapse-all icon in `color`.
fn render_collapse_icon(color: Rgba) -> impl IntoElement {
    canvas(
        |_bounds, _window, _cx| (),
        move |bounds, (), window, _cx| {
            let ox = bounds.origin.x;
            let oy = bounds.origin.y;
            let p = |x: f32, y: f32| point(ox + px(x), oy + px(y));

            let mut pb = PathBuilder::stroke(px(1.5));
            pb.move_to(p(4.5, 3.5));
            pb.line_to(p(8.0, 6.75));
            pb.line_to(p(11.5, 3.5));

            pb.move_to(p(4.5, 12.5));
            pb.line_to(p(8.0, 9.25));
            pb.line_to(p(11.5, 12.5));

            if let Ok(path) = pb.build() {
                window.paint_path(path, color);
            }
        },
    )
    .w(px(16.0))
    .h(px(16.0))
    .flex_shrink_0()
}

/// Crisp 14×14 upward chevron icon for Previous match.
fn render_chevron_up_icon(color: Rgba) -> impl IntoElement {
    canvas(
        |_bounds, _window, _cx| (),
        move |bounds, (), window, _cx| {
            let ox = bounds.origin.x;
            let oy = bounds.origin.y;
            let p = |x: f32, y: f32| point(ox + px(x), oy + px(y));

            let mut pb = PathBuilder::stroke(px(1.5));
            pb.move_to(p(3.5, 8.75));
            pb.line_to(p(7.0, 5.25));
            pb.line_to(p(10.5, 8.75));

            if let Ok(path) = pb.build() {
                window.paint_path(path, color);
            }
        },
    )
    .w(px(14.0))
    .h(px(14.0))
    .flex_shrink_0()
}

/// Crisp 14×14 downward chevron icon for Next match.
fn render_chevron_down_icon(color: Rgba) -> impl IntoElement {
    canvas(
        |_bounds, _window, _cx| (),
        move |bounds, (), window, _cx| {
            let ox = bounds.origin.x;
            let oy = bounds.origin.y;
            let p = |x: f32, y: f32| point(ox + px(x), oy + px(y));

            let mut pb = PathBuilder::stroke(px(1.5));
            pb.move_to(p(3.5, 5.25));
            pb.line_to(p(7.0, 8.75));
            pb.line_to(p(10.5, 5.25));

            if let Ok(path) = pb.build() {
                window.paint_path(path, color);
            }
        },
    )
    .w(px(14.0))
    .h(px(14.0))
    .flex_shrink_0()
}

fn main() {
    let initial_path = std::env::args_os().nth(1).map(PathBuf::from);
    let persisted = PersistedState::load();

    gpui_platform::application()
        .with_quit_mode(QuitMode::LastWindowClosed)
        .run(move |cx: &mut App| {
            cx.set_global(ThemeGlobal(persisted.theme));

            cx.on_action(|_: &Quit, cx| cx.quit());
            cx.bind_keys([
                KeyBinding::new("ctrl-q", Quit, None),
                KeyBinding::new("cmd-q", Quit, None),
                KeyBinding::new("ctrl-o", OpenFile, None),
                KeyBinding::new("cmd-o", OpenFile, None),
                KeyBinding::new("ctrl-l", OpenPath, None),
                KeyBinding::new("cmd-l", OpenPath, None),
                KeyBinding::new("ctrl-f", FocusSearch, None),
                KeyBinding::new("cmd-f", FocusSearch, None),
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
                        title: Some(SharedString::from("JSONL Reader")),
                        ..Default::default()
                    }),
                    window_min_size: Some(size(px(640.0), px(420.0))),
                    ..Default::default()
                },
                |window, cx| cx.new(|cx| SparrowJsonlApp::new(initial_path, persisted, window, cx)),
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

    #[test]
    fn persisted_state_round_trip_and_fallbacks() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("sparrow").join("jsonl_reader.json");

        // Missing file falls back cleanly to Light + empty recents.
        assert_eq!(PersistedState::load_from(&path), PersistedState::default());

        let state = PersistedState {
            theme: ThemeMode::Dark,
            recent_files: vec![
                PathBuf::from("/data/orders.jsonl"),
                PathBuf::from("/data/events.jsonl"),
            ],
        };
        state.save_to(&path).expect("save persisted state");

        let loaded = PersistedState::load_from(&path);
        assert_eq!(loaded, state);

        // Corrupt JSON falls back cleanly without panicking.
        fs::write(&path, "{ not valid json").expect("write corrupt json");
        assert_eq!(PersistedState::load_from(&path), PersistedState::default());
    }

    #[test]
    fn record_recent_file_deduplicates_and_caps_at_max() {
        let mut state = PersistedState::default();
        for i in 0..10 {
            state.record_recent_file(PathBuf::from(format!("/tmp/file_{i}.jsonl")));
        }

        assert_eq!(state.recent_files.len(), MAX_RECENT_FILES);
        assert_eq!(state.recent_files[0], PathBuf::from("/tmp/file_9.jsonl"));
        assert_eq!(
            state.recent_files[MAX_RECENT_FILES - 1],
            PathBuf::from("/tmp/file_2.jsonl")
        );

        // Re-recording an existing entry moves it to front without duplicating.
        state.record_recent_file(PathBuf::from("/tmp/file_5.jsonl"));
        assert_eq!(state.recent_files.len(), MAX_RECENT_FILES);
        assert_eq!(state.recent_files[0], PathBuf::from("/tmp/file_5.jsonl"));
        assert_eq!(state.recent_files[1], PathBuf::from("/tmp/file_9.jsonl"));
        assert_eq!(
            state
                .recent_files
                .iter()
                .filter(|p| *p == &PathBuf::from("/tmp/file_5.jsonl"))
                .count(),
            1
        );
    }

    #[test]
    fn step_start_index_wraps_in_both_directions() {
        assert_eq!(step_start_index(0, 1, 4), 1);
        assert_eq!(step_start_index(3, 1, 4), 0);
        assert_eq!(step_start_index(0, -1, 4), 3);
        assert_eq!(step_start_index(2, -1, 4), 1);
        assert_eq!(step_start_index(0, 1, 0), 0);
    }
}
