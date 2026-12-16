//! Dark-mode developer palette, layout constants, and formatting helpers for Sparrow's GPUI views.

use gpui::{rgb, Rgba};

use crate::json::{ChildKey, DetectedMode, NodeKind};

/// Fixed single-line row height in pixels for the virtualized JSON tree.
pub const ROW_HEIGHT: f32 = 26.0;

/// Horizontal indentation per tree depth level in pixels.
pub const INDENT_PX: f32 = 18.0;

/// Default inline character budget for scalar/string previews in tree rows.
pub const DEFAULT_PREVIEW_CHARS: usize = 120;

/// Default inline character budget for collapsed container summaries.
pub const DEFAULT_SUMMARY_CHARS: usize = 96;

/// Width of the left line-number gutter in pixels.
pub const LINE_GUTTER_WIDTH: f32 = 64.0;

/// Monospace font family used throughout the JSON viewer and floating preview windows.
pub const MONO_FONT: &str = "monospace";

/// Maximum bytes copied to the OS clipboard in a single Copy action (16 MiB safety cap).
pub const MAX_COPY_BYTES: usize = 16 * 1024 * 1024;

/// Additional chunk size for the "+64 KB" button in the preview window.
pub const LOAD_STEP_SMALL_BYTES: usize = 64 * 1024;

/// Additional chunk size for the "+256 KB" button in the preview window.
pub const LOAD_STEP_LARGE_BYTES: usize = 256 * 1024;

/// Color palette for the GPUI JSON viewer (high-contrast dark developer theme).
#[derive(Debug, Clone, Copy)]
pub struct Theme {
    pub bg_base: Rgba,
    pub bg_surface: Rgba,
    pub bg_elevated: Rgba,
    pub bg_toolbar: Rgba,
    pub bg_row_alt: Rgba,
    pub bg_row_hover: Rgba,
    pub bg_row_selected: Rgba,
    pub bg_input: Rgba,
    pub bg_button: Rgba,
    pub bg_button_hover: Rgba,
    pub bg_button_accent: Rgba,
    pub bg_button_accent_hover: Rgba,
    pub bg_badge: Rgba,
    pub bg_invalid_badge: Rgba,
    pub bg_invalid_row: Rgba,
    pub bg_drop_overlay: Rgba,

    pub border_subtle: Rgba,
    pub border_default: Rgba,
    pub border_focus: Rgba,
    pub border_invalid: Rgba,

    pub text_primary: Rgba,
    pub text_secondary: Rgba,
    pub text_muted: Rgba,
    pub line_number: Rgba,
    pub key_color: Rgba,
    pub index_color: Rgba,
    pub container_badge: Rgba,
    pub container_summary: Rgba,
    pub string_color: Rgba,
    pub number_color: Rgba,
    pub bool_color: Rgba,
    pub null_color: Rgba,
    pub invalid_text: Rgba,
    pub accent: Rgba,
    pub success: Rgba,
    pub warning: Rgba,
}

impl Theme {
    /// Default high-contrast dark theme.
    pub fn dark() -> Self {
        Self {
            bg_base: rgb(0x11131a),
            bg_surface: rgb(0x171a24),
            bg_elevated: rgb(0x1e2230),
            bg_toolbar: rgb(0x151822),
            bg_row_alt: rgb(0x141720),
            bg_row_hover: rgb(0x212636),
            bg_row_selected: rgb(0x26334d),
            bg_input: rgb(0x0d0f15),
            bg_button: rgb(0x252a3a),
            bg_button_hover: rgb(0x31384d),
            bg_button_accent: rgb(0x2d4f8a),
            bg_button_accent_hover: rgb(0x3a64ad),
            bg_badge: rgb(0x232838),
            bg_invalid_badge: rgb(0x4a1d24),
            bg_invalid_row: rgb(0x1f1419),
            bg_drop_overlay: rgb(0x1d2b45),

            border_subtle: rgb(0x232736),
            border_default: rgb(0x31374a),
            border_focus: rgb(0x61afef),
            border_invalid: rgb(0xe06c75),

            text_primary: rgb(0xe4e8f5),
            text_secondary: rgb(0xaab3cc),
            text_muted: rgb(0x6d7691),
            line_number: rgb(0x5d6782),
            key_color: rgb(0x7dcfff),
            index_color: rgb(0xbb9af7),
            container_badge: rgb(0xe0af68),
            container_summary: rgb(0x7c86a4),
            string_color: rgb(0x9ece6a),
            number_color: rgb(0xff9e64),
            bool_color: rgb(0xbb9af7),
            null_color: rgb(0x7f88a6),
            invalid_text: rgb(0xf7768e),
            accent: rgb(0x7aa2f7),
            success: rgb(0x73daca),
            warning: rgb(0xe0af68),
        }
    }
}

