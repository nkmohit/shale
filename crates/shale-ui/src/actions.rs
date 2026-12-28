//! GPUI keyboard actions, the shortcut table, and keybinding registration for Shale.
//!
//! [`SHORTCUTS`] is the single source of truth: [`register_keybindings`], Settings → Keybindings,
//! the keyboard cheat sheet, the Command Palette badges, and the generated tables in
//! `docs/KEYBINDINGS.md` are all derived from it.

use std::collections::HashSet;
use std::rc::Rc;
use std::sync::LazyLock;

use gpui_kit::component::input::Copy;
use gpui_kit::{
    Action, App, KeyBinding, KeyBindingContextPredicate, KeyBindingMetaIndex, Keystroke, NoAction,
    OperatingSystem, Unbind,
};
use shale_core::shortcut::{
    DEFAULT_KEYMAP_CONTEXT, GlobalShortcut, InAppShortcut, KeyCode, KeymapBindingTarget,
    KeymapOverrideBlock, Modifiers, Platform, ShortcutRules, keymap_overrides_action,
    parse_shortcut, reset_action_keybinding, sanitize_keymap_overrides, set_action_unbind,
};

gpui_kit::actions!(
    shale,
    [
        OpenCommandPalette,
        ToggleQuickAsk,
        NewChat,
        SendPrompt,
        ApprovePendingTool,
        DenyPendingTool,
        ToggleArenaMode,
        ToggleArenaBlindMode,
        RevealArenaModels,
        OpenSettings,
        SelectPreset1,
        SelectPreset2,
        SelectPreset3,
        SelectPreset4,
        SelectPreset5,
        SelectPreset6,
        SelectPreset7,
        SelectPreset8,
        SelectPreset9,
        FocusSearch,
        OpenGlobalSearch,
        FocusComposer,
        EditAndBranch,
        RegenerateLastResponse,
        CopyLastResponse,
        CopyLastCodeBlock,
        PrevSiblingBranch,
        NextSiblingBranch,
        RenameActiveConversation,
        DeleteActiveConversation,
        ArchiveActiveConversation,
        ToggleArchivedFilter,
        TagActiveConversation,
        SelectAllVisibleChats,
        MoveFolderUp,
        MoveFolderDown,
        IndentFolder,
        OutdentFolder,
        StopGeneration,
        ToggleSidebar,
        ToggleInspector,
        OpenInspectorRequestTab,
        ToggleArtifactPane,
        CycleArtifactViewMode,
        PrevArtifactVersion,
        NextArtifactVersion,
        PrevDiffHunk,
        NextDiffHunk,
        CopyActiveArtifact,
        ToggleSystemPromptEditor,
        DismissOverlay,
        ToggleTheme,
        TogglePerfChip,
        ToggleKeyboardCheatSheet,
        AttachFile,
        ToggleDictation,
        PasteRaw,
        ToggleContextBudget,
        CompactActiveBranch,
        RegenerateConversationTitle,
        ZoomIn,
        ZoomOut,
        ZoomReset,
        NewWindow,
        CyclePaneNext,
        CyclePanePrev,
        About,
        Hide,
        HideOthers,
        ShowAll,
        Quit,
        Minimize,
        ZoomWindow,
        BringAllToFront,
        OpenDocumentation,
    ]
);

/// Root workspace context that every binding is scoped to.
const WORKSPACE: &[&str] = &["Shale"];

/// Context for sidebar list actions (reordering and nesting folders) so they remain independent of
/// workspace-wide diff hunk navigation (`PrevDiffHunk` / `NextDiffHunk`).
const SIDEBAR_LIST: &[&str] = &["Shale > ShaleSidebarList"];

/// Contexts for the tool-approval keys. gpui-kit's `Input` binds the same keys to editing commands,
/// and the deepest matching context wins. The second context therefore sits at the depth of the
/// composer's own `Input`, so that Shale's handler runs first and can answer from an empty composer.
/// When it does not answer, it calls `cx.propagate()`, which hands the key on to the editing command.
/// Other text inputs are deliberately not matched.
const PENDING_APPROVAL: &[&str] = &[
    "Shale && PendingApproval",
    "(Shale && PendingApproval) > ShaleComposer > Input",
];

/// Builds a boxed instance of a unit action.
pub(crate) type ActionBuilder = fn() -> Box<dyn Action>;

pub(crate) fn build<A: Action + Default>() -> Box<dyn Action> {
    Box::new(A::default())
}

fn bind<A: Action + Default>(keystroke: &'static str, context: &'static str) -> KeyBinding {
    KeyBinding::new(keystroke, A::default(), Some(context))
}

/// One action and the keystrokes (in GPUI syntax) that trigger it on each platform.
pub(crate) struct ActionKeys {
    pub(crate) build: ActionBuilder,
    bind: fn(&'static str, &'static str) -> KeyBinding,
    mac: &'static [&'static str],
    other: &'static [&'static str],
}

const fn keys<A: Action + Default>(
    mac: &'static [&'static str],
    other: &'static [&'static str],
) -> ActionKeys {
    ActionKeys {
        build: build::<A>,
        bind: bind::<A>,
        mac,
        other,
    }
}

impl ActionKeys {
    pub(crate) fn keystrokes(&self, mac: bool) -> &'static [&'static str] {
        if mac { self.mac } else { self.other }
    }

    /// Fully qualified action name, for example `shale::NewChat`.
    pub(crate) fn name(&self) -> &'static str {
        (self.build)().name()
    }
}

/// Heading that a [`Shortcut`] is listed under in the app and in the docs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ShortcutSection {
    Navigation,
    Sidebar,
    Composer,
    ToolApproval,
    Conversation,
    Arena,
    Artifacts,
    Appearance,
    /// App and window commands from the macOS menu bar. Other platforms have no handler for them.
    MacApp,
}

impl ShortcutSection {
    pub(crate) const ALL: [Self; 9] = [
        Self::Navigation,
        Self::Sidebar,
        Self::Composer,
        Self::ToolApproval,
        Self::Conversation,
        Self::Arena,
        Self::Artifacts,
        Self::Appearance,
        Self::MacApp,
    ];

    pub(crate) const fn title(self) -> &'static str {
        match self {
            Self::Navigation => "Navigation & search",
            Self::Sidebar => "Sidebar & folders",
            Self::Composer => "Composer & streaming",
            Self::ToolApproval => "Tool approval",
            Self::Conversation => "Chat & presets",
            Self::Arena => "Arena",
            Self::Artifacts => "Artifacts",
            Self::Appearance => "Appearance & zoom",
            Self::MacApp => "macOS app & window",
        }
    }
}

/// One row of the shortcut reference. Closely related actions share a row.
pub(crate) struct Shortcut {
    pub(crate) section: ShortcutSection,
    pub(crate) label: &'static str,
    /// Explanation for the generated tables in `docs/KEYBINDINGS.md`, which only the test reads.
    #[cfg_attr(not(test), expect(dead_code))]
    notes: &'static str,
    contexts: &'static [&'static str],
    /// Set for actions that approve, allow, deny, stop, delete, clear, or quit something. The Command
    /// Palette never preselects them, so Return runs them only after the user has moved to the entry.
    needs_explicit_choice: bool,
    pub(crate) actions: &'static [ActionKeys],
}

impl Shortcut {
    /// Whether this row covers the action with the fully qualified name `action_name`.
    pub(crate) fn contains(&self, action_name: &str) -> bool {
        self.actions.iter().any(|keys| keys.name() == action_name)
    }

    /// Formatted keys for this row, or `None` when none of its actions has a shortcut.
    pub(crate) fn keys_label(&self, mac: bool) -> Option<String> {
        let labels: Vec<String> = self
            .actions
            .iter()
            .flat_map(|action| action.keystrokes(mac))
            .map(|keystroke| format_keystroke(keystroke, mac))
            .collect();
        match labels.as_slice() {
            [] => None,
            // A run of numbered slots reads better as a range than as nine keys.
            [first, .., last] if self.actions.len() > 2 => Some(format!("{first} – {last}")),
            _ => Some(labels.join(" / ")),
        }
    }
}

