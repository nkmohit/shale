//! Settings workspace view with left sub-nav, General preferences, Providers + presets, MCP, 6-theme Appearance, and Usage & Cost.

use gpui_kit::TestSupportExt as _;
use gpui_kit::base::{ScrollBounce, TestTextExt as _};
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Input, InputState, Textarea};
use gpui_kit::component::scroll::{ScrollableElement as _, Scrollbar};
use gpui_kit::component::switch::Switch;
use gpui_kit::component::tag::Tag;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, IconName, Selectable as _, Sizable as _, h_flex,
    v_flex,
};
use gpui_kit::{
    AnyElement, ClickEvent, ClipboardItem, Context, Entity, FocusHandle, FontWeight, Hsla,
    InteractiveElement as _, IntoElement, KeyDownEvent, ListAlignment, ListState,
    ParentElement as _, Pixels, SharedString, Styled as _, Window, canvas, div, list, prelude::*,
    px, relative,
};
use shale_core::mcp::scoped_tool_key;
use shale_core::usage_by_day::{CostKnowledge, UsageTotals};
use shale_core::{
    AppCommand, AutoTitleMode, CostPeriod, DEFAULT_GLOBAL_QUICK_ASK_SHORTCUT, ExportFormat,
    ExternalAppKind, GlobalHotkeyState, KeepLoaded, McpAuthStatus, McpServerConfig,
    McpServerStatus, McpTransport, ModelCostBreakdown, ModelHost, NotificationDuration,
    NotificationLevel, OllamaSettings, PresetInstance, PromptCategory, PromptImportMode,
    ProviderConfig, ProviderId, ProviderKind, ProviderPrice, ReasoningEffort, ReplyPricing,
    SecretKey, ShaleThemeTokens, ThemeAppearance, TokenUsage, UiLocale, UpdateCheckStatus,
    builtin_presets, discover_template_variables, import_zed_theme_json,
};

use crate::actions::ShortcutSection;
use crate::i18n::{LocaleFormat as _, Translate as _};
use crate::state::{
    BUILTIN_PROVIDER_PRESETS, DeleteTarget, McpToolPermission, SendMode, SettingsTab, ShaleUiState,
    TOAST_PROGRESS_DURATION_MS, format_global_shortcut_display, format_model_count,
    sanitized_export_filename,
};
use crate::theme::{
    ShaleFocusRingExt as _, ShalePalette, UiFontScale, builtin_all_themes, core_rgba_to_hsla,
    format_cost, format_count, format_number, format_usd, kbd_chip, platform_shortcut,
    provider_dot, provider_dot_color, scaled_ui_px, tabular_mono_features,
};
use crate::views::a11y::{AccessRole, AccessibleElementExt as _, Orientation};
use crate::views::model_markdown::open_fixed_page;
use crate::views::overlays::shortcut_reference_rows;
use crate::views::thread::{render_syntax_json_box, render_tool_hints};
use crate::views::{
    MIN_POINTER_TARGET, McpFormTransport, REASONING_LEVEL_HINT, ShaleRootView, approval_args,
    keyed_focus_handle,
};

use super::root_keyboard::{arrow_key_step, wrapping_step};

/// Icon shown for a Settings section in the navigation and the Command Palette.
pub(crate) const fn settings_tab_icon(tab: SettingsTab) -> IconName {
    match tab {
        SettingsTab::General => IconName::Settings2,
        SettingsTab::Providers => IconName::Globe,
        SettingsTab::Mcp => IconName::SquareTerminal,
        SettingsTab::Appearance => IconName::Palette,
        SettingsTab::Presets => IconName::Bot,
        SettingsTab::Prompts => IconName::File,
        SettingsTab::Keybindings => IconName::Menu,
        SettingsTab::UsageCost => IconName::LayoutDashboard,
        SettingsTab::Data => IconName::Inbox,
    }
}

/// What the zoom setting in Appearance applies to.
const UI_ZOOM_SCOPE: &str = "Scales the title bar, sidebar, Settings navigation, messages, \
    tool calls, composer, and buttons (85%–140%). Diagrams keep their drawn size.";

/// Import warnings shown at full height. Longer lists scroll inside the import card.
const MAX_UNSCROLLED_IMPORT_WARNINGS: usize = 5;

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

/// GPUI cannot tell whether the system blocks notifications, so the setting says where to look.
const SYSTEM_NOTIFICATIONS_HELP: &str = if cfg!(target_os = "macos") {
    "macOS asks for permission at the first one. If none appear, allow notifications for Shale in System Settings."
} else {
    "If none appear, check that your system settings allow notifications for Shale."
};

/// Returns the width of the Settings navigation column at `100%` zoom.
fn settings_nav_width(compact_nav: bool) -> f32 {
    if compact_nav { 164.0 } else { 196.0 }
}

impl ShaleRootView {
    fn select_settings_tab(&mut self, tab: SettingsTab, cx: &mut Context<Self>) {
        if self.state.settings_tab != tab {
            self.state.recording_global_shortcut = false;
        }
        self.state.settings_tab = tab;
        cx.notify();
    }

