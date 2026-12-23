//! Standalone window content for errors that stop Shale before it can start.

use std::path::Path;
use std::rc::Rc;

use gpui_kit::TestSupportExt as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::{Icon, IconName, h_flex, v_flex};
use gpui_kit::{
    App, Context, FontWeight, InteractiveElement as _, IntoElement, ParentElement as _, Render,
    SharedString, Styled as _, Window, div, prelude::*, px,
};

use crate::theme::ShalePalette;
use crate::views::a11y::AccessibleElementExt as _;

/// Handler for a button in [`StartupErrorView`]. The view does no I/O itself.
pub type StartupErrorAction = Rc<dyn Fn(&mut Window, &mut App)>;

/// Explains a fatal startup error and offers to open the data folder.
pub struct StartupErrorView {
    message: SharedString,
    log_hint: Option<SharedString>,
    on_open_data_folder: Option<StartupErrorAction>,
    on_quit: StartupErrorAction,
}

impl StartupErrorView {
    /// Creates the view. The folder button is hidden when there is no folder.
    #[must_use]
    pub fn new(
        message: impl Into<SharedString>,
        log_path: Option<&Path>,
        on_open_data_folder: Option<StartupErrorAction>,
        on_quit: StartupErrorAction,
    ) -> Self {
        Self {
            message: message.into(),
            log_hint: log_path
                .map(|path| format!("This error was also saved to {}", path.display()).into()),
            on_open_data_folder,
            on_quit,
        }
    }
}

impl Render for StartupErrorView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = ShalePalette::from_app(cx);
        let on_quit = Rc::clone(&self.on_quit);

        v_flex()
            .id("startup-error")
            .size_full()
            .p(px(24.))
            .gap(px(16.))
            .bg(p.background)
            .text_color(p.foreground)
            .child(
                h_flex()
                    .gap(px(10.))
                    .items_center()
                    .child(Icon::new(IconName::CircleAlert).text_color(p.danger))
                    .child(
                        div()
                            .text_size(px(16.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .child("Shale could not start"),
                    ),
            )
            .child(
                div().flex_1().min_h_0().child(
                    v_flex()
                        .size_full()
                        .gap(px(12.))
                        .text_size(px(13.))
                        .line_height(px(20.))
                        .overflow_y_scrollbar()
                        .child(
                            div()
                                .id("startup-error-message")
                                .test_support()
                                .a11y_static_text(self.message.clone())
                                .child(self.message.clone()),
                        )
                        .when_some(self.log_hint.clone(), |this, hint| {
                            this.child(
                                div()
                                    .id("startup-error-log-path")
                                    .test_support()
                                    .a11y_static_text(hint.clone())
                                    .text_size(px(12.))
                                    .text_color(p.muted_foreground)
                                    .child(hint),
                            )
                        }),
                ),
            )
            .child(
                h_flex()
                    .gap(px(8.))
                    .justify_end()
                    .when_some(self.on_open_data_folder.clone(), |this, open_folder| {
                        this.child(
                            Button::new("startup-error-open-folder")
                                .label("Open data folder")
                                .on_click(move |_, window, cx| open_folder(window, cx)),
                        )
                    })
                    .child(
                        Button::new("startup-error-quit")
                            .primary()
                            .label("Quit")
                            .on_click(move |_, window, cx| on_quit(window, cx)),
                    ),
            )
    }
}
