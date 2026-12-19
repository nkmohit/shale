//! Slash commands, prompt template variable fill, `@mention` completion, attachments, drop, and paste.

use std::collections::BTreeMap;

use gpui_kit::component::input::InputState;
use gpui_kit::{AppContext as _, Context, Focusable as _, Window};
use shale_core::{
    AppCommand, Attachment, AttachmentId, AttachmentKind, MentionCategory, NotificationLevel,
    PromptBuiltinContext, PromptTemplate, decode_base64_utf8, encode_base64, parse_mention_trigger,
    strip_mention_trigger,
};

use crate::state::{AppMode, MentionEntry, SettingsTab, SlashMenuItem};

use super::{ActivePromptVarFill, ShaleRootView};

impl ShaleRootView {
    /// Builds runtime built-in context (`date`, `model`, `clipboard`) for template expansion.
    pub(crate) fn build_prompt_builtin_context(&self, cx: &gpui_kit::App) -> PromptBuiltinContext {
        let clipboard = cx
            .read_from_clipboard()
            .and_then(|item| item.text())
            .filter(|s| !s.is_empty());
        let date = chrono::Utc::now().format("%Y-%m-%d").to_string();
        let model = (!self.state.active_model_id.trim().is_empty())
            .then(|| self.state.active_model_id.clone());
        PromptBuiltinContext {
            clipboard,
            date: Some(date),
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
        let cur = self.state.slash_menu_selected.min(len - 1) as isize;
        self.state.slash_menu_selected = (cur + delta).rem_euclid(len as isize) as usize;
        cx.notify();
    }

    /// Opens the inline template variable fill strip inside the Composer card.
    pub(crate) fn open_prompt_var_fill(
        &mut self,
        template: PromptTemplate,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let variables = template.user_variables();
        if variables.is_empty() {
            let builtins = self.build_prompt_builtin_context(cx);
            let rendered = template.render_with_context(&BTreeMap::new(), &builtins);
            self.composer_input.update(cx, |s, cx| {
                s.set_value(rendered.text, window, cx);
                s.focus(window, cx);
            });
            self.active_prompt_vars = None;
            cx.notify();
            return;
        }

        let mut inputs = Vec::with_capacity(variables.len());
        for var in &variables {
            let placeholder = match &var.default_value {
                Some(def) if !def.is_empty() => format!("{} (default: {def})", var.name),
                _ => var.name.clone(),
            };
            let default_val = var.default_value.clone().unwrap_or_default();
            let input = cx.new(|cx| {
                let mut s = InputState::new(window, cx).placeholder(placeholder);
                if !default_val.is_empty() {
                    s = s.default_value(default_val);
                }
                s
            });
            inputs.push(input);
        }

        if let Some(first) = inputs.first() {
            first.update(cx, |s, cx| s.focus(window, cx));
        }

        self.composer_input
            .update(cx, |s, cx| s.set_value("", window, cx));
        self.active_prompt_vars = Some(ActivePromptVarFill {
            template,
            variables,
            inputs,
        });
        cx.notify();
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

    /// Expands the active template with filled variable values + built-ins into `composer_input`.
    pub(crate) fn commit_prompt_var_fill(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(active) = self.active_prompt_vars.take() else {
            return;
        };
        let mut values = BTreeMap::new();
        for (var, input) in active.variables.iter().zip(active.inputs.iter()) {
            let val = input.read(cx).value().to_string();
            if !val.is_empty() {
                values.insert(var.name.clone(), val);
            }
        }
        let builtins = self.build_prompt_builtin_context(cx);
        let rendered = active.template.render_with_context(&values, &builtins);
        self.composer_input.update(cx, |s, cx| {
            s.set_value(rendered.text, window, cx);
            s.focus(window, cx);
        });
        cx.notify();
    }

    /// Cancels the inline template variable fill strip and refocuses `composer_input`.
    pub(crate) fn cancel_prompt_var_fill(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.active_prompt_vars = None;
        self.composer_input.update(cx, |s, cx| s.focus(window, cx));
        cx.notify();
    }

    /// Returns `true` when any modal overlay is currently open above the main workspace.
    pub(crate) fn has_modal_overlay_open(&self) -> bool {
        self.state.command_palette_open
            || self.state.global_search_open
            || self.state.quick_ask_open
            || self.state.model_picker_target.is_some()
            || self.state.keyboard_cheatsheet_open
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

        match item {
            SlashMenuItem::Action(cmd) => {
                self.composer_input
                    .update(cx, |s, cx| s.set_value("", window, cx));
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
                                    "Nothing to fork",
                                    "Send at least one message before forking.",
                                );
                            }
                        } else {
                            self.state.push_notification(
                                NotificationLevel::Warning,
                                "No active conversation",
                                "Open or start a conversation before running /fork.",
                            );
                        }
                    }
                    "/arena" => self.set_mode(AppMode::Arena, window, cx),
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
            SlashMenuItem::Prompt(tpl) => {
                let cmd_name = tpl.command.clone();
                self.state.prompt_library.record_use(&cmd_name);
                self.emit_command(AppCommand::RecordPromptTemplateUse { command: cmd_name });
                if tpl.user_variables().is_empty() {
                    let builtins = self.build_prompt_builtin_context(cx);
                    let rendered = tpl.render_with_context(&BTreeMap::new(), &builtins);
                    self.composer_input.update(cx, |s, cx| {
                        s.set_value(rendered.text, window, cx);
                        s.focus(window, cx);
                    });
                } else {
                    self.open_prompt_var_fill(tpl, window, cx);
                }
            }
        }
        cx.notify();
    }

    /// Re-evaluates the active `@` context mention trigger at `cursor_byte` in the composer draft.
    pub(crate) fn sync_mention_trigger(
        &mut self,
        draft: &str,
        cursor_byte: usize,
        _cx: &mut Context<Self>,
    ) {
        let Some(trigger) = parse_mention_trigger(draft, cursor_byte) else {
            self.state.mention_menu_open = false;
            self.state.mention_trigger = None;
            self.state.mention_selected = 0;
            self.state.knowledge_preview_hits.clear();
            return;
        };

        let category_changed = self
            .state
            .mention_trigger
            .as_ref()
            .is_none_or(|prev| prev.category != trigger.category);
        let filter_changed = self
            .state
            .mention_trigger
            .as_ref()
            .is_none_or(|prev| prev.filter != trigger.filter);

        self.state.mention_trigger = Some(trigger.clone());

        if trigger.category == Some(MentionCategory::Knowledge) {
            let trimmed = trigger.filter.trim();
            if trimmed.len() < 2 {
                self.state.knowledge_preview_hits.clear();
            } else if filter_changed || category_changed {
                self.emit_command(AppCommand::SearchKnowledgePreview {
                    query: trimmed.to_owned(),
                    folder_ids: Vec::new(),
                    limit: 8,
                });
            }
        } else if trigger.category == Some(MentionCategory::File)
            && (category_changed || self.state.indexed_files.is_empty())
            && !self.state.knowledge_folders.is_empty()
        {
            self.emit_command(AppCommand::ListIndexedFiles {
                query: trigger.filter.trim().to_owned(),
                limit: 50,
            });
        }

        let entries_len = self.state.mention_entries().len();
        self.state.mention_menu_open = true;
        if category_changed || self.state.mention_selected >= entries_len {
            self.state.mention_selected = 0;
        }
    }

    /// Moves selection inside the inline Composer `@` context mention popover.
    pub(crate) fn move_mention_selection(&mut self, delta: isize, cx: &mut Context<Self>) {
        let len = self.state.mention_entries().len();
        if len == 0 {
            self.state.mention_menu_open = false;
            self.state.mention_selected = 0;
            return;
        }
        let cur = self.state.mention_selected.min(len - 1) as isize;
        self.state.mention_selected = (cur + delta).rem_euclid(len as isize) as usize;
        cx.notify();
    }

    /// Accepts the currently highlighted `@` context mention entry.
    pub(crate) fn apply_selected_mention(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let entries = self.state.mention_entries();
        if entries.is_empty() {
            self.state.mention_menu_open = false;
            self.state.mention_trigger = None;
            return;
        }
        let idx = self.state.mention_selected.min(entries.len() - 1);
        let entry = entries[idx].clone();
        let val = self.composer_input.read(cx).value().to_string();
        let trigger = self.state.mention_trigger.clone();

        match entry {
            MentionEntry::SelectCategory(cat) => {
                if let Some(trig) = trigger {
                    let before = val.get(..trig.start_byte).unwrap_or("");
                    let after = val.get(trig.end_byte..).unwrap_or("");
                    let inserted = format!("{} ", cat.as_prefix());
                    let next_cursor_byte = before.len() + inserted.len();
                    let next = format!("{before}{inserted}{after}");
                    let pos = byte_offset_to_position(&next, next_cursor_byte);
                    self.composer_input.update(cx, |s, cx| {
                        s.set_value(next.clone(), window, cx);
                        s.set_cursor_position(pos, window, cx);
                    });
                    self.sync_mention_trigger(&next, next_cursor_byte, cx);
                }
                cx.notify();
            }
            MentionEntry::AttachIndexedFile(file) => {
                self.strip_active_mention_from_composer(&val, trigger.as_ref(), window, cx);
                self.emit_command(AppCommand::AttachFiles {
                    paths: vec![file.absolute_path],
                });
                cx.notify();
            }
            MentionEntry::BrowseFile => {
                self.strip_active_mention_from_composer(&val, trigger.as_ref(), window, cx);
                self.prompt_attach_files(window, cx);
                cx.notify();
            }
            MentionEntry::AttachKnowledgeFolder { folder_id, .. } => {
                self.strip_active_mention_from_composer(&val, trigger.as_ref(), window, cx);
                self.state.knowledge_rag_enabled = true;
                if let Some(folder) = self
                    .state
                    .knowledge_folders
                    .iter_mut()
                    .find(|f| f.id == folder_id)
                {
                    folder.enabled = true;
                }
                self.emit_command(AppCommand::ToggleKnowledgeFolder {
                    folder_id,
                    enabled: true,
                });
                cx.notify();
            }
            MentionEntry::AddLocalFolder => {
                self.strip_active_mention_from_composer(&val, trigger.as_ref(), window, cx);
                self.prompt_add_knowledge_folder(window, cx);
                cx.notify();
            }
            MentionEntry::AttachKnowledgePassage(hit) => {
                self.strip_active_mention_from_composer(&val, trigger.as_ref(), window, cx);
                let label = format!("{}:{}-{}", hit.relative_path, hit.start_line, hit.end_line);
                let body = format!("[{label}]\n{}", hit.excerpt);
                let size_bytes = body.len() as u64;
                self.state.composer_attachments.push(Attachment {
                    id: AttachmentId::new(),
                    name: label,
                    mime_type: "text/plain".into(),
                    kind: AttachmentKind::TextSnippet,
                    size_bytes,
                    path: Some(hit.relative_path),
                    data_base64: Some(encode_base64(body.as_bytes())),
                });
                cx.notify();
            }
            MentionEntry::FetchUrl(url) => {
                if url.trim().is_empty() {
                    return;
                }
                self.strip_active_mention_from_composer(&val, trigger.as_ref(), window, cx);
                if !self.state.pending_url_fetches.contains(&url) {
                    self.state.pending_url_fetches.push(url.clone());
                }
                self.emit_command(AppCommand::FetchUrlContext { url });
                cx.notify();
            }
        }
    }

    pub(super) fn strip_active_mention_from_composer(
        &mut self,
        current_val: &str,
        trigger: Option<&shale_core::MentionTrigger>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.state.mention_menu_open = false;
        self.state.mention_trigger = None;
        self.state.mention_selected = 0;
        self.state.knowledge_preview_hits.clear();
        if let Some(trig) = trigger {
            let (stripped, new_cursor_byte) = strip_mention_trigger(current_val, trig);
            let pos = byte_offset_to_position(&stripped, new_cursor_byte);
            self.composer_input.update(cx, |s, cx| {
                s.set_value(stripped, window, cx);
                s.set_cursor_position(pos, window, cx);
            });
        }
    }

    /// Opens the native OS file picker to attach one or more local files to the composer.
    pub(crate) fn prompt_attach_files(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        let rx = cx.prompt_for_paths(gpui_kit::PathPromptOptions {
            files: true,
            directories: false,
            multiple: true,
            prompt: Some("Attach files to message".into()),
        });
        cx.spawn(async move |weak, cx| {
            if let Ok(Ok(Some(paths))) = rx.await
                && !paths.is_empty()
            {
                let _ = weak.update(cx, |this, cx| {
                    this.handle_dropped_paths(paths, cx);
                });
            }
        })
        .detach();
    }

    /// Opens the native OS folder picker to register and index a local knowledge folder.
    pub(crate) fn prompt_add_knowledge_folder(
        &mut self,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let rx = cx.prompt_for_paths(gpui_kit::PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some("Add local knowledge folder".into()),
        });
        cx.spawn(async move |weak, cx| {
            if let Ok(Ok(Some(paths))) = rx.await
                && let Some(first) = paths.into_iter().next()
            {
                let path_str = first.to_string_lossy().into_owned();
                let _ = weak.update(cx, |this, cx| {
                    this.emit_command(AppCommand::AddKnowledgeFolder { path: path_str });
                    cx.notify();
                });
            }
        })
        .detach();
    }

    /// Handles external file/folder paths dropped onto the thread/composer or chosen via picker.
    ///
    /// Emits [`AppCommand::AttachFiles`] so all disk I/O runs off-thread on `ShaleEngine`.
    pub fn handle_dropped_paths(&mut self, paths: Vec<std::path::PathBuf>, cx: &mut Context<Self>) {
        let path_strings: Vec<String> = paths
            .into_iter()
            .map(|p| p.to_string_lossy().into_owned())
            .filter(|s| !s.trim().is_empty())
            .collect();
        if path_strings.is_empty() {
            cx.notify();
            return;
        }
        self.emit_command(AppCommand::AttachFiles {
            paths: path_strings,
        });
        cx.notify();
    }

    /// Smart clipboard paste handler for the main composer textarea.
    ///
    /// - Clipboard images -> appends an [`AttachmentKind::Image`] chip with dimensions & size.
    /// - Copied OS file paths -> emits [`AppCommand::AttachFiles`].
    /// - Large text/code pastes (`> 20` lines or `> 2,000` chars) -> collapses into a
    ///   collapsible [`AttachmentKind::TextSnippet`] chip with one-click *Expand inline*.
    /// - Normal short text pastes return `false` so `Textarea` inserts inline as usual.
    pub fn handle_composer_paste(
        &mut self,
        item: &gpui_kit::ClipboardItem,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        const LARGE_PASTE_MAX_LINES: usize = 20;
        const LARGE_PASTE_MAX_CHARS: usize = 2_000;
        const MAX_IMAGE_PASTE_BYTES: usize = 20 * 1024 * 1024;

        let mut handled_non_text = false;
        let mut dropped_paths = Vec::new();

        for entry in item.entries() {
            match entry {
                gpui_kit::ClipboardEntry::Image(img) => {
                    handled_non_text = true;
                    if img.bytes.is_empty() {
                        continue;
                    }
                    if img.bytes.len() > MAX_IMAGE_PASTE_BYTES {
                        self.state.push_notification(
                            NotificationLevel::Warning,
                            "Image Too Large",
                            "Pasted image exceeds the 20 MiB vision limit.",
                        );
                        continue;
                    }
                    let Some((mime_type, ext)) = (match img.format {
                        gpui_kit::ImageFormat::Png => Some(("image/png", "png")),
                        gpui_kit::ImageFormat::Jpeg => Some(("image/jpeg", "jpg")),
                        gpui_kit::ImageFormat::Webp => Some(("image/webp", "webp")),
                        gpui_kit::ImageFormat::Gif => Some(("image/gif", "gif")),
                        _ => None,
                    }) else {
                        self.state.push_notification(
                            NotificationLevel::Warning,
                            "Unsupported Image Format",
                            "Only PNG, JPEG, WebP, and GIF clipboard images are supported.",
                        );
                        continue;
                    };
                    let dims = parse_image_dimensions(&img.bytes)
                        .map(|(w, h)| format!("-{w}x{h}"))
                        .unwrap_or_default();
                    let name = format!("pasted-image{dims}.{ext}");
                    let size_bytes = img.bytes.len() as u64;
                    let data_base64 = encode_base64(&img.bytes);
                    self.state.composer_attachments.push(Attachment {
                        id: AttachmentId::new(),
                        name,
                        mime_type: mime_type.to_owned(),
                        kind: AttachmentKind::Image,
                        size_bytes,
                        path: None,
                        data_base64: Some(data_base64),
                    });
                }
                gpui_kit::ClipboardEntry::ExternalPaths(ext_paths) => {
                    handled_non_text = true;
                    dropped_paths.extend(ext_paths.paths().iter().cloned());
                }
                gpui_kit::ClipboardEntry::String(_) => {}
            }
        }

        if !dropped_paths.is_empty() {
            self.handle_dropped_paths(dropped_paths, cx);
        }
        if handled_non_text {
            cx.notify();
            return true;
        }

        if let Some(text) = item.text() {
            let line_count = text.lines().count();
            let char_count = text.chars().count();
            if line_count > LARGE_PASTE_MAX_LINES || char_count > LARGE_PASTE_MAX_CHARS {
                let size_bytes = text.len() as u64;
                self.state.composer_attachments.push(Attachment {
                    id: AttachmentId::new(),
                    name: format!("Pasted snippet ({line_count} lines)"),
                    mime_type: "text/plain".into(),
                    kind: AttachmentKind::TextSnippet,
                    size_bytes,
                    path: None,
                    data_base64: Some(encode_base64(text.as_bytes())),
                });
                cx.notify();
                return true;
            }
        }

        false
    }

    /// Pastes clipboard text raw into the composer textarea at the current cursor/selection,
    /// bypassing large-paste chip collapse (`⌘⇧V` / `Ctrl+Shift+V`).
    ///
    /// Scoped strictly to when `composer_input` has focus so other inputs (Settings, Sidebar
    /// search, Rename, Quick Ask, In-Chat Find) are never hijacked.
    pub(crate) fn paste_raw_into_composer(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self
            .composer_input
            .read(cx)
            .focus_handle(cx)
            .is_focused(window)
        {
            cx.propagate();
            return;
        }
        let Some(text) = cx.read_from_clipboard().and_then(|item| item.text()) else {
            return;
        };
        if text.is_empty() {
            return;
        }
        self.composer_input.update(cx, |s, cx| {
            if s.selected_range().is_empty() {
                s.insert(text, window, cx);
            } else {
                s.replace(text, window, cx);
            }
        });
        cx.notify();
    }

    /// Expands a collapsed [`AttachmentKind::TextSnippet`] chip inline into the composer textarea.
    pub(crate) fn expand_snippet_attachment_inline(
        &mut self,
        att_id: AttachmentId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(idx) = self
            .state
            .composer_attachments
            .iter()
            .position(|a| a.id == att_id)
        else {
            return;
        };
        let Some(b64) = self.state.composer_attachments[idx].data_base64.as_deref() else {
            return;
        };
        let Some(decoded) = decode_base64_utf8(b64) else {
            return;
        };
        self.state.composer_attachments.remove(idx);
        if let Ok(mut cache) = self.composer_attachment_preview_cache.try_borrow_mut() {
            cache.remove(att_id);
        }
        if self.state.preview_attachment_id == Some(att_id) {
            self.state.preview_attachment_id = None;
        }
        let current = self.composer_input.read(cx).value().to_string();
        let next = if current.is_empty() {
            decoded
        } else if current.ends_with('\n') {
            format!("{current}{decoded}")
        } else {
            format!("{current}\n{decoded}")
        };
        self.composer_input.update(cx, |s, cx| {
            s.set_value(next, window, cx);
            s.focus(window, cx);
        });
        cx.notify();
    }
}

