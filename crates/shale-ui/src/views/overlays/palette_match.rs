//! Which entries the command palette shows for a query, and in which order.

use gpui_kit::component::IconName;
use gpui_kit::{Context, SharedString};
use shale_core::{ProviderId, ProviderKind, ThemeAppearance};

use crate::actions::{
    ApprovePendingTool, ArchiveActiveConversation, AttachFile, CopyActiveArtifact,
    CopyLastCodeBlock, CopyLastResponse, CycleArtifactViewMode, CyclePaneNext, CyclePanePrev,
    DeleteActiveConversation, DenyPendingTool, EditAndBranch, FocusComposer, IndentFolder,
    MoveFolderDown, MoveFolderUp, NextArtifactVersion, NextDiffHunk, NextSiblingBranch,
    OpenInspectorRequestTab, OutdentFolder, PasteRaw, PrevArtifactVersion, PrevDiffHunk,
    PrevSiblingBranch, RegenerateLastResponse, RenameActiveConversation, RevealArenaModels,
    SHORTCUTS, SelectAllVisibleChats, ShortcutSection, StopGeneration, TagActiveConversation,
    ToggleArchivedFilter, ToggleArenaBlindMode, ToggleArtifactPane, ToggleContextBudget,
    ToggleInspector, needs_explicit_choice,
};
use crate::state::{
    AppMode, FolderKeyboardMove, SettingsTab, ShaleUiState, SidebarFocusTarget, relative_time_short,
};
use crate::theme::builtin_all_themes;
use crate::views::ShaleRootView;
use crate::views::settings::settings_tab_icon;

use super::palette_commands::{
    PALETTE_COMMANDS, PALETTE_GROUP_COUNT, PaletteAction, PaletteCommand, PaletteEntry,
    palette_group_rank, settings_tab_palette_subtitle,
};

pub(super) struct PaletteQuery<'a> {
    raw: &'a str,
    tokens: Vec<&'a str>,
    allow_fuzzy: bool,
}

impl<'a> PaletteQuery<'a> {
    pub(super) fn new(raw: &'a str) -> Self {
        let tokens = raw.split_whitespace().collect();
        let allow_fuzzy = raw.chars().filter(|c| !c.is_whitespace()).count() >= 3;
        Self {
            raw,
            tokens,
            allow_fuzzy,
        }
    }
}

pub(super) fn is_fuzzy_subsequence(needle: &str, haystack: &str) -> bool {
    let mut needle_chars = needle.chars().filter(|c| !c.is_whitespace()).peekable();
    if needle_chars.peek().is_none() {
        return false;
    }
    let mut matched = 0usize;
    for ch in haystack.chars() {
        if let Some(&target) = needle_chars.peek()
            && ch == target
        {
            needle_chars.next();
            matched += 1;
            if needle_chars.peek().is_none() {
                return matched >= 3;
            }
        }
    }
    false
}

/// Zero-allocation ASCII case-insensitive substring check (`needle` must already be lowercase ASCII).
#[inline]
fn contains_ascii_lower(haystack: &str, needle_lower: &str) -> bool {
    let h = haystack.as_bytes();
    let n = needle_lower.as_bytes();
    if n.is_empty() {
        return true;
    }
    if h.len() < n.len() {
        return false;
    }
    let first = n[0];
    let first_upper = first.to_ascii_uppercase();
    let end = h.len() - n.len();
    let mut i = 0usize;
    while i <= end {
        let b = h[i];
        if (b == first || b == first_upper) && h[i..i + n.len()].eq_ignore_ascii_case(n) {
            return true;
        }
        i += 1;
    }
    false
}

/// Zero-allocation ASCII case-insensitive fuzzy subsequence check (`needle` must already be lowercase ASCII).
fn is_fuzzy_subsequence_ascii_lower(needle_lower: &str, haystack: &str) -> bool {
    let mut needle_bytes = needle_lower
        .bytes()
        .filter(|b| !matches!(b, b' ' | b'\t'..=b'\r'))
        .peekable();
    if needle_bytes.peek().is_none() {
        return false;
    }
    let mut matched = 0usize;
    for b in haystack.bytes() {
        if let Some(&target) = needle_bytes.peek()
            && b.to_ascii_lowercase() == target
        {
            needle_bytes.next();
            matched += 1;
            if needle_bytes.peek().is_none() {
                return matched >= 3;
            }
        }
    }
    false
}

