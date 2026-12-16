//! Reusable GPUI widgets for lazy JSON/JSONL inspection and floating previews.
//!
//! * [`theme`] — high-contrast dark palette, layout constants, and formatting helpers.
//! * [`preview`] — independent OS floating preview windows with chunked loading & clipboard copy.
//! * [`json_tree`] — virtualized, level-by-level lazy JSON/JSONL tree widget ([`JsonTreeView`]).

pub mod json_tree;
pub mod preview;
pub mod theme;

pub use json_tree::{JsonTreeView, PreviewButtonStyle};
pub use preview::{open_preview_window, PreviewRequest, PreviewWindowView};
pub use theme::{
    format_bytes, format_count, format_node_path, format_preview_window_title, parse_line_number,
    Theme, DEFAULT_PREVIEW_CHARS, ROW_HEIGHT,
};
