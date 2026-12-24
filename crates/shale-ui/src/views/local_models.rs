//! Model management section on the Ollama and LM Studio cards in Settings → Providers.

use gpui_kit::base::Progress;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Input, InputState};
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, IconName, Sizable as _, h_flex, v_flex,
};
use gpui_kit::{
    AnyElement, Context, FontWeight, InteractiveElement as _, IntoElement, ParentElement as _,
    SharedString, Styled as _, TestSupportExt as _, Window, div, prelude::*, px, relative,
};
use shale_core::{AppCommand, InstalledLocalModel, ProviderConfig, ProviderKind};

use crate::local_models::{
    LocalModelDownload, LocalModelsPanel, delete_question, download_note, download_status,
    installed_model_detail,
};
use crate::theme::ShalePalette;
use crate::views::ShaleRootView;

impl ShaleRootView {
    /// Renders the section. It asks the server for nothing until the user opens it.
    pub(crate) fn render_local_models(
        &self,
        config: &ProviderConfig,
        id_slug: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let p = ShalePalette::from_app(cx);
        let provider_id = config.id;
        let closed = LocalModelsPanel::default();
        let panel = self.state.local_models.get(&provider_id).unwrap_or(&closed);
        let is_open = panel.is_open_for(config);
        let config_for_toggle = config.clone();

        let mut section = v_flex()
            .id(SharedString::from(format!("local-models-{id_slug}")))
            .test_support()
            .aria_label(format!("{} model management", config.display_name))
            .w_full()
            .min_w_0()
            .gap(px(8.))
            .pt(px(10.))
            .border_t_1()
            .border_color(p.border_subtle)
            .child(
                h_flex()
                    .items_center()
                    .justify_between()
                    .gap(px(8.))
                    .child(
                        div()
                            .text_size(px(11.5))
                            .text_color(p.muted_foreground)
                            .child("Models on this server"),
                    )
                    .child(
                        Button::new(SharedString::from(format!("local-models-toggle-{id_slug}")))
                            .outline()
                            .xsmall()
                            .label(if is_open { "Close" } else { "Manage models" })
                            .on_click(cx.listener(move |this, _, _, cx| {
                                let panel = this.state.local_models.entry(provider_id).or_default();
                                if is_open {
                                    panel.close();
                                } else {
                                    panel.open_for(&config_for_toggle);
                                    this.emit_command(AppCommand::ListLocalModels { provider_id });
                                }
                                cx.notify();
                            })),
                    ),
            );

        // A download stays visible when the section is closed, so it can always be stopped.
        if let Some(download) = &panel.download {
            section = section.child(render_download(download, config, id_slug, p, cx));
        }
        if let Some((model, error)) = &panel.failed_download {
            section = section.child(notice(
                format!("local-models-failed-{id_slug}"),
                format!("{model} was not downloaded. {error}"),
                p.danger,
            ));
        }
        if !is_open {
            return section.into_any_element();
        }

        section = match (&panel.installed, &panel.list_error) {
            (Some(models), _) if models.is_empty() => section.child(notice(
                format!("local-models-empty-{id_slug}"),
                "No models are installed yet. Download one below.".to_owned(),
                p.muted_foreground,
            )),
            (Some(models), _) => section.child(render_installed(models, config, id_slug, p, cx)),
            (None, Some(error)) => section
                .child(notice(
                    format!("local-models-error-{id_slug}"),
                    error.clone(),
                    p.danger,
                ))
                .child(
                    h_flex().child(
                        Button::new(SharedString::from(format!("local-models-retry-{id_slug}")))
                            .outline()
                            .xsmall()
                            .label("Try again")
                            .on_click(cx.listener(move |this, _, _, _| {
                                this.emit_command(AppCommand::ListLocalModels { provider_id });
                            })),
                    ),
                ),
            (None, None) => section.child(notice(
                format!("local-models-loading-{id_slug}"),
                "Asking the server...".to_owned(),
                p.muted_foreground,
            )),
        };

        if let Some(model) = panel.delete_candidate() {
            section = section.child(render_delete_question(model, config, id_slug, p, cx));
        }

        let placeholder = if config.kind == ProviderKind::LmStudio {
            "ibm/granite-4-micro or a Hugging Face link"
        } else {
            "llama3.2 or qwen3:8b"
        };
        let name_input = window.use_keyed_state(
            SharedString::from(format!("local-models-name-state-{provider_id}")),
            cx,
            |window, cx| InputState::new(window, cx).placeholder(placeholder),
        );
        let can_download =
            panel.download.is_none() && !name_input.read(cx).value().trim().is_empty();
        section
            .child(
                h_flex()
                    .w_full()
                    .items_center()
                    .gap(px(6.))
                    .child(
                        div().flex_1().min_w_0().child(
                            Input::new(&name_input)
                                .id(SharedString::from(format!("local-models-name-{id_slug}")))
                                .small()
                                .aria_label(format!(
                                    "Model to download to {}",
                                    config.display_name
                                )),
                        ),
                    )
                    .child(
                        Button::new(SharedString::from(format!(
                            "local-models-download-{id_slug}"
                        )))
                        .primary()
                        .xsmall()
                        .label("Download")
                        .disabled(!can_download)
                        .on_click(cx.listener(move |this, _, _, cx| {
                            let model = name_input.read(cx).value().trim().to_owned();
                            if !model.is_empty() {
                                this.emit_command(AppCommand::PullLocalModel {
                                    provider_id,
                                    model,
                                });
                            }
                        })),
                    ),
            )
            .child(notice(
                format!("local-models-note-{id_slug}"),
                download_note(config.kind).to_owned(),
                p.tertiary,
            ))
            .into_any_element()
    }
}

