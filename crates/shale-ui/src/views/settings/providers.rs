//! Settings tab for providers.

use gpui_kit::TestSupportExt as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Input, InputState};
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, IconName, Sizable as _, h_flex, v_flex,
};
use gpui_kit::{
    Context, Entity, FontWeight, InteractiveElement as _, IntoElement, ParentElement as _,
    SharedString, Styled as _, Window, canvas, div, prelude::*, px,
};
use shale_core::{
    AppCommand, ModelHost, NotificationLevel, ProviderConfig, ProviderKind, ProviderPrice,
    ReplyPricing, SecretKey,
};

use crate::state::{
    BUILTIN_PROVIDER_PRESETS, DeleteTarget, ShaleUiState, TOAST_PROGRESS_DURATION_MS,
};
use crate::theme::{ShaleFocusRingExt as _, ShalePalette, provider_dot, tabular_mono_features};
use crate::views::a11y::{AccessRole, AccessibleElementExt as _};
use crate::views::{MIN_POINTER_TARGET, ShaleRootView, keyed_focus_handle};

use super::{secret_storage_text, secret_visibility_toggle};

/// Says how replies of a provider card are priced. A single paid model on it can differ.
fn provider_cost_text(card: &ProviderConfig, prices: &[ProviderPrice]) -> &'static str {
    match card.reply_pricing("", prices) {
        Some(_) if prices.iter().any(|price| price.applies_to(card)) => {
            "Your price. It applies to new replies of every model on this server."
        }
        Some(ReplyPricing::Rates(_)) => "Free: runs on your own hardware.",
        Some(ReplyPricing::Unknown) => {
            "Cost unknown: this server may forward to a paid service. Set a price, or 0 if it is free."
        }
        None => "Priced by model name. Set a price to replace that.",
    }
}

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
        let providers = &self.state.providers;
        let discovered = &self.state.discovered_runtimes;
        let scanning = self.state.local_discovery_in_progress;

        // Local Runtime Auto-Discovery panel
        let mut discovery_card = v_flex()
            .id("local-runtime-discovery-card")
            .role(AccessRole::Group)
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
                                            .child("Local runtime auto-discovery"),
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
                                "Scanning localhost…"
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
            for (r_idx, rt) in discovered.iter().enumerate() {
                let preset_id = rt.preset_id.clone();
                let display_name: SharedString = rt.display_name.as_str().into();
                let base_url: SharedString = rt.base_url.as_str().into();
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
                            .role(AccessRole::Group)
                            .test_support()
                            .aria_label(display_name.clone())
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
                                                    .child(display_name),
                                            )
                                            .child(
                                                div()
                                                    .id(SharedString::from(format!(
                                                        "discovered-runtime-url-{r_idx}"
                                                    )))
                                                    .a11y_static_text(base_url.clone())
                                                    .text_size(px(11.))
                                                    .font_family(mono.clone())
                                                    .text_color(p.tertiary)
                                                    .truncate()
                                                    .child(base_url),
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
                                .label("Add")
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
                let card_focus = keyed_focus_handle(
                    SharedString::from(format!("focus-provider-preset-{}", preset.id)),
                    window,
                    cx,
                );
                row = row.child(
                    v_flex()
                        .id(SharedString::from(format!("provider-preset-{}", preset.id)))
                        .role(AccessRole::Button)
                        .when(is_installed, |this| this.aria_description("Already added"))
                        .test_support()
                        .aria_label(format!("Quick-add {}", preset.name))
                        .track_focus(&card_focus)
                        .tab_index(0)
                        .tab_stop(true)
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
                        .shale_focus_ring(p)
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
                let key_is_session_only = self.state.is_provider_key_session_only(cfg);
                let is_active = if kind.is_local() {
                    self.state.is_local_card_online(cfg)
                } else {
                    has_key
                };
                let status_color = if is_active {
                    if !kind.is_local() && key_is_session_only {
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
                let price_inputs = cfg
                    .accepts_user_price()
                    .then(|| self.provider_price_inputs.get(&provider_id).cloned())
                    .flatten();
                let cost_text = provider_cost_text(cfg, &self.state.provider_prices);
                let cfg_clone = cfg.clone();
                // An import can add a second provider of a built-in kind. Its ids must differ from
                // those of the first one, because GPUI keeps the pressed state of a button per id
                // and a shared one swallows the clicks on the later card.
                let is_additional_card = kind == ProviderKind::OpenAiCompatible
                    || providers[..card_idx].iter().any(|other| other.kind == kind);
                let id_slug = if is_additional_card {
                    format!("{}-{card_idx}", cfg.display_name)
                } else {
                    kind.display_name().to_owned()
                };
                let reveal_pending = self.pending_provider_reveal == Some(provider_id);
                let reveal_view = cx.weak_entity();
                let uses_default_key_slot = ShaleUiState::uses_default_key_slot(cfg);
                // Shown whenever it is not the known address of the provider, so that the user
                // can see where a key typed into this card will be sent.
                let shows_base_url = kind.is_local() || cfg.base_url != kind.default_base_url();

                let card = v_flex()
                    .id(SharedString::from(format!("provider-card-{id_slug}")))
                    .role(AccessRole::Group)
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
                    .when(reveal_pending, |this| {
                        // The card's position is only known during layout, so measure it there and
                        // scroll once the frame, and with it the scroll area's size, is settled.
                        this.relative().child(
                            canvas(
                                move |bounds, window, cx| {
                                    window.defer(cx, move |_, cx| {
                                        let _ = reveal_view.update(cx, |this, cx| {
                                            this.finish_provider_reveal(bounds, cx);
                                        });
                                    });
                                },
                                |_, (), _, _| {},
                            )
                            .absolute()
                            .inset_0(),
                        )
                    })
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
                                    .a11y_static_text(status_text.clone())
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
                        let key_storage_label = self.state.provider_key_storage_label(cfg);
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
                                                .a11y_static_text(key_storage_label)
                                                .text_size(px(11.))
                                                .font_weight(FontWeight::MEDIUM)
                                                .text_color(if key_is_session_only {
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
                                            .min_h(MIN_POINTER_TARGET)
                                            .suffix(secret_visibility_toggle(&input_state, cx))
                                            .aria_label(format!("{} API key", cfg.display_name)),
                                    )
                                }),
                        )
                    })
                    .when(
                        shows_base_url || kind == ProviderKind::OpenAiCompatible,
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
                    .when_some(price_inputs, |this, [input, output]| {
                        let price_input = |state: &Entity<InputState>, side: &str| {
                            div().flex_1().min_w_0().child(
                                Input::new(state)
                                    .id(SharedString::from(format!(
                                        "provider-price-{side}-{id_slug}"
                                    )))
                                    .small()
                                    .aria_label(format!(
                                        "{} {side} price in USD per million tokens",
                                        cfg.display_name
                                    )),
                            )
                        };
                        this.child(
                            v_flex()
                                .gap(px(5.))
                                .child(
                                    div()
                                        .text_size(px(11.5))
                                        .text_color(p.muted_foreground)
                                        .child("Price per 1M tokens (USD): input, output"),
                                )
                                .child(
                                    h_flex()
                                        .gap(px(6.))
                                        .child(price_input(&input, "input"))
                                        .child(price_input(&output, "output")),
                                )
                                .child(
                                    div()
                                        .id(SharedString::from(format!("provider-cost-{id_slug}")))
                                        .test_support()
                                        .a11y_static_text(cost_text)
                                        .text_size(px(11.))
                                        .text_color(p.tertiary)
                                        .child(cost_text),
                                ),
                        )
                    })
                    // The hosted service decides both by itself.
                    .when(
                        ModelHost::of(kind, &cfg.base_url, "") == ModelHost::Ollama,
                        |this| {
                            this.child(self.render_ollama_runtime_settings(
                                provider_id,
                                &id_slug,
                                cx,
                            ))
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
                                        let name = cfg.display_name.clone();
                                        el.child(
                                            Button::new(SharedString::from(format!(
                                                "provider-delete-key-{slug}"
                                            )))
                                            .ghost()
                                            .danger()
                                            .xsmall()
                                            .label("Remove API key")
                                            .accessibility_label(format!(
                                                "Remove API key for {}",
                                                cfg.display_name
                                            ))
                                            .tooltip(format!(
                                                "Remove API key for {}",
                                                cfg.display_name
                                            ))
                                            .on_click(cx.listener(move |this, _, window, cx| {
                                                this.request_delete(
                                                    DeleteTarget::ApiKey {
                                                        provider_id,
                                                        provider: kind,
                                                        account: acct.clone(),
                                                    },
                                                    name.clone(),
                                                    window,
                                                    cx,
                                                );
                                            })),
                                        )
                                    })
                                    .when(is_additional_card, |el| {
                                        let slug = id_slug.clone();
                                        let name = cfg.display_name.clone();
                                        el.child(
                                            Button::new(SharedString::from(format!(
                                                "provider-delete-config-{slug}"
                                            )))
                                            .ghost()
                                            .danger()
                                            .xsmall()
                                            .label("Delete provider")
                                            .accessibility_label(format!(
                                                "Delete provider {}",
                                                cfg.display_name
                                            ))
                                            .tooltip(format!(
                                                "Delete provider {}",
                                                cfg.display_name
                                            ))
                                            .on_click(cx.listener(move |this, _, window, cx| {
                                                this.request_delete(
                                                    DeleteTarget::ProviderConfig { provider_id },
                                                    name.clone(),
                                                    window,
                                                    cx,
                                                );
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
                                                if uses_default_key_slot
                                                    && !this.state.configured_keys.contains(&kind)
                                                {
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
                                            this.state.invalidate_model_picker_catalog();
                                            this.save_provider_price(
                                                &cfg_for_save,
                                                &updated.base_url,
                                                cx,
                                            );
                                            this.emit_command(AppCommand::SaveProviderConfig {
                                                config: updated,
                                            });
                                        }
                                        this.state.sync_active_model();
                                        this.state.sync_default_arena_slots();
                                        // The engine reports success once the
                                        // settings and key are really stored.
                                        cx.notify();
                                    }))
                            }),
                    );
                let card = if self.shows_local_models(cfg) {
                    card.child(self.render_local_models(cfg, &id_slug, window, cx))
                } else {
                    card
                };
                row = row.child(card);
            }
            if !single_col && chunk.len() == 1 {
                row = row.child(div().flex_1());
            }
            rows = rows.child(row);
        }

        let providers_subtitle = self.state.providers_settings_subtitle();
        v_flex()
            .w_full()
            .gap(px(16.))
            .child(
                v_flex()
                    .gap(px(4.))
                    .child(
                        div()
                            .text_size(px(18.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(p.foreground)
                            .child("Providers"),
                    )
                    .child(secret_storage_text(
                        "settings-providers-subtitle",
                        providers_subtitle,
                        px(12.5),
                        p.muted_foreground,
                        self.state.secret_store_volatile,
                        p,
                    )),
            )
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
                            .child("ADD A PROVIDER"),
                    )
                    .child(preset_grid),
            )
            .child(rows)
    }
}
