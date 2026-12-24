//! Composer actions for MCP prompts, resources, and argument suggestions.
//!
//! The view only emits [`AppCommand`]s and applies the matching [`CoreEvent`]
//! replies. Requests carry an id so that a reply reaches only the window that
//! asked for it.

use std::collections::BTreeMap;
use std::time::Duration;

use gpui_kit::component::input::{InputEvent, TextareaState};
use gpui_kit::{
    AppContext as _, Context, Entity, EntityInputHandler as _, Focusable as _, ScrollHandle,
    Subscription, Task, Window,
};
use shale_core::{
    AppCommand, CoreEvent, McpCompletionRef, McpPromptSpec, McpRequestId, McpResourceTemplateSpec,
    NotificationLevel, PromptBuiltinContext, PromptTemplate, expand_uri_template,
    truncate_graphemes, uri_template_variables,
};

use super::ShaleRootView;
use super::approval_keys::ApprovalKeyGuard;
use crate::state::{PendingMcpRequest, text_below_draft};

/// Pause in typing before suggestions are requested.
const COMPLETION_DEBOUNCE: Duration = Duration::from_millis(150);
/// Suggestions offered under the argument form at once.
const MAX_VISIBLE_SUGGESTIONS: usize = 6;
/// Characters of a request label shown as the title of a notification.
const MAX_NOTIFICATION_TITLE_CHARS: usize = 100;

fn notification_title(label: &str) -> String {
    truncate_graphemes(label, MAX_NOTIFICATION_TITLE_CHARS, "…")
}

/// What the inline fill form expands when it is committed.
pub(crate) enum FillSource {
    Template(PromptTemplate),
    McpPrompt {
        prompt: McpPromptSpec,
        /// `/server:prompt`, as listed in the `/` menu.
        command: String,
    },
    McpResourceTemplate {
        template: McpResourceTemplateSpec,
        /// `server: template`, so that the name cannot pass for a command.
        label: String,
    },
}

impl FillSource {
    /// Short name shown at the start of the form.
    pub(crate) fn label(&self) -> &str {
        match self {
            Self::Template(template) => &template.command,
            Self::McpPrompt { command, .. } => command,
            Self::McpResourceTemplate { label, .. } => label,
        }
    }

    /// Server and reference used for `completion/complete`, if this is an MCP form.
    fn completion_target(&self) -> Option<(&str, McpCompletionRef)> {
        match self {
            Self::Template(_) => None,
            Self::McpPrompt { prompt, .. } => Some((
                &prompt.server_id,
                McpCompletionRef::Prompt {
                    name: prompt.name.clone(),
                },
            )),
            Self::McpResourceTemplate { template, .. } => Some((
                &template.server_id,
                McpCompletionRef::ResourceTemplate {
                    uri_template: template.uri_template.clone(),
                },
            )),
        }
    }
}

/// One input of the inline fill form.
pub(crate) struct FillField {
    pub(crate) name: String,
    pub(crate) required: bool,
    pub(crate) default_value: Option<String>,
}

/// Server suggestions for the field at `field`.
pub(crate) struct FillSuggestions {
    pub(crate) field: usize,
    pub(crate) values: Vec<String>,
    pub(crate) selected: Option<usize>,
}

/// Active inline fill session inside the Composer card.
pub(crate) struct ActivePromptVarFill {
    pub(crate) source: FillSource,
    pub(crate) fields: Vec<FillField>,
    pub(crate) inputs: Vec<Entity<TextareaState>>,
    /// Built-in values read when the user ran the template. The clipboard is not read again on
    /// insert, because it may by then hold text copied for one of the fields.
    pub(crate) builtins: PromptBuiltinContext,
    /// `/command text` line that opened the strip, put back into the composer on cancel.
    pub(crate) typed_line: String,
    /// Scrolls the fields when they do not all fit.
    pub(crate) fields_scroll: ScrollHandle,
    pub(crate) suggestions: Option<FillSuggestions>,
    /// Newest completion request and its field; older replies are ignored.
    pending_completion: Option<(McpRequestId, usize)>,
    completion_debounce: Option<Task<()>>,
    _subscriptions: Vec<Subscription>,
}

impl ActivePromptVarFill {
    pub(crate) fn new(
        source: FillSource,
        fields: Vec<FillField>,
        inputs: Vec<Entity<TextareaState>>,
    ) -> Self {
        Self {
            source,
            fields,
            inputs,
            builtins: PromptBuiltinContext::default(),
            typed_line: String::new(),
            fields_scroll: ScrollHandle::new(),
            suggestions: None,
            pending_completion: None,
            completion_debounce: None,
            _subscriptions: Vec::new(),
        }
    }

