//! Settings tab for the prompt library.

use gpui_kit::TestSupportExt as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Input, Textarea};
use gpui_kit::component::{
    ActiveTheme as _, IconName, Selectable as _, Sizable as _, h_flex, v_flex,
};
use gpui_kit::{
    Context, FontWeight, InteractiveElement as _, IntoElement, ParentElement as _, SharedString,
    Styled as _, Window, div, prelude::*, px,
};
use shale_core::{AppCommand, PromptCategory, PromptImportMode, discover_template_variables};

use crate::state::DeleteTarget;
use crate::theme::ShalePalette;
use crate::views::ShaleRootView;
use crate::views::a11y::AccessRole;

use super::{
    settings_empty_state, settings_field_hint, settings_labeled_field, settings_page_heading,
};

impl ShaleRootView {
    pub(super) fn render_settings_prompts(
        &self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let p = ShalePalette::from_app(cx);
        let mono = cx.theme().mono_font_family.clone();
        let templates = self.state.prompt_library.all();
        let content_w = self.settings_content_width(window);
        let effective_w = content_w / self.state.ui_font_scale.max(1.0);
        let compact_fields = effective_w < 620.0;
        let stacked_fields = effective_w < 380.0;

        let mut list = v_flex().w_full().min_w_0().gap(px(8.));
        if templates.is_empty() {
            list = list.child(
                settings_empty_state(
                    "settings-prompts-empty-state",
                    IconName::File,
                    "No saved prompts",
                    "Create one, then type / in the composer to insert it.",
                    false,
                    p,
                )
                .child(
                    h_flex()
                        .gap(px(8.))
                        .items_center()
                        .flex_wrap()
                        .child(
                            Button::new("settings-prompts-empty-new-btn")
                                .outline()
                                .small()
                                .icon(IconName::Plus)
                                .label("New prompt")
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.reset_prompt_editor(window, cx);
                                    this.ensure_prompt_editor_inputs(window, cx);
                                    if let Some(inputs) = &this.prompt_editor_inputs {
                                        let cmd_in = inputs.cmd.clone();
                                        cmd_in.update(cx, |s, cx| s.focus(window, cx));
                                    }
                                    this.settings_scroll_handle.set_offset(Default::default());
                                })),
                        )
                        .child(
                            Button::new("settings-prompts-empty-restore-btn")
                                .outline()
                                .small()
                                .icon(IconName::RefreshCw)
                                .label("Restore built-ins")
                                .on_click(cx.listener(|this, _, _, _| {
                                    this.emit_command(AppCommand::RestoreBuiltinPromptTemplates);
                                })),
                        ),
                ),
            );
        }
        for (idx, tpl) in templates.iter().enumerate() {
            let tpl_for_edit = tpl.clone();
            let cmd_for_delete = tpl.command.clone();
            let id_for_delete = tpl.id.clone();
            let vars = tpl.variables();

            list =
                list.child(
                    h_flex()
                        .w_full()
                        .min_w_0()
                        .p(px(12.))
                        .rounded(px(8.))
                        .bg(p.surface)
                        .border_1()
                        .border_color(
                            if self.editing_prompt_id.as_deref() == Some(tpl.id.as_str()) {
                                p.primary
                            } else {
                                p.border
                            },
                        )
                        .items_center()
                        .justify_between()
                        .gap(px(12.))
                        .flex_wrap()
                        .child(
                            v_flex()
                                .flex_1()
                                .min_w(px(200.))
                                .max_w_full()
                                .gap(px(4.))
                                .child(
                                    h_flex()
                                        .w_full()
                                        .min_w_0()
                                        .gap(px(6.))
                                        .items_center()
                                        .flex_wrap()
                                        .child(
                                            div()
                                                .min_w_0()
                                                .text_size(px(13.))
                                                .font_family(mono.clone())
                                                .font_weight(FontWeight::SEMIBOLD)
                                                .text_color(p.primary)
                                                .child(tpl.command.clone()),
                                        )
                                        .child(
                                            div()
                                                .min_w_0()
                                                .text_size(px(13.))
                                                .font_weight(FontWeight::MEDIUM)
                                                .text_color(p.foreground)
                                                .child(tpl.title.clone()),
                                        )
                                        .child(
                                            div()
                                                .px(px(5.))
                                                .py(px(1.))
                                                .rounded(px(4.))
                                                .bg(p.muted)
                                                .text_size(px(10.5))
                                                .text_color(p.tertiary)
                                                .child(tpl.category.label()),
                                        )
                                        .when(tpl.use_count > 0, |this| {
                                            this.child(
                                                div()
                                                    .text_size(px(10.5))
                                                    .font_family(mono.clone())
                                                    .text_color(p.tertiary)
                                                    .child(format!("{}× used", tpl.use_count)),
                                            )
                                        }),
                                )
                                .when(!tpl.description.is_empty(), |this| {
                                    this.child(
                                        div()
                                            .min_w_0()
                                            .text_size(px(12.))
                                            .text_color(p.muted_foreground)
                                            .truncate()
                                            .child(tpl.description.clone()),
                                    )
                                })
                                .when(!vars.is_empty(), |this| {
                                    let mut chips =
                                        h_flex().w_full().min_w_0().gap(px(4.)).flex_wrap();
                                    for v in &vars {
                                        let label = match &v.default_value {
                                            Some(def) => format!("{{{{{}|{def}}}}}", v.name),
                                            None => format!("{{{{{}}}}}", v.name),
                                        };
                                        chips = chips.child(
                                            div()
                                                .px(px(5.))
                                                .py(px(1.))
                                                .rounded(px(4.))
                                                .bg(p.primary.opacity(0.12))
                                                .text_size(px(10.5))
                                                .font_family(mono.clone())
                                                .text_color(p.primary_on_tint)
                                                .child(label),
                                        );
                                    }
                                    this.child(chips)
                                }),
                        )
                        .child(
                            h_flex()
                                .min_w_0()
                                .max_w_full()
                                .gap(px(4.))
                                .items_center()
                                .flex_wrap()
                                .child(
                                    Button::new(SharedString::from(format!(
                                        "settings-edit-prompt-{idx}"
                                    )))
                                    .ghost()
                                    .xsmall()
                                    .label("Edit")
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.start_edit_prompt(&tpl_for_edit, window, cx);
                                    })),
                                )
                                .child(
                                    Button::new(SharedString::from(format!(
                                        "settings-delete-prompt-{idx}"
                                    )))
                                    .ghost()
                                    .danger()
                                    .xsmall()
                                    .icon(IconName::Delete)
                                    .accessibility_label(format!("Delete prompt {}", tpl.command))
                                    .tooltip(format!("Delete prompt {}", tpl.command))
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.request_delete(
                                            DeleteTarget::PromptTemplate {
                                                template_id: id_for_delete.clone(),
                                                command: cmd_for_delete.clone(),
                                            },
                                            cmd_for_delete.clone(),
                                            window,
                                            cx,
                                        );
                                    })),
                                ),
                        ),
                );
        }

        #[expect(clippy::expect_used, reason = "the message says what creates it")]
        let prompt_inputs = self
            .prompt_editor_inputs
            .as_ref()
            .expect("prompt_editor_inputs initialized when Prompts tab is active");

        // Live variable preview for the prompt body being edited
        let draft_body = prompt_inputs.body.read(cx).value();
        let detected_vars = discover_template_variables(&draft_body);

        let mut cat_row = h_flex()
            .w_full()
            .min_w_0()
            .gap(px(4.))
            .items_center()
            .flex_wrap()
            .child(
                div()
                    .text_size(px(11.5))
                    .text_color(p.muted_foreground)
                    .mr(px(4.))
                    .child("Category:"),
            );
        for &cat in PromptCategory::ALL {
            let is_sel = self.prompt_editor_category == cat;
            cat_row = cat_row.child(
                Button::new(SharedString::from(format!(
                    "settings-prompt-cat-{}",
                    cat.label()
                )))
                .outline()
                .xsmall()
                .selected(is_sel)
                .label(cat.label())
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.prompt_editor_category = cat;
                    cx.notify();
                })),
            );
        }

        let cmd_field = settings_labeled_field(
            "settings-prompt-cmd-label",
            "Shortcut",
            p,
            Input::new(&prompt_inputs.cmd)
                .id("settings-prompt-cmd-input")
                .small()
                .aria_label("Prompt shortcut"),
        );
        let title_field = settings_labeled_field(
            "settings-prompt-title-label",
            "Title",
            p,
            Input::new(&prompt_inputs.title)
                .id("settings-prompt-title-input")
                .small()
                .aria_label("Prompt template title"),
        );
        let desc_field = settings_labeled_field(
            "settings-prompt-desc-label",
            "Description",
            p,
            Input::new(&prompt_inputs.desc)
                .id("settings-prompt-desc-input")
                .small()
                .aria_label("Prompt template description"),
        );
        let prompt_meta_fields = if stacked_fields {
            v_flex()
                .w_full()
                .min_w_0()
                .gap(px(8.))
                .child(cmd_field.w_full())
                .child(title_field.w_full())
                .child(desc_field.w_full())
                .into_any_element()
        } else if compact_fields {
            v_flex()
                .w_full()
                .min_w_0()
                .gap(px(8.))
                .child(
                    h_flex()
                        .w_full()
                        .min_w_0()
                        .items_start()
                        .gap(px(8.))
                        .child(cmd_field.flex_1())
                        .child(title_field.flex_1()),
                )
                .child(desc_field.w_full())
                .into_any_element()
        } else {
            h_flex()
                .w_full()
                .min_w_0()
                .items_start()
                .gap(px(8.))
                .child(cmd_field.w(px(160.)))
                .child(title_field.w(px(200.)))
                .child(desc_field.flex_1())
                .into_any_element()
        };

        let editor_card = v_flex()
            .id("settings-prompt-editor-card")
            .role(AccessRole::Group)
            .test_support()
            .aria_label("Prompt template editor")
            .w_full()
            .min_w_0()
            .p(px(12.))
            .gap(px(8.))
            .rounded(px(8.))
            .bg(p.surface)
            .border_1()
            .border_color(if self.editing_prompt_id.is_some() {
                p.primary
            } else {
                p.border
            })
            .child(
                h_flex()
                    .w_full()
                    .min_w_0()
                    .items_center()
                    .justify_between()
                    .gap(px(8.))
                    .flex_wrap()
                    .child(
                        div()
                            .min_w_0()
                            .text_size(px(13.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(p.foreground)
                            .child(if self.editing_prompt_id.is_some() {
                                "Edit prompt"
                            } else {
                                "New prompt"
                            }),
                    )
                    .child(
                        h_flex()
                            .min_w_0()
                            .max_w_full()
                            .items_center()
                            .gap(px(6.))
                            .flex_wrap()
                            .when(self.editing_prompt_id.is_some(), |this| {
                                this.child(
                                    Button::new("settings-prompt-cancel-edit-btn")
                                        .ghost()
                                        .xsmall()
                                        .label("Cancel edit")
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.reset_prompt_editor(window, cx);
                                        })),
                                )
                            })
                            .child(
                                Button::new("settings-save-prompt-btn")
                                    .primary()
                                    .xsmall()
                                    .icon(IconName::Plus)
                                    .label(if self.editing_prompt_id.is_some() {
                                        "Update prompt"
                                    } else {
                                        "Save prompt"
                                    })
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.submit_save_prompt_template(window, cx);
                                    })),
                            ),
                    ),
            )
            .child(prompt_meta_fields)
            .child(cat_row)
            .child(
                settings_labeled_field(
                    "settings-prompt-body-label",
                    "Prompt",
                    p,
                    Textarea::new(&prompt_inputs.body).aria_label("Prompt template body"),
                )
                .w_full()
                .child(settings_field_hint(
                    "settings-prompt-body-hint",
                    "Use {{variable}} or {{variable|default=...}}. Built-ins: {{clipboard}}, {{date}}, {{model}}, {{selection}}.",
                    p,
                )),
            )
            .when(!detected_vars.is_empty(), |this| {
                let mut row = h_flex()
                    .w_full()
                    .min_w_0()
                    .gap(px(6.))
                    .items_center()
                    .flex_wrap()
                    .child(
                        div()
                            .text_size(px(11.))
                            .text_color(p.tertiary)
                            .child("Detected variables:"),
                    );
                for v in &detected_vars {
                    let chip = if v.is_builtin {
                        format!("{{{{{}}}}} (built-in)", v.name)
                    } else if let Some(ref def) = v.default_value {
                        format!("{{{{{}|default={def}}}}}", v.name)
                    } else {
                        format!("{{{{{}}}}}", v.name)
                    };
                    row = row.child(
                        div()
                            .px(px(5.))
                            .py(px(2.))
                            .rounded(px(4.))
                            .bg(p.primary.opacity(0.12))
                            .text_size(px(10.5))
                            .font_family(mono.clone())
                            .text_color(p.primary_on_tint)
                            .child(chip),
                    );
                }
                this.child(row)
            });

        let json_io_card = v_flex()
            .id("settings-prompt-json-io")
            .role(AccessRole::Group)
            .test_support()
            .aria_label("Prompt JSON import and export")
            .w_full()
            .min_w_0()
            .p(px(12.))
            .gap(px(8.))
            .rounded(px(8.))
            .bg(p.surface)
            .border_1()
            .border_color(p.border)
            .child(
                h_flex()
                    .w_full()
                    .min_w_0()
                    .items_center()
                    .justify_between()
                    .gap(px(8.))
                    .flex_wrap()
                    .child(
                        div()
                            .min_w_0()
                            .text_size(px(13.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(p.foreground)
                            .child("JSON import / export"),
                    )
                    .child(
                        h_flex()
                            .min_w_0()
                            .max_w_full()
                            .gap(px(6.))
                            .items_center()
                            .flex_wrap()
                            .child(
                                Button::new("settings-prompt-export-json-btn")
                                    .outline()
                                    .xsmall()
                                    .label("Export JSON")
                                    .tooltip("Export all prompt templates to JSON")
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.export_prompts_to_json(window, cx);
                                    })),
                            )
                            .child(
                                Button::new("settings-prompt-import-merge-btn")
                                    .outline()
                                    .xsmall()
                                    .label("Import (merge)")
                                    .tooltip("Merge imported prompts into your existing prompts")
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.import_prompts_from_json(
                                            PromptImportMode::Merge,
                                            window,
                                            cx,
                                        );
                                    })),
                            )
                            .child(
                                Button::new("settings-prompt-import-replace-btn")
                                    .ghost()
                                    .danger()
                                    .xsmall()
                                    .label("Import (replace)")
                                    .tooltip("Replace all existing prompts with the imported JSON")
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.import_prompts_from_json(
                                            PromptImportMode::Replace,
                                            window,
                                            cx,
                                        );
                                    })),
                            ),
                    ),
            )
            .child(
                settings_labeled_field(
                    "settings-prompt-json-label",
                    "JSON payload",
                    p,
                    Textarea::new(&prompt_inputs.json_io).aria_label("Prompt JSON payload"),
                )
                .w_full(),
            );

        v_flex()
            .w_full()
            .min_w_0()
            .gap(px(12.))
            .child(
                h_flex()
                    .w_full()
                    .min_w_0()
                    .items_center()
                    .justify_between()
                    .gap(px(12.))
                    .flex_wrap()
                    .child(settings_page_heading(
                        "Prompts",
                        "Reusable prompts you can insert by typing / in the composer.",
                        p,
                    ))
                    .child(
                        Button::new("settings-restore-builtin-prompts-btn")
                            .ghost()
                            .xsmall()
                            .label("Restore built-ins")
                            .tooltip(
                                "Add back deleted built-in prompts. Other prompts do not change.",
                            )
                            .on_click(cx.listener(|this, _, _, _| {
                                this.emit_command(AppCommand::RestoreBuiltinPromptTemplates);
                            })),
                    ),
            )
            .child(editor_card)
            .child(json_io_card)
            .child(list)
    }
}
