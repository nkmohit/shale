//! The list of keyboard shortcuts.

use gpui_kit::TestSupportExt as _;
use gpui_kit::base::FocusTrapElement as _;
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::{Icon, IconName, Sizable as _, h_flex, v_flex};
use gpui_kit::{
    Context, FontWeight, InteractiveElement as _, IntoElement, MouseButton, ParentElement as _,
    Styled as _, Window, div, prelude::*, px,
};

use crate::actions::{
    SHORTCUTS, ShortcutSection, ToggleKeyboardCheatSheet, platform_keystroke_label, shortcut_label,
};
use crate::state::{SendMode, ShaleUiState};
use crate::theme::{ShalePalette, kbd_chip, popover_shadow};
use crate::views::ShaleRootView;
use crate::views::a11y::AccessRole;

impl ShaleRootView {
    /// Renders the 2-column Keyboard Cheat-Sheet modal (`Cmd/Ctrl-/`) reflecting active `SendMode`.
    pub(crate) fn render_keyboard_cheatsheet(
        &self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let p = ShalePalette::from_app(cx);
        let render_section = |section: ShortcutSection, cx: &Context<Self>| {
            let rows = shortcut_reference_rows(section, &self.state);
            if rows.is_empty() {
                return None;
            }
            let mut col = v_flex().gap(px(6.)).child(
                div()
                    .text_size(px(11.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(p.tertiary)
                    .whitespace_nowrap()
                    .child(section.title().to_uppercase()),
            );
            for (label, keys) in rows {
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
                        .child(kbd_chip(keys, cx)),
                );
            }
            Some(col)
        };
        // Keep the card inside the window: 88px above it, 78px of header and footer, 24px below.
        let viewport_height: f32 = window.viewport_size().height.into();
        let body_max_height = px((viewport_height - 190.).max(120.));

        div()
            .id("shale-keyboard-cheatsheet")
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
                    this.close_keyboard_cheatsheet(window, cx);
                    // Otherwise whatever is behind the backdrop takes the restored focus.
                    window.prevent_default();
                }),
            )
            .child(
                v_flex()
                    .id("cheatsheet-modal-card")
                    .role(AccessRole::Dialog)
                    .aria_label("Keyboard shortcuts")
                    .test_support()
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
                        div()
                            .max_h(body_max_height)
                            .w_full()
                            .overflow_hidden()
                            .child(
                                v_flex()
                                    .id("cheatsheet-scroll")
                                    .max_h(body_max_height)
                                    .overflow_y_scrollbar()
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
                                                    .children(render_section(
                                                        ShortcutSection::Navigation,
                                                        cx,
                                                    ))
                                                    .children(render_section(
                                                        ShortcutSection::Appearance,
                                                        cx,
                                                    ))
                                                    .children(render_section(
                                                        ShortcutSection::MacApp,
                                                        cx,
                                                    )),
                                            )
                                            .child(
                                                v_flex()
                                                    .flex_1()
                                                    .min_w_0()
                                                    .gap(px(16.))
                                                    .children(render_section(
                                                        ShortcutSection::Composer,
                                                        cx,
                                                    ))
                                                    .children(render_section(
                                                        ShortcutSection::ToolApproval,
                                                        cx,
                                                    ))
                                                    .children(render_section(
                                                        ShortcutSection::Conversation,
                                                        cx,
                                                    ))
                                                    .children(render_section(
                                                        ShortcutSection::Artifacts,
                                                        cx,
                                                    )),
                                            ),
                                    ),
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
                            .children(
                                shortcut_label(&ToggleKeyboardCheatSheet)
                                    .map(|keys| kbd_chip(keys, cx)),
                            ),
                    )
                    .focus_trap("cheatsheet-modal-card", &self.dialog_overlay_focus),
            )
    }
}

/// Returns the `(label, keys)` rows that the cheat sheet and Settings list for `section`, which
/// can be empty on platforms where nothing in it has a shortcut.
///
/// Rows come from [`SHORTCUTS`]. The composer section also covers the keys that the text input
/// handles itself, which depend on the send mode of `state`.
pub(crate) fn shortcut_reference_rows(
    section: ShortcutSection,
    state: &ShaleUiState,
) -> Vec<(&'static str, String)> {
    let is_mac = cfg!(target_os = "macos");
    let mut rows: Vec<(&'static str, String)> = Vec::new();
    for shortcut in SHORTCUTS.iter().filter(|s| s.section == section) {
        if shortcut.label == "Quick Ask" {
            // The user can change the system-wide one.
            rows.extend(state.quick_ask_shortcut_rows());
        } else if let Some(keys) = shortcut.keys_label(is_mac) {
            rows.push((shortcut.label, keys));
        }
    }
    if section == ShortcutSection::Composer {
        let enter = platform_keystroke_label("enter", "enter");
        let newline = match state.send_mode {
            SendMode::EnterSends => {
                // Plain Enter sends in addition to the `SendPrompt` binding, which is listed first.
                if let Some((_, keys)) = rows.first_mut() {
                    *keys = format!("{enter} / {keys}");
                }
                platform_keystroke_label("shift-enter", "shift-enter")
            }
            SendMode::ModEnterSends => enter,
        };
        rows.insert(1, ("Insert Newline", newline));
        rows.push(("Slash Commands & Prompt Library", "/".to_owned()));
    }
    rows
}
