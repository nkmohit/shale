//! Per-message Inspector summary and redacted outgoing provider request tab.

use gpui_kit::TestSupportExt as _;
use gpui_kit::base::Disableable as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::tag::Tag;
use gpui_kit::component::{IconName, Sizable as _, h_flex, v_flex};
use gpui_kit::{
    AnyElement, ClipboardItem, Context, FontWeight, InteractiveElement as _, IntoElement,
    KeyDownEvent, ParentElement as _, Pixels, SharedString, Styled as _, Window, div, prelude::*,
    px,
};
use shale_core::{
    AppCommand, Message, MessageId, MessageRequestSnapshot, RequestRoundSnapshot, Role,
};

use crate::state::{InspectedRequestState, InspectorTab};
use crate::theme::{
    ShaleFocusRingExt as _, ShalePalette, count_label, format_number, format_usd,
    tabular_mono_features, text_tooltip,
};
use crate::views::a11y::{AccessRole, AccessibleElementExt as _};
use crate::views::root_keyboard::{arrow_key_step, wrapping_step};
use crate::views::thread::format_tokens_per_sec;
use crate::views::{ShaleRootView, keyed_focus_handle};

const INSPECTOR_TABS: [(&str, &str, InspectorTab); 3] = [
    ("inspector-tab-overview", "Overview", InspectorTab::Overview),
    ("inspector-tab-message", "Message", InspectorTab::Message),
    ("inspector-tab-request", "Request", InspectorTab::Request),
];

/// Formats millisecond durations compactly (`120 ms`, `1.85 s`).
#[must_use]
pub(crate) fn format_duration_ms(ms: u64) -> String {
    if ms >= 1_000 {
        format!("{:.2} s", ms as f64 / 1_000.0)
    } else {
        format!("{} ms", format_number(ms))
    }
}

/// Formats a message's single-turn cost using its recorded usage and pricing metadata.
#[must_use]
pub(crate) fn format_message_cost(msg: &Message) -> String {
    match msg.estimated_cost_usd() {
        Some(cost) => format_usd(cost),
        None if msg.usage.is_some() => "Unknown".to_owned(),
        None => "—".to_owned(),
    }
}

impl ShaleRootView {
    /// Pins `message_id` in the Inspector, opens the panel if collapsed, switches to `tab`,
    /// and triggers lazy loading of its redacted request snapshot when viewing Request.
    pub fn select_inspected_message(
        &mut self,
        message_id: MessageId,
        tab: InspectorTab,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        let changed = self.state.inspected_message_id != Some(message_id);
        let tab_changed = self.state.inspector_tab != tab;
        let was_collapsed = self.effective_inspector_collapsed(window);
        self.state.inspected_message_id = Some(message_id);
        if changed {
            self.state.inspected_request_round = 0;
            self.state.inspected_request_copied_id = None;
        }
        self.state.inspector_tab = tab;
        if was_collapsed {
            let vw: f32 = window.viewport_size().width.into();
            self.state.toggle_inspector_for_width(vw);
            self.persist_preferences();
        }
        if tab_changed || was_collapsed {
            self.state.announce_inspector_tab(tab);
        }
        self.maybe_load_inspected_request(window, cx);
        cx.notify();
    }

    /// Unpins any manually selected message so the Inspector follows the latest assistant reply.
    pub fn clear_inspected_message_selection(&mut self, window: &Window, cx: &mut Context<Self>) {
        self.state.inspected_message_id = None;
        self.state.inspected_request_round = 0;
        self.state.inspected_request_copied_id = None;
        self.maybe_load_inspected_request(window, cx);
        cx.notify();
    }

    /// Switches between the Overview, Message, and Request tabs inside the Inspector panel.
    pub fn set_inspector_tab(
        &mut self,
        tab: InspectorTab,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        let changed = self.state.inspector_tab != tab;
        self.state.inspector_tab = tab;
        if changed {
            self.state.announce_inspector_tab(tab);
        }
        if tab == InspectorTab::Request {
            self.maybe_load_inspected_request(window, cx);
        }
        cx.notify();
    }

    /// Opens the Inspector panel (if collapsed), switches to the Request tab, and triggers lazy
    /// loading of the active message's redacted request snapshot.
    pub fn open_inspector_request_tab(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.chat_shortcuts_enabled() {
            return;
        }
        let tab_changed = self.state.inspector_tab != InspectorTab::Request;
        let was_collapsed = self.effective_inspector_collapsed(window);
        self.state.inspector_tab = InspectorTab::Request;
        if was_collapsed {
            let vw: f32 = window.viewport_size().width.into();
            self.state.toggle_inspector_for_width(vw);
            self.ensure_max_tokens_input(window, cx);
            if self.state.inspector_system_prompt_open {
                self.ensure_inspector_system_prompt_input(window, cx);
            }
            self.persist_preferences();
        }
        if tab_changed || was_collapsed {
            self.state.announce_inspector_tab(InspectorTab::Request);
        }
        self.maybe_load_inspected_request(window, cx);
        cx.notify();
    }