    pub(crate) fn render_settings(
        &self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let p = ShalePalette::from_app(cx);
        let l = self.state.language;
        let active_tab = self.state.settings_tab;
        let vw: f32 = window.viewport_size().width.into();
        let compact_nav = vw < 1100.0;
        let ui = UiFontScale::from_app(cx);

        let mut nav = v_flex()
            .id("settings-nav")
            .test_support()
            .role(AccessRole::TabList)
            .aria_label("Settings sections")
            .aria_orientation(Orientation::Vertical)
            .w(ui.px(settings_nav_width(compact_nav)))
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
                    .text_size(ui.px(11.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(p.tertiary)
                    .whitespace_nowrap()
                    .child(l.t("settings-nav-heading")),
            );

        let nav_focus: Vec<FocusHandle> = SettingsTab::ALL
            .iter()
            .map(|tab| {
                keyed_focus_handle(
                    SharedString::from(format!("focus-settings-nav-{}", tab.label())),
                    window,
                    cx,
                )
            })
            .collect();
        for (tab_idx, &tab) in SettingsTab::ALL.iter().enumerate() {
            let selected = tab == active_tab;
            let sibling_focus = nav_focus.clone();
            nav = nav.child(
                div()
                    .id(SharedString::from(format!("settings-nav-{}", tab.label())))
                    .role(AccessRole::Tab)
                    .aria_selected(selected)
                    .test_support()
                    .aria_label(l.t(tab.message_key()))
                    .track_focus(&nav_focus[tab_idx])
                    .tab_index(0)
                    .tab_stop(true)
                    .relative()
                    .cursor_pointer()
                    .h(ui.px(30.))
                    .px(px(9.))
                    .rounded(px(6.))
                    .border_1()
                    .border_color(gpui_kit::transparent_black())
                    .shale_focus_ring(p)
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
                        this.select_settings_tab(tab, cx);
                    }))
                    .on_key_down(cx.listener(move |this, event: &KeyDownEvent, window, cx| {
                        let Some(step) = arrow_key_step(event) else {
                            return;
                        };
                        let next = wrapping_step(tab_idx, step, SettingsTab::ALL.len());
                        this.select_settings_tab(SettingsTab::ALL[next], cx);
                        sibling_focus[next].focus(window, cx);
                        cx.stop_propagation();
                    }))
                    .when(selected, |this| {
                        this.child(
                            div()
                                .absolute()
                                .left_0()
                                .top(ui.px(6.))
                                .w(px(3.))
                                .h(ui.px(18.))
                                .rounded_full()
                                .bg(p.primary),
                        )
                    })
                    .child(
                        Icon::new(settings_tab_icon(tab))
                            .xsmall()
                            .text_color(if selected {
                                p.primary
                            } else {
                                p.muted_foreground
                            }),
                    )
                    .child(
                        div()
                            .text_size(ui.px(13.))
                            .whitespace_nowrap()
                            .truncate()
                            .child(l.t(tab.message_key())),
                    ),
            );
        }

        let body = match active_tab {
            SettingsTab::General => self.render_settings_general(cx).into_any_element(),
            SettingsTab::Providers => self
                .render_settings_providers(window, cx)
                .into_any_element(),
            SettingsTab::Mcp => self.render_settings_mcp(cx).into_any_element(),
            SettingsTab::Appearance => self
                .render_settings_appearance(window, cx)
                .into_any_element(),
            SettingsTab::Presets => self.render_settings_presets(window, cx).into_any_element(),
            SettingsTab::Prompts => self.render_settings_prompts(window, cx).into_any_element(),
            SettingsTab::Keybindings => self
                .render_settings_keybindings(window, cx)
                .into_any_element(),
            SettingsTab::UsageCost => self
                .render_settings_usage_cost(window, cx)
                .into_any_element(),
            SettingsTab::Data => self.render_settings_data(window, cx).into_any_element(),
        };

        div()
            .id("shale-settings-view")
            .role(AccessRole::Region)
            .test_support()
            .aria_label(l.t("settings-label"))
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
                div()
                    .id("settings-content-pane")
                    .role(AccessRole::Group)
                    .test_support()
                    .aria_label(l.t("settings-content"))
                    .flex_1()
                    .min_w_0()
                    .min_h_0()
                    .h_full()
                    .relative()
                    .overflow_hidden()
                    // Built by hand rather than with `overflow_y_scrollbar`, which owns its scroll
                    // handle: the provider deep link needs one it can move.
                    .child(ScrollBounce::new(
                        "settings-content-bounce",
                        &self.settings_scroll_handle,
                        div()
                            .id("settings-content-scroll")
                            .size_full()
                            .min_w_0()
                            .overflow_y_scroll()
                            .track_scroll(&self.settings_scroll_handle)
                            .px(px(if compact_nav { 20. } else { 32. }))
                            .py(px(24.))
                            .child(div().w_full().min_w_0().max_w(px(880.)).child(body)),
                    ))
                    .vertical_scrollbar(&self.settings_scroll_handle),
            )
    }

    fn settings_content_width(&self, window: &Window) -> f32 {
        let vw: f32 = window.viewport_size().width.into();
        let sidebar_w = if self.state.sidebar_collapsed {
            crate::motion::SIDEBAR_COLLAPSED_WIDTH
        } else {
            crate::motion::SIDEBAR_EXPANDED_WIDTH
        };
        let compact_nav = vw < 1100.0;
        let nav_w: f32 =
            scaled_ui_px(settings_nav_width(compact_nav), self.state.ui_font_scale).into();
        let pad_w = if compact_nav { 40.0 } else { 64.0 };
        (vw - sidebar_w - nav_w - pad_w).clamp(240.0, 880.0)
    }

    fn render_settings_providers(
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
                            .role(AccessRole::Group)
                            .test_support()
                            .aria_label(rt.display_name.clone())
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
                                                    .id(SharedString::from(format!(
                                                        "discovered-runtime-url-{r_idx}"
                                                    )))
                                                    .a11y_static_text(rt.base_url.clone())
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
                                            .label("Clear key")
                                            .accessibility_label(format!(
                                                "Delete API key for {}",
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
                                            .label("Remove")
                                            .accessibility_label(format!(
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
                            .child("ONE-CLICK PROVIDER PRESETS (INSTALL MULTIPLE INSTANCES)"),
                    )
                    .child(preset_grid),
            )
            .child(rows)
    }

    /// Context size, residency and the unload button of an Ollama card. Changes are
    /// saved at once, like other preferences.
    fn render_ollama_runtime_settings(
        &self,
        provider_id: ProviderId,
        id_slug: &str,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        const CONTEXT_SIZES: [(Option<u32>, &str); 8] = [
            (None, "Default"),
            (Some(4_096), "4k"),
            (Some(8_192), "8k"),
            (Some(16_384), "16k"),
            (Some(32_768), "32k"),
            (Some(65_536), "64k"),
            (Some(131_072), "128k"),
            (Some(262_144), "256k"),
        ];
        const KEEP_LOADED: [(KeepLoaded, &str); 5] = [
            (KeepLoaded::ServerDefault, "Default"),
            (KeepLoaded::Minutes(10), "10 min"),
            (KeepLoaded::Minutes(60), "1 hour"),
            (KeepLoaded::Forever, "Forever"),
            (KeepLoaded::UnloadAfterReply, "Unload after reply"),
        ];
        let p = ShalePalette::from_app(cx);
        let current = self
            .state
            .ollama
            .get(&provider_id)
            .copied()
            .unwrap_or_default();
        let option = |group: &str, title: &str, label: &'static str, updated: OllamaSettings| {
            let button = Button::new(SharedString::from(format!(
                "provider-{group}-{}-{id_slug}",
                label.to_lowercase().replace(' ', "-")
            )))
            .xsmall()
            .label(label)
            .accessibility_label(format!("{title}: {label}"));
            let button = if updated == current {
                button.primary()
            } else {
                button.outline()
            };
            button.on_click(cx.listener(move |this, _, _, cx| {
                this.state.ollama.insert(provider_id, updated);
                this.persist_preferences();
                cx.notify();
            }))
        };
        let sizes = CONTEXT_SIZES.map(|(context_tokens, label)| {
            let updated = OllamaSettings {
                context_tokens,
                ..current
            };
            option("context", "Context size", label, updated)
        });
        let residency = KEEP_LOADED.map(|(keep_loaded, label)| {
            let updated = OllamaSettings {
                keep_loaded,
                ..current
            };
            option("keep", "Keep model loaded", label, updated)
        });
        let group = |title: &'static str, help: &'static str| {
            v_flex()
                .gap(px(5.))
                .child(
                    div()
                        .text_size(px(11.5))
                        .text_color(p.muted_foreground)
                        .child(title),
                )
                .child(div().text_size(px(11.)).text_color(p.tertiary).child(help))
        };
        v_flex()
            .gap(px(10.))
            .child(
                group(
                    "Context size",
                    "Tokens the model can see at once, up to its own limit. Larger sizes need more memory. Default lets Ollama or your server's configuration choose. Another choice reloads a model that is loaded with a different size, also for other programs.",
                )
                .child(h_flex().gap(px(4.)).flex_wrap().children(sizes)),
            )
            .child(
                group(
                    "Keep model loaded",
                    "How long a model stays in memory after a reply. Default is the server's own time, normally 5 minutes. Unload after reply leaves models alone that were already loaded before Shale used them.",
                )
                .child(h_flex().gap(px(4.)).flex_wrap().children(residency)),
            )
            .child(
                h_flex()
                    .items_center()
                    .gap(px(8.))
                    .flex_wrap()
                    .child(
                        Button::new(SharedString::from(format!("provider-unload-{id_slug}")))
                            .outline()
                            .xsmall()
                            .label("Unload all models now")
                            .on_click(cx.listener(move |this, _, _, _| {
                                this.emit_command(AppCommand::UnloadLocalModels {
                                    provider_id: Some(provider_id),
                                    provider: ProviderKind::Ollama,
                                    model_id: None,
                                });
                            })),
                    )
                    .child(
                        div()
                            .text_size(px(11.))
                            .text_color(p.tertiary)
                            .child("Also closes models that other programs use on this server."),
                    ),
            )
    }

    /// OAuth account label and sign-in buttons for one MCP server row.
    fn render_mcp_auth_controls(
        &self,
        idx: usize,
        cfg: &McpServerConfig,
        status: McpAuthStatus,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let p = ShalePalette::from_app(cx);
        let (account, can_sign_in, sign_out_label) = match status {
            McpAuthStatus::SignInRequired => (None, true, None),
            McpAuthStatus::SigningIn { .. } => (None, false, Some("Cancel sign-in")),
            McpAuthStatus::SignedIn {
                account,
                issuer,
                needs_reauthorization,
            } => {
                let label = match account {
                    Some(account) => format!("Signed in as {account}"),
                    None => {
                        let host = issuer.split_once("://").map_or(issuer.as_str(), |(_, h)| h);
                        format!("Signed in via {}", host.split('/').next().unwrap_or(host))
                    }
                };
                (Some(label), needs_reauthorization, Some("Sign out"))
            }
        };
        let (sign_in_id, sign_out_id) = (cfg.id.clone(), cfg.id.clone());
        h_flex()
            .gap(px(6.))
            .items_center()
            .when_some(account, |this, account| {
                this.child(
                    div()
                        .id(SharedString::from(format!("settings-mcp-account-{idx}")))
                        .test_support()
                        .max_w(px(220.))
                        .truncate()
                        .text_size(px(11.5))
                        .text_color(p.muted_foreground)
                        .child(account),
                )
            })
            .when(can_sign_in && cfg.enabled, |this| {
                this.child(
                    Button::new(SharedString::from(format!("settings-mcp-sign-in-{idx}")))
                        .outline()
                        .xsmall()
                        .label("Sign in")
                        .accessibility_label(format!("Sign in to MCP server {}", cfg.name))
                        .on_click(cx.listener(move |this, _, _, _| {
                            this.emit_command(AppCommand::SignInMcpServer {
                                server_id: sign_in_id.clone(),
                            });
                        })),
                )
            })
            .when_some(sign_out_label, |this, label| {
                this.child(
                    Button::new(SharedString::from(format!("settings-mcp-sign-out-{idx}")))
                        .ghost()
                        .xsmall()
                        .label(label)
                        .accessibility_label(format!("{label}: MCP server {}", cfg.name))
                        .on_click(cx.listener(move |this, _, _, _| {
                            this.emit_command(AppCommand::SignOutMcpServer {
                                server_id: sign_out_id.clone(),
                            });
                        })),
                )
            })
    }

    /// Lists one MCP server's tools with an "Ask / Always allow" choice each.
    fn render_mcp_tool_permissions(
        &self,
        server_ix: usize,
        server_id: &str,
        server_name: &str,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let p = ShalePalette::from_app(cx);
        let tools = self.state.mcp_tool_permissions(server_id);
        let has_grants = tools
            .iter()
            .any(|tool| tool.always_allowed || tool.is_revocation_unsaved);
        let revoke_all_id = server_id.to_owned();

        let mut rows = v_flex()
            .id(("settings-mcp-tool-list", server_ix))
            .w_full()
            .max_h(px(360.))
            .overflow_y_scroll()
            .gap(px(8.));
        if tools.is_empty() {
            rows = rows.child(
                div()
                    .text_size(px(12.))
                    .text_color(p.muted_foreground)
                    .child("No tools to show. Tools appear here while the server is connected."),
            );
        }
        for tool in tools {
            rows = rows.child(self.render_mcp_tool_permission(server_id, tool, cx));
        }

        v_flex()
            .id(("settings-mcp-tool-permissions", server_ix))
            .test_support()
            .w_full()
            .px(px(14.))
            .py(px(10.))
            .gap(px(8.))
            .border_t_1()
            .border_color(p.border_subtle)
            .child(
                h_flex()
                    .w_full()
                    .items_center()
                    .justify_between()
                    .gap(px(12.))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_size(px(12.))
                            .text_color(p.muted_foreground)
                            .child("Tools set to Always allow run without asking you first."),
                    )
                    .child(
                        Button::new(SharedString::from(format!(
                            "settings-mcp-revoke-all-{server_ix}"
                        )))
                        .ghost()
                        .danger()
                        .xsmall()
                        .label("Revoke all grants")
                        .accessibility_label(format!("Revoke all grants of {server_name}"))
                        .disabled(!has_grants)
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.revoke_server_always_allow(&revoke_all_id, cx);
                        })),
                    ),
            )
            .child(rows)
    }

    /// One tool of [`Self::render_mcp_tool_permissions`].
    ///
    /// There is no approval card for a grant that is given here, so the row shows
    /// what the user decides on: name, title, hints and, unfolded, the definition.
    /// "Always allow" sends the definition this row was drawn with. The engine
    /// refuses the grant if the tool has changed since.
    fn render_mcp_tool_permission(
        &self,
        server_id: &str,
        tool: McpToolPermission,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let p = ShalePalette::from_app(cx);
        let mono = cx.theme().mono_font_family.clone();
        let label = approval_args::visible_label(&tool.name);
        let scoped_key = scoped_tool_key(server_id, &tool.name);
        // GPUI keeps the focus and a pressed mouse button by id. An id made from the position
        // would hand them to another tool when the server changes its list.
        let id = |part: &str| SharedString::from(format!("settings-mcp-tool-{part}-{scoped_key}"));
        let definition_open =
            self.state.expanded_mcp_definition.as_deref() == Some(scoped_key.as_str());
        let McpToolPermission {
            name,
            title,
            hints,
            definition,
            always_allowed,
            is_revocation_unsaved,
        } = tool;

        let status = if is_revocation_unsaved && !always_allowed {
            Some((
                "Not saved: may be always allowed again after a restart",
                p.warning,
            ))
        } else if definition.is_none() {
            Some(("not available now", p.tertiary))
        } else {
            None
        };
        let definition_box = definition
            .as_ref()
            .filter(|_| definition_open)
            .map(|value| {
                let preview = approval_args::preview_tool_arguments(value, true);
                let aria = SharedString::from(preview.visible_text);
                render_syntax_json_box(
                    &preview.lines,
                    id("definition").into(),
                    aria,
                    p,
                    UiFontScale::from_app(cx),
                    mono.clone(),
                )
            });

        // The box shortens a very long definition, so the whole text can be copied.
        let copy_definition = definition
            .as_ref()
            .filter(|value| definition_open && !approval_args::arguments_too_deep(value))
            .and_then(|value| serde_json::to_string_pretty(value).ok())
            .map(|text| {
                Button::new(id("copy-definition"))
                    .ghost()
                    .xsmall()
                    .icon(IconName::Copy)
                    .label("Copy")
                    .accessibility_label(format!("Copy the definition of {label}"))
                    .on_click(move |_, _, cx| {
                        cx.write_to_clipboard(ClipboardItem::new_string(text.clone()));
                    })
            });

        let toggled_key = scoped_key.clone();
        let (ask_server, ask_tool) = (server_id.to_owned(), name.clone());
        let ask = Button::new(id("ask"))
            .xsmall()
            .outline()
            .label("Ask")
            .selected(!always_allowed)
            .toggled(!always_allowed)
            .accessibility_label(format!("Ask: {label}"))
            .on_click(cx.listener(move |this, _, _, cx| {
                // Also tries again to save a revocation that is only in effect
                // until the next start.
                if always_allowed || is_revocation_unsaved {
                    this.revoke_tool_always_allow(&ask_server, &ask_tool, cx);
                }
            }));
        let has_definition = definition.is_some();
        let (allow_server, allow_tool) = (server_id.to_owned(), name);
        let allow = Button::new(id("allow"))
            .xsmall()
            .outline()
            .label("Always allow")
            .selected(always_allowed)
            .toggled(always_allowed)
            .accessibility_label(format!("Always allow: {label}"))
            // The engine can only grant a tool that the server offers right now.
            .disabled(!has_definition && !always_allowed)
            .on_click(cx.listener(move |this, _, _, cx| {
                if !always_allowed && let Some(shown) = definition.clone() {
                    this.grant_tool_always_allow(&allow_server, &allow_tool, shown, cx);
                }
            }));

        v_flex()
            .w_full()
            .flex_shrink_0()
            .gap(px(4.))
            .child(
                h_flex()
                    .w_full()
                    .items_center()
                    .justify_between()
                    .gap(px(12.))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_size(px(12.))
                            .font_family(mono)
                            .text_color(p.foreground)
                            .child(label.clone()),
                    )
                    .children(status.map(|(text, color)| {
                        div()
                            .id(id("status"))
                            .test_support()
                            .a11y_static_text(text)
                            .text_size(px(11.))
                            .text_color(color)
                            .child(text)
                    }))
                    .child(
                        h_flex()
                            .gap(px(4.))
                            .flex_shrink_0()
                            .children(copy_definition)
                            .when(has_definition, |row| {
                                row.child(
                                    Button::new(id("details"))
                                        .ghost()
                                        .xsmall()
                                        .label("Definition")
                                        .accessibility_label(format!("Definition of {label}"))
                                        .aria_expanded(definition_open)
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.state.expanded_mcp_definition =
                                                (!definition_open).then(|| toggled_key.clone());
                                            cx.notify();
                                        })),
                                )
                            })
                            .child(ask)
                            .child(allow),
                    ),
            )
            .when(title.is_some() || !hints.is_empty(), |row| {
                row.child(render_tool_hints(
                    id("hints").into(),
                    title.as_deref().map(approval_args::visible_label),
                    &hints,
                    p,
                    UiFontScale::from_app(cx),
                ))
            })
            .children(definition_box)
    }

    fn render_settings_mcp(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let p = ShalePalette::from_app(cx);
        let mono = cx.theme().mono_font_family.clone();
        let is_editing = self.editing_mcp_server_id.is_some();
        let editing_id = self.editing_mcp_server_id.clone();
        let transport_mode = self.mcp_form_transport;

        // 1. Server List OR Helpful Empty State
        let servers_section = if self.state.mcp_servers.is_empty() {
            v_flex()
                .id("settings-mcp-empty-state")
                .test_support()
                .a11y_static_text("No MCP servers configured")
                .w_full()
                .p(px(20.))
                .gap(px(12.))
                .rounded(px(8.))
                .border_1()
                .border_color(p.border)
                .bg(p.surface)
                .child(
                    h_flex()
                        .gap(px(10.))
                        .items_center()
                        .child(
                            div()
                                .w(px(32.))
                                .h(px(32.))
                                .rounded(px(8.))
                                .bg(p.elevated)
                                .border_1()
                                .border_color(p.border)
                                .flex()
                                .items_center()
                                .justify_center()
                                .child(
                                    Icon::new(IconName::SquareTerminal)
                                        .size(px(16.))
                                        .text_color(p.primary),
                                ),
                        )
                        .child(
                            v_flex()
                                .gap(px(2.))
                                .child(
                                    div()
                                        .text_size(px(13.5))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(p.foreground)
                                        .child("No MCP servers configured yet"),
                                )
                                .child(
                                    div()
                                        .text_size(px(12.))
                                        .text_color(p.muted_foreground)
                                        .child("Model Context Protocol (MCP) lets models call local stdio tools or remote HTTP APIs. Each call asks for your approval unless you chose Always allow for that tool."),
                                ),
                        ),
                )
                .child(
                    h_flex()
                        .gap(px(10.))
                        .items_center()
                        .flex_wrap()
                        .child(
                            Button::new("settings-mcp-docs-link")
                                .outline()
                                .small()
                                .icon(IconName::ExternalLink)
                                .label("MCP Documentation")
                                .on_click(cx.listener(|_, _, _, cx| {
                                    open_fixed_page("https://modelcontextprotocol.io/docs", cx);
                                })),
                        )
                        .child(
                            div()
                                .text_size(px(11.5))
                                .font_family(mono.clone())
                                .text_color(p.tertiary)
                                .child("modelcontextprotocol.io/docs"),
                        ),
                )
                .into_any_element()
        } else {
            let mut list = v_flex()
                .id("settings-mcp-server-list")
                .test_support()
                .w_full()
                .rounded(px(8.))
                .border_1()
                .border_color(p.border)
                .bg(p.surface)
                .overflow_hidden();

            let server_names = self.state.distinct_mcp_server_names();
            for (idx, ((cfg, status), name)) in
                self.state.mcp_servers.iter().zip(server_names).enumerate()
            {
                let list_failure = self.state.mcp_list_failure(&cfg.id);
                let dot_color = match status {
                    McpServerStatus::Connected { .. } if list_failure.is_some() => p.warning,
                    McpServerStatus::Connected { .. } => p.success,
                    McpServerStatus::Connecting => p.warning,
                    McpServerStatus::Error(_) => p.danger,
                    McpServerStatus::Disconnected => p.tertiary,
                };
                let (transport_tag, endpoint, secret_badge) = match &cfg.transport {
                    McpTransport::Stdio { command, args, env } => {
                        let ep = if args.is_empty() {
                            command.clone()
                        } else {
                            format!("{command} {}", args.join(" "))
                        };
                        let badge = if env.is_empty() {
                            None
                        } else {
                            Some(format!("{} env", env.len()))
                        };
                        ("stdio", ep, badge)
                    }
                    McpTransport::Http { url, headers } => {
                        let badge = if headers.is_empty() {
                            None
                        } else {
                            Some(format!("{} hdr", headers.len()))
                        };
                        ("http", shale_core::mcp::redact_url(url), badge)
                    }
                };
                let status_label = match status {
                    McpServerStatus::Connected { tool_count } if list_failure.is_some() => {
                        format!("{tool_count} tools · list error")
                    }
                    McpServerStatus::Connected { tool_count } => format!("{tool_count} tools"),
                    McpServerStatus::Connecting => "connecting".into(),
                    McpServerStatus::Error(_) => "error".into(),
                    McpServerStatus::Disconnected => "disconnected".into(),
                };
                let auth_status = self
                    .state
                    .mcp_auth
                    .iter()
                    .find(|auth| auth.server_id == cfg.id)
                    .and_then(|auth| auth.status.clone());
                let status_label = match (&auth_status, status) {
                    (Some(McpAuthStatus::SignInRequired), McpServerStatus::Error(_)) => {
                        "sign-in required".to_owned()
                    }
                    _ => status_label,
                };
                let sign_in_notice = match (&auth_status, &cfg.transport) {
                    (
                        Some(McpAuthStatus::SigningIn {
                            authorization_host: Some(host),
                        }),
                        McpTransport::Http { url, .. },
                    ) => Some(format!(
                        "Your browser opens {host}. Signing in there gives the MCP server at {} access. Continue only if you trust that server with this account.",
                        shale_core::mcp::redact_url(url)
                    )),
                    _ => None,
                };
                let auth_controls =
                    auth_status.map(|auth| self.render_mcp_auth_controls(idx, cfg, auth, cx));
                let server_id = cfg.id.clone();
                let server_id_edit = cfg.id.clone();
                let server_id_del = cfg.id.clone();
                let server_name_del = cfg.name.clone();
                let enabled = cfg.enabled;
                let timeout_badge = cfg.tool_timeout_secs.map(|s| format!("{s}s"));
                let row_is_editing = editing_id.as_deref() == Some(cfg.id.as_str());
                let permissions_open = self.state.expanded_mcp_permissions.contains(&cfg.id);
                let server_id_permissions = cfg.id.clone();

                list = list.child(
                    h_flex()
                        .h(px(48.))
                        .px(px(14.))
                        .when(idx > 0, |this| {
                            this.border_t_1().border_color(p.border_subtle)
                        })
                        .when(row_is_editing, |this| this.bg(p.elevated))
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
                                        .whitespace_nowrap()
                                        .child(name.clone())
                                        .test_text(name.clone()),
                                )
                                .child(
                                    Tag::custom(p.elevated, p.muted_foreground, p.border)
                                        .outline()
                                        .small()
                                        .child(
                                            div()
                                                .font_family(mono.clone())
                                                .text_size(px(11.))
                                                .font_weight(FontWeight::MEDIUM)
                                                .whitespace_nowrap()
                                                .child(transport_tag),
                                        ),
                                )
                                .when_some(secret_badge, |this, badge| {
                                    this.child(
                                        Tag::custom(p.elevated, p.primary, p.border)
                                            .outline()
                                            .small()
                                            .child(
                                                div()
                                                    .font_family(mono.clone())
                                                    .text_size(px(10.5))
                                                    .whitespace_nowrap()
                                                    .child(badge),
                                            ),
                                    )
                                })
                                .when_some(timeout_badge, |this, badge| {
                                    this.child(
                                        Tag::custom(p.elevated, p.muted_foreground, p.border)
                                            .outline()
                                            .small()
                                            .child(
                                                div()
                                                    .font_family(mono.clone())
                                                    .text_size(px(10.5))
                                                    .whitespace_nowrap()
                                                    .child(badge),
                                            ),
                                    )
                                })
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
                                .gap(px(8.))
                                .items_center()
                                .flex_shrink_0()
                                .child(
                                    div()
                                        .text_size(px(11.5))
                                        .font_weight(FontWeight::MEDIUM)
                                        .font_family(mono.clone())
                                        .font_features(tabular_mono_features())
                                        .text_color(p.tertiary)
                                        .whitespace_nowrap()
                                        .child(status_label),
                                )
                                .children(auth_controls)
                                .child(
                                    Button::new(SharedString::from(format!(
                                        "settings-mcp-permissions-{idx}"
                                    )))
                                    .ghost()
                                    .xsmall()
                                    .icon(if permissions_open {
                                        IconName::ChevronDown
                                    } else {
                                        IconName::ChevronRight
                                    })
                                    .label("Permissions")
                                    .accessibility_label(format!(
                                        "Tool permissions for {}",
                                        cfg.name
                                    ))
                                    .aria_expanded(permissions_open)
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        let expanded = &mut this.state.expanded_mcp_permissions;
                                        if !expanded.remove(&server_id_permissions) {
                                            expanded.insert(server_id_permissions.clone());
                                        }
                                        cx.notify();
                                    })),
                                )
                                .child(
                                    Switch::new(("settings-mcp-switch", idx))
                                        .small()
                                        .checked(enabled)
                                        .accessibility_label(format!("Enable MCP server {name}"))
                                        .on_change(cx.listener(move |this, checked, _, cx| {
                                            if let Some((srv, _)) = this
                                                .state
                                                .mcp_servers
                                                .iter_mut()
                                                .find(|(c, _)| c.id == server_id)
                                            {
                                                srv.enabled = *checked;
                                            }
                                            this.emit_command(AppCommand::SetMcpServerEnabled {
                                                server_id: server_id.clone(),
                                                enabled: *checked,
                                            });
                                            cx.notify();
                                        })),
                                )
                                .child(
                                    Button::new(SharedString::from(format!(
                                        "settings-mcp-edit-{idx}"
                                    )))
                                    .ghost()
                                    .xsmall()
                                    .icon(IconName::Settings2)
                                    .accessibility_label(format!("Edit MCP server {name}"))
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.begin_edit_mcp_server(&server_id_edit, window, cx);
                                    })),
                                )
                                .child(
                                    Button::new(SharedString::from(format!(
                                        "settings-mcp-delete-{idx}"
                                    )))
                                    .ghost()
                                    .danger()
                                    .xsmall()
                                    .icon(IconName::Delete)
                                    .accessibility_label(format!("Delete MCP server {name}"))
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.request_delete(
                                            DeleteTarget::McpServer {
                                                server_id: server_id_del.clone(),
                                            },
                                            server_name_del.clone(),
                                            window,
                                            cx,
                                        );
                                    })),
                                ),
                        ),
                );
                // Both hosts in full, so that the user notices a server that asks
                // for a sign-in to someone else's service.
                if let Some(notice) = sign_in_notice {
                    list = list.child(
                        div()
                            .id(("settings-mcp-sign-in-notice", idx))
                            .test_support()
                            .w_full()
                            .pl(px(31.))
                            .pr(px(14.))
                            .pb(px(10.))
                            .text_size(px(11.5))
                            .text_color(p.muted_foreground)
                            .child(notice),
                    );
                }
                // On its own line, because the reason and the advice are too
                // long to share a row with the controls.
                if let McpServerStatus::Error(reason) = status {
                    list = list.child(
                        div()
                            .id(("settings-mcp-error", idx))
                            .test_support()
                            .w_full()
                            .pl(px(31.)) // Lines up with the server's name.
                            .pr(px(14.))
                            .pb(px(10.))
                            .when(row_is_editing, |this| this.bg(p.elevated))
                            .text_size(px(11.5))
                            .text_color(p.muted_foreground)
                            .child(reason.clone()),
                    );
                }
                if let Some(reason) = list_failure {
                    list = list.child(
                        div()
                            .id(SharedString::from(format!("settings-mcp-list-error-{idx}")))
                            .test_support()
                            .a11y_static_text(reason.clone())
                            .px(px(31.))
                            .pb(px(10.))
                            .text_size(px(11.5))
                            .text_color(p.warning)
                            .child(reason),
                    );
                }
                if permissions_open {
                    list =
                        list.child(self.render_mcp_tool_permissions(idx, &cfg.id, &cfg.name, cx));
                }
            }

            list.into_any_element()
        };

        // 2. Full Add / Edit MCP Server Form
        let form_title = if is_editing {
            "Edit MCP Server"
        } else {
            "Add MCP Server"
        };
        let secrets_label = match transport_mode {
            McpFormTransport::Stdio => "Environment Variables (Masked Secrets)",
            McpFormTransport::Http => "HTTP Headers (Masked Secrets)",
        };
        let add_secret_label = match transport_mode {
            McpFormTransport::Stdio => "Add variable",
            McpFormTransport::Http => "Add header",
        };
        let secrets_help = self.state.mcp_secrets_help(self.mcp_secrets_form(cx));

        let mut secret_rows_col = v_flex()
            .id("settings-mcp-secrets-list")
            .test_support()
            .w_full()
            .gap(px(6.));
        for (idx, row) in self.mcp_secret_rows.iter().enumerate() {
            let key_aria = match transport_mode {
                McpFormTransport::Stdio => format!("MCP environment variable key {idx}"),
                McpFormTransport::Http => format!("MCP HTTP header name {idx}"),
            };
            let val_aria = match transport_mode {
                McpFormTransport::Stdio => format!("MCP environment variable secret value {idx}"),
                McpFormTransport::Http => format!("MCP HTTP header secret value {idx}"),
            };
            secret_rows_col = secret_rows_col.child(
                h_flex()
                    .w_full()
                    .gap(px(6.))
                    .items_center()
                    .child(
                        div().w(px(180.)).child(
                            Input::new(&row.key_input)
                                .id(SharedString::from(format!("settings-mcp-secret-key-{idx}")))
                                .small()
                                .aria_label(key_aria),
                        ),
                    )
                    .child(
                        div().flex_1().min_w_0().child(
                            Input::new(&row.value_input)
                                .id(SharedString::from(format!("settings-mcp-secret-val-{idx}")))
                                .small()
                                .min_h(MIN_POINTER_TARGET)
                                .suffix(secret_visibility_toggle(&row.value_input, cx))
                                .aria_label(val_aria),
                        ),
                    )
                    .child(
                        Button::new(SharedString::from(format!(
                            "settings-mcp-secret-remove-{idx}"
                        )))
                        .ghost()
                        .xsmall()
                        .icon(IconName::Close)
                        .tooltip("Remove secret")
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.remove_mcp_secret_row(idx, cx);
                        })),
                    ),
            );
        }

        let stdio_btn = {
            let b = Button::new("settings-mcp-transport-stdio")
                .xsmall()
                .icon(IconName::SquareTerminal)
                .label("Stdio");
            if transport_mode == McpFormTransport::Stdio {
                b.primary()
            } else {
                b.outline()
            }
            .role(AccessRole::RadioButton)
            .toggled(transport_mode == McpFormTransport::Stdio)
            .on_click(cx.listener(|this, _, window, cx| {
                this.set_mcp_form_transport(McpFormTransport::Stdio, window, cx);
            }))
        };

        let http_btn = {
            let b = Button::new("settings-mcp-transport-http")
                .xsmall()
                .icon(IconName::Globe)
                .label("HTTP");
            if transport_mode == McpFormTransport::Http {
                b.primary()
            } else {
                b.outline()
            }
            .role(AccessRole::RadioButton)
            .toggled(transport_mode == McpFormTransport::Http)
            .on_click(cx.listener(|this, _, window, cx| {
                this.set_mcp_form_transport(McpFormTransport::Http, window, cx);
            }))
        };

        let add_card = v_flex()
            .id("settings-mcp-form-card")
            .role(AccessRole::Group)
            .test_support()
            .aria_label(form_title)
            .w_full()
            .p(px(14.))
            .gap(px(10.))
            .rounded(px(8.))
            .bg(p.surface)
            .border_1()
            .border_color(if is_editing { p.primary } else { p.border })
            .child(
                h_flex()
                    .w_full()
                    .items_center()
                    .justify_between()
                    .gap(px(8.))
                    .child(
                        h_flex()
                            .gap(px(8.))
                            .items_center()
                            .child(
                                div()
                                    .text_size(px(13.))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(p.foreground)
                                    .child(form_title),
                            )
                            .when_some(editing_id, |this, id| {
                                this.child(
                                    Tag::custom(p.elevated, p.primary, p.border)
                                        .outline()
                                        .small()
                                        .child(
                                            div()
                                                .font_family(mono.clone())
                                                .text_size(px(10.5))
                                                .child(id),
                                        ),
                                )
                            }),
                    )
                    .child(
                        h_flex()
                            .id("settings-mcp-transport")
                            .role(AccessRole::RadioGroup)
                            .aria_label("MCP transport")
                            .gap(px(6.))
                            .items_center()
                            .child(stdio_btn)
                            .child(http_btn),
                    ),
            )
            .child(
                h_flex()
                    .w_full()
                    .gap(px(8.))
                    .items_center()
                    .child(
                        div().w(px(180.)).child(
                            Input::new(self.new_mcp_name_input())
                                .id("settings-mcp-name-input")
                                .small()
                                .aria_label("MCP server name"),
                        ),
                    )
                    .child(
                        div().flex_1().min_w_0().child(
                            Input::new(self.new_mcp_cmd_input())
                                .id("settings-mcp-cmd-input")
                                .small()
                                .aria_label(match transport_mode {
                                    McpFormTransport::Stdio => "MCP stdio command",
                                    McpFormTransport::Http => "MCP HTTP endpoint URL",
                                }),
                        ),
                    ),
            )
            .when(transport_mode == McpFormTransport::Stdio, |this| {
                this.child(
                    Input::new(self.new_mcp_args_input())
                        .id("settings-mcp-args-input")
                        .small()
                        .aria_label("MCP stdio arguments"),
                )
            })
            .when(transport_mode == McpFormTransport::Http, |this| {
                this.child(
                    h_flex()
                        .w_full()
                        .items_center()
                        .gap(px(8.))
                        .child(
                            div().w(px(180.)).child(
                                Input::new(self.new_mcp_client_id_input())
                                    .id("settings-mcp-client-id-input")
                                    .small()
                                    .aria_label("OAuth client ID"),
                            ),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .text_size(px(11.))
                                .text_color(p.tertiary)
                                .child("Optional. Only for servers whose sign-in needs a client ID you registered yourself."),
                        ),
                )
            })
            .child(
                h_flex()
                    .w_full()
                    .items_center()
                    .gap(px(8.))
                    .child(
                        div()
                            .w(px(180.))
                            .child(
                                Input::new(self.new_mcp_timeout_input())
                                    .id("settings-mcp-timeout-input")
                                    .small()
                                    .aria_label("MCP tool timeout in seconds"),
                            ),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_size(px(11.))
                            .text_color(p.tertiary)
                            .child("Optional per-server tool timeout in seconds (1–600; blank uses 60s default)."),
                    ),
            )
            .child(
                v_flex()
                    .w_full()
                    .gap(px(6.))
                    .child(
                        h_flex()
                            .w_full()
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .text_size(px(11.5))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(p.muted_foreground)
                                    .child(secrets_label),
                            )
                            .child(
                                Button::new("settings-mcp-secret-add-btn")
                                    .ghost()
                                    .xsmall()
                                    .icon(IconName::Plus)
                                    .label(add_secret_label)
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.add_mcp_secret_row(window, cx);
                                    })),
                            ),
                    )
                    .child(secret_rows_col)
                    .child(secret_storage_text(
                        "settings-mcp-secrets-help",
                        secrets_help,
                        px(11.),
                        p.tertiary,
                        self.state.secret_store_volatile,
                        p,
                    )),
            )
            .child(
                h_flex()
                    .w_full()
                    .justify_end()
                    .gap(px(8.))
                    .when(is_editing, |this| {
                        this.child(
                            Button::new("settings-mcp-cancel-edit-btn")
                                .outline()
                                .small()
                                .icon(IconName::Close)
                                .label("Cancel")
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.cancel_edit_mcp_server(window, cx);
                                })),
                        )
                    })
                    .child(
                        Button::new("settings-add-mcp-btn")
                            .primary()
                            .small()
                            .icon(if is_editing {
                                IconName::Check
                            } else {
                                IconName::Plus
                            })
                            .label(if is_editing {
                                "Save Changes"
                            } else {
                                "Add Server"
                            })
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.submit_add_mcp_server(window, cx);
                            })),
                    ),
            );

        // 3. Direct Import from Claude Desktop / Cursor / VS Code / Zed
        let last_ext = self.state.last_external_config_import.clone();
        let mcp_import_desc = self.state.mcp_import_description();
        let import_card = v_flex()
            .id("settings-mcp-import-card")
            .role(AccessRole::Group)
            .test_support()
            .aria_label("Import MCP servers from external tools")
            .w_full()
            .p(px(14.))
            .gap(px(10.))
            .rounded(px(8.))
            .bg(p.surface)
            .border_1()
            .border_color(p.border)
            .child(
                v_flex()
                    .gap(px(2.))
                    .child(
                        div()
                            .text_size(px(13.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(p.foreground)
                            .child("Import from Claude Desktop, Cursor, VS Code, or Zed"),
                    )
                    .child(secret_storage_text(
                        "settings-mcp-import-desc",
                        mcp_import_desc,
                        px(12.),
                        p.muted_foreground,
                        self.state.secret_store_volatile,
                        p,
                    )),
            )
            .child(
                h_flex()
                    .w_full()
                    .gap(px(8.))
                    .flex_wrap()
                    .child(
                        Button::new("settings-mcp-import-claude-btn")
                            .outline()
                            .small()
                            .icon(IconName::FolderOpen)
                            .label("Claude Desktop")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.import_mcp_from_external_app(
                                    ExternalAppKind::ClaudeDesktop,
                                    cx,
                                );
                            })),
                    )
                    .child(
                        Button::new("settings-mcp-import-cursor-btn")
                            .outline()
                            .small()
                            .icon(IconName::FolderOpen)
                            .label("Cursor")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.import_mcp_from_external_app(ExternalAppKind::Cursor, cx);
                            })),
                    )
                    .child(
                        Button::new("settings-mcp-import-vscode-btn")
                            .outline()
                            .small()
                            .icon(IconName::FolderOpen)
                            .label("VS Code")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.import_mcp_from_external_app(ExternalAppKind::VsCode, cx);
                            })),
                    )
                    .child(
                        Button::new("settings-mcp-import-zed-btn")
                            .outline()
                            .small()
                            .icon(IconName::FolderOpen)
                            .label("Zed")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.import_mcp_from_external_app(ExternalAppKind::Zed, cx);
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
                            Input::new(self.external_config_path_input())
                                .id("settings-mcp-import-path-input")
                                .small()
                                .aria_label("Custom external MCP config file path"),
                        ),
                    )
                    .child(
                        Button::new("settings-mcp-import-custom-btn")
                            .outline()
                            .small()
                            .icon(IconName::Settings2)
                            .label("Import file")
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.submit_import_external_config(window, cx);
                            })),
                    ),
            )
            .when_some(last_ext, |this, (app, mcp_n, prov_n)| {
                let mcp_word = if mcp_n == 1 {
                    "MCP server"
                } else {
                    "MCP servers"
                };
                let prov_word = if prov_n == 1 { "provider" } else { "providers" };
                this.child(
                    div()
                        .id("settings-mcp-import-summary")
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
                            "{app}: imported {mcp_n} {mcp_word} & {prov_n} {prov_word}"
                        )),
                )
            });

        v_flex()
            .w_full()
            .gap(px(16.))
            .child(settings_page_heading(
                "MCP Servers",
                "Connect local stdio or remote HTTP tool servers. Each call asks for your approval unless you chose Always allow for that tool.",
                p,
            ))
            .child(self.render_web_search_settings_card(cx))
            .child(servers_section)
            .child(add_card)
            .child(import_card)
    }

    /// Parses the pasted Zed theme in the background, then applies its first variant and asks the
    /// engine to save all of them. The engine reports the colors that had to be corrected.
    fn import_pasted_zed_theme(&mut self, cx: &mut Context<Self>) {
        if self.zed_theme_import_task.is_some() {
            return;
        }
        let json = self
            .zed_theme_input
            .as_ref()
            .map(|input| input.read(cx).value().to_string())
            .unwrap_or_default();
        self.zed_theme_import_task = Some(cx.spawn(async move |this, cx| {
            let (parsed, json) = cx
                .background_executor()
                .spawn(async move { (import_zed_theme_json(&json), json) })
                .await;
            // Fails only if the window was closed in the meantime.
            let _ = this.update(cx, |this, cx| {
                this.zed_theme_import_task = None;
                match parsed {
                    Ok(themes) => this.adopt_imported_themes(themes, json, cx),
                    Err(err) => this.state.push_notification(
                        NotificationLevel::Error,
                        this.state.language.t("appearance-invalid"),
                        err.to_string(),
                    ),
                }
                cx.notify();
            });
        }));
        cx.notify();
    }

    fn adopt_imported_themes(
        &mut self,
        themes: Vec<ShaleThemeTokens>,
        json: String,
        cx: &mut Context<Self>,
    ) {
        let first = themes.first().cloned();
        for theme in themes {
            if let Some(slot) = self
                .state
                .custom_themes
                .iter_mut()
                .find(|existing| existing.name == theme.name)
            {
                *slot = theme;
            } else {
                self.state.custom_themes.push(theme);
            }
        }
        self.emit_command(AppCommand::ImportZedTheme { json });
        let l = self.state.language;
        if let Some(first) = first {
            self.apply_named_theme(first, cx);
        }
        self.state.push_notification(
            NotificationLevel::Success,
            l.t("appearance-applied"),
            l.t_with(
                "appearance-applied-body",
                &[("name", self.state.active_theme_name.as_str().into())],
            ),
        );
    }

    fn render_settings_appearance(
        &self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let p = ShalePalette::from_app(cx);
        let l = self.state.language;
        // Mark the theme on screen, which is a built-in one if the saved theme is unavailable.
        let active_name = self.state.effective_theme().name;
        let custom_themes = self.state.custom_themes.clone();
        let vw: f32 = window.viewport_size().width.into();
        let cols_per_row = if vw < 1160.0 { 2 } else { 4 };

        let all_themes = builtin_all_themes();
        let mut grid = v_flex()
            .id("settings-theme-grid")
            .role(AccessRole::RadioGroup)
            .aria_label("Built-in themes")
            .w_full()
            .gap(px(12.));
        for chunk in all_themes.chunks(cols_per_row) {
            let mut row = h_flex().w_full().gap(px(12.)).items_stretch();
            for tokens in chunk {
                let tile_id = theme_tile_id(&tokens.name);
                let selected = self.is_theme_chosen(&tokens.name, &active_name);
                let tokens_clone = tokens.clone();
                let tile_label = l.t_with(
                    "appearance-theme-tile",
                    &[("name", tokens.name.as_str().into())],
                );
                row = row.child(
                    theme_preview_tile(tile_id, tokens, selected, l, p)
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.choose_theme(tokens_clone.clone(), cx);
                        }))
                        .test_support()
                        .a11y_radio(selected)
                        .aria_label(tile_label),
                );
            }
            if chunk.len() < cols_per_row {
                for _ in 0..(cols_per_row - chunk.len()) {
                    row = row.child(div().flex_1());
                }
            }
            grid = grid.child(row);
        }

        let mut custom_row = h_flex()
            .id("settings-custom-themes")
            .role(AccessRole::RadioGroup)
            .aria_label("Custom themes")
            .gap(px(10.))
            .flex_wrap();
        for theme in custom_themes {
            let name = theme.name.clone();
            let selected = self.is_theme_chosen(&name, &active_name);
            let theme_clone = theme;
            custom_row = custom_row.child(
                div()
                    .id(SharedString::from(format!("custom-theme-pill-{name}")))
                    .a11y_radio(selected)
                    .aria_label(format!("Theme {name}"))
                    .cursor_pointer()
                    .tab_index(0)
                    .shale_focus_ring(p)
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
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(p.foreground)
                    .whitespace_nowrap()
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.choose_theme(theme_clone.clone(), cx);
                    }))
                    .child(name),
            );
        }

        let mono = cx.theme().mono_font_family.clone();
        let prose_px = self.state.prose_size_px;
        let code_px = self.state.code_size_px;
        let line_height = self.state.line_height;
        let zoom_pct = (self.state.ui_font_scale * 100.0).round() as u32;
        let reduced_motion = self.state.reduced_motion;
        let focus_rings = self.state.always_visible_focus_rings;
        let theme_count = all_themes.len();

        let typography_card = v_flex()
            .id("settings-typography-card")
            .role(AccessRole::Group)
            .test_support()
            .aria_label(l.t("appearance-typography-label"))
            .rounded(px(8.))
            .bg(p.surface)
            .border_1()
            .border_color(p.border)
            .child(
                v_flex()
                    .p(px(14.))
                    .gap(px(2.))
                    .child(
                        div()
                            .text_size(px(13.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(p.foreground)
                            .child(l.t("appearance-typography")),
                    )
                    .child(
                        div()
                            .text_size(px(12.))
                            .text_color(p.muted_foreground)
                            .child(l.t("appearance-typography-desc")),
                    ),
            )
            .child(
                h_flex()
                    .px(px(14.))
                    .py(px(10.))
                    .border_t_1()
                    .border_color(p.border_subtle)
                    .items_center()
                    .justify_between()
                    .gap(px(12.))
                    .child(
                        div()
                            .text_size(px(12.5))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(p.foreground)
                            .child(l.t("appearance-prose")),
                    )
                    .child(
                        h_flex()
                            .gap(px(6.))
                            .items_center()
                            .child(
                                Button::new("prose-size-dec")
                                    .outline()
                                    .xsmall()
                                    .label("-")
                                    .accessibility_label(l.t("appearance-prose-dec"))
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.set_prose_size_px(this.state.prose_size_px - 1.0, cx);
                                    })),
                            )
                            .child(
                                div()
                                    .id("prose-size-val")
                                    .test_support()
                                    .a11y_static_text(l.t_with(
                                        "appearance-prose-value",
                                        &[("size", format!("{prose_px:.0}").into())],
                                    ))
                                    .w(px(44.))
                                    .text_center()
                                    .text_size(px(11.5))
                                    .font_family(mono.clone())
                                    .font_features(tabular_mono_features())
                                    .text_color(p.foreground)
                                    .child(format!("{:.0}px", prose_px)),
                            )
                            .child(
                                Button::new("prose-size-inc")
                                    .outline()
                                    .xsmall()
                                    .label("+")
                                    .accessibility_label(l.t("appearance-prose-inc"))
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.set_prose_size_px(this.state.prose_size_px + 1.0, cx);
                                    })),
                            ),
                    ),
            )
            .child(
                h_flex()
                    .px(px(14.))
                    .py(px(10.))
                    .border_t_1()
                    .border_color(p.border_subtle)
                    .items_center()
                    .justify_between()
                    .gap(px(12.))
                    .child(
                        div()
                            .text_size(px(12.5))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(p.foreground)
                            .child(l.t("appearance-code")),
                    )
                    .child(
                        h_flex()
                            .gap(px(6.))
                            .items_center()
                            .child(
                                Button::new("code-size-dec")
                                    .outline()
                                    .xsmall()
                                    .label("-")
                                    .accessibility_label(l.t("appearance-code-dec"))
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.set_code_size_px(this.state.code_size_px - 1.0, cx);
                                    })),
                            )
                            .child(
                                div()
                                    .id("code-size-val")
                                    .test_support()
                                    .a11y_static_text(l.t_with(
                                        "appearance-code-value",
                                        &[("size", format!("{code_px:.0}").into())],
                                    ))
                                    .w(px(44.))
                                    .text_center()
                                    .text_size(px(11.5))
                                    .font_family(mono.clone())
                                    .font_features(tabular_mono_features())
                                    .text_color(p.foreground)
                                    .child(format!("{:.0}px", code_px)),
                            )
                            .child(
                                Button::new("code-size-inc")
                                    .outline()
                                    .xsmall()
                                    .label("+")
                                    .accessibility_label(l.t("appearance-code-inc"))
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.set_code_size_px(this.state.code_size_px + 1.0, cx);
                                    })),
                            ),
                    ),
            )
            .child(
                h_flex()
                    .px(px(14.))
                    .py(px(10.))
                    .border_t_1()
                    .border_color(p.border_subtle)
                    .items_center()
                    .justify_between()
                    .gap(px(12.))
                    .child(
                        div()
                            .text_size(px(12.5))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(p.foreground)
                            .child(l.t_with(
                                "appearance-line-height",
                                &[
                                    ("min", l.decimal(1.3, 2).into()),
                                    ("max", l.decimal(1.9, 2).into()),
                                ],
                            )),
                    )
                    .child(
                        h_flex()
                            .gap(px(6.))
                            .items_center()
                            .child(
                                Button::new("line-height-dec")
                                    .outline()
                                    .xsmall()
                                    .label("-")
                                    .accessibility_label(l.t("appearance-line-height-dec"))
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.set_line_height(this.state.line_height - 0.05, cx);
                                    })),
                            )
                            .child(
                                div()
                                    .id("line-height-val")
                                    .test_support()
                                    .a11y_static_text(l.t_with(
                                        "appearance-line-height-value",
                                        &[("value", l.decimal(line_height.into(), 2).into())],
                                    ))
                                    .w(px(44.))
                                    .text_center()
                                    .text_size(px(11.5))
                                    .font_family(mono.clone())
                                    .font_features(tabular_mono_features())
                                    .text_color(p.foreground)
                                    .child(l.decimal(line_height.into(), 2)),
                            )
                            .child(
                                Button::new("line-height-inc")
                                    .outline()
                                    .xsmall()
                                    .label("+")
                                    .accessibility_label(l.t("appearance-line-height-inc"))
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.set_line_height(this.state.line_height + 0.05, cx);
                                    })),
                            ),
                    ),
            )
            .child(
                h_flex()
                    .px(px(14.))
                    .py(px(10.))
                    .border_t_1()
                    .border_color(p.border_subtle)
                    .items_center()
                    .justify_between()
                    .gap(px(12.))
                    .child(
                        v_flex()
                            .gap(px(2.))
                            .min_w_0()
                            .child(
                                div()
                                    .text_size(px(12.5))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(p.foreground)
                                    .child(l.t_with(
                                        "appearance-zoom",
                                        &[
                                            ("increase", platform_shortcut("⌘=", "Ctrl+=").into()),
                                            ("decrease", platform_shortcut("⌘-", "Ctrl+-").into()),
                                            ("reset", platform_shortcut("⌘0", "Ctrl+0").into()),
                                        ],
                                    )),
                            )
                            .child(
                                div()
                                    .text_size(px(11.5))
                                    .text_color(p.muted_foreground)
                                    .child(UI_ZOOM_SCOPE),
                            ),
                    )
                    .child(
                        h_flex()
                            .gap(px(6.))
                            .items_center()
                            .child(
                                Button::new("ui-zoom-dec")
                                    .outline()
                                    .xsmall()
                                    .label("-")
                                    .accessibility_label(l.t("appearance-zoom-out"))
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.step_ui_font_scale(-0.05, cx);
                                    })),
                            )
                            .child(
                                div()
                                    .id("ui-zoom-val")
                                    .test_support()
                                    .a11y_static_text(l.t_with(
                                        "appearance-zoom-value",
                                        &[("percent", l.percent(zoom_pct.into()).into())],
                                    ))
                                    .w(px(46.))
                                    .text_center()
                                    .text_size(px(11.5))
                                    .font_family(mono.clone())
                                    .font_features(tabular_mono_features())
                                    .text_color(p.foreground)
                                    .child(l.percent(zoom_pct.into())),
                            )
                            .child(
                                Button::new("ui-zoom-inc")
                                    .outline()
                                    .xsmall()
                                    .label("+")
                                    .accessibility_label(l.t("appearance-zoom-in"))
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.step_ui_font_scale(0.05, cx);
                                    })),
                            )
                            .child(
                                Button::new("ui-zoom-reset")
                                    .ghost()
                                    .xsmall()
                                    .label(l.t("reset"))
                                    .accessibility_label(l.t("appearance-zoom-reset"))
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.set_ui_font_scale(1.0, cx);
                                    })),
                            ),
                    ),
            )
            .child(
                // Live mini transcript preview card
                v_flex()
                    .id("settings-typography-preview")
                    .role(AccessRole::Group)
                    .test_support()
                    .aria_label(l.t("appearance-preview-label"))
                    .m(px(14.))
                    .p(px(12.))
                    .gap(px(6.))
                    .rounded(px(6.))
                    .bg(p.background)
                    .border_1()
                    .border_color(p.border_subtle)
                    .child(
                        div()
                            .text_size(px(10.5))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(p.tertiary)
                            .child(l.t("appearance-preview")),
                    )
                    .child(
                        div()
                            .text_size(px((prose_px * self.state.ui_font_scale).clamp(11.0, 24.0)))
                            .line_height(gpui_kit::relative(line_height))
                            .text_color(p.foreground)
                            .child(l.t("appearance-preview-text")),
                    )
                    .child(
                        div()
                            .px(px(8.))
                            .py(px(5.))
                            .rounded(px(4.))
                            .bg(p.muted)
                            .border_1()
                            .border_color(p.border)
                            .text_size(px((code_px * self.state.ui_font_scale).clamp(10.0, 22.0)))
                            .font_family(mono)
                            .text_color(p.foreground)
                            // Sample code reads the same in every language.
                            .child("let contrast = fg.contrast_ratio(bg); // >= 7.0 WCAG AAA"),
                    ),
            );

        let accessibility_card = v_flex()
            .id("settings-accessibility-card")
            .role(AccessRole::Group)
            .test_support()
            .aria_label(l.t("appearance-a11y-label"))
            .rounded(px(8.))
            .bg(p.surface)
            .border_1()
            .border_color(p.border)
            .child(
                v_flex()
                    .p(px(14.))
                    .gap(px(2.))
                    .child(
                        div()
                            .text_size(px(13.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(p.foreground)
                            .child(l.t("appearance-a11y")),
                    )
                    .child(
                        div()
                            .text_size(px(12.))
                            .text_color(p.muted_foreground)
                            .child(l.t("appearance-a11y-desc")),
                    ),
            )
            .child(
                h_flex()
                    .p(px(14.))
                    .border_t_1()
                    .border_color(p.border_subtle)
                    .items_center()
                    .justify_between()
                    .gap(px(12.))
                    .child(
                        v_flex()
                            .gap(px(2.))
                            .min_w_0()
                            .child(
                                div()
                                    .text_size(px(13.))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(p.foreground)
                                    .child(l.t("appearance-motion")),
                            )
                            .child(
                                div()
                                    .text_size(px(12.))
                                    .text_color(p.muted_foreground)
                                    .child(l.t("appearance-motion-desc")),
                            ),
                    )
                    .child(
                        Switch::new("settings-reduced-motion-switch")
                            .small()
                            .checked(reduced_motion)
                            .accessibility_label(l.t("appearance-motion"))
                            .on_change(cx.listener(|this, checked, _, cx| {
                                this.set_reduced_motion(*checked, cx);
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
                    .gap(px(12.))
                    .child(
                        v_flex()
                            .gap(px(2.))
                            .min_w_0()
                            .child(
                                div()
                                    .text_size(px(13.))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(p.foreground)
                                    .child(l.t("appearance-focus")),
                            )
                            .child(
                                div()
                                    .text_size(px(12.))
                                    .text_color(p.muted_foreground)
                                    .child(l.t("appearance-focus-desc")),
                            ),
                    )
                    .child(
                        Switch::new("settings-focus-rings-switch")
                            .small()
                            .checked(focus_rings)
                            .accessibility_label(l.t("appearance-focus"))
                            .on_change(cx.listener(|this, checked, _, cx| {
                                this.set_always_visible_focus_rings(*checked, cx);
                            })),
                    ),
            );

        v_flex()
            .id("settings-appearance-view")
            .role(AccessRole::Group)
            .test_support()
            .aria_label(l.t("appearance-label"))
            .w_full()
            .gap(px(20.))
            .child(settings_page_heading(
                l.t("settings-tab-appearance"),
                l.t("appearance-subtitle"),
                p,
            ))
            .child(self.render_match_system_card(p, cx))
            .child(
                v_flex()
                    .w_full()
                    .gap(px(8.))
                    .child(
                        div()
                            .text_size(px(11.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(p.tertiary)
                            .child(
                                l.t_with("appearance-builtin", &[("count", theme_count.into())]),
                            ),
                    )
                    .child(grid),
            )
            .when(!self.state.custom_themes.is_empty(), |this| {
                this.child(
                    v_flex()
                        .gap(px(8.))
                        .child(
                            div()
                                .text_size(px(11.))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(p.tertiary)
                                .child(l.t("appearance-imported")),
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
                            .child(l.t("appearance-import")),
                    )
                    .child(
                        div()
                            .text_size(px(12.))
                            .text_color(p.muted_foreground)
                            .child(l.t("appearance-import-desc")),
                    )
                    .child(
                        Textarea::new(self.zed_theme_input())
                            .aria_label(l.t("appearance-import-input")),
                    )
                    .child(
                        h_flex().justify_end().child(
                            Button::new("apply-zed-theme-btn")
                                .primary()
                                .small()
                                .icon(IconName::Palette)
                                .label(l.t("appearance-import-apply"))
                                .disabled(self.zed_theme_import_task.is_some())
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.import_pasted_zed_theme(cx);
                                })),
                        ),
                    ),
            )
            .child(typography_card)
            .child(accessibility_card)
    }

    fn render_settings_usage_cost(
        &self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let p = ShalePalette::from_app(cx);
        let mono = cx.theme().mono_font_family.clone();
        let vw: f32 = window.viewport_size().width.into();
        let compact_table = vw < 1180.0;

        let summary = self.state.displayed_cost_summary();
        let total_cost = summary.total_cost_usd;
        let total_tokens = summary.total_usage.total_tokens();
        let total_cost_text = format_cost(
            total_cost,
            summary.total_requests,
            summary.unpriced_requests,
        );
        // Requests without a known price would pull the average down as if they were free.
        let priced_requests = summary
            .total_requests
            .saturating_sub(summary.unpriced_requests);
        let avg_per_req = if priced_requests > 0 {
            format_usd(total_cost / priced_requests as f64)
        } else {
            total_cost_text.clone()
        };
        let period = self.state.cost_period;
        let period_heading = period.heading();
        let ratings = self.state.displayed_ratings();

        let period_btn =
            |target_period: CostPeriod, window: &mut Window, cx: &mut Context<Self>| {
                let label = target_period.chip_label();
                let active = period == target_period;
                let chip_focus = keyed_focus_handle(
                    SharedString::from(format!("focus-cost-period-{label}")),
                    window,
                    cx,
                );
                div()
                    .id(SharedString::from(format!("cost-period-{label}")))
                    .a11y_radio(active)
                    .test_support()
                    .aria_label(format!("Cost period {label}"))
                    .track_focus(&chip_focus)
                    .tab_index(0)
                    .tab_stop(true)
                    .cursor_pointer()
                    .h(px(24.))
                    .px(px(10.))
                    .rounded(px(5.))
                    .border_1()
                    .border_color(if active {
                        p.input_border
                    } else {
                        gpui_kit::transparent_black()
                    })
                    .whitespace_nowrap()
                    .flex_shrink_0()
                    .when(active, |this| {
                        this.bg(p.background)
                            .text_color(p.foreground)
                            .font_weight(FontWeight::MEDIUM)
                    })
                    .when(!active, |this| this.text_color(p.muted_foreground))
                    .shale_focus_ring(p)
                    .flex()
                    .items_center()
                    .text_size(px(11.5))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.request_cost_period(target_period, cx);
                    }))
                    .child(label)
            };

        let stat_tile = |id: &'static str, label: &'static str, value: String, sub: String| {
            v_flex()
                .id(id)
                .test_support()
                .a11y_static_text(format!("{label}: {value}"))
                .flex_1()
                .min_w(px(150.))
                .p(px(14.))
                .gap(px(5.))
                .rounded(px(8.))
                .bg(p.surface)
                .border_1()
                .border_color(p.border)
                .child(
                    div()
                        .text_size(px(11.5))
                        .text_color(p.muted_foreground)
                        .whitespace_nowrap()
                        .child(label),
                )
                .child(
                    div()
                        .text_size(px(22.))
                        .font_family(mono.clone())
                        .font_features(tabular_mono_features())
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(p.foreground)
                        .whitespace_nowrap()
                        .child(value),
                )
                .child(
                    div()
                        .text_size(px(11.))
                        .font_weight(FontWeight::MEDIUM)
                        .font_family(mono.clone())
                        .font_features(tabular_mono_features())
                        .text_color(p.tertiary)
                        .truncate()
                        .child(sub),
                )
        };

        let col_model_w = if compact_table { px(142.) } else { px(208.) };
        let col_reqs_w = if compact_table { px(48.) } else { px(64.) };
        let col_in_w = if compact_table { px(78.) } else { px(102.) };
        let col_out_w = if compact_table { px(78.) } else { px(102.) };
        let col_cost_w = if compact_table { px(64.) } else { px(78.) };
        let col_approval_w = px(112.);

        // Shows how many ratings stand behind the share, because "100%" of one reply
        // says little.
        let ratings_loaded = ratings.is_some();
        let ratings = ratings.unwrap_or_default();
        let approval_cell = |id: SharedString, name: &str, up: u64, rated: u64| {
            let (text, label) = if !ratings_loaded {
                (String::new(), format!("{name}: ratings not loaded yet"))
            } else if rated == 0 {
                ("–".to_owned(), format!("{name}: no rated replies"))
            } else {
                let pct = up as f64 * 100.0 / rated as f64;
                (
                    format!("{pct:.0}% ({}/{})", format_number(up), format_number(rated)),
                    format!("{name}: {pct:.0}% approval, {up} thumbs up of {rated} rated replies"),
                )
            };
            div()
                .id(id)
                .test_support()
                .a11y_static_text(label)
                .w(col_approval_w)
                .text_right()
                .font_family(mono.clone())
                .font_features(tabular_mono_features())
                .whitespace_nowrap()
                .child(text)
        };

        // Per-model breakdown table inside horizontal-scroll wrapper so COST & SHARE never clip at 1024px/900px
        let mut table_inner = v_flex().w_full().min_w(px(632.)).child(
            h_flex()
                .h(px(34.))
                .px(px(12.))
                .bg(p.muted)
                .border_b_1()
                .border_color(p.border)
                .items_center()
                .text_size(px(11.))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(p.tertiary)
                .child(div().w(col_model_w).whitespace_nowrap().child("MODEL"))
                .child(
                    div()
                        .w(col_reqs_w)
                        .text_right()
                        .whitespace_nowrap()
                        .child("REQS"),
                )
                .child(
                    div()
                        .w(col_in_w)
                        .text_right()
                        .whitespace_nowrap()
                        .child("INPUT"),
                )
                .child(
                    div()
                        .w(col_out_w)
                        .text_right()
                        .whitespace_nowrap()
                        .child("OUTPUT"),
                )
                .child(
                    div()
                        .w(col_cost_w)
                        .text_right()
                        .whitespace_nowrap()
                        .child("COST"),
                )
                .child(
                    div()
                        .w(col_approval_w)
                        .text_right()
                        .whitespace_nowrap()
                        .child("APPROVAL"),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w(px(88.))
                        .pl(px(12.))
                        .whitespace_nowrap()
                        .child("SHARE"),
                ),
        );

        // A model can have ratings without usage: replies in an imported chat can be
        // rated, but were not paid for here.
        let mut listed = summary.clone();
        for rated in ratings {
            if !summary.by_model.iter().any(|used| {
                used.provider_kind == rated.provider_kind && used.model_id == rated.model_id
            }) {
                listed.by_model.push(ModelCostBreakdown {
                    provider_kind: rated.provider_kind,
                    model_id: rated.model_id.clone(),
                    request_count: 0,
                    unpriced_requests: 0,
                    usage: TokenUsage::default(),
                    cost_usd: 0.0,
                });
            }
        }
        let providers = listed.by_provider();
        // Approval of one model, or of all models of a provider.
        let approval_of = |kind: ProviderKind, model_id: Option<&str>| {
            let counted = || {
                ratings.iter().filter(move |r| {
                    r.provider_kind == kind && model_id.is_none_or(|id| r.model_id == id)
                })
            };
            let (id, name) = match model_id {
                Some(model_id) => (
                    format!("cost-approval-{}-{model_id}", kind.display_name()),
                    format!("{} {model_id}", kind.display_name()),
                ),
                None => (
                    format!("cost-approval-{}", kind.display_name()),
                    format!("All {} models", kind.display_name()),
                ),
            };
            approval_cell(
                SharedString::from(id),
                &name,
                counted().map(|r| r.up).sum(),
                counted().map(|r| r.rated()).sum(),
            )
            .text_color(p.muted_foreground)
            .into_any_element()
        };
        let max_share = providers
            .iter()
            .map(|r| r.totals.cost_usd)
            .fold(0.0_f64, f64::max)
            .max(0.0001);

        // Shared by the provider subtotals and the model rows below them.
        let usage_row =
            |name: AnyElement, kind: ProviderKind, totals: &UsageTotals, approval: AnyElement| {
                let is_unknown = totals.cost_knowledge() == CostKnowledge::Unknown;
                let share_text = if is_unknown {
                    "?".to_owned()
                } else if total_cost > 0.0 {
                    format!("{:.0}%", (totals.cost_usd / total_cost) * 100.0)
                } else {
                    "0%".to_owned()
                };
                let bar_ratio = if totals.cost_usd > 0.0 {
                    (totals.cost_usd / max_share).clamp(0.05, 1.0) as f32
                } else {
                    0.02
                };
                let dot_color = provider_dot_color(kind, p.is_dark);
                h_flex()
                    .h(px(38.))
                    .px(px(12.))
                    .border_t_1()
                    .border_color(p.border_subtle)
                    .items_center()
                    .text_size(px(12.))
                    .child(
                        h_flex()
                            .w(col_model_w)
                            .gap(px(6.))
                            .items_center()
                            .min_w_0()
                            .child(name),
                    )
                    .child(
                        div()
                            .w(col_reqs_w)
                            .text_right()
                            .font_family(mono.clone())
                            .font_features(tabular_mono_features())
                            .text_color(p.muted_foreground)
                            .whitespace_nowrap()
                            .child(format_number(totals.request_count)),
                    )
                    .child(
                        div()
                            .w(col_in_w)
                            .text_right()
                            .font_family(mono.clone())
                            .font_features(tabular_mono_features())
                            .text_color(p.muted_foreground)
                            .whitespace_nowrap()
                            .child(format_number(totals.usage.input_tokens)),
                    )
                    .child(
                        div()
                            .w(col_out_w)
                            .text_right()
                            .font_family(mono.clone())
                            .font_features(tabular_mono_features())
                            .text_color(p.muted_foreground)
                            .whitespace_nowrap()
                            .child(format_number(totals.usage.output_tokens)),
                    )
                    .child(
                        div()
                            .w(col_cost_w)
                            .text_right()
                            .font_family(mono.clone())
                            .font_features(tabular_mono_features())
                            .font_weight(FontWeight::MEDIUM)
                            .whitespace_nowrap()
                            .text_color(if is_unknown {
                                p.muted_foreground
                            } else if totals.cost_usd == 0.0 {
                                p.success
                            } else {
                                p.foreground
                            })
                            .child(format_cost(
                                totals.cost_usd,
                                totals.request_count,
                                totals.unpriced_requests,
                            )),
                    )
                    .child(approval)
                    .child(
                        h_flex()
                            .flex_1()
                            .min_w(px(88.))
                            .pl(px(12.))
                            .gap(px(6.))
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
                                    .w(px(34.))
                                    .text_right()
                                    .text_size(px(11.))
                                    .font_weight(FontWeight::MEDIUM)
                                    .font_family(mono.clone())
                                    .font_features(tabular_mono_features())
                                    .text_color(p.tertiary)
                                    .whitespace_nowrap()
                                    .child(share_text),
                            ),
                    )
            };

        for provider in &providers {
            let kind = provider.provider_kind;
            let totals = &provider.totals;
            let collapsed = self.state.collapsed_usage_providers.contains(&kind);
            let id = SharedString::from(format!("usage-provider-{}", kind.display_name()));
            let focus = keyed_focus_handle(SharedString::from(format!("focus-{id}")), window, cx);
            let name = h_flex()
                .gap(px(6.))
                .items_center()
                .min_w_0()
                .child(
                    Icon::new(if collapsed {
                        IconName::ChevronRight
                    } else {
                        IconName::ChevronDown
                    })
                    .xsmall()
                    .flex_shrink_0()
                    .text_color(p.tertiary),
                )
                .child(provider_dot(kind, cx))
                .child(
                    div()
                        .min_w_0()
                        .truncate()
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(p.foreground)
                        .child(kind.display_name()),
                );
            table_inner = table_inner.child(
                usage_row(
                    name.into_any_element(),
                    kind,
                    totals,
                    approval_of(kind, None),
                )
                .id(id)
                .test_support()
                .role(gpui_kit::Role::Button)
                .aria_expanded(!collapsed)
                .aria_label(format!(
                    "{} subtotal: {}, {}, {}",
                    kind.display_name(),
                    format_cost(
                        totals.cost_usd,
                        totals.request_count,
                        totals.unpriced_requests
                    ),
                    format_count(totals.request_count, "request"),
                    format_model_count(provider.models.len()),
                ))
                .track_focus(&focus)
                .tab_index(0)
                .tab_stop(true)
                .cursor_pointer()
                .shale_focus_ring(p)
                .on_click(cx.listener(move |this, _, _, cx| {
                    let collapsed = &mut this.state.collapsed_usage_providers;
                    if !collapsed.remove(&kind) {
                        collapsed.insert(kind);
                    }
                    cx.notify();
                })),
            );
            if collapsed {
                continue;
            }
            for model in &provider.models {
                let name = div()
                    .flex_1()
                    .min_w_0()
                    .pl(px(18.))
                    .truncate()
                    .text_color(p.muted_foreground)
                    .child(model.model_id.clone());
                table_inner = table_inner.child(
                    usage_row(
                        name.into_any_element(),
                        kind,
                        &model.totals(),
                        approval_of(kind, Some(&model.model_id)),
                    )
                    .id(SharedString::from(format!(
                        "usage-model-{}-{}",
                        kind.display_name(),
                        model.model_id
                    )))
                    .test_support(),
                );
            }
        }

        // Total footer row
        table_inner = table_inner.child(
            h_flex()
                .h(px(38.))
                .px(px(12.))
                .bg(p.muted)
                .border_t_1()
                .border_color(p.border)
                .items_center()
                .text_size(px(12.))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(p.foreground)
                .child(div().w(col_model_w).whitespace_nowrap().child("Total"))
                .child(
                    div()
                        .w(col_reqs_w)
                        .text_right()
                        .font_family(mono.clone())
                        .font_features(tabular_mono_features())
                        .whitespace_nowrap()
                        .child(format_number(summary.total_requests)),
                )
                .child(
                    div()
                        .w(col_in_w)
                        .text_right()
                        .font_family(mono.clone())
                        .font_features(tabular_mono_features())
                        .whitespace_nowrap()
                        .child(format_number(summary.total_usage.input_tokens)),
                )
                .child(
                    div()
                        .w(col_out_w)
                        .text_right()
                        .font_family(mono.clone())
                        .font_features(tabular_mono_features())
                        .whitespace_nowrap()
                        .child(format_number(summary.total_usage.output_tokens)),
                )
                .child(
                    div()
                        .w(col_cost_w)
                        .text_right()
                        .font_family(mono.clone())
                        .font_features(tabular_mono_features())
                        .whitespace_nowrap()
                        .child(total_cost_text.clone()),
                )
                .child(approval_cell(
                    "cost-approval-total".into(),
                    "All models",
                    ratings.iter().map(|r| r.up).sum(),
                    ratings.iter().map(|r| r.rated()).sum(),
                ))
                .child(
                    div()
                        .flex_1()
                        .min_w(px(88.))
                        .pl(px(12.))
                        .text_size(px(11.))
                        .font_weight(FontWeight::MEDIUM)
                        .font_family(mono.clone())
                        .font_features(tabular_mono_features())
                        .text_color(p.tertiary)
                        .truncate()
                        .child(format!(
                            "{} cached saved",
                            format_number(summary.total_usage.cached_tokens)
                        )),
                ),
        );

        let table = div()
            .id("usage-cost-table-scroll")
            .w_full()
            .rounded(px(8.))
            .border_1()
            .border_color(p.border)
            .bg(p.surface)
            .overflow_x_scroll()
            .child(table_inner);

        v_flex()
            .id("settings-usage-cost")
            .role(AccessRole::Group)
            .test_support()
            .aria_label("Usage and cost dashboard")
            .w_full()
            .gap(px(18.))
            .child(
                h_flex()
                    .items_end()
                    .justify_between()
                    .gap(px(12.))
                    .flex_wrap()
                    .child(settings_page_heading(
                        "Usage & Cost",
                        "Local token accounting and USD cost estimates by day, provider, and model.",
                        p,
                    ))
                    .child(
                        h_flex()
                            .id("settings-cost-period")
                            .role(AccessRole::RadioGroup)
                            .aria_label("Cost period")
                            .h(px(28.))
                            .p(px(2.))
                            .gap(px(2.))
                            .rounded(px(6.))
                            .bg(p.elevated)
                            .flex_shrink_0()
                            .child(period_btn(CostPeriod::Last7Days, window, cx))
                            .child(period_btn(CostPeriod::Last30Days, window, cx))
                            .child(period_btn(CostPeriod::ThisMonth, window, cx))
                            .child(period_btn(CostPeriod::AllTime, window, cx)),
                    ),
            )
            .child(
                h_flex()
                    .w_full()
                    .gap(px(12.))
                    .flex_wrap()
                    .child(stat_tile(
                        "cost-total-value",
                        period_heading,
                        total_cost_text,
                        format!("Budget: {}/mo", format_usd(self.state.monthly_budget_usd)),
                    ))
                    .child(stat_tile(
                        "cost-tokens-value",
                        "Total tokens",
                        format_number(total_tokens),
                        format_count(summary.total_requests, "request"),
                    ))
                    .child(stat_tile(
                        "cost-avg-value",
                        "Avg / request",
                        avg_per_req,
                        "Local models billed at $0.00".into(),
                    )),
            )
            .child(self.render_usage_over_time(p, cx))
            .child({
                let warning_pct = self.state.budget_warning_pct;
                let confirm_over = self.state.confirm_over_budget_send;
                let thresh_btn = |pct: f64, id: &'static str, cx: &mut Context<Self>| {
                    let active = (warning_pct - pct).abs() < 0.5;
                    let btn = Button::new(id).xsmall().label(format!("{}%", pct as u32));
                    let btn = if active { btn.primary() } else { btn.outline() }
                        .role(AccessRole::RadioButton)
                        .toggled(active);
                    btn.on_click(cx.listener(move |this, _, _, cx| {
                        this.state.budget_warning_pct = pct;
                        this.persist_budget();
                        cx.notify();
                    }))
                };

                v_flex()
                    .p(px(12.))
                    .gap(px(10.))
                    .rounded(px(8.))
                    .bg(p.surface)
                    .border_1()
                    .border_color(p.border)
                    .child(
                        h_flex()
                            .items_center()
                            .justify_between()
                            .gap(px(10.))
                            .flex_wrap()
                            .child(
                                v_flex()
                                    .gap(px(2.))
                                    .min_w_0()
                                    .child(
                                        div()
                                            .text_size(px(12.5))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(p.foreground)
                                            .child("Monthly Spend Guardrail (USD)"),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(11.5))
                                            .text_color(p.muted_foreground)
                                            .child(
                                                "Drives the sidebar spend meter and 80%/100% threshold alerts.",
                                            ),
                                    )
                                    .when_some(
                                        shale_core::unknown_cost_note(
                                            self.state.monthly_unknown_costs(),
                                        ),
                                        |this, note| {
                                            this.child(
                                                div()
                                                    .id("cost-budget-unknown-note")
                                                    .test_support()
                                                    .a11y_static_text(note.clone())
                                                    .text_size(px(11.5))
                                                    .text_color(p.warning)
                                                    .child(note),
                                            )
                                        },
                                    ),
                            )
                            .child(
                                h_flex()
                                    .gap(px(6.))
                                    .items_center()
                                    .child(
                                        div().w(px(104.)).child(
                                            Input::new(self.monthly_budget_input())
                                                .id("cost-monthly-budget-input")
                                                .small()
                                                .aria_label("Monthly budget in USD"),
                                        ),
                                    )
                                    .child(
                                        Button::new("cost-monthly-budget-save")
                                            .outline()
                                            .xsmall()
                                            .label("Save budget")
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                let raw = this
                                                    .monthly_budget_input
                                                    .as_ref()
                                                    .map(|input| input.read(cx).value())
                                                    .unwrap_or_default();
                                                if let Ok(parsed) = raw.trim().parse::<f64>()
                                                    && parsed.is_finite()
                                                    && parsed >= 0.0
                                                {
                                                    this.state.monthly_budget_usd = parsed;
                                                    this.state.budget_awaiting_confirmation =
                                                        Some(parsed);
                                                    this.persist_budget();
                                                    cx.notify();
                                                }
                                            })),
                                    ),
                            ),
                    )
                    .child(div().h(px(1.)).bg(p.border_subtle))
                    .child(
                        h_flex()
                            .items_center()
                            .justify_between()
                            .gap(px(10.))
                            .flex_wrap()
                            .child(
                                div()
                                    .text_size(px(12.))
                                    .text_color(p.muted_foreground)
                                    .child("Warning alert threshold"),
                            )
                            .child(
                                h_flex()
                                    .id("settings-cost-threshold")
                                    .role(AccessRole::RadioGroup)
                                    .aria_label("Warning alert threshold")
                                    .gap(px(4.))
                                    .items_center()
                                    .child(thresh_btn(75.0, "cost-threshold-75", cx))
                                    .child(thresh_btn(80.0, "cost-threshold-80", cx))
                                    .child(thresh_btn(90.0, "cost-threshold-90", cx)),
                            ),
                    )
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
                                            .text_size(px(12.))
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(p.foreground)
                                            .child("Confirm sends over monthly budget"),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(11.5))
                                            .text_color(p.muted_foreground)
                                            .child(
                                                "Ask for confirmation before sending once monthly spend reaches 100%.",
                                            ),
                                    ),
                            )
                            .child(
                                Switch::new("cost-confirm-over-budget-switch")
                                    .small()
                                    .checked(confirm_over)
                                    .accessibility_label("Confirm sends over monthly budget")
                                    .on_change(cx.listener(|this, checked, _, cx| {
                                        this.state.confirm_over_budget_send = *checked;
                                        if !*checked {
                                            this.state.clear_over_budget_confirms();
                                        }
                                        this.persist_budget();
                                        cx.notify();
                                    })),
                            ),
                    )
            })
            .child(table)
            .child(
                div()
                    .text_size(px(11.5))
                    .text_color(p.muted_foreground)
                    .child(
                        "Approval is the share of thumbs up among the replies you rated, by the \
                         date of the reply. Ratings stay on this computer and are never sent to a \
                         provider.",
                    ),
            )
    }

    /// The button that makes the edited preset use exactly this provider card.
    fn preset_instance_pill(
        &self,
        config: &ProviderConfig,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let kind = config.kind;
        let instance = PresetInstance::of(config);
        let is_selected = self.preset_editor_provider == Some(kind)
            && self
                .preset_editor_instance
                .as_ref()
                .is_some_and(|chosen| chosen.matches(config));
        Button::new(SharedString::from(format!(
            "settings-preset-instance-{}",
            config.id
        )))
        .outline()
        .xsmall()
        .selected(is_selected)
        .label(config.display_name.clone())
        .tooltip(config.effective_base_url().to_owned())
        .on_click(cx.listener(move |this, _, _, cx| {
            this.preset_editor_provider = Some(kind);
            this.preset_editor_instance = Some(instance.clone());
            cx.notify();
        }))
    }

    fn render_settings_presets(
        &self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let p = ShalePalette::from_app(cx);
        let mono = cx.theme().mono_font_family.clone();
        let builtin_ids: std::collections::HashSet<_> =
            builtin_presets().into_iter().map(|b| b.id).collect();
        let content_w = self.settings_content_width(window);
        let effective_w = content_w / self.state.ui_font_scale.max(1.0);
        let compact_fields = effective_w < 620.0;
        let stacked_fields = effective_w < 380.0;

        let mut list = v_flex().w_full().min_w_0().gap(px(10.));
        for (idx, preset) in self.state.presets.iter().enumerate() {
            let pid = preset.id;
            let preset_name_for_delete = preset.name.clone();
            let selected = self.state.is_preset_active(pid);
            let is_builtin = builtin_ids.contains(&pid);
            let preset_for_activate = preset.clone();
            let preset_for_edit = preset.clone();
            let preset_for_dup = preset.clone();
            let scope_badge = if preset.system_prompt.trim().is_empty() {
                "Global prompt"
            } else {
                "Preset prompt"
            };
            let meta_line = {
                let mut parts = Vec::new();
                if let Some(prov) = preset.default_provider {
                    parts.push(prov.display_name().to_owned());
                }
                if let Some(ref model) = preset.default_model {
                    parts.push(model.clone());
                }
                if let Some(temp) = preset.default_params.temperature {
                    parts.push(format!("T={temp:.2}"));
                }
                if !preset.default_params.tools_enabled {
                    parts.push("Tools off".to_owned());
                }
                if !preset.enabled_mcp_servers.is_empty() {
                    parts.push(format!("{} MCP", preset.enabled_mcp_servers.len()));
                }
                parts.join(" · ")
            };

            list = list.child(
                h_flex()
                    .w_full()
                    .min_w_0()
                    .p(px(14.))
                    .rounded(px(8.))
                    .bg(p.surface)
                    .border_1()
                    .border_color(if selected { p.primary } else { p.border })
                    .items_center()
                    .justify_between()
                    .gap(px(12.))
                    .flex_wrap()
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w(px(220.))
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
                                            .text_size(px(13.5))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(p.foreground)
                                            .child(preset.name.clone()),
                                    )
                                    .child(
                                        div()
                                            .px(px(5.))
                                            .py(px(1.))
                                            .rounded(px(4.))
                                            .bg(p.muted)
                                            .border_1()
                                            .border_color(p.border_subtle)
                                            .text_size(px(10.5))
                                            .text_color(p.tertiary)
                                            .child(if is_builtin { "Built-in" } else { "Custom" }),
                                    )
                                    .child(
                                        div()
                                            .px(px(5.))
                                            .py(px(1.))
                                            .rounded(px(4.))
                                            .bg(if preset.system_prompt.trim().is_empty() {
                                                p.muted
                                            } else {
                                                p.primary.opacity(0.12)
                                            })
                                            .text_size(px(10.5))
                                            .text_color(if preset.system_prompt.trim().is_empty() {
                                                p.muted_foreground
                                            } else {
                                                p.primary_on_tint
                                            })
                                            .child(scope_badge),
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
                                    .min_w_0()
                                    .text_size(px(12.))
                                    .text_color(p.muted_foreground)
                                    .child(preset.description.clone()),
                            )
                            .when(!meta_line.is_empty(), |this| {
                                this.child(
                                    div()
                                        .min_w_0()
                                        .text_size(px(11.))
                                        .font_family(mono.clone())
                                        .text_color(p.tertiary)
                                        .truncate()
                                        .child(meta_line),
                                )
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
                                Button::new((
                                    "settings-select-preset",
                                    pid.as_uuid().as_u128() as usize,
                                ))
                                .outline()
                                .xsmall()
                                .selected(selected)
                                .label(if selected { "Active" } else { "Activate" })
                                .on_click(cx.listener(
                                    move |this, _, window, cx| {
                                        this.apply_preset_and_sync(
                                            &preset_for_activate,
                                            window,
                                            cx,
                                        );
                                        cx.notify();
                                    },
                                )),
                            )
                            .child(
                                Button::new(SharedString::from(format!(
                                    "settings-edit-preset-{idx}"
                                )))
                                .ghost()
                                .xsmall()
                                .label("Edit")
                                .on_click(cx.listener(
                                    move |this, _, window, cx| {
                                        this.start_edit_preset(&preset_for_edit, window, cx);
                                    },
                                )),
                            )
                            .child(
                                Button::new(SharedString::from(format!(
                                    "settings-duplicate-preset-{idx}"
                                )))
                                .ghost()
                                .xsmall()
                                .label("Duplicate")
                                .on_click(cx.listener(
                                    move |this, _, window, cx| {
                                        this.duplicate_preset(&preset_for_dup, window, cx);
                                    },
                                )),
                            )
                            .child(
                                Button::new(SharedString::from(format!(
                                    "settings-delete-preset-{idx}"
                                )))
                                .ghost()
                                .danger()
                                .xsmall()
                                .icon(IconName::Delete)
                                .accessibility_label(format!("Delete preset {}", preset.name))
                                .on_click(cx.listener(
                                    move |this, _, window, cx| {
                                        this.request_delete(
                                            DeleteTarget::Preset { preset_id: pid },
                                            preset_name_for_delete.clone(),
                                            window,
                                            cx,
                                        );
                                    },
                                )),
                            ),
                    ),
            );
        }

        // Hotkey slot selector (`None` or `1..=9`) with collision detection
        let slot_collision = self.preset_editor_hotkey_slot.and_then(|slot| {
            self.state
                .presets
                .iter()
                .find(|pr| pr.hotkey_slot == Some(slot) && Some(pr.id) != self.editing_preset_id)
                .map(|pr| (slot, pr.name.clone()))
        });
        let mut hotkey_row = h_flex()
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
                    .child("Hotkey slot:"),
            )
            .child(
                Button::new("settings-preset-slot-none")
                    .outline()
                    .xsmall()
                    .selected(self.preset_editor_hotkey_slot.is_none())
                    .label("None")
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.preset_editor_hotkey_slot = None;
                        cx.notify();
                    })),
            );
        for slot in 1u8..=9 {
            let is_sel = self.preset_editor_hotkey_slot == Some(slot);
            hotkey_row = hotkey_row.child(
                Button::new(SharedString::from(format!("settings-preset-slot-{slot}")))
                    .outline()
                    .xsmall()
                    .min_w(MIN_POINTER_TARGET)
                    .min_h(MIN_POINTER_TARGET)
                    .selected(is_sel)
                    .label(format!("{slot}"))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.preset_editor_hotkey_slot = Some(slot);
                        cx.notify();
                    })),
            );
        }

        // Provider selector pills
        let mut provider_row = h_flex()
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
                    .child("Provider:"),
            )
            .child(
                Button::new("settings-preset-provider-auto")
                    .outline()
                    .xsmall()
                    .selected(self.preset_editor_provider.is_none())
                    .label("Auto")
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.preset_editor_provider = None;
                        this.preset_editor_instance = None;
                        cx.notify();
                    })),
            );
        for &kind in ProviderKind::ALL {
            let cards: Vec<&ProviderConfig> = self
                .state
                .providers
                .iter()
                .filter(|c| c.kind == kind && c.has_endpoint())
                .collect();
            // Custom endpoints share nothing but the protocol, and cards of one kind can reach
            // different services, so the preset has to say which one it means.
            if cards.len() > 1 || (kind == ProviderKind::OpenAiCompatible && !cards.is_empty()) {
                for config in cards {
                    provider_row = provider_row.child(self.preset_instance_pill(config, cx));
                }
                continue;
            }
            // A recorded provider that was removed or moved is not selected, which shows that
            // it has to be chosen again.
            let is_selected = self.preset_editor_provider == Some(kind)
                && self
                    .preset_editor_instance
                    .as_ref()
                    .is_none_or(|recorded| cards.iter().any(|c| recorded.matches(c)));
            let instance = cards.first().map(|c| PresetInstance::of(c));
            provider_row = provider_row.child(
                Button::new(SharedString::from(format!(
                    "settings-preset-provider-{}",
                    kind.display_name()
                )))
                .outline()
                .xsmall()
                .selected(is_selected)
                .label(kind.display_name())
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.preset_editor_provider = Some(kind);
                    this.preset_editor_instance = instance.clone();
                    cx.notify();
                })),
            );
        }

        // Reasoning effort selector pills
        let effort_options: &[(&str, Option<ReasoningEffort>)] = &[
            ("Off", None),
            ("Low", Some(ReasoningEffort::Low)),
            ("Med", Some(ReasoningEffort::Medium)),
            ("High", Some(ReasoningEffort::High)),
        ];
        let mut effort_row = h_flex()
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
                    .child("Reasoning:"),
            );
        for &(label, eff) in effort_options {
            let is_sel = self.preset_editor_reasoning_effort == eff;
            effort_row = effort_row.child(
                Button::new(SharedString::from(format!(
                    "settings-preset-effort-{label}"
                )))
                .outline()
                .xsmall()
                .selected(is_sel)
                .label(label)
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.preset_editor_reasoning_effort = eff;
                    cx.notify();
                })),
            );
        }

        // Whether the preset offers MCP tools to the model
        let mut tools_row = h_flex()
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
                    .child("Tools:"),
            );
        for (label, enabled) in [("On", true), ("Off", false)] {
            tools_row = tools_row.child(
                Button::new(SharedString::from(format!("settings-preset-tools-{label}")))
                    .outline()
                    .xsmall()
                    .selected(self.preset_editor_tools_enabled == enabled)
                    .label(label)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.preset_editor_tools_enabled = enabled;
                        cx.notify();
                    })),
            );
        }

        // Bound MCP servers toggle pills. A bound server that was removed keeps its pill, because
        // it still restricts the preset until the user unbinds it.
        let mut bindable_servers: Vec<(String, String)> = self
            .state
            .mcp_servers
            .iter()
            .map(|(cfg, _)| (cfg.id.clone(), cfg.name.clone()))
            .collect();
        for id in &self.preset_editor_mcp_servers {
            if !bindable_servers.iter().any(|(known, _)| known == id) {
                bindable_servers.push((id.clone(), format!("{id} (removed)")));
            }
        }
        let mcp_binding_row = (!bindable_servers.is_empty()).then(|| {
            let mut row = h_flex()
                .w_full()
                .min_w_0()
                .gap(px(6.))
                .items_center()
                .flex_wrap()
                .child(
                    div()
                        .text_size(px(11.5))
                        .text_color(p.muted_foreground)
                        .child("Bound MCP servers:"),
                );
            for (idx, (server_id, name)) in bindable_servers.into_iter().enumerate() {
                let is_bound = self.preset_editor_mcp_servers.contains(&server_id);
                row = row.child(
                    Button::new(SharedString::from(format!("settings-preset-mcp-{idx}")))
                        .outline()
                        .xsmall()
                        .selected(is_bound)
                        .label(name)
                        .on_click(cx.listener(move |this, _, _, cx| {
                            if let Some(pos) = this
                                .preset_editor_mcp_servers
                                .iter()
                                .position(|id| id == &server_id)
                            {
                                this.preset_editor_mcp_servers.remove(pos);
                            } else {
                                this.preset_editor_mcp_servers.push(server_id.clone());
                            }
                            cx.notify();
                        })),
                );
            }
            v_flex().w_full().min_w_0().gap(px(4.)).child(row).child(
                div()
                    .id("settings-preset-mcp-hint")
                    .test_support()
                    .w_full()
                    .min_w_0()
                    .text_size(px(11.))
                    .text_color(p.tertiary)
                    .child(if self.preset_editor_mcp_servers.is_empty() {
                        "None selected: chats with this preset can use the tools of every enabled MCP server. Built-in web tools follow the web search switch."
                    } else {
                        "Chats with this preset can use only the MCP tools of the selected servers. Built-in web tools follow the web search switch."
                    }),
            )
        });

        let editing_title = if self.editing_preset_id.is_some() {
            "Edit Preset"
        } else {
            "Create Custom Preset"
        };

        #[expect(clippy::expect_used, reason = "the message says what creates it")]
        let preset_inputs = self
            .preset_editor_inputs
            .as_ref()
            .expect("preset_editor_inputs initialized when Presets tab is active");
        let name_field = settings_labeled_field(
            "settings-preset-name-label",
            "Preset name",
            p,
            Input::new(&preset_inputs.name)
                .id("settings-preset-name-input")
                .small()
                .aria_label("Preset name"),
        );
        let desc_field = settings_labeled_field(
            "settings-preset-desc-label",
            "Description",
            p,
            Input::new(&preset_inputs.desc)
                .id("settings-preset-desc-input")
                .small()
                .aria_label("Preset description"),
        );
        let icon_field = settings_labeled_field(
            "settings-preset-icon-label",
            "Icon",
            p,
            Input::new(&preset_inputs.icon)
                .id("settings-preset-icon-input")
                .small()
                .aria_label("Preset icon"),
        );
        let identity_fields = if stacked_fields {
            v_flex()
                .w_full()
                .min_w_0()
                .gap(px(8.))
                .child(name_field.w_full())
                .child(desc_field.w_full())
                .child(icon_field.w_full())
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
                        .gap(px(8.))
                        .child(name_field.flex_1())
                        .child(icon_field.w(px(140.))),
                )
                .child(desc_field.w_full())
                .into_any_element()
        } else {
            h_flex()
                .w_full()
                .min_w_0()
                .gap(px(8.))
                .child(name_field.w(px(200.)))
                .child(desc_field.flex_1())
                .child(icon_field.w(px(140.)))
                .into_any_element()
        };

        let model_field = settings_labeled_field(
            "settings-preset-model-label",
            "Default model",
            p,
            Input::new(&preset_inputs.model)
                .id("settings-preset-model-input")
                .small()
                .aria_label("Default model ID"),
        );
        let temp_field = settings_labeled_field(
            "settings-preset-temp-label",
            "Temperature",
            p,
            Input::new(&preset_inputs.temp)
                .id("settings-preset-temp-input")
                .small()
                .aria_label("Default temperature"),
        );
        let top_p_field = settings_labeled_field(
            "settings-preset-top-p-label",
            "Top-p",
            p,
            Input::new(&preset_inputs.top_p)
                .id("settings-preset-top-p-input")
                .small()
                .aria_label("Default top-p"),
        );
        let max_tokens_field = settings_labeled_field(
            "settings-preset-max-tokens-label",
            "Max tokens",
            p,
            Input::new(&preset_inputs.max_tokens)
                .id("settings-preset-max-tokens-input")
                .small()
                .aria_label("Default max tokens"),
        );
        let param_fields = if stacked_fields {
            v_flex()
                .w_full()
                .min_w_0()
                .gap(px(8.))
                .child(model_field.w_full())
                .child(
                    h_flex()
                        .w_full()
                        .min_w_0()
                        .gap(px(8.))
                        .child(temp_field.flex_1())
                        .child(top_p_field.flex_1()),
                )
                .child(max_tokens_field.w_full())
                .into_any_element()
        } else if compact_fields {
            v_flex()
                .w_full()
                .min_w_0()
                .gap(px(8.))
                .child(model_field.w_full())
                .child(
                    h_flex()
                        .w_full()
                        .min_w_0()
                        .gap(px(8.))
                        .child(temp_field.flex_1())
                        .child(top_p_field.flex_1())
                        .child(max_tokens_field.flex_1()),
                )
                .into_any_element()
        } else {
            h_flex()
                .w_full()
                .min_w_0()
                .gap(px(8.))
                .child(model_field.flex_1())
                .child(temp_field.w(px(110.)))
                .child(top_p_field.w(px(110.)))
                .child(max_tokens_field.w(px(110.)))
                .into_any_element()
        };

        let create_card = v_flex()
            .id("settings-preset-editor-card")
            .role(AccessRole::Group)
            .test_support()
            .aria_label("Assistant preset editor")
            .w_full()
            .min_w_0()
            .p(px(12.))
            .gap(px(8.))
            .rounded(px(8.))
            .bg(p.surface)
            .border_1()
            .border_color(if self.editing_preset_id.is_some() {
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
                            .child(editing_title),
                    )
                    .child(
                        h_flex()
                            .min_w_0()
                            .max_w_full()
                            .items_center()
                            .gap(px(6.))
                            .flex_wrap()
                            .when(self.editing_preset_id.is_some(), |this| {
                                this.child(
                                    Button::new("settings-preset-cancel-edit-btn")
                                        .ghost()
                                        .xsmall()
                                        .label("Cancel edit")
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.reset_preset_editor(window, cx);
                                        })),
                                )
                            })
                            .child(
                                Button::new("settings-save-preset-btn")
                                    .primary()
                                    .xsmall()
                                    .icon(IconName::Plus)
                                    .label(if self.editing_preset_id.is_some() {
                                        "Update preset"
                                    } else {
                                        "Save preset"
                                    })
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.submit_save_custom_preset(window, cx);
                                    })),
                            ),
                    ),
            )
            .child(identity_fields)
            .child(hotkey_row)
            .when_some(slot_collision, |this, (slot, other_name)| {
                let collision =
                    format!("Hotkey slot {slot} is already assigned to \"{other_name}\". Saving moves it to this preset.");
                this.child(
                    div()
                        .id("settings-preset-slot-collision")
                        .a11y_static_text(collision.clone())
                        .test_support()
                        .px(px(10.))
                        .py(px(6.))
                        .rounded(px(6.))
                        .bg(p.warning_tint(0.12))
                        .border_1()
                        .border_color(p.warning.opacity(0.4))
                        .text_size(px(11.5))
                        .text_color(p.warning_on_tint)
                        .child(collision),
                )
            })
            .child(provider_row)
            .child(param_fields)
            .child(
                v_flex()
                    .w_full()
                    .min_w_0()
                    .gap(px(4.))
                    .child(effort_row)
                    .child(
                        div()
                            .id("settings-preset-reasoning-hint")
                            .test_support()
                            .a11y_static_text(REASONING_LEVEL_HINT)
                            .w_full()
                            .min_w_0()
                            .text_size(px(11.))
                            .text_color(p.tertiary)
                            .child(REASONING_LEVEL_HINT),
                    ),
            )
            .child(tools_row)
            .when_some(mcp_binding_row, |this, row| this.child(row))
            .child(
                settings_labeled_field(
                    "settings-preset-prompt-label",
                    "System prompt",
                    p,
                    Textarea::new(&preset_inputs.prompt).aria_label("Preset system prompt"),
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
                        "Assistant Presets",
                        "Instant workspace personas bound to numeric hotkeys and model parameters.",
                        p,
                    ))
                    .child(
                        h_flex()
                            .min_w_0()
                            .max_w_full()
                            .gap(px(6.))
                            .items_center()
                            .flex_wrap()
                            .child(
                                Button::new("settings-new-preset-btn")
                                    .outline()
                                    .xsmall()
                                    .icon(IconName::Plus)
                                    .label("New Preset")
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.reset_preset_editor(window, cx);
                                        let name_in = this
                                            .ensure_preset_editor_inputs(window, cx)
                                            .name
                                            .clone();
                                        name_in.update(cx, |s, cx| s.focus(window, cx));
                                    })),
                            )
                            .child(
                                Button::new("settings-reset-builtin-presets-btn")
                                    .ghost()
                                    .xsmall()
                                    .label("Reset Built-ins")
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.reset_builtin_presets(window, cx);
                                    })),
                            ),
                    ),
            )
            .child(create_card)
            .child(list)
    }

    fn render_settings_prompts(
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
            "Slash command",
            p,
            Input::new(&prompt_inputs.cmd)
                .id("settings-prompt-cmd-input")
                .small()
                .aria_label("Slash command slug"),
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
                                "Edit Prompt Template"
                            } else {
                                "Create Prompt Template"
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
                    "Template body",
                    p,
                    Textarea::new(&prompt_inputs.body).aria_label("Prompt template body"),
                )
                .w_full(),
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
            .aria_label("Prompt library JSON import and export")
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
                            .child("JSON Import / Export"),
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
                                    .label("Import (Merge)")
                                    .tooltip("Merge imported prompts into your existing library")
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
                                    .label("Import (Replace)")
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
                    Textarea::new(&prompt_inputs.json_io).aria_label("Prompt library JSON payload"),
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
                        "Prompt Library",
                        "Reusable `/` slash-command templates with {{variable|default=...}} parameters and JSON sync.",
                        p,
                    ))
                    .child(
                        Button::new("settings-restore-builtin-prompts-btn")
                            .ghost()
                            .xsmall()
                            .label("Restore Built-ins")
                            .tooltip("Add back deleted built-in prompts. Other prompts do not change.")
                            .on_click(cx.listener(|this, _, _, _| {
                                this.emit_command(AppCommand::RestoreBuiltinPromptTemplates);
                            })),
                    ),
            )
            .child(editor_card)
            .child(json_io_card)
            .child(list)
    }

    fn render_settings_keybindings(
        &self,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let p = ShalePalette::from_app(cx);
        let mono = cx.theme().mono_font_family.clone();
        let status = self.state.global_hotkey_status.clone();
        let recording = self.state.recording_global_shortcut;
        let conflict = self.state.global_shortcut_conflict.clone().or_else(|| {
            let problem = self.state.saved_shortcut_problem()?;
            Some(format!(
                "The saved shortcut {} is not used. {problem} Quick Ask uses {} until you choose another one.",
                format_global_shortcut_display(&self.state.global_quick_ask_shortcut),
                format_global_shortcut_display(DEFAULT_GLOBAL_QUICK_ASK_SHORTCUT),
            ))
        });
        let current_shortcut_label =
            format_global_shortcut_display(&self.state.global_quick_ask_shortcut);

        let (status_label, status_bg, status_fg) = match status.state {
            GlobalHotkeyState::Active => ("Active", p.success.opacity(0.14), p.success_on_tint),
            GlobalHotkeyState::Degraded => ("Degraded", p.warning_tint(0.14), p.warning_on_tint),
            GlobalHotkeyState::PermissionDenied => (
                "Permission Required",
                p.warning_tint(0.14),
                p.warning_on_tint,
            ),
            GlobalHotkeyState::Error => ("Error", p.danger.opacity(0.14), p.danger_on_tint),
            GlobalHotkeyState::Inactive => ("Not Probed", p.elevated, p.muted_foreground),
        };

        let global_card = v_flex()
            .id("global-hotkey-settings-card")
            .role(AccessRole::Group)
            .test_support()
            .aria_label("Global Quick Ask hotkey and portal diagnostics")
            .w_full()
            .rounded(px(8.))
            .bg(p.surface)
            .border_1()
            .border_color(p.border)
            .overflow_hidden()
            // Header row: status + re-probe button
            .child(
                h_flex()
                    .p(px(14.))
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
                                    .gap(px(8.))
                                    .items_center()
                                    .child(
                                        div()
                                            .text_size(px(13.))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(p.foreground)
                                            .child("Global Quick Ask Hotkey"),
                                    )
                                    .child(
                                        div()
                                            .id("global-hotkey-status-badge")
                                            .test_support()
                                            .a11y_static_text(format!("Hotkey status: {status_label}"))
                                            .px(px(7.))
                                            .py(px(2.))
                                            .rounded(px(999.))
                                            .bg(status_bg)
                                            .text_size(px(11.))
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(status_fg)
                                            .child(status_label),
                                    ),
                            )
                            .child(
                                div()
                                    .text_size(px(12.))
                                    .text_color(p.muted_foreground)
                                    .child(
                                        "Summon Quick Ask from any app via Wayland XDG GlobalShortcuts portal, X11, macOS, or Windows. Works while Shale is open: closing the last window quits Shale.",
                                    ),
                            ),
                    )
                    .child(
                        Button::new("global-hotkey-refresh-btn")
                            .ghost()
                            .small()
                            .icon(IconName::RefreshCw)
                            .label("Re-probe portal")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.refresh_global_hotkey_status(cx);
                            })),
                    ),
            )
            // Shortcut recorder row
            .child(
                v_flex()
                    .p(px(14.))
                    .border_t_1()
                    .border_color(p.border_subtle)
                    .gap(px(10.))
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
                                        div()
                                            .text_size(px(13.))
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(p.foreground)
                                            .child("System-wide Quick Ask shortcut"),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(12.))
                                            .text_color(p.muted_foreground)
                                            .child(if recording {
                                                "Press your desired modifier + key combination now, or Esc to cancel."
                                            } else {
                                                "Click Record to capture a new shortcut with automatic OS & app conflict detection."
                                            }),
                                    ),
                            )
                            .child(
                                h_flex()
                                    .items_center()
                                    .gap(px(8.))
                                    .flex_shrink_0()
                                    .child(
                                        div()
                                            .id("global-hotkey-current-chip")
                                            .test_support()
                                            .a11y_static_text(format!(
                                                "Current global shortcut: {current_shortcut_label}"
                                            ))
                                            .child(kbd_chip(current_shortcut_label, cx)),
                                    )
                                    .child(
                                        Button::new("global-hotkey-record-btn")
                                            .small()
                                            .when(recording, |btn| btn.primary())
                                            .when(!recording, |btn| btn.outline())
                                            .label(if recording {
                                                "Press keys... (Esc)"
                                            } else {
                                                "Record shortcut"
                                            })
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                this.state.recording_global_shortcut =
                                                    !this.state.recording_global_shortcut;
                                                if this.state.recording_global_shortcut {
                                                    this.focus_handle.focus(window, cx);
                                                }
                                                cx.notify();
                                            })),
                                    )
                                    .child(
                                        Button::new("global-hotkey-preset-alt-space")
                                            .ghost()
                                            .small()
                                            .label("Alt+Space")
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.apply_global_shortcut_rebind("Alt+Space", cx);
                                            })),
                                    )
                                    .child(
                                        Button::new("global-hotkey-reset-btn")
                                            .ghost()
                                            .small()
                                            .label("Reset default")
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.apply_global_shortcut_rebind(
                                                    DEFAULT_GLOBAL_QUICK_ASK_SHORTCUT,
                                                    cx,
                                                );
                                            })),
                                    ),
                            ),
                    )
                    .when_some(conflict, |this, msg| {
                        this.child(
                            div()
                                .id("global-hotkey-conflict-banner")
                                .role(AccessRole::Group)
                                .test_support()
                                .aria_label("Global shortcut conflict")
                                .p(px(10.))
                                .rounded(px(6.))
                                .bg(p.danger.opacity(0.12))
                                .border_1()
                                .border_color(p.danger)
                                .text_size(px(12.))
                                .text_color(p.danger_on_tint)
                                .child(msg),
                        )
                    }),
            )
            // Active backend + portal trigger diagnostics
            .child(
                v_flex()
                    .id("global-hotkey-diagnostics-panel")
                    .role(AccessRole::Group)
                    .test_support()
                    .aria_label("Global hotkey backend diagnostics")
                    .p(px(14.))
                    .border_t_1()
                    .border_color(p.border_subtle)
                    .gap(px(6.))
                    .child(
                        h_flex()
                            .items_center()
                            .justify_between()
                            .gap(px(12.))
                            .child(
                                div()
                                    .text_size(px(12.))
                                    .text_color(p.muted_foreground)
                                    .child("Active backend"),
                            )
                            .child(
                                div()
                                    .text_size(px(12.))
                                    .font_family(mono.clone())
                                    .text_color(p.foreground)
                                    .child(status.backend),
                            ),
                    )
                    .when_some(status.portal_trigger_description, |this, trigger| {
                        this.child(
                            h_flex()
                                .items_center()
                                .justify_between()
                                .gap(px(12.))
                                .child(
                                    div()
                                        .text_size(px(12.))
                                        .text_color(p.muted_foreground)
                                        .child("Portal trigger"),
                                )
                                .child(
                                    div()
                                        .text_size(px(12.))
                                        .font_family(mono.clone())
                                        .text_color(p.foreground)
                                        .child(trigger),
                                ),
                        )
                    })
                    .when_some(status.diagnostic, |this, diag| {
                        this.child(
                            div()
                                .text_size(px(12.))
                                .text_color(p.muted_foreground)
                                .child(format!("Diagnostic: {diag}")),
                        )
                    })
                    .when_some(status.fallback_instructions, |this, instructions| {
                        this.child(
                            div()
                                .p(px(10.))
                                .rounded(px(6.))
                                .bg(p.elevated)
                                .border_1()
                                .border_color(p.border_subtle)
                                .text_size(px(11.5))
                                .text_color(p.muted_foreground)
                                .child(instructions),
                        )
                    }),
            );

        let mut card = v_flex()
            .w_full()
            .rounded(px(8.))
            .bg(p.surface)
            .border_1()
            .border_color(p.border)
            .overflow_hidden();

        for (section_idx, section) in ShortcutSection::ALL.into_iter().enumerate() {
            let rows = shortcut_reference_rows(section, &self.state);
            if rows.is_empty() {
                continue;
            }
            card = card.child(
                div()
                    .px(px(14.))
                    .pt(px(12.))
                    .pb(px(6.))
                    .when(section_idx > 0, |this| {
                        this.border_t_1().border_color(p.border_subtle)
                    })
                    .text_size(px(11.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(p.tertiary)
                    .child(section.title().to_uppercase()),
            );
            for (label, keys) in rows {
                card = card.child(
                    h_flex()
                        .h(px(36.))
                        .px(px(14.))
                        .border_t_1()
                        .border_color(p.border_subtle)
                        .items_center()
                        .justify_between()
                        .child(
                            div()
                                .text_size(px(13.))
                                .text_color(p.foreground)
                                .child(label),
                        )
                        .child(kbd_chip(keys, cx)),
                );
            }
        }

        v_flex()
            .w_full()
            .gap(px(16.))
            .child(settings_page_heading(
                "Keybindings",
                "Global Quick Ask shortcut, Wayland portal diagnostics, and keyboard-first navigation.",
                p,
            ))
            .child(global_card)
            .child(card)
    }

    /// Language picker row. Each language is listed by its own name, on a wrapping
    /// row of its own so that every option stays reachable at compact widths.
    fn render_language_setting(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let p = ShalePalette::from_app(cx);
        let l = self.state.language;

        let mut picker = h_flex()
            .id("settings-language")
            .role(AccessRole::RadioGroup)
            .test_support()
            .aria_label(l.t("general-language"))
            .flex_wrap()
            .gap(px(4.));
        for &option in UiLocale::ALL {
            let name = option.native_name();
            let label: SharedString = if option.is_reviewed() {
                name.into()
            } else {
                l.t_with("general-language-unreviewed", &[("language", name.into())])
            };
            let button = Button::new(SharedString::from(format!("language-{}", option.tag())))
                .xsmall()
                .role(AccessRole::RadioButton)
                .toggled(option == l)
                // A long note after the name is shortened, so the whole button stays in the card.
                .max_w_full()
                .label(label.clone())
                .tooltip(label.clone())
                .accessibility_label(label)
                .selected(option == l);
            let button = if option == l {
                button.primary()
            } else {
                button.outline()
            };
            picker = picker.child(button.on_click(cx.listener(move |this, _, window, cx| {
                this.set_language(option, window, cx);
            })));
        }

        v_flex()
            .p(px(14.))
            .gap(px(8.))
            .child(
                v_flex()
                    .gap(px(2.))
                    .child(
                        div()
                            .text_size(px(13.))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(p.foreground)
                            .child(l.t("general-language")),
                    )
                    .child(
                        div()
                            .text_size(px(12.))
                            .text_color(p.muted_foreground)
                            .child(l.t("general-language-desc")),
                    ),
            )
            .child(picker)
    }

    fn render_settings_general(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let p = ShalePalette::from_app(cx);
        let l = self.state.language;
        let mono = cx.theme().mono_font_family.clone();
        let show_perf = self.state.show_perf_chip;
        let compact = self.state.compact_density;
        let send_mode = self.state.send_mode;
        let show_timestamps = self.state.show_timestamps;
        let active_font_px = self.state.ui_font_size_px().round() as u32;
        // The reducer also keeps an English summary; its presence without a result
        // means that a check is still running.
        let update_status = match &self.state.update_check_result {
            Some(UpdateCheckStatus::UpToDate { current_version }) => Some(l.t_with(
                "general-updates-current",
                &[("version", current_version.as_str().into())],
            )),
            Some(UpdateCheckStatus::UpdateAvailable {
                latest_version,
                tag,
                ..
            }) => Some(l.t_with(
                "general-updates-found",
                &[
                    ("version", latest_version.as_str().into()),
                    ("tag", tag.as_str().into()),
                ],
            )),
            Some(UpdateCheckStatus::Error { message }) => Some(l.t_with(
                "general-updates-failed",
                &[("message", message.as_str().into())],
            )),
            None => self
                .state
                .update_check_status
                .as_ref()
                .map(|_| l.t("general-updates-checking")),
        };

        let send_mode_btn =
            |id: &'static str, shortcut: &'static str, mode: SendMode, cx: &mut Context<Self>| {
                let active = send_mode == mode;
                let label = l.t_with("general-send-with", &[("shortcut", shortcut.into())]);
                div()
                    .id(id)
                    .a11y_radio(active)
                    .test_support()
                    .aria_label(label.clone())
                    .cursor_pointer()
                    .tab_index(0)
                    .shale_focus_ring(p)
                    .h(px(24.))
                    .px(px(10.))
                    .rounded(px(5.))
                    .flex()
                    .items_center()
                    .whitespace_nowrap()
                    .flex_shrink_0()
                    .text_size(px(11.5))
                    .when(active, |this| {
                        this.bg(p.background)
                            .border_1()
                            .border_color(p.input_border)
                            .text_color(p.foreground)
                            .font_weight(FontWeight::MEDIUM)
                    })
                    .when(!active, |this| {
                        this.text_color(p.muted_foreground)
                            .hover(|s| s.text_color(p.foreground))
                    })
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.set_send_mode(mode, cx);
                    }))
                    .child(label)
            };

        let font_btn = |px_val: u32, cx: &mut Context<Self>| {
            let active = active_font_px == px_val;
            div()
                .id(SharedString::from(format!("font-size-{px_val}")))
                .a11y_radio(active)
                .test_support()
                .aria_label(l.t_with("general-font-size-option", &[("size", px_val.into())]))
                .cursor_pointer()
                .tab_index(0)
                .shale_focus_ring(p)
                .h(px(24.))
                .px(px(8.))
                .rounded(px(5.))
                .flex()
                .items_center()
                .whitespace_nowrap()
                .flex_shrink_0()
                .text_size(px(11.))
                .font_family(mono.clone())
                .font_features(tabular_mono_features())
                .when(active, |this| {
                    this.bg(p.background)
                        .border_1()
                        .border_color(p.input_border)
                        .text_color(p.foreground)
                        .font_weight(FontWeight::MEDIUM)
                })
                .when(!active, |this| {
                    this.text_color(p.muted_foreground)
                        .hover(|s| s.text_color(p.foreground))
                })
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.set_ui_font_px(px_val as f32, cx);
                }))
                .child(format!("{px_val}px"))
        };

        v_flex()
            .w_full()
            .gap(px(16.))
            .child(settings_page_heading(
                l.t("settings-tab-general"),
                l.t("general-subtitle"),
                p,
            ))
            .child(
                v_flex()
                    .rounded(px(8.))
                    .bg(p.surface)
                    .border_1()
                    .border_color(p.border)
                    .child(self.render_language_setting(cx))
                    .child(
                        // Send Mode segmented toggle
                        h_flex()
                            .p(px(14.))
                            .border_t_1()
                            .border_color(p.border_subtle)
                            .items_center()
                            .justify_between()
                            .gap(px(12.))
                            .child(
                                v_flex()
                                    .gap(px(2.))
                                    .min_w_0()
                                    .child(
                                        div()
                                            .text_size(px(13.))
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(p.foreground)
                                            .child(l.t("general-send")),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(12.))
                                            .text_color(p.muted_foreground)
                                            .child(l.t("general-send-desc")),
                                    ),
                            )
                            .child(
                                h_flex()
                                    .id("settings-send-mode")
                                    .role(AccessRole::RadioGroup)
                                    .aria_label(l.t("general-send"))
                                    .h(px(28.))
                                    .p(px(2.))
                                    .gap(px(2.))
                                    .rounded(px(6.))
                                    .bg(p.elevated)
                                    .flex_shrink_0()
                                    .child(send_mode_btn(
                                        "send-mode-enter",
                                        "Enter",
                                        SendMode::EnterSends,
                                        cx,
                                    ))
                                    .child(send_mode_btn(
                                        "send-mode-mod-enter",
                                        platform_shortcut("⌘↵", "Ctrl+↵"),
                                        SendMode::ModEnterSends,
                                        cx,
                                    )),
                            ),
                    )
                    .child(
                        // UI Font Scale 12px–18px
                        h_flex()
                            .p(px(14.))
                            .border_t_1()
                            .border_color(p.border_subtle)
                            .items_center()
                            .justify_between()
                            .gap(px(12.))
                            .child(
                                v_flex()
                                    .gap(px(2.))
                                    .min_w_0()
                                    .child(
                                        div()
                                            .text_size(px(13.))
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(p.foreground)
                                            .child(l.t("general-font-size")),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(12.))
                                            .text_color(p.muted_foreground)
                                            .child(l.t_with(
                                                "general-font-size-desc",
                                                &[
                                                    (
                                                        "increase",
                                                        platform_shortcut("⌘+", "Ctrl++").into(),
                                                    ),
                                                    (
                                                        "decrease",
                                                        platform_shortcut("⌘-", "Ctrl+-").into(),
                                                    ),
                                                    (
                                                        "reset",
                                                        platform_shortcut("⌘0", "Ctrl+0").into(),
                                                    ),
                                                ],
                                            )),
                                    ),
                            )
                            .child(
                                h_flex()
                                    .id("settings-font-size")
                                    .role(AccessRole::RadioGroup)
                                    .aria_label(l.t("general-font-size"))
                                    .h(px(28.))
                                    .p(px(2.))
                                    .gap(px(2.))
                                    .rounded(px(6.))
                                    .bg(p.elevated)
                                    .flex_shrink_0()
                                    .child(font_btn(12, cx))
                                    .child(font_btn(13, cx))
                                    .child(font_btn(14, cx))
                                    .child(font_btn(16, cx))
                                    .child(font_btn(18, cx)),
                            ),
                    )
                    .child(
                        h_flex()
                            .p(px(14.))
                            .border_t_1()
                            .border_color(p.border_subtle)
                            .items_center()
                            .justify_between()
                            .gap(px(12.))
                            .child(
                                v_flex()
                                    .gap(px(2.))
                                    .min_w_0()
                                    .child(
                                        div()
                                            .text_size(px(13.))
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(p.foreground)
                                            .child(l.t("general-density")),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(12.))
                                            .text_color(p.muted_foreground)
                                            .child(l.t("general-density-desc")),
                                    ),
                            )
                            .child(
                                Switch::new("general-compact-density")
                                    .small()
                                    .checked(compact)
                                    .accessibility_label(l.t("general-density"))
                                    .on_change(cx.listener(|this, checked, _, cx| {
                                        this.state.compact_density = *checked;
                                        this.persist_preferences();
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
                            .gap(px(12.))
                            .child(
                                v_flex()
                                    .gap(px(2.))
                                    .min_w_0()
                                    .child(
                                        div()
                                            .text_size(px(13.))
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(p.foreground)
                                            .child(l.t("general-perf")),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(12.))
                                            .text_color(p.muted_foreground)
                                            .child(l.t("general-perf-desc")),
                                    ),
                            )
                            .child(
                                Switch::new("general-perf-chip")
                                    .small()
                                    .checked(show_perf)
                                    .accessibility_label(l.t("general-perf"))
                                    .on_change(cx.listener(|this, checked, window, cx| {
                                        this.set_show_perf_chip(*checked, window, cx);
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
                            .gap(px(12.))
                            .child(
                                v_flex()
                                    .gap(px(2.))
                                    .min_w_0()
                                    .child(
                                        div()
                                            .text_size(px(13.))
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(p.foreground)
                                            .child(l.t("general-timestamps")),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(12.))
                                            .text_color(p.muted_foreground)
                                            .child(l.t("general-timestamps-desc")),
                                    ),
                            )
                            .child(
                                Switch::new("general-show-timestamps")
                                    .small()
                                    .checked(show_timestamps)
                                    .accessibility_label(l.t("general-timestamps"))
                                    .on_change(cx.listener(|this, checked, _, cx| {
                                        this.change_preference(
                                            shale_core::PreferenceChange::ShowTimestamps(*checked),
                                            cx,
                                        );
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
                            .gap(px(12.))
                            .child(
                                v_flex()
                                    .gap(px(2.))
                                    .min_w_0()
                                    .child(
                                        div()
                                            .text_size(px(13.))
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(p.foreground)
                                            .child("Reopen last chat at launch"),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(12.))
                                            .text_color(p.muted_foreground)
                                            .child("When off, Shale starts with a new chat."),
                                    ),
                            )
                            .child(
                                Switch::new("general-restore-last-chat")
                                    .small()
                                    .accessibility_label("Reopen last chat at launch")
                                    .checked(self.state.restore_last_conversation)
                                    .on_change(cx.listener(|this, checked, _, cx| {
                                        this.set_restore_last_conversation(*checked, cx);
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
                            .gap(px(12.))
                            .child(
                                v_flex()
                                    .gap(px(2.))
                                    .min_w_0()
                                    .child(
                                        div()
                                            .text_size(px(13.))
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(p.foreground)
                                            .child(l.t("general-auto-title")),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(12.))
                                            .text_color(p.muted_foreground)
                                            .child(l.t("general-auto-title-desc")),
                                    ),
                            )
                            .child({
                                let mode = self.state.auto_title_mode;
                                let mode_btn =
                                    |target: shale_core::AutoTitleMode,
                                     id: &'static str,
                                     cx: &mut Context<Self>| {
                                        let active = mode == target;
                                        let btn = Button::new(id)
                                            .xsmall()
                                            .label(l.t(auto_title_message_key(target)));
                                        let btn =
                                            if active { btn.primary() } else { btn.outline() }
                                        .role(AccessRole::RadioButton)
                                        .toggled(active);
                                        btn.on_click(cx.listener(move |this, _, _, cx| {
                                            this.state.auto_title_mode = target;
                                            this.state.auto_title_conversations =
                                                target != shale_core::AutoTitleMode::Off;
                                            this.persist_preferences();
                                            cx.notify();
                                        }))
                                    };
                                h_flex()
                                    .id("settings-auto-title-mode")
                                    .role(AccessRole::RadioGroup)
                                    .aria_label(l.t("general-auto-title"))
                                    .gap(px(4.))
                                    .items_center()
                                    .flex_shrink_0()
                                    .child(mode_btn(
                                        shale_core::AutoTitleMode::Off,
                                        "general-auto-title-off",
                                        cx,
                                    ))
                                    .child(mode_btn(
                                        shale_core::AutoTitleMode::ActiveModel,
                                        "general-auto-title-active",
                                        cx,
                                    ))
                                    .child(mode_btn(
                                        shale_core::AutoTitleMode::FastModel,
                                        "general-auto-title-fast",
                                        cx,
                                    ))
                            }),
                    )
                    .child(
                        h_flex()
                            .p(px(14.))
                            .border_t_1()
                            .border_color(p.border_subtle)
                            .items_center()
                            .justify_between()
                            .gap(px(12.))
                            .child(
                                v_flex()
                                    .gap(px(2.))
                                    .min_w_0()
                                    .child(
                                        div()
                                            .text_size(px(13.))
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(p.foreground)
                                            .child(l.t("general-response-wait")),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(12.))
                                            .text_color(p.muted_foreground)
                                            .child(l.t("general-response-wait-desc")),
                                    ),
                            )
                            .child({
                                let current = self.state.response_header_timeout_secs;
                                let wait_btn =
                                    |minutes: u32, id: &'static str, cx: &mut Context<Self>| {
                                        let secs = minutes * 60;
                                        let btn = Button::new(id)
                                            .xsmall()
                                            .label(format!("{minutes} min"));
                                        let btn = if current == secs {
                                            btn.primary()
                                        } else {
                                            btn.outline()
                                        }
                                    .role(AccessRole::RadioButton)
                                    .toggled(current == secs);
                                        btn.on_click(cx.listener(move |this, _, _, cx| {
                                            this.state.response_header_timeout_secs = secs;
                                            this.persist_preferences();
                                            cx.notify();
                                        }))
                                    };
                                h_flex()
                                    .id("general-response-wait")
                                    .role(AccessRole::RadioGroup)
                                    .aria_label(l.t("general-response-wait"))
                                    .gap(px(4.))
                                    .items_center()
                                    .flex_shrink_0()
                                    .child(wait_btn(2, "general-response-wait-2", cx))
                                    .child(wait_btn(5, "general-response-wait-5", cx))
                                    .child(wait_btn(10, "general-response-wait-10", cx))
                                    .child(wait_btn(30, "general-response-wait-30", cx))
                            }),
                    )
                    .child(
                        h_flex()
                            .p(px(14.))
                            .border_t_1()
                            .border_color(p.border_subtle)
                            .items_center()
                            .justify_between()
                            .gap(px(12.))
                            .child(
                                v_flex()
                                    .gap(px(2.))
                                    .min_w_0()
                                    .child(
                                        div()
                                            .text_size(px(13.))
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(p.foreground)
                                            .child("Notification duration"),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(12.))
                                            .text_color(p.muted_foreground)
                                            .child(
                                                "How long messages stay on screen. Past ones are under Recent Notifications in the Command Palette.",
                                            ),
                                    ),
                            )
                            .child(
                                h_flex()
                                    .id("general-notification-duration")
                                    .role(AccessRole::RadioGroup)
                                    .aria_label("Notification duration")
                                    .gap(px(4.))
                                    .items_center()
                                    .flex_shrink_0()
                                    .children(NotificationDuration::ALL.map(|target| {
                                        let id = match target {
                                            NotificationDuration::Standard => {
                                                "general-notification-duration-standard"
                                            }
                                            NotificationDuration::Extended => {
                                                "general-notification-duration-extended"
                                            }
                                            NotificationDuration::UntilDismissed => {
                                                "general-notification-duration-until-dismissed"
                                            }
                                        };
                                        let active = self.state.notification_duration == target;
                                        let btn = Button::new(id).xsmall().label(target.label());
                                        let btn = if active { btn.primary() } else { btn.outline() }
                                            .role(AccessRole::RadioButton)
                                            .toggled(active);
                                        btn.on_click(cx.listener(move |this, _, _, cx| {
                                            this.state.notification_duration = target;
                                            this.persist_preferences();
                                            cx.notify();
                                        }))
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
                            .gap(px(12.))
                            .child(
                                v_flex()
                                    .gap(px(2.))
                                    .min_w_0()
                                    .child(
                                        div()
                                            .text_size(px(13.))
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(p.foreground)
                                            .child("System notifications"),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(12.))
                                            .text_color(p.muted_foreground)
                                            .child(
                                                "While another app is in front, tell me when a reply or Arena run ends or a tool needs approval. Never includes message text.",
                                            ),
                                    )
                                    .child(
                                        div()
                                            .id("system-notifications-help")
                                            .test_support()
                                            .a11y_static_text(SYSTEM_NOTIFICATIONS_HELP)
                                            .text_size(px(12.))
                                            .text_color(p.muted_foreground)
                                            .child(SYSTEM_NOTIFICATIONS_HELP),
                                    ),
                            )
                            .child(
                                Switch::new("general-system-notifications")
                                    .small()
                                    .accessibility_label("System notifications")
                                    .checked(self.state.system_notifications)
                                    .on_change(cx.listener(|this, checked, _, cx| {
                                        this.state.system_notifications = *checked;
                                        this.persist_preferences();
                                        cx.notify();
                                    })),
                            ),
                    ),
            )
            .child({
                let update_result = self.state.update_check_result.clone();
                let status_color = match &update_result {
                    Some(UpdateCheckStatus::UpToDate { .. }) => p.success,
                    Some(UpdateCheckStatus::UpdateAvailable { .. }) => p.primary,
                    Some(UpdateCheckStatus::Error { .. }) => p.danger,
                    None => p.muted_foreground,
                };
                let release_meta = match &update_result {
                    Some(UpdateCheckStatus::UpdateAvailable {
                        tag,
                        release_url,
                        release_notes,
                        ..
                    }) => Some((tag.clone(), release_url.clone(), release_notes.clone())),
                    _ => None,
                };

                v_flex()
                    .id("settings-update-card")
                    .role(AccessRole::Group)
                    .test_support()
                    .aria_label(l.t("general-updates-label"))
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
                            .child(
                                v_flex()
                                    .gap(px(3.))
                                    .min_w_0()
                                    .flex_1()
                                    .child(
                                        h_flex()
                                            .gap(px(8.))
                                            .items_center()
                                            .child(
                                                div()
                                                    .text_size(px(13.))
                                                    .font_weight(FontWeight::SEMIBOLD)
                                                    .text_color(p.foreground)
                                                    .child(l.t("general-updates")),
                                            )
                                            .child(
                                                div()
                                                    .text_size(px(11.))
                                                    .font_weight(FontWeight::MEDIUM)
                                                    .font_family(mono.clone())
                                                    .font_features(tabular_mono_features())
                                                    .text_color(p.tertiary)
                                                    .child("v0.1.0"),
                                            ),
                                    )
                                    .child(
                                        div()
                                            .id("settings-update-status-text")
                                            .test_support()
                                            .a11y_static_text(
                                                update_status.clone().unwrap_or_else(|| {
                                                    l.t("general-updates-local")
                                                }),
                                            )
                                            .text_size(px(12.))
                                            .text_color(status_color)
                                            .child(update_status.unwrap_or_else(|| {
                                                l.t("general-updates-local-desc")
                                            })),
                                    ),
                            )
                            .child(
                                Button::new("settings-check-updates-btn")
                                    .outline()
                                    .small()
                                    .icon(IconName::RefreshCw)
                                    .label(l.t("general-updates-check"))
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.state.update_check_result = None;
                                        this.state.update_check_status = Some(
                                            "Checking GitHub releases (SHA-256 verified)...".into(),
                                        );
                                        this.emit_command(AppCommand::CheckForUpdates);
                                        cx.notify();
                                    })),
                            ),
                    )
                    .when_some(release_meta, |this, (tag, release_url, notes)| {
                        this.child(
                            v_flex()
                                .id("settings-update-available-banner")
                                .role(AccessRole::Group)
                                .test_support()
                                .aria_label(l.t_with(
                                    "general-updates-available",
                                    &[("tag", tag.as_str().into())],
                                ))
                                .p(px(10.))
                                .gap(px(4.))
                                .rounded(px(6.))
                                .bg(p.primary.opacity(0.10))
                                .border_1()
                                .border_color(p.primary.opacity(0.35))
                                .child(
                                    h_flex()
                                        .gap(px(6.))
                                        .items_center()
                                        .child(
                                            div()
                                                .text_size(px(11.5))
                                                .font_weight(FontWeight::SEMIBOLD)
                                                .font_family(mono.clone())
                                                .text_color(p.primary_on_tint)
                                                .child(l.t_with(
                                                    "general-updates-release",
                                                    &[("tag", tag.as_str().into())],
                                                )),
                                        )
                                        .child(
                                            div()
                                                .text_size(px(11.))
                                                .font_family(mono)
                                                .text_color(p.muted_foreground)
                                                .truncate()
                                                .child(release_url),
                                        ),
                                )
                                .when(!notes.trim().is_empty(), |el| {
                                    el.child(
                                        div()
                                            .text_size(px(11.5))
                                            .text_color(p.muted_foreground)
                                            .child(notes),
                                    )
                                }),
                        )
                    })
            })
            // Last, because it is by far the tallest card of the page.
            .child(self.render_voice_settings(cx))
    }

    /// Lists every warning of the last import, or nothing when there was none.
    ///
    /// An import can produce thousands of warnings, so a long list is virtualized.
    fn render_import_warnings(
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

    fn render_settings_data(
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
                                        "Index local Markdown, code, and notes folders with built-in lexical BM25 + hashed feature-vector citations (plus optional Ollama / OpenAI-compatible semantic embeddings). Folder switches here set the default for every chat; use the composer or Inspector to change one chat.",
                                    ),
                            ),
                    )
                    .child(
                        Switch::new("settings-rag-global-toggle")
                            .small()
                            .checked(self.state.knowledge_rag_enabled)
                            .label("RAG")
                            .accessibility_label("Local Knowledge Base (RAG)")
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
            );

        if !self.state.knowledge_folders.is_empty() {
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
                                    .accessibility_label(format!("Remove knowledge folder {name}"))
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
                            .accessibility_label("Semantic Embeddings")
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
                    .child("Import External IDE / App Config"),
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
                            "{app}: imported {mcp_n} MCP servers & {prov_n} providers"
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
                            .label("Export Markdown")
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
            .aria_label("Data and Portability")
            .w_full()
            .gap(px(16.))
            .child(settings_page_heading(
                "Data & Portability",
                "Stored on this computer · Zero telemetry. Index local docs, migrate from 8 chat formats & 5 IDE configs, and export safely.",
                p,
            ))
            .child(knowledge_card)
            .child(migration_cards)
            .child(export_card)
            .child(self.render_database_backup_card(p, cx))
            .child(self.render_library_card(cx))
            .child(self.render_sync_card(cx))
    }

    /// Opt-in multi-device sync: setup form while off, status and controls while on.
    fn render_sync_card(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let p = ShalePalette::from_app(cx);
        let status = &self.state.sync_status;
        let note = |text: SharedString| {
            div()
                .text_size(px(12.))
                .text_color(p.muted_foreground)
                .child(text)
        };
        let passphrase_field = || {
            Input::new(self.sync_passphrase_input())
                .id("settings-sync-passphrase-input")
                .small()
                .aria_label("Sync passphrase")
        };

        let card = v_flex()
            .id("settings-sync-card")
            .test_support()
            .role(AccessRole::Group)
            .aria_label("Multi-device sync")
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
                    .child("Multi-Device Sync"),
            );

        let Some(folder) = status.folder_path.clone() else {
            return card
                .child(note(
                    "Off by default. Keeps chats, folders, presets, prompts, and general settings in step through a folder you own (Dropbox, iCloud Drive, Syncthing). Files are encrypted with your passphrase before they are written. API keys and MCP servers are never synced."
                        .into(),
                ))
                .child(
                    Input::new(self.sync_folder_input())
                        .id("settings-sync-folder-input")
                        .small()
                        .aria_label("Sync folder path"),
                )
                .child(
                    h_flex()
                        .w_full()
                        .gap(px(8.))
                        .items_center()
                        .child(div().flex_1().min_w_0().child(passphrase_field()))
                        .child(
                            Button::new("settings-sync-enable-btn")
                                .primary()
                                .small()
                                .label("Turn on sync")
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.submit_enable_sync(window, cx);
                                })),
                        ),
                )
                .child(note(
                    "Use the same folder and passphrase on every device. A forgotten passphrase cannot be recovered."
                        .into(),
                ));
        };

        let state_text = if status.in_progress {
            "Syncing...".to_owned()
        } else {
            match status.last_synced_at {
                Some(at) => format!("Last synced {}", at.format("%Y-%m-%d %H:%M UTC")),
                None => "Not synced yet".to_owned(),
            }
        };
        let state_text = if status.waiting_devices > 0 && !status.in_progress {
            format!("{state_text}. Waiting for files from other devices to arrive.")
        } else {
            state_text
        };
        card.child(note(folder.into()))
            .child(
                div()
                    .id("settings-sync-status")
                    .test_support()
                    .a11y_static_text(state_text.clone())
                    .text_size(px(12.))
                    .text_color(p.foreground)
                    .child(state_text),
            )
            .when_some(status.problem.clone(), |this, problem| {
                this.child(
                    div()
                        .id("settings-sync-problem")
                        .test_support()
                        .a11y_static_text(problem.clone())
                        .text_size(px(12.))
                        .text_color(p.danger)
                        .child(problem),
                )
                .child(
                    h_flex()
                        .w_full()
                        .gap(px(8.))
                        .items_center()
                        .child(div().flex_1().min_w_0().child(passphrase_field()))
                        .child(
                            Button::new("settings-sync-unlock-btn")
                                .outline()
                                .small()
                                .label("Enter passphrase again")
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.submit_enable_sync(window, cx);
                                })),
                        ),
                )
            })
            .child(
                h_flex()
                    .gap(px(8.))
                    .child(
                        Button::new("settings-sync-now-btn")
                            .primary()
                            .small()
                            .icon(IconName::RefreshCw)
                            .label("Sync now")
                            .disabled(status.in_progress)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.emit_command(AppCommand::SyncNow);
                                cx.notify();
                            })),
                    )
                    .child(
                        Button::new("settings-sync-disable-btn")
                            .outline()
                            .small()
                            .label("Turn off sync")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.emit_command(AppCommand::DisableSync);
                                cx.notify();
                            })),
                    ),
            )
    }

    /// Backup and restore of the whole database. A restore is confirmed here and happens at
    /// the next start.
    fn render_database_backup_card(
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
                    .child("Database Backup"),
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
                            .label("Back Up Database")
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
                            .label("Restore Backup…")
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
                                .label("Restore at Next Start")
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
                            .label("Cancel Restore")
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

fn import_summary_text(summary: &shale_core::ImportSummary) -> String {
    let mut text = format!(
        "Imported {} chats ({} messages) from {}",
        summary.conversations_imported, summary.messages_imported, summary.format
    );
    if summary.messages_merged > 0 {
        text.push_str(&format!(
            ", merged {} new messages into existing chats",
            summary.messages_merged
        ));
    }
    if summary.skipped > 0 {
        text.push_str(&format!(", skipped {}", summary.skipped));
    }
    text
}

fn theme_tile_id(name: &str) -> &'static str {
    match name {
        "Shale Dark" => "theme-tile-dark",
        "Shale Light" => "theme-tile-light",
        "Shale High-Contrast Dark" => "theme-tile-high-contrast-dark",
        "Shale High-Contrast Light" => "theme-tile-high-contrast-light",
        "Catppuccin Mocha" => "theme-tile-catppuccin-mocha",
        "Gruvbox Dark" => "theme-tile-gruvbox-dark",
        "Tokyo Night" => "theme-tile-tokyo-night",
        "Rosé Pine Dawn" => "theme-tile-rose-pine-dawn",
        _ => "theme-tile-custom",
    }
}

