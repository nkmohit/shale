//! Floating toast notification stack (bounded to max 3 visible pills, auto-dismissing with
//! hover pause, coalesced count badges, and non-blocking placement above Arena/Chat controls).

use gpui_kit::TestSupportExt as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::{ActiveTheme as _, Icon, IconName, Sizable as _, h_flex, v_flex};
use gpui_kit::{
    Context, FontWeight, InteractiveElement as _, IntoElement, ParentElement as _, SharedString,
    Styled as _, Window, div, prelude::*, px,
};
use shale_core::NotificationLevel;

use crate::state::{AppMode, ModelPickerTarget};
use crate::theme::{ShalePalette, popover_shadow, tabular_mono_features};
use crate::views::ShaleRootView;
use crate::views::provider_setup::PROVIDER_NOTICE_TOAST_INSET;

/// Maximum number of notification pills rendered simultaneously in the stack.
const MAX_VISIBLE_TOASTS: usize = 3;

/// Tallest toast message, in logical pixels, before it scrolls (15 lines of text).
const MAX_TOAST_MESSAGE_HEIGHT: f32 = 240.0;

/// Bottom inset (in logical pixels) for the floating toast stack so it never covers interactive
/// bottom controls such as Arena column footers ("Pick winner" / "Continue →") or the composer.
pub(crate) const fn toast_stack_bottom_offset(mode: AppMode, quick_ask_open: bool) -> f32 {
    if quick_ask_open {
        return 20.0;
    }
    match mode {
        AppMode::Arena => 156.0,
        AppMode::Chat => 124.0,
        AppMode::Settings => 20.0,
    }
}