    /// Requests the redacted request snapshot from the engine if the Inspector Request tab is
    /// visible and the currently targeted message is not yet loaded or in flight.
    pub(crate) fn maybe_load_inspected_request(
        &mut self,
        window: &Window,
        _cx: &mut Context<Self>,
    ) {
        if self.effective_inspector_collapsed(window)
            || self.state.inspector_tab != InspectorTab::Request
        {
            return;
        }
        let Some(conversation_id) = self.state.active_conversation_id() else {
            return;
        };
        let Some(message_id) = self.state.effective_inspected_message_id() else {
            return;
        };
        if self
            .state
            .inspected_request_state
            .loaded_for(message_id)
            .is_some()
            || self.state.inspected_request_state.is_loading(message_id)
        {
            return;
        }
        let request_seq = self.state.inspected_request_seq.wrapping_add(1);
        self.state.inspected_request_seq = request_seq;
        self.state.inspected_request_state = InspectedRequestState::Loading {
            message_id,
            request_seq,
        };
        self.state
            .announce_inspector_request_loading(message_id, request_seq);
        self.emit_command(AppCommand::LoadMessageRequest {
            window_id: self.state.window_id,
            request_seq,
            conversation_id,
            message_id,
        });
    }

    #[inline(never)]
    pub(crate) fn render_inspector_tabs(
        &self,
        p: ShalePalette,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let active_tab = self.state.inspector_tab;
        let tab_focus = INSPECTOR_TABS.map(|(id, _, _)| {
            keyed_focus_handle(SharedString::from(format!("focus-{id}")), window, cx)
        });
        let mut bar = h_flex()
            .id("inspector-tab-bar")
            .role(AccessRole::TabList)
            .aria_label("Inspector sections")
            .w_full()
            .p(px(2.))
            .gap(px(2.))
            .rounded(px(6.))
            .bg(p.elevated);
        for (tab_idx, &(id, label, target)) in INSPECTOR_TABS.iter().enumerate() {
            let active = active_tab == target;
            let sibling_focus = tab_focus.clone();
            bar = bar.child(
                div()
                    .id(id)
                    .role(AccessRole::Tab)
                    .aria_selected(active)
                    .test_support()
                    .aria_label(format!("{label} tab"))
                    .track_focus(&tab_focus[tab_idx])
                    .cursor_pointer()
                    .tab_index(0)
                    .tab_stop(true)
                    .flex_1()
                    .h(px(22.))
                    .rounded(px(4.))
                    .flex()
                    .items_center()
                    .justify_center()
                    .text_size(px(11.))
                    .font_weight(FontWeight::MEDIUM)
                    .whitespace_nowrap()
                    .border_1()
                    .when(active, |this| {
                        this.bg(p.background)
                            .border_color(p.input_border)
                            .text_color(p.foreground)
                    })
                    .when(!active, |this| {
                        this.border_color(gpui_kit::transparent_black())
                            .text_color(p.muted_foreground)
                            .hover(|s| s.text_color(p.foreground))
                    })
                    .shale_focus_ring(p)
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.set_inspector_tab(target, window, cx);
                    }))
                    .on_key_down(cx.listener(move |this, event: &KeyDownEvent, window, cx| {
                        if let Some(step) = arrow_key_step(event) {
                            let next = wrapping_step(tab_idx, step, INSPECTOR_TABS.len());
                            this.set_inspector_tab(INSPECTOR_TABS[next].2, window, cx);
                            sibling_focus[next].focus(window, cx);
                            cx.stop_propagation();
                        } else if matches!(event.keystroke.key.as_str(), "enter" | "space")
                            && !event.keystroke.modifiers.modified()
                        {
                            this.set_inspector_tab(target, window, cx);
                            cx.stop_propagation();
                        }
                    }))
                    .child(label),
            );
        }

        div()
            .w_full()
            .px(px(14.))
            .py(px(4.))
            .border_b_1()
            .border_color(p.border_subtle)
            .flex_shrink_0()
            .child(bar)
            .into_any_element()
    }

    #[inline(never)]
    pub(crate) fn render_selected_message_section(
        &self,
        p: ShalePalette,
        mono: SharedString,
        sec_py: Pixels,
        sec_gap: Pixels,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let Some(msg) = self.state.inspected_message() else {
            return v_flex()
                .id("inspector-selected-message")
                .test_support()
                .w_full()
                .px(px(14.))
                .py(sec_py)
                .gap(sec_gap)
                .border_b_1()
                .border_color(p.border_subtle)
                .child(inspector_section_header("SELECTED MESSAGE", None, p, mono))
                .child(
                    div()
                        .text_size(px(11.5))
                        .text_color(p.tertiary)
                        .child("Select a message or send a turn to inspect per-message metrics."),
                )
                .into_any_element();
        };

        let pinned = self.state.is_inspected_message_pinned();
        let right_label = if pinned { "Pinned" } else { "Latest" };
        let cost_label = format_message_cost(msg);
        let model_label = msg.model_id.as_deref().unwrap_or("—").to_owned();
        let provider_label = msg
            .provider_id
            .map_or_else(|| "—".to_owned(), |k| k.display_name().to_owned());

        let mut sec = v_flex()
            .id("inspector-selected-message")
            .test_support()
            .w_full()
            .px(px(14.))
            .py(sec_py)
            .gap(sec_gap)
            .border_b_1()
            .border_color(p.border_subtle)
            .child(inspector_section_header(
                "SELECTED MESSAGE",
                Some(right_label.to_owned()),
                p,
                mono.clone(),
            ))
            .child(
                h_flex()
                    .w_full()
                    .items_center()
                    .justify_between()
                    .gap(px(6.))
                    .child(
                        div()
                            .min_w_0()
                            .text_size(px(11.5))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(p.foreground)
                            .truncate()
                            .child(format!("{} · {model_label}", msg.role)),
                    )
                    .when(pinned, |this| {
                        this.child(
                            Button::new("inspector-follow-latest-btn")
                                .ghost()
                                .xsmall()
                                .label("Follow latest")
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.clear_inspected_message_selection(window, cx);
                                })),
                        )
                    }),
            )
            .child(metric_kv_row("Provider", provider_label, p, mono.clone()));

        if let Some(usage) = msg.usage {
            let cached = usage.cached_tokens.min(usage.input_tokens);
            let uncached = usage.input_tokens.saturating_sub(cached);
            sec = sec
                .child(metric_kv_row(
                    "Input",
                    format!("{} tok", format_number(uncached)),
                    p,
                    mono.clone(),
                ))
                .child(metric_kv_row(
                    "Cached input",
                    format!("{} tok", format_number(cached)),
                    p,
                    mono.clone(),
                ))
                .when(usage.cache_creation_tokens > 0, |this| {
                    this.child(metric_kv_row(
                        "Cache write",
                        format!("{} tok", format_number(usage.cache_creation_tokens)),
                        p,
                        mono.clone(),
                    ))
                })
                .child(metric_kv_row(
                    "Output",
                    format!("{} tok", format_number(usage.output_tokens)),
                    p,
                    mono.clone(),
                ))
                .when(usage.reasoning_tokens > 0, |this| {
                    this.child(metric_kv_row(
                        "Reasoning",
                        format!("{} tok", format_number(usage.reasoning_tokens)),
                        p,
                        mono.clone(),
                    ))
                })
                .child(metric_kv_row(
                    "Total tokens",
                    format!("{} tok", format_number(usage.total_tokens())),
                    p,
                    mono.clone(),
                ));
        } else {
            sec = sec.child(metric_kv_row("Tokens", "—".to_owned(), p, mono.clone()));
        }

        sec = sec.child(
            div()
                .id("inspector-selected-cost")
                .test_support()
                .a11y_static_text(format!("Selected message cost {cost_label}"))
                .child(metric_kv_row("Cost", cost_label, p, mono.clone())),
        );

        if let Some(lat) = msg.latency {
            sec = sec
                .child(
                    div()
                        .id("inspector-selected-ttft")
                        .test_support()
                        .a11y_static_text(format!("TTFT {}", format_duration_ms(lat.ttft_ms)))
                        .child(metric_kv_row(
                            "TTFT",
                            format_duration_ms(lat.ttft_ms),
                            p,
                            mono.clone(),
                        )),
                )
                .child(
                    div()
                        .id("inspector-selected-latency")
                        .test_support()
                        .a11y_static_text(format!(
                            "Total latency {}",
                            format_duration_ms(lat.total_ms)
                        ))
                        .child(metric_kv_row(
                            "Total latency",
                            format_duration_ms(lat.total_ms),
                            p,
                            mono.clone(),
                        )),
                );
            if let Some(tps) = format_tokens_per_sec(lat.tokens_per_sec) {
                sec = sec.child(metric_kv_row("Speed", tps, p, mono));
            }
        } else {
            sec = sec
                .child(metric_kv_row("TTFT", "—".to_owned(), p, mono.clone()))
                .child(metric_kv_row("Total latency", "—".to_owned(), p, mono));
        }

        sec.child(
            h_flex().w_full().pt(px(2.)).justify_end().child(
                Button::new("inspector-view-request-btn")
                    .outline()
                    .xsmall()
                    .icon(IconName::FileText)
                    .label("View request")
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.set_inspector_tab(InspectorTab::Request, window, cx);
                    })),
            ),
        )
        .into_any_element()
    }

    #[inline(never)]
    pub(crate) fn render_inspector_request_tab(
        &self,
        p: ShalePalette,
        mono: SharedString,
        sec_py: Pixels,
        sec_gap: Pixels,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let Some(msg) = self.state.inspected_message() else {
            return v_flex()
                .id("inspector-request-empty")
                .test_support()
                .w_full()
                .px(px(14.))
                .py(sec_py)
                .gap(sec_gap)
                .child(inspector_section_header("REQUEST PAYLOAD", None, p, mono))
                .child(
                    div()
                        .text_size(px(12.))
                        .text_color(p.tertiary)
                        .child("No message selected yet."),
                )
                .into_any_element();
        };

        let msg_id = msg.id;
        let pinned = self.state.is_inspected_message_pinned();
        let loaded_opt = self.state.inspected_request_state.loaded_for(msg_id);
        let loaded_snapshot = loaded_opt.flatten().cloned();
        let cached_pretty = self
            .state
            .inspected_request_state
            .pretty_json_for(msg_id)
            .cloned();
        let is_loading = self.state.inspected_request_state.is_loading(msg_id);
        let copied = self.state.inspected_request_copied_id == Some(msg_id);
        let raw_json = self.state.inspected_request_raw_json;

        let mut root = v_flex()
            .id("inspector-request-panel")
            .test_support()
            .w_full()
            .pb(px(24.));

        // Top summary + Copy control
        let mut header_sec = v_flex()
            .w_full()
            .px(px(14.))
            .py(sec_py)
            .gap(sec_gap)
            .border_b_1()
            .border_color(p.border_subtle)
            .child(
                h_flex()
                    .w_full()
                    .items_center()
                    .justify_between()
                    .gap(px(6.))
                    .child(
                        div()
                            .text_size(px(11.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(p.tertiary)
                            .whitespace_nowrap()
                            .child("REQUEST PAYLOAD"),
                    )
                    .child(
                        h_flex()
                            .items_center()
                            .gap(px(4.))
                            .when(pinned, |this| {
                                this.child(
                                    Button::new("inspector-request-follow-latest-btn")
                                        .ghost()
                                        .xsmall()
                                        .label("Latest")
                                        .tooltip("Follow latest assistant reply")
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.clear_inspected_message_selection(window, cx);
                                        })),
                                )
                            })
                            .child({
                                let copy_snap = loaded_snapshot.clone();
                                Button::new("inspector-request-copy-btn")
                                    .outline()
                                    .xsmall()
                                    .icon(if copied {
                                        IconName::Check
                                    } else {
                                        IconName::Copy
                                    })
                                    .label(if copied { "Copied" } else { "Copy" })
                                    .disabled(copy_snap.is_none())
                                    .accessibility_label("Copy redacted request JSON")
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        if let Some(snap) = &copy_snap {
                                            cx.write_to_clipboard(ClipboardItem::new_string(
                                                snap.to_redacted_pretty_json(),
                                            ));
                                            this.state.inspected_request_copied_id = Some(msg_id);
                                            this.state.announce("Copied redacted request");
                                            cx.notify();
                                        }
                                    }))
                            }),
                    ),
            )
            .child(
                h_flex()
                    .w_full()
                    .items_center()
                    .justify_between()
                    .gap(px(6.))
                    .child(
                        div()
                            .min_w_0()
                            .text_size(px(11.5))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(p.foreground)
                            .truncate()
                            .child(format!(
                                "{} · {}",
                                msg.role,
                                msg.model_id.as_deref().unwrap_or("—")
                            )),
                    )
                    .child(
                        div()
                            .text_size(px(10.5))
                            .font_family(mono.clone())
                            .font_features(tabular_mono_features())
                            .text_color(p.muted_foreground)
                            .whitespace_nowrap()
                            .child(format_message_cost(msg)),
                    ),
            );

        if let Some(usage) = msg.usage {
            let cached = usage.cached_tokens.min(usage.input_tokens);
            let mut summary = format!(
                "in {} (cached {}) · out {}",
                format_number(usage.input_tokens),
                format_number(cached),
                format_number(usage.output_tokens),
            );
            if let Some(lat) = msg.latency {
                summary.push_str(&format!(
                    " · TTFT {} · total {}",
                    format_duration_ms(lat.ttft_ms),
                    format_duration_ms(lat.total_ms)
                ));
            }
            header_sec = header_sec.child(
                div()
                    .text_size(px(10.5))
                    .font_family(mono.clone())
                    .font_features(tabular_mono_features())
                    .text_color(p.tertiary)
                    .child(summary),
            );
        }

        header_sec = header_sec.child(
            div()
                .text_size(px(10.5))
                .text_color(p.tertiary)
                .child("API keys and auth headers are redacted before storage and display."),
        );
        root = root.child(header_sec);

        if is_loading || loaded_opt.is_none() {
            return root
                .child(
                    div()
                        .id("inspector-request-loading")
                        .test_support()
                        .px(px(14.))
                        .py(sec_py)
                        .text_size(px(12.))
                        .text_color(p.muted_foreground)
                        .child("Loading request snapshot…"),
                )
                .into_any_element();
        }

        let Some(snapshot) = loaded_snapshot else {
            return root
                .child(
                    v_flex()
                        .id("inspector-request-unavailable")
                        .test_support()
                        .px(px(14.))
                        .py(sec_py)
                        .gap(px(4.))
                        .child(
                            div()
                                .text_size(px(12.))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(p.foreground)
                                .child("No request snapshot recorded"),
                        )
                        .child(
                            div()
                                .text_size(px(11.5))
                                .text_color(p.muted_foreground)
                                .child(if msg.role == Role::Assistant {
                                    "This reply was sent before request capture existed, or its snapshot was evicted by storage limits."
                                } else {
                                    "Request payloads are recorded for assistant replies only."
                                }),
                        ),
                )
                .into_any_element();
        };

        // Mode switch (Formatted / Raw JSON)
        root = root.child(
            h_flex()
                .w_full()
                .px(px(14.))
                .py(px(6.))
                .gap(px(6.))
                .border_b_1()
                .border_color(p.border_subtle)
                .items_center()
                .justify_between()
                .child(
                    h_flex()
                        .gap(px(4.))
                        .child(
                            Button::new("inspector-request-mode-formatted")
                                .ghost()
                                .xsmall()
                                .when(!raw_json, |b| b.outline())
                                .label("Formatted")
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.state.inspected_request_raw_json = false;
                                    cx.notify();
                                })),
                        )
                        .child(
                            Button::new("inspector-request-mode-json")
                                .ghost()
                                .xsmall()
                                .when(raw_json, |b| b.outline())
                                .label("JSON")
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.state.inspected_request_raw_json = true;
                                    cx.notify();
                                })),
                        ),
                )
                .when(snapshot.truncated || snapshot.tools_rejected, |this| {
                    this.child(
                        h_flex()
                            .gap(px(4.))
                            .when(snapshot.tools_rejected, |h| {
                                h.child(
                                    Tag::custom(
                                        p.warning_tint(0.14),
                                        p.warning_on_tint,
                                        p.warning.opacity(0.45),
                                    )
                                    .outline()
                                    .small()
                                    .child("Tools rejected"),
                                )
                            })
                            .when(snapshot.truncated, |h| {
                                h.child(
                                    Tag::custom(p.elevated, p.muted_foreground, p.border)
                                        .outline()
                                        .small()
                                        .child("Truncated"),
                                )
                            }),
                    )
                }),
        );

        if raw_json {
            let pretty = cached_pretty
                .unwrap_or_else(|| SharedString::from(snapshot.to_redacted_pretty_json()));
            return root
                .child(
                    div().px(px(14.)).py(sec_py).child(
                        div()
                            .id("inspector-request-raw-json")
                            .test_support()
                            .w_full()
                            .p(px(8.))
                            .rounded(px(6.))
                            .bg(p.muted)
                            .border_1()
                            .border_color(p.border_subtle)
                            .text_size(px(11.))
                            .font_family(mono)
                            .text_color(p.foreground)
                            .child(pretty),
                    ),
                )
                .into_any_element();
        }

        // Parameters section
        root = root.child(render_request_params_section(
            &snapshot,
            p,
            mono.clone(),
            sec_py,
            sec_gap,
        ));

        // Final combined system prompt
        let non_empty_sys_prompt = snapshot
            .system_prompt
            .as_deref()
            .filter(|s| !s.trim().is_empty());
        let sys_prompt = non_empty_sys_prompt.unwrap_or("None");
        root = root.child(
            v_flex()
                .id("inspector-request-system-prompt")
                .test_support()
                .w_full()
                .px(px(14.))
                .py(sec_py)
                .gap(px(4.))
                .border_b_1()
                .border_color(p.border_subtle)
                .child(inspector_section_header(
                    "FINAL SYSTEM PROMPT",
                    None,
                    p,
                    mono.clone(),
                ))
                .child(
                    div()
                        .w_full()
                        .p(px(8.))
                        .rounded(px(6.))
                        .bg(p.muted)
                        .border_1()
                        .border_color(p.border_subtle)
                        .text_size(px(11.))
                        .font_family(mono.clone())
                        .text_color(if non_empty_sys_prompt.is_some() {
                            p.foreground
                        } else {
                            p.tertiary
                        })
                        .child(sys_prompt.to_owned()),
                ),
        );

        // Round selector for multi-round tool-calling turns
        let round_idx = self
            .state
            .inspected_request_round
            .min(snapshot.rounds.len().saturating_sub(1));
        if snapshot.rounds.len() > 1 || snapshot.omitted_rounds > 0 {
            let mut pills = h_flex().w_full().flex_wrap().gap(px(4.));
            for (ix, round) in snapshot.rounds.iter().enumerate() {
                let active = ix == round_idx;
                pills = pills.child(
                    Button::new(("inspector-request-round", ix))
                        .ghost()
                        .xsmall()
                        .when(active, |b| b.outline())
                        .label(format!("Round {}", round.round_index + 1))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.state.inspected_request_round = ix;
                            cx.notify();
                        })),
                );
            }
            root = root.child(
                v_flex()
                    .w_full()
                    .px(px(14.))
                    .py(px(6.))
                    .gap(px(4.))
                    .border_b_1()
                    .border_color(p.border_subtle)
                    .child(inspector_section_header(
                        "ROUNDS",
                        (snapshot.omitted_rounds > 0)
                            .then(|| format!("{} omitted", snapshot.omitted_rounds)),
                        p,
                        mono.clone(),
                    ))
                    .child(pills),
            );
        }

        if let Some(round) = snapshot.rounds.get(round_idx) {
            root = root.child(render_request_messages_section(
                round,
                p,
                mono.clone(),
                sec_py,
            ));
            root = root.child(render_request_tools_section(round, p, mono, sec_py));
        }

        root.into_any_element()
    }
}