impl Default for Theme {
    fn default() -> Self {
        Self::dark()
    }
}

/// Visual tone for rendering a JSON scalar value (`true`/`false`, `null`, numbers).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScalarTone {
    Boolean,
    Null,
    Number,
    Other,
}

/// Classifies a trimmed JSON scalar preview string for syntax highlighting.
pub fn classify_scalar_tone(text: &str) -> ScalarTone {
    let trimmed = text.trim();
    if trimmed == "true" || trimmed == "false" {
        ScalarTone::Boolean
    } else if trimmed == "null" {
        ScalarTone::Null
    } else if trimmed
        .as_bytes()
        .first()
        .is_some_and(|b| b.is_ascii_digit() || *b == b'-')
    {
        ScalarTone::Number
    } else {
        ScalarTone::Other
    }
}

/// Formats a byte count into a compact human-readable string (`B`, `KB`, `MB`, `GB`).
pub fn format_bytes(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = 1024.0 * 1024.0;
    const GB: f64 = 1024.0 * 1024.0 * 1024.0;

    let b = bytes as f64;
    if bytes < 1024 {
        format!("{bytes} B")
    } else if b < MB {
        format!("{:.1} KB", b / KB)
    } else if b < GB {
        format!("{:.1} MB", b / MB)
    } else {
        format!("{:.2} GB", b / GB)
    }
}

