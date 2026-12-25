//! Native application menu bar for macOS.
//!
//! Workspace items reuse the actions that [`crate::ShaleRootView`] already
//! handles, so AppKit disables them whenever the focused window cannot perform
//! them (for example "Toggle Sidebar" in the standalone Quick Ask window). The
//! app and window commands that no view owns are handled globally here.

use gpui_kit::component::input::{Copy, Cut, Paste, Redo, SelectAll, Undo};
use gpui_kit::{App, Menu, MenuItem, OsAction, PromptLevel, Window};

use crate::actions::{
    About, BringAllToFront, Hide, HideOthers, Minimize, NewWindow, OpenDocumentation, OpenSettings,
    Quit, ShowAll, ToggleInspector, ToggleKeyboardCheatSheet, ToggleSidebar, ZoomIn, ZoomOut,
    ZoomReset, ZoomWindow,
};
use crate::views::model_markdown::open_fixed_page;

/// Page opened by Help > Shale Documentation.
const DOCUMENTATION_URL: &str = concat!(env!("CARGO_PKG_REPOSITORY"), "#documentation");

/// Installs the native menu bar and the global handlers behind its app and
/// window commands.
///
/// Call once during startup, after [`crate::register_keybindings`]: GPUI reads
/// each item's key equivalent from the keymap when the menus are set, so
/// bindings registered later would not appear in the menu bar.
pub fn register_app_menus(cx: &mut App) {
    cx.on_action(|_: &About, cx| with_active_window(cx, show_about))
        .on_action(|_: &Hide, cx| cx.hide())
        .on_action(|_: &HideOthers, cx| cx.hide_other_apps())
        .on_action(|_: &ShowAll, cx| cx.unhide_other_apps())
        .on_action(|_: &Quit, cx| cx.quit())
        .on_action(|_: &Minimize, cx| with_active_window(cx, |window, _| window.minimize_window()))
        .on_action(|_: &ZoomWindow, cx| with_active_window(cx, |window, _| window.zoom_window()))
        .on_action(|_: &BringAllToFront, cx| cx.defer(bring_all_to_front))
        .on_action(|_: &OpenDocumentation, cx| open_fixed_page(DOCUMENTATION_URL, cx));

    cx.set_menus(app_menus());
}

/// Refreshes the native menu bar's key equivalents after the keymap changes.
#[cfg(target_os = "macos")]
pub(crate) fn refresh_app_menus(cx: &mut App) {
    cx.set_menus(app_menus());
}

/// Builds the menu bar in macOS order. The first menu is the application menu.
fn app_menus() -> Vec<Menu> {
    vec![
        Menu::new("Shale").items([
            MenuItem::action("About Shale", About),
            MenuItem::separator(),
            MenuItem::action("Settings…", OpenSettings),
            MenuItem::separator(),
            MenuItem::action("Hide Shale", Hide),
            MenuItem::action("Hide Others", HideOthers),
            MenuItem::action("Show All", ShowAll),
            MenuItem::separator(),
            MenuItem::action("Quit Shale", Quit),
        ]),
        // The OS actions give these items their standard AppKit selectors, so
        // they also work in native panels such as the file picker.
        Menu::new("Edit").items([
            MenuItem::os_action("Undo", Undo, OsAction::Undo),
            MenuItem::os_action("Redo", Redo, OsAction::Redo),
            MenuItem::separator(),
            MenuItem::os_action("Cut", Cut, OsAction::Cut),
            MenuItem::os_action("Copy", Copy, OsAction::Copy),
            MenuItem::os_action("Paste", Paste, OsAction::Paste),
            MenuItem::separator(),
            MenuItem::os_action("Select All", SelectAll, OsAction::SelectAll),
        ]),
        Menu::new("View").items([
            MenuItem::action("Toggle Sidebar", ToggleSidebar),
            MenuItem::action("Toggle Inspector", ToggleInspector),
            MenuItem::separator(),
            MenuItem::action("Zoom In", ZoomIn),
            MenuItem::action("Zoom Out", ZoomOut),
            MenuItem::action("Actual Size", ZoomReset),
        ]),
        // GPUI hands the menu named "Window" to AppKit, which appends the list
        // of open windows to it.
        Menu::new("Window").items([
            MenuItem::action("New Window", NewWindow),
            MenuItem::separator(),
            MenuItem::action("Minimize", Minimize),
            MenuItem::action("Zoom", ZoomWindow),
            MenuItem::separator(),
            MenuItem::action("Bring All to Front", BringAllToFront),
        ]),
        Menu::new("Help").items([
            MenuItem::action("Keyboard Shortcuts", ToggleKeyboardCheatSheet),
            MenuItem::action("Shale Documentation", OpenDocumentation),
        ]),
    ]
}

/// Runs `f` on the active window, if there is one.
///
/// Global action handlers run while GPUI is still updating the window that
/// dispatched the action, and a nested update of that window fails. Deferring
/// lets the dispatch finish first.
fn with_active_window(cx: &mut App, f: impl FnOnce(&mut Window, &mut App) + 'static) {
    cx.defer(move |cx| {
        if let Some(active) = cx.active_window()
            && let Err(err) = active.update(cx, |_, window, cx| f(window, cx))
        {
            tracing::warn!(error = %err, "menu command could not reach the active window");
        }
    });
}

fn show_about(window: &mut Window, cx: &mut App) {
    // The only button closes the dialog, so its answer carries no information.
    drop(window.prompt(
        PromptLevel::Info,
        "Shale",
        Some(concat!(
            "Version ",
            env!("CARGO_PKG_VERSION"),
            "\n",
            env!("CARGO_PKG_REPOSITORY")
        )),
        &["OK"],
        cx,
    ));
}

/// Raises every Shale window while keeping their relative order.
fn bring_all_to_front(cx: &mut App) {
    // The stack is ordered front to back, so raising in reverse leaves the
    // frontmost window on top and focused.
    for handle in cx.window_stack().unwrap_or_default().into_iter().rev() {
        if let Err(err) = handle.update(cx, |_, window, _| window.activate_window()) {
            tracing::warn!(error = %err, "could not bring a window to the front");
        }
    }
}