#[inline(never)]
fn render_request_params_section(
    snapshot: &MessageRequestSnapshot,
    p: ShalePalette,
    mono: SharedString,
    sec_py: Pixels,
    sec_gap: Pixels,
) -> AnyElement {
    let params = &snapshot.params;
    let temp = params
        .temperature
        .map_or_else(|| "default".to_owned(), |v| format!("{v:.2}"));
    let top_p = params
        .top_p
        .map_or_else(|| "off".to_owned(), |v| format!("{v:.2}"));
    let max_tok = params
        .max_tokens
        .or(snapshot.discovered_max_output_tokens)
        .map_or_else(|| "default".to_owned(), |v| format_number(u64::from(v)));
    let reasoning = params
        .reasoning_effort
        .map_or_else(|| "off".to_owned(), |e| e.to_string());

    v_flex()
        .id("inspector-request-params")
        .test_support()
        .w_full()
        .px(px(14.))
        .py(sec_py)
        .gap(sec_gap.min(px(4.)))
        .border_b_1()
        .border_color(p.border_subtle)
        .child(inspector_section_header(
            "PARAMETERS",
            None,
            p,
            mono.clone(),
        ))
        .child(metric_kv_row(
            "Provider",
            snapshot.provider.display_name().to_owned(),
            p,
            mono.clone(),
        ))
        .child(metric_kv_row(
            "Model",
            snapshot.model.clone(),
            p,
            mono.clone(),
        ))
        .child(metric_kv_row("Temperature", temp, p, mono.clone()))
        .child(metric_kv_row("Top-p", top_p, p, mono.clone()))
        .child(metric_kv_row("Max tokens", max_tok, p, mono.clone()))
        .child(metric_kv_row("Reasoning", reasoning, p, mono.clone()))
        .child(metric_kv_row(
            "Tools enabled",
            if params.tools_enabled { "yes" } else { "no" }.to_owned(),
            p,
            mono.clone(),
        ))
        .when(params.local_only, |this| {
            this.child(metric_kv_row(
                "Local only",
                "yes".to_owned(),
                p,
                mono.clone(),
            ))
        })
        .when(snapshot.native_web_search, |this| {
            this.child(metric_kv_row(
                "Web search",
                "native".to_owned(),
                p,
                mono.clone(),
            ))
        })
        .when_some(snapshot.num_ctx, |this, ctx| {
            this.child(metric_kv_row(
                "Context (num_ctx)",
                format_number(u64::from(ctx)),
                p,
                mono.clone(),
            ))
        })
        .into_any_element()
}

