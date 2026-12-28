//! Confirmation dialog for OS-routed document imports and `shale://mcp/install` links.
//!
//! Nothing is imported or added until the user explicitly confirms; Cancel is
//! focused by default, Escape cancels (dropping any transient MCP secrets held
//! in the engine), and double-clicks that open the dialog are ignored.

use gpui_kit::TestSupportExt as _;
use gpui_kit::base::FocusTrapElement as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::{Icon, IconName, Sizable as _, h_flex, v_flex};
use gpui_kit::{
    ClickEvent, Context, FontWeight, InteractiveElement as _, IntoElement, MouseButton,
    ParentElement as _, Styled as _, Window, div, prelude::*, px,
};
use shale_core::{AppCommand, ImportFileKind, McpTransport, OpenUiAction, SettingsSection};

use crate::state::{AppMode, PendingOpenConfirm, SettingsTab};
use crate::theme::{ShalePalette, popover_shadow};
use crate::views::ShaleRootView;
use crate::views::a11y::{AccessRole, AccessibleElementExt as _};

/// Maximum queued open-target confirmation modals retained in one window.
pub(super) const MAX_PENDING_OPEN_CONFIRMS: usize = 16;

fn settings_tab_for_section(section: SettingsSection) -> SettingsTab {
    match section {
        SettingsSection::General => SettingsTab::General,
        SettingsSection::Providers => SettingsTab::Providers,
        SettingsSection::Mcp => SettingsTab::Mcp,
        SettingsSection::Appearance => SettingsTab::Appearance,
        SettingsSection::Presets => SettingsTab::Presets,
        SettingsSection::Prompts => SettingsTab::Prompts,
        SettingsSection::Keybindings => SettingsTab::Keybindings,
        SettingsSection::UsageCost => SettingsTab::UsageCost,
        SettingsSection::Data => SettingsTab::Data,
    }
}

impl ShaleRootView {
    /// Applies a safe, non-mutating navigation action from a validated `shale://` URL.
    ///
    /// Prompts are only prefilled into inputs and are NEVER auto-sent.
    pub(crate) fn apply_open_url_action(
        &mut self,
        action: OpenUiAction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match action {
            OpenUiAction::OpenWindow => {}
            OpenUiAction::QuickAsk { prompt } => {
                self.open_quick_ask(window, cx);
                if let Some(prompt) = prompt {
                    let input = self.ensure_quick_ask_input(window, cx);
                    input.update(cx, |s, cx| {
                        s.set_value(prompt.clone(), window, cx);
                        s.focus(window, cx);
                    });
                    self.apply_quick_ask_edit(prompt);
                }
            }
            OpenUiAction::NewChat { prompt } => {
                self.set_mode(AppMode::Chat, window, cx);
                self.create_new_chat(window, cx);
                if let Some(prompt) = prompt {
                    self.composer_input.update(cx, |s, cx| {
                        s.set_value(prompt, window, cx);
                        s.focus(window, cx);
                    });
                }
            }
            OpenUiAction::OpenConversation { conversation_id } => {
                self.set_mode(AppMode::Chat, window, cx);
                self.emit_command(AppCommand::SelectConversation { conversation_id });
            }
            OpenUiAction::OpenSettings { tab } => {
                self.set_mode(AppMode::Settings, window, cx);
                if let Some(section) = tab {
                    let target_tab = settings_tab_for_section(section);
                    self.state.settings_tab = target_tab;
                    self.ensure_settings_tab_inputs(target_tab, window, cx);
                }
            }
        }
        cx.notify();
    }

    /// Queues an import or MCP-install confirmation modal, focusing Cancel when
    /// it becomes the front dialog. Returns `false` if the queue was full and
    /// the proposal was dropped.
    pub(crate) fn enqueue_open_confirm(
        &mut self,
        confirm: PendingOpenConfirm,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.state.pending_open_confirm.len() >= MAX_PENDING_OPEN_CONFIRMS {
            if let PendingOpenConfirm::McpInstall(proposal) = confirm {
                self.emit_command(AppCommand::CancelMcpInstall {
                    proposal_id: proposal.proposal_id,
                });
            }
            self.state.push_notification(
                shale_core::NotificationLevel::Warning,
                "Too many pending prompts",
                "Review or cancel the open import or MCP prompts before opening another link.",
            );
            cx.notify();
            return false;
        }
        let was_empty = self.state.pending_open_confirm.is_empty();
        self.state.pending_open_confirm.push_back(confirm);
        if was_empty {
            self.open_confirm_previous_focus = window.focused(cx);
            self.open_confirm_cancel_focus.focus(window, cx);
        }
        cx.notify();
        true
    }

