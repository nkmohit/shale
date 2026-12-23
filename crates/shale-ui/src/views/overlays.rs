//! Modal overlays: Command Palette (`Cmd/Ctrl-K`), Global Search (`Cmd/Ctrl-Shift-F`), and Keyboard Cheat-Sheet (`Cmd/Ctrl-/`).

use std::collections::HashMap;

use gpui_kit::TestSupportExt as _;
use gpui_kit::base::FocusTrapElement as _;
use gpui_kit::component::input::Input;
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::tag::Tag;
use gpui_kit::component::{ActiveTheme as _, Icon, IconName, Sizable as _, h_flex, v_flex};
use gpui_kit::{
    App, Context, FocusHandle, FontWeight, InteractiveElement as _, IntoElement, MouseButton,
    MouseDownEvent, ParentElement as _, SharedString, Styled as _, Window, div, prelude::*, px,
};
use shale_core::{
    AppCommand, ProviderId, ProviderKind, Role, SearchHit, ShaleThemeTokens, ThemeAppearance,
};

use crate::state::{
    AppMode, ModelPickerTarget, SendMode, SettingsTab, relative_time_short, search_hit_has_code,
};
use crate::theme::{
    ShaleFocusRingExt as _, ShalePalette, builtin_all_themes, kbd_chip, platform_shortcut,
    popover_shadow, provider_dot, tabular_mono_features,
};
use crate::views::settings::settings_tab_icon;
use crate::views::{ShaleRootView, keyed_focus_handle};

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

