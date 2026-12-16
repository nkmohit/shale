//! GPUI keyboard actions and keybinding registration for Shale.

use gpui_kit::{App, KeyBinding};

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
        DismissOverlay,
        ToggleTheme,
        TogglePerfChip,
        ToggleKeyboardCheatSheet,
        ZoomIn,
        ZoomOut,
        ZoomReset,
    ]
);

/// Registers Shale's full keyboard shortcut map with GPUI.
///
/// Call once during application startup after `gpui_kit::init(cx)`.
pub fn register_keybindings(cx: &mut App) {
    let ctx = Some("Shale");
    let approval_ctx = Some("Shale && PendingApproval");
    let approval_input_ctx = Some("(Shale && PendingApproval) > Input");

    #[cfg(target_os = "macos")]
    cx.bind_keys([
        KeyBinding::new("cmd-k", OpenCommandPalette, ctx),
        KeyBinding::new("cmd-shift-space", ToggleQuickAsk, ctx),
        KeyBinding::new("cmd-n", NewChat, ctx),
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
        KeyBinding::new("cmd-shift-t", ToggleTheme, ctx),
        KeyBinding::new("cmd-shift-p", TogglePerfChip, ctx),
        KeyBinding::new("cmd-/", ToggleKeyboardCheatSheet, ctx),
        KeyBinding::new("cmd-=", ZoomIn, ctx),
        KeyBinding::new("cmd-+", ZoomIn, ctx),
        KeyBinding::new("cmd--", ZoomOut, ctx),
        KeyBinding::new("cmd-0", ZoomReset, ctx),
        KeyBinding::new("escape", DismissOverlay, ctx),
    ]);

    #[cfg(not(target_os = "macos"))]
    cx.bind_keys([
        KeyBinding::new("ctrl-k", OpenCommandPalette, ctx),
        KeyBinding::new("ctrl-shift-space", ToggleQuickAsk, ctx),
        KeyBinding::new("ctrl-n", NewChat, ctx),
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
        KeyBinding::new("ctrl-shift-t", ToggleTheme, ctx),
        KeyBinding::new("ctrl-shift-p", TogglePerfChip, ctx),
        KeyBinding::new("ctrl-/", ToggleKeyboardCheatSheet, ctx),
        KeyBinding::new("ctrl-=", ZoomIn, ctx),
        KeyBinding::new("ctrl-+", ZoomIn, ctx),
        KeyBinding::new("ctrl--", ZoomOut, ctx),
        KeyBinding::new("ctrl-0", ZoomReset, ctx),
        KeyBinding::new("escape", DismissOverlay, ctx),
    ]);
}