    /// Cancels the front open-target confirmation dialog and notifies the engine
    /// to drop any transient MCP secrets.
    pub(crate) fn cancel_open_confirm(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(PendingOpenConfirm::McpInstall(proposal)) =
            self.state.pending_open_confirm.pop_front()
        {
            self.emit_command(AppCommand::CancelMcpInstall {
                proposal_id: proposal.proposal_id,
            });
        }
        self.restore_open_confirm_focus(window, cx);
        cx.notify();
    }

    fn confirm_import_chats(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(PendingOpenConfirm::ImportFile(proposal)) =
            self.state.pending_open_confirm.pop_front()
        {
            self.emit_command(AppCommand::ImportAuto {
                source_path: proposal.path,
                expected_file: proposal.expected_file,
            });
        }
        self.restore_open_confirm_focus(window, cx);
        cx.notify();
    }

    fn confirm_import_external_config(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(PendingOpenConfirm::ImportFile(proposal)) =
            self.state.pending_open_confirm.pop_front()
        {
            self.emit_command(AppCommand::ImportExternalConfig {
                source_path: proposal.path,
                expected_file: proposal.expected_file,
            });
        }
        self.restore_open_confirm_focus(window, cx);
        cx.notify();
    }

    fn confirm_mcp_install(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(PendingOpenConfirm::McpInstall(proposal)) =
            self.state.pending_open_confirm.pop_front()
        {
            self.emit_command(AppCommand::ConfirmMcpInstall {
                proposal_id: proposal.proposal_id,
            });
            self.set_mode(AppMode::Settings, window, cx);
            self.state.settings_tab = SettingsTab::Mcp;
            self.ensure_settings_tab_inputs(SettingsTab::Mcp, window, cx);
        }
        self.restore_open_confirm_focus(window, cx);
        cx.notify();
    }

    fn restore_open_confirm_focus(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.state.pending_open_confirm.is_empty() {
            match self.open_confirm_previous_focus.take() {
                Some(prev) => prev.focus(window, cx),
                None => self.focus_handle.focus(window, cx),
            }
        } else {
            self.open_confirm_cancel_focus.focus(window, cx);
        }
    }

