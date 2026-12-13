//! GPU-native GPUI views and interactive components for Shale.
//!
//! This crate never performs network or disk I/O; all side effects cross the
//! boundary via [`shale_core::AppCommand`] and [`shale_core::CoreEvent`].

extern crate gpui_kit as gpui;

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::label::Label;
use gpui_kit::component::{ActiveTheme as _, IconName, StyledExt as _};
use gpui_kit::*;

/// Root application view mounted inside the main Shale window.
pub struct ShaleRootView;

impl ShaleRootView {
    /// Creates a new root view instance.
    #[must_use]
    pub fn new() -> Self {
        Self
    }
}

impl Default for ShaleRootView {
    fn default() -> Self {
        Self::new()
    }
}

impl Render for ShaleRootView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .v_flex()
            .gap_3()
            .size_full()
            .items_center()
            .justify_center()
            .bg(cx.theme().background)
            .text_color(cx.theme().foreground)
            .child(Label::new("Shale"))
            .child(
                Button::new("shale-ready")
                    .primary()
                    .icon(IconName::Check)
                    .label("Ready"),
            )
    }
}
