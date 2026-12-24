//! Settings card for export and import of the whole library, and its handlers.

use std::borrow::Cow;
use std::path::PathBuf;

use crate::views::a11y::{AccessRole, AccessibleElementExt as _};
use gpui_kit::TestSupportExt as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::switch::Switch;
use gpui_kit::component::{Disableable as _, IconName, Sizable as _, h_flex, v_flex};
use gpui_kit::{Context, FontWeight, Hsla, IntoElement, SharedString, Window, div, prelude::*, px};
use shale_core::library::{
    LIBRARY_FILE_CONTENTS, LIBRARY_FILE_EXTENSION, LIBRARY_FILE_OMISSIONS, LibraryImportChoices,
    LibraryImportReport, LibraryKnowledgeFolder, LibraryTransferUpdate,
};
use shale_core::{AppCommand, FileIdentity, NotificationLevel, SavePermission};

use crate::theme::ShalePalette;
use crate::views::ShaleRootView;

/// Most lines of one list that the card shows. More than any real list has, because the user
/// has to see everything that an import changes or leaves out. A made-up file can have
/// thousands of lines.
const MAX_SHOWN_LINES: usize = 200;

/// Most characters of one line, and of one list. The engine shortens each name already, but
/// all of this is drawn again for every frame, whatever a file holds.
const MAX_LINE_LENGTH: usize = 2_000;
const MAX_LIST_LENGTH: usize = 100_000;

/// What the library card shows, and what the user has decided so far.
#[derive(Default)]
pub(super) struct LibraryPanel {
    phase: LibraryPhase,
    choices: LibraryImportChoices,
    /// Knowledge folders of an imported library that the user has not answered yet.
    folders_to_set_up: Vec<LibraryKnowledgeFolder>,
}

#[derive(Default)]
enum LibraryPhase {
    #[default]
    Idle,
    /// The engine works on it. The text says what it does.
    Working(&'static str),
    AskReplace {
        destination: PathBuf,
        existing: FileIdentity,
    },
    /// The user has to look at what an import would do.
    Previewed {
        source: PathBuf,
        file: FileIdentity,
        report: Box<LibraryImportReport>,
        /// The report as text, made once and not for every frame.
        lines: Vec<String>,
    },
    Done {
        lines: Vec<String>,
        failed: bool,
    },
}

/// The first few entries of a list, and how many more there are.
fn shown_lines(items: &[String]) -> Vec<String> {
    let mut lines = Vec::new();
    let mut length = 0;
    for item in items.iter().take(MAX_SHOWN_LINES) {
        let line = shortened(item);
        length += line.chars().count();
        if length > MAX_LIST_LENGTH {
            break;
        }
        lines.push(format!("• {line}"));
    }
    if items.len() > lines.len() {
        lines.push(format!("• and {} more", items.len() - lines.len()));
    }
    lines
}

fn shortened(line: &str) -> Cow<'_, str> {
    match line.char_indices().nth(MAX_LINE_LENGTH) {
        Some((end, _)) => Cow::Owned(format!("{}…", &line[..end])),
        None => Cow::Borrowed(line),
    }
}

/// Name and location of a knowledge folder in the file.
fn describe_folder(folder: &LibraryKnowledgeFolder) -> String {
    format!("{} ({})", shortened(&folder.name), shortened(&folder.path))
}

/// What the user has to enter by hand, before and after an import.
fn server_and_address_lines(report: &LibraryImportReport) -> Vec<String> {
    let mut lines = Vec::new();
    if !report.servers_to_complete.is_empty() {
        lines.push("Enter these parts of the new MCP servers yourself. The file leaves them out, and a server cannot be started without them:".into());
        lines.extend(shown_lines(&report.servers_to_complete));
    }
    if !report.kept_addresses.is_empty() {
        lines.push("Set up differently here and kept. Enter the address or command of the file yourself if you want to use it:".into());
        lines.extend(shown_lines(&report.kept_addresses));
    }
    lines
}

