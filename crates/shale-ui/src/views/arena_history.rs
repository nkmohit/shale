//! Arena history: a list of runs. Past ones can be reopened or deleted, live ones stopped.

use crate::views::a11y::{AccessRole, AccessibleElementExt as _};
use gpui_kit::TestSupportExt as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::{
    Disableable as _, IconName, Selectable as _, Sizable as _, h_flex, v_flex,
};
use gpui_kit::{
    AnyElement, Context, FontWeight, InteractiveElement as _, IntoElement, ParentElement as _,
    SharedString, StatefulInteractiveElement as _, Styled as _, Window, div,
    prelude::FluentBuilder as _, px, uniform_list,
};
use shale_core::{AppCommand, ArenaSessionId, ArenaSessionSummary};

use crate::state::{ARENA_HISTORY_PAGE_SIZE, relative_time_short, short_model_label};
use crate::theme::ShalePalette;
use crate::views::ShaleRootView;

/// Fixed row height required by the virtualized list.
const HISTORY_ROW_HEIGHT_PX: f32 = 52.0;

impl ShaleRootView {
    fn toggle_arena_history(&mut self, cx: &mut Context<Self>) {
        let history = &mut self.state.arena_history;
        history.open = !history.open;
        history.confirm_delete = None;
        if history.open {
            self.state.arena_leaderboard.open = false;
            let history = &mut self.state.arena_history;
            history.limit = ARENA_HISTORY_PAGE_SIZE;
            history.load_failed = false;
            let limit = history.limit;
            self.emit_command(AppCommand::ListArenaSessions {
                window_id: self.state.window_id,
                limit,
            });
        }
        cx.notify();
    }

    fn load_more_arena_history(&mut self, cx: &mut Context<Self>) {
        let history = &mut self.state.arena_history;
        history.limit = history.limit.saturating_add(ARENA_HISTORY_PAGE_SIZE);
        let limit = history.limit;
        self.emit_command(AppCommand::ListArenaSessions {
            window_id: self.state.window_id,
            limit,
        });
        cx.notify();
    }

    fn request_arena_reopen(&mut self, session_id: ArenaSessionId, cx: &mut Context<Self>) {
        // Replacing a live session would leave its remaining output nowhere to go.
        if self.state.is_arena_streaming() {
            return;
        }
        self.state.arena_history.pending_reopen = Some(session_id);
        self.emit_command(AppCommand::OpenArenaSession {
            window_id: self.state.window_id,
            session_id,
        });
        cx.notify();
    }

    /// Puts a reopened run's prompt back into the composer so that it can be run again.
    ///
    /// Text the user typed is kept. Only an empty composer, or one still holding the untouched
    /// prompt of the previously reopened run, is filled.
    pub(crate) fn restore_arena_prompt(
        &mut self,
        prompt: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let input = self.ensure_arena_composer_input(window, cx);
        let current = input.read(cx).value().to_string();
        if !current.trim().is_empty() && self.arena_restored_prompt.as_ref() != Some(&current) {
            return;
        }
        input.update(cx, |s, cx| s.set_value(prompt, window, cx));
        // Read back rather than stored directly, because the input may normalize the text.
        self.arena_restored_prompt = Some(input.read(cx).value().to_string());
    }

    pub(crate) fn render_arena_history_toggle(&self, cx: &mut Context<Self>) -> impl IntoElement {
        Button::new("arena-history-toggle")
            .outline()
            .xsmall()
            .selected(self.state.arena_history.open)
            .label("History")
            .on_click(cx.listener(|this, _, _, cx| {
                this.toggle_arena_history(cx);
            }))
    }

