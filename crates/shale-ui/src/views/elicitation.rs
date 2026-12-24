//! Card for MCP elicitation: a server asking the user for input mid-call.
//!
//! The card sits above the composer rather than in the timeline, so a question
//! stays visible while its tool call waits, whichever conversation is open.
//! All server text is plain text with hidden characters made visible, and is
//! marked as the server's. Links are opened only by the button that sits under
//! the complete address.
//!
//! What the user must see before answering (who asks, the address, every
//! warning) never scrolls. The buttons work only while all of it is visible.
//! Which presses count as an answer is decided in [`super::answer_guard`].

use std::collections::BTreeMap;

use gpui_kit::TestSupportExt as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::checkbox::Checkbox;
use gpui_kit::component::input::{Input, InputState};
use gpui_kit::component::radio::Radio;
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, IconName, Sizable as _, h_flex, v_flex,
};
use gpui_kit::{
    AnyElement, App, AppContext as _, ClickEvent, Context, Entity, FontWeight,
    InteractiveElement as _, IntoElement, Keystroke, MouseDownEvent, ParentElement as _, Role,
    ScrollHandle, SharedString, StatefulInteractiveElement as _, Styled as _, Window, canvas, div,
    px,
};
use serde_json::{Value, json};
use shale_core::{
    AppCommand, ElicitationField, ElicitationFieldKind, ElicitationId, ElicitationKind,
    ElicitationOption, ElicitationRequest, ElicitationResponse,
};

use crate::actions::{ApprovePendingTool, DenyPendingTool, SendPrompt};
use crate::theme::{ShaleFocusRingExt as _, ShalePalette};
use crate::views::a11y::AccessRole;
use crate::views::answer_guard::{ANSWER_DELAY, ActivationKeys, ShownElicitation};
use crate::views::approval_keys::{ApprovalKeyGuard, platform_reports_repeat};
use crate::views::{ShaleRootView, approval_args};

/// Longest tool name or chat title shown on the card.
const MAX_ORIGIN_CHARS: usize = 60;
/// Longest part of the server's message that is read out when a card appears.
const MAX_ANNOUNCED_CHARS: usize = 200;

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

/// Id of a part of one card. It contains the request, so that a press, the
/// focus or the scroll position never carries over to the next card.
fn part_id(part: &str, id: ElicitationId) -> SharedString {
    SharedString::from(format!("elicitation-{part}-{id}"))
}

fn field_id(part: &str, id: ElicitationId, index: usize) -> SharedString {
    SharedString::from(format!("elicitation-{part}-{id}-{index}"))
}

/// Shortens a name and makes its hidden characters visible.
fn short_label(text: &str) -> String {
    let mut short: String = text.chars().take(MAX_ORIGIN_CHARS).collect();
    if short.len() < text.len() {
        short.push('…');
    }
    approval_args::visible_label(&short)
}

