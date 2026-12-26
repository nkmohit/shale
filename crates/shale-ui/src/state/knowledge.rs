//! Knowledge folders and the citations of replies.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet, VecDeque};

use chrono::{DateTime, Utc};
use shale_core::{
    AppCommand, ConversationId, KnowledgeFileStatus, KnowledgeIndexReport, KnowledgeIndexState,
    Message, MessageId,
};

use crate::distinct_names::distinct_names;

use crate::theme::{count_label, format_bytes, format_number};

use super::ShaleUiState;
use super::message_text::relative_time_short;

/// Maximum number of message citation entries retained in memory across conversations.
///
/// Eviction prioritizes inactive conversations in least-recently-used order so citations
/// belonging to the active conversation stay intact unless the active conversation alone
/// exceeds this cap.
pub const MAX_CACHED_MESSAGE_CITATIONS: usize = 256;

/// Local knowledge folder attached to the workspace for citation-backed answers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KnowledgeFolder {
    pub id: String,
    pub name: String,
    pub path: String,
    pub indexed_files: usize,
    pub chunk_count: usize,
    /// Chunks with a semantic vector for the configured embedding model, or
    /// `None` when semantic embeddings are not configured.
    pub semantic_chunk_count: Option<usize>,
    /// Default for conversations without their own override. Use
    /// [`ShaleUiState::is_knowledge_folder_active`] for the open conversation.
    pub enabled: bool,
    /// What the last index run left out, if the folder has been indexed.
    pub index_report: Option<KnowledgeIndexReport>,
    pub index_state: KnowledgeIndexState,
    pub last_indexed_at: Option<DateTime<Utc>>,
    /// Approximate database space used by the index, if it was measured.
    pub storage_bytes: Option<u64>,
}

impl KnowledgeFolder {
    /// Short label for an index that is not simply ready to use.
    #[must_use]
    pub fn index_badge(&self) -> Option<&'static str> {
        match self.index_state {
            KnowledgeIndexState::Never => Some("Needs indexing"),
            KnowledgeIndexState::Stopped => Some("Indexing stopped"),
            KnowledgeIndexState::Queued => Some("Waiting to index…"),
            KnowledgeIndexState::Indexing => Some("Indexing…"),
            KnowledgeIndexState::Unreachable => Some("Not reachable"),
            KnowledgeIndexState::Failed(_) => Some("Indexing failed"),
            KnowledgeIndexState::Ready => None,
        }
    }

    /// Age and size of the stored index, as in `Indexed 3h ago · 41.0 MB`.
    #[must_use]
    pub fn index_summary(&self) -> Option<String> {
        let mut summary = match relative_time_short(self.last_indexed_at?).as_str() {
            "now" => "Indexed just now".to_owned(),
            age => format!("Indexed {age} ago"),
        };
        if let Some(bytes) = self.storage_bytes {
            summary.push_str(&format!(" · {}", format_bytes(bytes)));
        }
        Some(summary)
    }

    /// Whether an index run of this folder waits or is in progress.
    #[must_use]
    pub fn is_being_indexed(&self) -> bool {
        matches!(
            self.index_state,
            KnowledgeIndexState::Queued | KnowledgeIndexState::Indexing
        )
    }

    /// Label of the button that starts an index run.
    #[must_use]
    pub fn index_action(&self) -> &'static str {
        match self.index_state {
            KnowledgeIndexState::Never => "Resume indexing",
            KnowledgeIndexState::Stopped => "Try again",
            _ => "Reindex",
        }
    }

    /// Whether the user can confirm that the files of an unreachable folder are gone.
    #[must_use]
    pub fn can_index_as_is(&self) -> bool {
        self.index_state == KnowledgeIndexState::Unreachable && self.indexed_files > 0
    }

    /// What went wrong in the last index run, and what the user can do about it.
    #[must_use]
    pub fn index_problem(&self) -> Option<String> {
        match &self.index_state {
            KnowledgeIndexState::Unreachable if self.can_index_as_is() => Some(
                "The folder is missing, empty or holds other files, so its earlier index was kept and chats can still quote it. If its drive or share is away, reconnect it and reindex. If you emptied the folder yourself, choose “Index as it is now” or remove it."
                    .into(),
            ),
            KnowledgeIndexState::Unreachable => Some(
                "The folder is missing. Reconnect its drive or share and reindex, or remove the folder."
                    .into(),
            ),
            KnowledgeIndexState::Stopped => Some(
                "The first index of this folder was stopped before it was complete, and does not start by itself again. Try again, or remove the folder."
                    .into(),
            ),
            KnowledgeIndexState::Failed(reason) => Some(reason.clone()),
            _ => None,
        }
    }

    /// Question asked before the folder is removed.
    #[must_use]
    pub fn remove_question(&self) -> String {
        let index = match self.indexed_files {
            0 => "index".to_owned(),
            files => format!("{}-file index", format_number(files as u64)),
        };
        let alternative = if self.enabled {
            "To keep the index, turn the folder off instead."
        } else {
            "The folder is already turned off, so chats do not use it."
        };
        format!(
            "Stop indexing “{}” and delete its {index}? Your own files stay where they are. {alternative}",
            self.name
        )
    }

    /// One line counting the files the last index run could not use, or `None`
    /// when there were none.
    #[must_use]
    pub fn skipped_files_summary(&self) -> Option<String> {
        let report = self.index_report.as_ref()?;
        let mut parts = Vec::new();
        if report.failed_count > 0 {
            let count = count_label(report.failed_count as u64, "file", "files");
            parts.push(format!("{count} could not be indexed"));
        }
        if report.online_only_count > 0 {
            let count = count_label(
                report.online_only_count as u64,
                "online-only file",
                "online-only files",
            );
            parts.push(format!("{count} skipped"));
        }
        (!parts.is_empty()).then(|| parts.join(" · "))
    }

    /// Warning for a folder over the index size limit, or `None` when the whole
    /// folder was covered.
    #[must_use]
    pub fn index_limit_notice(&self) -> Option<String> {
        let report = self.index_report.as_ref().filter(|r| r.truncated)?;
        let at_least = if report.scan_incomplete {
            "at least "
        } else {
            ""
        };
        Some(format!(
            "Indexed {} of {at_least}{} (limit reached). To index the rest, exclude files with a .shaleignore file or add smaller subfolders instead.",
            format_number(self.indexed_files as u64),
            count_label(report.eligible_files as u64, "file", "files"),
        ))
    }
}

