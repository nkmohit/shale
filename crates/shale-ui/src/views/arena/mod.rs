//! Side-by-side multi-model Arena comparison view (up to 4 hairline-separated columns).

mod diff;
mod layout;
#[cfg(test)]
mod tests;

use gpui_kit::TestSupportExt as _;
use gpui_kit::base::A11yDisabledExt as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::Textarea;
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::tag::Tag;
use gpui_kit::component::text::TextViewStyle;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, IconName, Selectable as _, Sizable as _, h_flex,
    v_flex,
};
use gpui_kit::{
    AnyElement, App, ClipboardItem, Context, FocusHandle, FontWeight, InteractiveElement as _,
    IntoElement, ParentElement as _, ScrollHandle, SharedString, StyleRefinement, Styled as _,
    Window, div, point, prelude::*, px,
};
use shale_core::{
    AppCommand, ArenaColumn, ArenaSessionId, ArenaTarget, MAX_ARENA_COLUMNS, MessageStatus,
    NotificationLevel, ProviderKind, RatedReply,
};

use crate::error_presentation::{ErrorAction, ErrorContext, error_presentation};
use crate::i18n::Translate as _;
use crate::motion::render_streaming_caret;
use crate::state::{
    ArenaColumnBadges, MIN_ARENA_COLUMNS, ModelPickerTarget, blind_model_label,
    compute_arena_badges, short_model_label,
};
use crate::theme::{
    ShaleFocusRingExt as _, ShalePalette, UiFontScale, count_label, format_number, format_usd,
    provider_dot, tabular_mono_features, text_tooltip,
};
use crate::views::a11y::{AccessRole, AccessibleElementExt as _};
use crate::views::generated_image::ImageOwner;
use crate::views::provider_setup::ProviderSetupTarget;
use crate::views::rating::{RatingFocus, render_rating_buttons, render_rating_note};
use crate::views::rich_blocks::{RichArenaColumnBodyProps, render_rich_arena_column_body};
use crate::views::thread::{
    build_blockquote_style, build_markdown_style_with_typography, format_tokens_per_sec,
    render_ended_early_notice,
};
use crate::views::{MIN_POINTER_TARGET, ShaleRootView, keyed_focus_handle};

pub(crate) use diff::ArenaDiffCache;
use diff::render_arena_myers_diff;
pub(crate) use layout::arena_column_scroll_target_x;
use layout::{
    ArenaLayoutMetrics, apply_arena_column_stagger, compute_arena_layout, is_arena_column_in_view,
};

/// Focus handle of a column jump button, set up as a tab stop.
///
/// gpui ignores `tab_index` and `tab_stop` on an element that tracks an explicit handle, so the
/// handle has to carry them.
fn arena_nav_focus_handle(idx: usize, window: &mut Window, cx: &mut App) -> FocusHandle {
    keyed_focus_handle(("focus-arena-col-nav", idx), window, cx)
        .tab_index(0)
        .tab_stop(true)
}

/// Shared per-column render context passed by reference to `#[inline(never)]` Arena helpers so
/// unoptimized GPUI builder temporaries do not accumulate on `render_arena`'s stack frame.
struct ArenaColumnRenderCtx<'a> {
    sess_id: ArenaSessionId,
    idx: usize,
    display_pos: usize,
    col: &'a ArenaColumn,
    next_target: Option<&'a ArenaTarget>,
    is_winner: bool,
    is_streaming: bool,
    is_arena_streaming: bool,
    is_error: bool,
    error_message: Option<&'a str>,
    can_continue: bool,
    can_pick_winner: bool,
    can_remove_col: bool,
    compact_actions: bool,
    blind_hidden: bool,
    diff_mode: bool,
    multi_col: bool,
    baseline_idx: usize,
    baseline_content: &'a str,
    baseline_label: &'a str,
    col_badges: ArenaColumnBadges,
    any_column_has_badges: bool,
    col_blind_label: SharedString,
    col_model_label: SharedString,
    target_desc: String,
    target_desc_cap: String,
    available_card_width: f32,
    layout: ArenaLayoutMetrics,
    reduced_motion: bool,
    md_style: &'a TextViewStyle,
    bq_style: &'a StyleRefinement,
    p: ShalePalette,
    mono: &'a SharedString,
}

struct ArenaNavItemArgs {
    idx: usize,
    nav_pos: usize,
    col_count: usize,
    model_label: SharedString,
    nav_aria: String,
    provider_kind: ProviderKind,
    show_provider_dot: bool,
    is_winner: bool,
    is_visible: bool,
    layout: ArenaLayoutMetrics,
    p: ShalePalette,
}

