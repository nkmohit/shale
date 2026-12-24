use std::sync::Arc;

use gpui_kit::{AppContext as _, px};
use shale_core::NotificationLevel;

use crate::state::ShaleUiState;

use super::ShaleRootView;

// GPUI's simulated dialogs can only answer or cancel, so the failure is passed in directly.
/// Repeats what GPUI does to a name after the macOS save panel closed.
fn shortened_by_gpui(name: &str) -> String {
    match name.split('.').collect::<Vec<_>>()[..] {
        [stem, second, third] if second.starts_with(third) => format!("{stem}.{second}"),
        _ => name.to_owned(),
    }
}

#[test]
fn save_panel_names_that_gpui_shortens_are_recognized_and_not_suggested_426() {
    for name in ["notes.md.md", "notes.md.m", "notes.md.", "chat 1.10.1"] {
        let shortened = shortened_by_gpui(name);
        assert_ne!(shortened, name);
        assert!(super::save_panel_may_have_shortened(shortened.as_ref()));
    }
    for name in ["notes", "notes.v2.md", "a.b.c.md"] {
        assert_eq!(shortened_by_gpui(name), name);
        assert!(!super::save_panel_may_have_shortened(name.as_ref()));
    }
    for (name, suggested) in [
        ("notes.md", "notes.md"),
        ("notes.v2.md", "notes.v2.md"),
        ("notes.md.md", "notes.md"),
        ("notes.mdraft.md", "notes-mdraft.md"),
    ] {
        assert_eq!(super::name_kept_by_save_panel(name), suggested);
        assert_eq!(shortened_by_gpui(suggested), suggested);
    }
}

#[gpui_kit::test]
fn picker_that_cannot_open_reports_an_error_and_keeps_the_path(cx: &mut gpui_kit::TestAppContext) {
    cx.update(gpui_kit::init);
    let mut content = None;
    let handle = cx.open_window(gpui_kit::size(px(1000.), px(700.)), |window, cx| {
        let view = cx.new(|cx| {
            ShaleRootView::with_state(ShaleUiState::default(), Arc::new(|_| {}), window, cx)
        });
        content = Some(view.clone());
        gpui_kit::base::Root::new(view, window, cx)
    });
    let view = content.expect("root view constructed");

    cx.update_window(handle.into(), |_, window, cx| {
        view.update(cx, |this, cx| {
            let input = this.ensure_import_path_input(window, cx);
            input.update(cx, |s, cx| s.set_value("/tmp/typed.json", window, cx));
            this.apply_picked_path(&input, Err("no file chooser portal"), window, cx);

            assert_eq!(input.read(cx).value().as_ref(), "/tmp/typed.json");
            let toast = this
                .state
                .notifications
                .iter()
                .find(|n| n.title == "Could not open file picker")
                .expect("the failure must be reported");
            assert_eq!(toast.level, NotificationLevel::Error);
            assert!(toast.message.contains("no file chooser portal"));
        });
    })
    .unwrap();
}
