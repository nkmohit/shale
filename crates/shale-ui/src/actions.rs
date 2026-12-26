//! GPUI keyboard actions, the shortcut table, and keybinding registration for Shale.
//!
//! [`SHORTCUTS`] is the single source of truth: [`register_keybindings`], Settings → Keybindings,
//! the keyboard cheat sheet, the Command Palette badges, and the generated tables in
//! `docs/KEYBINDINGS.md` are all derived from it.

use std::sync::LazyLock;

use gpui_kit::component::input::Copy;
use gpui_kit::{Action, App, KeyBinding, Keystroke};
use shale_core::shortcut::{
    GlobalShortcut, InAppShortcut, KeyCode, Modifiers, Platform, ShortcutRules,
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
        StopGeneration,
        ToggleSidebar,
        ToggleInspector,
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
    fn keystrokes(&self, mac: bool) -> &'static [&'static str] {
        if mac { self.mac } else { self.other }
    }

    /// Fully qualified action name, for example `shale::NewChat`.
    fn name(&self) -> &'static str {
        (self.build)().name()
    }
}

/// Heading that a [`Shortcut`] is listed under in the app and in the docs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ShortcutSection {
    Navigation,
    Composer,
    ToolApproval,
    Conversation,
    Artifacts,
    Appearance,
    /// App and window commands from the macOS menu bar. Other platforms have no handler for them.
    MacApp,
}

impl ShortcutSection {
    pub(crate) const ALL: [Self; 7] = [
        Self::Navigation,
        Self::Composer,
        Self::ToolApproval,
        Self::Conversation,
        Self::Artifacts,
        Self::Appearance,
        Self::MacApp,
    ];

    pub(crate) const fn title(self) -> &'static str {
        match self {
            Self::Navigation => "Navigation & search",
            Self::Composer => "Composer & streaming",
            Self::ToolApproval => "Tool approval",
            Self::Conversation => "Chat & presets",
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
/// `Ctrl+Shift+K` when `mac` is false.
pub(crate) fn format_keystroke(keystroke: &str, mac: bool) -> String {
    let mut out = String::new();
    let mut key = keystroke;
    // Strip modifiers from the front so that the `-` key itself (`cmd--`) is left intact.
    'modifiers: loop {
        for (prefix, glyph, text) in [
            ("cmd-", "⌘", "Cmd+"),
            ("ctrl-", "⌃", "Ctrl+"),
            ("alt-", "⌥", "Alt+"),
            ("shift-", "⇧", "Shift+"),
        ] {
            if let Some(rest) = key.strip_prefix(prefix) {
                out.push_str(if mac { glyph } else { text });
                key = rest;
                continue 'modifiers;
            }
        }
        break;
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

/// Formats `mac` or `other`, whichever applies to the platform Shale was built for.
pub(crate) fn platform_keystroke_label(mac: &str, other: &str) -> String {
    let is_mac = cfg!(target_os = "macos");
    format_keystroke(if is_mac { mac } else { other }, is_mac)
}

/// Returns the formatted primary key of `action` on this platform, or `None` if it has none.
pub(crate) fn shortcut_label(action: &dyn Action) -> Option<String> {
    let is_mac = cfg!(target_os = "macos");
    SHORTCUTS
        .iter()
        .flat_map(|shortcut| shortcut.actions)
        .find(|keys| keys.name() == action.name())
        .and_then(|keys| keys.keystrokes(is_mac).first())
        .map(|keystroke| format_keystroke(keystroke, is_mac))
}

/// Whether the Command Palette must leave `action` unselected until the user moves to it.
pub(crate) fn needs_explicit_choice(action: &dyn Action) -> bool {
    SHORTCUTS
        .iter()
        .any(|shortcut| shortcut.needs_explicit_choice && shortcut.contains(action.name()))
}

/// Registers Shale's full keyboard shortcut map with GPUI.
///
/// Call once during application startup after `gpui_kit::init(cx)`.
pub fn register_keybindings(cx: &mut App) {
    cx.bind_keys(key_bindings());
}

/// Every key binding of Shale's own window.
fn key_bindings() -> Vec<KeyBinding> {
    let is_mac = cfg!(target_os = "macos");
    let mut bindings = Vec::new();
    for shortcut in SHORTCUTS {
        for &context in shortcut.contexts {
            for action in shortcut.actions {
                for &keystroke in action.keystrokes(is_mac) {
                    bindings.push((action.bind)(keystroke, context));
                }
            }
        }
    }

    // Not a Shale action, so it is not in `SHORTCUTS`.
    let copy = if is_mac { "cmd-c" } else { "ctrl-c" };
    bindings.push(KeyBinding::new(copy, Copy, Some("Shale > ArtifactCode")));
    bindings
}

/// Shortcuts of Shale's own window that a global shortcut must not take, read
/// from the key bindings so that a new binding is covered without a second list.
///
/// Quick Ask is left out, because it is what the global shortcut opens.
#[must_use]
pub fn in_app_shortcuts() -> Vec<InAppShortcut> {
    key_bindings()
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

/// The rules for the global shortcut on this platform, shared by Settings and
/// the shortcut hints.
pub(crate) fn global_shortcut_rules() -> &'static ShortcutRules {
    static RULES: LazyLock<ShortcutRules> = LazyLock::new(|| {
        ShortcutRules::for_platform(Platform::current()).with_in_app_shortcuts(in_app_shortcuts())
    });
    &RULES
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
fn action_label(action_name: &str) -> String {
    let name = action_name.rsplit("::").next().unwrap_or(action_name);
    match name {
        // Called something else in the rest of the interface.
        "NewChat" => return "New chat".to_owned(),
        "FocusSearch" => return "Find in chat".to_owned(),
        "EditAndBranch" => return "Edit & branch".to_owned(),
        "ToggleArenaMode" => return "Multi-Model Arena".to_owned(),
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
}
