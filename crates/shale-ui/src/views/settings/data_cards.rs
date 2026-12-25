//! The backup card and the summary of an import on the data tab.

use gpui_kit::TestSupportExt as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::scroll::Scrollbar;
use gpui_kit::component::{Sizable as _, h_flex, v_flex};
use gpui_kit::{
    AnyElement, ClickEvent, Context, FontWeight, InteractiveElement as _, IntoElement,
    ListAlignment, ListState, ParentElement as _, SharedString, Styled as _, Window, div, list,
    prelude::*, px,
};
use shale_core::AppCommand;

use crate::theme::{ShalePalette, count_label, format_number};
use crate::views::ShaleRootView;
use crate::views::a11y::{AccessRole, AccessibleElementExt as _};

/// Import warnings shown at full height. Longer lists scroll inside the import card.
const MAX_UNSCROLLED_IMPORT_WARNINGS: usize = 5;

impl ShaleRootView {
    /// Lists every warning of the last import, or nothing when there was none.
    ///
    /// An import can produce thousands of warnings, so a long list is virtualized.
    pub(super) fn render_import_warnings(
        &self,
        p: ShalePalette,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let warnings = &self.state.last_import_summary.as_ref()?.warnings;
        if warnings.is_empty() {
            return None;
        }

        let rows = if warnings.len() <= MAX_UNSCROLLED_IMPORT_WARNINGS {
            v_flex()
                .children(
                    warnings
                        .iter()
                        .enumerate()
                        .map(|(index, warning)| import_warning_row(index, warning)),
                )
                .into_any_element()
        } else {
            let count = warnings.len();
            // The count is part of the key, so the state always has the right length.
            let list_state = window
                .use_keyed_state(("settings-import-warnings-list", count), cx, |_, _| {
                    // One scroll event can move at most by the rows measured ahead.
                    ListState::new(count, ListAlignment::Top, px(1000.))
                })
                .read(cx)
                .clone();
            let view = cx.entity();
            div()
                .id("settings-import-warnings-scroll")
                .test_support()
                .relative()
                .w_full()
                .h(px(160.))
                .overflow_hidden()
                // Otherwise the settings page scrolls together with the list.
                .on_scroll(|_, _, cx| cx.stop_propagation())
                .child(
                    list(list_state.clone(), move |index, _, cx| {
                        view.read(cx)
                            .state
                            .last_import_summary
                            .as_ref()
                            .and_then(|summary| summary.warnings.get(index))
                            .map_or_else(
                                || div().into_any_element(),
                                |warning| import_warning_row(index, warning),
                            )
                    })
                    .size_full(),
                )
                .child(
                    div().absolute().inset_0().child(
                        Scrollbar::vertical(&list_state)
                            .id("settings-import-warnings-scrollbar")
                            .viewport_from_layout(),
                    ),
                )
                .into_any_element()
        };

        Some(
            v_flex()
                .id("settings-import-warnings")
                .test_support()
                .role(AccessRole::Group)
                .aria_label("Import warnings")
                .px(px(10.))
                .py(px(6.))
                .gap(px(4.))
                .rounded(px(6.))
                .bg(p.warning.opacity(0.12))
                .border_1()
                .border_color(p.warning.opacity(0.4))
                .text_size(px(11.5))
                .text_color(p.foreground)
                .child(
                    div()
                        .font_weight(FontWeight::SEMIBOLD)
                        .child("Notes on this import"),
                )
                .child(rows)
                .into_any_element(),
        )
    }

    /// Backup and restore of the whole database. A restore is confirmed here and happens at
    /// the next start.
    pub(super) fn render_database_backup_card(
        &self,
        p: ShalePalette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let note = |text: String| {
            div()
                .min_w_0()
                .text_size(px(12.))
                .text_color(p.muted_foreground)
                .child(text)
        };
        let card = v_flex()
            .id("settings-database-backup-card")
            .test_support()
            .role(AccessRole::Group)
            .aria_label("Database backup")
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
                    .child("Database backup"),
            )
            .child(note(
                "Writes one file with all chats, settings and indexed documents into Downloads. The file is not encrypted: anyone who can open it can read your chats. API keys are not in it."
                    .to_owned(),
            ))
            .child(
                h_flex()
                    .gap(px(8.))
                    .flex_wrap()
                    .child(
                        Button::new("database-backup-btn")
                            .outline()
                            .small()
                            .label("Back up database")
                            .on_click(cx.listener(|this, event: &ClickEvent, _, _| {
                                // The second click of a double click would write a second file.
                                if event.click_count() <= 1 {
                                    this.emit_command(AppCommand::BackupDatabase);
                                }
                            })),
                    )
                    .child(
                        Button::new("database-restore-btn")
                            .outline()
                            .small()
                            .label("Restore backup…")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.prompt_database_restore(cx);
                            })),
                    ),
            );

        if let Some(path) = &self.state.database_restore_candidate {
            return card
                .child(note(format!(
                    "Replace all current chats and settings with {path}? This happens when you quit Shale and start it again. Everything up to then is kept in a file next to the database. Restore only backups that you made yourself: a backup also decides which MCP programs start with Shale and where API keys are sent."
                )))
                .child(
                    h_flex()
                        .gap(px(8.))
                        .flex_wrap()
                        .child(
                            Button::new("database-restore-confirm-btn")
                                .danger()
                                .small()
                                .label("Restore at next start")
                                .on_click(cx.listener(|this, _, _, cx| {
                                    if let Some(source_path) =
                                        this.state.database_restore_candidate.take()
                                    {
                                        this.emit_command(AppCommand::PrepareDatabaseRestore {
                                            source_path,
                                        });
                                    }
                                    cx.notify();
                                })),
                        )
                        .child(
                            Button::new("database-restore-dismiss-btn")
                                .outline()
                                .small()
                                .label("Cancel")
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.state.database_restore_candidate = None;
                                    cx.notify();
                                })),
                        ),
                );
        }
        if self.state.database_restore_prepared {
            return card
                .child(note(
                    "A backup is ready to be restored. Quit Shale and start it again to finish."
                        .to_owned(),
                ))
                .child(
                    h_flex().child(
                        Button::new("database-restore-cancel-btn")
                            .outline()
                            .small()
                            .label("Cancel restore")
                            .on_click(cx.listener(|this, _, _, _| {
                                this.emit_command(AppCommand::CancelDatabaseRestore);
                            })),
                    ),
                );
        }
        card
    }
}

fn import_warning_row(index: usize, warning: &str) -> AnyElement {
    div()
        .id(SharedString::from(format!(
            "settings-import-warning-{index}"
        )))
        .test_support()
        .a11y_static_text(warning.to_owned())
        .w_full()
        .py(px(2.))
        // Leaves room for the scrollbar.
        .pr(px(12.))
        .child(warning.to_owned())
        .into_any_element()
}

pub(super) fn import_summary_text(summary: &shale_core::ImportSummary) -> String {
    let mut text = format!(
        "Imported {} ({}) from {}",
        count_label(summary.conversations_imported, "chat", "chats"),
        count_label(summary.messages_imported, "message", "messages"),
        summary.format
    );
    if summary.messages_merged > 0 {
        text.push_str(&format!(
            ", merged {} into existing chats",
            count_label(summary.messages_merged, "new message", "new messages"),
        ));
    }
    if summary.skipped > 0 {
        text.push_str(&format!(", skipped {}", format_number(summary.skipped)));
    }
    text
}
