//! Reusable draggable vertical and horizontal scrollbar widgets backed by a
//! GPUI [`ScrollHandle`] (works with both `div().overflow_*_scroll()` and
//! `uniform_list`'s `base_handle`).

use std::cell::Cell;
use std::rc::Rc;

use gpui::{
    canvas, div, fill, point, prelude::*, px, size, Bounds, Corners, DispatchPhase, IntoElement,
    MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, ScrollHandle,
};

use super::theme::Theme;

/// Thickness of a scrollbar track in pixels.
pub const SCROLLBAR_THICKNESS: f32 = 12.0;

/// Minimum thumb length along the scroll axis so huge multi-million-row files
/// always remain easy to grab and drag.
const MIN_THUMB_PX: f32 = 28.0;

/// Inset between the track edge and the rounded thumb pill.
const THUMB_INSET_PX: f32 = 2.0;

/// Scrollbar orientation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScrollbarAxis {
    Vertical,
    Horizontal,
}

/// Persistent pointer interaction state for one scrollbar instance.
#[derive(Clone, Default)]
pub struct ScrollbarState {
    /// Distance in pixels from the thumb start to the pointer when dragging.
    drag_grab_offset: Rc<Cell<Option<f32>>>,
    /// Whether the pointer is currently hovering the scrollbar track.
    hovered: Rc<Cell<bool>>,
}

impl ScrollbarState {
    pub fn new() -> Self {
        Self::default()
    }
}

/// Computed thumb geometry along the scroll axis (in track-local pixels).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ThumbGeometry {
    pub offset_px: f32,
    pub length_px: f32,
}

/// Computes the thumb's start offset and length along a track of `track_len`
/// pixels. Returns `None` when the content fits inside the viewport.
pub fn compute_thumb(
    viewport_len: f32,
    max_scroll: f32,
    scrolled: f32,
    track_len: f32,
) -> Option<ThumbGeometry> {
    if !max_scroll.is_finite() || max_scroll <= 0.5 || track_len <= 4.0 || viewport_len <= 0.0 {
        return None;
    }
    let content_len = viewport_len + max_scroll;
    let raw_thumb = (viewport_len / content_len) * track_len;
    let length_px = raw_thumb.clamp(MIN_THUMB_PX.min(track_len), track_len);
    let travel = (track_len - length_px).max(0.0);
    let ratio = (scrolled / max_scroll).clamp(0.0, 1.0);
    Some(ThumbGeometry {
        offset_px: ratio * travel,
        length_px,
    })
}

/// Maps a desired thumb start offset (in track-local pixels) back to a
/// non-negative scroll position in `[0.0, max_scroll]`.
pub fn scroll_for_thumb_offset(
    thumb_offset_px: f32,
    thumb_len_px: f32,
    track_len: f32,
    max_scroll: f32,
) -> f32 {
    if !max_scroll.is_finite() || max_scroll <= 0.0 {
        return 0.0;
    }
    let travel = (track_len - thumb_len_px).max(0.0);
    if travel <= 0.0 {
        return 0.0;
    }
    let ratio = (thumb_offset_px / travel).clamp(0.0, 1.0);
    ratio * max_scroll
}

/// Builds a vertical draggable scrollbar element bound to `handle`.
pub fn vertical_scrollbar(
    handle: ScrollHandle,
    state: ScrollbarState,
    theme: Theme,
) -> impl IntoElement {
    scrollbar_element(ScrollbarAxis::Vertical, handle, state, theme)
}

/// Builds a horizontal draggable scrollbar element bound to `handle`.
pub fn horizontal_scrollbar(
    handle: ScrollHandle,
    state: ScrollbarState,
    theme: Theme,
) -> impl IntoElement {
    scrollbar_element(ScrollbarAxis::Horizontal, handle, state, theme)
}

