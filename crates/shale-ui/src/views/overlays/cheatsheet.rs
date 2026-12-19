//! Keyboard Cheat-Sheet (`Cmd/Ctrl-/`) 2-column reference modal renderer.

use gpui_kit::TestSupportExt as _;
use gpui_kit::component::{Icon, IconName, Sizable as _, h_flex, v_flex};
use gpui_kit::{
    Context, FontWeight, InteractiveElement as _, IntoElement, MouseButton, ParentElement as _,
    Styled as _, Window, div, prelude::*, px,
};

use crate::state::SendMode;
use crate::theme::{ShalePalette, kbd_chip, platform_shortcut, popover_shadow};
use crate::views::ShaleRootView;

impl ShaleRootView {
    /// Renders the 2-column Keyboard Cheat-Sheet modal (`Cmd/Ctrl-/`) reflecting active `SendMode`.
    pub(crate) fn render_keyboard_cheatsheet(
        &self,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let p = ShalePalette::from_app(cx);
        let (send_key, newline_key) = match self.state.send_mode {
            SendMode::EnterSends => ("↵", "⇧↵"),
            SendMode::ModEnterSends => (platform_shortcut("⌘↵", "Ctrl+↵"), "↵"),
        };

        let render_group =
            |title: &'static str, rows: &[(&'static str, &'static str)], cx: &Context<Self>| {
                let mut col = v_flex().gap(px(6.)).child(
                    div()
                        .text_size(px(11.))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(p.tertiary)
                        .whitespace_nowrap()
                        .child(title),
                );
                for &(label, key) in rows {
                    col = col.child(
                        h_flex()
                            .h(px(26.))
                            .items_center()
                            .justify_between()
                            .gap(px(10.))
                            .child(
                                div()
                                    .text_size(px(12.5))
                                    .text_color(p.foreground)
                                    .truncate()
                                    .child(label),
                            )
                            .child(kbd_chip(key, cx)),
                    );
                }
                col
            };

        let nav_rows = [
            ("Command Palette", platform_shortcut("⌘K", "Ctrl+K")),
            ("Find in Chat", platform_shortcut("⌘F", "Ctrl+F")),
            ("Toggle Sidebar", platform_shortcut("⌘B", "Ctrl+B")),
            ("Toggle Inspector", platform_shortcut("⌘I", "Ctrl+I")),
            ("Settings", platform_shortcut("⌘,", "Ctrl+,")),
            ("Keyboard Shortcuts", platform_shortcut("⌘/", "Ctrl+/")),
        ];
        let composer_rows = [
            ("Send Prompt", send_key),
            ("Insert Newline", newline_key),
            ("Slash Commands", "/"),
            ("Stop Generation", platform_shortcut("⌘.", "Ctrl+.")),
            ("New Chat", platform_shortcut("⌘N", "Ctrl+N")),
        ];
        let arena_rows = [
            ("Edit & Branch", platform_shortcut("⌘E", "Ctrl+E")),
            (
                "Compact & Summarize Branch",
                platform_shortcut("⌘⇧M", "Ctrl+Shift+M"),
            ),
            ("Regenerate Title", platform_shortcut("⌘⇧R", "Ctrl+Shift+R")),
            (
                "Context Budget Breakdown",
                platform_shortcut("⌘⇧B", "Ctrl+Shift+B"),
            ),
            ("4-Model Arena", platform_shortcut("⌘⇧A", "Ctrl+Shift+A")),
            (
                "Quick Ask Spotlight",
                platform_shortcut("⌘⇧Space", "Ctrl+Shift+Space"),
            ),
            ("Switch Preset 1–9", platform_shortcut("⌘1–9", "Ctrl+1–9")),
        ];
        let view_rows = [
            ("Toggle Theme", platform_shortcut("⌘⇧T", "Ctrl+Shift+T")),
            ("Zoom In", platform_shortcut("⌘+", "Ctrl++")),
            ("Zoom Out", platform_shortcut("⌘-", "Ctrl+-")),
            ("Reset Font Size", platform_shortcut("⌘0", "Ctrl+0")),
            (
                "New Workspace Window",
                platform_shortcut("⌘⇧N", "Ctrl+Shift+N"),
            ),
            ("Cycle Workspace Regions", "F6 / ⇧F6"),
            ("Performance Chip", platform_shortcut("⌘⇧P", "Ctrl+Shift+P")),
            ("Dismiss Overlay / Cancel Edit", "Esc"),
        ];
        let tool_approval_rows = [
            ("Approve Tool Call", platform_shortcut("⌘↵", "Ctrl+↵")),
            ("Deny Tool Call", platform_shortcut("⌘⌫", "Ctrl+Bksp")),
        ];

        div()
            .id("shale-keyboard-cheatsheet")
            .test_support()
            .aria_label("Keyboard shortcuts")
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
                    this.state.keyboard_cheatsheet_open = false;
                    this.focus_handle.focus(window, cx);
                    cx.notify();
                }),
            )
            .child(
                v_flex()
                    .id("cheatsheet-modal-card")
                    .w_full()
                    .max_w(px(680.))
                    .mx(px(16.))
                    .rounded(px(12.))
                    .bg(p.popover)
                    .border_1()
                    .border_color(p.border)
                    .shadow(popover_shadow(p))
                    .overflow_hidden()
                    .on_mouse_down(MouseButton::Left, |_, _, cx| {
                        cx.stop_propagation();
                    })
                    .child(
                        h_flex()
                            .h(px(46.))
                            .px(px(16.))
                            .border_b_1()
                            .border_color(p.border_subtle)
                            .items_center()
                            .justify_between()
                            .child(
                                h_flex()
                                    .gap(px(8.))
                                    .items_center()
                                    .child(
                                        Icon::new(IconName::Info)
                                            .small()
                                            .text_color(p.primary),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(14.))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(p.foreground)
                                            .child("Keyboard Shortcuts"),
                                    ),
                            )
                            .child(kbd_chip("Esc", cx)),
                    )
                    .child(
                        h_flex()
                            .p(px(18.))
                            .gap(px(24.))
                            .items_start()
                            .child(
                                v_flex()
                                    .flex_1()
                                    .min_w_0()
                                    .gap(px(16.))
                                    .child(render_group("NAVIGATION", &nav_rows, cx))
                                    .child(render_group("COMPOSER", &composer_rows, cx)),
                            )
                            .child(
                                v_flex()
                                    .flex_1()
                                    .min_w_0()
                                    .gap(px(16.))
                                    .child(render_group("BRANCHING & ARENA", &arena_rows, cx))
                                    .child(render_group("APPEARANCE & ZOOM", &view_rows, cx))
                                    .child(render_group("TOOL APPROVAL", &tool_approval_rows, cx)),
                            ),
                    )
                    .child(
                        h_flex()
                            .h(px(32.))
                            .px(px(16.))
                            .bg(p.surface)
                            .border_t_1()
                            .border_color(p.border_subtle)
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .text_size(px(11.))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(p.tertiary)
                                    .child(match self.state.send_mode {
                                        SendMode::EnterSends => {
                                            "Send mode: Enter sends (change in Settings → General)"
                                        }
                                        SendMode::ModEnterSends => {
                                            "Send mode: Cmd/Ctrl+Enter sends (change in Settings → General)"
                                        }
                                    }),
                            )
                            .child(kbd_chip(platform_shortcut("⌘/", "Ctrl+/"), cx)),
                    ),
            )
    }
}