/// Everything an import would do or skip, for the user to read before it starts.
fn preview_lines(report: &LibraryImportReport) -> Vec<String> {
    let mut lines = report.lines(false);
    if !report.differing.is_empty() {
        lines.push("Here in another version:".into());
        lines.extend(shown_lines(&report.differing));
    }
    if !report.differing_settings.is_empty() {
        lines.push("Settings with another value in the file:".into());
        lines.extend(shown_lines(&report.differing_settings));
    }
    lines.extend(server_and_address_lines(report));
    if !report.knowledge_folders.is_empty() {
        lines.push("Knowledge folders that are not set up here. Nothing is indexed until you choose each one after the import:".into());
        let folders: Vec<String> = report
            .knowledge_folders
            .iter()
            .map(describe_folder)
            .collect();
        lines.extend(shown_lines(&folders));
    }
    if !report.notes.is_empty() {
        lines.push("Remarks:".into());
        lines.extend(shown_lines(&report.notes));
    }
    lines
}

impl ShaleRootView {
    /// Shows the engine's answer to a library command of this window.
    pub(super) fn apply_library_update(
        &mut self,
        update: LibraryTransferUpdate,
        cx: &mut Context<Self>,
    ) {
        self.library_panel.phase = match update {
            LibraryTransferUpdate::NeedsReplaceConfirmation {
                destination,
                existing,
            } => LibraryPhase::AskReplace {
                destination,
                existing,
            },
            LibraryTransferUpdate::Exported(report) => {
                let mut lines = vec![
                    format!("Saved to {}", report.path.display()),
                    format!(
                        "The file holds {}.",
                        report
                            .contents
                            .describe()
                            .unwrap_or_else(|| "nothing yet".into())
                    ),
                ];
                if !report.left_out.is_empty() {
                    lines.push("Not in the file:".into());
                    lines.extend(shown_lines(&report.left_out));
                }
                LibraryPhase::Done {
                    lines,
                    failed: false,
                }
            }
            LibraryTransferUpdate::Previewed {
                source,
                file,
                report,
            } => {
                self.library_panel.choices = LibraryImportChoices::default();
                LibraryPhase::Previewed {
                    source,
                    file,
                    lines: preview_lines(&report),
                    report: Box::new(report),
                }
            }
            LibraryTransferUpdate::Imported(report) => {
                let mut lines = report.lines(true);
                lines.extend(server_and_address_lines(&report));
                if !report.notes.is_empty() {
                    lines.push("Remarks:".into());
                    lines.extend(shown_lines(&report.notes));
                }
                self.library_panel.folders_to_set_up = report.knowledge_folders;
                LibraryPhase::Done {
                    lines,
                    failed: false,
                }
            }
            LibraryTransferUpdate::Stopped => LibraryPhase::Done {
                lines: vec!["Stopped. Nothing was written or changed.".into()],
                failed: false,
            },
            LibraryTransferUpdate::Failed { reason } => LibraryPhase::Done {
                lines: vec![reason, "Nothing was written or changed.".into()],
                failed: true,
            },
            LibraryTransferUpdate::Interrupted { reason } => {
                // The open chat can be one that gained messages.
                if let Some(tree) = &self.state.active_tree
                    && self.state.pending_create_request_id.is_none()
                    && self.state.pending_conversation_id.is_none()
                {
                    self.emit_command(AppCommand::SelectConversation {
                        conversation_id: tree.conversation().id,
                    });
                }
                LibraryPhase::Done {
                    lines: vec![reason],
                    failed: true,
                }
            }
        };
        cx.notify();
    }

    fn picker_failed(&mut self, error: impl std::fmt::Display, cx: &mut Context<Self>) {
        self.state.push_notification(
            NotificationLevel::Error,
            "Could not open file picker",
            error.to_string(),
        );
        cx.notify();
    }

