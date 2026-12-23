//! Built-in web search controls: composer toggle, settings card, and their handlers.

use gpui_kit::TestSupportExt as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::Input;
use gpui_kit::component::switch::Switch;
use gpui_kit::component::{
    Disableable as _, Icon, IconName, Selectable as _, Sizable as _, h_flex, v_flex,
};
use gpui_kit::{Context, FontWeight, IntoElement, Window, div, prelude::*, px};
use shale_core::{AppCommand, NotificationLevel, SecretKey, WebSearchBackend};

use crate::theme::{ShaleFocusRingExt as _, ShalePalette, text_tooltip};
use crate::views::{ShaleRootView, keyed_focus_handle};

impl ShaleRootView {
    /// Icon-only toggle so it stays visible in narrow composer toolbars.
    pub(super) fn render_composer_web_toggle(
        &self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let p = ShalePalette::from_app(cx);
        let enabled = self.state.web_search.enabled;
        let label = if enabled {
            "Web search enabled"
        } else {
            "Web search disabled"
        };
        let focus = keyed_focus_handle("focus-composer-web-toggle", window, cx);
        div()
            .id("composer-web-toggle")
            .test_support()
            .aria_label(label)
            .tooltip(text_tooltip(format!(
                "{label}. Lets the model search the web and open pages."
            )))
            .track_focus(&focus)
            .tab_index(0)
            .tab_stop(true)
            .cursor_pointer()
            .size(px(24.))
            .rounded_md()
            .border_1()
            .border_color(if enabled {
                p.primary.opacity(0.35)
            } else {
                p.border_subtle
            })
            .when(enabled, |this| this.bg(p.primary.opacity(0.10)))
            .hover(|s| s.bg(p.sidebar_hover))
            .active(|s| s.bg(p.elevated))
            .shale_focus_ring(p)
            .flex()
            .items_center()
            .justify_center()
            .flex_shrink_0()
            .on_click(cx.listener(|this, _, _, cx| {
                this.set_web_search_enabled(!this.state.web_search.enabled, cx);
            }))
            .child(Icon::new(IconName::Globe).xsmall().text_color(if enabled {
                p.primary
            } else {
                p.muted_foreground
            }))
    }

    /// Turns the built-in web tools on or off for outgoing messages and persists it.
    fn set_web_search_enabled(&mut self, enabled: bool, cx: &mut Context<Self>) {
        self.state.web_search.enabled = enabled;
        self.persist_preferences();
        cx.notify();
    }

    /// Saves the SearXNG URL, or stores the typed API key for a keyed backend.
    fn save_web_search_backend(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let backend = self.state.web_search.backend;
        if backend.keychain_account().is_some() {
            let raw = self.web_search_key_input.read(cx).value().trim().to_owned();
            if raw.is_empty() {
                return;
            }
            self.emit_command(AppCommand::SaveWebSearchKey {
                backend,
                api_key: SecretKey::new(raw),
            });
            self.clear_web_search_key_input(window, cx);
        } else {
            self.state.web_search.searxng_url =
                self.web_search_url_input.read(cx).value().to_string();
            self.state.web_search.sanitize();
            self.persist_preferences();
            self.state.push_notification(
                NotificationLevel::Success,
                "Web search settings saved",
                "The SearXNG instance will be used for the next search.",
            );
        }
        cx.notify();
    }

    fn clear_web_search_key_input(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.web_search_key_input
            .update(cx, |input, cx| input.set_value("", window, cx));
    }

    pub(super) fn render_web_search_settings_card(
        &self,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let p = ShalePalette::from_app(cx);
        let config = &self.state.web_search;
        let selected = config.backend;
        let needs_key = selected.keychain_account().is_some();
        let has_key = self.state.web_search_keys.contains(&selected);

        let mut backends = h_flex().gap(px(6.)).flex_wrap();
        for &backend in WebSearchBackend::ALL {
            backends = backends.child(
                Button::new(("settings-web-search-backend", backend as usize))
                    .outline()
                    .xsmall()
                    .label(backend.label())
                    .selected(backend == selected)
                    .on_click(cx.listener(move |this, _, window, cx| {
                        // A key typed for one service must not be saved for another.
                        this.clear_web_search_key_input(window, cx);
                        this.state.web_search.backend = backend;
                        this.persist_preferences();
                        cx.notify();
                    })),
            );
        }

        let credential_input = if needs_key {
            Input::new(&self.web_search_key_input)
                .id("settings-web-search-key-input")
                .aria_label(format!("{} API key", selected.label()))
        } else {
            Input::new(&self.web_search_url_input)
                .id("settings-web-search-url-input")
                .aria_label("SearXNG instance URL")
        };

        v_flex()
            .id("settings-web-search-card")
            .test_support()
            .aria_label("Web search settings")
            .w_full()
            .p(px(14.))
            .gap(px(10.))
            .rounded(px(8.))
            .border_1()
            .border_color(p.border)
            .bg(p.surface)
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
                                    .text_size(px(13.5))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(p.foreground)
                                    .child("Web Search"),
                            )
                            .child(
                                div()
                                    .text_size(px(12.))
                                    .text_color(p.muted_foreground)
                                    .child("Built-in search and page fetch tools for any model that supports tools. Each call asks for your approval."),
                            ),
                    )
                    .child(
                        Switch::new("settings-web-search-toggle")
                            .small()
                            .checked(config.enabled)
                            .label("Enabled")
                            .on_change(cx.listener(|this, checked, _, cx| {
                                this.set_web_search_enabled(*checked, cx);
                            })),
                    ),
            )
            .child(backends)
            .child(
                h_flex()
                    .w_full()
                    .gap(px(8.))
                    .items_center()
                    .child(div().flex_1().min_w_0().child(credential_input.small()))
                    .child(
                        Button::new("settings-web-search-save-btn")
                            .small()
                            .label("Save")
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.save_web_search_backend(window, cx);
                            })),
                    )
                    .when(needs_key, |row| {
                        row.child(
                            Button::new("settings-web-search-clear-key-btn")
                                .ghost()
                                .danger()
                                .small()
                                .label("Clear key")
                                .disabled(!has_key)
                                .on_click(cx.listener(move |this, _, _, _| {
                                    this.emit_command(AppCommand::DeleteWebSearchKey {
                                        backend: selected,
                                    });
                                })),
                        )
                    }),
            )
            .when(needs_key, |card| {
                card.child(
                    div()
                        .text_size(px(11.5))
                        .text_color(p.muted_foreground)
                        .child(if has_key {
                            "API key stored in the OS keychain."
                        } else {
                            "No API key stored yet."
                        }),
                )
            })
            .child(
                h_flex()
                    .items_center()
                    .justify_between()
                    .gap(px(8.))
                    .child(
                        div()
                            .min_w_0()
                            .text_size(px(11.5))
                            .text_color(p.muted_foreground)
                            .child("Use the provider's own search when available (Claude on the Anthropic API). It runs on the provider's servers without per-call approval, and the provider bills each search."),
                    )
                    .child(
                        Switch::new("settings-web-search-native-toggle")
                            .small()
                            .checked(config.prefer_native)
                            .label("Provider search")
                            .on_change(cx.listener(|this, checked, _, cx| {
                                this.state.web_search.prefer_native = *checked;
                                this.persist_preferences();
                                cx.notify();
                            })),
                    ),
            )
    }
}