#[inline(never)]
fn render_request_messages_section(
    round: &RequestRoundSnapshot,
    p: ShalePalette,
    mono: SharedString,
    sec_py: Pixels,
) -> AnyElement {
    let header_count = if round.omitted_messages > 0 {
        format!(
            "{} (+{} omitted)",
            round.messages.len(),
            round.omitted_messages
        )
    } else {
        format!("{}", round.messages.len())
    };
    let mut sec = v_flex()
        .id("inspector-request-messages")
        .test_support()
        .w_full()
        .px(px(14.))
        .py(sec_py)
        .gap(px(6.))
        .border_b_1()
        .border_color(p.border_subtle)
        .child(inspector_section_header(
            "MESSAGES SENT",
            Some(header_count),
            p,
            mono.clone(),
        ));

    if round.messages.is_empty() {
        return sec
            .child(
                div()
                    .text_size(px(11.5))
                    .text_color(p.tertiary)
                    .child("No messages."),
            )
            .into_any_element();
    }

    for (ix, msg) in round.messages.iter().enumerate() {
        let mut card = v_flex()
            .id(("inspector-req-msg", ix))
            .test_support()
            .w_full()
            .p(px(8.))
            .gap(px(4.))
            .rounded(px(6.))
            .bg(p.muted)
            .border_1()
            .border_color(p.border_subtle)
            .child(
                h_flex()
                    .w_full()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .text_size(px(10.5))
                            .font_weight(FontWeight::SEMIBOLD)
                            .font_family(mono.clone())
                            .text_color(match msg.role {
                                Role::System => p.warning_on_tint,
                                Role::User => p.primary_on_tint,
                                Role::Assistant => p.foreground,
                                Role::Tool => p.muted_foreground,
                            })
                            .child(msg.role.to_string().to_uppercase()),
                    )
                    .when(msg.truncated, |this| {
                        this.child(
                            div()
                                .text_size(px(10.))
                                .font_family(mono.clone())
                                .text_color(p.tertiary)
                                .child("truncated"),
                        )
                    }),
            );

        if !msg.content.is_empty() {
            card = card.child(
                div()
                    .text_size(px(11.))
                    .font_family(mono.clone())
                    .text_color(p.foreground)
                    .child(msg.content.clone()),
            );
        }

        if let Some(ref reasoning) = msg.reasoning
            && !reasoning.is_empty()
        {
            card = card.child(
                div()
                    .pl(px(6.))
                    .border_l_2()
                    .border_color(p.border)
                    .text_size(px(10.5))
                    .font_family(mono.clone())
                    .text_color(p.muted_foreground)
                    .child(reasoning.clone()),
            );
        }

        for att in &msg.attachments {
            let status = if att.data_included {
                "included"
            } else {
                "metadata only"
            };
            card = card.child(
                div()
                    .text_size(px(10.5))
                    .font_family(mono.clone())
                    .text_color(p.tertiary)
                    .child(format!(
                        "[attachment: {} ({}, {} B, {status})]",
                        att.name,
                        att.mime_type,
                        format_number(att.size_bytes)
                    )),
            );
        }

        for tc in &msg.tool_calls {
            let args = serde_json::to_string(&tc.arguments).unwrap_or_else(|_| "{}".to_owned());
            let mut tc_box = v_flex()
                .p(px(6.))
                .gap(px(2.))
                .rounded(px(4.))
                .bg(p.surface)
                .border_1()
                .border_color(p.border_subtle)
                .child(
                    div()
                        .text_size(px(10.5))
                        .font_weight(FontWeight::MEDIUM)
                        .font_family(mono.clone())
                        .text_color(p.foreground)
                        .child(format!("tool: {} / {}", tc.server_id, tc.tool_name)),
                )
                .child(
                    div()
                        .text_size(px(10.5))
                        .font_family(mono.clone())
                        .text_color(p.muted_foreground)
                        .child(format!("args: {args}")),
                );
            if let Some(ref out) = tc.output {
                let prefix = if tc.is_error { "error: " } else { "result: " };
                tc_box = tc_box.child(
                    div()
                        .text_size(px(10.5))
                        .font_family(mono.clone())
                        .text_color(if tc.is_error {
                            p.danger_on_tint
                        } else {
                            p.muted_foreground
                        })
                        .child(format!("{prefix}{out}")),
                );
            }
            if tc.image_count > 0 {
                tc_box = tc_box.child(
                    div()
                        .text_size(px(10.))
                        .font_family(mono.clone())
                        .text_color(p.tertiary)
                        .child(format!(
                            "({} omitted from snapshot)",
                            count_label(tc.image_count as u64, "image", "images")
                        )),
                );
            }
            card = card.child(tc_box);
        }

        sec = sec.child(card);
    }

    sec.into_any_element()
}