    fn choose_library_destination(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let directory = self
            .state
            .home_dir
            .as_ref()
            .map(|home| home.join("Downloads"))
            .unwrap_or_default();
        let name = format!(
            "shale-library-{}.{LIBRARY_FILE_EXTENSION}",
            chrono::Local::now().format("%Y-%m-%d")
        );
        let answer = cx.prompt_for_new_path(&directory, Some(&name));
        cx.spawn_in(window, async move |weak, cx| {
            let Ok(selection) = answer.await else { return };
            let _ = weak.update_in(cx, |this, _, cx| match selection {
                // Not every save dialog asks before it returns the name of an existing file,
                // so its answer is not a permission. The engine reports the file, and the
                // card asks.
                Ok(Some(destination)) => {
                    this.start_library_export(destination, SavePermission::CreateOnly, cx);
                }
                Ok(None) => {}
                Err(error) => this.picker_failed(error, cx),
            });
        })
        .detach();
    }

    fn start_library_export(
        &mut self,
        destination: PathBuf,
        permission: SavePermission,
        cx: &mut Context<Self>,
    ) {
        self.library_panel.phase = LibraryPhase::Working("Exporting the library…");
        self.emit_command(AppCommand::ExportLibrary {
            window_id: self.state.window_id,
            destination,
            permission,
        });
        cx.notify();
    }

