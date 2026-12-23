use super::helpers::*;
use super::*;

use gpui_kit::{Action, OwnedMenuItem};
use shale_ui::actions::{
    About, OpenDocumentation, OpenSettings, ToggleInspector, ToggleKeyboardCheatSheet,
    ToggleSidebar, ZoomIn,
};
use shale_ui::register_app_menus;

/// Every action item of the registered menu bar as (menu, item, action).
fn registered_items(cx: &mut TestAppContext) -> Vec<(String, String, Box<dyn Action>)> {
    let menus = cx
        .update(|cx| cx.get_menus())
        .expect("test platform reports menus");
    let mut items = Vec::new();
    for menu in menus {
        for item in menu.items {
            if let OwnedMenuItem::Action { name, action, .. } = item {
                items.push((menu.name.to_string(), name, action));
            }
        }
    }
    items
}

#[gpui_kit::test]
fn menu_bar_registers_standard_menus_in_macos_order(cx: &mut TestAppContext) {
    let _ = mount_window(cx, demo_showcase_state());
    cx.update(register_app_menus);

    let items = registered_items(cx);
    let titles: Vec<(&str, &str)> = items
        .iter()
        .map(|(menu, item, _)| (menu.as_str(), item.as_str()))
        .collect();
    assert_eq!(
        titles,
        [
            ("Shale", "About Shale"),
            ("Shale", "Settings…"),
            ("Shale", "Hide Shale"),
            ("Shale", "Hide Others"),
            ("Shale", "Show All"),
            ("Shale", "Quit Shale"),
            ("Edit", "Undo"),
            ("Edit", "Redo"),
            ("Edit", "Cut"),
            ("Edit", "Copy"),
            ("Edit", "Paste"),
            ("Edit", "Select All"),
            ("View", "Toggle Sidebar"),
            ("View", "Toggle Inspector"),
            ("View", "Zoom In"),
            ("View", "Zoom Out"),
            ("View", "Actual Size"),
            ("Window", "New Window"),
            ("Window", "Minimize"),
            ("Window", "Zoom"),
            ("Window", "Bring All to Front"),
            ("Help", "Keyboard Shortcuts"),
            ("Help", "Shale Documentation"),
        ]
    );
}

/// The macOS backend shows the first binding of an action as its key equivalent
/// (none of Shale's contexts match the ones it prefers).
#[cfg(target_os = "macos")]
#[gpui_kit::test]
fn menu_items_show_expected_key_equivalents(cx: &mut TestAppContext) {
    let _ = mount_window(cx, demo_showcase_state());
    cx.update(register_app_menus);

    let items = registered_items(cx);
    let keymap = cx.update(|cx| cx.key_bindings());
    let keymap = keymap.borrow();
    let equivalents: Vec<(&str, String)> = items
        .iter()
        .filter_map(|(_, item, action)| {
            let binding = keymap.bindings_for_action(action.as_ref()).next()?;
            let [keystroke] = binding.keystrokes() else {
                panic!("{item} is bound to a chord, which a menu cannot display");
            };
            let modifiers = keystroke.modifiers();
            let mut keys = String::new();
            for (held, symbol) in [
                (modifiers.control, '⌃'),
                (modifiers.alt, '⌥'),
                (modifiers.shift, '⇧'),
                (modifiers.platform, '⌘'),
            ] {
                if held {
                    keys.push(symbol);
                }
            }
            keys.push_str(&keystroke.key().to_uppercase());
            Some((item.as_str(), keys))
        })
        .collect();
    let equivalents: Vec<(&str, &str)> = equivalents
        .iter()
        .map(|(item, keys)| (*item, keys.as_str()))
        .collect();
    assert_eq!(
        equivalents,
        [
            ("Settings…", "⌘,"),
            ("Hide Shale", "⌘H"),
            ("Hide Others", "⌥⌘H"),
            ("Quit Shale", "⌘Q"),
            ("Undo", "⌘Z"),
            ("Redo", "⇧⌘Z"),
            ("Cut", "⌘X"),
            ("Copy", "⌘C"),
            ("Paste", "⌘V"),
            ("Select All", "⌘A"),
            ("Toggle Sidebar", "⌘B"),
            ("Toggle Inspector", "⌘I"),
            ("Zoom In", "⌘="),
            ("Zoom Out", "⌘-"),
            ("Actual Size", "⌘0"),
            ("New Window", "⇧⌘N"),
            ("Minimize", "⌘M"),
            ("Keyboard Shortcuts", "⌘/"),
        ]
    );
}

#[gpui_kit::test]
fn every_menu_item_is_available_while_the_composer_is_focused(cx: &mut TestAppContext) {
    let (handle, view, _) = mount_window(cx, demo_showcase_state());
    cx.update(register_app_menus);
    let items = registered_items(cx);

    cx.update_window(handle.into(), |_, window, cx| {
        let composer = view.read(cx).composer_input().clone();
        composer.update(cx, |input, cx| input.focus(window, cx));
        window.render_frame(cx);
        let unavailable: Vec<&str> = items
            .iter()
            .filter(|(_, _, action)| !window.is_action_available(action.as_ref(), cx))
            .map(|(_, item, _)| item.as_str())
            .collect();
        assert!(unavailable.is_empty(), "no handler for {unavailable:?}");
    })
    .unwrap();
}

#[gpui_kit::test]
fn menu_actions_reach_the_workspace(cx: &mut TestAppContext) {
    let (handle, view, _) = mount_window(cx, demo_showcase_state());
    cx.update(register_app_menus);
    cx.update_window(handle.into(), |_, window, cx| window.render_frame(cx))
        .unwrap();
    let (sidebar_collapsed, font_scale) = cx.update(|cx| {
        let state = view.read(cx).state();
        (state.sidebar_collapsed, state.ui_font_scale)
    });

    cx.dispatch_action(handle.into(), ToggleSidebar);
    cx.dispatch_action(handle.into(), ToggleInspector);
    cx.dispatch_action(handle.into(), ZoomIn);
    cx.dispatch_action(handle.into(), ToggleKeyboardCheatSheet);
    cx.update(|cx| {
        let state = view.read(cx).state();
        assert_eq!(state.sidebar_collapsed, !sidebar_collapsed);
        assert!(state.ui_font_scale > font_scale);
        assert!(state.keyboard_cheatsheet_open);
    });

    cx.dispatch_action(handle.into(), OpenSettings);
    cx.update(|cx| assert_eq!(view.read(cx).state().mode, AppMode::Settings));
}

#[gpui_kit::test]
fn about_shows_the_version_and_documentation_opens_the_repository(cx: &mut TestAppContext) {
    let (handle, _, _) = mount_window(cx, demo_showcase_state());
    cx.update(register_app_menus);
    cx.update_window(handle.into(), |_, window, cx| {
        window.activate_window();
        window.render_frame(cx);
    })
    .unwrap();

    cx.dispatch_action(handle.into(), About);
    let (title, detail) = cx.pending_prompt().expect("About opens a dialog");
    assert_eq!(title, "Shale");
    assert!(detail.contains(env!("CARGO_PKG_VERSION")), "{detail}");
    cx.simulate_prompt_answer("OK");

    cx.dispatch_action(handle.into(), OpenDocumentation);
    assert_eq!(
        cx.opened_url().as_deref(),
        Some("https://github.com/nkmohit/shale#documentation")
    );
}