fn scrollbar_element(
    axis: ScrollbarAxis,
    handle: ScrollHandle,
    state: ScrollbarState,
    theme: Theme,
) -> impl IntoElement {
    let base = match axis {
        ScrollbarAxis::Vertical => div()
            .w(px(SCROLLBAR_THICKNESS))
            .h_full()
            .flex_shrink_0()
            .bg(theme.bg_elevated)
            .border_l_1()
            .border_color(theme.border_subtle),
        ScrollbarAxis::Horizontal => div()
            .h(px(SCROLLBAR_THICKNESS))
            .w_full()
            .flex_shrink_0()
            .bg(theme.bg_elevated)
            .border_t_1()
            .border_color(theme.border_subtle),
    };

    base.child(
        canvas(
            |bounds, _window, _cx| bounds,
            move |bounds, _, window, _cx| {
                let viewport_bounds = handle.bounds();
                let max_offset = handle.max_offset();
                let cur_offset = handle.offset();

                let (viewport_len, max_scroll, scrolled, track_origin, track_len) = match axis {
                    ScrollbarAxis::Vertical => (
                        f32::from(viewport_bounds.size.height),
                        f32::from(max_offset.y),
                        (-f32::from(cur_offset.y)).max(0.0),
                        f32::from(bounds.origin.y),
                        f32::from(bounds.size.height),
                    ),
                    ScrollbarAxis::Horizontal => (
                        f32::from(viewport_bounds.size.width),
                        f32::from(max_offset.x),
                        (-f32::from(cur_offset.x)).max(0.0),
                        f32::from(bounds.origin.x),
                        f32::from(bounds.size.width),
                    ),
                };

                let inner_len = (track_len - 2.0 * THUMB_INSET_PX).max(0.0);
                let Some(thumb) = compute_thumb(viewport_len, max_scroll, scrolled, inner_len)
                else {
                    // Content fits in viewport; ensure no stale drag remains active.
                    state.drag_grab_offset.set(None);
                    return;
                };

                let thumb_bounds = match axis {
                    ScrollbarAxis::Vertical => Bounds::new(
                        point(
                            bounds.origin.x + px(THUMB_INSET_PX),
                            bounds.origin.y + px(THUMB_INSET_PX + thumb.offset_px),
                        ),
                        size(
                            (bounds.size.width - px(2.0 * THUMB_INSET_PX)).max(px(4.0)),
                            px(thumb.length_px),
                        ),
                    ),
                    ScrollbarAxis::Horizontal => Bounds::new(
                        point(
                            bounds.origin.x + px(THUMB_INSET_PX + thumb.offset_px),
                            bounds.origin.y + px(THUMB_INSET_PX),
                        ),
                        size(
                            px(thumb.length_px),
                            (bounds.size.height - px(2.0 * THUMB_INSET_PX)).max(px(4.0)),
                        ),
                    ),
                };

                let is_dragging = state.drag_grab_offset.get().is_some();
                let is_hovered = state.hovered.get();
                let thumb_color = if is_dragging {
                    theme.text_primary
                } else if is_hovered {
                    theme.text_secondary
                } else {
                    theme.border_strong
                };

                window.paint_quad(
                    fill(thumb_bounds, thumb_color).corner_radii(Corners::all(px(4.0))),
                );

                // Pointer down: grab thumb or jump to clicked track position.
                let handle_down = handle.clone();
                let state_down = state.clone();
                window.on_mouse_event(move |event: &MouseDownEvent, phase, window, _cx| {
                    if phase != DispatchPhase::Bubble
                        || event.button != MouseButton::Left
                        || !bounds.contains(&event.position)
                    {
                        return;
                    }
                    let pointer_axis = match axis {
                        ScrollbarAxis::Vertical => f32::from(event.position.y),
                        ScrollbarAxis::Horizontal => f32::from(event.position.x),
                    };
                    let track_local = pointer_axis - (track_origin + THUMB_INSET_PX);
                    if thumb_bounds.contains(&event.position) {
                        state_down
                            .drag_grab_offset
                            .set(Some(track_local - thumb.offset_px));
                    } else {
                        let desired_thumb_start = track_local - thumb.length_px * 0.5;
                        let target_scroll = scroll_for_thumb_offset(
                            desired_thumb_start,
                            thumb.length_px,
                            inner_len,
                            max_scroll,
                        );
                        apply_axis_scroll(&handle_down, axis, target_scroll);
                        state_down
                            .drag_grab_offset
                            .set(Some(thumb.length_px * 0.5));
                    }
                    window.refresh();
                });

                // Pointer move: track hover and drag-scroll smoothly anywhere in the window.
                let handle_move = handle.clone();
                let state_move = state.clone();
                window.on_mouse_event(move |event: &MouseMoveEvent, phase, window, _cx| {
                    if phase != DispatchPhase::Bubble {
                        return;
                    }
                    let now_hovered = bounds.contains(&event.position);
                    if state_move.hovered.get() != now_hovered {
                        state_move.hovered.set(now_hovered);
                        window.refresh();
                    }
                    if let Some(grab_offset) = state_move.drag_grab_offset.get() {
                        if event.pressed_button != Some(MouseButton::Left) {
                            state_move.drag_grab_offset.set(None);
                            window.refresh();
                            return;
                        }
                        let pointer_axis = match axis {
                            ScrollbarAxis::Vertical => f32::from(event.position.y),
                            ScrollbarAxis::Horizontal => f32::from(event.position.x),
                        };
                        let track_local = pointer_axis - (track_origin + THUMB_INSET_PX);
                        let target_scroll = scroll_for_thumb_offset(
                            track_local - grab_offset,
                            thumb.length_px,
                            inner_len,
                            max_scroll,
                        );
                        apply_axis_scroll(&handle_move, axis, target_scroll);
                        window.refresh();
                    }
                });

                // Pointer up: release drag cleanly even if released outside the track.
                let state_up = state.clone();
                window.on_mouse_event(move |event: &MouseUpEvent, phase, window, _cx| {
                    if phase == DispatchPhase::Bubble
                        && event.button == MouseButton::Left
                        && state_up.drag_grab_offset.get().is_some()
                    {
                        state_up.drag_grab_offset.set(None);
                        window.refresh();
                    }
                });
            },
        )
        .size_full(),
    )
}

