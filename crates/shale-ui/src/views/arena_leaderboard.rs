//! Arena cross-session leaderboard: per-model standings, Elo, speed/cost averages, and head-to-head.

use gpui_kit::TestSupportExt as _;
use gpui_kit::component::button::Button;
use gpui_kit::component::{ActiveTheme as _, Selectable as _, Sizable as _, h_flex, v_flex};
use gpui_kit::{
    AnyElement, App, Context, FontWeight, InteractiveElement as _, IntoElement, ParentElement as _,
    SharedString, StatefulInteractiveElement as _, Styled as _, div, prelude::FluentBuilder as _,
    px, relative,
};
use shale_core::{AppCommand, ArenaHeadToHead, ArenaLeaderboard, ArenaModelStanding};

use crate::state::short_model_label;
use crate::theme::{
    ShalePalette, format_number, format_usd, provider_dot, provider_dot_color,
    tabular_mono_features,
};
use crate::views::ShaleRootView;
use crate::views::a11y::{AccessRole, AccessibleElementExt as _};

/// Fixed row height for model standing rows (two-line model + provider identity).
const STANDING_ROW_HEIGHT_PX: f32 = 42.0;

/// Fixed row height for pairwise head-to-head rows.
const H2H_ROW_HEIGHT_PX: f32 = 38.0;

const COL_RANK_W: f32 = 34.0;
const COL_ELO_W: f32 = 60.0;
const COL_RECORD_W: f32 = 62.0;
const COL_MATCHES_W: f32 = 64.0;
const COL_WIN_W: f32 = 116.0;
const COL_TTFT_W: f32 = 74.0;
const COL_COST_W: f32 = 74.0;

/// Formats mean time to first token for compact tabular display.
fn format_avg_ttft(ms: Option<f64>) -> String {
    match ms {
        Some(v) if v.is_finite() && v >= 0.0 => {
            if v >= 1000.0 {
                format!("{:.2} s", v / 1000.0)
            } else {
                format!("{v:.0} ms")
            }
        }
        _ => "–".to_owned(),
    }
}

/// Formats mean per-column USD cost for compact tabular display.
fn format_avg_cost(cost: Option<f64>) -> String {
    match cost {
        Some(v) if v.is_finite() && v >= 0.0 => format_usd(v),
        _ => "–".to_owned(),
    }
}

fn summary_text(lb: &ArenaLeaderboard) -> String {
    let mut parts = vec![format!("{} voted", format_number(lb.total_voted_sessions))];
    if !lb.standings.is_empty() {
        let model_noun = if lb.standings.len() == 1 {
            "model"
        } else {
            "models"
        };
        parts.push(format!(
            "{} {model_noun}",
            format_number(lb.standings.len() as u64)
        ));
    }
    if lb.unvoted_sessions > 0 {
        parts.push(format!("{} unvoted", format_number(lb.unvoted_sessions)));
    }
    if lb.skipped_sessions > 0 {
        parts.push(format!("{} skipped", format_number(lb.skipped_sessions)));
    }
    parts.join(" · ")
}

impl ShaleRootView {
    fn toggle_arena_leaderboard(&mut self, cx: &mut Context<Self>) {
        let leaderboard = &mut self.state.arena_leaderboard;
        leaderboard.open = !leaderboard.open;
        if leaderboard.open {
            self.state.arena_history.open = false;
            self.state.arena_history.confirm_delete = None;
            self.state.arena_leaderboard.load_failed = false;
            self.emit_command(AppCommand::LoadArenaLeaderboard);
        }
        cx.notify();
    }

    pub(crate) fn render_arena_leaderboard_toggle(
        &self,
        compact: bool,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        Button::new("arena-leaderboard-toggle")
            .outline()
            .xsmall()
            .selected(self.state.arena_leaderboard.open)
            .label(if compact { "Ranks" } else { "Leaderboard" })
            .accessibility_label("Arena leaderboard")
            .on_click(cx.listener(|this, _, _, cx| {
                this.toggle_arena_leaderboard(cx);
            }))
    }

