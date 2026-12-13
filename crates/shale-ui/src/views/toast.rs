//! Floating bottom-right toast notification stack (bounded to max 3 visible pills).

use gpui_kit::TestSupportExt as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::{Icon, IconName, Sizable as _, box_shadow, h_flex, v_flex};
use gpui_kit::{
    Context, FontWeight, InteractiveElement as _, IntoElement, ParentElement as _, SharedString,
    Styled as _, Window, div, prelude::*, px, rgba,
};
use shale_core::NotificationLevel;

use crate::theme::ShalePalette;
use crate::views::ShaleRootView;

/// Maximum number of notification pills rendered simultaneously in the stack.
const MAX_VISIBLE_TOASTS: usize = 3;

impl ShaleRootView {
    pub(crate) fn render_toast_stack(
        &self,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let p = ShalePalette::from_app(cx);
        let toasts = &self.state.notifications;
        let start = toasts.len().saturating_sub(MAX_VISIBLE_TOASTS);
        let visible = &toasts[start..];

        let shadow = if p.is_dark {
            vec![box_shadow(0., 12., 32., 0., rgba(0x0000_0064).into())]
        } else {
            vec![box_shadow(0., 8., 24., 0., rgba(0x0000_001A).into())]
        };

        let mut stack = v_flex()
            .id("shale-toast-stack")
            .test_support()
            .aria_label("Notifications")
            .absolute()
            .right(px(16.))
            .bottom(px(16.))
            .w(px(348.))
            .gap(px(8.));

        for (idx, toast) in visible.iter().enumerate() {
            let toast_id = toast.id;
            let (accent, icon) = match toast.level {
                NotificationLevel::Success => (p.success, IconName::CircleCheck),
                NotificationLevel::Warning => (p.warning, IconName::TriangleAlert),
                NotificationLevel::Error => (p.danger, IconName::CircleAlert),
                NotificationLevel::Info => (p.primary, IconName::Info),
            };
            let title = toast.title.clone();
            let message = toast.message.clone();
            let a11y_label = format!("{title}: {message}");

            let pill = h_flex()
                .id(SharedString::from(format!("shale-toast-{idx}")))
                .test_support()
                .aria_label(a11y_label)
                .relative()
                .w_full()
                .pl(px(14.))
                .pr(px(8.))
                .py(px(10.))
                .gap(px(10.))
                .rounded(px(8.))
                .bg(p.popover)
                .border_1()
                .border_color(accent.opacity(0.38))
                .shadow(shadow.clone())
                .items_start()
                .justify_between()
                .child(
                    // Semantic accent left bar
                    div()
                        .absolute()
                        .left(px(4.))
                        .top(px(6.))
                        .bottom(px(6.))
                        .w(px(3.))
                        .rounded_full()
                        .bg(accent),
                )
                .child(
                    h_flex()
                        .gap(px(8.))
                        .items_start()
                        .flex_1()
                        .min_w_0()
                        .child(
                            div()
                                .pt(px(1.))
                                .child(Icon::new(icon).xsmall().text_color(accent)),
                        )
                        .child(
                            v_flex()
                                .gap(px(2.))
                                .flex_1()
                                .min_w_0()
                                .child(
                                    div()
                                        .text_size(px(12.))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(p.foreground)
                                        .truncate()
                                        .child(title),
                                )
                                .child(
                                    div()
                                        .text_size(px(11.5))
                                        .line_height(px(16.))
                                        .text_color(p.muted_foreground)
                                        .child(message),
                                ),
                        ),
                )
                .child(
                    Button::new(SharedString::from(format!("toast-dismiss-{idx}")))
                        .ghost()
                        .xsmall()
                        .icon(IconName::Close)
                        .accessibility_label(format!("Dismiss notification {idx}"))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.state.dismiss_notification(toast_id);
                            cx.notify();
                        })),
                );

            stack = stack.child(pill);
        }

        stack
    }
}
