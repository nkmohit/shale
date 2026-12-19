//! Active conversation thread, branch path cache, composer, citations, and slash/mention menus.

use std::collections::{HashMap, VecDeque};
use std::sync::Arc;

use shale_core::{
    ContextWindowBudget, ConversationId, ConversationTree, MentionCategory, Message, MessageId,
    MessageStatus, TokenUsage, ToolCallId, calculate_context_budget_from_history_tokens,
    estimate_attachment_tokens, estimate_message_tokens,
};

use super::{
    ActivePathNode, AppMode, KnowledgeFolder, MentionEntry, ShaleUiState, SlashCommand,
    SlashMenuItem,
};

/// Ordered catalog of built-in Composer `/` slash commands.
pub const BUILTIN_SLASH_COMMANDS: &[SlashCommand] = &[
    SlashCommand {
        name: "/summarize",
        description: "Summarize the conversation or pasted content concisely",
        category: "PROMPT",
        is_action: false,
        template: "Summarize the key points, decisions, and next steps concisely:\n\n",
    },
    SlashCommand {
        name: "/explain",
        description: "Explain code, systems, or trade-offs step by step",
        category: "PROMPT",
        is_action: false,
        template: "Explain how this works step by step, including edge cases:\n\n",
    },
    SlashCommand {
        name: "/review",
        description: "Review code for correctness, security, and performance",
        category: "PROMPT",
        is_action: false,
        template: "Review this code for bugs, security risks, and performance issues:\n\n",
    },
    SlashCommand {
        name: "/fix",
        description: "Diagnose root cause and propose a clean fix",
        category: "PROMPT",
        is_action: false,
        template: "Diagnose the root cause and fix the following issue:\n\n",
    },
    SlashCommand {
        name: "/refactor",
        description: "Simplify structure without changing external behavior",
        category: "PROMPT",
        is_action: false,
        template: "Refactor this code for clarity, maintainability, and zero regressions:\n\n",
    },
    SlashCommand {
        name: "/tests",
        description: "Write thorough unit and edge-case tests",
        category: "PROMPT",
        is_action: false,
        template: "Write comprehensive unit and edge-case tests for:\n\n",
    },
    SlashCommand {
        name: "/arena",
        description: "Open 4-model side-by-side Arena comparison",
        category: "ACTION",
        is_action: true,
        template: "",
    },
    SlashCommand {
        name: "/theme",
        description: "Cycle to the next built-in color theme",
        category: "ACTION",
        is_action: true,
        template: "",
    },
    SlashCommand {
        name: "/clear",
        description: "Start a fresh empty conversation",
        category: "ACTION",
        is_action: true,
        template: "",
    },
];

/// Built-in slash action commands shown in the **COMMANDS** group of the Composer `/` menu.
pub const BUILTIN_SLASH_ACTIONS: &[SlashCommand] = &[
    SlashCommand {
        name: "/fork",
        description: "Fork the active conversation from the current branch",
        category: "COMMAND",
        is_action: true,
        template: "",
    },
    SlashCommand {
        name: "/arena",
        description: "Open 4-model side-by-side Arena comparison",
        category: "COMMAND",
        is_action: true,
        template: "",
    },
    SlashCommand {
        name: "/system",
        description: "Edit the active thread's system prompt inline",
        category: "COMMAND",
        is_action: true,
        template: "",
    },
    SlashCommand {
        name: "/export",
        description: "Open conversation export in Settings → Data",
        category: "COMMAND",
        is_action: true,
        template: "",
    },
    SlashCommand {
        name: "/theme",
        description: "Cycle to the next built-in color theme",
        category: "COMMAND",
        is_action: true,
        template: "",
    },
    SlashCommand {
        name: "/clear",
        description: "Start a fresh empty conversation",
        category: "COMMAND",
        is_action: true,
        template: "",
    },
];

/// Cached root-to-active-leaf path and derived per-thread render metadata.
///
/// Recomputed once per tree update, branch switch, or tool-call approval change
/// so frame rendering performs `O(1)` lookups with zero per-row path walks or
/// sibling `Vec` allocations.
#[derive(Debug, Clone, Default)]
pub(super) struct ActivePathCache {
    pub(super) valid: bool,
    conversation_id: Option<ConversationId>,
    active_leaf: Option<MessageId>,
    tree_len: usize,
    nodes: Vec<ActivePathNode>,
    row_index_by_id: HashMap<MessageId, usize>,
    first_branched_row: Option<usize>,
    first_pending_tool_call: Option<(MessageId, ToolCallId)>,
    pub(super) active_usage: TokenUsage,
    pub(super) active_cost_usd: f64,
    pub(super) history_tokens: usize,
    rebuild_count: u64,
}