/// Every Shale action that can be bound to a key, with its keys on each platform.
///
/// Order matters for keys that are bound twice: GPUI prefers the later binding when both contexts
/// match, so the tool-approval rows must stay below `SendPrompt`.
pub(crate) static SHORTCUTS: &[Shortcut] = &[
    Shortcut {
        section: ShortcutSection::Navigation,
        label: "Command Palette",
        notes: "Searches actions, every Settings section, chats, models, presets, and themes",
        contexts: WORKSPACE,
        needs_explicit_choice: false,
        actions: &[keys::<OpenCommandPalette>(&["cmd-k"], &["ctrl-k"])],
    },
    Shortcut {
        section: ShortcutSection::Navigation,
        label: "Quick Ask",
        notes: "Opens or closes the floating Quick Ask overlay (or launch it standalone with `shale --quick-ask`)",
        contexts: WORKSPACE,
        needs_explicit_choice: false,
        actions: &[keys::<ToggleQuickAsk>(
            &["cmd-shift-space"],
            &["ctrl-shift-space"],
        )],
    },
    Shortcut {
        section: ShortcutSection::Navigation,
        label: "New chat",
        notes: "Creates a chat and focuses the composer",
        contexts: WORKSPACE,
        needs_explicit_choice: false,
        actions: &[keys::<NewChat>(&["cmd-n"], &["ctrl-n"])],
    },
    Shortcut {
        section: ShortcutSection::Navigation,
        label: "New workspace window",
        notes: "Opens an independent window that shares the same engine",
        contexts: WORKSPACE,
        needs_explicit_choice: false,
        actions: &[keys::<NewWindow>(&["cmd-shift-n"], &["ctrl-shift-n"])],
    },
    Shortcut {
        section: ShortcutSection::Navigation,
        label: "4-model Arena",
        notes: "Switches between Chat and Arena. With Quick Ask open, opens its prompt in Arena",
        contexts: WORKSPACE,
        needs_explicit_choice: false,
        actions: &[keys::<ToggleArenaMode>(&["cmd-shift-a"], &["ctrl-shift-a"])],
    },
    Shortcut {
        section: ShortcutSection::Navigation,
        label: "Settings",
        notes: "Opens the Settings workspace on the last section used. Move between sections with `Tab` and `↑` / `↓`, or open one from the Command Palette",
        contexts: WORKSPACE,
        needs_explicit_choice: false,
        actions: &[keys::<OpenSettings>(&["cmd-,"], &["ctrl-,"])],
    },
    Shortcut {
        section: ShortcutSection::Navigation,
        label: "Find in chat",
        notes: "Opens the find bar when the chat has messages. Focuses the sidebar filter when the sidebar has focus or the chat is empty",
        contexts: WORKSPACE,
        needs_explicit_choice: false,
        actions: &[keys::<FocusSearch>(&["cmd-f"], &["ctrl-f"])],
    },
    Shortcut {
        section: ShortcutSection::Navigation,
        label: "Search all chats",
        notes: "Opens full-text search across all chats",
        contexts: WORKSPACE,
        needs_explicit_choice: false,
        actions: &[keys::<OpenGlobalSearch>(
            &["cmd-shift-f"],
            &["ctrl-shift-f"],
        )],
    },
    Shortcut {
        section: ShortcutSection::Navigation,
        label: "Focus composer",
        notes: "Moves focus to the chat message composer",
        contexts: WORKSPACE,
        needs_explicit_choice: false,
        actions: &[keys::<FocusComposer>(&["cmd-l"], &["ctrl-l"])],
    },
    Shortcut {
        section: ShortcutSection::Navigation,
        label: "Toggle sidebar",
        notes: "Shows or collapses the chat sidebar",
        contexts: WORKSPACE,
        needs_explicit_choice: false,
        actions: &[keys::<ToggleSidebar>(&["cmd-b"], &["ctrl-b"])],
    },
    Shortcut {
        section: ShortcutSection::Navigation,
        label: "Toggle inspector",
        notes: "Shows or hides the Inspector (parameters, usage, MCP, branch map)",
        contexts: WORKSPACE,
        needs_explicit_choice: false,
        actions: &[keys::<ToggleInspector>(&["cmd-i"], &["ctrl-i"])],
    },
    Shortcut {
        section: ShortcutSection::Navigation,
        label: "Open Inspector Request tab",
        notes: "Opens the Inspector panel on the redacted Request tab for the active message",
        contexts: WORKSPACE,
        needs_explicit_choice: false,
        actions: &[keys::<OpenInspectorRequestTab>(&[], &[])],
    },
    Shortcut {
        section: ShortcutSection::Navigation,
        label: "Next / previous workspace region",
        notes: "Moves focus between the sidebar, chat messages, MCP request, composer, and Inspector",
        contexts: WORKSPACE,
        needs_explicit_choice: false,
        actions: &[
            keys::<CyclePaneNext>(&["f6"], &["f6"]),
            keys::<CyclePanePrev>(&["shift-f6"], &["shift-f6"]),
        ],
    },
    Shortcut {
        section: ShortcutSection::Navigation,
        label: "Keyboard shortcuts",
        notes: "Shows or hides the keyboard cheat sheet",
        contexts: WORKSPACE,
        needs_explicit_choice: false,
        actions: &[keys::<ToggleKeyboardCheatSheet>(&["cmd-/"], &["ctrl-/"])],
    },
    Shortcut {
        section: ShortcutSection::Navigation,
        label: "Dismiss overlay / cancel edit",
        notes: "Closes the open overlay, menu, or find bar, or cancels a pending delete confirmation. Otherwise cancels Edit & branch, then closes the artifact pane",
        contexts: WORKSPACE,
        needs_explicit_choice: false,
        actions: &[keys::<DismissOverlay>(&["escape"], &["escape"])],
    },
    Shortcut {
        section: ShortcutSection::Sidebar,
        label: "Archive / unarchive active chat",
        notes: "Archives the active chat, or restores it if already archived",
        contexts: WORKSPACE,
        needs_explicit_choice: false,
        actions: &[keys::<ArchiveActiveConversation>(&[], &[])],
    },
    Shortcut {
        section: ShortcutSection::Sidebar,
        label: "Toggle archived filter",
        notes: "Shows or hides archived chats in the sidebar and sidebar search",
        contexts: WORKSPACE,
        needs_explicit_choice: false,
        actions: &[keys::<ToggleArchivedFilter>(&[], &[])],
    },
    Shortcut {
        section: ShortcutSection::Sidebar,
        label: "Tag active chat",
        notes: "Opens the inline tag input for the active chat in the sidebar",
        contexts: WORKSPACE,
        needs_explicit_choice: false,
        actions: &[keys::<TagActiveConversation>(&[], &[])],
    },
    Shortcut {
        section: ShortcutSection::Sidebar,
        label: "Select all visible chats",
        notes: "Selects all visible chats in the sidebar for bulk actions",
        contexts: WORKSPACE,
        needs_explicit_choice: false,
        actions: &[keys::<SelectAllVisibleChats>(&[], &[])],
    },
    Shortcut {
        section: ShortcutSection::Sidebar,
        label: "Move folder up / down",
        notes: "Reorders the focused sidebar folder among its siblings while the sidebar list has focus",
        contexts: SIDEBAR_LIST,
        needs_explicit_choice: false,
        actions: &[
            keys::<MoveFolderUp>(&["alt-up"], &["alt-up"]),
            keys::<MoveFolderDown>(&["alt-down"], &["alt-down"]),
        ],
    },
    Shortcut {
        section: ShortcutSection::Sidebar,
        label: "Indent / outdent folder",
        notes: "Nests the focused sidebar folder under the folder above it or moves it up one level while the sidebar list has focus",
        contexts: SIDEBAR_LIST,
        needs_explicit_choice: false,
        actions: &[
            keys::<IndentFolder>(&["alt-right"], &["alt-right"]),
            keys::<OutdentFolder>(&["alt-left"], &["alt-left"]),
        ],
    },
    Shortcut {
        section: ShortcutSection::Composer,
        label: "Send prompt",
        notes: "Sends the chat or Arena prompt in either send-key mode. In Quick Ask, opens the exchange in a full chat",
        contexts: WORKSPACE,
        needs_explicit_choice: false,
        actions: &[keys::<SendPrompt>(&["cmd-enter"], &["ctrl-enter"])],
    },
    Shortcut {
        section: ShortcutSection::Composer,
        label: "Stop generation",
        notes: "Cancels the active chat, Arena, or Quick Ask stream, or a running branch compaction or title regeneration",
        contexts: WORKSPACE,
        // Stopping also denies a tool call that is waiting for approval.
        needs_explicit_choice: true,
        actions: &[keys::<StopGeneration>(&["cmd-."], &["ctrl-."])],
    },
    Shortcut {
        section: ShortcutSection::Composer,
        label: "Attach file",
        notes: "Opens the file picker and attaches files to the message",
        contexts: WORKSPACE,
        needs_explicit_choice: false,
        actions: &[keys::<AttachFile>(&["cmd-u"], &["ctrl-u"])],
    },
    Shortcut {
        section: ShortcutSection::Composer,
        label: "Start or stop dictation",
        notes: "Records into the draft and transcribes it. `Esc` discards. See [Voice](VOICE.md)",
        contexts: WORKSPACE,
        // It turns the microphone on.
        needs_explicit_choice: true,
        actions: &[keys::<ToggleDictation>(&["cmd-shift-l"], &["ctrl-shift-l"])],
    },
    Shortcut {
        section: ShortcutSection::Composer,
        label: "Paste raw text",
        notes: "Pastes into the focused composer without collapsing long text into a snippet attachment",
        contexts: WORKSPACE,
        needs_explicit_choice: false,
        actions: &[keys::<PasteRaw>(&["cmd-shift-v"], &["ctrl-shift-v"])],
    },
    Shortcut {
        section: ShortcutSection::Composer,
        label: "System prompt editor",
        notes: "Shows or hides the system prompt editor in the Inspector",
        contexts: WORKSPACE,
        needs_explicit_choice: false,
        actions: &[keys::<ToggleSystemPromptEditor>(
            &["cmd-shift-s"],
            &["ctrl-shift-s"],
        )],
    },
    Shortcut {
        section: ShortcutSection::Composer,
        label: "Context budget breakdown",
        notes: "Shows or hides token usage by system prompt, history, attachments, and draft",
        contexts: WORKSPACE,
        needs_explicit_choice: false,
        actions: &[keys::<ToggleContextBudget>(
            &["cmd-shift-b"],
            &["ctrl-shift-b"],
        )],
    },
    Shortcut {
        section: ShortcutSection::ToolApproval,
        label: "Approve tool call",
        notes: "Approves the first pending MCP tool call. Active in Chat while an approval card is waiting, no overlay is open, the composer is empty, and focus is in the composer or outside text inputs",
        contexts: PENDING_APPROVAL,
        needs_explicit_choice: true,
        actions: &[keys::<ApprovePendingTool>(&["cmd-enter"], &["ctrl-enter"])],
    },
    Shortcut {
        section: ShortcutSection::ToolApproval,
        label: "Deny tool call",
        notes: "Denies the first pending MCP tool call, under the same conditions",
        contexts: PENDING_APPROVAL,
        needs_explicit_choice: true,
        actions: &[keys::<DenyPendingTool>(
            &["cmd-backspace"],
            &["ctrl-backspace"],
        )],
    },
    Shortcut {
        section: ShortcutSection::Conversation,
        label: "Edit & branch",
        notes: "Loads your latest message and its attachments into the composer to create a sibling branch. Press `Esc` to cancel. An unsent draft is set aside and comes back after you cancel or send",
        contexts: WORKSPACE,
        needs_explicit_choice: false,
        actions: &[keys::<EditAndBranch>(&["cmd-e"], &["ctrl-e"])],
    },
    Shortcut {
        section: ShortcutSection::Conversation,
        label: "Regenerate last response",
        notes: "Regenerates the latest assistant reply on the active branch when idle",
        contexts: WORKSPACE,
        needs_explicit_choice: false,
        actions: &[keys::<RegenerateLastResponse>(&["cmd-r"], &["ctrl-r"])],
    },
    Shortcut {
        section: ShortcutSection::Conversation,
        label: "Copy last response",
        notes: "Copies the Markdown of the latest non-empty assistant reply",
        contexts: WORKSPACE,
        needs_explicit_choice: false,
        actions: &[keys::<CopyLastResponse>(
            &["cmd-shift-y"],
            &["ctrl-shift-y"],
        )],
    },
    Shortcut {
        section: ShortcutSection::Conversation,
        label: "Copy last code block",
        notes: "Copies the latest fenced code block from the active branch",
        contexts: WORKSPACE,
        needs_explicit_choice: false,
        actions: &[keys::<CopyLastCodeBlock>(
            &["cmd-shift-k"],
            &["ctrl-shift-k"],
        )],
    },
    Shortcut {
        section: ShortcutSection::Conversation,
        label: "Previous / next sibling branch",
        notes: "Switches the last branched message on the active path to its previous or next sibling",
        contexts: WORKSPACE,
        needs_explicit_choice: false,
        actions: &[
            keys::<PrevSiblingBranch>(&["cmd-alt-left"], &["ctrl-alt-left"]),
            keys::<NextSiblingBranch>(&["cmd-alt-right"], &["ctrl-alt-right"]),
        ],
    },
    Shortcut {
        section: ShortcutSection::Conversation,
        label: "Rename active chat",
        notes: "Opens inline rename for the active chat in the sidebar, or the focused sidebar row",
        contexts: WORKSPACE,
        needs_explicit_choice: false,
        actions: &[keys::<RenameActiveConversation>(&["f2"], &["f2"])],
    },
    Shortcut {
        section: ShortcutSection::Conversation,
        label: "Delete active chat",
        notes: "Asks for confirmation, then permanently deletes the active chat",
        contexts: WORKSPACE,
        needs_explicit_choice: true,
        actions: &[keys::<DeleteActiveConversation>(
            &["cmd-shift-backspace"],
            &["ctrl-shift-backspace"],
        )],
    },
    Shortcut {
        section: ShortcutSection::Conversation,
        label: "Compact & summarize branch",
        notes: "Summarizes the active branch into a new continuation branch",
        contexts: WORKSPACE,
        needs_explicit_choice: false,
        actions: &[keys::<CompactActiveBranch>(
            &["cmd-shift-m"],
            &["ctrl-shift-m"],
        )],
    },
    Shortcut {
        section: ShortcutSection::Conversation,
        label: "Regenerate title",
        notes: "Generates a new title for the chat",
        contexts: WORKSPACE,
        needs_explicit_choice: false,
        actions: &[keys::<RegenerateConversationTitle>(
            &["cmd-shift-r"],
            &["ctrl-shift-r"],
        )],
    },
    Shortcut {
        section: ShortcutSection::Conversation,
        label: "Select preset 1–9",
        notes: "Applies the preset assigned to that slot. See [Presets](#presets)",
        contexts: WORKSPACE,
        needs_explicit_choice: false,
        actions: &[
            keys::<SelectPreset1>(&["cmd-1"], &["ctrl-1"]),
            keys::<SelectPreset2>(&["cmd-2"], &["ctrl-2"]),
            keys::<SelectPreset3>(&["cmd-3"], &["ctrl-3"]),
            keys::<SelectPreset4>(&["cmd-4"], &["ctrl-4"]),
            keys::<SelectPreset5>(&["cmd-5"], &["ctrl-5"]),
            keys::<SelectPreset6>(&["cmd-6"], &["ctrl-6"]),
            keys::<SelectPreset7>(&["cmd-7"], &["ctrl-7"]),
            keys::<SelectPreset8>(&["cmd-8"], &["ctrl-8"]),
            keys::<SelectPreset9>(&["cmd-9"], &["ctrl-9"]),
        ],
    },
    Shortcut {
        section: ShortcutSection::Arena,
        label: "Toggle Arena blind mode",
        notes: "Hides or shows model names, badges, and costs in Arena until you vote or reveal",
        contexts: WORKSPACE,
        needs_explicit_choice: false,
        actions: &[keys::<ToggleArenaBlindMode>(&[], &[])],
    },
    Shortcut {
        section: ShortcutSection::Arena,
        label: "Reveal Arena models",
        notes: "Reveals hidden model names and metrics in a blind Arena session without voting",
        contexts: WORKSPACE,
        needs_explicit_choice: false,
        actions: &[keys::<RevealArenaModels>(&[], &[])],
    },
    Shortcut {
        section: ShortcutSection::Artifacts,
        label: "Toggle artifact pane",
        notes: "Shows or hides the artifact pane. The other keys in this table work while it is open",
        contexts: WORKSPACE,
        needs_explicit_choice: false,
        actions: &[keys::<ToggleArtifactPane>(
            &["cmd-shift-e"],
            &["ctrl-shift-e"],
        )],
    },
    Shortcut {
        section: ShortcutSection::Artifacts,
        label: "Cycle artifact view",
        notes: "Steps through the available code, unified diff, split diff, and preview views",
        contexts: WORKSPACE,
        needs_explicit_choice: false,
        actions: &[keys::<CycleArtifactViewMode>(
            &["cmd-shift-d"],
            &["ctrl-shift-d"],
        )],
    },
    Shortcut {
        section: ShortcutSection::Artifacts,
        label: "Previous / next artifact version",
        notes: "Steps through the revisions of the artifact",
        contexts: WORKSPACE,
        needs_explicit_choice: false,
        actions: &[
            keys::<PrevArtifactVersion>(&["cmd-["], &["ctrl-["]),
            keys::<NextArtifactVersion>(&["cmd-]"], &["ctrl-]"]),
        ],
    },
    Shortcut {
        section: ShortcutSection::Artifacts,
        label: "Previous / next diff hunk",
        notes: "Steps through the changes in the selected revision",
        contexts: WORKSPACE,
        needs_explicit_choice: false,
        actions: &[
            keys::<PrevDiffHunk>(&["alt-up"], &["alt-up"]),
            keys::<NextDiffHunk>(&["alt-down"], &["alt-down"]),
        ],
    },
    Shortcut {
        section: ShortcutSection::Artifacts,
        label: "Copy artifact",
        notes: "Copies the selected revision to the clipboard",
        contexts: WORKSPACE,
        needs_explicit_choice: false,
        actions: &[keys::<CopyActiveArtifact>(
            &["cmd-shift-c"],
            &["ctrl-shift-c"],
        )],
    },
    Shortcut {
        section: ShortcutSection::Appearance,
        label: "Toggle theme",
        notes: "Switches between Shale Dark and Shale Light",
        contexts: WORKSPACE,
        needs_explicit_choice: false,
        actions: &[keys::<ToggleTheme>(&["cmd-shift-t"], &["ctrl-shift-t"])],
    },
    Shortcut {
        section: ShortcutSection::Appearance,
        label: "Performance chip",
        notes: "Shows or hides live memory and frame rate in the title bar",
        contexts: WORKSPACE,
        needs_explicit_choice: false,
        actions: &[keys::<TogglePerfChip>(&["cmd-shift-p"], &["ctrl-shift-p"])],
    },
    Shortcut {
        section: ShortcutSection::Appearance,
        label: "Zoom in",
        notes: "Increases the interface font size",
        contexts: WORKSPACE,
        needs_explicit_choice: false,
        actions: &[keys::<ZoomIn>(&["cmd-=", "cmd-+"], &["ctrl-=", "ctrl-+"])],
    },
    Shortcut {
        section: ShortcutSection::Appearance,
        label: "Zoom out",
        notes: "Decreases the interface font size",
        contexts: WORKSPACE,
        needs_explicit_choice: false,
        actions: &[keys::<ZoomOut>(&["cmd--"], &["ctrl--"])],
    },
    Shortcut {
        section: ShortcutSection::Appearance,
        label: "Reset zoom",
        notes: "Restores the default interface font size",
        contexts: WORKSPACE,
        needs_explicit_choice: false,
        actions: &[keys::<ZoomReset>(&["cmd-0"], &["ctrl-0"])],
    },
    // The context keeps these keys recordable while Settings captures a global shortcut.
    Shortcut {
        section: ShortcutSection::MacApp,
        label: "About Shale",
        notes: "Shows the version. In the Shale menu and the Command Palette",
        contexts: WORKSPACE,
        needs_explicit_choice: false,
        actions: &[keys::<About>(&[], &[])],
    },
    Shortcut {
        section: ShortcutSection::MacApp,
        label: "Hide Shale",
        notes: "Hides every Shale window",
        contexts: WORKSPACE,
        needs_explicit_choice: false,
        actions: &[keys::<Hide>(&["cmd-h"], &[])],
    },
    Shortcut {
        section: ShortcutSection::MacApp,
        label: "Hide others",
        notes: "Hides all other apps",
        contexts: WORKSPACE,
        needs_explicit_choice: false,
        actions: &[keys::<HideOthers>(&["cmd-alt-h"], &[])],
    },
    Shortcut {
        section: ShortcutSection::MacApp,
        label: "Show all apps",
        notes: "Shows hidden apps again. In the Shale menu and the Command Palette",
        contexts: WORKSPACE,
        needs_explicit_choice: false,
        actions: &[keys::<ShowAll>(&[], &[])],
    },
    Shortcut {
        section: ShortcutSection::MacApp,
        label: "Quit Shale",
        notes: "Closes all windows and quits",
        contexts: WORKSPACE,
        needs_explicit_choice: true,
        actions: &[keys::<Quit>(&["cmd-q"], &[])],
    },
    Shortcut {
        section: ShortcutSection::MacApp,
        label: "Minimize window",
        notes: "Minimizes the active window to the Dock",
        contexts: WORKSPACE,
        needs_explicit_choice: false,
        actions: &[keys::<Minimize>(&["cmd-m"], &[])],
    },
    Shortcut {
        section: ShortcutSection::MacApp,
        label: "Zoom window",
        notes: "Switches the active window between its own size and the size of the screen. In the Window menu and the Command Palette",
        contexts: WORKSPACE,
        needs_explicit_choice: false,
        actions: &[keys::<ZoomWindow>(&[], &[])],
    },
    Shortcut {
        section: ShortcutSection::MacApp,
        label: "Bring all to front",
        notes: "Raises every Shale window. In the Window menu and the Command Palette",
        contexts: WORKSPACE,
        needs_explicit_choice: false,
        actions: &[keys::<BringAllToFront>(&[], &[])],
    },
    Shortcut {
        section: ShortcutSection::MacApp,
        label: "Shale documentation",
        notes: "Opens the documentation in the browser. In the Help menu and the Command Palette",
        contexts: WORKSPACE,
        needs_explicit_choice: false,
        actions: &[keys::<OpenDocumentation>(&[], &[])],
    },
];

/// Formats a GPUI keystroke for display, for example `cmd-shift-k` as `⌘⇧K`, or `ctrl-shift-k` as
/// `Ctrl+Shift+K` when `mac` is false. Modifiers are emitted in canonical `cmd`, `ctrl`, `alt`,
/// `shift`, `fn` order regardless of input ordering.
pub(crate) fn format_keystroke(keystroke: &str, mac: bool) -> String {
    let mut out = String::new();
    let mut key = keystroke;
    let (mut cmd, mut ctrl, mut alt, mut shift, mut func) = (false, false, false, false, false);
    // Strip modifiers from the front so that the `-` key itself (`cmd--`) is left intact.
    'modifiers: loop {
        for (prefix, flag) in [
            ("cmd-", &mut cmd),
            ("ctrl-", &mut ctrl),
            ("alt-", &mut alt),
            ("shift-", &mut shift),
            ("fn-", &mut func),
        ] {
            if let Some(rest) = key.strip_prefix(prefix) {
                *flag = true;
                key = rest;
                continue 'modifiers;
            }
        }
        break;
    }
    for (active, glyph, text) in [
        (cmd, "⌘", "Cmd+"),
        (ctrl, "⌃", "Ctrl+"),
        (alt, "⌥", "Alt+"),
        (shift, "⇧", "Shift+"),
        (func, "Fn+", "Fn+"),
    ] {
        if active {
            out.push_str(if mac { glyph } else { text });
        }
    }
    match key {
        "enter" => out.push_str(if mac { "↵" } else { "Enter" }),
        "backspace" => out.push_str(if mac { "⌫" } else { "Backspace" }),
        "up" => out.push_str(if mac { "↑" } else { "Up" }),
        "down" => out.push_str(if mac { "↓" } else { "Down" }),
        "left" => out.push_str(if mac { "←" } else { "Left" }),
        "right" => out.push_str(if mac { "→" } else { "Right" }),
        "escape" => out.push_str("Esc"),
        "space" => out.push_str("Space"),
        _ => out.push_str(&key.to_uppercase()),
    }
    out
}

/// Marker attached to every binding managed by Shale so reloads preserve `gpui-kit` bindings.
const SHALE_KEYBINDING_META: KeyBindingMetaIndex = KeyBindingMetaIndex(0x5348_414C);

