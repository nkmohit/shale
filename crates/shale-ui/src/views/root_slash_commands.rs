//! Slash commands, prompt templates and the form for their variables.

use std::collections::BTreeMap;

use gpui_kit::component::input::TextareaState;
use gpui_kit::{AppContext as _, Context, Focusable, Window};
use shale_core::{
    AppCommand, NotificationLevel, PromptBuiltinContext, PromptTemplate, PromptVariable,
    RenderedPrompt, parse_slash_invocation,
};

use super::approval_keys::ApprovalKeyGuard;
use super::mcp_context::{ActivePromptVarFill, FillField, FillSource};
use crate::state::{AppMode, SendMode, SettingsTab, SlashMenuItem};

use super::{ShaleRootView, SlashSubmission, composer};

/// Picks the field of `asked` that takes the text of a `/command text` line: the first one
/// without a default, or else the first one.
fn argument_field(asked: &[PromptVariable]) -> Option<&PromptVariable> {
    asked
        .iter()
        .filter(|v| v.default_value.is_none())
        // The template's own fields come before built-ins that happen to have no value.
        .min_by_key(|v| v.is_builtin)
        .or(asked.first())
}

/// Picks the field that takes the text of a `/command text` line. `asked` are the variables that
/// need the user when the clipboard has text, so that the choice does not depend on the clipboard
/// and [`ShaleRootView::template_draft_hint`] can name it.
fn typed_text_field(template: &PromptTemplate, asked: &[PromptVariable]) -> Option<PromptVariable> {
    argument_field(asked).cloned().or_else(|| {
        let mut variables = template.variables().into_iter();
        variables.find(|v| v.name == "clipboard")
    })
}

fn uses_clipboard(template: &PromptTemplate) -> bool {
    template.variables().iter().any(|v| v.name == "clipboard")
}

/// Puts a default value on one line and cuts it to a length that fits the composer hint.
fn shorten_for_hint(value: &str) -> String {
    const MAX_CHARS: usize = 40;
    let line = value.split_whitespace().collect::<Vec<_>>().join(" ");
    if line.chars().count() <= MAX_CHARS {
        return line;
    }
    let start: String = line.chars().take(MAX_CHARS).collect();
    format!("{}…", start.trim_end())
}

impl ShaleRootView {
    /// Builds the built-in values that `template` uses. The clipboard is read only when the
    /// template contains `{{clipboard}}`.
    ///
    /// `selection` never has a value here, so the variable strip asks for it.
    pub(crate) fn build_prompt_builtin_context(
        &self,
        template: &PromptTemplate,
        cx: &gpui_kit::App,
    ) -> PromptBuiltinContext {
        let clipboard = uses_clipboard(template)
            .then(|| cx.read_from_clipboard())
            .flatten()
            .and_then(|item| item.text())
            .filter(|s| !s.is_empty());
        PromptBuiltinContext {
            clipboard,
            ..self.prompt_builtins_without_clipboard()
        }
    }

    fn prompt_builtins_without_clipboard(&self) -> PromptBuiltinContext {
        let model = (!self.state.active_model_id.trim().is_empty())
            .then(|| self.state.active_model_id.clone());
        PromptBuiltinContext {
            clipboard: None,
            date: Some(self.state.format_prompt_date(chrono::Utc::now())),
            model,
            selection: None,
        }
    }

    /// Moves selection inside the inline Composer `/` slash command menu.
    pub(crate) fn move_slash_selection(&mut self, delta: isize, cx: &mut Context<Self>) {
        let val = self.composer_input.read(cx).value();
        let len = self.state.filtered_slash_menu_items(&val).len();
        if len == 0 {
            self.state.slash_menu_open = false;
            self.state.slash_menu_selected = 0;
            return;
        }
        self.state.slash_menu_selected = if self.state.slash_menu_enter_applies(&val) {
            let cur = self.state.slash_menu_selected.min(len - 1) as isize;
            (cur + delta).rem_euclid(len as isize) as usize
        } else if delta > 0 {
            // Nothing is highlighted yet, so the first press highlights an end of the list.
            0
        } else {
            len - 1
        };
        self.state.slash_menu_navigated = true;
        cx.notify();
    }