impl ActivePathCache {
    fn is_fresh_for(&self, tree: Option<&ConversationTree>) -> bool {
        if !self.valid {
            return false;
        }
        match tree {
            None => {
                self.conversation_id.is_none() && self.active_leaf.is_none() && self.tree_len == 0
            }
            Some(t) => {
                self.conversation_id == Some(t.conversation().id)
                    && self.active_leaf == t.conversation().active_leaf
                    && self.tree_len == t.len()
            }
        }
    }

    fn rebuild_from(&mut self, tree: Option<&ConversationTree>) {
        self.nodes.clear();
        self.row_index_by_id.clear();
        self.first_branched_row = None;
        self.first_pending_tool_call = None;
        self.active_usage = TokenUsage::default();
        self.active_cost_usd = 0.0;
        self.history_tokens = 0;

        match tree {
            None => {
                self.conversation_id = None;
                self.active_leaf = None;
                self.tree_len = 0;
            }
            Some(t) => {
                self.conversation_id = Some(t.conversation().id);
                self.active_leaf = t.conversation().active_leaf;
                self.tree_len = t.len();

                let (usage, cost_usd) = t.active_path_usage_and_cost();
                self.active_usage = usage;
                self.active_cost_usd = cost_usd;

                let path = t.current_active_path();
                self.nodes.reserve(path.len());
                self.row_index_by_id.reserve(path.len());

                for (ix, msg) in path.into_iter().enumerate() {
                    self.history_tokens = self
                        .history_tokens
                        .saturating_add(estimate_message_tokens(msg));
                    let (sibling_index, sibling_count, siblings) = t.sibling_slice(msg.id);
                    let prev_sibling_id = sibling_index
                        .checked_sub(1)
                        .and_then(|prev_ix| siblings.get(prev_ix).copied());
                    let next_sibling_id = siblings.get(sibling_index + 1).copied();

                    if self.first_branched_row.is_none() && sibling_count > 1 {
                        self.first_branched_row = Some(ix);
                    }
                    if self.first_pending_tool_call.is_none()
                        && let Some(tc) = msg
                            .tool_calls
                            .iter()
                            .find(|tc| tc.approval == shale_core::ToolApprovalState::Pending)
                    {
                        self.first_pending_tool_call = Some((msg.id, tc.id));
                    }

                    self.nodes.push(ActivePathNode {
                        message_id: msg.id,
                        sibling_index,
                        sibling_count,
                        prev_sibling_id,
                        next_sibling_id,
                    });
                    self.row_index_by_id.insert(msg.id, ix);
                }
            }
        }

        self.valid = true;
        self.rebuild_count = self.rebuild_count.saturating_add(1);
    }
}

/// Maximum number of message body `Arc<str>` snapshots retained per active conversation.
/// Keeps visible and recently-scrolled rows zero-copy on 10k-message threads while bounding RSS.
pub(super) const MAX_CACHED_MESSAGE_TEXTS: usize = 256;

/// Cached immutable `Arc<str>` snapshot for a single thread message body so repeated
/// frames pass `SharedString` to `TextView::markdown` in O(1) without deep-cloning
/// `Message::content` and hit `TextViewState::set_element_text`'s pointer-equality fast path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct MessageTextEntry {
    content: Arc<str>,
    content_len: usize,
    content_ptr: usize,
    dirty: bool,
}

/// Bounded per-conversation cache of immutable `Arc<str>` snapshots for thread messages.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct MessageTextCache {
    conversation_id: Option<ConversationId>,
    pub(super) entries: HashMap<MessageId, MessageTextEntry>,
    order: VecDeque<MessageId>,
    allocations: u64,
}

impl MessageTextCache {
    fn clear(&mut self) {
        self.conversation_id = None;
        self.entries.clear();
        self.order.clear();
    }

    fn sync_conversation(&mut self, conv_id: Option<ConversationId>) {
        if self.conversation_id != conv_id {
            self.entries.clear();
            self.order.clear();
            self.conversation_id = conv_id;
        }
    }

