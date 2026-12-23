//! Modal overlays: Command Palette (`Cmd/Ctrl-K`), Global Search (`Cmd/Ctrl-Shift-F`), and Keyboard Cheat-Sheet (`Cmd/Ctrl-/`).

use std::rc::Rc;
use std::sync::Arc;

use gpui_kit::TestSupportExt as _;
use gpui_kit::base::FocusTrapElement as _;
use gpui_kit::component::input::Input;
use gpui_kit::component::scroll::{ScrollableElement as _, Scrollbar};
use gpui_kit::component::tag::Tag;
use gpui_kit::component::{
    ActiveTheme as _, Icon, IconName, Sizable as _, h_flex, v_flex, v_virtual_list,
};
use gpui_kit::{
    App, Context, FocusHandle, FontWeight, InteractiveElement as _, IntoElement, MouseButton,
    MouseDownEvent, ParentElement as _, Pixels, SharedString, Size, Styled as _, Window, div,
    prelude::*, px, size,
};
use shale_core::{
    AppCommand, ProviderId, ProviderKind, Role, SNIPPET_CLOSE, SNIPPET_OPEN, SearchHit,
    ShaleThemeTokens, ThemeAppearance, Thumb,
};

use crate::actions::{
    About, ActionBuilder, ApprovePendingTool, AttachFile, BringAllToFront, CompactActiveBranch,
    CopyActiveArtifact, CycleArtifactViewMode, CyclePaneNext, CyclePanePrev, DenyPendingTool,
    EditAndBranch, FocusSearch, Hide, HideOthers, Minimize, NewChat, NewWindow,
    NextArtifactVersion, NextDiffHunk, OpenDocumentation, OpenGlobalSearch, OpenSettings, PasteRaw,
    PrevArtifactVersion, PrevDiffHunk, Quit, RegenerateConversationTitle, SHORTCUTS,
    ShortcutSection, ShowAll, StopGeneration, ToggleArenaMode, ToggleArtifactPane,
    ToggleContextBudget, ToggleDictation, ToggleInspector, ToggleKeyboardCheatSheet,
    TogglePerfChip, ToggleQuickAsk, ToggleSidebar, ToggleSystemPromptEditor, ToggleTheme, ZoomIn,
    ZoomOut, ZoomReset, ZoomWindow, build, needs_explicit_choice, platform_keystroke_label,
    shortcut_label,
};
use crate::model_picker::{ModelPickerMatches, ModelPickerRow};
use crate::state::{
    AppMode, ModelPickerOption, ModelPickerTarget, SendMode, SettingsTab, ShaleUiState,
    relative_time_short, search_hit_has_code,
};
use crate::theme::{
    ShaleFocusRingExt as _, ShalePalette, builtin_all_themes, kbd_chip, popover_shadow,
    provider_dot, tabular_mono_features,
};
use crate::views::a11y::{AccessRole, AccessibleElementExt as _};
use crate::views::approval_keys::ApprovalKeyGuard;
use crate::views::settings::settings_tab_icon;
use crate::views::{ShaleRootView, approval_args, keyed_focus_handle};

#[derive(Clone)]
pub(crate) struct PaletteEntry {
    pub(crate) group: &'static str,
    pub(crate) icon: IconName,
    pub(crate) label: String,
    pub(crate) subtitle: Option<String>,
    pub(crate) shortcut: Option<String>,
    /// Never preselected: Return runs this entry only after the user has moved to it.
    pub(crate) needs_explicit_choice: bool,
    pub(crate) action: PaletteAction,
}

#[derive(Clone)]
pub(crate) enum PaletteAction {
    /// Runs a GPUI action through the same handler as its keyboard shortcut.
    Dispatch(ActionBuilder),
    /// Moves focus to the next or previous region, counted from the one focused before the palette.
    CyclePaneFocus {
        forward: bool,
    },
    NewChat,
    OpenArena,
    OpenQuickAsk,
    OpenGlobalSearch,
    OpenKeyboardCheatSheet,
    OpenNotificationHistory,
    OpenSettings(SettingsTab),
    ToggleSidebar,
    TogglePerfChip,
    ToggleReducedMotion,
    ToggleSendMode,
    NewWindow,
    OpenInNewWindow(shale_core::ConversationId),
    ToggleDictation,
    ToggleReadAloud,
    CompactBranch,
    RegenerateTitle,
    ToggleContextBudget,
    UnloadActiveModel,
    RateLastReply(Thumb),
    ApplyTheme(ShaleThemeTokens),
    MatchSystemTheme,
    SelectConversation(shale_core::ConversationId),
    SelectModel(
        Option<shale_core::ProviderId>,
        shale_core::ProviderKind,
        String,
    ),
    SelectPreset(shale_core::PresetId),
}

impl PaletteAction {
    /// Whether both entries do the same thing, so that a selection can follow its entry when the
    /// list changes around it.
    fn same_target(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Dispatch(a), Self::Dispatch(b)) => a().name() == b().name(),
            (Self::CyclePaneFocus { forward: a }, Self::CyclePaneFocus { forward: b }) => a == b,
            (Self::OpenSettings(a), Self::OpenSettings(b)) => a == b,
            (Self::OpenInNewWindow(a), Self::OpenInNewWindow(b))
            | (Self::SelectConversation(a), Self::SelectConversation(b)) => a == b,
            (Self::ApplyTheme(a), Self::ApplyTheme(b)) => a == b,
            (Self::SelectModel(a_card, a_kind, a_id), Self::SelectModel(b_card, b_kind, b_id)) => {
                a_card == b_card && a_kind == b_kind && a_id == b_id
            }
            (Self::SelectPreset(a), Self::SelectPreset(b)) => a == b,
            // The remaining variants carry no data.
            _ => std::mem::discriminant(self) == std::mem::discriminant(other),
        }
    }

    /// What this entry does to the first pending tool call, or `None` if it does not decide one.
    fn tool_call_verb(&self) -> Option<&'static str> {
        let Self::Dispatch(build) = self else {
            return None;
        };
        let action = build();
        let action = action.as_any();
        if action.is::<ApprovePendingTool>() {
            Some("Approve")
        } else if action.is::<DenyPendingTool>() {
            Some("Deny")
        } else {
            None
        }
    }
}

/// A fixed Command Palette entry.
struct PaletteCommand {
    group: &'static str,
    icon: IconName,
    label: &'static str,
    subtitle: Option<&'static str>,
    /// The GPUI action this entry stands for, used for its shortcut badge.
    gpui_action: Option<ActionBuilder>,
    action: PaletteAction,
}