/// Palette subtitle describing what a Settings section contains.
const fn settings_tab_palette_subtitle(tab: SettingsTab) -> &'static str {
    match tab {
        SettingsTab::General => "Send key, font size, density, and updates",
        SettingsTab::Providers => "API keys, endpoints, and local runtimes",
        SettingsTab::Mcp => "Tool servers and config import",
        SettingsTab::Appearance => "Themes, typography, and accessibility",
        SettingsTab::Presets => "Assistant personas and hotkey slots",
        SettingsTab::Prompts => "Prompt library and slash commands",
        SettingsTab::Keybindings => "Shortcut reference and global hotkey",
        SettingsTab::UsageCost => "Usage & Cost Analytics: per-model token breakdown & spend",
        SettingsTab::Data => "Import, export, and backups",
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
                        label,
                        subtitle: Some(subtitle.into()),
                        shortcut: None,
                        action: PaletteAction::OpenSettings(tab),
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

        // All built-in themes + any user-imported Zed themes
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
        if !self.state.command_palette_open {
            return;
        }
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

    pub(crate) fn move_global_search_selection(&mut self, delta: isize, cx: &mut Context<Self>) {
        let len = self.state.filtered_search_hits().len();
        if len == 0 {
            self.state.global_search_selected = 0;
            return;
        }
        let cur = self.state.global_search_selected.min(len - 1) as isize;
        let next = (cur + delta).rem_euclid(len as isize) as usize;
        self.state.global_search_selected = next;
        cx.notify();
    }

    pub(crate) fn open_selected_global_search_hit(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.state.global_search_open {
            return;
        }
        let hits = self.state.filtered_search_hits();
        if hits.is_empty() {
            return;
        }
        let idx = self.state.global_search_selected.min(hits.len() - 1);
        if let Some(hit) = hits.get(idx).cloned() {
            self.jump_to_search_hit(&hit, window, cx);
        }
    }

    pub(crate) fn jump_to_search_hit(
        &mut self,
        hit: &SearchHit,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let conv_id = hit.conversation_id;
        let msg_id = hit.message_id;
        self.state.global_search_open = false;
        self.state.mode = AppMode::Chat;
        self.active_prompt_vars = None;
        self.state.highlighted_message_id = Some(msg_id);
        self.state.pending_scroll_message_id = Some(msg_id);
        self.state.pending_conversation_id = Some(conv_id);
        self.emit_command(AppCommand::SelectConversation {
            conversation_id: conv_id,
        });
        if self
            .state
            .active_tree
            .as_ref()
            .is_some_and(|tree| tree.conversation().id == conv_id)
            && let Some(row_ix) = self.state.active_row_index(msg_id)
        {
            self.state.pending_scroll_message_id = None;
            self.scroller.update(cx, |s, cx| {
                s.scroll_to_item(row_ix, cx);
            });
        }
        self.restore_dialog_overlay_origin(window, cx);
        cx.notify();
    }

    pub(crate) fn render_command_palette(
        &self,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let p = ShalePalette::from_app(cx);
        let filtered = self.filtered_palette_entries(cx);
        let selected_idx = if filtered.is_empty() {
            0
        } else {
            self.state.command_palette_selected.min(filtered.len() - 1)
        };

        let mut list = v_flex().w_full().py(px(6.));
        let mut last_group: Option<&'static str> = None;

        if filtered.is_empty() {
            let no_match_feedback = self.state.command_palette_no_match_feedback
                && self.palette_input.read(cx).value().as_ref() == self.state.command_palette_query;
            list = list.child(if no_match_feedback {
                v_flex()
                    .id("palette-no-match-feedback")
                    .test_support()
                    .aria_label("No matching command to run")
                    .mx(px(14.))
                    .my(px(14.))
                    .px(px(14.))
                    .py(px(12.))
                    .gap(px(6.))
                    .rounded(px(8.))
                    .bg(p.warning_tint(0.12))
                    .border_1()
                    .border_color(p.warning.opacity(0.45))
                    .items_center()
                    .child(
                        h_flex()
                            .gap(px(6.))
                            .items_center()
                            .child(
                                Icon::new(IconName::TriangleAlert)
                                    .small()
                                    .text_color(p.warning),
                            )
                            .child(
                                div()
                                    .text_size(px(13.))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(p.warning_on_tint)
                                    .child("No matching command to run."),
                            ),
                    )
                    .child(
                        div()
                            .text_size(px(11.5))
                            .text_color(p.muted_foreground)
                            .child("Edit your search query or press Esc to close."),
                    )
            } else {
                v_flex()
                    .id("palette-empty-state")
                    .test_support()
                    .aria_label("No matching commands")
                    .py(px(28.))
                    .w_full()
                    .gap(px(4.))
                    .items_center()
                    .child(
                        div()
                            .text_size(px(13.))
                            .text_color(p.muted_foreground)
                            .child("No matching commands."),
                    )
                    .child(
                        div()
                            .text_size(px(11.5))
                            .text_color(p.tertiary)
                            .child("Try another keyword or press Esc to close."),
                    )
            });
        } else {
            let mut header_idx = 0usize;
            for (idx, entry) in filtered.into_iter().enumerate() {
                if last_group != Some(entry.group) {
                    last_group = Some(entry.group);
                    let group_header_id = header_idx;
                    header_idx += 1;
                    list = list.child(
                        div()
                            .id(SharedString::from(format!(
                                "palette-group-header-{group_header_id}"
                            )))
                            .test_support()
                            .aria_label(entry.group)
                            .px(px(14.))
                            .pt(if idx == 0 { px(4.) } else { px(10.) })
                            .pb(px(4.))
                            .text_size(px(11.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(p.tertiary)
                            .whitespace_nowrap()
                            .child(entry.group),
                    );
                }
                let is_selected = idx == selected_idx;
                let action = entry.action.clone();
                let row_label = entry.label.clone();
                list = list.child(
                    div()
                        .id(SharedString::from(format!("palette-row-{idx}")))
                        .test_support()
                        .aria_label(row_label)
                        .relative()
                        .cursor_pointer()
                        .h(px(36.))
                        .mx(px(6.))
                        .px(px(10.))
                        .rounded(px(6.))
                        .when(is_selected, |this| this.bg(p.elevated))
                        .hover(|s| s.bg(p.sidebar_hover))
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(px(10.))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.run_palette_action(action.clone(), window, cx);
                        }))
                        .when(is_selected, |this| {
                            this.child(
                                div()
                                    .absolute()
                                    .left_0()
                                    .top(px(8.))
                                    .w(px(3.))
                                    .h(px(20.))
                                    .rounded_full()
                                    .bg(p.primary),
                            )
                        })
                        .child(
                            h_flex()
                                .gap(px(9.))
                                .items_center()
                                .min_w_0()
                                .flex_1()
                                .child(Icon::new(entry.icon).small().text_color(if is_selected {
                                    p.primary
                                } else {
                                    p.muted_foreground
                                }))
                                .child(
                                    div()
                                        .text_size(px(13.))
                                        .font_weight(if is_selected {
                                            FontWeight::MEDIUM
                                        } else {
                                            FontWeight::NORMAL
                                        })
                                        .text_color(p.foreground)
                                        .truncate()
                                        .child(entry.label),
                                )
                                .when_some(entry.subtitle, |this, sub| {
                                    this.child(
                                        div()
                                            .text_size(px(11.5))
                                            .text_color(p.tertiary)
                                            .truncate()
                                            .child(sub),
                                    )
                                }),
                        )
                        .when_some(entry.shortcut, |this, sc| this.child(kbd_chip(sc, cx))),
                );
            }
        }

        div()
            .id("shale-command-palette")
            .test_support()
            .aria_label("Command palette")
            .absolute()
            .inset_0()
            .bg(p.overlay_backdrop())
            .flex()
            .justify_center()
            .items_start()
            .pt(px(96.))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, window, cx| {
                    this.close_command_palette(window, cx);
                    this.restore_dialog_overlay_origin(window, cx);
                    // Otherwise whatever is behind the backdrop takes the restored focus.
                    window.prevent_default();
                    cx.notify();
                }),
            )
            .child(
                v_flex()
                    .id("palette-modal-card")
                    .w_full()
                    .max_w(px(620.))
                    .mx(px(16.))
                    .rounded(px(12.))
                    .bg(p.popover)
                    .border_1()
                    .border_color(p.border)
                    .shadow(popover_shadow(p))
                    .overflow_hidden()
                    .on_mouse_down(MouseButton::Left, |_, _, cx| {
                        cx.stop_propagation();
                    })
                    .child(
                        h_flex()
                            .h(px(48.))
                            .px(px(14.))
                            .gap(px(10.))
                            .border_b_1()
                            .border_color(p.border_subtle)
                            .items_center()
                            .child(
                                Icon::new(IconName::Search)
                                    .small()
                                    .text_color(p.muted_foreground),
                            )
                            .child(
                                div().flex_1().min_w_0().child(
                                    Input::new(&self.palette_input)
                                        .id("palette-search-input")
                                        .appearance(false)
                                        .aria_label("Type a command or search"),
                                ),
                            )
                            .child(kbd_chip("Esc", cx)),
                    )
                    .child(
                        div().max_h(px(430.)).w_full().overflow_hidden().child(
                            v_flex()
                                .id("palette-results-scroll")
                                .max_h(px(430.))
                                .overflow_y_scrollbar()
                                .child(list),
                        ),
                    )
                    .child(
                        h_flex()
                            .h(px(32.))
                            .px(px(14.))
                            .bg(p.surface)
                            .border_t_1()
                            .border_color(p.border_subtle)
                            .items_center()
                            .justify_between()
                            .child(
                                h_flex()
                                    .gap(px(8.))
                                    .items_center()
                                    .child(kbd_chip("↑↓", cx))
                                    .child(
                                        div()
                                            .text_size(px(11.))
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(p.tertiary)
                                            .whitespace_nowrap()
                                            .child("navigate"),
                                    )
                                    .child(kbd_chip("↵", cx))
                                    .child(
                                        div()
                                            .text_size(px(11.))
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(p.tertiary)
                                            .whitespace_nowrap()
                                            .child("run"),
                                    )
                                    .child(kbd_chip("Esc", cx))
                                    .child(
                                        div()
                                            .text_size(px(11.))
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(p.tertiary)
                                            .whitespace_nowrap()
                                            .child("close"),
                                    ),
                            )
                            .child(
                                div()
                                    .text_size(px(11.))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(p.tertiary)
                                    .whitespace_nowrap()
                                    .child("Shale Command Palette"),
                            ),
                    )
                    .focus_trap("palette-modal-card", &self.dialog_overlay_focus),
            )
    }

    pub(crate) fn render_model_picker(
        &self,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let p = ShalePalette::from_app(cx);
        let mono = cx.theme().mono_font_family.clone();
        let target = self
            .state
            .model_picker_target
            .unwrap_or(ModelPickerTarget::ActiveChat);
        let query = self.model_picker_input.read(cx).value().to_string();
        let filtered = self.state.filtered_model_picker_options(&query);
        let selected_idx = if filtered.is_empty() {
            0
        } else {
            self.state.model_picker_selected.min(filtered.len() - 1)
        };

        let (current_pid, current_provider, current_model_id, heading) = match target {
            ModelPickerTarget::ActiveChat => (
                self.state.active_provider_id,
                self.state.active_provider,
                self.state.active_model_id.clone(),
                "Select Model".to_owned(),
            ),
            ModelPickerTarget::ArenaSlot(slot_idx) => {
                let current_targets = self.state.resolved_arena_targets();
                let (pid, kind, mid) = current_targets
                    .get(slot_idx)
                    .map(|t| (t.provider_id, t.provider_kind, t.model_id.clone()))
                    .unwrap_or_else(|| {
                        (
                            self.state.active_provider_id,
                            self.state.active_provider,
                            self.state.active_model_id.clone(),
                        )
                    });
                (
                    pid,
                    kind,
                    mid,
                    format!("Arena Slot {} · Model", slot_idx + 1),
                )
            }
        };

        let mut list = v_flex().w_full().py(px(6.));
        let mut last_group: Option<(Option<ProviderId>, ProviderKind, String)> = None;
        let mut group_idx = 0usize;

        if filtered.is_empty() {
            list = list.child(
                v_flex()
                    .id("model-picker-empty-state")
                    .test_support()
                    .aria_label("No matching models")
                    .py(px(28.))
                    .w_full()
                    .gap(px(4.))
                    .items_center()
                    .child(
                        div()
                            .text_size(px(13.))
                            .text_color(p.muted_foreground)
                            .child("No matching models."),
                    )
                    .child(
                        div()
                            .text_size(px(11.5))
                            .text_color(p.tertiary)
                            .child("Try another model name, provider, or status."),
                    ),
            );
        } else {
            for (idx, opt) in filtered.iter().enumerate() {
                let group_key = (opt.provider_id, opt.provider, opt.provider_label.clone());
                if last_group.as_ref() != Some(&group_key) {
                    let (badge_color, badge_text) = if opt.is_configured {
                        (p.success, p.success)
                    } else if opt.provider.is_local() {
                        (p.tertiary, p.tertiary)
                    } else {
                        (p.warning, p.warning_on_tint)
                    };
                    list = list.child(
                        h_flex()
                            .id(SharedString::from(format!(
                                "model-picker-group-{group_idx}"
                            )))
                            .test_support()
                            .aria_label(format!("{} · {}", opt.provider_label, opt.status_label))
                            .px(px(14.))
                            .pt(px(if group_idx == 0 { 4. } else { 10. }))
                            .pb(px(4.))
                            .items_center()
                            .justify_between()
                            .gap(px(8.))
                            .child(
                                h_flex()
                                    .gap(px(6.))
                                    .items_center()
                                    .child(provider_dot(opt.provider, cx))
                                    .child(
                                        div()
                                            .text_size(px(11.))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(p.muted_foreground)
                                            .child(opt.provider_label.to_uppercase()),
                                    ),
                            )
                            .child(
                                div()
                                    .px(px(6.))
                                    .py(px(1.))
                                    .rounded(px(4.))
                                    .bg(badge_color.opacity(0.12))
                                    .border_1()
                                    .border_color(badge_color.opacity(0.35))
                                    .text_size(px(10.))
                                    .font_weight(FontWeight::MEDIUM)
                                    .font_family(mono.clone())
                                    .text_color(badge_text)
                                    .whitespace_nowrap()
                                    .child(opt.status_label),
                            ),
                    );
                    last_group = Some(group_key);
                    group_idx += 1;
                }

                let is_highlighted = idx == selected_idx;
                let is_active = opt.provider == current_provider
                    && opt.model_id == current_model_id
                    && (opt.provider_id == current_pid || current_pid.is_none());
                let opt_cloned = opt.clone();
                let show_raw_id = opt.display_name != opt.model_id;

                list = list.child(
                    div()
                        .id(SharedString::from(format!("model-picker-option-{idx}")))
                        .test_support()
                        .aria_label(format!(
                            "{} · {} · {}",
                            opt.display_name, opt.provider_label, opt.status_label
                        ))
                        .cursor_pointer()
                        .h(px(36.))
                        .mx(px(8.))
                        .px(px(10.))
                        .rounded(px(6.))
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(px(8.))
                        .when(is_highlighted, |el| el.bg(p.sidebar_hover))
                        .hover(|s| s.bg(p.sidebar_hover))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.apply_model_picker_option(&opt_cloned, window, cx);
                        }))
                        .child(
                            h_flex()
                                .flex_1()
                                .min_w_0()
                                .gap(px(8.))
                                .items_center()
                                .child(
                                    div()
                                        .text_size(px(12.5))
                                        .font_weight(if is_active || is_highlighted {
                                            FontWeight::SEMIBOLD
                                        } else {
                                            FontWeight::MEDIUM
                                        })
                                        .text_color(if opt.is_configured {
                                            p.foreground
                                        } else {
                                            p.muted_foreground
                                        })
                                        .truncate()
                                        .child(opt.display_name.clone()),
                                )
                                .when(show_raw_id, |row| {
                                    row.child(
                                        div()
                                            .text_size(px(11.))
                                            .font_family(mono.clone())
                                            .font_features(tabular_mono_features())
                                            .text_color(p.tertiary)
                                            .truncate()
                                            .child(opt.model_id.clone()),
                                    )
                                }),
                        )
                        .child(h_flex().gap(px(6.)).items_center().flex_shrink_0().when(
                            is_active,
                            |row| {
                                row.child(Icon::new(IconName::Check).xsmall().text_color(p.primary))
                            },
                        )),
                );
            }
        }

        let count_label = crate::state::format_model_count(filtered.len());

        div()
            .id("model-picker-backdrop")
            .test_support()
            .aria_label(heading.clone())
            .absolute()
            .inset_0()
            .bg(p.overlay_backdrop())
            .flex()
            .justify_center()
            .items_start()
            .pt(px(72.))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, window, cx| {
                    this.close_model_picker(window, cx);
                    this.restore_dialog_overlay_origin(window, cx);
                    // Otherwise whatever is behind the backdrop takes the restored focus.
                    window.prevent_default();
                    cx.notify();
                }),
            )
            .child(
                v_flex()
                    .id("model-picker-popover")
                    .test_support()
                    .aria_label(heading.clone())
                    .w_full()
                    .max_w(px(540.))
                    .mx(px(16.))
                    .rounded(px(12.))
                    .bg(p.popover)
                    .border_1()
                    .border_color(p.border)
                    .shadow(popover_shadow(p))
                    .overflow_hidden()
                    .on_mouse_down(MouseButton::Left, |_, _, cx| {
                        cx.stop_propagation();
                    })
                    .child(
                        h_flex()
                            .h(px(34.))
                            .px(px(14.))
                            .border_b_1()
                            .border_color(p.border_subtle)
                            .bg(p.surface)
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .text_size(px(11.5))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(p.foreground)
                                    .child(heading),
                            )
                            .child(
                                div()
                                    .text_size(px(11.))
                                    .font_family(mono)
                                    .font_features(tabular_mono_features())
                                    .text_color(p.muted_foreground)
                                    .child(count_label),
                            ),
                    )
                    .child(
                        h_flex()
                            .h(px(44.))
                            .px(px(14.))
                            .gap(px(10.))
                            .border_b_1()
                            .border_color(p.border_subtle)
                            .items_center()
                            .child(
                                Icon::new(IconName::Search)
                                    .small()
                                    .text_color(p.muted_foreground),
                            )
                            .child(
                                div().flex_1().min_w_0().child(
                                    Input::new(&self.model_picker_input)
                                        .id("model-picker-search-input")
                                        .appearance(false)
                                        .aria_label("Filter models or providers"),
                                ),
                            )
                            .child(kbd_chip("Esc", cx)),
                    )
                    .child(
                        div().max_h(px(380.)).w_full().overflow_hidden().child(
                            v_flex()
                                .id("model-picker-results-scroll")
                                .max_h(px(380.))
                                .overflow_y_scrollbar()
                                .child(list),
                        ),
                    )
                    .child(
                        h_flex()
                            .h(px(32.))
                            .px(px(14.))
                            .border_t_1()
                            .border_color(p.border_subtle)
                            .bg(p.surface)
                            .items_center()
                            .justify_between()
                            .child(
                                h_flex()
                                    .gap(px(6.))
                                    .items_center()
                                    .child(kbd_chip("↑↓", cx))
                                    .child(
                                        div()
                                            .text_size(px(11.))
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(p.tertiary)
                                            .whitespace_nowrap()
                                            .child("navigate"),
                                    )
                                    .child(kbd_chip("↵", cx))
                                    .child(
                                        div()
                                            .text_size(px(11.))
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(p.tertiary)
                                            .whitespace_nowrap()
                                            .child("select"),
                                    )
                                    .child(kbd_chip("Esc", cx))
                                    .child(
                                        div()
                                            .text_size(px(11.))
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(p.tertiary)
                                            .whitespace_nowrap()
                                            .child("close"),
                                    ),
                            )
                            .child(
                                div()
                                    .text_size(px(11.))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(p.tertiary)
                                    .whitespace_nowrap()
                                    .child("Grouped by provider"),
                            ),
                    )
                    .focus_trap("model-picker-popover", &self.dialog_overlay_focus),
            )
    }

    pub(crate) fn render_global_search(
        &self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let p = ShalePalette::from_app(cx);
        let mono = cx.theme().mono_font_family.clone();
        let role_filter = self.state.global_search_role_filter;
        let has_code_only = self.state.global_search_has_code_only;
        let elapsed_ms = self.state.search_elapsed_ms;
        let search_query = self.state.search_query.clone();
        let hits = self.state.filtered_search_hits();
        let selected_hit = if hits.is_empty() {
            0
        } else {
            self.state.global_search_selected.min(hits.len() - 1)
        };

        let all_focus = keyed_focus_handle("focus-search-filter-all", window, cx);
        let user_focus = keyed_focus_handle("focus-search-filter-user", window, cx);
        let assistant_focus = keyed_focus_handle("focus-search-filter-assistant", window, cx);
        let code_focus = keyed_focus_handle("focus-search-filter-has-code", window, cx);
        // A pointer press toggles a filter without taking focus from the search input, so typing
        // and Enter (open the selected hit) keep working. Tab still reaches every pill.
        let keep_input_focus = |_: &MouseDownEvent, window: &mut Window, _: &mut App| {
            window.prevent_default();
        };

        let all_active = role_filter.is_none() && !has_code_only;
        let all_pill = div()
            .id("search-filter-all")
            .test_support()
            .track_focus(&all_focus)
            .tab_index(0)
            .tab_stop(true)
            .on_mouse_down(MouseButton::Left, keep_input_focus)
            .shale_focus_ring(p)
            .aria_label("Filter All")
            .cursor_pointer()
            .h(px(24.))
            .px(px(9.))
            .rounded_full()
            .border_1()
            .whitespace_nowrap()
            .flex_shrink_0()
            .when(all_active, |this| {
                this.bg(p.primary.opacity(0.14))
                    .border_color(p.primary.opacity(0.45))
                    .text_color(p.primary)
                    .font_weight(FontWeight::MEDIUM)
            })
            .when(!all_active, |this| {
                this.bg(p.elevated)
                    .border_color(p.border_subtle)
                    .text_color(p.muted_foreground)
                    .hover(|s| s.bg(p.sidebar_hover).text_color(p.foreground))
            })
            .flex()
            .items_center()
            .text_size(px(11.5))
            .on_click(cx.listener(|this, _, _, cx| {
                this.state.global_search_role_filter = None;
                this.state.global_search_has_code_only = false;
                this.state.global_search_selected = 0;
                cx.notify();
            }))
            .child("All");

        let role_pill = |id: &'static str,
                         label: &'static str,
                         target: Role,
                         focus: &FocusHandle,
                         cx: &mut Context<Self>| {
            let active = role_filter == Some(target);
            div()
                .id(id)
                .test_support()
                .track_focus(focus)
                .tab_index(0)
                .tab_stop(true)
                .on_mouse_down(MouseButton::Left, keep_input_focus)
                .shale_focus_ring(p)
                .aria_label(format!("Filter {label}"))
                .cursor_pointer()
                .h(px(24.))
                .px(px(9.))
                .rounded_full()
                .border_1()
                .whitespace_nowrap()
                .flex_shrink_0()
                .when(active, |this| {
                    this.bg(p.primary.opacity(0.14))
                        .border_color(p.primary.opacity(0.45))
                        .text_color(p.primary)
                        .font_weight(FontWeight::MEDIUM)
                })
                .when(!active, |this| {
                    this.bg(p.elevated)
                        .border_color(p.border_subtle)
                        .text_color(p.muted_foreground)
                        .hover(|s| s.bg(p.sidebar_hover).text_color(p.foreground))
                })
                .flex()
                .items_center()
                .text_size(px(11.5))
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.state.global_search_role_filter =
                        if this.state.global_search_role_filter == Some(target) {
                            None
                        } else {
                            Some(target)
                        };
                    this.state.global_search_selected = 0;
                    cx.notify();
                }))
                .child(label)
        };

        let code_pill = h_flex()
            .id("search-filter-has-code")
            .test_support()
            .track_focus(&code_focus)
            .tab_index(0)
            .tab_stop(true)
            .on_mouse_down(MouseButton::Left, keep_input_focus)
            .shale_focus_ring(p)
            .aria_label("Filter Has Code")
            .cursor_pointer()
            .h(px(24.))
            .px(px(9.))
            .gap(px(5.))
            .rounded_full()
            .border_1()
            .whitespace_nowrap()
            .flex_shrink_0()
            .when(has_code_only, |this| {
                this.bg(p.primary.opacity(0.14))
                    .border_color(p.primary.opacity(0.45))
                    .text_color(p.primary)
                    .font_weight(FontWeight::MEDIUM)
            })
            .when(!has_code_only, |this| {
                this.bg(p.elevated)
                    .border_color(p.border_subtle)
                    .text_color(p.muted_foreground)
                    .hover(|s| s.bg(p.sidebar_hover).text_color(p.foreground))
            })
            .items_center()
            .text_size(px(11.5))
            .on_click(cx.listener(|this, _, _, cx| {
                this.state.global_search_has_code_only = !this.state.global_search_has_code_only;
                this.state.global_search_selected = 0;
                cx.notify();
            }))
            .child(
                Icon::new(IconName::SquareTerminal)
                    .xsmall()
                    .text_color(if has_code_only {
                        p.primary
                    } else {
                        p.muted_foreground
                    }),
            )
            .child("Has Code");

        let mut results = v_flex().w_full().p(px(8.)).gap(px(6.));
        let incomplete_notice = self.state.search_incomplete_notice();
        if hits.is_empty() && incomplete_notice.is_some() {
            // The notice stands in for "No matching messages found.", which may be untrue.
        } else if hits.is_empty() {
            results = results.child(
                div()
                    .id("search-no-matches")
                    .test_support()
                    .py(px(32.))
                    .w_full()
                    .text_center()
                    .text_size(px(13.))
                    .text_color(p.muted_foreground)
                    .child("No matching messages found."),
            );
        } else {
            for (idx, hit) in hits.iter().enumerate() {
                let is_selected = idx == selected_hit;
                let hit_clone = hit.clone();
                let rel = relative_time_short(hit.created_at);
                let has_code = search_hit_has_code(hit, self.state.active_tree.as_ref());
                let role_label = match hit.role {
                    Role::User => "User",
                    Role::Assistant => "Assistant",
                    Role::System => "System",
                    Role::Tool => "Tool",
                };
                results = results.child(
                    v_flex()
                        .id(SharedString::from(format!("search-hit-{idx}")))
                        .test_support()
                        .aria_label(hit.conversation_title.clone())
                        .relative()
                        .cursor_pointer()
                        .pl(px(12.))
                        .pr(px(10.))
                        .py(px(10.))
                        .gap(px(5.))
                        .rounded(px(8.))
                        .bg(if is_selected { p.elevated } else { p.surface })
                        .border_1()
                        .border_color(if is_selected {
                            p.primary.opacity(0.45)
                        } else {
                            p.border_subtle
                        })
                        .hover(|s| s.bg(p.sidebar_hover).border_color(p.border))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.jump_to_search_hit(&hit_clone, window, cx);
                        }))
                        .when(is_selected, |this| {
                            this.child(
                                div()
                                    .absolute()
                                    .left(px(3.))
                                    .top(px(8.))
                                    .bottom(px(8.))
                                    .w(px(3.))
                                    .rounded_full()
                                    .bg(p.primary),
                            )
                        })
                        .child(
                            h_flex()
                                .items_center()
                                .justify_between()
                                .gap(px(8.))
                                .min_w_0()
                                .child(
                                    h_flex()
                                        .gap(px(6.))
                                        .items_center()
                                        .min_w_0()
                                        .child(
                                            div()
                                                .text_size(px(13.))
                                                .font_weight(FontWeight::SEMIBOLD)
                                                .text_color(p.foreground)
                                                .truncate()
                                                .child(hit.conversation_title.clone()),
                                        )
                                        .child(
                                            Tag::custom(p.elevated, p.muted_foreground, p.border)
                                                .outline()
                                                .small()
                                                .child(
                                                    div()
                                                        .text_size(px(11.))
                                                        .font_weight(FontWeight::MEDIUM)
                                                        .whitespace_nowrap()
                                                        .child(role_label),
                                                ),
                                        )
                                        .when(has_code, |this| {
                                            this.child(
                                                Tag::custom(
                                                    p.primary.opacity(0.12),
                                                    p.primary,
                                                    p.primary.opacity(0.32),
                                                )
                                                .outline()
                                                .small()
                                                .child(
                                                    div()
                                                        .text_size(px(11.))
                                                        .font_weight(FontWeight::MEDIUM)
                                                        .whitespace_nowrap()
                                                        .child("Code"),
                                                ),
                                            )
                                        }),
                                )
                                .child(
                                    div()
                                        .text_size(px(11.))
                                        .font_weight(FontWeight::MEDIUM)
                                        .font_family(mono.clone())
                                        .font_features(tabular_mono_features())
                                        .text_color(p.tertiary)
                                        .whitespace_nowrap()
                                        .flex_shrink_0()
                                        .child(rel),
                                ),
                        )
                        .child(render_highlighted_snippet(&hit.snippet, &search_query, p)),
                );
            }
        }

        let hits_count_label = format!("{} hits · {elapsed_ms}ms", hits.len());

        div()
            .id("shale-global-search")
            .test_support()
            .aria_label("Global search")
            .absolute()
            .inset_0()
            .bg(p.overlay_backdrop())
            .flex()
            .justify_center()
            .items_start()
            .pt(px(88.))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, window, cx| {
                    this.state.global_search_open = false;
                    this.restore_dialog_overlay_origin(window, cx);
                    // Otherwise whatever is behind the backdrop takes the restored focus.
                    window.prevent_default();
                    cx.notify();
                }),
            )
            .child(
                v_flex()
                    .id("global-search-card")
                    .w_full()
                    .max_w(px(740.))
                    .mx(px(16.))
                    .rounded(px(12.))
                    .bg(p.popover)
                    .border_1()
                    .border_color(p.border)
                    .shadow(popover_shadow(p))
                    .overflow_hidden()
                    .on_mouse_down(MouseButton::Left, |_, _, cx| {
                        cx.stop_propagation();
                    })
                    .child(
                        h_flex()
                            .h(px(48.))
                            .px(px(14.))
                            .gap(px(10.))
                            .border_b_1()
                            .border_color(p.border_subtle)
                            .items_center()
                            .child(Icon::new(IconName::Search).small().text_color(p.primary))
                            .child(
                                div().flex_1().min_w_0().child(
                                    Input::new(&self.global_search_input)
                                        .id("global-search-input")
                                        .appearance(false)
                                        .aria_label("Search all conversations"),
                                ),
                            )
                            .child(
                                div()
                                    .id("global-search-count")
                                    .test_support()
                                    .aria_label(hits_count_label.clone())
                                    .text_size(px(11.))
                                    .font_weight(FontWeight::MEDIUM)
                                    .font_family(mono)
                                    .font_features(tabular_mono_features())
                                    .text_color(p.tertiary)
                                    .whitespace_nowrap()
                                    .flex_shrink_0()
                                    .child(hits_count_label),
                            )
                            .child(kbd_chip("Esc", cx)),
                    )
                    .child(
                        h_flex()
                            .px(px(14.))
                            .py(px(8.))
                            .gap(px(6.))
                            .border_b_1()
                            .border_color(p.border_subtle)
                            .items_center()
                            .flex_wrap()
                            .child(all_pill)
                            .child(role_pill(
                                "search-filter-user",
                                "User",
                                Role::User,
                                &user_focus,
                                cx,
                            ))
                            .child(role_pill(
                                "search-filter-assistant",
                                "Assistant",
                                Role::Assistant,
                                &assistant_focus,
                                cx,
                            ))
                            .child(code_pill),
                    )
                    .children(incomplete_notice.map(|notice| {
                        div()
                            .id("search-incomplete-notice")
                            .test_support()
                            .aria_label(notice.clone())
                            .px(px(14.))
                            .py(px(8.))
                            .text_size(px(12.))
                            .text_color(p.muted_foreground)
                            .child(notice)
                    }))
                    .child(
                        div().max_h(px(400.)).w_full().overflow_hidden().child(
                            v_flex()
                                .id("global-search-scroll")
                                .max_h(px(400.))
                                .overflow_y_scrollbar()
                                .child(results),
                        ),
                    )
                    .child(
                        h_flex()
                            .h(px(32.))
                            .px(px(14.))
                            .bg(p.surface)
                            .border_t_1()
                            .border_color(p.border_subtle)
                            .items_center()
                            .justify_between()
                            .child(
                                h_flex()
                                    .gap(px(8.))
                                    .items_center()
                                    .child(kbd_chip("↑↓", cx))
                                    .child(
                                        div()
                                            .text_size(px(11.))
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(p.tertiary)
                                            .whitespace_nowrap()
                                            .child("navigate"),
                                    )
                                    .child(kbd_chip("↵", cx))
                                    .child(
                                        div()
                                            .text_size(px(11.))
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(p.tertiary)
                                            .whitespace_nowrap()
                                            .child("jump to message"),
                                    )
                                    .child(kbd_chip("Esc", cx))
                                    .child(
                                        div()
                                            .text_size(px(11.))
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(p.tertiary)
                                            .whitespace_nowrap()
                                            .child("close"),
                                    ),
                            )
                            .child(
                                div()
                                    .text_size(px(11.))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(p.tertiary)
                                    .whitespace_nowrap()
                                    .child("Full-text search"),
                            ),
                    )
                    .focus_trap("global-search-card", &self.dialog_overlay_focus),
            )
    }

    /// Renders the 2-column Keyboard Cheat-Sheet modal (`Cmd/Ctrl-/`) reflecting active `SendMode`.
    pub(crate) fn render_keyboard_cheatsheet(
        &self,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let p = ShalePalette::from_app(cx);
        let (send_key, newline_key) = match self.state.send_mode {
            SendMode::EnterSends => ("↵", "⇧↵"),
            SendMode::ModEnterSends => (platform_shortcut("⌘↵", "Ctrl+↵"), "↵"),
        };

        let render_group =
            |title: &'static str, rows: &[(&'static str, &'static str)], cx: &Context<Self>| {
                let mut col = v_flex().gap(px(6.)).child(
                    div()
                        .text_size(px(11.))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(p.tertiary)
                        .whitespace_nowrap()
                        .child(title),
                );
                for &(label, key) in rows {
                    col = col.child(
                        h_flex()
                            .h(px(26.))
                            .items_center()
                            .justify_between()
                            .gap(px(10.))
                            .child(
                                div()
                                    .text_size(px(12.5))
                                    .text_color(p.foreground)
                                    .truncate()
                                    .child(label),
                            )
                            .child(kbd_chip(key, cx)),
                    );
                }
                col
            };

        let nav_rows = [
            ("Command Palette", platform_shortcut("⌘K", "Ctrl+K")),
            ("Find in Chat", platform_shortcut("⌘F", "Ctrl+F")),
            ("Toggle Sidebar", platform_shortcut("⌘B", "Ctrl+B")),
            ("Toggle Inspector", platform_shortcut("⌘I", "Ctrl+I")),
            ("Settings", platform_shortcut("⌘,", "Ctrl+,")),
            ("Keyboard Shortcuts", platform_shortcut("⌘/", "Ctrl+/")),
        ];
        let composer_rows = [
            ("Send Prompt", send_key),
            ("Insert Newline", newline_key),
            ("Slash Commands", "/"),
            ("Stop Generation", platform_shortcut("⌘.", "Ctrl+.")),
            ("New Chat", platform_shortcut("⌘N", "Ctrl+N")),
        ];
        let arena_rows = [
            ("Edit & Branch", platform_shortcut("⌘E", "Ctrl+E")),
            (
                "Compact & Summarize Branch",
                platform_shortcut("⌘⇧M", "Ctrl+Shift+M"),
            ),
            ("Regenerate Title", platform_shortcut("⌘⇧R", "Ctrl+Shift+R")),
            (
                "Context Budget Breakdown",
                platform_shortcut("⌘⇧B", "Ctrl+Shift+B"),
            ),
            ("4-Model Arena", platform_shortcut("⌘⇧A", "Ctrl+Shift+A")),
            (
                "Quick Ask Spotlight",
                platform_shortcut("⌘⇧Space", "Ctrl+Shift+Space"),
            ),
            ("Switch Preset 1–9", platform_shortcut("⌘1–9", "Ctrl+1–9")),
        ];
        let view_rows = [
            ("Toggle Theme", platform_shortcut("⌘⇧T", "Ctrl+Shift+T")),
            ("Zoom In", platform_shortcut("⌘+", "Ctrl++")),
            ("Zoom Out", platform_shortcut("⌘-", "Ctrl+-")),
            ("Reset Font Size", platform_shortcut("⌘0", "Ctrl+0")),
            (
                "New Workspace Window",
                platform_shortcut("⌘⇧N", "Ctrl+Shift+N"),
            ),
            ("Cycle Workspace Regions", "F6 / ⇧F6"),
            ("Performance Chip", platform_shortcut("⌘⇧P", "Ctrl+Shift+P")),
            ("Dismiss Overlay / Cancel Edit", "Esc"),
        ];
        let tool_approval_rows = [
            ("Approve Tool Call", platform_shortcut("⌘↵", "Ctrl+↵")),
            ("Deny Tool Call", platform_shortcut("⌘⌫", "Ctrl+Bksp")),
        ];

        div()
            .id("shale-keyboard-cheatsheet")
            .test_support()
            .aria_label("Keyboard shortcuts")
            .absolute()
            .inset_0()
            .bg(p.overlay_backdrop())
            .flex()
            .justify_center()
            .items_start()
            .pt(px(88.))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, window, cx| {
                    this.close_keyboard_cheatsheet(window, cx);
                    // Otherwise whatever is behind the backdrop takes the restored focus.
                    window.prevent_default();
                }),
            )
            .child(
                v_flex()
                    .id("cheatsheet-modal-card")
                    .w_full()
                    .max_w(px(680.))
                    .mx(px(16.))
                    .rounded(px(12.))
                    .bg(p.popover)
                    .border_1()
                    .border_color(p.border)
                    .shadow(popover_shadow(p))
                    .overflow_hidden()
                    .on_mouse_down(MouseButton::Left, |_, _, cx| {
                        cx.stop_propagation();
                    })
                    .child(
                        h_flex()
                            .h(px(46.))
                            .px(px(16.))
                            .border_b_1()
                            .border_color(p.border_subtle)
                            .items_center()
                            .justify_between()
                            .child(
                                h_flex()
                                    .gap(px(8.))
                                    .items_center()
                                    .child(
                                        Icon::new(IconName::Info)
                                            .small()
                                            .text_color(p.primary),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(14.))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(p.foreground)
                                            .child("Keyboard Shortcuts"),
                                    ),
                            )
                            .child(kbd_chip("Esc", cx)),
                    )
                    .child(
                        h_flex()
                            .p(px(18.))
                            .gap(px(24.))
                            .items_start()
                            .child(
                                v_flex()
                                    .flex_1()
                                    .min_w_0()
                                    .gap(px(16.))
                                    .child(render_group("NAVIGATION", &nav_rows, cx))
                                    .child(render_group("COMPOSER", &composer_rows, cx)),
                            )
                            .child(
                                v_flex()
                                    .flex_1()
                                    .min_w_0()
                                    .gap(px(16.))
                                    .child(render_group("BRANCHING & ARENA", &arena_rows, cx))
                                    .child(render_group("APPEARANCE & ZOOM", &view_rows, cx))
                                    .child(render_group("TOOL APPROVAL", &tool_approval_rows, cx)),
                            ),
                    )
                    .child(
                        h_flex()
                            .h(px(32.))
                            .px(px(16.))
                            .bg(p.surface)
                            .border_t_1()
                            .border_color(p.border_subtle)
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .text_size(px(11.))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(p.tertiary)
                                    .child(match self.state.send_mode {
                                        SendMode::EnterSends => {
                                            "Send mode: Enter sends (change in Settings → General)"
                                        }
                                        SendMode::ModEnterSends => {
                                            "Send mode: Cmd/Ctrl+Enter sends (change in Settings → General)"
                                        }
                                    }),
                            )
                            .child(kbd_chip(platform_shortcut("⌘/", "Ctrl+/"), cx)),
                    )
                    .focus_trap("cheatsheet-modal-card", &self.dialog_overlay_focus),
            )
    }

    fn run_palette_action(
        &mut self,
        action: PaletteAction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.close_command_palette(window, cx);
        match action {
            PaletteAction::NewChat => {
                // Focuses the composer, which is where a new chat continues.
                self.create_new_chat(window, cx);
                self.dialog_overlay_origin = None;
                return;
            }
            PaletteAction::OpenArena => self.set_mode(AppMode::Arena, window, cx),
            PaletteAction::OpenQuickAsk => self.open_quick_ask(window, cx),
            PaletteAction::OpenGlobalSearch => self.open_global_search(window, cx),
            PaletteAction::OpenKeyboardCheatSheet => self.open_keyboard_cheatsheet(window, cx),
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
        // An overlay opened by the action keeps the origin and returns to it when it closes.
        // Opening Quick Ask consumes the origin, and restoring then focuses its input.
        if !self.is_dialog_overlay_open() {
            self.restore_dialog_overlay_origin(window, cx);
        }
        cx.notify();
    }
}