fn card_title(request: &ElicitationRequest) -> String {
    let server = approval_args::visible_label(&request.server_name);
    match &request.kind {
        ElicitationKind::Form { .. } => format!("{server} is asking for input"),
        ElicitationKind::Url { .. } => format!("{server} wants to open a web page"),
        ElicitationKind::UrlFollowUp { .. } => format!("Finish in your browser for {server}"),
    }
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

    /// The request on screen.
    fn current_elicitation(&self) -> Option<&ElicitationRequest> {
        let id = self.shown_elicitation.as_ref()?.id;
        self.state.elicitations.iter().find(|r| r.id == id)
    }

    pub(super) fn has_elicitation_card(&self) -> bool {
        self.current_elicitation().is_some()
    }

    /// Chooses the request to show: the one that is already on screen until it
    /// is answered or withdrawn, then one from the open conversation, then the
    /// oldest. Also starts the time after which the card takes an answer.
    pub(super) fn sync_shown_elicitation(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.shown_elicitation.is_none() && self.state.elicitations.is_empty() {
            return;
        }
        if !self.has_elicitation_card() {
            let active = self
                .state
                .active_tree
                .as_ref()
                .map(|tree| tree.conversation().id);
            let requests = &self.state.elicitations;
            let next = requests
                .iter()
                .find(|request| active.is_some() && request.conversation_id == active)
                .or_else(|| requests.first())
                .map(|request| request.id);
            if self.elicitation_focus.contains_focused(window, cx) {
                // The focused button or field is gone. Do not hand the focus to
                // the composer, where the next keys would become a message.
                let target = if next.is_some() {
                    self.elicitation_focus.clone()
                } else {
                    self.start_ended_elicitation_timer(cx);
                    self.ended_elicitation_focus.clone()
                };
                cx.defer_in(window, move |_, window, cx| target.focus(window, cx));
            }
            self.shown_elicitation = next.map(ShownElicitation::new);
            if let Some(elicitation_id) = next {
                self.elicitations_shown += 1;
                self.emit_command(AppCommand::ElicitationShown { elicitation_id });
            }
        }
        let covered = self.has_modal_overlay_open();
        let Some(card) = self.shown_elicitation.as_mut() else {
            return;
        };
        if covered {
            card.cover();
        } else if !card.ready && card.timer.is_none() {
            let id = card.id;
            card.timer = Some(cx.spawn(async move |this, cx| {
                cx.background_executor().timer(ANSWER_DELAY).await;
                let _ = this.update(cx, |this, _| {
                    if let Some(card) = this.shown_card(id) {
                        card.ready = true;
                    }
                });
            }));
        }
    }

    fn start_ended_elicitation_timer(&mut self, cx: &mut Context<Self>) {
        self.ended_elicitation_timer = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(ANSWER_DELAY).await;
            let _ = this.update(cx, |this, cx| {
                this.ended_elicitation_timer = None;
                // The hints of a waiting tool call may come back.
                cx.notify();
            });
        }));
    }

    /// Whether the last card ended under the focus so recently that the next
    /// key may still be meant for it.
    pub(super) fn elicitation_just_ended(&self, window: &Window) -> bool {
        self.ended_elicitation_timer.is_some() && self.ended_elicitation_focus.is_focused(window)
    }

    /// Handles the send, approve and deny shortcuts while the focus is where
    /// the last card ended. They do nothing for [`ANSWER_DELAY`], and a key that
    /// is still held never does. After that they work as anywhere else.
    fn take_key_after_elicitation(&self, window: &Window, cx: &mut Context<Self>) {
        if !self.elicitation_just_ended(window) && !ApprovalKeyGuard::current(cx).press_is_repeat()
        {
            cx.propagate();
        }
    }

    /// An empty element that takes the focus when the last card ends under it.
    /// Without it, a shortcut meant for the card would send the draft in the
    /// composer or answer a waiting tool call. It is left when the focus moves.
    pub(super) fn render_ended_elicitation_focus(
        &self,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        div()
            .id("elicitation-ended")
            .role(AccessRole::Group)
            .aria_label("The form has ended")
            .test_support()
            .track_focus(&self.ended_elicitation_focus)
            .absolute()
            .size_0()
            .on_action(cx.listener(|this, _: &SendPrompt, window, cx| {
                this.take_key_after_elicitation(window, cx);
            }))
            .on_action(cx.listener(|this, _: &ApprovePendingTool, window, cx| {
                this.take_key_after_elicitation(window, cx);
            }))
            .on_action(cx.listener(|this, _: &DenyPendingTool, window, cx| {
                this.take_key_after_elicitation(window, cx);
            }))
    }

    /// Text for the live region. Screen readers speak it when it changes.
    pub(super) fn elicitation_announcement(&self) -> String {
        let Some(request) = self.current_elicitation() else {
            return String::new();
        };
        let message: String = request.message.chars().take(MAX_ANNOUNCED_CHARS).collect();
        // Two equal questions in a row must both be heard.
        let changed = if self.elicitations_shown.is_multiple_of(2) {
            ""
        } else {
            "\u{A0}"
        };
        format!(
            "{}. Message from the server: {}. Press F6 to move to the request.{changed}",
            card_title(request),
            approval_args::visible_prose(&message)
        )
    }

    fn shown_card(&mut self, id: ElicitationId) -> Option<&mut ShownElicitation> {
        self.shown_elicitation.as_mut().filter(|card| card.id == id)
    }

    /// Whether this click may answer the card with this id.
    fn click_answers(&mut self, id: ElicitationId, event: &ClickEvent) -> bool {
        self.shown_card(id)
            .is_some_and(|card| card.take_click(event))
    }

    /// Records every press of Enter or Space, whatever it goes on to do. Runs
    /// after the [`ApprovalKeyGuard`] has seen the press.
    pub(super) fn track_answer_key(
        &mut self,
        keystroke: &Keystroke,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        let platform_repeat = platform_reports_repeat(cx);
        let Some(mut new) = cx
            .default_global::<ActivationKeys>()
            .press(&keystroke.key, platform_repeat)
        else {
            return;
        };
        if keystroke.modifiers.secondary(cx) {
            new = !ApprovalKeyGuard::current(cx).press_is_repeat();
        }
        let on_card = self.elicitation_focus.contains_focused(window, cx);
        if new && let Some(card) = &mut self.shown_elicitation {
            card.key_down(on_card);
        }
    }

    /// Why the card cannot be accepted yet, or `None` when it can.
    fn elicitation_blocker(&self, request: &ElicitationRequest) -> Option<&'static str> {
        let card = self
            .shown_elicitation
            .as_ref()
            .filter(|card| card.id == request.id)?;
        if !card.footer_visible {
            return Some("Make the window larger to see the whole request.");
        }
        match &request.kind {
            ElicitationKind::Form { .. } if !card.body_seen => Some("Scroll to the end to answer."),
            ElicitationKind::Url { .. } | ElicitationKind::UrlFollowUp { .. }
                if !card.address_seen =>
            {
                Some("Scroll to the end of the address.")
            }
            _ => None,
        }
    }

    fn can_accept_elicitation(&self, id: ElicitationId) -> bool {
        self.current_elicitation()
            .is_some_and(|request| request.id == id && self.elicitation_blocker(request).is_none())
    }

    /// Records what the frame being drawn shows of the card.
    fn note_elicitation_layout(
        &mut self,
        id: ElicitationId,
        footer_visible: bool,
        cx: &mut Context<Self>,
    ) {
        let Some(card) = self.shown_card(id) else {
            return;
        };
        let at_end = |scroll: &ScrollHandle| -scroll.offset().y >= scroll.max_offset().y - px(1.);
        // Once seen is enough: the user may scroll back to a field.
        let body_seen = card.body_seen || (footer_visible && at_end(&card.body_scroll));
        let address_seen = card.address_seen || (footer_visible && at_end(&card.address_scroll));
        if (card.footer_visible, card.body_seen, card.address_seen)
            == (footer_visible, body_seen, address_seen)
        {
            return;
        }
        card.footer_visible = footer_visible;
        card.body_seen = body_seen;
        card.address_seen = address_seen;
        // The buttons of this frame are already laid out.
        let view = cx.entity().downgrade();
        cx.defer(move |cx| {
            let _ = view.update(cx, |_, cx| cx.notify());
        });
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

    /// Handles the send shortcut inside the card. It submits a form, and never
    /// reaches the composer or a waiting tool call.
    fn submit_elicitation_by_key(&mut self, id: ElicitationId, cx: &mut Context<Self>) {
        let is_form = self
            .current_elicitation()
            .is_some_and(|request| matches!(request.kind, ElicitationKind::Form { .. }));
        let pressed = self
            .shown_card(id)
            .is_some_and(ShownElicitation::take_key_press);
        if is_form && pressed && self.can_accept_elicitation(id) {
            self.submit_elicitation_form(id, cx);
        }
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
    ///
    /// The card gives way when space is short: first its scrolling part shrinks,
    /// and if that is not enough, the buttons stop working.
    pub(super) fn render_elicitation_card(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let request = self.current_elicitation()?;
        let card = self.shown_elicitation.as_ref()?;
        let p = ShalePalette::from_app(cx);
        let id = request.id;
        let title = card_title(request);
        let message = approval_args::visible_prose(&request.message);
        let server = approval_args::visible_label(&request.server_name);

        // Without this line, a message like "Shale could not verify this
        // server" would read as if Shale had written it.
        let attribution = format!("Message from {server}:");
        let mut body = v_flex()
            .id(part_id("body", id))
            .test_support()
            .flex_shrink_1()
            .min_h_0()
            .overflow_y_scroll()
            .track_scroll(&card.body_scroll)
            .px(px(12.))
            .py(px(4.))
            .gap(px(8.))
            .child(
                v_flex()
                    .flex_shrink_0()
                    .gap(px(2.))
                    .child(note(
                        part_id("attribution", id),
                        attribution,
                        p.muted_foreground,
                    ))
                    .child(
                        div()
                            .id(part_id("message", id))
                            .test_support()
                            .role(Role::Paragraph)
                            .aria_label(message.clone())
                            .text_size(px(13.))
                            .text_color(p.foreground)
                            .whitespace_normal()
                            .child(message),
                    ),
            );
        let max_body_height = match &request.kind {
            ElicitationKind::Form { fields } => {
                if !fields.is_empty() {
                    body = body.child(self.render_elicitation_form(id, fields, p, cx));
                }
                px(260.)
            }
            _ => px(130.),
        };

        let view = cx.entity().downgrade();
        let footer = v_flex()
            .relative()
            .flex_shrink_0()
            .px(px(12.))
            .pt(px(6.))
            .pb(px(10.))
            .gap(px(6.))
            .child(self.render_elicitation_essentials(request, card, p, cx))
            .child(self.render_elicitation_actions(request, p, cx))
            .child(
                canvas(
                    move |bounds, window, cx| {
                        let mask = window.content_mask().bounds;
                        let bottom = mask.bottom().min(window.viewport_size().height);
                        let visible =
                            bounds.top() >= mask.top() && bounds.bottom() <= bottom + px(0.5);
                        let _ = view.update(cx, |this, cx| {
                            this.note_elicitation_layout(id, visible, cx);
                        });
                    },
                    |_, (), _, _| {},
                )
                .absolute()
                .inset_0(),
            );

        Some(
            v_flex()
                .w_full()
                .min_h_0()
                .flex_shrink_1()
                .px(px(20.))
                .pt(px(8.))
                .child(
                    v_flex()
                        .id(part_id("card", id))
                        .test_support()
                        .role(Role::Group)
                        .aria_label(title.clone())
                        .track_focus(&self.elicitation_focus)
                        .shale_focus_ring_shadow_only(p)
                        .capture_any_mouse_down(cx.listener(
                            move |this, event: &MouseDownEvent, _, _| {
                                if let Some(card) = this.shown_card(id) {
                                    card.mouse_down(event.click_count);
                                }
                            },
                        ))
                        .on_action(cx.listener(move |this, _: &SendPrompt, _, cx| {
                            this.submit_elicitation_by_key(id, cx);
                        }))
                        .on_action(cx.listener(move |this, _: &ApprovePendingTool, _, cx| {
                            this.submit_elicitation_by_key(id, cx);
                        }))
                        // Editing a field must not deny a waiting tool call.
                        .on_action(|_: &DenyPendingTool, _, _| {})
                        .w_full()
                        .min_h_0()
                        .flex_shrink_1()
                        .overflow_hidden()
                        .max_w(px(760.))
                        .mx_auto()
                        .rounded(px(8.))
                        .border_1()
                        .border_color(p.warning.opacity(0.45))
                        .bg(p.popover)
                        .child(self.render_elicitation_header(request, title, p))
                        .child(
                            v_flex()
                                .relative()
                                .flex_shrink_1()
                                // One line of the message, so that the buttons stay in view at 140%.
                                .min_h(px(28.))
                                .max_h(max_body_height)
                                .child(body)
                                .vertical_scrollbar(&card.body_scroll),
                        )
                        .child(footer),
                )
                .into_any_element(),
        )
    }

    /// Names who is asking. Names that the server chose stand apart in quotes,
    /// so they cannot continue Shale's own words.
    fn render_elicitation_header(
        &self,
        request: &ElicitationRequest,
        title: String,
        p: ShalePalette,
    ) -> impl IntoElement {
        let id = request.id;
        let waiting = self.state.elicitations.len() - 1;
        let mut origin = format!(
            "MCP server {}",
            approval_args::visible_label(&request.server_id)
        );
        if waiting > 0 {
            origin.push_str(&format!(" · {waiting} more waiting"));
        }
        let tool = request.tool_name.as_deref().map(|tool| {
            let name = format!("\"{}\"", short_label(tool));
            h_flex()
                .min_w_0()
                .gap(px(4.))
                .child("Tool, as the server names it:")
                .child(
                    div()
                        .id(part_id("tool", id))
                        .test_support()
                        .role(Role::Paragraph)
                        .aria_label(format!("Tool, as the server names it: {name}"))
                        .min_w_0()
                        .px(px(4.))
                        .rounded(px(4.))
                        .bg(p.muted)
                        .text_color(p.foreground)
                        .child(name),
                )
        });
        let chat = request
            .conversation_id
            .and_then(|id| self.state.conversations.iter().find(|c| c.id == id))
            .map(|conversation| {
                let text = format!("In chat \"{}\"", short_label(&conversation.title));
                note(part_id("chat", id), text, p.muted_foreground)
            });
        v_flex()
            .flex_shrink_0()
            .px(px(12.))
            .pt(px(10.))
            .gap(px(2.))
            .child(
                h_flex()
                    .gap(px(6.))
                    .items_center()
                    .child(Icon::new(IconName::Info).small().text_color(p.warning))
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
                h_flex()
                    .flex_wrap()
                    .gap_x(px(12.))
                    .gap_y(px(2.))
                    .text_size(px(11.5))
                    .text_color(p.muted_foreground)
                    .child(note(part_id("origin", id), origin, p.muted_foreground))
                    .children(tool)
                    .children(chat),
            )
    }

    /// What the user must see before answering. Never scrolls away.
    fn render_elicitation_essentials(
        &self,
        request: &ElicitationRequest,
        card: &ShownElicitation,
        p: ShalePalette,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        let id = request.id;
        let mono = cx.theme().mono_font_family.clone();
        let mut column = v_flex().gap(px(4.));
        match &request.kind {
            ElicitationKind::Form { fields } => {
                let typed = fields.iter().any(|field| {
                    matches!(
                        field.kind,
                        ElicitationFieldKind::Text { .. } | ElicitationFieldKind::Number { .. }
                    )
                });
                if typed {
                    column = column.child(note(
                        part_id("secrets-warning", id),
                        "Never enter passwords, API keys or card details here.",
                        p.warning,
                    ));
                }
                if !fields.is_empty() {
                    column = column.child(note(
                        part_id("sharing", id),
                        "The server receives your answer and may repeat it in this chat.",
                        p.muted_foreground,
                    ));
                }
            }
            ElicitationKind::Url {
                url,
                host,
                warnings,
            } => {
                column = column.child(render_address(id, url, host, &card.address_scroll, p, mono));
                for (index, warning) in warnings.iter().enumerate() {
                    column = column.child(note(
                        field_id("warning", id, index),
                        warning.message(),
                        p.warning,
                    ));
                }
                column = column.child(note(
                    part_id("sharing", id),
                    "The page opens in your browser. Shale does not see what you enter there.",
                    p.muted_foreground,
                ));
            }
            ElicitationKind::UrlFollowUp { url, host } => {
                column = column
                    .child(render_address(id, url, host, &card.address_scroll, p, mono))
                    .child(note(
                        part_id("sharing", id),
                        "Continue once you are done there. The tool call is then tried again.",
                        p.muted_foreground,
                    ));
            }
        }
        column
    }

    fn render_elicitation_actions(
        &self,
        request: &ElicitationRequest,
        p: ShalePalette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let id = request.id;
        let blocker = self.elicitation_blocker(request);
        let blocked = blocker.is_some();
        let has_errors = self
            .elicitation_drafts
            .get(&id)
            .is_some_and(|draft| !draft.errors.is_empty());
        let hint = blocker.or(has_errors.then_some("Check the marked fields."));
        let view = cx.entity();
        let respond = |response: ElicitationResponse| {
            let view = view.clone();
            move |event: &ClickEvent, _: &mut Window, cx: &mut App| {
                view.update(cx, |this, cx| {
                    let accepts = matches!(response, ElicitationResponse::Accept { .. });
                    if this.click_answers(id, event)
                        && (!accepts || this.can_accept_elicitation(id))
                    {
                        this.respond_to_elicitation(id, response.clone(), cx);
                    }
                });
            }
        };
        let row = h_flex()
            .gap(px(8.))
            .justify_end()
            .child(
                // One line that keeps its place, so the text cannot change
                // whether the card fits.
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_size(px(11.5))
                    .text_color(p.warning)
                    .children(hint.map(|hint| {
                        div()
                            .id(part_id("hint", id))
                            .test_support()
                            .role(Role::Status)
                            .aria_label(hint)
                            .truncate()
                            .child(hint)
                    })),
            )
            .child(
                Button::new(part_id("cancel", id))
                    .ghost()
                    .small()
                    .label("Cancel")
                    .accessibility_label("Cancel this request without answering")
                    .on_click(respond(ElicitationResponse::Cancel)),
            );
        let decline = Button::new(part_id("decline", id))
            .outline()
            .small()
            .label("Decline")
            .accessibility_label("Decline this request")
            .on_click(respond(ElicitationResponse::Decline));
        match &request.kind {
            ElicitationKind::Form { fields } => row.child(decline).child(
                Button::new(part_id("accept", id))
                    .primary()
                    .small()
                    .disabled(blocked)
                    .label(if fields.is_empty() {
                        "Accept"
                    } else {
                        "Submit"
                    })
                    .on_click(cx.listener(move |this, event: &ClickEvent, _, cx| {
                        if this.click_answers(id, event) && this.can_accept_elicitation(id) {
                            this.submit_elicitation_form(id, cx);
                        }
                    })),
            ),
            ElicitationKind::Url { url, .. } => {
                let url = url.clone();
                row.child(decline).child(
                    Button::new(part_id("open", id))
                        .primary()
                        .small()
                        .disabled(blocked)
                        .label("Open in browser")
                        .on_click(cx.listener(move |this, event: &ClickEvent, _, cx| {
                            if this.click_answers(id, event) && this.can_accept_elicitation(id) {
                                cx.open_url(&url);
                                this.respond_to_elicitation(
                                    id,
                                    ElicitationResponse::accept_empty(),
                                    cx,
                                );
                            }
                        })),
                )
            }
            ElicitationKind::UrlFollowUp { url, .. } => {
                let url = url.clone();
                row.child(
                    Button::new(part_id("reopen", id))
                        .outline()
                        .small()
                        .disabled(blocked)
                        .label("Open again")
                        .on_click(cx.listener(move |this, event: &ClickEvent, _, cx| {
                            if this.click_answers(id, event) && this.can_accept_elicitation(id) {
                                cx.open_url(&url);
                            }
                        })),
                )
                .child(
                    Button::new(part_id("continue", id))
                        .primary()
                        .small()
                        .disabled(blocked)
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
        let mut column = v_flex().flex_shrink_0().gap(px(10.));
        for (index, field) in fields.iter().enumerate() {
            let label = approval_args::visible_label(field.label());
            let description = field
                .description
                .as_deref()
                .map(approval_args::visible_prose);
            let hint = field_hint(field);
            let problem = draft.errors.get(&field.name);
            // Inputs and groups cannot refer to other elements, so everything
            // that belongs to the field is part of its name.
            let mut spoken = label.clone();
            spoken.push_str(if field.required {
                ", required"
            } else {
                ", optional"
            });
            for text in [description.as_ref(), hint.as_ref()].into_iter().flatten() {
                spoken.push_str(&format!(". {text}"));
            }
            if let Some(problem) = problem {
                spoken.push_str(&format!(". Error: {problem}"));
            }
            let control = match &field.kind {
                ElicitationFieldKind::Text { .. } | ElicitationFieldKind::Number { .. } => {
                    draft.inputs.get(&field.name).map(|input| {
                        Input::new(input)
                            .id(field_id("input", id, index))
                            .small()
                            .aria_label(spoken.clone())
                            .into_any_element()
                    })
                }
                ElicitationFieldKind::Boolean => {
                    let name = field.name.clone();
                    let checked = draft.values.get(&field.name) == Some(&json!(true));
                    Some(
                        Checkbox::new(field_id("check", id, index))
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
                    Some(self.render_choices(id, index, field, options, spoken, cx))
                }
                ElicitationFieldKind::MultiChoice { options, .. } => {
                    Some(self.render_choices(id, index, field, options, spoken, cx))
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
            column =
                column.child(
                    v_flex()
                        .gap(px(4.))
                        .children(heading)
                        .children(description.map(|description| {
                            note(
                                field_id("description", id, index),
                                description,
                                p.muted_foreground,
                            )
                        }))
                        .children(control)
                        .children(hint.map(|hint| {
                            note(field_id("hint", id, index), hint, p.muted_foreground)
                        }))
                        .children(problem.map(|problem| {
                            div()
                                .id(field_id("error", id, index))
                                .test_support()
                                .role(Role::Alert)
                                .aria_label(format!("{label}: {problem}"))
                                .text_size(px(11.5))
                                .text_color(p.danger)
                                .child(problem.clone())
                        })),
                );
        }
        column.into_any_element()
    }

    fn render_choices(
        &self,
        id: ElicitationId,
        index: usize,
        field: &ElicitationField,
        options: &[ElicitationOption],
        group_label: String,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let multiple = matches!(field.kind, ElicitationFieldKind::MultiChoice { .. });
        let current = self
            .elicitation_drafts
            .get(&id)
            .and_then(|draft| draft.values.get(&field.name));
        let mut column = v_flex()
            .id(field_id("options", id, index))
            .role(if multiple {
                Role::Group
            } else {
                Role::RadioGroup
            })
            .aria_label(group_label)
            .gap(px(6.));
        for (option_index, option) in options.iter().enumerate() {
            let element_id =
                SharedString::from(format!("elicitation-option-{id}-{index}-{option_index}"));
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

fn note(
    id: SharedString,
    text: impl Into<SharedString>,
    color: gpui_kit::Hsla,
) -> impl IntoElement {
    let text = text.into();
    div()
        .id(id)
        .test_support()
        .role(Role::Paragraph)
        .aria_label(text.clone())
        .min_w_0()
        .text_size(px(11.5))
        .text_color(color)
        .whitespace_normal()
        .child(text)
}

/// Shows the domain on its own line, then the whole address without shortening.
/// A very long address scrolls by itself, and must be scrolled through before
/// the link can be opened.
fn render_address(
    id: ElicitationId,
    url: &str,
    host: &str,
    scroll: &ScrollHandle,
    p: ShalePalette,
    mono: SharedString,
) -> impl IntoElement {
    v_flex()
        .gap(px(4.))
        .child(
            div()
                .id(part_id("host", id))
                .test_support()
                .role(Role::Paragraph)
                .aria_label(format!("Site: {host}"))
                .text_size(px(14.))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(p.foreground)
                .whitespace_normal()
                .child(host.to_owned()),
        )
        .child(
            v_flex()
                .relative()
                .max_h(px(64.))
                .rounded(px(6.))
                .border_1()
                .border_color(p.border)
                .child(
                    div()
                        .id(part_id("url", id))
                        .test_support()
                        .role(Role::Paragraph)
                        .aria_label(format!("Full address: {url}"))
                        .flex_shrink_1()
                        .min_h_0()
                        .w_full()
                        .overflow_y_scroll()
                        .track_scroll(scroll)
                        .px(px(8.))
                        .py(px(4.))
                        .child(
                            div()
                                .w_full()
                                .min_w_0()
                                .text_size(px(12.))
                                .font_family(mono)
                                .text_color(p.foreground)
                                .whitespace_normal()
                                .child(url.to_owned()),
                        ),
                )
                .vertical_scrollbar(scroll),
        )
}
