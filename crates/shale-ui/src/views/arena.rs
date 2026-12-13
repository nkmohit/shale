//! Side-by-side multi-model Arena comparison view (up to 4 hairline-separated columns).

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
    ClipboardItem, Context, FontWeight, InteractiveElement as _, IntoElement, ParentElement as _,
    SharedString, Styled as _, Window, div, prelude::*, px,
};
use shale_core::{
    AppCommand, ArenaColumn, MAX_ARENA_COLUMNS, MessageStatus, ModelParams, NotificationLevel,
    ProviderKind,
};

use crate::state::AppMode;
use crate::theme::{ShalePalette, format_number, format_usd, provider_dot};
use crate::views::ShaleRootView;
use crate::views::thread::{build_markdown_style, code_block_copy_actions};

impl ShaleRootView {
    pub(crate) fn render_arena(
        &self,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let p = ShalePalette::from_app(cx);
        let mono = cx.theme().mono_font_family.clone();
        let sync_scroll = self.state.arena_sync_scroll;
        let session = self.state.arena_session.clone();
        let col_count = session.as_ref().map_or(0, |s| s.columns.len());
        let winner_summary = session.as_ref().and_then(|s| {
            let idx = s.winner?;
            let col = s.columns.get(idx)?;
            Some((
                s.prompt.clone(),
                col.provider_kind,
                col.model_id.clone(),
                col.content.clone(),
            ))
        });

        // Top arena toolbar (42px)
        let prompt_echo = session
            .as_ref()
            .map(|s| s.prompt.clone())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "Compare up to 4 models side-by-side on the same prompt".into());