/// Label, subtitle, and search text of one model in the Command Palette.
pub(crate) struct PaletteModelRow {
    pub(super) provider_id: Option<ProviderId>,
    pub(super) provider_kind: ProviderKind,
    pub(super) model_id: String,
    pub(super) label: SharedString,
    pub(super) subtitle: SharedString,
    label_lower: String,
    subtitle_lower: String,
    /// Model ID, display name, and provider names.
    terms_lower: Vec<String>,
}

/// Prepares the model rows, so that a frame or a keystroke only has to search them.
fn build_palette_model_rows(state: &ShaleUiState) -> Vec<PaletteModelRow> {
    // The same entries as in the model picker, one for each card that offers the model.
    state
        .model_picker_catalog()
        .options()
        .iter()
        .map(|option| {
            let label = format!("Model: {}", option.display_name);
            let subtitle = if option.model_id.eq_ignore_ascii_case(&option.display_name) {
                option.provider_label.clone()
            } else {
                format!("{} · {}", option.provider_label, option.model_id)
            };
            let terms = [
                option.model_id.as_str(),
                option.display_name.as_str(),
                option.provider_label.as_str(),
                option.provider.display_name(),
            ];
            PaletteModelRow {
                label_lower: label.to_lowercase(),
                subtitle_lower: subtitle.to_lowercase(),
                terms_lower: terms.iter().map(|s| s.to_lowercase()).collect(),
                provider_id: option.provider_id,
                provider_kind: option.provider,
                model_id: option.model_id.clone(),
                label: label.into(),
                subtitle: subtitle.into(),
            }
        })
        .collect()
}

pub(super) fn palette_match_score(
    group: &str,
    label: &str,
    subtitle: Option<&str>,
    search_terms: &[&str],
    query: &PaletteQuery<'_>,
) -> Option<u8> {
    if query.raw.is_empty() {
        return Some(0);
    }
    let subtitle_str = subtitle.unwrap_or("");
    if query.raw.is_ascii()
        && group.is_ascii()
        && label.is_ascii()
        && subtitle_str.is_ascii()
        && search_terms.iter().all(|s| s.is_ascii())
    {
        if contains_ascii_lower(label, query.raw)
            || search_terms
                .iter()
                .any(|t| contains_ascii_lower(t, query.raw))
        {
            return Some(0);
        }
        if contains_ascii_lower(subtitle_str, query.raw) || contains_ascii_lower(group, query.raw) {
            return Some(1);
        }
        if query.tokens.len() > 1
            && query.tokens.iter().all(|tok| {
                contains_ascii_lower(label, tok)
                    || contains_ascii_lower(subtitle_str, tok)
                    || contains_ascii_lower(group, tok)
                    || search_terms.iter().any(|t| contains_ascii_lower(t, tok))
            })
        {
            return Some(2);
        }
        if query.allow_fuzzy
            && (is_fuzzy_subsequence_ascii_lower(query.raw, label)
                || search_terms
                    .iter()
                    .any(|t| is_fuzzy_subsequence_ascii_lower(query.raw, t)))
        {
            return Some(3);
        }
        return None;
    }
    let terms_l: Vec<String> = search_terms.iter().map(|s| s.to_lowercase()).collect();
    palette_match_score_lowercase(
        &group.to_lowercase(),
        &label.to_lowercase(),
        &subtitle.map(str::to_lowercase).unwrap_or_default(),
        &terms_l,
        query,
    )
}

/// [`palette_match_score`] for text that is already lowercase. Does not allocate.
fn palette_match_score_lowercase(
    group_l: &str,
    label_l: &str,
    subtitle_l: &str,
    terms_l: &[String],
    query: &PaletteQuery<'_>,
) -> Option<u8> {
    if query.raw.is_empty() || label_l.contains(query.raw) {
        return Some(0);
    }
    if terms_l.iter().any(|t| t.contains(query.raw)) {
        return Some(0);
    }
    if subtitle_l.contains(query.raw) || group_l.contains(query.raw) {
        return Some(1);
    }
    if query.tokens.len() > 1
        && query.tokens.iter().all(|tok| {
            label_l.contains(tok)
                || subtitle_l.contains(tok)
                || group_l.contains(tok)
                || terms_l.iter().any(|t| t.contains(tok))
        })
    {
        return Some(2);
    }
    if query.allow_fuzzy
        && (is_fuzzy_subsequence(query.raw, label_l)
            || terms_l.iter().any(|t| is_fuzzy_subsequence(query.raw, t)))
    {
        return Some(3);
    }
    None
}

