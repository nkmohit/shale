//! Settings tab for keyboard shortcuts.

use gpui_kit::TestSupportExt as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::{ActiveTheme as _, IconName, Sizable as _, h_flex, v_flex};
use gpui_kit::{
    Context, FontWeight, InteractiveElement as _, IntoElement, ParentElement as _, Styled as _,
    Window, div, prelude::*, px,
};
use shale_core::{DEFAULT_GLOBAL_QUICK_ASK_SHORTCUT, GlobalHotkeyState};

use crate::actions::ShortcutSection;
use crate::state::format_global_shortcut_display;
use crate::theme::{ShalePalette, kbd_chip};
use crate::views::ShaleRootView;
use crate::views::a11y::{AccessRole, AccessibleElementExt as _};
use crate::views::overlays::shortcut_reference_rows;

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
        let conflict = self.state.global_shortcut_conflict.clone().or_else(|| {
            let problem = self.state.saved_shortcut_problem()?;
            Some(format!(
                "The saved shortcut {} is not used. {problem} Quick Ask uses {} until you choose another one.",
                format_global_shortcut_display(&self.state.global_quick_ask_shortcut),
                format_global_shortcut_display(DEFAULT_GLOBAL_QUICK_ASK_SHORTCUT),
            ))
        });
        let current_shortcut_label =
            format_global_shortcut_display(&self.state.global_quick_ask_shortcut);

        let (status_label, status_bg, status_fg) = match status.state {
            GlobalHotkeyState::Active => ("Active", p.success.opacity(0.14), p.success_on_tint),
            GlobalHotkeyState::Degraded => ("Degraded", p.warning_tint(0.14), p.warning_on_tint),
            GlobalHotkeyState::PermissionDenied => (
                "Permission required",
                p.warning_tint(0.14),
                p.warning_on_tint,
            ),
            GlobalHotkeyState::Error => ("Error", p.danger.opacity(0.14), p.danger_on_tint),
            GlobalHotkeyState::Inactive => ("Not probed", p.elevated, p.muted_foreground),
        };

        let global_card = v_flex()
            .id("global-hotkey-settings-card")
            .role(AccessRole::Group)
            .test_support()
            .aria_label("Global Quick Ask shortcut and status")
            .w_full()
            .rounded(px(8.))
            .bg(p.surface)
            .border_1()
            .border_color(p.border)
            .overflow_hidden()
            // Header row: status + check-again button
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
                                            .child("Global Quick Ask shortcut"),
                                    )
                                    .child(
                                        div()
                                            .id("global-hotkey-status-badge")
                                            .test_support()
                                            .a11y_static_text(format!("Hotkey status: {status_label}"))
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
                                        "Open Quick Ask from any app with a system-wide shortcut. Works while Shale is open: closing the last window quits Shale.",
                                    ),
                            ),
                    )
                    .child(
                        Button::new("global-hotkey-refresh-btn")
                            .ghost()
                            .small()
                            .icon(IconName::RefreshCw)
                            .label("Check again")
                            .tooltip(if cfg!(target_os = "linux") {
                                "Check the desktop shortcut service again"
                            } else {
                                "Check the system shortcut again"
                            })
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
                                            .a11y_static_text(format!(
                                                "Current global shortcut: {current_shortcut_label}"
                                            ))
                                            .child(kbd_chip(current_shortcut_label, cx)),
                                    )
                                    .child(
                                        Button::new("global-hotkey-record-btn")
                                            .small()
                                            .when(recording, |btn| btn.primary())
                                            .when(!recording, |btn| btn.outline())
                                            .label(if recording {
                                                "Press keys… (Esc)"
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
                                .role(AccessRole::Group)
                                .test_support()
                                .aria_label("Global shortcut conflict")
                                .p(px(10.))
                                .rounded(px(6.))
                                .bg(p.danger.opacity(0.12))
                                .border_1()
                                .border_color(p.danger)
                                .text_size(px(12.))
                                .text_color(p.danger_on_tint)
                                .child(msg),
                        )
                    }),
            )
            // Active backend + trigger diagnostics
            .child(
                v_flex()
                    .id("global-hotkey-diagnostics-panel")
                    .role(AccessRole::Group)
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
                                    .child(status.backend.clone()),
                            ),
                    )
                    .when_some(status.portal_trigger_description, |this, trigger| {
                        let trigger_label =
                            hotkey_trigger_label(&status.backend, cfg!(target_os = "linux"));
                        this.child(
                            h_flex()
                                .items_center()
                                .justify_between()
                                .gap(px(12.))
                                .child(
                                    div()
                                        .text_size(px(12.))
                                        .text_color(p.muted_foreground)
                                        .child(trigger_label),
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

        let mut card = v_flex()
            .w_full()
            .rounded(px(8.))
            .bg(p.surface)
            .border_1()
            .border_color(p.border)
            .overflow_hidden();

        for (section_idx, section) in ShortcutSection::ALL.into_iter().enumerate() {
            let rows = shortcut_reference_rows(section, &self.state);
            if rows.is_empty() {
                continue;
            }
            card = card.child(
                div()
                    .px(px(14.))
                    .pt(px(12.))
                    .pb(px(6.))
                    .when(section_idx > 0, |this| {
                        this.border_t_1().border_color(p.border_subtle)
                    })
                    .text_size(px(11.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(p.tertiary)
                    .child(section.title().to_uppercase()),
            );
            for (label, keys) in rows {
                card = card.child(
                    h_flex()
                        .h(px(36.))
                        .px(px(14.))
                        .border_t_1()
                        .border_color(p.border_subtle)
                        .items_center()
                        .justify_between()
                        .child(
                            div()
                                .text_size(px(13.))
                                .text_color(p.foreground)
                                .child(label),
                        )
                        .child(kbd_chip(keys, cx)),
                );
            }
        }

        v_flex()
            .w_full()
            .gap(px(16.))
            .child(settings_page_heading(
                "Keyboard shortcuts",
                "Quick Ask shortcut and keyboard navigation.",
                p,
            ))
            .child(global_card)
            .child(card)
    }
}

/// Returns a platform-appropriate label for the active global shortcut trigger diagnostic.
pub(crate) fn hotkey_trigger_label(backend: &str, is_linux: bool) -> &'static str {
    if is_linux && backend.to_ascii_lowercase().contains("portal") {
        "Portal trigger"
    } else {
        "System trigger"
    }
}

#[cfg(test)]
mod tests {
    use super::hotkey_trigger_label;

    #[test]
    fn hotkey_trigger_label_gates_portal_wording_to_linux_portal_backends() {
        assert_eq!(
            hotkey_trigger_label("Wayland XDG GlobalShortcuts Portal", true),
            "Portal trigger"
        );
        assert_eq!(hotkey_trigger_label("X11 XGrabKey", true), "System trigger");
        assert_eq!(
            hotkey_trigger_label("Wayland XDG GlobalShortcuts Portal", false),
            "System trigger"
        );
        assert_eq!(
            hotkey_trigger_label("macOS Carbon RegisterEventHotKey", false),
            "System trigger"
        );
        assert_eq!(
            hotkey_trigger_label("Windows RegisterHotKey", false),
            "System trigger"
        );
    }
}