/// Fixed entries in display order. With an empty query, only the first few are shown.
static PALETTE_COMMANDS: &[PaletteCommand] = &[
    PaletteCommand {
        group: "SUGGESTED",
        icon: IconName::Plus,
        label: "New chat",
        subtitle: Some("Start a fresh branched conversation"),
        gpui_action: Some(build::<NewChat>),
        action: PaletteAction::NewChat,
    },
    PaletteCommand {
        group: "SUGGESTED",
        icon: IconName::LayoutDashboard,
        label: "Open 4-Model Arena",
        subtitle: Some("Compare Claude, GPT, Gemini, and Ollama side-by-side"),
        gpui_action: Some(build::<ToggleArenaMode>),
        action: PaletteAction::OpenArena,
    },
    PaletteCommand {
        group: "SUGGESTED",
        icon: IconName::Search,
        label: "Search conversations",
        subtitle: Some("Instant full-text search across all chats"),
        gpui_action: Some(build::<OpenGlobalSearch>),
        action: PaletteAction::OpenGlobalSearch,
    },
    PaletteCommand {
        group: "ACTIONS",
        icon: IconName::SquareTerminal,
        label: "Open Quick Ask",
        subtitle: Some("Spotlight floating prompt"),
        gpui_action: Some(build::<ToggleQuickAsk>),
        action: PaletteAction::OpenQuickAsk,
    },
    PaletteCommand {
        group: "ACTIONS",
        icon: IconName::Info,
        label: "Keyboard Shortcuts",
        subtitle: Some("Show two-column shortcut reference"),
        gpui_action: Some(build::<ToggleKeyboardCheatSheet>),
        action: PaletteAction::OpenKeyboardCheatSheet,
    },
    PaletteCommand {
        group: "ACTIONS",
        icon: IconName::PanelLeft,
        label: "Toggle Sidebar",
        subtitle: None,
        gpui_action: Some(build::<ToggleSidebar>),
        action: PaletteAction::ToggleSidebar,
    },
    PaletteCommand {
        group: "ACTIONS",
        icon: IconName::Cpu,
        label: "Toggle Performance Chip",
        subtitle: Some("Show or hide live memory and frame rate in title bar"),
        gpui_action: Some(build::<TogglePerfChip>),
        action: PaletteAction::TogglePerfChip,
    },
    PaletteCommand {
        group: "ACTIONS",
        icon: IconName::Plus,
        label: "New Workspace Window",
        subtitle: Some("Open an independent Shale window sharing the same engine"),
        gpui_action: Some(build::<NewWindow>),
        action: PaletteAction::NewWindow,
    },
    PaletteCommand {
        group: "ACTIONS",
        icon: IconName::Eye,
        label: "Toggle Reduced Motion",
        subtitle: Some("Disable streaming fade, sparkline animation, and panel springs"),
        gpui_action: None,
        action: PaletteAction::ToggleReducedMotion,
    },
    PaletteCommand {
        group: "ACTIONS",
        icon: IconName::SquareTerminal,
        label: "Toggle Send-Key Mode",
        subtitle: Some("Switch between Enter sends and Cmd/Ctrl+Enter sends"),
        gpui_action: None,
        action: PaletteAction::ToggleSendMode,
    },
    PaletteCommand {
        group: "ACTIONS",
        icon: IconName::Bot,
        label: "Start or Stop Dictation",
        subtitle: Some("Speak into the composer draft; nothing is sent automatically"),
        gpui_action: Some(build::<ToggleDictation>),
        action: PaletteAction::ToggleDictation,
    },
    PaletteCommand {
        group: "ACTIONS",
        icon: IconName::Bot,
        label: "Read Last Response Aloud",
        subtitle: Some("Listen to the latest response with the configured voice"),
        gpui_action: None,
        action: PaletteAction::ToggleReadAloud,
    },
    PaletteCommand {
        group: "ACTIONS",
        icon: IconName::Undo2,
        label: "Compact & Summarize Branch",
        subtitle: Some("Summarize active branch into a clean continuation branch"),
        gpui_action: Some(build::<CompactActiveBranch>),
        action: PaletteAction::CompactBranch,
    },
    PaletteCommand {
        group: "ACTIONS",
        icon: IconName::RefreshCw,
        label: "Regenerate Title",
        subtitle: Some("Generate a concise semantic title for this conversation"),
        gpui_action: Some(build::<RegenerateConversationTitle>),
        action: PaletteAction::RegenerateTitle,
    },
    PaletteCommand {
        group: "ACTIONS",
        icon: IconName::Info,
        label: "Toggle Context Budget Breakdown",
        subtitle: Some("Inspect system, history, attachment, and draft token usage"),
        gpui_action: Some(build::<ToggleContextBudget>),
        action: PaletteAction::ToggleContextBudget,
    },
    PaletteCommand {
        group: "ACTIONS",
        icon: IconName::Settings,
        label: "Open Settings",
        subtitle: Some("Providers, MCP, appearance, presets, and data"),
        gpui_action: Some(build::<OpenSettings>),
        action: PaletteAction::Dispatch(build::<OpenSettings>),
    },
    PaletteCommand {
        group: "ACTIONS",
        icon: IconName::Search,
        label: "Find in Chat",
        subtitle: Some("Search the messages of this conversation"),
        gpui_action: Some(build::<FocusSearch>),
        action: PaletteAction::Dispatch(build::<FocusSearch>),
    },
    PaletteCommand {
        group: "ACTIONS",
        icon: IconName::PanelRight,
        label: "Toggle Inspector",
        subtitle: Some("Parameters, usage, MCP, and branch map"),
        gpui_action: Some(build::<ToggleInspector>),
        action: PaletteAction::Dispatch(build::<ToggleInspector>),
    },
    PaletteCommand {
        group: "ACTIONS",
        icon: IconName::FileText,
        label: "Toggle Artifact Pane",
        subtitle: Some("Show or hide generated code and documents"),
        gpui_action: Some(build::<ToggleArtifactPane>),
        action: PaletteAction::Dispatch(build::<ToggleArtifactPane>),
    },
    PaletteCommand {
        group: "ACTIONS",
        icon: IconName::Eye,
        label: "Cycle Artifact View",
        subtitle: Some("Code, diff, or preview"),
        gpui_action: Some(build::<CycleArtifactViewMode>),
        action: PaletteAction::Dispatch(build::<CycleArtifactViewMode>),
    },
    PaletteCommand {
        group: "ACTIONS",
        icon: IconName::ChevronLeft,
        label: "Previous Artifact Version",
        subtitle: None,
        gpui_action: Some(build::<PrevArtifactVersion>),
        action: PaletteAction::Dispatch(build::<PrevArtifactVersion>),
    },
    PaletteCommand {
        group: "ACTIONS",
        icon: IconName::ChevronRight,
        label: "Next Artifact Version",
        subtitle: None,
        gpui_action: Some(build::<NextArtifactVersion>),
        action: PaletteAction::Dispatch(build::<NextArtifactVersion>),
    },
    PaletteCommand {
        group: "ACTIONS",
        icon: IconName::ChevronUp,
        label: "Previous Diff Hunk",
        subtitle: None,
        gpui_action: Some(build::<PrevDiffHunk>),
        action: PaletteAction::Dispatch(build::<PrevDiffHunk>),
    },
    PaletteCommand {
        group: "ACTIONS",
        icon: IconName::ChevronDown,
        label: "Next Diff Hunk",
        subtitle: None,
        gpui_action: Some(build::<NextDiffHunk>),
        action: PaletteAction::Dispatch(build::<NextDiffHunk>),
    },
    PaletteCommand {
        group: "ACTIONS",
        icon: IconName::Copy,
        label: "Copy Artifact",
        subtitle: Some("Copy the selected revision to the clipboard"),
        gpui_action: Some(build::<CopyActiveArtifact>),
        action: PaletteAction::Dispatch(build::<CopyActiveArtifact>),
    },
    PaletteCommand {
        group: "ACTIONS",
        icon: IconName::Bot,
        label: "Toggle System Prompt Editor",
        subtitle: Some("Edit the system prompt of this conversation"),
        gpui_action: Some(build::<ToggleSystemPromptEditor>),
        action: PaletteAction::Dispatch(build::<ToggleSystemPromptEditor>),
    },
    PaletteCommand {
        group: "ACTIONS",
        icon: IconName::Plus,
        label: "Attach File",
        subtitle: Some("Add files to the message"),
        gpui_action: Some(build::<AttachFile>),
        action: PaletteAction::Dispatch(build::<AttachFile>),
    },
    PaletteCommand {
        group: "ACTIONS",
        icon: IconName::FileText,
        label: "Paste Raw Text",
        subtitle: Some("Paste into the composer without creating a snippet"),
        gpui_action: Some(build::<PasteRaw>),
        action: PaletteAction::Dispatch(build::<PasteRaw>),
    },
    PaletteCommand {
        group: "ACTIONS",
        icon: IconName::Undo2,
        label: "Edit & Branch",
        subtitle: Some("Edit your latest message in a new branch"),
        gpui_action: Some(build::<EditAndBranch>),
        action: PaletteAction::Dispatch(build::<EditAndBranch>),
    },
    PaletteCommand {
        group: "ACTIONS",
        icon: IconName::CircleX,
        label: "Stop Generation",
        subtitle: Some("Cancel the active response"),
        gpui_action: Some(build::<StopGeneration>),
        action: PaletteAction::Dispatch(build::<StopGeneration>),
    },
    PaletteCommand {
        group: "ACTIONS",
        icon: IconName::Check,
        label: "Approve Tool Call",
        subtitle: Some("Approve the first pending tool call"),
        gpui_action: Some(build::<ApprovePendingTool>),
        action: PaletteAction::Dispatch(build::<ApprovePendingTool>),
    },
    PaletteCommand {
        group: "ACTIONS",
        icon: IconName::Close,
        label: "Deny Tool Call",
        subtitle: Some("Deny the first pending tool call"),
        gpui_action: Some(build::<DenyPendingTool>),
        action: PaletteAction::Dispatch(build::<DenyPendingTool>),
    },
    PaletteCommand {
        group: "ACTIONS",
        icon: IconName::Palette,
        label: "Toggle Theme",
        subtitle: Some("Switch between dark and light"),
        gpui_action: Some(build::<ToggleTheme>),
        action: PaletteAction::Dispatch(build::<ToggleTheme>),
    },
    PaletteCommand {
        group: "ACTIONS",
        icon: IconName::Bell,
        label: "Recent Notifications",
        subtitle: Some("Review messages and errors after their toasts are gone"),
        gpui_action: None,
        action: PaletteAction::OpenNotificationHistory,
    },
    PaletteCommand {
        group: "ACTIONS",
        icon: IconName::Plus,
        label: "Zoom In",
        subtitle: Some("Increase the interface font size"),
        gpui_action: Some(build::<ZoomIn>),
        action: PaletteAction::Dispatch(build::<ZoomIn>),
    },
    PaletteCommand {
        group: "ACTIONS",
        icon: IconName::Minus,
        label: "Zoom Out",
        subtitle: Some("Decrease the interface font size"),
        gpui_action: Some(build::<ZoomOut>),
        action: PaletteAction::Dispatch(build::<ZoomOut>),
    },
    PaletteCommand {
        group: "ACTIONS",
        icon: IconName::RefreshCw,
        label: "Reset Zoom",
        subtitle: Some("Restore the default interface font size"),
        gpui_action: Some(build::<ZoomReset>),
        action: PaletteAction::Dispatch(build::<ZoomReset>),
    },
    PaletteCommand {
        group: "ACTIONS",
        icon: IconName::PanelLeft,
        label: "Focus Next Workspace Region",
        subtitle: None,
        gpui_action: Some(build::<CyclePaneNext>),
        action: PaletteAction::CyclePaneFocus { forward: true },
    },
    PaletteCommand {
        group: "ACTIONS",
        icon: IconName::PanelLeft,
        label: "Focus Previous Workspace Region",
        subtitle: None,
        gpui_action: Some(build::<CyclePanePrev>),
        action: PaletteAction::CyclePaneFocus { forward: false },
    },
    PaletteCommand {
        group: "ACTIONS",
        icon: IconName::ExternalLink,
        label: "Export Conversation",
        subtitle: Some("Save as Markdown or JSON from Settings → Data"),
        gpui_action: None,
        action: PaletteAction::OpenSettings(SettingsTab::Data),
    },
    PaletteCommand {
        group: "ACTIONS",
        icon: IconName::Info,
        label: "About Shale",
        subtitle: Some("Show the version"),
        gpui_action: Some(build::<About>),
        action: PaletteAction::Dispatch(build::<About>),
    },
    PaletteCommand {
        group: "ACTIONS",
        icon: IconName::EyeOff,
        label: "Hide Shale",
        subtitle: None,
        gpui_action: Some(build::<Hide>),
        action: PaletteAction::Dispatch(build::<Hide>),
    },
    PaletteCommand {
        group: "ACTIONS",
        icon: IconName::EyeOff,
        label: "Hide Others",
        subtitle: Some("Hide all other apps"),
        gpui_action: Some(build::<HideOthers>),
        action: PaletteAction::Dispatch(build::<HideOthers>),
    },
    PaletteCommand {
        group: "ACTIONS",
        icon: IconName::Eye,
        label: "Show All Apps",
        subtitle: Some("Show hidden apps again"),
        gpui_action: Some(build::<ShowAll>),
        action: PaletteAction::Dispatch(build::<ShowAll>),
    },
    PaletteCommand {
        group: "ACTIONS",
        icon: IconName::CircleX,
        label: "Quit Shale",
        subtitle: None,
        gpui_action: Some(build::<Quit>),
        action: PaletteAction::Dispatch(build::<Quit>),
    },
    PaletteCommand {
        group: "ACTIONS",
        icon: IconName::Minus,
        label: "Minimize Window",
        subtitle: None,
        gpui_action: Some(build::<Minimize>),
        action: PaletteAction::Dispatch(build::<Minimize>),
    },
    PaletteCommand {
        group: "ACTIONS",
        icon: IconName::Maximize,
        label: "Zoom Window",
        subtitle: Some("Resize the window to fit the screen, or restore it"),
        gpui_action: Some(build::<ZoomWindow>),
        action: PaletteAction::Dispatch(build::<ZoomWindow>),
    },
    PaletteCommand {
        group: "ACTIONS",
        icon: IconName::ExternalLink,
        label: "Bring All to Front",
        subtitle: Some("Raise every Shale window"),
        gpui_action: Some(build::<BringAllToFront>),
        action: PaletteAction::Dispatch(build::<BringAllToFront>),
    },
    PaletteCommand {
        group: "ACTIONS",
        icon: IconName::BookOpen,
        label: "Shale Documentation",
        subtitle: Some("Open the documentation in the browser"),
        gpui_action: Some(build::<OpenDocumentation>),
        action: PaletteAction::Dispatch(build::<OpenDocumentation>),
    },
    PaletteCommand {
        group: "ACTIONS",
        icon: IconName::ThumbsUp,
        label: "Rate Last Reply: Good",
        subtitle: Some("Thumbs up or down; run it again to take the rating back"),
        gpui_action: None,
        action: PaletteAction::RateLastReply(Thumb::Up),
    },
    PaletteCommand {
        group: "ACTIONS",
        icon: IconName::ThumbsDown,
        label: "Rate Last Reply: Bad",
        subtitle: Some("Thumbs up or down; run it again to take the rating back"),
        gpui_action: None,
        action: PaletteAction::RateLastReply(Thumb::Down),
    },
];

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

