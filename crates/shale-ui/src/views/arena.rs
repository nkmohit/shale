//! Side-by-side multi-model Arena comparison view (up to 4 hairline-separated columns).

use std::cell::RefCell;
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::sync::Arc;

use gpui_kit::TestSupportExt as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::Textarea;
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::tag::Tag;
use gpui_kit::component::text::TextView;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, IconName, Selectable as _, Sizable as _, h_flex,
    v_flex,
};
use gpui_kit::{
    Animation, AnimationExt as _, AnyElement, ClipboardItem, Context, ElementId, FontWeight,
    InteractiveElement as _, IntoElement, ParentElement as _, SharedString, Styled as _, Window,
    div, prelude::*, px,
};
use shale_core::diff::{DiffLine, LineDiff, compute_line_diff};
use shale_core::{AppCommand, MAX_ARENA_COLUMNS, MessageStatus, NotificationLevel};

use crate::motion::{
    ARENA_COLUMN_SLIDE_PX, arena_column_total_duration, render_streaming_caret, staggered_ease_out,
};
use crate::state::{
    AppMode, MIN_ARENA_COLUMNS, ModelPickerTarget, compute_arena_badges, is_missing_key_error,
    short_model_label,
};
use crate::theme::{
    ShalePalette, format_number, format_usd, platform_shortcut, provider_dot, tabular_mono_features,
};
use crate::views::ShaleRootView;
use crate::views::provider_setup::ProviderSetupTarget;
use crate::views::rich_blocks::uuid_element_key;
use crate::views::thread::{
    build_blockquote_style, build_markdown_style_with_typography, code_block_copy_actions,
};

fn apply_arena_column_stagger<E>(
    el: E,
    col_idx: usize,
    entrance_gen: u64,
    reduced_motion: bool,
) -> AnyElement
where
    E: IntoElement + Styled + 'static,
{
    if reduced_motion || entrance_gen == 0 {
        return el.into_any_element();
    }
    el.with_animation(
        ElementId::Name(SharedString::from(format!(
            "arena-col-stagger-{entrance_gen}-{col_idx}"
        ))),
        Animation::new(arena_column_total_duration(col_idx))
            .with_easing(move |t| staggered_ease_out(t, col_idx)),
        |el, progress| {
            el.opacity(progress)
                .mt(px((1.0 - progress) * ARENA_COLUMN_SLIDE_PX))
        },
    )
    .into_any_element()
}