    /// Renders the history list that replaces the comparison columns while it is open.
    pub(crate) fn render_arena_history(
        &self,
        p: ShalePalette,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let history = &self.state.arena_history;
        let panel = v_flex()
            .id("arena-history")
            .test_support()
            .role(AccessRole::List)
            .aria_label("Past Arena runs")
            .size_full()
            .rounded(px(8.))
            .border_1()
            .border_color(p.border)
            .bg(p.background)
            .overflow_hidden();
        let message = |text: &'static str| {
            div()
                .id("arena-history-message")
                .a11y_static_text(text)
                .flex_1()
                .flex()
                .items_center()
                .justify_center()
                .text_size(px(12.5))
                .text_color(p.muted_foreground)
                .child(text)
        };
        let count = match &history.sessions {
            None if history.load_failed => {
                return panel
                    .child(message("Past runs could not be loaded."))
                    .into_any_element();
            }
            None => {
                return panel
                    .child(message("Loading past runs…"))
                    .into_any_element();
            }
            // With older runs left, an empty page only means that its rows were unreadable.
            Some(sessions) if sessions.is_empty() && !history.has_more => {
                return panel
                    .child(message("No past Arena runs yet."))
                    .into_any_element();
            }
            Some(sessions) => sessions.len(),
        };
        panel
            .child(
                uniform_list(
                    "arena-history-list",
                    count,
                    cx.processor(move |this, range: std::ops::Range<usize>, _, cx| {
                        range
                            .filter_map(|ix| this.render_arena_history_row(ix, p, cx))
                            .collect::<Vec<_>>()
                    }),
                )
                .flex_1()
                .min_h_0(),
            )
            .when(history.has_more, |this| {
                this.child(
                    h_flex()
                        .flex_shrink_0()
                        .justify_center()
                        .py(px(6.))
                        .border_t_1()
                        .border_color(p.border_subtle)
                        .child(
                            Button::new("arena-history-more")
                                .ghost()
                                .xsmall()
                                .label("Load older runs")
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.load_more_arena_history(cx);
                                })),
                        ),
                )
            })
            .into_any_element()
    }

    fn render_arena_history_row(
        &self,
        ix: usize,
        p: ShalePalette,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let history = &self.state.arena_history;
        let summary: &ArenaSessionSummary = history.sessions.as_ref()?.get(ix)?;
        let session_id = summary.id;
        let confirming = history.confirm_delete == Some(session_id);
        let title: SharedString = if summary.prompt_preview.is_empty() {
            "(empty prompt)".into()
        } else {
            summary.prompt_preview.clone().into()
        };
        // The visible prompt is longer than a name that is read on every focus change should be.
        let name: String = title.chars().take(64).collect();
        let is_active = self
            .state
            .arena_session
            .as_ref()
            .is_some_and(|s| s.id == session_id);
        let redact_models = if is_active {
            self.state.is_arena_blind_hidden()
        } else {
            self.state.arena_blind_mode && summary.winner_model_id().is_none()
        };
        let models = if redact_models {
            "models hidden (blind)".to_owned()
        } else {
            summary
                .model_ids
                .iter()
                .map(|id| short_model_label(id))
                .collect::<Vec<_>>()
                .join(", ")
        };
        let outcome = if summary.is_running {
            "Running".to_owned()
        } else {
            summary.winner_model_id().map_or_else(
                || "no winner".to_owned(),
                |id| {
                    if summary.winner_blind {
                        format!("winner: {} (blind)", short_model_label(id))
                    } else {
                        format!("winner: {}", short_model_label(id))
                    }
                },
            )
        };
        let details = format!(
            "{} · {outcome} · {models}",
            relative_time_short(summary.created_at)
        );

        let actions = if summary.is_running {
            // Also for a run of another window: that window may be closed, and the run costs money.
            h_flex().flex_shrink_0().child(
                Button::new(SharedString::from(format!("arena-history-stop-{ix}")))
                    .outline()
                    .xsmall()
                    .label("Stop")
                    .accessibility_label(format!("Stop Arena run: {name}"))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.emit_command(AppCommand::StopArena { session_id });
                        cx.notify();
                    })),
            )
        } else if confirming {
            h_flex()
                .gap(px(6.))
                .items_center()
                .flex_shrink_0()
                .child(
                    div()
                        .id(("arena-history-delete-question", ix))
                        .a11y_static_text("Delete this run? Its cost stays in your totals.")
                        .text_size(px(11.5))
                        .text_color(p.danger)
                        .whitespace_nowrap()
                        .child("Delete this run? Its cost stays in your totals."),
                )
                .child(
                    Button::new(SharedString::from(format!(
                        "arena-history-confirm-delete-{ix}"
                    )))
                    .danger()
                    .xsmall()
                    .label("Delete")
                    .accessibility_label(format!("Delete Arena run: {name}"))
                    .tooltip(format!("Delete Arena run: {name}"))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.state.arena_history.confirm_delete = None;
                        this.emit_command(AppCommand::DeleteArenaSession { session_id });
                        cx.notify();
                    })),
                )
                .child(
                    Button::new(SharedString::from(format!("arena-history-keep-{ix}")))
                        .ghost()
                        .xsmall()
                        .label("Keep")
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.state.arena_history.confirm_delete = None;
                            cx.notify();
                        })),
                )
        } else {
            h_flex()
                .gap(px(6.))
                .items_center()
                .flex_shrink_0()
                .child(
                    Button::new(SharedString::from(format!("arena-history-open-{ix}")))
                        .outline()
                        .xsmall()
                        .label("Reopen")
                        .accessibility_label(format!("Reopen Arena run: {name}"))
                        .disabled(self.state.is_arena_streaming())
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.request_arena_reopen(session_id, cx);
                        })),
                )
                .child(
                    Button::new(SharedString::from(format!("arena-history-delete-{ix}")))
                        .ghost()
                        .xsmall()
                        .icon(IconName::Delete)
                        .accessibility_label(format!("Delete Arena run: {name}"))
                        .tooltip(format!("Delete Arena run: {name}"))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.state.arena_history.confirm_delete = Some(session_id);
                            cx.notify();
                        })),
                )
        };

        Some(
            h_flex()
                .id(SharedString::from(format!("arena-history-row-{ix}")))
                .test_support()
                .role(AccessRole::ListItem)
                .aria_label(format!("{name}, {details}"))
                .h(px(HISTORY_ROW_HEIGHT_PX))
                .w_full()
                .px(px(14.))
                .gap(px(10.))
                .items_center()
                .border_b_1()
                .border_color(p.border_subtle)
                .child(
                    v_flex()
                        .flex_1()
                        .min_w_0()
                        .gap(px(2.))
                        .child(
                            div()
                                .truncate()
                                .text_size(px(12.5))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(p.foreground)
                                .child(title),
                        )
                        .child(
                            div()
                                .truncate()
                                .text_size(px(11.))
                                .text_color(p.muted_foreground)
                                .child(details),
                        ),
                )
                .child(actions)
                .into_any_element(),
        )
    }
}
