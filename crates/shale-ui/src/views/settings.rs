//! Settings workspace view with left sub-nav, Providers, MCP, Appearance/Zed import, and Usage & Cost.

use gpui_kit::TestSupportExt as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Input, Textarea};
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::switch::Switch;
use gpui_kit::component::tag::Tag;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, IconName, Selectable as _, Sizable as _, h_flex,
    v_flex,
};
use gpui_kit::{
    Context, FontWeight, InteractiveElement as _, IntoElement, ParentElement as _, SharedString,
    Styled as _, Window, div, prelude::*, px, relative, rgb,
};
use shale_core::{
    AppCommand, ExportFormat, McpServerStatus, McpTransport, NotificationLevel, ProviderKind,
    SecretKey,
};

use crate::state::SettingsTab;
use crate::theme::{
    ShalePalette, apply_shale_theme, apply_zed_theme_json, format_number, format_usd, kbd_chip,
    platform_shortcut, provider_dot, provider_dot_color,
};
use crate::views::ShaleRootView;

impl ShaleRootView {
    pub(crate) fn render_settings(
        &self,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let p = ShalePalette::from_app(cx);
        let active_tab = self.state.settings_tab;

        let mut nav = v_flex()
            .w(px(196.))
            .h_full()
            .flex_shrink_0()
            .bg(p.surface)
            .border_r_1()
            .border_color(p.border)
            .p(px(10.))
            .gap(px(2.))
            .child(
                div()
                    .px(px(10.))
                    .pt(px(6.))
                    .pb(px(10.))
                    .text_size(px(11.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(p.tertiary)
                    .child("SETTINGS"),
            );

        for &tab in SettingsTab::ALL {
            let selected = tab == active_tab;
            let icon = match tab {
                SettingsTab::General => IconName::Settings2,
                SettingsTab::Providers => IconName::Globe,
                SettingsTab::Mcp => IconName::SquareTerminal,
                SettingsTab::Appearance => IconName::Palette,
                SettingsTab::Presets => IconName::Bot,
                SettingsTab::Keybindings => IconName::Menu,
                SettingsTab::UsageCost => IconName::LayoutDashboard,
                SettingsTab::Data => IconName::Inbox,
            };
            nav = nav.child(
                div()
                    .id(SharedString::from(format!("settings-nav-{}", tab.label())))
                    .test_support()
                    .aria_label(tab.label())
                    .relative()
                    .cursor_pointer()
                    .h(px(30.))
                    .px(px(10.))
                    .rounded(px(6.))
                    .when(selected, |this| {
                        this.bg(p.elevated)
                            .text_color(p.foreground)
                            .font_weight(FontWeight::MEDIUM)
                    })
                    .when(!selected, |this| {
                        this.text_color(p.muted_foreground)
                            .hover(|s| s.bg(p.sidebar_hover).text_color(p.foreground))
                    })
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.state.settings_tab = tab;
                        cx.notify();
                    }))
                    .when(selected, |this| {
                        this.child(
                            div()
                                .absolute()
                                .left_0()
                                .top(px(7.))
                                .w(px(2.))
                                .h(px(16.))
                                .rounded_full()
                                .bg(p.primary),
                        )
                    })
                    .child(Icon::new(icon).xsmall().text_color(if selected {
                        p.primary
                    } else {
                        p.muted_foreground
                    }))
                    .child(div().text_size(px(13.)).child(tab.label())),
            );
        }

        let body = match active_tab {
            SettingsTab::General => self.render_settings_general(cx).into_any_element(),
            SettingsTab::Providers => self.render_settings_providers(cx).into_any_element(),
            SettingsTab::Mcp => self.render_settings_mcp(cx).into_any_element(),
            SettingsTab::Appearance => self.render_settings_appearance(cx).into_any_element(),
            SettingsTab::Presets => self.render_settings_presets(cx).into_any_element(),
            SettingsTab::Keybindings => self.render_settings_keybindings(cx).into_any_element(),
            SettingsTab::UsageCost => self.render_settings_usage_cost(cx).into_any_element(),
            SettingsTab::Data => self.render_settings_data(cx).into_any_element(),
        };