#[inline(never)]
fn render_request_tools_section(
    round: &RequestRoundSnapshot,
    p: ShalePalette,
    mono: SharedString,
    sec_py: Pixels,
) -> AnyElement {
    let count_label = if round.omitted_tools > 0 {
        format!("{} (+{} omitted)", round.tools.len(), round.omitted_tools)
    } else {
        format!("{}", round.tools.len())
    };
    let mut sec = v_flex()
        .id("inspector-request-tools")
        .test_support()
        .w_full()
        .px(px(14.))
        .py(sec_py)
        .gap(px(6.))
        .child(inspector_section_header(
            "TOOL DEFINITIONS",
            Some(count_label),
            p,
            mono.clone(),
        ));

    if round.tools.is_empty() {
        return sec
            .child(
                div()
                    .text_size(px(11.5))
                    .text_color(p.tertiary)
                    .child("No tool definitions sent."),
            )
            .into_any_element();
    }

    for (ix, tool) in round.tools.iter().enumerate() {
        let schema =
            serde_json::to_string_pretty(&tool.input_schema).unwrap_or_else(|_| "{}".to_owned());
        sec = sec.child(
            v_flex()
                .id(("inspector-req-tool", ix))
                .test_support()
                .w_full()
                .p(px(8.))
                .gap(px(3.))
                .rounded(px(6.))
                .bg(p.muted)
                .border_1()
                .border_color(p.border_subtle)
                .child(
                    div()
                        .id(("inspector-req-tool-name", ix))
                        .text_size(px(11.))
                        .font_weight(FontWeight::SEMIBOLD)
                        .font_family(mono.clone())
                        .text_color(p.foreground)
                        .tooltip(text_tooltip(format!("{} / {}", tool.server_id, tool.name)))
                        .child(tool.wire_name.clone()),
                )
                .when(!tool.description.is_empty(), |this| {
                    this.child(
                        div()
                            .text_size(px(10.5))
                            .text_color(p.muted_foreground)
                            .child(tool.description.clone()),
                    )
                })
                .child(
                    div()
                        .text_size(px(10.5))
                        .font_family(mono.clone())
                        .text_color(p.tertiary)
                        .child(schema),
                ),
        );
    }

    sec.into_any_element()
}

