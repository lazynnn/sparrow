//! JLine minimalist technical design system (`Light` default + `Dark` mode),
//! layout constants, and formatting helpers for Sparrow's GPUI views.

use std::path::Path;
use std::time::Duration;

use gpui::{rgb, App, Global, Rgba};
use serde::{Deserialize, Serialize};

use crate::json::{ChildKey, DetectedMode, NodeKind};

/// Fixed single-line row height in pixels for the virtualized JSON tree.
pub const ROW_HEIGHT: f32 = 30.0;

/// Horizontal indentation per tree depth level in pixels.
pub const INDENT_PX: f32 = 20.0;

/// Default inline character budget for scalar/string previews in tree rows.
pub const DEFAULT_PREVIEW_CHARS: usize = 210;

/// Default inline character budget for collapsed container summaries.
pub const DEFAULT_SUMMARY_CHARS: usize = 180;

/// Width of the left root gutter (line number + chevron + byte offset) in pixels.
pub const LINE_GUTTER_WIDTH: f32 = 124.0;

/// Monospace font family used throughout the JSON viewer and floating preview windows.
pub const MONO_FONT: &str = "monospace";

/// Maximum bytes copied to the OS clipboard in a single Copy action (16 MiB safety cap).
pub const MAX_COPY_BYTES: usize = 16 * 1024 * 1024;

/// Additional chunk size for the "+64 KB" button in the preview window.
pub const LOAD_STEP_SMALL_BYTES: usize = 64 * 1024;

/// Additional chunk size for the "+256 KB" button in the preview window.
pub const LOAD_STEP_LARGE_BYTES: usize = 256 * 1024;

/// Active JLine theme polarity (daylight-first `Light` default, plus `Dark`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ThemeMode {
    #[default]
    Light,
    Dark,
}

impl ThemeMode {
    /// Returns the opposite polarity.
    pub fn toggled(self) -> Self {
        match self {
            ThemeMode::Light => ThemeMode::Dark,
            ThemeMode::Dark => ThemeMode::Light,
        }
    }

    /// Human-readable label shown in the Start Page and toolbar theme toggle.
    pub fn label(self) -> &'static str {
        match self {
            ThemeMode::Light => "Light",
            ThemeMode::Dark => "Dark",
        }
    }
}

/// Process-wide GPUI global holding the active [`ThemeMode`], so toggling the
/// theme updates the main window, tree, and every open floating preview window.
#[derive(Debug, Clone, Copy, Default)]
pub struct ThemeGlobal(pub ThemeMode);

impl Global for ThemeGlobal {}

/// Reads the current [`ThemeMode`] from GPUI globals, defaulting to `Light`.
pub fn current_theme_mode(cx: &App) -> ThemeMode {
    cx.try_global::<ThemeGlobal>()
        .map(|g| g.0)
        .unwrap_or(ThemeMode::Light)
}

/// JLine color palette (`Minimalist Technical Utilitarianism`: pure neutral
/// Zinc surfaces, high-contrast monochrome primary controls, Emerald signal
/// accents, and Amber warnings).
#[derive(Debug, Clone, Copy)]
pub struct Theme {
    pub mode: ThemeMode,

    // Surface progression
    pub bg_base: Rgba,        // surface / background (#FAFAFA / #09090B)
    pub bg_surface: Rgba,     // surface-container-lowest (#FFFFFF / #09090B) — tree & modal body
    pub bg_elevated: Rgba,    // surface-container-low (#F4F4F5 / #111113) — toolbar, secondary bars
    pub bg_toolbar: Rgba,     // surface-container-low (#F4F4F5 / #111113)
    pub bg_statusline: Rgba,  // surface-container (#E4E4E7 / #18181B) — bottom Vim statusline
    pub bg_row_alt: Rgba,     // subtle expanded children tint
    pub bg_row_hover: Rgba,   // surface-container-low / high hover
    pub bg_row_selected: Rgba, // surface-variant (#F4F4F5 / #27272A)
    pub bg_input: Rgba,       // surface-container-lowest (#FFFFFF / #09090B)
    pub bg_chip: Rgba,        // surface-container (#E4E4E7 / #18181B)