    pub(crate) fn render_open_confirm(
        &self,
        pending: &PendingOpenConfirm,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let p = ShalePalette::from_app(cx);
        let (title, body, actions) = match pending {
            PendingOpenConfirm::ImportFile(proposal) => {
                let is_json = proposal
                    .file_name
                    .rsplit_once('.')
                    .is_some_and(|(_, ext)| ext.eq_ignore_ascii_case("json"));
                let body = v_flex()
                    .w_full()
                    .min_w_0()
                    .gap(px(6.))
                    .child(
                        div()
                            .id("open-confirm-message")
                            .test_support()
                            .w_full()
                            .min_w_0()
                            .a11y_static_text(proposal.summary.clone())
                            .text_size(px(12.5))
                            .text_color(p.muted_foreground)
                            .child(proposal.summary.clone()),
                    )
                    .child(
                        div()
                            .w_full()
                            .min_w_0()
                            .text_size(px(12.))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(p.foreground)
                            .child(proposal.file_name.clone()),
                    )
                    .child(
                        div()
                            .w_full()
                            .min_w_0()
                            .text_size(px(11.))
                            .text_color(p.tertiary)
                            .child(proposal.path.clone()),
                    );

                let mut btns = h_flex().gap(px(8.)).flex_wrap().justify_end().child(
                    Button::new("open-confirm-cancel")
                        .outline()
                        .small()
                        .label("Cancel")
                        .track_focus(&self.open_confirm_cancel_focus)
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.cancel_open_confirm(window, cx);
                        })),
                );
                if is_json {
                    let config_btn = Button::new("open-confirm-import-config")
                        .small()
                        .label("Import MCP / IDE config")
                        .on_click(cx.listener(|this, event: &ClickEvent, window, cx| {
                            if event.click_count() > 1 {
                                return;
                            }
                            this.confirm_import_external_config(window, cx);
                        }));
                    let chats_btn = Button::new("open-confirm-import-chats")
                        .small()
                        .label("Import chats")
                        .on_click(cx.listener(|this, event: &ClickEvent, window, cx| {
                            if event.click_count() > 1 {
                                return;
                            }
                            this.confirm_import_chats(window, cx);
                        }));
                    match proposal.suggested_kind {
                        ImportFileKind::ExternalConfig => {
                            btns = btns.child(chats_btn.outline()).child(config_btn.primary());
                        }
                        ImportFileKind::ChatArchive => {
                            btns = btns.child(config_btn.outline()).child(chats_btn.primary());
                        }
                        ImportFileKind::Ambiguous => {
                            btns = btns.child(config_btn.outline()).child(chats_btn.outline());
                        }
                    }
                } else {
                    btns = btns.child(
                        Button::new("open-confirm-import-chats")
                            .primary()
                            .small()
                            .label("Import chats")
                            .on_click(cx.listener(|this, event: &ClickEvent, window, cx| {
                                if event.click_count() > 1 {
                                    return;
                                }
                                this.confirm_import_chats(window, cx);
                            })),
                    );
                }
                ("Import file?", body, btns)
            }
            PendingOpenConfirm::McpInstall(proposal) => {
                let transport_detail = match &proposal.transport {
                    McpTransport::Stdio { command, args, .. } => {
                        let args_text = if args.is_empty() {
                            String::new()
                        } else {
                            format!(" {}", args.join(" "))
                        };
                        format!("Command: {command}{args_text}")
                    }
                    McpTransport::Http { url, .. } => format!("Endpoint: {url}"),
                };
                let mut body = v_flex()
                    .w_full()
                    .min_w_0()
                    .gap(px(6.))
                    .child(
                        div()
                            .id("open-confirm-message")
                            .test_support()
                            .w_full()
                            .min_w_0()
                            .a11y_static_text(
                                "This link asks Shale to add an MCP server. It will be added turned off so you can review it in Settings before it runs or connects.",
                            )
                            .text_size(px(12.5))
                            .text_color(p.muted_foreground)
                            .child(
                                "This link asks Shale to add an MCP server. It will be added turned off so you can review it in Settings before it runs or connects.",
                            ),
                    )
                    .child(
                        div()
                            .w_full()
                            .min_w_0()
                            .text_size(px(12.))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(p.foreground)
                            .child(format!("{} ({})", proposal.name, proposal.server_id)),
                    )
                    .child(
                        div()
                            .w_full()
                            .min_w_0()
                            .text_size(px(11.5))
                            .text_color(p.tertiary)
                            .child(transport_detail),
                    );
                if !proposal.secret_names.is_empty() {
                    body = body.child(
                        div()
                            .w_full()
                            .min_w_0()
                            .text_size(px(11.))
                            .text_color(p.muted_foreground)
                            .child(format!(
                                "Credentials moved to keychain (values hidden): {}",
                                proposal.secret_names.join(", ")
                            )),
                    );
                }
                for warning in proposal.warnings.iter().take(4) {
                    body = body.child(
                        div()
                            .w_full()
                            .min_w_0()
                            .text_size(px(11.))
                            .text_color(p.warning)
                            .child(warning.clone()),
                    );
                }
                let btns = h_flex()
                    .gap(px(8.))
                    .flex_wrap()
                    .justify_end()
                    .child(
                        Button::new("open-confirm-cancel")
                            .outline()
                            .small()
                            .label("Cancel")
                            .track_focus(&self.open_confirm_cancel_focus)
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.cancel_open_confirm(window, cx);
                            })),
                    )
                    .child(
                        Button::new("open-confirm-mcp-add")
                            .primary()
                            .small()
                            .label("Add (disabled)")
                            .on_click(cx.listener(|this, event: &ClickEvent, window, cx| {
                                if event.click_count() > 1 {
                                    return;
                                }
                                this.confirm_mcp_install(window, cx);
                            })),
                    );
                ("Add MCP server?", body, btns)
            }
        };

        let card = v_flex()
            .id("open-confirm-card")
            .role(AccessRole::AlertDialog)
            .aria_label(title)
            .w_full()
            .min_w_0()
            .max_w(px(460.))
            .max_h_full()
            .overflow_hidden()
            .p(px(18.))
            .gap(px(12.))
            .rounded(px(12.))
            .bg(p.popover)
            .border_1()
            .border_color(p.border)
            .shadow(popover_shadow(p))
            .on_mouse_down(MouseButton::Left, |_, _, cx| {
                cx.stop_propagation();
            })
            .child(
                h_flex()
                    .flex_shrink_0()
                    .gap(px(8.))
                    .items_center()
                    .min_w_0()
                    .child(
                        Icon::new(IconName::TriangleAlert)
                            .small()
                            .flex_shrink_0()
                            .text_color(p.warning),
                    )
                    .child(
                        div()
                            .min_w_0()
                            .text_size(px(14.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(p.foreground)
                            .child(title),
                    ),
            )
            .child(
                div()
                    .id("open-confirm-body")
                    .flex_1()
                    .min_h_0()
                    .min_w_0()
                    .w_full()
                    .overflow_y_scroll()
                    .overflow_x_hidden()
                    .child(body),
            )
            .child(div().flex_shrink_0().w_full().min_w_0().child(actions))
            .focus_trap("open-confirm-focus-trap", &self.open_confirm_focus);

        div()
            .id("shale-open-confirm")
            .test_support()
            .absolute()
            .inset_0()
            .occlude()
            .bg(p.overlay_backdrop())
            .flex()
            .justify_center()
            .items_center()
            .p(px(16.))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, window, cx| {
                    this.cancel_open_confirm(window, cx);
                }),
            )
            .child(card)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use gpui_kit::base::Root;
    use gpui_kit::test::TestWindowExt as _;
    use gpui_kit::{TestAppContext, px, size};
    use shale_core::{CoreEvent, McpInstallProposal};

    use super::*;
    use crate::state::ShaleUiState;

    fn mount_recording(
        cx: &mut TestAppContext,
    ) -> (
        gpui_kit::WindowHandle<Root>,
        gpui_kit::Entity<ShaleRootView>,
        Arc<Mutex<Vec<AppCommand>>>,
    ) {
        cx.update(gpui_kit::init);
        let cmds = Arc::new(Mutex::new(Vec::new()));
        let recorded = Arc::clone(&cmds);
        let mut root = None;
        let handle = cx.open_window(size(px(1280.), px(800.)), |window, cx| {
            let view = cx.new(|cx| {
                ShaleRootView::with_state(
                    ShaleUiState::default(),
                    Arc::new(move |cmd| {
                        recorded.lock().expect("lock cmds").push(cmd);
                    }),
                    window,
                    cx,
                )
            });
            root = Some(view.clone());
            Root::new(view, window, cx)
        });
        (handle, root.expect("view"), cmds)
    }

    #[gpui_kit::test]
    fn url_prompt_prefills_without_sending_and_cancel_emits_cancel_mcp_install(
        cx: &mut TestAppContext,
    ) {
        let (handle, view, cmds) = mount_recording(cx);
        let win_id = view.read_with(cx, |v, _| v.state.window_id);

        // NewChat prompt prefills composer only; never emits SendMessage / StartConversation.
        cx.update_window(handle.into(), |_, window, cx| {
            view.update(cx, |v, cx| {
                v.apply_core_event(
                    CoreEvent::OpenUrlActionRequested {
                        window_id: Some(win_id),
                        action: OpenUiAction::NewChat {
                            prompt: Some("Draft only".to_owned()),
                        },
                    },
                    window,
                    cx,
                );
                assert_eq!(v.composer_input.read(cx).value(), "Draft only");
            });
        })
        .expect("update window");
        assert!(cmds.lock().expect("cmds").iter().all(|cmd| !matches!(
            cmd,
            AppCommand::SendMessage { .. }
                | AppCommand::StartConversation { .. }
                | AppCommand::RunQuickAsk { .. }
        )));

        // McpInstallProposed queues modal without confirming; cancel notifies engine.
        cx.update_window(handle.into(), |_, window, cx| {
            view.update(cx, |v, cx| {
                v.apply_core_event(
                    CoreEvent::McpInstallProposed {
                        window_id: Some(win_id),
                        proposal: McpInstallProposal {
                            proposal_id: "p-1".to_owned(),
                            server_id: "demo".to_owned(),
                            name: "Demo".to_owned(),
                            transport: McpTransport::Http {
                                url: "https://mcp.example.com/mcp".to_owned(),
                                headers: Default::default(),
                            },
                            secret_names: Vec::new(),
                            warnings: Vec::new(),
                        },
                    },
                    window,
                    cx,
                );
                assert_eq!(v.state.pending_open_confirm.len(), 1);
                assert!(v.has_modal_overlay_open());
                v.cancel_open_confirm(window, cx);
                assert!(v.state.pending_open_confirm.is_empty());
            });
        })
        .expect("update window");
        assert!(cmds.lock().expect("cmds").iter().any(|cmd| matches!(
            cmd,
            AppCommand::CancelMcpInstall { proposal_id } if proposal_id == "p-1"
        )));
    }

    #[gpui_kit::test]
    fn escape_cancels_open_confirm_before_pending_delete(cx: &mut TestAppContext) {
        let (handle, view, cmds) = mount_recording(cx);
        let win_id = view.read_with(cx, |v, _| v.state.window_id);

        cx.update_window(handle.into(), |_, window, cx| {
            view.update(cx, |v, cx| {
                v.request_delete(
                    crate::state::DeleteTarget::McpServer {
                        server_id: "srv-1".to_owned(),
                    },
                    "Server 1",
                    window,
                    cx,
                );
                v.apply_core_event(
                    CoreEvent::McpInstallProposed {
                        window_id: Some(win_id),
                        proposal: McpInstallProposal {
                            proposal_id: "p-z".to_owned(),
                            server_id: "demo".to_owned(),
                            name: "Demo".to_owned(),
                            transport: McpTransport::Http {
                                url: "https://mcp.example.com/mcp".to_owned(),
                                headers: Default::default(),
                            },
                            secret_names: Vec::new(),
                            warnings: Vec::new(),
                        },
                    },
                    window,
                    cx,
                );
                assert!(v.state.pending_delete.is_some());
                assert_eq!(v.state.pending_open_confirm.len(), 1);
            });
            window.render_frame(cx);

            // First Escape closes the topmost open_confirm modal, not pending_delete behind it.
            window.press("escape", cx);
            window.render_frame(cx);
            view.read_with(cx, |v, _| {
                assert!(
                    v.state.pending_open_confirm.is_empty(),
                    "first Escape must dismiss open_confirm"
                );
                assert!(
                    v.state.pending_delete.is_some(),
                    "pending_delete behind open_confirm must stay open"
                );
            });

            // Second Escape closes pending_delete.
            window.press("escape", cx);
            window.render_frame(cx);
            view.read_with(cx, |v, _| {
                assert!(
                    v.state.pending_delete.is_none(),
                    "second Escape must dismiss pending_delete"
                );
            });
        })
        .expect("update window");

        assert!(cmds.lock().expect("cmds").iter().any(|cmd| matches!(
            cmd,
            AppCommand::CancelMcpInstall { proposal_id } if proposal_id == "p-z"
        )));
    }

    #[gpui_kit::test]
    fn queue_overflow_cancels_mcp_proposal_and_warns_user(cx: &mut TestAppContext) {
        let (handle, view, cmds) = mount_recording(cx);
        let win_id = view.read_with(cx, |v, _| v.state.window_id);

        cx.update_window(handle.into(), |_, window, cx| {
            view.update(cx, |v, cx| {
                for idx in 0..MAX_PENDING_OPEN_CONFIRMS {
                    v.apply_core_event(
                        CoreEvent::ImportFileProposed {
                            window_id: Some(win_id),
                            proposal: shale_core::ImportFileProposal {
                                path: format!("/tmp/chat-{idx}.json"),
                                file_name: format!("chat-{idx}.json"),
                                suggested_kind: ImportFileKind::Ambiguous,
                                summary: "Choose import mode.".to_owned(),
                                expected_file: None,
                            },
                        },
                        window,
                        cx,
                    );
                }
                v.apply_core_event(
                    CoreEvent::McpInstallProposed {
                        window_id: Some(win_id),
                        proposal: McpInstallProposal {
                            proposal_id: "p-overflow".to_owned(),
                            server_id: "demo".to_owned(),
                            name: "Demo".to_owned(),
                            transport: McpTransport::Http {
                                url: "https://mcp.example.com/mcp".to_owned(),
                                headers: Default::default(),
                            },
                            secret_names: Vec::new(),
                            warnings: Vec::new(),
                        },
                    },
                    window,
                    cx,
                );
                assert_eq!(
                    v.state.pending_open_confirm.len(),
                    MAX_PENDING_OPEN_CONFIRMS
                );
                assert!(
                    v.state
                        .notifications
                        .iter()
                        .any(|n| n.title == "Too many pending prompts"),
                    "dropping an overflow proposal must notify the user"
                );
            });
        })
        .expect("update window");

        assert!(cmds.lock().expect("cmds").iter().any(|cmd| matches!(
            cmd,
            AppCommand::CancelMcpInstall { proposal_id } if proposal_id == "p-overflow"
        )));
    }

    #[gpui_kit::test]
    fn windowless_mcp_install_emits_claim_and_overflow_cancels_without_claiming(
        cx: &mut TestAppContext,
    ) {
        let (handle, view, cmds) = mount_recording(cx);
        let win_id = view.read_with(cx, |v, _| v.state.window_id);

        cx.update_window(handle.into(), |_, window, cx| {
            view.update(cx, |v, cx| {
                v.apply_core_event(
                    CoreEvent::McpInstallProposed {
                        window_id: None,
                        proposal: McpInstallProposal {
                            proposal_id: "p-windowless".to_owned(),
                            server_id: "demo".to_owned(),
                            name: "Demo".to_owned(),
                            transport: McpTransport::Http {
                                url: "https://mcp.example.com/mcp".to_owned(),
                                headers: Default::default(),
                            },
                            secret_names: Vec::new(),
                            warnings: Vec::new(),
                        },
                    },
                    window,
                    cx,
                );
                // Fill remaining slots, then overflow with another windowless proposal.
                for idx in 1..MAX_PENDING_OPEN_CONFIRMS {
                    v.apply_core_event(
                        CoreEvent::ImportFileProposed {
                            window_id: Some(win_id),
                            proposal: shale_core::ImportFileProposal {
                                path: format!("/tmp/fill-{idx}.json"),
                                file_name: format!("fill-{idx}.json"),
                                suggested_kind: ImportFileKind::Ambiguous,
                                summary: "Fill".to_owned(),
                                expected_file: None,
                            },
                        },
                        window,
                        cx,
                    );
                }
                v.apply_core_event(
                    CoreEvent::McpInstallProposed {
                        window_id: None,
                        proposal: McpInstallProposal {
                            proposal_id: "p-windowless-overflow".to_owned(),
                            server_id: "demo-2".to_owned(),
                            name: "Demo 2".to_owned(),
                            transport: McpTransport::Http {
                                url: "https://mcp2.example.com/mcp".to_owned(),
                                headers: Default::default(),
                            },
                            secret_names: Vec::new(),
                            warnings: Vec::new(),
                        },
                    },
                    window,
                    cx,
                );
            });
        })
        .expect("update window");

        let recorded = cmds.lock().expect("cmds");
        assert!(recorded.iter().any(|cmd| matches!(
            cmd,
            AppCommand::ClaimMcpInstall {
                proposal_id,
                window_id,
            } if proposal_id == "p-windowless" && *window_id == win_id
        )));
        assert!(recorded.iter().any(|cmd| matches!(
            cmd,
            AppCommand::CancelMcpInstall { proposal_id } if proposal_id == "p-windowless-overflow"
        )));
        assert!(!recorded.iter().any(|cmd| matches!(
            cmd,
            AppCommand::ClaimMcpInstall { proposal_id, .. } if proposal_id == "p-windowless-overflow"
        )));
    }

    #[gpui_kit::test]
    fn import_confirm_forwards_expected_file_identity(cx: &mut TestAppContext) {
        let (handle, view, cmds) = mount_recording(cx);
        let win_id = view.read_with(cx, |v, _| v.state.window_id);
        let expected_chat = shale_core::FileIdentity {
            file_id: Some((11, 22)),
            size: 128,
            modified: None,
        };
        let expected_cfg = shale_core::FileIdentity {
            file_id: Some((33, 44)),
            size: 256,
            modified: None,
        };

        cx.update_window(handle.into(), |_, window, cx| {
            view.update(cx, |v, cx| {
                v.apply_core_event(
                    CoreEvent::ImportFileProposed {
                        window_id: Some(win_id),
                        proposal: shale_core::ImportFileProposal {
                            path: "/tmp/chats.json".to_owned(),
                            file_name: "chats.json".to_owned(),
                            suggested_kind: ImportFileKind::ChatArchive,
                            summary: "Chat archive".to_owned(),
                            expected_file: Some(expected_chat.clone()),
                        },
                    },
                    window,
                    cx,
                );
                v.confirm_import_chats(window, cx);

                v.apply_core_event(
                    CoreEvent::ImportFileProposed {
                        window_id: Some(win_id),
                        proposal: shale_core::ImportFileProposal {
                            path: "/tmp/mcp.json".to_owned(),
                            file_name: "mcp.json".to_owned(),
                            suggested_kind: ImportFileKind::ExternalConfig,
                            summary: "MCP config".to_owned(),
                            expected_file: Some(expected_cfg.clone()),
                        },
                    },
                    window,
                    cx,
                );
                v.confirm_import_external_config(window, cx);
            });
        })
        .expect("update window");

        let recorded = cmds.lock().expect("cmds");
        assert!(recorded.iter().any(|cmd| matches!(
            cmd,
            AppCommand::ImportAuto {
                source_path,
                expected_file,
            } if source_path == "/tmp/chats.json" && expected_file.as_ref() == Some(&expected_chat)
        )));
        assert!(recorded.iter().any(|cmd| matches!(
            cmd,
            AppCommand::ImportExternalConfig {
                source_path,
                expected_file,
            } if source_path == "/tmp/mcp.json" && expected_file.as_ref() == Some(&expected_cfg)
        )));
    }

    #[gpui_kit::test]
    fn open_confirm_keeps_actions_within_1024x700_at_140_zoom(cx: &mut TestAppContext) {
        cx.update(gpui_kit::init);
        let logical_w = 1024.0_f32 / 1.4_f32;
        let logical_h = 700.0_f32 / 1.4_f32;
        let mut root = None;
        let handle = cx.open_window(size(px(logical_w), px(logical_h)), |window, cx| {
            let mut state = ShaleUiState::default();
            state.ui_font_scale = 1.4;
            let view = cx.new(|cx| ShaleRootView::with_state(state, Arc::new(|_| {}), window, cx));
            root = Some(view.clone());
            Root::new(view, window, cx)
        });
        let view = root.expect("view");

        cx.update_window(handle.into(), |_, window, cx| {
            let long_arg = "long-unbroken-argument-segment-".repeat(80);
            let long_warning = "Warning: this server requests elevated access and includes an extended explanation. ".repeat(6);
            view.update(cx, |v, cx| {
                v.enqueue_open_confirm(
                    PendingOpenConfirm::McpInstall(McpInstallProposal {
                        proposal_id: "p-zoom".to_owned(),
                        server_id: "very-long-demo-server".to_owned(),
                        name: "Very Long Demo Server".to_owned(),
                        transport: McpTransport::Stdio {
                            command: "npx".to_owned(),
                            args: vec!["-y".to_owned(), long_arg],
                            env: Default::default(),
                        },
                        secret_names: (0..8).map(|i| format!("SECRET_TOKEN_{i}")).collect(),
                        warnings: vec![
                            long_warning.clone(),
                            long_warning.clone(),
                            long_warning.clone(),
                            long_warning,
                        ],
                    }),
                    window,
                    cx,
                );
            });
            window.render_frame(cx);
            window.render_frame(cx);

            let card = window.find("shale-open-confirm").bounds();
            let cancel = window.find("open-confirm-cancel").bounds();
            let add = window.find("open-confirm-mcp-add").bounds();
            let card_bottom: f32 = (card.origin.y + card.size.height).into();
            let card_right: f32 = (card.origin.x + card.size.width).into();
            assert!(
                card_bottom <= logical_h + 1.0 && card_right <= logical_w + 1.0,
                "open-confirm card must fit viewport: card={card:?} viewport=({logical_w}, {logical_h})"
            );
            for (name, bounds) in [("cancel", cancel), ("add", add)] {
                let top: f32 = bounds.origin.y.into();
                let bottom: f32 = (bounds.origin.y + bounds.size.height).into();
                let left: f32 = bounds.origin.x.into();
                let right: f32 = (bounds.origin.x + bounds.size.width).into();
                assert!(
                    top >= 0.0 && left >= 0.0 && bottom <= logical_h + 1.0 && right <= logical_w + 1.0,
                    "{name} button clipped outside viewport: {bounds:?} viewport=({logical_w}, {logical_h})"
                );
            }
        })
        .expect("update window");
    }
}