/// Sentence about where secrets are kept, with a warning icon while they are
/// kept for this session only. The text keeps its normal color, because the
/// warning color is too faint for small text in light themes.
fn secret_storage_text(
    id: &'static str,
    text: &'static str,
    size: Pixels,
    color: Hsla,
    session_only: bool,
    p: ShalePalette,
) -> impl IntoElement {
    h_flex()
        .w_full()
        .min_w_0()
        .gap(px(6.))
        .items_start()
        .when(session_only, |this| {
            this.child(
                Icon::new(IconName::TriangleAlert)
                    .xsmall()
                    .mt(px(2.))
                    .flex_shrink_0()
                    .text_color(p.warning),
            )
        })
        .child(
            div()
                .id(id)
                .test_support()
                .a11y_static_text(text)
                .flex_1()
                .min_w_0()
                .text_size(size)
                .text_color(color)
                .child(text),
        )
}

/// Button inside a masked field that shows or hides its value.
///
/// Replaces `Input::mask_toggle()`, whose 10.5px button leaves the rest of the field, which is a
/// target of its own, right next to the icon.
fn secret_visibility_toggle(input: &gpui_kit::Entity<InputState>, cx: &gpui_kit::App) -> Button {
    let masked = input.read(cx).presentation().is_masked();
    let input = input.clone();
    Button::new("toggle-secret-visibility")
        .ghost()
        .xsmall()
        .min_w(MIN_POINTER_TARGET)
        .min_h(MIN_POINTER_TARGET)
        .tab_stop(false)
        .icon(if masked {
            IconName::Eye
        } else {
            IconName::EyeOff
        })
        .accessibility_label(if masked { "Show secret" } else { "Hide secret" })
        .on_click(move |_, window, cx| {
            input.update(cx, |input, cx| input.toggle_masked(window, cx));
        })
}