    fn mark_dirty(&mut self, msg_id: MessageId) {
        if let Some(entry) = self.entries.get_mut(&msg_id) {
            entry.dirty = true;
        }
    }

    fn get_or_insert(
        &mut self,
        conv_id: Option<ConversationId>,
        msg_id: MessageId,
        content: &str,
    ) -> Arc<str> {
        self.sync_conversation(conv_id);
        let ptr = content.as_ptr() as usize;
        let len = content.len();

        if let Some(entry) = self.entries.get_mut(&msg_id) {
            if !entry.dirty && entry.content_len == len && entry.content_ptr == ptr {
                return Arc::clone(&entry.content);
            }
            entry.content = Arc::from(content);
            entry.content_len = len;
            entry.content_ptr = ptr;
            entry.dirty = false;
            self.allocations = self.allocations.saturating_add(1);
            return Arc::clone(&entry.content);
        }

        while self.entries.len() >= MAX_CACHED_MESSAGE_TEXTS {
            let Some(evicted) = self.order.pop_front() else {
                break;
            };
            self.entries.remove(&evicted);
        }

        let shared: Arc<str> = Arc::from(content);
        self.entries.insert(
            msg_id,
            MessageTextEntry {
                content: Arc::clone(&shared),
                content_len: len,
                content_ptr: ptr,
                dirty: false,
            },
        );
        self.order.push_back(msg_id);
        self.allocations = self.allocations.saturating_add(1);
        shared
    }
}

impl ShaleUiState {
    /// Clears cached `Arc<str>` snapshots for thread message bodies.
    pub fn invalidate_message_text_cache(&mut self) {
        self.message_text_cache.get_mut().clear();
    }

    pub(super) fn mark_message_text_dirty(&mut self, msg_id: MessageId) {
        self.message_text_cache.get_mut().mark_dirty(msg_id);
    }

    /// Returns a cached `Arc<str>` snapshot for message `msg_id` on the active conversation
    /// (O(1) clone with stable pointer across frames while unchanged).
    #[must_use]
    pub fn message_content_shared(&self, msg_id: MessageId, content: &str) -> Arc<str> {
        let conv_id = self.active_tree.as_ref().map(|t| t.conversation().id);
        self.message_text_cache
            .borrow_mut()
            .get_or_insert(conv_id, msg_id, content)
    }

    /// Number of times a thread message body `Arc<str>` snapshot was allocated (diagnostic/test metric).
    #[must_use]
    pub fn message_content_cache_allocations(&self) -> u64 {
        self.message_text_cache.borrow().allocations
    }

    /// Marks the cached active path, sibling metadata, and branch map dirty so the next read recomputes them.
    pub fn invalidate_active_path_cache(&mut self) {
        self.active_path_cache.get_mut().valid = false;
        self.invalidate_branch_map_cache();
    }

    /// Recomputes the cached active path, per-node sibling metadata, first branched row,
    /// first pending tool call, and active-path usage/cost from the current [`Self::active_tree`],
    /// and invalidates the inspector branch-map cache.
    pub fn rebuild_active_path_cache(&mut self) {
        self.active_path_cache
            .get_mut()
            .rebuild_from(self.active_tree.as_ref());
        self.invalidate_branch_map_cache();
    }

    fn ensure_active_path_cache(&self) {
        let is_fresh = self
            .active_path_cache
            .borrow()
            .is_fresh_for(self.active_tree.as_ref());
        if !is_fresh {
            self.active_path_cache
                .borrow_mut()
                .rebuild_from(self.active_tree.as_ref());
        }
    }

    /// Returns the cached [`ActivePathNode`] at `row_ix` along the active branch in `O(1)` time.
    #[must_use]
    pub fn active_path_node(&self, row_ix: usize) -> Option<ActivePathNode> {
        self.ensure_active_path_cache();
        self.active_path_cache.borrow().nodes.get(row_ix).copied()
    }

    /// Returns the `O(1)` cached row index of `message_id` on the active branch, if present.
    #[must_use]
    pub fn active_row_index(&self, message_id: MessageId) -> Option<usize> {
        self.ensure_active_path_cache();
        self.active_path_cache
            .borrow()
            .row_index_by_id
            .get(&message_id)
            .copied()
    }

