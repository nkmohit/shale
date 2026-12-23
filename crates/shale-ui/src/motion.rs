//! Motion primitives, timing constants, and reduced-motion-aware helpers for Shale.
//!
//! All durations and curves follow the UI motion specification:
//! - Panel open/close transitions use a 160 ms critically-damped spring.
//! - Arena columns enter with a 40 ms per-column stagger and 160 ms ease-out curve.
//! - Active streaming displays a blinking caret after the last streamed token.
//! - Every animation respects `reduced_motion` (`ShaleUiState::reduced_motion || cx.reduce_motion()`),
//!   snapping directly to its resting state without requesting extra frames.

use std::time::Duration;

use gpui_kit::TestSupportExt as _;
use gpui_kit::base::{Spring, Stagger, StaggerOrigin};
use gpui_kit::{
    AnyElement, Easing, ElementId, Hsla, InteractiveElement as _, IntoElement as _,
    ParentElement as _, SharedString, StatefulInteractiveElement as _, Styled as _,
    TimedTransformation, Transformation, div, px, svg,
};

/// Panel spring response time in milliseconds (sidebar and inspector open/close).
pub const PANEL_SPRING_MS: u64 = 160;

/// Per-column entrance stagger delay in milliseconds for Arena comparison columns.
pub const ARENA_COLUMN_STAGGER_MS: u64 = 40;

/// Per-column entrance transition duration in milliseconds for Arena comparison columns.
pub const ARENA_COLUMN_ENTRANCE_MS: u64 = 160;

/// Half-cycle blink period in milliseconds for the streaming caret.
pub const STREAM_CARET_BLINK_MS: u64 = 530;

/// Highest rate at which the window presents frames only to move the caret's pulse along.
const STREAM_CARET_MAX_FPS: f32 = 30.0;

/// The caret's shape as an SVG, because GPUI can animate only SVGs without rendering a view.
/// Matches the reduced-motion caret: 2 by 14 pixels with 1 pixel corners.
const STREAM_CARET_SVG: &[u8] = br##"<svg xmlns="http://www.w3.org/2000/svg" width="2" height="14" viewBox="0 0 2 14"><rect width="2" height="14" rx="1" fill="#000"/></svg>"##;

/// Expanded left sidebar width in logical pixels.
pub const SIDEBAR_EXPANDED_WIDTH: f32 = 240.0;

/// Collapsed left sidebar icon-rail width in logical pixels.
pub const SIDEBAR_COLLAPSED_WIDTH: f32 = 48.0;

/// Expanded right inspector width in logical pixels.
pub const INSPECTOR_EXPANDED_WIDTH: f32 = 320.0;

/// Collapsed right inspector width in logical pixels.
pub const INSPECTOR_COLLAPSED_WIDTH: f32 = 0.0;

/// Vertical slide distance in logical pixels for entering Arena columns.
pub const ARENA_COLUMN_SLIDE_PX: f32 = 10.0;

/// Returns the 160 ms critically-damped spring policy used for sidebar and inspector width transitions.
///
/// When `reduced_motion` is `true`, travel is disabled so the spring snaps immediately to its target.
#[must_use]
pub fn panel_spring(reduced_motion: bool) -> Spring {
    Spring::new(Duration::from_millis(PANEL_SPRING_MS))
        .with_epsilon(0.5)
        .with_travel(!reduced_motion)
}

/// Returns the 40 ms stagger delay for Arena column `col_idx`.
#[must_use]
pub fn arena_column_stagger_delay(col_idx: usize) -> Duration {
    let stagger = Stagger::new(
        Duration::from_millis(ARENA_COLUMN_STAGGER_MS),
        StaggerOrigin::First,
    );
    stagger.delay(col_idx, col_idx.saturating_add(1))
}

/// Returns the total animation duration (`stagger_delay + entrance_duration`) for Arena column `col_idx`.
#[must_use]
pub fn arena_column_total_duration(col_idx: usize) -> Duration {
    Duration::from_millis(ARENA_COLUMN_ENTRANCE_MS)
        .saturating_add(arena_column_stagger_delay(col_idx))
}

/// Evaluates the staggered cubic ease-out progress (`0.0..=1.0`) for Arena column `col_idx`
/// at normalized elapsed time `t` (`0.0..=1.0`) over [`arena_column_total_duration`].
///
/// During the `40 ms * col_idx` stagger window this returns `0.0`, then eases smoothly to `1.0`
/// over the 160 ms entrance window.
#[must_use]
pub fn staggered_ease_out(t: f32, col_idx: usize) -> f32 {
    if !t.is_finite() {
        return 1.0;
    }
    let t = t.clamp(0.0, 1.0);
    let delay_ms = (ARENA_COLUMN_STAGGER_MS as f32) * (col_idx as f32);
    let total_ms = (ARENA_COLUMN_ENTRANCE_MS as f32) + delay_ms;
    if total_ms <= 0.0 {
        return 1.0;
    }
    let delay_frac = (delay_ms / total_ms).clamp(0.0, 0.99);
    if t <= delay_frac {
        return 0.0;
    }
    let local_t = ((t - delay_frac) / (1.0 - delay_frac)).clamp(0.0, 1.0);
    let inv = 1.0 - local_t;
    (1.0 - inv * inv * inv).clamp(0.0, 1.0)
}

