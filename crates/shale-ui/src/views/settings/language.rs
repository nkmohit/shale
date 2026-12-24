//! The language of the interface on the general tab.

use gpui_kit::TestSupportExt as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::{Selectable as _, Sizable as _, h_flex, v_flex};
use gpui_kit::{
    Context, FontWeight, InteractiveElement as _, IntoElement, ParentElement as _, SharedString,
    Styled as _, div, prelude::*, px,
};
use shale_core::UiLocale;

use crate::i18n::Translate as _;
use crate::theme::ShalePalette;
use crate::views::ShaleRootView;
use crate::views::a11y::AccessRole;

impl ShaleRootView {
    /// Language picker row. Each language is listed by its own name, on a wrapping
    /// row of its own so that every option stays reachable at compact widths.
    pub(super) fn render_language_setting(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let p = ShalePalette::from_app(cx);
        let l = self.state.language;

        let mut picker = h_flex()
            .id("settings-language")
            .role(AccessRole::RadioGroup)
            .test_support()
            .aria_label(l.t("general-language"))
            .flex_wrap()
            .gap(px(4.));
        for &option in UiLocale::ALL {
            let name = option.native_name();
            let label: SharedString = if option.is_reviewed() {
                name.into()
            } else {
                l.t_with("general-language-unreviewed", &[("language", name.into())])
            };
            let button = Button::new(SharedString::from(format!("language-{}", option.tag())))
                .xsmall()
                .role(AccessRole::RadioButton)
                .toggled(option == l)
                // A long note after the name is shortened, so the whole button stays in the card.
                .max_w_full()
                .label(label.clone())
                .tooltip(label.clone())
                .accessibility_label(label)
                .selected(option == l);
            let button = if option == l {
                button.primary()
            } else {
                button.outline()
            };
            picker = picker.child(button.on_click(cx.listener(move |this, _, window, cx| {
                this.set_language(option, window, cx);
            })));
        }

        v_flex()
            .p(px(14.))
            .gap(px(8.))
            .child(
                v_flex()
                    .gap(px(2.))
                    .child(
                        div()
                            .text_size(px(13.))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(p.foreground)
                            .child(l.t("general-language")),
                    )
                    .child(
                        div()
                            .text_size(px(12.))
                            .text_color(p.muted_foreground)
                            .child(l.t("general-language-desc")),
                    ),
            )
            .child(picker)
    }
}
