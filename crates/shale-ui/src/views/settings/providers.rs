//! Settings → Providers tab (provider presets, API keys, endpoints, and local discovery).

use gpui_kit::TestSupportExt as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::Input;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, IconName, Sizable as _, h_flex, v_flex,
};
use gpui_kit::{
    Context, FontWeight, InteractiveElement as _, IntoElement, ParentElement as _, SharedString,
    Styled as _, Window, div, prelude::*, px,
};
use shale_core::{AppCommand, NotificationLevel, ProviderKind, SecretKey};

use crate::state::{BUILTIN_PROVIDER_PRESETS, ShaleUiState, TOAST_PROGRESS_DURATION_MS};
use crate::theme::{ShalePalette, provider_dot, tabular_mono_features};
use crate::views::ShaleRootView;

use super::settings_page_heading;

impl ShaleRootView {
    pub(super) fn render_settings_providers(
        &self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let p = ShalePalette::from_app(cx);
        let mono = cx.theme().mono_font_family.clone();
        let vw: f32 = window.viewport_size().width.into();
        let single_col = vw < 1160.0;
        let providers = self.state.providers.clone();
        let discovered = self.state.discovered_runtimes.clone();
        let scanning = self.state.local_discovery_in_progress;

        // Local Runtime Auto-Discovery panel
        let mut discovery_card = v_flex()
            .id("local-runtime-discovery-card")
            .test_support()
            .aria_label("Local runtime discovery")
            .w_full()
            .p(px(14.))
            .gap(px(10.))
            .rounded(px(8.))
            .bg(p.surface)
            .border_1()
            .border_color(p.border)
            .child(
                h_flex()
                    .items_center()
                    .justify_between()
                    .gap(px(12.))
                    .flex_wrap()
                    .child(
                        v_flex()
                            .gap(px(2.))
                            .min_w_0()
                            .child(
                                h_flex()
                                    .gap(px(7.))
                                    .items_center()
                                    .child(Icon::new(IconName::Cpu).small().text_color(p.primary))
                                    .child(
                                        div()
                                            .text_size(px(13.))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(p.foreground)
                                            .child("Local Runtime Auto-Discovery"),
                                    ),
                            )
                            .child(
                                div()
                                    .text_size(px(12.))
                                    .text_color(p.muted_foreground)
                                    .child(
                                        "Probe localhost for Ollama, LM Studio, llama.cpp, vLLM, Jan, LocalAI, and MLX.",
                                    ),
                            ),
                    )
                    .child(
                        Button::new("discover-local-runtimes-btn")
                            .primary()
                            .small()
                            .icon(IconName::RefreshCw)
                            .label(if scanning {
                                "Scanning localhost..."
                            } else {
                                "Discover local models"
                            })
                            .disabled(scanning)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.trigger_local_runtime_discovery(cx);
                            })),
                    ),
            );

        if !discovered.is_empty() {
            let mut rt_list = v_flex().w_full().gap(px(6.));
            for (r_idx, rt) in discovered.into_iter().enumerate() {
                let preset_id = rt.preset_id.clone();
                let online = rt.online;
                let models_preview = if rt.models.is_empty() {
                    "No loaded models reported".to_owned()
                } else {
                    let shown: Vec<&str> = rt
                        .models
                        .iter()
                        .take(3)
                        .map(|m| m.display_name.as_str())
                        .collect();
                    let extra = rt.models.len().saturating_sub(3);
                    if extra > 0 {
                        format!("{} (+{extra} more)", shown.join(", "))
                    } else {
                        shown.join(", ")
                    }
                };
                rt_list =
                    rt_list.child(
                        h_flex()
                            .id(SharedString::from(format!("discovered-runtime-{r_idx}")))
                            .test_support()
                            .aria_label(format!("{} {}", rt.display_name, rt.base_url))
                            .px(px(10.))
                            .py(px(8.))
                            .rounded(px(6.))
                            .bg(p.muted)
                            .border_1()
                            .border_color(if online {
                                p.success.opacity(0.35)
                            } else {
                                p.border_subtle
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
                                            .child(
                                                div().w(px(6.)).h(px(6.)).rounded_full().bg(
                                                    if online { p.success } else { p.tertiary },
                                                ),
                                            )
                                            .child(
                                                div()
                                                    .text_size(px(12.5))
                                                    .font_weight(FontWeight::SEMIBOLD)
                                                    .text_color(p.foreground)
                                                    .child(rt.display_name.clone()),
                                            )
                                            .child(
                                                div()
                                                    .text_size(px(11.))
                                                    .font_family(mono.clone())
                                                    .text_color(p.tertiary)
                                                    .truncate()
                                                    .child(rt.base_url),
                                            ),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(11.))
                                            .font_family(mono.clone())
                                            .text_color(p.muted_foreground)
                                            .truncate()
                                            .child(models_preview),
                                    ),
                            )
                            .child(
                                Button::new(SharedString::from(format!(
                                    "discovered-runtime-install-{r_idx}"
                                )))
                                .outline()
                                .xsmall()
                                .label("Install")
                                .on_click(cx.listener(
                                    move |this, _, _, cx| {
                                        this.emit_command(AppCommand::InstallProviderPreset {
                                            preset_id: preset_id.clone(),
                                        });
                                        cx.notify();
                                    },
                                )),
                            ),
                    );
            }
            discovery_card = discovery_card.child(rt_list);
        }

        // Quick-add OpenAI-compatible presets (2x4 grid: Groq, DeepSeek, Together, Mistral, Perplexity, xAI, Cerebras, Fireworks)
        let preset_cols = if single_col { 2 } else { 4 };
        let mut preset_grid = v_flex().w_full().gap(px(8.));
        for chunk in BUILTIN_PROVIDER_PRESETS.chunks(preset_cols) {
            let mut row = h_flex().w_full().gap(px(8.)).items_stretch();
            for preset in chunk {
                let expected_acct = format!("provider:{}", preset.id);
                let is_installed =
                    self.state.providers.iter().any(|c| {
                        c.base_url == preset.base_url || c.keychain_account == expected_acct
                    });
                let preset_copy = *preset;
                row = row.child(
                    v_flex()
                        .id(SharedString::from(format!("provider-preset-{}", preset.id)))
                        .test_support()
                        .aria_label(format!("Quick-add {}", preset.name))
                        .cursor_pointer()
                        .flex_1()
                        .min_w(px(140.))
                        .px(px(11.))
                        .py(px(9.))
                        .gap(px(3.))
                        .rounded(px(8.))
                        .bg(if is_installed {
                            p.primary.opacity(0.12)
                        } else {
                            p.surface
                        })
                        .border_1()
                        .border_color(if is_installed { p.primary } else { p.border })
                        .hover(|s| s.bg(p.sidebar_hover).border_color(p.input_border))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.apply_provider_preset(preset_copy, window, cx);
                        }))
                        .child(
                            h_flex()
                                .items_center()
                                .justify_between()
                                .gap(px(4.))
                                .child(
                                    div()
                                        .text_size(px(12.5))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(if is_installed {
                                            p.primary
                                        } else {
                                            p.foreground
                                        })
                                        .truncate()
                                        .child(preset.name),
                                )
                                .child(
                                    div()
                                        .text_size(px(10.5))
                                        .font_weight(FontWeight::MEDIUM)
                                        .font_family(mono.clone())
                                        .text_color(if is_installed {
                                            p.primary
                                        } else {
                                            p.tertiary
                                        })
                                        .whitespace_nowrap()
                                        .flex_shrink_0()
                                        .child(if is_installed { "Added" } else { "+ Add" }),
                                ),
                        )
                        .child(
                            div()
                                .text_size(px(11.))
                                .text_color(p.muted_foreground)
                                .truncate()
                                .child(preset.tagline),
                        ),
                );
            }
            if chunk.len() < preset_cols {
                for _ in 0..(preset_cols - chunk.len()) {
                    row = row.child(div().flex_1());
                }
            }
            preset_grid = preset_grid.child(row);
        }

        let cols_per_row = if single_col { 1 } else { 2 };
        let mut rows = v_flex().w_full().gap(px(12.));
        for (chunk_ix, chunk) in providers.chunks(cols_per_row).enumerate() {
            let mut row = h_flex().w_full().gap(px(12.)).items_stretch();
            for (in_chunk, cfg) in chunk.iter().enumerate() {
                let card_idx = chunk_ix * cols_per_row + in_chunk;
                let kind = cfg.kind;
                let provider_id = cfg.id;
                let has_key = self.state.is_provider_configured(cfg);
                let is_active = if kind.is_local() {
                    self.state.is_local_provider_online(kind)
                } else {
                    has_key
                };
                let status_color = if is_active {
                    if !kind.is_local() && self.state.secret_store_volatile {
                        p.warning
                    } else {
                        p.success
                    }
                } else {
                    p.tertiary
                };
                let status_text = self.state.provider_status_badge(cfg);
                let keychain_account = cfg.keychain_account.clone();
                let keychain_account_del = cfg.keychain_account.clone();
                let key_input = self.provider_key_inputs.get(&provider_id).cloned();
                let url_input = self.provider_url_inputs.get(&provider_id).cloned();
                let cfg_clone = cfg.clone();
                let id_slug = if kind == ProviderKind::OpenAiCompatible {
                    format!("{}-{card_idx}", cfg.display_name)
                } else {
                    kind.display_name().to_owned()
                };
                let can_delete_provider = kind == ProviderKind::OpenAiCompatible;

                let card = v_flex()
                    .id(SharedString::from(format!("provider-card-{id_slug}")))
                    .test_support()
                    .aria_label(format!("Provider {}", cfg.display_name))
                    .flex_1()
                    .min_w_0()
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
                            .gap(px(8.))
                            .child(
                                h_flex()
                                    .gap(px(8.))
                                    .items_center()
                                    .min_w_0()
                                    .child(provider_dot(kind, cx))
                                    .child(
                                        div()
                                            .text_size(px(14.))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(p.foreground)
                                            .truncate()
                                            .child(cfg.display_name.clone()),
                                    ),
                            )
                            .child(
                                h_flex()
                                    .id(SharedString::from(format!("provider-status-{id_slug}")))
                                    .test_support()
                                    .aria_label(status_text.clone())
                                    .gap(px(5.))
                                    .items_center()
                                    .flex_shrink_0()
                                    .child(
                                        div().w(px(6.)).h(px(6.)).rounded_full().bg(status_color),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(11.))
                                            .font_weight(FontWeight::MEDIUM)
                                            .font_family(mono.clone())
                                            .font_features(tabular_mono_features())
                                            .text_color(status_color)
                                            .whitespace_nowrap()
                                            .child(status_text),
                                    ),
                            ),
                    )
                    .when(kind.requires_api_key(), |this| {
                        let key_storage_label = if self.state.secret_store_volatile {
                            "Session only (volatile memory)"
                        } else {
                            "Stored in OS Keychain"
                        };
                        this.child(
                            v_flex()
                                .gap(px(5.))
                                .child(
                                    h_flex()
                                        .justify_between()
                                        .child(
                                            div()
                                                .text_size(px(11.5))
                                                .text_color(p.muted_foreground)
                                                .child("API key"),
                                        )
                                        .child(
                                            div()
                                                .id(SharedString::from(format!(
                                                    "provider-storage-{id_slug}"
                                                )))
                                                .test_support()
                                                .aria_label(key_storage_label)
                                                .text_size(px(11.))
                                                .font_weight(FontWeight::MEDIUM)
                                                .text_color(if self.state.secret_store_volatile {
                                                    p.warning
                                                } else {
                                                    p.tertiary
                                                })
                                                .whitespace_nowrap()
                                                .child(key_storage_label),
                                        ),
                                )
                                .when_some(key_input.clone(), |el, input_state| {
                                    el.child(
                                        Input::new(&input_state)
                                            .id(SharedString::from(format!(
                                                "provider-key-{id_slug}"
                                            )))
                                            .small()
                                            .mask_toggle()
                                            .aria_label(format!("{} API key", cfg.display_name)),
                                    )
                                }),
                        )
                    })
                    .when(
                        kind.is_local() || kind == ProviderKind::OpenAiCompatible,
                        |this| {
                            this.child(
                                v_flex()
                                    .gap(px(5.))
                                    .child(
                                        div()
                                            .text_size(px(11.5))
                                            .text_color(p.muted_foreground)
                                            .child("Base URL"),
                                    )
                                    .when_some(url_input.clone(), |el, input_state| {
                                        el.child(
                                            Input::new(&input_state)
                                                .id(SharedString::from(format!(
                                                    "provider-url-{id_slug}"
                                                )))
                                                .small()
                                                .aria_label(format!(
                                                    "{} base URL",
                                                    cfg.display_name
                                                )),
                                        )
                                    }),
                            )
                        },
                    )
                    .child(
                        h_flex()
                            .items_center()
                            .justify_between()
                            .gap(px(6.))
                            .flex_wrap()
                            .child(
                                h_flex()
                                    .gap(px(5.))
                                    .items_center()
                                    .child(
                                        Button::new(SharedString::from(format!(
                                            "provider-refresh-{id_slug}"
                                        )))
                                        .outline()
                                        .xsmall()
                                        .icon(IconName::RefreshCw)
                                        .label("Models")
                                        .on_click(
                                            cx.listener(move |this, _, _, cx| {
                                                this.emit_command(AppCommand::RefreshModels {
                                                    provider_id: Some(provider_id),
                                                    provider: kind,
                                                });
                                                this.state.upsert_keyed_notification(
                                                    ShaleUiState::refresh_models_toast_key(
                                                        provider_id,
                                                    ),
                                                    NotificationLevel::Info,
                                                    "Refreshing models",
                                                    format!(
                                                        "Querying {} catalog",
                                                        cfg_clone.display_name
                                                    ),
                                                    Some(TOAST_PROGRESS_DURATION_MS),
                                                );
                                                this.ensure_toast_timer(cx);
                                                cx.notify();
                                            }),
                                        ),
                                    )
                                    .when(kind.requires_api_key() && has_key, |el| {
                                        let acct = keychain_account_del.clone();
                                        let slug = id_slug.clone();
                                        el.child(
                                            Button::new(SharedString::from(format!(
                                                "provider-delete-key-{slug}"
                                            )))
                                            .ghost()
                                            .danger()
                                            .xsmall()
                                            .label("Clear key")
                                            .accessibility_label(format!(
                                                "Delete API key for {}",
                                                cfg.display_name
                                            ))
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                this.state
                                                    .configured_provider_ids
                                                    .retain(|id| *id != provider_id);
                                                if kind != ProviderKind::OpenAiCompatible {
                                                    this.state
                                                        .configured_keys
                                                        .retain(|k| *k != kind);
                                                }
                                                this.state.sync_quick_ask_model();
                                                this.state.sync_default_arena_slots();
                                                this.emit_command(AppCommand::DeleteApiKey {
                                                    provider_id: Some(provider_id),
                                                    provider: kind,
                                                    account: acct.clone(),
                                                });
                                                cx.notify();
                                            })),
                                        )
                                    })
                                    .when(can_delete_provider, |el| {
                                        let slug = id_slug.clone();
                                        el.child(
                                            Button::new(SharedString::from(format!(
                                                "provider-delete-config-{slug}"
                                            )))
                                            .ghost()
                                            .danger()
                                            .xsmall()
                                            .label("Remove")
                                            .accessibility_label(format!(
                                                "Delete provider {}",
                                                cfg.display_name
                                            ))
                                            .on_click(cx.listener(move |this, _, window, cx| {
                                                this.state
                                                    .providers
                                                    .retain(|c| c.id != provider_id);
                                                this.sync_provider_url_widgets(window, cx);
                                                this.emit_command(
                                                    AppCommand::DeleteProviderConfig {
                                                        provider_id,
                                                    },
                                                );
                                                cx.notify();
                                            })),
                                        )
                                    }),
                            )
                            .child({
                                let cfg_for_save = cfg.clone();
                                Button::new(SharedString::from(format!("provider-save-{id_slug}")))
                                    .primary()
                                    .xsmall()
                                    .label("Save")
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        if let Some(input) = &key_input {
                                            let raw = input.read(cx).value().to_string();
                                            if !raw.trim().is_empty() {
                                                this.emit_command(AppCommand::SaveApiKey {
                                                    provider_id: Some(provider_id),
                                                    provider: kind,
                                                    account: keychain_account.clone(),
                                                    api_key: SecretKey::new(raw),
                                                });
                                                input.update(cx, |s, cx| {
                                                    s.set_value("", window, cx);
                                                });
                                                if !this
                                                    .state
                                                    .configured_provider_ids
                                                    .contains(&provider_id)
                                                {
                                                    this.state
                                                        .configured_provider_ids
                                                        .push(provider_id);
                                                }
                                                if !this.state.configured_keys.contains(&kind) {
                                                    this.state.configured_keys.push(kind);
                                                }
                                            }
                                        }
                                        if let Some(u_input) = &url_input {
                                            let new_url = u_input.read(cx).value().to_string();
                                            let mut updated = cfg_for_save.clone();
                                            updated.base_url = new_url.clone();
                                            if let Some(slot) = this
                                                .state
                                                .providers
                                                .iter_mut()
                                                .find(|c| c.id == provider_id)
                                            {
                                                slot.base_url = new_url;
                                            }
                                            this.emit_command(AppCommand::SaveProviderConfig {
                                                config: updated,
                                            });
                                        }
                                        this.state.sync_quick_ask_model();
                                        this.state.sync_default_arena_slots();
                                        this.state.push_notification(
                                            NotificationLevel::Success,
                                            "Saved",
                                            format!(
                                                "Updated {} settings",
                                                cfg_for_save.display_name
                                            ),
                                        );
                                        cx.notify();
                                    }))
                            }),
                    );
                row = row.child(card);
            }
            if !single_col && chunk.len() == 1 {
                row = row.child(div().flex_1());
            }
            rows = rows.child(row);
        }

        v_flex()
            .w_full()
            .gap(px(16.))
            .child(settings_page_heading(
                "Providers",
                "API keys live exclusively in your OS keychain and are never stored in the database.",
                p,
            ))
            .child(discovery_card)
            .child(
                v_flex()
                    .w_full()
                    .gap(px(8.))
                    .child(
                        div()
                            .text_size(px(11.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(p.tertiary)
                            .child("ONE-CLICK PROVIDER PRESETS (INSTALL MULTIPLE INSTANCES)"),
                    )
                    .child(preset_grid),
            )
            .child(rows)
    }
}
