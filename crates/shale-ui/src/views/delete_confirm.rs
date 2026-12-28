//! Confirmation dialog shown before any destructive delete.
//!
//! Deletes are irreversible (`DELETE FROM ...` plus OS keychain removal), so a delete button only
//! records a [`PendingDelete`]. UI state changes and the matching [`AppCommand`] are deferred to
//! [`ShaleRootView::confirm_pending_delete`].

use crate::views::a11y::{AccessRole, AccessibleElementExt as _};
use gpui_kit::TestSupportExt as _;
use gpui_kit::base::FocusTrapElement as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::{Icon, IconName, Sizable as _, h_flex, v_flex};
use gpui_kit::{
    ClickEvent, Context, FontWeight, InteractiveElement as _, IntoElement, MouseButton,
    ParentElement as _, Styled as _, Window, div, prelude::*, px,
};
use shale_core::{AppCommand, ConversationId};

use crate::local_models::delete_question;
use crate::state::{DeleteTarget, PendingDelete};
use crate::theme::{ShalePalette, count_label, popover_shadow};
use crate::views::ShaleRootView;

/// Returns the dialog title, consequence text, and confirm button label for `pending`.
fn delete_copy(pending: &PendingDelete) -> (&'static str, String, &'static str) {
    let name = &pending.name;
    match &pending.target {
        DeleteTarget::Conversation {
            message_count,
            branch_count,
            ..
        } => {
            let messages = count_label(*message_count as u64, "message", "messages");
            // The branch count of a thread that is not open arrives asynchronously from the engine.
            let contents = match branch_count {
                Some(branches) if *branches > 0 => {
                    format!(
                        "{messages} across {}",
                        count_label(*branches as u64, "branch", "branches")
                    )
                }
                _ => messages,
            };
            (
                "Delete chat?",
                format!(
                    "“{name}” ({contents}) will be permanently deleted. This cannot be undone."
                ),
                "Delete",
            )
        }
        DeleteTarget::Conversations {
            conversation_ids,
            total_messages,
        } => {
            let count = conversation_ids.len();
            let chats = count_label(count as u64, "chat", "chats");
            let messages = count_label(*total_messages as u64, "message", "messages");
            (
                if count == 1 {
                    "Delete chat?"
                } else {
                    "Delete chats?"
                },
                format!("{chats} ({messages}) will be permanently deleted. This cannot be undone."),
                "Delete all",
            )
        }
        DeleteTarget::ApiKey { .. } | DeleteTarget::WebSearchKey { .. } => (
            "Remove API key?",
            format!(
                "The API key for “{name}” will be removed from the OS keychain. This cannot be undone."
            ),
            "Remove API key",
        ),
        DeleteTarget::ProviderConfig { .. } => (
            "Delete provider?",
            format!(
                "The configuration for “{name}” will be deleted. A saved API key stays in the OS \
                 keychain; remove the API key first to remove it too."
            ),
            "Delete provider",
        ),
        DeleteTarget::Preset { .. } => (
            "Delete preset?",
            format!("The preset “{name}” will be permanently deleted. This cannot be undone."),
            "Delete",
        ),
        DeleteTarget::PromptTemplate { .. } => (
            "Delete prompt template?",
            format!(
                "The prompt template “{name}” will be permanently deleted. This cannot be undone."
            ),
            "Delete",
        ),
        DeleteTarget::KnowledgeFolder { question, .. } => {
            ("Stop indexing folder?", question.clone(), "Stop indexing")
        }
        DeleteTarget::McpServer { .. } => (
            "Delete MCP server?",
            format!(
                "“{name}” will be deleted. Its stored environment and header secrets will be \
                 removed from the OS keychain, and its always-allow tool approvals will be \
                 cleared. This cannot be undone."
            ),
            "Delete",
        ),
        DeleteTarget::LocalModel {
            model, base_url, ..
        } => ("Delete model?", delete_question(model, base_url), "Delete"),
    }
}

impl ShaleRootView {
    /// Opens the confirmation dialog for `target`, focusing Cancel so that a stray `Enter` never
    /// deletes anything.
    pub(crate) fn request_delete(
        &mut self,
        target: DeleteTarget,
        name: impl Into<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.state.pending_delete = Some(PendingDelete {
            target,
            name: name.into(),
        });
        self.delete_confirm_previous_focus = window.focused(cx);
        self.delete_confirm_cancel_focus.focus(window, cx);
        cx.notify();
    }

