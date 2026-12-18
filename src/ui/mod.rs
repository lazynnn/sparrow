//! Reusable GPUI widgets for lazy JSON/JSONL inspection and floating previews
//! built on the JLine minimalist technical design system (Light + Dark modes).
//!
//! * [`theme`] — JLine Light/Dark palettes, global theme state, and formatting helpers.
//! * [`preview`] — independent OS floating preview windows with chunked loading & clipboard copy.
//! * [`json_tree`] — virtualized, level-by-level lazy JSON/JSONL tree widget ([`JsonTreeView`]).

pub mod json_tree;
pub mod preview;
pub mod scrollbar;
pub mod theme;

pub use json_tree::{JsonTreeEvent, JsonTreeView, PreviewButtonStyle};
pub use preview::{open_preview_window, PreviewRequest, PreviewWindowView};
pub use scrollbar::{
    horizontal_scrollbar, vertical_scrollbar, ScrollbarAxis, ScrollbarState, SCROLLBAR_THICKNESS,
};
pub use theme::{
    current_theme_mode, format_bytes, format_count, format_duration_ms, format_node_path,
    format_preview_window_title, parse_line_number, process_rss_bytes,
    reclaim_unused_allocator_memory, shorten_home_path, Theme, ThemeGlobal, ThemeMode,
    DEFAULT_PREVIEW_CHARS, ROW_HEIGHT,
};
