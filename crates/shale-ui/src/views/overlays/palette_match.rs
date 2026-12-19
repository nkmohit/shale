//! Command Palette entry ranking, fuzzy subsequence matching, and action dispatch.

use std::collections::HashMap;

use gpui_kit::component::IconName;
use gpui_kit::{Context, Window};
use shale_core::{AppCommand, ShaleThemeTokens, ThemeAppearance};

use crate::state::{AppMode, SendMode, SettingsTab, relative_time_short};
use crate::theme::{builtin_all_themes, platform_shortcut};
use crate::views::ShaleRootView;

#[derive(Clone)]
pub(crate) struct PaletteEntry {
    pub(crate) group: &'static str,
    pub(crate) icon: IconName,
    pub(crate) label: String,
    pub(crate) subtitle: Option<String>,
    pub(crate) shortcut: Option<&'static str>,
    pub(crate) action: PaletteAction,
}

#[derive(Clone)]
pub(crate) enum PaletteAction {
    NewChat,
    OpenArena,
    OpenQuickAsk,
    OpenGlobalSearch,
    OpenKeyboardCheatSheet,
    OpenSettings(SettingsTab),
    ToggleSidebar,
    TogglePerfChip,
    ToggleReducedMotion,
    ToggleSendMode,
    NewWindow,
    OpenInNewWindow(shale_core::ConversationId),
    CompactBranch,
    RegenerateTitle,
    ToggleContextBudget,
    ApplyTheme(ShaleThemeTokens),
    SelectConversation(shale_core::ConversationId),
    SelectModel(shale_core::ProviderKind, String),
    SelectPreset(shale_core::PresetId),
}

const PALETTE_GROUP_COUNT: usize = 7;

fn palette_group_rank(group: &str) -> u8 {
    match group {
        "SUGGESTED" => 0,
        "ACTIONS" => 1,
        "CONVERSATIONS" => 2,
        "MODELS" => 3,
        "PRESETS" => 4,
        "THEMES" => 5,
        _ => 6,
    }
}

struct PaletteQuery<'a> {
    raw: &'a str,
    tokens: Vec<&'a str>,
    allow_fuzzy: bool,
}

impl<'a> PaletteQuery<'a> {
    fn new(raw: &'a str) -> Self {
        let tokens = raw.split_whitespace().collect();
        let allow_fuzzy = raw.chars().filter(|c| !c.is_whitespace()).count() >= 3;
        Self {
            raw,
            tokens,
            allow_fuzzy,
        }
    }
}