    /// Non-empty values keyed by field name.
    pub(crate) fn values(&self, cx: &gpui_kit::App) -> BTreeMap<String, String> {
        self.fields
            .iter()
            .zip(&self.inputs)
            .filter_map(|(field, input)| {
                let value = input.read(cx).value().to_string();
                (!value.is_empty()).then(|| (field.name.clone(), value))
            })
            .collect()
    }
}

impl ShaleRootView {
    /// Runs a server prompt, first asking for its arguments when it has any.
    pub(crate) fn begin_mcp_prompt(
        &mut self,
        prompt: McpPromptSpec,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // Holding the key must not send the server's text when the reply arrives.
        ApprovalKeyGuard::update(cx, ApprovalKeyGuard::ignore_enter_until_release);
        self.replace_composer_text_undoably(String::new(), window, cx);
        if prompt.arguments.is_empty() {
            self.request_mcp_prompt(prompt, BTreeMap::new());
            self.composer_input.update(cx, |s, cx| s.focus(window, cx));
            return;
        }
        let fields = prompt
            .arguments
            .iter()
            .map(|arg| {
                let field = FillField {
                    name: arg.name.clone(),
                    required: arg.required,
                    default_value: None,
                };
                (field, arg.description.clone())
            })
            .collect();
        let command = self.state.mcp_prompt_command(&prompt);
        self.open_mcp_fill_form(
            FillSource::McpPrompt { prompt, command },
            fields,
            window,
            cx,
        );
    }

    /// Attaches a templated resource, first asking for its URI variables.
    pub(crate) fn begin_mcp_resource_template(
        &mut self,
        template: McpResourceTemplateSpec,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let variables = uri_template_variables(&template.uri_template).unwrap_or_default();
        if variables.is_empty() {
            self.request_mcp_resource(template.server_id, template.uri_template);
            return;
        }
        let fields = variables
            .into_iter()
            .map(|var| {
                let field = FillField {
                    name: var.name,
                    required: var.required,
                    default_value: None,
                };
                (field, String::new())
            })
            .collect();
        let label = format!(
            "{}: {}",
            self.state.mcp_server_name(&template.server_id),
            template.name
        );
        self.open_mcp_fill_form(
            FillSource::McpResourceTemplate { template, label },
            fields,
            window,
            cx,
        );
    }

    fn open_mcp_fill_form(
        &mut self,
        source: FillSource,
        fields: Vec<(FillField, String)>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // Holding the key must not submit the form that it opened.
        ApprovalKeyGuard::update(cx, ApprovalKeyGuard::ignore_enter_until_release);
        let mut inputs = Vec::with_capacity(fields.len());
        let mut subscriptions = Vec::with_capacity(fields.len());
        for (idx, (field, description)) in fields.iter().enumerate() {
            let placeholder = if description.is_empty() {
                field.name.clone()
            } else {
                description.clone()
            };
            let input = cx.new(|cx| {
                TextareaState::new(window, cx)
                    .placeholder(placeholder)
                    .auto_grow(1, 6)
                    .soft_wrap(true)
            });
            subscriptions.push(cx.subscribe_in(
                &input,
                window,
                move |this, _, event: &InputEvent, _, cx| {
                    if matches!(event, InputEvent::Change | InputEvent::Focus) {
                        this.schedule_fill_completion(idx, cx);
                    }
                },
            ));
            inputs.push(input);
        }
        let first = inputs.first().cloned();
        let mut form = ActivePromptVarFill::new(
            source,
            fields.into_iter().map(|(field, _)| field).collect(),
            inputs,
        );
        form._subscriptions = subscriptions;
        self.active_prompt_vars = Some(form);
        if let Some(first) = first {
            first.update(cx, |s, cx| s.focus(window, cx));
        }
        cx.notify();
    }

    /// Submits a committed MCP form, or reopens it when a required field is empty.
    pub(crate) fn commit_mcp_fill(
        &mut self,
        active: ActivePromptVarFill,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // Holding the key must not send the server's text when the reply arrives.
        ApprovalKeyGuard::update(cx, ApprovalKeyGuard::ignore_enter_until_release);
        let values = active.values(cx);
        let missing = active
            .fields
            .iter()
            .position(|field| field.required && !values.contains_key(&field.name));
        if let Some(idx) = missing {
            self.state.push_notification(
                NotificationLevel::Warning,
                "Missing argument",
                format!("`{}` is required.", active.fields[idx].name),
            );
            active.inputs[idx].update(cx, |s, cx| s.focus(window, cx));
            self.active_prompt_vars = Some(active);
            cx.notify();
            return;
        }
        match active.source {
            FillSource::Template(_) => {}
            FillSource::McpPrompt { prompt, .. } => self.request_mcp_prompt(prompt, values),
            FillSource::McpResourceTemplate { template, .. } => {
                if let Some(uri) = expand_uri_template(&template.uri_template, &values) {
                    self.request_mcp_resource(template.server_id, uri);
                }
            }
        }
        self.composer_input.update(cx, |s, cx| s.focus(window, cx));
        cx.notify();
    }

