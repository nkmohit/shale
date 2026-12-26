//! Spotlight-style Quick Ask floating card (both in-window overlay and standalone window).

use gpui_kit::TestSupportExt as _;
use gpui_kit::base::FocusTrapElement as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::Input;
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::{ActiveTheme as _, Icon, IconName, Sizable as _, h_flex, v_flex};
use gpui_kit::{
    Context, Focusable as _, FontWeight, InteractiveElement as _, IntoElement, MouseButton,
    ParentElement as _, SharedString, Styled as _, Window, div, prelude::*, px,
};
use shale_core::{AppCommand, MessageStatus, ProviderId};

use crate::error_presentation::{ErrorAction, ErrorContext, error_presentation};
use crate::i18n::Translate as _;
use crate::motion::render_streaming_caret;
use crate::state::QuickAskPaidAction;
use crate::theme::{
    ShaleFocusRingExt as _, ShalePalette, UiFontScale, kbd_chip, provider_dot, shale_strata_mark,
    tabular_mono_features,
};
use crate::views::ShaleRootView;
use crate::views::a11y::{AccessRole, AccessibleElementExt as _};
use crate::views::model_markdown::model_markdown;
use crate::views::thread::{
    build_blockquote_style, build_markdown_style_with_typography, code_block_copy_actions,
    format_tokens_per_sec, render_ended_early_notice,
};

/// Smallest size (width, height) of the standalone Quick Ask window. It fits the header, the
/// missing-key banner, two rows of the model picker and the footer at every UI zoom. The height
/// also leaves room for the question before a link opens: with the longest host name in its title,
/// the address must still be in view above the buttons.
pub const STANDALONE_QUICK_ASK_MIN_SIZE: (f32, f32) = (520., 320.);

/// Missing-key banner with its text on two lines, which is the most it can take.
const MISSING_KEY_BANNER_H: f32 = 57.;
/// Two model rows with the picker's own padding.
const MODEL_PICKER_MIN_H: f32 = 80.;
/// Header row height inside the recent Quick Ask history drawer.
const HISTORY_HEADER_H: f32 = 28.;
/// Height of the schema-updated restart banner (`text_sm` + `py(8.)` + 1px bottom border).
const SCHEMA_UPDATED_BANNER_H: f32 = 37.;
/// Gap between the schema-updated banner and the standalone Quick Ask card.
const SCHEMA_UPDATED_BANNER_GAP: f32 = 8.;