fn settings_page_heading(
    title: impl Into<SharedString>,
    subtitle: impl Into<SharedString>,
    p: ShalePalette,
) -> impl IntoElement {
    v_flex()
        .min_w_0()
        .max_w_full()
        .gap(px(4.))
        .child(
            div()
                .min_w_0()
                .text_size(px(18.))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(p.foreground)
                .child(title.into()),
        )
        .child(
            div()
                .min_w_0()
                .text_size(px(12.5))
                .text_color(p.muted_foreground)
                .child(subtitle.into()),
        )
}

fn auto_title_message_key(mode: AutoTitleMode) -> &'static str {
    match mode {
        AutoTitleMode::Off => "general-auto-title-off",
        AutoTitleMode::ActiveModel => "general-auto-title-active",
        AutoTitleMode::FastModel => "general-auto-title-fast",
    }
}

fn settings_labeled_field(
    label_id: &'static str,
    label: &'static str,
    p: ShalePalette,
    control: impl IntoElement,
) -> gpui_kit::Div {
    v_flex()
        .min_w_0()
        .gap(px(4.))
        .child(
            div()
                .id(label_id)
                .test_support()
                .a11y_static_text(label)
                .min_w_0()
                .text_size(px(11.))
                .font_weight(FontWeight::MEDIUM)
                .text_color(p.muted_foreground)
                .truncate()
                .child(label),
        )
        .child(div().w_full().min_w_0().child(control))
}

