//! Standalone window content that asks before Shale starts without all of the
//! chat history of a damaged database.

use std::rc::Rc;

use gpui_kit::TestSupportExt as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::{Disableable as _, Icon, IconName, h_flex, v_flex};
use gpui_kit::{
    App, Context, FontWeight, InteractiveElement as _, IntoElement, ParentElement as _, Render,
    SharedString, Styled as _, Window, div, px,
};

use crate::theme::ShalePalette;
use crate::views::a11y::AccessibleElementExt as _;

/// Handler for a button in [`DamagedDatabaseView`]. The view does no I/O itself.
pub type DamagedDatabaseAction = Rc<dyn Fn(&mut Window, &mut App)>;

/// How much of the chat history Shale can keep if the user agrees to continue.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DamagedHistory {
    Unreadable,
    PartlyReadable,
}

impl DamagedHistory {
    const fn title(self) -> &'static str {
        match self {
            Self::Unreadable => "Shale cannot read your chat history",
            Self::PartlyReadable => "Shale cannot read all of your chat history",
        }
    }

    const fn hint(self) -> &'static str {
        match self {
            Self::Unreadable => {
                "You can quit and restore a backup, or start without this history. \
                 The damaged files are kept in the same folder either way."
            }
            Self::PartlyReadable => {
                "You can quit and restore a backup, or continue with the recovered chats. \
                 The damaged files are kept in the same folder either way."
            }
        }
    }

    const fn start_label(self) -> &'static str {
        match self {
            Self::Unreadable => "Start without history",
            Self::PartlyReadable => "Continue with recovered chats",
        }
    }
}

/// Explains what cannot be read and offers to start without it.
pub struct DamagedDatabaseView {
    message: SharedString,
    history: DamagedHistory,
    working: bool,
    on_start_without_history: DamagedDatabaseAction,
    on_quit: DamagedDatabaseAction,
}

impl DamagedDatabaseView {
    #[must_use]
    pub fn new(
        message: impl Into<SharedString>,
        history: DamagedHistory,
        on_start_without_history: DamagedDatabaseAction,
        on_quit: DamagedDatabaseAction,
    ) -> Self {
        Self {
            message: message.into(),
            history,
            working: false,
            on_start_without_history,
            on_quit,
        }
    }

    /// Whether the user agreed and the new library is being prepared.
    #[must_use]
    pub const fn is_working(&self) -> bool {
        self.working
    }

    /// Shows why the new library could not be prepared and offers the choice again.
    pub fn show_failure(&mut self, message: impl Into<SharedString>, cx: &mut Context<Self>) {
        self.message = message.into();
        self.working = false;
        cx.notify();
    }
}

impl Render for DamagedDatabaseView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = ShalePalette::from_app(cx);
        let on_quit = Rc::clone(&self.on_quit);

        v_flex()
            .id("damaged-database")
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
                            .child(self.history.title()),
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
                                .id("damaged-database-message")
                                .test_support()
                                .a11y_static_text(self.message.clone())
                                .child(self.message.clone()),
                        )
                        .child(
                            div()
                                .text_color(p.muted_foreground)
                                .child(self.history.hint()),
                        ),
                ),
            )
            .child(
                h_flex()
                    .gap(px(8.))
                    .justify_end()
                    .child(
                        Button::new("damaged-database-start")
                            .label(self.history.start_label())
                            .disabled(self.working)
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.working = true;
                                cx.notify();
                                (this.on_start_without_history)(window, cx);
                            })),
                    )
                    .child(
                        Button::new("damaged-database-quit")
                            .primary()
                            .label("Quit")
                            .disabled(self.working)
                            .on_click(move |_, window, cx| on_quit(window, cx)),
                    ),
            )
    }
}
