//! Card for MCP elicitation: a server asking the user for input mid-call.
//!
//! The card sits above the composer rather than in the timeline, so a question
//! stays visible while its tool call waits, whichever conversation is open.
//! All server text is plain text with hidden characters made visible. Links are
//! opened only by the button that sits under the complete address.

use std::collections::BTreeMap;

use gpui_kit::TestSupportExt as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::checkbox::Checkbox;
use gpui_kit::component::input::{Input, InputState};
use gpui_kit::component::radio::Radio;
use gpui_kit::component::{ActiveTheme as _, Icon, IconName, Sizable as _, h_flex, v_flex};
use gpui_kit::{
    AnyElement, App, AppContext as _, ClickEvent, Context, Entity, FontWeight,
    InteractiveElement as _, IntoElement, ParentElement as _, SharedString,
    StatefulInteractiveElement as _, Styled as _, Window, div, px,
};
use serde_json::{Value, json};
use shale_core::{
    AppCommand, ElicitationField, ElicitationFieldKind, ElicitationId, ElicitationKind,
    ElicitationOption, ElicitationRequest, ElicitationResponse,
};

use crate::theme::ShalePalette;
use crate::views::{ShaleRootView, approval_args};

/// Unsent answers to one form.
#[derive(Default)]
pub(crate) struct ElicitationDraft {
    /// Text and number fields by name.
    inputs: BTreeMap<String, Entity<InputState>>,
    /// Switches and choices by name. Absent means not answered.
    values: BTreeMap<String, Value>,
    /// Problems found by the last submit, by field name.
    errors: BTreeMap<String, String>,
}

fn field_id(part: &str, index: usize) -> SharedString {
    SharedString::from(format!("elicitation-{part}-{index}"))
}

impl ShaleRootView {
    /// Creates drafts for new requests and drops those of finished ones.
    pub(super) fn sync_elicitation_drafts(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let requests = &self.state.elicitations;
        self.elicitation_drafts
            .retain(|id, _| requests.iter().any(|request| request.id == *id));
        for request in requests {
            if self.elicitation_drafts.contains_key(&request.id) {
                continue;
            }
            let mut draft = ElicitationDraft::default();
            if let ElicitationKind::Form { fields } = &request.kind {
                for field in fields {
                    // Only the server's own defaults are filled in. Nothing that
                    // Shale knows is offered to a server without being typed.
                    match &field.kind {
                        ElicitationFieldKind::Text { .. } | ElicitationFieldKind::Number { .. } => {
                            let default = match &field.default {
                                Some(Value::String(text)) => text.clone(),
                                Some(value) => value.to_string(),
                                None => String::new(),
                            };
                            let input = cx.new(|cx| {
                                let mut input = InputState::new(window, cx);
                                input.set_value(default, window, cx);
                                input
                            });
                            draft.inputs.insert(field.name.clone(), input);
                        }
                        _ => {
                            if let Some(default) = &field.default {
                                draft.values.insert(field.name.clone(), default.clone());
                            }
                        }
                    }
                }
            }
            self.elicitation_drafts.insert(request.id, draft);
        }
    }

    /// Request to show: one from the open conversation first, then the oldest.
    fn current_elicitation(&self) -> Option<&ElicitationRequest> {
        let active = self
            .state
            .active_tree
            .as_ref()
            .map(|tree| tree.conversation().id);
        let requests = &self.state.elicitations;
        requests
            .iter()
            .find(|request| active.is_some() && request.conversation_id == active)
            .or_else(|| requests.first())
    }

    fn respond_to_elicitation(
        &mut self,
        id: ElicitationId,
        response: ElicitationResponse,
        cx: &mut Context<Self>,
    ) {
        // Take the card away at once so that a second click cannot answer twice.
        self.state.elicitations.retain(|request| request.id != id);
        self.elicitation_drafts.remove(&id);
        self.emit_command(AppCommand::RespondToElicitation {
            elicitation_id: id,
            response,
        });
        cx.notify();
    }

