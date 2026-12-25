//! Recent notifications overlay, opened from the Command Palette, so the text of a toast stays
//! available after the toast is gone.

use gpui_kit::TestSupportExt as _;
use gpui_kit::base::FocusTrapElement as _;
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::{ActiveTheme as _, Icon, IconName, Sizable as _, h_flex, v_flex};
use gpui_kit::{
    Context, FontWeight, InteractiveElement as _, IntoElement, MouseButton, ParentElement as _,
    Role, SharedString, Styled as _, Window, div, point, prelude::*, px,
};
use shale_core::NotificationLevel;

use crate::state::relative_time_short;
use crate::theme::{ShalePalette, kbd_chip, popover_shadow, tabular_mono_features};
use crate::views::ShaleRootView;
use crate::views::a11y::AccessibleElementExt as _;
use crate::views::toast::notification_level_style;

/// Distance scrolled by one Up or Down key press.
const LINE_SCROLL_PX: f32 = 48.0;

const fn level_name(level: NotificationLevel) -> &'static str {
    match level {
        NotificationLevel::Success => "Success",
        NotificationLevel::Warning => "Warning",
        NotificationLevel::Error => "Error",
        NotificationLevel::Info => "Info",
    }
}

impl ShaleRootView {
    /// Opens the recent notifications overlay and moves keyboard focus into it.
    pub fn open_notification_history(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.capture_dialog_overlay_origin(window, cx);
        self.close_command_palette(window, cx);
        self.close_quick_ask_state(cx);
        self.close_model_picker(window, cx);
        self.state.global_search_open = false;
        self.state.keyboard_cheatsheet_open = false;
        self.state.notification_history_open = true;
        self.notification_history_scroll
            .set_offset(point(px(0.), px(0.)));
        self.dialog_overlay_focus.focus(window, cx);
        cx.notify();
    }

    pub(crate) fn close_notification_history(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.state.notification_history_open = false;
        self.restore_dialog_overlay_origin(window, cx);
        cx.notify();
    }

    /// Handles Esc and scrolling keys while the overlay is open.
    pub(crate) fn handle_notification_history_key(
        &mut self,
        key: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let handle = &self.notification_history_scroll;
        let page = handle.bounds().size.height;
        let end = handle.max_offset().y;
        // Scroll offsets run from zero at the top to `-max_offset` at the bottom.
        let y = handle.offset().y;
        let target = match key {
            "escape" => {
                self.close_notification_history(window, cx);
                cx.stop_propagation();
                return;
            }
            "down" => y - px(LINE_SCROLL_PX),
            "up" => y + px(LINE_SCROLL_PX),
            "pagedown" => y - page,
            "pageup" => y + page,
            "home" => px(0.),
            "end" => -end,
            _ => return,
        };
        handle.set_offset(point(px(0.), target.min(px(0.)).max(-end)));
        cx.stop_propagation();
        cx.notify();
    }

    pub(crate) fn render_notification_history(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let p = ShalePalette::from_app(cx);
        let mono = cx.theme().mono_font_family.clone();
        let log = &self.state.notification_log;

        let mut list = v_flex()
            .id("notification-history-list")
            .role(Role::List)
            .aria_label("Recent notifications")
            .w_full()
            .max_h(px(420.))
            .overflow_y_scroll()
            .track_scroll(&self.notification_history_scroll);

        if log.is_empty() {
            list = list.child(
                div()
                    .id("notification-history-empty")
                    .test_support()
                    .a11y_static_text("No notifications yet")
                    .p(px(18.))
                    .text_size(px(12.5))
                    .text_color(p.muted_foreground)
                    .child("No notifications yet"),
            );
        }

        for (ix, entry) in log.iter().rev().enumerate() {
            let (accent, icon) = notification_level_style(entry.level, p);
            let level = level_name(entry.level);
            let age = relative_time_short(entry.at);
            let times = if entry.count > 1 {
                format!(" (×{})", entry.count)
            } else {
                String::new()
            };
            list = list.child(
                h_flex()
                    .id(("notification-history-entry", ix))
                    .test_support()
                    .role(Role::ListItem)
                    .aria_label(SharedString::from(format!(
                        "{level}, {}{times}, {age}",
                        entry.title
                    )))
                    .w_full()
                    .flex_shrink_0()
                    .items_start()
                    .gap(px(10.))
                    .px(px(16.))
                    .py(px(10.))
                    .when(ix > 0, |this| {
                        this.border_t_1().border_color(p.border_subtle)
                    })
                    .child(
                        div()
                            .pt(px(1.))
                            .child(Icon::new(icon).xsmall().text_color(accent)),
                    )
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .gap(px(2.))
                            .child(
                                div()
                                    .text_size(px(12.5))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(p.foreground)
                                    .child(format!("{}{times}", entry.title)),
                            )
                            .child(
                                div()
                                    .id(("notification-history-message", ix))
                                    .a11y_static_text(entry.message.clone())
                                    .text_size(px(12.))
                                    .line_height(px(17.))
                                    .text_color(p.muted_foreground)
                                    .child(entry.message.clone()),
                            ),
                    )
                    .child(
                        div()
                            .flex_shrink_0()
                            .text_size(px(11.))
                            .font_family(mono.clone())
                            .font_features(tabular_mono_features())
                            .text_color(p.tertiary)
                            .child(age),
                    ),
            );
        }

        div()
            .id("shale-notification-history")
            .test_support()
            .absolute()
            .inset_0()
            .bg(p.overlay_backdrop())
            .flex()
            .justify_center()
            .items_start()
            .pt(px(88.))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, window, cx| {
                    this.close_notification_history(window, cx);
                    // Otherwise the press would move the restored focus to the root view.
                    window.prevent_default();
                }),
            )
            .child(
                v_flex()
                    .id("notification-history-card")
                    .role(Role::Dialog)
                    .aria_label("Recent notifications")
                    .w_full()
                    .max_w(px(560.))
                    .mx(px(16.))
                    .rounded(px(12.))
                    .bg(p.popover)
                    .border_1()
                    .border_color(p.border)
                    .shadow(popover_shadow(p))
                    .overflow_hidden()
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .child(
                        h_flex()
                            .h(px(46.))
                            .flex_shrink_0()
                            .px(px(16.))
                            .border_b_1()
                            .border_color(p.border_subtle)
                            .items_center()
                            .justify_between()
                            .child(
                                h_flex()
                                    .gap(px(8.))
                                    .items_center()
                                    .child(Icon::new(IconName::Bell).small().text_color(p.primary))
                                    .child(
                                        div()
                                            .text_size(px(14.))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(p.foreground)
                                            .child("Recent notifications"),
                                    ),
                            )
                            .child(kbd_chip("Esc", cx)),
                    )
                    .child(
                        div()
                            .relative()
                            .w_full()
                            .child(list)
                            .vertical_scrollbar(&self.notification_history_scroll),
                    )
                    .focus_trap("notification-history-card", &self.dialog_overlay_focus),
            )
    }
}