    /// Returns the cached row index of the first message on the active path with multiple siblings.
    #[must_use]
    pub fn first_branched_row(&self) -> Option<usize> {
        self.ensure_active_path_cache();
        self.active_path_cache.borrow().first_branched_row
    }

    /// Returns the cached first pending [`ToolCallId`] along the active path, if any.
    #[must_use]
    pub fn first_pending_tool_call_id(&self) -> Option<ToolCallId> {
        self.ensure_active_path_cache();
        self.active_path_cache
            .borrow()
            .first_pending_tool_call
            .map(|(_, tc_id)| tc_id)
    }

    /// Returns the cached aggregated token usage and USD cost along the active branch in `O(1)` time.
    #[must_use]
    pub fn active_path_usage_and_cost(&self) -> (TokenUsage, f64) {
        self.ensure_active_path_cache();
        let cache = self.active_path_cache.borrow();
        (cache.active_usage, cache.active_cost_usd)
    }

    /// Returns the cached estimated history tokens along the active branch in `O(1)` time.
    #[must_use]
    pub fn active_history_tokens(&self) -> usize {
        self.ensure_active_path_cache();
        self.active_path_cache.borrow().history_tokens
    }

    /// Marks `conversation_id` as actively compacting and updates [`Self::compaction_in_progress`].
    pub fn begin_compaction(&mut self, conversation_id: ConversationId) {
        self.compacting_conversation_id = Some(conversation_id);
        self.sync_compaction_in_progress();
    }

    /// Synchronizes [`Self::compaction_in_progress`] with whether the currently viewed
    /// conversation is the one undergoing compaction.
    pub fn sync_compaction_in_progress(&mut self) {
        let active_id = self.active_tree.as_ref().map(|t| t.conversation().id);
        self.compaction_in_progress = self.compacting_conversation_id.is_some()
            && active_id == self.compacting_conversation_id;
    }

    /// Returns how many times the active-path cache has been rebuilt.
    #[must_use]
    pub fn active_path_cache_rebuilds(&self) -> u64 {
        self.active_path_cache.borrow().rebuild_count
    }

    /// Returns the ordered messages along the active branch of the selected conversation.
    #[must_use]
    pub fn active_messages(&self) -> Vec<&Message> {
        let Some(tree) = self.active_tree.as_ref() else {
            return Vec::new();
        };
        self.ensure_active_path_cache();
        let cache = self.active_path_cache.borrow();
        let mut out = Vec::with_capacity(cache.nodes.len());
        for node in &cache.nodes {
            if let Some(msg) = tree.get(node.message_id) {
                out.push(msg);
            }
        }
        out
    }

    /// Returns the number of rows currently rendered in the active chat thread in `O(1)` time.
    #[must_use]
    pub fn active_message_count(&self) -> usize {
        self.ensure_active_path_cache();
        self.active_path_cache.borrow().nodes.len()
    }

    /// Returns the active conversation's ID, if a conversation is currently loaded.
    #[must_use]
    pub fn active_conversation_id(&self) -> Option<ConversationId> {
        self.active_tree.as_ref().map(|t| t.conversation().id)
    }

    /// Returns the active conversation title, or `"New chat"` when empty.
    #[must_use]
    pub fn active_conversation_title(&self) -> &str {
        self.active_tree
            .as_ref()
            .map_or("New chat", |tree| tree.conversation().title.as_str())
    }

    /// Returns `true` if any message on the active path is currently pending or streaming.
    #[must_use]
    pub fn is_streaming(&self) -> bool {
        let Some(tree) = self.active_tree.as_ref() else {
            return false;
        };
        self.ensure_active_path_cache();
        let cache = self.active_path_cache.borrow();
        cache.nodes.iter().rev().any(|node| {
            tree.get(node.message_id).is_some_and(|msg| {
                matches!(
                    msg.status,
                    MessageStatus::Pending | MessageStatus::Streaming
                )
            })
        })
    }

    /// Returns the currently streaming message ID, if any.
    #[must_use]
    pub fn streaming_message_id(&self) -> Option<MessageId> {
        let tree = self.active_tree.as_ref()?;
        self.ensure_active_path_cache();
        let cache = self.active_path_cache.borrow();
        cache
            .nodes
            .iter()
            .rev()
            .find(|node| {
                tree.get(node.message_id).is_some_and(|msg| {
                    matches!(
                        msg.status,
                        MessageStatus::Pending | MessageStatus::Streaming
                    )
                })
            })
            .map(|node| node.message_id)
    }

