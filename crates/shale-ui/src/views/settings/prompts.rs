//! Settings → Prompts Library tab (slash command templates, variables, and JSON import/export).

use gpui_kit::TestSupportExt as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Input, Textarea};
use gpui_kit::component::switch::Switch;
use gpui_kit::component::{
    ActiveTheme as _, IconName, Selectable as _, Sizable as _, h_flex, v_flex,
};
use gpui_kit::{
    Context, FontWeight, InteractiveElement as _, IntoElement, ParentElement as _, SharedString,
    Styled as _, div, prelude::*, px,
};
use shale_core::{AppCommand, PromptCategory, PromptImportMode, discover_template_variables};

use crate::theme::ShalePalette;
use crate::views::ShaleRootView;

use super::settings_page_heading;

impl ShaleRootView {
    pub(super) fn render_settings_prompts(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let p = ShalePalette::from_app(cx);
        let mono = cx.theme().mono_font_family.clone();
        let templates = self.state.prompt_library.all();

        let mut list = v_flex().w_full().gap(px(8.));
        for (idx, tpl) in templates.iter().enumerate() {
            let tpl_for_edit = tpl.clone();
            let cmd_for_delete = tpl.command.clone();
            let id_for_delete = tpl.id.clone();
            let vars = tpl.variables();

            list = list.child(
                h_flex()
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
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .gap(px(4.))
                            .child(
                                h_flex()
                                    .gap(px(6.))
                                    .items_center()
                                    .flex_wrap()
                                    .child(
                                        div()
                                            .text_size(px(13.))
                                            .font_family(mono.clone())
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(p.primary)
                                            .child(tpl.command.clone()),
                                    )
                                    .child(
                                        div()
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
                                    .child(
                                        div()
                                            .px(px(5.))
                                            .py(px(1.))
                                            .rounded(px(4.))
                                            .bg(p.muted)
                                            .text_size(px(10.5))
                                            .text_color(p.muted_foreground)
                                            .child(if tpl.is_global { "Global" } else { "Scoped" }),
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
                                        .text_size(px(12.))
                                        .text_color(p.muted_foreground)
                                        .truncate()
                                        .child(tpl.description.clone()),
                                )
                            })
                            .when(!vars.is_empty(), |this| {
                                let mut chips = h_flex().gap(px(4.)).flex_wrap();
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
                                            .text_color(p.primary)
                                            .child(label),
                                    );
                                }
                                this.child(chips)
                            }),
                    )
                    .child(
                        h_flex()
                            .gap(px(4.))
                            .items_center()
                            .flex_shrink_0()
                            .child(
                                Button::new(SharedString::from(format!(
                                    "settings-edit-prompt-{idx}"
                                )))
                                .ghost()
                                .xsmall()
                                .label("Edit")
                                .on_click(cx.listener(
                                    move |this, _, window, cx| {
                                        this.start_edit_prompt(&tpl_for_edit, window, cx);
                                    },
                                )),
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
                                .on_click(cx.listener(
                                    move |this, _, window, cx| {
                                        this.state.prompt_library.remove(&cmd_for_delete);
                                        if this.editing_prompt_id.as_deref()
                                            == Some(id_for_delete.as_str())
                                        {
                                            this.reset_prompt_editor(window, cx);
                                        }
                                        this.emit_command(AppCommand::DeletePromptTemplate {
                                            command: cmd_for_delete.clone(),
                                        });
                                        cx.notify();
                                    },
                                )),
                            ),
                    ),
            );
        }

        // Live variable preview for the prompt body being edited
        let draft_body = self.prompt_body_input.read(cx).value();
        let detected_vars = discover_template_variables(&draft_body);

        let mut cat_row = h_flex().gap(px(4.)).items_center().flex_wrap().child(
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

        let editor_card = v_flex()
            .id("settings-prompt-editor-card")
            .test_support()
            .aria_label("Prompt template editor")
            .w_full()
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
                    .items_center()
                    .justify_between()
                    .gap(px(8.))
                    .child(
                        div()
                            .text_size(px(13.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(p.foreground)
                            .child(if self.editing_prompt_id.is_some() {
                                "Edit Prompt Template"
                            } else {
                                "Create Prompt Template"
                            }),
                    )
                    .child(
                        h_flex()
                            .items_center()
                            .gap(px(6.))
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
            .child(
                h_flex()
                    .w_full()
                    .gap(px(8.))
                    .child(
                        div().w(px(160.)).child(
                            Input::new(&self.prompt_cmd_input)
                                .id("settings-prompt-cmd-input")
                                .small()
                                .aria_label("Slash command slug"),
                        ),
                    )
                    .child(
                        div().w(px(200.)).child(
                            Input::new(&self.prompt_title_input)
                                .id("settings-prompt-title-input")
                                .small()
                                .aria_label("Prompt template title"),
                        ),
                    )
                    .child(
                        div().flex_1().min_w_0().child(
                            Input::new(&self.prompt_desc_input)
                                .id("settings-prompt-desc-input")
                                .small()
                                .aria_label("Prompt template description"),
                        ),
                    ),
            )
            .child(cat_row)
            .child(Textarea::new(&self.prompt_body_input).aria_label("Prompt template body"))
            .when(!detected_vars.is_empty(), |this| {
                let mut row = h_flex().gap(px(6.)).items_center().flex_wrap().child(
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
                            .text_color(p.primary)
                            .child(chip),
                    );
                }
                this.child(row)
            })
            .child(
                Switch::new("settings-prompt-global-switch")
                    .checked(self.prompt_editor_is_global)
                    .label("Available globally across all presets")
                    .on_click(cx.listener(|this, checked: &bool, _, cx| {
                        this.prompt_editor_is_global = *checked;
                        cx.notify();
                    })),
            );

        let json_io_card = v_flex()
            .id("settings-prompt-json-io")
            .test_support()
            .aria_label("Prompt library JSON import and export")
            .w_full()
            .p(px(12.))
            .gap(px(8.))
            .rounded(px(8.))
            .bg(p.surface)
            .border_1()
            .border_color(p.border)
            .child(
                h_flex()
                    .items_center()
                    .justify_between()
                    .gap(px(8.))
                    .child(
                        div()
                            .text_size(px(13.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(p.foreground)
                            .child("JSON Import / Export"),
                    )
                    .child(
                        h_flex()
                            .gap(px(6.))
                            .items_center()
                            .child(
                                Button::new("settings-prompt-export-json-btn")
                                    .outline()
                                    .xsmall()
                                    .label("Export JSON")
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.export_prompts_to_json(window, cx);
                                    })),
                            )
                            .child(
                                Button::new("settings-prompt-import-merge-btn")
                                    .outline()
                                    .xsmall()
                                    .label("Import (Merge)")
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
                                    .xsmall()
                                    .label("Import (Replace)")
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
                Textarea::new(&self.prompt_json_io_input).aria_label("Prompt library JSON payload"),
            );

        v_flex()
            .w_full()
            .gap(px(12.))
            .child(settings_page_heading(
                "Prompt Library",
                "Reusable `/` slash-command templates with {{variable|default=...}} parameters and JSON sync.",
                p,
            ))
            .child(editor_card)
            .child(json_io_card)
            .child(list)
    }
}