    fn track_mcp_request(&mut self, label: String) -> McpRequestId {
        let id = McpRequestId::new();
        self.state
            .pending_mcp_requests
            .push(PendingMcpRequest { id, label });
        id
    }

    fn request_mcp_prompt(&mut self, prompt: McpPromptSpec, arguments: BTreeMap<String, String>) {
        let server = self.state.mcp_server_name(&prompt.server_id);
        let request_id = self.track_mcp_request(format!("{server}: {}", prompt.name));
        self.emit_command(AppCommand::GetMcpPrompt {
            request_id,
            server_id: prompt.server_id,
            name: prompt.name,
            arguments,
        });
    }

    /// Reads a resource unless the same one is already on its way.
    pub(crate) fn request_mcp_resource(&mut self, server_id: String, uri: String) {
        let label = format!("{}: {uri}", self.state.mcp_server_name(&server_id));
        if self
            .state
            .pending_mcp_requests
            .iter()
            .any(|pending| pending.label == label)
        {
            return;
        }
        let request_id = self.track_mcp_request(label);
        self.emit_command(AppCommand::ReadMcpResource {
            request_id,
            server_id,
            uri,
        });
    }

    fn schedule_fill_completion(&mut self, field: usize, cx: &mut Context<Self>) {
        let Some(active) = self.active_prompt_vars.as_mut() else {
            return;
        };
        active.suggestions = None;
        active.pending_completion = None;
        active.completion_debounce = None;
        let supported = active
            .source
            .completion_target()
            .is_some_and(|(server_id, _)| {
                self.state
                    .mcp_catalog
                    .completion_server_ids
                    .iter()
                    .any(|id| id == server_id)
            });
        if supported {
            // Replacing the task cancels the previous wait.
            active.completion_debounce = Some(cx.spawn(async move |this, cx| {
                cx.background_executor().timer(COMPLETION_DEBOUNCE).await;
                let _ = this.update(cx, |view, cx| view.request_fill_completion(field, cx));
            }));
        }
        cx.notify();
    }

    fn request_fill_completion(&mut self, field: usize, cx: &mut Context<Self>) {
        let Some(active) = self.active_prompt_vars.as_mut() else {
            return;
        };
        let mut context = active.values(cx);
        let Some(argument_name) = active.fields.get(field).map(|f| f.name.clone()) else {
            return;
        };
        let value = context.remove(&argument_name).unwrap_or_default();
        let Some((server_id, reference)) = active.source.completion_target() else {
            return;
        };
        let server_id = server_id.to_owned();
        let request_id = McpRequestId::new();
        active.pending_completion = Some((request_id, field));
        self.emit_command(AppCommand::CompleteMcpArgument {
            request_id,
            server_id,
            reference,
            argument_name,
            value,
            context,
        });
    }

    /// Moves the highlighted suggestion. Returns `false` when there are none.
    pub(crate) fn move_fill_suggestion(&mut self, delta: isize, cx: &mut Context<Self>) -> bool {
        let Some(suggestions) = self
            .active_prompt_vars
            .as_mut()
            .and_then(|active| active.suggestions.as_mut())
        else {
            return false;
        };
        let len = suggestions.values.len() as isize;
        let next = match suggestions.selected {
            Some(current) => (current as isize + delta).rem_euclid(len),
            None if delta > 0 => 0,
            None => len - 1,
        };
        suggestions.selected = Some(next as usize);
        cx.notify();
        true
    }

    /// Fills in the highlighted suggestion. Returns `false` when none is highlighted.
    pub(crate) fn accept_selected_fill_suggestion(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let selected = self
            .active_prompt_vars
            .as_ref()
            .and_then(|active| active.suggestions.as_ref()?.selected);
        let Some(idx) = selected else {
            return false;
        };
        self.accept_fill_suggestion(idx, window, cx);
        true
    }

