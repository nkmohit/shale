//! Sidebar filtering, grouping, folder projections, and recency formatting.

use std::collections::HashMap;
use std::sync::Arc;

use chrono::{Duration, Utc};
use shale_core::{ConversationId, ConversationSummary, FolderId};

use super::{ShaleUiState, SidebarDisplayRow};

/// Cached grouped/filtered sidebar display rows and visible conversation IDs.
///
/// Keyed by [`ShaleUiState::sidebar_generation`] and cheap structural guards so
/// streaming token deltas never re-lowercase titles, call `Utc::now()`, or regroup
/// thousands of conversations.
#[derive(Debug, Clone, Default)]
pub(super) struct SidebarCache {
    valid: bool,
    generation: u64,
    conversations_len: usize,
    folders_len: usize,
    collapsed_folders_len: usize,
    creating_folder: bool,
    search_query: String,
    rows: Arc<Vec<SidebarDisplayRow>>,
    visible_conversation_ids: Vec<ConversationId>,
    flat_to_display_row: Vec<usize>,
    rebuild_count: u64,
}

impl SidebarCache {
    fn is_fresh_for(&self, state: &ShaleUiState) -> bool {
        self.valid
            && self.generation == state.sidebar_generation
            && self.conversations_len == state.conversations.len()
            && self.folders_len == state.folders.len()
            && self.collapsed_folders_len == state.collapsed_folders.len()
            && self.creating_folder == state.creating_folder
            && self.search_query == state.sidebar_search_query
    }

    fn rebuild_from(&mut self, state: &ShaleUiState) {
        let query = state.sidebar_search_query.trim().to_lowercase();
        let now = Utc::now();

        let mut pinned: Vec<usize> = Vec::new();
        let mut foldered: HashMap<FolderId, Vec<usize>> = HashMap::new();
        let mut today: Vec<usize> = Vec::new();
        let mut yesterday: Vec<usize> = Vec::new();
        let mut earlier: Vec<usize> = Vec::new();

        for (conv_idx, conv) in state.conversations.iter().enumerate() {
            if !query.is_empty() && !conv.title.to_lowercase().contains(&query) {
                continue;
            }
            if conv.pinned {
                pinned.push(conv_idx);
            } else if let Some(fid) = conv.folder_id {
                foldered.entry(fid).or_default().push(conv_idx);
            } else {
                let age = now - conv.updated_at;
                if age < Duration::hours(24) {
                    today.push(conv_idx);
                } else if age < Duration::hours(48) {
                    yesterday.push(conv_idx);
                } else {
                    earlier.push(conv_idx);
                }
            }
        }

        let mut rows = Vec::with_capacity(state.conversations.len() + state.folders.len() + 6);
        let mut visible_ids = Vec::with_capacity(state.conversations.len());
        let mut flat_to_display = Vec::with_capacity(state.conversations.len());

        let push_conv = |rows: &mut Vec<SidebarDisplayRow>,
                         visible_ids: &mut Vec<ConversationId>,
                         flat_to_display: &mut Vec<usize>,
                         conv_idx: usize,
                         is_today: bool,
                         in_folder: bool| {
            let conv = &state.conversations[conv_idx];
            let flat_index = visible_ids.len();
            let display_ix = rows.len();
            visible_ids.push(conv.id);
            flat_to_display.push(display_ix);
            rows.push(SidebarDisplayRow::Conversation {
                conversation_index: conv_idx,
                conversation_id: conv.id,
                flat_index,
                is_today,
                in_folder,
                relative_time: relative_time_short_at(conv.updated_at, now),
            });
        };

        if state.creating_folder {
            rows.push(SidebarDisplayRow::CreateFolderInput);
        }

        if !pinned.is_empty() {
            rows.push(SidebarDisplayRow::SectionHeader("PINNED"));
            for conv_idx in pinned {
                push_conv(
                    &mut rows,
                    &mut visible_ids,
                    &mut flat_to_display,
                    conv_idx,
                    true,
                    false,
                );
            }
        }

        if !state.folders.is_empty() {
            rows.push(SidebarDisplayRow::FoldersHeader);
            for (folder_index, folder) in state.folders.iter().enumerate() {
                let items = foldered.get(&folder.id).map(Vec::as_slice).unwrap_or(&[]);
                let collapsed = state.collapsed_folders.contains(&folder.id);
                rows.push(SidebarDisplayRow::Folder {
                    folder_index,
                    folder_id: folder.id,
                    name: folder.name.clone(),
                    item_count: items.len(),
                    collapsed,
                });
                if !collapsed {
                    for &conv_idx in items {
                        push_conv(
                            &mut rows,
                            &mut visible_ids,
                            &mut flat_to_display,
                            conv_idx,
                            true,
                            true,
                        );
                    }
                }
            }
        }

        if !today.is_empty() {
            rows.push(SidebarDisplayRow::SectionHeader("TODAY"));
            for conv_idx in today {
                push_conv(
                    &mut rows,
                    &mut visible_ids,
                    &mut flat_to_display,
                    conv_idx,
                    true,
                    false,
                );
            }
        }

        if !yesterday.is_empty() {
            rows.push(SidebarDisplayRow::SectionHeader("YESTERDAY"));
            for conv_idx in yesterday {
                push_conv(
                    &mut rows,
                    &mut visible_ids,
                    &mut flat_to_display,
                    conv_idx,
                    false,
                    false,
                );
            }
        }

        if !earlier.is_empty() {
            rows.push(SidebarDisplayRow::SectionHeader("EARLIER"));
            for conv_idx in earlier {
                push_conv(
                    &mut rows,
                    &mut visible_ids,
                    &mut flat_to_display,
                    conv_idx,
                    false,
                    false,
                );
            }
        }

        self.valid = true;
        self.generation = state.sidebar_generation;
        self.conversations_len = state.conversations.len();
        self.folders_len = state.folders.len();
        self.collapsed_folders_len = state.collapsed_folders.len();
        self.creating_folder = state.creating_folder;
        self.search_query = state.sidebar_search_query.clone();
        self.rows = Arc::new(rows);
        self.visible_conversation_ids = visible_ids;
        self.flat_to_display_row = flat_to_display;
        self.rebuild_count = self.rebuild_count.saturating_add(1);
    }
}