fn is_fuzzy_subsequence(needle: &str, haystack: &str) -> bool {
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

fn palette_match_score(
    group: &str,
    label: &str,
    subtitle: Option<&str>,
    search_terms: &[&str],
    query: &PaletteQuery<'_>,
) -> Option<u8> {
    if query.raw.is_empty() {
        return Some(0);
    }
    let label_l = label.to_lowercase();
    if label_l.contains(query.raw) {
        return Some(0);
    }
    let terms_l: Vec<String> = search_terms.iter().map(|s| s.to_lowercase()).collect();
    if terms_l.iter().any(|t| t.contains(query.raw)) {
        return Some(0);
    }
    let group_l = group.to_lowercase();
    let subtitle_l = subtitle.map(str::to_lowercase).unwrap_or_default();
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
        && (is_fuzzy_subsequence(query.raw, &label_l)
            || terms_l.iter().any(|t| is_fuzzy_subsequence(query.raw, t)))
    {
        return Some(3);
    }
    None
}

fn rank_and_group_palette_matches(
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
    let mut best_group_score = [u8::MAX; PALETTE_GROUP_COUNT];
    for (score, entry) in &matched {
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
    pub(crate) fn filtered_palette_entries(&self, cx: &Context<Self>) -> Vec<PaletteEntry> {
        let query_str = self.palette_input.read(cx).value().trim().to_lowercase();
        let query = PaletteQuery::new(&query_str);
        let is_empty_query = query.raw.is_empty();
        let limit = if is_empty_query { 10 } else { 20 };

        let mut matched: Vec<(u8, PaletteEntry)> = Vec::new();

        let static_entries = [
            (
                "SUGGESTED",
                IconName::Plus,
                "New chat",
                Some("Start a fresh branched conversation"),
                Some(platform_shortcut("⌘N", "Ctrl+N")),
                PaletteAction::NewChat,
            ),
            (
                "SUGGESTED",
                IconName::LayoutDashboard,
                "Open 4-Model Arena",
                Some("Compare Claude, GPT, Gemini, and Ollama side-by-side"),
                Some(platform_shortcut("⌘⇧A", "Ctrl+Shift+A")),
                PaletteAction::OpenArena,
            ),
            (
                "SUGGESTED",
                IconName::Search,
                "Search conversations",
                Some("Instant full-text search across all chats"),
                None,
                PaletteAction::OpenGlobalSearch,
            ),
            (
                "ACTIONS",
                IconName::SquareTerminal,
                "Open Quick Ask",
                Some("Spotlight floating prompt"),
                Some(platform_shortcut("⌘⇧Space", "Ctrl+Shift+Space")),
                PaletteAction::OpenQuickAsk,
            ),
            (
                "ACTIONS",
                IconName::Info,
                "Keyboard Shortcuts",
                Some("Show two-column shortcut reference"),
                Some(platform_shortcut("⌘/", "Ctrl+/")),
                PaletteAction::OpenKeyboardCheatSheet,
            ),
            (
                "ACTIONS",
                IconName::PanelLeft,
                "Toggle Sidebar",
                None,
                Some(platform_shortcut("⌘B", "Ctrl+B")),
                PaletteAction::ToggleSidebar,
            ),
            (
                "ACTIONS",
                IconName::Cpu,
                "Toggle Performance Chip",
                Some("Show or hide live memory and frame rate in title bar"),
                Some(platform_shortcut("⌘⇧P", "Ctrl+Shift+P")),
                PaletteAction::TogglePerfChip,
            ),
            (
                "ACTIONS",
                IconName::Plus,
                "New Workspace Window",
                Some("Open an independent Shale window sharing the same engine"),
                Some(platform_shortcut("⌘⇧N", "Ctrl+Shift+N")),
                PaletteAction::NewWindow,
            ),
            (
                "ACTIONS",
                IconName::Eye,
                "Toggle Reduced Motion",
                Some("Disable streaming fade, sparkline animation, and panel springs"),
                None,
                PaletteAction::ToggleReducedMotion,
            ),
            (
                "ACTIONS",
                IconName::SquareTerminal,
                "Toggle Send-Key Mode",
                Some("Switch between Enter sends and Cmd/Ctrl+Enter sends"),
                None,
                PaletteAction::ToggleSendMode,
            ),
            (
                "ACTIONS",
                IconName::Settings,
                "Usage & Cost Analytics",
                Some("Per-model token breakdown & spend"),
                Some(platform_shortcut("⌘,", "Ctrl+,")),
                PaletteAction::OpenSettings(SettingsTab::UsageCost),
            ),
            (
                "ACTIONS",
                IconName::Undo2,
                "Compact & Summarize Branch",
                Some("Summarize active branch into a clean continuation branch"),
                Some(platform_shortcut("⌘⇧M", "Ctrl+Shift+M")),
                PaletteAction::CompactBranch,
            ),
            (
                "ACTIONS",
                IconName::RefreshCw,
                "Regenerate Title",
                Some("Generate a concise semantic title for this conversation"),
                Some(platform_shortcut("⌘⇧R", "Ctrl+Shift+R")),
                PaletteAction::RegenerateTitle,
            ),
            (
                "ACTIONS",
                IconName::Info,
                "Toggle Context Budget Breakdown",
                Some("Inspect system, history, attachment, and draft token usage"),
                Some(platform_shortcut("⌘⇧B", "Ctrl+Shift+B")),
                PaletteAction::ToggleContextBudget,
            ),
        ];

        for (group, icon, label, subtitle, shortcut, action) in static_entries {
            if let Some(score) = palette_match_score(group, label, subtitle, &[], &query) {
                matched.push((
                    score,
                    PaletteEntry {
                        group,
                        icon,
                        label: label.into(),
                        subtitle: subtitle.map(str::to_owned),
                        shortcut,
                        action,
                    },
                ));
            }
        }

        if let Some(active_id) = self.state.active_conversation_id() {
            let label = "Open in New Window";
            let subtitle = "Open the current conversation in a separate workspace window";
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
                        action: PaletteAction::OpenInNewWindow(active_id),
                    },
                ));
            }
        }

        for conv in &self.state.conversations {
            if is_empty_query && matched.len() >= limit {
                break;
            }
            if let Some(score) =
                palette_match_score("CONVERSATIONS", &conv.title, None, &[], &query)
            {
                matched.push((
                    score,
                    PaletteEntry {
                        group: "CONVERSATIONS",
                        icon: IconName::FileText,
                        label: conv.title.clone(),
                        subtitle: Some(relative_time_short(conv.updated_at)),
                        shortcut: None,
                        action: PaletteAction::SelectConversation(conv.id),
                    },
                ));
            }
        }

        if !is_empty_query || matched.len() < limit {
            let mut provider_names_by_model: HashMap<(shale_core::ProviderKind, &str), Vec<&str>> =
                HashMap::new();
            for cfg in &self.state.providers {
                if let Some(list) = self.state.models_by_provider_id.get(&cfg.id) {
                    for m in list {
                        let names = provider_names_by_model
                            .entry((m.provider_kind, m.id.as_str()))
                            .or_default();
                        if !names.contains(&cfg.display_name.as_str()) {
                            names.push(cfg.display_name.as_str());
                        }
                    }
                }
            }

            for model in &self.state.models {
                if is_empty_query && matched.len() >= limit {
                    break;
                }
                let kind_name = model.provider_kind.display_name();
                let mapped_names = provider_names_by_model
                    .get(&(model.provider_kind, model.id.as_str()))
                    .map(Vec::as_slice)
                    .unwrap_or(&[]);
                let primary_provider = mapped_names.first().copied().unwrap_or(kind_name);
                let mut search_terms = Vec::with_capacity(mapped_names.len() + 3);
                search_terms.push(model.id.as_str());
                search_terms.push(model.display_name.as_str());
                search_terms.extend_from_slice(mapped_names);
                if !mapped_names.contains(&kind_name) {
                    search_terms.push(kind_name);
                }

                let label = format!("Model: {}", model.display_name);
                let subtitle = if model.id.eq_ignore_ascii_case(&model.display_name) {
                    primary_provider.to_owned()
                } else {
                    format!("{primary_provider} · {}", model.id)
                };

                if let Some(score) =
                    palette_match_score("MODELS", &label, Some(&subtitle), &search_terms, &query)
                {
                    matched.push((
                        score,
                        PaletteEntry {
                            group: "MODELS",
                            icon: IconName::Bot,
                            label,
                            subtitle: Some(subtitle),
                            shortcut: None,
                            action: PaletteAction::SelectModel(
                                model.provider_kind,
                                model.id.clone(),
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
                        label,
                        subtitle: Some(preset.description.clone()),
                        shortcut: None,
                        action: PaletteAction::SelectPreset(preset.id),
                    },
                ));
            }
        }

        // All 6 built-in themes + any user-imported Zed themes
        if !is_empty_query || matched.len() < limit {
            for theme in builtin_all_themes() {
                if is_empty_query && matched.len() >= limit {
                    break;
                }
                let is_dark = theme.appearance == ThemeAppearance::Dark;
                let subtitle = match theme.name.as_str() {
                    "Shale Dark" => "Cool slate + Shale Indigo",
                    "Shale Light" => "Unified warm paper stone",
                    "Shale High-Contrast Dark" => "WCAG AAA high-contrast dark",
                    "Shale High-Contrast Light" => "WCAG AAA high-contrast light",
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
                            label,
                            subtitle: Some(subtitle.into()),
                            shortcut: None,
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
                            label,
                            subtitle: Some("Imported Zed theme".into()),
                            shortcut: None,
                            action: PaletteAction::ApplyTheme(theme.clone()),
                        },
                    ));
                }
            }
        }

        rank_and_group_palette_matches(matched, is_empty_query, limit)
    }

    pub(crate) fn move_palette_selection(&mut self, delta: isize, cx: &mut Context<Self>) {
        let len = self.filtered_palette_entries(cx).len();
        if len == 0 {
            self.state.command_palette_selected = 0;
            return;
        }
        let cur = self.state.command_palette_selected.min(len - 1) as isize;
        let next = (cur + delta).rem_euclid(len as isize) as usize;
        self.state.command_palette_selected = next;
        cx.notify();
    }

    pub(crate) fn execute_selected_palette_entry(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let entries = self.filtered_palette_entries(cx);
        if entries.is_empty() {
            self.state.command_palette_query = self.palette_input.read(cx).value().to_string();
            self.state.command_palette_no_match_feedback = true;
            cx.notify();
            return;
        }
        self.state.command_palette_no_match_feedback = false;
        let idx = self.state.command_palette_selected.min(entries.len() - 1);
        if let Some(entry) = entries.get(idx) {
            self.run_palette_action(entry.action.clone(), window, cx);
        }
    }

    pub(super) fn run_palette_action(
        &mut self,
        action: PaletteAction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.close_command_palette(window, cx);
        match action {
            PaletteAction::NewChat => self.create_new_chat(window, cx),
            PaletteAction::OpenArena => self.set_mode(AppMode::Arena, window, cx),
            PaletteAction::OpenQuickAsk => self.open_quick_ask(window, cx),
            PaletteAction::OpenGlobalSearch => self.open_global_search(window, cx),
            PaletteAction::OpenKeyboardCheatSheet => {
                self.close_quick_ask_state(cx);
                self.state.keyboard_cheatsheet_open = true;
            }
            PaletteAction::OpenSettings(tab) => {
                self.state.settings_tab = tab;
                self.set_mode(AppMode::Settings, window, cx);
            }
            PaletteAction::ToggleSidebar => {
                self.state.sidebar_collapsed = !self.state.sidebar_collapsed;
                self.persist_preferences();
            }
            PaletteAction::TogglePerfChip => {
                let next = !self.state.show_perf_chip;
                self.set_show_perf_chip(next, window, cx);
            }
            PaletteAction::ToggleReducedMotion => {
                let next = !self.state.reduced_motion;
                self.set_reduced_motion(next, cx);
                self.state.push_notification(
                    shale_core::NotificationLevel::Info,
                    "Reduced Motion",
                    if next {
                        "Reduced Motion enabled"
                    } else {
                        "Reduced Motion disabled"
                    },
                );
            }
            PaletteAction::ToggleSendMode => {
                let next = match self.state.send_mode {
                    SendMode::EnterSends => SendMode::ModEnterSends,
                    SendMode::ModEnterSends => SendMode::EnterSends,
                };
                self.set_send_mode(next, cx);
                self.state.push_notification(
                    shale_core::NotificationLevel::Info,
                    "Send Shortcut",
                    match next {
                        SendMode::EnterSends => "Enter sends · Shift+Enter newline",
                        SendMode::ModEnterSends => "Cmd/Ctrl+Enter sends · Enter newline",
                    },
                );
            }
            PaletteAction::NewWindow => {
                self.open_new_window(None, cx);
            }
            PaletteAction::OpenInNewWindow(conversation_id) => {
                self.open_new_window(Some(conversation_id), cx);
            }
            PaletteAction::CompactBranch => self.compact_active_branch(cx),
            PaletteAction::RegenerateTitle => self.regenerate_active_title(cx),
            PaletteAction::ToggleContextBudget => self.toggle_context_budget_popover(cx),
            PaletteAction::ApplyTheme(tokens) => self.apply_named_theme(tokens, cx),
            PaletteAction::SelectConversation(conversation_id) => {
                self.close_quick_ask_state(cx);
                self.active_prompt_vars = None;
                self.state.mode = AppMode::Chat;
                self.state.pending_conversation_id = Some(conversation_id);
                self.emit_command(AppCommand::SelectConversation { conversation_id });
            }
            PaletteAction::SelectModel(provider, model_id) => {
                if self.state.quick_ask_open {
                    self.state.quick_ask.custom_model_selected = false;
                }
                self.state.select_model(provider, model_id);
                self.persist_preferences();
            }
            PaletteAction::SelectPreset(preset_id) => {
                if let Some(preset) = self
                    .state
                    .presets
                    .iter()
                    .find(|p| p.id == preset_id)
                    .cloned()
                {
                    self.apply_preset_and_sync(&preset, window, cx);
                    self.emit_command(AppCommand::SelectPreset { preset_id });
                }
            }
        }
        if !self.state.global_search_open && !self.state.quick_ask_open {
            self.focus_handle.focus(window, cx);
        }
        cx.notify();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    fn dummy_entry(group: &'static str, label: &str) -> PaletteEntry {
        PaletteEntry {
            group,
            icon: IconName::Search,
            label: label.into(),
            subtitle: None,
            shortcut: None,
            action: PaletteAction::NewChat,
        }
    }

    #[test]
    fn rank_and_group_never_splits_group_headers() {
        // Reproduces the exact "chat" query scenario where SUGGESTED has tier-0 & tier-1
        // and CONVERSATIONS has tier-0.
        let matched = vec![
            (0, dummy_entry("SUGGESTED", "New chat")),
            (1, dummy_entry("SUGGESTED", "Search conversations")),
            (0, dummy_entry("CONVERSATIONS", "Rust chat notes")),
            (3, dummy_entry("MODELS", "Claude Haiku")),
            (2, dummy_entry("SUGGESTED", "Open 4-Model Arena")),
        ];

        let ranked = rank_and_group_palette_matches(matched, false, 20);
        let mut seen = HashSet::new();
        let mut prev: Option<&str> = None;
        for entry in &ranked {
            if prev != Some(entry.group) {
                assert!(
                    seen.insert(entry.group),
                    "duplicate group header rendered for {}",
                    entry.group
                );
                prev = Some(entry.group);
            }
        }
        assert_eq!(ranked[0].group, "SUGGESTED");
        assert_eq!(ranked[0].label, "New chat");
        assert_eq!(ranked[1].group, "SUGGESTED");
        assert_eq!(ranked[1].label, "Search conversations");
        assert_eq!(ranked[2].group, "SUGGESTED");
        assert_eq!(ranked[3].group, "CONVERSATIONS");
        assert_eq!(ranked[4].group, "MODELS");
    }

    #[test]
    fn fuzzy_subsequence_requires_at_least_three_chars() {
        assert!(!is_fuzzy_subsequence("ab", "alpha beta"));
        assert!(is_fuzzy_subsequence("alp", "alpha beta"));
        assert!(is_fuzzy_subsequence("mcklph10", "mock-alpha-10"));

        let q2 = PaletteQuery::new("ab");
        assert!(palette_match_score("MODELS", "Alpha Beta", None, &[], &q2).is_none());

        let q3 = PaletteQuery::new("alb");
        assert_eq!(
            palette_match_score("MODELS", "Alpha Beta", None, &[], &q3),
            Some(3)
        );
    }
}