    // Buttons
    pub bg_button: Rgba,
    pub bg_button_hover: Rgba,
    pub bg_button_primary: Rgba,       // primary (#18181B / #FAFAFA)
    pub bg_button_primary_hover: Rgba, // primary-container (#27272A / #E4E4E7)
    pub bg_button_accent: Rgba,        // alias for primary/accent button
    pub bg_button_accent_hover: Rgba,
    pub bg_badge: Rgba,                // alias for bg_chip
    pub text_on_primary: Rgba,         // on-primary (#FAFAFA / #09090B)

    // Semantic containers
    pub bg_secondary_container: Rgba,   // emerald pill bg (#D1FAE5 / #064E3B)
    pub text_on_secondary_container: Rgba, // (#065F46 / #A7F3D0)
    pub bg_tertiary_container: Rgba,    // amber pill bg (#FEF3C7 / #78350F)
    pub text_on_tertiary_container: Rgba, // (#92400E / #FDE68A)
    pub bg_invalid_badge: Rgba,         // error-container (#FEE2E2 / #7F1D1D)
    pub bg_invalid_row: Rgba,           // subtle error tint
    pub bg_drop_overlay: Rgba,          // drag-and-drop highlight

    // Borders
    pub border_subtle: Rgba,  // outline-variant (#E4E4E7 / #27272A)
    pub border_default: Rgba, // outline-variant (#E4E4E7 / #27272A)
    pub border_strong: Rgba,  // outline (#71717A / #71717A)
    pub border_focus: Rgba,   // primary (#18181B / #FAFAFA)
    pub border_invalid: Rgba, // error (#DC2626 / #F87171)

    // Text & JSON syntax tokens
    pub text_primary: Rgba,      // on-surface (#09090B / #FAFAFA)
    pub text_secondary: Rgba,    // on-surface-variant (#52525B / #A1A1AA)
    pub text_muted: Rgba,        // outline (#71717A / #71717A)
    pub line_number: Rgba,       // on-surface-variant
    pub key_color: Rgba,         // primary (#18181B / #FAFAFA)
    pub index_color: Rgba,       // secondary (#065F46 / #34D399)
    pub container_badge: Rgba,   // on-surface-variant
    pub container_summary: Rgba, // on-surface-variant
    pub string_color: Rgba,      // secondary (#065F46 / #34D399)
    pub number_color: Rgba,      // on-surface (#09090B / #FAFAFA)
    pub bool_color: Rgba,        // tertiary (#B45309 / #FBBF24)
    pub null_color: Rgba,        // outline (#71717A / #71717A)
    pub invalid_text: Rgba,      // error / on-error-container
    pub accent: Rgba,            // secondary emerald (#065F46 / #34D399)
    pub success: Rgba,           // (#04845D / #34D399)
    pub warning: Rgba,           // (#B45309 / #FBBF24)
    pub logo_primary: Rgba,
    pub logo_mid: Rgba,
    pub logo_accent: Rgba,
}

impl Theme {
    /// Returns the JLine palette for `mode`.
    pub fn for_mode(mode: ThemeMode) -> Self {
        match mode {
            ThemeMode::Light => Self::light(),
            ThemeMode::Dark => Self::dark(),
        }
    }

    /// JLine daylight-first Light palette (Zinc + Monochrome + Emerald).
    pub fn light() -> Self {
        Self {
            mode: ThemeMode::Light,

            bg_base: rgb(0xFAFAFA),
            bg_surface: rgb(0xFFFFFF),
            bg_elevated: rgb(0xF4F4F5),
            bg_toolbar: rgb(0xF4F4F5),
            bg_statusline: rgb(0xE4E4E7),
            bg_row_alt: rgb(0xFAFAFA),
            bg_row_hover: rgb(0xF4F4F5),
            bg_row_selected: rgb(0xEAEAEF),
            bg_input: rgb(0xFFFFFF),
            bg_chip: rgb(0xE4E4E7),

            bg_button: rgb(0xFFFFFF),
            bg_button_hover: rgb(0xF4F4F5),
            bg_button_primary: rgb(0x18181B),
            bg_button_primary_hover: rgb(0x27272A),
            bg_button_accent: rgb(0x18181B),
            bg_button_accent_hover: rgb(0x27272A),
            bg_badge: rgb(0xE4E4E7),
            text_on_primary: rgb(0xFAFAFA),

            bg_secondary_container: rgb(0xD1FAE5),
            text_on_secondary_container: rgb(0x065F46),
            bg_tertiary_container: rgb(0xFEF3C7),
            text_on_tertiary_container: rgb(0x92400E),
            bg_invalid_badge: rgb(0xFEE2E2),
            bg_invalid_row: rgb(0xFEF2F2),
            bg_drop_overlay: rgb(0xECFDF5),

            border_subtle: rgb(0xE4E4E7),
            border_default: rgb(0xE4E4E7),
            border_strong: rgb(0x71717A),
            border_focus: rgb(0x18181B),
            border_invalid: rgb(0xDC2626),

            text_primary: rgb(0x09090B),
            text_secondary: rgb(0x52525B),
            text_muted: rgb(0x71717A),
            line_number: rgb(0x52525B),
            key_color: rgb(0x18181B),
            index_color: rgb(0x065F46),
            container_badge: rgb(0x52525B),
            container_summary: rgb(0x52525B),
            string_color: rgb(0x065F46),
            number_color: rgb(0x09090B),
            bool_color: rgb(0xB45309),
            null_color: rgb(0x71717A),
            invalid_text: rgb(0x991B1B),
            accent: rgb(0x065F46),
            success: rgb(0x04845D),
            warning: rgb(0xB45309),
            logo_primary: rgb(0x18181B),
            logo_mid: rgb(0x52525B),
            logo_accent: rgb(0x059669),
        }
    }