/// Global storing keymap overrides loaded from an optional `keymap.json` file at startup.
struct FileKeymapOverrides(Vec<KeymapOverrideBlock>);

impl gpui_kit::Global for FileKeymapOverrides {}

/// Non-fatal problem found while loading a keymap override entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeymapIssue {
    pub message: String,
}

const fn current_os() -> OperatingSystem {
    #[cfg(target_os = "macos")]
    {
        OperatingSystem::Mac
    }
    #[cfg(target_os = "windows")]
    {
        OperatingSystem::Windows
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        OperatingSystem::Linux
    }
}

/// Stores the overrides loaded from `keymap.json` so all windows merge them under `AppPreferences::keybindings`.
pub fn set_file_keymap_overrides(cx: &mut App, overrides: Vec<KeymapOverrideBlock>) {
    cx.set_global(FileKeymapOverrides(overrides));
}

/// Returns the overrides loaded from `keymap.json`, if any were installed at startup.
#[must_use]
pub fn file_keymap_overrides(cx: &App) -> Vec<KeymapOverrideBlock> {
    cx.try_global::<FileKeymapOverrides>()
        .map(|global| global.0.clone())
        .unwrap_or_default()
}

/// Returns `true` when `overrides` explicitly overrides `action_name`.
#[must_use]
pub(crate) fn action_is_overridden(overrides: &[KeymapOverrideBlock], action_name: &str) -> bool {
    keymap_overrides_action(overrides, action_name)
}

fn default_action_keys_and_contexts(
    action_name: &str,
) -> Option<(&'static [&'static str], Vec<Keystroke>)> {
    let is_mac = cfg!(target_os = "macos");
    let shortcut = SHORTCUTS.iter().find(|s| s.contains(action_name))?;
    let action_keys = shortcut.actions.iter().find(|a| a.name() == action_name)?;
    let os = current_os();
    let default_keys: Vec<_> = action_keys
        .keystrokes(is_mac)
        .iter()
        .filter_map(|raw| Keystroke::parse_with_os(raw, os).ok())
        .collect();
    if default_keys.is_empty() {
        return None;
    }
    Some((shortcut.contexts, default_keys))
}

/// Returns `true` when `a` and `b` are intentionally co-bound across distinct contexts so
/// sharing a keystroke is permitted and one action's binding does not shadow the other.
fn actions_may_share_chord(a: &str, b: &str) -> bool {
    matches!(
        (a, b),
        ("shale::SendPrompt", "shale::ApprovePendingTool")
            | ("shale::ApprovePendingTool", "shale::SendPrompt")
            | ("shale::PrevDiffHunk", "shale::MoveFolderUp")
            | ("shale::MoveFolderUp", "shale::PrevDiffHunk")
            | ("shale::NextDiffHunk", "shale::MoveFolderDown")
            | ("shale::MoveFolderDown", "shale::NextDiffHunk")
    )
}

/// Returns `true` when GPUI treats `superset_ctx` as a superset of `target_ctx` (matching
/// `Keymap::bindings_for_action`'s `NoAction` / `Unbind` context check).
fn context_predicate_is_superset(superset_ctx: &str, target_ctx: &str) -> bool {
    if superset_ctx == target_ctx {
        return true;
    }
    let (Ok(sup), Ok(target)) = (
        KeyBindingContextPredicate::parse(superset_ctx),
        KeyBindingContextPredicate::parse(target_ctx),
    ) else {
        return false;
    };
    sup.is_superset(&target)
}

/// Returns the `(context, keystroke)` pairs that `action_name` inherits from `file_overrides`
/// and built-in defaults (excluding user preference overrides).
pub(crate) fn underlying_action_bindings(
    file_overrides: &[KeymapOverrideBlock],
    action_name: &str,
) -> Vec<(String, Keystroke)> {
    let os = current_os();
    let platform = Platform::current();

    let mut file_entries: Vec<(String, Keystroke)> = Vec::new();
    let mut file_overridden = false;
    let mut file_unbinds: Vec<(String, Keystroke, Option<String>)> = Vec::new();
    let mut other_file_entries: Vec<(String, Keystroke, String)> = Vec::new();

    for block in file_overrides {
        let explicit_ctx = block.context.as_deref();
        let block_ctx = block.effective_context();
        for (raw_key, target) in &block.bindings {
            let Ok(ks) = Keystroke::parse_with_os(raw_key, os) else {
                continue;
            };
            match target {
                KeymapBindingTarget::NoAction => {
                    file_entries.retain(|(ctx, existing)| {
                        !(context_predicate_is_superset(block_ctx, ctx)
                            && keystrokes_equivalent(existing, &ks, platform))
                    });
                    other_file_entries.retain(|(ctx, existing, _)| {
                        !(context_predicate_is_superset(block_ctx, ctx)
                            && keystrokes_equivalent(existing, &ks, platform))
                    });
                    file_unbinds.push((block_ctx.to_owned(), ks, None));
                }
                KeymapBindingTarget::Unbind(unbound_action) => {
                    if unbound_action == action_name {
                        file_entries.retain(|(ctx, existing)| {
                            !(context_predicate_is_superset(block_ctx, ctx)
                                && keystrokes_equivalent(existing, &ks, platform))
                        });
                    }
                    other_file_entries.retain(|(ctx, existing, other_action)| {
                        !(other_action == unbound_action
                            && context_predicate_is_superset(block_ctx, ctx)
                            && keystrokes_equivalent(existing, &ks, platform))
                    });
                    file_unbinds.push((block_ctx.to_owned(), ks, Some(unbound_action.clone())));
                }
                KeymapBindingTarget::Action(name) => {
                    let contexts: Vec<&str> = if explicit_ctx.is_none()
                        && let Some(defaults) = shortcut_contexts_for_action(name)
                    {
                        defaults.to_vec()
                    } else {
                        vec![block_ctx]
                    };
                    if name == action_name {
                        file_overridden = true;
                        for ctx in contexts {
                            file_entries.push((ctx.to_owned(), ks.clone()));
                        }
                    } else {
                        for ctx in contexts {
                            other_file_entries.push((ctx.to_owned(), ks.clone(), name.clone()));
                        }
                    }
                }
            }
        }
    }

    if file_overridden {
        return file_entries;
    }

    let Some((contexts, default_keys)) = default_action_keys_and_contexts(action_name) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for &ctx in contexts {
        for ks in &default_keys {
            let unbound_in_file = file_unbinds.iter().any(|(u_ctx, u_ks, u_action)| {
                u_action.as_deref().is_none_or(|a| a == action_name)
                    && context_predicate_is_superset(u_ctx, ctx)
                    && keystrokes_equivalent(u_ks, ks, platform)
            });
            let shadowed_in_file = other_file_entries.iter().any(|(o_ctx, o_ks, o_action)| {
                !actions_may_share_chord(action_name, o_action)
                    && context_predicate_is_superset(o_ctx, ctx)
                    && keystrokes_equivalent(o_ks, ks, platform)
            });
            if !unbound_in_file && !shadowed_in_file {
                out.push((ctx.to_owned(), ks.clone()));
            }
        }
    }
    out
}

/// Unbinds `action_name` in user preference `overrides` by removing any custom override targeting
/// `action_name` and writing action-targeted [`KeymapBindingTarget::Unbind`] entries for any
/// underlying `keymap.json` or built-in default chords in their applicable contexts.
pub(crate) fn unbind_action_in_overrides(
    overrides: &mut Vec<KeymapOverrideBlock>,
    file_overrides: &[KeymapOverrideBlock],
    action_name: &str,
) {
    reset_action_keybinding(overrides, action_name);
    for (ctx, ks) in underlying_action_bindings(file_overrides, action_name) {
        let opt_ctx = (ctx != DEFAULT_KEYMAP_CONTEXT).then_some(ctx.as_str());
        let token = keystroke_to_token(&ks);
        set_action_unbind(overrides, opt_ctx, action_name, &token);
    }
}

/// Returns `true` when `overrides` explicitly unbinds one of `action_name`'s underlying chords
/// (from `file_overrides` or built-in defaults).
#[must_use]
pub(crate) fn action_unbound_by(
    overrides: &[KeymapOverrideBlock],
    file_overrides: &[KeymapOverrideBlock],
    action_name: &str,
) -> bool {
    let underlying = underlying_action_bindings(file_overrides, action_name);
    if underlying.is_empty() {
        return false;
    }
    let os = current_os();
    let platform = Platform::current();
    overrides.iter().any(|block| {
        let block_ctx = block.effective_context();
        block.bindings.iter().any(|(raw_key, target)| {
            let targets_action = match target {
                KeymapBindingTarget::NoAction => true,
                KeymapBindingTarget::Unbind(u) => u == action_name,
                KeymapBindingTarget::Action(_) => false,
            };
            targets_action
                && Keystroke::parse_with_os(raw_key, os).is_ok_and(|ks| {
                    underlying.iter().any(|(u_ctx, u_ks)| {
                        context_predicate_is_superset(block_ctx, u_ctx)
                            && keystrokes_equivalent(u_ks, &ks, platform)
                    })
                })
        })
    })
}

/// Returns `true` when `overrides` disables all of `action_name`'s default chords (either via
/// `null` / `Unbind` or by reassigning its default keystrokes to another non-co-bound action).
#[must_use]
pub(crate) fn action_default_disabled_by(
    overrides: &[KeymapOverrideBlock],
    action_name: &str,
) -> bool {
    default_action_keys_and_contexts(action_name).is_some()
        && underlying_action_bindings(overrides, action_name).is_empty()
}

/// Returns `true` when `overrides` explicitly unbinds one of `action_name`'s default chords.
#[cfg(test)]
#[must_use]
pub(crate) fn action_default_unbound_by(
    overrides: &[KeymapOverrideBlock],
    action_name: &str,
) -> bool {
    action_unbound_by(overrides, &[], action_name)
}

/// Returns other actions (excluding `excluded_action` and any action already bound in
/// `existing_overrides`) whose underlying bindings would be disabled by a blanket `NoAction`
/// at `(block_ctx, ks)`.
fn other_underlying_actions_disabled_by_no_action(
    existing_overrides: &[KeymapOverrideBlock],
    file_overrides: &[KeymapOverrideBlock],
    excluded_action: &str,
    block_ctx: &str,
    ks: &Keystroke,
    platform: Platform,
) -> Vec<(String, String, Keystroke)> {
    let mut preserved = Vec::new();
    for shortcut in SHORTCUTS {
        for action_keys in shortcut.actions {
            let other_name = action_keys.name();
            if other_name == excluded_action
                || keymap_overrides_action(existing_overrides, other_name)
            {
                continue;
            }
            for (u_ctx, u_ks) in underlying_action_bindings(file_overrides, other_name) {
                if context_predicate_is_superset(block_ctx, &u_ctx)
                    && keystrokes_equivalent(&u_ks, ks, platform)
                {
                    preserved.push((u_ctx, other_name.to_owned(), u_ks));
                }
            }
        }
    }
    preserved
}

/// Removes targeted unbinds for `action_name` and any legacy `NoAction` entries matching
/// `action_name`'s underlying chords (from `file_overrides` or built-in defaults).
///
/// If a legacy blanket `NoAction` entry also disabled another action, that other action's unbind
/// is preserved as an action-targeted [`KeymapBindingTarget::Unbind`] so resetting or rebinding
/// `action_name` never silently resurrects an unrelated unbound action.
pub(crate) fn clear_action_unbinds(
    overrides: &mut Vec<KeymapOverrideBlock>,
    file_overrides: &[KeymapOverrideBlock],
    action_name: &str,
) {
    let underlying = underlying_action_bindings(file_overrides, action_name);
    let os = current_os();
    let platform = Platform::current();
    let has_no_action = overrides
        .iter()
        .any(|b| b.bindings.values().any(KeymapBindingTarget::is_no_action));
    let snapshot = if has_no_action {
        overrides.clone()
    } else {
        Vec::new()
    };
    let mut preserved_unbinds: Vec<(String, String, Keystroke)> = Vec::new();

    for block in overrides.iter_mut() {
        let block_ctx = block.effective_context().to_owned();
        block.bindings.retain(|raw_key, target| match target {
            KeymapBindingTarget::Action(_) => true,
            KeymapBindingTarget::Unbind(u) => u != action_name,
            KeymapBindingTarget::NoAction => {
                let matched = Keystroke::parse_with_os(raw_key, os).is_ok_and(|ks| {
                    let hit = underlying.iter().any(|(u_ctx, u_ks)| {
                        context_predicate_is_superset(&block_ctx, u_ctx)
                            && keystrokes_equivalent(u_ks, &ks, platform)
                    });
                    if hit {
                        preserved_unbinds.extend(other_underlying_actions_disabled_by_no_action(
                            &snapshot,
                            file_overrides,
                            action_name,
                            &block_ctx,
                            &ks,
                            platform,
                        ));
                    }
                    hit
                });
                !matched
            }
        });
    }
    for (ctx, other_action, ks) in preserved_unbinds {
        let opt_ctx = (ctx != DEFAULT_KEYMAP_CONTEXT).then_some(ctx.as_str());
        set_action_unbind(overrides, opt_ctx, &other_action, &keystroke_to_token(&ks));
    }
    sanitize_keymap_overrides(overrides);
}

/// Removes any targeted unbind for `action_name` or legacy `NoAction` matching `token` in contexts
/// that would shadow `action_name`, preserving targeted unbinds for all other actions (and
/// upgrading any removed legacy `NoAction` into targeted unbinds for other actions it disabled).
pub(crate) fn clear_keystroke_unbind_for_action(
    overrides: &mut Vec<KeymapOverrideBlock>,
    file_overrides: &[KeymapOverrideBlock],
    action_name: &str,
    token: &str,
) {
    let os = current_os();
    let platform = Platform::current();
    let Ok(target_ks) = Keystroke::parse_with_os(token, os) else {
        return;
    };
    let contexts = shortcut_contexts_for_action(action_name).unwrap_or(WORKSPACE);
    let has_no_action = overrides
        .iter()
        .any(|b| b.bindings.values().any(KeymapBindingTarget::is_no_action));
    let snapshot = if has_no_action {
        overrides.clone()
    } else {
        Vec::new()
    };
    let mut preserved_unbinds: Vec<(String, String, Keystroke)> = Vec::new();

    for block in overrides.iter_mut() {
        let block_ctx = block.effective_context().to_owned();
        if contexts
            .iter()
            .any(|ctx| context_predicate_is_superset(&block_ctx, ctx))
        {
            block.bindings.retain(|raw_key, target| match target {
                KeymapBindingTarget::Action(_) => true,
                KeymapBindingTarget::Unbind(u) => {
                    !(u == action_name
                        && Keystroke::parse_with_os(raw_key, os)
                            .is_ok_and(|ks| keystrokes_equivalent(&target_ks, &ks, platform)))
                }
                KeymapBindingTarget::NoAction => {
                    let matched = Keystroke::parse_with_os(raw_key, os).is_ok_and(|ks| {
                        let eq = keystrokes_equivalent(&target_ks, &ks, platform);
                        if eq {
                            preserved_unbinds.extend(
                                other_underlying_actions_disabled_by_no_action(
                                    &snapshot,
                                    file_overrides,
                                    action_name,
                                    &block_ctx,
                                    &ks,
                                    platform,
                                ),
                            );
                        }
                        eq
                    });
                    !matched
                }
            });
        }
    }
    for (ctx, other_action, ks) in preserved_unbinds {
        let opt_ctx = (ctx != DEFAULT_KEYMAP_CONTEXT).then_some(ctx.as_str());
        set_action_unbind(overrides, opt_ctx, &other_action, &keystroke_to_token(&ks));
    }
    sanitize_keymap_overrides(overrides);
}

/// Removes explicit unbind entries matching `action_name`'s default chords in applicable contexts.
#[cfg(test)]
pub(crate) fn clear_action_default_unbinds(
    overrides: &mut Vec<KeymapOverrideBlock>,
    action_name: &str,
) {
    clear_action_unbinds(overrides, &[], action_name);
}