    /// Opens the confirmation dialog for a sidebar thread, including its message and branch count.
    pub(crate) fn request_delete_conversation(
        &mut self,
        conversation_id: ConversationId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let summary = self
            .state
            .conversations
            .iter()
            .find(|c| c.id == conversation_id);
        let open_tree = self
            .state
            .active_tree
            .as_ref()
            .filter(|t| t.conversation().id == conversation_id);
        let name = summary
            .map(|c| c.title.clone())
            .or_else(|| open_tree.map(|t| t.conversation().title.clone()))
            .unwrap_or_default();
        // The open tree is fresher than the sidebar summary while a turn is in flight.
        let message_count = open_tree
            .map(|t| t.len())
            .or_else(|| summary.map(|c| c.message_count))
            .unwrap_or(0);
        let branch_count = open_tree.map(|t| t.branch_count());
        if branch_count.is_none() {
            self.emit_command(AppCommand::CountConversationBranches { conversation_id });
        }
        self.request_delete(
            DeleteTarget::Conversation {
                conversation_id,
                message_count,
                branch_count,
            },
            name,
            window,
            cx,
        );
    }

    /// Opens the confirmation dialog for multiple selected sidebar conversations.
    pub(crate) fn request_delete_conversations(
        &mut self,
        conversation_ids: Vec<ConversationId>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if conversation_ids.is_empty() {
            return;
        }
        if conversation_ids.len() == 1 {
            self.request_delete_conversation(conversation_ids[0], window, cx);
            return;
        }
        let total_messages: usize = conversation_ids
            .iter()
            .map(|id| {
                self.state
                    .active_tree
                    .as_ref()
                    .filter(|t| t.conversation().id == *id)
                    .map(|t| t.len())
                    .or_else(|| {
                        self.state
                            .conversations
                            .iter()
                            .find(|c| c.id == *id)
                            .map(|c| c.message_count)
                    })
                    .unwrap_or(0)
            })
            .sum();
        let name = count_label(conversation_ids.len() as u64, "chat", "chats");
        self.request_delete(
            DeleteTarget::Conversations {
                conversation_ids,
                total_messages,
            },
            name,
            window,
            cx,
        );
    }

    /// Closes the confirmation dialog without deleting anything and restores focus.
    pub(crate) fn cancel_pending_delete(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.state.pending_delete = None;
        match self.delete_confirm_previous_focus.take() {
            Some(previous) => previous.focus(window, cx),
            None => self.focus_handle.focus(window, cx),
        }
        cx.notify();
    }

    /// Applies the pending delete to UI state and emits its [`AppCommand`].
    pub(crate) fn confirm_pending_delete(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(pending) = self.state.pending_delete.take() else {
            return;
        };
        // The control that opened the dialog disappears together with the deleted item.
        self.delete_confirm_previous_focus = None;
        self.focus_handle.focus(window, cx);

        match pending.target {
            DeleteTarget::Conversation {
                conversation_id, ..
            } => self.delete_conversation(conversation_id, window, cx),
            DeleteTarget::Conversations {
                conversation_ids, ..
            } => self.delete_conversations_bulk(conversation_ids, window, cx),
            DeleteTarget::ApiKey {
                provider_id,
                provider,
                account,
            } => {
                // The keychain can refuse, so the card shows the key until the engine reports the
                // result.
                self.emit_command(AppCommand::DeleteApiKey {
                    provider_id: Some(provider_id),
                    provider,
                    account,
                });
            }
            DeleteTarget::WebSearchKey { backend } => {
                self.emit_command(AppCommand::DeleteWebSearchKey { backend });
            }
            DeleteTarget::ProviderConfig { provider_id } => {
                self.state.providers.retain(|c| c.id != provider_id);
                self.sync_provider_url_widgets(window, cx);
                self.emit_command(AppCommand::DeleteProviderConfig { provider_id });
            }
            DeleteTarget::Preset { preset_id } => self.delete_preset(preset_id, window, cx),
            DeleteTarget::PromptTemplate {
                template_id,
                command,
            } => {
                self.state.prompt_library.remove(&command);
                if self.editing_prompt_id.as_deref() == Some(template_id.as_str()) {
                    self.reset_prompt_editor(window, cx);
                }
                self.emit_command(AppCommand::DeletePromptTemplate { command });
            }
            DeleteTarget::KnowledgeFolder { folder_id, .. } => {
                self.state.knowledge_folders.retain(|f| f.id != folder_id);
                self.emit_command(AppCommand::RemoveKnowledgeFolder { folder_id });
            }
            DeleteTarget::McpServer { server_id } => {
                self.delete_mcp_server(&server_id, window, cx);
            }
            DeleteTarget::LocalModel {
                provider_id,
                base_url,
                model,
            } => {
                self.emit_command(AppCommand::DeleteLocalModel {
                    provider_id,
                    base_url,
                    model: model.name,
                });
            }
        }
        cx.notify();
    }