    /// JLine Dark palette (Zinc `#09090B`/`#18181B` + `#FAFAFA` + Bright Emerald `#34D399`).
    pub fn dark() -> Self {
        Self {
            mode: ThemeMode::Dark,

            bg_base: rgb(0x09090B),
            bg_surface: rgb(0x09090B),
            bg_elevated: rgb(0x111113),
            bg_toolbar: rgb(0x111113),
            bg_statusline: rgb(0x18181B),
            bg_row_alt: rgb(0x111113),
            bg_row_hover: rgb(0x18181B),
            bg_row_selected: rgb(0x27272A),
            bg_input: rgb(0x09090B),
            bg_chip: rgb(0x18181B),

            bg_button: rgb(0x18181B),
            bg_button_hover: rgb(0x27272A),
            bg_button_primary: rgb(0xFAFAFA),
            bg_button_primary_hover: rgb(0xE4E4E7),
            bg_button_accent: rgb(0xFAFAFA),
            bg_button_accent_hover: rgb(0xE4E4E7),
            bg_badge: rgb(0x18181B),
            text_on_primary: rgb(0x09090B),

            bg_secondary_container: rgb(0x064E3B),
            text_on_secondary_container: rgb(0xA7F3D0),
            bg_tertiary_container: rgb(0x78350F),
            text_on_tertiary_container: rgb(0xFDE68A),
            bg_invalid_badge: rgb(0x7F1D1D),
            bg_invalid_row: rgb(0x251214),
            bg_drop_overlay: rgb(0x0B221B),

            border_subtle: rgb(0x27272A),
            border_default: rgb(0x27272A),
            border_strong: rgb(0x71717A),
            border_focus: rgb(0xFAFAFA),
            border_invalid: rgb(0xF87171),

            text_primary: rgb(0xFAFAFA),
            text_secondary: rgb(0xA1A1AA),
            text_muted: rgb(0x71717A),
            line_number: rgb(0xA1A1AA),
            key_color: rgb(0xFAFAFA),
            index_color: rgb(0x34D399),
            container_badge: rgb(0xA1A1AA),
            container_summary: rgb(0xA1A1AA),
            string_color: rgb(0x34D399),
            number_color: rgb(0xFAFAFA),
            bool_color: rgb(0xFBBF24),
            null_color: rgb(0x71717A),
            invalid_text: rgb(0xFECACA),
            accent: rgb(0x34D399),
            success: rgb(0x34D399),
            warning: rgb(0xFBBF24),
            logo_primary: rgb(0xFAFAFA),
            logo_mid: rgb(0xA1A1AA),
            logo_accent: rgb(0x34D399),
        }
    }
}

impl Default for Theme {
    fn default() -> Self {
        Self::light()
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
        format!("{:.2} KB", b / KB)
    } else if b < GB {
        format!("{:.1} MB", b / MB)
    } else {
        format!("{:.2} GB", b / GB)
    }
}