impl ShaleRootView {
    pub(crate) fn render_arena(
        &self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let p = ShalePalette::from_app(cx);
        let mono = cx.theme().mono_font_family.clone();
        let reduced_motion = self.is_reduced_motion(cx);
        let entrance_gen = self.arena_entrance_generation;
        let vw: f32 = window.viewport_size().width.into();
        let sidebar_w = if self.state.sidebar_collapsed {
            48.0
        } else {
            240.0
        };
        let sync_scroll = self.state.arena_sync_scroll;
        let diff_mode = self.state.arena_diff_mode;
        let session = self.state.arena_session.as_ref();
        let slots = if session.is_none() {
            Some(self.state.resolved_arena_targets())
        } else {
            None
        };
        let col_count = session
            .map(|s| s.columns.len().max(1))
            .unwrap_or_else(|| slots.as_ref().map_or(1, |s| s.len().max(1)));
        let can_remove_col = col_count > MIN_ARENA_COLUMNS;
        let is_arena_streaming = self.state.is_arena_streaming();
        let col_w = ((vw - sidebar_w - 24.0) / col_count as f32).max(120.0);
        let compact_col = col_w < 240.0;
        let compact_topbar = vw < 1180.0;

        let winner_target = session.and_then(|s| {
            let idx = s.winner?;
            let col = s.columns.get(idx)?;
            if !matches!(col.status, MessageStatus::Complete) || col.content.trim().is_empty() {
                return None;
            }
            Some((s.id, idx))
        });

        let prompt_echo: SharedString = self
            .state
            .arena_prompt_shared()
            .filter(|s| !s.is_empty())
            .map(SharedString::from)
            .unwrap_or_else(|| {
                SharedString::from("Compare up to 4 models side-by-side on the same prompt")
            });

        let top_bar = h_flex()
            .h(px(40.))
            .px(px(14.))
            .border_b_1()
            .border_color(p.border)
            .bg(p.surface)
            .items_center()
            .justify_between()
            .gap(px(10.))
            .flex_shrink_0()
            .min_w_0()
            .child(
                h_flex()
                    .gap(px(8.))
                    .items_center()
                    .min_w_0()
                    .flex_1()
                    .child(
                        Icon::new(IconName::LayoutDashboard)
                            .small()
                            .text_color(p.primary),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_size(px(13.))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(p.foreground)
                            .child(prompt_echo),
                    )
                    .child(
                        Tag::custom(p.elevated, p.muted_foreground, p.border)
                            .outline()
                            .small()
                            .child(
                                div()
                                    .text_size(px(11.))
                                    .font_weight(FontWeight::MEDIUM)
                                    .font_family(mono.clone())
                                    .font_features(tabular_mono_features())
                                    .whitespace_nowrap()
                                    .child(crate::state::format_model_count(col_count)),
                            ),
                    ),
            )
            .child(
                h_flex()
                    .gap(px(6.))
                    .items_center()
                    .flex_shrink_0()
                    .when_some(winner_target, |this, (winner_sess_id, winner_idx)| {
                        this.child(
                            Button::new("arena-copy-winner")
                                .outline()
                                .xsmall()
                                .icon(IconName::Copy)
                                .label(if compact_topbar {
                                    "Copy"
                                } else {
                                    "Copy winner"
                                })
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    if let Some(s) = &this.state.arena_session
                                        && s.id == winner_sess_id
                                        && let Some(col) = s.columns.get(winner_idx)
                                        && matches!(col.status, MessageStatus::Complete)
                                        && !col.content.trim().is_empty()
                                    {
                                        let copy_model = col.model_id.clone();
                                        cx.write_to_clipboard(ClipboardItem::new_string(
                                            col.content.clone(),
                                        ));
                                        this.state.push_notification(
                                            NotificationLevel::Success,
                                            "Copied winner",
                                            format!("Copied {copy_model} response"),
                                        );
                                        cx.notify();
                                    }
                                })),
                        )
                        .child(
                            Button::new("arena-continue-winner")
                                .outline()
                                .xsmall()
                                .icon(IconName::ExternalLink)
                                .label(if compact_topbar {
                                    "To chat"
                                } else {
                                    "Continue in chat"
                                })
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    if let Some(s) = &this.state.arena_session
                                        && s.id == winner_sess_id
                                        && let Some(col) = s.columns.get(winner_idx)
                                        && matches!(col.status, MessageStatus::Complete)
                                        && !col.content.trim().is_empty()
                                    {
                                        let prompt = s.prompt.clone();
                                        let response = col.content.clone();
                                        let provider = col.provider_kind;
                                        let model_id = col.model_id.clone();
                                        this.emit_promote_to_chat(
                                            prompt, response, provider, model_id, None, None,
                                        );
                                        this.set_mode(AppMode::Chat, window, cx);
                                    }
                                })),
                        )
                    })
                    .child(
                        Button::new("arena-diff-toggle")
                            .outline()
                            .xsmall()
                            .selected(diff_mode)
                            .disabled(col_count < 2)
                            .label(if compact_topbar {
                                "Diff"
                            } else {
                                "Diff vs Winner"
                            })
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.state.arena_diff_mode = !this.state.arena_diff_mode;
                                cx.notify();
                            })),
                    )
                    .child(
                        Button::new("arena-sync-scroll")
                            .ghost()
                            .xsmall()
                            .selected(sync_scroll)
                            .label(if compact_topbar {
                                if sync_scroll { "Sync: On" } else { "Sync: Off" }
                            } else if sync_scroll {
                                "Sync scroll: On"
                            } else {
                                "Sync scroll: Off"
                            })
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.state.arena_sync_scroll = !this.state.arena_sync_scroll;
                                if this.state.arena_sync_scroll {
                                    this.sync_arena_scroll_from(0);
                                }
                                cx.notify();
                            })),
                    )
                    .child(
                        Button::new("arena-add-column")
                            .outline()
                            .xsmall()
                            .icon(IconName::Plus)
                            .label(if compact_topbar { "Add" } else { "Add model" })
                            .disabled(is_arena_streaming || col_count >= MAX_ARENA_COLUMNS)
                            .on_click(cx.listener(|this, _, _, cx| {
                                if this.state.add_arena_slot() {
                                    cx.notify();
                                }
                            })),
                    ),
            );

        let badges = session.map(compute_arena_badges).unwrap_or_default();
        let any_column_has_badges = badges
            .iter()
            .any(|b| b.fastest_ttft || b.lowest_cost || b.highest_tps);

        let mut cols_row = div()
            .flex()
            .flex_row()
            .items_stretch()
            .flex_1()
            .h_full()
            .min_h_0()
            .w_full()
            .rounded(px(8.))
            .border_1()
            .border_color(p.border)
            .bg(p.background)
            .overflow_hidden();

        if let Some(sess) = session {
            let sess_id = sess.id;
            let winner = sess.winner;
            let baseline_idx = winner
                .or_else(|| {
                    sess.columns.iter().position(|c| {
                        matches!(c.status, MessageStatus::Complete) && !c.content.trim().is_empty()
                    })
                })
                .unwrap_or(0)
                .min(sess.columns.len().saturating_sub(1));
            let baseline_content: &str = sess
                .columns
                .get(baseline_idx)
                .map_or("", |c| c.content.as_str());
            let baseline_label = if diff_mode && sess.columns.len() >= 2 {
                sess.columns
                    .get(baseline_idx)
                    .map(|c| {
                        let s = short_model_label(&c.model_id);
                        s.strip_suffix("-20250514").unwrap_or(&s).to_owned()
                    })
                    .unwrap_or_else(|| "Winner".into())
            } else {
                String::new()
            };
            let md_style = build_markdown_style_with_typography(
                p,
                self.state.prose_size_px,
                self.state.line_height,
            );
            let bq_style = build_blockquote_style(p);

            for (idx, col) in sess.columns.iter().enumerate() {
                let is_winner = winner == Some(idx);
                let is_streaming = matches!(
                    col.status,
                    MessageStatus::Pending | MessageStatus::Streaming
                );
                let error_message = match &col.status {
                    MessageStatus::Error(msg) => Some(msg.as_str()),
                    _ => None,
                };
                let is_error = error_message.is_some();
                let can_select_or_continue =
                    matches!(col.status, MessageStatus::Complete) && !col.content.trim().is_empty();
                let col_badges = badges.get(idx).copied().unwrap_or_default();
                let is_fastest_ttft = col_badges.fastest_ttft;
                let is_cheapest = col_badges.lowest_cost;
                let is_highest_tps = col_badges.highest_tps;

                let status_badge = match &col.status {
                    MessageStatus::Streaming | MessageStatus::Pending => h_flex()
                        .gap(px(4.))
                        .items_center()
                        .flex_shrink_0()
                        .child(
                            Icon::new(IconName::LoaderCircle)
                                .xsmall()
                                .text_color(p.primary),
                        )
                        .when(!compact_col, |this| {
                            this.child(
                                div()
                                    .text_size(px(11.))
                                    .font_weight(FontWeight::MEDIUM)
                                    .font_family(mono.clone())
                                    .font_features(tabular_mono_features())
                                    .text_color(p.primary)
                                    .whitespace_nowrap()
                                    .child(
                                        col.latency
                                            .map(|l| format!("{:.0} tok/s", l.tokens_per_sec))
                                            .unwrap_or_else(|| "streaming".into()),
                                    ),
                            )
                        })
                        .into_any_element(),
                    MessageStatus::Complete => Icon::new(IconName::CircleCheck)
                        .xsmall()
                        .text_color(p.success)
                        .into_any_element(),
                    MessageStatus::Error(_) => h_flex()
                        .gap(px(4.))
                        .items_center()
                        .flex_shrink_0()
                        .child(
                            Icon::new(IconName::CircleAlert)
                                .xsmall()
                                .text_color(p.danger),
                        )
                        .when(!compact_col, |this| {
                            this.child(
                                div()
                                    .text_size(px(11.))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(p.danger)
                                    .whitespace_nowrap()
                                    .child("error"),
                            )
                        })
                        .into_any_element(),
                    MessageStatus::Cancelled => div()
                        .text_size(px(11.))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(p.tertiary)
                        .whitespace_nowrap()
                        .child("stopped")
                        .into_any_element(),
                };

                let md_id: ElementId = (
                    "arena-col-md",
                    uuid_element_key(sess_id.as_uuid(), idx as u64),
                )
                    .into();
                let col_model_label: SharedString = self
                    .state
                    .arena_column_model_id_shared(idx)
                    .map(SharedString::from)
                    .unwrap_or_default();
                let col_content_shared = || -> SharedString {
                    self.state
                        .arena_column_content_shared(idx)
                        .map(SharedString::from)
                        .unwrap_or_default()
                };
                let scroll_handle = self
                    .arena_scroll_handles
                    .get(idx)
                    .cloned()
                    .unwrap_or_default();

                let ttft_str = col
                    .latency
                    .map(|l| format!("{}ms", l.ttft_ms))
                    .unwrap_or_else(|| "—".into());
                let tps_str = col
                    .latency
                    .map(|l| {
                        if compact_col {
                            format!("{:.0}/s", l.tokens_per_sec)
                        } else {
                            format!("{:.0} tok/s", l.tokens_per_sec)
                        }
                    })
                    .unwrap_or_else(|| "—".into());
                let tok_str = col
                    .usage
                    .map(|u| format!("{} tok", format_number(u.total_tokens())))
                    .unwrap_or_else(|| "—".into());
                let cost_str = col.cost_usd.map(format_usd).unwrap_or_else(|| "—".into());

                let col_el = v_flex()
                    .id(("arena-col", idx))
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .when(idx > 0, |this| this.border_l_1().border_color(p.border))
                    .when(is_winner, |this| this.border_t_2().border_color(p.primary))
                    .child(
                        // Column header (40px)
                        h_flex()
                            .h(px(40.))
                            .px(px(10.))
                            .border_b_1()
                            .border_color(p.border_subtle)
                            .bg(if is_winner {
                                p.primary.opacity(0.08)
                            } else {
                                p.surface
                            })
                            .items_center()
                            .justify_between()
                            .gap(px(6.))
                            .flex_shrink_0()
                            .min_w_0()
                            .child(
                                h_flex()
                                    .id(SharedString::from(format!("arena-col-model-{idx}")))
                                    .test_support()
                                    .aria_label(format!("Choose model for column {}", idx + 1))
                                    .when(!is_arena_streaming, |el| {
                                        el.cursor_pointer().hover(|s| s.bg(p.sidebar_hover))
                                    })
                                    .h(px(26.))
                                    .px(px(6.))
                                    .rounded(px(5.))
                                    .gap(px(6.))
                                    .items_center()
                                    .min_w_0()
                                    .flex_1()
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        if this.state.is_arena_streaming() {
                                            return;
                                        }
                                        this.open_model_picker(
                                            ModelPickerTarget::ArenaSlot(idx),
                                            window,
                                            cx,
                                        );
                                    }))
                                    .child(provider_dot(col.provider_kind, cx))
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .text_size(px(12.5))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(p.foreground)
                                            .truncate()
                                            .child(col_model_label),
                                    )
                                    .child(
                                        Icon::new(IconName::ChevronDown)
                                            .xsmall()
                                            .text_color(p.tertiary),
                                    ),
                            )
                            .child(
                                h_flex()
                                    .gap(px(4.))
                                    .items_center()
                                    .flex_shrink_0()
                                    .when(is_winner, |this| {
                                        this.child(
                                            Icon::new(IconName::StarFill)
                                                .xsmall()
                                                .text_color(p.primary),
                                        )
                                    })
                                    .child(status_badge)
                                    .child(
                                        Button::new(SharedString::from(format!(
                                            "arena-remove-col-{idx}"
                                        )))
                                        .ghost()
                                        .xsmall()
                                        .icon(IconName::Close)
                                        .disabled(is_arena_streaming || !can_remove_col)
                                        .accessibility_label(format!("Remove column {}", idx + 1))
                                        .tooltip(if is_arena_streaming {
                                            "Wait for streaming to finish"
                                        } else if can_remove_col {
                                            "Remove model column"
                                        } else {
                                            "Minimum 2 models required"
                                        })
                                        .on_click(
                                            cx.listener(move |this, _, _, cx| {
                                                if this.state.remove_arena_slot(idx) {
                                                    cx.notify();
                                                }
                                            }),
                                        ),
                                    ),
                            ),
                    )
                    .when(any_column_has_badges, |this| {
                        let mut strip = h_flex()
                            .h(px(26.))
                            .px(px(10.))
                            .gap(px(5.))
                            .border_b_1()
                            .border_color(p.border_subtle)
                            .bg(p.background.opacity(0.6))
                            .items_center()
                            .overflow_hidden()
                            .flex_shrink_0();
                        if is_fastest_ttft {
                            strip = strip.child(
                                div()
                                    .id(SharedString::from(format!("arena-badge-fastest-{idx}")))
                                    .test_support()
                                    .aria_label("Fastest TTFT")
                                    .px(px(6.))
                                    .py(px(1.))
                                    .rounded(px(4.))
                                    .bg(p.success.opacity(0.14))
                                    .border_1()
                                    .border_color(p.success.opacity(0.40))
                                    .text_size(px(10.5))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .font_family(mono.clone())
                                    .text_color(p.success)
                                    .whitespace_nowrap()
                                    .flex_shrink_0()
                                    .child("Fastest TTFT"),
                            );
                        }
                        if is_cheapest {
                            strip = strip.child(
                                div()
                                    .id(SharedString::from(format!("arena-badge-cheapest-{idx}")))
                                    .test_support()
                                    .aria_label("Lowest Cost")
                                    .px(px(6.))
                                    .py(px(1.))
                                    .rounded(px(4.))
                                    .bg(p.success.opacity(0.14))
                                    .border_1()
                                    .border_color(p.success.opacity(0.40))
                                    .text_size(px(10.5))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .font_family(mono.clone())
                                    .text_color(p.success)
                                    .whitespace_nowrap()
                                    .flex_shrink_0()
                                    .child("Lowest Cost"),
                            );
                        }
                        if is_highest_tps {
                            strip = strip.child(
                                div()
                                    .id(SharedString::from(format!("arena-badge-tps-{idx}")))
                                    .test_support()
                                    .aria_label("Highest tok/s")
                                    .px(px(6.))
                                    .py(px(1.))
                                    .rounded(px(4.))
                                    .bg(p.primary.opacity(0.14))
                                    .border_1()
                                    .border_color(p.primary.opacity(0.40))
                                    .text_size(px(10.5))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .font_family(mono.clone())
                                    .text_color(p.primary)
                                    .whitespace_nowrap()
                                    .flex_shrink_0()
                                    .child("Highest tok/s"),
                            );
                        }
                        if !is_fastest_ttft && !is_cheapest && !is_highest_tps && is_winner {
                            strip = strip.child(
                                div()
                                    .px(px(6.))
                                    .py(px(1.))
                                    .rounded(px(4.))
                                    .bg(p.primary.opacity(0.12))
                                    .border_1()
                                    .border_color(p.primary.opacity(0.35))
                                    .text_size(px(10.5))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .font_family(mono.clone())
                                    .text_color(p.primary)
                                    .whitespace_nowrap()
                                    .child("Selected Winner"),
                            );
                        }
                        this.child(strip)
                    })
                    .child(
                        // Scrollable Markdown body (or Myers Diff vs Winner) with subtle bottom fade
                        div()
                            .id(("arena-col-scroll-wrap", idx))
                            .relative()
                            .flex_1()
                            .min_h_0()
                            .w_full()
                            .overflow_hidden()
                            .child(
                                v_flex()
                                    .id(SharedString::from(format!("arena-col-body-{idx}")))
                                    .size_full()
                                    .px(px(14.))
                                    .pt(px(12.))
                                    .pb(px(22.))
                                    .overflow_y_scroll()
                                    .track_scroll(&scroll_handle)
                                    .on_scroll(cx.listener(move |this, _, _, cx| {
                                        this.sync_arena_scroll_from(idx);
                                        cx.notify();
                                    }))
                                    .child(if let Some(err) = error_message {
                                        let display_err: SharedString = if err.trim().is_empty() {
                                            SharedString::from("Request failed")
                                        } else {
                                            SharedString::from(err.to_owned())
                                        };
                                        let missing_key = is_missing_key_error(err);
                                        let error_provider = col.provider_kind;
                                        let error_card = v_flex()
                                            .id(SharedString::from(format!(
                                                "arena-col-error-{idx}"
                                            )))
                                            .test_support()
                                            .aria_label(format!("Error: {display_err}"))
                                            .w_full()
                                            .p(px(12.))
                                            .gap(px(8.))
                                            .rounded(px(8.))
                                            .bg(p.danger.opacity(0.08))
                                            .border_1()
                                            .border_color(p.danger.opacity(0.35))
                                            .child(
                                                h_flex()
                                                    .gap(px(6.))
                                                    .items_center()
                                                    .child(
                                                        Icon::new(IconName::CircleAlert)
                                                            .small()
                                                            .text_color(p.danger),
                                                    )
                                                    .child(
                                                        div()
                                                            .text_size(px(12.5))
                                                            .font_weight(FontWeight::SEMIBOLD)
                                                            .text_color(p.danger)
                                                            .child("Request failed"),
                                                    ),
                                            )
                                            .child(
                                                div()
                                                    .id(SharedString::from(format!(
                                                        "arena-col-error-msg-{idx}"
                                                    )))
                                                    .test_support()
                                                    .aria_label(display_err.clone())
                                                    .text_size(px(12.))
                                                    .line_height(px(18.))
                                                    .text_color(p.foreground)
                                                    .child(display_err),
                                            )
                                            .child(
                                                h_flex()
                                                    .pt(px(2.))
                                                    .gap(px(6.))
                                                    .child(
                                                        Button::new(SharedString::from(format!(
                                                            "arena-col-configure-provider-{idx}"
                                                        )))
                                                        .outline()
                                                        .xsmall()
                                                        .icon(IconName::Settings)
                                                        .label(if missing_key {
                                                            "Add API key"
                                                        } else {
                                                            "Configure provider"
                                                        })
                                                        .on_click(cx.listener(
                                                            move |this, _, window, cx| {
                                                                this.open_provider_settings(
                                                                    None,
                                                                    error_provider,
                                                                    window,
                                                                    cx,
                                                                );
                                                            },
                                                        )),
                                                    )
                                                    .when(missing_key, |this| {
                                                        this.child(
                                                            Button::new(SharedString::from(
                                                                format!(
                                                                    "arena-col-switch-model-{idx}"
                                                                ),
                                                            ))
                                                            .ghost()
                                                            .xsmall()
                                                            .label("Switch model")
                                                            .on_click(cx.listener(
                                                                move |this, _, window, cx| {
                                                                    this.open_model_picker(
                                                                    ModelPickerTarget::ArenaSlot(
                                                                        idx,
                                                                    ),
                                                                    window,
                                                                    cx,
                                                                );
                                                                },
                                                            )),
                                                        )
                                                    }),
                                            );

                                        if col.content.trim().is_empty() {
                                            error_card.into_any_element()
                                        } else {
                                            let partial_content = col_content_shared();
                                            v_flex()
                                                .id(SharedString::from(format!(
                                                    "arena-col-partial-{idx}"
                                                )))
                                                .test_support()
                                                .aria_label(partial_content.clone())
                                                .w_full()
                                                .gap(px(12.))
                                                .child(
                                                    TextView::markdown(md_id, partial_content)
                                                        .style(md_style.clone())
                                                        .blockquote_style(bq_style.clone())
                                                        .selectable(true)
                                                        .stream_fade(false)
                                                        .code_block_actions(
                                                            code_block_copy_actions,
                                                        ),
                                                )
                                                .child(error_card)
                                                .into_any_element()
                                        }
                                    } else if diff_mode && sess.columns.len() >= 2 {
                                        if idx == baseline_idx {
                                            v_flex()
                                                .id(SharedString::from(format!(
                                                    "arena-diff-baseline-{idx}"
                                                )))
                                                .test_support()
                                                .aria_label("Diff baseline column")
                                                .w_full()
                                                .gap(px(10.))
                                                .child(
                                                    h_flex()
                                                        .px(px(8.))
                                                        .py(px(5.))
                                                        .rounded(px(6.))
                                                        .bg(p.primary.opacity(0.10))
                                                        .border_1()
                                                        .border_color(p.primary.opacity(0.32))
                                                        .items_center()
                                                        .justify_between()
                                                        .child(
                                                            div()
                                                                .text_size(px(11.))
                                                                .font_weight(FontWeight::SEMIBOLD)
                                                                .font_family(mono.clone())
                                                                .text_color(p.primary)
                                                                .child(if is_winner {
                                                                    "Baseline · Winner"
                                                                } else {
                                                                    "Baseline"
                                                                }),
                                                        )
                                                        .child(
                                                            div()
                                                                .text_size(px(10.5))
                                                                .font_family(mono.clone())
                                                                .text_color(p.muted_foreground)
                                                                .child(format!(
                                                                    "{} lines",
                                                                    col.content.lines().count()
                                                                )),
                                                        ),
                                                )
                                                .child(
                                                    TextView::markdown(md_id, col_content_shared())
                                                        .style(md_style.clone())
                                                        .blockquote_style(bq_style.clone())
                                                        .selectable(true)
                                                        .stream_fade(
                                                            is_streaming && !reduced_motion,
                                                        )
                                                        .code_block_actions(
                                                            code_block_copy_actions,
                                                        ),
                                                )
                                                .when(is_streaming, |this| {
                                                    this.child(div().pt(px(2.)).child(
                                                        render_streaming_caret(
                                                            SharedString::from(format!(
                                                                "stream-caret-arena-{idx}"
                                                            )),
                                                            p.primary,
                                                            reduced_motion,
                                                        ),
                                                    ))
                                                })
                                                .into_any_element()
                                        } else {
                                            render_arena_myers_diff(
                                                &self.arena_diff_cache,
                                                idx,
                                                baseline_content,
                                                &baseline_label,
                                                &col.content,
                                                p,
                                                mono.clone(),
                                            )
                                            .into_any_element()
                                        }
                                    } else {
                                        let md = TextView::markdown(md_id, col_content_shared())
                                            .style(md_style.clone())
                                            .blockquote_style(bq_style.clone())
                                            .selectable(true)
                                            .stream_fade(is_streaming && !reduced_motion)
                                            .code_block_actions(code_block_copy_actions);
                                        if is_streaming {
                                            v_flex()
                                                .w_full()
                                                .min_w_0()
                                                .gap(px(2.))
                                                .child(md)
                                                .child(render_streaming_caret(
                                                    SharedString::from(format!(
                                                        "stream-caret-arena-{idx}"
                                                    )),
                                                    p.primary,
                                                    reduced_motion,
                                                ))
                                                .into_any_element()
                                        } else {
                                            md.into_any_element()
                                        }
                                    }),
                            )
                            .child(
                                div()
                                    .absolute()
                                    .left_0()
                                    .right_0()
                                    .bottom_0()
                                    .h(px(16.))
                                    .bg(p.background.opacity(0.68)),
                            )
                            .vertical_scrollbar(&scroll_handle),
                    )
                    .child(
                        // Responsive telemetry strip (drops middle tok item when narrow < 240px)
                        if is_error
                            && col.latency.is_none()
                            && col.usage.is_none()
                            && col.cost_usd.is_none()
                        {
                            h_flex()
                                .h(px(32.))
                                .px(px(10.))
                                .border_t_1()
                                .border_color(p.border_subtle)
                                .bg(p.surface)
                                .items_center()
                                .gap(px(5.))
                                .flex_shrink_0()
                                .overflow_hidden()
                                .text_size(px(11.))
                                .font_weight(FontWeight::MEDIUM)
                                .font_family(mono.clone())
                                .font_features(tabular_mono_features())
                                .text_color(p.danger.opacity(0.85))
                                .child("Failed · no telemetry")
                        } else {
                            h_flex()
                                .h(px(32.))
                                .px(px(10.))
                                .border_t_1()
                                .border_color(p.border_subtle)
                                .bg(p.surface)
                                .items_center()
                                .gap(px(5.))
                                .flex_shrink_0()
                                .overflow_hidden()
                                .text_size(px(11.))
                                .font_weight(FontWeight::MEDIUM)
                                .font_family(mono.clone())
                                .font_features(tabular_mono_features())
                                .child(
                                    div()
                                        .whitespace_nowrap()
                                        .flex_shrink_0()
                                        .text_color(if is_fastest_ttft {
                                            p.success
                                        } else {
                                            p.muted_foreground
                                        })
                                        .child(if compact_col {
                                            ttft_str
                                        } else {
                                            format!("TTFT {ttft_str}")
                                        }),
                                )
                                .child(div().text_color(p.border).child("·"))
                                .child(
                                    div()
                                        .whitespace_nowrap()
                                        .flex_shrink_0()
                                        .text_color(if is_highest_tps {
                                            p.primary
                                        } else {
                                            p.muted_foreground
                                        })
                                        .child(tps_str),
                                )
                                .when(!compact_col, |this| {
                                    this.child(div().text_color(p.border).child("·")).child(
                                        div()
                                            .whitespace_nowrap()
                                            .flex_shrink_0()
                                            .text_color(p.muted_foreground)
                                            .child(tok_str),
                                    )
                                })
                                .child(div().text_color(p.border).child("·"))
                                .child(
                                    div()
                                        .whitespace_nowrap()
                                        .flex_shrink_0()
                                        .text_color(if is_cheapest {
                                            p.success
                                        } else {
                                            p.muted_foreground
                                        })
                                        .child(cost_str),
                                )
                        },
                    )
                    .child(
                        // Column actions footer (compact labels at 1024px so both buttons stay 1-line)
                        h_flex()
                            .h(px(40.))
                            .px(px(8.))
                            .border_t_1()
                            .border_color(p.border_subtle)
                            .bg(p.surface)
                            .items_center()
                            .justify_between()
                            .gap(px(6.))
                            .flex_shrink_0()
                            .overflow_hidden()
                            .child(
                                Button::new(SharedString::from(format!("arena-pick-winner-{idx}")))
                                    .outline()
                                    .xsmall()
                                    .selected(is_winner)
                                    .disabled(!can_select_or_continue)
                                    .icon(if is_winner {
                                        IconName::StarFill
                                    } else {
                                        IconName::Star
                                    })
                                    .label(if is_winner {
                                        "Winner"
                                    } else if compact_col {
                                        "Win"
                                    } else {
                                        "Pick winner"
                                    })
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        if let Some(s) = &mut this.state.arena_session
                                            && s.id == sess_id
                                            && let Some(c) = s.columns.get(idx)
                                            && matches!(c.status, MessageStatus::Complete)
                                            && !c.content.trim().is_empty()
                                        {
                                            let _ = s.pick_winner(idx);
                                            this.emit_command(AppCommand::PickArenaWinner {
                                                session_id: sess_id,
                                                column_index: idx,
                                            });
                                            cx.notify();
                                        }
                                    })),
                            )
                            .child(
                                Button::new(SharedString::from(format!(
                                    "arena-continue-chat-{idx}"
                                )))
                                .ghost()
                                .xsmall()
                                .disabled(!can_select_or_continue)
                                .label(if compact_col {
                                    "Chat →"
                                } else {
                                    "Continue →"
                                })
                                .on_click(cx.listener(
                                    move |this, _, window, cx| {
                                        if let Some(s) = &this.state.arena_session
                                            && s.id == sess_id
                                            && let Some(c) = s.columns.get(idx)
                                            && matches!(c.status, MessageStatus::Complete)
                                            && !c.content.trim().is_empty()
                                        {
                                            let prompt = s.prompt.clone();
                                            let response = c.content.clone();
                                            let provider = c.provider_kind;
                                            let model_id = c.model_id.clone();
                                            this.emit_promote_to_chat(
                                                prompt, response, provider, model_id, None, None,
                                            );
                                            this.set_mode(AppMode::Chat, window, cx);
                                        }
                                    },
                                )),
                            ),
                    );

                cols_row = cols_row.child(apply_arena_column_stagger(
                    col_el,
                    idx,
                    entrance_gen,
                    reduced_motion,
                ));
            }
        } else if let Some(slots) = slots {
            for (idx, slot) in slots.iter().enumerate() {
                let model_label = self.state.arena_model_short_name(
                    slot.provider_id,
                    slot.provider_kind,
                    &slot.model_id,
                );
                let is_ready = self
                    .state
                    .is_provider_ready(slot.provider_id, slot.provider_kind);
                let status_label = self
                    .state
                    .provider_readiness_label(slot.provider_id, slot.provider_kind);
                let status_color = if is_ready {
                    p.success
                } else if slot.provider_kind.is_local() {
                    p.tertiary
                } else {
                    p.warning
                };
                let provider_label = slot
                    .provider_id
                    .and_then(|pid| self.state.providers.iter().find(|c| c.id == pid))
                    .map_or_else(
                        || slot.provider_kind.display_name().to_owned(),
                        |c| c.display_name.clone(),
                    );

                let empty_col = v_flex()
                    .id(("arena-empty-col", idx))
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .when(idx > 0, |this| this.border_l_1().border_color(p.border))
                    .child(
                        h_flex()
                            .h(px(40.))
                            .px(px(10.))
                            .border_b_1()
                            .border_color(p.border_subtle)
                            .bg(p.surface)
                            .items_center()
                            .justify_between()
                            .gap(px(6.))
                            .flex_shrink_0()
                            .min_w_0()
                            .child(
                                h_flex()
                                    .id(SharedString::from(format!("arena-col-model-{idx}")))
                                    .test_support()
                                    .aria_label(format!(
                                        "Choose model for slot {}: {model_label}",
                                        idx + 1
                                    ))
                                    .cursor_pointer()
                                    .h(px(26.))
                                    .px(px(6.))
                                    .rounded(px(5.))
                                    .hover(|s| s.bg(p.sidebar_hover))
                                    .gap(px(6.))
                                    .items_center()
                                    .min_w_0()
                                    .flex_1()
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.open_model_picker(
                                            ModelPickerTarget::ArenaSlot(idx),
                                            window,
                                            cx,
                                        );
                                    }))
                                    .child(provider_dot(slot.provider_kind, cx))
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .text_size(px(12.5))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(p.foreground)
                                            .truncate()
                                            .child(model_label.clone()),
                                    )
                                    .child(
                                        Icon::new(IconName::ChevronDown)
                                            .xsmall()
                                            .text_color(p.tertiary),
                                    ),
                            )
                            .child(
                                Button::new(SharedString::from(format!("arena-remove-col-{idx}")))
                                    .ghost()
                                    .xsmall()
                                    .icon(IconName::Close)
                                    .disabled(!can_remove_col)
                                    .accessibility_label(format!("Remove column {}", idx + 1))
                                    .tooltip(if can_remove_col {
                                        "Remove model column"
                                    } else {
                                        "Minimum 2 models required"
                                    })
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        if this.state.remove_arena_slot(idx) {
                                            cx.notify();
                                        }
                                    })),
                            ),
                    )
                    .child(
                        v_flex()
                            .flex_1()
                            .w_full()
                            .px(px(14.))
                            .items_center()
                            .justify_center()
                            .gap(px(8.))
                            .child(
                                div()
                                    .text_size(px(11.))
                                    .font_weight(FontWeight::MEDIUM)
                                    .font_family(mono.clone())
                                    .text_color(p.tertiary)
                                    .child(format!("Slot {}", idx + 1)),
                            )
                            .child(
                                h_flex()
                                    .gap(px(6.))
                                    .items_center()
                                    .max_w_full()
                                    .child(provider_dot(slot.provider_kind, cx))
                                    .child(
                                        div()
                                            .text_size(px(13.))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(p.foreground)
                                            .truncate()
                                            .child(model_label),
                                    ),
                            )
                            .child(
                                h_flex()
                                    .gap(px(6.))
                                    .items_center()
                                    .child(
                                        div()
                                            .text_size(px(11.5))
                                            .text_color(p.muted_foreground)
                                            .child(provider_label),
                                    )
                                    .child(
                                        div()
                                            .px(px(6.))
                                            .py(px(1.))
                                            .rounded(px(4.))
                                            .bg(status_color.opacity(0.12))
                                            .border_1()
                                            .border_color(status_color.opacity(0.35))
                                            .text_size(px(10.))
                                            .font_weight(FontWeight::MEDIUM)
                                            .font_family(mono.clone())
                                            .text_color(status_color)
                                            .whitespace_nowrap()
                                            .child(status_label),
                                    ),
                            )
                            .child(
                                Button::new(SharedString::from(format!("arena-slot-choose-{idx}")))
                                    .outline()
                                    .xsmall()
                                    .label("Choose model")
                                    .accessibility_label(format!(
                                        "Choose model for slot {}",
                                        idx + 1
                                    ))
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.open_model_picker(
                                            ModelPickerTarget::ArenaSlot(idx),
                                            window,
                                            cx,
                                        );
                                    })),
                            ),
                    );
                cols_row = cols_row.child(apply_arena_column_stagger(
                    empty_col,
                    idx,
                    entrance_gen,
                    reduced_motion,
                ));
            }
        }

        // Shared Arena bottom composer
        let run_label = format!("Run ×{col_count}");
        let mut arena_composer_card = v_flex()
            .w_full()
            .max_w(px(860.))
            .mx_auto()
            .rounded(px(10.))
            .bg(p.popover)
            .border_1()
            .border_color(p.input_border)
            .overflow_hidden();

        let unready_targets = self.state.unready_arena_targets();
        let run_blocked = !unready_targets.is_empty();
        // Slot models are locked while a session streams, so hold the guidance until it ends.
        if let Some(first) = unready_targets.first()
            && !is_arena_streaming
        {
            let mut labels: Vec<String> = Vec::new();
            for target in &unready_targets {
                let label = self
                    .state
                    .provider_label(target.provider_id, target.provider_kind);
                if !labels.contains(&label) {
                    labels.push(label);
                }
            }
            let slot_idx = self
                .state
                .resolved_arena_targets()
                .iter()
                .position(|t| t == first)
                .unwrap_or(0);
            let offer_rescan = unready_targets.iter().any(|t| t.provider_kind.is_local());
            arena_composer_card = arena_composer_card.child(self.render_provider_setup_notice(
                "arena",
                if offer_rescan {
                    format!(
                        "Not ready: {}. Start local runtimes and rescan, set up every slot's \
                         provider, or switch its model to run.",
                        labels.join(", ")
                    )
                } else {
                    format!(
                        "Not ready: {}. Set up every slot's provider or switch its model to run.",
                        labels.join(", ")
                    )
                },
                ProviderSetupTarget {
                    provider_id: first.provider_id,
                    provider: first.provider_kind,
                    picker: ModelPickerTarget::ArenaSlot(slot_idx),
                    offer_rescan,
                },
                cx,
            ));
        }

        if self.state.pending_arena_over_budget_confirm {
            let spend = self.state.monthly_cost_summary().total_cost_usd;
            let limit = self.state.monthly_budget_usd;
            arena_composer_card = arena_composer_card.child(
                h_flex()
                    .id("arena-over-budget-banner")
                    .test_support()
                    .px(px(12.))
                    .py(px(6.))
                    .bg(p.danger.opacity(0.10))
                    .border_b_1()
                    .border_color(p.danger.opacity(0.35))
                    .items_center()
                    .justify_between()
                    .gap(px(8.))
                    .child(
                        div()
                            .text_size(px(11.5))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(p.danger)
                            .truncate()
                            .child(format!(
                                "Monthly spend ({}) reached your {} budget. Run Arena anyway?",
                                format_usd(spend),
                                format_usd(limit),
                            )),
                    )
                    .child(
                        h_flex()
                            .gap(px(6.))
                            .items_center()
                            .flex_shrink_0()
                            .child(
                                Button::new("arena-over-budget-confirm")
                                    .outline()
                                    .xsmall()
                                    .label("Run anyway")
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.confirm_over_budget_arena_send(window, cx);
                                    })),
                            )
                            .child(
                                Button::new("arena-over-budget-cancel")
                                    .ghost()
                                    .xsmall()
                                    .label("Cancel")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.state.pending_arena_over_budget_confirm = false;
                                        cx.notify();
                                    })),
                            ),
                    ),
            );
        }

        let arena_composer = div().px(px(16.)).pb(px(12.)).flex_shrink_0().child(
            arena_composer_card.child(
                h_flex()
                    .w_full()
                    .px(px(12.))
                    .py(px(8.))
                    .gap(px(10.))
                    .items_end()
                    .child(
                        div().flex_1().min_w_0().child(
                            Textarea::new(&self.arena_composer_input)
                                .appearance(false)
                                .aria_label("Arena prompt"),
                        ),
                    )
                    .when(is_arena_streaming, |this| {
                        this.child(
                            Button::new("arena-stop-btn")
                                .danger()
                                .small()
                                .icon(IconName::Square)
                                .label("Stop")
                                .accessibility_label("Stop Arena")
                                .tooltip(format!(
                                    "Stop Arena ({})",
                                    platform_shortcut("⌘.", "Ctrl+.")
                                ))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.stop_arena(cx);
                                })),
                        )
                    })
                    .child(
                        Button::new("arena-run-btn")
                            .primary()
                            .small()
                            .icon(IconName::Play)
                            .label(run_label)
                            .disabled(run_blocked)
                            .when(run_blocked, |this| {
                                this.tooltip("Every slot needs a ready provider")
                            })
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.submit_arena(window, cx);
                            })),
                    ),
            ),
        );

        v_flex()
            .id("shale-arena-view")
            .test_support()
            .aria_label("Arena comparison mode")
            .flex_1()
            .h_full()
            .min_h_0()
            .min_w_0()
            .bg(p.background)
            .child(top_bar)
            .child(div().flex_1().min_h_0().w_full().p(px(12.)).child(cols_row))
            .child(arena_composer)
    }
}