fn notice(id: String, text: String, color: gpui_kit::Hsla) -> impl IntoElement {
    div()
        .id(SharedString::from(id))
        .test_support()
        .aria_label(text.clone())
        .w_full()
        .min_w_0()
        .text_size(px(11.5))
        .text_color(color)
        .child(text)
}

fn render_download(
    download: &LocalModelDownload,
    config: &ProviderConfig,
    id_slug: &str,
    p: ShalePalette,
    cx: &mut Context<ShaleRootView>,
) -> impl IntoElement {
    let provider_id = config.id;
    let percent = download.progress.percent();
    // LM Studio offers no way to stop a download, so the button must not promise it.
    let (stop, stop_label) = if config.kind == ProviderKind::LmStudio {
        (
            "Stop showing",
            format!(
                "Stop showing the download of {}. LM Studio goes on with it.",
                download.model
            ),
        )
    } else {
        ("Stop", format!("Stop downloading {}", download.model))
    };
    v_flex()
        .w_full()
        .min_w_0()
        .gap(px(5.))
        .child(
            h_flex()
                .items_center()
                .justify_between()
                .gap(px(8.))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .text_size(px(12.))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(p.foreground)
                        .child(download.model.clone()),
                )
                .child(
                    Button::new(SharedString::from(format!("local-models-stop-{id_slug}")))
                        .outline()
                        .xsmall()
                        .label(stop)
                        .accessibility_label(stop_label)
                        .on_click(cx.listener(move |this, _, _, _| {
                            this.emit_command(AppCommand::StopLocalModelPull { provider_id });
                        })),
                ),
        )
        .child(
            // The themed progress bar animates every change, which would redraw the window at
            // full frame rate for the whole download. This one is drawn once per event.
            Progress::new(SharedString::from(format!(
                "local-models-progress-{id_slug}"
            )))
            .value(percent.unwrap_or(0.0))
            .indeterminate(percent.is_none())
            .accessibility_label(format!("Download of {}", download.model))
            .w_full()
            .h(px(4.))
            .rounded_full()
            .overflow_hidden()
            .bg(p.muted)
            .child(
                div()
                    .h_full()
                    .w(relative(percent.unwrap_or(0.0) / 100.0))
                    .bg(p.primary),
            ),
        )
        .child(notice(
            format!("local-models-status-{id_slug}"),
            download_status(&download.progress),
            p.muted_foreground,
        ))
}