    /// Returns `(conversation_id, message_id, tool_call_id)` for the first pending
    /// tool approval along the active branch, matching the primary approval card in
    /// the chat thread.
    #[must_use]
    pub fn first_pending_tool_call(&self) -> Option<(ConversationId, MessageId, ToolCallId)> {
        let conv_id = self.active_tree.as_ref()?.conversation().id;
        self.ensure_active_path_cache();
        self.active_path_cache
            .borrow()
            .first_pending_tool_call
            .map(|(msg_id, tc_id)| (conv_id, msg_id, tc_id))
    }

    /// Returns `true` when an interactive pending tool-approval card is active in Chat
    /// mode and not obscured by a modal overlay.
    #[must_use]
    pub fn has_active_pending_approval(&self) -> bool {
        !self.standalone_quick_ask
            && !self.quick_ask_open
            && self.mode == AppMode::Chat
            && !self.command_palette_open
            && !self.global_search_open
            && !self.keyboard_cheatsheet_open
            && self.model_picker_target.is_none()
            && self.first_pending_tool_call().is_some()
    }

    /// Records a token-rate sample for the live streaming sparkline (max 40 samples).
    pub fn push_token_rate_sample(&mut self, tps: f32) {
        if self.token_rate_samples.len() >= 40 {
            self.token_rate_samples.remove(0);
        }
        self.token_rate_samples.push(tps.max(0.0));
    }

    /// Computes live estimated tokens for the composer draft plus all attached files/images.
    #[must_use]
    pub fn composer_token_estimate(&self, draft_text: &str) -> usize {
        let draft_tokens = estimate_tokens(draft_text);
        let attachment_tokens: usize = self
            .composer_attachments
            .iter()
            .map(estimate_attachment_tokens)
            .sum();
        draft_tokens.saturating_add(attachment_tokens)
    }

    /// Computes the ordered list of entries to display in the composer `@` context
    /// mention popover for the currently active [`MentionTrigger`].
    #[must_use]
    pub fn mention_entries(&self) -> Vec<MentionEntry> {
        let Some(trigger) = self.mention_trigger.as_ref() else {
            return Vec::new();
        };
        let filter_lower = trigger.filter.trim().to_ascii_lowercase();

        match trigger.category {
            None => {
                let mut entries: Vec<MentionEntry> = MentionCategory::ALL
                    .into_iter()
                    .filter(|cat| {
                        filter_lower.is_empty()
                            || cat.keyword().contains(&filter_lower)
                            || cat
                                .description()
                                .to_ascii_lowercase()
                                .contains(&filter_lower)
                    })
                    .map(MentionEntry::SelectCategory)
                    .collect();

                if !filter_lower.is_empty() {
                    for file in self
                        .indexed_files
                        .iter()
                        .filter(|f| {
                            f.relative_path.to_ascii_lowercase().contains(&filter_lower)
                                || f.folder_name.to_ascii_lowercase().contains(&filter_lower)
                        })
                        .take(6)
                    {
                        entries.push(MentionEntry::AttachIndexedFile(file.clone()));
                    }
                    for folder in self
                        .knowledge_folders
                        .iter()
                        .filter(|f| f.name.to_ascii_lowercase().contains(&filter_lower))
                        .take(4)
                    {
                        entries.push(MentionEntry::AttachKnowledgeFolder {
                            folder_id: folder.id.clone(),
                            name: folder.name.clone(),
                            indexed_files: folder.indexed_files,
                            enabled: folder.enabled,
                        });
                    }
                }
                entries
            }
            Some(MentionCategory::File) => {
                let mut entries: Vec<MentionEntry> = self
                    .indexed_files
                    .iter()
                    .filter(|f| {
                        filter_lower.is_empty()
                            || f.relative_path.to_ascii_lowercase().contains(&filter_lower)
                            || f.folder_name.to_ascii_lowercase().contains(&filter_lower)
                    })
                    .take(8)
                    .cloned()
                    .map(MentionEntry::AttachIndexedFile)
                    .collect();
                entries.push(MentionEntry::BrowseFile);
                entries
            }
            Some(MentionCategory::Folder) => {
                let mut entries: Vec<MentionEntry> = self
                    .knowledge_folders
                    .iter()
                    .filter(|f| {
                        filter_lower.is_empty()
                            || f.name.to_ascii_lowercase().contains(&filter_lower)
                            || f.path.to_ascii_lowercase().contains(&filter_lower)
                    })
                    .take(8)
                    .map(|f| MentionEntry::AttachKnowledgeFolder {
                        folder_id: f.id.clone(),
                        name: f.name.clone(),
                        indexed_files: f.indexed_files,
                        enabled: f.enabled,
                    })
                    .collect();
                entries.push(MentionEntry::AddLocalFolder);
                entries
            }
            Some(MentionCategory::Knowledge) => self
                .knowledge_preview_hits
                .iter()
                .take(8)
                .cloned()
                .map(MentionEntry::AttachKnowledgePassage)
                .collect(),
            Some(MentionCategory::Url) => {
                let raw = trigger.filter.trim();
                let url = if raw.is_empty() {
                    String::new()
                } else if raw.starts_with("http://") || raw.starts_with("https://") {
                    raw.to_owned()
                } else {
                    format!("https://{raw}")
                };
                vec![MentionEntry::FetchUrl(url)]
            }
        }
    }

