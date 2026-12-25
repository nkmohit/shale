//! Per-column Arena parameters: the header summary row and the override editor.

use crate::views::a11y::AccessRole;
use gpui_kit::TestSupportExt as _;
use gpui_kit::base::A11yDisabledExt as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Input, InputState, Textarea, TextareaState};
use gpui_kit::component::{Icon, IconName, Selectable as _, Sizable as _, h_flex, v_flex};
use gpui_kit::{
    AnyElement, AppContext as _, Context, Entity, FontWeight, InteractiveElement as _, IntoElement,
    ParentElement as _, SharedString, StatefulInteractiveElement as _, Styled as _, Window, div,
    prelude::FluentBuilder as _, px,
};
use shale_core::{ArenaTarget, ModelParams, NotificationLevel, ReasoningEffort};

use crate::state::describe_model_params;
use crate::theme::{ShaleFocusRingExt as _, ShalePalette};
use crate::views::{ShaleRootView, keyed_focus_handle};

/// Inputs backing the single Arena parameter editor. The column being edited is
/// `ShaleUiState::arena_param_editor`.
pub(crate) struct ArenaParamForm {
    pub(crate) temperature: Entity<InputState>,
    pub(crate) top_p: Entity<InputState>,
    pub(crate) max_tokens: Entity<InputState>,
    pub(crate) system_prompt: Entity<TextareaState>,
    pub(crate) reasoning_effort: Option<ReasoningEffort>,
    /// Parameters shown when the editor was opened. Applying without changes must not turn
    /// an inheriting column into an override.
    initial: ModelParams,
}

impl ArenaParamForm {
    pub(crate) fn new(window: &mut Window, cx: &mut Context<ShaleRootView>) -> Self {
        Self {
            temperature: cx.new(|cx| InputState::new(window, cx).placeholder("0.0–2.0")),
            top_p: cx.new(|cx| InputState::new(window, cx).placeholder("0.0–1.0")),
            max_tokens: cx.new(|cx| InputState::new(window, cx).placeholder("Default")),
            system_prompt: cx.new(|cx| {
                TextareaState::new(window, cx)
                    .placeholder("No system prompt")
                    .auto_grow(2, 6)
                    .soft_wrap(true)
            }),
            reasoning_effort: None,
            initial: ModelParams::default(),
        }
    }

    fn load(&mut self, params: ModelParams, window: &mut Window, cx: &mut Context<ShaleRootView>) {
        self.temperature.update(cx, |s, cx| {
            s.set_value(decimal_text(params.temperature), window, cx)
        });
        self.top_p.update(cx, |s, cx| {
            s.set_value(decimal_text(params.top_p), window, cx)
        });
        self.max_tokens.update(cx, |s, cx| {
            let text = params.max_tokens.map(|v| v.to_string()).unwrap_or_default();
            s.set_value(text, window, cx)
        });
        self.system_prompt.update(cx, |s, cx| {
            s.set_value(params.system_prompt.clone().unwrap_or_default(), window, cx)
        });
        self.reasoning_effort = params.reasoning_effort;
        self.initial = params;
    }

    /// Reads the form, or returns the title and body of the warning to show.
    fn read(
        &self,
        cx: &Context<ShaleRootView>,
    ) -> Result<ModelParams, (&'static str, &'static str)> {
        let temperature = parse_decimal(
            &self.temperature.read(cx).value(),
            self.initial.temperature,
            2.0,
        )
        .ok_or((
            "Invalid temperature",
            "Temperature must be a number between 0.0 and 2.0 (or leave blank).",
        ))?;
        let top_p =
            parse_decimal(&self.top_p.read(cx).value(), self.initial.top_p, 1.0).ok_or((
                "Invalid top-p",
                "Top-p must be a number between 0.0 and 1.0 (or leave blank).",
            ))?;
        let max_tokens_text = self.max_tokens.read(cx).value();
        let max_tokens = match max_tokens_text.trim() {
            "" => None,
            text => Some(text.parse::<u32>().ok().filter(|v| *v > 0).ok_or((
                "Invalid max tokens",
                "Max tokens must be a positive integer (or leave blank).",
            ))?),
        };
        let system_prompt = self.system_prompt.read(cx).value().to_string();
        Ok(ModelParams {
            temperature,
            top_p,
            max_tokens,
            reasoning_effort: self.reasoning_effort,
            system_prompt: (!system_prompt.trim().is_empty()).then_some(system_prompt),
            tools_enabled: self.initial.tools_enabled,
            local_only: self.initial.local_only,
        })
    }
}

fn decimal_text(value: Option<f32>) -> String {
    value.map(|v| format!("{v:.2}")).unwrap_or_default()
}

/// Parses an optional decimal in `0.0..=max`, returning `None` when it is invalid.
///
/// The form shows two decimals, so text that still matches `initial` keeps its full precision.
fn parse_decimal(text: &str, initial: Option<f32>, max: f32) -> Option<Option<f32>> {
    let text = text.trim();
    if text == decimal_text(initial) {
        return Some(initial);
    }
    if text.is_empty() {
        return Some(None);
    }
    text.parse::<f32>()
        .ok()
        .filter(|v| (0.0..=max).contains(v))
        .map(Some)
}