fn render_installed(
    models: &[InstalledLocalModel],
    config: &ProviderConfig,
    id_slug: &str,
    p: ShalePalette,
    cx: &mut Context<ShaleRootView>,
) -> impl IntoElement {
    let provider_id = config.id;
    let mono = cx.theme().mono_font_family.clone();
    // Only Ollama lets other apps delete its models.
    let can_delete = config.kind == ProviderKind::Ollama;
    let mut list = v_flex()
        .id(SharedString::from(format!("local-models-list-{id_slug}")))
        .test_support()
        .w_full()
        .max_h(px(240.))
        .overflow_y_scroll()
        .gap(px(2.));
    for (index, model) in models.iter().enumerate() {
        let detail = installed_model_detail(model);
        let name = model.name.clone();
        list = list.child(
            h_flex()
                .id(SharedString::from(format!(
                    "local-models-row-{id_slug}-{index}"
                )))
                .test_support()
                .aria_label(format!("{name}, {detail}"))
                .w_full()
                .flex_shrink_0()
                .items_center()
                .gap(px(8.))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .text_size(px(11.5))
                        .font_family(mono.clone())
                        .text_color(p.foreground)
                        .child(name.clone()),
                )
                .child(
                    div()
                        .flex_shrink_0()
                        .text_size(px(11.))
                        .text_color(if model.in_use == Some(true) {
                            p.success
                        } else {
                            p.tertiary
                        })
                        .child(detail),
                )
                .when(can_delete, |row| {
                    row.child(
                        Button::new(SharedString::from(format!(
                            "local-models-delete-{id_slug}-{index}"
                        )))
                        .ghost()
                        .danger()
                        .xsmall()
                        .icon(IconName::Delete)
                        .accessibility_label(format!("Delete model {name}"))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.state
                                .local_models
                                .entry(provider_id)
                                .or_default()
                                .ask_to_delete(&name);
                            // The question should say whether the model is in use right now.
                            this.emit_command(AppCommand::ListLocalModels { provider_id });
                            cx.notify();
                        })),
                    )
                }),
        );
    }
    list
}

fn render_delete_question(
    model: &InstalledLocalModel,
    config: &ProviderConfig,
    id_slug: &str,
    p: ShalePalette,
    cx: &mut Context<ShaleRootView>,
) -> impl IntoElement {
    let provider_id = config.id;
    let name = model.name.clone();
    v_flex()
        .w_full()
        .min_w_0()
        .p(px(10.))
        .gap(px(8.))
        .rounded(px(6.))
        .border_1()
        .border_color(p.danger)
        .child(notice(
            format!("local-models-question-{id_slug}"),
            delete_question(model),
            p.foreground,
        ))
        .child(
            h_flex()
                .justify_end()
                .gap(px(6.))
                .child(
                    Button::new(SharedString::from(format!("local-models-keep-{id_slug}")))
                        .outline()
                        .xsmall()
                        .label("Keep")
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.state
                                .local_models
                                .entry(provider_id)
                                .or_default()
                                .cancel_delete();
                            cx.notify();
                        })),
                )
                .child(
                    Button::new(SharedString::from(format!(
                        "local-models-confirm-{id_slug}"
                    )))
                    .danger()
                    .xsmall()
                    .label("Delete")
                    .accessibility_label(format!("Delete model {name} now"))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.state
                            .local_models
                            .entry(provider_id)
                            .or_default()
                            .cancel_delete();
                        this.emit_command(AppCommand::DeleteLocalModel {
                            provider_id,
                            model: name.clone(),
                        });
                        cx.notify();
                    })),
                ),
        )
}
