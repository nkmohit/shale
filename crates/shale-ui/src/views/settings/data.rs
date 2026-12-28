//! Settings tab for data: import, export, storage and knowledge.

use gpui_kit::TestSupportExt as _;
use gpui_kit::base::TestTextExt as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::Input;
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::switch::Switch;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, IconName, Sizable as _, h_flex, v_flex,
};
use gpui_kit::{
    Context, FontWeight, InteractiveElement as _, IntoElement, ParentElement as _, SharedString,
    Styled as _, Window, div, prelude::*, px,
};
use shale_core::{AppCommand, ExportFormat};

use crate::state::{DeleteTarget, sanitized_export_filename};
use crate::theme::{ShalePalette, count_label, format_number, tabular_mono_features, text_tooltip};
use crate::views::ShaleRootView;
use crate::views::a11y::{AccessRole, AccessibleElementExt as _};

use super::data_cards::import_summary_text;
use super::{secret_storage_text, settings_empty_state, settings_page_heading};

impl ShaleRootView {
    pub(super) fn render_settings_data(
        &self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let p = ShalePalette::from_app(cx);
        let mono = cx.theme().mono_font_family.clone();
        let active_id = self.state.active_tree.as_ref().map(|t| t.conversation().id);
        let active_title = self.state.active_conversation_title().to_owned();
        let default_md_name = sanitized_export_filename(&active_title, ExportFormat::Markdown);
        let default_json_name = sanitized_export_filename(&active_title, ExportFormat::Json);
        let vw: f32 = window.viewport_size().width.into();
        let stack_cards = vw < 1100.0;

        // 1. Local Knowledge Base (RAG) Management Card
        let mut knowledge_card = v_flex()
            .id("settings-knowledge-card")
            .role(AccessRole::Group)
            .test_support()
            .aria_label("Local knowledge")
            .w_full()
            .p(px(16.))
            .gap(px(12.))
            .rounded(px(8.))
            .bg(p.surface)
            .border_1()
            .border_color(p.border)
            .child(
                h_flex()
                    .items_center()
                    .justify_between()
                    .gap(px(10.))
                    .child(
                        v_flex()
                            .gap(px(2.))
                            .min_w_0()
                            .child(
                                div()
                                    .text_size(px(13.5))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(p.foreground)
                                    .child("Local knowledge"),
                            )
                            .child(
                                div()
                                    .text_size(px(12.))
                                    .text_color(p.muted_foreground)
                                    .child(
                                        "Let models search and cite your local notes, docs, and code. Your index stays on this computer. Folder switches here set the default for every chat; use the composer or Inspector to change one chat.",
                                    ),
                            ),
                    )
                    .child(
                        Switch::new("settings-rag-global-toggle")
                            .small()
                            .checked(self.state.knowledge_rag_enabled)
                            .label("Use in chats")
                            .accessibility_label("Local knowledge")
                            .on_change(cx.listener(|this, checked, _, cx| {
                                this.state.knowledge_rag_enabled = *checked;
                                this.persist_preferences();
                                cx.notify();
                            })),
                    ),
            )
            .child(
                v_flex()
                    .w_full()
                    .min_w_0()
                    .gap(px(4.))
                    .child(
                        div()
                            .id("settings-knowledge-path-label")
                            .test_support()
                            .a11y_static_text("Folder path")
                            .min_w_0()
                            .text_size(px(11.))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(p.muted_foreground)
                            .truncate()
                            .child("Folder path"),
                    )
                    .child(
                        h_flex()
                            .w_full()
                            .gap(px(8.))
                            .items_center()
                            .child(
                                div().flex_1().min_w_0().child(
                                    Input::new(self.knowledge_folder_input())
                                        .id("settings-knowledge-path-input")
                                        .small()
                                        .aria_label("Local knowledge folder path"),
                                ),
                            )
                            .child(
                                Button::new("settings-knowledge-add-btn")
                                    .primary()
                                    .small()
                                    .icon(IconName::FolderOpen)
                                    .label("Add folder")
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.submit_add_knowledge_folder(window, cx);
                                    })),
                            ),
                    ),
            );

        if self.state.knowledge_folders.is_empty() {
            knowledge_card = knowledge_card.child(
                settings_empty_state(
                    "settings-knowledge-empty-state",
                    IconName::FolderOpen,
                    "No folders yet",
                    "Add a folder of notes, docs or code, and Shale will index it so models can cite it.",
                    true,
                    p,
                )
                .child(
                    h_flex().gap(px(8.)).items_center().flex_wrap().child(
                        Button::new("settings-knowledge-choose-folder-btn")
                            .outline()
                            .small()
                            .icon(IconName::FolderOpen)
                            .label("Choose folder…")
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.prompt_add_knowledge_folder(window, cx);
                            })),
                    ),
                ),
            );
        } else {
            let mut folder_list = v_flex()
                .w_full()
                .rounded(px(6.))
                .border_1()
                .border_color(p.border_subtle)
                .bg(p.muted)
                .overflow_hidden();

            let folder_names = self.state.distinct_knowledge_folder_names();
            for (idx, (folder, name)) in self
                .state
                .knowledge_folders
                .iter()
                .zip(folder_names)
                .enumerate()
            {
                let fid_toggle = folder.id.clone();
                let fid_index = folder.id.clone();
                let fid_remove = folder.id.clone();
                let folder_name = folder.name.clone();
                let remove_question = folder.remove_question();
                let enabled = folder.enabled;
                let progress = self.state.knowledge_index_progress.get(&folder.id).copied();
                let stats =
                    progress.map_or_else(|| folder.stats_label(), |progress| progress.label());

                folder_list = folder_list.child(
                    h_flex()
                        .id(SharedString::from(format!("settings-knowledge-row-{idx}")))
                        .role(AccessRole::Group)
                        .test_support()
                        .aria_label(format!("{name} ({stats})"))
                        .px(px(12.))
                        .py(px(8.))
                        .when(idx > 0, |this| {
                            this.border_t_1().border_color(p.border_subtle)
                        })
                        .items_center()
                        .justify_between()
                        .gap(px(10.))
                        .child(
                            v_flex()
                                .flex_1()
                                .min_w_0()
                                .gap(px(2.))
                                .child(
                                    h_flex()
                                        .gap(px(6.))
                                        .items_center()
                                        .child(Icon::new(IconName::FolderOpen).xsmall().text_color(
                                            if enabled { p.primary } else { p.tertiary },
                                        ))
                                        .child(
                                            div()
                                                .text_size(px(12.5))
                                                .font_weight(FontWeight::MEDIUM)
                                                .text_color(p.foreground)
                                                .truncate()
                                                .child(name.clone())
                                                .test_text(name.clone()),
                                        )
                                        .child(
                                            div()
                                                .text_size(px(11.))
                                                .font_family(mono.clone())
                                                .font_features(tabular_mono_features())
                                                .text_color(p.tertiary)
                                                .whitespace_nowrap()
                                                .child(stats),
                                        ),
                                )
                                .child(
                                    div()
                                        .text_size(px(11.))
                                        .font_family(mono.clone())
                                        .text_color(p.muted_foreground)
                                        .truncate()
                                        .child(folder.path.clone()),
                                )
                                .children(self.render_knowledge_index_status(
                                    "settings-knowledge",
                                    idx,
                                    folder,
                                    &p,
                                    cx,
                                )),
                        )
                        .child(
                            h_flex()
                                .gap(px(6.))
                                .items_center()
                                .flex_shrink_0()
                                .child(if progress.is_some() {
                                    Button::new(SharedString::from(format!(
                                        "settings-knowledge-cancel-{idx}"
                                    )))
                                    .outline()
                                    .xsmall()
                                    .icon(IconName::Close)
                                    .label("Cancel")
                                    .accessibility_label(format!("Cancel indexing {}", folder.name))
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.emit_command(AppCommand::CancelKnowledgeIndex {
                                            folder_id: fid_index.clone(),
                                        });
                                        cx.notify();
                                    }))
                                } else {
                                    Button::new(SharedString::from(format!(
                                        "settings-knowledge-reindex-{idx}"
                                    )))
                                    .outline()
                                    .xsmall()
                                    .icon(IconName::RefreshCw)
                                    .label(folder.index_action())
                                    .disabled(folder.is_being_indexed())
                                    .accessibility_label(format!(
                                        "{} knowledge folder {}",
                                        folder.index_action(),
                                        folder.name
                                    ))
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.emit_command(AppCommand::ReindexKnowledgeFolder {
                                            folder_id: fid_index.clone(),
                                        });
                                        cx.notify();
                                    }))
                                })
                                .child(
                                    Switch::new(("settings-knowledge-toggle", idx))
                                        .small()
                                        .checked(enabled)
                                        .accessibility_label(format!(
                                            "Enable knowledge folder {name}"
                                        ))
                                        .on_change(cx.listener(move |this, checked, _, cx| {
                                            if let Some(f) =
                                                this.state.knowledge_folders.get_mut(idx)
                                            {
                                                f.enabled = *checked;
                                            }
                                            this.emit_command(AppCommand::ToggleKnowledgeFolder {
                                                folder_id: fid_toggle.clone(),
                                                enabled: *checked,
                                            });
                                            cx.notify();
                                        })),
                                )
                                .child(
                                    Button::new(SharedString::from(format!(
                                        "settings-knowledge-remove-{idx}"
                                    )))
                                    .ghost()
                                    .danger()
                                    .xsmall()
                                    .icon(IconName::Delete)
                                    .accessibility_label(format!("Stop indexing {name}"))
                                    .tooltip(format!(
                                        "Stop indexing {name} (files on disk are kept)"
                                    ))
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.request_delete(
                                            DeleteTarget::KnowledgeFolder {
                                                folder_id: fid_remove.clone(),
                                                question: remove_question.clone(),
                                            },
                                            folder_name.clone(),
                                            window,
                                            cx,
                                        );
                                    })),
                                ),
                        ),
                );

                if let Some(notice) = folder.index_limit_notice() {
                    folder_list = folder_list.child(
                        div()
                            .id(SharedString::from(format!(
                                "settings-knowledge-limit-{idx}"
                            )))
                            .test_support()
                            .a11y_static_text(notice.clone())
                            .px(px(12.))
                            .pb(px(8.))
                            .text_size(px(11.))
                            .text_color(p.warning)
                            .child(notice),
                    );
                }

                if let Some(summary) = folder.skipped_files_summary()
                    && let Some(report) = &folder.index_report
                {
                    let expanded = self.state.expanded_knowledge_reports.contains(&folder.id);
                    let fid_report = folder.id.clone();
                    let mut details = v_flex()
                        .w_full()
                        .px(px(12.))
                        .pb(px(8.))
                        .gap(px(4.))
                        .items_start()
                        .child(
                            Button::new(SharedString::from(format!(
                                "settings-knowledge-skipped-{idx}"
                            )))
                            .ghost()
                            .xsmall()
                            .icon(if expanded {
                                IconName::ChevronDown
                            } else {
                                IconName::ChevronRight
                            })
                            .label(summary)
                            .on_click(cx.listener(
                                move |this, _, _, cx| {
                                    let open = &mut this.state.expanded_knowledge_reports;
                                    if !open.remove(&fid_report) {
                                        open.insert(fid_report.clone());
                                    }
                                    cx.notify();
                                },
                            )),
                        );
                    if expanded {
                        let unlisted = (report.failed_count + report.online_only_count)
                            .saturating_sub(report.skipped_files.len());
                        details = details.child(
                            // `overflow_y_scrollbar` replaces the id of its element, so the
                            // id goes on a wrapper. It also gives each folder's list its
                            // own scroll position.
                            div()
                                .id(SharedString::from(format!(
                                    "settings-knowledge-skipped-list-{idx}"
                                )))
                                .test_support()
                                .role(AccessRole::Group)
                                .aria_label(format!("Files skipped in {}", folder.name))
                                .w_full()
                                .child(
                                    v_flex()
                                        .w_full()
                                        .max_h(px(200.))
                                        .overflow_y_scrollbar()
                                        .gap(px(4.))
                                        .children(report.skipped_files.iter().enumerate().map(
                                            |(file_ix, file)| {
                                                // The reason goes below the path. Next to it, a
                                                // long reason leaves no room in a narrow window.
                                                v_flex()
                                                .w_full()
                                                .text_size(px(11.))
                                                .child(
                                                    div()
                                                        .id(SharedString::from(format!(
                                                            "knowledge-skipped-path-{idx}-{file_ix}"
                                                        )))
                                                        .test_support()
                                                        .a11y_static_text(file.relative_path.clone())
                                                        .w_full()
                                                        .truncate()
                                                        .font_family(mono.clone())
                                                        .text_color(p.foreground)
                                                        .child(file.relative_path.clone()),
                                                )
                                                .child(
                                                    div()
                                                        .text_color(p.muted_foreground)
                                                        .child(file.status_text()),
                                                )
                                            },
                                        ))
                                        .when(unlisted > 0, |this| {
                                            this.child(
                                                div()
                                                    .text_size(px(11.))
                                                    .text_color(p.muted_foreground)
                                                    .child(format!(
                                                        "and {} more",
                                                        format_number(unlisted as u64)
                                                    )),
                                            )
                                        }),
                                ),
                        );
                    }
                    folder_list = folder_list.child(details);
                }
            }
            knowledge_card = knowledge_card.child(folder_list);
        }

        let semantic_enabled = self.state.knowledge_embeddings.enabled;
        let semantic_panel = v_flex()
            .id("settings-knowledge-semantic-panel")
            .w_full()
            .p(px(10.))
            .rounded(px(6.))
            .border_1()
            .border_color(p.border_subtle)
            .bg(p.muted)
            .gap(px(8.))
            .child(
                h_flex()
                    .items_center()
                    .justify_between()
                    .gap(px(8.))
                    .child(
                        v_flex()
                            .gap(px(2.))
                            .min_w_0()
                            .child(
                                div()
                                    .id("settings-knowledge-semantic-heading")
                                    .tooltip(text_tooltip(
                                        "Uses an Ollama or OpenAI-compatible /v1/embeddings endpoint. Falls back to keyword search automatically.",
                                    ))
                                    .text_size(px(12.))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(p.foreground)
                                    .child("Semantic embeddings (optional)"),
                            )
                            .child(
                                div()
                                    .text_size(px(11.))
                                    .text_color(p.muted_foreground)
                                    .child(
                                        "Optional: connect an embedding model (Ollama or any OpenAI-compatible server) to also match by meaning, not just keywords. Without one, keyword search still works.",
                                    ),
                            ),
                    )
                    .child(
                        Switch::new("settings-knowledge-semantic-toggle")
                            .small()
                            .checked(semantic_enabled)
                            .label("Semantic")
                            .accessibility_label("Semantic embeddings")
                            .on_change(cx.listener(|this, checked, _, cx| {
                                this.state.knowledge_embeddings.enabled = *checked;
                                if let Some(endpoint_input) = &this.knowledge_embed_endpoint_input {
                                    this.state.knowledge_embeddings.endpoint_url =
                                        endpoint_input.read(cx).value().trim().to_owned();
                                }
                                if let Some(model_input) = &this.knowledge_embed_model_input {
                                    this.state.knowledge_embeddings.model =
                                        model_input.read(cx).value().trim().to_owned();
                                }
                                this.state.knowledge_embeddings.sanitize();
                                this.persist_preferences();
                                cx.notify();
                            })),
                    ),
            )
            .when(semantic_enabled, |this| {
                #[expect(clippy::expect_used, reason = "the message says what creates it")]
                let endpoint_input = self
                    .knowledge_embed_endpoint_input
                    .as_ref()
                    .expect("knowledge_embed_endpoint_input initialized when Data tab is active");
                #[expect(clippy::expect_used, reason = "the message says what creates it")]
                let model_input = self
                    .knowledge_embed_model_input
                    .as_ref()
                    .expect("knowledge_embed_model_input initialized when Data tab is active");
                this.child(
                    h_flex()
                        .w_full()
                        .gap(px(8.))
                        .items_center()
                        .child(
                            div().flex_1().min_w_0().child(
                                Input::new(endpoint_input)
                                    .id("settings-knowledge-embed-endpoint-input")
                                    .small()
                                    .aria_label("Semantic embeddings endpoint URL"),
                            ),
                        )
                        .child(
                            div().w(px(180.)).child(
                                Input::new(model_input)
                                    .id("settings-knowledge-embed-model-input")
                                    .small()
                                    .aria_label("Semantic embeddings model name"),
                            ),
                        )
                        .child(
                            Button::new("settings-knowledge-embed-test-btn")
                                .small()
                                .label("Test embeddings")
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.test_knowledge_embedding_settings(cx);
                                })),
                        )
                        .child(
                            Button::new("settings-knowledge-embed-save-btn")
                                .small()
                                .label("Save")
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.save_knowledge_embedding_settings(cx);
                                })),
                        ),
                )
            });

        knowledge_card = knowledge_card.child(semantic_panel);

        // 2. Universal Chat Archive Import (8 Formats)
        let format_pills = |items: &[&'static str]| {
            let mut row = h_flex().gap(px(5.)).flex_wrap();
            for &name in items {
                row = row.child(
                    div()
                        .px(px(6.))
                        .py(px(2.))
                        .rounded(px(4.))
                        .bg(p.elevated)
                        .border_1()
                        .border_color(p.border_subtle)
                        .text_size(px(10.5))
                        .font_weight(FontWeight::MEDIUM)
                        .font_family(mono.clone())
                        .text_color(p.muted_foreground)
                        .whitespace_nowrap()
                        .child(name),
                );
            }
            row
        };

        let last_import = self
            .state
            .last_import_summary
            .as_ref()
            .map(import_summary_text);
        let import_warnings = self.render_import_warnings(p, window, cx);
        let import_card = v_flex()
            .id("settings-universal-import-card")
            .role(AccessRole::Group)
            .test_support()
            .aria_label("Universal chat import")
            .flex_1()
            .min_w_0()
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
                    .child("Universal chat import (8 formats)"),
            )
            .child(
                div()
                    .text_size(px(12.))
                    .text_color(p.muted_foreground)
                    .child("Auto-detects format and preserves edit/regenerate branches cleanly."),
            )
            .child(format_pills(&[
                "ChatGPT",
                "Claude",
                "Cherry Studio",
                "Chatbox",
                "Open WebUI",
                "Shale JSON",
                "Markdown",
                "JSONL",
            ]))
            .child(
                h_flex()
                    .w_full()
                    .flex_wrap()
                    .gap(px(8.))
                    .items_center()
                    .child(
                        div().flex_1().min_w(px(160.)).child(
                            Input::new(self.import_path_input())
                                .id("settings-import-auto-input")
                                .small()
                                .aria_label("Chat export file path"),
                        ),
                    )
                    .child(
                        Button::new("settings-import-auto-browse-btn")
                            .outline()
                            .small()
                            .icon(IconName::FolderOpen)
                            .label("Browse…")
                            .tooltip("Browse for a chat export file")
                            .on_click(cx.listener(|this, _, window, cx| {
                                let input = this.ensure_import_path_input(window, cx);
                                this.browse_import_file(input, "Choose chat export", window, cx);
                            })),
                    )
                    .child(
                        Button::new("settings-import-auto-btn")
                            .primary()
                            .small()
                            .icon(IconName::Inbox)
                            .label("Import")
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.submit_import_auto(window, cx);
                            })),
                    ),
            )
            .when_some(last_import, |this, summary_text| {
                this.child(
                    div()
                        .id("settings-import-summary")
                        .test_support()
                        .a11y_static_text(summary_text.clone())
                        .px(px(10.))
                        .py(px(6.))
                        .rounded(px(6.))
                        .bg(p.success.opacity(0.12))
                        .border_1()
                        .border_color(p.success.opacity(0.35))
                        .text_size(px(11.5))
                        .font_family(mono.clone())
                        .text_color(p.success_on_tint)
                        .child(summary_text),
                )
                .children(import_warnings)
            });

        // 3. External IDE & App Config Import
        let last_ext = self.state.last_external_config_import.clone();
        let external_config_card = v_flex()
            .id("settings-external-config-card")
            .role(AccessRole::Group)
            .test_support()
            .aria_label("External IDE and app config import")
            .flex_1()
            .min_w_0()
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
                    .child("Import external IDE / app config"),
            )
            .child(secret_storage_text(
                "settings-external-config-desc",
                self.state.data_external_config_description(),
                px(12.),
                p.muted_foreground,
                self.state.secret_store_volatile,
                p,
            ))
            .child(format_pills(&[
                "Claude Desktop",
                "Cursor",
                "VS Code",
                "Zed",
                "Continue",
            ]))
            .child(
                h_flex()
                    .w_full()
                    .flex_wrap()
                    .gap(px(8.))
                    .items_center()
                    .child(
                        div().flex_1().min_w(px(160.)).child(
                            Input::new(self.external_config_path_input())
                                .id("settings-import-config-input")
                                .small()
                                .aria_label("External config file path"),
                        ),
                    )
                    .child(
                        Button::new("settings-import-config-browse-btn")
                            .outline()
                            .small()
                            .icon(IconName::FolderOpen)
                            .label("Browse…")
                            .tooltip("Browse for an external config file")
                            .on_click(cx.listener(|this, _, window, cx| {
                                let input = this.ensure_external_config_path_input(window, cx);
                                this.browse_import_file(input, "Choose config file", window, cx);
                            })),
                    )
                    .child(
                        Button::new("settings-import-config-btn")
                            .outline()
                            .small()
                            .icon(IconName::Settings2)
                            .label("Import config")
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.submit_import_external_config(window, cx);
                            })),
                    ),
            )
            .when_some(last_ext, |this, (app, mcp_n, prov_n)| {
                this.child(
                    div()
                        .id("settings-external-config-summary")
                        .test_support()
                        .a11y_static_text(format!("Imported from {app}"))
                        .px(px(10.))
                        .py(px(6.))
                        .rounded(px(6.))
                        .bg(p.success.opacity(0.12))
                        .border_1()
                        .border_color(p.success.opacity(0.35))
                        .text_size(px(11.5))
                        .font_family(mono.clone())
                        .text_color(p.success_on_tint)
                        .child(format!(
                            "{app}: imported {} & {}",
                            count_label(mcp_n as u64, "MCP server", "MCP servers"),
                            count_label(prov_n as u64, "provider", "providers"),
                        )),
                )
            });

        // 4. Safe Sanitized Title-Derived Export Card
        let default_md_for_click = default_md_name.clone();
        let default_name_for_browse = default_md_name.clone();
        let default_json_for_click = default_json_name;
        let export_card = v_flex()
            .id("settings-export-card")
            .role(AccessRole::Group)
            .test_support()
            .aria_label("Export current chat")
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
                    .child("Export current chat"),
            )
            .child(
                div()
                    .text_size(px(12.))
                    .text_color(p.muted_foreground)
                    .child(format!(
                        "Writes clean Markdown or lossless branched JSON into Downloads ({default_md_name}). JSON also contains short excerpts of the Local Knowledge files and web pages used in replies."
                    )),
            )
            .when_some(self.state.folder_export_notice(), |this, notice| {
                this.child(
                    div()
                        .id("settings-export-folder-notice")
                        .test_support()
                        .a11y_static_text(notice.clone())
                        .text_size(px(12.))
                        .text_color(p.foreground)
                        .child(notice),
                )
            })
            .child(
                h_flex()
                    .w_full()
                    .gap(px(8.))
                    .items_center()
                    .child(
                        div().flex_1().min_w_0().child(
                            Input::new(self.export_path_input())
                                .id("settings-export-path-input")
                                .small()
                                .aria_label("Custom export destination path"),
                        ),
                    )
                    .child(
                        Button::new("settings-export-browse-btn")
                            .outline()
                            .small()
                            .icon(IconName::FolderOpen)
                            .label("Browse…")
                            .tooltip("Browse for an export destination")
                            .disabled(active_id.is_none())
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.browse_export_destination(&default_name_for_browse, window, cx);
                            })),
                    ),
            )
            .child(
                h_flex()
                    .gap(px(8.))
                    .flex_wrap()
                    .child(
                        Button::new("export-md-btn")
                            .outline()
                            .small()
                            .label("Export as Markdown")
                            .disabled(active_id.is_none())
                            .on_click(cx.listener(move |this, click, window, cx| {
                                if let Some(cid) = active_id {
                                    this.export_conversation(
                                        cid,
                                        ExportFormat::Markdown,
                                        &default_md_for_click,
                                        click,
                                        window,
                                        cx,
                                    );
                                }
                            })),
                    )
                    .child(
                        Button::new("export-json-btn")
                            .outline()
                            .small()
                            .label("Export JSON")
                            .disabled(active_id.is_none())
                            .on_click(cx.listener(move |this, click, window, cx| {
                                if let Some(cid) = active_id {
                                    this.export_conversation(
                                        cid,
                                        ExportFormat::Json,
                                        &default_json_for_click,
                                        click,
                                        window,
                                        cx,
                                    );
                                }
                            })),
                    ),
            )
            .child(self.render_html_export(active_id, p, cx));

        let migration_cards = if stack_cards {
            v_flex()
                .w_full()
                .gap(px(12.))
                .child(import_card)
                .child(external_config_card)
                .into_any_element()
        } else {
            h_flex()
                .w_full()
                .gap(px(12.))
                .items_stretch()
                .child(import_card)
                .child(external_config_card)
                .into_any_element()
        };

        v_flex()
            .id("settings-data-view")
            .role(AccessRole::Group)
            .test_support()
            .aria_label("Data")
            .w_full()
            .gap(px(16.))
            .child(settings_page_heading(
                "Data",
                "Stored on this computer · Zero telemetry. Index local docs, migrate from 8 chat formats & 5 IDE configs, and export safely.",
                p,
            ))
            .child(knowledge_card)
            .child(migration_cards)
            .child(export_card)
            .child(self.render_database_backup_card(p, cx))
            .child(self.render_database_maintenance_card(p, cx))
            .child(self.render_library_card(cx))
            .child(self.render_sync_card(cx))
    }
}