    fn choose_library_to_import(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let answer = cx.prompt_for_paths(gpui_kit::PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some("Choose Shale library file".into()),
        });
        cx.spawn_in(window, async move |weak, cx| {
            let Ok(selection) = answer.await else { return };
            let _ = weak.update_in(cx, |this, _, cx| match selection {
                Ok(Some(paths)) => {
                    if let Some(source) = paths.into_iter().next() {
                        this.library_panel.phase = LibraryPhase::Working("Reading the file…");
                        this.emit_command(AppCommand::PreviewLibraryImport {
                            window_id: this.state.window_id,
                            source,
                        });
                        cx.notify();
                    }
                }
                Ok(None) => {}
                Err(error) => this.picker_failed(error, cx),
            });
        })
        .detach();
    }

    fn start_library_import(&mut self, cx: &mut Context<Self>) {
        let phase = std::mem::replace(
            &mut self.library_panel.phase,
            LibraryPhase::Working(
                "Importing the library. You can go on working. If you stop it, what it has added stays…",
            ),
        );
        match phase {
            LibraryPhase::Previewed { source, file, .. } => {
                self.emit_command(AppCommand::ImportLibrary {
                    window_id: self.state.window_id,
                    source,
                    file,
                    choices: self.library_panel.choices,
                });
            }
            other => self.library_panel.phase = other,
        }
        cx.notify();
    }

    /// Lets the user show where an imported knowledge folder is on this computer. The path in
    /// the file is only a hint and is never used by itself.
    fn choose_imported_knowledge_folder(
        &mut self,
        folder: LibraryKnowledgeFolder,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let answer = cx.prompt_for_paths(gpui_kit::PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some("Add knowledge folder".into()),
        });
        cx.spawn_in(window, async move |weak, cx| {
            let Ok(selection) = answer.await else { return };
            let _ = weak.update_in(cx, |this, _, cx| match selection {
                Ok(Some(paths)) => {
                    if let Some(path) = paths.into_iter().next() {
                        this.emit_command(AppCommand::AddKnowledgeFolder {
                            path: path.to_string_lossy().into_owned(),
                        });
                        this.forget_imported_knowledge_folder(&folder, cx);
                    }
                }
                Ok(None) => {}
                Err(error) => this.picker_failed(error, cx),
            });
        })
        .detach();
    }

    fn forget_imported_knowledge_folder(
        &mut self,
        folder: &LibraryKnowledgeFolder,
        cx: &mut Context<Self>,
    ) {
        let folders = &mut self.library_panel.folders_to_set_up;
        if let Some(index) = folders.iter().position(|other| other == folder) {
            folders.remove(index);
        }
        cx.notify();
    }

    fn close_library_result(&mut self, cx: &mut Context<Self>) {
        self.library_panel.phase = LibraryPhase::Idle;
        cx.notify();
    }

    pub(super) fn render_library_card(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let p = ShalePalette::from_app(cx);
        let text = |content: SharedString, color: Hsla| {
            div()
                .w_full()
                .text_size(px(12.))
                .text_color(color)
                .child(content)
        };
        let list = |id: &'static str, lines: Vec<String>, color: Hsla| {
            v_flex()
                .id(id)
                .test_support()
                .a11y_static_text(lines.join("\n"))
                .w_full()
                .gap(px(3.))
                .children(lines.into_iter().map(|line| text(line.into(), color)))
        };
        let is_working = matches!(self.library_panel.phase, LibraryPhase::Working(_));

        let card = v_flex()
            .id("settings-library-card")
            .test_support()
            .role(AccessRole::Group)
            .aria_label("Export and import the library")
            .w_full()
            .p(px(16.))
            .gap(px(10.))
            .rounded(px(8.))
            .bg(p.surface)
            .border_1()
            .border_color(p.border)
            .child(
                div()
                    .text_size(px(13.5))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(p.foreground)
                    .child("Whole Library"),
            )
            .child(text(LIBRARY_FILE_CONTENTS.into(), p.muted_foreground))
            .child(text(LIBRARY_FILE_OMISSIONS.into(), p.muted_foreground))
            .child(
                h_flex()
                    .gap(px(8.))
                    .flex_wrap()
                    .child(
                        Button::new("settings-library-export-btn")
                            .outline()
                            .small()
                            .label("Export Library…")
                            .disabled(is_working)
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.choose_library_destination(window, cx);
                            })),
                    )
                    .child(
                        Button::new("settings-library-import-btn")
                            .outline()
                            .small()
                            .icon(IconName::Inbox)
                            .label("Import Library…")
                            .disabled(is_working)
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.choose_library_to_import(window, cx);
                            })),
                    ),
            );

        let card = match &self.library_panel.phase {
            LibraryPhase::Idle => card,
            LibraryPhase::Working(what) => card.child(
                h_flex()
                    .gap(px(8.))
                    .items_center()
                    .child(
                        div()
                            .id("settings-library-working")
                            .test_support()
                            .a11y_static_text(*what)
                            .text_size(px(12.))
                            .text_color(p.foreground)
                            .child(*what),
                    )
                    .child(
                        Button::new("settings-library-stop-btn")
                            .outline()
                            .small()
                            .label("Stop")
                            .on_click(cx.listener(|this, _, _, _| {
                                this.emit_command(AppCommand::StopLibraryTransfer);
                            })),
                    ),
            ),
            LibraryPhase::AskReplace {
                destination,
                existing,
            } => {
                let question = format!(
                    "A file named “{}” already exists in {}. Replace it?",
                    destination.file_name().unwrap_or_default().display(),
                    destination.parent().unwrap_or(destination).display(),
                );
                let answer = |id: &'static str, label: &'static str, permission: SavePermission| {
                    let destination = destination.clone();
                    Button::new(id)
                        .outline()
                        .small()
                        .label(label)
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.start_library_export(destination.clone(), permission.clone(), cx);
                        }))
                };
                card.child(list(
                    "settings-library-question",
                    vec![question],
                    p.foreground,
                ))
                .child(
                    h_flex()
                        .gap(px(8.))
                        .flex_wrap()
                        .child(answer(
                            "settings-library-keep-both-btn",
                            "Keep Both",
                            SavePermission::KeepBoth,
                        ))
                        .child(answer(
                            "settings-library-replace-btn",
                            "Replace",
                            SavePermission::Replace(existing.clone()),
                        ))
                        .child(self.library_close_button("Cancel", cx)),
                )
            }
            LibraryPhase::Previewed { report, lines, .. } => {
                let choices = self.library_panel.choices;
                let has_work = report.has_changes(choices) || !report.knowledge_folders.is_empty();
                card.child(list(
                    "settings-library-preview",
                    lines.clone(),
                    p.foreground,
                ))
                .when(!report.differing.is_empty(), |card| {
                    card.child(
                        Switch::new("settings-library-replace-switch")
                            .small()
                            .checked(choices.replace_presets_and_prompts)
                            .label("Replace my version of these presets and prompts")
                            .on_change(cx.listener(|this, checked, _, cx| {
                                this.library_panel.choices.replace_presets_and_prompts = *checked;
                                cx.notify();
                            })),
                    )
                })
                .when(!report.differing_settings.is_empty(), |card| {
                    card.child(
                        Switch::new("settings-library-settings-switch")
                            .small()
                            .checked(choices.apply_settings)
                            .label("Replace my settings with these")
                            .on_change(cx.listener(|this, checked, _, cx| {
                                this.library_panel.choices.apply_settings = *checked;
                                cx.notify();
                            })),
                    )
                })
                .child(
                    h_flex()
                        .gap(px(8.))
                        .flex_wrap()
                        .child(
                            Button::new("settings-library-confirm-btn")
                                .primary()
                                .small()
                                .label("Import")
                                .disabled(!has_work)
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.start_library_import(cx);
                                })),
                        )
                        .child(self.library_close_button("Cancel", cx)),
                )
            }
            LibraryPhase::Done { lines, failed } => card
                .child(list(
                    "settings-library-result",
                    lines.clone(),
                    if *failed { p.danger } else { p.foreground },
                ))
                .child(h_flex().child(self.library_close_button("Close", cx))),
        };

        let folders = &self.library_panel.folders_to_set_up;
        card.when(!folders.is_empty(), |card| {
            card.child(text(
                "These knowledge folders were set up where the file was written. Choose where each one is on this computer, or skip it. Text from a chosen folder can be sent to the model you chat with.".into(),
                p.foreground,
            ))
            .children(folders.iter().take(MAX_SHOWN_LINES).enumerate().map(
                |(index, folder)| {
                    let (chosen, skipped) = (folder.clone(), folder.clone());
                    h_flex()
                        .w_full()
                        .gap(px(8.))
                        .items_center()
                        .child(div().flex_1().min_w_0().child(text(
                            describe_folder(folder).into(),
                            p.muted_foreground,
                        )))
                        .child(
                            Button::new(("settings-library-folder-btn", index))
                                .outline()
                                .small()
                                .icon(IconName::FolderOpen)
                                .label("Choose…")
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.choose_imported_knowledge_folder(
                                        chosen.clone(),
                                        window,
                                        cx,
                                    );
                                })),
                        )
                        .child(
                            Button::new(("settings-library-folder-skip-btn", index))
                                .ghost()
                                .small()
                                .label("Skip")
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.forget_imported_knowledge_folder(&skipped, cx);
                                })),
                        )
                },
            ))
        })
    }

    fn library_close_button(&self, label: &'static str, cx: &mut Context<Self>) -> Button {
        Button::new("settings-library-close-btn")
            .ghost()
            .small()
            .label(label)
            .on_click(cx.listener(|this, _, _, cx| this.close_library_result(cx)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preview_shows_every_changed_setting_and_both_addresses() {
        let settings: Vec<String> = (1..=30).map(|n| format!("Setting {n}: a → b")).collect();
        let report = LibraryImportReport {
            differing_settings: settings.clone(),
            servers_to_complete: vec!["\"Files\": argument 2".into()],
            kept_addresses: vec!["Provider \"Ollama\": http://a here, http://b in the file".into()],
            ..Default::default()
        };
        let lines = preview_lines(&report);
        for item in settings
            .iter()
            .chain(&report.servers_to_complete)
            .chain(&report.kept_addresses)
        {
            assert!(lines.contains(&format!("• {item}")), "{item}");
        }
    }

    #[test]
    fn lists_stay_small_whatever_a_file_holds() {
        let shown = |count: usize, length: usize| shown_lines(&vec!["é".repeat(length); count]);
        let lines = shown(1, 1_000_000);
        assert_eq!(lines[0].chars().count(), MAX_LINE_LENGTH + 3);
        let lines = shown(10_000, 2_000);
        assert_eq!(lines.len(), 51);
        assert_eq!(lines[50], "• and 9950 more");
        assert_eq!(shown(10_000, 5)[200], "• and 9800 more");
    }
}
