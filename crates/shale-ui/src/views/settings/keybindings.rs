//! Settings tab for keyboard shortcuts.

use gpui_kit::TestSupportExt as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::{ActiveTheme as _, IconName, Sizable as _, h_flex, v_flex};
use gpui_kit::{
    Context, FontWeight, InteractiveElement as _, IntoElement, ParentElement as _, SharedString,
    Styled as _, Window, div, prelude::*, px,
};
use shale_core::{DEFAULT_GLOBAL_QUICK_ASK_SHORTCUT, GlobalHotkeyState};

use crate::actions::{
    SHORTCUTS, ShortcutSection, action_default_disabled_by, action_is_overridden,
    action_unbound_by, default_shortcut_label, display_label_for_action, live_action_key_labels,
};
use crate::state::format_global_shortcut_display;
use crate::theme::{ShalePalette, kbd_chip};
use crate::views::ShaleRootView;
use crate::views::a11y::{AccessRole, AccessibleElementExt as _};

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
                                    .flex_wrap()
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
                                    .flex_wrap()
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
                                                this.state.recording_in_app_action = None;
                                                this.state.in_app_shortcut_conflict = None;
                                                this.state.recording_global_shortcut =
                                                    !this.state.recording_global_shortcut;
                                                if this.state.recording_global_shortcut {
                                                    this.focus_handle.focus(window, cx);
                                                    this.state
                                                        .announce_keybinding_recording_global();
                                                } else {
                                                    this.state
                                                        .announce_keybinding_recording_canceled();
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
                            .flex_wrap()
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
                                .flex_wrap()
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

        let has_overrides = !self.state.keybindings.is_empty();
        let has_file_keybindings = !self.state.file_keybindings.is_empty();
        let in_app_conflict = self.state.in_app_shortcut_conflict.clone();
        let recording_action = self.state.recording_in_app_action.clone();
        let mut card = v_flex()
            .id("in-app-keybindings-card")
            .role(AccessRole::Group)
            .test_support()
            .aria_label("In-app keyboard shortcuts")
            .w_full()
            .rounded(px(8.))
            .bg(p.surface)
            .border_1()
            .border_color(p.border)
            .overflow_hidden()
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
                                div()
                                    .text_size(px(13.))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(p.foreground)
                                    .child("In-app shortcuts"),
                            )
                            .child(
                                div()
                                    .text_size(px(12.))
                                    .text_color(p.muted_foreground)
                                    .child(if recording_action.is_some() {
                                        "Press a modifier + key combination (or a function key). Esc cancels."
                                    } else {
                                        "Click Record to customize or Unbind to clear any in-app shortcut. Overrides apply immediately and save to your preferences."
                                    }),
                            ),
                    )
                    .when(has_overrides, |this| {
                        this.child(
                            Button::new("keybindings-reset-all-btn")
                                .ghost()
                                .small()
                                .label(if has_file_keybindings {
                                    "Reset saved overrides"
                                } else {
                                    "Reset all defaults"
                                })
                                .tooltip(if has_file_keybindings {
                                    "Clear saved overrides and fall back to keymap.json or default shortcuts"
                                } else {
                                    "Restore all built-in default shortcuts"
                                })
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.reset_all_in_app_shortcuts(cx);
                                })),
                        )
                    }),
            )
            .when_some(in_app_conflict, |this, msg| {
                this.child(
                    div()
                        .px(px(14.))
                        .pb(px(12.))
                        .child(
                            div()
                                .id("in-app-hotkey-conflict-banner")
                                .role(AccessRole::Group)
                                .test_support()
                                .aria_label("In-app shortcut conflict")
                                .p(px(10.))
                                .rounded(px(6.))
                                .bg(p.danger.opacity(0.12))
                                .border_1()
                                .border_color(p.danger)
                                .text_size(px(12.))
                                .text_color(p.danger_on_tint)
                                .child(msg),
                        ),
                )
            });

        for section in ShortcutSection::ALL {
            if section == ShortcutSection::MacApp && !cfg!(target_os = "macos") {
                continue;
            }
            let shortcuts: Vec<_> = SHORTCUTS.iter().filter(|s| s.section == section).collect();
            if shortcuts.is_empty() {
                continue;
            }
            card = card.child(
                div()
                    .px(px(14.))
                    .pt(px(12.))
                    .pb(px(6.))
                    .border_t_1()
                    .border_color(p.border_subtle)
                    .text_size(px(11.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(p.tertiary)
                    .child(section.title().to_uppercase()),
            );
            for shortcut in shortcuts {
                for action_keys in shortcut.actions {
                    let action_name = action_keys.name();
                    let label = display_label_for_action(shortcut, action_name);
                    let live_labels = live_action_key_labels(cx, (action_keys.build)().as_ref());
                    let is_bound = !live_labels.is_empty();
                    let keys_display = if is_bound {
                        live_labels.join(" / ")
                    } else {
                        "Unbound".to_owned()
                    };
                    let default_key = default_shortcut_label(action_name);
                    let is_custom = action_is_overridden(&self.state.keybindings, action_name);
                    let is_custom_unbound = !is_custom
                        && !is_bound
                        && action_unbound_by(
                            &self.state.keybindings,
                            &self.state.file_keybindings,
                            action_name,
                        );
                    let is_file = !is_custom
                        && !is_custom_unbound
                        && (action_is_overridden(&self.state.file_keybindings, action_name)
                            || (!is_bound
                                && default_key.is_some()
                                && action_default_disabled_by(
                                    &self.state.file_keybindings,
                                    action_name,
                                )));
                    let has_badge = is_custom || is_custom_unbound || is_file;
                    let is_recording = recording_action.as_deref() == Some(action_name);
                    let default_hint = has_badge.then_some(default_key).flatten();

                    let row_id = SharedString::from(format!("keybinding-row-{action_name}"));
                    let chip_id = SharedString::from(format!("keybinding-chip-{action_name}"));
                    let record_id = SharedString::from(format!("keybinding-record-{action_name}"));
                    let unbind_id = SharedString::from(format!("keybinding-unbind-{action_name}"));
                    let reset_id = SharedString::from(format!("keybinding-reset-{action_name}"));
                    let record_action = action_name.to_owned();
                    let unbind_action = action_name.to_owned();
                    let record_label = label.clone();
                    let reset_action = action_name.to_owned();
                    let record_a11y = if is_recording {
                        format!("Stop recording shortcut for {label}")
                    } else {
                        format!("Record shortcut for {label}")
                    };
                    let unbind_a11y = format!("Unbind shortcut for {label}");
                    let reset_a11y = format!("Reset shortcut for {label}");

                    card = card.child(
                        h_flex()
                            .id(row_id)
                            .test_support()
                            .w_full()
                            .min_h(px(40.))
                            .px(px(14.))
                            .py(px(6.))
                            .gap(px(10.))
                            .border_t_1()
                            .border_color(p.border_subtle)
                            .items_center()
                            .justify_between()
                            .flex_wrap()
                            .child(
                                v_flex()
                                    .gap(px(2.))
                                    .min_w_0()
                                    .flex_1()
                                    .child(
                                        h_flex()
                                            .gap(px(6.))
                                            .items_center()
                                            .flex_wrap()
                                            .child(
                                                div()
                                                    .text_size(px(13.))
                                                    .text_color(p.foreground)
                                                    .truncate()
                                                    .child(label.clone()),
                                            )
                                            .when(has_badge, |this| {
                                                this.child(
                                                    div()
                                                        .px(px(6.))
                                                        .py(px(1.))
                                                        .rounded(px(999.))
                                                        .bg(p.elevated)
                                                        .border_1()
                                                        .border_color(p.border_subtle)
                                                        .text_size(px(10.5))
                                                        .font_weight(FontWeight::MEDIUM)
                                                        .text_color(p.muted_foreground)
                                                        .child(if is_custom || is_custom_unbound {
                                                            "Custom"
                                                        } else {
                                                            "keymap.json"
                                                        }),
                                                )
                                            }),
                                    )
                                    .when_some(default_hint, |this, default_key| {
                                        this.child(
                                            div()
                                                .text_size(px(11.))
                                                .text_color(p.tertiary)
                                                .child(format!("Default: {default_key}")),
                                        )
                                    }),
                            )
                            .child(
                                h_flex()
                                    .items_center()
                                    .gap(px(6.))
                                    .flex_wrap()
                                    .flex_shrink_0()
                                    .child(
                                        div()
                                            .id(chip_id)
                                            .test_support()
                                            .a11y_static_text(format!("{label}: {keys_display}"))
                                            .child(kbd_chip(keys_display, cx)),
                                    )
                                    .child(
                                        Button::new(record_id)
                                            .small()
                                            .when(is_recording, |btn| btn.primary())
                                            .when(!is_recording, |btn| btn.outline())
                                            .label(if is_recording {
                                                "Press keys… (Esc)"
                                            } else {
                                                "Record"
                                            })
                                            .accessibility_label(record_a11y)
                                            .on_click(cx.listener(move |this, _, window, cx| {
                                                this.state.recording_global_shortcut = false;
                                                this.state.in_app_shortcut_conflict = None;
                                                if this.state.recording_in_app_action.as_deref()
                                                    == Some(record_action.as_str())
                                                {
                                                    this.state.recording_in_app_action = None;
                                                    this.state
                                                        .announce_keybinding_recording_canceled();
                                                } else {
                                                    this.state.recording_in_app_action =
                                                        Some(record_action.clone());
                                                    this.focus_handle.focus(window, cx);
                                                    this.state
                                                        .announce_keybinding_recording_action(
                                                            &record_label,
                                                        );
                                                }
                                                cx.notify();
                                            })),
                                    )
                                    .when(is_bound, |this| {
                                        this.child(
                                            Button::new(unbind_id)
                                                .ghost()
                                                .small()
                                                .label("Unbind")
                                                .accessibility_label(unbind_a11y)
                                                .tooltip("Clear shortcut binding")
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    this.unbind_in_app_shortcut(&unbind_action, cx);
                                                })),
                                        )
                                    })
                                    .when(is_custom || is_custom_unbound, |this| {
                                        this.child(
                                            Button::new(reset_id)
                                                .ghost()
                                                .small()
                                                .label("Reset")
                                                .accessibility_label(reset_a11y)
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    this.reset_in_app_shortcut(&reset_action, cx);
                                                })),
                                        )
                                    }),
                            ),
                    );
                }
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