pub(super) fn rank_and_group_palette_matches(
    mut matched: Vec<(u8, PaletteEntry)>,
    is_empty_query: bool,
    limit: usize,
) -> Vec<PaletteEntry> {
    if is_empty_query {
        return matched
            .into_iter()
            .take(limit)
            .map(|(_, entry)| entry)
            .collect();
    }

    // 1) Pick the top `limit` entries globally by match quality (tie-breaking by canonical group order).
    matched.sort_by_key(|(score, entry)| (*score, palette_group_rank(entry.group)));
    matched.truncate(limit);

    // 2) Keep every group contiguous so no section header can ever render twice,
    //    ordering groups by their best match score (then canonical group order),
    //    and entries within each group by match score.
    //    Entries that are never preselected do not lift their group: the first entry that can be
    //    preselected must be the one that would come first without them.
    let mut best_group_score = [u8::MAX; PALETTE_GROUP_COUNT];
    for (score, entry) in &matched {
        if entry.needs_explicit_choice {
            continue;
        }
        let rank = palette_group_rank(entry.group) as usize;
        if let Some(slot) = best_group_score.get_mut(rank) {
            *slot = (*slot).min(*score);
        }
    }
    matched.sort_by_key(|(score, entry)| {
        let rank = palette_group_rank(entry.group);
        let group_best = best_group_score
            .get(rank as usize)
            .copied()
            .unwrap_or(u8::MAX);
        (group_best, rank, *score)
    });

    matched.into_iter().map(|(_, entry)| entry).collect()
}

impl ShaleRootView {
    /// Whether the key shown next to an entry does the same as the entry right now.
    ///
    /// Some entries open a view that their key toggles or, from Quick Ask, reaches differently.
    fn palette_key_matches_entry(&self, action: &PaletteAction) -> bool {
        match action {
            PaletteAction::OpenArena => {
                self.state.mode != AppMode::Arena && !self.state.quick_ask_open
            }
            PaletteAction::OpenQuickAsk => !self.state.quick_ask_open,
            _ => true,
        }
    }

    /// The pending tool call that the palette's approve and deny entries stand for.
    ///
    /// They only stand for the call that was waiting when the palette opened. `None` when there was
    /// none, or when it is no longer the first one waiting: the user has not read its successor.
    pub(super) fn palette_tool_call(&self) -> Option<&shale_core::ToolCallRecord> {
        let (_, message_id, tool_call_id) = self.state.first_pending_tool_call()?;
        if self.palette_opened_for_tool_call != Some(tool_call_id) {
            return None;
        }
        self.state
            .active_tree
            .as_ref()?
            .get(message_id)?
            .tool_calls
            .iter()
            .find(|tool_call| tool_call.id == tool_call_id)
    }

