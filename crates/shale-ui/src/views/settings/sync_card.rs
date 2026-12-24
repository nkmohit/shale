//! The sync card on the data tab.

use gpui_kit::TestSupportExt as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::Input;
use gpui_kit::component::{Disableable as _, IconName, Sizable as _, h_flex, v_flex};
use gpui_kit::{
    Context, FontWeight, InteractiveElement as _, IntoElement, ParentElement as _, SharedString,
    Styled as _, div, prelude::*, px,
};
use shale_core::AppCommand;

use crate::theme::ShalePalette;
use crate::views::ShaleRootView;
use crate::views::a11y::{AccessRole, AccessibleElementExt as _};

impl ShaleRootView {
    /// Opt-in multi-device sync: setup form while off, status and controls while on.
    pub(super) fn render_sync_card(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let p = ShalePalette::from_app(cx);
        let status = &self.state.sync_status;
        let note = |text: SharedString| {
            div()
                .text_size(px(12.))
                .text_color(p.muted_foreground)
                .child(text)
        };
        let passphrase_field = || {
            Input::new(self.sync_passphrase_input())
                .id("settings-sync-passphrase-input")
                .small()
                .aria_label("Sync passphrase")
        };

        let card = v_flex()
            .id("settings-sync-card")
            .test_support()
            .role(AccessRole::Group)
            .aria_label("Multi-device sync")
            .w_full()
            .p(px(16.))
            .gap(px(10.))
            .rounded(px(8.))
            .bg(p.surface)
            .border_1()
            .border_color(p.border)
            .child(
                div()
                    .text_size(px(13.5))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(p.foreground)
                    .child("Multi-Device Sync"),
            );

        let Some(folder) = status.folder_path.clone() else {
            return card
                .child(note(
                    "Off by default. Keeps chats, folders, presets, prompts, and general settings in step through a folder you own (Dropbox, iCloud Drive, Syncthing). Files are encrypted with your passphrase before they are written. API keys and MCP servers are never synced."
                        .into(),
                ))
                .child(
                    Input::new(self.sync_folder_input())
                        .id("settings-sync-folder-input")
                        .small()
                        .aria_label("Sync folder path"),
                )
                .child(
                    h_flex()
                        .w_full()
                        .gap(px(8.))
                        .items_center()
                        .child(div().flex_1().min_w_0().child(passphrase_field()))
                        .child(
                            Button::new("settings-sync-enable-btn")
                                .primary()
                                .small()
                                .label("Turn on sync")
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.submit_enable_sync(window, cx);
                                })),
                        ),
                )
                .child(note(
                    "Use the same folder and passphrase on every device. A forgotten passphrase cannot be recovered."
                        .into(),
                ));
        };

        let state_text = if status.in_progress {
            "Syncing...".to_owned()
        } else {
            match status.last_synced_at {
                Some(at) => format!("Last synced {}", at.format("%Y-%m-%d %H:%M UTC")),
                None => "Not synced yet".to_owned(),
            }
        };
        let state_text = if status.waiting_devices > 0 && !status.in_progress {
            format!("{state_text}. Waiting for files from other devices to arrive.")
        } else {
            state_text
        };
        card.child(note(folder.into()))
            .child(
                div()
                    .id("settings-sync-status")
                    .test_support()
                    .a11y_static_text(state_text.clone())
                    .text_size(px(12.))
                    .text_color(p.foreground)
                    .child(state_text),
            )
            .when_some(status.problem.clone(), |this, problem| {
                this.child(
                    div()
                        .id("settings-sync-problem")
                        .test_support()
                        .a11y_static_text(problem.clone())
                        .text_size(px(12.))
                        .text_color(p.danger)
                        .child(problem),
                )
                .child(
                    h_flex()
                        .w_full()
                        .gap(px(8.))
                        .items_center()
                        .child(div().flex_1().min_w_0().child(passphrase_field()))
                        .child(
                            Button::new("settings-sync-unlock-btn")
                                .outline()
                                .small()
                                .label("Enter passphrase again")
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.submit_enable_sync(window, cx);
                                })),
                        ),
                )
            })
            .child(
                h_flex()
                    .gap(px(8.))
                    .child(
                        Button::new("settings-sync-now-btn")
                            .primary()
                            .small()
                            .icon(IconName::RefreshCw)
                            .label("Sync now")
                            .disabled(status.in_progress)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.emit_command(AppCommand::SyncNow);
                                cx.notify();
                            })),
                    )
                    .child(
                        Button::new("settings-sync-disable-btn")
                            .outline()
                            .small()
                            .label("Turn off sync")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.emit_command(AppCommand::DisableSync);
                                cx.notify();
                            })),
                    ),
            )
    }
}
