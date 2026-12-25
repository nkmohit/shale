//! Built-in web search controls: composer toggle, settings card, and their handlers.

use crate::views::a11y::{AccessRole, AccessibleElementExt as _};
use gpui_kit::TestSupportExt as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::Input;
use gpui_kit::component::switch::Switch;
use gpui_kit::component::{
    Disableable as _, Icon, IconName, Selectable as _, Sizable as _, h_flex, v_flex,
};
use gpui_kit::{Context, FontWeight, IntoElement, Window, div, prelude::*, px};
use shale_core::mcp::scoped_tool_key;
use shale_core::{
    AppCommand, BUILTIN_WEB_SERVER_ID, NotificationLevel, ProviderKind, SecretKey, WEB_FETCH_TOOL,
    WEB_SEARCH_TOOL, WebSearchBackend, late_keychain_note,
};

use crate::state::DeleteTarget;
use crate::theme::{ShaleFocusRingExt as _, ShalePalette, UiFontScale, text_tooltip};
use crate::views::{ShaleRootView, keyed_focus_handle};

/// Explains what the composer toggle does, including who pays and who approves.
fn web_toggle_hint(provider_search: bool) -> &'static str {
    if provider_search {
        "Provider search is on: Claude 4.5 and later search through Anthropic. Anthropic bills each search and runs it without asking you. Shale's cost figures do not include these charges. Turn it off in Settings → MCP Servers → Web Search."
    } else {
        "Lets the model search the web and open pages. Each call asks for your approval unless you chose Always allow."
    }
}

/// Says where the selected service's API key is, or would be, kept.
///
/// `volatile` tells that the OS keychain is not in use at all.
fn key_storage_hint(has_key: bool, session_only: bool, volatile: bool) -> &'static str {
    match (has_key, volatile) {
        (true, false) if session_only => {
            "API key kept in memory for this session only, because no default keyring was created. It is lost when Shale quits. Save it again to create one."
        }
        (true, false) => "API key stored in the OS keychain.",
        (true, true) => {
            concat!(
                "API key kept in memory for this session only. The OS keychain is unavailable, so the key is lost when Shale quits. ",
                late_keychain_note!()
            )
        }
        (false, false) => "No API key stored yet. It will be stored in the OS keychain.",
        (false, true) => {
            concat!(
                "No API key for this session. The OS keychain is unavailable, so a key saved earlier cannot be read and a new one is kept for this session only. ",
                late_keychain_note!()
            )
        }
    }
}

