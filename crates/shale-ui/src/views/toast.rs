//! Floating toast notification stack (bounded to max 3 visible pills, auto-dismissing with
//! hover pause, coalesced count badges, and non-blocking placement above Arena/Chat controls).

use std::time::Instant;

use gpui_kit::TestSupportExt as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::live_region::LiveRegion;
use gpui_kit::component::{ActiveTheme as _, Icon, IconName, Sizable as _, h_flex, v_flex};
use gpui_kit::{
    Context, FocusHandle, FontWeight, Hsla, InteractiveElement as _, IntoElement,
    ParentElement as _, SharedString, Styled as _, Window, div, prelude::*, px,
};
use shale_core::NotificationLevel;

use crate::state::{AppMode, ModelPickerTarget};
use crate::theme::{
    ShalePalette, TEXT_TINT_MAX_OPACITY, UiFontScale, popover_shadow, tabular_mono_features,
};
use crate::views::a11y::{AccessRole, AccessibleElementExt as _};
use crate::views::provider_setup::PROVIDER_NOTICE_TOAST_INSET;
use crate::views::{MIN_POINTER_TARGET, ShaleRootView};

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

/// Accent color and icon for a notification level.
pub(crate) fn notification_level_style(
    level: NotificationLevel,
    p: ShalePalette,
) -> (Hsla, IconName) {
    match level {
        NotificationLevel::Success => (p.success, IconName::CircleCheck),
        NotificationLevel::Warning => (p.warning, IconName::TriangleAlert),
        NotificationLevel::Error => (p.danger, IconName::CircleAlert),
        NotificationLevel::Info => (p.primary, IconName::Info),
    }
}

/// Focus handles for the buttons of one toast.
pub(crate) struct ToastFocusHandles {
    toast_id: u64,
    dismiss: FocusHandle,
    /// Only drawn for a toast that leads somewhere.
    open: FocusHandle,
}

impl ToastFocusHandles {
    fn is_focused(&self, window: &Window) -> bool {
        self.dismiss.is_focused(window) || self.open.is_focused(window)
    }
}

impl ShaleRootView {
    /// Visually hidden live regions that speak status changes without moving focus. They stay
    /// mounted with stable ids, because a region that appears with text is announced again.
    pub(crate) fn render_live_regions(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> [LiveRegion; 2] {
        if self
            .state
            .speak_announcements(window.is_a11y_active(), Instant::now())
        {
            cx.on_next_frame(window, |_, _, cx| cx.notify());
        }
        [
            LiveRegion::new(
                "shale-status-announcer",
                self.state.polite_announcements.region_text().to_owned(),
            ),
            LiveRegion::new(
                "shale-error-announcer",
                self.state.assertive_announcements.region_text().to_owned(),
            )
            .assertive(),
        ]
        .map(|region| region.absolute().size_0().overflow_hidden())
    }

    /// Returns `true` while a button of a toast has keyboard focus.
    pub(crate) fn toast_has_focus(&self, window: &Window) -> bool {
        self.toast_focus_handles
            .iter()
            .any(|handles| handles.is_focused(window))
    }

    /// Matches the button focus handles to the current toasts. When a focused toast is
    /// gone, focus moves to the newest remaining toast, or to the workspace if there is none, so
    /// it is never left on an element that no longer exists.
    pub(crate) fn sync_toast_focus_handles(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let mut lost_focus = false;
        let toasts = &self.state.notifications;
        self.toast_focus_handles.retain(|handles| {
            let keep = toasts.iter().any(|t| t.id == handles.toast_id);
            lost_focus |= !keep && handles.is_focused(window);
            keep
        });
        for toast in toasts {
            if !self
                .toast_focus_handles
                .iter()
                .any(|handles| handles.toast_id == toast.id)
            {
                self.toast_focus_handles.push(ToastFocusHandles {
                    toast_id: toast.id,
                    dismiss: cx.focus_handle(),
                    open: cx.focus_handle(),
                });
            }
        }
        if lost_focus {
            self.toast_focus_handles
                .last()
                .map_or(&self.focus_handle, |handles| &handles.dismiss)
                .clone()
                .focus(window, cx);
        }
    }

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
                    self.state.composer_draft_model_notice().is_none()
                        && (self.state.active_provider_setup_notice().is_some()
                            || self.state.model_to_return_to().is_some())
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
        // The controls below grow with the zoom, except where nothing has to stay visible.
        let bottom_offset = if self.state.quick_ask_open || self.state.mode == AppMode::Settings {
            bottom_offset
        } else {
            bottom_offset * UiFontScale::from_app(cx).factor().max(1.0)
        };

        let mut stack = v_flex()
            .id("shale-toast-stack")
            .role(AccessRole::Group)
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
            let (accent, icon) = notification_level_style(toast.level, p);
            let focus_handles = self
                .toast_focus_handles
                .iter()
                .find(|handles| handles.toast_id == toast_id);
            let focus_handle = focus_handles.map(|handles| handles.dismiss.clone());
            let open_focus_handle = focus_handles.map(|handles| handles.open.clone());
            let count_text = match toast.level {
                NotificationLevel::Success => p.success_on_tint,
                NotificationLevel::Warning => p.warning_on_tint,
                NotificationLevel::Error => p.danger_on_tint,
                NotificationLevel::Info => p.primary_on_tint,
            };
            let title = toast.title.clone();
            let message = toast.message.clone();
            let missing_key_provider = self.state.provider_named_in_missing_key_error(&message);
            let opens = toast.opens.zip(toast.open_label());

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
                        .role(AccessRole::Group)
                        .test_support()
                        .aria_label(title.clone())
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
                                                            .a11y_static_text(format!(
                                                                "{count} occurrences"
                                                            ))
                                                            .px(px(5.))
                                                            .py(px(1.))
                                                            .rounded(px(4.))
                                                            .bg(accent
                                                                .opacity(TEXT_TINT_MAX_OPACITY))
                                                            .border_1()
                                                            .border_color(accent.opacity(0.35))
                                                            .font_family(mono.clone())
                                                            .font_features(tabular_mono_features())
                                                            .text_size(px(10.5))
                                                            .font_weight(FontWeight::SEMIBOLD)
                                                            .text_color(count_text)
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
                                                .a11y_static_text(message.clone())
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
                                        })
                                        .when_some(opens, |el, (source, label)| {
                                            el.child(
                                                h_flex().pt(px(4.)).child(
                                                    Button::new(SharedString::from(format!(
                                                        "toast-open-{idx}"
                                                    )))
                                                    .outline()
                                                    .xsmall()
                                                    .when_some(open_focus_handle, |el, handle| {
                                                        el.track_focus(&handle)
                                                    })
                                                    .label(label)
                                                    .on_click(cx.listener(
                                                        move |this, _, window, cx| {
                                                            // Such a toast has no dismissal to record.
                                                            let _ = this
                                                                .state
                                                                .dismiss_notification(toast_id);
                                                            this.ensure_toast_timer(cx);
                                                            this.open_from_notice(
                                                                source, window, cx,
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
                                .min_w(MIN_POINTER_TARGET)
                                .min_h(MIN_POINTER_TARGET)
                                .icon(IconName::Close)
                                .when_some(focus_handle, |this, handle| this.track_focus(&handle))
                                .accessibility_label(format!("Dismiss: {}", toast.title))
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
