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
    Animation, AnimationExt as _, AnyElement, ElementId, Hsla, InteractiveElement as _,
    IntoElement as _, SharedString, Styled as _, bounce, div, ease_in_out, px,
};

use crate::views::a11y::AccessibleElementExt as _;

/// Panel spring response time in milliseconds (sidebar and inspector open/close).
pub const PANEL_SPRING_MS: u64 = 160;

/// Per-column entrance stagger delay in milliseconds for Arena comparison columns.
pub const ARENA_COLUMN_STAGGER_MS: u64 = 40;

/// Per-column entrance transition duration in milliseconds for Arena comparison columns.
pub const ARENA_COLUMN_ENTRANCE_MS: u64 = 160;

/// Half-cycle blink period in milliseconds for the streaming caret.
pub const STREAM_CARET_BLINK_MS: u64 = 530;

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
/// The caret switches between dim and bright once per [`STREAM_CARET_BLINK_MS`]. Each switch draws
/// the whole window, because GPUI draws a view together with all of its ancestors, so a smooth
/// pulse would draw the window on every frame for as long as a reply runs. All carets follow one
/// shared clock and switch in the same frame, so an Arena with several of them costs no more
/// redraws than a single caret.
///
/// Respects `reduced_motion` by rendering a static caret at full opacity without scheduling
/// any redraws.
#[must_use]
pub fn render_streaming_caret(
    id: impl Into<SharedString>,
    color: Hsla,
    reduced_motion: bool,
) -> AnyElement {
    let id_str: SharedString = id.into();
    let caret = div()
        .id(ElementId::Name(id_str.clone()))
        .test_support()
        .a11y_static_text("Streaming caret")
        .w(px(2.))
        .h(px(14.))
        .rounded(px(1.))
        .bg(color);

    if reduced_motion {
        return caret.into_any_element();
    }

    let anim_id: SharedString = format!("{id_str}-blink").into();
    caret
        .with_animation(
            ElementId::Name(anim_id),
            // The two steps are the start and the middle of the cycle, which `bounce` maps to
            // 0.0 (dim) and 1.0 (bright).
            Animation::new(Duration::from_millis(STREAM_CARET_BLINK_MS * 2))
                .repeat_synced()
                .with_steps(2)
                .with_easing(bounce(ease_in_out)),
            |el, delta| el.opacity(streaming_caret_opacity(delta, false)),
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