/// Computes the opacity (`0.15..=1.0`) of the streaming caret for animation delta `delta` (`0.0..=1.0`).
///
/// Under `reduced_motion`, always returns `1.0` (steady, non-blinking indicator).
#[must_use]
pub fn streaming_caret_opacity(delta: f32, reduced_motion: bool) -> f32 {
    if reduced_motion || !delta.is_finite() {
        return 1.0;
    }
    let clamped = delta.clamp(0.0, 1.0);
    0.15 + 0.85 * clamped
}

/// Renders the blinking streaming caret shown at the end of actively streaming assistant output.
///
/// The pulse is a [`TimedTransformation`], which GPUI applies to the finished scene right before
/// it presents a frame. `with_animation` would instead notify the view that contains the caret,
/// and drawing any view draws all of its ancestors, so the caret would draw the whole window
/// again on every frame for as long as a reply runs. A separate view for the caret would not
/// help, because its ancestors include the root view.
///
/// Respects `reduced_motion` by rendering a static caret at full opacity.
#[must_use]
pub fn render_streaming_caret(
    id: impl Into<SharedString>,
    color: Hsla,
    reduced_motion: bool,
) -> AnyElement {
    let caret = div()
        .id(ElementId::Name(id.into()))
        .test_support()
        .aria_label("Streaming caret")
        .w(px(2.))
        .h(px(14.));

    if reduced_motion {
        return caret.rounded(px(1.)).bg(color).into_any_element();
    }

    let pulse = TimedTransformation::new(Duration::from_millis(STREAM_CARET_BLINK_MS * 2))
        .from(Transformation::alpha(streaming_caret_opacity(0.0, false)))
        .to(Transformation::alpha(streaming_caret_opacity(1.0, false)))
        .alternate()
        .with_easing(Easing::EaseInOut)
        .with_max_fps(STREAM_CARET_MAX_FPS);
    caret
        .child(
            svg()
                .data(STREAM_CARET_SVG)
                .size_full()
                .text_color(color)
                .with_timed_transformation(pulse),
        )
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn arena_stagger_delays_increment_by_40ms_per_column() {
        assert_eq!(arena_column_stagger_delay(0), Duration::from_millis(0));
        assert_eq!(arena_column_stagger_delay(1), Duration::from_millis(40));
        assert_eq!(arena_column_stagger_delay(2), Duration::from_millis(80));
        assert_eq!(arena_column_stagger_delay(3), Duration::from_millis(120));

        assert_eq!(arena_column_total_duration(0), Duration::from_millis(160));
        assert_eq!(arena_column_total_duration(1), Duration::from_millis(200));
        assert_eq!(arena_column_total_duration(2), Duration::from_millis(240));
        assert_eq!(arena_column_total_duration(3), Duration::from_millis(280));
    }

    #[test]
    fn staggered_ease_out_holds_zero_during_delay_and_reaches_one_at_end() {
        // Column 0 has no delay: eases immediately from 0 to 1.
        assert_eq!(staggered_ease_out(0.0, 0), 0.0);
        assert!(staggered_ease_out(0.5, 0) > 0.5); // ease-out rises faster than linear
        assert_eq!(staggered_ease_out(1.0, 0), 1.0);

        // Column 2 has 80ms delay out of 240ms total (delay_frac = 1/3).
        assert_eq!(staggered_ease_out(0.0, 2), 0.0);
        assert_eq!(staggered_ease_out(0.30, 2), 0.0);
        let mid = staggered_ease_out(0.6667, 2);
        assert!(mid > 0.5 && mid < 1.0);
        assert_eq!(staggered_ease_out(1.0, 2), 1.0);

        // Non-finite inputs are handled safely.
        assert_eq!(staggered_ease_out(f32::NAN, 1), 1.0);
        assert_eq!(staggered_ease_out(f32::INFINITY, 1), 1.0);
    }

    #[test]
    fn streaming_caret_opacity_respects_reduced_motion() {
        assert_eq!(streaming_caret_opacity(0.0, true), 1.0);
        assert_eq!(streaming_caret_opacity(0.5, true), 1.0);
        assert_eq!(streaming_caret_opacity(1.0, true), 1.0);

        assert!((streaming_caret_opacity(0.0, false) - 0.15).abs() < 1e-5);
        assert!((streaming_caret_opacity(1.0, false) - 1.0).abs() < 1e-5);
        let mid = streaming_caret_opacity(0.5, false);
        assert!(mid > 0.5 && mid < 0.7);
    }
}