    fn delete_conversation(
        &mut self,
        conversation_id: ConversationId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.state.conversations.retain(|c| c.id != conversation_id);
        self.state.bump_sidebar_generation();
        if self
            .state
            .active_tree
            .as_ref()
            .is_some_and(|t| t.conversation().id == conversation_id)
        {
            self.discard_dictation_when_leaving_chat(None);
            self.state.active_tree = None;
            self.state.clear_inspected_message_state();
            // The next chat must not start with a preset that this one had from its folder.
            self.state.restore_workspace_selection();
            self.sync_model_param_widgets(window, cx);
            self.state.invalidate_active_path_cache();
            self.cancel_edit_and_branch(window, cx);
            self.leave_chat_draft(window, cx);
            self.streaming_text_view = None;
            self.scroller.update(cx, |s, cx| s.reset(0, cx));
        }
        self.state.active_thread_menu_id = None;
        self.emit_command(AppCommand::DeleteConversation { conversation_id });
        self.show_new_chat_draft_if_idle();
    }

    fn delete_conversations_bulk(
        &mut self,
        conversation_ids: Vec<ConversationId>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if conversation_ids.is_empty() {
            return;
        }
        let id_set: std::collections::HashSet<ConversationId> =
            conversation_ids.iter().copied().collect();
        self.state.conversations.retain(|c| !id_set.contains(&c.id));
        self.state.clear_conversation_selection_quiet();
        self.state.bump_sidebar_generation();
        if self
            .state
            .active_tree
            .as_ref()
            .is_some_and(|t| id_set.contains(&t.conversation().id))
        {
            self.discard_dictation_when_leaving_chat(None);
            self.state.active_tree = None;
            self.state.clear_inspected_message_state();
            self.state.restore_workspace_selection();
            self.sync_model_param_widgets(window, cx);
            self.state.invalidate_active_path_cache();
            self.cancel_edit_and_branch(window, cx);
            self.leave_chat_draft(window, cx);
            self.streaming_text_view = None;
            self.scroller.update(cx, |s, cx| s.reset(0, cx));
        }
        self.state.active_thread_menu_id = None;
        self.state.tagging_conversation_id = None;
        self.emit_command(AppCommand::BulkDeleteConversations { conversation_ids });
        self.show_new_chat_draft_if_idle();
    }

    pub(crate) fn render_delete_confirm(
        &self,
        pending: &PendingDelete,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let p = ShalePalette::from_app(cx);
        let (title, message, confirm_label) = delete_copy(pending);

        let card = v_flex()
            .id("delete-confirm-card")
            .test_support()
            .role(AccessRole::AlertDialog)
            .aria_label(title)
            .w_full()
            .max_w(px(420.))
            .mx(px(16.))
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
                    .gap(px(8.))
                    .items_center()
                    .child(
                        Icon::new(IconName::TriangleAlert)
                            .small()
                            .text_color(p.danger),
                    )
                    .child(
                        div()
                            .text_size(px(14.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(p.foreground)
                            .child(title),
                    ),
            )
            .child(
                div()
                    .id("delete-confirm-message")
                    .test_support()
                    .a11y_static_text(message.clone())
                    .text_size(px(12.5))
                    .text_color(p.muted_foreground)
                    .child(message),
            )
            .child(
                h_flex()
                    .gap(px(8.))
                    .justify_end()
                    .child(
                        Button::new("delete-confirm-cancel")
                            .outline()
                            .small()
                            .label("Cancel")
                            .track_focus(&self.delete_confirm_cancel_focus)
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.cancel_pending_delete(window, cx);
                            })),
                    )
                    .child(
                        Button::new("delete-confirm-accept")
                            .danger()
                            .small()
                            .label(confirm_label)
                            .on_click(cx.listener(|this, event: &ClickEvent, window, cx| {
                                // The first click of a double-click can open this dialog with
                                // this button under the pointer. Platforms count clicks by
                                // position and time, not by element, so the second one arrives
                                // here with a count of 2. Keyboard clicks always count as 1.
                                if event.click_count() > 1 {
                                    return;
                                }
                                this.confirm_pending_delete(window, cx);
                            })),
                    ),
            )
            // Keep Tab / Shift-Tab inside the dialog.
            .focus_trap("delete-confirm-focus-trap", &self.delete_confirm_focus);

        div()
            .id("shale-delete-confirm")
            .test_support()
            .absolute()
            .inset_0()
            .occlude()
            .bg(p.overlay_backdrop())
            .flex()
            .justify_center()
            .items_start()
            .pt(px(140.))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, window, cx| {
                    this.cancel_pending_delete(window, cx);
                }),
            )
            .child(card)
    }
}