impl ShaleRootView {
    /// Opens the parameter editor for column `idx`, or closes it when it is already open.
    fn toggle_arena_param_editor(
        &mut self,
        idx: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.state.is_arena_streaming() {
            return;
        }
        if self.state.arena_param_editor == Some(idx) {
            self.state.arena_param_editor = None;
        } else {
            // Moving to another column keeps the edits made to the current one.
            if !self.apply_arena_param_editor(cx) {
                return;
            }
            if let Some(target) = self.state.resolved_arena_targets().into_iter().nth(idx) {
                let mut form = self
                    .arena_param_form
                    .take()
                    .unwrap_or_else(|| ArenaParamForm::new(window, cx));
                form.load(target.params, window, cx);
                self.arena_param_form = Some(form);
                self.state.arena_param_editor = Some(idx);
            }
        }
        cx.notify();
    }

    /// Saves the open parameter editor as a column override and closes it.
    ///
    /// Returns `false`, leaving the editor open, when a field is invalid. With no editor open
    /// there is nothing to save and this returns `true`.
    pub(crate) fn apply_arena_param_editor(&mut self, cx: &mut Context<Self>) -> bool {
        let (Some(idx), Some(form)) = (self.state.arena_param_editor, &self.arena_param_form)
        else {
            return true;
        };
        match form.read(cx) {
            Ok(params) => {
                // A retried column can stream while the editor is open.
                if params != form.initial && !self.state.set_arena_param_override(idx, Some(params))
                {
                    self.state.push_notification(
                        NotificationLevel::Info,
                        "Parameters Not Saved",
                        "Wait for the running column to finish, or stop it first.",
                    );
                    cx.notify();
                    return false;
                }
                self.state.arena_param_editor = None;
                cx.notify();
                true
            }
            Err((title, body)) => {
                self.state
                    .push_notification(NotificationLevel::Warning, title, body);
                cx.notify();
                false
            }
        }
    }

    /// Returns the Arena parameter editor's system prompt input.
    #[must_use]
    #[expect(clippy::expect_used, reason = "the message says what creates it")]
    pub fn arena_param_system_prompt_input(&self) -> &Entity<TextareaState> {
        &self
            .arena_param_form
            .as_ref()
            .expect("the form is created when the Arena parameter editor is opened")
            .system_prompt
    }

    /// Returns the Arena parameter editor's temperature input.
    #[must_use]
    #[expect(clippy::expect_used, reason = "the message says what creates it")]
    pub fn arena_param_temperature_input(&self) -> &Entity<InputState> {
        &self
            .arena_param_form
            .as_ref()
            .expect("the form is created when the Arena parameter editor is opened")
            .temperature
    }

    /// Renders the row under a column's model name that shows its parameters and opens the editor.
    ///
    /// The row describes the next run. When the visible response was produced with other
    /// parameters (`ran_with`), it says so.
    pub(crate) fn render_arena_params_row(
        &self,
        idx: usize,
        params: &ModelParams,
        ran_with: Option<&ModelParams>,
        p: ShalePalette,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let is_custom = self.state.arena_param_override(idx).is_some();
        let is_streaming = self.state.is_arena_streaming();
        let mut label = self.state.arena_params_label(idx, params);
        if ran_with.is_some_and(|used| used != params) {
            label = format!("Next run: {label}");
        }
        let focus = keyed_focus_handle(("focus-arena-col-params", idx), window, cx);
        h_flex()
            .id(SharedString::from(format!("arena-col-params-{idx}")))
            .test_support()
            .track_focus(&focus)
            .tab_index(0)
            .tab_stop(true)
            .shale_focus_ring(p)
            .role(AccessRole::Button)
            .aria_expanded(self.state.arena_param_editor == Some(idx))
            .aria_label(format!("Parameters for column {}: {label}", idx + 1))
            .h(px(26.))
            .w_full()
            .px(px(16.))
            .gap(px(5.))
            .items_center()
            .flex_shrink_0()
            .min_w_0()
            .border_b_1()
            .border_color(p.border_subtle)
            .bg(if self.state.arena_param_editor == Some(idx) {
                p.primary.opacity(0.08)
            } else {
                p.surface
            })
            .when(!is_streaming, |el| {
                el.cursor_pointer().hover(|s| s.bg(p.sidebar_hover))
            })
            .on_click(cx.listener(move |this, _, window, cx| {
                this.toggle_arena_param_editor(idx, window, cx);
            }))
            .child(
                Icon::new(IconName::Settings2)
                    .xsmall()
                    .text_color(if is_custom { p.primary } else { p.tertiary }),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_size(px(11.))
                    .text_color(if is_custom {
                        p.primary
                    } else {
                        p.muted_foreground
                    })
                    .child(label),
            )
            .a11y_disabled(is_streaming)
            .into_any_element()
    }

