//! Forms for folders, chat names, knowledge folders, imports and sync.

use gpui_kit::{Context, Window};
use shale_core::{AppCommand, Folder, NotificationLevel, SecretKey};

use crate::state::SidebarFocusTarget;

use super::ShaleRootView;

impl ShaleRootView {
    /// Creates a new sidebar folder from `new_folder_input` via [`AppCommand::CreateFolder`].
    pub(crate) fn submit_new_folder(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(input) = self.new_folder_input.clone() else {
            return;
        };
        let name = input.read(cx).value().trim().to_owned();
        if name.is_empty() {
            return;
        }
        input.update(cx, |s, cx| s.set_value("", window, cx));
        self.state.creating_folder = false;
        let next_order = self
            .state
            .folders
            .iter()
            .map(|f| f.sort_order)
            .max()
            .map_or(0, |m| m.saturating_add(1));
        self.state
            .folders
            .push(Folder::new(name.clone(), next_order));
        self.state.bump_sidebar_generation();
        self.emit_command(AppCommand::CreateFolder { name });
        cx.notify();
    }

    /// Adds a normalized tag from `tag_input` to `state.tagging_conversation_id`.
    pub(crate) fn submit_add_tag(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(conversation_id) = self.state.tagging_conversation_id else {
            return;
        };
        let Some(input) = self.tag_input.clone() else {
            return;
        };
        let raw = input.read(cx).value().trim().to_owned();
        input.update(cx, |s, cx| s.set_value("", window, cx));
        let Some(tag) = shale_core::normalize_tag(&raw) else {
            return;
        };
        let current_tags = self
            .state
            .conversations
            .iter()
            .find(|c| c.id == conversation_id)
            .map(|c| c.tags.as_slice())
            .or_else(|| {
                self.state
                    .active_tree
                    .as_ref()
                    .filter(|t| t.conversation().id == conversation_id)
                    .map(|t| t.conversation().tags.as_slice())
            });
        if let Some(tags) = current_tags
            && !tags.contains(&tag)
            && tags.len() >= shale_core::MAX_TAGS_PER_CONVERSATION
        {
            self.state.push_notification(
                NotificationLevel::Warning,
                "Tag limit reached",
                format!(
                    "A chat can have at most {} tags.",
                    shale_core::MAX_TAGS_PER_CONVERSATION
                ),
            );
            cx.notify();
            return;
        }
        let mut added = false;
        if let Some(conv) = self
            .state
            .conversations
            .iter_mut()
            .find(|c| c.id == conversation_id)
            && !conv.tags.contains(&tag)
        {
            conv.tags.push(tag.clone());
            conv.tags.sort();
            added = true;
        }
        if let Some(tree) = &mut self.state.active_tree
            && tree.conversation().id == conversation_id
            && !tree.conversation().tags.contains(&tag)
        {
            tree.conversation_mut().tags.push(tag.clone());
            tree.conversation_mut().tags.sort();
            added = true;
        }
        self.state.bump_sidebar_generation();
        if added {
            self.state.announce_tag_added(&tag);
        }
        self.emit_command(AppCommand::AddConversationTag {
            conversation_id,
            tag,
        });
        cx.notify();
    }

    /// Removes `tag` from `conversation_id` optimistically and persists it via the engine.
    pub(crate) fn remove_tag_from_conversation(
        &mut self,
        conversation_id: shale_core::ConversationId,
        tag: String,
        cx: &mut Context<Self>,
    ) {
        let mut removed = false;
        if let Some(conv) = self
            .state
            .conversations
            .iter_mut()
            .find(|c| c.id == conversation_id)
        {
            let before = conv.tags.len();
            conv.tags.retain(|t| t != &tag);
            removed |= conv.tags.len() != before;
        }
        if let Some(tree) = &mut self.state.active_tree
            && tree.conversation().id == conversation_id
        {
            let before = tree.conversation().tags.len();
            tree.conversation_mut().tags.retain(|t| t != &tag);
            removed |= tree.conversation().tags.len() != before;
        }
        if self.state.active_tag_filter.as_deref() == Some(tag.as_str())
            && !self
                .state
                .conversations
                .iter()
                .any(|c| c.tags.contains(&tag))
        {
            self.state.active_tag_filter = None;
        }
        self.state.bump_sidebar_generation();
        if removed {
            self.state.announce_tag_removed(&tag);
        }
        self.emit_command(AppCommand::RemoveConversationTag {
            conversation_id,
            tag,
        });
        cx.notify();
    }

