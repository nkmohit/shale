//! GPUI keyboard actions and keybinding registration for Shale.

use std::sync::LazyLock;

use gpui_kit::{App, KeyBinding, Keystroke};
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
        EditAndBranch,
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

/// Registers Shale's full keyboard shortcut map with GPUI.
///
/// Call once during application startup after `gpui_kit::init(cx)`.
pub fn register_keybindings(cx: &mut App) {
    cx.bind_keys(key_bindings());
}

/// Every key binding of Shale's own window.
fn key_bindings() -> Vec<KeyBinding> {
    let ctx = Some("Shale");
    let approval_ctx = Some("Shale && PendingApproval");
    let approval_input_ctx = Some("(Shale && PendingApproval) > Input");

    #[cfg(target_os = "macos")]
    let bindings = vec![
        KeyBinding::new("cmd-k", OpenCommandPalette, ctx),
        KeyBinding::new("cmd-shift-space", ToggleQuickAsk, ctx),
        KeyBinding::new("cmd-n", NewChat, ctx),
        KeyBinding::new("cmd-shift-n", NewWindow, ctx),
        KeyBinding::new("cmd-enter", SendPrompt, ctx),
        KeyBinding::new("cmd-enter", ApprovePendingTool, approval_ctx),
        KeyBinding::new("cmd-backspace", DenyPendingTool, approval_ctx),
        KeyBinding::new("cmd-enter", ApprovePendingTool, approval_input_ctx),
        KeyBinding::new("cmd-backspace", DenyPendingTool, approval_input_ctx),
        KeyBinding::new("cmd-shift-a", ToggleArenaMode, ctx),
        KeyBinding::new("cmd-,", OpenSettings, ctx),
        KeyBinding::new("cmd-1", SelectPreset1, ctx),
        KeyBinding::new("cmd-2", SelectPreset2, ctx),
        KeyBinding::new("cmd-3", SelectPreset3, ctx),
        KeyBinding::new("cmd-4", SelectPreset4, ctx),
        KeyBinding::new("cmd-5", SelectPreset5, ctx),
        KeyBinding::new("cmd-6", SelectPreset6, ctx),
        KeyBinding::new("cmd-7", SelectPreset7, ctx),
        KeyBinding::new("cmd-8", SelectPreset8, ctx),
        KeyBinding::new("cmd-9", SelectPreset9, ctx),
        KeyBinding::new("cmd-f", FocusSearch, ctx),
        KeyBinding::new("cmd-e", EditAndBranch, ctx),
        KeyBinding::new("cmd-.", StopGeneration, ctx),
        KeyBinding::new("cmd-b", ToggleSidebar, ctx),
        KeyBinding::new("cmd-i", ToggleInspector, ctx),
        KeyBinding::new("cmd-shift-e", ToggleArtifactPane, ctx),
        KeyBinding::new("cmd-shift-d", CycleArtifactViewMode, ctx),
        KeyBinding::new("cmd-[", PrevArtifactVersion, ctx),
        KeyBinding::new("cmd-]", NextArtifactVersion, ctx),
        KeyBinding::new("alt-up", PrevDiffHunk, ctx),
        KeyBinding::new("alt-down", NextDiffHunk, ctx),
        KeyBinding::new("cmd-shift-c", CopyActiveArtifact, ctx),
        KeyBinding::new("cmd-u", AttachFile, ctx),
        KeyBinding::new("cmd-shift-v", PasteRaw, ctx),
        KeyBinding::new("cmd-shift-s", ToggleSystemPromptEditor, ctx),
        KeyBinding::new("cmd-shift-t", ToggleTheme, ctx),
        KeyBinding::new("cmd-shift-p", TogglePerfChip, ctx),
        KeyBinding::new("cmd-shift-b", ToggleContextBudget, ctx),
        KeyBinding::new("cmd-shift-m", CompactActiveBranch, ctx),
        KeyBinding::new("cmd-shift-r", RegenerateConversationTitle, ctx),
        KeyBinding::new("cmd-/", ToggleKeyboardCheatSheet, ctx),
        KeyBinding::new("cmd-=", ZoomIn, ctx),
        KeyBinding::new("cmd-+", ZoomIn, ctx),
        KeyBinding::new("cmd--", ZoomOut, ctx),
        KeyBinding::new("cmd-0", ZoomReset, ctx),
        KeyBinding::new("f6", CyclePaneNext, ctx),
        KeyBinding::new("shift-f6", CyclePanePrev, ctx),
        KeyBinding::new("escape", DismissOverlay, ctx),
        // Standard macOS app and window shortcuts, shown in the menu bar. The
        // context keeps them recordable while capturing a global shortcut.
        KeyBinding::new("cmd-h", Hide, ctx),
        KeyBinding::new("cmd-alt-h", HideOthers, ctx),
        KeyBinding::new("cmd-q", Quit, ctx),
        KeyBinding::new("cmd-m", Minimize, ctx),
    ];

    #[cfg(not(target_os = "macos"))]
    let bindings = vec![
        KeyBinding::new("ctrl-k", OpenCommandPalette, ctx),
        KeyBinding::new("ctrl-shift-space", ToggleQuickAsk, ctx),
        KeyBinding::new("ctrl-n", NewChat, ctx),
        KeyBinding::new("ctrl-shift-n", NewWindow, ctx),
        KeyBinding::new("ctrl-enter", SendPrompt, ctx),
        KeyBinding::new("ctrl-enter", ApprovePendingTool, approval_ctx),
        KeyBinding::new("ctrl-backspace", DenyPendingTool, approval_ctx),
        KeyBinding::new("ctrl-enter", ApprovePendingTool, approval_input_ctx),
        KeyBinding::new("ctrl-backspace", DenyPendingTool, approval_input_ctx),
        KeyBinding::new("ctrl-shift-a", ToggleArenaMode, ctx),
        KeyBinding::new("ctrl-,", OpenSettings, ctx),
        KeyBinding::new("ctrl-1", SelectPreset1, ctx),
        KeyBinding::new("ctrl-2", SelectPreset2, ctx),
        KeyBinding::new("ctrl-3", SelectPreset3, ctx),
        KeyBinding::new("ctrl-4", SelectPreset4, ctx),
        KeyBinding::new("ctrl-5", SelectPreset5, ctx),
        KeyBinding::new("ctrl-6", SelectPreset6, ctx),
        KeyBinding::new("ctrl-7", SelectPreset7, ctx),
        KeyBinding::new("ctrl-8", SelectPreset8, ctx),
        KeyBinding::new("ctrl-9", SelectPreset9, ctx),
        KeyBinding::new("ctrl-f", FocusSearch, ctx),
        KeyBinding::new("ctrl-e", EditAndBranch, ctx),
        KeyBinding::new("ctrl-.", StopGeneration, ctx),
        KeyBinding::new("ctrl-b", ToggleSidebar, ctx),
        KeyBinding::new("ctrl-i", ToggleInspector, ctx),
        KeyBinding::new("ctrl-shift-e", ToggleArtifactPane, ctx),
        KeyBinding::new("ctrl-shift-d", CycleArtifactViewMode, ctx),
        KeyBinding::new("ctrl-[", PrevArtifactVersion, ctx),
        KeyBinding::new("ctrl-]", NextArtifactVersion, ctx),
        KeyBinding::new("alt-up", PrevDiffHunk, ctx),
        KeyBinding::new("alt-down", NextDiffHunk, ctx),
        KeyBinding::new("ctrl-shift-c", CopyActiveArtifact, ctx),
        KeyBinding::new("ctrl-u", AttachFile, ctx),
        KeyBinding::new("ctrl-shift-v", PasteRaw, ctx),
        KeyBinding::new("ctrl-shift-s", ToggleSystemPromptEditor, ctx),
        KeyBinding::new("ctrl-shift-t", ToggleTheme, ctx),
        KeyBinding::new("ctrl-shift-p", TogglePerfChip, ctx),
        KeyBinding::new("ctrl-shift-b", ToggleContextBudget, ctx),
        KeyBinding::new("ctrl-shift-m", CompactActiveBranch, ctx),
        KeyBinding::new("ctrl-shift-r", RegenerateConversationTitle, ctx),
        KeyBinding::new("ctrl-/", ToggleKeyboardCheatSheet, ctx),
        KeyBinding::new("ctrl-=", ZoomIn, ctx),
        KeyBinding::new("ctrl-+", ZoomIn, ctx),
        KeyBinding::new("ctrl--", ZoomOut, ctx),
        KeyBinding::new("ctrl-0", ZoomReset, ctx),
        KeyBinding::new("f6", CyclePaneNext, ctx),
        KeyBinding::new("shift-f6", CyclePanePrev, ctx),
        KeyBinding::new("escape", DismissOverlay, ctx),
    ];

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
        "NewChat" => return "New Conversation".to_owned(),
        "FocusSearch" => return "Find in Chat".to_owned(),
        "EditAndBranch" => return "Edit & Branch".to_owned(),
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

#[cfg(test)]
mod tests {
    use super::*;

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
