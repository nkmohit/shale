//! The backup card and the summary of an import on the data tab.

use gpui_kit::TestSupportExt as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::scroll::Scrollbar;
use gpui_kit::component::{Disableable as _, Sizable as _, h_flex, v_flex};
use gpui_kit::{
    AnyElement, ClickEvent, Context, FontWeight, InteractiveElement as _, IntoElement,
    ListAlignment, ListState, ParentElement as _, SharedString, Styled as _, Window, div, list,
    prelude::*, px,
};
use shale_core::{AppCommand, DatabaseCompactionResult};

use crate::i18n::Translate as _;
use crate::theme::{ShalePalette, count_label, format_number};
use crate::views::a11y::{AccessRole, AccessibleElementExt as _};
use crate::views::{MIN_POINTER_TARGET, ShaleRootView};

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

    /// Manual database compaction (including legacy databases over 256 MiB) and
    /// non-destructive attachment-blob audit & orphan GC.
    pub(super) fn render_database_maintenance_card(
        &self,
        p: ShalePalette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let l = self.state.language;
        let status = &self.state.database_maintenance;
        let busy = status.compaction_in_progress || status.attachment_gc_in_progress;

        let status_banner: Option<(SharedString, bool)> =
            if status.legacy_compaction_needed && status.exceeds_auto_compaction_limit {
                Some((
                    l.t_with(
                        "data-maintenance-status-legacy-large",
                        &[
                            ("size", format_storage_bytes(status.database_bytes).into()),
                            (
                                "required",
                                format_storage_bytes(status.required_db_volume_bytes).into(),
                            ),
                        ],
                    ),
                    true,
                ))
            } else if status.legacy_compaction_needed {
                Some((
                    l.t_with(
                        "data-maintenance-status-legacy",
                        &[
                            ("size", format_storage_bytes(status.database_bytes).into()),
                            (
                                "required",
                                format_storage_bytes(status.required_db_volume_bytes).into(),
                            ),
                        ],
                    ),
                    false,
                ))
            } else if status.database_bytes > 0 {
                Some((
                    l.t_with(
                        "data-maintenance-status-ok",
                        &[("size", format_storage_bytes(status.database_bytes).into())],
                    ),
                    false,
                ))
            } else {
                None
            };

        let compaction_result_text: Option<(SharedString, bool)> = self
            .state
            .last_database_compaction
            .as_ref()
            .map(|result| match result {
                DatabaseCompactionResult::Completed {
                    bytes_before,
                    bytes_after,
                    ..
                } => (
                    l.t_with(
                        "data-maintenance-compact-done",
                        &[
                            ("before", format_storage_bytes(*bytes_before).into()),
                            ("after", format_storage_bytes(*bytes_after).into()),
                        ],
                    ),
                    false,
                ),
                DatabaseCompactionResult::NotNeeded { released_pages, .. } => (
                    l.t_with(
                        "data-maintenance-compact-not-needed",
                        &[(
                            "pages",
                            format_number(u64::try_from(*released_pages).unwrap_or(0)).into(),
                        )],
                    ),
                    false,
                ),
                DatabaseCompactionResult::InsufficientSpace {
                    required_bytes,
                    available_bytes: Some(available),
                } => (
                    l.t_with(
                        "data-maintenance-compact-no-space",
                        &[
                            ("required", format_storage_bytes(*required_bytes).into()),
                            ("available", format_storage_bytes(*available).into()),
                        ],
                    ),
                    true,
                ),
                DatabaseCompactionResult::InsufficientSpace {
                    required_bytes,
                    available_bytes: None,
                } => (
                    l.t_with(
                        "data-maintenance-compact-no-space-unknown",
                        &[("required", format_storage_bytes(*required_bytes).into())],
                    ),
                    true,
                ),
                DatabaseCompactionResult::Cancelled => {
                    (l.t("data-maintenance-compact-cancelled"), false)
                }
                DatabaseCompactionResult::Failed { reason } => (
                    l.t_with(
                        "data-maintenance-compact-failed",
                        &[("reason", reason.as_str().into())],
                    ),
                    true,
                ),
            });

        let gc_result_text: Option<(SharedString, bool)> =
            self.state.last_attachment_blob_gc.as_ref().map(|summary| {
                let is_clean = summary.orphaned_blobs_deleted == 0
                    && summary.links_rebuilt == 0
                    && summary.stale_links_removed == 0
                    && summary.dangling_blob_refs == 0
                    && summary.unreadable_messages == 0;
                if is_clean {
                    (
                        l.t_with(
                            "data-maintenance-gc-clean",
                            &[("blobs", format_number(summary.total_blobs).into())],
                        ),
                        false,
                    )
                } else if summary.unreadable_messages > 0 {
                    (
                        l.t_with(
                            "data-maintenance-gc-summary-unreadable",
                            &[
                                (
                                    "deleted",
                                    format_number(summary.orphaned_blobs_deleted).into(),
                                ),
                                (
                                    "reclaimed",
                                    format_storage_bytes(summary.reclaimed_bytes).into(),
                                ),
                                ("rebuilt", format_number(summary.links_rebuilt).into()),
                                ("stale", format_number(summary.stale_links_removed).into()),
                                ("dangling", format_number(summary.dangling_blob_refs).into()),
                                (
                                    "unreadable",
                                    format_number(summary.unreadable_messages).into(),
                                ),
                            ],
                        ),
                        true,
                    )
                } else {
                    (
                        l.t_with(
                            "data-maintenance-gc-summary",
                            &[
                                (
                                    "deleted",
                                    format_number(summary.orphaned_blobs_deleted).into(),
                                ),
                                (
                                    "reclaimed",
                                    format_storage_bytes(summary.reclaimed_bytes).into(),
                                ),
                                ("rebuilt", format_number(summary.links_rebuilt).into()),
                                ("stale", format_number(summary.stale_links_removed).into()),
                                ("dangling", format_number(summary.dangling_blob_refs).into()),
                            ],
                        ),
                        summary.dangling_blob_refs > 0,
                    )
                }
            });

        v_flex()
            .id("settings-database-maintenance-card")
            .test_support()
            .role(AccessRole::Group)
            .aria_label(l.t("data-maintenance-title"))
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
                    .child(l.t("data-maintenance-title")),
            )
            .child(
                div()
                    .min_w_0()
                    .text_size(px(12.))
                    .text_color(p.muted_foreground)
                    .child(l.t("data-maintenance-desc")),
            )
            .when_some(status_banner, |this, (text, warn)| {
                this.child(
                    div()
                        .id("settings-database-maintenance-status")
                        .test_support()
                        .a11y_static_text(text.clone())
                        .px(px(10.))
                        .py(px(6.))
                        .rounded(px(6.))
                        .bg(if warn {
                            p.warning.opacity(0.12)
                        } else {
                            p.elevated
                        })
                        .border_1()
                        .border_color(if warn {
                            p.warning.opacity(0.4)
                        } else {
                            p.border
                        })
                        .text_size(px(12.))
                        .text_color(p.foreground)
                        .child(text),
                )
            })
            .child(
                h_flex()
                    .gap(px(8.))
                    .flex_wrap()
                    .items_center()
                    .child(
                        Button::new("database-compact-btn")
                            .outline()
                            .small()
                            .min_h(MIN_POINTER_TARGET)
                            .label(l.t("data-maintenance-compact-btn"))
                            .disabled(busy)
                            .on_click(cx.listener(|this, event: &ClickEvent, _, _| {
                                if event.click_count() <= 1 {
                                    this.emit_command(AppCommand::CompactDatabase);
                                }
                            })),
                    )
                    .child(
                        Button::new("database-gc-attachments-btn")
                            .outline()
                            .small()
                            .min_h(MIN_POINTER_TARGET)
                            .label(if status.attachment_gc_in_progress {
                                l.t("data-maintenance-gc-running")
                            } else {
                                l.t("data-maintenance-gc-btn")
                            })
                            .disabled(busy)
                            .on_click(cx.listener(|this, event: &ClickEvent, _, _| {
                                if event.click_count() <= 1 {
                                    this.emit_command(AppCommand::RunAttachmentBlobGc);
                                }
                            })),
                    ),
            )
            .when(status.compaction_in_progress, |this| {
                this.child(
                    h_flex()
                        .gap(px(8.))
                        .items_center()
                        .flex_wrap()
                        .child(
                            div()
                                .id("settings-database-compacting")
                                .test_support()
                                .a11y_static_text(l.t("data-maintenance-compacting"))
                                .text_size(px(12.))
                                .text_color(p.foreground)
                                .child(l.t("data-maintenance-compacting")),
                        )
                        .child(
                            Button::new("database-compact-cancel-btn")
                                .outline()
                                .small()
                                .min_h(MIN_POINTER_TARGET)
                                .label(l.t("data-maintenance-cancel-btn"))
                                .on_click(cx.listener(|this, _, _, _| {
                                    this.emit_command(AppCommand::CancelDatabaseCompaction);
                                })),
                        ),
                )
            })
            .when_some(compaction_result_text, |this, (text, warn)| {
                this.child(
                    div()
                        .id("settings-database-compaction-result")
                        .test_support()
                        .a11y_static_text(text.clone())
                        .px(px(10.))
                        .py(px(6.))
                        .rounded(px(6.))
                        .bg(if warn {
                            p.warning.opacity(0.12)
                        } else {
                            p.success.opacity(0.12)
                        })
                        .border_1()
                        .border_color(if warn {
                            p.warning.opacity(0.4)
                        } else {
                            p.success.opacity(0.35)
                        })
                        .text_size(px(12.))
                        .text_color(if warn {
                            p.foreground
                        } else {
                            p.success_on_tint
                        })
                        .child(text),
                )
            })
            .when_some(gc_result_text, |this, (text, warn)| {
                this.child(
                    div()
                        .id("settings-attachment-gc-result")
                        .test_support()
                        .a11y_static_text(text.clone())
                        .px(px(10.))
                        .py(px(6.))
                        .rounded(px(6.))
                        .bg(if warn {
                            p.warning.opacity(0.12)
                        } else {
                            p.success.opacity(0.12)
                        })
                        .border_1()
                        .border_color(if warn {
                            p.warning.opacity(0.4)
                        } else {
                            p.success.opacity(0.35)
                        })
                        .text_size(px(12.))
                        .text_color(if warn {
                            p.foreground
                        } else {
                            p.success_on_tint
                        })
                        .child(text),
                )
            })
    }
}

fn format_storage_bytes(bytes: u64) -> String {
    const KIB: u64 = 1024;
    const MIB: u64 = 1024 * KIB;
    const GIB: u64 = 1024 * MIB;
    if bytes >= GIB {
        format!("{:.1} GiB", bytes as f64 / GIB as f64)
    } else if bytes >= MIB {
        format!("{:.1} MiB", bytes as f64 / MIB as f64)
    } else if bytes >= KIB {
        format!("{:.1} KiB", bytes as f64 / KIB as f64)
    } else {
        format!("{bytes} B")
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