    /// Puts a filled-in template into the composer for the user to review and send.
    fn insert_expanded_prompt(
        &mut self,
        command: &str,
        rendered: RenderedPrompt,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !rendered.is_complete() {
            let missing = rendered
                .unresolved_variables
                .iter()
                .map(|name| format!("{{{{{name}}}}}"))
                .collect::<Vec<_>>()
                .join(", ");
            self.state.push_notification(
                NotificationLevel::Warning,
                "Template has empty fields",
                format!("{command} still contains {missing}. Replace it before you send."),
            );
        }
        self.plain_text_draft = Some(rendered.text.trim().to_owned());
        // Holding the key must not send the prompt before the user could read it.
        ApprovalKeyGuard::update(cx, ApprovalKeyGuard::ignore_enter_until_release);
        self.replace_composer_text_undoably(rendered.text, window, cx);
        self.composer_input.update(cx, |s, cx| s.focus(window, cx));
        cx.notify();
    }

    /// Marks the current draft as plain text: sending it does not run a template, even when its
    /// first word is a template command. Any later change to the text ends this.
    pub(crate) fn keep_draft_as_text(&mut self, cx: &mut Context<Self>) {
        self.plain_text_draft = Some(self.composer_input.read(cx).value().trim().to_owned());
        cx.notify();
    }

    /// Describes what sending `draft` does when its first word runs a template, or returns `None`
    /// when `draft` is sent as typed or the command picker already shows the choice.
    pub(crate) fn template_draft_hint(&self, draft: &str, cx: &gpui_kit::App) -> Option<String> {
        let draft = draft.trim();
        if self.state.slash_menu_open || self.plain_text_draft.as_deref() == Some(draft) {
            return None;
        }
        let (command, argument) = parse_slash_invocation(draft)?;
        let template = self.state.prompt_library.get(&command)?;
        // Assumes that there is clipboard text: reading it on every frame would be slow.
        let builtins = PromptBuiltinContext {
            clipboard: Some(String::new()),
            ..self.prompt_builtins_without_clipboard()
        };
        let asked = template.variables_to_ask(&builtins);
        let field = typed_text_field(template, &asked).filter(|_| !argument.is_empty());
        if field.is_none() && !argument.is_empty() {
            return Some(format!(
                "{command} has no field for your text. Esc keeps your line as text."
            ));
        }
        let mut verb = "opens";
        let mut details = String::new();
        if let Some(field) = field {
            let mut others = asked.iter().filter(|v| v.name != field.name);
            if field.default_value.is_none()
                && others.all(|v| v.default_value.is_some())
                && !uses_clipboard(template)
            {
                verb = "sends";
            }
            // Includes built-ins that have no value, such as `{{selection|none}}`.
            let defaults = template.variables().into_iter().filter_map(|v| {
                if v.name == field.name || (v.is_builtin && builtins.get(&v.name).is_some()) {
                    return None;
                }
                let default = v.default_value.as_deref()?;
                Some(format!(", {}: {}", v.name, shorten_for_hint(default)))
            });
            details = format!(
                " ({}: your text{})",
                field.name,
                defaults.collect::<String>()
            );
        }
        Some(match self.send_key_label(cx) {
            Some(send_key) => {
                format!("{send_key} {verb} {command}{details}. Esc keeps your line as text.")
            }
            None => format!(
                "Send shortcut is unbound for {command}{details}. Esc keeps your line as text."
            ),
        })
    }

    /// Returns the key that sends the composer in the current send mode, or `None` if unbound.
    pub(crate) fn send_key_label(&self, cx: &gpui_kit::App) -> Option<String> {
        match self.state.send_mode {
            SendMode::EnterSends => Some("Enter".to_owned()),
            SendMode::ModEnterSends => {
                crate::actions::live_shortcut_label(cx, &crate::actions::SendPrompt)
            }
        }
    }