        let top_bar = h_flex()
            .h(px(42.))
            .px(px(16.))
            .border_b_1()
            .border_color(p.border)
            .bg(p.surface)
            .items_center()
            .justify_between()
            .gap(px(12.))
            .flex_shrink_0()
            .child(
                h_flex()
                    .gap(px(10.))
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
                            .child(format!("{} models", col_count.max(4))),
                    ),
            )
            .child(
                h_flex()
                    .gap(px(6.))
                    .items_center()
                    .flex_shrink_0()
                    .when_some(
                        winner_summary,
                        |this, (prompt, provider, model_id, content)| {
                            let copy_content = content.clone();
                            let copy_model = model_id.clone();
                            this.child(
                                Button::new("arena-copy-winner")
                                    .outline()
                                    .xsmall()
                                    .icon(IconName::Copy)
                                    .label("Copy winner")
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        cx.write_to_clipboard(ClipboardItem::new_string(
                                            copy_content.clone(),
                                        ));
                                        this.state.push_notification(
                                            NotificationLevel::Success,
                                            "Copied winner",
                                            format!("Copied {copy_model} response"),
                                        );
                                        cx.notify();
                                    })),
                            )
                            .child(
                                Button::new("arena-continue-winner")
                                    .outline()
                                    .xsmall()
                                    .icon(IconName::ExternalLink)
                                    .label("Continue in chat")
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.emit_command(AppCommand::PromoteQuickAsk {
                                            prompt: prompt.clone(),
                                            response: content.clone(),
                                            provider,
                                            model_id: model_id.clone(),
                                        });
                                        this.set_mode(AppMode::Chat, window, cx);
                                    })),
                            )
                        },
                    )
                    .child(
                        Button::new("arena-sync-scroll")
                            .ghost()
                            .xsmall()
                            .selected(sync_scroll)
                            .label(if sync_scroll {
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
                            .label("Add model")
                            .disabled(col_count >= MAX_ARENA_COLUMNS)
                            .on_click(cx.listener(|this, _, _, cx| {
                                if let Some(sess) = &mut this.state.arena_session
                                    && sess.columns.len() < MAX_ARENA_COLUMNS
                                {
                                    sess.columns.push(ArenaColumn::new(
                                        ProviderKind::OpenAi,
                                        "o4-mini",
                                        ModelParams::default(),
                                    ));
                                    cx.notify();
                                }
                            })),
                    ),
            );

        // Determine fastest TTFT and cheapest cost across columns for green highlights
        let min_ttft = session.as_ref().and_then(|s| {
            s.columns
                .iter()
                .filter_map(|c| c.latency.map(|l| l.ttft_ms))
                .min()
        });
        let min_cost = session.as_ref().and_then(|s| {
            s.columns
                .iter()
                .filter_map(|c| c.cost_usd)
                .min_by(|a, b| a.total_cmp(b))
        });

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
            let md_style = build_markdown_style(p);

            for (idx, col) in sess.columns.iter().enumerate() {
                let is_winner = winner == Some(idx);
                let is_streaming = matches!(
                    col.status,
                    MessageStatus::Pending | MessageStatus::Streaming
                );
                let is_fastest_ttft =
                    min_ttft.is_some() && col.latency.map(|l| l.ttft_ms) == min_ttft;
                let is_cheapest = min_cost.is_some()
                    && col
                        .cost_usd
                        .is_some_and(|c| min_cost.is_some_and(|m| (c - m).abs() < 1e-9));

                let status_badge = match &col.status {
                    MessageStatus::Streaming | MessageStatus::Pending => h_flex()
                        .gap(px(4.))
                        .items_center()
                        .child(
                            Icon::new(IconName::LoaderCircle)
                                .xsmall()
                                .text_color(p.primary),
                        )
                        .child(
                            div()
                                .text_size(px(11.))
                                .font_family(mono.clone())
                                .text_color(p.primary)
                                .child(
                                    col.latency
                                        .map(|l| format!("{:.0} tok/s", l.tokens_per_sec))
                                        .unwrap_or_else(|| "streaming".into()),
                                ),
                        )
                        .into_any_element(),
                    MessageStatus::Complete => Icon::new(IconName::CircleCheck)
                        .xsmall()
                        .text_color(p.success)
                        .into_any_element(),
                    MessageStatus::Error(_) => Icon::new(IconName::CircleAlert)
                        .xsmall()
                        .text_color(p.danger)
                        .into_any_element(),
                    MessageStatus::Cancelled => div()
                        .text_size(px(11.))
                        .text_color(p.tertiary)
                        .child("stopped")
                        .into_any_element(),
                };

                let md_id: SharedString = format!("arena-col-{}-{idx}", sess_id.as_uuid()).into();
                let col_model_id = col.model_id.clone();
                let col_provider = col.provider_kind;
                let col_content = col.content.clone();
                let prompt_for_chat = sess.prompt.clone();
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
                    .map(|l| format!("{:.0} tok/s", l.tokens_per_sec))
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
                        // Column header (40px) with interactive model-picker cycling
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
                            .child(
                                h_flex()
                                    .id(SharedString::from(format!("arena-col-model-{idx}")))
                                    .test_support()
                                    .aria_label(format!("Cycle model for column {}", idx + 1))
                                    .cursor_pointer()
                                    .h(px(26.))
                                    .px(px(6.))
                                    .rounded(px(5.))
                                    .hover(|s| s.bg(p.sidebar_hover))
                                    .gap(px(6.))
                                    .items_center()
                                    .min_w_0()
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.state.cycle_arena_column_model(idx);
                                        cx.notify();
                                    }))
                                    .child(provider_dot(col.provider_kind, cx))
                                    .child(
                                        div()
                                            .text_size(px(12.5))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(p.foreground)
                                            .truncate()
                                            .child(col.model_id.clone()),
                                    )
                                    .child(
                                        Icon::new(IconName::ChevronDown)
                                            .xsmall()
                                            .text_color(p.tertiary),
                                    ),
                            )
                            .child(
                                h_flex()
                                    .gap(px(6.))
                                    .items_center()
                                    .flex_shrink_0()
                                    .when(is_winner, |this| {
                                        this.child(
                                            Icon::new(IconName::StarFill)
                                                .xsmall()
                                                .text_color(p.primary),
                                        )
                                    })
                                    .child(status_badge),
                            ),
                    )
                    .child(
                        // Scrollable Markdown body backed by tracked ScrollHandle for proportional sync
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
                                    .py(px(12.))
                                    .overflow_y_scroll()
                                    .track_scroll(&scroll_handle)
                                    .on_scroll(cx.listener(move |this, _, _, cx| {
                                        this.sync_arena_scroll_from(idx);
                                        cx.notify();
                                    }))
                                    .child(
                                        TextView::markdown(md_id, col.content.clone())
                                            .style(md_style.clone())
                                            .selectable(true)
                                            .stream_fade(is_streaming)
                                            .code_block_actions(code_block_copy_actions),
                                    ),
                            )
                            .vertical_scrollbar(&scroll_handle),
                    )
                    .child(
                        // Telemetry strip (32px)
                        h_flex()
                            .h(px(32.))
                            .px(px(12.))
                            .border_t_1()
                            .border_color(p.border_subtle)
                            .bg(p.surface)
                            .items_center()
                            .gap(px(6.))
                            .flex_shrink_0()
                            .text_size(px(10.5))
                            .font_family(mono.clone())
                            .child(
                                div()
                                    .text_color(if is_fastest_ttft {
                                        p.success
                                    } else {
                                        p.muted_foreground
                                    })
                                    .child(format!("TTFT {ttft_str}")),
                            )
                            .child(div().text_color(p.border).child("·"))
                            .child(div().text_color(p.muted_foreground).child(tps_str))
                            .child(div().text_color(p.border).child("·"))
                            .child(div().text_color(p.muted_foreground).child(tok_str))
                            .child(div().text_color(p.border).child("·"))
                            .child(
                                div()
                                    .text_color(if is_cheapest {
                                        p.success
                                    } else {
                                        p.muted_foreground
                                    })
                                    .child(cost_str),
                            ),
                    )
                    .child(
                        // Column actions footer (40px)
                        h_flex()
                            .h(px(40.))
                            .px(px(10.))
                            .border_t_1()
                            .border_color(p.border_subtle)
                            .bg(p.surface)
                            .items_center()
                            .justify_between()
                            .gap(px(6.))
                            .flex_shrink_0()
                            .child(
                                Button::new(SharedString::from(format!("arena-pick-winner-{idx}")))
                                    .outline()
                                    .xsmall()
                                    .selected(is_winner)
                                    .icon(if is_winner {
                                        IconName::StarFill
                                    } else {
                                        IconName::Star
                                    })
                                    .label(if is_winner { "Winner" } else { "Pick winner" })
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        if let Some(s) = &mut this.state.arena_session {
                                            let _ = s.pick_winner(idx);
                                        }
                                        this.emit_command(AppCommand::PickArenaWinner {
                                            session_id: sess_id,
                                            column_index: idx,
                                        });
                                        cx.notify();
                                    })),
                            )
                            .child(
                                Button::new(SharedString::from(format!(
                                    "arena-continue-chat-{idx}"
                                )))
                                .ghost()
                                .xsmall()
                                .label("Continue →")
                                .on_click(cx.listener(
                                    move |this, _, window, cx| {
                                        this.emit_command(AppCommand::PromoteQuickAsk {
                                            prompt: prompt_for_chat.clone(),
                                            response: col_content.clone(),
                                            provider: col_provider,
                                            model_id: col_model_id.clone(),
                                        });
                                        this.set_mode(AppMode::Chat, window, cx);
                                    },
                                )),
                            ),
                    );

                cols_row = cols_row.child(col_el);
            }
        } else {
            for idx in 0..4 {
                cols_row = cols_row.child(
                    v_flex()
                        .flex_1()
                        .h_full()
                        .items_center()
                        .justify_center()
                        .gap(px(8.))
                        .when(idx > 0, |this| this.border_l_1().border_color(p.border))
                        .child(
                            Icon::new(IconName::Bot)
                                .small()
                                .text_color(p.muted_foreground),
                        )
                        .child(
                            div()
                                .text_size(px(12.5))
                                .text_color(p.muted_foreground)
                                .child(format!("Slot {} · Choose a model", idx + 1)),
                        ),
                );
            }
        }

        // Shared Arena bottom composer
        let run_label = format!("Run ×{}", col_count.max(4));
        let arena_composer = div().px(px(16.)).pb(px(12.)).flex_shrink_0().child(
            h_flex()
                .w_full()
                .max_w(px(860.))
                .mx_auto()
                .px(px(12.))
                .py(px(8.))
                .gap(px(10.))
                .rounded(px(10.))
                .bg(p.popover)
                .border_1()
                .border_color(p.input_border)
                .items_end()
                .child(
                    div().flex_1().min_w_0().child(
                        Textarea::new(&self.arena_composer_input)
                            .appearance(false)
                            .aria_label("Arena prompt"),
                    ),
                )
                .child(
                    Button::new("arena-run-btn")
                        .primary()
                        .small()
                        .icon(IconName::Play)
                        .label(run_label)
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.submit_arena(window, cx);
                        })),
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