impl ShaleRootView {
    pub(crate) fn render_toast_stack(
        &self,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let p = ShalePalette::from_app(cx);
        let mono = cx.theme().mono_font_family.clone();
        let toasts = &self.state.notifications;
        let start = toasts.len().saturating_sub(MAX_VISIBLE_TOASTS);
        let visible = &toasts[start..];
        let shadow = popover_shadow(p);
        let notice_visible = !self.state.quick_ask_open
            && match self.state.mode {
                AppMode::Chat => {
                    self.state.active_provider_setup_notice().is_some()
                        || self.state.model_to_return_to().is_some()
                }
                AppMode::Arena => !self.state.unready_arena_targets().is_empty(),
                AppMode::Settings => false,
            };
        let bottom_offset = toast_stack_bottom_offset(self.state.mode, self.state.quick_ask_open)
            + if notice_visible {
                PROVIDER_NOTICE_TOAST_INSET
            } else {
                0.0
            };

        let mut stack = v_flex()
            .id("shale-toast-stack")
            .test_support()
            .aria_label("Notifications")
            .absolute()
            .right(px(16.))
            .bottom(px(bottom_offset))
            .w_full()
            .max_w(px(348.))
            .gap(px(8.));

        for (idx, toast) in visible.iter().enumerate() {
            let toast_id = toast.id;
            let count = toast.count;
            let (accent, icon) = match toast.level {
                NotificationLevel::Success => (p.success, IconName::CircleCheck),
                NotificationLevel::Warning => (p.warning, IconName::TriangleAlert),
                NotificationLevel::Error => (p.danger, IconName::CircleAlert),
                NotificationLevel::Info => (p.primary, IconName::Info),
            };
            let title = toast.title.clone();
            let message = toast.message.clone();
            let missing_key_provider = self.state.provider_named_in_missing_key_error(&message);
            let a11y_label = if count > 1 {
                format!("{title} (×{count}): {message}")
            } else {
                format!("{title}: {message}")
            };

            let pill = div()
                .id(SharedString::from(format!("shale-toast-hover-{toast_id}")))
                .w_full()
                .on_hover(cx.listener(move |this, hovered: &bool, _, cx| {
                    if this.state.set_notification_paused(toast_id, *hovered) {
                        cx.notify();
                    }
                }))
                .child(
                    h_flex()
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
                            // Semantic accent left bar (3px unified width)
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
                                            h_flex()
                                                .gap(px(6.))
                                                .items_center()
                                                .min_w_0()
                                                .child(
                                                    div()
                                                        .flex_1()
                                                        .min_w_0()
                                                        .text_size(px(12.))
                                                        .font_weight(FontWeight::SEMIBOLD)
                                                        .text_color(p.foreground)
                                                        .truncate()
                                                        .child(title),
                                                )
                                                .when(count > 1, |el| {
                                                    el.child(
                                                        div()
                                                            .id(SharedString::from(format!(
                                                                "shale-toast-count-{idx}"
                                                            )))
                                                            .test_support()
                                                            .aria_label(format!(
                                                                "{count} occurrences"
                                                            ))
                                                            .px(px(5.))
                                                            .py(px(1.))
                                                            .rounded(px(4.))
                                                            .bg(accent.opacity(0.16))
                                                            .border_1()
                                                            .border_color(accent.opacity(0.35))
                                                            .font_family(mono.clone())
                                                            .font_features(tabular_mono_features())
                                                            .text_size(px(10.5))
                                                            .font_weight(FontWeight::SEMIBOLD)
                                                            .text_color(accent)
                                                            .flex_shrink_0()
                                                            .child(format!("×{count}")),
                                                    )
                                                }),
                                        )
                                        .child(
                                            // Bounded and scrollable, so that a long list (such
                                            // as config import warnings) stays readable in full.
                                            div()
                                                .id(SharedString::from(format!(
                                                    "shale-toast-message-{toast_id}"
                                                )))
                                                .max_h(px(MAX_TOAST_MESSAGE_HEIGHT))
                                                .overflow_y_scroll()
                                                .text_size(px(11.5))
                                                .line_height(px(16.))
                                                .text_color(p.muted_foreground)
                                                .child(message),
                                        )
                                        .when_some(missing_key_provider, |el, provider| {
                                            el.child(
                                                h_flex()
                                                    .pt(px(4.))
                                                    .gap(px(6.))
                                                    .child(
                                                        Button::new(SharedString::from(format!(
                                                            "toast-add-api-key-{idx}"
                                                        )))
                                                        .outline()
                                                        .xsmall()
                                                        .label("Add API key")
                                                        .on_click(cx.listener(
                                                            move |this, _, window, cx| {
                                                                if let Some(command) = this
                                                                    .state
                                                                    .dismiss_notification(toast_id)
                                                                {
                                                                    this.emit_command(command);
                                                                }
                                                                this.ensure_toast_timer(cx);
                                                                this.open_provider_settings(
                                                                    None, provider, window, cx,
                                                                );
                                                            },
                                                        )),
                                                    )
                                                    .child(
                                                        Button::new(SharedString::from(format!(
                                                            "toast-switch-model-{idx}"
                                                        )))
                                                        .ghost()
                                                        .xsmall()
                                                        .label("Switch model")
                                                        .on_click(cx.listener(
                                                            move |this, _, window, cx| {
                                                                if let Some(command) = this
                                                                    .state
                                                                    .dismiss_notification(toast_id)
                                                                {
                                                                    this.emit_command(command);
                                                                }
                                                                this.ensure_toast_timer(cx);
                                                                this.open_model_picker(
                                                                    ModelPickerTarget::ActiveChat,
                                                                    window,
                                                                    cx,
                                                                );
                                                            },
                                                        )),
                                                    ),
                                            )
                                        }),
                                ),
                        )
                        .child(
                            Button::new(SharedString::from(format!("toast-dismiss-{idx}")))
                                .ghost()
                                .xsmall()
                                .icon(IconName::Close)
                                .accessibility_label(format!("Dismiss notification {idx}"))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    if let Some(command) = this.state.dismiss_notification(toast_id)
                                    {
                                        this.emit_command(command);
                                    }
                                    this.ensure_toast_timer(cx);
                                    cx.notify();
                                })),
                        ),
                );

            stack = stack.child(pill);
        }

        stack
    }
}