    pub(crate) fn accept_fill_suggestion(
        &mut self,
        idx: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(active) = self.active_prompt_vars.as_mut() else {
            return;
        };
        let Some(mut suggestions) = active.suggestions.take() else {
            return;
        };
        if idx < suggestions.values.len()
            && let Some(input) = active.inputs.get(suggestions.field)
        {
            let value = suggestions.values.swap_remove(idx);
            input.update(cx, |s, cx| {
                s.set_value(value, window, cx);
                s.focus(window, cx);
            });
        }
        cx.notify();
    }

    /// Applies replies to this window's MCP requests and hands back other events.
    pub(crate) fn apply_mcp_context_event(
        &mut self,
        event: CoreEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<CoreEvent> {
        if let CoreEvent::McpContextReady {
            request_id,
            composer_text: Some(_),
            ..
        } = &event
            && self
                .state
                .pending_mcp_requests
                .iter()
                .any(|pending| pending.id == *request_id)
            && self.is_composing_in_composer(window, cx)
        {
            // The request stays pending, so an edit that starts in the meantime
            // still moves it to the right draft.
            self.held_mcp_replies.push(event);
            return None;
        }
        match event {
            CoreEvent::McpContextReady {
                request_id,
                composer_text,
                mut attachments,
                warnings,
            } => {
                let label = if let Some(label) = self.state.take_mcp_request(request_id) {
                    for attachment in attachments {
                        self.state.attach_to_composer(attachment);
                    }
                    if let Some(text) = composer_text {
                        self.append_to_composer(&text, window, cx);
                    }
                    label
                } else {
                    // Edit & Branch may hold the composer that asked for this reply.
                    self.state.add_mcp_reply_to_stashed_draft(
                        request_id,
                        composer_text.as_deref(),
                        &mut attachments,
                    )?
                };
                if !warnings.is_empty() {
                    self.state.push_notification(
                        NotificationLevel::Warning,
                        notification_title(&label),
                        warnings.join("\n"),
                    );
                }
            }
            CoreEvent::McpContextFailed { request_id, error } => {
                let label = self.state.take_mcp_request(request_id).or_else(|| {
                    self.state
                        .add_mcp_reply_to_stashed_draft(request_id, None, &mut Vec::new())
                })?;
                self.state.push_notification(
                    NotificationLevel::Warning,
                    notification_title(&label),
                    error,
                );
            }
            CoreEvent::McpCompletionsReady { request_id, values } => {
                let active = self.active_prompt_vars.as_mut()?;
                let (_, field) = active
                    .pending_completion
                    .take_if(|(pending, _)| *pending == request_id)?;
                let current = active.inputs.get(field)?.read(cx).value();
                let values: Vec<String> = values
                    .into_iter()
                    .filter(|value| *value != current.as_ref())
                    .take(MAX_VISIBLE_SUGGESTIONS)
                    .collect();
                active.suggestions = (!values.is_empty()).then_some(FillSuggestions {
                    field,
                    values,
                    selected: None,
                });
            }
            other => return Some(other),
        }
        cx.notify();
        None
    }

    /// Whether the user is composing a character with an input method. An edit
    /// at that moment would land inside the composition and end it.
    fn is_composing_in_composer(&self, window: &Window, cx: &gpui_kit::App) -> bool {
        let composer = self.composer_input.read(cx);
        composer.is_composing() && composer.focus_handle(cx).is_focused(window)
    }

    /// Applies the replies held back during a composition once it has ended.
    /// Called whenever the composer changes.
    pub(crate) fn apply_held_mcp_replies(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.held_mcp_replies.is_empty() || self.is_composing_in_composer(window, cx) {
            return;
        }
        for reply in std::mem::take(&mut self.held_mcp_replies) {
            // `None`: every held event is a reply that is handled there.
            let _ = self.apply_mcp_context_event(reply, window, cx);
        }
    }

    /// Adds prompt text below whatever was typed while the request was running.
    ///
    /// The reply can arrive at any moment, so the draft, the selection, and the
    /// focus stay as the user left them. In an empty composer the caret goes
    /// below the text, because typing in front of it would break its label.
    fn append_to_composer(&mut self, text: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.composer_input.update(cx, |input, cx| {
            if input.is_composing() {
                // The focus has left the composer, which leaves the mark behind.
                input.unmark_text(window, cx);
            }
            let current = input.value();
            if current.is_empty() {
                input.insert(format!("{text}\n\n"), window, cx);
                return;
            }
            let selections = input.selections();
            input.set_selected_range(current.len()..current.len(), cx);
            input.insert(text_below_draft(&current, text), window, cx);
            input.set_selections(selections, cx);
        });
    }
}