/// Serializes a GPUI `Keystroke` into canonical lowercase GPUI binding syntax (e.g. `cmd-alt-b`
/// or `ctrl-alt-b`), matching `format_keystroke` modifier order (`cmd`, `ctrl`, `alt`, `shift`, `fn`).
pub(crate) fn keystroke_to_token(ks: &Keystroke) -> String {
    let mut parts: Vec<&str> = Vec::with_capacity(6);
    if ks.modifiers.platform {
        parts.push("cmd");
    }
    if ks.modifiers.control {
        parts.push("ctrl");
    }
    if ks.modifiers.alt {
        parts.push("alt");
    }
    if ks.modifiers.shift {
        parts.push("shift");
    }
    if ks.modifiers.function {
        parts.push("fn");
    }
    parts.push(&ks.key);
    parts.join("-")
}

/// Formats a live `KeyBinding` using Shale's display conventions.
fn format_binding(binding: &KeyBinding, mac: bool) -> String {
    binding
        .keystrokes()
        .iter()
        .map(|ks| format_keystroke(&keystroke_to_token(ks.inner()), mac))
        .collect::<Vec<_>>()
        .join(" ")
}

/// Formats `mac` or `other`, whichever applies to the platform Shale was built for.
pub(crate) fn platform_keystroke_label(mac: &str, other: &str) -> String {
    let is_mac = cfg!(target_os = "macos");
    format_keystroke(if is_mac { mac } else { other }, is_mac)
}

/// Returns the formatted default primary key for `action_name`, if it has a default binding.
pub(crate) fn default_shortcut_label(action_name: &str) -> Option<String> {
    let is_mac = cfg!(target_os = "macos");
    SHORTCUTS
        .iter()
        .flat_map(|shortcut| shortcut.actions)
        .find(|keys| keys.name() == action_name)
        .and_then(|keys| keys.keystrokes(is_mac).first())
        .map(|keystroke| format_keystroke(keystroke, is_mac))
}

#[derive(Default)]
struct ShortcutLabelCache {
    keymap: std::rc::Weak<std::cell::RefCell<gpui_kit::Keymap>>,
    version: gpui_kit::KeymapVersion,
    labels: std::collections::HashMap<&'static str, Option<String>>,
}

/// Returns the highest-precedence active shortcut label for `action` from the live GPUI keymap.
/// Returns `None` when `action` currently has no active binding.
pub(crate) fn live_shortcut_label(cx: &App, action: &dyn Action) -> Option<String> {
    use std::cell::RefCell;

    thread_local! {
        static CACHE: RefCell<ShortcutLabelCache> = RefCell::new(ShortcutLabelCache::default());
    }

    let keymap_rc = cx.key_bindings();
    let keymap = keymap_rc.borrow();
    let version = keymap.version();
    let action_name = action.name();

    CACHE.with(|cache| {
        let mut cache = cache.borrow_mut();
        let same_keymap = cache
            .keymap
            .upgrade()
            .is_some_and(|prev| Rc::ptr_eq(&prev, &keymap_rc));
        if !same_keymap || cache.version != version {
            cache.keymap = Rc::downgrade(&keymap_rc);
            cache.version = version;
            cache.labels.clear();
        }
        if let Some(cached) = cache.labels.get(action_name) {
            return cached.clone();
        }
        let is_mac = cfg!(target_os = "macos");
        let label = keymap
            .bindings_for_action(action)
            .next_back()
            .map(|binding| format_binding(binding, is_mac));
        cache.labels.insert(action_name, label.clone());
        label
    })
}

/// Returns the live shortcut label for preset slot `1..=9`.
pub(crate) fn live_preset_slot_label(cx: &App, slot: u8) -> Option<String> {
    match slot {
        1 => live_shortcut_label(cx, &SelectPreset1),
        2 => live_shortcut_label(cx, &SelectPreset2),
        3 => live_shortcut_label(cx, &SelectPreset3),
        4 => live_shortcut_label(cx, &SelectPreset4),
        5 => live_shortcut_label(cx, &SelectPreset5),
        6 => live_shortcut_label(cx, &SelectPreset6),
        7 => live_shortcut_label(cx, &SelectPreset7),
        8 => live_shortcut_label(cx, &SelectPreset8),
        9 => live_shortcut_label(cx, &SelectPreset9),
        _ => None,
    }
}

/// Returns formatted deduplicated labels for all active bindings of `action` in the live GPUI keymap.
pub(crate) fn live_action_key_labels(cx: &App, action: &dyn Action) -> Vec<String> {
    let is_mac = cfg!(target_os = "macos");
    let keymap = cx.key_bindings();
    let keymap = keymap.borrow();
    let mut labels = Vec::new();
    for binding in keymap.bindings_for_action(action) {
        let label = format_binding(binding, is_mac);
        if !labels.contains(&label) {
            labels.push(label);
        }
    }
    labels
}

/// Returns the formatted live shortcut label for a grouped [`Shortcut`] row in the cheat sheet.
pub(crate) fn live_shortcut_row_label(cx: &App, shortcut: &Shortcut) -> Option<String> {
    let mut labels = Vec::new();
    for action_keys in shortcut.actions {
        for label in live_action_key_labels(cx, (action_keys.build)().as_ref()) {
            if !labels.contains(&label) {
                labels.push(label);
            }
        }
    }
    match labels.as_slice() {
        [] => None,
        // Keep the default preset range compact unless the count/order changed.
        [first, .., last]
            if shortcut.actions.len() > 2
                && labels.len() == shortcut.actions.len()
                && shortcut.keys_label(cfg!(target_os = "macos"))
                    == Some(format!("{first} – {last}")) =>
        {
            Some(format!("{first} – {last}"))
        }
        _ => Some(labels.join(" / ")),
    }
}

/// Whether the Command Palette must leave `action` unselected until the user moves to it.
pub(crate) fn needs_explicit_choice(action: &dyn Action) -> bool {
    SHORTCUTS
        .iter()
        .any(|shortcut| shortcut.needs_explicit_choice && shortcut.contains(action.name()))
}

/// Returns the display label for an action row in Settings → Keybindings.
pub(crate) fn display_label_for_action(shortcut: &Shortcut, action_name: &str) -> String {
    if shortcut.actions.len() == 1 {
        shortcut.label.to_owned()
    } else {
        action_label(action_name)
    }
}

/// Returns the Settings → Keyboard shortcuts display label for `action_name`.
pub(crate) fn display_label_for_action_name(action_name: &str) -> String {
    SHORTCUTS
        .iter()
        .find(|shortcut| shortcut.contains(action_name))
        .map_or_else(
            || action_label(action_name),
            |shortcut| display_label_for_action(shortcut, action_name),
        )
}

/// Registers Shale's default keyboard shortcut map with GPUI.
///
/// Call once during application startup after `gpui_kit::init(cx)`.
pub fn register_keybindings(cx: &mut App) {
    let _ = apply_keybindings(cx, &[]);
}

/// Replaces Shale's bindings in GPUI's keymap with defaults plus `overrides`, preserving
/// all bindings owned by `gpui-kit` or external callers.
///
/// Invalid contexts, unknown action names, and unparsable keystrokes never panic; they are
/// skipped and returned as [`KeymapIssue`]s so callers can surface them as notifications.
pub fn apply_keybindings(cx: &mut App, overrides: &[KeymapOverrideBlock]) -> Vec<KeymapIssue> {
    let (shale_bindings, issues) = build_keybindings_with_overrides(cx, overrides);
    let preserved: Vec<KeyBinding> = cx
        .key_bindings()
        .borrow()
        .bindings()
        .filter(|binding| binding.meta() != Some(SHALE_KEYBINDING_META))
        .cloned()
        .collect();
    cx.clear_key_bindings();
    cx.bind_keys(preserved);
    cx.bind_keys(shale_bindings);
    #[cfg(target_os = "macos")]
    crate::menus::refresh_app_menus(cx);
    issues
}

fn shortcut_contexts_for_action(action_name: &str) -> Option<&'static [&'static str]> {
    SHORTCUTS
        .iter()
        .find(|shortcut| shortcut.contains(action_name))
        .map(|shortcut| shortcut.contexts)
}

/// Returns the `KeymapOverrideBlock.context` to use when recording a single-chord override for
/// `action_name` from Settings → Keyboard shortcuts.
///
/// Single-context non-default actions (such as `Shale > ShaleSidebarList` for sidebar folder
/// moves) use their explicit context so their chords never collide in the default `Shale` block
/// with workspace-wide bindings or unbinds (such as `PrevDiffHunk` / `NextDiffHunk`).
/// Multi-context actions keep `None` so `build_keybindings_with_overrides` expands them across
/// all of their default contexts.
pub(crate) fn override_context_for_action(action_name: &str) -> Option<&'static str> {
    match shortcut_contexts_for_action(action_name) {
        Some([ctx]) if *ctx != DEFAULT_KEYMAP_CONTEXT => Some(*ctx),
        _ => None,
    }
}

fn parse_context_predicate(context: &str) -> Result<Rc<KeyBindingContextPredicate>, KeymapIssue> {
    KeyBindingContextPredicate::parse(context)
        .map(Rc::new)
        .map_err(|err| KeymapIssue {
            message: format!("Invalid keymap context '{context}': {err}"),
        })
}

enum BuiltBindingKind {
    Action(String),
    NoAction,
    Unbind(String),
}

struct BuiltBinding {
    binding: KeyBinding,
    kind: BuiltBindingKind,
    context: String,
}

fn binding_keystrokes_equivalent(a: &KeyBinding, b: &KeyBinding, platform: Platform) -> bool {
    let aks = a.keystrokes();
    let bks = b.keystrokes();
    aks.len() == bks.len()
        && aks
            .iter()
            .zip(bks.iter())
            .all(|(ak, bk)| keystrokes_equivalent(ak.inner(), bk.inner(), platform))
}

/// Ensures `ApprovePendingTool` / `DenyPendingTool` bindings stay ordered after `SendPrompt`
/// bindings with equivalent keystrokes unless an intervening unbind disables that specific entry.
fn enforce_tool_approval_precedence(
    entries: Vec<BuiltBinding>,
    platform: Platform,
) -> Vec<KeyBinding> {
    let mut move_after: Vec<Vec<usize>> = vec![Vec::new(); entries.len()];
    let mut moved = vec![false; entries.len()];
    for (i, entry) in entries.iter().enumerate() {
        let BuiltBindingKind::Action(ref action_name) = entry.kind else {
            continue;
        };
        if !matches!(
            action_name.as_str(),
            "shale::ApprovePendingTool" | "shale::DenyPendingTool"
        ) {
            continue;
        }
        let mut target: Option<usize> = None;
        for (j, later) in entries.iter().enumerate().skip(i + 1) {
            if !binding_keystrokes_equivalent(&entry.binding, &later.binding, platform) {
                continue;
            }
            let disables_entry = match &later.kind {
                BuiltBindingKind::NoAction => {
                    context_predicate_is_superset(&later.context, &entry.context)
                }
                BuiltBindingKind::Unbind(u) => {
                    u == action_name
                        && context_predicate_is_superset(&later.context, &entry.context)
                }
                BuiltBindingKind::Action(_) => false,
            };
            if disables_entry {
                break;
            }
            if matches!(&later.kind, BuiltBindingKind::Action(name) if name == "shale::SendPrompt")
            {
                target = Some(j);
            }
        }
        if let Some(j) = target {
            move_after[j].push(i);
            moved[i] = true;
        }
    }

    let mut out = Vec::with_capacity(entries.len());
    for (idx, entry) in entries.iter().enumerate() {
        if !moved[idx] {
            out.push(entry.binding.clone());
        }
        for &moved_idx in &move_after[idx] {
            out.push(entries[moved_idx].binding.clone());
        }
    }
    out
}

fn build_keybindings_with_overrides(
    cx: &App,
    overrides: &[KeymapOverrideBlock],
) -> (Vec<KeyBinding>, Vec<KeymapIssue>) {
    let mut issues = Vec::new();
    let mut overridden_actions: HashSet<String> = HashSet::new();
    let mut override_entries: Vec<BuiltBinding> = Vec::new();

    for block in overrides {
        let explicit_context = block.context.as_deref();
        let block_context = block.effective_context();
        let block_predicate = match parse_context_predicate(block_context) {
            Ok(predicate) => predicate,
            Err(issue) => {
                issues.push(issue);
                continue;
            }
        };

        for (raw_keystroke, target) in &block.bindings {
            match target {
                KeymapBindingTarget::NoAction => match KeyBinding::load(
                    raw_keystroke,
                    Box::new(NoAction),
                    Some(Rc::clone(&block_predicate)),
                    false,
                    None,
                    cx,
                ) {
                    Ok(binding) => override_entries.push(BuiltBinding {
                        binding: binding.with_meta(SHALE_KEYBINDING_META),
                        kind: BuiltBindingKind::NoAction,
                        context: block_context.to_owned(),
                    }),
                    Err(err) => issues.push(KeymapIssue {
                        message: format!("Invalid keystroke '{raw_keystroke}': {err}"),
                    }),
                },
                KeymapBindingTarget::Unbind(target_action) => match KeyBinding::load(
                    raw_keystroke,
                    Box::new(Unbind(target_action.clone().into())),
                    Some(Rc::clone(&block_predicate)),
                    false,
                    None,
                    cx,
                ) {
                    Ok(binding) => override_entries.push(BuiltBinding {
                        binding: binding.with_meta(SHALE_KEYBINDING_META),
                        kind: BuiltBindingKind::Unbind(target_action.clone()),
                        context: block_context.to_owned(),
                    }),
                    Err(err) => issues.push(KeymapIssue {
                        message: format!(
                            "Invalid keystroke '{raw_keystroke}' for unbinding '{target_action}': {err}"
                        ),
                    }),
                },
                KeymapBindingTarget::Action(action_name) => {
                    let action = match cx.build_action(action_name, None) {
                        Ok(action) => action,
                        Err(err) => {
                            issues.push(KeymapIssue {
                                message: format!("Unknown keymap action '{action_name}': {err}"),
                            });
                            continue;
                        }
                    };
                    let contexts: Vec<(String, Rc<KeyBindingContextPredicate>)> =
                        if explicit_context.is_none()
                            && let Some(default_contexts) =
                                shortcut_contexts_for_action(action_name)
                        {
                            let mut parsed = Vec::with_capacity(default_contexts.len());
                            for ctx in default_contexts {
                                match parse_context_predicate(ctx) {
                                    Ok(pred) => parsed.push(((*ctx).to_owned(), pred)),
                                    Err(issue) => issues.push(issue),
                                }
                            }
                            parsed
                        } else {
                            vec![(block_context.to_owned(), Rc::clone(&block_predicate))]
                        };
                    let mut loaded_any = false;
                    for (ctx_name, ctx_pred) in contexts {
                        match KeyBinding::load(
                            raw_keystroke,
                            action.boxed_clone(),
                            Some(ctx_pred),
                            false,
                            None,
                            cx,
                        ) {
                            Ok(binding) => {
                                override_entries.push(BuiltBinding {
                                    binding: binding.with_meta(SHALE_KEYBINDING_META),
                                    kind: BuiltBindingKind::Action(action_name.clone()),
                                    context: ctx_name,
                                });
                                loaded_any = true;
                            }
                            Err(err) => {
                                issues.push(KeymapIssue {
                                    message: format!(
                                        "Invalid keystroke '{raw_keystroke}' for '{action_name}': {err}"
                                    ),
                                });
                                break;
                            }
                        }
                    }
                    if loaded_any {
                        overridden_actions.insert(action_name.clone());
                    }
                }
            }
        }
    }

    let platform = Platform::current();
    // Active override bindings (not subsequently disabled by a later `NoAction` or matching
    // `Unbind`). Any built-in default on the same keystroke in a covered context for a different
    // non-co-bound action is suppressed so raw `keymap.json` reassignments never resurrect the
    // shadowed default alongside the new binding.
    let active_overrides: Vec<(KeyBinding, String, String)> = override_entries
        .iter()
        .enumerate()
        .filter_map(|(i, entry)| {
            let BuiltBindingKind::Action(ref action_name) = entry.kind else {
                return None;
            };
            let disabled_later = override_entries[i + 1..].iter().any(|later| {
                binding_keystrokes_equivalent(&entry.binding, &later.binding, platform)
                    && context_predicate_is_superset(&later.context, &entry.context)
                    && match &later.kind {
                        BuiltBindingKind::NoAction => true,
                        BuiltBindingKind::Unbind(u) => u == action_name,
                        BuiltBindingKind::Action(_) => false,
                    }
            });
            (!disabled_later).then(|| {
                (
                    entry.binding.clone(),
                    entry.context.clone(),
                    action_name.clone(),
                )
            })
        })
        .collect();

    let is_mac = cfg!(target_os = "macos");
    let mut entries = Vec::new();
    for shortcut in SHORTCUTS {
        for &context in shortcut.contexts {
            for action in shortcut.actions {
                if overridden_actions.contains(action.name()) {
                    continue;
                }
                for &keystroke in action.keystrokes(is_mac) {
                    let binding =
                        (action.bind)(keystroke, context).with_meta(SHALE_KEYBINDING_META);
                    let shadowed =
                        active_overrides
                            .iter()
                            .any(|(ov_binding, ov_ctx, ov_action)| {
                                ov_action != action.name()
                                    && !actions_may_share_chord(action.name(), ov_action)
                                    && binding_keystrokes_equivalent(ov_binding, &binding, platform)
                                    && context_predicate_is_superset(ov_ctx, context)
                            });
                    if shadowed {
                        continue;
                    }
                    entries.push(BuiltBinding {
                        binding,
                        kind: BuiltBindingKind::Action(action.name().to_owned()),
                        context: context.to_owned(),
                    });
                }
            }
        }
    }

    // Not a Shale action, so it is not in `SHORTCUTS`.
    let copy = if is_mac { "cmd-c" } else { "ctrl-c" };
    let copy_binding =
        KeyBinding::new(copy, Copy, Some("Shale > ArtifactCode")).with_meta(SHALE_KEYBINDING_META);
    let copy_shadowed = active_overrides
        .iter()
        .any(|(ov_binding, ov_ctx, ov_action)| {
            ov_action != Copy.name()
                && binding_keystrokes_equivalent(ov_binding, &copy_binding, platform)
                && context_predicate_is_superset(ov_ctx, "Shale > ArtifactCode")
        });
    if !copy_shadowed {
        entries.push(BuiltBinding {
            binding: copy_binding,
            kind: BuiltBindingKind::Action(Copy.name().to_owned()),
            context: "Shale > ArtifactCode".to_owned(),
        });
    }
    entries.extend(override_entries);
    (enforce_tool_approval_precedence(entries, platform), issues)
}