fn apply_axis_scroll(handle: &ScrollHandle, axis: ScrollbarAxis, target_scroll: f32) {
    let mut offset = handle.offset();
    match axis {
        ScrollbarAxis::Vertical => offset.y = px(-target_scroll),
        ScrollbarAxis::Horizontal => offset.x = px(-target_scroll),
    }
    handle.set_offset(offset);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compute_thumb_returns_none_when_not_scrollable() {
        assert_eq!(compute_thumb(600.0, 0.0, 0.0, 596.0), None);
        assert_eq!(compute_thumb(600.0, 0.4, 0.0, 596.0), None);
    }

    #[test]
    fn compute_thumb_clamps_minimum_size_for_huge_files() {
        // 10 million rows -> 300M px max scroll
        let g = compute_thumb(800.0, 300_000_000.0, 150_000_000.0, 796.0).expect("thumb");
        assert!((g.length_px - MIN_THUMB_PX).abs() < 0.01);
        assert!((g.offset_px - (796.0 - MIN_THUMB_PX) * 0.5).abs() < 0.5);
    }

    #[test]
    fn scroll_for_thumb_offset_inverts_compute_thumb() {
        let max_scroll = 2400.0;
        let track = 500.0;
        let g = compute_thumb(600.0, max_scroll, 1200.0, track).expect("thumb");
        let recovered = scroll_for_thumb_offset(g.offset_px, g.length_px, track, max_scroll);
        assert!((recovered - 1200.0).abs() < 0.5);

        assert_eq!(scroll_for_thumb_offset(-50.0, g.length_px, track, max_scroll), 0.0);
        assert_eq!(
            scroll_for_thumb_offset(9999.0, g.length_px, track, max_scroll),
            max_scroll
        );
    }
}
