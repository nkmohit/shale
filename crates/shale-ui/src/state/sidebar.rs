//! The sidebar: conversations by day and folder, search and keyboard focus.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;

use chrono::{
    DateTime, Datelike as _, Duration, FixedOffset, Local, NaiveDate, NaiveTime, Offset as _,
    TimeZone, Utc,
};
use shale_core::{
    AppCommand, ConversationId, ConversationSummary, Folder, FolderId, MAX_FOLDER_DEPTH,
};

use super::ShaleUiState;

/// Keyboard reorganization action on a focused sidebar folder.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FolderKeyboardMove {
    /// Swap with the previous sibling folder (`Alt+Up`).
    Up,
    /// Swap with the next sibling folder (`Alt+Down`).
    Down,
    /// Nest under the previous sibling folder (`Alt+Right`).
    Indent,
    /// Lift up to the parent folder's parent (`Alt+Left`).
    Outdent,
}

/// Heading of a group of conversations in the sidebar.
///
/// Everything but [`Self::Pinned`] and [`Self::Archived`] is chosen by the calendar day of the
/// last update in the user's time zone, not by the hours elapsed since then.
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
    /// Archived conversations (only shown when `show_archived` is enabled).
    Archived,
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
            Self::Archived => (6, 0),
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
            Self::Archived => "ARCHIVED".into(),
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
    /// Heading above pinned conversations, one date section, or archived conversations.
    SectionHeader(SidebarSection),
    /// `"FOLDERS"` section heading with the `+` add-folder button.
    FoldersHeader,
    /// Folder row with its index in `folders`, ID, name, nesting depth, parent, subtree item
    /// count, and collapsed flag.
    Folder {
        folder_index: usize,
        folder_id: FolderId,
        name: String,
        depth: usize,
        parent_id: Option<FolderId>,
        item_count: usize,
        collapsed: bool,
    },
    /// Conversation row with its index in `conversations`, position among the visible
    /// conversations, recency flag, folder-indentation flag, and nesting depth. The age label is
    /// not cached here, because it depends on the time of the render.
    Conversation {
        conversation_index: usize,
        conversation_id: ConversationId,
        flat_index: usize,
        is_today: bool,
        in_folder: bool,
        folder_depth: usize,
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
    show_archived: bool,
    active_tag_filter: Option<String>,
    pub(super) rows: Arc<Vec<SidebarDisplayRow>>,
    visible_conversation_ids: Vec<ConversationId>,
    /// Conversations that pass the filter, including those inside collapsed folders.
    matched_conversation_count: usize,
    /// Total archived conversations regardless of filter state.
    archived_count: usize,
    /// Sorted `(tag, count)` pairs across visible archive scope.
    available_tags: Vec<(String, usize)>,
    /// Rows that the arrow keys visit, in display order, with their index in `rows`.
    focus_targets: Vec<(SidebarFocusTarget, usize)>,
    /// Folder of each conversation that is listed in one. Pinned/archived ones are listed outside.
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
            && self.show_archived == state.show_archived
            && self.active_tag_filter == state.active_tag_filter
    }

    /// Regroups the sidebar for the calendar day and time zone of `now`.
    pub(super) fn rebuild_from<Tz: TimeZone>(&mut self, state: &ShaleUiState, now: &DateTime<Tz>) {
        let query = state.sidebar_search_query.trim().to_lowercase();
        let searching = state.is_sidebar_search_active();
        let active_tag = state.active_tag_filter.as_deref();
        let zone = now.timezone();
        let today = now.date_naive();

        let folder_exists: HashSet<FolderId> = state.folders.iter().map(|f| f.id).collect();
        let mut pinned: Vec<usize> = Vec::new();
        let mut archived_rows: Vec<usize> = Vec::new();
        let mut foldered: HashMap<FolderId, Vec<usize>> = HashMap::new();
        let mut dated: Vec<(SidebarSection, usize)> = Vec::new();
        let mut matched_conversation_count = 0usize;
        let mut archived_count = 0usize;
        let mut tag_counts: BTreeMap<String, usize> = BTreeMap::new();

        for (conv_idx, conv) in state.conversations.iter().enumerate() {
            if conv.archived {
                archived_count += 1;
                if !state.show_archived {
                    continue;
                }
            }
            for tag in &conv.tags {
                *tag_counts.entry(tag.clone()).or_insert(0) += 1;
            }
            if let Some(filter_tag) = active_tag
                && !conv.tags.iter().any(|t| t == filter_tag)
            {
                continue;
            }
            if !query.is_empty() && !conv.title.to_lowercase().contains(&query) {
                continue;
            }
            matched_conversation_count += 1;
            if conv.archived {
                archived_rows.push(conv_idx);
            } else if conv.pinned {
                pinned.push(conv_idx);
            } else if let Some(fid) = conv.folder_id.filter(|fid| folder_exists.contains(fid)) {
                foldered.entry(fid).or_default().push(conv_idx);
            } else {
                let updated_day = conv.updated_at.with_timezone(&zone).date_naive();
                dated.push((SidebarSection::for_day(updated_day, today), conv_idx));
            }
        }
        // Stable, so each section keeps the order of `conversations`.
        dated.sort_by_key(|(section, _)| section.display_order());

        // Group folders by valid parent_id while preserving `state.folders` sibling order.
        let mut children_by_parent: HashMap<Option<FolderId>, Vec<usize>> = HashMap::new();
        for (idx, folder) in state.folders.iter().enumerate() {
            let parent = folder
                .parent_id
                .filter(|pid| *pid != folder.id && folder_exists.contains(pid));
            children_by_parent.entry(parent).or_default().push(idx);
        }

        // Compute recursive subtree item counts (guarding against any corrupted cycle).
        let mut subtree_counts: HashMap<FolderId, usize> = HashMap::new();
        let mut visiting: HashSet<FolderId> = HashSet::new();
        fn compute_subtree_count(
            fid: FolderId,
            folders: &[Folder],
            children_by_parent: &HashMap<Option<FolderId>, Vec<usize>>,
            foldered: &HashMap<FolderId, Vec<usize>>,
            memo: &mut HashMap<FolderId, usize>,
            visiting: &mut HashSet<FolderId>,
        ) -> usize {
            if let Some(&cached) = memo.get(&fid) {
                return cached;
            }
            if !visiting.insert(fid) {
                return 0;
            }
            let mut total = foldered.get(&fid).map_or(0, Vec::len);
            if let Some(child_indices) = children_by_parent.get(&Some(fid)) {
                for &child_idx in child_indices {
                    let child_id = folders[child_idx].id;
                    total = total.saturating_add(compute_subtree_count(
                        child_id,
                        folders,
                        children_by_parent,
                        foldered,
                        memo,
                        visiting,
                    ));
                }
            }
            visiting.remove(&fid);
            memo.insert(fid, total);
            total
        }
        for folder in &state.folders {
            let _ = compute_subtree_count(
                folder.id,
                &state.folders,
                &children_by_parent,
                &foldered,
                &mut subtree_counts,
                &mut visiting,
            );
        }

        let filtering_rows = searching || active_tag.is_some();

        let mut rows = Vec::with_capacity(state.conversations.len() + state.folders.len() + 8);
        let mut visible_ids = Vec::with_capacity(state.conversations.len());
        let mut focus_targets = Vec::with_capacity(state.conversations.len() + state.folders.len());

        let push_conv = |rows: &mut Vec<SidebarDisplayRow>,
                         visible_ids: &mut Vec<ConversationId>,
                         focus_targets: &mut Vec<(SidebarFocusTarget, usize)>,
                         conv_idx: usize,
                         is_today: bool,
                         in_folder: bool,
                         folder_depth: usize| {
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
                folder_depth,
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
                    0,
                );
            }
        }

        // During search or tag filter, folders without matching items (direct or descendant) are
        // hidden and matching folders render expanded without mutating `collapsed_folders`.
        let is_listed =
            |fid: FolderId| !filtering_rows || subtree_counts.get(&fid).copied().unwrap_or(0) > 0;
        let has_any_listed_folder = state.folders.iter().any(|f| is_listed(f.id));
        if has_any_listed_folder {
            rows.push(SidebarDisplayRow::FoldersHeader);
            let mut emitted_folders: HashSet<FolderId> = HashSet::new();
            #[allow(clippy::too_many_arguments)]
            fn emit_folder_subtree(
                folder_index: usize,
                depth: usize,
                state: &ShaleUiState,
                children_by_parent: &HashMap<Option<FolderId>, Vec<usize>>,
                foldered: &HashMap<FolderId, Vec<usize>>,
                subtree_counts: &HashMap<FolderId, usize>,
                filtering_rows: bool,
                searching: bool,
                emitted: &mut HashSet<FolderId>,
                rows: &mut Vec<SidebarDisplayRow>,
                visible_ids: &mut Vec<ConversationId>,
                focus_targets: &mut Vec<(SidebarFocusTarget, usize)>,
            ) {
                let folder = &state.folders[folder_index];
                if !emitted.insert(folder.id) {
                    return;
                }
                let item_count = subtree_counts.get(&folder.id).copied().unwrap_or(0);
                if filtering_rows && item_count == 0 {
                    return;
                }
                let collapsed = !filtering_rows && state.collapsed_folders.contains(&folder.id);
                if !searching {
                    focus_targets.push((SidebarFocusTarget::Folder(folder.id), rows.len()));
                }
                rows.push(SidebarDisplayRow::Folder {
                    folder_index,
                    folder_id: folder.id,
                    name: folder.name.clone(),
                    depth,
                    parent_id: folder.parent_id,
                    item_count,
                    collapsed,
                });
                if !collapsed {
                    if let Some(child_indices) = children_by_parent.get(&Some(folder.id)) {
                        for &child_idx in child_indices {
                            emit_folder_subtree(
                                child_idx,
                                depth.saturating_add(1),
                                state,
                                children_by_parent,
                                foldered,
                                subtree_counts,
                                filtering_rows,
                                searching,
                                emitted,
                                rows,
                                visible_ids,
                                focus_targets,
                            );
                        }
                    }
                    if let Some(items) = foldered.get(&folder.id) {
                        for &conv_idx in items {
                            let conv = &state.conversations[conv_idx];
                            let flat_index = visible_ids.len();
                            visible_ids.push(conv.id);
                            focus_targets
                                .push((SidebarFocusTarget::Conversation(conv.id), rows.len()));
                            rows.push(SidebarDisplayRow::Conversation {
                                conversation_index: conv_idx,
                                conversation_id: conv.id,
                                flat_index,
                                is_today: true,
                                in_folder: true,
                                folder_depth: depth,
                            });
                        }
                    }
                }
            }

            if let Some(roots) = children_by_parent.get(&None) {
                for &root_idx in roots {
                    emit_folder_subtree(
                        root_idx,
                        0,
                        state,
                        &children_by_parent,
                        &foldered,
                        &subtree_counts,
                        filtering_rows,
                        searching,
                        &mut emitted_folders,
                        &mut rows,
                        &mut visible_ids,
                        &mut focus_targets,
                    );
                }
            }
            // Emit any folders orphaned by a cycle in corrupt data so nothing vanishes.
            for idx in 0..state.folders.len() {
                if !emitted_folders.contains(&state.folders[idx].id) {
                    emit_folder_subtree(
                        idx,
                        0,
                        state,
                        &children_by_parent,
                        &foldered,
                        &subtree_counts,
                        filtering_rows,
                        searching,
                        &mut emitted_folders,
                        &mut rows,
                        &mut visible_ids,
                        &mut focus_targets,
                    );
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
                0,
            );
        }

        if !archived_rows.is_empty() {
            rows.push(SidebarDisplayRow::SectionHeader(SidebarSection::Archived));
            for conv_idx in archived_rows {
                push_conv(
                    &mut rows,
                    &mut visible_ids,
                    &mut focus_targets,
                    conv_idx,
                    false,
                    false,
                    0,
                );
            }
        }

        self.valid = true;
        self.day = Some(LocalDay::containing(now));
        self.generation = state.sidebar_generation;
        self.conversations_len = state.conversations.len();
        self.folders_len = state.folders.len();
        self.collapsed_folders_len = state.collapsed_folders.len();
        self.creating_folder = state.creating_folder;
        self.search_query = state.sidebar_search_query.clone();
        self.show_archived = state.show_archived;
        self.active_tag_filter = state.active_tag_filter.clone();
        self.rows = Arc::new(rows);
        self.visible_conversation_ids = visible_ids;
        self.matched_conversation_count = matched_conversation_count;
        self.archived_count = archived_count;
        self.available_tags = tag_counts.into_iter().collect();
        self.focus_targets = focus_targets;
        self.folder_by_conversation = state
            .conversations
            .iter()
            .filter(|conv| !conv.pinned && !conv.archived)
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
                if expand {
                    if let Some(child_folder) = self
                        .folders
                        .iter()
                        .find(|f| f.parent_id == Some(folder_id))
                        .map(|f| f.id)
                    {
                        self.focus_sidebar_row(SidebarFocusTarget::Folder(child_folder));
                        return true;
                    }
                    let first_child = self
                        .conversations
                        .iter()
                        .find(|c| !c.pinned && !c.archived && c.folder_id == Some(folder_id))
                        .map(|c| c.id);
                    if let Some(id) = first_child {
                        self.focus_sidebar_row(SidebarFocusTarget::Conversation(id));
                        return true;
                    }
                    false
                } else {
                    let parent_folder = self
                        .folders
                        .iter()
                        .find(|f| f.id == folder_id)
                        .and_then(|f| f.parent_id);
                    if let Some(pid) = parent_folder {
                        self.focus_sidebar_row(SidebarFocusTarget::Folder(pid));
                        return true;
                    }
                    false
                }
            }
            Some(SidebarFocusTarget::Conversation(id)) if !expand => {
                let parent = self
                    .conversations
                    .iter()
                    .find(|c| c.id == id && !c.pinned && !c.archived)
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
        // Avoid showing "No matches for ''" when only archived conversations exist.
        if !self.is_sidebar_search_active()
            && self.active_tag_filter.is_none()
            && self.conversations.iter().all(|c| c.archived)
            && !self.show_archived
        {
            return self
                .conversations_loaded
                .then_some(SidebarEmptyState::NoConversations);
        }
        self.ensure_sidebar_cache();
        (self.sidebar_cache.borrow().matched_conversation_count == 0)
            .then_some(SidebarEmptyState::NoMatches)
    }

    /// Toggles showing archived conversations in the sidebar and sidebar search.
    pub fn toggle_show_archived(&mut self) {
        self.show_archived = !self.show_archived;
        self.bump_sidebar_generation();
        self.prune_hidden_conversation_selection();
        self.sidebar_focus = self.visible_sidebar_focus();
    }

    /// Sets or clears the active sidebar tag filter.
    pub fn set_active_tag_filter(&mut self, tag: Option<String>) {
        let normalized = tag.and_then(|t| shale_core::normalize_tag(&t));
        if self.active_tag_filter != normalized {
            self.active_tag_filter = normalized;
            self.bump_sidebar_generation();
            self.prune_hidden_conversation_selection();
            self.sidebar_focus = self.visible_sidebar_focus();
        }
    }

    fn prune_hidden_conversation_selection(&mut self) {
        if self.selected_conversation_ids.is_empty() {
            return;
        }
        let prev_count = self.selected_conversation_ids.len();
        let visible: HashSet<ConversationId> = self
            .visible_sidebar_conversation_ids()
            .into_iter()
            .collect();
        self.selected_conversation_ids
            .retain(|id| visible.contains(id));
        if self.selected_conversation_ids.is_empty() {
            self.last_selected_conversation_id = None;
            self.bulk_move_picker_open = false;
        }
        if self.selected_conversation_ids.len() != prev_count {
            self.announce_sidebar_selection();
        }
    }

    /// Returns the total number of archived conversations.
    #[must_use]
    pub fn archived_conversation_count(&self) -> usize {
        self.ensure_sidebar_cache();
        self.sidebar_cache.borrow().archived_count
    }

    /// Returns `(tag, count)` pairs visible under the current archive scope.
    #[must_use]
    pub fn available_sidebar_tags(&self) -> Vec<(String, usize)> {
        self.ensure_sidebar_cache();
        self.sidebar_cache.borrow().available_tags.clone()
    }

    /// Toggles a single conversation in the multi-selection set (`Cmd/Ctrl+Click`, `Space`, or
    /// action tray toggle).
    pub fn toggle_select_conversation(&mut self, id: ConversationId) {
        if !self.selected_conversation_ids.remove(&id) {
            self.selected_conversation_ids.insert(id);
        }
        self.last_selected_conversation_id = Some(id);
        if self.selected_conversation_ids.is_empty() {
            self.bulk_move_picker_open = false;
        }
        self.announce_sidebar_selection();
    }

    /// Selects the contiguous visible range between `last_selected_conversation_id` and `target`
    /// (`Shift+Click` / `Shift+Arrow`).
    pub fn select_conversation_range(&mut self, target: ConversationId) {
        let visible = self.visible_sidebar_conversation_ids();
        let Some(target_idx) = visible.iter().position(|id| *id == target) else {
            self.toggle_select_conversation(target);
            return;
        };
        let prev_count = self.selected_conversation_ids.len();
        let anchor_idx = self
            .last_selected_conversation_id
            .and_then(|anchor| visible.iter().position(|id| *id == anchor))
            .unwrap_or(target_idx);
        let (start, end) = if anchor_idx <= target_idx {
            (anchor_idx, target_idx)
        } else {
            (target_idx, anchor_idx)
        };
        for &id in &visible[start..=end] {
            self.selected_conversation_ids.insert(id);
        }
        self.last_selected_conversation_id = Some(target);
        if self.selected_conversation_ids.len() != prev_count {
            self.announce_sidebar_selection();
        }
    }

    /// Extends multi-selection one visible conversation row upward (`!forward`) or downward
    /// (`forward`), updating [`Self::sidebar_focus`] and [`Self::last_selected_conversation_id`].
    ///
    /// Skips non-conversation rows (such as folders) and clamps at the ends of the visible
    /// conversation list rather than wrapping around. Returns whether any conversation was
    /// focused and selected.
    pub fn extend_sidebar_selection(&mut self, forward: bool) -> bool {
        self.ensure_sidebar_cache();
        let visible = self.visible_sidebar_conversation_ids();
        if visible.is_empty() {
            return false;
        }

        let (anchor_id, target_id) =
            match self.visible_sidebar_focus() {
                Some(SidebarFocusTarget::Conversation(current_id)) => {
                    let Some(current_idx) = visible.iter().position(|&id| id == current_id) else {
                        return false;
                    };
                    let next_idx = if forward {
                        (current_idx + 1).min(visible.len() - 1)
                    } else {
                        current_idx.saturating_sub(1)
                    };
                    (current_id, visible[next_idx])
                }
                Some(SidebarFocusTarget::Folder(folder_id)) => {
                    let target_conv =
                        {
                            let cache = self.sidebar_cache.borrow();
                            let folder_pos = cache.focus_targets.iter().position(|(target, _)| {
                                *target == SidebarFocusTarget::Folder(folder_id)
                            });
                            match folder_pos {
                                Some(pos) if forward => cache.focus_targets[pos + 1..]
                                    .iter()
                                    .find_map(|(target, _)| match *target {
                                        SidebarFocusTarget::Conversation(id) => Some(id),
                                        SidebarFocusTarget::Folder(_) => None,
                                    }),
                                Some(pos) => cache.focus_targets[..pos].iter().rev().find_map(
                                    |(target, _)| match *target {
                                        SidebarFocusTarget::Conversation(id) => Some(id),
                                        SidebarFocusTarget::Folder(_) => None,
                                    },
                                ),
                                None => None,
                            }
                        };
                    let Some(next_id) = target_conv else {
                        return false;
                    };
                    (next_id, next_id)
                }
                None => {
                    let active_idx = self.active_tree.as_ref().and_then(|tree| {
                        let active_id = tree.conversation().id;
                        visible.iter().position(|&id| id == active_id)
                    });
                    match active_idx {
                        Some(idx) => {
                            let next_idx = if forward {
                                (idx + 1).min(visible.len() - 1)
                            } else {
                                idx.saturating_sub(1)
                            };
                            (visible[idx], visible[next_idx])
                        }
                        None => {
                            let idx = if forward { 0 } else { visible.len() - 1 };
                            (visible[idx], visible[idx])
                        }
                    }
                }
            };

        self.last_selected_conversation_id = Some(anchor_id);
        self.select_conversation_range(target_id);
        self.focus_sidebar_row(SidebarFocusTarget::Conversation(target_id));
        true
    }

    /// Selects all currently visible conversations matching the active filter.
    pub fn select_all_visible_conversations(&mut self) {
        let prev_count = self.selected_conversation_ids.len();
        let visible = self.visible_sidebar_conversation_ids();
        for id in visible {
            self.selected_conversation_ids.insert(id);
        }
        if self.selected_conversation_ids.len() != prev_count {
            self.announce_sidebar_selection();
        }
    }

    /// Clears multi-selection, closes the bulk move folder picker, and announces that selection
    /// was cleared if any chats were selected.
    pub fn clear_conversation_selection(&mut self) {
        let had_selection = !self.selected_conversation_ids.is_empty();
        self.clear_conversation_selection_quiet();
        if had_selection {
            self.announce_sidebar_selection();
        }
    }

    /// Clears multi-selection and closes the bulk move folder picker without announcing, used when
    /// a bulk action emits its own confirmation announcement.
    pub(crate) fn clear_conversation_selection_quiet(&mut self) {
        self.selected_conversation_ids.clear();
        self.last_selected_conversation_id = None;
        self.bulk_move_picker_open = false;
    }

    /// Returns whether `folder_id` can be moved under `parent_id` without creating a cycle or
    /// exceeding [`MAX_FOLDER_DEPTH`].
    #[must_use]
    pub fn can_nest_folder(&self, folder_id: FolderId, parent_id: Option<FolderId>) -> bool {
        let Some(target_parent) = parent_id else {
            return true;
        };
        if folder_id == target_parent {
            return false;
        }
        let by_id: HashMap<FolderId, Option<FolderId>> =
            self.folders.iter().map(|f| (f.id, f.parent_id)).collect();
        if !by_id.contains_key(&folder_id) || !by_id.contains_key(&target_parent) {
            return false;
        }
        // Walk ancestors of `target_parent` to reject cycles and measure depth.
        let mut parent_depth = 0usize;
        let mut cursor = Some(target_parent);
        let mut seen = HashSet::new();
        while let Some(id) = cursor {
            if id == folder_id || !seen.insert(id) {
                return false;
            }
            parent_depth += 1;
            cursor = by_id.get(&id).copied().flatten();
        }
        // Measure height of `folder_id` subtree.
        let mut children: HashMap<FolderId, Vec<FolderId>> = HashMap::new();
        for f in &self.folders {
            if let Some(pid) = f.parent_id {
                children.entry(pid).or_default().push(f.id);
            }
        }
        fn subtree_height(
            id: FolderId,
            children: &HashMap<FolderId, Vec<FolderId>>,
            seen: &mut HashSet<FolderId>,
        ) -> usize {
            if !seen.insert(id) {
                return 0;
            }
            let max_child = children
                .get(&id)
                .map(|kids| {
                    kids.iter()
                        .map(|kid| subtree_height(*kid, children, seen))
                        .max()
                        .unwrap_or(0)
                })
                .unwrap_or(0);
            seen.remove(&id);
            1 + max_child
        }
        let mut height_seen = HashSet::new();
        let height = subtree_height(folder_id, &children, &mut height_seen);
        parent_depth.saturating_add(height) <= MAX_FOLDER_DEPTH
    }

    /// Reorders `dragged` to the position of `target` in `self.folders`, reassigning sequential
    /// `sort_order` values, and returns the resulting ordered ID list for persistence.
    pub fn reorder_folders_local(
        &mut self,
        dragged: FolderId,
        target: FolderId,
    ) -> Option<Vec<FolderId>> {
        if dragged == target {
            return None;
        }
        let from = self.folders.iter().position(|f| f.id == dragged)?;
        let to = self.folders.iter().position(|f| f.id == target)?;
        let item = self.folders.remove(from);
        self.folders.insert(to, item);
        for (idx, folder) in self.folders.iter_mut().enumerate() {
            folder.sort_order = i32::try_from(idx).unwrap_or(i32::MAX);
        }
        self.bump_sidebar_generation();
        Some(self.folders.iter().map(|f| f.id).collect())
    }

    /// Handles dropping `dragged` onto `target`. When the folders share the same parent, reorders
    /// them in place; when they have different parents, reparents `dragged` alongside `target` (if
    /// cycle and depth checks pass) and then reorders it to `target`'s position.
    pub fn drop_folder_on_folder(
        &mut self,
        dragged: FolderId,
        target: FolderId,
    ) -> Vec<AppCommand> {
        if dragged == target {
            return Vec::new();
        }
        let Some(from) = self.folders.iter().position(|f| f.id == dragged) else {
            return Vec::new();
        };
        let Some(to) = self.folders.iter().position(|f| f.id == target) else {
            return Vec::new();
        };
        let dragged_parent = self.folders[from].parent_id;
        let target_parent = self.folders[to].parent_id;
        let mut commands = Vec::new();
        if dragged_parent != target_parent {
            if !self.can_nest_folder(dragged, target_parent) {
                return Vec::new();
            }
            self.folders[from].parent_id = target_parent;
            if let Some(pid) = target_parent {
                self.collapsed_folders.remove(&pid);
            }
            commands.push(AppCommand::MoveFolder {
                folder_id: dragged,
                parent_id: target_parent,
            });
        }
        if let Some(ordered_ids) = self.reorder_folders_local(dragged, target) {
            commands.push(AppCommand::ReorderFolders { ordered_ids });
        }
        commands
    }

    /// Returns whether `folder_id` can move in `direction` via keyboard folder controls.
    #[must_use]
    pub fn can_move_folder_keyboard(
        &self,
        folder_id: FolderId,
        direction: FolderKeyboardMove,
    ) -> bool {
        let Some(folder_idx) = self.folders.iter().position(|f| f.id == folder_id) else {
            return false;
        };
        let parent_id = self.folders[folder_idx].parent_id;
        match direction {
            FolderKeyboardMove::Up => self.folders[..folder_idx]
                .iter()
                .any(|f| f.parent_id == parent_id),
            FolderKeyboardMove::Down => self.folders[folder_idx + 1..]
                .iter()
                .any(|f| f.parent_id == parent_id),
            FolderKeyboardMove::Indent => self.folders[..folder_idx]
                .iter()
                .rev()
                .find(|f| f.parent_id == parent_id)
                .is_some_and(|prev| self.can_nest_folder(folder_id, Some(prev.id))),
            FolderKeyboardMove::Outdent => parent_id.is_some(),
        }
    }

    /// Applies a keyboard reorder (`Alt+Up`/`Down`) or nest/outdent (`Alt+Right`/`Left`) action
    /// to `folder_id`, returning the matching [`AppCommand`] when the move succeeds.
    pub fn move_folder_keyboard(
        &mut self,
        folder_id: FolderId,
        direction: FolderKeyboardMove,
    ) -> Option<AppCommand> {
        let folder_idx = self.folders.iter().position(|f| f.id == folder_id)?;
        let parent_id = self.folders[folder_idx].parent_id;
        let sibling_indices: Vec<usize> = self
            .folders
            .iter()
            .enumerate()
            .filter_map(|(i, f)| (f.parent_id == parent_id).then_some(i))
            .collect();
        let sib_pos = sibling_indices.iter().position(|&i| i == folder_idx)?;

        match direction {
            FolderKeyboardMove::Up => {
                if sib_pos == 0 {
                    return None;
                }
                let prev_idx = sibling_indices[sib_pos - 1];
                self.folders.swap(folder_idx, prev_idx);
                for (idx, folder) in self.folders.iter_mut().enumerate() {
                    folder.sort_order = i32::try_from(idx).unwrap_or(i32::MAX);
                }
                self.bump_sidebar_generation();
                Some(AppCommand::ReorderFolders {
                    ordered_ids: self.folders.iter().map(|f| f.id).collect(),
                })
            }
            FolderKeyboardMove::Down => {
                if sib_pos + 1 >= sibling_indices.len() {
                    return None;
                }
                let next_idx = sibling_indices[sib_pos + 1];
                self.folders.swap(folder_idx, next_idx);
                for (idx, folder) in self.folders.iter_mut().enumerate() {
                    folder.sort_order = i32::try_from(idx).unwrap_or(i32::MAX);
                }
                self.bump_sidebar_generation();
                Some(AppCommand::ReorderFolders {
                    ordered_ids: self.folders.iter().map(|f| f.id).collect(),
                })
            }
            FolderKeyboardMove::Indent => {
                if sib_pos == 0 {
                    return None;
                }
                let prev_sibling_id = self.folders[sibling_indices[sib_pos - 1]].id;
                if !self.can_nest_folder(folder_id, Some(prev_sibling_id)) {
                    return None;
                }
                self.folders[folder_idx].parent_id = Some(prev_sibling_id);
                self.collapsed_folders.remove(&prev_sibling_id);
                self.bump_sidebar_generation();
                Some(AppCommand::MoveFolder {
                    folder_id,
                    parent_id: Some(prev_sibling_id),
                })
            }
            FolderKeyboardMove::Outdent => {
                let current_parent = parent_id?;
                let grandparent = self
                    .folders
                    .iter()
                    .find(|f| f.id == current_parent)
                    .and_then(|f| f.parent_id);
                self.folders[folder_idx].parent_id = grandparent;
                self.bump_sidebar_generation();
                Some(AppCommand::MoveFolder {
                    folder_id,
                    parent_id: grandparent,
                })
            }
        }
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

    /// Returns whether at least one conversation is currently visible in the sidebar.
    #[must_use]
    pub fn has_visible_sidebar_conversations(&self) -> bool {
        self.ensure_sidebar_cache();
        !self
            .sidebar_cache
            .borrow()
            .visible_conversation_ids
            .is_empty()
    }

    /// Returns conversation IDs in exact sidebar display order (Pinned -> open Folders -> Today ->
    /// Yesterday -> Previous 7 days -> Previous 30 days -> months -> Archived).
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