    /// Renders the parameter editor for the column being edited, if any.
    pub(crate) fn render_arena_param_editor(
        &self,
        targets: &[ArenaTarget],
        p: ShalePalette,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        if self.state.is_arena_blind_hidden() {
            return None;
        }
        let idx = self.state.arena_param_editor?;
        let target = targets.get(idx)?;
        let form = self.arena_param_form.as_ref()?;
        let model_label = self.state.arena_model_short_name(
            target.provider_id,
            target.provider_kind,
            &target.model_id,
        );
        let ran_with = self
            .state
            .arena_session
            .as_ref()
            .and_then(|s| s.columns.get(idx))
            .filter(|col| col.params != target.params)
            .map(|col| {
                format!(
                    "The response shown ran with: {}",
                    describe_model_params(&col.params)
                )
            });
        let field_label = |text: &'static str| {
            div()
                .text_size(px(11.5))
                .text_color(p.muted_foreground)
                .whitespace_nowrap()
                .child(text)
        };

        let mut effort_row = h_flex()
            .id("arena-param-effort")
            .role(AccessRole::RadioGroup)
            .aria_label("Reasoning effort")
            .gap(px(4.))
            .items_center()
            .child(field_label("Reasoning"));
        for (label, effort) in [
            ("Off", None),
            ("Low", Some(ReasoningEffort::Low)),
            ("Med", Some(ReasoningEffort::Medium)),
            ("High", Some(ReasoningEffort::High)),
        ] {
            effort_row = effort_row.child(
                Button::new(SharedString::from(format!("arena-param-effort-{label}")))
                    .outline()
                    .xsmall()
                    .role(AccessRole::RadioButton)
                    .toggled(form.reasoning_effort == effort)
                    .selected(form.reasoning_effort == effort)
                    .label(label)
                    .accessibility_label(format!("Reasoning effort {label}"))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if let Some(form) = &mut this.arena_param_form {
                            form.reasoning_effort = effort;
                        }
                        cx.notify();
                    })),
            );
        }

        Some(
            v_flex()
                .id("arena-param-editor")
                .test_support()
                .role(AccessRole::Group)
                .aria_label(format!("Edit parameters for column {}", idx + 1))
                .flex_shrink_0()
                .w_full()
                .px(px(14.))
                .py(px(10.))
                .gap(px(8.))
                .bg(p.surface)
                .border_b_1()
                .border_color(p.border)
                .child(
                    div()
                        .text_size(px(12.5))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(p.foreground)
                        .truncate()
                        .child(format!("Column {} · {model_label}", idx + 1)),
                )
                .children(
                    ran_with
                        .map(|text| div().text_size(px(11.5)).text_color(p.tertiary).child(text)),
                )
                .child(
                    Textarea::new(&form.system_prompt)
                        .aria_label(format!("System prompt for column {}", idx + 1)),
                )
                .child(
                    h_flex()
                        .gap(px(12.))
                        .items_center()
                        .flex_wrap()
                        .child(
                            h_flex()
                                .gap(px(6.))
                                .items_center()
                                .child(field_label("Temperature"))
                                .child(
                                    div().w(px(80.)).child(
                                        Input::new(&form.temperature)
                                            .small()
                                            .aria_label("Temperature"),
                                    ),
                                ),
                        )
                        .child(
                            h_flex()
                                .gap(px(6.))
                                .items_center()
                                .child(field_label("Top-p"))
                                .child(
                                    div()
                                        .w(px(80.))
                                        .child(Input::new(&form.top_p).small().aria_label("Top-p")),
                                ),
                        )
                        .child(
                            h_flex()
                                .gap(px(6.))
                                .items_center()
                                .child(field_label("Max tokens"))
                                .child(
                                    div().w(px(90.)).child(
                                        Input::new(&form.max_tokens)
                                            .small()
                                            .aria_label("Max tokens"),
                                    ),
                                ),
                        )
                        .child(effort_row),
                )
                .child(
                    h_flex()
                        .gap(px(6.))
                        .items_center()
                        .child(
                            Button::new("arena-param-apply")
                                .primary()
                                .xsmall()
                                .label("Apply to column")
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.apply_arena_param_editor(cx);
                                })),
                        )
                        .when(self.state.arena_param_override(idx).is_some(), |row| {
                            row.child(
                                Button::new("arena-param-reset")
                                    .outline()
                                    .xsmall()
                                    .label("Use chat preset")
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.state.set_arena_param_override(idx, None);
                                        this.state.arena_param_editor = None;
                                        cx.notify();
                                    })),
                            )
                        })
                        .child(
                            Button::new("arena-param-cancel")
                                .ghost()
                                .xsmall()
                                .label("Cancel")
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.state.arena_param_editor = None;
                                    cx.notify();
                                })),
                        ),
                )
                .into_any_element(),
        )
    }
}