    /// Returns the currently active knowledge folder, if any is enabled.
    #[must_use]
    pub fn active_knowledge_folder(&self) -> Option<&KnowledgeFolder> {
        self.knowledge_folders.iter().find(|f| f.enabled)
    }

    /// Computes the live next-turn [`ContextWindowBudget`] across the active thread's
    /// system prompt (`model_params.system_prompt` with fallback to the active preset),
    /// the `O(1)` cached active conversation path token sum, staged draft attachments,
    /// and current composer `draft_text`.
    #[must_use]
    pub fn next_turn_context_budget(&self, draft_text: &str) -> ContextWindowBudget {
        let system_prompt = self
            .model_params
            .system_prompt
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .or_else(|| {
                self.active_preset()
                    .map(|p| p.system_prompt.as_str())
                    .filter(|s| !s.trim().is_empty())
            });
        let ctx_window = self
            .active_model_info()
            .map_or(200_000usize, |m| m.context_window as usize);
        let history_tokens = self.active_history_tokens();

        calculate_context_budget_from_history_tokens(
            system_prompt,
            history_tokens,
            draft_text,
            &self.composer_attachments,
            ctx_window,
        )
    }

    /// Filters both saved [`PromptTemplate`]s (sorted by fuzzy relevance & `use_count`)
    /// and built-in slash action commands (`/fork`, `/arena`, `/system`, `/export`, `/theme`, `/clear`).
    ///
    /// Returns matches only when `draft` starts with `/` and contains no whitespace yet.
    #[must_use]
    pub fn filtered_slash_menu_items(&self, draft: &str) -> Vec<SlashMenuItem> {
        let trimmed = draft.trim_start();
        if !trimmed.starts_with('/') || trimmed.contains(char::is_whitespace) {
            return Vec::new();
        }
        let needle = trimmed.to_ascii_lowercase();
        let mut items: Vec<SlashMenuItem> = self
            .prompt_library
            .search(trimmed)
            .into_iter()
            .map(|m| SlashMenuItem::Prompt(m.template.clone()))
            .collect();

        let rest = needle.trim_start_matches('/');
        for cmd in BUILTIN_SLASH_ACTIONS {
            if needle == "/"
                || cmd.name.to_ascii_lowercase().starts_with(&needle)
                || cmd.description.to_ascii_lowercase().contains(rest)
            {
                items.push(SlashMenuItem::Action(*cmd));
            }
        }
        items
    }

    /// Returns `(scope_chip_label, is_custom_override)` for the active thread's effective system prompt.
    #[must_use]
    pub fn system_prompt_scope_label(&self) -> (String, bool) {
        let active_prompt = self
            .model_params
            .system_prompt
            .as_deref()
            .unwrap_or("")
            .trim();
        if let Some(preset) = self.active_preset() {
            let preset_prompt = preset.system_prompt.trim();
            if active_prompt.is_empty() || active_prompt == preset_prompt {
                return (format!("Inherited from {}", preset.name), false);
            }
            return ("Custom override".to_owned(), true);
        }
        if active_prompt.is_empty() {
            ("Default".to_owned(), false)
        } else {
            ("Custom override".to_owned(), true)
        }
    }
}