    /// Renders the cross-session Arena leaderboard that replaces the comparison columns while open.
    pub(crate) fn render_arena_leaderboard(
        &self,
        p: ShalePalette,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let mono = cx.theme().mono_font_family.clone();
        let lb_state = &self.state.arena_leaderboard;
        let panel = v_flex()
            .id("arena-leaderboard")
            .test_support()
            .role(AccessRole::Region)
            .aria_label("Arena leaderboard")
            .size_full()
            .min_h_0()
            .min_w_0()
            .rounded(px(8.))
            .border_1()
            .border_color(p.border)
            .bg(p.background)
            .overflow_hidden();

        let status_view = |id: &'static str, text: String, subtitle: Option<String>| {
            v_flex()
                .id(id)
                .test_support()
                .a11y_static_text(text.clone())
                .flex_1()
                .px(px(16.))
                .gap(px(6.))
                .items_center()
                .justify_center()
                .child(
                    div()
                        .text_size(px(13.))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(p.foreground)
                        .child(text),
                )
                .when_some(subtitle, |this, sub| {
                    this.child(
                        div()
                            .id("arena-leaderboard-empty-subtitle")
                            .a11y_static_text(sub.clone())
                            .text_size(px(11.5))
                            .text_color(p.muted_foreground)
                            .child(sub),
                    )
                })
        };