/// Formats a duration into a compact millisecond/second timing string (e.g. `0.12 ms`, `1.42 s`).
pub fn format_duration_ms(duration: Duration) -> String {
    let ms = duration.as_secs_f64() * 1000.0;
    if ms < 1000.0 {
        format!("{ms:.2} ms")
    } else {
        format!("{:.2} s", duration.as_secs_f64())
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

/// Replaces the current user's home directory prefix with `~` for compact display.
pub fn shorten_home_path(path: &Path) -> String {
    let home = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE"));
    if let Some(home) = home {
        let home_path = Path::new(&home);
        if let Ok(rel) = path.strip_prefix(home_path) {
            if rel.as_os_str().is_empty() {
                return "~".to_string();
            }
            return format!("~/{}", rel.display());
        }
    }
    path.display().to_string()
}

/// Best-effort private RAM (anonymous heap + stack) in bytes used by this
/// process, excluding clean read-only `mmap` file page-cache pages (`RssFile`).
pub fn process_rss_bytes() -> Option<u64> {
    #[cfg(target_os = "linux")]
    {
        if let Ok(status) = std::fs::read_to_string("/proc/self/status") {
            if let Some(anon) = parse_proc_status_rss_anon_bytes(&status) {
                return Some(anon);
            }
        }
        let statm = std::fs::read_to_string("/proc/self/statm").ok()?;
        let rss_pages: u64 = statm.split_whitespace().nth(1)?.parse().ok()?;
        Some(rss_pages.saturating_mul(4096))
    }
    #[cfg(not(target_os = "linux"))]
    {
        None
    }
}

/// Best-effort hint to the system allocator to return unused freed heap pages
/// to the OS (invokes `malloc_trim(0)` on Linux glibc; no-op on other targets).
pub fn reclaim_unused_allocator_memory() {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    {
        unsafe extern "C" {
            fn malloc_trim(pad: usize) -> std::ffi::c_int;
        }
        // SAFETY: `malloc_trim(0)` is thread-safe in glibc and takes no pointers.
        unsafe {
            let _ = malloc_trim(0);
        }
    }
}

/// Parses the `RssAnon:` field (in KiB) from Linux `/proc/self/status` into bytes.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn parse_proc_status_rss_anon_bytes(status: &str) -> Option<u64> {
    for line in status.lines() {
        if let Some(rest) = line.strip_prefix("RssAnon:") {
            let kib: u64 = rest.split_whitespace().next()?.parse().ok()?;
            return Some(kib.saturating_mul(1024));
        }
    }
    None
}

/// Formats a display path for a node inside a JSONL or single-JSON document.
pub fn format_node_path(root_line: usize, mode: DetectedMode, path: &[ChildKey]) -> String {
    let mut out = match mode {
        DetectedMode::Jsonl => format!("Line {}", format_count(root_line + 1)),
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

/// Formats the OS window titlebar string for a floating preview window.
pub fn format_preview_window_title(path: &str, total_bytes: u64) -> String {
    format!("Preview — {path} ({})", format_bytes(total_bytes))
}

/// Human-readable label for a [`NodeKind`] badge.
pub fn node_kind_label(kind: NodeKind) -> &'static str {
    match kind {
        NodeKind::Object => "Object",
        NodeKind::Array => "Array",
        NodeKind::String => "String",
        NodeKind::Scalar => "Scalar",
        NodeKind::Invalid => "Invalid",
    }
}

/// Parses a 1-based user input line number and converts it into a 0-based line index,
/// validating against `max_lines`.
pub fn parse_line_number(input: &str, max_lines: usize) -> Result<usize, String> {
    let cleaned: String = input
        .trim()
        .chars()
        .filter(|&c| c != ',' && c != '_')
        .collect();
    if cleaned.is_empty() {
        return Err("Enter a line number".to_string());
    }
    let line_1based: usize = cleaned
        .parse()
        .map_err(|_| format!("Invalid line number: `{}`", input.trim()))?;
    if line_1based == 0 {
        return Err("Line numbers start at 1".to_string());
    }
    if max_lines == 0 {
        return Err("Document has no lines".to_string());
    }
    if line_1based > max_lines {
        return Err(format!(
            "Line {} exceeds {} indexed lines",
            format_count(line_1based),
            format_count(max_lines)
        ));
    }
    Ok(line_1based - 1)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::json::ByteSpan;

    #[test]
    fn theme_mode_defaults_to_light_and_toggles() {
        assert_eq!(ThemeMode::default(), ThemeMode::Light);
        assert_eq!(ThemeMode::Light.toggled(), ThemeMode::Dark);
        assert_eq!(ThemeMode::Dark.toggled(), ThemeMode::Light);
        assert_eq!(ThemeMode::Light.label(), "Light");
        assert_eq!(ThemeMode::Dark.label(), "Dark");
    }

    #[test]
    fn format_bytes_scales_cleanly() {
        assert_eq!(format_bytes(0), "0 B");
        assert_eq!(format_bytes(512), "512 B");
        assert_eq!(format_bytes(1024), "1.00 KB");
        assert_eq!(format_bytes(1536), "1.50 KB");
        assert_eq!(format_bytes(2 * 1024 * 1024), "2.0 MB");
        assert_eq!(format_bytes(3 * 1024 * 1024 * 1024), "3.00 GB");
    }

    #[test]
    fn format_count_adds_commas() {
        assert_eq!(format_count(0), "0");
        assert_eq!(format_count(42), "42");
        assert_eq!(format_count(999), "999");
        assert_eq!(format_count(1_000), "1,000");
        assert_eq!(format_count(1_234_567), "1,234,567");
    }

    #[test]
    fn format_node_path_handles_jsonl_and_single_json() {
        let path = vec![
            ChildKey::Key {
                span: ByteSpan::new(0, 8),
                name: "messages".to_string(),
            },
            ChildKey::Index(0),
            ChildKey::Key {
                span: ByteSpan::new(0, 7),
                name: "content".to_string(),
            },
        ];

        assert_eq!(
            format_node_path(41, DetectedMode::Jsonl, &path),
            "Line 42 · messages[0].content"
        );
        assert_eq!(format_node_path(0, DetectedMode::Jsonl, &[]), "Line 1");
        assert_eq!(
            format_node_path(0, DetectedMode::SingleJson, &path),
            "root.messages[0].content"
        );
        assert_eq!(format_node_path(0, DetectedMode::SingleJson, &[]), "root");
    }

    #[test]
    fn format_node_path_quotes_special_keys() {
        let path = vec![ChildKey::Key {
            span: ByteSpan::new(0, 5),
            name: "a.b c".to_string(),
        }];
        assert_eq!(
            format_node_path(2, DetectedMode::Jsonl, &path),
            "Line 3 · \"a.b c\""
        );
    }

    #[test]
    fn format_preview_window_title_includes_path_and_size() {
        assert_eq!(
            format_preview_window_title("Line 12 · payload", 4096),
            "Preview — Line 12 · payload (4.00 KB)"
        );
    }

    #[test]
    fn parse_line_number_validates_bounds_and_commas() {
        assert_eq!(parse_line_number("1", 100), Ok(0));
        assert_eq!(parse_line_number(" 1,234 ", 5000), Ok(1233));
        assert_eq!(parse_line_number("100", 100), Ok(99));
        assert!(parse_line_number("", 100).is_err());
        assert!(parse_line_number("0", 100).is_err());
        assert!(parse_line_number("101", 100).is_err());
        assert!(parse_line_number("abc", 100).is_err());
        assert!(parse_line_number("1", 0).is_err());
    }

    #[test]
    fn classify_scalar_tone_distinguishes_primitives() {
        assert_eq!(classify_scalar_tone("true"), ScalarTone::Boolean);
        assert_eq!(classify_scalar_tone("false"), ScalarTone::Boolean);
        assert_eq!(classify_scalar_tone("null"), ScalarTone::Null);
        assert_eq!(classify_scalar_tone("42"), ScalarTone::Number);
        assert_eq!(classify_scalar_tone("-3.14e5"), ScalarTone::Number);
        assert_eq!(classify_scalar_tone("other"), ScalarTone::Other);
    }

    #[test]
    fn parse_proc_status_extracts_rss_anon_in_bytes() {
        let sample = "\
Name:\tsparrow-jsonl
VmRSS:\t 4251648 kB
RssAnon:\t   46080 kB
RssFile:\t 4205568 kB
RssShmem:\t       0 kB
";
        assert_eq!(
            parse_proc_status_rss_anon_bytes(sample),
            Some(46_080 * 1024)
        );
        assert_eq!(parse_proc_status_rss_anon_bytes("VmRSS:\t100 kB\n"), None);
    }
}