/// Filters built-in Composer `/` slash commands for a composer input value.
///
/// Returns matching commands only when `draft` begins with `/` and has no whitespace yet.
#[must_use]
pub fn filtered_slash_commands(draft: &str) -> Vec<&'static SlashCommand> {
    let trimmed = draft.trim_start();
    if !trimmed.starts_with('/') || trimmed.contains(char::is_whitespace) {
        return Vec::new();
    }
    let needle = trimmed.to_lowercase();
    BUILTIN_SLASH_COMMANDS
        .iter()
        .filter(|cmd| {
            needle == "/"
                || cmd.name.to_lowercase().starts_with(&needle)
                || cmd.description.to_lowercase().contains(&needle[1..])
        })
        .collect()
}

/// Strips Markdown formatting into clean plain text for `"Copy plain"`.
#[must_use]
pub fn strip_markdown_plain(md: &str) -> String {
    let mut out = String::with_capacity(md.len());
    for line in md.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with("```") {
            continue;
        }
        if trimmed.starts_with('|') && trimmed.ends_with('|') {
            let is_sep = trimmed.chars().all(|c| matches!(c, '|' | '-' | ':' | ' '));
            if is_sep {
                continue;
            }
            let cells: Vec<&str> = trimmed
                .trim_matches('|')
                .split('|')
                .map(str::trim)
                .collect();
            if !out.is_empty() {
                out.push('\n');
            }
            out.push_str(&cells.join(" — "));
            continue;
        }
        let mut s = line.trim_start();
        while let Some(rest) = s.strip_prefix('#') {
            s = rest;
        }
        s = s.trim_start_matches([' ', '>']);
        if let Some(rest) = s.strip_prefix("- ").or_else(|| s.strip_prefix("* ")) {
            s = rest;
        }
        let clean = s.replace("**", "").replace("__", "").replace('`', "");
        if !out.is_empty() {
            out.push('\n');
        }
        out.push_str(&clean);
    }
    out.trim().to_owned()
}

/// Formats a single-line plain-text branch-map preview by stripping Markdown syntax
/// (headings, blockquotes, list markers, emphasis, inline code, images, links) and
/// collapsing whitespace, truncated cleanly to `max_chars` characters.
#[must_use]
pub fn format_branch_preview(raw: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }
    let plain = strip_markdown_plain(raw);
    let unlinked = strip_inline_markdown_links(&plain);
    let cleaned = unlinked.replace("~~", "").replace(['*', '_'], "");

    let mut collapsed = String::with_capacity(cleaned.len().min(max_chars.saturating_mul(2)));
    for word in cleaned.split_whitespace() {
        if !collapsed.is_empty() {
            collapsed.push(' ');
        }
        collapsed.push_str(word);
    }

    let mut chars = collapsed.chars();
    let truncated: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        let trimmed = truncated.trim_end();
        format!("{trimmed}…")
    } else {
        truncated
    }
}

/// Replaces inline Markdown links `[label](url)` and images `![alt](url)` with their visible text.
fn strip_inline_markdown_links(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0usize;
    while i < bytes.len() {
        let is_image = bytes[i] == b'!' && bytes.get(i + 1) == Some(&b'[');
        let is_link = bytes[i] == b'[';
        if (is_image || is_link)
            && let Some(start_bracket) = Some(if is_image { i + 1 } else { i })
            && let Some(rel_close) = input.get(start_bracket + 1..).and_then(|s| s.find("]("))
        {
            let label_start = start_bracket + 1;
            let label_end = label_start + rel_close;
            let url_start = label_end + 2;
            if let Some(rel_paren) = input.get(url_start..).and_then(|s| s.find(')')) {
                if let Some(label) = input.get(label_start..label_end) {
                    out.push_str(label);
                }
                i = url_start + rel_paren + 1;
                continue;
            }
        }
        if let Some(ch) = input.get(i..).and_then(|s| s.chars().next()) {
            out.push(ch);
            i += ch.len_utf8();
        } else {
            break;
        }
    }
    out
}

/// Counts whitespace-delimited words in a message body.
#[must_use]
pub fn word_count(text: &str) -> usize {
    text.split_whitespace().count()
}

/// Rough client-side token estimate (`~4 chars / token`) for composer feedback.
#[must_use]
pub fn estimate_tokens(text: &str) -> usize {
    let chars = text.chars().count();
    if chars == 0 { 0 } else { chars.div_ceil(4) }
}
