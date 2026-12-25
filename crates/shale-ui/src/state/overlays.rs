//! The inspector with its branch map, the global search and the empty state.

use std::sync::Arc;

use shale_core::late_keychain_note;
use shale_core::{
    AppCommand, BranchMapRow, ConversationId, ConversationTree, MessageId, SearchHit,
    SearchHitSource, SearchIndexStatus,
};

use super::ShaleUiState;

/// Viewport width breakpoint below which the right Inspector auto-collapses unless pinned open.
pub const INSPECTOR_AUTO_COLLAPSE_WIDTH: f32 = 1180.0;

/// Viewport width breakpoint below which opening the Artifact Pane auto-collapses the Inspector.
pub const ARTIFACT_PANE_AUTO_COLLAPSE_WIDTH: f32 = 1280.0;

/// Cached whole-tree branch-map topology for the right Inspector panel.
///
/// Holds one row per message at every conversation size, so no turn or fork is ever
/// left out; the Inspector virtualizes the rows and resolves preview text only for the
/// visible ones. Keyed by [`ShaleUiState::branch_map_generation`] and active-tree
/// identity so streaming token deltas do not walk the tree every frame.
#[derive(Debug, Clone, Default)]
pub(super) struct BranchMapCache {
    pub(super) valid: bool,
    pub(super) generation: u64,
    pub(super) conversation_id: Option<ConversationId>,
    pub(super) active_leaf: Option<MessageId>,
    pub(super) tree_len: usize,
    pub(super) rows: Arc<Vec<BranchMapRow>>,
    active_leaf_row: Option<usize>,
    fork_count: usize,
    pub(super) rebuild_count: u64,
}

impl BranchMapCache {
    pub(super) fn clear(&mut self) {
        self.valid = false;
        self.conversation_id = None;
        self.active_leaf = None;
        self.tree_len = 0;
        self.rows = Arc::new(Vec::new());
        self.active_leaf_row = None;
        self.fork_count = 0;
    }