/// Formats an unsigned integer with comma thousands separators (e.g., `12,345`).
pub fn format_count(n: usize) -> String {
    let digits = n.to_string();
    let len = digits.len();
    if len <= 3 {
        return digits;
    }
    let mut out = String::with_capacity(len + len / 3);
    for (i, ch) in digits.chars().enumerate() {
        if i > 0 && (len - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

/// Formats a display path for a node inside a JSONL or single-JSON document.
///
/// Examples:
/// - JSONL root line 0 -> `"Line 1"`
/// - JSONL line 11, `[Key("messages"), Index(0), Key("content")]` -> `"Line 12 · messages[0].content"`
/// - SingleJson root -> `"root"`
/// - SingleJson with `[Key("data"), Index(2)]` -> `"root.data[2]"`
pub fn format_node_path(root_line: usize, mode: DetectedMode, path: &[ChildKey]) -> String {
    let mut out = match mode {
        DetectedMode::Jsonl => format!("Line {}", root_line + 1),
        DetectedMode::SingleJson => "root".to_string(),
    };

    if path.is_empty() {
        return out;
    }

    let mut first = true;
    for segment in path {
        match segment {
            ChildKey::Key { name, .. } => {
                if first {
                    match mode {
                        DetectedMode::Jsonl => out.push_str(" · "),
                        DetectedMode::SingleJson => out.push('.'),
                    }
                } else {
                    out.push('.');
                }
                if is_simple_identifier(name) {
                    out.push_str(name);
                } else {
                    out.push('"');
                    for ch in name.chars() {
                        match ch {
                            '"' => out.push_str("\\\""),
                            '\\' => out.push_str("\\\\"),
                            '\n' => out.push_str("\\n"),
                            '\r' => out.push_str("\\r"),
                            '\t' => out.push_str("\\t"),
                            _ => out.push(ch),
                        }
                    }
                    out.push('"');
                }
            }
            ChildKey::Index(idx) => {
                if first && mode == DetectedMode::Jsonl {
                    out.push_str(" · ");
                }
                out.push('[');
                out.push_str(&idx.to_string());
                out.push(']');
            }
        }
        first = false;
    }

    out
}

fn is_simple_identifier(s: &str) -> bool {
    !s.is_empty()
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// Formats a floating preview window title showing node path and byte size.
pub fn format_preview_window_title(path: &str, total_bytes: u64) -> String {
    let trimmed = path.trim();
    let label = if trimmed.is_empty() { "Value" } else { trimmed };
    let truncated_label = if label.chars().count() > 72 {
        let mut s: String = label.chars().take(71).collect();
        s.push('…');
        s
    } else {
        label.to_string()
    };
    format!("{truncated_label} ({})", format_bytes(total_bytes))
}

/// Short human-readable tag for a [`NodeKind`].
pub fn node_kind_label(kind: NodeKind) -> &'static str {
    match kind {
        NodeKind::Object => "Object",
        NodeKind::Array => "Array",
        NodeKind::String => "String",
        NodeKind::Scalar => "Scalar",
        NodeKind::Invalid => "Invalid",
    }
}

/// Parses a 1-based line number from user input (such as the `Ctrl+G` jump bar)
/// and converts it to a valid 0-based line index within `0..line_count`.
///
/// Returns `Err` with a concise message if the input is empty, non-numeric,
/// zero, or out of range (or if the document has 0 lines).
pub fn parse_line_number(input: &str, line_count: usize) -> Result<usize, String> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Err("Enter a line number".to_string());
    }
    if line_count == 0 {
        return Err("Document is empty".to_string());
    }
    let parsed: usize = trimmed
        .parse()
        .map_err(|_| "Line number must be a positive integer".to_string())?;
    if parsed == 0 {
        return Err("Line numbers start at 1".to_string());
    }
    if parsed > line_count {
        return Err(format!("Line {parsed} exceeds {} lines", format_count(line_count)));
    }
    Ok(parsed - 1)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::json::ByteSpan;

    #[test]
    fn formats_byte_sizes_human_readably() {
        assert_eq!(format_bytes(0), "0 B");
        assert_eq!(format_bytes(512), "512 B");
        assert_eq!(format_bytes(1023), "1023 B");
        assert_eq!(format_bytes(1024), "1.0 KB");
        assert_eq!(format_bytes(14_540), "14.2 KB");
        assert_eq!(format_bytes(2_202_009), "2.1 MB");
        assert_eq!(format_bytes(1_610_612_736), "1.50 GB");
    }

    #[test]
    fn formats_counts_with_thousands_separators() {
        assert_eq!(format_count(0), "0");
        assert_eq!(format_count(999), "999");
        assert_eq!(format_count(1_000), "1,000");
        assert_eq!(format_count(12_345), "12,345");
        assert_eq!(format_count(1_234_567), "1,234,567");
    }

    #[test]
    fn formats_jsonl_and_single_json_node_paths() {
        assert_eq!(format_node_path(0, DetectedMode::Jsonl, &[]), "Line 1");
        assert_eq!(format_node_path(0, DetectedMode::SingleJson, &[]), "root");

        let path = vec![
            ChildKey::Key {
                span: ByteSpan::new(0, 0),
                name: "messages".to_string(),
            },
            ChildKey::Index(0),
            ChildKey::Key {
                span: ByteSpan::new(0, 0),
                name: "content".to_string(),
            },
        ];
        assert_eq!(
            format_node_path(11, DetectedMode::Jsonl, &path),
            "Line 12 · messages[0].content"
        );
        assert_eq!(
            format_node_path(0, DetectedMode::SingleJson, &path),
            "root.messages[0].content"
        );

        let special = vec![ChildKey::Key {
            span: ByteSpan::new(0, 0),
            name: "a.b c".to_string(),
        }];
        assert_eq!(
            format_node_path(2, DetectedMode::Jsonl, &special),
            "Line 3 · \"a.b c\""
        );
    }

    #[test]
    fn formats_preview_window_title_and_truncates_long_paths() {
        assert_eq!(
            format_preview_window_title("Line 4 · payload", 2048),
            "Line 4 · payload (2.0 KB)"
        );
        assert_eq!(format_preview_window_title("   ", 10), "Value (10 B)");

        let long_path = "a".repeat(100);
        let title = format_preview_window_title(&long_path, 512);
        assert!(title.ends_with("… (512 B)"));
        assert!(title.chars().count() < 90);
    }

    #[test]
    fn parses_jump_to_line_numbers() {
        assert_eq!(parse_line_number("1", 10), Ok(0));
        assert_eq!(parse_line_number("  10 ", 10), Ok(9));
        assert!(parse_line_number("", 10).is_err());
        assert!(parse_line_number("0", 10).is_err());
        assert!(parse_line_number("11", 10).is_err());
        assert!(parse_line_number("-3", 10).is_err());
        assert!(parse_line_number("abc", 10).is_err());
        assert!(parse_line_number("1", 0).is_err());
    }

    #[test]
    fn classifies_scalar_tones() {
        assert_eq!(classify_scalar_tone("true"), ScalarTone::Boolean);
        assert_eq!(classify_scalar_tone("false"), ScalarTone::Boolean);
        assert_eq!(classify_scalar_tone("null"), ScalarTone::Null);
        assert_eq!(classify_scalar_tone("42"), ScalarTone::Number);
        assert_eq!(classify_scalar_tone("-3.14e-2"), ScalarTone::Number);
        assert_eq!(classify_scalar_tone("NaN"), ScalarTone::Other);
    }
}