/// Cached Myers diff result and its precomputed side-by-side aligned row count.
#[derive(Debug, Clone)]
pub(crate) struct CachedArenaDiff {
    pub(crate) diff: Arc<LineDiff>,
    pub(crate) aligned_row_count: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ArenaDiffKey {
    baseline_len: usize,
    baseline_hash: u64,
    candidate_len: usize,
    candidate_hash: u64,
}

impl ArenaDiffKey {
    #[must_use]
    fn new(baseline: &str, candidate: &str) -> Self {
        Self {
            baseline_len: baseline.len(),
            baseline_hash: hash_diff_text(baseline),
            candidate_len: candidate.len(),
            candidate_hash: hash_diff_text(candidate),
        }
    }
}

#[must_use]
fn hash_diff_text(text: &str) -> u64 {
    let mut hasher = DefaultHasher::new();
    text.as_bytes().hash(&mut hasher);
    hasher.finish()
}

/// Computes the exact side-by-side aligned row count in a single zero-allocation pass,
/// matching `shale_core::diff::build_side_by_side(lines).len()` without allocating row structs.
#[must_use]
pub(crate) fn count_aligned_rows(lines: &[DiffLine]) -> usize {
    let mut rows = 0usize;
    let mut removed_run = 0usize;
    let mut added_run = 0usize;

    for line in lines {
        match line {
            DiffLine::Equal { .. } => {
                rows += removed_run.max(added_run);
                removed_run = 0;
                added_run = 0;
                rows += 1;
            }
            DiffLine::Removed { .. } => {
                if added_run > 0 {
                    rows += removed_run.max(added_run);
                    removed_run = 0;
                    added_run = 0;
                }
                removed_run += 1;
            }
            DiffLine::Added { .. } => {
                added_run += 1;
            }
        }
    }

    rows + removed_run.max(added_run)
}

#[derive(Debug)]
struct ArenaDiffCacheEntry {
    key: ArenaDiffKey,
    baseline: Arc<str>,
    candidate: Arc<str>,
    result: CachedArenaDiff,
}

/// Bounded UI-thread cache of Arena Myers diffs keyed by `(baseline, candidate)` content.
///
/// Entries verify `(len, hash)` plus exact `Arc<str>` equality for collision safety and
/// retain the precomputed `aligned_row_count` alongside `Arc<LineDiff>` so repeated paint
/// frames over unchanged Arena columns never recompute `compute_line_diff`.
#[derive(Debug, Default)]
pub(crate) struct ArenaDiffCache {
    entries: Vec<ArenaDiffCacheEntry>,
    computations: u64,
}

impl ArenaDiffCache {
    pub(crate) const CAP: usize = 16;