    /// Counts one use of the template behind `command`.
    pub(super) fn record_prompt_use(&mut self, command: String) {
        self.state.prompt_library.record_use(&command);
        self.emit_command(AppCommand::RecordPromptTemplateUse { command });
    }

    /// Runs a template that got no text: inserts it, or opens the strip when it has fields.
    /// `typed_line` is what the user typed to run it.
    fn run_prompt_template(
        &mut self,
        template: PromptTemplate,
        typed_line: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let builtins = self.build_prompt_builtin_context(&template, cx);
        if template.variables_to_ask(&builtins).is_empty() {
            self.record_prompt_use(template.command.clone());
            let rendered = template.render_with_context(&BTreeMap::new(), &builtins);
            self.insert_expanded_prompt(&template.command, rendered, window, cx);
        } else {
            self.open_prompt_var_fill(template, builtins, &BTreeMap::new(), typed_line, window, cx);
        }
    }

    /// Decides what sending `content` does when it may be a `/command text` line.
    ///
    /// The text fills the first field without a default, and the prompt is sent if that was the
    /// only one. Otherwise the strip opens so the user can check or complete the fields. It also
    /// opens when the template uses the clipboard, whose text the user has not seen yet. That does
    /// not depend on what was copied, so that [`Self::template_draft_hint`] is always right.
    pub(super) fn resolve_slash_submission(
        &mut self,
        content: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> SlashSubmission {
        if self.plain_text_draft.as_deref() == Some(content) {
            return SlashSubmission::AsTyped;
        }
        let Some((command, argument)) = parse_slash_invocation(content) else {
            return SlashSubmission::AsTyped;
        };
        let Some(template) = self.state.prompt_library.get(&command).cloned() else {
            return SlashSubmission::AsTyped;
        };
        self.state.slash_menu_open = false;
        if argument.is_empty() {
            self.run_prompt_template(template, content.to_owned(), window, cx);
            return SlashSubmission::Handled;
        }

        let mut builtins = self.build_prompt_builtin_context(&template, cx);
        // As a value instead of a built-in, the clipboard text gets a field of its own.
        let copied = builtins.clipboard.replace(String::new());
        let asked = template.variables_to_ask(&builtins);
        builtins.clipboard = None;
        let Some(field) = typed_text_field(&template, &asked) else {
            self.state.push_notification(
                NotificationLevel::Warning,
                "Message not sent",
                format!("{command} has no field for the text after it. Send {command} alone, or add a {{{{field}}}} to the template."),
            );
            cx.notify();
            return SlashSubmission::Handled;
        };
        let mut values = BTreeMap::from([(field.name.clone(), argument.to_owned())]);
        let clipboard = template
            .variables()
            .into_iter()
            .find(|v| v.name == "clipboard");
        let uses_clipboard = clipboard.is_some();
        if let Some(text) = clipboard.and_then(|v| copied.or(v.default_value)) {
            values.entry("clipboard".to_owned()).or_insert(text);
        }
        let rendered = template.render_with_context(&values, &builtins);
        if field.default_value.is_none() && !uses_clipboard && rendered.is_complete() {
            return SlashSubmission::Expanded {
                command,
                text: rendered.text.trim().to_owned(),
            };
        }
        self.open_prompt_var_fill(template, builtins, &values, content.to_owned(), window, cx);
        SlashSubmission::Handled
    }

    /// Opens the inline template variable fill strip inside the Composer card, with `values`
    /// already filled in, and counts one use of the template.
    ///
    /// Does nothing but tell the user when another template still holds text they typed.
    fn open_prompt_var_fill(
        &mut self,
        template: PromptTemplate,
        builtins: PromptBuiltinContext,
        values: &BTreeMap<String, String>,
        typed_line: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(open_command) = self.edited_prompt_var_command(cx) {
            self.state.push_notification(
                NotificationLevel::Warning,
                "Another template is open",
                format!(
                    "Insert or cancel {open_command} before you open {}.",
                    template.command
                ),
            );
            cx.notify();
            return;
        }
        self.record_prompt_use(template.command.clone());
        let mut variables = template.variables();
        let asked = template.variables_to_ask(&builtins);
        variables.retain(|v| values.contains_key(&v.name) || asked.contains(v));
        let mut inputs = Vec::with_capacity(variables.len());
        for var in &variables {
            let placeholder = match &var.default_value {
                Some(def) if !def.is_empty() => format!("{} (default: {def})", var.name),
                _ => var.name.clone(),
            };
            let initial_value = values
                .get(&var.name)
                .or(var.default_value.as_ref())
                .cloned()
                .unwrap_or_default();
            // Multi-line, because a single-line input drops the line breaks of pasted code.
            let input = cx.new(|cx| {
                let mut s = TextareaState::new(window, cx)
                    .placeholder(placeholder)
                    .auto_grow(1, composer::PROMPT_VAR_FIELD_MAX_ROWS)
                    .soft_wrap(true);
                if !initial_value.is_empty() {
                    s = s.default_value(initial_value);
                }
                s
            });
            inputs.push(input);
        }

        // Skip a field that `/command text` already filled.
        let first_to_fill = variables
            .iter()
            .position(|v| !values.contains_key(&v.name))
            .unwrap_or(0);
        if let Some(input) = inputs.get(first_to_fill) {
            input.update(cx, |s, cx| s.focus(window, cx));
        }

        self.replace_composer_text_undoably(String::new(), window, cx);
        // Holding the key must not insert the fields before the user could check them.
        ApprovalKeyGuard::update(cx, ApprovalKeyGuard::ignore_enter_until_release);
        let fields = variables
            .into_iter()
            .map(|var| FillField {
                name: var.name,
                required: false,
                default_value: var.default_value,
            })
            .collect();
        let mut form = ActivePromptVarFill::new(FillSource::Template(template), fields, inputs);
        form.builtins = builtins;
        form.typed_line = typed_line;
        self.active_prompt_vars = Some(form);
        cx.notify();
    }

    /// Returns the command of the open template when one of its fields holds text that is not
    /// just the field's default.
    fn edited_prompt_var_command(&self, cx: &gpui_kit::App) -> Option<String> {
        let active = self.active_prompt_vars.as_ref()?;
        let edited = active
            .fields
            .iter()
            .zip(&active.inputs)
            .any(|(field, input)| {
                let value = input.read(cx).value();
                !value.is_empty() && field.default_value.as_deref() != Some(value.as_ref())
            });
        edited.then(|| active.source.label().to_owned())
    }

    /// Moves focus between inline template variable inputs (`Tab` / `Shift+Tab`).
    pub(crate) fn cycle_prompt_var_focus(
        &mut self,
        reverse: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(ref active) = self.active_prompt_vars else {
            return;
        };
        let len = active.inputs.len();
        if len == 0 {
            return;
        }
        let current = active
            .inputs
            .iter()
            .position(|input| input.read(cx).focus_handle(cx).is_focused(window));
        let next = match current {
            Some(idx) if reverse => (idx + len - 1) % len,
            Some(idx) => (idx + 1) % len,
            None => 0,
        };
        if let Some(target) = active.inputs.get(next) {
            target.update(cx, |s, cx| s.focus(window, cx));
        }
        cx.notify();
    }

    /// Expands the active template with filled variable values + built-ins into `composer_input`,
    /// above any text typed there while the strip was open.
    pub(crate) fn commit_prompt_var_fill(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(mut active) = self.active_prompt_vars.take() else {
            return;
        };
        // The model may have changed while the strip was open, for example with the chat.
        let current_model = self.prompt_builtins_without_clipboard().model;
        if active.builtins.model.is_some() && current_model.is_some() {
            active.builtins.model = current_model;
        }
        let FillSource::Template(ref template) = active.source else {
            self.commit_mcp_fill(active, window, cx);
            return;
        };
        let mut rendered = template.render_with_context(&active.values(cx), &active.builtins);
        let draft = self.composer_input.read(cx).value();
        if !draft.trim().is_empty() {
            rendered.text = format!("{}\n\n{draft}", rendered.text.trim_end());
        }
        self.insert_expanded_prompt(&template.command, rendered, window, cx);
    }

    /// Cancels the inline template variable fill strip and refocuses `composer_input`, putting
    /// back the `/command text` line that opened it. Text typed into the composer meanwhile stays
    /// below that line. A command alone is not worth putting in front of it.
    pub(crate) fn cancel_prompt_var_fill(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let typed_line = self
            .active_prompt_vars
            .take()
            .map(|active| active.typed_line)
            .unwrap_or_default();
        let draft = self.composer_input.read(cx).value();
        let restored = if draft.trim().is_empty() {
            (!typed_line.is_empty()).then_some(typed_line)
        } else {
            typed_line
                .trim()
                .contains(char::is_whitespace)
                .then(|| format!("{typed_line}\n\n{draft}"))
        };
        if let Some(text) = restored {
            self.replace_composer_text_undoably(text, window, cx);
        }
        self.composer_input.update(cx, |s, cx| s.focus(window, cx));
        cx.notify();
    }

    /// Returns `true` when keyboard focus is inside one of the active inline prompt-variable inputs.
    pub(crate) fn is_prompt_var_input_focused(&self, window: &Window, cx: &Context<Self>) -> bool {
        self.active_prompt_vars.as_ref().is_some_and(|active| {
            active
                .inputs
                .iter()
                .any(|input| input.read(cx).focus_handle(cx).is_focused(window))
        })
    }

    /// Applies the currently highlighted inline `/` slash command or prompt template.
    pub(crate) fn apply_selected_slash_command(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let val = self.composer_input.read(cx).value();
        let items = self.state.filtered_slash_menu_items(&val);
        if items.is_empty() {
            self.state.slash_menu_open = false;
            return;
        }
        let idx = self.state.slash_menu_selected.min(items.len() - 1);
        let item = items[idx].clone();
        self.state.slash_menu_open = false;
        self.state.slash_menu_selected = 0;
        // A held key would go on to send an attachment, or the draft that a command brings back.
        ApprovalKeyGuard::update(cx, ApprovalKeyGuard::ignore_enter_until_release);

        match item {
            SlashMenuItem::Action(cmd) => {
                self.replace_composer_text_undoably(String::new(), window, cx);
                match cmd.name {
                    "/fork" => {
                        if let Some(tree) = self.state.active_tree.as_ref() {
                            let conv = tree.conversation();
                            if let Some(leaf_id) = conv.active_leaf {
                                self.emit_command(AppCommand::ForkConversation {
                                    conversation_id: conv.id,
                                    pivot_message_id: leaf_id,
                                    new_title: None,
                                });
                            } else {
                                self.state.push_notification(
                                    NotificationLevel::Warning,
                                    "Nothing to duplicate",
                                    "Send at least one message before duplicating.",
                                );
                            }
                        } else {
                            self.state.push_notification(
                                NotificationLevel::Warning,
                                "No active chat",
                                "Open or start a chat before running /fork.",
                            );
                        }
                    }
                    "/arena" => self.set_mode(AppMode::Arena, window, cx),
                    // Takes an argument, so leave the command in the composer.
                    "/image" => self.composer_input.update(cx, |s, cx| {
                        s.set_value("/image ", window, cx);
                        s.focus(window, cx);
                    }),
                    "/system" => self.toggle_system_prompt_editor(window, cx),
                    "/export" => {
                        self.state.settings_tab = SettingsTab::Data;
                        self.set_mode(AppMode::Settings, window, cx);
                    }
                    "/theme" => self.cycle_builtin_theme(cx),
                    "/clear" => self.create_new_chat(window, cx),
                    _ => {}
                }
            }
            SlashMenuItem::McpPrompt(item) => self.begin_mcp_prompt(item.prompt, window, cx),
            SlashMenuItem::Prompt(tpl) => {
                self.run_prompt_template(tpl, val.to_string(), window, cx);
            }
        }
        cx.notify();
    }
}
