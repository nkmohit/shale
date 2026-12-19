//! Settings → Keybindings tab (global Quick Ask hotkey rebinding and shortcut reference).

use gpui_kit::TestSupportExt as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::switch::Switch;
use gpui_kit::component::{ActiveTheme as _, IconName, Sizable as _, h_flex, v_flex};
use gpui_kit::{
    Context, FontWeight, InteractiveElement as _, IntoElement, ParentElement as _, Styled as _,
    Window, div, prelude::*, px,
};
use shale_core::{DEFAULT_GLOBAL_QUICK_ASK_SHORTCUT, GlobalHotkeyState};

use crate::state::{SendMode, format_global_shortcut_display};
use crate::theme::{ShalePalette, kbd_chip, platform_shortcut};
use crate::views::ShaleRootView;

use super::settings_page_heading;

impl ShaleRootView {
    pub(super) fn render_settings_keybindings(
        &self,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let p = ShalePalette::from_app(cx);
        let mono = cx.theme().mono_font_family.clone();
        let status = self.state.global_hotkey_status.clone();
        let recording = self.state.recording_global_shortcut;
        let conflict = self.state.global_shortcut_conflict.clone();
        let keep_in_tray = self.state.keep_in_tray;
        let current_shortcut_label =
            format_global_shortcut_display(&self.state.global_quick_ask_shortcut);

        let (status_label, status_bg, status_fg) = match status.state {
            GlobalHotkeyState::Active => ("Active", p.success.opacity(0.14), p.success),
            GlobalHotkeyState::Degraded => ("Degraded", p.warning.opacity(0.14), p.warning),
            GlobalHotkeyState::PermissionDenied => {
                ("Permission Required", p.warning.opacity(0.14), p.warning)
            }
            GlobalHotkeyState::Error => ("Error", p.danger.opacity(0.14), p.danger),
            GlobalHotkeyState::Inactive => ("Not Probed", p.elevated, p.muted_foreground),
        };

        let global_card = v_flex()
            .id("global-hotkey-settings-card")
            .test_support()
            .aria_label("Global Quick Ask hotkey and portal diagnostics")
            .w_full()
            .rounded(px(8.))
            .bg(p.surface)
            .border_1()
            .border_color(p.border)
            .overflow_hidden()
            // Header row: status + re-probe button
            .child(
                h_flex()
                    .p(px(14.))
                    .items_center()
                    .justify_between()
                    .gap(px(12.))
                    .flex_wrap()
                    .child(
                        v_flex()
                            .gap(px(2.))
                            .min_w_0()
                            .child(
                                h_flex()
                                    .gap(px(8.))
                                    .items_center()
                                    .child(
                                        div()
                                            .text_size(px(13.))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(p.foreground)
                                            .child("Global Quick Ask Hotkey"),
                                    )
                                    .child(
                                        div()
                                            .id("global-hotkey-status-badge")
                                            .test_support()
                                            .aria_label(format!("Hotkey status: {status_label}"))
                                            .px(px(7.))
                                            .py(px(2.))
                                            .rounded(px(999.))
                                            .bg(status_bg)
                                            .text_size(px(11.))
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(status_fg)
                                            .child(status_label),
                                    ),
                            )
                            .child(
                                div()
                                    .text_size(px(12.))
                                    .text_color(p.muted_foreground)
                                    .child(
                                        "Summon Quick Ask from any app via Wayland XDG GlobalShortcuts portal, X11, macOS, or Windows.",
                                    ),
                            ),
                    )
                    .child(
                        Button::new("global-hotkey-refresh-btn")
                            .ghost()
                            .small()
                            .icon(IconName::RefreshCw)
                            .label("Re-probe portal")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.refresh_global_hotkey_status(cx);
                            })),
                    ),
            )
            // Shortcut recorder row
            .child(
                v_flex()
                    .p(px(14.))
                    .border_t_1()
                    .border_color(p.border_subtle)
                    .gap(px(10.))
                    .child(
                        h_flex()
                            .items_center()
                            .justify_between()
                            .gap(px(12.))
                            .flex_wrap()
                            .child(
                                v_flex()
                                    .gap(px(2.))
                                    .min_w_0()
                                    .child(
                                        div()
                                            .text_size(px(13.))
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(p.foreground)
                                            .child("System-wide Quick Ask shortcut"),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(12.))
                                            .text_color(p.muted_foreground)
                                            .child(if recording {
                                                "Press your desired modifier + key combination now, or Esc to cancel."
                                            } else {
                                                "Click Record to capture a new shortcut with automatic OS & app conflict detection."
                                            }),
                                    ),
                            )
                            .child(
                                h_flex()
                                    .items_center()
                                    .gap(px(8.))
                                    .flex_shrink_0()
                                    .child(
                                        div()
                                            .id("global-hotkey-current-chip")
                                            .test_support()
                                            .aria_label(format!(
                                                "Current global shortcut: {current_shortcut_label}"
                                            ))
                                            .child(kbd_chip(current_shortcut_label.clone(), cx)),
                                    )
                                    .child(
                                        Button::new("global-hotkey-record-btn")
                                            .small()
                                            .when(recording, |btn| btn.primary())
                                            .when(!recording, |btn| btn.outline())
                                            .label(if recording {
                                                "Press keys... (Esc)"
                                            } else {
                                                "Record shortcut"
                                            })
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                this.state.recording_global_shortcut =
                                                    !this.state.recording_global_shortcut;
                                                if this.state.recording_global_shortcut {
                                                    this.focus_handle.focus(window, cx);
                                                }
                                                cx.notify();
                                            })),
                                    )
                                    .child(
                                        Button::new("global-hotkey-preset-alt-space")
                                            .ghost()
                                            .small()
                                            .label("Alt+Space")
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.apply_global_shortcut_rebind("Alt+Space", cx);
                                            })),
                                    )
                                    .child(
                                        Button::new("global-hotkey-reset-btn")
                                            .ghost()
                                            .small()
                                            .label("Reset default")
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.apply_global_shortcut_rebind(
                                                    DEFAULT_GLOBAL_QUICK_ASK_SHORTCUT,
                                                    cx,
                                                );
                                            })),
                                    ),
                            ),
                    )
                    .when_some(conflict, |this, msg| {
                        this.child(
                            div()
                                .id("global-hotkey-conflict-banner")
                                .test_support()
                                .aria_label("Global shortcut conflict")
                                .p(px(10.))
                                .rounded(px(6.))
                                .bg(p.danger.opacity(0.12))
                                .border_1()
                                .border_color(p.danger)
                                .text_size(px(12.))
                                .text_color(p.danger)
                                .child(msg),
                        )
                    }),
            )
            // Keep resident in system tray / menu bar toggle
            .child(
                h_flex()
                    .p(px(14.))
                    .border_t_1()
                    .border_color(p.border_subtle)
                    .items_center()
                    .justify_between()
                    .gap(px(12.))
                    .child(
                        v_flex()
                            .gap(px(2.))
                            .min_w_0()
                            .child(
                                div()
                                    .text_size(px(13.))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(p.foreground)
                                    .child("Keep Shale resident in system tray / menu bar"),
                            )
                            .child(
                                div()
                                    .text_size(px(12.))
                                    .text_color(p.muted_foreground)
                                    .child(
                                        "Keep global Quick Ask active in the background when the main window is closed.",
                                    ),
                            ),
                    )
                    .child(
                        Switch::new("keep-in-tray-switch")
                            .checked(keep_in_tray)
                            .on_click(cx.listener(|this, checked: &bool, _, cx| {
                                this.set_keep_in_tray(*checked, cx);
                            })),
                    ),
            )
            // Active backend + portal trigger diagnostics
            .child(
                v_flex()
                    .id("global-hotkey-diagnostics-panel")
                    .test_support()
                    .aria_label("Global hotkey backend diagnostics")
                    .p(px(14.))
                    .border_t_1()
                    .border_color(p.border_subtle)
                    .gap(px(6.))
                    .child(
                        h_flex()
                            .items_center()
                            .justify_between()
                            .gap(px(12.))
                            .child(
                                div()
                                    .text_size(px(12.))
                                    .text_color(p.muted_foreground)
                                    .child("Active backend"),
                            )
                            .child(
                                div()
                                    .text_size(px(12.))
                                    .font_family(mono.clone())
                                    .text_color(p.foreground)
                                    .child(status.backend),
                            ),
                    )
                    .when_some(status.portal_trigger_description, |this, trigger| {
                        this.child(
                            h_flex()
                                .items_center()
                                .justify_between()
                                .gap(px(12.))
                                .child(
                                    div()
                                        .text_size(px(12.))
                                        .text_color(p.muted_foreground)
                                        .child("Portal trigger"),
                                )
                                .child(
                                    div()
                                        .text_size(px(12.))
                                        .font_family(mono.clone())
                                        .text_color(p.foreground)
                                        .child(trigger),
                                ),
                        )
                    })
                    .when_some(status.diagnostic, |this, diag| {
                        this.child(
                            div()
                                .text_size(px(12.))
                                .text_color(p.muted_foreground)
                                .child(format!("Diagnostic: {diag}")),
                        )
                    })
                    .when_some(status.fallback_instructions, |this, instructions| {
                        this.child(
                            div()
                                .p(px(10.))
                                .rounded(px(6.))
                                .bg(p.elevated)
                                .border_1()
                                .border_color(p.border_subtle)
                                .text_size(px(11.5))
                                .text_color(p.muted_foreground)
                                .child(instructions),
                        )
                    }),
            );

        let send_shortcut = match self.state.send_mode {
            SendMode::EnterSends => "↵",
            SendMode::ModEnterSends => platform_shortcut("⌘↵", "Ctrl+↵"),
        };
        let rows = [
            ("Command Palette", platform_shortcut("⌘K", "Ctrl+K")),
            ("Quick Ask Spotlight", current_shortcut_label.as_str()),
            ("New Conversation", platform_shortcut("⌘N", "Ctrl+N")),
            ("Send Prompt", send_shortcut),
            ("Slash Commands & Prompt Library", "/"),
            (
                "Toggle System Prompt Editor",
                platform_shortcut("⌘⇧S", "Ctrl+Shift+S"),
            ),
            (
                "Multi-Model Arena",
                platform_shortcut("⌘⇧A", "Ctrl+Shift+A"),
            ),
            ("Find in Chat", platform_shortcut("⌘F", "Ctrl+F")),
            ("Edit & Branch", platform_shortcut("⌘E", "Ctrl+E")),
            ("Stop Generation", platform_shortcut("⌘.", "Ctrl+.")),
            ("Toggle Sidebar", platform_shortcut("⌘B", "Ctrl+B")),
            ("Toggle Inspector", platform_shortcut("⌘I", "Ctrl+I")),
            ("Toggle Theme", platform_shortcut("⌘⇧T", "Ctrl+Shift+T")),
            ("Keyboard Cheat-Sheet", platform_shortcut("⌘/", "Ctrl+/")),
            ("Select Preset 1–9", platform_shortcut("⌘1–9", "Ctrl+1–9")),
            (
                "Zoom In / Out / Reset",
                platform_shortcut("⌘+ / ⌘- / ⌘0", "Ctrl++ / Ctrl+- / Ctrl+0"),
            ),
            (
                "Open New Workspace Window",
                platform_shortcut("⌘⇧N", "Ctrl+Shift+N"),
            ),
            ("Cycle Workspace Regions", "F6 / Shift+F6"),
            ("Dismiss Overlay / Cancel Edit", "Esc"),
        ];

        let mut card = v_flex()
            .w_full()
            .rounded(px(8.))
            .bg(p.surface)
            .border_1()
            .border_color(p.border)
            .overflow_hidden();

        for (idx, (label, shortcut)) in rows.into_iter().enumerate() {
            card = card.child(
                h_flex()
                    .h(px(36.))
                    .px(px(14.))
                    .when(idx > 0, |this| {
                        this.border_t_1().border_color(p.border_subtle)
                    })
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .text_size(px(13.))
                            .text_color(p.foreground)
                            .child(label),
                    )
                    .child(kbd_chip(shortcut, cx)),
            );
        }

        v_flex()
            .w_full()
            .gap(px(16.))
            .child(settings_page_heading(
                "Keybindings",
                "Global Quick Ask shortcut, Wayland portal diagnostics, and keyboard-first navigation.",
                p,
            ))
            .child(global_card)
            .child(card)
    }
}