/// Label, subtitle, and search text of one model in the Command Palette.
pub(crate) struct PaletteModelRow {
    provider_id: Option<ProviderId>,
    provider_kind: ProviderKind,
    model_id: String,
    label: String,
    subtitle: String,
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
                label,
                subtitle,
            }
        })
        .collect()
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

/// Height of the palette's result list when the window has room for it.
const PALETTE_LIST_MAX_HEIGHT: f32 = 430.;
/// Distance between the top of the window and the palette card.
const PALETTE_TOP_OFFSET: f32 = 96.;
const PALETTE_SEARCH_HEIGHT: f32 = 48.;
const PALETTE_FOOTER_HEIGHT: f32 = 32.;
/// Space kept below the card, including the card's own borders.
const PALETTE_BOTTOM_GAP: f32 = 16.;

/// Height limit of the result list that keeps the whole card inside the window. Rows below the
/// window's edge could be selected but not seen.
fn palette_list_max_height(viewport_height: Pixels) -> Pixels {
    let around_the_list =
        PALETTE_TOP_OFFSET + PALETTE_SEARCH_HEIGHT + PALETTE_FOOTER_HEIGHT + PALETTE_BOTTOM_GAP;
    (viewport_height - px(around_the_list)).clamp(px(0.), px(PALETTE_LIST_MAX_HEIGHT))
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
    fn palette_tool_call(&self) -> Option<&shale_core::ToolCallRecord> {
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
        if action.is::<ApprovePendingTool>() || action.is::<DenyPendingTool>() {
            // `has_active_pending_approval` is always false while the palette covers the card.
            in_chat && self.palette_tool_call().is_some()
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
        {
            // These act on the chat composer and thread, which must be there to receive them.
            in_chat
        } else if action.is::<EditAndBranch>() {
            in_chat && self.state.active_message_count() > 0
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
                            .or_else(|| command.subtitle.map(str::to_owned)),
                        shortcut: match command.action {
                            // The user can change this one.
                            PaletteAction::OpenQuickAsk => {
                                Some(self.state.quick_ask_shortcut_label())
                            }
                            _ => command
                                .gpui_action
                                .and_then(|build| shortcut_label(build().as_ref())),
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
                        label,
                        subtitle: Some(subtitle.into()),
                        shortcut: None,
                        needs_explicit_choice: false,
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
                        needs_explicit_choice: false,
                        action: PaletteAction::OpenInNewWindow(active_id),
                    },
                ));
            }
        }

        if self.state.active_model_host() == shale_core::ModelHost::Ollama {
            let label = "Unload Model";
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
                        subtitle: Some(subtitle),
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
                        label,
                        subtitle: Some(preset.description.clone()),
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
                            label,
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

    /// Index of the highlighted entry, which is the one Return runs.
    ///
    /// The list can change while the palette is open, for example when a tool call starts waiting
    /// for approval. An entry the user moved to therefore stays selected wherever it ends up, and
    /// nothing takes its place if it goes away, as the approve and deny entries do when their call
    /// ends. Before the user moves, the best match is selected, skipping entries that need an explicit
    /// choice.
    fn selected_palette_index(&self, entries: &[PaletteEntry]) -> Option<usize> {
        let Some(chosen) = &self.palette_choice else {
            return entries
                .iter()
                .position(|entry| !entry.needs_explicit_choice);
        };
        // Check the last known index first, because two rows can share a target.
        let last = self.state.command_palette_selected;
        if entries
            .get(last)
            .is_some_and(|entry| entry.action.same_target(chosen))
        {
            return Some(last);
        }
        entries
            .iter()
            .position(|entry| entry.action.same_target(chosen))
    }

    /// Names the tool call that `action` would approve or deny. The tool comes first, because a long
    /// subtitle is cut off at the end.
    fn tool_call_subtitle(&self, action: &PaletteAction) -> Option<String> {
        let verb = action.tool_call_verb()?;
        let tool_call = self.palette_tool_call()?;
        Some(format!(
            "{verb} {} from {}",
            approval_args::visible_label(&tool_call.tool_name),
            approval_args::visible_label(&tool_call.server_id),
        ))
    }

    pub(crate) fn move_palette_selection(&mut self, delta: isize, cx: &mut Context<Self>) {
        let entries = self.filtered_palette_entries(cx);
        let len = entries.len();
        if len == 0 {
            self.reset_palette_selection();
            return;
        }
        let next = match self.selected_palette_index(&entries) {
            Some(current) => (current as isize + delta).rem_euclid(len as isize) as usize,
            None if delta < 0 => len - 1,
            None => 0,
        };
        self.state.command_palette_selected = next;
        self.palette_choice = entries.get(next).map(|entry| entry.action.clone());
        self.palette_scrolled_to = None;
        cx.notify();
    }

    /// Returns to the default selection, as if the user had not moved yet.
    pub(crate) fn reset_palette_selection(&mut self) {
        self.state.command_palette_selected = 0;
        self.palette_choice = None;
        self.palette_scrolled_to = None;
    }

    /// Scrolls the result list so that the selected row is visible, or to the top when nothing is
    /// selected. Only acts when the selection or the height of the list has changed since the last
    /// frame, so that the user can still scroll away from the selection.
    fn reveal_palette_selection(&mut self, selected_child: Option<usize>, list_height: Pixels) {
        let target = (selected_child, list_height);
        if self.palette_scrolled_to != Some(target) {
            self.palette_scrolled_to = Some(target);
            self.palette_scroll_handle
                .scroll_to_item(selected_child.unwrap_or(0));
        }
    }

    /// Whether the selected row was completely inside the result list in the last frame.
    fn selected_palette_row_is_visible(&self) -> bool {
        let Some((Some(selected_child), _)) = self.palette_scrolled_to else {
            return false;
        };
        let list = self.palette_scroll_handle.bounds();
        // `bounds_for_item` does not include the scroll position.
        let scrolled_by = self.palette_scroll_handle.offset().y;
        let rounding = px(0.5);
        self.palette_scroll_handle
            .bounds_for_item(selected_child)
            .is_some_and(|row| {
                row.top() + scrolled_by >= list.top() - rounding
                    && row.bottom() + scrolled_by <= list.bottom() + rounding
            })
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
            if let Some(palette_input) = &self.palette_input {
                self.state.command_palette_query = palette_input.read(cx).value().to_string();
            }
            self.state.command_palette_no_match_feedback = true;
            cx.notify();
            return;
        }
        self.state.command_palette_no_match_feedback = false;
        if let Some(entry) = self
            .selected_palette_index(&entries)
            .and_then(|idx| entries.get(idx))
        {
            if entry.needs_explicit_choice {
                // A key that is held down did not choose anything, for example after the press that
                // only scrolled the row into view.
                if ApprovalKeyGuard::current(cx).press_is_held() {
                    return;
                }
                // The user can scroll away from the selected row. Bring it back first, so that Enter
                // only runs what is on screen.
                if !self.selected_palette_row_is_visible() {
                    self.palette_scrolled_to = None;
                    // One press can arrive here twice, as a key event and as `PressEnter` from the
                    // search field.
                    ApprovalKeyGuard::update(cx, ApprovalKeyGuard::use_up_press);
                    cx.notify();
                    return;
                }
            }
            ApprovalKeyGuard::update(cx, ApprovalKeyGuard::ignore_enter_until_release);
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
            // The composer gets the focus, and a held key would send the draft it shows.
            ApprovalKeyGuard::update(cx, ApprovalKeyGuard::ignore_enter_until_release);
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
        self.state.highlighted_message_id = Some(msg_id);
        self.state.pending_scroll_message_id = Some(msg_id);
        self.discard_dictation_when_leaving_chat(Some(conv_id));
        self.state.pending_create_request_id = None;
        // Rows exist only for the active branch, but search also returns messages on inactive
        // ones. When the conversation is not loaded yet, `ConversationLoaded` settles this.
        let loaded_tree = self
            .state
            .active_tree
            .as_ref()
            .filter(|tree| tree.conversation().id == conv_id);
        let known_message = loaded_tree.is_some_and(|tree| tree.get(msg_id).is_some());
        let active_row = loaded_tree.and_then(|_| self.state.active_row_index(msg_id));
        self.state.pending_scroll_may_switch_branch = active_row.is_none();
        if known_message && active_row.is_none() {
            self.emit_command(AppCommand::RevealMessage {
                conversation_id: conv_id,
                message_id: msg_id,
            });
        } else {
            self.emit_command(AppCommand::SelectConversation {
                conversation_id: conv_id,
            });
        }
        // The scroll target stays pending so that the reload keeps the highlight and position.
        if let Some(row_ix) = active_row {
            self.scroller.update(cx, |s, cx| {
                s.scroll_to_item(row_ix, cx);
            });
        }
        self.dialog_overlay_origin = None;
        self.focus_composer(window, cx);
        cx.notify();
    }

    pub(crate) fn render_command_palette(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let p = ShalePalette::from_app(cx);
        let filtered = self.filtered_palette_entries(cx);
        let selected_idx = self.selected_palette_index(&filtered);
        let list_max_height = palette_list_max_height(window.viewport_size().height);

        // The rows are direct children of the scrolled element, because `ScrollHandle` can only
        // scroll to those. A plain block keeps their height where a flex column would shrink them.
        let mut list = div()
            .id("palette-results-scroll")
            .role(AccessRole::ListBox)
            .aria_label("Commands")
            .test_support()
            .w_full()
            .max_h(list_max_height)
            .py(px(6.))
            .overflow_y_scroll()
            .track_scroll(&self.palette_scroll_handle);
        let mut child_count = 0usize;
        let mut selected_child = None;
        let mut last_group: Option<&'static str> = None;

        if filtered.is_empty() {
            let no_match_feedback = self.state.command_palette_no_match_feedback
                && self.palette_input().read(cx).value().as_ref()
                    == self.state.command_palette_query;
            list = list.child(if no_match_feedback {
                v_flex()
                    .id("palette-no-match-feedback")
                    .test_support()
                    .a11y_static_text("No matching command to run")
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
                    .a11y_static_text("No matching commands")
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
                            .a11y_static_text(entry.group)
                            .px(px(14.))
                            .pt(if idx == 0 { px(4.) } else { px(10.) })
                            .pb(px(4.))
                            .text_size(px(11.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(p.tertiary)
                            .whitespace_nowrap()
                            .child(entry.group),
                    );
                    child_count += 1;
                }
                let is_selected = selected_idx == Some(idx);
                if is_selected {
                    // The first row brings the group header above it into view as well.
                    selected_child = Some(if idx == 0 { 0 } else { child_count });
                }
                child_count += 1;
                let decides_tool_call = entry.action.tool_call_verb().is_some();
                let action = entry.action.clone();
                let row_label = entry.label.clone();
                list = list.child(
                    div()
                        .id(SharedString::from(format!("palette-row-{idx}")))
                        .role(AccessRole::ListBoxOption)
                        .aria_selected(is_selected)
                        .when(is_selected, |this| this.aria_active_descendant())
                        .test_support()
                        .aria_label(row_label)
                        .when_some(
                            entry.subtitle.clone().filter(|_| decides_tool_call),
                            |this, subtitle| this.aria_description(subtitle),
                        )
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
                                        // A long tool name must not squeeze out "Approve".
                                        .when(decides_tool_call, |this| this.flex_shrink_0())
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
        self.reveal_palette_selection(selected_child, list_max_height);

        div()
            .id("shale-command-palette")
            .test_support()
            .absolute()
            .inset_0()
            .bg(p.overlay_backdrop())
            .flex()
            .justify_center()
            .items_start()
            .pt(px(PALETTE_TOP_OFFSET))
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
                    .role(AccessRole::Dialog)
                    .aria_label("Command palette")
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
                            .h(px(PALETTE_SEARCH_HEIGHT))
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
                                    Input::new(self.palette_input())
                                        .id("palette-search-input")
                                        .appearance(false)
                                        .aria_label("Type a command or search"),
                                ),
                            )
                            .child(kbd_chip("Esc", cx)),
                    )
                    .child(
                        div()
                            .relative()
                            .w_full()
                            .overflow_hidden()
                            .child(list)
                            .vertical_scrollbar(&self.palette_scroll_handle),
                    )
                    .child(
                        h_flex()
                            .h(px(PALETTE_FOOTER_HEIGHT))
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

    /// Returns the height of every row of `matches` and their sum, computed once per result.
    fn model_picker_row_sizes(
        &mut self,
        matches: &Arc<ModelPickerMatches>,
    ) -> (Rc<Vec<Size<Pixels>>>, Pixels) {
        if let Some(cached) = &self.model_picker_row_sizes
            && Arc::ptr_eq(&cached.matches, matches)
        {
            return (Rc::clone(&cached.sizes), cached.total_height);
        }
        let mut total_height = px(0.);
        let sizes = Rc::new(
            matches
                .rows()
                .iter()
                .map(|&row| {
                    let height = model_picker_row_height(row);
                    total_height += height;
                    size(px(0.), height)
                })
                .collect::<Vec<_>>(),
        );
        self.model_picker_row_sizes = Some(ModelPickerRowSizes {
            matches: Arc::clone(matches),
            sizes: Rc::clone(&sizes),
            total_height,
        });
        (sizes, total_height)
    }

    pub(crate) fn render_model_picker(
        &mut self,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let p = ShalePalette::from_app(cx);
        let mono = cx.theme().mono_font_family.clone();
        let target = self
            .state
            .model_picker_target
            .unwrap_or(ModelPickerTarget::ActiveChat);
        let matches = self.model_picker_matches(cx);

        let (current_pid, current_provider, current_model_id, heading) = match target {
            ModelPickerTarget::ActiveChat => {
                let model = self.state.composer_model();
                (
                    model.provider_id,
                    model.provider,
                    model.model_id,
                    "Select Model".to_owned(),
                )
            }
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

        let results = if matches.is_empty() {
            v_flex()
                .id("model-picker-empty-state")
                .test_support()
                .a11y_static_text("No matching models")
                .py(px(34.))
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
                )
                .into_any_element()
        } else {
            let (row_sizes, rows_height) = self.model_picker_row_sizes(&matches);
            let shown = Arc::clone(&matches);
            let rows = v_virtual_list(
                cx.entity(),
                "model-picker-results-scroll",
                row_sizes,
                move |this, range, window, cx| {
                    let selected = this
                        .state
                        .model_picker_selected
                        .min(shown.len().saturating_sub(1));
                    shown.rows()[range]
                        .iter()
                        .filter_map(|&row| {
                            let opt = shown.option_in(row)?;
                            Some(match row {
                                ModelPickerRow::Group { group, .. } => {
                                    render_model_picker_group(group, opt, cx).into_any_element()
                                }
                                ModelPickerRow::Option { position, .. } => {
                                    if position == selected {
                                        this.note_model_picker_mark_drawn(window, cx);
                                    }
                                    let is_active = opt.provider == current_provider
                                        && opt.model_id == current_model_id
                                        && (opt.provider_id == current_pid
                                            || current_pid.is_none()
                                            || (opt.provider_id.is_none()
                                                && current_pid == Some(ProviderId::UNRESOLVED)));
                                    render_model_picker_option(
                                        &shown,
                                        position,
                                        opt,
                                        position == selected,
                                        is_active,
                                        cx,
                                    )
                                    .into_any_element()
                                }
                            })
                        })
                        .collect()
                },
            )
            .track_scroll(&self.model_picker_scroll)
            .py(px(MODEL_PICKER_LIST_PADDING));
            div()
                .id("model-picker-results")
                .test_support()
                .role(gpui_kit::Role::ListBox)
                .aria_label("Models")
                .relative()
                .w_full()
                .h((rows_height + px(2. * MODEL_PICKER_LIST_PADDING))
                    .min(px(MODEL_PICKER_LIST_MAX_HEIGHT)))
                .overflow_hidden()
                .child(rows)
                .child(
                    div().absolute().inset_0().child(
                        Scrollbar::vertical(&self.model_picker_scroll)
                            .id("model-picker-scrollbar")
                            .viewport_from_layout(),
                    ),
                )
                .into_any_element()
        };

        let count_label = crate::state::format_model_count(matches.len());

        div()
            .id("model-picker-backdrop")
            .test_support()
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
                    .role(AccessRole::Dialog)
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
                                    Input::new(self.model_picker_input())
                                        .id("model-picker-search-input")
                                        .appearance(false)
                                        .aria_label("Filter models or providers"),
                                ),
                            )
                            .child(kbd_chip("Esc", cx)),
                    )
                    .child(results)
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
            .a11y_toggle_button(all_active)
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
                    .text_color(p.primary_on_tint)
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
                .a11y_toggle_button(active)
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
                        .text_color(p.primary_on_tint)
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
            .a11y_toggle_button(has_code_only)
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
                    .text_color(p.primary_on_tint)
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

        let mut results = v_flex()
            .id("global-search-results")
            .role(AccessRole::ListBox)
            .aria_label("Search results")
            .w_full()
            .p(px(8.))
            .gap(px(6.));
        let incomplete_notice = self.state.search_incomplete_notice();
        if hits.is_empty() && incomplete_notice.is_some() {
            // The notice stands in for "No matching messages found.", which may be untrue.
        } else if hits.is_empty() {
            results = results.child(
                div()
                    .id("search-no-matches")
                    .test_support()
                    .a11y_static_text("No matching messages found.")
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
                let snippet_text: String = parse_highlighted_snippet(&hit.snippet, &search_query)
                    .into_iter()
                    .map(|(text, _)| text)
                    .collect();
                let hit_description = format!("{role_label}: {snippet_text}");
                results = results.child(
                    v_flex()
                        .id(SharedString::from(format!("search-hit-{idx}")))
                        .role(AccessRole::ListBoxOption)
                        .aria_description(hit_description)
                        .aria_selected(is_selected)
                        .when(is_selected, |this| this.aria_active_descendant())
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
                    .role(AccessRole::Dialog)
                    .aria_label("Global search")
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
                                    Input::new(self.global_search_input())
                                        .id("global-search-input")
                                        .appearance(false)
                                        .aria_label("Search all conversations"),
                                ),
                            )
                            .child(
                                div()
                                    .id("global-search-count")
                                    .test_support()
                                    .a11y_static_text(hits_count_label.clone())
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
                            .a11y_static_text(notice.clone())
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
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let p = ShalePalette::from_app(cx);
        let render_section = |section: ShortcutSection, cx: &Context<Self>| {
            let rows = shortcut_reference_rows(section, &self.state);
            if rows.is_empty() {
                return None;
            }
            let mut col = v_flex().gap(px(6.)).child(
                div()
                    .text_size(px(11.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(p.tertiary)
                    .whitespace_nowrap()
                    .child(section.title().to_uppercase()),
            );
            for (label, keys) in rows {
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
                        .child(kbd_chip(keys, cx)),
                );
            }
            Some(col)
        };
        // Keep the card inside the window: 88px above it, 78px of header and footer, 24px below.
        let viewport_height: f32 = window.viewport_size().height.into();
        let body_max_height = px((viewport_height - 190.).max(120.));

        div()
            .id("shale-keyboard-cheatsheet")
            .test_support()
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
                    .role(AccessRole::Dialog)
                    .aria_label("Keyboard shortcuts")
                    .test_support()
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
                        div()
                            .max_h(body_max_height)
                            .w_full()
                            .overflow_hidden()
                            .child(
                                v_flex()
                                    .id("cheatsheet-scroll")
                                    .max_h(body_max_height)
                                    .overflow_y_scrollbar()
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
                                                    .children(render_section(
                                                        ShortcutSection::Navigation,
                                                        cx,
                                                    ))
                                                    .children(render_section(
                                                        ShortcutSection::Appearance,
                                                        cx,
                                                    ))
                                                    .children(render_section(
                                                        ShortcutSection::MacApp,
                                                        cx,
                                                    )),
                                            )
                                            .child(
                                                v_flex()
                                                    .flex_1()
                                                    .min_w_0()
                                                    .gap(px(16.))
                                                    .children(render_section(
                                                        ShortcutSection::Composer,
                                                        cx,
                                                    ))
                                                    .children(render_section(
                                                        ShortcutSection::ToolApproval,
                                                        cx,
                                                    ))
                                                    .children(render_section(
                                                        ShortcutSection::Conversation,
                                                        cx,
                                                    ))
                                                    .children(render_section(
                                                        ShortcutSection::Artifacts,
                                                        cx,
                                                    )),
                                            ),
                                    ),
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
                            .children(
                                shortcut_label(&ToggleKeyboardCheatSheet)
                                    .map(|keys| kbd_chip(keys, cx)),
                            ),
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
        // The row can be older than the latest event, so the call it names may have been decided.
        if action.tool_call_verb().is_some() && self.palette_tool_call().is_none() {
            cx.notify();
            return;
        }
        self.close_command_palette(window, cx);
        let opens_chat = matches!(action, PaletteAction::SelectConversation(_));
        match action {
            PaletteAction::Dispatch(build) => {
                let action = build();
                // The user chose this entry by name, so it acts even with a draft in the composer,
                // where the handlers of the shortcuts leave their key to the draft. The check above
                // made sure that the first pending call is the one that the entry named.
                if action.as_any().is::<ApprovePendingTool>() {
                    self.restore_dialog_overlay_origin(window, cx);
                    self.approve_first_pending_tool_call(cx);
                    return;
                }
                if action.as_any().is::<DenyPendingTool>() {
                    self.restore_dialog_overlay_origin(window, cx);
                    self.deny_first_pending_tool_call(cx);
                    return;
                }
                // Raw paste only acts on a focused composer, so the focus stays there.
                if action.as_any().is::<PasteRaw>() {
                    self.composer_input
                        .update(cx, |input, cx| input.focus(window, cx));
                    window.dispatch_action(action, cx);
                    self.dialog_overlay_origin = None;
                } else {
                    // GPUI notes the focus now, so the action starts from the root, but it runs
                    // after the focus went back. An action that moves the focus therefore wins.
                    self.focus_handle.focus(window, cx);
                    window.dispatch_action(action, cx);
                    self.restore_dialog_overlay_origin(window, cx);
                }
                cx.notify();
                return;
            }
            PaletteAction::CyclePaneFocus { forward } => {
                if let Some((_, previous)) = self.dialog_overlay_origin.take() {
                    previous.focus(window, cx);
                }
                self.cycle_pane_focus(forward, window, cx);
                return;
            }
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
            PaletteAction::OpenNotificationHistory => self.open_notification_history(window, cx),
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
            PaletteAction::ToggleDictation => self.toggle_dictation(window, cx),
            PaletteAction::ToggleReadAloud => self.toggle_read_last_response(cx),
            PaletteAction::CompactBranch => self.compact_active_branch(window, cx),
            PaletteAction::RegenerateTitle => self.regenerate_active_title(window, cx),
            PaletteAction::ToggleContextBudget => self.toggle_context_budget_popover(cx),
            PaletteAction::RateLastReply(thumb) => {
                self.rate_last_reply(thumb, window, cx);
                if self.is_rating_note_focused(window, cx) {
                    // The note field has just taken the focus and must keep it.
                    return;
                }
            }
            PaletteAction::UnloadActiveModel => {
                if let Ok(provider_id) = self.chat_request_provider(cx) {
                    self.emit_command(AppCommand::UnloadLocalModels {
                        provider_id,
                        provider: self.state.active_provider,
                        model_id: Some(self.state.active_model_id.clone()),
                    });
                }
            }
            PaletteAction::ApplyTheme(tokens) => self.apply_named_theme(tokens, cx),
            PaletteAction::MatchSystemTheme => self.set_theme_follows_system(true, cx),
            PaletteAction::SelectConversation(conversation_id) => {
                self.close_quick_ask_state(cx);
                self.state.mode = AppMode::Chat;
                self.discard_dictation_when_leaving_chat(Some(conversation_id));
                self.state.pending_create_request_id = None;
                self.emit_navigation(AppCommand::SelectConversation { conversation_id });
            }
            PaletteAction::SelectModel(provider_id, provider, model_id) => {
                if !self.refuse_choice_while_loading(cx) {
                    if self.state.quick_ask_open {
                        self.state.quick_ask.custom_model_selected = false;
                    }
                    self.state
                        .select_model_with_provider(provider_id, provider, model_id);
                    self.bind_active_conversation();
                    self.persist_preferences();
                }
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
                }
            }
        }
        // An overlay opened by the action keeps the origin and returns to it when it closes.
        // Opening Quick Ask consumes the origin, and restoring then focuses its input.
        if opens_chat {
            self.dialog_overlay_origin = None;
            self.focus_composer(window, cx);
        } else if !self.is_dialog_overlay_open() {
            self.restore_dialog_overlay_origin(window, cx);
        }
        cx.notify();
    }
}

/// Whether the user has been shown the highlighted model of the picker since it last changed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ModelPickerMark {
    Shown,
    /// The user moved it, or opened or filtered the list. The next frame scrolls to it.
    Moved,
    /// Its model disappeared and another one took its place. The next frame scrolls to it, and
    /// until then the user cannot know which model Return would pick.
    Replaced,
}