#[inline(never)]
fn render_arena_status_badge(
    col: &ArenaColumn,
    compact_header_status: bool,
    blind_hidden: bool,
    p: ShalePalette,
    mono: &SharedString,
) -> AnyElement {
    match &col.status {
        MessageStatus::Streaming | MessageStatus::Pending => h_flex()
            .gap(px(4.))
            .items_center()
            .flex_shrink_0()
            .child(
                Icon::new(IconName::LoaderCircle)
                    .xsmall()
                    .text_color(p.primary),
            )
            .when(!compact_header_status, |this| {
                this.child(
                    div()
                        .text_size(px(11.))
                        .font_weight(FontWeight::MEDIUM)
                        .font_family(mono.clone())
                        .font_features(tabular_mono_features())
                        .text_color(p.primary)
                        .whitespace_nowrap()
                        .child(if blind_hidden {
                            "Streaming".into()
                        } else {
                            col.latency
                                .and_then(|l| format_tokens_per_sec(l.tokens_per_sec))
                                .unwrap_or_else(|| "Streaming".into())
                        }),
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
            .when(!compact_header_status, |this| {
                this.child(
                    div()
                        .text_size(px(11.))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(p.danger)
                        .whitespace_nowrap()
                        .child("Error"),
                )
            })
            .into_any_element(),
        MessageStatus::Cancelled | MessageStatus::EndedEarly(_) => div()
            .text_size(px(11.))
            .font_weight(FontWeight::MEDIUM)
            .text_color(p.tertiary)
            .whitespace_nowrap()
            .child("Stopped")
            .into_any_element(),
    }
}

#[inline(never)]
fn render_arena_column_badges(ctx: &ArenaColumnRenderCtx<'_>) -> AnyElement {
    let idx = ctx.idx;
    let p = ctx.p;
    let mono = ctx.mono;
    let is_fastest_ttft = ctx.col_badges.fastest_ttft;
    let is_cheapest = ctx.col_badges.lowest_cost;
    let is_highest_tps = ctx.col_badges.highest_tps;

    let mut strip = h_flex()
        .id(SharedString::from(format!("arena-col-badges-{idx}")))
        .test_support()
        .role(AccessRole::Group)
        .aria_label(format!("Column {} badges", idx + 1))
        .w_full()
        .min_w_0()
        .min_h(px(28.))
        .px(px(10.))
        .py(px(4.))
        .gap(px(5.))
        .flex_wrap()
        .border_b_1()
        .border_color(p.border_subtle)
        .bg(p.background.opacity(0.6))
        .items_center()
        .flex_shrink_0();
    if is_fastest_ttft {
        strip = strip.child(
            div()
                .id(SharedString::from(format!("arena-badge-fastest-{idx}")))
                .test_support()
                .a11y_static_text("Fastest first token")
                .tooltip(text_tooltip("Time to first token"))
                .px(px(6.))
                .py(px(1.))
                .rounded(px(4.))
                .bg(p.success.opacity(0.14))
                .border_1()
                .border_color(p.success.opacity(0.40))
                .text_size(px(10.5))
                .font_weight(FontWeight::SEMIBOLD)
                .font_family(mono.clone())
                .text_color(p.success_on_tint)
                .whitespace_nowrap()
                .flex_shrink_0()
                .child("Fastest first token"),
        );
    }
    if is_cheapest {
        strip = strip.child(
            div()
                .id(SharedString::from(format!("arena-badge-cheapest-{idx}")))
                .test_support()
                .a11y_static_text("Lowest cost")
                .px(px(6.))
                .py(px(1.))
                .rounded(px(4.))
                .bg(p.success.opacity(0.14))
                .border_1()
                .border_color(p.success.opacity(0.40))
                .text_size(px(10.5))
                .font_weight(FontWeight::SEMIBOLD)
                .font_family(mono.clone())
                .text_color(p.success_on_tint)
                .whitespace_nowrap()
                .flex_shrink_0()
                .child("Lowest cost"),
        );
    }
    if is_highest_tps {
        strip = strip.child(
            div()
                .id(SharedString::from(format!("arena-badge-tps-{idx}")))
                .test_support()
                .a11y_static_text("Fastest output")
                .tooltip(text_tooltip("Highest tokens per second"))
                .px(px(6.))
                .py(px(1.))
                .rounded(px(4.))
                .bg(p.primary.opacity(0.14))
                .border_1()
                .border_color(p.primary.opacity(0.40))
                .text_size(px(10.5))
                .font_weight(FontWeight::SEMIBOLD)
                .font_family(mono.clone())
                .text_color(p.primary_on_tint)
                .whitespace_nowrap()
                .flex_shrink_0()
                .child("Fastest output"),
        );
    }
    if !is_fastest_ttft && !is_cheapest && !is_highest_tps && ctx.is_winner {
        strip = strip.child(
            div()
                .id(SharedString::from(format!("arena-badge-winner-{idx}")))
                .test_support()
                .a11y_static_text("Winner")
                .px(px(6.))
                .py(px(1.))
                .rounded(px(4.))
                .bg(p.primary.opacity(0.12))
                .border_1()
                .border_color(p.primary.opacity(0.35))
                .text_size(px(10.5))
                .font_weight(FontWeight::SEMIBOLD)
                .font_family(mono.clone())
                .text_color(p.primary_on_tint)
                .whitespace_nowrap()
                .flex_shrink_0()
                .child("Winner"),
        );
    }
    strip.into_any_element()
}

#[inline(never)]
fn render_arena_column_telemetry(ctx: &ArenaColumnRenderCtx<'_>) -> AnyElement {
    let idx = ctx.idx;
    let col = ctx.col;
    let p = ctx.p;
    let mono = ctx.mono;
    let layout = ctx.layout;

    // Responsive telemetry strip that wraps instead of clipping at high zoom
    if ctx.blind_hidden {
        return h_flex()
            .id(SharedString::from(format!("arena-col-telemetry-{idx}")))
            .test_support()
            .a11y_static_text(format!(
                "{}: metrics hidden until vote or reveal",
                ctx.col_blind_label
            ))
            .w_full()
            .min_w_0()
            .min_h(px(32.))
            .py(px(5.))
            .px(px(10.))
            .border_t_1()
            .border_color(p.border_subtle)
            .bg(p.surface)
            .items_center()
            .flex_wrap()
            .gap(px(5.))
            .flex_shrink_0()
            .text_size(px(11.))
            .font_weight(FontWeight::MEDIUM)
            .font_family(mono.clone())
            .text_color(p.tertiary)
            .child("Metrics hidden until vote or reveal")
            .into_any_element();
    }

    if ctx.is_error && col.latency.is_none() && col.usage.is_none() && col.cost_usd.is_none() {
        return h_flex()
            .id(SharedString::from(format!("arena-col-telemetry-{idx}")))
            .test_support()
            .a11y_static_text(format!("Column {}: failed, no telemetry", idx + 1))
            .w_full()
            .min_w_0()
            .min_h(px(32.))
            .py(px(5.))
            .px(px(10.))
            .border_t_1()
            .border_color(p.border_subtle)
            .bg(p.surface)
            .items_center()
            .flex_wrap()
            .gap(px(5.))
            .flex_shrink_0()
            .text_size(px(11.))
            .font_weight(FontWeight::MEDIUM)
            .font_family(mono.clone())
            .font_features(tabular_mono_features())
            .text_color(p.danger)
            .child("Failed · no telemetry")
            .into_any_element();
    }

    let ttft_str = col
        .latency
        .map(|l| format!("{}ms", l.ttft_ms))
        .unwrap_or_else(|| "—".into());
    let tps_str = col
        .latency
        .and_then(|l| format_tokens_per_sec(l.tokens_per_sec))
        .map(|label| {
            if layout.compact_telemetry {
                label.replace(" tok", "")
            } else {
                label
            }
        })
        .unwrap_or_else(|| "—".into());
    let tok_str = col
        .usage
        .map(|u| format!("{} tok", format_number(u.total_tokens())))
        .unwrap_or_else(|| "—".into());
    let cost_str = match col.cost_usd {
        Some(usd) => format_usd(usd),
        None if col.usage.is_some() => "cost unknown".into(),
        None => "—".into(),
    };
    // The strip is painted from separate plain strings, so it is exposed as one text.
    // Metrics without a value are left out instead of being read as a dash.
    let mut telemetry_text = String::new();
    {
        use std::fmt::Write as _;
        let push_sep = |buf: &mut String| {
            if buf.is_empty() {
                let _ = write!(buf, "Column {}: ", idx + 1);
            } else {
                buf.push_str(", ");
            }
        };
        if let Some(l) = col.latency {
            push_sep(&mut telemetry_text);
            let _ = write!(telemetry_text, "First token {}ms", l.ttft_ms);
            push_sep(&mut telemetry_text);
            let _ = write!(telemetry_text, "{:.0} tok/s", l.tokens_per_sec);
        }
        if let Some(u) = col.usage {
            push_sep(&mut telemetry_text);
            let _ = write!(
                telemetry_text,
                "{}",
                count_label(u.total_tokens(), "token", "tokens")
            );
        }
        if let Some(cost) = col.cost_usd {
            push_sep(&mut telemetry_text);
            let _ = write!(telemetry_text, "cost {}", format_usd(cost));
        } else if col.usage.is_some() {
            push_sep(&mut telemetry_text);
            telemetry_text.push_str("cost unknown");
        }
        if telemetry_text.is_empty() {
            let _ = write!(telemetry_text, "Column {}: no telemetry", idx + 1);
        }
    }

    h_flex()
        .id(SharedString::from(format!("arena-col-telemetry-{idx}")))
        .test_support()
        .a11y_static_text(telemetry_text)
        .w_full()
        .min_w_0()
        .min_h(px(32.))
        .py(px(5.))
        .px(px(10.))
        .border_t_1()
        .border_color(p.border_subtle)
        .bg(p.surface)
        .items_center()
        .flex_wrap()
        .gap(px(5.))
        .flex_shrink_0()
        .text_size(px(11.))
        .font_weight(FontWeight::MEDIUM)
        .font_family(mono.clone())
        .font_features(tabular_mono_features())
        .child(
            div()
                .id(("arena-col-ttft", idx))
                .tooltip(text_tooltip("Time to first token"))
                .whitespace_nowrap()
                .flex_shrink_0()
                .text_color(if ctx.col_badges.fastest_ttft {
                    p.success
                } else {
                    p.muted_foreground
                })
                .child(if layout.compact_telemetry {
                    ttft_str
                } else {
                    format!("First token {ttft_str}")
                }),
        )
        .child(div().text_color(p.border).child("·"))
        .child(
            div()
                .whitespace_nowrap()
                .flex_shrink_0()
                .text_color(if ctx.col_badges.highest_tps {
                    p.primary
                } else {
                    p.muted_foreground
                })
                .id(("arena-col-tps", idx))
                .test_support()
                .a11y_static_text(format!("Throughput {tps_str}"))
                .child(tps_str),
        )
        .when(!layout.compact_telemetry, |this| {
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
                .text_color(if ctx.col_badges.lowest_cost {
                    p.success
                } else {
                    p.muted_foreground
                })
                .child(cost_str),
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
        let diff_mode = self.state.arena_diff_mode;
        let blind_hidden = self.state.is_arena_blind_hidden();
        let session = self.state.arena_session.as_ref();
        let next_targets = self.state.resolved_arena_targets();
        let slots = session.is_none().then_some(next_targets.as_slice());
        let col_count = session
            .map(|s| s.columns.len().max(1))
            .unwrap_or_else(|| slots.map_or(1, |s| s.len().max(1)));
        let can_remove_col = col_count > MIN_ARENA_COLUMNS;
        let is_arena_streaming = self.state.is_arena_streaming();
        let layout = compute_arena_layout(
            vw,
            self.state.sidebar_collapsed,
            col_count,
            self.state.ui_font_scale,
        );
        let compact_topbar = layout.compact_topbar;

        // Reset any stale horizontal scroll offset when widening back to a non-scrolling layout.
        if !layout.horizontal_scroll
            && f32::from(self.arena_track_scroll_handle.offset().x).abs() > 0.5
        {
            self.arena_track_scroll_handle
                .set_offset(point(px(0.), px(0.)));
        }
        // Three labeled footer buttons need as much room as the full header status.
        let compact_actions = layout.compact_header_status;

        let winner_target = session.and_then(|s| {
            let idx = s.winner?;
            let col = s.columns.get(idx)?;
            if !matches!(col.status, MessageStatus::Complete) || col.content.trim().is_empty() {
                return None;
            }
            Some((s.id, idx))
        });

        let top_bar =
            self.render_arena_top_bar(col_count, winner_target, compact_topbar, p, &mono, cx);

        let badges = session.map(compute_arena_badges).unwrap_or_default();
        let any_column_has_badges = !blind_hidden
            && badges
                .iter()
                .any(|b| b.fastest_ttft || b.lowest_cost || b.highest_tps);

        // Each column tracks focus so that it knows when one of its controls is focused. The column
        // itself is not a tab stop.
        let column_focus: Vec<FocusHandle> = (0..col_count)
            .map(|idx| keyed_focus_handle(("focus-arena-column", idx), window, cx).tab_stop(false))
            .collect();
        self.reveal_keyboard_focused_arena_column(&column_focus, &layout, window, cx);

        let current_track_x = self.arena_track_x();
        let mut column_nav = if layout.horizontal_scroll {
            Some(
                h_flex()
                    .id("arena-column-nav")
                    .test_support()
                    .role(AccessRole::Group)
                    .aria_label("Arena columns navigation")
                    .w_full()
                    .min_w_0()
                    .flex_wrap()
                    .items_center()
                    .gap(px(6.))
                    .pb(px(8.))
                    .flex_shrink_0(),
            )
        } else {
            None
        };

        let mut cols_row = div()
            .id("arena-columns-track")
            .test_support()
            .flex()
            .flex_row()
            .items_stretch()
            .size_full()
            .min_h_0()
            .min_w_0()
            .when(layout.horizontal_scroll, |this| {
                // Without the axis restriction, gpui turns a vertical wheel over a reply into
                // sideways movement of the whole track.
                this.overflow_x_scroll()
                    .restrict_scroll_to_axis()
                    .track_scroll(&self.arena_track_scroll_handle)
                    .pb(px(10.))
            });

        if let Some(sess) = session {
            let sess_id = sess.id;
            let winner = sess.winner;
            let multi_col = sess.columns.len() >= 2;
            let display_order = self.state.arena_display_order();
            let baseline_idx = winner
                .or_else(|| {
                    display_order.iter().copied().find(|&idx| {
                        sess.columns.get(idx).is_some_and(|c| {
                            matches!(c.status, MessageStatus::Complete)
                                && !c.content.trim().is_empty()
                        })
                    })
                })
                .unwrap_or_else(|| display_order.first().copied().unwrap_or(0))
                .min(sess.columns.len().saturating_sub(1));
            let baseline_content: &str = sess
                .columns
                .get(baseline_idx)
                .map_or("", |c| c.content.as_str());
            let baseline_label = if diff_mode && multi_col {
                if blind_hidden {
                    let baseline_pos = display_order
                        .iter()
                        .position(|&idx| idx == baseline_idx)
                        .unwrap_or(0);
                    blind_model_label(baseline_pos)
                } else {
                    sess.columns
                        .get(baseline_idx)
                        .map(|c| {
                            let s = short_model_label(&c.model_id);
                            s.strip_suffix("-20250514").unwrap_or(&s).to_owned()
                        })
                        .unwrap_or_else(|| "Winner".into())
                }
            } else {
                String::new()
            };
            let md_style = build_markdown_style_with_typography(
                p,
                self.state.prose_size_px,
                self.state.line_height,
                UiFontScale::from_app(cx),
            );
            let bq_style = build_blockquote_style(p);

            for (display_pos, idx) in display_order.into_iter().enumerate() {
                let Some(col) = sess.columns.get(idx) else {
                    continue;
                };
                let is_winner = winner == Some(idx);
                let is_streaming = matches!(
                    col.status,
                    MessageStatus::Pending | MessageStatus::Streaming
                );
                let error_message = match &col.status {
                    MessageStatus::Error(msg) => Some(msg.as_str()),
                    _ => None,
                };
                let col_blind_label = SharedString::from(blind_model_label(display_pos));
                let col_model_label: SharedString = if blind_hidden {
                    col_blind_label.clone()
                } else {
                    self.state
                        .arena_column_model_id_shared(idx)
                        .map(SharedString::from)
                        .unwrap_or_default()
                };
                let target_desc = if blind_hidden {
                    col_blind_label.to_string()
                } else {
                    format!("column {}", idx + 1)
                };
                let target_desc_cap = if blind_hidden {
                    col_blind_label.to_string()
                } else {
                    format!("Column {}", idx + 1)
                };

                if let Some(nav) = column_nav.take() {
                    let is_visible = is_arena_column_in_view(
                        display_pos,
                        current_track_x,
                        layout.col_width,
                        layout.available_width,
                    );
                    let nav_aria = if blind_hidden {
                        format!("Jump to {col_blind_label}")
                    } else {
                        format!("Jump to column {}: {}", idx + 1, col_model_label)
                    };
                    let item = self.render_arena_nav_item(
                        ArenaNavItemArgs {
                            idx,
                            nav_pos: display_pos,
                            col_count,
                            model_label: col_model_label.clone(),
                            nav_aria,
                            provider_kind: col.provider_kind,
                            show_provider_dot: !blind_hidden,
                            is_winner,
                            is_visible,
                            layout,
                            p,
                        },
                        window,
                        cx,
                    );
                    column_nav = Some(nav.child(item));
                }

                // Account for column body padding (`px(12)` -> 24px) and card border (2px).
                let available_card_width = (layout.col_width - 26.0).max(180.0);
                let ctx = ArenaColumnRenderCtx {
                    sess_id,
                    idx,
                    display_pos,
                    col,
                    next_target: next_targets.get(idx),
                    is_winner,
                    is_streaming,
                    is_arena_streaming,
                    is_error: error_message.is_some(),
                    error_message,
                    can_continue: matches!(col.status, MessageStatus::Complete)
                        && !col.content.trim().is_empty(),
                    // A column that only holds an image can win, but has no text to continue from.
                    can_pick_winner: matches!(col.status, MessageStatus::Complete)
                        && col.has_output(),
                    can_remove_col,
                    compact_actions,
                    blind_hidden,
                    diff_mode,
                    multi_col,
                    baseline_idx,
                    baseline_content,
                    baseline_label: &baseline_label,
                    col_badges: badges.get(idx).copied().unwrap_or_default(),
                    any_column_has_badges,
                    col_blind_label,
                    col_model_label,
                    target_desc,
                    target_desc_cap,
                    available_card_width,
                    layout,
                    reduced_motion,
                    md_style: &md_style,
                    bq_style: &bq_style,
                    p,
                    mono: &mono,
                };
                let card = self.render_arena_column_card(
                    &ctx,
                    &column_focus[display_pos],
                    entrance_gen,
                    window,
                    cx,
                );
                cols_row = cols_row.child(card);
            }
        } else if let Some(slots) = slots {
            for (idx, slot) in slots.iter().enumerate() {
                let model_label: SharedString = self
                    .state
                    .arena_model_short_name(slot.provider_id, slot.provider_kind, &slot.model_id)
                    .into();
                if let Some(nav) = column_nav.take() {
                    let is_visible = is_arena_column_in_view(
                        idx,
                        current_track_x,
                        layout.col_width,
                        layout.available_width,
                    );
                    let item = self.render_arena_nav_item(
                        ArenaNavItemArgs {
                            idx,
                            nav_pos: idx,
                            col_count,
                            model_label: model_label.clone(),
                            nav_aria: format!("Jump to column {}: {model_label}", idx + 1),
                            provider_kind: slot.provider_kind,
                            show_provider_dot: true,
                            is_winner: false,
                            is_visible,
                            layout,
                            p,
                        },
                        window,
                        cx,
                    );
                    column_nav = Some(nav.child(item));
                }

                let card = self.render_arena_empty_column_card(
                    idx,
                    slot,
                    model_label,
                    &column_focus[idx],
                    can_remove_col,
                    layout,
                    entrance_gen,
                    reduced_motion,
                    p,
                    &mono,
                    window,
                    cx,
                );
                cols_row = cols_row.child(card);
            }
        }

        let arena_composer = self.render_arena_composer(
            &next_targets,
            col_count,
            is_arena_streaming,
            blind_hidden,
            p,
            cx,
        );

        let cols_viewport = div()
            .id("arena-columns-viewport")
            .test_support()
            .role(AccessRole::Group)
            .aria_label("Arena columns")
            .relative()
            .flex_1()
            .h_full()
            .min_h_0()
            .w_full()
            .min_w_0()
            .rounded(px(8.))
            .border_1()
            .border_color(p.border)
            .bg(p.background)
            .overflow_hidden()
            .child(cols_row)
            .when(layout.horizontal_scroll, |this| {
                this.horizontal_scrollbar(&self.arena_track_scroll_handle)
            });

        v_flex()
            .id("shale-arena-view")
            .role(AccessRole::Region)
            .test_support()
            .aria_label("Arena comparison mode")
            .flex_1()
            .h_full()
            .min_h_0()
            .min_w_0()
            .bg(p.background)
            .child(top_bar)
            .children(self.render_arena_param_editor(&next_targets, p, cx))
            .child(
                v_flex()
                    .flex_1()
                    .min_h_0()
                    .min_w_0()
                    .w_full()
                    .p(px(12.))
                    .map(|this| {
                        if self.state.arena_history.open {
                            this.child(self.render_arena_history(p, cx))
                        } else if self.state.arena_leaderboard.open {
                            this.child(self.render_arena_leaderboard(p, cx))
                        } else {
                            this.when_some(column_nav, |this, nav| this.child(nav))
                                .child(cols_viewport)
                        }
                    }),
            )
            .child(arena_composer)
    }

    #[inline(never)]
    fn render_arena_top_bar(
        &self,
        col_count: usize,
        winner_target: Option<(ArenaSessionId, usize)>,
        compact_topbar: bool,
        p: ShalePalette,
        mono: &SharedString,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let sync_scroll = self.state.arena_sync_scroll;
        let diff_mode = self.state.arena_diff_mode;
        let blind_mode = self.state.arena_blind_mode;
        let blind_hidden = self.state.is_arena_blind_hidden();
        let is_arena_streaming = self.state.is_arena_streaming();
        let prompt_echo: SharedString = self
            .state
            .arena_prompt_shared()
            .filter(|s| !s.is_empty())
            .map(SharedString::from)
            .unwrap_or_else(|| {
                SharedString::from("Compare up to 4 models side-by-side on the same prompt")
            });

        h_flex()
            .id("arena-top-bar")
            .test_support()
            .role(AccessRole::Group)
            .aria_label("Arena toolbar")
            .w_full()
            .min_h(px(40.))
            .py(px(5.))
            .px(px(14.))
            .border_b_1()
            .border_color(p.border)
            .bg(p.surface)
            .items_center()
            .justify_between()
            .flex_wrap()
            .gap(px(8.))
            .flex_shrink_0()
            .min_w_0()
            .child(
                h_flex()
                    .gap(px(8.))
                    .items_center()
                    .min_w(px(160.))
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
                    .flex_wrap()
                    .min_w_0()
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
                                    this.continue_arena_column(
                                        winner_sess_id,
                                        winner_idx,
                                        window,
                                        cx,
                                    );
                                })),
                        )
                    })
                    .child(self.render_arena_history_toggle(cx))
                    .child(self.render_arena_leaderboard_toggle(compact_topbar, cx))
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
                        Button::new("arena-blind-toggle")
                            .ghost()
                            .xsmall()
                            .selected(blind_mode)
                            .label(if blind_mode {
                                "Blind: On"
                            } else {
                                "Blind: Off"
                            })
                            .accessibility_label(if blind_mode {
                                "Blind mode on"
                            } else {
                                "Blind mode off"
                            })
                            .tooltip("Hide model names, badges, and cost until you vote or reveal")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.state.toggle_arena_blind_mode();
                                cx.notify();
                            })),
                    )
                    .when(blind_hidden, |this| {
                        this.child(
                            Button::new("arena-blind-reveal")
                                .outline()
                                .xsmall()
                                .icon(IconName::Eye)
                                .label("Reveal")
                                .accessibility_label("Reveal model names")
                                .tooltip("Reveal model names and metrics without voting")
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.state.reveal_arena_blind_models();
                                    cx.notify();
                                })),
                        )
                    })
                    .child(
                        Button::new("arena-add-column")
                            .outline()
                            .xsmall()
                            .icon(IconName::Plus)
                            .label(if compact_topbar { "Add" } else { "Add model" })
                            .disabled(is_arena_streaming || col_count >= MAX_ARENA_COLUMNS)
                            .on_click(cx.listener(|this, _, _, cx| {
                                if !this.refuse_choice_while_loading(cx)
                                    && this.state.add_arena_slot()
                                {
                                    cx.notify();
                                }
                            })),
                    ),
            )
            .into_any_element()
    }

    #[inline(never)]
    fn render_arena_nav_item(
        &self,
        args: ArenaNavItemArgs,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let p = args.p;
        let nav_focus = arena_nav_focus_handle(args.nav_pos, window, cx);
        let nav_col_w = args.layout.col_width;
        let nav_avail_w = args.layout.available_width;
        let nav_pos = args.nav_pos;
        let col_count = args.col_count;

        h_flex()
            .id(SharedString::from(format!("arena-col-nav-{}", args.idx)))
            .test_support()
            .role(AccessRole::Button)
            .aria_label(args.nav_aria)
            .track_focus(&nav_focus)
            .cursor_pointer()
            .px(px(8.))
            .py(px(3.))
            .rounded(px(6.))
            .border_1()
            .border_color(if args.is_winner || args.is_visible {
                p.primary.opacity(if args.is_visible { 0.55 } else { 0.35 })
            } else {
                p.border
            })
            .bg(if args.is_visible {
                p.primary.opacity(0.10)
            } else {
                p.surface
            })
            .shale_focus_ring(p)
            .hover(|s| s.bg(p.sidebar_hover))
            .gap(px(5.))
            .items_center()
            .flex_shrink_0()
            .on_click(cx.listener(move |this, _, _, cx| {
                this.scroll_arena_column_into_view(nav_pos, nav_col_w, nav_avail_w, col_count);
                cx.notify();
            }))
            .when(args.show_provider_dot, |this| {
                this.child(provider_dot(args.provider_kind, cx))
            })
            .child(
                div()
                    .text_size(px(11.5))
                    .font_weight(if args.is_visible {
                        FontWeight::SEMIBOLD
                    } else {
                        FontWeight::MEDIUM
                    })
                    .text_color(p.foreground)
                    .whitespace_nowrap()
                    .child(args.model_label),
            )
            .when(args.is_winner, |this| {
                this.child(Icon::new(IconName::StarFill).xsmall().text_color(p.primary))
            })
            .into_any_element()
    }

    #[inline(never)]
    fn render_arena_column_card(
        &self,
        ctx: &ArenaColumnRenderCtx<'_>,
        column_focus: &FocusHandle,
        entrance_gen: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let idx = ctx.idx;
        let p = ctx.p;
        let col_aria = if ctx.blind_hidden {
            format!("Arena {}", ctx.col_blind_label)
        } else {
            format!("Arena column {}: {}", idx + 1, ctx.col_model_label)
        };
        let scroll_handle = self
            .arena_scroll_handles
            .get(idx)
            .cloned()
            .unwrap_or_default();
        let header = self.render_arena_column_header(ctx, window, cx);
        let badges = ctx
            .any_column_has_badges
            .then(|| render_arena_column_badges(ctx));
        let body = self.render_arena_column_body(ctx, &scroll_handle, cx);
        let telemetry = render_arena_column_telemetry(ctx);
        let footer = self.render_arena_column_footer(ctx, window, cx);
        let rated_reply = RatedReply::ArenaColumn {
            session_id: ctx.sess_id,
            column_index: idx,
        };
        let rating_note = render_rating_note(&cx.entity(), self, rated_reply);

        let col_el = v_flex()
            .id(SharedString::from(format!("arena-col-{idx}")))
            .test_support()
            .role(AccessRole::Group)
            .aria_label(col_aria)
            .track_focus(column_focus)
            .when(ctx.layout.horizontal_scroll, |this| {
                this.w(px(ctx.layout.col_width))
                    .min_w(px(ctx.layout.col_width))
                    .flex_shrink_0()
            })
            .when(!ctx.layout.horizontal_scroll, |this| {
                this.flex_1().min_w_0()
            })
            .h_full()
            .when(ctx.display_pos > 0, |this| {
                this.border_l_1().border_color(p.border)
            })
            .when(ctx.is_winner, |this| {
                this.border_t_2().border_color(p.primary)
            })
            .child(header)
            .when(!ctx.blind_hidden, |this| {
                this.when_some(ctx.next_target, |this, target| {
                    this.child(self.render_arena_params_row(
                        idx,
                        &target.params,
                        Some(&ctx.col.params),
                        p,
                        window,
                        cx,
                    ))
                })
            })
            .when_some(badges, |this, strip| this.child(strip))
            .child(body)
            .child(telemetry)
            .child(footer)
            .when_some(rating_note, |this, note| this.child(note));

        apply_arena_column_stagger(col_el, ctx.display_pos, entrance_gen, ctx.reduced_motion)
    }

    #[inline(never)]
    fn render_arena_column_header(
        &self,
        ctx: &ArenaColumnRenderCtx<'_>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let idx = ctx.idx;
        let sess_id = ctx.sess_id;
        let col = ctx.col;
        let p = ctx.p;
        let blind_hidden = ctx.blind_hidden;
        let is_winner = ctx.is_winner;
        let is_arena_streaming = ctx.is_arena_streaming;
        let can_remove_col = ctx.can_remove_col;

        let status_badge = render_arena_status_badge(
            col,
            ctx.layout.compact_header_status,
            blind_hidden,
            p,
            ctx.mono,
        );
        let model_chip_focus = keyed_focus_handle(("focus-arena-col-model", idx), window, cx);
        let chip_aria = if blind_hidden {
            ctx.col_blind_label.to_string()
        } else {
            format!(
                "Choose model for column {}: {}",
                idx + 1,
                ctx.col_model_label
            )
        };
        let chip_disabled = is_arena_streaming || blind_hidden;

        let is_copied = self.arena_copied_column == Some((sess_id, idx));
        let can_copy = !col.content.trim().is_empty();
        let copy_target: std::borrow::Cow<'_, str> = if blind_hidden {
            std::borrow::Cow::Borrowed(ctx.col_blind_label.as_ref())
        } else if ctx.col_model_label.is_empty() {
            std::borrow::Cow::Owned(format!("column {}", idx + 1))
        } else {
            std::borrow::Cow::Owned(format!("column {} ({})", idx + 1, ctx.col_model_label))
        };
        let copy_label = if is_copied {
            format!("Copied {copy_target}")
        } else {
            format!("Copy {copy_target}")
        };
        let copy_tooltip: SharedString = if !can_copy {
            SharedString::new_static("No response text to copy")
        } else if is_copied {
            format!("Copied {copy_target}").into()
        } else {
            format!("Copy response from {copy_target}").into()
        };

        h_flex()
            .w_full()
            .min_h(px(40.))
            .py(px(6.))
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
                    .role(AccessRole::Button)
                    .test_support()
                    .aria_label(chip_aria)
                    .track_focus(&model_chip_focus)
                    .tab_index(0)
                    .tab_stop(true)
                    .border_1()
                    .border_color(gpui_kit::transparent_black())
                    .shale_focus_ring(p)
                    .when(!chip_disabled, |el| {
                        el.cursor_pointer().hover(|s| s.bg(p.sidebar_hover))
                    })
                    .min_h(px(26.))
                    .py(px(2.))
                    .px(px(5.))
                    .rounded(px(5.))
                    .gap(px(6.))
                    .items_center()
                    .min_w_0()
                    .flex_1()
                    .on_click(cx.listener(move |this, _, window, cx| {
                        if this.state.is_arena_streaming() || this.state.is_arena_blind_hidden() {
                            return;
                        }
                        this.open_model_picker(ModelPickerTarget::ArenaSlot(idx), window, cx);
                    }))
                    .when(!blind_hidden, |this| {
                        this.child(provider_dot(col.provider_kind, cx))
                    })
                    .child(
                        div()
                            .id(SharedString::from(format!("arena-col-model-label-{idx}")))
                            .test_support()
                            .flex_1()
                            .min_w_0()
                            .text_size(px(12.5))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(p.foreground)
                            .truncate()
                            .child(ctx.col_model_label.clone()),
                    )
                    .when(!blind_hidden, |this| {
                        this.child(
                            Icon::new(IconName::ChevronDown)
                                .xsmall()
                                .text_color(p.tertiary),
                        )
                    })
                    .a11y_disabled(chip_disabled),
            )
            .child(
                h_flex()
                    .gap(px(4.))
                    .items_center()
                    .flex_shrink_0()
                    .when(is_winner, |this| {
                        this.child(Icon::new(IconName::StarFill).xsmall().text_color(p.primary))
                    })
                    .child(status_badge)
                    .child(
                        Button::new(SharedString::from(format!("arena-copy-col-{idx}")))
                            .ghost()
                            .xsmall()
                            .min_w(MIN_POINTER_TARGET)
                            .min_h(MIN_POINTER_TARGET)
                            .icon(if is_copied {
                                Icon::new(IconName::Check).text_color(p.success)
                            } else {
                                Icon::new(IconName::Copy)
                            })
                            .when(is_copied && !ctx.layout.compact_header_status, |b| {
                                b.label("Copied")
                            })
                            .disabled(!can_copy)
                            .accessibility_label(copy_label)
                            .tooltip(copy_tooltip)
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.copy_arena_column(sess_id, idx, cx);
                            })),
                    )
                    .child(
                        Button::new(SharedString::from(format!("arena-remove-col-{idx}")))
                            .ghost()
                            .xsmall()
                            .icon(IconName::Close)
                            .disabled(is_arena_streaming || blind_hidden || !can_remove_col)
                            .accessibility_label(format!("Remove {}", ctx.target_desc))
                            .tooltip(if is_arena_streaming {
                                "Wait for streaming to finish"
                            } else if blind_hidden {
                                "Reveal models to change columns"
                            } else if can_remove_col {
                                "Remove model column"
                            } else {
                                "Minimum 2 models required"
                            })
                            .on_click(cx.listener(move |this, _, _, cx| {
                                if !this.state.is_arena_blind_hidden()
                                    && !this.refuse_choice_while_loading(cx)
                                    && this.state.remove_arena_slot(idx)
                                {
                                    cx.notify();
                                }
                            })),
                    ),
            )
            .into_any_element()
    }

    #[inline(never)]
    fn render_arena_column_error_actions(
        &self,
        idx: usize,
        actions: &[ErrorAction],
        target_provider: ProviderKind,
        has_details: bool,
        details_open: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let language = self.state.language;
        let mut actions_row = h_flex().pt(px(2.)).w_full().flex_wrap().gap(px(6.));
        for (action_ix, action) in actions.iter().copied().enumerate() {
            let btn_id = match action {
                ErrorAction::OpenProviderSettings { .. } => {
                    format!("arena-col-configure-provider-{idx}")
                }
                ErrorAction::SwitchModel => {
                    format!("arena-col-switch-model-{idx}")
                }
                ErrorAction::Retry => {
                    format!("arena-col-error-retry-{idx}")
                }
                ErrorAction::RescanLocalServers => {
                    format!("arena-col-error-rescan-{idx}")
                }
                ErrorAction::CompactBranch => continue,
            };
            let mut btn = Button::new(SharedString::from(btn_id))
                .xsmall()
                .label(action.label(language));
            btn = if action_ix == 0 {
                btn.outline()
            } else {
                btn.ghost()
            };
            if matches!(action, ErrorAction::OpenProviderSettings { .. }) {
                btn = btn.icon(IconName::Settings);
            }
            btn = btn.on_click(cx.listener(move |this, _, window, cx| match action {
                ErrorAction::OpenProviderSettings { .. } => {
                    this.open_provider_settings(None, target_provider, window, cx);
                }
                ErrorAction::SwitchModel => {
                    this.open_model_picker(ModelPickerTarget::ArenaSlot(idx), window, cx);
                }
                ErrorAction::Retry => {
                    this.retry_arena_column(idx, cx);
                }
                ErrorAction::RescanLocalServers => {
                    if !this.state.local_discovery_in_progress {
                        this.state.local_discovery_in_progress = true;
                        this.emit_command(AppCommand::DiscoverLocalRuntimes);
                        cx.notify();
                    }
                }
                ErrorAction::CompactBranch => {}
            }));
            actions_row = actions_row.child(btn);
        }
        if has_details {
            actions_row = actions_row.child(
                Button::new(SharedString::from(format!(
                    "arena-col-error-details-toggle-{idx}"
                )))
                .ghost()
                .xsmall()
                .icon(if details_open {
                    IconName::ChevronDown
                } else {
                    IconName::ChevronRight
                })
                .label(if details_open {
                    language.t("err-details-hide")
                } else {
                    language.t("err-details-show")
                })
                .on_click(cx.listener(move |this, _, _, cx| {
                    if !this.state.expanded_arena_error_details.remove(&idx) {
                        this.state.expanded_arena_error_details.insert(idx);
                    }
                    cx.notify();
                })),
            );
        }
        actions_row.into_any_element()
    }

    #[inline(never)]
    fn render_arena_column_error(
        &self,
        ctx: &ArenaColumnRenderCtx<'_>,
        err: &str,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let idx = ctx.idx;
        let col = ctx.col;
        let p = ctx.p;

        let (error_headline, actions_row, error_details): (
            SharedString,
            AnyElement,
            Option<SharedString>,
        ) = if ctx.blind_hidden {
            (
                SharedString::from(
                    "Request failed. Reveal models to inspect provider error details.",
                ),
                h_flex()
                    .pt(px(2.))
                    .gap(px(6.))
                    .child(
                        Button::new(SharedString::from(format!("arena-col-reveal-{idx}")))
                            .outline()
                            .xsmall()
                            .icon(IconName::Eye)
                            .label("Reveal models")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.state.reveal_arena_blind_models();
                                cx.notify();
                            })),
                    )
                    .into_any_element(),
                None,
            )
        } else {
            let language = self.state.language;
            let model_label = short_model_label(&col.model_id);
            let pres = error_presentation(ErrorContext {
                raw_error: err,
                stored_kind: col.error_kind.as_ref(),
                provider: col.provider_kind,
                model_label: Some(&model_label),
                allow_compact: false,
                allow_settings: true,
                language,
            });
            let details_open = self.state.expanded_arena_error_details.contains(&idx);
            let actions_row = self.render_arena_column_error_actions(
                idx,
                &pres.actions,
                pres.target_provider,
                pres.details.is_some(),
                details_open,
                cx,
            );
            (
                pres.headline,
                actions_row,
                pres.details.filter(|_| details_open),
            )
        };

        let error_card = v_flex()
            .id(SharedString::from(format!("arena-col-error-{idx}")))
            .role(AccessRole::Group)
            .test_support()
            .aria_label("Request failed")
            .w_full()
            .min_w_0()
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
                            .flex_shrink_0()
                            .text_color(p.danger),
                    )
                    .child(
                        div()
                            .text_size(px(12.5))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(p.danger_on_tint)
                            .child("Request failed"),
                    ),
            )
            .child(
                div()
                    .id(SharedString::from(format!("arena-col-error-msg-{idx}")))
                    .test_support()
                    .a11y_static_text(error_headline.clone())
                    .w_full()
                    .min_w_0()
                    .text_size(px(12.))
                    .line_height(px(18.))
                    .text_color(p.foreground)
                    .child(error_headline),
            )
            .child(actions_row)
            .when_some(error_details, |this, details| {
                this.child(
                    div()
                        .id(SharedString::from(format!("arena-col-error-details-{idx}")))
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
                        .font_family(ctx.mono.clone())
                        .text_size(px(11.))
                        .text_color(p.muted_foreground)
                        .child(details),
                )
            });

        if col.content.trim().is_empty() {
            error_card.into_any_element()
        } else {
            let partial_content: SharedString = self
                .state
                .arena_column_content_shared(idx)
                .map(SharedString::from)
                .unwrap_or_default();
            v_flex()
                .id(SharedString::from(format!("arena-col-partial-{idx}")))
                .role(AccessRole::Group)
                .test_support()
                .aria_label(format!("{} partial reply", ctx.target_desc_cap))
                .w_full()
                .gap(px(12.))
                .child(render_rich_arena_column_body(
                    RichArenaColumnBodyProps {
                        session_id: ctx.sess_id,
                        col_idx: idx,
                        content: partial_content,
                        is_streaming: false,
                        enable_stream_fade: false,
                        md_style: ctx.md_style.clone(),
                        bq_style: ctx.bq_style.clone(),
                        available_width: Some(ctx.available_card_width),
                        p,
                    },
                    cx,
                ))
                .child(error_card)
                .into_any_element()
        }
    }

    #[inline(never)]
    fn render_arena_diff_baseline(
        &self,
        ctx: &ArenaColumnRenderCtx<'_>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let idx = ctx.idx;
        let p = ctx.p;
        let content: SharedString = self
            .state
            .arena_column_content_shared(idx)
            .map(SharedString::from)
            .unwrap_or_default();

        v_flex()
            .id(SharedString::from(format!("arena-diff-baseline-{idx}")))
            .role(AccessRole::Group)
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
                            .font_family(ctx.mono.clone())
                            .text_color(p.primary_on_tint)
                            .child(if ctx.is_winner {
                                "Baseline · Winner"
                            } else {
                                "Baseline"
                            }),
                    )
                    .child(
                        div()
                            .text_size(px(10.5))
                            .font_family(ctx.mono.clone())
                            .text_color(p.muted_foreground)
                            .child(count_label(
                                ctx.col.content.lines().count() as u64,
                                "line",
                                "lines",
                            )),
                    ),
            )
            .child(render_rich_arena_column_body(
                RichArenaColumnBodyProps {
                    session_id: ctx.sess_id,
                    col_idx: idx,
                    content,
                    is_streaming: ctx.is_streaming,
                    enable_stream_fade: ctx.is_streaming && !ctx.reduced_motion,
                    md_style: ctx.md_style.clone(),
                    bq_style: ctx.bq_style.clone(),
                    available_width: Some(ctx.available_card_width),
                    p,
                },
                cx,
            ))
            .when(ctx.is_streaming, |this| {
                this.child(div().pt(px(2.)).child(render_streaming_caret(
                    SharedString::from(format!("stream-caret-arena-{idx}")),
                    p.primary,
                    ctx.reduced_motion,
                )))
            })
            .into_any_element()
    }

    #[inline(never)]
    fn render_arena_column_body(
        &self,
        ctx: &ArenaColumnRenderCtx<'_>,
        scroll_handle: &ScrollHandle,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let idx = ctx.idx;
        let p = ctx.p;
        let ended_early_notice = match &ctx.col.status {
            MessageStatus::EndedEarly(reason) => Some(render_ended_early_notice(
                SharedString::from(format!("arena-col-ended-early-{idx}")),
                reason,
                p,
                UiFontScale::from_app(cx),
            )),
            _ => None,
        };
        let images_el = self.render_generated_images(ImageOwner::ArenaColumn(ctx.sess_id, idx), cx);

        let inner: AnyElement = if let Some(err) = ctx.error_message {
            self.render_arena_column_error(ctx, err, cx)
        } else if ctx.diff_mode && ctx.multi_col {
            if idx == ctx.baseline_idx {
                self.render_arena_diff_baseline(ctx, cx)
            } else {
                render_arena_myers_diff(
                    &self.arena_diff_cache,
                    idx,
                    ctx.baseline_content,
                    ctx.baseline_label,
                    &ctx.col.content,
                    p,
                    ctx.mono.clone(),
                )
                .into_any_element()
            }
        } else {
            let content: SharedString = self
                .state
                .arena_column_content_shared(idx)
                .map(SharedString::from)
                .unwrap_or_default();
            let body = render_rich_arena_column_body(
                RichArenaColumnBodyProps {
                    session_id: ctx.sess_id,
                    col_idx: idx,
                    content,
                    is_streaming: ctx.is_streaming,
                    enable_stream_fade: ctx.is_streaming && !ctx.reduced_motion,
                    md_style: ctx.md_style.clone(),
                    bq_style: ctx.bq_style.clone(),
                    available_width: Some(ctx.available_card_width),
                    p,
                },
                cx,
            );
            if ctx.is_streaming {
                v_flex()
                    .w_full()
                    .min_w_0()
                    .gap(px(2.))
                    .child(body)
                    .child(render_streaming_caret(
                        SharedString::from(format!("stream-caret-arena-{idx}")),
                        p.primary,
                        ctx.reduced_motion,
                    ))
                    .into_any_element()
            } else {
                div().w_full().min_w_0().child(body).into_any_element()
            }
        };

        // Scrollable Markdown body (or Myers Diff vs Winner) with subtle bottom fade
        div()
            .id(("arena-col-scroll-wrap", idx))
            .relative()
            .flex_1()
            .min_h_0()
            .min_w_0()
            .w_full()
            .overflow_hidden()
            .child(
                v_flex()
                    .id(SharedString::from(format!("arena-col-body-{idx}")))
                    .test_support()
                    .role(AccessRole::Group)
                    .aria_label(format!("{} response body", ctx.target_desc_cap))
                    .size_full()
                    .min_w_0()
                    .px(px(12.))
                    .pt(px(12.))
                    .pb(px(22.))
                    .overflow_y_scroll()
                    // Sideways swipes belong to the column track, not to the reply.
                    .restrict_scroll_to_axis()
                    .track_scroll(scroll_handle)
                    .on_scroll(cx.listener(move |this, _, _, cx| {
                        this.sync_arena_scroll_from(idx);
                        cx.notify();
                    }))
                    .when_some(ended_early_notice, |this, notice| {
                        this.child(div().pb(px(12.)).child(notice))
                    })
                    .child(inner)
                    .when_some(images_el, |this, images| this.child(images)),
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
            .vertical_scrollbar(scroll_handle)
            .into_any_element()
    }

    #[inline(never)]
    fn render_arena_column_footer(
        &self,
        ctx: &ArenaColumnRenderCtx<'_>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let idx = ctx.idx;
        let sess_id = ctx.sess_id;
        let p = ctx.p;
        let is_winner = ctx.is_winner;
        let rated_reply = RatedReply::ArenaColumn {
            session_id: sess_id,
            column_index: idx,
        };
        let rating_buttons = ctx.col.can_be_rated().then(|| {
            let prefix = format!("arena-rate-{idx}");
            let focus = RatingFocus::new(&prefix, window, cx);
            let rating = self
                .state
                .arena_session
                .as_ref()
                .and_then(|sess| sess.ratings.get(&idx));
            if rating.is_none() {
                focus.leave_note_button(window, cx);
            }
            render_rating_buttons(&cx.entity(), &prefix, rated_reply, rating, &focus)
        });

        h_flex()
            .id(SharedString::from(format!("arena-col-footer-{idx}")))
            .test_support()
            .role(AccessRole::Group)
            .aria_label(format!("{} actions", ctx.target_desc_cap))
            .w_full()
            .min_w_0()
            .min_h(px(40.))
            .py(px(6.))
            .px(px(8.))
            .border_t_1()
            .border_color(p.border_subtle)
            .bg(p.surface)
            .items_center()
            .justify_between()
            .flex_wrap()
            .gap(px(6.))
            .flex_shrink_0()
            .child(
                Button::new(SharedString::from(format!("arena-pick-winner-{idx}")))
                    .outline()
                    .xsmall()
                    .selected(is_winner)
                    .disabled(!ctx.can_pick_winner)
                    .icon(if is_winner {
                        IconName::StarFill
                    } else {
                        IconName::Star
                    })
                    .label(if is_winner {
                        "Winner"
                    } else if ctx.layout.compact_footer {
                        "Win"
                    } else {
                        "Pick winner"
                    })
                    .when(ctx.blind_hidden, |b| {
                        b.accessibility_label(format!("Pick {} as winner", ctx.col_blind_label))
                    })
                    .on_click(cx.listener(move |this, _, _, cx| {
                        let blind = this.state.is_arena_blind_hidden();
                        if let Some(s) = &mut this.state.arena_session
                            && s.id == sess_id
                            && let Some(c) = s.columns.get(idx)
                            && matches!(c.status, MessageStatus::Complete)
                            && c.has_output()
                        {
                            let _ = s.pick_winner_with_blind(idx, blind);
                            if blind {
                                this.state.announce_arena_blind_revealed();
                            }
                            this.emit_command(AppCommand::PickArenaWinner {
                                session_id: sess_id,
                                column_index: idx,
                                blind,
                            });
                            cx.notify();
                        }
                    })),
            )
            .when(ctx.is_streaming, |this| {
                this.child(
                    Button::new(SharedString::from(format!("arena-stop-col-{idx}")))
                        .ghost()
                        .xsmall()
                        .icon(IconName::Square)
                        .when(!ctx.compact_actions, |b| b.label("Stop"))
                        .accessibility_label(format!("Stop {}", ctx.target_desc))
                        .tooltip("Stop only this column")
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.stop_arena_column(idx, cx);
                        })),
                )
            })
            .when(!ctx.is_streaming && !ctx.col.has_answer(), |this| {
                this.child(
                    Button::new(SharedString::from(format!("arena-retry-col-{idx}")))
                        .ghost()
                        .xsmall()
                        .icon(IconName::RefreshCw)
                        .when(!ctx.compact_actions, |b| b.label("Retry"))
                        .accessibility_label(format!("Retry {}", ctx.target_desc))
                        .tooltip("Run only this column again")
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.retry_arena_column(idx, cx);
                        })),
                )
            })
            .when_some(rating_buttons, |this, buttons| this.child(buttons))
            .child(
                Button::new(SharedString::from(format!("arena-continue-chat-{idx}")))
                    .ghost()
                    .xsmall()
                    .disabled(!ctx.can_continue)
                    .label(if ctx.layout.compact_footer {
                        "Chat →"
                    } else {
                        "Continue →"
                    })
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.continue_arena_column(sess_id, idx, window, cx);
                    })),
            )
            .into_any_element()
    }

    #[inline(never)]
    #[allow(clippy::too_many_arguments)]
    fn render_arena_empty_column_card(
        &self,
        idx: usize,
        slot: &ArenaTarget,
        model_label: SharedString,
        column_focus: &FocusHandle,
        can_remove_col: bool,
        layout: ArenaLayoutMetrics,
        entrance_gen: u64,
        reduced_motion: bool,
        p: ShalePalette,
        mono: &SharedString,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let is_ready = self
            .state
            .is_provider_ready(slot.provider_id, slot.provider_kind);
        let status_label = self
            .state
            .provider_readiness_label(slot.provider_id, slot.provider_kind);
        let (status_color, status_text) = if is_ready {
            (p.success, p.success_on_tint)
        } else if slot.provider_kind.is_local() {
            (p.tertiary, p.muted_foreground)
        } else {
            (p.warning, p.warning_on_tint)
        };
        let provider_label = slot
            .provider_id
            .and_then(|pid| self.state.providers.iter().find(|c| c.id == pid))
            .map_or_else(
                || slot.provider_kind.display_name().to_owned(),
                |c| c.display_name.clone(),
            );
        let model_chip_focus = keyed_focus_handle(("focus-arena-col-model", idx), window, cx);

        let empty_col = v_flex()
            .id(SharedString::from(format!("arena-col-{idx}")))
            .test_support()
            .role(AccessRole::Group)
            .aria_label(format!("Arena slot {}: {model_label}", idx + 1))
            .track_focus(column_focus)
            .when(layout.horizontal_scroll, |this| {
                this.w(px(layout.col_width))
                    .min_w(px(layout.col_width))
                    .flex_shrink_0()
            })
            .when(!layout.horizontal_scroll, |this| this.flex_1().min_w_0())
            .h_full()
            .when(idx > 0, |this| this.border_l_1().border_color(p.border))
            .child(
                h_flex()
                    .w_full()
                    .min_h(px(40.))
                    .py(px(6.))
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
                            .role(AccessRole::Button)
                            .test_support()
                            .aria_label(format!("Choose model for slot {}: {model_label}", idx + 1))
                            .track_focus(&model_chip_focus)
                            .tab_index(0)
                            .tab_stop(true)
                            .border_1()
                            .border_color(gpui_kit::transparent_black())
                            .shale_focus_ring(p)
                            .cursor_pointer()
                            .min_h(px(26.))
                            .py(px(2.))
                            .px(px(5.))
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
                                    .id(SharedString::from(format!("arena-col-model-label-{idx}")))
                                    .test_support()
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
                                if !this.refuse_choice_while_loading(cx)
                                    && this.state.remove_arena_slot(idx)
                                {
                                    cx.notify();
                                }
                            })),
                    ),
            )
            .child(self.render_arena_params_row(idx, &slot.params, None, p, window, cx))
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
                                    .text_color(status_text)
                                    .whitespace_nowrap()
                                    .child(status_label),
                            ),
                    )
                    .child(
                        Button::new(SharedString::from(format!("arena-slot-choose-{idx}")))
                            .outline()
                            .xsmall()
                            .label("Choose model")
                            .accessibility_label(format!("Choose model for slot {}", idx + 1))
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.open_model_picker(
                                    ModelPickerTarget::ArenaSlot(idx),
                                    window,
                                    cx,
                                );
                            })),
                    ),
            );
        apply_arena_column_stagger(empty_col, idx, entrance_gen, reduced_motion)
    }

    #[inline(never)]
    fn render_arena_provider_notice(
        &self,
        next_targets: &[ArenaTarget],
        slot_idx: usize,
        first: &ArenaTarget,
        blind_hidden: bool,
        p: ShalePalette,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        if blind_hidden {
            return h_flex()
                .id("arena-blind-provider-notice")
                .test_support()
                .role(AccessRole::Group)
                .aria_label("Provider setup hidden in blind mode")
                .px(px(12.))
                .py(px(6.))
                .border_b_1()
                .border_color(p.border_subtle)
                .bg(p.warning.opacity(0.08))
                .items_center()
                .justify_between()
                .gap(px(8.))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .text_size(px(11.5))
                        .text_color(p.warning_on_tint)
                        .child(
                            "One or more models are not ready. Reveal models to configure providers.",
                        ),
                )
                .child(
                    Button::new("arena-notice-reveal")
                        .outline()
                        .xsmall()
                        .icon(IconName::Eye)
                        .label("Reveal")
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.state.reveal_arena_blind_models();
                            cx.notify();
                        })),
                )
                .into_any_element();
        }

        let mut labels: Vec<String> = Vec::new();
        let mut offer_rescan = false;
        for target in next_targets {
            if !self.state.is_arena_target_unready(target) {
                continue;
            }
            offer_rescan |= target.provider_kind.is_local();
            let label = self
                .state
                .provider_label(target.provider_id, target.provider_kind);
            if !labels.contains(&label) {
                labels.push(label);
            }
        }
        self.render_provider_setup_notice(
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
        )
        .into_any_element()
    }

    #[inline(never)]
    fn render_arena_composer(
        &self,
        next_targets: &[ArenaTarget],
        col_count: usize,
        is_arena_streaming: bool,
        blind_hidden: bool,
        p: ShalePalette,
        cx: &mut Context<Self>,
    ) -> AnyElement {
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

        let first_unready = next_targets
            .iter()
            .enumerate()
            .find(|(_, target)| self.state.is_arena_target_unready(target));
        let run_blocked = first_unready.is_some();
        // Slot models are locked while a session streams, so hold the guidance until it ends.
        if let Some((slot_idx, first)) = first_unready
            && !is_arena_streaming
        {
            arena_composer_card = arena_composer_card.child(self.render_arena_provider_notice(
                next_targets,
                slot_idx,
                first,
                blind_hidden,
                p,
                cx,
            ));
        }

        if let Some(point) = &self.state.arena_branch_point {
            arena_composer_card = arena_composer_card.child(
                h_flex()
                    .id("arena-context-bar")
                    .test_support()
                    .role(AccessRole::Group)
                    .aria_label(format!(
                        "Continuing {} with {} of context",
                        point.title,
                        count_label(point.message_count as u64, "message", "messages"),
                    ))
                    .px(px(12.))
                    .py(px(5.))
                    .border_b_1()
                    .border_color(p.border_subtle)
                    .bg(p.surface)
                    .items_center()
                    .justify_between()
                    .gap(px(8.))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_size(px(11.5))
                            .text_color(p.muted_foreground)
                            .child(format!(
                                "Continuing \u{201c}{}\u{201d} \u{b7} {} of context",
                                point.title,
                                count_label(point.message_count as u64, "message", "messages"),
                            )),
                    )
                    .child(
                        Button::new("arena-context-clear")
                            .ghost()
                            .xsmall()
                            .icon(IconName::Close)
                            .accessibility_label("Remove chat context")
                            .tooltip("Send the prompt without the chat")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.state.change_arena_branch_point(None);
                                cx.notify();
                            })),
                    ),
            );
        }

        let typed = self.arena_composer_input().read(cx).value();
        if let Some(pending) = self.state.active_arena_leave(&typed) {
            arena_composer_card = arena_composer_card.child(super::composer::confirm_banner(
                "arena-leaves-device",
                "Send anyway",
                self.state.arena_leave_question(pending),
                Self::confirm_arena_leaves_device,
                p,
                cx,
            ));
        }

        if self.state.pending_arena_over_budget_confirm {
            let retried_model: Option<std::borrow::Cow<'_, str>> =
                self.state.pending_arena_retry_column.and_then(|index| {
                    if blind_hidden {
                        let display_pos = self.state.arena_display_position(index).unwrap_or(index);
                        Some(std::borrow::Cow::Owned(blind_model_label(display_pos)))
                    } else {
                        next_targets
                            .get(index)
                            .map(|target| std::borrow::Cow::Borrowed(target.model_id.as_str()))
                    }
                });
            arena_composer_card = arena_composer_card.child(self.render_over_budget_banner(
                "arena",
                if retried_model.is_some() {
                    "Retry anyway"
                } else {
                    "Run anyway"
                },
                retried_model.as_deref(),
                Self::confirm_over_budget_arena_send,
                p,
                cx,
            ));
        }

        div()
            .px(px(16.))
            .pb(px(12.))
            .flex_shrink_0()
            .child(
                arena_composer_card.child(
                    h_flex()
                        .w_full()
                        .px(px(12.))
                        .py(px(8.))
                        .gap(px(10.))
                        .items_end()
                        .child(
                            div().flex_1().min_w_0().child(
                                Textarea::new(self.arena_composer_input())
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
                                    .tooltip(
                                        match crate::actions::live_shortcut_label(
                                            cx,
                                            &crate::actions::StopGeneration,
                                        ) {
                                            Some(key) => format!("Stop Arena ({key})"),
                                            None => "Stop Arena".to_owned(),
                                        },
                                    )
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
            )
            .into_any_element()
    }
}