/// Files processed so far by a folder index. `total` is `0` while the index is
/// queued or still scanning the folder.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KnowledgeIndexProgress {
    pub done: usize,
    pub total: usize,
}

impl KnowledgeIndexProgress {
    /// Short status shown in place of the folder's file count.
    #[must_use]
    pub fn label(self) -> String {
        if self.total == 0 {
            "Preparing index".to_owned()
        } else {
            format!("Indexing {}/{}", self.done, self.total)
        }
    }
}

impl KnowledgeFolder {
    /// Index size shown on the folder card, with semantic coverage when semantic
    /// embeddings are configured.
    #[must_use]
    pub fn stats_label(&self) -> String {
        let mut label = count_label(self.indexed_files as u64, "file", "files");
        if self.chunk_count > 0 {
            label.push_str(&format!(
                " · {}",
                count_label(self.chunk_count as u64, "chunk", "chunks")
            ));
            if let Some(semantic) = self.semantic_chunk_count {
                label.push_str(&format!(
                    " · {}/{} semantic",
                    format_number(semantic as u64),
                    format_number(self.chunk_count as u64)
                ));
            }
        }
        label
    }
}

/// Citation reference displayed as `[1]` pills and in the collapsible `Sources (N)` drawer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KnowledgeCitation {
    pub index: usize,
    /// Owning knowledge folder identifier (empty or built-in id for web citations).
    pub folder_id: String,
    /// Display name of the knowledge folder that `path` is relative to, or
    /// `Web` for web citations.
    pub folder_name: String,
    pub path: String,
    /// 1-indexed inclusive line range covered by `excerpt`.
    pub start_line: usize,
    pub end_line: usize,
    pub excerpt: String,
    /// Source page for web citations; `None` for local knowledge passages.
    pub url: Option<String>,
    pub file_status: KnowledgeFileStatus,
}

impl From<shale_core::KnowledgeCitation> for KnowledgeCitation {
    fn from(citation: shale_core::KnowledgeCitation) -> Self {
        Self {
            index: citation.citation_index,
            folder_id: citation.folder_id,
            folder_name: citation.folder_name,
            path: citation.relative_path,
            start_line: citation.start_line,
            end_line: citation.end_line,
            excerpt: citation.excerpt,
            url: citation.url,
            file_status: citation.file_status,
        }
    }
}