        let lb = match &lb_state.data {
            None if lb_state.load_failed => {
                return panel
                    .child(
                        v_flex()
                            .flex_1()
                            .gap(px(10.))
                            .items_center()
                            .justify_center()
                            .child(
                                div()
                                    .id("arena-leaderboard-message")
                                    .test_support()
                                    .a11y_static_text("Leaderboard could not be loaded.")
                                    .text_size(px(12.5))
                                    .text_color(p.muted_foreground)
                                    .child("Leaderboard could not be loaded."),
                            )
                            .child(
                                Button::new("arena-leaderboard-retry")
                                    .outline()
                                    .xsmall()
                                    .label("Retry")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.state.arena_leaderboard.load_failed = false;
                                        this.emit_command(AppCommand::LoadArenaLeaderboard);
                                        cx.notify();
                                    })),
                            ),
                    )
                    .into_any_element();
            }
            None => {
                return panel
                    .child(status_view(
                        "arena-leaderboard-message",
                        "Loading leaderboard…".to_owned(),
                        None,
                    ))
                    .into_any_element();
            }
            Some(lb) if lb.standings.is_empty() => {
                let subtitle = if lb.unvoted_sessions > 0 || lb.skipped_sessions > 0 {
                    format!(
                        "Pick a winner in an Arena comparison to rank models here ({}).",
                        summary_text(lb)
                    )
                } else {
                    "Pick a winner in an Arena comparison to rank models here.".to_owned()
                };
                return panel
                    .child(status_view(
                        "arena-leaderboard-message",
                        "No voted Arena matchups yet.".to_owned(),
                        Some(subtitle),
                    ))
                    .into_any_element();
            }
            Some(lb) => lb,
        };

        let summary = summary_text(lb);
        let header = h_flex()
            .id("arena-leaderboard-header")
            .flex_shrink_0()
            .flex_wrap()
            .gap(px(8.))
            .px(px(14.))
            .py(px(10.))
            .border_b_1()
            .border_color(p.border_subtle)
            .bg(p.surface)
            .items_center()
            .justify_between()
            .child(
                div()
                    .id("arena-leaderboard-title")
                    .a11y_static_text("Model Leaderboard")
                    .text_size(px(13.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(p.foreground)
                    .whitespace_nowrap()
                    .child("Model Leaderboard"),
            )
            .child(
                div()
                    .id("arena-leaderboard-summary")
                    .test_support()
                    .a11y_static_text(summary.clone())
                    .text_size(px(11.5))
                    .font_family(mono.clone())
                    .font_features(tabular_mono_features())
                    .text_color(p.muted_foreground)
                    .whitespace_nowrap()
                    .child(summary),
            );

        let mut standings_table = v_flex().w_full().min_w(px(690.)).child(
            h_flex()
                .h(px(32.))
                .px(px(12.))
                .bg(p.muted)
                .border_b_1()
                .border_color(p.border)
                .items_center()
                .text_size(px(10.5))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(p.tertiary)
                .child(
                    div()
                        .w(px(COL_RANK_W))
                        .text_right()
                        .pr(px(8.))
                        .whitespace_nowrap()
                        .child("#"),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w(px(180.))
                        .whitespace_nowrap()
                        .child("MODEL"),
                )
                .child(
                    div()
                        .w(px(COL_ELO_W))
                        .text_right()
                        .whitespace_nowrap()
                        .child("ELO"),
                )
                .child(
                    div()
                        .w(px(COL_RECORD_W))
                        .text_right()
                        .whitespace_nowrap()
                        .child("W–L"),
                )
                .child(
                    div()
                        .w(px(COL_MATCHES_W))
                        .text_right()
                        .whitespace_nowrap()
                        .child("MATCHES"),
                )
                .child(
                    div()
                        .w(px(COL_WIN_W))
                        .pl(px(10.))
                        .whitespace_nowrap()
                        .child("WIN %"),
                )
                .child(
                    div()
                        .w(px(COL_TTFT_W))
                        .text_right()
                        .whitespace_nowrap()
                        .child("AVG TTFT"),
                )
                .child(
                    div()
                        .w(px(COL_COST_W))
                        .text_right()
                        .whitespace_nowrap()
                        .child("AVG COST"),
                ),
        );

        for (ix, entry) in lb.standings.iter().enumerate() {
            standings_table = standings_table.child(render_standing_row(ix, entry, &mono, p, cx));
        }

        let standings_card = v_flex()
            .id("arena-leaderboard-standings")
            .test_support()
            .role(AccessRole::List)
            .aria_label("Arena model standings")
            .w_full()
            .min_w_0()
            .rounded(px(6.))
            .border_1()
            .border_color(p.border)
            .overflow_hidden()
            .child(
                div()
                    .id("arena-leaderboard-standings-scroll")
                    .w_full()
                    .overflow_x_scroll()
                    .restrict_scroll_to_axis()
                    .child(standings_table),
            );

        let h2h_section = (!lb.head_to_head.is_empty()).then(|| {
            let mut h2h_table = v_flex().w_full().min_w(px(520.)).child(
                h_flex()
                    .h(px(30.))
                    .px(px(12.))
                    .bg(p.muted)
                    .border_b_1()
                    .border_color(p.border)
                    .items_center()
                    .text_size(px(10.5))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(p.tertiary)
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(160.))
                            .whitespace_nowrap()
                            .child("MODEL A"),
                    )
                    .child(
                        div()
                            .w(px(80.))
                            .text_center()
                            .whitespace_nowrap()
                            .child("SCORE"),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(160.))
                            .text_right()
                            .whitespace_nowrap()
                            .child("MODEL B"),
                    )
                    .child(
                        div()
                            .w(px(72.))
                            .text_right()
                            .whitespace_nowrap()
                            .child("MATCHES"),
                    ),
            );
            for (ix, pair) in lb.head_to_head.iter().enumerate() {
                h2h_table = h2h_table.child(render_h2h_row(ix, pair, &mono, p, cx));
            }
            v_flex()
                .id("arena-leaderboard-h2h")
                .test_support()
                .role(AccessRole::List)
                .aria_label("Head-to-head matchups")
                .w_full()
                .min_w_0()
                .gap(px(8.))
                .child(
                    div()
                        .id("arena-leaderboard-h2h-title")
                        .a11y_static_text("Head-to-Head")
                        .text_size(px(12.))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(p.foreground)
                        .child("Head-to-Head"),
                )
                .child(
                    v_flex()
                        .w_full()
                        .min_w_0()
                        .rounded(px(6.))
                        .border_1()
                        .border_color(p.border)
                        .overflow_hidden()
                        .child(
                            div()
                                .id("arena-leaderboard-h2h-scroll")
                                .w_full()
                                .overflow_x_scroll()
                                .restrict_scroll_to_axis()
                                .child(h2h_table),
                        ),
                )
        });

        let body = v_flex()
            .id("arena-leaderboard-scroll")
            .flex_1()
            .min_h_0()
            .min_w_0()
            .overflow_y_scroll()
            .p(px(12.))
            .gap(px(14.))
            .child(standings_card)
            .children(h2h_section);

        panel.child(header).child(body).into_any_element()
    }
}