impl ShaleUiState {
    /// Increments the sidebar generation counter and marks the grouped sidebar cache dirty.
    pub fn bump_sidebar_generation(&mut self) {
        self.sidebar_generation = self.sidebar_generation.saturating_add(1);
        self.sidebar_cache.get_mut().valid = false;
    }

    /// Returns the monotonic generation counter for sidebar grouping inputs.
    #[must_use]
    pub const fn sidebar_generation(&self) -> u64 {
        self.sidebar_generation
    }

    fn ensure_sidebar_cache(&self) {
        let is_fresh = self.sidebar_cache.borrow().is_fresh_for(self);
        if !is_fresh {
            self.sidebar_cache.borrow_mut().rebuild_from(self);
        }
    }

    /// Returns the cached flattened sidebar display rows in `O(1)` time on cache hits.
    #[must_use]
    pub fn sidebar_display_rows(&self) -> Arc<Vec<SidebarDisplayRow>> {
        self.ensure_sidebar_cache();
        Arc::clone(&self.sidebar_cache.borrow().rows)
    }

    /// Maps a flat keyboard-navigation conversation index to its row index in [`Self::sidebar_display_rows`].
    #[must_use]
    pub fn sidebar_display_row_for_flat_index(&self, flat_index: usize) -> Option<usize> {
        self.ensure_sidebar_cache();
        self.sidebar_cache
            .borrow()
            .flat_to_display_row
            .get(flat_index)
            .copied()
    }

    /// Returns how many times the grouped sidebar cache has been rebuilt.
    #[must_use]
    pub fn sidebar_cache_rebuilds(&self) -> u64 {
        self.sidebar_cache.borrow().rebuild_count
    }

    /// Returns conversation IDs in exact sidebar display order (Pinned -> open Folders -> Today -> Yesterday -> Earlier).
    #[must_use]
    pub fn visible_sidebar_conversation_ids(&self) -> Vec<ConversationId> {
        self.ensure_sidebar_cache();
        self.sidebar_cache.borrow().visible_conversation_ids.clone()
    }
}

/// Formats relative elapsed time concisely against an explicit `now` timestamp (`2m`, `2h`, `3d`).
#[must_use]
pub fn relative_time_short_at(ts: chrono::DateTime<Utc>, now: chrono::DateTime<Utc>) -> String {
    let secs = (now - ts).num_seconds().max(0);
    if secs < 60 {
        "now".into()
    } else if secs < 3600 {
        format!("{}m", secs / 60)
    } else if secs < 86_400 {
        format!("{}h", secs / 3600)
    } else {
        format!("{}d", secs / 86_400)
    }
}

/// Formats relative elapsed time concisely for sidebar thread rows (`2m`, `2h`, `3d`).
#[must_use]
pub fn relative_time_short(ts: chrono::DateTime<Utc>) -> String {
    relative_time_short_at(ts, Utc::now())
}

pub(super) fn sort_conversation_summaries(conversations: &mut [ConversationSummary]) {
    conversations.sort_by(|a, b| {
        b.pinned
            .cmp(&a.pinned)
            .then_with(|| b.updated_at.cmp(&a.updated_at))
            .then_with(|| a.id.cmp(&b.id))
    });
}