/// Row heights of one [`ModelPickerMatches`] and their sum, kept between redraws.
pub(crate) struct ModelPickerRowSizes {
    matches: Arc<ModelPickerMatches>,
    sizes: Rc<Vec<Size<Pixels>>>,
    total_height: Pixels,
}

// The virtual list positions rows by these heights, so each row element is given its exact height.
const MODEL_PICKER_OPTION_HEIGHT: f32 = 36.;
const MODEL_PICKER_GROUP_HEIGHT: f32 = 34.;
/// The first heading needs no gap to a group above it.
const MODEL_PICKER_FIRST_GROUP_HEIGHT: f32 = 28.;
const MODEL_PICKER_LIST_PADDING: f32 = 6.;
const MODEL_PICKER_LIST_MAX_HEIGHT: f32 = 380.;

fn model_picker_row_height(row: ModelPickerRow) -> Pixels {
    px(match row {
        ModelPickerRow::Group { group: 0, .. } => MODEL_PICKER_FIRST_GROUP_HEIGHT,
        ModelPickerRow::Group { .. } => MODEL_PICKER_GROUP_HEIGHT,
        ModelPickerRow::Option { .. } => MODEL_PICKER_OPTION_HEIGHT,
    })
}

/// Distance from the top of the list's first row to the model at `position`.
pub(crate) fn model_picker_option_top(matches: &ModelPickerMatches, position: usize) -> Pixels {
    let row = matches.row_of(position).unwrap_or_default();
    matches
        .rows()
        .iter()
        .take(row)
        .fold(px(0.), |top, &row| top + model_picker_row_height(row))
}