    /// Returns a cached [`CachedArenaDiff`] or computes and inserts it on a miss.
    #[must_use]
    pub(crate) fn get_or_compute(&mut self, baseline: &str, candidate: &str) -> CachedArenaDiff {
        let key = ArenaDiffKey::new(baseline, candidate);
        if let Some(pos) = self.entries.iter().rposition(|entry| {
            entry.key == key
                && entry.baseline.as_ref() == baseline
                && entry.candidate.as_ref() == candidate
        }) {
            let last = self.entries.len() - 1;
            if pos != last {
                let entry = self.entries.remove(pos);
                self.entries.push(entry);
            }
            return self.entries[last].result.clone();
        }

        let diff = Arc::new(compute_line_diff(baseline, candidate));
        let aligned_row_count = count_aligned_rows(&diff.lines);
        let result = CachedArenaDiff {
            diff,
            aligned_row_count,
        };
        self.computations = self.computations.saturating_add(1);

        if self.entries.len() >= Self::CAP {
            self.entries.remove(0);
        }
        self.entries.push(ArenaDiffCacheEntry {
            key,
            baseline: Arc::from(baseline),
            candidate: Arc::from(candidate),
            result: result.clone(),
        });
        result
    }

    #[cfg(test)]
    #[must_use]
    pub(crate) fn len(&self) -> usize {
        self.entries.len()
    }