/// Every default key binding of Shale's own window.
fn key_bindings() -> Vec<KeyBinding> {
    let is_mac = cfg!(target_os = "macos");
    let mut bindings = Vec::new();
    for shortcut in SHORTCUTS {
        for &context in shortcut.contexts {
            for action in shortcut.actions {
                for &keystroke in action.keystrokes(is_mac) {
                    bindings
                        .push((action.bind)(keystroke, context).with_meta(SHALE_KEYBINDING_META));
                }
            }
        }
    }

    // Not a Shale action, so it is not in `SHORTCUTS`.
    let copy = if is_mac { "cmd-c" } else { "ctrl-c" };
    bindings.push(
        KeyBinding::new(copy, Copy, Some("Shale > ArtifactCode")).with_meta(SHALE_KEYBINDING_META),
    );
    bindings
}

/// Shortcuts of Shale's own window that a global shortcut must not take, read
/// from the default key bindings.
///
/// Quick Ask is left out, because it is what the global shortcut opens.
#[must_use]
pub fn in_app_shortcuts() -> Vec<InAppShortcut> {
    in_app_shortcuts_from_bindings(&key_bindings())
}

/// Computes active in-app shortcuts from defaults plus `overrides` without requiring a GPUI `App`.
#[must_use]
pub fn in_app_shortcuts_with_overrides(overrides: &[KeymapOverrideBlock]) -> Vec<InAppShortcut> {
    let os = current_os();
    let is_mac = cfg!(target_os = "macos");
    let mut overridden_actions: HashSet<String> = HashSet::new();
    // `(context, shortcut, optional targeted action name; None = blanket NoAction)`
    let mut unbinds: Vec<(String, GlobalShortcut, Option<String>)> = Vec::new();
    // `(context, action_name, shortcut)` for active override bindings
    let mut extra: Vec<(String, String, GlobalShortcut)> = Vec::new();

    for block in overrides {
        let explicit_ctx = block.context.as_deref();
        let block_ctx = block.effective_context();
        for (raw_keystroke, target) in &block.bindings {
            let Ok(parsed_ks) = Keystroke::parse_with_os(raw_keystroke, os) else {
                continue;
            };
            let Some(shortcut) = shortcut_from_keystroke(&parsed_ks) else {
                continue;
            };
            match target {
                KeymapBindingTarget::NoAction => {
                    extra.retain(|(ctx, _, existing_sc)| {
                        !(*existing_sc == shortcut && context_predicate_is_superset(block_ctx, ctx))
                    });
                    unbinds.push((block_ctx.to_owned(), shortcut, None));
                }
                KeymapBindingTarget::Unbind(target_action) => {
                    extra.retain(|(ctx, existing_action, existing_sc)| {
                        !(existing_action == target_action
                            && *existing_sc == shortcut
                            && context_predicate_is_superset(block_ctx, ctx))
                    });
                    unbinds.push((block_ctx.to_owned(), shortcut, Some(target_action.clone())));
                }
                KeymapBindingTarget::Action(action_name) => {
                    let contexts: Vec<&str> = if explicit_ctx.is_none()
                        && let Some(defaults) = shortcut_contexts_for_action(action_name)
                    {
                        defaults.to_vec()
                    } else {
                        vec![block_ctx]
                    };
                    for ctx in contexts {
                        extra.push((ctx.to_owned(), action_name.clone(), shortcut));
                    }
                    overridden_actions.insert(action_name.clone());
                }
            }
        }
    }

    let mut out = Vec::new();
    for shortcut in SHORTCUTS {
        for &context in shortcut.contexts {
            for action in shortcut.actions {
                let action_name = action.name();
                if action_name == "shale::ToggleQuickAsk"
                    || overridden_actions.contains(action_name)
                {
                    continue;
                }
                for &raw in action.keystrokes(is_mac) {
                    let Ok(parsed) = Keystroke::parse_with_os(raw, os) else {
                        continue;
                    };
                    let Some(global_sc) = shortcut_from_keystroke(&parsed) else {
                        continue;
                    };
                    let unbound = unbinds.iter().any(|(u_ctx, u_sc, u_action)| {
                        *u_sc == global_sc
                            && u_action.as_deref().is_none_or(|a| a == action_name)
                            && context_predicate_is_superset(u_ctx, context)
                    });
                    if unbound {
                        continue;
                    }
                    let shadowed = extra.iter().any(|(o_ctx, o_action, o_sc)| {
                        *o_sc == global_sc
                            && o_action != action_name
                            && !actions_may_share_chord(action_name, o_action)
                            && context_predicate_is_superset(o_ctx, context)
                    });
                    if shadowed {
                        continue;
                    }
                    out.push(InAppShortcut {
                        shortcut: global_sc,
                        label: action_label(action_name),
                    });
                }
            }
        }
    }
    let copy = if is_mac { "cmd-c" } else { "ctrl-c" };
    if let Ok(parsed) = Keystroke::parse_with_os(copy, os)
        && let Some(global_sc) = shortcut_from_keystroke(&parsed)
    {
        let copy_name = Copy.name();
        let copy_unbound = unbinds.iter().any(|(u_ctx, u_sc, u_action)| {
            *u_sc == global_sc
                && u_action.as_deref().is_none_or(|a| a == copy_name)
                && (context_predicate_is_superset(u_ctx, "Shale > ArtifactCode")
                    || u_ctx == DEFAULT_KEYMAP_CONTEXT)
        });
        let copy_shadowed = extra.iter().any(|(o_ctx, o_action, o_sc)| {
            *o_sc == global_sc
                && o_action != copy_name
                && context_predicate_is_superset(o_ctx, "Shale > ArtifactCode")
        });
        if !copy_unbound && !copy_shadowed {
            out.push(InAppShortcut {
                shortcut: global_sc,
                label: action_label(copy_name),
            });
        }
    }
    out.extend(
        extra
            .into_iter()
            .filter(|(_, action_name, _)| action_name != "shale::ToggleQuickAsk")
            .map(|(_, action_name, shortcut)| InAppShortcut {
                shortcut,
                label: action_label(&action_name),
            }),
    );
    out
}

/// Computes active in-app shortcuts directly from the live GPUI keymap, excluding `ToggleQuickAsk`.
pub(crate) fn in_app_shortcuts_from_keymap(cx: &App) -> Vec<InAppShortcut> {
    let keymap = cx.key_bindings();
    let keymap = keymap.borrow();
    let mut out = Vec::new();
    for shortcut in SHORTCUTS {
        for action_keys in shortcut.actions {
            let action = (action_keys.build)();
            if action.partial_eq(&ToggleQuickAsk) {
                continue;
            }
            for binding in keymap.bindings_for_action(action.as_ref()) {
                let [keystroke] = binding.keystrokes() else {
                    continue;
                };
                if let Some(sc) = shortcut_from_keystroke(keystroke.inner()) {
                    out.push(InAppShortcut {
                        shortcut: sc,
                        label: action_label(binding.action().name()),
                    });
                }
            }
        }
    }
    for binding in keymap.bindings_for_action(&Copy) {
        if binding.meta() != Some(SHALE_KEYBINDING_META) {
            continue;
        }
        let [keystroke] = binding.keystrokes() else {
            continue;
        };
        if let Some(sc) = shortcut_from_keystroke(keystroke.inner()) {
            out.push(InAppShortcut {
                shortcut: sc,
                label: action_label(binding.action().name()),
            });
        }
    }
    out
}

fn in_app_shortcuts_from_bindings(bindings: &[KeyBinding]) -> Vec<InAppShortcut> {
    bindings
        .iter()
        .filter(|binding| !binding.action().partial_eq(&ToggleQuickAsk))
        .filter_map(|binding| {
            let [keystroke] = binding.keystrokes() else {
                return None;
            };
            Some(InAppShortcut {
                shortcut: shortcut_from_keystroke(keystroke.inner())?,
                label: action_label(binding.action().name()),
            })
        })
        .collect()
}

/// The default rules for the global shortcut on this platform.
pub(crate) fn global_shortcut_rules() -> &'static ShortcutRules {
    static RULES: LazyLock<ShortcutRules> = LazyLock::new(|| {
        ShortcutRules::for_platform(Platform::current()).with_in_app_shortcuts(in_app_shortcuts())
    });
    &RULES
}

/// Returns a human-readable conflict error if recording `ks` for `target_action` collides with
/// the global Quick Ask hotkey or another active in-app action.
pub(crate) fn detect_in_app_shortcut_conflict(
    cx: &App,
    target_action: &str,
    ks: &Keystroke,
    global_quick_ask_shortcut: &str,
) -> Option<String> {
    let is_mac = cfg!(target_os = "macos");
    let platform = Platform::current();
    let candidate_label = format_keystroke(&keystroke_to_token(ks), is_mac);
    let candidate_global = shortcut_from_keystroke(ks).map(|s| s.normalize_for_platform(platform));

    // Check against active global Quick Ask hotkey (ToggleQuickAsk may match it).
    if target_action != "shale::ToggleQuickAsk"
        && let Some(candidate) = candidate_global
        && let Ok(parsed_global) = parse_shortcut(global_quick_ask_shortcut)
        && parsed_global.normalize_for_platform(platform) == candidate
    {
        return Some(format!(
            "{candidate_label} conflicts with the global Quick Ask hotkey ({}). Choose another shortcut.",
            parsed_global.format_for_platform(platform)
        ));
    }

    let keymap = cx.key_bindings();
    let keymap = keymap.borrow();

    for shortcut in SHORTCUTS {
        if shortcut.section == ShortcutSection::MacApp && !is_mac {
            continue;
        }
        for action_keys in shortcut.actions {
            let other_name = action_keys.name();
            if other_name == target_action || actions_may_share_chord(target_action, other_name) {
                continue;
            }
            for binding in keymap.bindings_for_action((action_keys.build)().as_ref()) {
                let [existing] = binding.keystrokes() else {
                    continue;
                };
                if keystrokes_equivalent(existing.inner(), ks, platform) {
                    let other_label = display_label_for_action(shortcut, other_name);
                    return Some(format!(
                        "{candidate_label} is already used by '{other_label}'. Choose another shortcut or reset '{other_label}' first."
                    ));
                }
            }
        }
    }

    for binding in keymap.bindings_for_action(&Copy) {
        if binding.meta() != Some(SHALE_KEYBINDING_META) {
            continue;
        }
        let [existing] = binding.keystrokes() else {
            continue;
        };
        if keystrokes_equivalent(existing.inner(), ks, platform) {
            let other_label = action_label(Copy.name());
            return Some(format!(
                "{candidate_label} is already used by '{other_label}' in artifact code. Choose another shortcut."
            ));
        }
    }
    None
}

fn keystrokes_equivalent(a: &Keystroke, b: &Keystroke, platform: Platform) -> bool {
    if let (Some(sa), Some(sb)) = (shortcut_from_keystroke(a), shortcut_from_keystroke(b)) {
        return sa.normalize_for_platform(platform) == sb.normalize_for_platform(platform);
    }
    a.modifiers.control == b.modifiers.control
        && a.modifiers.alt == b.modifiers.alt
        && a.modifiers.shift == b.modifiers.shift
        && a.modifiers.platform == b.modifiers.platform
        && a.modifiers.function == b.modifiers.function
        && a.key.eq_ignore_ascii_case(&b.key)
}

/// Why a pressed key cannot be recorded as an in-app shortcut, if it cannot.
pub(crate) fn unrecordable_in_app_key(
    keystroke: &Keystroke,
    held: gpui_kit::Modifiers,
) -> Option<String> {
    let key = &keystroke.key;
    if held.shift && !keystroke.modifiers.shift {
        return Some(format!(
            "On this keyboard layout, Shift turns the key into '{key}', and Shale cannot tell which key that is. Leave out Shift, or use Shift with a letter or a function key."
        ));
    }
    let has_primary_mod =
        keystroke.modifiers.control || keystroke.modifiers.alt || keystroke.modifiers.platform;
    let is_fn_key = KeyCode::parse_token(key).is_some_and(KeyCode::is_function_key);
    if !has_primary_mod && !is_fn_key {
        let mod_hint = match Platform::current() {
            Platform::MacOs => "⌘, ⌃, or ⌥",
            Platform::Windows => "Ctrl, Alt, or Win",
            Platform::Linux => "Ctrl, Alt, or Super",
        };
        return Some(format!(
            "In-app shortcuts need {mod_hint} (or a function key) so normal typing keeps working."
        ));
    }
    None
}

fn shortcut_from_keystroke(keystroke: &Keystroke) -> Option<GlobalShortcut> {
    let mut modifiers = Modifiers::empty();
    for (held, modifier) in [
        (keystroke.modifiers.control, Modifiers::CTRL),
        (keystroke.modifiers.alt, Modifiers::ALT),
        (keystroke.modifiers.shift, Modifiers::SHIFT),
        (keystroke.modifiers.platform, Modifiers::SUPER),
    ] {
        if held {
            modifiers.insert(modifier);
        }
    }
    // `+` is the only bound character that is typed with Shift.
    if keystroke.key == "+" {
        modifiers.insert(Modifiers::SHIFT);
        return Some(GlobalShortcut::new(modifiers, KeyCode::Equal));
    }
    KeyCode::parse_token(&keystroke.key).map(|key| GlobalShortcut::new(modifiers, key))
}

/// Names an action for the user: `shale::ToggleSidebar` becomes "Toggle Sidebar".
pub(crate) fn action_label(action_name: &str) -> String {
    let name = action_name.rsplit("::").next().unwrap_or(action_name);
    match name {
        // Called something else in the rest of the interface.
        "NewChat" => return "New chat".to_owned(),
        "FocusSearch" => return "Find in chat".to_owned(),
        "EditAndBranch" => return "Edit & branch".to_owned(),
        "ToggleArenaMode" => return "Multi-Model Arena".to_owned(),
        "RenameActiveConversation" => return "Rename active chat".to_owned(),
        "DeleteActiveConversation" => return "Delete active chat".to_owned(),
        "ArchiveActiveConversation" => return "Archive / unarchive active chat".to_owned(),
        "TagActiveConversation" => return "Tag active chat".to_owned(),
        _ => {}
    }
    let mut label = String::with_capacity(name.len() + 4);
    for character in name.chars() {
        if !label.is_empty() && (character.is_ascii_uppercase() || character.is_ascii_digit()) {
            label.push(' ');
        }
        label.push(character);
    }
    label
}