    fn submit_elicitation_form(&mut self, id: ElicitationId, cx: &mut Context<Self>) {
        let Some(request) = self.state.elicitations.iter().find(|r| r.id == id) else {
            return;
        };
        let ElicitationKind::Form { fields } = &request.kind else {
            return;
        };
        let Some(draft) = self.elicitation_drafts.get_mut(&id) else {
            return;
        };
        draft.errors.clear();
        let mut content = BTreeMap::new();
        for field in fields {
            let answer = if let Some(input) = draft.inputs.get(&field.name) {
                field.parse_text(&input.read(cx).value())
            } else {
                match (draft.values.get(&field.name), &field.kind) {
                    (Some(value), _) => field.validate(value).map(|()| Some(value.clone())),
                    // A required checkbox left alone reads as "no".
                    (None, ElicitationFieldKind::Boolean) if field.required => {
                        Ok(Some(json!(false)))
                    }
                    (None, _) if field.required => Err("Choose an option.".to_owned()),
                    (None, _) => Ok(None),
                }
            };
            match answer {
                Ok(Some(value)) => {
                    content.insert(field.name.clone(), value);
                }
                Ok(None) => {}
                Err(problem) => {
                    draft.errors.insert(field.name.clone(), problem);
                }
            }
        }
        if draft.errors.is_empty() {
            self.respond_to_elicitation(id, ElicitationResponse::Accept { content }, cx);
        } else {
            cx.notify();
        }
    }

    fn set_elicitation_value(
        &mut self,
        id: ElicitationId,
        field: &str,
        value: Option<Value>,
        cx: &mut Context<Self>,
    ) {
        if let Some(draft) = self.elicitation_drafts.get_mut(&id) {
            draft.errors.remove(field);
            match value {
                Some(value) => draft.values.insert(field.to_owned(), value),
                None => draft.values.remove(field),
            };
            cx.notify();
        }
    }

    /// Renders the current request, or nothing when no server is asking.
    pub(super) fn render_elicitation_card(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let request = self.current_elicitation()?;
        let p = ShalePalette::from_app(cx);
        let mono = cx.theme().mono_font_family.clone();
        let id = request.id;
        let waiting = self.state.elicitations.len() - 1;

        let server = approval_args::visible_label(&request.server_name);
        let title = match &request.kind {
            ElicitationKind::Form { .. } => format!("{server} is asking for input"),
            ElicitationKind::Url { .. } => format!("{server} wants to open a web page"),
            ElicitationKind::UrlFollowUp { .. } => format!("Finish in your browser for {server}"),
        };
        let mut origin = format!(
            "MCP server {}",
            approval_args::visible_label(&request.server_id)
        );
        if let Some(tool) = &request.tool_name {
            origin.push_str(&format!(" · tool {}", approval_args::visible_label(tool)));
        }
        if let Some(conversation) = request.conversation_id.and_then(|id| {
            self.state
                .conversations
                .iter()
                .find(|conversation| conversation.id == id)
        }) {
            origin.push_str(&format!(" · in “{}”", conversation.title));
        }
        if waiting > 0 {
            origin.push_str(&format!(" · {waiting} more waiting"));
        }

        let message = approval_args::visible_prose(&request.message);
        let body = match &request.kind {
            ElicitationKind::Form { fields } => self.render_elicitation_form(id, fields, p, cx),
            ElicitationKind::Url {
                url,
                host,
                warnings,
            } => {
                let mut column = v_flex()
                    .gap(px(8.))
                    .child(render_address(url, host, p, mono));
                for warning in warnings {
                    column = column.child(note(warning.message(), p.warning));
                }
                column
                    .child(note(
                        "The page opens in your browser. Shale does not see what you enter there.",
                        p.muted_foreground,
                    ))
                    .into_any_element()
            }
            ElicitationKind::UrlFollowUp { url, host } => v_flex()
                .gap(px(8.))
                .child(render_address(url, host, p, mono))
                .child(note(
                    "Continue once you are done there. The tool call is then tried again.",
                    p.muted_foreground,
                ))
                .into_any_element(),
        };

        Some(
            div()
                .w_full()
                .flex_shrink_0()
                .px(px(20.))
                .pt(px(8.))
                .child(
                    v_flex()
                        .id("elicitation-card")
                        .test_support()
                        .aria_label(title.clone())
                        .w_full()
                        .max_w(px(760.))
                        .mx_auto()
                        .rounded(px(8.))
                        .border_1()
                        .border_color(p.warning.opacity(0.45))
                        .bg(p.popover)
                        .child(
                            v_flex()
                                .px(px(12.))
                                .pt(px(10.))
                                .gap(px(2.))
                                .child(
                                    h_flex()
                                        .gap(px(6.))
                                        .items_center()
                                        .child(
                                            Icon::new(IconName::Info).small().text_color(p.warning),
                                        )
                                        .child(
                                            div()
                                                .min_w_0()
                                                .text_size(px(13.))
                                                .font_weight(FontWeight::SEMIBOLD)
                                                .text_color(p.foreground)
                                                .child(title),
                                        ),
                                )
                                .child(
                                    div()
                                        .id("elicitation-origin")
                                        .test_support()
                                        .aria_label(origin.clone())
                                        .text_size(px(11.5))
                                        .text_color(p.muted_foreground)
                                        .child(origin),
                                ),
                        )
                        .child(
                            // Long forms scroll. The buttons below never do.
                            v_flex()
                                .id(("elicitation-body", id.as_uuid().as_u128() as u64))
                                .max_h(px(300.))
                                .overflow_y_scroll()
                                .px(px(12.))
                                .py(px(8.))
                                .gap(px(10.))
                                .child(
                                    div()
                                        .id("elicitation-message")
                                        .test_support()
                                        .aria_label(message.clone())
                                        .text_size(px(13.))
                                        .text_color(p.foreground)
                                        .whitespace_normal()
                                        .child(message),
                                )
                                .child(body),
                        )
                        .child(self.render_elicitation_actions(request, cx)),
                )
                .into_any_element(),
        )
    }

