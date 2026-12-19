//! Settings → Data & Storage tab (local Knowledge RAG folders, imports, and conversation exports).

use gpui_kit::TestSupportExt as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::Input;
use gpui_kit::component::switch::Switch;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, IconName, Sizable as _, h_flex, v_flex,
};
use gpui_kit::{
    Context, FontWeight, InteractiveElement as _, IntoElement, ParentElement as _, SharedString,
    Styled as _, Window, div, prelude::*, px,
};
use shale_core::{AppCommand, ExportFormat};

use crate::state::sanitized_export_filename;
use crate::theme::{ShalePalette, tabular_mono_features};
use crate::views::ShaleRootView;

use super::settings_page_heading;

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
            .test_support()
            .aria_label("Local Knowledge Base")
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
                                    .child("Local Knowledge Base (RAG)"),
                            )
                            .child(
                                div()
                                    .text_size(px(12.))
                                    .text_color(p.muted_foreground)
                                    .child(
                                        "Index local Markdown, code, and notes folders with built-in lexical BM25 + hashed feature-vector citations (plus optional Ollama / OpenAI-compatible semantic embeddings).",
                                    ),
                            ),
                    )
                    .child(
                        Switch::new("settings-rag-global-toggle")
                            .small()
                            .checked(self.state.knowledge_rag_enabled)
                            .label("RAG")
                            .on_change(cx.listener(|this, checked, _, cx| {
                                this.state.knowledge_rag_enabled = *checked;
                                this.persist_preferences();
                                cx.notify();
                            })),
                    ),
            )
            .child(
                h_flex()
                    .w_full()
                    .gap(px(8.))
                    .items_center()
                    .child(
                        div().flex_1().min_w_0().child(
                            Input::new(&self.knowledge_folder_input)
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
            );

        if !self.state.knowledge_folders.is_empty() {
            let mut folder_list = v_flex()
                .w_full()
                .rounded(px(6.))
                .border_1()
                .border_color(p.border_subtle)
                .bg(p.muted)
                .overflow_hidden();

            for (idx, folder) in self.state.knowledge_folders.iter().enumerate() {
                let fid_toggle = folder.id.clone();
                let fid_reindex = folder.id.clone();
                let fid_remove = folder.id.clone();
                let enabled = folder.enabled;
                let stats = if folder.chunk_count > 0 {
                    format!(
                        "{} files · {} chunks",
                        folder.indexed_files, folder.chunk_count
                    )
                } else {
                    format!("{} files", folder.indexed_files)
                };

                folder_list = folder_list.child(
                    h_flex()
                        .id(SharedString::from(format!("settings-knowledge-row-{idx}")))
                        .test_support()
                        .aria_label(format!("{} ({stats})", folder.name))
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
                                                .child(folder.name.clone()),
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
                                ),
                        )
                        .child(
                            h_flex()
                                .gap(px(6.))
                                .items_center()
                                .flex_shrink_0()
                                .child(
                                    Button::new(SharedString::from(format!(
                                        "settings-knowledge-reindex-{idx}"
                                    )))
                                    .outline()
                                    .xsmall()
                                    .icon(IconName::RefreshCw)
                                    .label("Reindex")
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.emit_command(AppCommand::ReindexKnowledgeFolder {
                                            folder_id: fid_reindex.clone(),
                                        });
                                        cx.notify();
                                    })),
                                )
                                .child(
                                    Switch::new(("settings-knowledge-toggle", idx))
                                        .small()
                                        .checked(enabled)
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
                                    .accessibility_label(format!(
                                        "Remove knowledge folder {}",
                                        folder.name
                                    ))
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.state.knowledge_folders.retain(|f| f.id != fid_remove);
                                        this.emit_command(AppCommand::RemoveKnowledgeFolder {
                                            folder_id: fid_remove.clone(),
                                        });
                                        cx.notify();
                                    })),
                                ),
                        ),
                );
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
                                    .text_size(px(12.))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(p.foreground)
                                    .child("Semantic Embeddings (Optional)"),
                            )
                            .child(
                                div()
                                    .text_size(px(11.))
                                    .text_color(p.muted_foreground)
                                    .child(
                                        "Built-in retrieval is lexical BM25 + 256-dim feature hashing. Enable an Ollama or OpenAI-compatible /v1/embeddings endpoint for neural semantic search (falls back to lexical automatically).",
                                    ),
                            ),
                    )
                    .child(
                        Switch::new("settings-knowledge-semantic-toggle")
                            .small()
                            .checked(semantic_enabled)
                            .label("Semantic")
                            .on_change(cx.listener(|this, checked, _, cx| {
                                this.state.knowledge_embeddings.enabled = *checked;
                                this.state.knowledge_embeddings.endpoint_url = this
                                    .knowledge_embed_endpoint_input
                                    .read(cx)
                                    .value()
                                    .trim()
                                    .to_owned();
                                this.state.knowledge_embeddings.model = this
                                    .knowledge_embed_model_input
                                    .read(cx)
                                    .value()
                                    .trim()
                                    .to_owned();
                                this.state.knowledge_embeddings.sanitize();
                                this.persist_preferences();
                                cx.notify();
                            })),
                    ),
            )
            .when(semantic_enabled, |this| {
                this.child(
                    h_flex()
                        .w_full()
                        .gap(px(8.))
                        .items_center()
                        .child(
                            div().flex_1().min_w_0().child(
                                Input::new(&self.knowledge_embed_endpoint_input)
                                    .id("settings-knowledge-embed-endpoint-input")
                                    .small()
                                    .aria_label("Semantic embeddings endpoint URL"),
                            ),
                        )
                        .child(
                            div().w(px(180.)).child(
                                Input::new(&self.knowledge_embed_model_input)
                                    .id("settings-knowledge-embed-model-input")
                                    .small()
                                    .aria_label("Semantic embeddings model name"),
                            ),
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

        let last_import = self.state.last_import_summary.clone();
        let import_card = v_flex()
            .id("settings-universal-import-card")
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
                    .child("Universal Chat Import (8 Formats)"),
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
                    .gap(px(8.))
                    .items_center()
                    .child(
                        div().flex_1().min_w_0().child(
                            Input::new(&self.import_path_input)
                                .id("settings-import-auto-input")
                                .small()
                                .aria_label("Chat export file path"),
                        ),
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
            .when_some(last_import, |this, summary| {
                this.child(
                    div()
                        .id("settings-import-summary")
                        .test_support()
                        .aria_label(format!(
                            "Imported {} conversations",
                            summary.conversations_imported
                        ))
                        .px(px(10.))
                        .py(px(6.))
                        .rounded(px(6.))
                        .bg(p.success.opacity(0.12))
                        .border_1()
                        .border_color(p.success.opacity(0.35))
                        .text_size(px(11.5))
                        .font_family(mono.clone())
                        .text_color(p.success)
                        .child(format!(
                            "Imported {} chats ({} messages) from {}",
                            summary.conversations_imported,
                            summary.messages_imported,
                            summary.format
                        )),
                )
            });

        // 3. External IDE & App Config Import
        let last_ext = self.state.last_external_config_import.clone();
        let external_config_card = v_flex()
            .id("settings-external-config-card")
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
                    .child("Import External IDE / App Config"),
            )
            .child(
                div()
                    .text_size(px(12.))
                    .text_color(p.muted_foreground)
                    .child("Import MCP servers and provider definitions from existing AI tools."),
            )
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
                    .gap(px(8.))
                    .items_center()
                    .child(
                        div().flex_1().min_w_0().child(
                            Input::new(&self.external_config_path_input)
                                .id("settings-import-config-input")
                                .small()
                                .aria_label("External config file path"),
                        ),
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
                        .aria_label(format!("Imported from {app}"))
                        .px(px(10.))
                        .py(px(6.))
                        .rounded(px(6.))
                        .bg(p.success.opacity(0.12))
                        .border_1()
                        .border_color(p.success.opacity(0.35))
                        .text_size(px(11.5))
                        .font_family(mono.clone())
                        .text_color(p.success)
                        .child(format!(
                            "{app}: imported {mcp_n} MCP servers & {prov_n} providers"
                        )),
                )
            });

        // 4. Safe Sanitized Title-Derived Export Card
        let default_md_for_click = default_md_name.clone();
        let default_json_for_click = default_json_name;
        let export_card = v_flex()
            .id("settings-export-card")
            .test_support()
            .aria_label("Export active thread")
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
                    .child("Export Active Thread"),
            )
            .child(
                div()
                    .text_size(px(12.))
                    .text_color(p.muted_foreground)
                    .child(format!(
                        "Writes clean Markdown or lossless branched JSON into Downloads ({default_md_name})."
                    )),
            )
            .child(
                Input::new(&self.export_path_input)
                    .id("settings-export-path-input")
                    .small()
                    .aria_label("Custom export destination path"),
            )
            .child(
                h_flex()
                    .gap(px(8.))
                    .flex_wrap()
                    .child(
                        Button::new("export-md-btn")
                            .outline()
                            .small()
                            .label("Export Markdown")
                            .disabled(active_id.is_none())
                            .on_click(cx.listener(move |this, _, _, cx| {
                                if let Some(cid) = active_id {
                                    let custom = this.export_path_input.read(cx).value().trim().to_owned();
                                    let destination_path = if custom.is_empty() {
                                        default_md_for_click.clone()
                                    } else {
                                        custom
                                    };
                                    this.emit_command(AppCommand::ExportConversation {
                                        conversation_id: cid,
                                        format: ExportFormat::Markdown,
                                        destination_path,
                                    });
                                }
                                cx.notify();
                            })),
                    )
                    .child(
                        Button::new("export-json-btn")
                            .outline()
                            .small()
                            .label("Export JSON")
                            .disabled(active_id.is_none())
                            .on_click(cx.listener(move |this, _, _, cx| {
                                if let Some(cid) = active_id {
                                    let custom = this.export_path_input.read(cx).value().trim().to_owned();
                                    let destination_path = if custom.is_empty() {
                                        default_json_for_click.clone()
                                    } else {
                                        custom
                                    };
                                    this.emit_command(AppCommand::ExportConversation {
                                        conversation_id: cid,
                                        format: ExportFormat::Json,
                                        destination_path,
                                    });
                                }
                                cx.notify();
                            })),
                    ),
            );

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
            .test_support()
            .aria_label("Data and Portability")
            .w_full()
            .gap(px(16.))
            .child(settings_page_heading(
                "Data & Portability",
                "100% local · Zero telemetry. Index local docs, migrate from 8 chat formats & 5 IDE configs, and export safely.",
                p,
            ))
            .child(knowledge_card)
            .child(migration_cards)
            .child(export_card)
    }
}
