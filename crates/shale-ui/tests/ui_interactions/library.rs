//! Export and import of the whole library in Settings → Data (#565).

use shale_core::library::{
    LibraryCounts, LibraryImportChoices, LibraryImportReport, LibraryKnowledgeFolder,
    LibraryTransferUpdate,
};
use shale_core::{FileIdentity, WindowId};

use super::helpers::*;
use super::*;

struct LibraryWindow {
    handle: WindowHandle<Root>,
    view: Entity<ShaleRootView>,
    commands: Arc<Mutex<Vec<AppCommand>>>,
    window_id: WindowId,
}

impl LibraryWindow {
    fn open(cx: &mut TestAppContext) -> Self {
        let mut state = demo_showcase_state();
        state.mode = AppMode::Settings;
        state.settings_tab = SettingsTab::Data;
        // High enough that the card at the end of the page needs no scrolling.
        let (handle, view, commands) =
            mount_window_with_size(cx, state, size(px(1440.), px(3000.)));
        let window_id = cx.update(|cx| view.read(cx).state().window_id);
        Self {
            handle,
            view,
            commands,
            window_id,
        }
    }

    fn click(&self, cx: &mut TestAppContext, id: impl Into<gpui_kit::ElementId>) {
        let id = id.into();
        cx.update_window(self.handle.into(), |_, window, cx| {
            window.render_frame(cx);
            window.click(id, cx);
        })
        .unwrap();
        cx.run_until_parked();
    }

    fn receive(&self, cx: &mut TestAppContext, window_id: WindowId, update: LibraryTransferUpdate) {
        cx.update_window(self.handle.into(), |_, window, cx| {
            let update = Box::new(update);
            let event = CoreEvent::LibraryTransferUpdated { window_id, update };
            self.view
                .update(cx, |v, cx| v.apply_core_event(event, window, cx));
        })
        .unwrap();
    }

    fn sent(&self) -> Vec<AppCommand> {
        self.commands.lock().unwrap().drain(..).collect()
    }
}

fn some_file() -> FileIdentity {
    FileIdentity {
        file_id: Some((1, 2)),
        size: 3,
        modified: None,
    }
}

#[gpui_kit::test]
fn library_export_asks_before_it_replaces_a_file_565(cx: &mut TestAppContext) {
    let window = LibraryWindow::open(cx);
    let destination = std::path::PathBuf::from("/tmp/picked/mine.shalelibrary");
    window.click(cx, "settings-library-export-btn");
    cx.simulate_new_path_selection(|_| Some(destination.clone()));
    cx.run_until_parked();
    let exports = |commands: Vec<AppCommand>| -> Vec<SavePermission> {
        commands
            .into_iter()
            .filter_map(|command| match command {
                AppCommand::ExportLibrary {
                    window_id,
                    destination: path,
                    permission,
                } => {
                    assert_eq!((window_id, path), (window.window_id, destination.clone()));
                    Some(permission)
                }
                _ => None,
            })
            .collect()
    };
    assert_eq!(exports(window.sent()), [SavePermission::CreateOnly]);

    let question = LibraryTransferUpdate::NeedsReplaceConfirmation {
        destination: destination.clone(),
        existing: some_file(),
    };
    window.receive(cx, window.window_id, question.clone());
    window.click(cx, "settings-library-close-btn");
    assert_eq!(exports(window.sent()), []);
    window.receive(cx, window.window_id, question);
    window.click(cx, "settings-library-replace-btn");
    assert_eq!(
        exports(window.sent()),
        [SavePermission::Replace(some_file())]
    );
    window.click(cx, "settings-library-stop-btn");
    assert!(matches!(
        window.sent().as_slice(),
        [AppCommand::StopLibraryTransfer]
    ));
}

#[gpui_kit::test]
fn library_import_starts_only_after_the_preview_and_replaces_only_with_a_yes_565(
    cx: &mut TestAppContext,
) {
    let window = LibraryWindow::open(cx);
    window.click(cx, "settings-library-import-btn");
    let source = std::path::PathBuf::from("/tmp/picked/mine.shalelibrary");
    cx.simulate_path_prompt_response(|options| {
        assert!(options.files && !options.multiple);
        Some(vec![source.clone()])
    });
    cx.run_until_parked();
    assert!(matches!(
        window.sent().as_slice(),
        [AppCommand::PreviewLibraryImport { source: path, .. }] if *path == source
    ));

    let report = LibraryImportReport {
        added: LibraryCounts {
            chats: 1,
            ..Default::default()
        },
        differing: vec!["preset \"Mine\"".into()],
        differing_settings: vec!["Theme: A → B".into()],
        knowledge_folders: vec![LibraryKnowledgeFolder {
            name: "Docs".into(),
            path: "/elsewhere/docs".into(),
        }],
        ..Default::default()
    };
    let preview = LibraryTransferUpdate::Previewed {
        source: source.clone(),
        file: some_file(),
        report: report.clone(),
    };
    let choices_sent = |commands: Vec<AppCommand>| match commands.as_slice() {
        [
            AppCommand::ImportLibrary {
                source: path,
                file,
                choices,
                ..
            },
        ] => {
            assert_eq!((path, file), (&source, &some_file()));
            *choices
        }
        other => panic!("one import was expected: {other:?}"),
    };
    window.receive(cx, window.window_id, preview.clone());
    window.click(cx, "settings-library-confirm-btn");
    assert_eq!(choices_sent(window.sent()), LibraryImportChoices::default());

    // An earlier yes does not count for the next preview.
    for _ in 0..2 {
        window.receive(cx, window.window_id, preview.clone());
        window.click(cx, "settings-library-settings-switch");
        window.click(cx, "settings-library-confirm-btn");
        assert_eq!(
            choices_sent(window.sent()),
            LibraryImportChoices {
                replace_presets_and_prompts: false,
                apply_settings: true,
            }
        );
    }

    // The folder in the file is never added by itself. The user chooses one.
    window.receive(
        cx,
        window.window_id,
        LibraryTransferUpdate::Imported(report),
    );
    assert!(window.sent().is_empty());
    window.click(cx, ("settings-library-folder-btn", 0_usize));
    cx.simulate_path_prompt_response(|options| {
        assert!(options.directories);
        Some(vec!["/here/docs".into()])
    });
    cx.run_until_parked();
    assert!(matches!(
        window.sent().as_slice(),
        [AppCommand::AddKnowledgeFolder { path }] if path == "/here/docs"
    ));
}

#[gpui_kit::test]
fn library_answer_for_another_window_is_ignored_565(cx: &mut TestAppContext) {
    let window = LibraryWindow::open(cx);
    let failed = LibraryTransferUpdate::Failed {
        reason: "no".into(),
    };
    let shows_result = |cx: &mut TestAppContext| {
        cx.update_window(window.handle.into(), |_, window, cx| {
            window.render_frame(cx);
            window.try_find("settings-library-result").is_some()
        })
        .unwrap()
    };
    window.receive(cx, WindowId::new(), failed.clone());
    assert!(!shows_result(cx));
    window.receive(cx, window.window_id, failed);
    assert!(shows_result(cx));
}