    /// Hides entries whose handler would do nothing in the current state.
    fn palette_command_available(&self, command: &PaletteCommand) -> bool {
        if matches!(command.action, PaletteAction::RateLastReply(_)) {
            return self.last_rateable_reply().is_some();
        }
        let Some(build) = command.gpui_action else {
            return true;
        };
        let action = build();
        let action_name = action.name();
        let action = action.as_any();
        let in_chat = self.state.mode == AppMode::Chat && !self.state.quick_ask_open;
        let in_arena = self.state.mode == AppMode::Arena && !self.state.quick_ask_open;
        if action.is::<ApprovePendingTool>() || action.is::<DenyPendingTool>() {
            // `has_active_pending_approval` is always false while the palette covers the card.
            in_chat && self.palette_tool_call().is_some()
        } else if action.is::<ToggleArenaBlindMode>() {
            in_arena
        } else if action.is::<RevealArenaModels>() {
            in_arena && self.state.is_arena_blind_hidden()
        } else if action.is::<OpenInspectorRequestTab>() || action.is::<ToggleArchivedFilter>() {
            in_chat
        } else if action.is::<ArchiveActiveConversation>() {
            in_chat && self.state.active_conversation_id().is_some()
        } else if action.is::<TagActiveConversation>() {
            in_chat
                && self
                    .state
                    .active_conversation_id()
                    .is_some_and(|id| self.state.conversations.iter().any(|c| c.id == id))
        } else if action.is::<SelectAllVisibleChats>() {
            in_chat && self.state.has_visible_sidebar_conversations()
        } else if action.is::<MoveFolderUp>() {
            in_chat
                && !self.state.sidebar_collapsed
                && matches!(
                    self.state.visible_sidebar_focus(),
                    Some(SidebarFocusTarget::Folder(id))
                        if self.state.can_move_folder_keyboard(id, FolderKeyboardMove::Up)
                )
        } else if action.is::<MoveFolderDown>() {
            in_chat
                && !self.state.sidebar_collapsed
                && matches!(
                    self.state.visible_sidebar_focus(),
                    Some(SidebarFocusTarget::Folder(id))
                        if self.state.can_move_folder_keyboard(id, FolderKeyboardMove::Down)
                )
        } else if action.is::<IndentFolder>() {
            in_chat
                && !self.state.sidebar_collapsed
                && matches!(
                    self.state.visible_sidebar_focus(),
                    Some(SidebarFocusTarget::Folder(id))
                        if self.state.can_move_folder_keyboard(id, FolderKeyboardMove::Indent)
                )
        } else if action.is::<OutdentFolder>() {
            in_chat
                && !self.state.sidebar_collapsed
                && matches!(
                    self.state.visible_sidebar_focus(),
                    Some(SidebarFocusTarget::Folder(id))
                        if self.state.can_move_folder_keyboard(id, FolderKeyboardMove::Outdent)
                )
        } else if action.is::<CycleArtifactViewMode>()
            || action.is::<PrevArtifactVersion>()
            || action.is::<NextArtifactVersion>()
            || action.is::<PrevDiffHunk>()
            || action.is::<NextDiffHunk>()
            || action.is::<CopyActiveArtifact>()
        {
            in_chat && self.state.artifact_pane.open
        } else if action.is::<PasteRaw>()
            || action.is::<AttachFile>()
            || action.is::<CyclePaneNext>()
            || action.is::<CyclePanePrev>()
            || action.is::<FocusComposer>()
        {
            // These act on the chat composer and thread, which must be there to receive them.
            in_chat
        } else if action.is::<EditAndBranch>() {
            in_chat && self.state.active_message_count() > 0
        } else if action.is::<RegenerateLastResponse>() {
            in_chat && !self.state.is_streaming() && self.last_assistant_message_id().is_some()
        } else if action.is::<CopyLastResponse>() {
            in_chat && self.last_copyable_assistant_message_id().is_some()
        } else if action.is::<CopyLastCodeBlock>() {
            in_chat && self.last_assistant_code_block().is_some()
        } else if action.is::<PrevSiblingBranch>() {
            in_chat
                && self
                    .state
                    .last_branched_node()
                    .is_some_and(|node| node.prev_sibling_id.is_some())
        } else if action.is::<NextSiblingBranch>() {
            in_chat
                && self
                    .state
                    .last_branched_node()
                    .is_some_and(|node| node.next_sibling_id.is_some())
        } else if action.is::<RenameActiveConversation>() {
            in_chat
                && self
                    .state
                    .active_conversation_id()
                    .is_some_and(|id| self.state.conversations.iter().any(|c| c.id == id))
        } else if action.is::<DeleteActiveConversation>() {
            in_chat && self.state.active_conversation_id().is_some()
        } else if action.is::<StopGeneration>() {
            self.can_stop_generation()
        } else if action.is::<ToggleInspector>()
            || action.is::<ToggleArtifactPane>()
            || action.is::<ToggleContextBudget>()
        {
            // Only Chat renders these. Elsewhere they would silently change hidden state.
            self.state.mode == AppMode::Chat
        } else if SHORTCUTS
            .iter()
            .filter(|shortcut| shortcut.section == ShortcutSection::MacApp)
            .any(|shortcut| shortcut.contains(action_name))
        {
            // Their handlers are installed with the menu bar, which only macOS has.
            cfg!(target_os = "macos")
        } else {
            true
        }
    }

