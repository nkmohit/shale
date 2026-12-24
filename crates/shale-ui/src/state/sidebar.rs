//! The sidebar: conversations by day and folder, search and keyboard focus.

use std::collections::HashMap;
use std::sync::Arc;

use chrono::{
    DateTime, Datelike as _, Duration, FixedOffset, Local, NaiveDate, NaiveTime, Offset as _,
    TimeZone, Utc,
};
use shale_core::{ConversationId, ConversationSummary, Folder, FolderId};

use super::ShaleUiState;

/// Heading of a group of conversations in the sidebar.
///
/// Everything but [`Self::Pinned`] is chosen by the calendar day of the last update in the
/// user's time zone, not by the hours elapsed since then.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SidebarSection {
    Pinned,
    Today,
    Yesterday,
    /// Two to seven calendar days ago.
    Previous7Days,
    /// Eight to thirty calendar days ago.
    Previous30Days,
    /// Older than that, one section per calendar month, identified by its first day.
    Month(NaiveDate),
}

impl SidebarSection {
    /// Section for a conversation last updated on `day`, seen on `today` (both local dates).
    ///
    /// Comparing dates keeps days with 23 or 25 hours correct. A day in the future, which a
    /// corrected clock can leave behind, counts as today.
    fn for_day(day: NaiveDate, today: NaiveDate) -> Self {
        match today.signed_duration_since(day).num_days() {
            i64::MIN..=0 => Self::Today,
            1 => Self::Yesterday,
            2..=7 => Self::Previous7Days,
            8..=30 => Self::Previous30Days,
            _ => Self::Month(day.with_day(1).unwrap_or(day)),
        }
    }

    /// Sort key that lists newer sections first.
    fn display_order(self) -> (u8, i32) {
        match self {
            Self::Pinned => (0, 0),
            Self::Today => (1, 0),
            Self::Yesterday => (2, 0),
            Self::Previous7Days => (3, 0),
            Self::Previous30Days => (4, 0),
            Self::Month(first_day) => (5, -first_day.num_days_from_ce()),
        }
    }

    /// Heading text, for example `"YESTERDAY"` or `"OCTOBER 2026"`.
    #[must_use]
    pub fn label(self) -> String {
        match self {
            Self::Pinned => "PINNED".into(),
            Self::Today => "TODAY".into(),
            Self::Yesterday => "YESTERDAY".into(),
            Self::Previous7Days => "PREVIOUS 7 DAYS".into(),
            Self::Previous30Days => "PREVIOUS 30 DAYS".into(),
            Self::Month(first_day) => first_day.format("%B %Y").to_string().to_uppercase(),
        }
    }
}

/// The local calendar day that the sidebar sections were computed for.
///
/// The UTC offset is part of it, so a changed time zone regroups the list even when the date
/// stays the same.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct LocalDay {
    date: NaiveDate,
    utc_offset: FixedOffset,
}

impl LocalDay {
    fn containing<Tz: TimeZone>(now: &DateTime<Tz>) -> Self {
        Self {
            date: now.date_naive(),
            utc_offset: now.offset().fix(),
        }
    }
}

/// Returns the instant at which the next calendar day starts in the time zone of `now`.
///
/// Where a clock change skips midnight, the day starts at the first local time that exists.
pub(crate) fn next_local_day_start<Tz: TimeZone>(now: &DateTime<Tz>) -> DateTime<Utc> {
    const PROBE_MINUTES: i64 = 15;
    // Two days, because a zone that crosses the date line can skip a whole day.
    const PROBES: i64 = 2 * 24 * 60 / PROBE_MINUTES;
    let now_utc = now.with_timezone(&Utc);
    let zone = now.timezone();
    let next_midnight = now.date_naive().and_time(NaiveTime::MIN) + Duration::days(1);
    (0..=PROBES)
        .filter_map(|probe| {
            zone.from_local_datetime(&(next_midnight + Duration::minutes(PROBE_MINUTES * probe)))
                .earliest()
        })
        .map(|start| start.with_timezone(&Utc))
        .find(|start| *start > now_utc)
        .unwrap_or(now_utc + Duration::days(1))
}