fn render_standing_row(
    ix: usize,
    entry: &ArenaModelStanding,
    mono: &SharedString,
    p: ShalePalette,
    cx: &App,
) -> AnyElement {
    let rank = ix + 1;
    let model_label = short_model_label(&entry.model_id);
    let provider_label = entry.provider_kind.display_name();
    let elo_text = format!("{:.0}", entry.elo);
    let record_text = format!(
        "{}–{}",
        format_number(entry.wins),
        format_number(entry.losses)
    );
    let matches_text = format_number(entry.matchups);
    let win_pct = (entry.win_rate * 100.0).clamp(0.0, 100.0);
    let win_pct_text = format!("{win_pct:.0}%");
    let bar_ratio = (entry.win_rate as f32).clamp(0.0, 1.0);
    let ttft_text = format_avg_ttft(entry.avg_ttft_ms);
    let cost_text = format_avg_cost(entry.avg_cost_usd);
    let dot_color = provider_dot_color(entry.provider_kind, p.is_dark);

    let aria_label = format!(
        "Rank {rank}: {model_label} ({provider_label}), Elo {elo_text}, {record_text} win-loss, \
         {matches_text} matches, {win_pct:.1}% win rate, avg TTFT {ttft_text}, avg cost {cost_text}"
    );

    h_flex()
        .id(SharedString::from(format!("arena-leaderboard-row-{ix}")))
        .test_support()
        .role(AccessRole::ListItem)
        .aria_label(aria_label)
        .h(px(STANDING_ROW_HEIGHT_PX))
        .px(px(12.))
        .border_t_1()
        .border_color(p.border_subtle)
        .items_center()
        .text_size(px(12.))
        .child(
            div()
                .w(px(COL_RANK_W))
                .pr(px(8.))
                .text_right()
                .font_family(mono.clone())
                .font_features(tabular_mono_features())
                .text_color(if rank == 1 {
                    p.primary
                } else {
                    p.muted_foreground
                })
                .font_weight(if rank == 1 {
                    FontWeight::SEMIBOLD
                } else {
                    FontWeight::NORMAL
                })
                .whitespace_nowrap()
                .child(format!("{rank}")),
        )
        .child(
            h_flex()
                .flex_1()
                .min_w(px(180.))
                .gap(px(8.))
                .items_center()
                .child(provider_dot(entry.provider_kind, cx))
                .child(
                    v_flex()
                        .flex_1()
                        .min_w_0()
                        .child(
                            div()
                                .truncate()
                                .text_size(px(12.))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(p.foreground)
                                .child(model_label),
                        )
                        .child(
                            div()
                                .truncate()
                                .text_size(px(10.5))
                                .text_color(p.tertiary)
                                .child(provider_label),
                        ),
                ),
        )
        .child(
            div()
                .w(px(COL_ELO_W))
                .text_right()
                .font_family(mono.clone())
                .font_features(tabular_mono_features())
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(p.foreground)
                .whitespace_nowrap()
                .child(elo_text),
        )
        .child(
            div()
                .w(px(COL_RECORD_W))
                .text_right()
                .font_family(mono.clone())
                .font_features(tabular_mono_features())
                .text_color(p.muted_foreground)
                .whitespace_nowrap()
                .child(record_text),
        )
        .child(
            div()
                .w(px(COL_MATCHES_W))
                .text_right()
                .font_family(mono.clone())
                .font_features(tabular_mono_features())
                .text_color(p.muted_foreground)
                .whitespace_nowrap()
                .child(matches_text),
        )
        .child(
            h_flex()
                .w(px(COL_WIN_W))
                .pl(px(10.))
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
                                .w(relative(bar_ratio.max(0.02)))
                                .rounded_full()
                                .bg(dot_color.opacity(0.85)),
                        ),
                )
                .child(
                    div()
                        .w(px(34.))
                        .text_right()
                        .font_family(mono.clone())
                        .font_features(tabular_mono_features())
                        .text_size(px(11.5))
                        .text_color(p.foreground)
                        .whitespace_nowrap()
                        .child(win_pct_text),
                ),
        )
        .child(
            div()
                .w(px(COL_TTFT_W))
                .text_right()
                .font_family(mono.clone())
                .font_features(tabular_mono_features())
                .text_color(p.muted_foreground)
                .whitespace_nowrap()
                .child(ttft_text),
        )
        .child(
            div()
                .w(px(COL_COST_W))
                .text_right()
                .font_family(mono.clone())
                .font_features(tabular_mono_features())
                .text_color(p.muted_foreground)
                .whitespace_nowrap()
                .child(cost_text),
        )
        .into_any_element()
}

