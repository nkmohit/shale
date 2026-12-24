//! File dialogs of the system for import, export, backup and knowledge folders.

use std::time::Duration;

use gpui_kit::component::input::InputState;
use gpui_kit::{Context, Entity, Window};
use shale_core::{
    AppCommand, ConversationId, NotificationLevel, SavePermission, is_portal_document,
};

use super::{ExportClick, PickedExport, ShaleRootView};

impl ShaleRootView {
    /// Opens the native OS file picker to choose a database backup. Settings then asks for
    /// confirmation before anything happens.
    pub(crate) fn prompt_database_restore(&mut self, cx: &mut Context<Self>) {
        let rx = cx.prompt_for_paths(gpui_kit::PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some("Choose a Shale backup".into()),
        });
        cx.spawn(async move |weak, cx| {
            if let Ok(Ok(Some(paths))) = rx.await
                && let Some(first) = paths.into_iter().next()
            {
                let path = first.to_string_lossy().into_owned();
                let _ = weak.update(cx, |this, cx| {
                    this.state.database_restore_candidate = Some(path);
                    cx.notify();
                });
            }
        })
        .detach();
    }

    /// Opens the native OS folder picker to register and index a local knowledge folder.
    pub(crate) fn prompt_add_knowledge_folder(
        &mut self,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let rx = cx.prompt_for_paths(gpui_kit::PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some("Add local knowledge folder".into()),
        });
        cx.spawn(async move |weak, cx| {
            if let Ok(Ok(Some(paths))) = rx.await
                && let Some(first) = paths.into_iter().next()
            {
                let path_str = first.to_string_lossy().into_owned();
                let _ = weak.update(cx, |this, cx| {
                    this.emit_command(AppCommand::AddKnowledgeFolder { path: path_str });
                    cx.notify();
                });
            }
        })
        .detach();
    }

    /// Opens the native OS file picker and fills `input` with the chosen file's path.
    ///
    /// Choosing a file does not start the import, so the path can still be reviewed or edited.
    pub(crate) fn browse_import_file(
        &mut self,
        input: Entity<InputState>,
        prompt: &'static str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let rx = cx.prompt_for_paths(gpui_kit::PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some(prompt.into()),
        });
        cx.spawn_in(window, async move |weak, cx| {
            // A dropped sender means that the dialog went away without an answer.
            let Ok(selection) = rx.await else { return };
            let selection = selection.map(|paths| paths.and_then(|p| p.into_iter().next()));
            let _ = weak.update_in(cx, |this, window, cx| {
                // The field holds text, so such a path would name a file that does not exist.
                if let Ok(Some(path)) = &selection
                    && path.to_str().is_none()
                {
                    this.state.push_notification(
                        NotificationLevel::Error,
                        "Cannot import this file",
                        "Its name or folder contains characters that are not valid text. Rename it, then browse again.",
                    );
                    cx.notify();
                    return;
                }
                this.apply_picked_path(&input, selection, window, cx);
            });
        })
        .detach();
    }

    /// Opens the native OS save panel and fills the custom export path with the chosen destination.
    ///
    /// The panel starts in the Downloads folder with `suggested_name` as the file name.
    pub(crate) fn browse_export_destination(
        &mut self,
        suggested_name: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(conversation_id) = self.state.active_conversation_id() else {
            return;
        };
        // Only builds a path. If the folder does not exist, the OS dialog picks its own start.
        let directory = self
            .state
            .home_dir
            .as_ref()
            .map(|home| home.join("Downloads"))
            .unwrap_or_default();
        let suggested_name = if cfg!(target_os = "macos") {
            name_kept_by_save_panel(suggested_name)
        } else {
            suggested_name.to_owned()
        };
        let rx = cx.prompt_for_new_path(&directory, Some(&suggested_name));
        let input = self.ensure_export_path_input(window, cx);
        cx.spawn_in(window, async move |weak, cx| {
            let Ok(selection) = rx.await else { return };
            let _ = weak.update_in(cx, |this, window, cx| {
                let picked = selection.as_ref().ok().cloned().flatten();
                // The panel does not block the app, so the active thread can change while it is
                // open. The choice was made for the previous thread and must not reach this one.
                if picked.is_some() && this.state.active_conversation_id() != Some(conversation_id) {
                    this.state.push_notification(
                        NotificationLevel::Info,
                        "Export destination not used",
                        "The active thread changed while the save dialog was open. Browse again to export this thread.",
                    );
                    cx.notify();
                    return;
                }
                // The folders of a portal path are not the real ones, so show only the name.
                let shown = selection.map(|path| {
                    path.map(|path| match path.file_name() {
                        Some(name) if is_portal_document(&path) => name.into(),
                        _ => path,
                    })
                });
                this.apply_picked_path(&input, shown, window, cx);
                if let Some(path) = picked {
                    this.last_save_request += 1;
                    let request_id = this.last_save_request;
                    // The panel may have asked about another name than this one. Then there is
                    // no permission to replace anything, and Shale asks itself.
                    if !(cfg!(target_os = "macos") && save_panel_may_have_shortened(&path)) {
                        this.emit_command(AppCommand::CheckSaveDestination {
                            window_id: this.state.window_id,
                            request_id,
                            destination: path.clone(),
                        });
                    }
                    this.picked_export = Some(PickedExport {
                        conversation_id,
                        request_id,
                        permission: SavePermission::CreateOnly,
                        path,
                        shown: input.read(cx).value().to_string(),
                    });
                    // A new choice is a new request, not a repeat of the previous export.
                    this.last_export_click = None;
                }
            });
        })
        .detach();
    }

    /// Clears a save panel destination that was chosen for a conversation that is no longer active.
    pub(super) fn expire_picked_export_path(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self
            .picked_export
            .as_ref()
            .is_some_and(|p| Some(p.conversation_id) != self.state.active_conversation_id())
        {
            self.picked_export = None;
            self.ensure_export_path_input(window, cx)
                .update(cx, |s, cx| s.set_value("", window, cx));
        }
    }

    /// Exports `conversation_id` to the custom path, or to `default_name` when that is blank.
    ///
    /// A destination from the save panel is used once and then cleared, even if it was edited, so
    /// that a later export cannot silently replace the file. A path the user typed stays.
    ///
    /// Repeated clicks are ignored. The first click clears a picked destination, so the second
    /// one would write the default name, which the user never chose and which may already exist.
    pub(crate) fn export_conversation(
        &mut self,
        conversation_id: ConversationId,
        format: shale_core::ExportFormat,
        default_name: &str,
        click: &gpui_kit::ClickEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let now = cx.background_executor().now();
        let input = self.ensure_export_path_input(window, cx);
        let text = input.read(cx).value().to_string();
        // Ignored clicks count too, so a held key or a run of clicks stays one request.
        let previous = self.last_export_click.replace(ExportClick {
            conversation_id,
            format,
            at: now,
            text_after: text.clone(),
        });
        let repeated = previous.is_some_and(|p| {
            p.conversation_id == conversation_id
                && p.format == format
                // Another path in the field is a new request, however soon it comes.
                && p.text_after == text
                && now.saturating_duration_since(p.at) < EXPORT_REPEAT_INTERVAL
        });
        // The system's double-click interval can be longer than ours.
        if repeated || click.click_count() > 1 {
            return;
        }

        let picked = self.picked_export.take();
        if picked.is_some() {
            input.update(cx, |s, cx| s.set_value("", window, cx));
            if let Some(click) = &mut self.last_export_click {
                click.text_after.clear();
            }
        }
        let picked_for_other = picked
            .as_ref()
            .is_some_and(|p| p.conversation_id != conversation_id);
        if let Some(picked) = picked
            && !picked_for_other
            && picked.shown == text
        {
            self.emit_command(AppCommand::ExportConversationToConfirmedPath {
                window_id: self.state.window_id,
                conversation_id,
                format,
                destination: picked.path,
                permission: picked.permission,
            });
            cx.notify();
            return;
        }
        let custom = text.trim();
        let destination_path = if custom.is_empty() || picked_for_other {
            default_name.to_owned()
        } else {
            custom.to_owned()
        };
        self.emit_command(AppCommand::ExportConversation {
            conversation_id,
            format,
            destination_path,
        });
        cx.notify();
    }

    /// Asks the first of `export_questions`, exports again if the user agrees, and then asks the
    /// next one.
    pub(super) fn ask_before_replacing_export(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(question) = self.export_questions.front() else {
            return;
        };
        let destination = &question.destination;
        let name = destination.file_name().unwrap_or_default();
        let folder = destination.parent().unwrap_or(destination);
        // The order matters on macOS. GPUI gives the first keyboard focus, and with it the Space
        // key, to the last button that is not Cancel. Keep Both must be that button, because it
        // loses nothing. The first button would get the Return key, so it must not be Replace.
        // The document portal of a Flatpak only passes on the name that the user chose, so there
        // is no Keep Both. The portal exists on Linux only, so the macOS focus does not matter.
        let (detail, answers): (_, &[&str]) = if is_portal_document(destination) {
            (
                "A file with this name already exists in the folder you chose. Replacing it overwrites its contents. To keep it, cancel and choose another name with Browse\u{2026}.".to_owned(),
                &["Cancel", "Replace"],
            )
        } else {
            (
                format!(
                    "A file with this name already exists in {}. Replacing it overwrites its contents. Keep Both saves the export under a new name.",
                    folder.display()
                ),
                &["Cancel", "Replace", "Keep Both"],
            )
        };
        let answer = window.prompt(
            gpui_kit::PromptLevel::Warning,
            &format!("Replace \u{201c}{}\u{201d}?", name.display()),
            Some(&detail),
            answers,
            cx,
        );
        cx.spawn_in(window, async move |weak, cx| {
            let answer = answer.await;
            let _ = weak.update_in(cx, |this, window, cx| {
                let Some(question) = this.export_questions.pop_front() else {
                    return;
                };
                let permission = match answer {
                    Ok(1) => Some(SavePermission::Replace(question.existing)),
                    Ok(2) => Some(SavePermission::KeepBoth),
                    _ => None,
                };
                if let Some(permission) = permission {
                    this.emit_command(AppCommand::ExportConversationToConfirmedPath {
                        window_id: this.state.window_id,
                        conversation_id: question.conversation_id,
                        format: question.format,
                        destination: question.destination,
                        permission,
                    });
                }
                this.ask_before_replacing_export(window, cx);
                cx.notify();
            });
        })
        .detach();
    }

    /// Writes a picker result into `input`. Cancelling keeps the current text, and a picker that
    /// could not open (for example no file chooser portal on Linux) is reported to the user.
    pub(super) fn apply_picked_path<E: std::fmt::Display>(
        &mut self,
        input: &Entity<InputState>,
        selection: Result<Option<std::path::PathBuf>, E>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match selection {
            Ok(Some(path)) => {
                let path = path.to_string_lossy().into_owned();
                input.update(cx, |s, cx| s.set_value(path, window, cx));
            }
            Ok(None) => return,
            Err(err) => self.state.push_notification(
                NotificationLevel::Error,
                "Could not open file picker",
                format!("Type or paste the path instead. ({err})"),
            ),
        }
        cx.notify();
    }
}

/// How long after a click on an export button another click on it counts as a repeat.
const EXPORT_REPEAT_INTERVAL: Duration = Duration::from_secs(1);

/// Returns `true` if `path` may be shorter than the name the macOS save panel showed.
///
/// To undo an extra extension that macOS 15 sometimes adds, GPUI drops the last extension after
/// the panel has closed: `a.md.md` and `a.md.m` both arrive as `a.md`. The panel then asked about
/// the longer name, or about nothing. GPUI does not report this, but it only changes names with
/// exactly two dots, so every changed name has exactly one.
pub(super) fn save_panel_may_have_shortened(path: &std::path::Path) -> bool {
    path.file_name()
        .is_some_and(|name| name.to_string_lossy().matches('.').count() == 1)
}

/// Returns `name`, changed only if GPUI would shorten it as described at
/// [`save_panel_may_have_shortened`], so that the panel shows the name that is written.
pub(super) fn name_kept_by_save_panel(name: &str) -> String {
    match name.split('.').collect::<Vec<_>>()[..] {
        [stem, middle, last] if middle == last => format!("{stem}.{last}"),
        [stem, middle, last] if middle.starts_with(last) => format!("{stem}-{middle}.{last}"),
        _ => name.to_owned(),
    }
}