/// Sidebar row that holds the keyboard focus, identified by what it shows.
///
/// A position would silently point at another row once the list is reordered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SidebarFocusTarget {
    Conversation(ConversationId),
    Folder(FolderId),
}

/// A single flattened display row in the virtualized sidebar list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SidebarDisplayRow {
    /// Inline input row when creating a new folder.
    CreateFolderInput,
    /// Heading above pinned conversations or above one date section.
    SectionHeader(SidebarSection),
    /// `"FOLDERS"` section heading with the `+` add-folder button.
    FoldersHeader,
    /// Folder row with its index in `folders`, ID, name, item count, and collapsed flag.
    Folder {
        folder_index: usize,
        folder_id: FolderId,
        name: String,
        item_count: usize,
        collapsed: bool,
    },
    /// Conversation row with its index in `conversations`, position among the visible
    /// conversations, recency flag, and folder-indentation flag. The age label is not cached
    /// here, because it depends on the time of the render.
    Conversation {
        conversation_index: usize,
        conversation_id: ConversationId,
        flat_index: usize,
        is_today: bool,
        in_folder: bool,
    },
}

/// Why the sidebar has no conversation to list, so the view can explain the gap.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SidebarEmptyState {
    /// The profile has no conversations yet.
    NoConversations,
    /// Conversations exist, but the sidebar filter matches none of their titles.
    NoMatches,
}

/// Cached grouped/filtered sidebar display rows and visible conversation IDs.
///
/// Keyed by [`ShaleUiState::sidebar_generation`], the local day, and cheap structural guards so
/// streaming token deltas never re-lowercase titles or regroup thousands of conversations.
#[derive(Debug, Clone, Default)]
pub(super) struct SidebarCache {
    pub(super) valid: bool,
    pub(super) generation: u64,
    day: Option<LocalDay>,
    conversations_len: usize,
    folders_len: usize,
    collapsed_folders_len: usize,
    pub(super) creating_folder: bool,
    pub(super) search_query: String,
    pub(super) rows: Arc<Vec<SidebarDisplayRow>>,
    visible_conversation_ids: Vec<ConversationId>,
    /// Conversations that pass the filter, including those inside collapsed folders.
    matched_conversation_count: usize,
    /// Rows that the arrow keys visit, in display order, with their index in `rows`.
    focus_targets: Vec<(SidebarFocusTarget, usize)>,
    /// Folder of each conversation that is listed in one. Pinned ones are listed outside.
    folder_by_conversation: HashMap<ConversationId, FolderId>,
    pub(super) rebuild_count: u64,
}

impl SidebarCache {
    pub(super) fn is_fresh_for(&self, state: &ShaleUiState, day: LocalDay) -> bool {
        self.valid
            && self.day == Some(day)
            && self.generation == state.sidebar_generation
            && self.conversations_len == state.conversations.len()
            && self.folders_len == state.folders.len()
            && self.collapsed_folders_len == state.collapsed_folders.len()
            && self.creating_folder == state.creating_folder
            && self.search_query == state.sidebar_search_query
    }