fn render_h2h_row(
    ix: usize,
    pair: &ArenaHeadToHead,
    mono: &SharedString,
    p: ShalePalette,
    cx: &App,
) -> AnyElement {
    let label_a = short_model_label(&pair.model_a);
    let label_b = short_model_label(&pair.model_b);
    let score = format!(
        "{} – {}",
        format_number(pair.wins_a),
        format_number(pair.wins_b)
    );
    let total = format_number(pair.total());
    let aria_label = format!(
        "{label_a} ({}) vs {label_b} ({}): {} wins to {} wins, {total} matches",
        pair.provider_a.display_name(),
        pair.provider_b.display_name(),
        pair.wins_a,
        pair.wins_b
    );

    h_flex()
        .id(SharedString::from(format!(
            "arena-leaderboard-h2h-row-{ix}"
        )))
        .test_support()
        .role(AccessRole::ListItem)
        .aria_label(aria_label)
        .h(px(H2H_ROW_HEIGHT_PX))
        .px(px(12.))
        .border_t_1()
        .border_color(p.border_subtle)
        .items_center()
        .text_size(px(12.))
        .child(
            h_flex()
                .flex_1()
                .min_w(px(160.))
                .gap(px(6.))
                .items_center()
                .child(provider_dot(pair.provider_a, cx))
                .child(
                    div()
                        .min_w_0()
                        .truncate()
                        .font_weight(if pair.wins_a > pair.wins_b {
                            FontWeight::SEMIBOLD
                        } else {
                            FontWeight::NORMAL
                        })
                        .text_color(p.foreground)
                        .child(label_a),
                ),
        )
        .child(
            div()
                .w(px(80.))
                .text_center()
                .font_family(mono.clone())
                .font_features(tabular_mono_features())
                .font_weight(FontWeight::MEDIUM)
                .text_color(p.foreground)
                .whitespace_nowrap()
                .child(score),
        )
        .child(
            h_flex()
                .flex_1()
                .min_w(px(160.))
                .gap(px(6.))
                .justify_end()
                .items_center()
                .child(
                    div()
                        .min_w_0()
                        .truncate()
                        .text_right()
                        .font_weight(if pair.wins_b > pair.wins_a {
                            FontWeight::SEMIBOLD
                        } else {
                            FontWeight::NORMAL
                        })
                        .text_color(p.foreground)
                        .child(label_b),
                )
                .child(provider_dot(pair.provider_b, cx)),
        )
        .child(
            div()
                .w(px(72.))
                .text_right()
                .font_family(mono.clone())
                .font_features(tabular_mono_features())
                .text_color(p.muted_foreground)
                .whitespace_nowrap()
                .child(total),
        )
        .into_any_element()
}