/// Number of models Page Up and Page Down move by. One less than fits, for context.
pub(crate) fn model_picker_page_len(list_height: Pixels) -> usize {
    let fitting = (list_height / px(MODEL_PICKER_OPTION_HEIGHT)) as usize;
    fitting.saturating_sub(1).max(1)
}

fn render_model_picker_group(
    group_idx: usize,
    opt: &ModelPickerOption,
    cx: &Context<ShaleRootView>,
) -> impl IntoElement {
    let p = ShalePalette::from_app(cx);
    let (badge_color, badge_text) = if opt.is_configured {
        (p.success, p.success_on_tint)
    } else if opt.provider.is_local() {
        (p.tertiary, p.muted_foreground)
    } else {
        (p.warning, p.warning_on_tint)
    };
    h_flex()
        .id(SharedString::from(format!(
            "model-picker-group-{group_idx}"
        )))
        .test_support()
        .a11y_static_text(format!("{} · {}", opt.provider_label, opt.status_label))
        .w_full()
        .h_full()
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
                .font_family(cx.theme().mono_font_family.clone())
                .text_color(badge_text)
                .whitespace_nowrap()
                .child(opt.status_label),
        )
}

fn render_model_picker_option(
    matches: &Arc<ModelPickerMatches>,
    idx: usize,
    opt: &ModelPickerOption,
    is_highlighted: bool,
    is_active: bool,
    cx: &Context<ShaleRootView>,
) -> impl IntoElement {
    let p = ShalePalette::from_app(cx);
    let show_raw_id = opt.display_name != opt.model_id;
    let has_vision = opt.supports_vision == Some(true);
    let clicked_in = Arc::clone(matches);
    let option = div()
        .id(SharedString::from(format!("model-picker-option-{idx}")))
        .test_support()
        // GPUI reports nothing about an element that has no role.
        .role(gpui_kit::Role::ListBoxOption)
        .aria_label(format!(
            "{} · {} · {}{}{}",
            opt.display_name,
            opt.provider_label,
            opt.status_label,
            if has_vision { " · Vision" } else { "" },
            if opt.supports_image_output {
                " · Image"
            } else {
                ""
            }
        ))
        .aria_selected(is_highlighted)
        .when(is_highlighted, |this| this.aria_active_descendant())
        .when(is_active, |this| this.aria_description("Current model"))
        // Only visible rows exist, so assistive technology cannot count them itself.
        .aria_position_in_set(idx + 1)
        .aria_size_of_set(matches.len())
        .cursor_pointer()
        .h_full()
        .px(px(10.))
        .rounded(px(6.))
        .flex()
        .items_center()
        .justify_between()
        .gap(px(8.))
        .when(is_highlighted, |el| el.bg(p.sidebar_hover))
        .hover(|s| s.bg(p.sidebar_hover))
        .on_click(cx.listener(move |this, _, window, cx| {
            if let Some(opt) = clicked_in.option_at(idx) {
                this.apply_model_picker_option(opt, window, cx);
            }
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
                            .font_family(cx.theme().mono_font_family.clone())
                            .font_features(tabular_mono_features())
                            .text_color(p.tertiary)
                            .truncate()
                            .child(opt.model_id.clone()),
                    )
                }),
        )
        .child(
            h_flex()
                .gap(px(6.))
                .items_center()
                .flex_shrink_0()
                .when(has_vision, |row| {
                    row.child(
                        div()
                            .id(SharedString::from(format!("model-picker-vision-{idx}")))
                            .test_support()
                            .px(px(6.))
                            .py(px(1.))
                            .rounded(px(4.))
                            .bg(p.primary.opacity(0.12))
                            .text_size(px(10.))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(p.primary)
                            .whitespace_nowrap()
                            .child("Vision"),
                    )
                })
                .when(opt.supports_image_output, |row| {
                    row.child(
                        div()
                            .text_size(px(10.))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(p.muted_foreground)
                            .child("Image"),
                    )
                })
                .when(is_active, |row| {
                    row.child(Icon::new(IconName::Check).xsmall().text_color(p.primary))
                }),
        );
    // The list lays rows out on their own, where a margin on the row itself would be ignored.
    div().w_full().h_full().px(px(8.)).child(option)
}