    /// Regroups the sidebar for the calendar day and time zone of `now`.
    pub(super) fn rebuild_from<Tz: TimeZone>(&mut self, state: &ShaleUiState, now: &DateTime<Tz>) {
        let query = state.sidebar_search_query.trim().to_lowercase();
        let searching = state.is_sidebar_search_active();
        let zone = now.timezone();
        let today = now.date_naive();

        let mut pinned: Vec<usize> = Vec::new();
        let mut foldered: HashMap<FolderId, Vec<usize>> = HashMap::new();
        let mut dated: Vec<(SidebarSection, usize)> = Vec::new();
        let mut matched_conversation_count = 0usize;

        for (conv_idx, conv) in state.conversations.iter().enumerate() {
            if !query.is_empty() && !conv.title.to_lowercase().contains(&query) {
                continue;
            }
            matched_conversation_count += 1;
            if conv.pinned {
                pinned.push(conv_idx);
            } else if let Some(fid) = conv.folder_id {
                foldered.entry(fid).or_default().push(conv_idx);
            } else {
                let updated_day = conv.updated_at.with_timezone(&zone).date_naive();
                dated.push((SidebarSection::for_day(updated_day, today), conv_idx));
            }
        }
        // Stable, so each section keeps the order of `conversations`.
        dated.sort_by_key(|(section, _)| section.display_order());

        let mut rows = Vec::with_capacity(state.conversations.len() + state.folders.len() + 6);
        let mut visible_ids = Vec::with_capacity(state.conversations.len());
        let mut focus_targets = Vec::with_capacity(state.conversations.len() + state.folders.len());

        let push_conv = |rows: &mut Vec<SidebarDisplayRow>,
                         visible_ids: &mut Vec<ConversationId>,
                         focus_targets: &mut Vec<(SidebarFocusTarget, usize)>,
                         conv_idx: usize,
                         is_today: bool,
                         in_folder: bool| {
            let conv = &state.conversations[conv_idx];
            let flat_index = visible_ids.len();
            visible_ids.push(conv.id);
            focus_targets.push((SidebarFocusTarget::Conversation(conv.id), rows.len()));
            rows.push(SidebarDisplayRow::Conversation {
                conversation_index: conv_idx,
                conversation_id: conv.id,
                flat_index,
                is_today,
                in_folder,
            });
        };

        if state.creating_folder {
            rows.push(SidebarDisplayRow::CreateFolderInput);
        }

        if !pinned.is_empty() {
            rows.push(SidebarDisplayRow::SectionHeader(SidebarSection::Pinned));
            for conv_idx in pinned {
                push_conv(
                    &mut rows,
                    &mut visible_ids,
                    &mut focus_targets,
                    conv_idx,
                    true,
                    false,
                );
            }
        }

        // A search lists results: folders without a match are left out, and the others are shown
        // open. `collapsed_folders` is not touched, so ending the search restores the folders.
        let is_listed = |folder: &Folder| !searching || foldered.contains_key(&folder.id);
        if state.folders.iter().any(is_listed) {
            rows.push(SidebarDisplayRow::FoldersHeader);
            for (folder_index, folder) in state.folders.iter().enumerate() {
                if !is_listed(folder) {
                    continue;
                }
                let items = foldered.get(&folder.id).map(Vec::as_slice).unwrap_or(&[]);
                let collapsed = !searching && state.collapsed_folders.contains(&folder.id);
                // Folders cannot be toggled during a search, so the arrow keys go from match
                // to match.
                if !searching {
                    focus_targets.push((SidebarFocusTarget::Folder(folder.id), rows.len()));
                }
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
                            &mut focus_targets,
                            conv_idx,
                            true,
                            true,
                        );
                    }
                }
            }
        }

        let mut open_section = None;
        for (section, conv_idx) in dated {
            if open_section != Some(section) {
                rows.push(SidebarDisplayRow::SectionHeader(section));
                open_section = Some(section);
            }
            push_conv(
                &mut rows,
                &mut visible_ids,
                &mut focus_targets,
                conv_idx,
                section == SidebarSection::Today,
                false,
            );
        }

        self.valid = true;
        self.day = Some(LocalDay::containing(now));
        self.generation = state.sidebar_generation;
        self.conversations_len = state.conversations.len();
        self.folders_len = state.folders.len();
        self.collapsed_folders_len = state.collapsed_folders.len();
        self.creating_folder = state.creating_folder;
        self.search_query = state.sidebar_search_query.clone();
        self.rows = Arc::new(rows);
        self.visible_conversation_ids = visible_ids;
        self.matched_conversation_count = matched_conversation_count;
        self.focus_targets = focus_targets;
        self.folder_by_conversation = state
            .conversations
            .iter()
            .filter(|conv| !conv.pinned)
            .filter_map(|conv| Some((conv.id, conv.folder_id?)))
            .collect();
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
        let now = Utc::now();
        match self.timestamp_offset {
            Some(offset) => self.ensure_sidebar_cache_at(&now.with_timezone(&offset)),
            None => self.ensure_sidebar_cache_at(&now.with_timezone(&Local)),
        }
    }

    pub(super) fn ensure_sidebar_cache_at<Tz: TimeZone>(&self, now: &DateTime<Tz>) {
        let day = LocalDay::containing(now);
        let is_fresh = self.sidebar_cache.borrow().is_fresh_for(self, day);
        if !is_fresh {
            self.sidebar_cache.borrow_mut().rebuild_from(self, now);
        }
    }

    /// Returns when the sidebar sections change next because a new local day starts.
    pub(crate) fn next_sidebar_day_start(&self, now: DateTime<Utc>) -> DateTime<Utc> {
        match self.timestamp_offset {
            Some(offset) => next_local_day_start(&now.with_timezone(&offset)),
            None => next_local_day_start(&now.with_timezone(&Local)),
        }
    }

    /// Returns whether the sidebar shows search results instead of the full list.
    #[must_use]
    pub fn is_sidebar_search_active(&self) -> bool {
        !self.sidebar_search_query.trim().is_empty()
    }

    /// Applies a new sidebar search text and drops the keyboard focus if its row is filtered out.
    pub fn set_sidebar_search_query(&mut self, query: String) {
        self.sidebar_search_query = query;
        self.bump_sidebar_generation();
        self.sidebar_focus = self.visible_sidebar_focus();
    }

    /// Returns the focused sidebar row, or `None` if no row is focused or it is not listed now.
    #[must_use]
    pub fn visible_sidebar_focus(&self) -> Option<SidebarFocusTarget> {
        self.sidebar_focus
            .filter(|target| self.sidebar_focus_target_position(*target).is_some())
    }

    fn sidebar_focus_target_position(&self, target: SidebarFocusTarget) -> Option<usize> {
        self.ensure_sidebar_cache();
        self.sidebar_cache
            .borrow()
            .focus_targets
            .iter()
            .position(|(candidate, _)| *candidate == target)
    }

    /// Gives the sidebar keyboard focus to `target`, if the arrow keys can reach it now.
    pub fn focus_sidebar_row(&mut self, target: SidebarFocusTarget) {
        if let Some(position) = self.sidebar_focus_target_position(target) {
            self.sidebar_focus = Some(target);
            self.sidebar_focus_position = position;
        }
    }

    /// Moves the sidebar keyboard focus to the next or previous row, wrapping at the ends.
    ///
    /// Without a focused row it starts at the open conversation. If the focused row is gone, it
    /// continues from the place where that row was.
    pub fn move_sidebar_focus(&mut self, forward: bool) {
        self.ensure_sidebar_cache();
        let len = self.sidebar_cache.borrow().focus_targets.len();
        if len == 0 {
            self.sidebar_focus = None;
            return;
        }
        let start = match self.sidebar_focus {
            Some(target) => self.sidebar_focus_target_position(target),
            None => self.active_tree.as_ref().and_then(|tree| {
                self.sidebar_focus_target_position(SidebarFocusTarget::Conversation(
                    tree.conversation().id,
                ))
            }),
        };
        let next = match (start, forward) {
            (Some(position), true) => (position + 1) % len,
            (Some(position), false) => (position + len - 1) % len,
            (None, _) => {
                // The row after a vanished one has moved up into its place.
                let gap = if self.sidebar_focus.is_some() {
                    self.sidebar_focus_position.min(len)
                } else {
                    0
                };
                if forward {
                    gap % len
                } else {
                    (gap + len - 1) % len
                }
            }
        };
        let target = self.sidebar_cache.borrow().focus_targets[next].0;
        self.focus_sidebar_row(target);
    }

    /// Opens or closes a sidebar folder. Does nothing during a search, which shows all folders
    /// open, so that the user's own choice is not changed out of sight.
    pub fn toggle_sidebar_folder(&mut self, folder_id: FolderId) {
        if self.is_sidebar_search_active() {
            return;
        }
        if !self.collapsed_folders.remove(&folder_id) {
            self.collapsed_folders.insert(folder_id);
        }
        self.bump_sidebar_generation();
    }

    /// Handles Right (`expand`) or Left on the focused sidebar row like a tree view: a folder
    /// opens or closes, an open folder leads to its first conversation, and a conversation leads
    /// back to its folder. Returns whether anything changed.
    pub fn step_sidebar_tree(&mut self, expand: bool) -> bool {
        if self.is_sidebar_search_active() {
            return false;
        }
        match self.visible_sidebar_focus() {
            Some(SidebarFocusTarget::Folder(folder_id)) => {
                let collapsed = self.collapsed_folders.contains(&folder_id);
                if collapsed == expand {
                    self.toggle_sidebar_folder(folder_id);
                    return true;
                }
                let first_child = self
                    .conversations
                    .iter()
                    .find(|c| !c.pinned && c.folder_id == Some(folder_id))
                    .map(|c| c.id);
                match first_child {
                    Some(id) if expand => {
                        self.focus_sidebar_row(SidebarFocusTarget::Conversation(id));
                        true
                    }
                    _ => false,
                }
            }
            Some(SidebarFocusTarget::Conversation(id)) if !expand => {
                let parent = self
                    .conversations
                    .iter()
                    .find(|c| c.id == id && !c.pinned)
                    .and_then(|c| c.folder_id);
                let Some(folder_id) = parent else {
                    return false;
                };
                self.focus_sidebar_row(SidebarFocusTarget::Folder(folder_id));
                true
            }
            _ => false,
        }
    }

    /// Returns the cached flattened sidebar display rows in `O(1)` time on cache hits.
    #[must_use]
    pub fn sidebar_display_rows(&self) -> Arc<Vec<SidebarDisplayRow>> {
        self.ensure_sidebar_cache();
        Arc::clone(&self.sidebar_cache.borrow().rows)
    }

    /// Whether the sidebar lists the conversation in this folder.
    pub(crate) fn is_listed_in_folder(&self, id: ConversationId, folder_id: FolderId) -> bool {
        self.ensure_sidebar_cache();
        self.sidebar_cache.borrow().folder_by_conversation.get(&id) == Some(&folder_id)
    }

    /// Returns why the sidebar lists no conversations, or `None` when it has some to show.
    ///
    /// Counts conversations rather than display rows: one inside a collapsed folder is reachable
    /// even though it has no row of its own.
    #[must_use]
    pub fn sidebar_empty_state(&self) -> Option<SidebarEmptyState> {
        if self.conversations.is_empty() {
            return self
                .conversations_loaded
                .then_some(SidebarEmptyState::NoConversations);
        }
        self.ensure_sidebar_cache();
        (self.sidebar_cache.borrow().matched_conversation_count == 0)
            .then_some(SidebarEmptyState::NoMatches)
    }

    /// Returns the index of the focused row in [`Self::sidebar_display_rows`], if it is listed.
    #[must_use]
    pub fn sidebar_focus_display_row(&self) -> Option<usize> {
        let position = self.sidebar_focus_target_position(self.sidebar_focus?)?;
        self.sidebar_cache
            .borrow()
            .focus_targets
            .get(position)
            .map(|(_, display_row)| *display_row)
    }

    /// Returns how many times the grouped sidebar cache has been rebuilt.
    #[must_use]
    pub fn sidebar_cache_rebuilds(&self) -> u64 {
        self.sidebar_cache.borrow().rebuild_count
    }

    /// Returns conversation IDs in exact sidebar display order (Pinned -> open Folders -> Today ->
    /// Yesterday -> Previous 7 days -> Previous 30 days -> months).
    #[must_use]
    pub fn visible_sidebar_conversation_ids(&self) -> Vec<ConversationId> {
        self.ensure_sidebar_cache();
        self.sidebar_cache.borrow().visible_conversation_ids.clone()
    }
}

pub(super) fn sort_conversation_summaries(conversations: &mut [ConversationSummary]) {
    conversations.sort_by(|a, b| {
        b.pinned
            .cmp(&a.pinned)
            .then_with(|| b.updated_at.cmp(&a.updated_at))
            .then_with(|| a.id.cmp(&b.id))
    });
}