impl ShaleRootView {
    /// Icon-only toggle so it stays visible in narrow composer toolbars.
    pub(super) fn render_composer_web_toggle(
        &self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let p = ShalePalette::from_app(cx);
        let ui = UiFontScale::from_app(cx);
        let enabled = self.state.web_search.enabled;
        let label = if enabled {
            "Web search enabled"
        } else {
            "Web search disabled"
        };
        let provider_search = self.state.web_search.prefer_native
            && self.state.active_provider == ProviderKind::Anthropic;
        let hint = format!("{label}. {}", web_toggle_hint(provider_search));
        let focus = keyed_focus_handle("focus-composer-web-toggle", window, cx);
        div()
            .id("composer-web-toggle")
            .test_support()
            .a11y_toggle_button(enabled)
            .aria_label(label)
            .aria_description(web_toggle_hint(provider_search))
            .tooltip(text_tooltip(hint))
            .track_focus(&focus)
            .tab_index(0)
            .tab_stop(true)
            .cursor_pointer()
            .size(ui.px(24.))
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
            let raw = self
                .ensure_web_search_key_input(window, cx)
                .read(cx)
                .value()
                .trim()
                .to_owned();
            if raw.is_empty() {
                return;
            }
            self.emit_command(AppCommand::SaveWebSearchKey {
                backend,
                api_key: SecretKey::new(raw),
            });
            self.clear_web_search_key_input(window, cx);
        } else {
            self.state.web_search.searxng_url = self
                .ensure_web_search_url_input(window, cx)
                .read(cx)
                .value()
                .to_string();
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
        if let Some(input) = &self.web_search_key_input {
            input.update(cx, |input, cx| input.set_value("", window, cx));
        }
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

        let mut backends = h_flex()
            .id("settings-web-search-backends")
            .role(AccessRole::RadioGroup)
            .aria_label("Search service")
            .gap(px(6.))
            .flex_wrap();
        for &backend in WebSearchBackend::ALL {
            backends = backends.child(
                Button::new(("settings-web-search-backend", backend as usize))
                    .outline()
                    .xsmall()
                    .label(backend.label())
                    .role(AccessRole::RadioButton)
                    .toggled(backend == selected)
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
            Input::new(self.web_search_key_input())
                .id("settings-web-search-key-input")
                .aria_label(format!("{} API key", selected.label()))
        } else {
            Input::new(self.web_search_url_input())
                .id("settings-web-search-url-input")
                .aria_label("SearXNG instance URL")
        };

        // Unlike an MCP server, these tools cannot be deleted to drop a grant.
        let granted_tools = [WEB_SEARCH_TOOL, WEB_FETCH_TOOL]
            .into_iter()
            .filter_map(|tool| {
                let key = scoped_tool_key(BUILTIN_WEB_SERVER_ID, tool);
                let text = if self.state.always_allow_tools.contains(&key) {
                    format!("{tool} is always allowed and runs without asking.")
                } else if self.state.unsaved_always_allow_revocations.contains(&key) {
                    format!(
                        "{tool} asks again, but this could not be saved. It may be always \
                         allowed again after a restart."
                    )
                } else {
                    return None;
                };
                Some((tool, text))
            })
            .map(|(tool, text)| {
                h_flex()
                    .items_center()
                    .justify_between()
                    .gap(px(8.))
                    .child(
                        div()
                            .min_w_0()
                            .text_size(px(11.5))
                            .text_color(p.muted_foreground)
                            .child(text),
                    )
                    .child(
                        Button::new((
                            "settings-web-search-revoke",
                            usize::from(tool == WEB_FETCH_TOOL),
                        ))
                        .outline()
                        .xsmall()
                        .label("Ask every time")
                        .accessibility_label(format!("Ask every time before {tool} runs"))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.revoke_tool_always_allow(BUILTIN_WEB_SERVER_ID, tool, cx);
                        })),
                    )
            })
            .collect::<Vec<_>>();

        v_flex()
            .id("settings-web-search-card")
            .test_support()
            .role(AccessRole::Group)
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
                                    .child("Web search"),
                            )
                            .child(
                                div()
                                    .text_size(px(12.))
                                    .text_color(p.muted_foreground)
                                    .child("Built-in search and page fetch tools for any model that supports tools. Each call asks for your approval unless you chose Always allow. Provider search below never asks."),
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
                                .label("Remove API key")
                                .accessibility_label(format!(
                                    "Remove API key for {}",
                                    selected.label()
                                ))
                                .tooltip(format!("Remove API key for {}", selected.label()))
                                .disabled(!has_key)
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.request_delete(
                                        DeleteTarget::WebSearchKey { backend: selected },
                                        selected.label(),
                                        window,
                                        cx,
                                    );
                                })),
                        )
                    }),
            )
            .when(needs_key, |card| {
                let volatile = self.state.secret_store_volatile;
                let session_only =
                    volatile || self.state.session_only_web_search_keys.contains(&selected);
                let hint = key_storage_hint(has_key, session_only, volatile);
                card.child(
                    div()
                        .id("settings-web-search-key-storage")
                        .test_support()
                        .a11y_static_text(hint)
                        .text_size(px(11.5))
                        .text_color(if session_only {
                            p.warning
                        } else {
                            p.muted_foreground
                        })
                        .child(hint),
                )
            })
            .children(granted_tools)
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
                            .child("Use the provider's own search when available (Claude 4.5 and later on the Anthropic API). The provider bills each search and runs it without asking you. Shale's cost figures do not include these charges."),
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

#[cfg(test)]
mod tests {
    use super::web_toggle_hint;

    #[test]
    fn toggle_hint_says_when_searches_are_billed_and_unapproved() {
        let provider = web_toggle_hint(true);
        assert!(provider.contains("bills each search") && provider.contains("without asking"));
        assert!(provider.contains("cost figures do not include"));
        assert!(web_toggle_hint(false).contains("asks for your approval"));
    }
}