        div()
            .id("shale-settings-view")
            .test_support()
            .aria_label("Settings workspace")
            .flex()
            .flex_row()
            .items_stretch()
            .flex_1()
            .h_full()
            .min_h_0()
            .min_w_0()
            .bg(p.background)
            .child(nav)
            .child(
                div().flex_1().min_h_0().h_full().overflow_hidden().child(
                    v_flex()
                        .id("settings-content-scroll")
                        .size_full()
                        .overflow_y_scrollbar()
                        .px(px(32.))
                        .py(px(24.))
                        .child(div().w_full().max_w(px(860.)).child(body)),
                ),
            )
    }

    fn render_settings_providers(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let p = ShalePalette::from_app(cx);
        let mono = cx.theme().mono_font_family.clone();
        let providers = self.state.providers.clone();
        let configured = self.state.configured_keys.clone();

        let mut rows = v_flex().w_full().gap(px(12.));
        for pair in providers.chunks(2) {
            let mut row = h_flex().w_full().gap(px(12.)).items_stretch();
            for cfg in pair {
                let kind = cfg.kind;
                let has_key = configured.contains(&kind) || kind.is_local();
                let model_count = self
                    .state
                    .models
                    .iter()
                    .filter(|m| m.provider_kind == kind)
                    .count();
                let status_color = if has_key { p.success } else { p.tertiary };
                let status_text = if kind.is_local() {
                    format!("Local · {model_count} models")
                } else if has_key {
                    format!("Keychain · {model_count} models")
                } else {
                    "Not configured".into()
                };
                let keychain_account = cfg.keychain_account.clone();
                let key_input = self.provider_key_inputs.get(&kind).cloned();
                let url_input = self.provider_url_inputs.get(&kind).cloned();
                let cfg_clone = cfg.clone();

                let card = v_flex()
                    .id(SharedString::from(format!(
                        "provider-card-{}",
                        kind.display_name()
                    )))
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
                            .child(
                                h_flex()
                                    .gap(px(8.))
                                    .items_center()
                                    .child(provider_dot(kind, cx))
                                    .child(
                                        div()
                                            .text_size(px(14.))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(p.foreground)
                                            .child(cfg.display_name.clone()),
                                    ),
                            )
                            .child(
                                h_flex()
                                    .gap(px(5.))
                                    .items_center()
                                    .child(
                                        div().w(px(6.)).h(px(6.)).rounded_full().bg(status_color),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(11.))
                                            .font_family(mono.clone())
                                            .text_color(if has_key {
                                                p.success
                                            } else {
                                                p.tertiary
                                            })
                                            .child(status_text),
                                    ),
                            ),
                    )
                    .when(kind.requires_api_key(), |this| {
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
                                                .text_size(px(10.5))
                                                .text_color(p.tertiary)
                                                .child("Stored in OS Keychain"),
                                        ),
                                )
                                .when_some(key_input.clone(), |el, input_state| {
                                    el.child(
                                        Input::new(&input_state)
                                            .id(SharedString::from(format!(
                                                "provider-key-{}",
                                                kind.display_name()
                                            )))
                                            .small()
                                            .mask_toggle()
                                            .aria_label(format!("{} API key", kind.display_name())),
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
                                                    "provider-url-{}",
                                                    kind.display_name()
                                                )))
                                                .small()
                                                .aria_label(format!(
                                                    "{} base URL",
                                                    kind.display_name()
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
                            .gap(px(8.))
                            .child(
                                Button::new(SharedString::from(format!(
                                    "provider-refresh-{}",
                                    kind.display_name()
                                )))
                                .outline()
                                .xsmall()
                                .icon(IconName::RefreshCw)
                                .label("Models")
                                .on_click(cx.listener(
                                    move |this, _, _, cx| {
                                        this.emit_command(AppCommand::RefreshModels {
                                            provider: kind,
                                        });
                                        this.state.push_notification(
                                            NotificationLevel::Info,
                                            "Refreshing models",
                                            format!("Querying {} catalog", kind.display_name()),
                                        );
                                        cx.notify();
                                    },
                                )),
                            )
                            .child(
                                Button::new(SharedString::from(format!(
                                    "provider-save-{}",
                                    kind.display_name()
                                )))
                                .primary()
                                .xsmall()
                                .label("Save")
                                .on_click(cx.listener(
                                    move |this, _, window, cx| {
                                        if let Some(input) = &key_input {
                                            let raw = input.read(cx).value().to_string();
                                            if !raw.trim().is_empty() {
                                                this.emit_command(AppCommand::SaveApiKey {
                                                    provider: kind,
                                                    account: keychain_account.clone(),
                                                    api_key: SecretKey::new(raw),
                                                });
                                                input.update(cx, |s, cx| {
                                                    s.set_value("", window, cx);
                                                });
                                                if !this.state.configured_keys.contains(&kind) {
                                                    this.state.configured_keys.push(kind);
                                                }
                                            }
                                        }
                                        if let Some(u_input) = &url_input {
                                            let mut updated = cfg_clone.clone();
                                            updated.base_url = u_input.read(cx).value().to_string();
                                            this.emit_command(AppCommand::SaveProviderConfig {
                                                config: updated,
                                            });
                                        }
                                        this.state.push_notification(
                                            NotificationLevel::Success,
                                            "Saved",
                                            format!("Updated {} settings", kind.display_name()),
                                        );
                                        cx.notify();
                                    },
                                )),
                            ),
                    );
                row = row.child(card);
            }
            if pair.len() == 1 {
                row = row.child(div().flex_1());
            }
            rows = rows.child(row);
        }

        v_flex()
            .w_full()
            .gap(px(16.))
            .child(settings_page_heading(
                "Providers",
                "API keys live exclusively in your OS keychain and are never persisted in SQLite.",
                p,
            ))
            .child(rows)
    }

    fn render_settings_mcp(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let p = ShalePalette::from_app(cx);
        let mono = cx.theme().mono_font_family.clone();

        let mut list = v_flex()
            .w_full()
            .rounded(px(8.))
            .border_1()
            .border_color(p.border)
            .bg(p.surface)
            .overflow_hidden();

        for (idx, (cfg, status)) in self.state.mcp_servers.iter().enumerate() {
            let dot_color = match status {
                McpServerStatus::Connected { .. } => p.success,
                McpServerStatus::Connecting => p.warning,
                McpServerStatus::Error(_) => p.danger,
                McpServerStatus::Disconnected => p.tertiary,
            };
            let (transport_tag, endpoint) = match &cfg.transport {
                McpTransport::Stdio { command, args, .. } => {
                    ("stdio", format!("{command} {}", args.join(" ")))
                }
                McpTransport::Http { url, .. } => ("http", url.clone()),
            };
            let tool_count = match status {
                McpServerStatus::Connected { tool_count } => format!("{tool_count} tools"),
                McpServerStatus::Connecting => "connecting".into(),
                McpServerStatus::Error(err) => err.clone(),
                McpServerStatus::Disconnected => "disconnected".into(),
            };
            let server_id = cfg.id.clone();
            let enabled = cfg.enabled;

            list = list.child(
                h_flex()
                    .h(px(48.))
                    .px(px(14.))
                    .when(idx > 0, |this| {
                        this.border_t_1().border_color(p.border_subtle)
                    })
                    .items_center()
                    .justify_between()
                    .gap(px(12.))
                    .child(
                        h_flex()
                            .gap(px(10.))
                            .items_center()
                            .min_w_0()
                            .flex_1()
                            .child(div().w(px(7.)).h(px(7.)).rounded_full().bg(dot_color))
                            .child(
                                div()
                                    .text_size(px(13.))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(p.foreground)
                                    .child(cfg.name.clone()),
                            )
                            .child(
                                Tag::custom(p.elevated, p.muted_foreground, p.border)
                                    .outline()
                                    .small()
                                    .child(
                                        div()
                                            .font_family(mono.clone())
                                            .text_size(px(10.5))
                                            .child(transport_tag),
                                    ),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .truncate()
                                    .text_size(px(11.5))
                                    .font_family(mono.clone())
                                    .text_color(p.muted_foreground)
                                    .child(endpoint),
                            ),
                    )
                    .child(
                        h_flex()
                            .gap(px(12.))
                            .items_center()
                            .flex_shrink_0()
                            .child(
                                div()
                                    .text_size(px(11.5))
                                    .font_family(mono.clone())
                                    .text_color(p.tertiary)
                                    .child(tool_count),
                            )
                            .child(
                                Switch::new(("settings-mcp-switch", idx))
                                    .small()
                                    .checked(enabled)
                                    .on_change(cx.listener(move |this, checked, _, cx| {
                                        if let Some((srv, _)) = this
                                            .state
                                            .mcp_servers
                                            .iter_mut()
                                            .find(|(c, _)| c.id == server_id)
                                        {
                                            srv.enabled = *checked;
                                            let updated = srv.clone();
                                            this.emit_command(AppCommand::SaveMcpServer {
                                                config: updated,
                                            });
                                        }
                                        cx.notify();
                                    })),
                            ),
                    ),
            );
        }

        v_flex()
            .w_full()
            .gap(px(16.))
            .child(settings_page_heading(
                "MCP Servers",
                "Model Context Protocol servers run sandboxed with deny-by-default tool execution approval.",
                p,
            ))
            .child(list)
    }

    fn render_settings_appearance(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let p = ShalePalette::from_app(cx);
        let is_dark = self.state.is_dark;
        let active_name = self.state.active_theme_name.clone();
        let custom_themes = self.state.custom_themes.clone();

        let dark_tile = theme_preview_tile(
            "theme-tile-dark",
            "Shale Dark",
            is_dark && active_name == "Shale Dark",
            rgb(0x0F_10_13).into(),
            rgb(0x13_14_18).into(),
            rgb(0x7C_8C_FF).into(),
            rgb(0xE8_E9_ED).into(),
            p,
        )
        .on_click(cx.listener(|this, _, _, cx| {
            this.set_theme_dark(true, cx);
        }));

        let light_tile = theme_preview_tile(
            "theme-tile-light",
            "Shale Light",
            !is_dark && active_name == "Shale Light",
            rgb(0xFF_FF_FF).into(),
            rgb(0xF6_F6_F4).into(),
            rgb(0x4A_55_D6).into(),
            rgb(0x17_18_1C).into(),
            p,
        )
        .on_click(cx.listener(|this, _, _, cx| {
            this.set_theme_dark(false, cx);
        }));

        let mut custom_row = h_flex().gap(px(12.)).flex_wrap();
        for theme in custom_themes {
            let name = theme.name.clone();
            let selected = active_name == name;
            let theme_clone = theme;
            custom_row = custom_row.child(
                div()
                    .id(SharedString::from(format!("custom-theme-pill-{name}")))
                    .cursor_pointer()
                    .px(px(12.))
                    .py(px(6.))
                    .rounded(px(6.))
                    .border_1()
                    .border_color(if selected { p.primary } else { p.border })
                    .bg(if selected {
                        p.primary.opacity(0.12)
                    } else {
                        p.surface
                    })
                    .text_size(px(12.))
                    .text_color(p.foreground)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        apply_shale_theme(&theme_clone, cx);
                        this.state.is_dark =
                            theme_clone.appearance == shale_core::ThemeAppearance::Dark;
                        this.state.active_theme_name = theme_clone.name.clone();
                        cx.notify();
                    }))
                    .child(name),
            );
        }

        v_flex()
            .w_full()
            .gap(px(20.))
            .child(settings_page_heading(
                "Appearance",
                "Flat stone themes with instant live Zed theme JSON import.",
                p,
            ))
            .child(h_flex().gap(px(14.)).child(dark_tile).child(light_tile))
            .when(!self.state.custom_themes.is_empty(), |this| {
                this.child(
                    v_flex()
                        .gap(px(8.))
                        .child(
                            div()
                                .text_size(px(11.5))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(p.tertiary)
                                .child("IMPORTED ZED THEMES"),
                        )
                        .child(custom_row),
                )
            })
            .child(
                v_flex()
                    .p(px(16.))
                    .gap(px(10.))
                    .rounded(px(8.))
                    .bg(p.surface)
                    .border_1()
                    .border_color(p.border)
                    .child(
                        div()
                            .text_size(px(13.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(p.foreground)
                            .child("Import Zed Theme JSON"),
                    )
                    .child(
                        div()
                            .text_size(px(12.))
                            .text_color(p.muted_foreground)
                            .child("Paste any standard Zed theme JSON document to preview and apply it live."),
                    )
                    .child(
                        Textarea::new(&self.zed_theme_input)
                            .aria_label("Zed theme JSON"),
                    )
                    .child(
                        h_flex().justify_end().child(
                            Button::new("apply-zed-theme-btn")
                                .primary()
                                .small()
                                .icon(IconName::Palette)
                                .label("Apply Zed Theme")
                                .on_click(cx.listener(|this, _, _, cx| {
                                    let raw = this.zed_theme_input.read(cx).value().to_string();
                                    match apply_zed_theme_json(&raw, cx) {
                                        Ok(themes) => {
                                            if let Some(first) = themes.first() {
                                                this.state.is_dark = first.appearance
                                                    == shale_core::ThemeAppearance::Dark;
                                                this.state.active_theme_name = first.name.clone();
                                            }
                                            for t in themes {
                                                if let Some(slot) = this
                                                    .state
                                                    .custom_themes
                                                    .iter_mut()
                                                    .find(|e| e.name == t.name)
                                                {
                                                    *slot = t;
                                                } else {
                                                    this.state.custom_themes.push(t);
                                                }
                                            }
                                            this.emit_command(AppCommand::ImportZedTheme {
                                                json: raw,
                                            });
                                            this.state.push_notification(
                                                NotificationLevel::Success,
                                                "Theme applied",
                                                format!("Active theme: {}", this.state.active_theme_name),
                                            );
                                        }
                                        Err(err) => {
                                            this.state.push_notification(
                                                NotificationLevel::Error,
                                                "Invalid Zed theme",
                                                err.to_string(),
                                            );
                                        }
                                    }
                                    cx.notify();
                                })),
                        ),
                    ),
            )
    }

    fn render_settings_usage_cost(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let p = ShalePalette::from_app(cx);
        let mono = cx.theme().mono_font_family.clone();
        let summary = &self.state.cost_summary;
        let total_cost = summary.total_cost_usd;
        let total_tokens = summary.total_usage.total_tokens();
        let avg_per_req = if summary.total_requests > 0 {
            total_cost / summary.total_requests as f64
        } else {
            0.0
        };
        let period = self.state.cost_period_days;

        let period_btn = |label: &'static str, days: Option<u32>, cx: &mut Context<Self>| {
            let active = period == days;
            div()
                .id(SharedString::from(format!("cost-period-{label}")))
                .cursor_pointer()
                .h(px(24.))
                .px(px(10.))
                .rounded(px(5.))
                .when(active, |this| {
                    this.bg(p.background)
                        .border_1()
                        .border_color(p.input_border)
                        .text_color(p.foreground)
                        .font_weight(FontWeight::MEDIUM)
                })
                .when(!active, |this| this.text_color(p.muted_foreground))
                .flex()
                .items_center()
                .text_size(px(11.5))
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.state.cost_period_days = days;
                    this.emit_command(AppCommand::RequestCostSummary);
                    cx.notify();
                }))
                .child(label)
        };

        let stat_tile = |label: &'static str, value: String, sub: String| {
            v_flex()
                .flex_1()
                .p(px(16.))
                .gap(px(6.))
                .rounded(px(8.))
                .bg(p.surface)
                .border_1()
                .border_color(p.border)
                .child(
                    div()
                        .text_size(px(11.5))
                        .text_color(p.muted_foreground)
                        .child(label),
                )
                .child(
                    div()
                        .text_size(px(24.))
                        .font_family(mono.clone())
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(p.foreground)
                        .child(value),
                )
                .child(
                    div()
                        .text_size(px(11.))
                        .font_family(mono.clone())
                        .text_color(p.tertiary)
                        .child(sub),
                )
        };

        // Per-model breakdown table with horizontal share bars
        let mut table = v_flex()
            .w_full()
            .rounded(px(8.))
            .border_1()
            .border_color(p.border)
            .bg(p.surface)
            .overflow_hidden()
            .child(
                h_flex()
                    .h(px(34.))
                    .px(px(14.))
                    .bg(p.muted)
                    .border_b_1()
                    .border_color(p.border)
                    .items_center()
                    .text_size(px(11.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(p.tertiary)
                    .child(div().w(px(220.)).child("MODEL"))
                    .child(div().w(px(72.)).text_right().child("REQS"))
                    .child(div().w(px(108.)).text_right().child("INPUT TOK"))
                    .child(div().w(px(108.)).text_right().child("OUTPUT TOK"))
                    .child(div().w(px(84.)).text_right().child("COST"))
                    .child(div().flex_1().pl(px(16.)).child("SHARE")),
            );

        let max_share = summary
            .by_model
            .iter()
            .map(|r| r.cost_usd)
            .fold(0.0_f64, f64::max)
            .max(0.0001);

        for (idx, row) in summary.by_model.iter().enumerate() {
            let share_pct = if total_cost > 0.0 {
                (row.cost_usd / total_cost) * 100.0
            } else {
                0.0
            };
            let bar_ratio = if row.cost_usd > 0.0 {
                (row.cost_usd / max_share).clamp(0.05, 1.0) as f32
            } else {
                0.02
            };
            let dot_color = provider_dot_color(row.provider_kind, p.is_dark);

            table = table.child(
                h_flex()
                    .h(px(40.))
                    .px(px(14.))
                    .when(idx > 0, |this| {
                        this.border_t_1().border_color(p.border_subtle)
                    })
                    .items_center()
                    .text_size(px(12.))
                    .child(
                        h_flex()
                            .w(px(220.))
                            .gap(px(8.))
                            .items_center()
                            .min_w_0()
                            .child(provider_dot(row.provider_kind, cx))
                            .child(
                                div()
                                    .truncate()
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(p.foreground)
                                    .child(row.model_id.clone()),
                            ),
                    )
                    .child(
                        div()
                            .w(px(72.))
                            .text_right()
                            .font_family(mono.clone())
                            .text_color(p.muted_foreground)
                            .child(format_number(row.request_count)),
                    )
                    .child(
                        div()
                            .w(px(108.))
                            .text_right()
                            .font_family(mono.clone())
                            .text_color(p.muted_foreground)
                            .child(format_number(row.usage.input_tokens)),
                    )
                    .child(
                        div()
                            .w(px(108.))
                            .text_right()
                            .font_family(mono.clone())
                            .text_color(p.muted_foreground)
                            .child(format_number(row.usage.output_tokens)),
                    )
                    .child(
                        div()
                            .w(px(84.))
                            .text_right()
                            .font_family(mono.clone())
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(if row.cost_usd == 0.0 {
                                p.success
                            } else {
                                p.foreground
                            })
                            .child(format_usd(row.cost_usd)),
                    )
                    .child(
                        h_flex()
                            .flex_1()
                            .pl(px(16.))
                            .gap(px(8.))
                            .items_center()
                            .child(
                                div()
                                    .flex_1()
                                    .h(px(6.))
                                    .rounded_full()
                                    .bg(p.border_subtle)
                                    .overflow_hidden()
                                    .child(
                                        div()
                                            .h_full()
                                            .w(relative(bar_ratio))
                                            .rounded_full()
                                            .bg(dot_color.opacity(0.85)),
                                    ),
                            )
                            .child(
                                div()
                                    .w(px(40.))
                                    .text_right()
                                    .text_size(px(11.))
                                    .font_family(mono.clone())
                                    .text_color(p.tertiary)
                                    .child(format!("{share_pct:.0}%")),
                            ),
                    ),
            );
        }

        // Total footer row
        table = table.child(
            h_flex()
                .h(px(38.))
                .px(px(14.))
                .bg(p.muted)
                .border_t_1()
                .border_color(p.border)
                .items_center()
                .text_size(px(12.))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(p.foreground)
                .child(div().w(px(220.)).child("Total"))
                .child(
                    div()
                        .w(px(72.))
                        .text_right()
                        .font_family(mono.clone())
                        .child(format_number(summary.total_requests)),
                )
                .child(
                    div()
                        .w(px(108.))
                        .text_right()
                        .font_family(mono.clone())
                        .child(format_number(summary.total_usage.input_tokens)),
                )
                .child(
                    div()
                        .w(px(108.))
                        .text_right()
                        .font_family(mono.clone())
                        .child(format_number(summary.total_usage.output_tokens)),
                )
                .child(
                    div()
                        .w(px(84.))
                        .text_right()
                        .font_family(mono.clone())
                        .child(format_usd(total_cost)),
                )
                .child(
                    div()
                        .flex_1()
                        .pl(px(16.))
                        .text_size(px(11.))
                        .font_family(mono.clone())
                        .text_color(p.tertiary)
                        .child(format!(
                            "{} cached tok saved",
                            format_number(summary.total_usage.cached_tokens)
                        )),
                ),
        );

        v_flex()
            .id("settings-usage-cost")
            .test_support()
            .aria_label("Usage and cost dashboard")
            .w_full()
            .gap(px(18.))
            .child(
                h_flex()
                    .items_end()
                    .justify_between()
                    .child(settings_page_heading(
                        "Usage & Cost",
                        "Local token accounting and per-model USD cost estimates across all providers.",
                        p,
                    ))
                    .child(
                        h_flex()
                            .h(px(28.))
                            .p(px(2.))
                            .gap(px(2.))
                            .rounded(px(6.))
                            .bg(p.elevated)
                            .child(period_btn("7d", Some(7), cx))
                            .child(period_btn("30d", Some(30), cx))
                            .child(period_btn("All", None, cx)),
                    ),
            )
            .child(
                h_flex()
                    .w_full()
                    .gap(px(12.))
                    .child(stat_tile(
                        "This month",
                        format_usd(total_cost),
                        format!("Budget: {}/mo", format_usd(self.state.monthly_budget_usd)),
                    ))
                    .child(stat_tile(
                        "Total tokens",
                        format_number(total_tokens),
                        format!("{} requests", format_number(summary.total_requests)),
                    ))
                    .child(stat_tile(
                        "Avg / request",
                        format_usd(avg_per_req),
                        "Local models billed at $0.00".into(),
                    )),
            )
            .child(table)
    }

    fn render_settings_presets(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let p = ShalePalette::from_app(cx);
        let active_id = self.state.active_preset_id;
        let mut list = v_flex().w_full().gap(px(10.));
        for preset in &self.state.presets {
            let pid = preset.id;
            let selected = active_id == Some(pid);
            let preset_clone = preset.clone();
            list = list.child(
                h_flex()
                    .p(px(14.))
                    .rounded(px(8.))
                    .bg(p.surface)
                    .border_1()
                    .border_color(if selected { p.primary } else { p.border })
                    .items_center()
                    .justify_between()
                    .gap(px(12.))
                    .child(
                        v_flex()
                            .flex_1()
                            .gap(px(3.))
                            .child(
                                h_flex()
                                    .gap(px(8.))
                                    .items_center()
                                    .child(
                                        div()
                                            .text_size(px(13.5))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(p.foreground)
                                            .child(preset.name.clone()),
                                    )
                                    .when_some(preset.hotkey_slot, |this, s| {
                                        this.child(kbd_chip(
                                            if cfg!(target_os = "macos") {
                                                format!("⌘{s}")
                                            } else {
                                                format!("Ctrl+{s}")
                                            },
                                            cx,
                                        ))
                                    }),
                            )
                            .child(
                                div()
                                    .text_size(px(12.))
                                    .text_color(p.muted_foreground)
                                    .child(preset.description.clone()),
                            ),
                    )
                    .child(
                        Button::new(("settings-select-preset", pid.as_uuid().as_u128() as usize))
                            .outline()
                            .xsmall()
                            .selected(selected)
                            .label(if selected { "Active" } else { "Activate" })
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.state.apply_preset(&preset_clone);
                                this.emit_command(AppCommand::SelectPreset { preset_id: pid });
                                cx.notify();
                            })),
                    ),
            );
        }

        v_flex()
            .w_full()
            .gap(px(16.))
            .child(settings_page_heading(
                "Assistant Presets",
                "Instant workspace personas bound to numeric hotkeys.",
                p,
            ))
            .child(list)
    }

    fn render_settings_keybindings(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let p = ShalePalette::from_app(cx);
        let rows = [
            ("Command Palette", platform_shortcut("⌘K", "Ctrl+K")),
            (
                "Quick Ask Spotlight",
                platform_shortcut("⌘⇧Space", "Ctrl+Shift+Space"),
            ),
            ("New Conversation", platform_shortcut("⌘N", "Ctrl+N")),
            ("Send Prompt", platform_shortcut("⌘↵", "Ctrl+↵")),
            (
                "Multi-Model Arena",
                platform_shortcut("⌘⇧A", "Ctrl+Shift+A"),
            ),
            (
                "Global FTS5 Search",
                platform_shortcut("⌘⇧F", "Ctrl+Shift+F"),
            ),
            ("Edit & Branch", platform_shortcut("⌘E", "Ctrl+E")),
            ("Stop Generation", platform_shortcut("⌘.", "Ctrl+.")),
            ("Toggle Sidebar", platform_shortcut("⌘B", "Ctrl+B")),
            ("Toggle Inspector", platform_shortcut("⌘I", "Ctrl+I")),
            ("Select Preset 1–5", platform_shortcut("⌘1–5", "Ctrl+1–5")),
            ("Dismiss Overlay", "Esc"),
        ];

        let mut card = v_flex()
            .w_full()
            .rounded(px(8.))
            .bg(p.surface)
            .border_1()
            .border_color(p.border)
            .overflow_hidden();

        for (idx, (label, shortcut)) in rows.into_iter().enumerate() {
            card = card.child(
                h_flex()
                    .h(px(38.))
                    .px(px(14.))
                    .when(idx > 0, |this| {
                        this.border_t_1().border_color(p.border_subtle)
                    })
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .text_size(px(13.))
                            .text_color(p.foreground)
                            .child(label),
                    )
                    .child(kbd_chip(shortcut, cx)),
            );
        }

        v_flex()
            .w_full()
            .gap(px(16.))
            .child(settings_page_heading(
                "Keybindings",
                "Keyboard-first navigation across chat, arena, search, and overlays.",
                p,
            ))
            .child(card)
    }

    fn render_settings_general(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let p = ShalePalette::from_app(cx);
        let show_perf = self.state.show_perf_chip;
        let compact = self.state.compact_density;

        v_flex()
            .w_full()
            .gap(px(16.))
            .child(settings_page_heading(
                "General",
                "Core interface telemetry and density preferences.",
                p,
            ))
            .child(
                v_flex()
                    .rounded(px(8.))
                    .bg(p.surface)
                    .border_1()
                    .border_color(p.border)
                    .child(
                        h_flex()
                            .p(px(14.))
                            .items_center()
                            .justify_between()
                            .child(
                                v_flex()
                                    .gap(px(2.))
                                    .child(
                                        div()
                                            .text_size(px(13.))
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(p.foreground)
                                            .child("Show live performance chip in title bar"),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(12.))
                                            .text_color(p.muted_foreground)
                                            .child("Displays process RSS and frame rate."),
                                    ),
                            )
                            .child(
                                Switch::new("general-perf-chip")
                                    .small()
                                    .checked(show_perf)
                                    .on_change(cx.listener(|this, checked, _, cx| {
                                        this.state.show_perf_chip = *checked;
                                        cx.notify();
                                    })),
                            ),
                    )
                    .child(
                        h_flex()
                            .p(px(14.))
                            .border_t_1()
                            .border_color(p.border_subtle)
                            .items_center()
                            .justify_between()
                            .child(
                                v_flex()
                                    .gap(px(2.))
                                    .child(
                                        div()
                                            .text_size(px(13.))
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(p.foreground)
                                            .child("Compact row density"),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(12.))
                                            .text_color(p.muted_foreground)
                                            .child(
                                                "Tighter padding in sidebar and inspector panels.",
                                            ),
                                    ),
                            )
                            .child(
                                Switch::new("general-compact-density")
                                    .small()
                                    .checked(compact)
                                    .on_change(cx.listener(|this, checked, _, cx| {
                                        this.state.compact_density = *checked;
                                        cx.notify();
                                    })),
                            ),
                    ),
            )
    }

    fn render_settings_data(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let p = ShalePalette::from_app(cx);
        let active_id = self.state.active_tree.as_ref().map(|t| t.conversation().id);

        v_flex()
            .w_full()
            .gap(px(16.))
            .child(settings_page_heading(
                "Data & Portability",
                "All conversations stay in your local SQLite database with full Markdown/JSON export and ChatGPT branch import.",
                p,
            ))
            .child(
                h_flex()
                    .gap(px(12.))
                    .child(
                        v_flex()
                            .flex_1()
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
                                    .child("Write clean Markdown or lossless branched JSON."),
                            )
                            .child(
                                h_flex()
                                    .gap(px(8.))
                                    .child(
                                        Button::new("export-md-btn")
                                            .outline()
                                            .small()
                                            .label("Export Markdown")
                                            .disabled(active_id.is_none())
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                if let Some(cid) = active_id {
                                                    this.emit_command(
                                                        AppCommand::ExportConversation {
                                                            conversation_id: cid,
                                                            format: ExportFormat::Markdown,
                                                            destination_path: "conversation.md"
                                                                .into(),
                                                        },
                                                    );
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
                                                    this.emit_command(
                                                        AppCommand::ExportConversation {
                                                            conversation_id: cid,
                                                            format: ExportFormat::Json,
                                                            destination_path: "conversation.json"
                                                                .into(),
                                                        },
                                                    );
                                                }
                                                cx.notify();
                                            })),
                                    ),
                            ),
                    )
                    .child(
                        v_flex()
                            .flex_1()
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
                                    .child("Import ChatGPT Archive"),
                            )
                            .child(
                                div()
                                    .text_size(px(12.))
                                    .text_color(p.muted_foreground)
                                    .child("Stream conversations.json while preserving every edit/regenerate branch."),
                            )
                            .child(
                                Button::new("import-chatgpt-btn")
                                    .primary()
                                    .small()
                                    .icon(IconName::Inbox)
                                    .label("Import conversations.json")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.emit_command(AppCommand::ImportChatGpt {
                                            source_path: "conversations.json".into(),
                                        });
                                        cx.notify();
                                    })),
                            ),
                    ),
            )
    }
}