    #[cfg(test)]
    #[must_use]
    pub(crate) fn computations(&self) -> u64 {
        self.computations
    }
}

/// Returns a memoized [`CachedArenaDiff`] backed by `cache`.
#[must_use]
pub(crate) fn cached_arena_diff(
    cache: &RefCell<ArenaDiffCache>,
    baseline: &str,
    candidate: &str,
) -> CachedArenaDiff {
    if let Ok(mut cache) = cache.try_borrow_mut() {
        return cache.get_or_compute(baseline, candidate);
    }
    let diff = Arc::new(compute_line_diff(baseline, candidate));
    let aligned_row_count = count_aligned_rows(&diff.lines);
    CachedArenaDiff {
        diff,
        aligned_row_count,
    }
}

/// Renders a crisp Myers line diff comparing an Arena column against the winner baseline.
fn render_arena_myers_diff(
    cache: &RefCell<ArenaDiffCache>,
    col_idx: usize,
    baseline: &str,
    baseline_label: &str,
    candidate: &str,
    p: ShalePalette,
    mono: SharedString,
) -> impl IntoElement {
    let cached = cached_arena_diff(cache, baseline, candidate);
    let diff = &cached.diff;
    let aligned_row_count = cached.aligned_row_count;
    let added = diff.stats.added;
    let removed = diff.stats.removed;
    let unchanged = diff.stats.equal;

    let mut rows = v_flex()
        .w_full()
        .rounded(px(6.))
        .border_1()
        .border_color(p.border)
        .overflow_hidden();

    for (line_idx, line) in diff.lines.iter().take(240).enumerate() {
        let (gutter, line_no, text, row_bg, accent, text_color) = match line {
            DiffLine::Added { new_line, content } => (
                "+",
                format!("{new_line:>3}"),
                content.as_str(),
                p.success.opacity(0.13),
                Some(p.success),
                p.foreground,
            ),
            DiffLine::Removed { old_line, content } => (
                "-",
                format!("{old_line:>3}"),
                content.as_str(),
                p.danger.opacity(0.13),
                Some(p.danger),
                p.muted_foreground,
            ),
            DiffLine::Equal {
                new_line, content, ..
            } => (
                " ",
                format!("{new_line:>3}"),
                content.as_str(),
                p.background,
                None,
                p.muted_foreground,
            ),
        };

        rows =
            rows.child(
                h_flex()
                    .id(SharedString::from(format!(
                        "arena-diff-line-{col_idx}-{line_idx}"
                    )))
                    .w_full()
                    .px(px(6.))
                    .py(px(2.))
                    .gap(px(6.))
                    .bg(row_bg)
                    .when_some(accent, |this, color| this.border_l_2().border_color(color))
                    .items_start()
                    .font_family(mono.clone())
                    .font_features(tabular_mono_features())
                    .text_size(px(11.5))
                    .line_height(px(17.))
                    .child(
                        div()
                            .w(px(22.))
                            .text_right()
                            .text_color(p.tertiary)
                            .flex_shrink_0()
                            .child(line_no),
                    )
                    .child(
                        div()
                            .w(px(10.))
                            .font_weight(FontWeight::BOLD)
                            .text_color(accent.unwrap_or(p.tertiary))
                            .flex_shrink_0()
                            .child(gutter),
                    )
                    .child(div().flex_1().min_w_0().text_color(text_color).child(
                        if text.is_empty() {
                            " ".to_owned()
                        } else {
                            text.to_owned()
                        },
                    )),
            );
    }

    v_flex()
        .id(SharedString::from(format!("arena-diff-view-{col_idx}")))
        .test_support()
        .aria_label(format!(
            "Myers diff vs {baseline_label}: +{added} -{removed} ({aligned_row_count} aligned rows)"
        ))
        .w_full()
        .gap(px(8.))
        .child(
            h_flex()
                .px(px(8.))
                .py(px(5.))
                .rounded(px(6.))
                .bg(p.surface)
                .border_1()
                .border_color(p.border_subtle)
                .items_center()
                .justify_between()
                .gap(px(6.))
                .child(
                    h_flex()
                        .gap(px(6.))
                        .items_center()
                        .font_family(mono.clone())
                        .font_features(tabular_mono_features())
                        .text_size(px(11.))
                        .font_weight(FontWeight::SEMIBOLD)
                        .child(div().text_color(p.success).child(format!("+{added}")))
                        .child(div().text_color(p.danger).child(format!("-{removed}")))
                        .child(
                            div()
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(p.tertiary)
                                .child(format!("={unchanged}")),
                        ),
                )
                .child(
                    div()
                        .text_size(px(10.5))
                        .font_family(mono)
                        .text_color(p.tertiary)
                        .truncate()
                        .child(format!("vs {baseline_label}")),
                ),
        )
        .child(rows)
}

#[cfg(test)]
mod tests {
    use shale_core::diff::build_side_by_side;