    fn render_elicitation_actions(
        &self,
        request: &ElicitationRequest,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let id = request.id;
        let view = cx.entity();
        let respond = |response: ElicitationResponse| {
            let view = view.clone();
            move |_: &ClickEvent, _: &mut Window, cx: &mut App| {
                view.update(cx, |this, cx| {
                    this.respond_to_elicitation(id, response.clone(), cx);
                });
            }
        };
        let row = h_flex()
            .px(px(12.))
            .pb(px(10.))
            .gap(px(8.))
            .justify_end()
            .flex_wrap()
            .child(
                Button::new("elicitation-cancel")
                    .ghost()
                    .small()
                    .label("Cancel")
                    .accessibility_label("Dismiss this request without answering")
                    .on_click(respond(ElicitationResponse::Cancel)),
            );
        let decline = Button::new("elicitation-decline")
            .outline()
            .small()
            .label("Decline")
            .accessibility_label("Decline this request")
            .on_click(respond(ElicitationResponse::Decline));
        match &request.kind {
            ElicitationKind::Form { fields } => row.child(decline).child(
                Button::new("elicitation-accept")
                    .primary()
                    .small()
                    .label(if fields.is_empty() {
                        "Accept"
                    } else {
                        "Submit"
                    })
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.submit_elicitation_form(id, cx);
                    })),
            ),
            ElicitationKind::Url { url, .. } => {
                let url = url.clone();
                row.child(decline).child(
                    Button::new("elicitation-open")
                        .primary()
                        .small()
                        .label("Open in browser")
                        .on_click(cx.listener(move |this, _, _, cx| {
                            cx.open_url(&url);
                            this.respond_to_elicitation(
                                id,
                                ElicitationResponse::accept_empty(),
                                cx,
                            );
                        })),
                )
            }
            ElicitationKind::UrlFollowUp { url, .. } => {
                let url = url.clone();
                row.child(
                    Button::new("elicitation-reopen")
                        .outline()
                        .small()
                        .label("Open again")
                        .on_click(move |_, _, cx| cx.open_url(&url)),
                )
                .child(
                    Button::new("elicitation-continue")
                        .primary()
                        .small()
                        .label("Continue")
                        .on_click(respond(ElicitationResponse::accept_empty())),
                )
            }
        }
    }

    fn render_elicitation_form(
        &self,
        id: ElicitationId,
        fields: &[ElicitationField],
        p: ShalePalette,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let Some(draft) = self.elicitation_drafts.get(&id) else {
            return div().into_any_element();
        };
        let mut column = v_flex().gap(px(10.));
        for (index, field) in fields.iter().enumerate() {
            let label = approval_args::visible_label(field.label());
            let control = match &field.kind {
                ElicitationFieldKind::Text { .. } | ElicitationFieldKind::Number { .. } => {
                    draft.inputs.get(&field.name).map(|input| {
                        Input::new(input)
                            .id(field_id("input", index))
                            .small()
                            .aria_label(label.clone())
                            .into_any_element()
                    })
                }
                ElicitationFieldKind::Boolean => {
                    let name = field.name.clone();
                    let checked = draft.values.get(&field.name) == Some(&json!(true));
                    Some(
                        Checkbox::new(field_id("check", index))
                            .small()
                            .checked(checked)
                            .label(label.clone())
                            .on_change(cx.listener(move |this, checked: &bool, _, cx| {
                                this.set_elicitation_value(id, &name, Some(json!(checked)), cx);
                            }))
                            .into_any_element(),
                    )
                }
                ElicitationFieldKind::Choice { options } => {
                    Some(self.render_choices(id, index, field, options, false, cx))
                }
                ElicitationFieldKind::MultiChoice { options, .. } => {
                    Some(self.render_choices(id, index, field, options, true, cx))
                }
            };
            // A checkbox carries its own label.
            let heading = (field.kind != ElicitationFieldKind::Boolean).then(|| {
                let suffix = if field.required { "" } else { " (optional)" };
                div()
                    .text_size(px(12.))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(p.foreground)
                    .child(format!("{label}{suffix}"))
            });
            column = column.child(
                v_flex()
                    .gap(px(4.))
                    .children(heading)
                    .children(field.description.as_deref().map(|description| {
                        note(
                            approval_args::visible_prose(description),
                            p.muted_foreground,
                        )
                    }))
                    .children(control)
                    .children(field_hint(field).map(|hint| note(hint, p.muted_foreground)))
                    .children(draft.errors.get(&field.name).map(|problem| {
                        div()
                            .id(field_id("error", index))
                            .test_support()
                            .aria_label(problem.clone())
                            .text_size(px(11.5))
                            .text_color(p.danger)
                            .child(problem.clone())
                    })),
            );
        }
        if !draft.inputs.is_empty() {
            column = column.child(note(
                "Your answer goes to this server. Never enter passwords, API keys or card details here.",
                p.warning,
            ));
        }
        column.into_any_element()
    }

    fn render_choices(
        &self,
        id: ElicitationId,
        index: usize,
        field: &ElicitationField,
        options: &[ElicitationOption],
        multiple: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let current = self
            .elicitation_drafts
            .get(&id)
            .and_then(|draft| draft.values.get(&field.name));
        let mut column = v_flex().gap(px(6.));
        for (option_index, option) in options.iter().enumerate() {
            let element_id =
                SharedString::from(format!("elicitation-option-{index}-{option_index}"));
            let label = approval_args::visible_label(&option.title);
            let (name, value) = (field.name.clone(), option.value.clone());
            column = column.child(if multiple {
                let selected = current
                    .and_then(Value::as_array)
                    .is_some_and(|chosen| chosen.contains(&json!(value)));
                Checkbox::new(element_id)
                    .small()
                    .checked(selected)
                    .label(label)
                    .on_change(cx.listener(move |this, checked: &bool, _, cx| {
                        let mut chosen = this
                            .elicitation_drafts
                            .get(&id)
                            .and_then(|draft| draft.values.get(&name))
                            .and_then(Value::as_array)
                            .cloned()
                            .unwrap_or_default();
                        chosen.retain(|item| *item != json!(value));
                        if *checked {
                            chosen.push(json!(value));
                        }
                        let answer = (!chosen.is_empty()).then_some(Value::Array(chosen));
                        this.set_elicitation_value(id, &name, answer, cx);
                    }))
                    .into_any_element()
            } else {
                Radio::new(element_id)
                    .small()
                    .checked(current == Some(&json!(value)))
                    .label(label)
                    .on_change(cx.listener(move |this, _: &bool, _, cx| {
                        this.set_elicitation_value(id, &name, Some(json!(value)), cx);
                    }))
                    .into_any_element()
            });
        }
        column.into_any_element()
    }
}