/// Returns the `(label, keys)` rows that the cheat sheet and Settings list for `section`, which
/// can be empty on platforms where nothing in it has a shortcut.
///
/// Rows come from [`SHORTCUTS`]. The composer section also covers the keys that the text input
/// handles itself, which depend on the send mode of `state`.
pub(crate) fn shortcut_reference_rows(
    section: ShortcutSection,
    state: &ShaleUiState,
) -> Vec<(&'static str, String)> {
    let is_mac = cfg!(target_os = "macos");
    let mut rows: Vec<(&'static str, String)> = Vec::new();
    for shortcut in SHORTCUTS.iter().filter(|s| s.section == section) {
        if shortcut.label == "Quick Ask" {
            // The user can change the system-wide one.
            rows.extend(state.quick_ask_shortcut_rows());
        } else if let Some(keys) = shortcut.keys_label(is_mac) {
            rows.push((shortcut.label, keys));
        }
    }
    if section == ShortcutSection::Composer {
        let enter = platform_keystroke_label("enter", "enter");
        let newline = match state.send_mode {
            SendMode::EnterSends => {
                // Plain Enter sends in addition to the `SendPrompt` binding, which is listed first.
                if let Some((_, keys)) = rows.first_mut() {
                    *keys = format!("{enter} / {keys}");
                }
                platform_keystroke_label("shift-enter", "shift-enter")
            }
            SendMode::ModEnterSends => enter,
        };
        rows.insert(1, ("Insert Newline", newline));
        rows.push(("Slash Commands & Prompt Library", "/".to_owned()));
    }
    rows
}

/// Parses a search snippet into `(text, is_highlighted)` segments.
///
/// Splits on the [`SNIPPET_OPEN`] and [`SNIPPET_CLOSE`] markers that full-text search puts
/// around matches, never leaking them, and falls back to case-insensitive `query` matching
/// when there are none. Everything else, such as a literal `<mark>` tag, is message text.
#[must_use]
pub fn parse_highlighted_snippet(snippet: &str, query: &str) -> Vec<(String, bool)> {
    let cleaned = snippet.replace('\n', " ");

    if cleaned.contains(SNIPPET_OPEN) || cleaned.contains(SNIPPET_CLOSE) {
        let mut segments = Vec::new();
        let mut highlighted = false;
        for part in cleaned.split_inclusive([SNIPPET_OPEN, SNIPPET_CLOSE]) {
            let text = part.trim_end_matches([SNIPPET_OPEN, SNIPPET_CLOSE]);
            if !text.is_empty() {
                segments.push((text.to_owned(), highlighted));
            }
            highlighted = part.ends_with(SNIPPET_OPEN);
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

/// Renders a search hit snippet with styled Indigo-bordered highlight spans (never raw markers).
fn render_highlighted_snippet(snippet: &str, query: &str, p: ShalePalette) -> impl IntoElement {
    let segments = parse_highlighted_snippet(snippet, query);

    let mut row = h_flex()
        .flex_wrap()
        .items_center()
        .text_size(px(12.))
        .line_height(px(18.))
        .text_color(p.muted_foreground);

    for (idx, (seg, is_match)) in segments.into_iter().enumerate() {
        if is_match {
            row = row.child(
                div()
                    .id(("search-match", idx))
                    .test_support()
                    .px(px(3.))
                    .rounded(px(3.))
                    .bg(p.primary.opacity(0.20))
                    .border_1()
                    .border_color(p.primary.opacity(0.45))
                    .text_color(p.foreground)
                    .font_weight(FontWeight::SEMIBOLD)
                    // A quoted phrase or a long token can be wider than the row.
                    .max_w_full()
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
    use crate::actions::sounds_consequential;
    use std::collections::HashSet;
    use std::sync::Mutex;

    use gpui_kit::base::Root;
    use gpui_kit::test::TestWindowExt as _;
    use gpui_kit::{App, Entity, TestAppContext};

    #[gpui_kit::test]
    fn palette_names_the_configured_quick_ask_shortcut(cx: &mut TestAppContext) {
        cx.update(gpui_kit::init);
        let mut state = crate::state::ShaleUiState::default();
        let mut preferences = state.to_preferences();
        preferences.global_quick_ask_shortcut = "Ctrl+Super+K".into();
        state.apply_core_event(shale_core::CoreEvent::PreferencesLoaded { preferences });
        let expected = crate::state::format_global_shortcut_display("Ctrl+Super+K");

        let mut view = None;
        cx.open_window(gpui_kit::size(px(1200.), px(800.)), |window, cx| {
            let root = cx.new(|cx| ShaleRootView::with_state(state, Arc::new(|_| {}), window, cx));
            view = Some(root.clone());
            Root::new(root, window, cx)
        });
        view.expect("view mounted").update(cx, |view, cx| {
            let entry = view
                .filtered_palette_entries(cx)
                .into_iter()
                .find(|entry| matches!(entry.action, PaletteAction::OpenQuickAsk))
                .expect("Quick Ask entry");
            assert_eq!(entry.shortcut.as_deref(), Some(expected.as_str()));
        });
    }

    fn dummy_entry(group: &'static str, label: &str) -> PaletteEntry {
        PaletteEntry {
            group,
            icon: IconName::Search,
            label: label.into(),
            subtitle: None,
            shortcut: None,
            needs_explicit_choice: false,
            action: PaletteAction::NewChat,
        }
    }

    /// Actions that deliberately have no fixed palette entry.
    const NOT_IN_PALETTE: &[&str] = &[
        // Opens the palette itself.
        "shale::OpenCommandPalette",
        // Closes whatever is open, which would only be the palette.
        "shale::DismissOverlay",
        // Submits the input that has focus, and the palette takes that focus away.
        "shale::SendPrompt",
        // Listed by preset name in the PRESETS group.
        "shale::SelectPreset1",
        "shale::SelectPreset2",
        "shale::SelectPreset3",
        "shale::SelectPreset4",
        "shale::SelectPreset5",
        "shale::SelectPreset6",
        "shale::SelectPreset7",
        "shale::SelectPreset8",
        "shale::SelectPreset9",
    ];

    #[gpui_kit::test]
    fn every_action_is_in_the_palette_or_allow_listed(cx: &mut gpui_kit::TestAppContext) {
        let in_palette: HashSet<&str> = PALETTE_COMMANDS
            .iter()
            .filter_map(|command| command.gpui_action)
            .map(|build| build().name())
            .collect();
        cx.update(|cx| {
            let registered: HashSet<&str> = cx
                .all_action_names()
                .iter()
                .copied()
                .filter(|name| name.starts_with("shale::"))
                .collect();
            for name in &registered {
                assert!(
                    in_palette.contains(name) != NOT_IN_PALETTE.contains(name),
                    "{name} must be in PALETTE_COMMANDS or NOT_IN_PALETTE, and not in both"
                );
            }
            for name in NOT_IN_PALETTE {
                assert!(registered.contains(name), "{name} is not an action");
            }
        });
    }

    /// Checks the texts the user reads as well as the action name, so that an entry whose name hides
    /// what it does, or that has no GPUI action to carry the mark, is still found.
    #[test]
    fn consequential_palette_entries_are_never_preselected() {
        for command in PALETTE_COMMANDS {
            let action = command.gpui_action.map(|build| build());
            let marked = action
                .as_ref()
                .is_some_and(|action| needs_explicit_choice(action.as_ref()));
            let action_name = action.as_ref().map_or("", |action| action.name());
            let consequential = [
                action_name,
                command.label,
                command.subtitle.unwrap_or_default(),
            ]
            .into_iter()
            .any(sounds_consequential);
            assert!(
                !consequential || marked,
                "\"{}\" needs an action with `needs_explicit_choice` set in SHORTCUTS",
                command.label
            );
        }
    }

    #[test]
    fn in_app_reference_lists_every_bound_shortcut() {
        let mut state = ShaleUiState::default();
        for send_mode in [SendMode::ModEnterSends, SendMode::EnterSends] {
            state.send_mode = send_mode;
            let listed: HashSet<&str> = ShortcutSection::ALL
                .into_iter()
                .flat_map(|section| shortcut_reference_rows(section, &state))
                .map(|(label, _)| label)
                .collect();
            for shortcut in SHORTCUTS {
                let label = match shortcut.label {
                    "Quick Ask" => "Quick Ask Spotlight",
                    label => label,
                };
                let bound = shortcut.keys_label(cfg!(target_os = "macos")).is_some();
                assert_eq!(listed.contains(label), bound, "{label}");
            }
        }

        let composer = shortcut_reference_rows(ShortcutSection::Composer, &state);
        assert_eq!(composer[0].0, "Send Prompt");
        assert_eq!(composer[1].0, "Insert Newline");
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
    fn entries_that_need_a_choice_do_not_lift_their_group() {
        let approve = PaletteEntry {
            needs_explicit_choice: true,
            ..dummy_entry("ACTIONS", "Approve Tool Call")
        };
        let matched = vec![
            (0, approve),
            (3, dummy_entry("ACTIONS", "Toggle Control")),
            (0, dummy_entry("CONVERSATIONS", "Tool comparison")),
        ];
        let labels: Vec<String> = rank_and_group_palette_matches(matched, false, 20)
            .into_iter()
            .map(|entry| entry.label)
            .collect();
        // The weak ACTIONS match must not outrank the chat only because "Approve" matches well.
        assert_eq!(
            labels,
            ["Tool comparison", "Approve Tool Call", "Toggle Control"]
        );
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
    /// GPUI keystroke for a badge such as `⌘⇧Space` or `Ctrl+Shift+Space`.
    fn keystroke_of(badge: &str) -> String {
        if !cfg!(target_os = "macos") {
            return badge.to_lowercase().replace('+', "-");
        }
        let mut keystroke = String::new();
        let mut rest = badge;
        while let Some(glyph) = rest.chars().next() {
            let modifier = match glyph {
                '⌘' => "cmd-",
                '⇧' => "shift-",
                '⌥' => "alt-",
                '⌃' => "ctrl-",
                _ => break,
            };
            keystroke.push_str(modifier);
            rest = &rest[glyph.len_utf8()..];
        }
        keystroke + &rest.to_lowercase()
    }

    /// What a palette entry or its key can change, for comparing the two.
    #[derive(Debug, PartialEq)]
    struct Outcome {
        mode: AppMode,
        settings_tab: SettingsTab,
        sidebar_collapsed: bool,
        show_perf_chip: bool,
        context_budget_open: bool,
        cheatsheet_open: bool,
        quick_ask_open: bool,
        global_search_open: bool,
        windows_requested: usize,
        commands: Vec<std::mem::Discriminant<AppCommand>>,
        /// The demo chat is being answered, so compacting it only says why it has to wait.
        notifications: Vec<String>,
    }

    /// Mounts a window prepared by `setup`, triggers one entry or key, and reports the result.
    fn outcome_of(
        cx: &mut TestAppContext,
        setup: fn(&mut ShaleRootView, &mut Window, &mut Context<ShaleRootView>),
        trigger: impl FnOnce(&Entity<ShaleRootView>, &mut Window, &mut App),
    ) -> Outcome {
        let commands = Arc::new(Mutex::new(Vec::new()));
        let windows = Arc::new(Mutex::new(0));
        let (command_sink, window_sink) = (Arc::clone(&commands), Arc::clone(&windows));
        let mut mounted = None;
        let handle = cx.open_window(size(px(1440.), px(900.)), |window, cx| {
            let mut state = crate::state::demo_showcase_state();
            // Nothing is sent before.
            state.providers_loaded = true;
            state.presets_loaded = true;
            state.preferences_hydrated = true;
            // Not the tab that any entry opens.
            state.settings_tab = SettingsTab::Appearance;
            let view = cx.new(|cx| {
                ShaleRootView::with_state(
                    state,
                    Arc::new(move |command| {
                        command_sink
                            .lock()
                            .unwrap()
                            .push(std::mem::discriminant(&command));
                    }),
                    window,
                    cx,
                )
                .with_new_window_callback(Arc::new(move |_| *window_sink.lock().unwrap() += 1))
            });
            mounted = Some(view.clone());
            Root::new(view, window, cx)
        });
        let view = mounted.expect("root view mounted");
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            view.update(cx, |view, cx| setup(view, window, cx));
            window.render_frame(cx);
            commands.lock().unwrap().clear();
            trigger(&view, window, cx);
            // Windows left open would all be redrawn with every later one.
            window.remove_window();
            let state = view.read(cx).state();
            Outcome {
                mode: state.mode,
                settings_tab: state.settings_tab,
                sidebar_collapsed: state.sidebar_collapsed,
                show_perf_chip: state.show_perf_chip,
                context_budget_open: state.context_budget_popover_open,
                cheatsheet_open: state.keyboard_cheatsheet_open,
                quick_ask_open: state.quick_ask_open,
                global_search_open: state.global_search_open,
                windows_requested: *windows.lock().unwrap(),
                commands: commands.lock().unwrap().clone(),
                notifications: state
                    .notifications
                    .iter()
                    .map(|n| n.title.clone())
                    .collect(),
            }
        })
        .unwrap()
    }

    /// Every fixed entry with a key badge, as `(label, badge, action)`.
    fn entries_with_badges(
        cx: &mut TestAppContext,
        setup: fn(&mut ShaleRootView, &mut Window, &mut Context<ShaleRootView>),
    ) -> Vec<(String, String, PaletteAction)> {
        let mut found = Vec::new();
        // Group names match all of a group's entries, past the limit of an empty query.
        for query in ["suggested", "actions"] {
            outcome_of(cx, setup, |view, window, cx| {
                view.update(cx, |view, cx| {
                    view.ensure_palette_input(window, cx)
                        .update(cx, |input, cx| input.set_value(query, window, cx));
                    for entry in view.filtered_palette_entries(cx) {
                        // The other entries run the very action that their key is bound to.
                        if let Some(badge) = entry.shortcut
                            && !matches!(entry.action, PaletteAction::Dispatch(_))
                        {
                            found.push((entry.label, badge, entry.action));
                        }
                    }
                });
            });
        }
        found
    }

    #[gpui_kit::test]
    fn palette_badges_show_only_keys_that_do_what_the_entry_does(cx: &mut TestAppContext) {
        cx.update(|cx| {
            gpui_kit::init(cx);
            crate::register_keybindings(cx);
        });
        type Setup = fn(&mut ShaleRootView, &mut Window, &mut Context<ShaleRootView>);
        let situations: [(&str, usize, Setup); 4] = [
            ("Chat", 11, |_, _, _| {}),
            ("Arena", 9, |view, window, cx| {
                view.set_mode(AppMode::Arena, window, cx);
            }),
            ("Settings", 10, |view, window, cx| {
                view.set_mode(AppMode::Settings, window, cx);
            }),
            ("Quick Ask", 9, |view, window, cx| {
                view.open_quick_ask(window, cx)
            }),
        ];
        for (situation, badge_count, setup) in situations {
            let untouched = outcome_of(cx, setup, |_, _, _| {});
            let entries = entries_with_badges(cx, setup);
            let labels: Vec<&str> = entries.iter().map(|(label, ..)| label.as_str()).collect();
            assert_eq!(labels.len(), badge_count, "{situation}: {labels:?}");
            for (label, badge, action) in entries {
                let from_entry = outcome_of(cx, setup, |view, window, cx| {
                    view.update(cx, |view, cx| view.run_palette_action(action, window, cx));
                });
                let from_key = outcome_of(cx, setup, |_, window, cx| {
                    window.press(&keystroke_of(&badge), cx);
                });
                assert_eq!(from_key, from_entry, "{situation}: {label} shows {badge}");
                if situation == "Chat" {
                    assert_ne!(from_key, untouched, "{label}: {badge} does nothing");
                }
            }
        }
    }
}
