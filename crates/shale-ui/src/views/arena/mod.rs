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
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, IconName, Selectable as _, Sizable as _, h_flex,
    v_flex,
};
use gpui_kit::{
    App, ClipboardItem, Context, FocusHandle, FontWeight, InteractiveElement as _, IntoElement,
    ParentElement as _, SharedString, Styled as _, Window, div, point, prelude::*, px,
};
use shale_core::{AppCommand, MAX_ARENA_COLUMNS, MessageStatus, NotificationLevel, RatedReply};

use crate::error_presentation::{ErrorAction, ErrorContext, error_presentation};
use crate::i18n::Translate as _;
use crate::motion::render_streaming_caret;
use crate::state::{MIN_ARENA_COLUMNS, ModelPickerTarget, compute_arena_badges, short_model_label};
use crate::theme::{
    ShaleFocusRingExt as _, ShalePalette, UiFontScale, count_label, format_number, format_usd,
    platform_shortcut, provider_dot, tabular_mono_features, text_tooltip,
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
use layout::{apply_arena_column_stagger, compute_arena_layout, is_arena_column_in_view};

/// Focus handle of a column jump button, set up as a tab stop.
///
/// gpui ignores `tab_index` and `tab_stop` on an element that tracks an explicit handle, so the
/// handle has to carry them.
fn arena_nav_focus_handle(idx: usize, window: &mut Window, cx: &mut App) -> FocusHandle {
    keyed_focus_handle(("focus-arena-col-nav", idx), window, cx)
        .tab_index(0)
        .tab_stop(true)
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
        let sync_scroll = self.state.arena_sync_scroll;
        let diff_mode = self.state.arena_diff_mode;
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

        let prompt_echo: SharedString = self
            .state
            .arena_prompt_shared()
            .filter(|s| !s.is_empty())
            .map(SharedString::from)
            .unwrap_or_else(|| {
                SharedString::from("Compare up to 4 models side-by-side on the same prompt")
            });

        let top_bar = h_flex()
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
            );

        let badges = session.map(compute_arena_badges).unwrap_or_default();
        let any_column_has_badges = badges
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
                UiFontScale::from_app(cx),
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
                let ended_early_notice = match &col.status {
                    MessageStatus::EndedEarly(reason) => Some(render_ended_early_notice(
                        SharedString::from(format!("arena-col-ended-early-{idx}")),
                        reason,
                        p,
                        UiFontScale::from_app(cx),
                    )),
                    _ => None,
                };
                let can_continue =
                    matches!(col.status, MessageStatus::Complete) && !col.content.trim().is_empty();
                // A column that only holds an image can win, but has no text to continue from.
                let can_pick_winner =
                    matches!(col.status, MessageStatus::Complete) && col.has_output();
                let images_el =
                    self.render_generated_images(ImageOwner::ArenaColumn(sess_id, idx), cx);
                let rated_reply = RatedReply::ArenaColumn {
                    session_id: sess_id,
                    column_index: idx,
                };
                let rating_buttons = col.can_be_rated().then(|| {
                    let prefix = format!("arena-rate-{idx}");
                    let focus = RatingFocus::new(&prefix, window, cx);
                    let rating = sess.ratings.get(&idx);
                    if rating.is_none() {
                        focus.leave_note_button(window, cx);
                    }
                    render_rating_buttons(&cx.entity(), &prefix, rated_reply, rating, &focus)
                });
                let rating_note = render_rating_note(&cx.entity(), self, rated_reply);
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
                        .when(!layout.compact_header_status, |this| {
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
                                            .and_then(|l| format_tokens_per_sec(l.tokens_per_sec))
                                            .unwrap_or_else(|| "Streaming".into()),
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
                        .when(!layout.compact_header_status, |this| {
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
                };

                // Account for column body padding (`px(12)` -> 24px) and card border (2px).
                let available_card_width = (layout.col_width - 26.0).max(180.0);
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

                if let Some(nav) = column_nav.take() {
                    let is_visible = is_arena_column_in_view(
                        idx,
                        current_track_x,
                        layout.col_width,
                        layout.available_width,
                    );
                    let nav_focus = arena_nav_focus_handle(idx, window, cx);
                    let nav_col_w = layout.col_width;
                    let nav_avail_w = layout.available_width;
                    column_nav = Some(
                        nav.child(
                            h_flex()
                                .id(SharedString::from(format!("arena-col-nav-{idx}")))
                                .test_support()
                                .role(AccessRole::Button)
                                .aria_label(format!(
                                    "Jump to column {}: {}",
                                    idx + 1,
                                    col_model_label
                                ))
                                .track_focus(&nav_focus)
                                .cursor_pointer()
                                .px(px(8.))
                                .py(px(3.))
                                .rounded(px(6.))
                                .border_1()
                                .border_color(if is_winner || is_visible {
                                    p.primary.opacity(if is_visible { 0.55 } else { 0.35 })
                                } else {
                                    p.border
                                })
                                .bg(if is_visible {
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
                                    this.scroll_arena_column_into_view(
                                        idx,
                                        nav_col_w,
                                        nav_avail_w,
                                        col_count,
                                    );
                                    cx.notify();
                                }))
                                .child(provider_dot(col.provider_kind, cx))
                                .child(
                                    div()
                                        .text_size(px(11.5))
                                        .font_weight(if is_visible {
                                            FontWeight::SEMIBOLD
                                        } else {
                                            FontWeight::MEDIUM
                                        })
                                        .text_color(p.foreground)
                                        .whitespace_nowrap()
                                        .child(col_model_label.clone()),
                                )
                                .when(is_winner, |this| {
                                    this.child(
                                        Icon::new(IconName::StarFill)
                                            .xsmall()
                                            .text_color(p.primary),
                                    )
                                }),
                        ),
                    );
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

                let model_chip_focus =
                    keyed_focus_handle(("focus-arena-col-model", idx), window, cx);
                let col_el = v_flex()
                    .id(SharedString::from(format!("arena-col-{idx}")))
                    .test_support()
                    .role(AccessRole::Group)
                    .aria_label(format!("Arena column {}: {}", idx + 1, col_model_label))
                    .track_focus(&column_focus[idx])
                    .when(layout.horizontal_scroll, |this| {
                        this.w(px(layout.col_width))
                            .min_w(px(layout.col_width))
                            .flex_shrink_0()
                    })
                    .when(!layout.horizontal_scroll, |this| this.flex_1().min_w_0())
                    .h_full()
                    .when(idx > 0, |this| this.border_l_1().border_color(p.border))
                    .when(is_winner, |this| this.border_t_2().border_color(p.primary))
                    .child(
                        // Column header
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
                                    .aria_label(format!(
                                        "Choose model for column {}: {col_model_label}",
                                        idx + 1
                                    ))
                                    .track_focus(&model_chip_focus)
                                    .tab_index(0)
                                    .tab_stop(true)
                                    .border_1()
                                    .border_color(gpui_kit::transparent_black())
                                    .shale_focus_ring(p)
                                    .when(!is_arena_streaming, |el| {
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
                                            .id(SharedString::from(format!(
                                                "arena-col-model-label-{idx}"
                                            )))
                                            .test_support()
                                            .flex_1()
                                            .min_w_0()
                                            .text_size(px(12.5))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(p.foreground)
                                            .truncate()
                                            .child(col_model_label.clone()),
                                    )
                                    .child(
                                        Icon::new(IconName::ChevronDown)
                                            .xsmall()
                                            .text_color(p.tertiary),
                                    )
                                    .a11y_disabled(is_arena_streaming),
                            )
                            .child({
                                let is_copied = self.arena_copied_column == Some((sess_id, idx));
                                let can_copy = !col.content.trim().is_empty();
                                let copy_target = if col_model_label.is_empty() {
                                    format!("column {}", idx + 1)
                                } else {
                                    format!("column {} ({col_model_label})", idx + 1)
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
                                            "arena-copy-col-{idx}"
                                        )))
                                        .ghost()
                                        .xsmall()
                                        .min_w(MIN_POINTER_TARGET)
                                        .min_h(MIN_POINTER_TARGET)
                                        .icon(if is_copied {
                                            Icon::new(IconName::Check).text_color(p.success)
                                        } else {
                                            Icon::new(IconName::Copy)
                                        })
                                        .when(is_copied && !layout.compact_header_status, |b| {
                                            b.label("Copied")
                                        })
                                        .disabled(!can_copy)
                                        .accessibility_label(copy_label)
                                        .tooltip(copy_tooltip)
                                        .on_click(
                                            cx.listener(move |this, _, _, cx| {
                                                this.copy_arena_column(sess_id, idx, cx);
                                            }),
                                        ),
                                    )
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
                                                if !this.refuse_choice_while_loading(cx)
                                                    && this.state.remove_arena_slot(idx)
                                                {
                                                    cx.notify();
                                                }
                                            }),
                                        ),
                                    )
                            }),
                    )
                    .when_some(next_targets.get(idx), |this, target| {
                        this.child(self.render_arena_params_row(
                            idx,
                            &target.params,
                            Some(&col.params),
                            p,
                            window,
                            cx,
                        ))
                    })
                    .when(any_column_has_badges, |this| {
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
                        if !is_fastest_ttft && !is_cheapest && !is_highest_tps && is_winner {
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
                        this.child(strip)
                    })
                    .child(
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
                                    .aria_label(format!("Column {} response body", idx + 1))
                                    .size_full()
                                    .min_w_0()
                                    .px(px(12.))
                                    .pt(px(12.))
                                    .pb(px(22.))
                                    .overflow_y_scroll()
                                    // Sideways swipes belong to the column track, not to the reply.
                                    .restrict_scroll_to_axis()
                                    .track_scroll(&scroll_handle)
                                    .on_scroll(cx.listener(move |this, _, _, cx| {
                                        this.sync_arena_scroll_from(idx);
                                        cx.notify();
                                    }))
                                    .when_some(ended_early_notice, |this, notice| {
                                        this.child(div().pb(px(12.)).child(notice))
                                    })
                                    .child(if let Some(err) = error_message {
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
                                        let target_provider = pres.target_provider;
                                        let details_open =
                                            self.state.expanded_arena_error_details.contains(&idx);
                                        let mut actions_row =
                                            h_flex().pt(px(2.)).w_full().flex_wrap().gap(px(6.));
                                        for (action_ix, action) in
                                            pres.actions.iter().copied().enumerate()
                                        {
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
                                            if matches!(
                                                action,
                                                ErrorAction::OpenProviderSettings { .. }
                                            ) {
                                                btn = btn.icon(IconName::Settings);
                                            }
                                            btn = btn.on_click(cx.listener(
                                                move |this, _, window, cx| match action {
                                                    ErrorAction::OpenProviderSettings {
                                                        ..
                                                    } => {
                                                        this.open_provider_settings(
                                                            None,
                                                            target_provider,
                                                            window,
                                                            cx,
                                                        );
                                                    }
                                                    ErrorAction::SwitchModel => {
                                                        this.open_model_picker(
                                                            ModelPickerTarget::ArenaSlot(idx),
                                                            window,
                                                            cx,
                                                        );
                                                    }
                                                    ErrorAction::Retry => {
                                                        this.retry_arena_column(idx, cx);
                                                    }
                                                    ErrorAction::RescanLocalServers => {
                                                        if !this.state.local_discovery_in_progress {
                                                            this.state
                                                                .local_discovery_in_progress = true;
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
                                        if pres.details.is_some() {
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
                                                    if !this
                                                        .state
                                                        .expanded_arena_error_details
                                                        .remove(&idx)
                                                    {
                                                        this.state
                                                            .expanded_arena_error_details
                                                            .insert(idx);
                                                    }
                                                    cx.notify();
                                                })),
                                            );
                                        }
                                        let error_card = v_flex()
                                            .id(SharedString::from(format!(
                                                "arena-col-error-{idx}"
                                            )))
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
                                                    .id(SharedString::from(format!(
                                                        "arena-col-error-msg-{idx}"
                                                    )))
                                                    .test_support()
                                                    .a11y_static_text(pres.headline.clone())
                                                    .w_full()
                                                    .min_w_0()
                                                    .text_size(px(12.))
                                                    .line_height(px(18.))
                                                    .text_color(p.foreground)
                                                    .child(pres.headline),
                                            )
                                            .child(actions_row)
                                            .when_some(
                                                pres.details.filter(|_| details_open),
                                                |this, details| {
                                                    this.child(
                                                        div()
                                                            .id(SharedString::from(format!(
                                                                "arena-col-error-details-{idx}"
                                                            )))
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
                                                            .text_size(px(11.))
                                                            .text_color(p.muted_foreground)
                                                            .child(details),
                                                    )
                                                },
                                            );

                                        if col.content.trim().is_empty() {
                                            error_card.into_any_element()
                                        } else {
                                            let partial_content = col_content_shared();
                                            v_flex()
                                                .id(SharedString::from(format!(
                                                    "arena-col-partial-{idx}"
                                                )))
                                                .role(AccessRole::Group)
                                                .test_support()
                                                .aria_label(format!(
                                                    "Column {} partial reply",
                                                    idx + 1
                                                ))
                                                .w_full()
                                                .gap(px(12.))
                                                .child(render_rich_arena_column_body(
                                                    RichArenaColumnBodyProps {
                                                        session_id: sess_id,
                                                        col_idx: idx,
                                                        content: partial_content,
                                                        is_streaming: false,
                                                        enable_stream_fade: false,
                                                        md_style: md_style.clone(),
                                                        bq_style: bq_style.clone(),
                                                        available_width: Some(available_card_width),
                                                        p,
                                                    },
                                                    cx,
                                                ))
                                                .child(error_card)
                                                .into_any_element()
                                        }
                                    } else if diff_mode && sess.columns.len() >= 2 {
                                        if idx == baseline_idx {
                                            v_flex()
                                                .id(SharedString::from(format!(
                                                    "arena-diff-baseline-{idx}"
                                                )))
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
                                                                .font_family(mono.clone())
                                                                .text_color(p.primary_on_tint)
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
                                                                .child(count_label(
                                                                    col.content.lines().count()
                                                                        as u64,
                                                                    "line",
                                                                    "lines",
                                                                )),
                                                        ),
                                                )
                                                .child(render_rich_arena_column_body(
                                                    RichArenaColumnBodyProps {
                                                        session_id: sess_id,
                                                        col_idx: idx,
                                                        content: col_content_shared(),
                                                        is_streaming,
                                                        enable_stream_fade: is_streaming
                                                            && !reduced_motion,
                                                        md_style: md_style.clone(),
                                                        bq_style: bq_style.clone(),
                                                        available_width: Some(available_card_width),
                                                        p,
                                                    },
                                                    cx,
                                                ))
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
                                        let body = render_rich_arena_column_body(
                                            RichArenaColumnBodyProps {
                                                session_id: sess_id,
                                                col_idx: idx,
                                                content: col_content_shared(),
                                                is_streaming,
                                                enable_stream_fade: is_streaming && !reduced_motion,
                                                md_style: md_style.clone(),
                                                bq_style: bq_style.clone(),
                                                available_width: Some(available_card_width),
                                                p,
                                            },
                                            cx,
                                        );
                                        if is_streaming {
                                            v_flex()
                                                .w_full()
                                                .min_w_0()
                                                .gap(px(2.))
                                                .child(body)
                                                .child(render_streaming_caret(
                                                    SharedString::from(format!(
                                                        "stream-caret-arena-{idx}"
                                                    )),
                                                    p.primary,
                                                    reduced_motion,
                                                ))
                                                .into_any_element()
                                        } else {
                                            div().w_full().min_w_0().child(body).into_any_element()
                                        }
                                    })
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
                            .vertical_scrollbar(&scroll_handle),
                    )
                    .child(
                        // Responsive telemetry strip that wraps instead of clipping at high zoom
                        if is_error
                            && col.latency.is_none()
                            && col.usage.is_none()
                            && col.cost_usd.is_none()
                        {
                            h_flex()
                                .id(SharedString::from(format!("arena-col-telemetry-{idx}")))
                                .test_support()
                                .a11y_static_text(format!(
                                    "Column {}: failed, no telemetry",
                                    idx + 1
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
                                .font_features(tabular_mono_features())
                                .text_color(p.danger)
                                .child("Failed · no telemetry")
                        } else {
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
                                        .text_color(if is_fastest_ttft {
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
                                        .text_color(if is_highest_tps {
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
                        // Column actions footer
                        h_flex()
                            .id(SharedString::from(format!("arena-col-footer-{idx}")))
                            .test_support()
                            .role(AccessRole::Group)
                            .aria_label(format!("Column {} actions", idx + 1))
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
                                    .disabled(!can_pick_winner)
                                    .icon(if is_winner {
                                        IconName::StarFill
                                    } else {
                                        IconName::Star
                                    })
                                    .label(if is_winner {
                                        "Winner"
                                    } else if layout.compact_footer {
                                        "Win"
                                    } else {
                                        "Pick winner"
                                    })
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        if let Some(s) = &mut this.state.arena_session
                                            && s.id == sess_id
                                            && let Some(c) = s.columns.get(idx)
                                            && matches!(c.status, MessageStatus::Complete)
                                            && c.has_output()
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
                            .when(is_streaming, |this| {
                                this.child(
                                    Button::new(SharedString::from(format!(
                                        "arena-stop-col-{idx}"
                                    )))
                                    .ghost()
                                    .xsmall()
                                    .icon(IconName::Square)
                                    .when(!compact_actions, |b| b.label("Stop"))
                                    .accessibility_label(format!("Stop column {}", idx + 1))
                                    .tooltip("Stop only this column")
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.stop_arena_column(idx, cx);
                                    })),
                                )
                            })
                            .when(!is_streaming && !col.has_answer(), |this| {
                                this.child(
                                    Button::new(SharedString::from(format!(
                                        "arena-retry-col-{idx}"
                                    )))
                                    .ghost()
                                    .xsmall()
                                    .icon(IconName::RefreshCw)
                                    .when(!compact_actions, |b| b.label("Retry"))
                                    .accessibility_label(format!("Retry column {}", idx + 1))
                                    .tooltip("Run only this column again")
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.retry_arena_column(idx, cx);
                                    })),
                                )
                            })
                            .when_some(rating_buttons, |this, buttons| this.child(buttons))
                            .child(
                                Button::new(SharedString::from(format!(
                                    "arena-continue-chat-{idx}"
                                )))
                                .ghost()
                                .xsmall()
                                .disabled(!can_continue)
                                .label(if layout.compact_footer {
                                    "Chat →"
                                } else {
                                    "Continue →"
                                })
                                .on_click(cx.listener(
                                    move |this, _, window, cx| {
                                        this.continue_arena_column(sess_id, idx, window, cx);
                                    },
                                )),
                            ),
                    )
                    .when_some(rating_note, |this, note| this.child(note));

                cols_row = cols_row.child(apply_arena_column_stagger(
                    col_el,
                    idx,
                    entrance_gen,
                    reduced_motion,
                ));
            }
        } else if let Some(slots) = slots {
            for (idx, slot) in slots.iter().enumerate() {
                let model_label: SharedString = self
                    .state
                    .arena_model_short_name(slot.provider_id, slot.provider_kind, &slot.model_id)
                    .into();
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

                let model_chip_focus =
                    keyed_focus_handle(("focus-arena-col-model", idx), window, cx);
                if let Some(nav) = column_nav.take() {
                    let is_visible = is_arena_column_in_view(
                        idx,
                        current_track_x,
                        layout.col_width,
                        layout.available_width,
                    );
                    let nav_focus = arena_nav_focus_handle(idx, window, cx);
                    let nav_col_w = layout.col_width;
                    let nav_avail_w = layout.available_width;
                    column_nav = Some(
                        nav.child(
                            h_flex()
                                .id(SharedString::from(format!("arena-col-nav-{idx}")))
                                .test_support()
                                .role(AccessRole::Button)
                                .aria_label(format!("Jump to column {}: {model_label}", idx + 1))
                                .track_focus(&nav_focus)
                                .cursor_pointer()
                                .px(px(8.))
                                .py(px(3.))
                                .rounded(px(6.))
                                .border_1()
                                .border_color(if is_visible {
                                    p.primary.opacity(0.55)
                                } else {
                                    p.border
                                })
                                .bg(if is_visible {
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
                                    this.scroll_arena_column_into_view(
                                        idx,
                                        nav_col_w,
                                        nav_avail_w,
                                        col_count,
                                    );
                                    cx.notify();
                                }))
                                .child(provider_dot(slot.provider_kind, cx))
                                .child(
                                    div()
                                        .text_size(px(11.5))
                                        .font_weight(if is_visible {
                                            FontWeight::SEMIBOLD
                                        } else {
                                            FontWeight::MEDIUM
                                        })
                                        .text_color(p.foreground)
                                        .whitespace_nowrap()
                                        .child(model_label.clone()),
                                ),
                        ),
                    );
                }

                let empty_col = v_flex()
                    .id(SharedString::from(format!("arena-col-{idx}")))
                    .test_support()
                    .role(AccessRole::Group)
                    .aria_label(format!("Arena slot {}: {model_label}", idx + 1))
                    .track_focus(&column_focus[idx])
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
                                    .aria_label(format!(
                                        "Choose model for slot {}: {model_label}",
                                        idx + 1
                                    ))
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
                                            .id(SharedString::from(format!(
                                                "arena-col-model-label-{idx}"
                                            )))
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

        let first_unready = next_targets
            .iter()
            .enumerate()
            .find(|(_, target)| self.state.is_arena_target_unready(target));
        let run_blocked = first_unready.is_some();
        // Slot models are locked while a session streams, so hold the guidance until it ends.
        if let Some((slot_idx, first)) = first_unready
            && !is_arena_streaming
        {
            let mut labels: Vec<String> = Vec::new();
            let mut offer_rescan = false;
            for target in &next_targets {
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
            let retried_model = self.state.pending_arena_retry_column.and_then(|index| {
                next_targets
                    .get(index)
                    .map(|target| target.model_id.as_str())
            });
            arena_composer_card = arena_composer_card.child(self.render_over_budget_banner(
                "arena",
                if retried_model.is_some() {
                    "Retry anyway"
                } else {
                    "Run anyway"
                },
                retried_model,
                Self::confirm_over_budget_arena_send,
                p,
                cx,
            ));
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
}