/// Parses a search snippet into `(text, is_highlighted)` segments.
///
/// Handles `<mark>...</mark>` tags emitted by full-text search without ever leaking raw tags,
/// and falls back to case-insensitive `query` matching when no `<mark>` markers are present.
#[must_use]
pub fn parse_highlighted_snippet(snippet: &str, query: &str) -> Vec<(String, bool)> {
    let cleaned = snippet.replace('\n', " ");

    if cleaned.contains("<mark>") || cleaned.contains("</mark>") {
        let mut segments = Vec::new();
        let mut rest = cleaned.as_str();
        while let Some(open_idx) = rest.find("<mark>") {
            let before = &rest[..open_idx];
            if !before.is_empty() {
                let stripped = before.replace("</mark>", "");
                if !stripped.is_empty() {
                    segments.push((stripped, false));
                }
            }
            let after_open = &rest[open_idx + "<mark>".len()..];
            if let Some(close_idx) = after_open.find("</mark>") {
                let marked = &after_open[..close_idx];
                if !marked.is_empty() {
                    segments.push((marked.to_owned(), true));
                }
                rest = &after_open[close_idx + "</mark>".len()..];
            } else {
                let tail = after_open.replace("<mark>", "");
                if !tail.is_empty() {
                    segments.push((tail, true));
                }
                rest = "";
                break;
            }
        }
        if !rest.is_empty() {
            let stripped = rest.replace("</mark>", "").replace("<mark>", "");
            if !stripped.is_empty() {
                segments.push((stripped, false));
            }
        }
        return segments;
    }

    let needle = query.trim();
    if needle.is_empty() {
        return vec![(cleaned, false)];
    }

    let lower_text = cleaned.to_lowercase();
    let lower_needle = needle.to_lowercase();
    if lower_needle.is_empty()
        || !lower_text.contains(&lower_needle)
        || lower_text.len() != cleaned.len()
    {
        return vec![(cleaned, false)];
    }

    let mut segments = Vec::new();
    let mut cursor = 0usize;
    let needle_len = lower_needle.len();
    while let Some(rel_pos) = lower_text.get(cursor..).and_then(|s| s.find(&lower_needle)) {
        let start = cursor + rel_pos;
        let end = start + needle_len;
        let Some(matched) = cleaned.get(start..end) else {
            break;
        };
        if start > cursor
            && let Some(before) = cleaned.get(cursor..start)
        {
            segments.push((before.to_owned(), false));
        }
        segments.push((matched.to_owned(), true));
        cursor = end;
    }
    if let Some(tail) = cleaned.get(cursor..)
        && !tail.is_empty()
    {
        segments.push((tail.to_owned(), false));
    }
    segments
}

/// Renders a search hit snippet with styled Indigo-bordered highlight spans (never raw `<mark>` tags).
fn render_highlighted_snippet(snippet: &str, query: &str, p: ShalePalette) -> impl IntoElement {
    let segments = parse_highlighted_snippet(snippet, query);

    let mut row = h_flex()
        .flex_wrap()
        .items_center()
        .text_size(px(12.))
        .line_height(px(18.))
        .text_color(p.muted_foreground);

    for (seg, is_match) in segments {
        if is_match {
            row = row.child(
                div()
                    .px(px(3.))
                    .rounded(px(3.))
                    .bg(p.primary.opacity(0.20))
                    .border_1()
                    .border_color(p.primary.opacity(0.45))
                    .text_color(p.foreground)
                    .font_weight(FontWeight::SEMIBOLD)
                    .whitespace_nowrap()
                    .child(seg),
            );
        } else {
            row = row.child(div().child(seg));
        }
    }
    row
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