/// Constraints worth knowing before typing.
fn field_hint(field: &ElicitationField) -> Option<String> {
    match &field.kind {
        ElicitationFieldKind::Text {
            pattern: Some(pattern),
            ..
        } => Some(format!(
            "Expected format: {}",
            approval_args::visible_label(pattern)
        )),
        ElicitationFieldKind::Text {
            format: Some(format),
            ..
        } => Some(format!("Enter {}.", format.hint())),
        ElicitationFieldKind::Number {
            minimum, maximum, ..
        } => match (minimum, maximum) {
            (Some(min), Some(max)) => Some(format!("From {min} to {max}.")),
            (Some(min), None) => Some(format!("{min} or more.")),
            (None, Some(max)) => Some(format!("{max} or less.")),
            (None, None) => None,
        },
        _ => None,
    }
}

fn note(text: impl Into<SharedString>, color: gpui_kit::Hsla) -> impl IntoElement {
    div()
        .text_size(px(11.5))
        .text_color(color)
        .whitespace_normal()
        .child(text.into())
}

/// Shows the domain on its own line, then the whole address without shortening.
fn render_address(url: &str, host: &str, p: ShalePalette, mono: SharedString) -> impl IntoElement {
    v_flex()
        .gap(px(4.))
        .child(
            div()
                .id("elicitation-host")
                .test_support()
                .aria_label(host.to_owned())
                .text_size(px(14.))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(p.foreground)
                .child(host.to_owned()),
        )
        .child(
            div()
                .id("elicitation-url")
                .test_support()
                .aria_label(url.to_owned())
                .w_full()
                .min_w_0()
                .p(px(8.))
                .rounded(px(6.))
                .border_1()
                .border_color(p.border)
                .text_size(px(12.))
                .font_family(mono)
                .text_color(p.foreground)
                .whitespace_normal()
                .child(url.to_owned()),
        )
}