impl ShaleRootView {
    pub(crate) fn render_quick_ask_card(
        &self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let p = ShalePalette::from_app(cx);
        let mono = cx.theme().mono_font_family.clone();
        let l = self.state.language;
        let qa = &self.state.quick_ask;
        let has_response = !qa.response.trim().is_empty();
        let is_local = qa.provider.is_local();
        let model_id = qa.model_id.clone();
        let model_label = self.state.quick_ask_model_short_name();
        let provider = qa.provider;
        let provider_id = qa.provider_id;
        let provider_label = self.state.quick_ask_provider_label();
        let missing_key = self.state.is_quick_ask_provider_missing_key();
        let model_picker_open = qa.model_picker_open;
        let history_count = qa.history.len();
        let history_empty = history_count == 0;
        let history_open = qa.history_open && !history_empty;
        let history_selected = qa.history_selected;
        let standalone = self.state.standalone_quick_ask;
        let saving = self.standalone_save.is_some();
        let model_options = if model_picker_open {
            self.state.quick_ask_model_options()
        } else {
            Vec::new()
        };
        let response_text = qa.response.clone();
        let reasoning_text = qa.visible_reasoning().map(str::to_owned);
        let has_reasoning = reasoning_text.is_some();
        let reasoning_open = qa.is_reasoning_expanded();
        let error_text = qa.error.clone();
        let error_kind = qa.error_kind.clone();
        let error_details_open = qa.error_details_open;
        let ui = UiFontScale::from_app(cx);
        let ended_early = match &qa.response_status {
            Some(MessageStatus::EndedEarly(reason)) => Some(render_ended_early_notice(
                "quick-ask-ended-early".into(),
                reason,
                p,
                ui,
            )),
            _ => None,
        };
        let is_streaming = qa.is_streaming;
        let reasoning_label = if is_streaming && !has_response {
            "Thinking…".to_owned()
        } else {
            qa.usage
                .map(|u| u.reasoning_tokens)
                .filter(|&t| t > 0)
                .map(|t| format!("Thought · {t} tok"))
                .unwrap_or_else(|| "Thought process".into())
        };
        let reduced_motion = self.is_reduced_motion(cx);
        let show_answer_pane = has_response
            || has_reasoning
            || is_streaming
            || error_text.is_some()
            || ended_early.is_some();
        let show_undo_banner =
            !history_empty && !show_answer_pane && !model_picker_open && !history_open;
        let latest_history_badge =
            qa.history
                .front()
                .and_then(|entry| match &entry.response_status {
                    Some(MessageStatus::Cancelled) => {
                        Some((l.t("quick-ask-status-stopped"), p.warning))
                    }
                    Some(MessageStatus::Error(_)) => {
                        Some((l.t("quick-ask-status-error"), p.danger))
                    }
                    Some(MessageStatus::EndedEarly(_)) => {
                        Some((l.t("quick-ask-status-ended-early"), p.warning))
                    }
                    _ if entry.error.is_some() => Some((l.t("quick-ask-status-error"), p.danger)),
                    _ => None,
                });
        let latest_history_prompt = qa.history.front().map(|entry| entry.prompt.clone());
        let is_focused = self
            .quick_ask_input()
            .read(cx)
            .focus_handle(cx)
            .is_focused(window);
        let latency_label = qa.latency.map(|l| {
            let ttft = format!("{}ms", l.ttft_ms);
            match format_tokens_per_sec(l.tokens_per_sec) {
                Some(rate) => format!("{ttft} · {rate}"),
                None => ttft,
            }
        });

        let viewport = window.viewport_size();
        let viewport_w: f32 = viewport.width.into();
        let viewport_h: f32 = viewport.height.into();
        let available_card_w = (viewport_w - 32.0).clamp(0.0, 680.0);
        let schema_banner_h = if self.state.schema_updated_restart_required.is_some() {
            SCHEMA_UPDATED_BANNER_H
                + if standalone {
                    SCHEMA_UPDATED_BANNER_GAP
                } else {
                    0.0
                }
        } else {
            0.0
        };
        let available_card_h = if standalone {
            (viewport_h - 32.0 - schema_banner_h).max(94.0)
        } else {
            (viewport_h - 134.0 - schema_banner_h).max(94.0)
        };
        let static_chrome_h = 56.0
            + 36.0
            + 2.0
            + if missing_key {
                MISSING_KEY_BANNER_H
            } else {
                0.0
            };
        let remaining_for_body = (available_card_h - static_chrome_h).max(0.0);
        // The picker and history drawer each draw a 1px border above their content.
        let picker_space = (remaining_for_body - 1.0).max(0.0);
        let picker_max_h = if show_answer_pane {
            (picker_space * 0.5)
                .clamp(MODEL_PICKER_MIN_H, 200.0)
                .min(picker_space)
        } else {
            picker_space.min(240.0)
        };
        let overlay_answer_max_h = (remaining_for_body
            - if model_picker_open || history_open {
                picker_max_h
            } else {
                0.0
            })
        .clamp(80.0, 420.0);
        let compact_footer = available_card_w < 620.0;

        v_flex()
            .id("shale-quick-ask-card")
            .role(AccessRole::Dialog)
            .test_support()
            .aria_label("Quick Ask")
            .w_full()
            .max_w(px(680.))
            .max_h_full()
            .when(standalone && show_answer_pane, |el| el.h_full())
            .when(!standalone, |el| el.mx(px(16.)))
            .rounded(px(12.))
            .bg(p.popover)
            .border_1()
            .border_color(if is_focused { p.primary } else { p.border })
            .overflow_hidden()
            .on_mouse_down(MouseButton::Left, |_, _, cx| {
                cx.stop_propagation();
            })
            .child(
                // Large Spotlight input row (56px)
                h_flex()
                    .id("quick-ask-header")
                    .test_support()
                    .h(px(56.))
                    .flex_shrink_0()
                    .px(px(18.))
                    .gap(px(12.))
                    .items_center()
                    .child(shale_strata_mark(18., p.primary, p.muted_foreground))
                    .child(
                        div().flex_1().min_w_0().child(
                            Input::new(self.quick_ask_input())
                                .id("quick-ask-input")
                                .appearance(false)
                                .large()
                                // The window closes when the save is done, so text typed now
                                // would be lost.
                                .readonly(saving)
                                .aria_label("Ask Shale"),
                        ),
                    )
                    .when(!history_empty, |row| {
                        row.child(
                            div()
                                .id("quick-ask-history-toggle")
                                .role(AccessRole::Button)
                                .aria_expanded(history_open)
                                .test_support()
                                .aria_label(l.t("quick-ask-recent-label"))
                                .cursor_pointer()
                                .tab_index(0)
                                .h(px(24.))
                                .px(px(7.))
                                .rounded(px(6.))
                                .bg(if history_open {
                                    p.sidebar_hover
                                } else {
                                    p.elevated
                                })
                                .border_1()
                                .border_color(if history_open {
                                    p.primary
                                } else {
                                    p.border_subtle
                                })
                                .hover(|s| s.bg(p.sidebar_hover).border_color(p.border))
                                .active(|s| s.bg(p.elevated))
                                .focus_visible(|s| s.border_color(p.primary))
                                .flex()
                                .items_center()
                                .gap(px(4.))
                                .flex_shrink_0()
                                .whitespace_nowrap()
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.toggle_quick_ask_history(cx);
                                }))
                                .child(
                                    Icon::new(IconName::Undo2)
                                        .xsmall()
                                        .text_color(p.muted_foreground),
                                )
                                .child(
                                    div()
                                        .text_size(px(11.))
                                        .font_weight(FontWeight::MEDIUM)
                                        .font_family(mono.clone())
                                        .font_features(tabular_mono_features())
                                        .text_color(p.foreground)
                                        .child(history_count.to_string()),
                                ),
                        )
                    })
                    .child(
                        div()
                            .id("quick-ask-model-chip")
                            .role(AccessRole::Button)
                            .aria_expanded(model_picker_open)
                            .test_support()
                            .aria_label(format!("Quick Ask model: {model_label}"))
                            .cursor_pointer()
                            .tab_index(0)
                            .h(px(24.))
                            .px(px(8.))
                            .rounded(px(6.))
                            .bg(if model_picker_open {
                                p.sidebar_hover
                            } else {
                                p.elevated
                            })
                            .border_1()
                            .border_color(if model_picker_open {
                                p.primary
                            } else if missing_key {
                                p.warning.opacity(0.65)
                            } else {
                                p.border_subtle
                            })
                            .hover(|s| s.bg(p.sidebar_hover).border_color(p.border))
                            .active(|s| s.bg(p.elevated))
                            .focus_visible(|s| s.border_color(p.primary))
                            .flex()
                            .items_center()
                            .gap(px(6.))
                            .flex_shrink_0()
                            .whitespace_nowrap()
                            .on_click(cx.listener(|this, _, _, cx| {
                                let next = !this.state.quick_ask.model_picker_open;
                                this.state.quick_ask.model_picker_open = next;
                                if next {
                                    this.state.quick_ask.history_open = false;
                                }
                                cx.notify();
                            }))
                            .child(provider_dot(provider, cx))
                            .child(
                                div()
                                    .text_size(px(11.))
                                    .font_weight(FontWeight::MEDIUM)
                                    .font_family(mono.clone())
                                    .font_features(tabular_mono_features())
                                    .text_color(p.foreground)
                                    .max_w(px(160.))
                                    .truncate()
                                    .child(model_label),
                            )
                            .child(
                                Icon::new(IconName::ChevronDown)
                                    .xsmall()
                                    .text_color(p.muted_foreground),
                            ),
                    )
                    .child(kbd_chip("Esc", cx)),
            )
            .when(missing_key, |this| {
                this.child(
                    h_flex()
                        .id("quick-ask-missing-key-warning")
                        .role(AccessRole::Group)
                        .test_support()
                        .aria_label(format!("{provider_label} has no API key configured"))
                        .w_full()
                        .flex_shrink_0()
                        .px(px(18.))
                        .py(px(8.))
                        .gap(px(8.))
                        .bg(p.warning_tint(0.10))
                        .border_t_1()
                        .border_color(p.warning.opacity(0.35))
                        .items_center()
                        .justify_between()
                        .child(
                            h_flex()
                                .flex_1()
                                .min_w_0()
                                .gap(px(8.))
                                .items_center()
                                .child(
                                    Icon::new(IconName::TriangleAlert)
                                        .small()
                                        .text_color(p.warning),
                                )
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .text_size(px(12.))
                                        .line_clamp(2)
                                        .text_color(p.warning_on_tint)
                                        .child(format!(
                                            "{provider_label} has no API key configured. Switch models or add a key in Settings."
                                        )),
                                ),
                        )
                        .when(!standalone, |row| {
                            row.child(
                                Button::new("quick-ask-open-settings")
                                    .ghost()
                                    .xsmall()
                                    .label("Open Settings")
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.open_provider_settings(
                                            this.state.quick_ask.provider_id,
                                            this.state.quick_ask.provider,
                                            window,
                                            cx,
                                        );
                                    })),
                            )
                        }),
                )
            })
            .when_some(qa.pending_over_budget_confirm, |this, action| {
                let confirm_label = match action {
                    QuickAskPaidAction::Ask => "Ask anyway",
                    QuickAskPaidAction::OpenInChat => "Open in chat anyway",
                };
                this.child(self.render_over_budget_banner(
                    "quick-ask",
                    confirm_label,
                    None,
                    Self::confirm_over_budget_quick_ask,
                    p,
                    cx,
                ))
            })
            // A compact or retitle shortcut pressed over the card asks here, because the
            // composer behind it is covered. It uses the chat's model, not the card's.
            .when_some(self.state.active_pending_paid_command(), |this, held| {
                this.child(self.render_over_budget_banner(
                    "quick-ask-command",
                    held.action.confirm_label(),
                    held.billed_model_id.as_deref(),
                    Self::confirm_paid_command,
                    p,
                    cx,
                ))
            })
            .when(model_picker_open, |this| {
                let mut list = v_flex()
                    .id("quick-ask-model-picker-list")
                    .w_full()
                    .max_h(px(picker_max_h))
                    .py(px(6.))
                    .overflow_y_scrollbar();
                for (idx, opt) in model_options.into_iter().enumerate() {
                    let is_selected = opt.provider == provider
                        && opt.model_id == model_id
                        && (opt.provider_id == provider_id
                            || provider_id.is_none()
                            || (opt.provider_id.is_none()
                                && provider_id == Some(ProviderId::UNRESOLVED)));
                    let opt_provider_id = opt.provider_id;
                    let opt_provider = opt.provider;
                    let opt_model_id = opt.model_id.clone();
                    let status_badge = if !opt.is_configured {
                        Some(if opt.provider.is_local() {
                            ("Offline", p.tertiary)
                        } else {
                            ("No key", p.warning)
                        })
                    } else {
                        None
                    };
                    list = list.child(
                        div()
                            .id(SharedString::from(format!("quick-ask-model-option-{idx}")))
                            .role(AccessRole::ListBoxOption)
                            .aria_selected(is_selected)
                            .test_support()
                            .aria_label(format!("{} · {}", opt.display_name, opt.provider_label))
                            .cursor_pointer()
                            .tab_index(0)
                            .shale_focus_ring(p)
                            .h(px(34.))
                            .mx(px(8.))
                            .px(px(10.))
                            .rounded(px(6.))
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap(px(8.))
                            .when(is_selected, |el| el.bg(p.sidebar_hover))
                            .hover(|s| s.bg(p.sidebar_hover))
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.select_quick_ask_model(
                                    opt_provider_id,
                                    opt_provider,
                                    opt_model_id.clone(),
                                    window,
                                    cx,
                                );
                            }))
                            .child(
                                h_flex()
                                    .flex_1()
                                    .min_w_0()
                                    .gap(px(8.))
                                    .items_center()
                                    .child(provider_dot(opt.provider, cx))
                                    .child(
                                        div()
                                            .text_size(px(12.5))
                                            .font_weight(if is_selected {
                                                FontWeight::SEMIBOLD
                                            } else {
                                                FontWeight::MEDIUM
                                            })
                                            .text_color(p.foreground)
                                            .truncate()
                                            .child(opt.display_name),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(11.))
                                            .font_family(mono.clone())
                                            .text_color(p.tertiary)
                                            .truncate()
                                            .child(opt.provider_label),
                                    ),
                            )
                            .child(
                                h_flex()
                                    .gap(px(6.))
                                    .items_center()
                                    .flex_shrink_0()
                                    .when_some(status_badge, |row, (label, color)| {
                                        row.child(
                                            div()
                                                .text_size(px(10.5))
                                                .font_weight(FontWeight::MEDIUM)
                                                .text_color(color)
                                                .whitespace_nowrap()
                                                .child(label),
                                        )
                                    })
                                    .when(is_selected, |row| {
                                        row.child(
                                            Icon::new(IconName::Check)
                                                .xsmall()
                                                .text_color(p.primary),
                                        )
                                    }),
                            ),
                    );
                }
                this.child(
                    v_flex()
                        .id("quick-ask-model-picker")
                        .role(AccessRole::ListBox)
                        .test_support()
                        .aria_label("Quick Ask model picker")
                        .w_full()
                        .flex_shrink_0()
                        .border_t_1()
                        .border_color(p.border_subtle)
                        .bg(p.surface)
                        .overflow_hidden()
                        .child(list),
                )
            })
            .when(history_open, |this| {
                let list_max_h = (picker_max_h - HISTORY_HEADER_H).max(40.0);
                let mut list = v_flex()
                    .id("quick-ask-history-list")
                    .w_full()
                    .max_h(px(list_max_h))
                    .py(px(4.))
                    .overflow_y_scrollbar();
                for (idx, entry) in self.state.quick_ask.history.iter().enumerate() {
                    let is_selected = idx == history_selected;
                    let entry_id = entry.id;
                    let prompt_label = entry.prompt.clone();
                    let preview = entry.preview_text();
                    let entry_model_label = self.state.quick_ask_model_label_for(
                        entry.provider_id,
                        entry.provider,
                        &entry.model_id,
                    );
                    let status_badge = match &entry.response_status {
                        Some(MessageStatus::Cancelled) => {
                            Some((l.t("quick-ask-status-stopped"), p.warning))
                        }
                        Some(MessageStatus::Error(_)) => {
                            Some((l.t("quick-ask-status-error"), p.danger))
                        }
                        Some(MessageStatus::EndedEarly(_)) => {
                            Some((l.t("quick-ask-status-ended-early"), p.warning))
                        }
                        _ if entry.error.is_some() => {
                            Some((l.t("quick-ask-status-error"), p.danger))
                        }
                        _ => None,
                    };
                    list = list.child(
                        h_flex()
                            .id(SharedString::from(format!("quick-ask-history-row-{idx}")))
                            .mx(px(8.))
                            .px(px(8.))
                            .py(px(5.))
                            .rounded(px(6.))
                            .gap(px(6.))
                            .items_center()
                            .when(is_selected, |el| el.bg(p.sidebar_hover))
                            .hover(|s| s.bg(p.sidebar_hover))
                            .child(
                                div()
                                    .id(SharedString::from(format!("quick-ask-history-item-{idx}")))
                                    .role(AccessRole::ListBoxOption)
                                    .aria_selected(is_selected)
                                    .test_support()
                                    .aria_label(prompt_label.clone())
                                    .cursor_pointer()
                                    .tab_index(0)
                                    .shale_focus_ring(p)
                                    .flex_1()
                                    .min_w_0()
                                    .rounded(px(4.))
                                    .flex()
                                    .flex_col()
                                    .gap(px(2.))
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.recall_quick_ask_history(entry_id, window, cx);
                                    }))
                                    .child(
                                        h_flex()
                                            .gap(px(6.))
                                            .items_center()
                                            .min_w_0()
                                            .child(provider_dot(entry.provider, cx))
                                            .child(
                                                div()
                                                    .flex_1()
                                                    .min_w_0()
                                                    .text_size(px(12.5))
                                                    .font_weight(if is_selected {
                                                        FontWeight::SEMIBOLD
                                                    } else {
                                                        FontWeight::MEDIUM
                                                    })
                                                    .text_color(p.foreground)
                                                    .truncate()
                                                    .child(prompt_label),
                                            )
                                            .when_some(status_badge, |row, (label, color)| {
                                                row.child(
                                                    div()
                                                        .text_size(px(10.5))
                                                        .font_weight(FontWeight::MEDIUM)
                                                        .text_color(color)
                                                        .whitespace_nowrap()
                                                        .flex_shrink_0()
                                                        .child(label),
                                                )
                                            }),
                                    )
                                    .child(
                                        h_flex()
                                            .gap(px(6.))
                                            .items_center()
                                            .min_w_0()
                                            .child(
                                                div()
                                                    .text_size(px(11.))
                                                    .font_family(mono.clone())
                                                    .text_color(p.tertiary)
                                                    .whitespace_nowrap()
                                                    .flex_shrink_0()
                                                    .child(entry_model_label),
                                            )
                                            .when_some(preview, |row, text| {
                                                row.child(
                                                    div()
                                                        .flex_1()
                                                        .min_w_0()
                                                        .text_size(px(11.))
                                                        .text_color(p.muted_foreground)
                                                        .truncate()
                                                        .child(text),
                                                )
                                            }),
                                    ),
                            )
                            .child(
                                h_flex()
                                    .gap(px(2.))
                                    .items_center()
                                    .flex_shrink_0()
                                    .child(
                                        Button::new(SharedString::from(format!(
                                            "quick-ask-history-promote-{idx}"
                                        )))
                                        .ghost()
                                        .xsmall()
                                        .icon(IconName::ExternalLink)
                                        .accessibility_label(l.t("quick-ask-promote-entry"))
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            this.promote_quick_ask_history_entry(
                                                entry_id, window, cx,
                                            );
                                        })),
                                    )
                                    .child(
                                        Button::new(SharedString::from(format!(
                                            "quick-ask-history-remove-{idx}"
                                        )))
                                        .ghost()
                                        .xsmall()
                                        .icon(IconName::Close)
                                        .accessibility_label(l.t("quick-ask-remove-entry"))
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.remove_quick_ask_history_entry(entry_id, cx);
                                        })),
                                    ),
                            ),
                    );
                }
                this.child(
                    v_flex()
                        .id("quick-ask-history-panel")
                        .role(AccessRole::ListBox)
                        .test_support()
                        .aria_label(l.t("quick-ask-recent-label"))
                        .w_full()
                        .flex_shrink_0()
                        .border_t_1()
                        .border_color(p.border_subtle)
                        .bg(p.surface)
                        .overflow_hidden()
                        .child(
                            h_flex()
                                .h(px(HISTORY_HEADER_H))
                                .px(px(14.))
                                .items_center()
                                .justify_between()
                                .border_b_1()
                                .border_color(p.border_subtle)
                                .child(
                                    h_flex()
                                        .gap(px(6.))
                                        .items_center()
                                        .child(
                                            div()
                                                .text_size(px(11.))
                                                .font_weight(FontWeight::SEMIBOLD)
                                                .text_color(p.tertiary)
                                                .child(l.t("quick-ask-recent")),
                                        )
                                        .child(
                                            div()
                                                .text_size(px(11.))
                                                .font_family(mono.clone())
                                                .font_features(tabular_mono_features())
                                                .text_color(p.muted_foreground)
                                                .child(history_count.to_string()),
                                        ),
                                )
                                .child(
                                    Button::new("quick-ask-history-clear")
                                        .ghost()
                                        .xsmall()
                                        .label(l.t("quick-ask-clear-history"))
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.clear_quick_ask_history(cx);
                                        })),
                                ),
                        )
                        .child(list),
                )
            })
            .when(show_undo_banner, |this| {
                let prompt = latest_history_prompt.unwrap_or_default();
                let banner_text = l.t_with("quick-ask-dismissed", &[("prompt", prompt.into())]);
                this.child(
                    h_flex()
                        .id("quick-ask-undo-banner")
                        .role(AccessRole::Group)
                        .test_support()
                        .aria_label(banner_text.clone())
                        .w_full()
                        .h(px(32.))
                        .flex_shrink_0()
                        .px(px(18.))
                        .gap(px(8.))
                        .bg(p.surface)
                        .border_t_1()
                        .border_color(p.border_subtle)
                        .items_center()
                        .justify_between()
                        .child(
                            h_flex()
                                .flex_1()
                                .min_w_0()
                                .gap(px(6.))
                                .items_center()
                                .child(
                                    Icon::new(IconName::Undo2)
                                        .xsmall()
                                        .text_color(p.muted_foreground),
                                )
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .text_size(px(12.))
                                        .text_color(p.muted_foreground)
                                        .truncate()
                                        .child(banner_text),
                                )
                                .when_some(latest_history_badge, |row, (label, color)| {
                                    row.child(
                                        div()
                                            .text_size(px(10.5))
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(color)
                                            .whitespace_nowrap()
                                            .flex_shrink_0()
                                            .child(label),
                                    )
                                }),
                        )
                        .child(
                            Button::new("quick-ask-undo")
                                .ghost()
                                .xsmall()
                                .label(l.t("quick-ask-undo"))
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.undo_quick_ask_dismiss(window, cx);
                                })),
                        ),
                )
            })
            .when(show_answer_pane, |this| {
                this.child(
                    v_flex()
                        .id("quick-ask-answer-pane")
                        .test_support()
                        .relative()
                        .w_full()
                        .min_w_0()
                        .when(standalone, |el| el.flex_1().min_h_0())
                        .when(!standalone, |el| {
                            el.flex_shrink(1.0)
                                .min_h_0()
                                .max_h(px(overlay_answer_max_h))
                        })
                        .border_t_1()
                        .border_color(p.border_subtle)
                        .overflow_hidden()
                        .child(
                            v_flex()
                                .id("quick-ask-answer-scroll")
                                .w_full()
                                .min_w_0()
                                .when(standalone, |el| el.size_full())
                                .when(!standalone, |el| el.max_h(px(overlay_answer_max_h)))
                                .px(px(18.))
                                .py(px(14.))
                                .gap(px(8.))
                                .overflow_y_scrollbar()
                                .when(is_streaming || latency_label.is_some(), |el| {
                                    el.child(
                                        h_flex()
                                            .items_center()
                                            .justify_between()
                                            .child(
                                                div()
                                                    .text_size(px(11.))
                                                    .font_weight(FontWeight::SEMIBOLD)
                                                    .text_color(if is_streaming {
                                                        p.primary
                                                    } else {
                                                        p.tertiary
                                                    })
                                                    .whitespace_nowrap()
                                                    .child(if is_streaming {
                                                        "ANSWER · Streaming…"
                                                    } else {
                                                        "ANSWER"
                                                    }),
                                            )
                                            .when_some(latency_label, |row, lat| {
                                                row.child(
                                                    div()
                                                        .text_size(px(11.))
                                                        .font_weight(FontWeight::MEDIUM)
                                                        .font_family(mono.clone())
                                                        .font_features(tabular_mono_features())
                                                        .text_color(p.tertiary)
                                                        .whitespace_nowrap()
                                                        .child(lat),
                                                )
                                            }),
                                    )
                                })
                                .when_some(error_text, |el, err| {
                                    let language = self.state.language;
                                    let pres = error_presentation(ErrorContext {
                                        raw_error: &err,
                                        stored_kind: error_kind.as_ref(),
                                        provider,
                                        model_label: Some(&model_id),
                                        allow_compact: false,
                                        allow_settings: !standalone,
                                        language,
                                    });
                                    let target_provider = pres.target_provider;
                                    let mut actions_row = h_flex()
                                        .w_full()
                                        .min_w_0()
                                        .flex_wrap()
                                        .gap(px(6.))
                                        .items_center();
                                    for (action_ix, action) in
                                        pres.actions.iter().copied().enumerate()
                                    {
                                        let btn_id = match action {
                                            ErrorAction::OpenProviderSettings { .. } => {
                                                "quick-ask-error-settings"
                                            }
                                            ErrorAction::SwitchModel => {
                                                "quick-ask-error-switch-model"
                                            }
                                            ErrorAction::Retry => "quick-ask-error-retry",
                                            ErrorAction::RescanLocalServers => {
                                                "quick-ask-error-rescan"
                                            }
                                            ErrorAction::CompactBranch => continue,
                                        };
                                        let mut btn =
                                            Button::new(btn_id).xsmall().label(action.label(language));
                                        btn = if action_ix == 0 {
                                            btn.outline()
                                        } else {
                                            btn.ghost()
                                        };
                                        btn = btn.on_click(cx.listener(
                                            move |this, _, window, cx| match action {
                                                ErrorAction::OpenProviderSettings { .. } => {
                                                    this.open_provider_settings(
                                                        this.state.quick_ask.provider_id,
                                                        target_provider,
                                                        window,
                                                        cx,
                                                    );
                                                }
                                                ErrorAction::SwitchModel => {
                                                    this.state.quick_ask.model_picker_open = true;
                                                    cx.notify();
                                                }
                                                ErrorAction::Retry => {
                                                    this.submit_quick_ask(window, cx);
                                                }
                                                ErrorAction::RescanLocalServers => {
                                                    if !this.state.local_discovery_in_progress {
                                                        this.state.local_discovery_in_progress =
                                                            true;
                                                        this.emit_command(
                                                            AppCommand::DiscoverLocalRuntimes,
                                                        );
                                                        cx.notify();
                                                    }
                                                }
                                                ErrorAction::CompactBranch => {}
                                            },
                                        ));
                                        actions_row = actions_row.child(btn);
                                    }
                                    let has_actions = !pres.actions.is_empty();
                                    let has_details = pres.details.is_some();
                                    if has_details {
                                        actions_row = actions_row.child(
                                            Button::new("quick-ask-error-details-toggle")
                                                .ghost()
                                                .xsmall()
                                                .icon(if error_details_open {
                                                    IconName::ChevronDown
                                                } else {
                                                    IconName::ChevronRight
                                                })
                                                .label(if error_details_open {
                                                    language.t("err-details-hide")
                                                } else {
                                                    language.t("err-details-show")
                                                })
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    this.state.quick_ask.error_details_open =
                                                        !this.state.quick_ask.error_details_open;
                                                    cx.notify();
                                                })),
                                        );
                                    }
                                    el.child(
                                        v_flex()
                                            .id("quick-ask-error")
                                            .test_support()
                                            .w_full()
                                            .min_w_0()
                                            .gap(px(8.))
                                            .px(px(10.))
                                            .py(px(8.))
                                            .rounded(px(8.))
                                            .bg(p.danger.opacity(0.12))
                                            .border_1()
                                            .border_color(p.danger.opacity(0.4))
                                            .child(
                                                h_flex()
                                                    .w_full()
                                                    .min_w_0()
                                                    .gap(px(8.))
                                                    .items_center()
                                                    .child(
                                                        Icon::new(IconName::TriangleAlert)
                                                            .small()
                                                            .flex_shrink_0()
                                                            .text_color(p.danger),
                                                    )
                                                    .child(
                                                        div()
                                                            .id("quick-ask-error-text")
                                                            .test_support()
                                                            .a11y_static_text(pres.headline.clone())
                                                            .flex_1()
                                                            .min_w_0()
                                                            .text_size(px(12.5))
                                                            .text_color(p.danger_on_tint)
                                                            .child(pres.headline),
                                                    ),
                                            )
                                            .when(has_actions || has_details, |this| {
                                                this.child(actions_row)
                                            })
                                            .when_some(
                                                pres.details.filter(|_| error_details_open),
                                                |this, details| {
                                                    this.child(
                                                        div()
                                                            .id("quick-ask-error-details")
                                                            .test_support()
                                                            .a11y_static_text(details.clone())
                                                            .w_full()
                                                            .min_w_0()
                                                            .px(px(8.))
                                                            .py(px(6.))
                                                            .rounded(px(4.))
                                                            .bg(p.background.opacity(0.55))
                                                            .border_1()
                                                            .border_color(p.danger.opacity(0.22))
                                                            .font_family(mono.clone())
                                                            .text_size(px(11.5))
                                                            .text_color(p.muted_foreground)
                                                            .child(details),
                                                    )
                                                },
                                            ),
                                    )
                                })
                                .when_some(reasoning_text, |el, reasoning| {
                                    el.child(
                                        v_flex()
                                            .id("quick-ask-reasoning")
                                            .test_support()
                                            .w_full()
                                            .min_w_0()
                                            .gap(px(6.))
                                            .child(
                                                div()
                                                    .id("quick-ask-reasoning-toggle")
                                                    .role(AccessRole::Button)
                                                    .aria_expanded(reasoning_open)
                                                    .test_support()
                                                    .aria_label(reasoning_label.clone())
                                                    .tab_index(0)
                                                    .tab_stop(true)
                                                    .cursor_pointer()
                                                    .rounded(px(4.))
                                                    .border_1()
                                                    .border_color(gpui_kit::transparent_black())
                                                    .flex()
                                                    .items_center()
                                                    .gap(px(5.))
                                                    .text_size(ui.px(11.5))
                                                    .font_weight(FontWeight::MEDIUM)
                                                    .font_family(mono.clone())
                                                    .font_features(tabular_mono_features())
                                                    .text_color(p.muted_foreground)
                                                    .hover(|s| s.text_color(p.foreground))
                                                    .shale_focus_ring(p)
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        let next = !this
                                                            .state
                                                            .quick_ask
                                                            .is_reasoning_expanded();
                                                        this.state.quick_ask.reasoning_expanded =
                                                            Some(next);
                                                        cx.notify();
                                                    }))
                                                    .child(
                                                        Icon::new(if reasoning_open {
                                                            IconName::ChevronDown
                                                        } else {
                                                            IconName::ChevronRight
                                                        })
                                                        .xsmall(),
                                                    )
                                                    .child(reasoning_label),
                                            )
                                            .when(reasoning_open, |box_el| {
                                                box_el.child(
                                                    div()
                                                        .id("quick-ask-reasoning-body")
                                                        .a11y_static_text(reasoning.clone())
                                                        .test_support()
                                                        .w_full()
                                                        .min_w_0()
                                                        .pl(px(12.))
                                                        .border_l_2()
                                                        .border_color(p.border)
                                                        .text_size(ui.px(12.5))
                                                        .line_height(ui.px(19.))
                                                        .text_color(p.muted_foreground)
                                                        .child(reasoning),
                                                )
                                            }),
                                    )
                                })
                                .when(has_response, |el| {
                                    el.child(
                                        div()
                                            .id("quick-ask-answer-body")
                                            .test_support()
                                            .w_full()
                                            .min_w_0()
                                            .child(
                                                model_markdown("quick-ask-md", response_text)
                                                    .style(build_markdown_style_with_typography(
                                                        p,
                                                        self.state.prose_size_px,
                                                        self.state.line_height,
                                                        ui,
                                                    ))
                                                    .blockquote_style(build_blockquote_style(p))
                                                    .selectable(true)
                                                    .stream_fade(is_streaming && !reduced_motion)
                                                    .code_block_actions(code_block_copy_actions),
                                            ),
                                    )
                                })
                                .children(ended_early)
                                .when(is_streaming && !has_response && !has_reasoning, |el| {
                                    el.child(
                                        div()
                                            .id("quick-ask-streaming-placeholder")
                                            .a11y_static_text("Thinking…")
                                            .test_support()
                                            .text_size(px(13.))
                                            .text_color(p.muted_foreground)
                                            .child("Thinking…"),
                                    )
                                })
                                .when(is_streaming, |el| {
                                    el.child(div().pt(px(2.)).child(render_streaming_caret(
                                        "stream-caret-quick-ask",
                                        p.primary,
                                        reduced_motion,
                                    )))
                                }),
                        ),
                )
            })
            .child(
                // Footer strip (36px)
                h_flex()
                    .id("quick-ask-footer")
                    .test_support()
                    .h(px(36.))
                    .flex_shrink_0()
                    .px(px(if compact_footer { 10. } else { 14. }))
                    .bg(p.surface)
                    .border_t_1()
                    .border_color(p.border_subtle)
                    .items_center()
                    .justify_between()
                    .gap(px(if compact_footer { 6. } else { 8. }))
                    .overflow_hidden()
                    .child(
                        h_flex()
                            .gap(px(if compact_footer { 6. } else { 8. }))
                            .items_center()
                            .min_w_0()
                            .overflow_hidden()
                            .child(if is_streaming {
                                Button::new("quick-ask-stop")
                                    .ghost()
                                    .xsmall()
                                    .icon(IconName::Square)
                                    .label("Stop")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.cancel_quick_ask(cx);
                                    }))
                                    .into_any_element()
                            } else {
                                h_flex()
                                    .gap(px(4.))
                                    .items_center()
                                    .flex_shrink_0()
                                    .child(kbd_chip("↵", cx))
                                    .child(
                                        div()
                                            .text_size(px(11.))
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(p.muted_foreground)
                                            .whitespace_nowrap()
                                            .child("Ask"),
                                    )
                                    .into_any_element()
                            })
                            .when(!compact_footer, |row| {
                                row.child(
                                    h_flex()
                                        .gap(px(4.))
                                        .items_center()
                                        .flex_shrink_0()
                                        .child(kbd_chip("Esc", cx))
                                        .child(
                                            div()
                                                .text_size(px(11.))
                                                .font_weight(FontWeight::MEDIUM)
                                                .text_color(p.muted_foreground)
                                                .whitespace_nowrap()
                                                .child("Dismiss"),
                                        ),
                                )
                            })
                            .child(
                                Button::new("quick-ask-promote")
                                    .ghost()
                                    .xsmall()
                                    .icon(IconName::ExternalLink)
                                    .label(if saving {
                                        "Saving…"
                                    } else {
                                        "Open in full chat"
                                    })
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.promote_quick_ask(window, cx);
                                    })),
                            )
                            .when(!compact_footer, |row| {
                                row.children(
                                    crate::actions::live_shortcut_label(
                                        cx,
                                        &crate::actions::SendPrompt,
                                    )
                                    .map(|key| kbd_chip(key, cx)),
                                )
                            })
                            // The standalone window only ever draws this card, so opening Arena
                            // there would discard the answer and show nothing in its place.
                            .when(!standalone, |row| {
                                row.child(
                                    Button::new("quick-ask-arena")
                                        .ghost()
                                        .xsmall()
                                        .icon(IconName::LayoutDashboard)
                                        .label("Open in Arena")
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.open_quick_ask_in_arena(window, cx);
                                        })),
                                )
                                .when(!compact_footer, |row| {
                                    row.children(
                                        crate::actions::live_shortcut_label(
                                            cx,
                                            &crate::actions::ToggleArenaMode,
                                        )
                                        .map(|key| kbd_chip(key, cx)),
                                    )
                                })
                            }),
                    )
                    .child(if is_local {
                        h_flex()
                            .gap(px(5.))
                            .items_center()
                            .min_w_0()
                            .flex_shrink_0()
                            .child(Icon::new(IconName::Cpu).xsmall().text_color(p.success))
                            .child(
                                div()
                                    .text_size(px(11.))
                                    .font_weight(FontWeight::MEDIUM)
                                    .font_family(mono)
                                    .text_color(p.muted_foreground)
                                    .max_w(px(if compact_footer { 96. } else { 140. }))
                                    .truncate()
                                    .child(format!("Local · {provider_label}")),
                            )
                            .into_any_element()
                    } else {
                        div()
                            .text_size(px(11.))
                            .font_weight(FontWeight::MEDIUM)
                            .font_family(mono)
                            .text_color(p.tertiary)
                            .max_w(px(if compact_footer { 96. } else { 140. }))
                            .truncate()
                            .flex_shrink_0()
                            .child(provider_label)
                            .into_any_element()
                    }),
            )
            .focus_trap("shale-quick-ask-card", &self.quick_ask_focus)
    }

    pub(crate) fn render_quick_ask_overlay(
        &self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let p = ShalePalette::from_app(cx);

        div()
            .id("shale-quick-ask-overlay")
            .test_support()
            .size_full()
            .bg(p.overlay_backdrop())
            .flex()
            .justify_center()
            .items_start()
            .pt(px(110.))
            .pb(px(24.))
            .overflow_hidden()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, window, cx| {
                    this.dismiss_quick_ask(window, cx);
                    // Otherwise whatever is behind the backdrop takes the restored focus.
                    window.prevent_default();
                }),
            )
            .child(self.render_quick_ask_card(window, cx))
    }
}