fn inspector_section_header(
    title: &'static str,
    right: Option<String>,
    p: ShalePalette,
    mono: SharedString,
) -> AnyElement {
    h_flex()
        .w_full()
        .items_center()
        .justify_between()
        .gap(px(6.))
        .pb(px(2.))
        .child(
            div()
                .text_size(px(11.))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(p.tertiary)
                .whitespace_nowrap()
                .child(title),
        )
        .when_some(right, |this, r| {
            this.child(
                div()
                    .text_size(px(11.))
                    .font_weight(FontWeight::MEDIUM)
                    .font_family(mono)
                    .font_features(tabular_mono_features())
                    .text_color(p.muted_foreground)
                    .whitespace_nowrap()
                    .flex_shrink_0()
                    .child(r),
            )
        })
        .into_any_element()
}

fn metric_kv_row(
    label: &'static str,
    value: String,
    p: ShalePalette,
    mono: SharedString,
) -> AnyElement {
    h_flex()
        .w_full()
        .items_center()
        .justify_between()
        .gap(px(8.))
        .child(
            div()
                .text_size(px(11.5))
                .text_color(p.muted_foreground)
                .whitespace_nowrap()
                .child(label),
        )
        .child(
            div()
                .min_w_0()
                .truncate()
                .text_size(px(11.5))
                .font_weight(FontWeight::MEDIUM)
                .font_family(mono)
                .font_features(tabular_mono_features())
                .text_color(p.foreground)
                .child(value),
        )
        .into_any_element()
}
