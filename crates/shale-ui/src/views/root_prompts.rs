//! Editor of the prompt library, with its import and export.

use gpui_kit::{Context, Window};
use shale_core::{AppCommand, NotificationLevel, PromptCategory, PromptImportMode, PromptTemplate};

use super::ShaleRootView;

impl ShaleRootView {
    /// Resets the Settings -> Prompts editor form to "create new prompt template" mode.
    pub(crate) fn reset_prompt_editor(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.editing_prompt_id = None;
        self.prompt_editor_category = PromptCategory::Custom;
        if let Some(inputs) = &self.prompt_editor_inputs {
            inputs.cmd.update(cx, |s, cx| s.set_value("", window, cx));
            inputs.title.update(cx, |s, cx| s.set_value("", window, cx));
            inputs.desc.update(cx, |s, cx| s.set_value("", window, cx));
            inputs.body.update(cx, |s, cx| s.set_value("", window, cx));
        }
        cx.notify();
    }

    /// Loads an existing [`PromptTemplate`] into the Settings -> Prompts editor form.
    pub(crate) fn start_edit_prompt(
        &mut self,
        tpl: &PromptTemplate,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.editing_prompt_id = Some(tpl.id.clone());
        self.prompt_editor_category = tpl.category;
        self.ensure_prompt_editor_inputs(window, cx);
        #[expect(clippy::expect_used, reason = "the call above creates it")]
        let inputs = self
            .prompt_editor_inputs
            .as_ref()
            .expect("prompt editor inputs initialized");
        inputs
            .cmd
            .update(cx, |s, cx| s.set_value(tpl.command.clone(), window, cx));
        inputs
            .title
            .update(cx, |s, cx| s.set_value(tpl.title.clone(), window, cx));
        inputs
            .desc
            .update(cx, |s, cx| s.set_value(tpl.description.clone(), window, cx));
        inputs
            .body
            .update(cx, |s, cx| s.set_value(tpl.body.clone(), window, cx));
        inputs.title.update(cx, |s, cx| s.focus(window, cx));
        cx.notify();
    }

    /// Validates and saves the current Settings -> Prompts editor form via [`AppCommand::SavePromptTemplate`].
    pub(crate) fn submit_save_prompt_template(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.ensure_prompt_editor_inputs(window, cx);
        #[expect(clippy::expect_used, reason = "the call above creates it")]
        let inputs = self
            .prompt_editor_inputs
            .as_ref()
            .expect("prompt editor inputs initialized");
        let cmd = inputs.cmd.read(cx).value().trim().to_owned();
        let title = inputs.title.read(cx).value().trim().to_owned();
        let desc = inputs.desc.read(cx).value().trim().to_owned();
        let body = inputs.body.read(cx).value().trim().to_owned();

        let mut tpl = PromptTemplate::new(cmd, title, body);
        if let Some(ref existing_id) = self.editing_prompt_id {
            tpl.id = existing_id.clone();
            if let Some(prev) = self
                .state
                .prompt_library
                .all()
                .iter()
                .find(|t| &t.id == existing_id)
            {
                tpl.use_count = prev.use_count;
                tpl.is_builtin = prev.is_builtin;
                tpl.is_global = prev.is_global;
                tpl.tags = prev.tags.clone();
            }
        } else {
            if self.state.prompt_library.get(&tpl.command).is_some() {
                self.state.push_notification(
                    NotificationLevel::Warning,
                    "Duplicate slash command",
                    format!(
                        "{} is already in use. Edit the existing template or choose a different command.",
                        tpl.command
                    ),
                );
                cx.notify();
                return;
            }
            tpl.id = self
                .state
                .prompt_library
                .allocate_unique_id("custom", tpl.slug(), None);
        }
        tpl.description = desc;
        tpl.category = self.prompt_editor_category;

        if let Err(err) = tpl.validate() {
            self.state.push_notification(
                NotificationLevel::Warning,
                "Invalid prompt template",
                err.to_string(),
            );
            cx.notify();
            return;
        }
        let saved_cmd = tpl.command.clone();
        if let Err(err) = self.state.prompt_library.upsert(tpl.clone()) {
            self.state.push_notification(
                NotificationLevel::Warning,
                "Invalid prompt template",
                err.to_string(),
            );
            cx.notify();
            return;
        }
        self.emit_command(AppCommand::SavePromptTemplate { template: tpl });
        self.reset_prompt_editor(window, cx);
        self.state.push_notification(
            NotificationLevel::Success,
            "Prompt template saved",
            format!("Saved {saved_cmd} to prompt library."),
        );
        cx.notify();
    }

    /// Exports the current prompt library to JSON in the Settings -> Prompts IO textarea and clipboard.
    pub(crate) fn export_prompts_to_json(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        match self.state.prompt_library.export_json() {
            Ok(json) => {
                cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string(json.clone()));
                self.ensure_prompt_editor_inputs(window, cx);
                if let Some(inputs) = &self.prompt_editor_inputs {
                    inputs
                        .json_io
                        .update(cx, |s, cx| s.set_value(json, window, cx));
                }
                self.state.push_notification(
                    NotificationLevel::Success,
                    "Prompt library exported",
                    "Versioned JSON copied to clipboard and shown below.",
                );
            }
            Err(err) => {
                self.state.push_notification(
                    NotificationLevel::Error,
                    "Export failed",
                    err.to_string(),
                );
            }
        }
        cx.notify();
    }

    /// Imports prompt templates from the Settings -> Prompts IO textarea via [`AppCommand::ImportPromptTemplates`].
    pub(crate) fn import_prompts_from_json(
        &mut self,
        mode: PromptImportMode,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.ensure_prompt_editor_inputs(window, cx);
        #[expect(clippy::expect_used, reason = "the call above creates it")]
        let json_io = self
            .prompt_editor_inputs
            .as_ref()
            .expect("prompt editor inputs initialized")
            .json_io
            .clone();
        let raw = json_io.read(cx).value().trim().to_owned();
        if raw.is_empty() {
            self.state.push_notification(
                NotificationLevel::Warning,
                "Import JSON required",
                "Paste a PromptLibraryExport JSON payload before importing.",
            );
            cx.notify();
            return;
        }
        match self.state.prompt_library.import_json(&raw, mode) {
            Ok(_report) => {
                // Engine emits the authoritative "Prompt Library Imported" toast after SQLite persistence.
                self.emit_command(AppCommand::ImportPromptTemplates { json: raw, mode });
                json_io.update(cx, |s, cx| s.set_value("", window, cx));
            }
            Err(err) => {
                self.state.push_notification(
                    NotificationLevel::Error,
                    "Invalid prompt JSON",
                    err.to_string(),
                );
            }
        }
        cx.notify();
    }
}
