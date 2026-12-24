//! Widths, scroll positions and the entrance of the columns.

use gpui_kit::{
    Animation, AnimationExt as _, AnyElement, App, ElementId, FocusHandle, IntoElement,
    SharedString, Window, prelude::*, px,
};

use crate::motion::{
    ARENA_COLUMN_SLIDE_PX, SIDEBAR_COLLAPSED_WIDTH, SIDEBAR_EXPANDED_WIDTH,
    arena_column_total_duration, staggered_ease_out,
};
use crate::views::ShaleRootView;

/// Minimum readable column width at 100% UI scale so model identities, badges, code blocks,
/// and winner controls fit without clipping. Four columns must still fit side by side in the
/// default 1360px secondary window, which leaves 273.5px per column with the sidebar expanded.
pub(super) const ARENA_BASE_MIN_COLUMN_WIDTH: f32 = 270.0;

/// Column width at 100% UI scale once the track scrolls sideways. The columns no longer have to
/// share the window, so they give code lines more room than the minimum.
pub(super) const ARENA_BASE_SCROLLING_COLUMN_WIDTH: f32 = 292.0;

/// Outer horizontal chrome subtracted from the Arena workspace (`12px` padding × 2 + `1px` border × 2).
const ARENA_TRACK_OUTER_INSET: f32 = 26.0;

/// Responsive layout parameters for the Arena comparison view.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct ArenaLayoutMetrics {
    pub(crate) available_width: f32,
    pub(crate) min_col_width: f32,
    pub(crate) col_width: f32,
    pub(crate) horizontal_scroll: bool,
    pub(crate) compact_header_status: bool,
    pub(crate) compact_telemetry: bool,
    pub(crate) compact_footer: bool,
    pub(crate) compact_topbar: bool,
}

/// Computes responsive Arena column widths and horizontal-scroll activation for the current
/// viewport width, sidebar state, column count, and UI font scale (`0.85..=1.40`).
#[must_use]
pub(crate) fn compute_arena_layout(
    viewport_w: f32,
    sidebar_collapsed: bool,
    col_count: usize,
    ui_font_scale: f32,
) -> ArenaLayoutMetrics {
    let sidebar_w = if sidebar_collapsed {
        SIDEBAR_COLLAPSED_WIDTH
    } else {
        SIDEBAR_EXPANDED_WIDTH
    };
    let scale = if ui_font_scale.is_finite() {
        ui_font_scale.clamp(0.85, 1.40)
    } else {
        1.0
    };
    let scale_up = scale.max(1.0);
    let available_width = (viewport_w - sidebar_w - ARENA_TRACK_OUTER_INSET).max(200.0);
    let min_col_width = (ARENA_BASE_MIN_COLUMN_WIDTH * scale_up).round();
    let cols = col_count.max(1);
    let horizontal_scroll = cols > 1 && available_width < min_col_width * cols as f32;
    let col_width = if horizontal_scroll {
        (ARENA_BASE_SCROLLING_COLUMN_WIDTH * scale_up)
            .round()
            .min(available_width)
    } else {
        available_width / cols as f32
    };
    let effective_col_width = col_width / scale_up;

    ArenaLayoutMetrics {
        available_width,
        min_col_width,
        col_width,
        horizontal_scroll,
        compact_header_status: effective_col_width < 320.0,
        compact_telemetry: effective_col_width < 290.0,
        compact_footer: effective_col_width < 250.0,
        compact_topbar: viewport_w < 1180.0 || (viewport_w - sidebar_w) / scale_up < 920.0,
    }
}

/// Returns whether the whole column is visible when the track is scrolled to `track_x`.
#[must_use]
pub(super) fn is_arena_column_in_view(
    column_index: usize,
    track_x: f32,
    col_width: f32,
    available_width: f32,
) -> bool {
    let col_left = column_index as f32 * col_width;
    col_left >= track_x - 2.0 && col_left + col_width <= track_x + available_width + 2.0
}

/// Computes the positive horizontal scroll offset (in pixels) that brings `column_index`
/// squarely into the Arena viewport while staying clamped to `[0, max_scroll_x]`.
#[must_use]
pub(crate) fn arena_column_scroll_target_x(
    column_index: usize,
    col_width: f32,
    available_width: f32,
    col_count: usize,
    measured_max_scroll_x: f32,
) -> f32 {
    let cols = col_count.max(1);
    let clamped_idx = column_index.min(cols - 1);
    let computed_max = (col_width * cols as f32 - available_width).max(0.0);
    let max_scroll = if measured_max_scroll_x > 0.5 {
        measured_max_scroll_x
    } else {
        computed_max
    };
    if max_scroll <= 0.0 {
        return 0.0;
    }
    let col_center = (clamped_idx as f32 + 0.5) * col_width;
    (col_center - available_width * 0.5).clamp(0.0, max_scroll)
}

pub(super) fn apply_arena_column_stagger<E>(
    el: E,
    col_idx: usize,
    entrance_gen: u64,
    reduced_motion: bool,
) -> AnyElement
where
    E: IntoElement + Styled + 'static,
{
    if reduced_motion || entrance_gen == 0 {
        return el.into_any_element();
    }
    el.with_animation(
        ElementId::Name(SharedString::from(format!(
            "arena-col-stagger-{entrance_gen}-{col_idx}"
        ))),
        Animation::new(arena_column_total_duration(col_idx))
            .with_easing(move |t| staggered_ease_out(t, col_idx)),
        |el, progress| {
            el.opacity(progress)
                .mt(px((1.0 - progress) * ARENA_COLUMN_SLIDE_PX))
        },
    )
    .into_any_element()
}

impl ShaleRootView {
    /// Current horizontal position of the Arena column track, as a positive distance.
    pub(super) fn arena_track_x(&self) -> f32 {
        (-f32::from(self.arena_track_scroll_handle.offset().x)).max(0.0)
    }

    /// Scrolls a column fully into view when the keyboard has just moved focus into it.
    ///
    /// Pointer focus is left alone: moving the track between mouse down and mouse up would slide
    /// the pressed button away from the pointer and lose the click.
    pub(super) fn reveal_keyboard_focused_arena_column(
        &self,
        column_focus: &[FocusHandle],
        layout: &ArenaLayoutMetrics,
        window: &Window,
        cx: &App,
    ) {
        let focused = window.focused(cx).map(|handle| handle.downgrade());
        if self.arena_last_focused.replace(focused.clone()) == focused
            || !layout.horizontal_scroll
            || !window.last_input_was_keyboard()
        {
            return;
        }
        let Some(idx) = column_focus
            .iter()
            .position(|column| column.contains_focused(window, cx))
        else {
            return;
        };
        if !is_arena_column_in_view(
            idx,
            self.arena_track_x(),
            layout.col_width,
            layout.available_width,
        ) {
            self.scroll_arena_column_into_view(
                idx,
                layout.col_width,
                layout.available_width,
                column_focus.len(),
            );
        }
    }
}