    pub(super) fn is_fresh_for(&self, state: &ShaleUiState) -> bool {
        if !self.valid || self.generation != state.branch_map_generation {
            return false;
        }
        match state.active_tree.as_ref() {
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

    pub(super) fn rebuild_from(&mut self, state: &ShaleUiState) {
        let rows = match state.active_tree.as_ref() {
            None => {
                self.conversation_id = None;
                self.active_leaf = None;
                self.tree_len = 0;
                Vec::new()
            }
            Some(tree) => {
                self.conversation_id = Some(tree.conversation().id);
                self.active_leaf = tree.conversation().active_leaf;
                self.tree_len = tree.len();

                tree.branch_map_rows()
            }
        };

        self.valid = true;
        self.generation = state.branch_map_generation;
        self.active_leaf_row = rows.iter().position(|row| row.is_active_leaf);
        // Every sibling after the first is one fork, wherever it sits in the tree.
        self.fork_count = rows.iter().filter(|row| row.sibling_index > 0).count();
        self.rows = Arc::new(rows);
        self.rebuild_count = self.rebuild_count.saturating_add(1);
    }
}

impl ShaleUiState {
    /// Increments the branch-map generation counter and marks the inspector branch-map cache dirty.
    pub fn invalidate_branch_map_cache(&mut self) {
        self.branch_map_generation = self.branch_map_generation.saturating_add(1);
        self.branch_map_cache.get_mut().valid = false;
    }

    /// Drops the cached inspector branch-map nodes immediately (used when switching or
    /// closing conversations so old `SubtreeNode` allocations are not retained while the
    /// inspector is closed).
    pub fn clear_branch_map_cache(&mut self) {
        self.branch_map_generation = self.branch_map_generation.saturating_add(1);
        self.branch_map_cache.get_mut().clear();
    }

    /// Returns the monotonic generation counter for inspector branch-map topology.
    #[must_use]
    pub const fn branch_map_generation(&self) -> u64 {
        self.branch_map_generation
    }

    fn ensure_branch_map_cache(&self) {
        let is_fresh = self.branch_map_cache.borrow().is_fresh_for(self);
        if !is_fresh {
            self.branch_map_cache.borrow_mut().rebuild_from(self);
        }
    }

    /// Returns the cached whole-tree inspector branch map and its fork count in `O(1)` time
    /// on cache hits. Callers must virtualize: there is one row per message in the tree.
    #[must_use]
    pub fn cached_branch_map(&self) -> (Arc<Vec<BranchMapRow>>, usize) {
        self.ensure_branch_map_cache();
        let cache = self.branch_map_cache.borrow();
        (Arc::clone(&cache.rows), cache.fork_count)
    }

    /// Row index of the active leaf within [`Self::cached_branch_map`].
    #[must_use]
    pub fn branch_map_active_leaf_row(&self) -> Option<usize> {
        self.ensure_branch_map_cache();
        self.branch_map_cache.borrow().active_leaf_row
    }

    /// Returns how many times the inspector branch-map cache has been rebuilt.
    #[must_use]
    pub fn branch_map_cache_rebuilds(&self) -> u64 {
        self.branch_map_cache.borrow().rebuild_count
    }

    /// Returns whether the right inspector is effectively collapsed for a given viewport width.
    #[must_use]
    pub fn effective_inspector_collapsed_for_width(&self, viewport_width: f32) -> bool {
        if self.inspector_collapsed {
            return true;
        }
        viewport_width < INSPECTOR_AUTO_COLLAPSE_WIDTH && !self.inspector_user_pinned_open
    }

    /// Toggles the right inspector for the given viewport width, respecting narrow auto-collapse
    /// and manual user overrides.
    pub fn toggle_inspector_for_width(&mut self, viewport_width: f32) {
        let currently_collapsed = self.effective_inspector_collapsed_for_width(viewport_width);
        // From here on the inspector is as the user wants it.
        self.artifact_pane.restore_inspector_on_close = false;
        if currently_collapsed {
            self.inspector_collapsed = false;
            self.inspector_user_pinned_open = viewport_width < INSPECTOR_AUTO_COLLAPSE_WIDTH;
        } else {
            self.inspector_collapsed = true;
            self.inspector_user_pinned_open = false;
        }
    }

    /// Synchronizes responsive inspector override state when the window is resized.
    ///
    /// Returning to a wide viewport clears any narrow-mode manual pin so that shrinking
    /// below the breakpoint later will auto-hide the inspector again.
    pub fn sync_responsive_inspector_for_width(&mut self, viewport_width: f32) {
        if viewport_width >= INSPECTOR_AUTO_COLLAPSE_WIDTH {
            self.inspector_user_pinned_open = false;
        }
    }

    /// Advances this window's monotonic Global Search sequence, records the active
    /// query locally, and returns a window-scoped [`AppCommand::SearchConversations`].
    #[must_use]
    pub fn begin_global_search(&mut self, query: String, limit: usize) -> AppCommand {
        let request_seq = self.search_request_seq.saturating_add(1);
        self.search_request_seq = request_seq;
        self.search_query = query.clone();
        self.global_search_selected = 0;
        self.search_is_repeat = false;
        AppCommand::SearchConversations {
            window_id: self.window_id,
            request_seq,
            query,
            limit,
            role: self.global_search_role_filter,
            has_code: self.global_search_has_code_only,
        }
    }

    /// Searches for the current query again, keeping the selected hit.
    #[must_use]
    pub fn repeat_global_search(&mut self, limit: usize) -> AppCommand {
        let selected = self.global_search_selected;
        // A new query still on its way has no answer yet whose selection could be kept.
        let is_repeat =
            self.search_is_repeat || self.last_applied_search_seq == self.search_request_seq;
        let command = self.begin_global_search(self.search_query.clone(), limit);
        self.global_search_selected = selected;
        self.search_is_repeat = is_repeat;
        command
    }

    /// Drops the Global Search hits of a conversation in which something was deleted: their
    /// snippets and titles can hold the deleted text. Returns whether the search must be
    /// repeated, which brings the hits that still exist back.
    ///
    /// The tree of the conversation may not be loaded here, so this cannot tell which of its
    /// messages are gone.
    pub(super) fn drop_search_hits_of(&mut self, conversation_id: ConversationId) -> bool {
        let selected = self
            .filtered_search_hits()
            .get(self.global_search_selected)
            .map(|hit| (hit.conversation_id, hit.message_id));
        let shown = self.search_hits.len();
        self.search_hits
            .retain(|hit| hit.conversation_id != conversation_id);
        let dropped = self.search_hits.len() != shown;
        if dropped {
            self.global_search_selected = self
                .filtered_search_hits()
                .iter()
                .position(|hit| Some((hit.conversation_id, hit.message_id)) == selected)
                .unwrap_or(0);
        }
        // An answer still on its way may have been read before the deletion.
        let answer_on_its_way = self.last_applied_search_seq < self.search_request_seq;
        (dropped || answer_on_its_way) && !self.search_query.trim().is_empty()
    }

    /// Text that tells the user why Global Search can miss messages, if it can.
    #[must_use]
    pub fn search_incomplete_notice(&self) -> Option<String> {
        if !self.search_results_incomplete {
            return None;
        }
        Some(match self.search_index_status {
            SearchIndexStatus::Updating { percent } => format!(
                "Preparing older messages for search ({percent}% done). Results may be incomplete."
            ),
            SearchIndexStatus::Paused => "Some older messages are not prepared for search yet, \
                 so results may be incomplete. Shale continues the next time it starts."
                .to_owned(),
            // The repeated search has not answered yet.
            SearchIndexStatus::Ready => "These results may be missing older messages.".to_owned(),
        })
    }

    /// Returns global search hits filtered by active role and `Has Code` chips.
    #[must_use]
    pub fn filtered_search_hits(&self) -> Vec<SearchHit> {
        self.search_hits
            .iter()
            .filter(|hit| {
                let is_title = hit.source == SearchHitSource::Title;
                let role_ok = self
                    .global_search_role_filter
                    .is_none_or(|r| !is_title && hit.role == r);
                let code_ok = !self.global_search_has_code_only
                    || (!is_title && search_hit_has_code(hit, self.active_tree.as_ref()));
                role_ok && code_ok
            })
            .cloned()
            .collect()
    }

    /// Subtitle displayed under the empty chat welcome hero.
    #[must_use]
    pub fn empty_state_description(&self) -> &'static str {
        if self.secret_store_volatile {
            concat!(
                "Local-first. Any model. OS keychain unavailable — keys you enter now stay in memory for this session only (cleared on restart). ",
                late_keychain_note!()
            )
        } else {
            "Local-first. Any model. Your keys stay in the OS keychain."
        }
    }
}

/// Returns `true` if a [`SearchHit`] contains code markers in its backing message or snippet.
#[must_use]
pub fn search_hit_has_code(hit: &SearchHit, active_tree: Option<&ConversationTree>) -> bool {
    if hit.source == SearchHitSource::Title {
        return false;
    }
    if hit.has_code || hit.snippet.contains("```") || hit.snippet.contains('`') {
        return true;
    }
    if let Some(msg_id) = hit.message_id
        && let Some(tree) = active_tree
        && let Some(msg) = tree.get(msg_id)
    {
        return msg.content.contains("```") || msg.content.contains('`');
    }
    false
}
