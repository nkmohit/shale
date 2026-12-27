//! Entries, actions and the fixed command table of the command palette.

use gpui_kit::SharedString;
use gpui_kit::component::IconName;
use shale_core::{ShaleThemeTokens, Thumb};

use crate::actions::{
    About, ActionBuilder, ApprovePendingTool, ArchiveActiveConversation, AttachFile,
    BringAllToFront, CompactActiveBranch, CopyActiveArtifact, CopyLastCodeBlock, CopyLastResponse,
    CycleArtifactViewMode, CyclePaneNext, CyclePanePrev, DeleteActiveConversation, DenyPendingTool,
    EditAndBranch, FocusComposer, FocusSearch, Hide, HideOthers, IndentFolder, Minimize,
    MoveFolderDown, MoveFolderUp, NewChat, NewWindow, NextArtifactVersion, NextDiffHunk,
    NextSiblingBranch, OpenDocumentation, OpenGlobalSearch, OpenInspectorRequestTab, OpenSettings,
    OutdentFolder, PasteRaw, PrevArtifactVersion, PrevDiffHunk, PrevSiblingBranch, Quit,
    RegenerateConversationTitle, RegenerateLastResponse, RenameActiveConversation,
    RevealArenaModels, SelectAllVisibleChats, ShowAll, StopGeneration, TagActiveConversation,
    ToggleArchivedFilter, ToggleArenaBlindMode, ToggleArenaMode, ToggleArtifactPane,
    ToggleContextBudget, ToggleDictation, ToggleInspector, ToggleKeyboardCheatSheet,
    TogglePerfChip, ToggleQuickAsk, ToggleSidebar, ToggleSystemPromptEditor, ToggleTheme, ZoomIn,
    ZoomOut, ZoomReset, ZoomWindow, build,
};
use crate::state::SettingsTab;