fn theme_preview_tile(
    id: &'static str,
    tokens: &ShaleThemeTokens,
    selected: bool,
    l: UiLocale,
    p: ShalePalette,
) -> gpui_kit::Stateful<gpui_kit::Div> {
    let bg = core_rgba_to_hsla(tokens.background);
    let sidebar = core_rgba_to_hsla(tokens.surface);
    let elevated = core_rgba_to_hsla(tokens.elevated_surface);
    let accent = core_rgba_to_hsla(tokens.accent);
    let fg = core_rgba_to_hsla(tokens.text);
    let syn_kw = core_rgba_to_hsla(tokens.syntax.keyword);
    let syn_str = core_rgba_to_hsla(tokens.syntax.string);
    let appearance_badge = match tokens.appearance {
        ThemeAppearance::Dark => l.t("appearance-dark"),
        ThemeAppearance::Light => l.t("appearance-light"),
    };

    div()
        .id(id)
        .cursor_pointer()
        .tab_index(0)
        .shale_focus_ring_shadow_only(p)
        .flex_1()
        .min_w(px(180.))
        .rounded(px(8.))
        .border_2()
        .border_color(if selected { p.primary } else { p.border })
        .bg(p.surface)
        .overflow_hidden()
        .child(
            // Live mini-window preview (sidebar + message prose + syntax code strip + accent button)
            h_flex()
                .h(px(90.))
                .w_full()
                .bg(bg)
                .child(
                    v_flex()
                        .w(px(54.))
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
                                .bg(fg.opacity(0.32)),
                        )
                        .child(
                            div()
                                .w(px(26.))
                                .h(px(3.))
                                .rounded_full()
                                .bg(fg.opacity(0.20)),
                        )
                        .child(
                            div()
                                .mt(px(8.))
                                .w(px(30.))
                                .h(px(3.))
                                .rounded_full()
                                .bg(accent.opacity(0.55)),
                        ),
                )
                .child(
                    v_flex()
                        .flex_1()
                        .min_w_0()
                        .p(px(10.))
                        .gap(px(6.))
                        .child(
                            div()
                                .w(px(84.))
                                .h(px(5.))
                                .rounded_full()
                                .bg(fg.opacity(0.65)),
                        )
                        .child(
                            div()
                                .w(px(112.))
                                .h(px(4.))
                                .rounded_full()
                                .bg(fg.opacity(0.28)),
                        )
                        .child(
                            // Mini syntax code preview pill
                            h_flex()
                                .h(px(14.))
                                .px(px(5.))
                                .gap(px(4.))
                                .rounded(px(4.))
                                .bg(elevated)
                                .items_center()
                                .child(div().w(px(18.)).h(px(3.)).rounded_full().bg(syn_kw))
                                .child(div().w(px(28.)).h(px(3.)).rounded_full().bg(syn_str))
                                .child(
                                    div()
                                        .w(px(16.))
                                        .h(px(3.))
                                        .rounded_full()
                                        .bg(fg.opacity(0.35)),
                                ),
                        )
                        .child(
                            h_flex()
                                .mt(px(4.))
                                .gap(px(5.))
                                .items_center()
                                .child(div().w(px(36.)).h(px(10.)).rounded(px(3.)).bg(accent))
                                .child(div().w(px(8.)).h(px(8.)).rounded_full().bg(syn_kw))
                                .child(div().w(px(8.)).h(px(8.)).rounded_full().bg(syn_str)),
                        ),
                ),
        )
        .child(
            h_flex()
                .h(px(34.))
                .px(px(10.))
                .border_t_1()
                .border_color(p.border_subtle)
                .items_center()
                .justify_between()
                .gap(px(6.))
                .child(
                    h_flex()
                        .gap(px(6.))
                        .items_center()
                        .min_w_0()
                        .child(div().w(px(8.)).h(px(8.)).rounded_full().bg(accent))
                        .child(
                            div()
                                .text_size(px(12.))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(p.foreground)
                                .truncate()
                                .child(tokens.name.clone()),
                        ),
                )
                .child(
                    h_flex()
                        .gap(px(5.))
                        .items_center()
                        .flex_shrink_0()
                        .child(
                            div()
                                .px(px(5.))
                                .py(px(1.))
                                .rounded(px(4.))
                                .bg(p.elevated)
                                .text_size(px(11.))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(p.tertiary)
                                .whitespace_nowrap()
                                .child(appearance_badge),
                        )
                        .when(selected, |this| {
                            this.child(
                                Icon::new(IconName::CircleCheck)
                                    .xsmall()
                                    .text_color(p.primary),
                            )
                        }),
                ),
        )
}

#[cfg(test)]
mod import_summary_tests {
    use super::import_summary_text;

    #[test]
    fn import_summary_leaves_the_reasons_to_the_warning_list() {
        let mut summary = shale_core::ImportSummary {
            format: "Shale JSON".into(),
            conversations_imported: 0,
            messages_imported: 0,
            merged_conversations: vec![],
            messages_merged: 0,
            skipped: 1,
            warnings: vec!["skipped chat \"A\":\n its message ids are used".into()],
        };
        assert_eq!(
            import_summary_text(&summary),
            "Imported 0 chats (0 messages) from Shale JSON, skipped 1"
        );
        // The notification has no list, so it names the first reasons.
        assert_eq!(
            summary.details().as_deref(),
            Some("• skipped chat \"A\": its message ids are used")
        );

        summary.warnings = vec!["é".repeat(500); 6];
        let text = summary.details().unwrap();
        assert!(text.ends_with("• and 2 more"));
        assert!(text.chars().count() < 1_100);
    }
}
