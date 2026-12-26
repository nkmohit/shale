//! Mentions, attached files, and pasted or dropped content of the composer.

use gpui_kit::{Context, Focusable, Window};
use shale_core::{
    AppCommand, Attachment, AttachmentId, AttachmentKind, ComposerTarget, MentionCategory,
    NotificationLevel, decode_base64_utf8, encode_base64, parse_mention_trigger,
    strip_mention_trigger,
};

use super::approval_keys::ApprovalKeyGuard;
use super::composer_paste::{
    ImagePastePlan, MAX_IMAGE_PASTE_BYTES, PasteContent, choose_paste_content, plan_image_paste,
    transcode_to_png,
};
use crate::state::MentionEntry;

use super::ShaleRootView;

impl ShaleRootView {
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
                // An empty list means the default folders, so name them only when
                // this conversation has its own selection.
                let has_overrides = self.state.current_knowledge_overrides().is_some();
                let folder_ids: Vec<String> = if has_overrides {
                    self.state
                        .active_knowledge_folders()
                        .map(|f| f.id.clone())
                        .collect()
                } else {
                    Vec::new()
                };
                if has_overrides && folder_ids.is_empty() {
                    self.state.knowledge_preview_hits.clear();
                } else {
                    self.emit_command(AppCommand::SearchKnowledgePreview {
                        query: trimmed.to_owned(),
                        folder_ids,
                        limit: 8,
                    });
                }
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
        // Holding the key must not send the message that it just changed.
        ApprovalKeyGuard::update(cx, ApprovalKeyGuard::ignore_enter_until_release);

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
                    self.schedule_composer_draft_save(cx);
                    self.sync_mention_trigger(&next, next_cursor_byte, cx);
                }
                cx.notify();
            }
            MentionEntry::AttachIndexedFile(file) => {
                self.strip_active_mention_from_composer(&val, trigger.as_ref(), window, cx);
                self.emit_command(AppCommand::AttachFiles {
                    target: self.composer_target(),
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
                self.set_knowledge_folder_active(&folder_id, true, cx);
                // Knowledge RAG is one setting for every chat, so choosing a folder
                // for this chat must not switch it back on.
                if !self.state.knowledge_rag_enabled {
                    self.state.push_notification(
                        NotificationLevel::Warning,
                        "Local Knowledge Is Off",
                        "This folder is not searched until you turn on Local knowledge (Use in chats), which applies to every chat.",
                    );
                    self.ensure_toast_timer(cx);
                }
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
                self.state.attach_to_composer(Attachment {
                    id: AttachmentId::new(),
                    name: label,
                    mime_type: "text/plain".into(),
                    kind: AttachmentKind::TextSnippet,
                    size_bytes,
                    path: Some(hit.relative_path),
                    data_base64: Some(encode_base64(body.as_bytes())),
                    blob_sha256: None,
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
                self.emit_command(AppCommand::FetchUrlContext {
                    window_id: self.state.window_id,
                    url,
                });
                cx.notify();
            }
            MentionEntry::AttachMcpResource(resource) => {
                self.strip_active_mention_from_composer(&val, trigger.as_ref(), window, cx);
                self.request_mcp_resource(resource.server_id, resource.uri);
                cx.notify();
            }
            MentionEntry::FillMcpResourceTemplate(template) => {
                self.strip_active_mention_from_composer(&val, trigger.as_ref(), window, cx);
                self.begin_mcp_resource_template(template, window, cx);
                cx.notify();
            }
        }
    }

    fn strip_active_mention_from_composer(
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
            self.schedule_composer_draft_save(cx);
        }
    }

    /// Opens the native OS file picker to attach one or more local files to the composer.
    pub(crate) fn prompt_attach_files(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        // The user may open another chat before choosing a file.
        let target = self.composer_target();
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
                    this.attach_paths(target, paths, cx);
                });
            }
        })
        .detach();
    }

    /// Handles external file/folder paths dropped or pasted onto the thread/composer.
    pub fn handle_dropped_paths(&mut self, paths: Vec<std::path::PathBuf>, cx: &mut Context<Self>) {
        self.attach_paths(self.composer_target(), paths, cx);
    }

    /// Emits [`AppCommand::AttachFiles`] so all disk I/O runs off-thread on `ShaleEngine`.
    /// Folders come back as a proposal that the user must confirm in the composer.
    fn attach_paths(
        &mut self,
        target: ComposerTarget,
        paths: Vec<std::path::PathBuf>,
        cx: &mut Context<Self>,
    ) {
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
            target,
            paths: path_strings,
        });
        cx.notify();
    }

    /// Smart clipboard paste handler for the main composer textarea.
    ///
    /// One representation of the clipboard is used, chosen by `choose_paste_content`:
    ///
    /// - Copied OS file paths -> emits [`AppCommand::AttachFiles`].
    /// - Large text/code pastes (`> 20` lines or `> 2,000` chars) -> collapses into a
    ///   collapsible [`AttachmentKind::TextSnippet`] chip with one-click *Expand inline*.
    /// - Normal short text pastes return `false` so `Textarea` inserts inline as usual, also when
    ///   the clipboard holds an image of the same content.
    /// - Clipboard images -> appends an [`AttachmentKind::Image`] chip with dimensions & size.
    ///   BMP and TIFF are converted to PNG on a background thread first.
    pub fn handle_composer_paste(
        &mut self,
        item: &gpui_kit::ClipboardItem,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        const LARGE_PASTE_MAX_LINES: usize = 20;
        const LARGE_PASTE_MAX_CHARS: usize = 2_000;

        match choose_paste_content(item) {
            PasteContent::Files(paths) => {
                self.handle_dropped_paths(paths, cx);
                true
            }
            PasteContent::Text(text) => {
                let line_count = text.lines().count();
                let char_count = text.chars().count();
                if line_count <= LARGE_PASTE_MAX_LINES && char_count <= LARGE_PASTE_MAX_CHARS {
                    return false;
                }
                let size_bytes = text.len() as u64;
                self.state.attach_to_composer(Attachment {
                    id: AttachmentId::new(),
                    name: format!(
                        "Pasted snippet ({})",
                        crate::theme::count_label(line_count as u64, "line", "lines"),
                    ),
                    mime_type: "text/plain".into(),
                    kind: AttachmentKind::TextSnippet,
                    size_bytes,
                    path: None,
                    data_base64: Some(encode_base64(text.as_bytes())),
                    blob_sha256: None,
                });
                cx.notify();
                true
            }
            PasteContent::Images(images) => {
                for image in images {
                    self.paste_image(image, cx);
                }
                cx.notify();
                true
            }
            PasteContent::Nothing => false,
        }
    }

    /// Attaches one clipboard image, or explains in a toast why it cannot be attached.
    fn paste_image(&mut self, image: &gpui_kit::Image, cx: &mut Context<Self>) {
        match plan_image_paste(image.format, image.bytes.len()) {
            ImagePastePlan::AttachAsIs {
                mime_type,
                extension,
            } => {
                let id = AttachmentId::new();
                // Looks only at the header bytes of the picture already in memory.
                if let Some(size) = shale_core::ImageSize::from_bytes(&image.bytes) {
                    self.state.record_image_size(id, size);
                }
                self.state.attach_to_composer(pasted_image_attachment(
                    id,
                    &image.bytes,
                    mime_type,
                    extension,
                ));
            }
            ImagePastePlan::ConvertToPng(source_format) => {
                let id = AttachmentId::new();
                let target = self.composer_target();
                let into_edit = self.state.editing_message_id.is_some();
                let source = image.bytes.clone();
                let conversion = cx.background_executor().spawn(async move {
                    let png = transcode_to_png(&source, source_format)?;
                    // Base64 of an oversized image would be wasted work and memory.
                    Ok::<_, image::ImageError>(
                        (png.len() <= MAX_IMAGE_PASTE_BYTES)
                            .then(|| pasted_image_attachment(id, &png, "image/png", "png")),
                    )
                });
                self.state.pending_image_conversions.push(id);
                cx.spawn(async move |this, cx| {
                    let converted = conversion.await;
                    let _ = this.update(cx, |this, cx| {
                        if let Ok(Some(attachment)) = &converted
                            && let Some(size) = shale_core::inline_image_data(attachment)
                                .and_then(shale_core::ImageSize::from_base64)
                        {
                            this.state.record_image_size(id, size);
                        }
                        let limits = this.state.active_request_limits();
                        // The composer may hold another draft by now, so ask for the one that
                        // the image was pasted into.
                        let waiting = this.state.finish_image_conversion(id);
                        if waiting.is_none() && into_edit {
                            this.state.push_notification(
                                NotificationLevel::Warning,
                                "Pasted Image Not Attached",
                                "The edit it was pasted into ended before the image was ready.",
                            );
                            cx.notify();
                            return;
                        }
                        match (converted, waiting) {
                            (Ok(Some(attachment)), Some(attachments)) => {
                                match limits.check_new_attachment(attachments, &attachment) {
                                    Ok(()) => attachments.push(attachment),
                                    Err(refusal) => this
                                        .state
                                        .notify_attachment_refused(attachment.name, refusal),
                                }
                            }
                            (Ok(Some(attachment)), None) => {
                                this.attach_to_draft_of(target, attachment);
                            }
                            (Ok(None), _) => this.notify_pasted_image_too_large(),
                            (Err(error), _) => {
                                tracing::warn!(%error, "could not convert clipboard image to PNG");
                                this.state.push_notification(
                                    NotificationLevel::Warning,
                                    "Unsupported Image Format",
                                    "The clipboard image could not be converted to PNG.",
                                );
                            }
                        }
                        cx.notify();
                    });
                })
                .detach();
            }
            ImagePastePlan::TooLarge => self.notify_pasted_image_too_large(),
            ImagePastePlan::Unsupported => self.state.push_notification(
                NotificationLevel::Warning,
                "Unsupported Image Format",
                "Only PNG, JPEG, WebP, GIF, BMP, and TIFF clipboard images are supported.",
            ),
        }
    }

    fn notify_pasted_image_too_large(&mut self) {
        self.state.push_notification(
            NotificationLevel::Warning,
            "Image Too Large",
            format!(
                "Pasted image exceeds the {} MiB limit.",
                MAX_IMAGE_PASTE_BYTES / (1024 * 1024)
            ),
        );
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
        self.schedule_composer_draft_save(cx);
        cx.notify();
    }
}

/// Builds the composer chip for a pasted image whose format providers accept.
fn pasted_image_attachment(
    id: AttachmentId,
    bytes: &[u8],
    mime_type: &str,
    extension: &str,
) -> Attachment {
    let dims = shale_core::ImageSize::from_bytes(bytes)
        .map(|size| format!("-{}x{}", size.width, size.height))
        .unwrap_or_default();
    Attachment {
        id,
        name: format!("pasted-image{dims}.{extension}"),
        mime_type: mime_type.to_owned(),
        kind: AttachmentKind::Image,
        size_bytes: bytes.len() as u64,
        path: None,
        data_base64: Some(encode_base64(bytes)),
        blob_sha256: None,
    }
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