/// Whether an action name or a palette text says that it does something the user must not trigger by
/// accident. Tests use it to find entries that lack the `needs_explicit_choice` mark.
#[cfg(test)]
pub(crate) fn sounds_consequential(text: &str) -> bool {
    const VERBS: &[&str] = &[
        "approve", "allow", "deny", "reject", "stop", "cancel", "abort", "delete", "remove",
        "erase", "discard", "clear", "quit",
    ];
    // Split `CamelCase` names too. Without that, "CycleArtifact" would contain "clear".
    let mut words = String::new();
    for c in text.chars() {
        if c.is_uppercase() {
            words.push(' ');
        }
        words.extend(c.to_lowercase());
    }
    words
        .split(|c: char| !c.is_alphanumeric())
        .any(|word| VERBS.iter().any(|verb| word.starts_with(verb)))
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeSet, HashSet};
    use std::fmt::Write as _;

    use super::*;

    const DOC: &str = include_str!("../../../docs/KEYBINDINGS.md");
    const DOC_BEGIN: &str = "<!-- BEGIN GENERATED SHORTCUTS -->";
    const DOC_END: &str = "<!-- END GENERATED SHORTCUTS -->";

    fn generated_doc_tables() -> String {
        let mut out = String::new();
        for section in ShortcutSection::ALL {
            let _ = write!(
                out,
                "\n### {}\n\n\
                 | Action | macOS | Windows / Linux | GPUI Action (`shale::*`) | Notes |\n\
                 | --- | --- | --- | --- | --- |\n",
                section.title()
            );
            for shortcut in SHORTCUTS.iter().filter(|s| s.section == section) {
                let key_cell = |mac| {
                    shortcut
                        .keys_label(mac)
                        .map_or_else(|| "—".to_owned(), |keys| format!("`{keys}`"))
                };
                let names: Vec<String> = shortcut
                    .actions
                    .iter()
                    .map(|a| format!("`{}`", a.name().trim_start_matches("shale::")))
                    .collect();
                let names = match names.as_slice() {
                    [first, .., last] if names.len() > 2 => format!("{first} – {last}"),
                    _ => names.join(", "),
                };
                let _ = writeln!(
                    out,
                    "| {} | {} | {} | {names} | {} |",
                    shortcut.label,
                    key_cell(true),
                    key_cell(false),
                    shortcut.notes
                );
            }
        }
        out.push('\n');
        out
    }

    #[test]
    fn keybindings_doc_matches_shortcut_table() {
        let doc = DOC.replace("\r\n", "\n");
        let (_, rest) = doc.split_once(DOC_BEGIN).expect("begin marker");
        let (body, _) = rest.split_once(DOC_END).expect("end marker");
        let expected = generated_doc_tables();
        assert!(
            body.trim() == expected.trim(),
            "docs/KEYBINDINGS.md is out of date. Replace the text between the markers with:\n{expected}"
        );
    }

    #[gpui_kit::test]
    fn every_registered_action_is_in_the_shortcut_table_once(cx: &mut gpui_kit::TestAppContext) {
        let registered: BTreeSet<&str> = cx.update(|cx| {
            cx.all_action_names()
                .iter()
                .copied()
                .filter(|name| name.starts_with("shale::"))
                .collect()
        });
        let mut listed = BTreeSet::new();
        for action in SHORTCUTS.iter().flat_map(|shortcut| shortcut.actions) {
            assert!(
                listed.insert(action.name()),
                "{} is listed twice",
                action.name()
            );
        }
        assert!(registered.contains("shale::NewChat"));
        assert_eq!(registered, listed);
    }

    #[test]
    fn consequential_actions_need_an_explicit_choice() {
        assert!(needs_explicit_choice(&ApprovePendingTool));
        assert!(needs_explicit_choice(&DenyPendingTool));
        assert!(needs_explicit_choice(&StopGeneration));
        assert!(needs_explicit_choice(&Quit));
        assert!(!needs_explicit_choice(&NewChat));
        for action in SHORTCUTS.iter().flat_map(|shortcut| shortcut.actions) {
            let name = action.name();
            assert!(
                !sounds_consequential(name) || needs_explicit_choice((action.build)().as_ref()),
                "{name} must set `needs_explicit_choice`"
            );
        }
    }

    #[test]
    fn no_key_is_bound_twice_in_the_same_context() {
        for mac in [true, false] {
            let mut seen = HashSet::new();
            for shortcut in SHORTCUTS {
                for context in shortcut.contexts {
                    for action in shortcut.actions {
                        for keystroke in action.keystrokes(mac) {
                            assert!(
                                seen.insert((context, keystroke)),
                                "{keystroke} is bound twice in {context}"
                            );
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn keystrokes_are_formatted_per_platform() {
        assert_eq!(format_keystroke("cmd-shift-k", true), "⌘⇧K");
        assert_eq!(format_keystroke("ctrl-shift-k", false), "Ctrl+Shift+K");
        assert_eq!(format_keystroke("cmd--", true), "⌘-");
        assert_eq!(format_keystroke("ctrl-+", false), "Ctrl++");
        assert_eq!(format_keystroke("alt-up", true), "⌥↑");
        assert_eq!(format_keystroke("cmd-alt-left", true), "⌘⌥←");
        assert_eq!(format_keystroke("ctrl-alt-right", false), "Ctrl+Alt+Right");
        assert_eq!(format_keystroke("ctrl-backspace", false), "Ctrl+Backspace");
        assert_eq!(format_keystroke("f2", false), "F2");
        assert_eq!(format_keystroke("shift-f6", false), "Shift+F6");
        assert_eq!(format_keystroke("fn-f1", false), "Fn+F1");
        assert_eq!(format_keystroke("fn-f1", true), "Fn+F1");
        assert_eq!(format_keystroke("alt-cmd-b", true), "⌘⌥B");
        assert_eq!(format_keystroke("shift-alt-ctrl-cmd-b", true), "⌘⌃⌥⇧B");
        let cmd_alt_b = Keystroke::parse_with_os("alt-cmd-b", OperatingSystem::Mac).unwrap();
        assert_eq!(keystroke_to_token(&cmd_alt_b), "cmd-alt-b");
        let ctrl_alt_b = Keystroke::parse_with_os("alt-ctrl-b", OperatingSystem::Linux).unwrap();
        assert_eq!(keystroke_to_token(&ctrl_alt_b), "ctrl-alt-b");
    }

    #[test]
    fn every_binding_except_quick_ask_is_refused_as_a_global_shortcut() {
        let bindings = key_bindings();
        let quick_ask = bindings
            .iter()
            .filter(|binding| binding.action().partial_eq(&ToggleQuickAsk))
            .count();
        assert_eq!(quick_ask, 1);

        // A binding that cannot be converted would be missing here.
        let in_app = in_app_shortcuts();
        assert_eq!(in_app.len(), bindings.len() - quick_ask);
        for InAppShortcut { shortcut, label } in in_app {
            assert!(
                global_shortcut_rules().check(shortcut).is_err(),
                "{shortcut} ({label}) must not be allowed"
            );
        }
        let default = GlobalShortcut::default_quick_ask();
        assert_eq!(global_shortcut_rules().check(default), Ok(()));
    }

    #[test]
    fn action_names_become_readable_labels() {
        assert_eq!(action_label("shale::NewWindow"), "New Window");
        assert_eq!(action_label("shale::SelectPreset3"), "Select Preset 3");
        assert_eq!(action_label("shale::ToggleArenaMode"), "Multi-Model Arena");
    }

    #[gpui_kit::test]
    fn apply_keybindings_replaces_defaults_preserves_external_and_handles_invalid_entries(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use std::collections::BTreeMap;

        gpui_kit::actions!(external_test, [ExternalAction]);
        let external_binding =
            KeyBinding::new("ctrl-alt-shift-x", ExternalAction, Some("ExternalCtx"));

        cx.update(|cx| {
            gpui_kit::init(cx);
            cx.bind_keys([external_binding]);
            register_keybindings(cx);

            // Invalid entries never panic and leave existing defaults intact.
            let mut bad_bindings = BTreeMap::new();
            bad_bindings.insert(
                "not-a-valid-key".to_owned(),
                KeymapBindingTarget::action("shale::ToggleSidebar"),
            );
            bad_bindings.insert(
                "ctrl-alt-b".to_owned(),
                KeymapBindingTarget::action("shale::NoSuchAction"),
            );
            let issues = apply_keybindings(
                cx,
                &[
                    KeymapOverrideBlock {
                        context: Some("Shale && (".to_owned()),
                        bindings: BTreeMap::from([(
                            "ctrl-alt-z".to_owned(),
                            KeymapBindingTarget::action("shale::NewChat"),
                        )]),
                    },
                    KeymapOverrideBlock {
                        context: Some("Shale".to_owned()),
                        bindings: bad_bindings,
                    },
                ],
            );
            assert!(
                issues.len() >= 3,
                "expected issues for context, action, and keystroke: {issues:?}"
            );
            let default_sidebar = platform_keystroke_label("cmd-b", "ctrl-b");
            assert_eq!(
                live_shortcut_label(cx, &ToggleSidebar),
                Some(default_sidebar)
            );

            // Valid override replaces the default for ToggleSidebar and adds a chord for OpenGlobalSearch.
            let custom_sidebar = if cfg!(target_os = "macos") {
                "cmd-alt-b"
            } else {
                "ctrl-alt-b"
            };
            let custom_search = if cfg!(target_os = "macos") {
                "cmd-shift-f"
            } else {
                "ctrl-shift-f"
            };
            let issues = apply_keybindings(
                cx,
                &[KeymapOverrideBlock {
                    context: Some("Shale".to_owned()),
                    bindings: BTreeMap::from([
                        (
                            custom_sidebar.to_owned(),
                            KeymapBindingTarget::action("shale::ToggleSidebar"),
                        ),
                        (
                            custom_search.to_owned(),
                            KeymapBindingTarget::action("shale::OpenGlobalSearch"),
                        ),
                    ]),
                }],
            );
            assert!(issues.is_empty(), "{issues:?}");
            assert_eq!(
                live_shortcut_label(cx, &ToggleSidebar),
                Some(format_keystroke(custom_sidebar, cfg!(target_os = "macos")))
            );
            assert_eq!(
                live_shortcut_label(cx, &OpenGlobalSearch),
                Some(format_keystroke(custom_search, cfg!(target_os = "macos")))
            );
            // External binding without SHALE_KEYBINDING_META must survive reloads.
            assert!(
                cx.key_bindings()
                    .borrow()
                    .bindings_for_action(&ExternalAction)
                    .next()
                    .is_some()
            );

            // Explicit null unbind disables the action cleanly.
            let default_new_chat = if cfg!(target_os = "macos") {
                "cmd-n"
            } else {
                "ctrl-n"
            };
            let issues = apply_keybindings(
                cx,
                &[KeymapOverrideBlock {
                    context: Some("Shale".to_owned()),
                    bindings: BTreeMap::from([(
                        default_new_chat.to_owned(),
                        KeymapBindingTarget::NoAction,
                    )]),
                }],
            );
            assert!(issues.is_empty(), "{issues:?}");
            assert_eq!(live_shortcut_label(cx, &NewChat), None);

            // A later block overrides an earlier block's explicit unbind.
            let issues = apply_keybindings(
                cx,
                &[
                    KeymapOverrideBlock {
                        context: Some("Shale".to_owned()),
                        bindings: BTreeMap::from([(
                            default_new_chat.to_owned(),
                            KeymapBindingTarget::NoAction,
                        )]),
                    },
                    KeymapOverrideBlock {
                        context: Some("Shale".to_owned()),
                        bindings: BTreeMap::from([(
                            default_new_chat.to_owned(),
                            KeymapBindingTarget::action("shale::NewChat"),
                        )]),
                    },
                ],
            );
            assert!(issues.is_empty(), "{issues:?}");
            assert_eq!(
                live_shortcut_label(cx, &NewChat),
                Some(format_keystroke(
                    default_new_chat,
                    cfg!(target_os = "macos")
                ))
            );

            // Clearing overrides restores defaults (including #598's OpenGlobalSearch binding).
            let issues = apply_keybindings(cx, &[]);
            assert!(issues.is_empty(), "{issues:?}");
            assert_eq!(
                live_shortcut_label(cx, &OpenGlobalSearch),
                Some(platform_keystroke_label("cmd-shift-f", "ctrl-shift-f"))
            );

            // SendPrompt override sharing a chord with ApprovePendingTool must not shadow ApprovePendingTool.
            let send_key = if cfg!(target_os = "macos") {
                "cmd-enter"
            } else {
                "ctrl-enter"
            };
            let issues = apply_keybindings(
                cx,
                &[KeymapOverrideBlock {
                    context: Some("Shale".to_owned()),
                    bindings: BTreeMap::from([(
                        send_key.to_owned(),
                        KeymapBindingTarget::action("shale::SendPrompt"),
                    )]),
                }],
            );
            assert!(issues.is_empty(), "{issues:?}");
            let ks = Keystroke::parse(send_key).expect("send_key");
            let pending_ctx = [
                gpui_kit::KeyContext::parse("Shale PendingApproval").expect("ctx"),
            ];
            let (resolved, _) = cx
                .key_bindings()
                .borrow()
                .bindings_for_input(std::slice::from_ref(&ks), &pending_ctx);
            assert!(
                resolved
                    .first()
                    .is_some_and(|b| b.action().partial_eq(&ApprovePendingTool)),
                "ApprovePendingTool must still win over SendPrompt override in PendingApproval"
            );

            // When both are overridden with SendPrompt listed after ApprovePendingTool, ApprovePendingTool still wins.
            let shared_chord = if cfg!(target_os = "macos") {
                "cmd-alt-enter"
            } else {
                "ctrl-alt-enter"
            };
            let issues = apply_keybindings(
                cx,
                &[
                    KeymapOverrideBlock {
                        context: Some("Shale && PendingApproval".to_owned()),
                        bindings: BTreeMap::from([(
                            shared_chord.to_owned(),
                            KeymapBindingTarget::action("shale::ApprovePendingTool"),
                        )]),
                    },
                    KeymapOverrideBlock {
                        context: Some("Shale".to_owned()),
                        bindings: BTreeMap::from([(
                            shared_chord.to_owned(),
                            KeymapBindingTarget::action("shale::SendPrompt"),
                        )]),
                    },
                ],
            );
            assert!(issues.is_empty(), "{issues:?}");
            let shared_ks = Keystroke::parse(shared_chord).expect("shared_chord");
            let (resolved, _) = cx
                .key_bindings()
                .borrow()
                .bindings_for_input(&[shared_ks], &pending_ctx);
            assert!(
                resolved
                    .first()
                    .is_some_and(|b| b.action().partial_eq(&ApprovePendingTool)),
                "ApprovePendingTool override must still win over later SendPrompt override"
            );

            // An explicit unbind in PendingApproval after ApprovePendingTool must remain effective.
            let issues = apply_keybindings(
                cx,
                &[
                    KeymapOverrideBlock {
                        context: Some("Shale && PendingApproval".to_owned()),
                        bindings: BTreeMap::from([(
                            send_key.to_owned(),
                            KeymapBindingTarget::NoAction,
                        )]),
                    },
                    KeymapOverrideBlock {
                        context: Some("Shale".to_owned()),
                        bindings: BTreeMap::from([(
                            send_key.to_owned(),
                            KeymapBindingTarget::action("shale::SendPrompt"),
                        )]),
                    },
                ],
            );
            assert!(issues.is_empty(), "{issues:?}");
            let (resolved, _) = cx
                .key_bindings()
                .borrow()
                .bindings_for_input(&[ks], &pending_ctx);
            assert!(
                resolved
                    .first()
                    .is_some_and(|b| b.action().partial_eq(&SendPrompt)),
                "explicit unbind in PendingApproval before SendPrompt must disable ApprovePendingTool"
            );
        });
    }

    #[gpui_kit::test]
    fn conflict_detection_checks_other_actions_and_global_hotkey(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        cx.update(|cx| {
            gpui_kit::init(cx);
            register_keybindings(cx);

            let cmd_k = if cfg!(target_os = "macos") {
                Keystroke::parse("cmd-k").expect("cmd-k")
            } else {
                Keystroke::parse("ctrl-k").expect("ctrl-k")
            };
            let conflict =
                detect_in_app_shortcut_conflict(cx, "shale::ToggleSidebar", &cmd_k, "Alt+Space");
            assert!(
                conflict
                    .as_deref()
                    .is_some_and(|m| m.contains("Command Palette")),
                "{conflict:?}"
            );

            let copy_key = if cfg!(target_os = "macos") {
                Keystroke::parse("cmd-c").expect("cmd-c")
            } else {
                Keystroke::parse("ctrl-c").expect("ctrl-c")
            };
            let copy_conflict =
                detect_in_app_shortcut_conflict(cx, "shale::ToggleSidebar", &copy_key, "Alt+Space");
            assert!(
                copy_conflict
                    .as_deref()
                    .is_some_and(|m| m.contains("Copy") && m.contains("artifact code")),
                "{copy_conflict:?}"
            );

            let alt_space = Keystroke::parse("alt-space").expect("alt-space");
            let global_conflict = detect_in_app_shortcut_conflict(
                cx,
                "shale::ToggleSidebar",
                &alt_space,
                "Alt+Space",
            );
            assert!(
                global_conflict
                    .as_deref()
                    .is_some_and(|m| m.contains("global Quick Ask hotkey")),
                "{global_conflict:?}"
            );
            // ToggleQuickAsk is allowed to share the global Quick Ask hotkey.
            assert_eq!(
                detect_in_app_shortcut_conflict(
                    cx,
                    "shale::ToggleQuickAsk",
                    &alt_space,
                    "Alt+Space"
                ),
                None
            );

            // SendPrompt and ApprovePendingTool may intentionally share a keystroke.
            let send_key = if cfg!(target_os = "macos") {
                Keystroke::parse("cmd-enter").expect("cmd-enter")
            } else {
                Keystroke::parse("ctrl-enter").expect("ctrl-enter")
            };
            assert_eq!(
                detect_in_app_shortcut_conflict(
                    cx,
                    "shale::ApprovePendingTool",
                    &send_key,
                    "Alt+Space"
                ),
                None
            );

            // Bare printable keys are refused while function keys and modified chords are allowed.
            let bare_a = Keystroke::parse("a").expect("a");
            assert!(unrecordable_in_app_key(&bare_a, gpui_kit::Modifiers::default()).is_some());
            let f8 = Keystroke::parse("f8").expect("f8");
            assert_eq!(
                unrecordable_in_app_key(&f8, gpui_kit::Modifiers::default()),
                None
            );
            let shifted_ambig = Keystroke::parse("alt-/").expect("alt-/");
            assert!(
                unrecordable_in_app_key(
                    &shifted_ambig,
                    gpui_kit::Modifiers {
                        alt: true,
                        shift: true,
                        ..Default::default()
                    }
                )
                .is_some()
            );
        });
    }

    #[test]
    fn in_app_shortcuts_with_overrides_tracks_moved_and_unbound_chords() {
        use std::collections::BTreeMap;

        let old_sidebar = if cfg!(target_os = "macos") {
            "Super+B"
        } else {
            "Ctrl+B"
        };
        let new_sidebar = if cfg!(target_os = "macos") {
            "Super+Alt+B"
        } else {
            // Avoid Ctrl+Alt+<letter>, which Windows rejects as an AltGr chord in ShortcutRules::check.
            "Alt+Shift+B"
        };
        let override_key = if cfg!(target_os = "macos") {
            "cmd-alt-b"
        } else {
            "alt-shift-b"
        };
        let shortcuts = in_app_shortcuts_with_overrides(&[KeymapOverrideBlock {
            context: Some("Shale".to_owned()),
            bindings: BTreeMap::from([(
                override_key.to_owned(),
                KeymapBindingTarget::action("shale::ToggleSidebar"),
            )]),
        }]);
        let rules =
            ShortcutRules::for_platform(Platform::current()).with_in_app_shortcuts(shortcuts);
        assert!(
            rules
                .check(parse_shortcut(new_sidebar).expect("new"))
                .is_err()
        );
        assert!(
            rules
                .check(parse_shortcut(old_sidebar).expect("old"))
                .is_ok()
        );

        // A later null unbind cancels an earlier override added to `extra`.
        let canceled = in_app_shortcuts_with_overrides(&[
            KeymapOverrideBlock {
                context: Some("Shale".to_owned()),
                bindings: BTreeMap::from([(
                    override_key.to_owned(),
                    KeymapBindingTarget::action("shale::ToggleSidebar"),
                )]),
            },
            KeymapOverrideBlock {
                context: Some("Shale".to_owned()),
                bindings: BTreeMap::from([(
                    override_key.to_owned(),
                    KeymapBindingTarget::NoAction,
                )]),
            },
        ]);
        let rules =
            ShortcutRules::for_platform(Platform::current()).with_in_app_shortcuts(canceled);
        assert!(
            rules
                .check(parse_shortcut(new_sidebar).expect("new"))
                .is_ok(),
            "later null unbind must clear earlier extra in-app shortcut"
        );
        assert!(
            rules
                .check(parse_shortcut(old_sidebar).expect("old"))
                .is_ok()
        );

        // Unbinding Copy in DEFAULT_KEYMAP_CONTEXT also removes it from in-app shortcuts.
        let copy_key = if cfg!(target_os = "macos") {
            "cmd-c"
        } else {
            "ctrl-c"
        };
        let copy_shortcut = parse_shortcut(if cfg!(target_os = "macos") {
            "Super+C"
        } else {
            "Ctrl+C"
        })
        .expect("copy");
        let without_copy = in_app_shortcuts_with_overrides(&[KeymapOverrideBlock {
            context: None,
            bindings: BTreeMap::from([(copy_key.to_owned(), KeymapBindingTarget::NoAction)]),
        }]);
        assert!(
            without_copy
                .iter()
                .all(|entry| entry.shortcut != copy_shortcut),
            "DEFAULT_KEYMAP_CONTEXT unbind must also clear ArtifactCode Copy shortcut"
        );

        // clear_action_default_unbinds removes matching unbind entries so per-row Reset works.
        let mut unbind_blocks = vec![KeymapOverrideBlock {
            context: Some("Shale".to_owned()),
            bindings: BTreeMap::from([(
                if cfg!(target_os = "macos") {
                    "cmd-b".to_owned()
                } else {
                    "ctrl-b".to_owned()
                },
                KeymapBindingTarget::NoAction,
            )]),
        }];
        assert!(action_default_unbound_by(
            &unbind_blocks,
            "shale::ToggleSidebar"
        ));
        clear_action_default_unbinds(&mut unbind_blocks, "shale::ToggleSidebar");
        assert!(!action_default_unbound_by(
            &unbind_blocks,
            "shale::ToggleSidebar"
        ));
        assert!(unbind_blocks.is_empty());
    }

    #[gpui_kit::test]
    fn live_shortcut_label_invalidates_on_equal_count_in_place_keymap_mutation(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        let is_mac = cfg!(target_os = "macos");
        cx.update(|cx| {
            cx.clear_key_bindings();
            cx.bind_keys([KeyBinding::new(
                "ctrl-shift-a",
                ToggleSidebar,
                Some("Shale"),
            )]);
            assert_eq!(
                live_shortcut_label(cx, &ToggleSidebar),
                Some(format_keystroke("ctrl-shift-a", is_mac))
            );

            // Replace in place with the exact same binding count without calling apply_keybindings.
            cx.clear_key_bindings();
            cx.bind_keys([KeyBinding::new(
                "ctrl-shift-z",
                ToggleSidebar,
                Some("Shale"),
            )]);
            assert_eq!(
                live_shortcut_label(cx, &ToggleSidebar),
                Some(format_keystroke("ctrl-shift-z", is_mac))
            );
        });
    }

    #[test]
    fn live_shortcut_label_invalidates_across_distinct_app_keymaps_on_same_thread() {
        let is_mac = cfg!(target_os = "macos");

        {
            let app1 = gpui_kit::TestAppContext::single();
            app1.update(|cx| {
                cx.clear_key_bindings();
                cx.bind_keys([KeyBinding::new("ctrl-shift-j", NewChat, Some("Shale"))]);
                assert_eq!(
                    live_shortcut_label(cx, &NewChat),
                    Some(format_keystroke("ctrl-shift-j", is_mac))
                );
            });
        }

        // A freshly allocated App on the same thread with the same binding count must not get a
        // stale pointer-ABA cache hit from the dropped App above.
        {
            let app2 = gpui_kit::TestAppContext::single();
            app2.update(|cx| {
                cx.clear_key_bindings();
                cx.bind_keys([KeyBinding::new("ctrl-shift-k", NewChat, Some("Shale"))]);
                assert_eq!(
                    live_shortcut_label(cx, &NewChat),
                    Some(format_keystroke("ctrl-shift-k", is_mac))
                );
            });
        }
    }

    #[gpui_kit::test]
    fn folder_move_and_diff_hunk_actions_are_context_isolated_and_independently_unbindable(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use std::collections::BTreeMap;

        cx.update(|cx| {
            gpui_kit::init(cx);
            register_keybindings(cx);

            let alt_up = Keystroke::parse("alt-up").expect("alt-up");
            let alt_down = Keystroke::parse("alt-down").expect("alt-down");
            let alt_right = Keystroke::parse("alt-right").expect("alt-right");
            let alt_left = Keystroke::parse("alt-left").expect("alt-left");

            let root_ctx = [gpui_kit::KeyContext::parse("Shale").expect("shale")];
            let sidebar_ctx = [
                gpui_kit::KeyContext::parse("Shale").expect("shale"),
                gpui_kit::KeyContext::parse("ShaleSidebarList").expect("sidebar"),
            ];

            // Default dispatch resolves Alt+Up/Down to diff hunks outside sidebar and folder moves inside sidebar.
            let (resolved_root_up, _) = cx
                .key_bindings()
                .borrow()
                .bindings_for_input(std::slice::from_ref(&alt_up), &root_ctx);
            assert!(
                resolved_root_up
                    .first()
                    .is_some_and(|b| b.action().partial_eq(&PrevDiffHunk))
            );
            let (resolved_sidebar_up, _) = cx
                .key_bindings()
                .borrow()
                .bindings_for_input(std::slice::from_ref(&alt_up), &sidebar_ctx);
            assert!(
                resolved_sidebar_up
                    .first()
                    .is_some_and(|b| b.action().partial_eq(&MoveFolderUp))
            );
            let (resolved_sidebar_right, _) = cx
                .key_bindings()
                .borrow()
                .bindings_for_input(std::slice::from_ref(&alt_right), &sidebar_ctx);
            assert!(
                resolved_sidebar_right
                    .first()
                    .is_some_and(|b| b.action().partial_eq(&IndentFolder))
            );
            let (resolved_sidebar_left, _) = cx
                .key_bindings()
                .borrow()
                .bindings_for_input(std::slice::from_ref(&alt_left), &sidebar_ctx);
            assert!(
                resolved_sidebar_left
                    .first()
                    .is_some_and(|b| b.action().partial_eq(&OutdentFolder))
            );

            // Conflict detection allows MoveFolderUp/PrevDiffHunk and MoveFolderDown/NextDiffHunk to share chords,
            // while rejecting cross-action conflicts.
            assert_eq!(
                detect_in_app_shortcut_conflict(cx, "shale::MoveFolderUp", &alt_up, "Alt+Space"),
                None
            );
            assert_eq!(
                detect_in_app_shortcut_conflict(cx, "shale::PrevDiffHunk", &alt_up, "Alt+Space"),
                None
            );
            assert_eq!(
                detect_in_app_shortcut_conflict(
                    cx,
                    "shale::MoveFolderDown",
                    &alt_down,
                    "Alt+Space"
                ),
                None
            );
            assert!(
                detect_in_app_shortcut_conflict(cx, "shale::MoveFolderUp", &alt_down, "Alt+Space")
                    .is_some()
            );
            assert!(
                detect_in_app_shortcut_conflict(cx, "shale::ToggleSidebar", &alt_up, "Alt+Space")
                    .is_some()
            );

            // Unbinding MoveFolderUp leaves PrevDiffHunk intact.
            let mut overrides = Vec::new();
            unbind_action_in_overrides(&mut overrides, &[], "shale::MoveFolderUp");
            assert!(action_unbound_by(&overrides, &[], "shale::MoveFolderUp"));
            assert!(!action_unbound_by(&overrides, &[], "shale::PrevDiffHunk"));
            let issues = apply_keybindings(cx, &overrides);
            assert!(issues.is_empty(), "{issues:?}");
            assert_eq!(live_shortcut_label(cx, &MoveFolderUp), None);
            assert_eq!(
                live_shortcut_label(cx, &PrevDiffHunk),
                Some(platform_keystroke_label("alt-up", "alt-up"))
            );
            let (resolved_after_unbind, _) = cx
                .key_bindings()
                .borrow()
                .bindings_for_input(std::slice::from_ref(&alt_up), &root_ctx);
            assert!(
                resolved_after_unbind
                    .first()
                    .is_some_and(|b| b.action().partial_eq(&PrevDiffHunk))
            );
            let alt_up_sc = parse_shortcut("Alt+Up").expect("Alt+Up");
            assert!(
                in_app_shortcuts_with_overrides(&overrides)
                    .iter()
                    .any(|s| s.shortcut == alt_up_sc),
                "Alt+Up must remain reserved while PrevDiffHunk is still bound"
            );

            // Unbinding PrevDiffHunk instead leaves MoveFolderUp intact.
            let mut diff_unbind = Vec::new();
            unbind_action_in_overrides(&mut diff_unbind, &[], "shale::PrevDiffHunk");
            assert!(action_unbound_by(&diff_unbind, &[], "shale::PrevDiffHunk"));
            assert!(!action_unbound_by(&diff_unbind, &[], "shale::MoveFolderUp"));
            let issues = apply_keybindings(cx, &diff_unbind);
            assert!(issues.is_empty(), "{issues:?}");
            assert_eq!(live_shortcut_label(cx, &PrevDiffHunk), None);
            assert_eq!(
                live_shortcut_label(cx, &MoveFolderUp),
                Some(platform_keystroke_label("alt-up", "alt-up"))
            );
            let (resolved_sidebar_after_diff_unbind, _) = cx
                .key_bindings()
                .borrow()
                .bindings_for_input(std::slice::from_ref(&alt_up), &sidebar_ctx);
            assert!(
                resolved_sidebar_after_diff_unbind
                    .first()
                    .is_some_and(|b| b.action().partial_eq(&MoveFolderUp))
            );
            assert!(
                in_app_shortcuts_with_overrides(&diff_unbind)
                    .iter()
                    .any(|s| s.shortcut == alt_up_sc),
                "Alt+Up must remain reserved while MoveFolderUp is still bound"
            );

            // Unbinding both removes Alt+Up from active in-app shortcuts completely, and assigning
            // Alt+Up to a workspace action works even while ShaleSidebarList has focus.
            unbind_action_in_overrides(&mut diff_unbind, &[], "shale::MoveFolderUp");
            assert!(
                in_app_shortcuts_with_overrides(&diff_unbind)
                    .iter()
                    .all(|s| s.shortcut != alt_up_sc),
                "unbinding both PrevDiffHunk and MoveFolderUp must release Alt+Up"
            );
            shale_core::shortcut::set_action_keybinding(
                &mut diff_unbind,
                override_context_for_action("shale::ArchiveActiveConversation"),
                "shale::ArchiveActiveConversation",
                "alt-up",
            );
            let issues = apply_keybindings(cx, &diff_unbind);
            assert!(issues.is_empty(), "{issues:?}");
            assert_eq!(live_shortcut_label(cx, &PrevDiffHunk), None);
            assert_eq!(live_shortcut_label(cx, &MoveFolderUp), None);
            assert_eq!(
                live_shortcut_label(cx, &ArchiveActiveConversation),
                Some(platform_keystroke_label("alt-up", "alt-up"))
            );
            for ctx_stack in [&root_ctx[..], &sidebar_ctx[..]] {
                let (resolved, _) = cx
                    .key_bindings()
                    .borrow()
                    .bindings_for_input(std::slice::from_ref(&alt_up), ctx_stack);
                assert_eq!(resolved.len(), 1);
                assert!(
                    resolved[0].action().partial_eq(&ArchiveActiveConversation),
                    "Alt+Up must dispatch ArchiveActiveConversation even in ShaleSidebarList"
                );
            }

            // Unbinding a keymap.json-overridden action unbinds the file chord, and Reset restores it.
            let file_overrides = vec![KeymapOverrideBlock {
                context: Some("Shale".to_owned()),
                bindings: BTreeMap::from([(
                    "alt-shift-f".to_owned(),
                    KeymapBindingTarget::action("shale::OpenGlobalSearch"),
                )]),
            }];
            let mut user_overrides = Vec::new();
            unbind_action_in_overrides(
                &mut user_overrides,
                &file_overrides,
                "shale::OpenGlobalSearch",
            );
            assert!(action_unbound_by(
                &user_overrides,
                &file_overrides,
                "shale::OpenGlobalSearch"
            ));
            let merged =
                shale_core::shortcut::merge_keymap_overrides(&file_overrides, &user_overrides);
            let issues = apply_keybindings(cx, &merged);
            assert!(issues.is_empty(), "{issues:?}");
            assert_eq!(live_shortcut_label(cx, &OpenGlobalSearch), None);

            // Reusing the unbound keymap.json chord for another action keeps OpenGlobalSearch
            // unbound (never resurrecting its built-in default chord).
            shale_core::shortcut::set_action_keybinding(
                &mut user_overrides,
                None,
                "shale::ToggleArenaBlindMode",
                "alt-shift-f",
            );
            let merged_reused =
                shale_core::shortcut::merge_keymap_overrides(&file_overrides, &user_overrides);
            let issues = apply_keybindings(cx, &merged_reused);
            assert!(issues.is_empty(), "{issues:?}");
            assert_eq!(live_shortcut_label(cx, &OpenGlobalSearch), None);
            assert_eq!(
                live_shortcut_label(cx, &ToggleArenaBlindMode),
                Some(platform_keystroke_label("alt-shift-f", "alt-shift-f"))
            );
            reset_action_keybinding(&mut user_overrides, "shale::ToggleArenaBlindMode");

            clear_action_unbinds(
                &mut user_overrides,
                &file_overrides,
                "shale::OpenGlobalSearch",
            );
            assert!(user_overrides.is_empty());
            let restored =
                shale_core::shortcut::merge_keymap_overrides(&file_overrides, &user_overrides);
            let issues = apply_keybindings(cx, &restored);
            assert!(issues.is_empty(), "{issues:?}");
            assert_eq!(
                live_shortcut_label(cx, &OpenGlobalSearch),
                Some(platform_keystroke_label("alt-shift-f", "alt-shift-f"))
            );

            // Scoped single-context actions record overrides in their explicit context so they
            // never collide in `KeymapOverrideBlock.bindings` with workspace-wide entries.
            assert_eq!(
                override_context_for_action("shale::MoveFolderUp"),
                Some("Shale > ShaleSidebarList")
            );
            assert_eq!(override_context_for_action("shale::PrevDiffHunk"), None);
            assert_eq!(
                override_context_for_action("shale::ApprovePendingTool"),
                None
            );
            let mut combined = Vec::new();
            unbind_action_in_overrides(&mut combined, &[], "shale::PrevDiffHunk");
            shale_core::shortcut::set_action_keybinding(
                &mut combined,
                override_context_for_action("shale::MoveFolderUp"),
                "shale::MoveFolderUp",
                "alt-up",
            );
            let issues = apply_keybindings(cx, &combined);
            assert!(issues.is_empty(), "{issues:?}");
            assert_eq!(live_shortcut_label(cx, &PrevDiffHunk), None);
            assert_eq!(
                live_shortcut_label(cx, &MoveFolderUp),
                Some(platform_keystroke_label("alt-up", "alt-up"))
            );

            // Unbound-by-default actions have canonical labels and no default keybinding.
            assert_eq!(live_shortcut_label(cx, &ToggleArenaBlindMode), None);
            assert_eq!(live_shortcut_label(cx, &RevealArenaModels), None);
            assert_eq!(live_shortcut_label(cx, &OpenInspectorRequestTab), None);
            assert_eq!(live_shortcut_label(cx, &ArchiveActiveConversation), None);
            assert_eq!(live_shortcut_label(cx, &ToggleArchivedFilter), None);
            assert_eq!(live_shortcut_label(cx, &TagActiveConversation), None);
            assert_eq!(live_shortcut_label(cx, &SelectAllVisibleChats), None);
            assert_eq!(
                action_label("shale::ArchiveActiveConversation"),
                "Archive / unarchive active chat"
            );
            assert_eq!(
                action_label("shale::TagActiveConversation"),
                "Tag active chat"
            );
        });
    }

    #[gpui_kit::test]
    fn unbinding_action_and_reusing_freed_chord_keeps_unbound_action_disabled(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use std::collections::BTreeMap;

        cx.update(|cx| {
            gpui_kit::init(cx);
            register_keybindings(cx);

            let inspector_token = if cfg!(target_os = "macos") {
                "cmd-i"
            } else {
                "ctrl-i"
            };
            let inspector_label = platform_keystroke_label("cmd-i", "ctrl-i");
            let inspector_ks = Keystroke::parse(inspector_token).expect("inspector_token");
            let root_ctx = [gpui_kit::KeyContext::parse("Shale").expect("shale")];

            // 1. Unbind ToggleInspector, then bind OpenInspectorRequestTab to its freed chord.
            let mut overrides = Vec::new();
            unbind_action_in_overrides(&mut overrides, &[], "shale::ToggleInspector");
            clear_action_unbinds(&mut overrides, &[], "shale::OpenInspectorRequestTab");
            clear_keystroke_unbind_for_action(
                &mut overrides,
                &[],
                "shale::OpenInspectorRequestTab",
                inspector_token,
            );
            shale_core::shortcut::set_action_keybinding(
                &mut overrides,
                override_context_for_action("shale::OpenInspectorRequestTab"),
                "shale::OpenInspectorRequestTab",
                inspector_token,
            );

            let issues = apply_keybindings(cx, &overrides);
            assert!(issues.is_empty(), "{issues:?}");
            assert_eq!(
                live_shortcut_label(cx, &ToggleInspector),
                None,
                "ToggleInspector must stay unbound after OpenInspectorRequestTab claims its chord"
            );
            assert!(action_unbound_by(&overrides, &[], "shale::ToggleInspector"));
            assert_eq!(
                live_shortcut_label(cx, &OpenInspectorRequestTab),
                Some(inspector_label.clone())
            );
            let (resolved, _) = cx
                .key_bindings()
                .borrow()
                .bindings_for_input(std::slice::from_ref(&inspector_ks), &root_ctx);
            assert_eq!(resolved.len(), 1);
            assert!(resolved[0].action().partial_eq(&OpenInspectorRequestTab));
            let in_app = in_app_shortcuts_with_overrides(&overrides);
            let matching_labels: Vec<&str> = in_app
                .iter()
                .filter(|s| Some(s.shortcut) == shortcut_from_keystroke(&inspector_ks))
                .map(|s| s.label.as_str())
                .collect();
            assert_eq!(
                matching_labels,
                vec![action_label("shale::OpenInspectorRequestTab").as_str()]
            );

            // 2. Unbinding OpenInspectorRequestTab leaves ToggleInspector unbound.
            unbind_action_in_overrides(&mut overrides, &[], "shale::OpenInspectorRequestTab");
            let issues = apply_keybindings(cx, &overrides);
            assert!(issues.is_empty(), "{issues:?}");
            assert_eq!(live_shortcut_label(cx, &OpenInspectorRequestTab), None);
            assert_eq!(live_shortcut_label(cx, &ToggleInspector), None);
            assert!(action_unbound_by(&overrides, &[], "shale::ToggleInspector"));

            // 3. Resetting ToggleInspector restores its default chord cleanly.
            reset_action_keybinding(&mut overrides, "shale::ToggleInspector");
            clear_action_unbinds(&mut overrides, &[], "shale::ToggleInspector");
            assert!(overrides.is_empty());
            let issues = apply_keybindings(cx, &overrides);
            assert!(issues.is_empty(), "{issues:?}");
            assert_eq!(
                live_shortcut_label(cx, &ToggleInspector),
                Some(inspector_label.clone())
            );

            // 4. Legacy blanket `null` unbind upgrades seamlessly when another action claims the chord.
            let mut legacy = vec![KeymapOverrideBlock {
                context: None,
                bindings: BTreeMap::from([(
                    inspector_token.to_owned(),
                    KeymapBindingTarget::NoAction,
                )]),
            }];
            clear_keystroke_unbind_for_action(
                &mut legacy,
                &[],
                "shale::OpenInspectorRequestTab",
                inspector_token,
            );
            shale_core::shortcut::set_action_keybinding(
                &mut legacy,
                None,
                "shale::OpenInspectorRequestTab",
                inspector_token,
            );
            let issues = apply_keybindings(cx, &legacy);
            assert!(issues.is_empty(), "{issues:?}");
            assert_eq!(live_shortcut_label(cx, &ToggleInspector), None);
            assert!(action_unbound_by(&legacy, &[], "shale::ToggleInspector"));
            assert_eq!(
                live_shortcut_label(cx, &OpenInspectorRequestTab),
                Some(inspector_label.clone())
            );

            // 5. Raw keymap.json reassigning a default chord suppresses the shadowed default action.
            let raw_file = vec![KeymapOverrideBlock {
                context: Some("Shale".to_owned()),
                bindings: BTreeMap::from([(
                    inspector_token.to_owned(),
                    KeymapBindingTarget::action("shale::OpenInspectorRequestTab"),
                )]),
            }];
            let issues = apply_keybindings(cx, &raw_file);
            assert!(issues.is_empty(), "{issues:?}");
            assert_eq!(
                live_shortcut_label(cx, &ToggleInspector),
                None,
                "raw keymap.json reassignment must suppress shadowed ToggleInspector default"
            );
            assert!(action_default_disabled_by(
                &raw_file,
                "shale::ToggleInspector"
            ));
            assert_eq!(
                live_shortcut_label(cx, &OpenInspectorRequestTab),
                Some(inspector_label)
            );
            let raw_in_app = in_app_shortcuts_with_overrides(&raw_file);
            let raw_labels: Vec<&str> = raw_in_app
                .iter()
                .filter(|s| Some(s.shortcut) == shortcut_from_keystroke(&inspector_ks))
                .map(|s| s.label.as_str())
                .collect();
            assert_eq!(
                raw_labels,
                vec![action_label("shale::OpenInspectorRequestTab").as_str()]
            );
        });
    }

    #[gpui_kit::test]
    fn send_prompt_and_approve_pending_tool_unbind_independently_across_contexts(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        cx.update(|cx| {
            gpui_kit::init(cx);
            register_keybindings(cx);

            let send_token = if cfg!(target_os = "macos") {
                "cmd-enter"
            } else {
                "ctrl-enter"
            };
            let send_label = platform_keystroke_label("cmd-enter", "ctrl-enter");
            let alt_enter = if cfg!(target_os = "macos") {
                "cmd-alt-enter"
            } else {
                "ctrl-alt-enter"
            };
            let send_ks = Keystroke::parse(send_token).expect("send_token");
            let root_ctx = [gpui_kit::KeyContext::parse("Shale").expect("shale")];
            let pending_ctx = [
                gpui_kit::KeyContext::parse("Shale PendingApproval").expect("pending"),
            ];
            let pending_composer_ctx = [
                gpui_kit::KeyContext::parse("Shale PendingApproval").expect("pending"),
                gpui_kit::KeyContext::parse("ShaleComposer").expect("composer"),
                gpui_kit::KeyContext::parse("Input").expect("input"),
            ];

            // 1. Unbinding ApprovePendingTool keeps SendPrompt working in composer & root even while
            //    PendingApproval is active.
            let mut unbind_approve = Vec::new();
            unbind_action_in_overrides(&mut unbind_approve, &[], "shale::ApprovePendingTool");
            assert!(action_unbound_by(
                &unbind_approve,
                &[],
                "shale::ApprovePendingTool"
            ));
            assert!(!action_unbound_by(&unbind_approve, &[], "shale::SendPrompt"));
            let issues = apply_keybindings(cx, &unbind_approve);
            assert!(issues.is_empty(), "{issues:?}");
            assert_eq!(live_shortcut_label(cx, &ApprovePendingTool), None);
            assert_eq!(
                live_shortcut_label(cx, &SendPrompt),
                Some(send_label.clone())
            );
            for ctx_stack in [&root_ctx[..], &pending_ctx[..]] {
                let (resolved, _) = cx
                    .key_bindings()
                    .borrow()
                    .bindings_for_input(std::slice::from_ref(&send_ks), ctx_stack);
                assert!(
                    resolved
                        .first()
                        .is_some_and(|b| b.action().partial_eq(&SendPrompt)),
                    "SendPrompt must still dispatch when ApprovePendingTool is unbound"
                );
                assert!(
                    resolved
                        .iter()
                        .all(|b| !b.action().partial_eq(&ApprovePendingTool))
                );
            }
            // Inside the composer Input (depth 3), gpui-kit's Input Enter binding sits above
            // Shale's depth-1 SendPrompt and propagates into SendPrompt; unbinding
            // ApprovePendingTool must NOT suppress SendPrompt from the resolved chain.
            let (resolved_composer, _) = cx
                .key_bindings()
                .borrow()
                .bindings_for_input(std::slice::from_ref(&send_ks), &pending_composer_ctx);
            assert!(
                resolved_composer
                    .iter()
                    .any(|b| b.action().partial_eq(&SendPrompt)),
                "SendPrompt must stay in composer dispatch chain when ApprovePendingTool is unbound: {resolved_composer:?}"
            );
            assert!(
                resolved_composer
                    .iter()
                    .all(|b| !b.action().partial_eq(&ApprovePendingTool))
            );

            // 2. Unbinding SendPrompt keeps ApprovePendingTool working BOTH outside and inside
            //    the composer, and rebinding/resetting ApprovePendingTool never resurrects SendPrompt.
            let mut unbind_send = Vec::new();
            unbind_action_in_overrides(&mut unbind_send, &[], "shale::SendPrompt");
            assert!(action_unbound_by(&unbind_send, &[], "shale::SendPrompt"));
            assert!(!action_unbound_by(
                &unbind_send,
                &[],
                "shale::ApprovePendingTool"
            ));
            let issues = apply_keybindings(cx, &unbind_send);
            assert!(issues.is_empty(), "{issues:?}");
            assert_eq!(live_shortcut_label(cx, &SendPrompt), None);
            assert_eq!(
                live_shortcut_label(cx, &ApprovePendingTool),
                Some(send_label.clone())
            );
            let (resolved_root, _) = cx
                .key_bindings()
                .borrow()
                .bindings_for_input(std::slice::from_ref(&send_ks), &root_ctx);
            assert!(
                resolved_root.is_empty(),
                "SendPrompt must not dispatch outside PendingApproval when unbound"
            );
            for ctx_stack in [&pending_ctx[..], &pending_composer_ctx[..]] {
                let (resolved, _) = cx
                    .key_bindings()
                    .borrow()
                    .bindings_for_input(std::slice::from_ref(&send_ks), ctx_stack);
                assert!(
                    resolved
                        .first()
                        .is_some_and(|b| b.action().partial_eq(&ApprovePendingTool)),
                    "ApprovePendingTool must still dispatch first in PendingApproval when SendPrompt is unbound: {resolved:?}"
                );
                assert!(
                    resolved
                        .iter()
                        .all(|b| !b.action().partial_eq(&SendPrompt)),
                    "unbound SendPrompt must not appear in resolved chain: {resolved:?}"
                );
            }

            // Rebinding ApprovePendingTool to another chord must NOT clear SendPrompt's unbind.
            clear_action_unbinds(&mut unbind_send, &[], "shale::ApprovePendingTool");
            clear_keystroke_unbind_for_action(
                &mut unbind_send,
                &[],
                "shale::ApprovePendingTool",
                alt_enter,
            );
            shale_core::shortcut::set_action_keybinding(
                &mut unbind_send,
                override_context_for_action("shale::ApprovePendingTool"),
                "shale::ApprovePendingTool",
                alt_enter,
            );
            let issues = apply_keybindings(cx, &unbind_send);
            assert!(issues.is_empty(), "{issues:?}");
            assert_eq!(
                live_shortcut_label(cx, &SendPrompt),
                None,
                "rebinding ApprovePendingTool must not resurrect unbound SendPrompt"
            );
            assert!(action_unbound_by(&unbind_send, &[], "shale::SendPrompt"));

            // Resetting ApprovePendingTool back to default must also keep SendPrompt unbound.
            reset_action_keybinding(&mut unbind_send, "shale::ApprovePendingTool");
            clear_action_unbinds(&mut unbind_send, &[], "shale::ApprovePendingTool");
            let issues = apply_keybindings(cx, &unbind_send);
            assert!(issues.is_empty(), "{issues:?}");
            assert_eq!(live_shortcut_label(cx, &SendPrompt), None);
            assert_eq!(live_shortcut_label(cx, &ApprovePendingTool), Some(send_label));
        });
    }
}