fn settings_page_heading(
    title: &'static str,
    subtitle: &'static str,
    p: ShalePalette,
) -> impl IntoElement {
    v_flex()
        .gap(px(4.))
        .child(
            div()
                .text_size(px(18.))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(p.foreground)
                .child(title),
        )
        .child(
            div()
                .text_size(px(12.5))
                .text_color(p.muted_foreground)
                .child(subtitle),
        )
}

#[allow(clippy::too_many_arguments)]
fn theme_preview_tile(
    id: &'static str,
    title: &'static str,
    selected: bool,
    bg: gpui_kit::Hsla,
    sidebar: gpui_kit::Hsla,
    accent: gpui_kit::Hsla,
    fg: gpui_kit::Hsla,
    p: ShalePalette,
) -> gpui_kit::Stateful<gpui_kit::Div> {
    div()
        .id(id)
        .cursor_pointer()
        .w(px(210.))
        .rounded(px(8.))
        .border_2()
        .border_color(if selected { p.primary } else { p.border })
        .bg(p.surface)
        .overflow_hidden()
        .child(
            h_flex()
                .h(px(88.))
                .w_full()
                .bg(bg)
                .child(
                    v_flex()
                        .w(px(52.))
                        .h_full()
                        .bg(sidebar)
                        .p(px(8.))
                        .gap(px(5.))
                        .child(div().w(px(28.)).h(px(4.)).rounded_full().bg(accent))
                        .child(
                            div()
                                .w(px(34.))
                                .h(px(3.))
                                .rounded_full()
                                .bg(fg.opacity(0.28)),
                        )
                        .child(
                            div()
                                .w(px(26.))
                                .h(px(3.))
                                .rounded_full()
                                .bg(fg.opacity(0.18)),
                        ),
                )
                .child(
                    v_flex()
                        .flex_1()
                        .p(px(10.))
                        .gap(px(6.))
                        .child(
                            div()
                                .w(px(90.))
                                .h(px(5.))
                                .rounded_full()
                                .bg(fg.opacity(0.55)),
                        )
                        .child(
                            div()
                                .w(px(116.))
                                .h(px(4.))
                                .rounded_full()
                                .bg(fg.opacity(0.25)),
                        )
                        .child(
                            div()
                                .w(px(72.))
                                .h(px(4.))
                                .rounded_full()
                                .bg(fg.opacity(0.20)),
                        )
                        .child(
                            div()
                                .mt(px(6.))
                                .w(px(38.))
                                .h(px(10.))
                                .rounded(px(3.))
                                .bg(accent),
                        ),
                ),
        )
        .child(
            h_flex()
                .h(px(32.))
                .px(px(10.))
                .border_t_1()
                .border_color(p.border_subtle)
                .items_center()
                .justify_between()
                .child(
                    div()
                        .text_size(px(12.))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(p.foreground)
                        .child(title),
                )
                .when(selected, |this| {
                    this.child(div().w(px(7.)).h(px(7.)).rounded_full().bg(p.primary))
                }),
        )
}