    /// Clears the sidebar filter and returns focus to its input so the user can type again.
    pub(crate) fn clear_sidebar_search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // `sync_live_input_values` copies the cleared value into the state on the next render.
        self.sidebar_search_input.update(cx, |input, cx| {
            input.set_value("", window, cx);
            input.focus(window, cx);
        });
        cx.notify();
    }

    /// Starts the inline rename of a sidebar row, with its current name in the input.
    pub(crate) fn begin_sidebar_rename(
        &mut self,
        target: SidebarFocusTarget,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (folder_id, conversation_id, name) = match target {
            SidebarFocusTarget::Folder(id) => {
                let folder = self.state.folders.iter().find(|f| f.id == id);
                (Some(id), None, folder.map(|f| f.name.clone()))
            }
            SidebarFocusTarget::Conversation(id) => {
                let conversation = self.state.conversations.iter().find(|c| c.id == id);
                (None, Some(id), conversation.map(|c| c.title.clone()))
            }
        };
        let Some(name) = name else {
            return;
        };
        self.state.renaming_folder_id = folder_id;
        self.state.renaming_conversation_id = conversation_id;
        let rename_input = self.ensure_rename_input(window, cx);
        rename_input.update(cx, |input, cx| {
            input.set_value(name, window, cx);
            input.focus(window, cx);
        });
        cx.notify();
    }

    /// Commits an inline rename for either a sidebar folder or conversation.
    pub(crate) fn submit_rename(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // The input disappears, so give its focus back to the list for the arrow keys.
        self.sidebar_list_focus.focus(window, cx);
        let Some(input) = self.rename_input.clone() else {
            return;
        };
        let new_title = input.read(cx).value().trim().to_owned();
        if new_title.is_empty() {
            self.state.renaming_folder_id = None;
            self.state.renaming_conversation_id = None;
            cx.notify();
            return;
        }
        input.update(cx, |s, cx| s.set_value("", window, cx));
        if let Some(folder_id) = self.state.renaming_folder_id.take() {
            if let Some(folder) = self.state.folders.iter_mut().find(|f| f.id == folder_id) {
                folder.name = new_title.clone();
            }
            self.state.bump_sidebar_generation();
            self.emit_command(AppCommand::RenameFolder {
                folder_id,
                name: new_title,
            });
        } else if let Some(conversation_id) = self.state.renaming_conversation_id.take() {
            if let Some(conv) = self
                .state
                .conversations
                .iter_mut()
                .find(|c| c.id == conversation_id)
            {
                conv.title = new_title.clone();
            }
            if let Some(tree) = &mut self.state.active_tree
                && tree.conversation().id == conversation_id
            {
                tree.conversation_mut().title = new_title.clone();
            }
            self.state.active_thread_menu_id = None;
            self.state.bump_sidebar_generation();
            self.emit_command(AppCommand::RenameConversation {
                conversation_id,
                title: new_title,
            });
        }
        cx.notify();
    }

    /// Emits [`AppCommand::AddKnowledgeFolder`] for the path typed in `knowledge_folder_input`.
    pub(crate) fn submit_add_knowledge_folder(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let input = self.ensure_knowledge_folder_input(window, cx);
        let path = input.read(cx).value().trim().to_owned();
        if path.is_empty() {
            self.state.push_notification(
                NotificationLevel::Warning,
                "Folder path required",
                "Enter a local folder path to add to local knowledge.",
            );
            cx.notify();
            return;
        }
        input.update(cx, |s, cx| s.set_value("", window, cx));
        self.emit_command(AppCommand::AddKnowledgeFolder { path: path.clone() });
        self.state.push_notification(
            NotificationLevel::Info,
            "Indexing knowledge folder",
            format!("Queued {path} for local knowledge indexing."),
        );
        cx.notify();
    }

    /// Returns the embedding endpoint and model as currently typed, or the saved values while the
    /// Data tab has not been opened and its inputs do not exist yet.
    fn typed_knowledge_embedding_fields(&self, cx: &Context<Self>) -> (String, String) {
        let endpoint = self
            .knowledge_embed_endpoint_input
            .as_ref()
            .map(|i| i.read(cx).value().trim().to_owned())
            .unwrap_or_else(|| self.state.knowledge_embeddings.endpoint_url.clone());
        let model = self
            .knowledge_embed_model_input
            .as_ref()
            .map(|i| i.read(cx).value().trim().to_owned())
            .unwrap_or_else(|| self.state.knowledge_embeddings.model.clone());
        (endpoint, model)
    }

    /// Requests a test of the embedding endpoint and model as currently typed,
    /// without saving them. The engine reports the result as a notification.
    pub(crate) fn test_knowledge_embedding_settings(&mut self, cx: &mut Context<Self>) {
        let (endpoint_url, model) = self.typed_knowledge_embedding_fields(cx);
        let mut config = shale_core::KnowledgeEmbeddingConfig {
            enabled: true,
            endpoint_url,
            model,
        };
        config.sanitize();
        if config.is_configured() {
            self.state.push_notification(
                NotificationLevel::Info,
                "Testing embeddings",
                format!("Testing embedding model {}.", config.model),
            );
            self.emit_command(AppCommand::TestKnowledgeEmbeddings { config });
        } else {
            self.state.push_notification(
                NotificationLevel::Warning,
                "Embeddings endpoint required",
                "Enter an endpoint URL and a model name to test.",
            );
        }
        cx.notify();
    }

    /// Saves the optional semantic embedding endpoint and model inputs to persisted preferences.
    pub(crate) fn save_knowledge_embedding_settings(&mut self, cx: &mut Context<Self>) {
        let (endpoint, model) = self.typed_knowledge_embedding_fields(cx);
        self.state.knowledge_embeddings.endpoint_url = endpoint;
        self.state.knowledge_embeddings.model = model;
        self.state.knowledge_embeddings.sanitize();
        self.persist_preferences();
        self.state.push_notification(
            NotificationLevel::Success,
            "Knowledge embedding settings saved",
            if self.state.knowledge_embeddings.is_configured() {
                format!(
                    "Embedding model set to {}. Reindex your folders to use it.",
                    self.state.knowledge_embeddings.model
                )
            } else {
                "Using built-in keyword search.".into()
            },
        );
        cx.notify();
    }

    /// Emits [`AppCommand::ImportAuto`] for universal 8-format chat archive migration.
    pub(crate) fn submit_import_auto(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let input = self.ensure_import_path_input(window, cx);
        let source_path = input.read(cx).value().trim().to_owned();
        if source_path.is_empty() {
            self.state.push_notification(
                NotificationLevel::Warning,
                "Import path required",
                "Enter the path to a ChatGPT, Claude, Cherry Studio, Chatbox, Open WebUI, Shale JSON, Markdown, or JSONL export.",
            );
            cx.notify();
            return;
        }
        input.update(cx, |s, cx| s.set_value("", window, cx));
        self.emit_command(AppCommand::ImportAuto {
            source_path,
            expected_file: None,
        });
        cx.notify();
    }

    /// Emits [`AppCommand::ImportExternalConfig`] for Claude Desktop / Cursor / VS Code / Zed / Continue configs.
    pub(crate) fn submit_import_external_config(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let input = self.ensure_external_config_path_input(window, cx);
        let source_path = input.read(cx).value().trim().to_owned();
        if source_path.is_empty() {
            self.state.push_notification(
                NotificationLevel::Warning,
                "Config path required",
                "Enter the path to a Claude Desktop, Cursor, VS Code, Zed, or Continue config.",
            );
            cx.notify();
            return;
        }
        input.update(cx, |s, cx| s.set_value("", window, cx));
        self.emit_command(AppCommand::ImportExternalConfig {
            source_path,
            expected_file: None,
        });
        cx.notify();
    }

    /// Emits [`AppCommand::EnableSync`] and clears the passphrase field.
    ///
    /// While sync is on, the folder is fixed and only the passphrase is asked
    /// for, which restores a key that is missing from the OS keychain.
    pub(crate) fn submit_enable_sync(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (folder_input, passphrase_input) = self.ensure_sync_inputs(window, cx);
        let folder_path = match &self.state.sync_status.folder_path {
            Some(current) => current.clone(),
            None => folder_input.read(cx).value().trim().to_owned(),
        };
        let passphrase = SecretKey::new(passphrase_input.read(cx).value().to_string());
        if folder_path.is_empty() || passphrase.is_empty() {
            self.state.push_notification(
                NotificationLevel::Warning,
                "Folder and passphrase required",
                "Enter the full path of a folder that all your devices share, and a passphrase.",
            );
            cx.notify();
            return;
        }
        passphrase_input.update(cx, |s, cx| s.set_value("", window, cx));
        self.emit_command(AppCommand::EnableSync {
            folder_path,
            passphrase,
        });
        cx.notify();
    }

    /// Answers the folder prompt for `path`. Only a confirmed folder is sent to the
    /// engine for registration and indexing.
    pub(crate) fn resolve_folder_proposal(
        &mut self,
        path: &str,
        confirmed: bool,
        cx: &mut Context<Self>,
    ) {
        let Some(ix) = self
            .state
            .pending_folder_proposals
            .iter()
            .position(|proposal| proposal.path == path)
        else {
            return;
        };
        let proposal = self.state.pending_folder_proposals.remove(ix);
        if confirmed {
            self.state.push_notification(
                NotificationLevel::Info,
                "Indexing knowledge folder",
                format!("Queued {} for local knowledge indexing.", proposal.path),
            );
            self.emit_command(AppCommand::AddKnowledgeFolder {
                path: proposal.path,
            });
        }
        cx.notify();
    }
}
