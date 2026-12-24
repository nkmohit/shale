//! The zoom of the interface: its limits, and lengths that follow it.

use gpui_kit::{App, px};

/// Minimum allowed global UI zoom factor (`85%`).
pub const MIN_UI_FONT_SCALE: f32 = 0.85;

/// Maximum allowed global UI zoom factor (`140%`).
pub const MAX_UI_FONT_SCALE: f32 = 1.40;

/// Default base UI and prose font size in logical pixels (`1.0rem` at `100%` zoom).
pub const BASE_UI_FONT_SIZE_PX: f32 = 14.0;

/// Normalizes a UI zoom factor into the supported `0.85..=1.40` range (`1.0` for non-finite values).
#[must_use]
pub fn clamp_ui_font_scale(ui_font_scale: f32) -> f32 {
    if ui_font_scale.is_finite() {
        ui_font_scale.clamp(MIN_UI_FONT_SCALE, MAX_UI_FONT_SCALE)
    } else {
        1.0
    }
}

/// Scales a base logical-pixel dimension (font size, spacing, or row height) by `ui_font_scale`.
#[must_use]
pub fn scaled_ui_px(base_px: f32, ui_font_scale: f32) -> gpui_kit::Pixels {
    px(base_px * clamp_ui_font_scale(ui_font_scale))
}

/// UI zoom factor currently applied to the global [`Theme`].
///
/// `gpui-kit` controls follow the zoom through the root rem size, but rem also carries the prose
/// size preference. Fixed-size labels, and the boxes that hold them, multiply their `100%` pixel
/// size by this factor instead, so they follow the zoom only.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct UiFontScale(pub(super) f32);

impl gpui_kit::Global for UiFontScale {}

impl Default for UiFontScale {
    fn default() -> Self {
        Self(1.0)
    }
}

impl UiFontScale {
    /// Returns the applied zoom, or `100%` before any Shale theme was applied.
    #[must_use]
    pub fn from_app(cx: &App) -> Self {
        cx.try_global::<Self>().copied().unwrap_or_default()
    }

    /// Returns the zoom as a factor (`1.0` at `100%`).
    #[must_use]
    pub fn factor(self) -> f32 {
        self.0
    }

    /// Scales a size given in logical pixels at `100%`.
    #[must_use]
    pub fn px(self, base_px: f32) -> gpui_kit::Pixels {
        scaled_ui_px(base_px, self.0)
    }

    /// Converts an available width to its `100%` equivalent for layout breakpoints, so that
    /// enlarged content switches to its compact layout as early as it needs to.
    #[must_use]
    pub fn effective_width(self, width_px: f32) -> f32 {
        width_px / self.0.max(1.0)
    }
}