    pub(crate) fn filtered_palette_entries(&self, cx: &Context<Self>) -> Vec<PaletteEntry> {
        let query_str = self
            .palette_input
            .as_ref()
            .map(|i| i.read(cx).value().trim().to_lowercase())
            .unwrap_or_else(|| self.state.command_palette_query.trim().to_lowercase());
        let query = PaletteQuery::new(&query_str);
        let is_empty_query = query.raw.is_empty();
        let limit = if is_empty_query { 10 } else { 20 };

        let mut matched: Vec<(u8, PaletteEntry)> = Vec::new();

        for command in PALETTE_COMMANDS {
            if !self.palette_command_available(command) {
                continue;
            }
            if let Some(score) =
                palette_match_score(command.group, command.label, command.subtitle, &[], &query)
            {
                matched.push((
                    score,
                    PaletteEntry {
                        group: command.group,
                        icon: command.icon.clone(),
                        label: command.label.into(),
                        subtitle: self
                            .tool_call_subtitle(&command.action)
                            .map(SharedString::from)
                            .or_else(|| command.subtitle.map(SharedString::new_static)),
                        shortcut: match command.action {
                            // Both the system-wide and in-app Quick Ask shortcuts can change.
                            PaletteAction::OpenQuickAsk => {
                                Some(self.state.quick_ask_shortcut_label())
                            }
                            _ => command.gpui_action.and_then(|build| {
                                crate::actions::live_shortcut_label(cx, build().as_ref())
                            }),
                        }
                        .filter(|_| self.palette_key_matches_entry(&command.action)),
                        needs_explicit_choice: command
                            .gpui_action
                            .is_some_and(|build| needs_explicit_choice(build().as_ref())),
                        action: command.action.clone(),
                    },
                ));
            }
        }

        for &tab in SettingsTab::ALL {
            let label = format!("Settings: {}", tab.label());
            let subtitle = settings_tab_palette_subtitle(tab);
            if let Some(score) =
                palette_match_score("ACTIONS", &label, Some(subtitle), &[tab.label()], &query)
            {
                matched.push((
                    score,
                    PaletteEntry {
                        group: "ACTIONS",
                        icon: settings_tab_icon(tab),
                        label: label.into(),
                        subtitle: Some(subtitle.into()),
                        shortcut: None,
                        needs_explicit_choice: false,
                        action: PaletteAction::OpenSettings(tab),
                    },
                ));
            }
        }

        if let Some(active_id) = self.state.active_conversation_id() {
            let label = "Open in new window";
            let subtitle = "Open the current chat in a separate workspace window";
            if let Some(score) = palette_match_score(
                "ACTIONS",
                label,
                Some(subtitle),
                &["window", "popout"],
                &query,
            ) {
                matched.push((
                    score,
                    PaletteEntry {
                        group: "ACTIONS",
                        icon: IconName::ExternalLink,
                        label: label.into(),
                        subtitle: Some(subtitle.into()),
                        shortcut: None,
                        needs_explicit_choice: false,
                        action: PaletteAction::OpenInNewWindow(active_id),
                    },
                ));
            }
        }

        if self.state.active_model_host() == shale_core::ModelHost::Ollama {
            let label = "Unload model";
            let subtitle = format!("Free the memory of {}", self.state.active_model_id);
            let terms = ["ollama", "vram", "keep alive"];
            if let Some(score) =
                palette_match_score("ACTIONS", label, Some(&subtitle), &terms, &query)
            {
                matched.push((
                    score,
                    PaletteEntry {
                        group: "ACTIONS",
                        icon: IconName::Cpu,
                        label: label.into(),
                        subtitle: Some(subtitle.into()),
                        shortcut: None,
                        needs_explicit_choice: false,
                        action: PaletteAction::UnloadActiveModel,
                    },
                ));
            }
        }

        for conv in &self.state.conversations {
            if is_empty_query && matched.len() >= limit {
                break;
            }
            if let Some(score) = palette_match_score("CHATS", &conv.title, None, &[], &query) {
                matched.push((
                    score,
                    PaletteEntry {
                        group: "CHATS",
                        icon: IconName::FileText,
                        label: conv.title.as_str().into(),
                        subtitle: Some(relative_time_short(conv.updated_at).into()),
                        shortcut: None,
                        needs_explicit_choice: false,
                        action: PaletteAction::SelectConversation(conv.id),
                    },
                ));
            }
        }

        if !is_empty_query || matched.len() < limit {
            let model_rows = self
                .palette_model_rows
                .get_or_init(|| build_palette_model_rows(&self.state));
            for row in model_rows {
                if is_empty_query && matched.len() >= limit {
                    break;
                }
                if let Some(score) = palette_match_score_lowercase(
                    "models",
                    &row.label_lower,
                    &row.subtitle_lower,
                    &row.terms_lower,
                    &query,
                ) {
                    matched.push((
                        score,
                        PaletteEntry {
                            group: "MODELS",
                            icon: IconName::Bot,
                            label: row.label.clone(),
                            subtitle: Some(row.subtitle.clone()),
                            shortcut: None,
                            needs_explicit_choice: false,
                            action: PaletteAction::SelectModel(
                                row.provider_id,
                                row.provider_kind,
                                row.model_id.clone(),
                            ),
                        },
                    ));
                }
            }
        }

        for preset in &self.state.presets {
            if is_empty_query && matched.len() >= limit {
                break;
            }
            let label = format!("Preset: {}", preset.name);
            if let Some(score) = palette_match_score(
                "PRESETS",
                &label,
                Some(&preset.description),
                &[preset.name.as_str()],
                &query,
            ) {
                matched.push((
                    score,
                    PaletteEntry {
                        group: "PRESETS",
                        icon: IconName::Cpu,
                        label: label.into(),
                        subtitle: Some(preset.description.as_str().into()),
                        shortcut: None,
                        needs_explicit_choice: false,
                        action: PaletteAction::SelectPreset(preset.id),
                    },
                ));
            }
        }

        // All built-in themes + any user-imported Zed themes
        if !is_empty_query || matched.len() < limit {
            let subtitle = "Follow the light or dark setting of this computer";
            if let Some(score) = palette_match_score(
                "THEMES",
                "Theme: Match System",
                Some(subtitle),
                &["automatic", "appearance"],
                &query,
            ) {
                matched.push((
                    score,
                    PaletteEntry {
                        group: "THEMES",
                        icon: IconName::Palette,
                        label: "Theme: Match System".into(),
                        subtitle: Some(subtitle.into()),
                        shortcut: None,
                        needs_explicit_choice: false,
                        action: PaletteAction::MatchSystemTheme,
                    },
                ));
            }
            for theme in builtin_all_themes() {
                if is_empty_query && matched.len() >= limit {
                    break;
                }
                let is_dark = theme.appearance == ThemeAppearance::Dark;
                let subtitle = match theme.name.as_str() {
                    "Shale Dark" => "Cool slate + Shale Indigo",
                    "Shale Light" => "Unified warm paper stone",
                    "Shale High-Contrast Dark" => "High-contrast dark",
                    "Shale High-Contrast Light" => "High-contrast light",
                    "Catppuccin Mocha" => "Cozy dark violet-slate",
                    "Gruvbox Dark" => "Warm retro espresso",
                    "Tokyo Night" => "Midnight neon slate",
                    "Rosé Pine Dawn" => "Soft warm morning light",
                    _ if is_dark => "Dark palette",
                    _ => "Light palette",
                };
                let label = format!("Theme: {}", theme.name);
                if let Some(score) =
                    palette_match_score("THEMES", &label, Some(subtitle), &[], &query)
                {
                    matched.push((
                        score,
                        PaletteEntry {
                            group: "THEMES",
                            icon: if is_dark {
                                IconName::Moon
                            } else {
                                IconName::Sun
                            },
                            label: label.into(),
                            subtitle: Some(subtitle.into()),
                            shortcut: None,
                            needs_explicit_choice: false,
                            action: PaletteAction::ApplyTheme(theme),
                        },
                    ));
                }
            }
            for theme in &self.state.custom_themes {
                if is_empty_query && matched.len() >= limit {
                    break;
                }
                let label = format!("Theme: {}", theme.name);
                if let Some(score) =
                    palette_match_score("THEMES", &label, Some("Imported Zed theme"), &[], &query)
                {
                    matched.push((
                        score,
                        PaletteEntry {
                            group: "THEMES",
                            icon: IconName::Palette,
                            label: label.into(),
                            subtitle: Some("Imported Zed theme".into()),
                            shortcut: None,
                            needs_explicit_choice: false,
                            action: PaletteAction::ApplyTheme(theme.clone()),
                        },
                    ));
                }
            }
        }

        rank_and_group_palette_matches(matched, is_empty_query, limit)
    }
}