#[derive(Clone)]
pub(crate) struct PaletteEntry {
    pub(crate) group: &'static str,
    pub(crate) icon: IconName,
    pub(crate) label: SharedString,
    pub(crate) subtitle: Option<SharedString>,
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
    pub(super) fn same_target(&self, other: &Self) -> bool {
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
    pub(super) fn tool_call_verb(&self) -> Option<&'static str> {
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
pub(super) struct PaletteCommand {
    pub(super) group: &'static str,
    pub(super) icon: IconName,
    pub(super) label: &'static str,
    pub(super) subtitle: Option<&'static str>,
    /// The GPUI action this entry stands for, used for its shortcut badge.
    pub(super) gpui_action: Option<ActionBuilder>,
    pub(super) action: PaletteAction,
}

/// Fixed entries in display order. With an empty query, only the first few are shown.
pub(super) static PALETTE_COMMANDS: &[PaletteCommand] = &[
    PaletteCommand {
        group: "SUGGESTED",
        icon: IconName::Plus,
        label: "New chat",
        subtitle: Some("Start a fresh branched chat"),
        gpui_action: Some(build::<NewChat>),
        action: PaletteAction::NewChat,
    },
    PaletteCommand {
        group: "SUGGESTED",
        icon: IconName::LayoutDashboard,
        label: "Open 4-model Arena",
        subtitle: Some("Compare Claude, GPT, Gemini, and Ollama side-by-side"),
        gpui_action: Some(build::<ToggleArenaMode>),
        action: PaletteAction::OpenArena,
    },
    PaletteCommand {
        group: "SUGGESTED",
        icon: IconName::Search,
        label: "Search chats",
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
        label: "Keyboard shortcuts",
        subtitle: Some("Show two-column shortcut reference"),
        gpui_action: Some(build::<ToggleKeyboardCheatSheet>),
        action: PaletteAction::OpenKeyboardCheatSheet,
    },
    PaletteCommand {
        group: "ACTIONS",
        icon: IconName::PanelLeft,
        label: "Toggle sidebar",
        subtitle: None,
        gpui_action: Some(build::<ToggleSidebar>),
        action: PaletteAction::ToggleSidebar,
    },
    PaletteCommand {
        group: "ACTIONS",
        icon: IconName::Cpu,
        label: "Toggle performance chip",
        subtitle: Some("Show or hide live memory and frame rate in title bar"),
        gpui_action: Some(build::<TogglePerfChip>),
        action: PaletteAction::TogglePerfChip,
    },
    PaletteCommand {
        group: "ACTIONS",
        icon: IconName::Plus,
        label: "New workspace window",
        subtitle: Some("Open an independent Shale window sharing the same engine"),
        gpui_action: Some(build::<NewWindow>),
        action: PaletteAction::NewWindow,
    },
    PaletteCommand {
        group: "ACTIONS",
        icon: IconName::Eye,
        label: "Toggle reduced motion",
        subtitle: Some("Disable streaming fade, sparkline animation, and panel springs"),
        gpui_action: None,
        action: PaletteAction::ToggleReducedMotion,
    },
    PaletteCommand {
        group: "ACTIONS",
        icon: IconName::SquareTerminal,
        label: "Toggle send-key mode",
        subtitle: Some("Switch between Enter sends and Cmd/Ctrl+Enter sends"),
        gpui_action: None,
        action: PaletteAction::ToggleSendMode,
    },
    PaletteCommand {
        group: "ACTIONS",
        icon: IconName::Bot,
        label: "Start or stop dictation",
        subtitle: Some("Speak into the composer draft; nothing is sent automatically"),
        gpui_action: Some(build::<ToggleDictation>),
        action: PaletteAction::ToggleDictation,
    },
    PaletteCommand {
        group: "ACTIONS",
        icon: IconName::Bot,
        label: "Read last response aloud",
        subtitle: Some("Listen to the latest response with the configured voice"),
        gpui_action: None,
        action: PaletteAction::ToggleReadAloud,
    },
    PaletteCommand {
        group: "ACTIONS",
        icon: IconName::Undo2,
        label: "Compact & summarize branch",
        subtitle: Some("Summarize active branch into a clean continuation branch"),
        gpui_action: Some(build::<CompactActiveBranch>),
        action: PaletteAction::CompactBranch,
    },
    PaletteCommand {
        group: "ACTIONS",
        icon: IconName::RefreshCw,
        label: "Regenerate title",
        subtitle: Some("Generate a concise semantic title for this chat"),
        gpui_action: Some(build::<RegenerateConversationTitle>),
        action: PaletteAction::RegenerateTitle,
    },
    PaletteCommand {
        group: "ACTIONS",
        icon: IconName::Info,
        label: "Toggle context budget breakdown",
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
        label: "Find in chat",
        subtitle: Some("Search the messages of this chat"),
        gpui_action: Some(build::<FocusSearch>),
        action: PaletteAction::Dispatch(build::<FocusSearch>),
    },
    PaletteCommand {
        group: "ACTIONS",
        icon: IconName::PanelRight,
        label: "Toggle inspector",
        subtitle: Some("Parameters, usage, MCP, and branch map"),
        gpui_action: Some(build::<ToggleInspector>),
        action: PaletteAction::Dispatch(build::<ToggleInspector>),
    },
    PaletteCommand {
        group: "ACTIONS",
        icon: IconName::FileText,
        label: "Toggle artifact pane",
        subtitle: Some("Show or hide generated code and documents"),
        gpui_action: Some(build::<ToggleArtifactPane>),
        action: PaletteAction::Dispatch(build::<ToggleArtifactPane>),
    },
    PaletteCommand {
        group: "ACTIONS",
        icon: IconName::Eye,
        label: "Cycle artifact view",
        subtitle: Some("Code, diff, or preview"),
        gpui_action: Some(build::<CycleArtifactViewMode>),
        action: PaletteAction::Dispatch(build::<CycleArtifactViewMode>),
    },
    PaletteCommand {
        group: "ACTIONS",
        icon: IconName::ChevronLeft,
        label: "Previous artifact version",
        subtitle: None,
        gpui_action: Some(build::<PrevArtifactVersion>),
        action: PaletteAction::Dispatch(build::<PrevArtifactVersion>),
    },
    PaletteCommand {
        group: "ACTIONS",
        icon: IconName::ChevronRight,
        label: "Next artifact version",
        subtitle: None,
        gpui_action: Some(build::<NextArtifactVersion>),
        action: PaletteAction::Dispatch(build::<NextArtifactVersion>),
    },
    PaletteCommand {
        group: "ACTIONS",
        icon: IconName::ChevronUp,
        label: "Previous diff hunk",
        subtitle: None,
        gpui_action: Some(build::<PrevDiffHunk>),
        action: PaletteAction::Dispatch(build::<PrevDiffHunk>),
    },
    PaletteCommand {
        group: "ACTIONS",
        icon: IconName::ChevronDown,
        label: "Next diff hunk",
        subtitle: None,
        gpui_action: Some(build::<NextDiffHunk>),
        action: PaletteAction::Dispatch(build::<NextDiffHunk>),
    },
    PaletteCommand {
        group: "ACTIONS",
        icon: IconName::Copy,
        label: "Copy artifact",
        subtitle: Some("Copy the selected revision to the clipboard"),
        gpui_action: Some(build::<CopyActiveArtifact>),
        action: PaletteAction::Dispatch(build::<CopyActiveArtifact>),
    },
    PaletteCommand {
        group: "ACTIONS",
        icon: IconName::Bot,
        label: "Toggle system prompt editor",
        subtitle: Some("Edit the system prompt of this chat"),
        gpui_action: Some(build::<ToggleSystemPromptEditor>),
        action: PaletteAction::Dispatch(build::<ToggleSystemPromptEditor>),
    },
    PaletteCommand {
        group: "ACTIONS",
        icon: IconName::Plus,
        label: "Attach file",
        subtitle: Some("Add files to the message"),
        gpui_action: Some(build::<AttachFile>),
        action: PaletteAction::Dispatch(build::<AttachFile>),
    },
    PaletteCommand {
        group: "ACTIONS",
        icon: IconName::FileText,
        label: "Paste raw text",
        subtitle: Some("Paste into the composer without creating a snippet"),
        gpui_action: Some(build::<PasteRaw>),
        action: PaletteAction::Dispatch(build::<PasteRaw>),
    },
    PaletteCommand {
        group: "ACTIONS",
        icon: IconName::Undo2,
        label: "Edit & branch",
        subtitle: Some("Edit your latest message in a new branch"),
        gpui_action: Some(build::<EditAndBranch>),
        action: PaletteAction::Dispatch(build::<EditAndBranch>),
    },
    PaletteCommand {
        group: "ACTIONS",
        icon: IconName::CircleX,
        label: "Stop generation",
        subtitle: Some("Cancel the active response"),
        gpui_action: Some(build::<StopGeneration>),
        action: PaletteAction::Dispatch(build::<StopGeneration>),
    },
    PaletteCommand {
        group: "ACTIONS",
        icon: IconName::Check,
        label: "Approve tool call",
        subtitle: Some("Approve the first pending tool call"),
        gpui_action: Some(build::<ApprovePendingTool>),
        action: PaletteAction::Dispatch(build::<ApprovePendingTool>),
    },
    PaletteCommand {
        group: "ACTIONS",
        icon: IconName::Close,
        label: "Deny tool call",
        subtitle: Some("Deny the first pending tool call"),
        gpui_action: Some(build::<DenyPendingTool>),
        action: PaletteAction::Dispatch(build::<DenyPendingTool>),
    },
    PaletteCommand {
        group: "ACTIONS",
        icon: IconName::Palette,
        label: "Toggle theme",
        subtitle: Some("Switch between dark and light"),
        gpui_action: Some(build::<ToggleTheme>),
        action: PaletteAction::Dispatch(build::<ToggleTheme>),
    },
    PaletteCommand {
        group: "ACTIONS",
        icon: IconName::Bell,
        label: "Recent notifications",
        subtitle: Some("Review messages and errors after their toasts are gone"),
        gpui_action: None,
        action: PaletteAction::OpenNotificationHistory,
    },
    PaletteCommand {
        group: "ACTIONS",
        icon: IconName::Plus,
        label: "Zoom in",
        subtitle: Some("Increase the interface font size"),
        gpui_action: Some(build::<ZoomIn>),
        action: PaletteAction::Dispatch(build::<ZoomIn>),
    },
    PaletteCommand {
        group: "ACTIONS",
        icon: IconName::Minus,
        label: "Zoom out",
        subtitle: Some("Decrease the interface font size"),
        gpui_action: Some(build::<ZoomOut>),
        action: PaletteAction::Dispatch(build::<ZoomOut>),
    },
    PaletteCommand {
        group: "ACTIONS",
        icon: IconName::RefreshCw,
        label: "Reset zoom",
        subtitle: Some("Restore the default interface font size"),
        gpui_action: Some(build::<ZoomReset>),
        action: PaletteAction::Dispatch(build::<ZoomReset>),
    },
    PaletteCommand {
        group: "ACTIONS",
        icon: IconName::PanelLeft,
        label: "Focus next workspace region",
        subtitle: None,
        gpui_action: Some(build::<CyclePaneNext>),
        action: PaletteAction::CyclePaneFocus { forward: true },
    },
    PaletteCommand {
        group: "ACTIONS",
        icon: IconName::PanelLeft,
        label: "Focus previous workspace region",
        subtitle: None,
        gpui_action: Some(build::<CyclePanePrev>),
        action: PaletteAction::CyclePaneFocus { forward: false },
    },
    PaletteCommand {
        group: "ACTIONS",
        icon: IconName::ExternalLink,
        label: "Export chat",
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
        label: "Hide others",
        subtitle: Some("Hide all other apps"),
        gpui_action: Some(build::<HideOthers>),
        action: PaletteAction::Dispatch(build::<HideOthers>),
    },
    PaletteCommand {
        group: "ACTIONS",
        icon: IconName::Eye,
        label: "Show all apps",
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
        label: "Minimize window",
        subtitle: None,
        gpui_action: Some(build::<Minimize>),
        action: PaletteAction::Dispatch(build::<Minimize>),
    },
    PaletteCommand {
        group: "ACTIONS",
        icon: IconName::Maximize,
        label: "Zoom window",
        subtitle: Some("Resize the window to fit the screen, or restore it"),
        gpui_action: Some(build::<ZoomWindow>),
        action: PaletteAction::Dispatch(build::<ZoomWindow>),
    },
    PaletteCommand {
        group: "ACTIONS",
        icon: IconName::ExternalLink,
        label: "Bring all to front",
        subtitle: Some("Raise every Shale window"),
        gpui_action: Some(build::<BringAllToFront>),
        action: PaletteAction::Dispatch(build::<BringAllToFront>),
    },
    PaletteCommand {
        group: "ACTIONS",
        icon: IconName::BookOpen,
        label: "Shale documentation",
        subtitle: Some("Open the documentation in the browser"),
        gpui_action: Some(build::<OpenDocumentation>),
        action: PaletteAction::Dispatch(build::<OpenDocumentation>),
    },
    PaletteCommand {
        group: "ACTIONS",
        icon: IconName::ThumbsUp,
        label: "Rate last reply: good",
        subtitle: Some("Thumbs up or down; run it again to take the rating back"),
        gpui_action: None,
        action: PaletteAction::RateLastReply(Thumb::Up),
    },
    PaletteCommand {
        group: "ACTIONS",
        icon: IconName::ThumbsDown,
        label: "Rate last reply: bad",
        subtitle: Some("Thumbs up or down; run it again to take the rating back"),
        gpui_action: None,
        action: PaletteAction::RateLastReply(Thumb::Down),
    },
    PaletteCommand {
        group: "ACTIONS",
        icon: IconName::SquareTerminal,
        label: "Focus composer",
        subtitle: Some("Move keyboard focus to the message composer"),
        gpui_action: Some(build::<FocusComposer>),
        action: PaletteAction::Dispatch(build::<FocusComposer>),
    },
    PaletteCommand {
        group: "ACTIONS",
        icon: IconName::RefreshCw,
        label: "Regenerate last response",
        subtitle: Some("Generate a new reply to the latest prompt"),
        gpui_action: Some(build::<RegenerateLastResponse>),
        action: PaletteAction::Dispatch(build::<RegenerateLastResponse>),
    },
    PaletteCommand {
        group: "ACTIONS",
        icon: IconName::Copy,
        label: "Copy last response",
        subtitle: Some("Copy the Markdown of the latest assistant reply"),
        gpui_action: Some(build::<CopyLastResponse>),
        action: PaletteAction::Dispatch(build::<CopyLastResponse>),
    },
    PaletteCommand {
        group: "ACTIONS",
        icon: IconName::Copy,
        label: "Copy last code block",
        subtitle: Some("Copy the latest fenced code block to the clipboard"),
        gpui_action: Some(build::<CopyLastCodeBlock>),
        action: PaletteAction::Dispatch(build::<CopyLastCodeBlock>),
    },
    PaletteCommand {
        group: "ACTIONS",
        icon: IconName::ChevronLeft,
        label: "Previous sibling branch",
        subtitle: Some("Switch the last branched message to its previous sibling"),
        gpui_action: Some(build::<PrevSiblingBranch>),
        action: PaletteAction::Dispatch(build::<PrevSiblingBranch>),
    },
    PaletteCommand {
        group: "ACTIONS",
        icon: IconName::ChevronRight,
        label: "Next sibling branch",
        subtitle: Some("Switch the last branched message to its next sibling"),
        gpui_action: Some(build::<NextSiblingBranch>),
        action: PaletteAction::Dispatch(build::<NextSiblingBranch>),
    },
    PaletteCommand {
        group: "ACTIONS",
        icon: IconName::FileText,
        label: "Rename active chat",
        subtitle: Some("Edit the title of the current chat in the sidebar"),
        gpui_action: Some(build::<RenameActiveConversation>),
        action: PaletteAction::Dispatch(build::<RenameActiveConversation>),
    },
    PaletteCommand {
        group: "ACTIONS",
        icon: IconName::Delete,
        label: "Delete active chat",
        subtitle: Some("Confirm and permanently delete the current chat"),
        gpui_action: Some(build::<DeleteActiveConversation>),
        action: PaletteAction::Dispatch(build::<DeleteActiveConversation>),
    },
    PaletteCommand {
        group: "ACTIONS",
        icon: IconName::EyeOff,
        label: "Toggle Arena blind mode",
        subtitle: Some("Hide model names, badges, and cost until you vote or reveal"),
        gpui_action: Some(build::<ToggleArenaBlindMode>),
        action: PaletteAction::Dispatch(build::<ToggleArenaBlindMode>),
    },
    PaletteCommand {
        group: "ACTIONS",
        icon: IconName::Eye,
        label: "Reveal Arena models",
        subtitle: Some("Show hidden model names and metrics without voting"),
        gpui_action: Some(build::<RevealArenaModels>),
        action: PaletteAction::Dispatch(build::<RevealArenaModels>),
    },
    PaletteCommand {
        group: "ACTIONS",
        icon: IconName::PanelRight,
        label: "Open Inspector Request tab",
        subtitle: Some("Inspect the redacted outgoing provider request"),
        gpui_action: Some(build::<OpenInspectorRequestTab>),
        action: PaletteAction::Dispatch(build::<OpenInspectorRequestTab>),
    },
    PaletteCommand {
        group: "ACTIONS",
        icon: IconName::Inbox,
        label: "Archive / unarchive active chat",
        subtitle: Some("Archive the current chat, or restore it from archived"),
        gpui_action: Some(build::<ArchiveActiveConversation>),
        action: PaletteAction::Dispatch(build::<ArchiveActiveConversation>),
    },
    PaletteCommand {
        group: "ACTIONS",
        icon: IconName::Inbox,
        label: "Toggle archived filter",
        subtitle: Some("Show or hide archived chats in the sidebar"),
        gpui_action: Some(build::<ToggleArchivedFilter>),
        action: PaletteAction::Dispatch(build::<ToggleArchivedFilter>),
    },
    PaletteCommand {
        group: "ACTIONS",
        icon: IconName::Plus,
        label: "Tag active chat",
        subtitle: Some("Add or manage tags for the current chat in the sidebar"),
        gpui_action: Some(build::<TagActiveConversation>),
        action: PaletteAction::Dispatch(build::<TagActiveConversation>),
    },
    PaletteCommand {
        group: "ACTIONS",
        icon: IconName::Check,
        label: "Select all visible chats",
        subtitle: Some("Select every visible chat in the sidebar for bulk actions"),
        gpui_action: Some(build::<SelectAllVisibleChats>),
        action: PaletteAction::Dispatch(build::<SelectAllVisibleChats>),
    },
    PaletteCommand {
        group: "ACTIONS",
        icon: IconName::ChevronUp,
        label: "Move folder up",
        subtitle: Some("Move the focused sidebar folder up among its siblings"),
        gpui_action: Some(build::<MoveFolderUp>),
        action: PaletteAction::Dispatch(build::<MoveFolderUp>),
    },
    PaletteCommand {
        group: "ACTIONS",
        icon: IconName::ChevronDown,
        label: "Move folder down",
        subtitle: Some("Move the focused sidebar folder down among its siblings"),
        gpui_action: Some(build::<MoveFolderDown>),
        action: PaletteAction::Dispatch(build::<MoveFolderDown>),
    },
    PaletteCommand {
        group: "ACTIONS",
        icon: IconName::ChevronRight,
        label: "Indent folder",
        subtitle: Some("Move the focused sidebar folder inside the folder above it"),
        gpui_action: Some(build::<IndentFolder>),
        action: PaletteAction::Dispatch(build::<IndentFolder>),
    },
    PaletteCommand {
        group: "ACTIONS",
        icon: IconName::ChevronLeft,
        label: "Outdent folder",
        subtitle: Some("Move the focused sidebar folder up one nesting level"),
        gpui_action: Some(build::<OutdentFolder>),
        action: PaletteAction::Dispatch(build::<OutdentFolder>),
    },
];

pub(super) const PALETTE_GROUP_COUNT: usize = 7;

pub(super) fn palette_group_rank(group: &str) -> u8 {
    match group {
        "SUGGESTED" => 0,
        "ACTIONS" => 1,
        "CHATS" => 2,
        "MODELS" => 3,
        "PRESETS" => 4,
        "THEMES" => 5,
        _ => 6,
    }
}

/// Palette subtitle describing what a Settings section contains.
pub(super) const fn settings_tab_palette_subtitle(tab: SettingsTab) -> &'static str {
    match tab {
        SettingsTab::General => "Send key, font size, density, and updates",
        SettingsTab::Providers => "API keys, endpoints, and local runtimes",
        SettingsTab::Mcp => "Tool servers and config import",
        SettingsTab::Appearance => "Themes, typography, and accessibility",
        SettingsTab::Presets => "Saved presets and hotkey slots",
        SettingsTab::Prompts => "Saved prompts and slash commands",
        SettingsTab::Keybindings => "Shortcut reference and global hotkey",
        SettingsTab::UsageCost => "Usage & cost breakdown by model and day",
        SettingsTab::Data => "Import, export, and backups",
    }
}