impl KnowledgeCitation {
    /// Notice for a file that is no longer the one the reply was based on.
    #[must_use]
    pub fn status_notice(&self) -> Option<&'static str> {
        match self.file_status {
            KnowledgeFileStatus::Unknown | KnowledgeFileStatus::Unchanged => None,
            KnowledgeFileStatus::Changed => {
                Some("File differs from the version used for this reply")
            }
            KnowledgeFileStatus::Missing => Some("File not found"),
            KnowledgeFileStatus::FolderRemoved => Some("Folder is not in Local Knowledge"),
        }
    }

    /// Formats the path and line range as `path:12` or `path:12-48`. A web
    /// citation is just its page title.
    #[must_use]
    pub fn location(&self) -> String {
        format!("{}{}", self.path, self.line_suffix())
    }

    /// Formats only the line range, as `:12` or `:12-48`. Empty for web pages.
    #[must_use]
    pub fn line_suffix(&self) -> String {
        if self.url.is_some() {
            String::new()
        } else if self.start_line == self.end_line {
            format!(":{}", self.start_line)
        } else {
            format!(":{}-{}", self.start_line, self.end_line)
        }
    }
}

impl ShaleUiState {
    fn is_active_conversation_citation(&self, message_id: MessageId) -> bool {
        let Some(tree) = self.active_tree.as_ref() else {
            return false;
        };
        let active_conv_id = tree.conversation().id;
        self.message_citation_conversations
            .get(&message_id)
            .is_some_and(|&conv_id| conv_id == active_conv_id)
            || tree.get(message_id).is_some()
    }

    pub(super) fn remove_message_citation(&mut self, message_id: MessageId) {
        self.message_citations.remove(&message_id);
        self.message_citation_conversations.remove(&message_id);
        self.expanded_sources.remove(&message_id);
    }