    use super::*;

    #[test]
    fn count_aligned_rows_matches_build_side_by_side_across_diff_shapes() {
        let cases = [
            ("", ""),
            ("same\nlines\n", "same\nlines\n"),
            ("", "a\nb\nc"),
            ("x\ny\n", ""),
            ("a\nb\nc\nd\n", "a\nB1\nB2\nB3\nc\nd\n"),
            ("a\nold1\nold2\nold3\nz\n", "a\nnew1\nz\n"),
            ("one\ntwo\nthree\nfour\n", "two\nTWO\nfour\nfive\n"),
        ];

        for (baseline, candidate) in cases {
            let diff = compute_line_diff(baseline, candidate);
            assert_eq!(
                count_aligned_rows(&diff.lines),
                build_side_by_side(&diff.lines).len(),
                "aligned row count mismatch for ({baseline:?}, {candidate:?})"
            );
        }

        // Explicitly verify non-canonical Added-before-Removed sequences match too.
        let synthetic = vec![
            DiffLine::Added {
                new_line: 1,
                content: "add".into(),
            },
            DiffLine::Removed {
                old_line: 1,
                content: "rem".into(),
            },
            DiffLine::Added {
                new_line: 2,
                content: "add2".into(),
            },
            DiffLine::Equal {
                old_line: 2,
                new_line: 3,
                content: "eq".into(),
            },
        ];
        assert_eq!(
            count_aligned_rows(&synthetic),
            build_side_by_side(&synthetic).len()
        );
    }