/// Extracts pixel `(width, height)` from PNG IHDR or GIF headers without any I/O or image decoder crate.
fn parse_image_dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
    // PNG: 8-byte signature + 4-byte length + "IHDR" + 4-byte width + 4-byte height
    if bytes.len() >= 24 && bytes.starts_with(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]) {
        let w = u32::from_be_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]);
        let h = u32::from_be_bytes([bytes[20], bytes[21], bytes[22], bytes[23]]);
        if w > 0 && h > 0 {
            return Some((w, h));
        }
    }
    // GIF: "GIF87a" or "GIF89a" + 2-byte LE width + 2-byte LE height
    if bytes.len() >= 10 && (bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a")) {
        let w = u32::from(u16::from_le_bytes([bytes[6], bytes[7]]));
        let h = u32::from(u16::from_le_bytes([bytes[8], bytes[9]]));
        if w > 0 && h > 0 {
            return Some((w, h));
        }
    }
    None
}

/// Converts a UTF-8 byte offset in `text` into a 0-based `(line, char_col)` [`gpui_kit::component::input::Position`].
pub(crate) fn byte_offset_to_position(
    text: &str,
    byte_offset: usize,
) -> gpui_kit::component::input::Position {
    let mut clamped = byte_offset.min(text.len());
    while clamped > 0 && !text.is_char_boundary(clamped) {
        clamped -= 1;
    }
    let prefix = &text[..clamped];
    let line = prefix.bytes().filter(|&b| b == b'\n').count() as u32;
    let line_start = prefix.rfind('\n').map_or(0, |i| i + 1);
    let character = prefix[line_start..].chars().count() as u32;
    gpui_kit::component::input::Position::new(line, character)
}