    /// Citations to show with `message`: the cached ones, which know the state of the
    /// files, or else the ones saved with the message.
    #[must_use]
    pub fn citations_for_message(&self, message: &Message) -> Cow<'_, [KnowledgeCitation]> {
        match self.message_citations.get(&message.id) {
            Some(cached) if !cached.is_empty() => Cow::Borrowed(cached),
            _ => message
                .citations
                .iter()
                .cloned()
                .map(KnowledgeCitation::from)
                .collect(),
        }
    }

    /// Inserts or replaces RAG citations for `message_id` under `conversation_id`, refreshes
    /// its recency order, and enforces [`MAX_CACHED_MESSAGE_CITATIONS`] while preserving
    /// active-conversation citations ahead of inactive ones.
    ///
    /// Returns any message IDs belonging to the active conversation that were evicted to
    /// enforce the cache bound, so callers can invalidate their cached virtual-list heights.
    pub fn insert_message_citations(
        &mut self,
        conversation_id: ConversationId,
        message_id: MessageId,
        citations: Vec<KnowledgeCitation>,
    ) -> Vec<MessageId> {
        self.message_citation_order.retain(|&id| id != message_id);
        if citations.is_empty() {
            self.remove_message_citation(message_id);
            return Vec::new();
        }
        self.message_citations.insert(message_id, citations);
        self.message_citation_conversations
            .insert(message_id, conversation_id);
        self.message_citation_order.push_back(message_id);
        self.enforce_message_citations_cap()
    }

    /// Prunes all cached citations associated with `conversation_id`, covering both tracked
    /// entries from any conversation and any untracked entries present in the active tree.
    pub(super) fn prune_conversation_citations(&mut self, conversation_id: ConversationId) {
        let mut to_remove: Vec<MessageId> = self
            .message_citation_conversations
            .iter()
            .filter_map(|(&msg_id, &conv_id)| (conv_id == conversation_id).then_some(msg_id))
            .collect();

        if let Some(tree) = self.active_tree.as_ref()
            && tree.conversation().id == conversation_id
        {
            for msg in tree.all_messages() {
                if self.message_citations.contains_key(&msg.id) {
                    to_remove.push(msg.id);
                }
            }
        }

        if to_remove.is_empty() {
            return;
        }

        let remove_set: HashSet<MessageId> = to_remove.into_iter().collect();
        for msg_id in &remove_set {
            self.remove_message_citation(*msg_id);
        }
        self.message_citation_order
            .retain(|id| !remove_set.contains(id));
    }

    /// Promotes cached citations belonging to the active conversation to the most-recent end
    /// of the eviction queue so revisiting a thread refreshes its recency.
    pub(super) fn touch_active_conversation_citations(&mut self) {
        let Some(tree) = self.active_tree.as_ref() else {
            return;
        };
        let active_conv_id = tree.conversation().id;

        let mut untracked_active = Vec::new();
        for msg in tree.all_messages() {
            if self.message_citations.contains_key(&msg.id)
                && !self.message_citation_conversations.contains_key(&msg.id)
            {
                untracked_active.push(msg.id);
            }
        }
        for msg_id in untracked_active {
            self.message_citation_conversations
                .insert(msg_id, active_conv_id);
            if !self.message_citation_order.contains(&msg_id) {
                self.message_citation_order.push_back(msg_id);
            }
        }

        let mut inactive = VecDeque::with_capacity(self.message_citation_order.len());
        let mut active = Vec::new();
        while let Some(msg_id) = self.message_citation_order.pop_front() {
            if !self.message_citations.contains_key(&msg_id) {
                self.message_citation_conversations.remove(&msg_id);
                continue;
            }
            if self.is_active_conversation_citation(msg_id) {
                active.push(msg_id);
            } else {
                inactive.push_back(msg_id);
            }
        }
        for msg_id in active {
            inactive.push_back(msg_id);
        }
        self.message_citation_order = inactive;
    }

    /// Enforces [`MAX_CACHED_MESSAGE_CITATIONS`] by evicting least-recently-used inactive
    /// conversation citations first, and only evicting oldest active-conversation citations
    /// if the active conversation alone exceeds the cap.
    ///
    /// Returns any evicted message IDs that belonged to the active conversation so callers
    /// can invalidate their cached timeline row heights.
    pub(super) fn enforce_message_citations_cap(&mut self) -> Vec<MessageId> {
        self.message_citation_order
            .retain(|id| self.message_citations.contains_key(id));
        self.message_citation_conversations
            .retain(|id, _| self.message_citations.contains_key(id));

        if self.message_citations.len() <= MAX_CACHED_MESSAGE_CITATIONS {
            return Vec::new();
        }

        // Pass 1: evict oldest tracked entries belonging to inactive conversations.
        let mut retained = VecDeque::with_capacity(self.message_citation_order.len());
        while let Some(msg_id) = self.message_citation_order.pop_front() {
            if self.message_citations.len() > MAX_CACHED_MESSAGE_CITATIONS
                && !self.is_active_conversation_citation(msg_id)
            {
                self.remove_message_citation(msg_id);
            } else {
                retained.push_back(msg_id);
            }
        }
        self.message_citation_order = retained;

        // Pass 1b: evict any untracked inactive entries inserted directly into `message_citations`.
        if self.message_citations.len() > MAX_CACHED_MESSAGE_CITATIONS {
            let tracked: HashSet<MessageId> = self.message_citation_order.iter().copied().collect();
            let excess = self.message_citations.len() - MAX_CACHED_MESSAGE_CITATIONS;
            let untracked_inactive: Vec<MessageId> = self
                .message_citations
                .keys()
                .copied()
                .filter(|id| !tracked.contains(id) && !self.is_active_conversation_citation(*id))
                .take(excess)
                .collect();
            for msg_id in untracked_inactive {
                self.remove_message_citation(msg_id);
            }
        }

        // Pass 2: strict bound — if the active conversation alone exceeds the cap, evict its
        // oldest entries so memory never grows unboundedly.
        let mut evicted_active = Vec::new();
        while self.message_citations.len() > MAX_CACHED_MESSAGE_CITATIONS {
            let Some(evicted_id) = self
                .message_citation_order
                .pop_front()
                .or_else(|| self.message_citations.keys().next().copied())
            else {
                break;
            };
            let was_active = self.is_active_conversation_citation(evicted_id);
            self.remove_message_citation(evicted_id);
            if was_active {
                evicted_active.push(evicted_id);
            }
        }
        evicted_active
    }

    /// Returns the first knowledge folder used by the open conversation, if any.
    #[must_use]
    pub fn active_knowledge_folder(&self) -> Option<&KnowledgeFolder> {
        self.active_knowledge_folders().next()
    }

    /// Knowledge folders used by the open conversation.
    pub fn active_knowledge_folders(&self) -> impl Iterator<Item = &KnowledgeFolder> {
        self.knowledge_folders
            .iter()
            .filter(|f| self.is_knowledge_folder_active(f))
    }

    /// Folder overrides of the open conversation, or of the blank new chat.
    #[must_use]
    pub fn current_knowledge_overrides(&self) -> Option<&HashMap<String, bool>> {
        match self.active_conversation_id() {
            Some(id) => self.conversation_knowledge_overrides.get(&id),
            None => Some(&self.draft_knowledge_overrides),
        }
        .filter(|overrides| !overrides.is_empty())
    }

    /// Whether the open conversation uses `folder`: its own override if it has
    /// one, otherwise the folder's default.
    #[must_use]
    pub fn is_knowledge_folder_active(&self, folder: &KnowledgeFolder) -> bool {
        self.current_knowledge_overrides()
            .and_then(|overrides| overrides.get(&folder.id).copied())
            .unwrap_or(folder.enabled)
    }

    /// Whether the next turn in the open conversation should retrieve knowledge.
    #[must_use]
    pub fn uses_knowledge(&self) -> bool {
        self.knowledge_rag_enabled && self.active_knowledge_folder().is_some()
    }

    /// Turns a folder on or off for the open conversation only and returns the
    /// command that persists it. In a blank new chat the choice is kept as a draft
    /// and persisted once the conversation exists, so there is no command yet.
    #[must_use]
    pub fn set_knowledge_folder_active(
        &mut self,
        folder_id: &str,
        enabled: bool,
    ) -> Option<AppCommand> {
        let default_enabled = self
            .knowledge_folders
            .iter()
            .find(|f| f.id == folder_id)?
            .enabled;
        let conversation_id = self.active_conversation_id();
        let overrides = match conversation_id {
            Some(id) => self.conversation_knowledge_overrides.entry(id).or_default(),
            None => &mut self.draft_knowledge_overrides,
        };
        // Only turning a folder on can mean "follow the default again". Turning it
        // off is always stored: the default shown here may not be saved yet, and
        // following an older default could search a folder the user turned off.
        let follows_default = enabled && default_enabled;
        let choice = (!follows_default).then_some(enabled);
        match choice {
            Some(enabled) => overrides.insert(folder_id.to_owned(), enabled),
            None => overrides.remove(folder_id),
        };
        conversation_id.map(
            |conversation_id| AppCommand::SetConversationKnowledgeFolder {
                conversation_id,
                folder_id: folder_id.to_owned(),
                enabled: choice,
            },
        )
    }

    /// Returns the name to show and announce for each knowledge folder, in list order.
    ///
    /// Folder names default to the last path component, so `work/notes` and `personal/notes` are
    /// both called "notes". Those are told apart as "notes (work)" and "notes (personal)".
    #[must_use]
    pub fn distinct_knowledge_folder_names(&self) -> Vec<String> {
        let items: Vec<_> = self
            .knowledge_folders
            .iter()
            .map(|folder| (folder.name.as_str(), folder.path.as_str()))
            .collect();
        distinct_names(&items)
    }

    /// Builds the full path to copy for a local citation when its folder is
    /// registered, or falls back to `relative_path` when the folder was removed.
    /// Returns `None` for invalid or escaping relative paths.
    #[must_use]
    pub fn knowledge_citation_copy_path(
        &self,
        folder_id: &str,
        relative_path: &str,
    ) -> Option<String> {
        if !shale_core::is_safe_knowledge_relative_path(relative_path) {
            return None;
        }
        let Some(folder) = self.knowledge_folders.iter().find(|f| f.id == folder_id) else {
            return Some(relative_path.to_owned());
        };
        let sep = if folder.path.contains('\\') {
            '\\'
        } else {
            '/'
        };
        let base = folder.path.trim_end_matches(['/', '\\']);
        let rel = if sep == '\\' {
            relative_path.replace('/', "\\")
        } else {
            relative_path.to_owned()
        };
        if base.is_empty() {
            Some(format!("{sep}{rel}"))
        } else {
            Some(format!("{base}{sep}{rel}"))
        }
    }
}