    #[test]
    fn arena_diff_cache_reuses_arc_diff_without_recomputing() {
        let cache = RefCell::new(ArenaDiffCache::default());
        let baseline = "fn main() {\n    println!(\"hello\");\n}\n";
        let candidate = "fn main() {\n    println!(\"hello world\");\n    println!(\"!\");\n}\n";

        let first = cached_arena_diff(&cache, baseline, candidate);
        let second = cached_arena_diff(&cache, baseline, candidate);

        assert!(Arc::ptr_eq(&first.diff, &second.diff));
        assert_eq!(first.aligned_row_count, second.aligned_row_count);
        assert_eq!(
            first.aligned_row_count,
            build_side_by_side(&first.diff.lines).len()
        );
        assert_eq!(cache.borrow().computations(), 1);
        assert_eq!(cache.borrow().len(), 1);
    }

    #[test]
    fn arena_diff_cache_invalidates_when_baseline_or_candidate_changes() {
        let cache = RefCell::new(ArenaDiffCache::default());
        let first = cached_arena_diff(&cache, "alpha\nbeta\n", "alpha\ngamma\n");
        let changed_candidate = cached_arena_diff(&cache, "alpha\nbeta\n", "alpha\ngamma\ndelta\n");
        let changed_baseline = cached_arena_diff(&cache, "alpha\nBETA\n", "alpha\ngamma\ndelta\n");

        assert!(!Arc::ptr_eq(&first.diff, &changed_candidate.diff));
        assert!(!Arc::ptr_eq(
            &changed_candidate.diff,
            &changed_baseline.diff
        ));
        assert_eq!(cache.borrow().computations(), 3);
        assert_eq!(cache.borrow().len(), 3);

        // Switching back to an earlier pair hits the cache with zero recomputation.
        let hit_again = cached_arena_diff(&cache, "alpha\nbeta\n", "alpha\ngamma\n");
        assert!(Arc::ptr_eq(&first.diff, &hit_again.diff));
        assert_eq!(cache.borrow().computations(), 3);
    }

    #[test]
    fn arena_diff_cache_evicts_lru_entries_past_capacity() {
        let cache = RefCell::new(ArenaDiffCache::default());
        let pinned = cached_arena_diff(&cache, "base-0", "cand-0");

        for i in 1..ArenaDiffCache::CAP {
            let _ = cached_arena_diff(&cache, &format!("base-{i}"), &format!("cand-{i}"));
        }
        assert_eq!(cache.borrow().len(), ArenaDiffCache::CAP);

        // Touch the first pair so it becomes most-recently-used before inserting one more.
        let touched = cached_arena_diff(&cache, "base-0", "cand-0");
        assert!(Arc::ptr_eq(&pinned.diff, &touched.diff));
        assert_eq!(cache.borrow().computations(), ArenaDiffCache::CAP as u64);

        // Inserting one more pair evicts ("base-1", "cand-1"), keeping ("base-0", "cand-0").
        let _ = cached_arena_diff(&cache, "base-extra", "cand-extra");
        assert_eq!(cache.borrow().len(), ArenaDiffCache::CAP);

        let still_cached = cached_arena_diff(&cache, "base-0", "cand-0");
        assert!(Arc::ptr_eq(&pinned.diff, &still_cached.diff));
        assert_eq!(
            cache.borrow().computations(),
            (ArenaDiffCache::CAP + 1) as u64
        );

        // Evicted entry recomputes on next lookup.
        let recomputed = cached_arena_diff(&cache, "base-1", "cand-1");
        assert_eq!(recomputed.diff.stats.added, 1);
        assert_eq!(
            cache.borrow().computations(),
            (ArenaDiffCache::CAP + 2) as u64
        );
    }
}
