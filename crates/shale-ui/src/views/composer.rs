//! Docked hairline chat composer with slash-command picker, knowledge pill, attachments, and toolbar.
//!
//! The field follows the GPUI `input` example (flat inset, border chrome). Send uses the
//! gpui.rs counter's inverted button. Shortcut text lives in tooltips.

use std::cell::RefCell;
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};

use gpui_kit::TestSupportExt as _;
use gpui_kit::base::Disableable as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::Textarea;
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::{ActiveTheme as _, Icon, IconName, Sizable as _, h_flex, v_flex};
use gpui_kit::{
    ClickEvent, Context, FocusHandle, Focusable as _, FontWeight, InteractiveElement as _,
    IntoElement, ParentElement as _, SharedString, Styled as _, Window, div, prelude::*, px,
    relative,
};

use shale_core::{Attachment, AttachmentId, AttachmentKind, MentionCategory, decode_base64_utf8};

use crate::state::{
    AppMode, ComposerMcpStatus, MentionEntry, ModelPickerTarget, PendingSend, SendMode,
    ShaleUiState, SlashMenuItem,
};
use crate::theme::{
    ShaleFocusRingExt as _, ShalePalette, focus_ring_shadow, format_bytes, format_number,
    format_usd, kbd_chip, platform_shortcut, popover_shadow, provider_dot, tabular_mono_features,
    text_tooltip,
};
use crate::views::a11y::{AccessRole, AccessibleElementExt as _};
use crate::views::attachments::{PictureSize, attachment_icon, composer_picture, render_picture};
use crate::views::provider_setup::ProviderSetupTarget;
use crate::views::rich_blocks::uuid_element_key;
use crate::views::{MIN_POINTER_TARGET, ShaleRootView, keyed_focus_handle};

/// Center pane width below which the composer toolbar uses compact pill widths.
const COMPACT_TOOLBAR_WIDTH: f32 = 680.0;
/// Center pane width below which the composer toolbar uses ultra-compact pill widths.
const ULTRA_COMPACT_TOOLBAR_WIDTH: f32 = 540.0;
/// Fixed width (px) of the composer model picker pill at standard widths.
const COMPOSER_MODEL_PILL_WIDTH: f32 = 188.0;
/// Fixed width (px) of the composer model picker pill at compact widths.
const COMPOSER_MODEL_PILL_COMPACT_WIDTH: f32 = 164.0;
/// Fixed width (px) of the composer model picker pill at ultra-compact widths.
const COMPOSER_MODEL_PILL_ULTRA_COMPACT_WIDTH: f32 = 136.0;
/// Maximum width (px) of the composer preset pill at standard/compact widths.
const COMPOSER_PRESET_PILL_MAX_WIDTH: f32 = 112.0;
/// Maximum width (px) of the composer preset pill at ultra-compact widths.
const COMPOSER_PRESET_PILL_ULTRA_COMPACT_MAX_WIDTH: f32 = 88.0;

/// Returns the fixed pixel width of the composer model pill for the current center pane width.
///
/// Fixing the pill width with inner truncation keeps the adjacent Preset, MCP, and RAG chips
/// at stable horizontal positions as the user cycles between short and long model names.
#[must_use]
pub(crate) fn composer_model_pill_width(center_w: f32) -> f32 {
    if center_w < ULTRA_COMPACT_TOOLBAR_WIDTH {
        COMPOSER_MODEL_PILL_ULTRA_COMPACT_WIDTH
    } else if center_w < COMPACT_TOOLBAR_WIDTH {
        COMPOSER_MODEL_PILL_COMPACT_WIDTH
    } else {
        COMPOSER_MODEL_PILL_WIDTH
    }
}

/// Returns the maximum pixel width of the composer preset pill for the current center pane width.
#[must_use]
pub(crate) fn composer_preset_pill_max_width(center_w: f32) -> f32 {
    if center_w < ULTRA_COMPACT_TOOLBAR_WIDTH {
        COMPOSER_PRESET_PILL_ULTRA_COMPACT_MAX_WIDTH
    } else {
        COMPOSER_PRESET_PILL_MAX_WIDTH
    }
}

fn folder_proposal_message(
    proposal: &shale_core::KnowledgeFolderProposal,
    embedding_host: Option<&str>,
) -> String {
    let count = format_number(u64::try_from(proposal.file_count).unwrap_or(u64::MAX));
    let scope = if proposal.file_limit_reached {
        format!("This folder is very large. Only the first {count} files")
    } else if proposal.file_count == 1 {
        "1 file".to_owned()
    } else {
        format!("Up to {count} files")
    };
    let upload = embedding_host
        .map(|host| format!(" and sent to {host} for embeddings"))
        .unwrap_or_default();
    format!(
        "Add \"{}\" as a knowledge source for all chats? {scope} will be indexed{upload}.",
        proposal.name
    )
}

/// Name of an MCP resource, cut so that it leaves room for its description.
fn short_mcp_label(title: Option<&str>, name: &str) -> String {
    const MAX_CHARS: usize = 40;
    let label = title.unwrap_or(name);
    if label.chars().count() <= MAX_CHARS {
        return label.to_owned();
    }
    let mut short: String = label.chars().take(MAX_CHARS - 1).collect();
    short.push('…');
    short
}

fn format_compact_tokens(tokens: usize) -> String {
    if tokens >= 1_000_000 {
        format!("{:.1}M", tokens as f64 / 1_000_000.0)
    } else if tokens >= 1_000 {
        if tokens.is_multiple_of(1_000) || tokens >= 10_000 {
            format!("{}k", tokens / 1_000)
        } else {
            format!("{:.1}k", tokens as f64 / 1_000.0)
        }
    } else {
        tokens.to_string()
    }
}

/// Maximum number of decoded composer attachment preview snippets kept in cache.
const ATTACHMENT_PREVIEW_CACHE_CAP: usize = 32;
/// Base64 payloads up to this byte length are hashed in full; larger payloads use an O(1)
/// length + head/mid/tail fingerprint whose head slice still covers the full 4-line / 280-char
/// preview prefix.
const ATTACHMENT_PREVIEW_FULL_HASH_BYTES: usize = 2048;
const ATTACHMENT_PREVIEW_HEAD_HASH_BYTES: usize = 1536;
const ATTACHMENT_PREVIEW_SAMPLE_BYTES: usize = 256;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct AttachmentPreviewFingerprint {
    data_len: Option<usize>,
    hash: u64,
}

impl AttachmentPreviewFingerprint {
    #[must_use]
    pub(crate) fn compute(att: &Attachment) -> Self {
        let mut hasher = DefaultHasher::new();
        std::mem::discriminant(&att.kind).hash(&mut hasher);
        att.name.hash(&mut hasher);
        att.mime_type.hash(&mut hasher);
        att.size_bytes.hash(&mut hasher);
        let data_len = att.data_base64.as_deref().map(|raw| {
            let bytes = raw.as_bytes();
            let len = bytes.len();
            len.hash(&mut hasher);
            if len <= ATTACHMENT_PREVIEW_FULL_HASH_BYTES {
                bytes.hash(&mut hasher);
            } else {
                bytes[..ATTACHMENT_PREVIEW_HEAD_HASH_BYTES].hash(&mut hasher);
                let mid_start = (len / 2).saturating_sub(ATTACHMENT_PREVIEW_SAMPLE_BYTES / 2);
                let mid_end = (mid_start + ATTACHMENT_PREVIEW_SAMPLE_BYTES).min(len);
                bytes[mid_start..mid_end].hash(&mut hasher);
                let tail_start = len.saturating_sub(ATTACHMENT_PREVIEW_SAMPLE_BYTES);
                bytes[tail_start..].hash(&mut hasher);
            }
            len
        });
        Self {
            data_len,
            hash: hasher.finish(),
        }
    }
}

#[derive(Debug)]
struct AttachmentPreviewCacheEntry {
    id: AttachmentId,
    fingerprint: AttachmentPreviewFingerprint,
    preview: SharedString,
}

/// Bounded UI-thread cache of decoded composer attachment preview snippets (`SharedString`).
///
/// Keyed by `(AttachmentId, fingerprint)` so expanding an attachment preview chip
/// performs zero `decode_base64_utf8` calls on subsequent keystrokes and paint frames.
#[derive(Debug, Default)]
pub(crate) struct ComposerAttachmentPreviewCache {
    entries: Vec<AttachmentPreviewCacheEntry>,
    computations: u64,
}

impl ComposerAttachmentPreviewCache {
    pub(crate) const CAP: usize = ATTACHMENT_PREVIEW_CACHE_CAP;

    /// Returns a cached preview snippet or decodes and caches it on a miss.
    #[must_use]
    pub(crate) fn get_or_compute(&mut self, att: &Attachment) -> SharedString {
        let fingerprint = AttachmentPreviewFingerprint::compute(att);
        if let Some(pos) = self
            .entries
            .iter()
            .rposition(|entry| entry.id == att.id && entry.fingerprint == fingerprint)
        {
            let last = self.entries.len() - 1;
            if pos != last {
                let entry = self.entries.remove(pos);
                self.entries.push(entry);
            }
            return self.entries[last].preview.clone();
        }

        let preview = build_attachment_preview_body(att);
        self.computations = self.computations.saturating_add(1);
        self.entries.retain(|entry| entry.id != att.id);
        if self.entries.len() >= Self::CAP {
            self.entries.remove(0);
        }
        self.entries.push(AttachmentPreviewCacheEntry {
            id: att.id,
            fingerprint,
            preview: preview.clone(),
        });
        preview
    }

    pub(crate) fn remove(&mut self, id: AttachmentId) {
        self.entries.retain(|entry| entry.id != id);
    }

    pub(crate) fn clear(&mut self) {
        self.entries.clear();
    }

    #[cfg(test)]
    #[must_use]
    pub(crate) fn len(&self) -> usize {
        self.entries.len()
    }

    #[cfg(test)]
    #[must_use]
    pub(crate) fn computations(&self) -> u64 {
        self.computations
    }
}

/// Builds the 4-line / 280-char decoded preview body for a composer attachment.
#[must_use]
fn build_attachment_preview_body(att: &Attachment) -> SharedString {
    let body = match att.kind {
        AttachmentKind::Image => format!(
            "Image attachment ({}) · {}",
            att.mime_type,
            format_bytes(att.size_bytes),
        ),
        AttachmentKind::File | AttachmentKind::TextSnippet => att
            .data_base64
            .as_deref()
            .and_then(decode_base64_utf8)
            .map(|text| {
                let snippet: String = text.lines().take(4).collect::<Vec<_>>().join("\n");
                if snippet.chars().count() > 280 {
                    let head: String = snippet.chars().take(279).collect();
                    format!("{head}…")
                } else {
                    snippet
                }
            })
            .unwrap_or_else(|| format!("{} ({})", att.name, format_bytes(att.size_bytes))),
    };
    SharedString::from(body)
}

/// Returns a cached attachment preview snippet backed by `cache` (O(1) refcount clone on hit).
#[must_use]
pub(crate) fn cached_attachment_preview_body(
    cache: &RefCell<ComposerAttachmentPreviewCache>,
    att: &Attachment,
) -> SharedString {
    if let Ok(mut cache) = cache.try_borrow_mut() {
        return cache.get_or_compute(att);
    }
    build_attachment_preview_body(att)
}

/// Text for the estimated cost of the next message. Pictures get a third decimal, because
/// most cost a few cents.
fn next_cost_label(cost_usd: Option<f64>, makes_image: bool) -> String {
    match cost_usd {
        Some(usd) if usd <= 0.0 => "Local ($0.00)".to_owned(),
        Some(usd) if makes_image => format!("~${usd:.3} per image"),
        Some(usd) => format!("~{}", format_usd(usd)),
        None => "Unknown".to_owned(),
    }
}

/// The over-budget question for a draft that asks for a picture.
fn image_over_budget_question(
    spend: f64,
    limit: f64,
    cost_usd: Option<f64>,
    confirm_label: &str,
) -> String {
    let (spend_text, limit_text) = (format_usd(spend), format_usd(limit));
    let price = match cost_usd {
        Some(_) => format!("This image: {}.", next_cost_label(cost_usd, true)),
        None => "The price of this image is unknown.".to_owned(),
    };
    if spend < limit {
        format!(
            "{price} With it, monthly spend ({spend_text}) reaches your {limit_text} budget. {confirm_label}?"
        )
    } else {
        format!(
            "Monthly spend ({spend_text}) reached your {limit_text} budget. {price} {confirm_label}?"
        )
    }
}

/// Banner with `question` and the buttons to confirm or cancel. The element ids are
/// `{prefix}-{banner,question,confirm,cancel}`.
pub(super) fn confirm_banner(
    prefix: &str,
    confirm_label: &'static str,
    question: String,
    on_confirm: fn(&mut ShaleRootView, &mut Window, &mut Context<ShaleRootView>),
    p: ShalePalette,
    cx: &mut Context<ShaleRootView>,
) -> impl IntoElement + use<> {
    h_flex()
        .id(SharedString::from(format!("{prefix}-banner")))
        .role(AccessRole::Group)
        .test_support()
        .aria_label("Confirm the cost")
        .w_full()
        .px(px(12.))
        .py(px(6.))
        .bg(p.danger.opacity(0.10))
        .border_b_1()
        .border_color(p.danger.opacity(0.35))
        .items_center()
        .justify_between()
        .gap(px(8.))
        .child(
            // Wraps instead of truncating: the model name is at the end of the question.
            div()
                .id(SharedString::from(format!("{prefix}-question")))
                .test_support()
                .a11y_static_text(question.clone())
                .flex_1()
                .min_w_0()
                .text_size(px(11.5))
                .font_weight(FontWeight::MEDIUM)
                .text_color(p.danger_on_tint)
                .child(question),
        )
        .child(
            h_flex()
                .gap(px(6.))
                .items_center()
                .flex_shrink_0()
                .child(
                    Button::new(SharedString::from(format!("{prefix}-confirm")))
                        .outline()
                        .xsmall()
                        .label(confirm_label)
                        .on_click(cx.listener(move |this, _, window, cx| {
                            on_confirm(this, window, cx);
                        })),
                )
                .child(
                    Button::new(SharedString::from(format!("{prefix}-cancel")))
                        .ghost()
                        .xsmall()
                        .label("Cancel")
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.state.clear_over_budget_confirms();
                            cx.notify();
                        })),
                ),
        )
}

/// One-line description of a failed first message: its opening text, else its attachment names.
fn failed_send_summary(failed: &PendingSend) -> String {
    const MAX_CHARS: usize = 120;
    let first_line = failed
        .content
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty());
    match first_line {
        Some(line) => line.chars().take(MAX_CHARS).collect(),
        None => failed
            .attachments
            .iter()
            .map(|attachment| attachment.name.as_str())
            .collect::<Vec<_>>()
            .join(", "),
    }
}

impl ShaleRootView {
    /// Consent prompt for a dropped folder: what would be indexed, that every chat
    /// can use it, and where its text would be sent.
    fn render_folder_proposal(
        &self,
        proposal: &shale_core::KnowledgeFolderProposal,
        p: ShalePalette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let message = folder_proposal_message(
            proposal,
            // Read when rendering: the endpoint can change while the prompt is open.
            self.state.knowledge_embeddings.endpoint_host(),
        );
        let confirm_path = proposal.path.clone();
        let cancel_path = proposal.path.clone();
        h_flex()
            .id("composer-folder-proposal")
            .test_support()
            .role(AccessRole::Group)
            .aria_label(message.clone())
            .px(px(12.))
            .py(px(6.))
            .bg(p.primary.opacity(0.10))
            .border_b_1()
            .border_color(p.border_subtle)
            .items_center()
            .justify_between()
            .gap(px(8.))
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .gap(px(2.))
                    .child(
                        // Wraps instead of truncating: the endpoint must stay visible.
                        div()
                            .text_size(px(11.5))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(p.foreground)
                            .child(message),
                    )
                    .child(
                        div()
                            .text_size(px(11.))
                            .text_color(p.muted_foreground)
                            .truncate()
                            .child(proposal.path.clone()),
                    ),
            )
            .child(
                h_flex()
                    .gap(px(6.))
                    .items_center()
                    .flex_shrink_0()
                    .child(
                        Button::new("composer-folder-proposal-confirm")
                            .outline()
                            .xsmall()
                            .label("Add and index")
                            .on_click(cx.listener(move |this, event: &ClickEvent, _, cx| {
                                // The next folder's prompt takes this one's place, so the
                                // second half of a double-click must not confirm it.
                                if event.click_count() <= 1 {
                                    this.resolve_folder_proposal(&confirm_path, true, cx);
                                }
                            })),
                    )
                    .child(
                        Button::new("composer-folder-proposal-cancel")
                            .ghost()
                            .xsmall()
                            .label("Cancel")
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.resolve_folder_proposal(&cancel_path, false, cx);
                            })),
                    ),
            )
    }

    /// Renders the over-budget confirmation strip shared by the composer, Arena, and Quick Ask.
    /// Element ids are `{surface}-over-budget-{banner,question,confirm,cancel}`. `model_id` names the
    /// model that will be billed, for a held command that is not sent from the visible input.
    pub(crate) fn render_over_budget_banner(
        &self,
        surface: &'static str,
        confirm_label: &'static str,
        model_id: Option<&str>,
        on_confirm: fn(&mut Self, &mut Window, &mut Context<Self>),
        p: ShalePalette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let spend = self.state.monthly_cost_summary().total_cost_usd;
        let limit = self.state.monthly_budget_usd;
        // The full id, because a shortened one can stand for models with different prices.
        let with_model = model_id.map(|id| format!(" with {id}")).unwrap_or_default();
        let question = format!(
            "Monthly spend ({}) reached your {} budget. {confirm_label}{with_model}?",
            format_usd(spend),
            format_usd(limit),
        );
        let prefix = format!("{surface}-over-budget");
        confirm_banner(&prefix, confirm_label, question, on_confirm, p, cx)
    }

    /// Closes the attachment preview and returns the focus handle of the chip that opened it.
    ///
    /// Returns `None` when that chip is not on screen: focusing an element that is not rendered
    /// would send key presses to the window root, where no Shale shortcut works.
    pub(crate) fn close_attachment_preview(&mut self) -> Option<FocusHandle> {
        let opener = self.attachment_preview_opener.take();
        let preview_id = self.state.preview_attachment_id.take()?;
        let chip_is_rendered = self.state.mode == AppMode::Chat
            && self
                .state
                .composer_attachments
                .iter()
                .any(|attachment| attachment.id == preview_id);
        opener.filter(|_| chip_is_rendered)
    }

    pub(crate) fn render_composer(
        &self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let p = ShalePalette::from_app(cx);
        let mono = cx.theme().mono_font_family.clone();
        let text_value = self.composer_turn.draft.clone();
        let has_text = !text_value.trim().is_empty();
        let next_turn = self.composer_turn.estimate.clone();
        let tok_est = next_turn.draft_readout_tokens;
        let next_budget = next_turn.budget;
        let makes_image = self.state.draft_makes_image(text_value.as_ref());
        let next_turn_cost = self
            .state
            .draft_cost_usd(text_value.as_ref(), next_budget.used_tokens);
        let next_cost_text = next_cost_label(next_turn_cost, makes_image);
        let has_branch_messages = self
            .state
            .active_tree
            .as_ref()
            .and_then(|t| t.conversation().active_leaf)
            .is_some();
        let is_streaming = self.state.is_streaming();
        let is_focused = self
            .composer_input
            .read(cx)
            .focus_handle(cx)
            .is_focused(window);
        let center_w = self.estimated_center_width(window);
        let ultra_compact_toolbar = center_w < ULTRA_COMPACT_TOOLBAR_WIDTH;
        let model_pill_w = composer_model_pill_width(center_w);
        let preset_pill_max_w = composer_preset_pill_max_width(center_w);

        let composer_model = self.state.composer_model();
        let model_label = self.state.model_short_name(&composer_model);
        let provider = composer_model.provider;
        let preset_name = self.state.active_preset_label();
        let preset_slot = self
            .state
            .active_preset()
            .filter(|_| self.state.is_active_preset_in_force())
            .and_then(|pr| pr.hotkey_slot)
            .map(|s| {
                if cfg!(target_os = "macos") {
                    format!("⌘{s}")
                } else {
                    format!("Ctrl+{s}")
                }
            });
        let preset_tip = match &preset_slot {
            Some(slot) => format!("{preset_name} ({slot})"),
            None => preset_name.clone(),
        };
        let send_hint = match self.state.send_mode {
            SendMode::EnterSends => format!(
                "↵ send  ·  ⇧↵ newline  ·  / commands  ·  @ context  ·  {} stop  ·  {} shortcuts",
                platform_shortcut("⌘.", "Ctrl+."),
                platform_shortcut("⌘/", "Ctrl+/"),
            ),
            SendMode::ModEnterSends => format!(
                "{} send  ·  ↵ newline  ·  / commands  ·  @ context  ·  {} stop  ·  {} shortcuts",
                platform_shortcut("⌘↵", "Ctrl+↵"),
                platform_shortcut("⌘.", "Ctrl+."),
                platform_shortcut("⌘/", "Ctrl+/"),
            ),
        };
        let mcp_count = self.state.connected_mcp_tool_count();
        let mcp_status = self.state.composer_mcp_status();
        let mcp_enabled = matches!(mcp_status, ComposerMcpStatus::On { .. });
        let mcp_label = mcp_status.label(mcp_count);
        let rag_enabled = self.state.knowledge_rag_enabled;
        let enabled_folder_count = self.state.active_knowledge_folders().count();
        let attachments = &self.state.composer_attachments;
        let has_sendable = has_text || !attachments.is_empty();
        let pending_fetches: Vec<String> = self
            .state
            .pending_url_fetches
            .iter()
            .chain(self.state.pending_mcp_requests.iter().map(|p| &p.label))
            .cloned()
            .collect();
        let preview_attachment_id = self.state.preview_attachment_id;
        let knowledge_folders = self.state.knowledge_folders.clone();
        let editing_id = self.state.editing_message_id;

        // Floating Slash Command Picker (`/`) grouped into PROMPTS and COMMANDS
        let slash_items = if self.state.slash_menu_open {
            self.state.filtered_slash_menu_items(&text_value)
        } else {
            Vec::new()
        };
        // Highlighted only when Enter would run it.
        let slash_selected = (!slash_items.is_empty()
            && self.state.slash_menu_enter_applies(&text_value))
        .then(|| self.state.slash_menu_selected.min(slash_items.len() - 1));

        let slash_menu = (!slash_items.is_empty()).then(|| {
            let mut list = v_flex()
                .w_full()
                .py(px(6.))
                .max_h(px(320.))
                .overflow_y_scrollbar();
            let mut last_header: Option<String> = None;

            // The selected row is painted on `elevated`, the hardest surface for this text.
            let chip_text = p.text_on_tint(p.primary, 0.12, p.elevated);

            for (idx, item) in slash_items.iter().enumerate() {
                let is_sel = slash_selected == Some(idx);
                let header = match item {
                    SlashMenuItem::Prompt(_) => "PROMPTS".to_owned(),
                    SlashMenuItem::McpPrompt(item) => {
                        format!("MCP · {}", item.server_name.to_uppercase())
                    }
                    SlashMenuItem::Action(_) => "COMMANDS".to_owned(),
                };
                if last_header.as_ref() != Some(&header) {
                    list = list.child(
                        div()
                            .px(px(12.))
                            .pt(if last_header.is_some() {
                                px(6.)
                            } else {
                                px(2.)
                            })
                            .pb(px(4.))
                            .text_size(px(10.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(p.tertiary)
                            .child(header.clone()),
                    );
                    last_header = Some(header);
                }

                let (cmd_name, description, badge_label, var_count): (
                    String,
                    String,
                    String,
                    usize,
                ) = match item {
                    SlashMenuItem::Prompt(tpl) => {
                        let desc = if tpl.description.is_empty() {
                            tpl.title.clone()
                        } else {
                            tpl.description.clone()
                        };
                        let badge = if tpl.use_count > 0 {
                            format!("{} · {}×", tpl.category.label(), tpl.use_count)
                        } else {
                            tpl.category.label().to_owned()
                        };
                        (tpl.command.clone(), desc, badge, tpl.user_variables().len())
                    }
                    SlashMenuItem::McpPrompt(item) => (
                        item.command.clone(),
                        if item.prompt.description.is_empty() {
                            item.prompt.title.clone().unwrap_or_default()
                        } else {
                            item.prompt.description.clone()
                        },
                        "MCP".to_owned(),
                        item.prompt.arguments.len(),
                    ),
                    SlashMenuItem::Action(cmd) => (
                        cmd.name.to_owned(),
                        cmd.description.to_owned(),
                        cmd.category.to_owned(),
                        0,
                    ),
                };

                list = list.child(
                    div()
                        .id(SharedString::from(format!("slash-cmd-{idx}")))
                        .role(AccessRole::ListBoxOption)
                        .aria_selected(is_sel)
                        .test_support()
                        .aria_label(cmd_name.clone())
                        .relative()
                        .cursor_pointer()
                        .h(px(34.))
                        .mx(px(6.))
                        .pl(px(12.))
                        .pr(px(10.))
                        .rounded(px(6.))
                        .when(is_sel, |this| this.bg(p.elevated))
                        .hover(|s| s.bg(p.sidebar_hover))
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(px(10.))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.state.slash_menu_selected = idx;
                            this.apply_selected_slash_command(window, cx);
                        }))
                        .when(is_sel, |this| {
                            this.child(
                                div()
                                    .absolute()
                                    .left_0()
                                    .top(px(7.))
                                    .w(px(3.))
                                    .h(px(20.))
                                    .rounded_full()
                                    .bg(p.primary),
                            )
                        })
                        .child(
                            h_flex()
                                .gap(px(10.))
                                .items_center()
                                .min_w_0()
                                .flex_1()
                                .child(
                                    div()
                                        .text_size(px(12.5))
                                        .font_family(mono.clone())
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(if is_sel { p.primary } else { p.foreground })
                                        .whitespace_nowrap()
                                        .flex_shrink_0()
                                        .child(cmd_name),
                                )
                                .child(
                                    div()
                                        .text_size(px(12.))
                                        .text_color(p.muted_foreground)
                                        .truncate()
                                        .child(description),
                                ),
                        )
                        .child(
                            h_flex()
                                .gap(px(4.))
                                .items_center()
                                .flex_shrink_0()
                                .when(var_count > 0, |this| {
                                    this.child(
                                        div()
                                            .px(px(5.))
                                            .py(px(2.))
                                            .rounded(px(4.))
                                            .bg(p.primary.opacity(0.12))
                                            .text_size(px(10.5))
                                            .font_family(mono.clone())
                                            .text_color(chip_text)
                                            .whitespace_nowrap()
                                            .child(format!("{{{{{var_count}}}}}")),
                                    )
                                })
                                .child(
                                    div()
                                        .px(px(6.))
                                        .py(px(2.))
                                        .rounded(px(4.))
                                        .bg(p.surface)
                                        .border_1()
                                        .border_color(p.border_subtle)
                                        .text_size(px(11.))
                                        .font_weight(FontWeight::MEDIUM)
                                        .font_family(mono.clone())
                                        .text_color(p.tertiary)
                                        .whitespace_nowrap()
                                        .flex_shrink_0()
                                        .child(badge_label),
                                ),
                        ),
                );
            }

            v_flex()
                .id("shale-slash-menu")
                .role(AccessRole::ListBox)
                .test_support()
                .aria_label("Slash commands")
                .w_full()
                .max_w(px(760.))
                .mx_auto()
                .rounded(px(10.))
                .bg(p.popover)
                .border_1()
                .border_color(p.border)
                .shadow(popover_shadow(p))
                .overflow_hidden()
                .child(
                    h_flex()
                        .h(px(30.))
                        .px(px(12.))
                        .bg(p.surface)
                        .border_b_1()
                        .border_color(p.border_subtle)
                        .items_center()
                        .justify_between()
                        .child(
                            div()
                                .text_size(px(11.))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(p.tertiary)
                                .whitespace_nowrap()
                                .child("SLASH COMMANDS"),
                        )
                        .child(
                            h_flex()
                                .gap(px(6.))
                                .items_center()
                                .child(kbd_chip("↑↓", cx))
                                .child(kbd_chip("Tab", cx))
                                .child(kbd_chip("Esc", cx)),
                        ),
                )
                .child(list)
                .child(
                    div()
                        .id("slash-menu-choices")
                        .test_support()
                        .px(px(12.))
                        .py(px(6.))
                        .border_t_1()
                        .border_color(p.border_subtle)
                        .text_size(px(11.))
                        .text_color(p.muted_foreground)
                        .child(match slash_selected.and_then(|idx| slash_items.get(idx)) {
                            Some(item) => {
                                format!("Enter runs {}. Esc keeps your line as text.", item.name())
                            }
                            None => format!(
                                "{} sends your line as text. ↑↓ picks a command.",
                                self.send_key_label()
                            ),
                        }),
                )
        });

        // Floating `@` Context Mention Popover (`@file`, `@folder`, `@knowledge`, `@url`, `@mcp`)
        let mention_entries = if self.state.mention_menu_open && slash_menu.is_none() {
            self.state.mention_entries()
        } else {
            Vec::new()
        };
        let mention_selected = if mention_entries.is_empty() {
            0
        } else {
            self.state.mention_selected.min(mention_entries.len() - 1)
        };
        let mention_header = match self.state.mention_trigger.as_ref().and_then(|t| t.category) {
            None => "CONTEXT MENTIONS",
            Some(MentionCategory::File) => "@FILE — ATTACH FILE",
            Some(MentionCategory::Folder) => "@FOLDER — LOCAL KNOWLEDGE",
            Some(MentionCategory::Knowledge) => "@KNOWLEDGE — CITED PASSAGES",
            Some(MentionCategory::Url) => "@URL — FETCH WEB CONTEXT",
            Some(MentionCategory::Mcp) => "@MCP — SERVER RESOURCES",
        };
        let show_mention_menu = self.state.mention_menu_open && slash_menu.is_none();
        let mention_menu = show_mention_menu.then(|| {
            let mut list = v_flex().w_full().py(px(6.));
            if mention_entries.is_empty() {
                list = list.child(
                    div()
                        .px(px(14.))
                        .py(px(10.))
                        .text_size(px(12.))
                        .text_color(p.muted_foreground)
                        .child(
                            if self
                                .state
                                .mention_trigger
                                .as_ref()
                                .is_some_and(|t| t.category == Some(MentionCategory::Knowledge))
                            {
                                "Type a search query (2+ chars) to preview matching passages…"
                            } else {
                                "No matching context items"
                            },
                        ),
                );
            } else {
                for (idx, entry) in mention_entries.iter().enumerate() {
                    let is_sel = idx == mention_selected;
                    let (icon_name, primary_label, secondary_label, badge) = match entry {
                        MentionEntry::SelectCategory(cat) => (
                            match cat {
                                MentionCategory::File => IconName::FileText,
                                MentionCategory::Folder => IconName::FolderOpen,
                                MentionCategory::Knowledge => IconName::BookOpen,
                                MentionCategory::Url => IconName::Globe,
                                MentionCategory::Mcp => IconName::HardDrive,
                            },
                            cat.as_prefix().to_owned(),
                            cat.description().to_owned(),
                            cat.badge().to_owned(),
                        ),
                        MentionEntry::AttachIndexedFile(file) => (
                            IconName::FileText,
                            file.relative_path.clone(),
                            file.folder_name.clone(),
                            format_bytes(file.size_bytes),
                        ),
                        MentionEntry::BrowseFile => (
                            IconName::Plus,
                            "Browse file…".to_owned(),
                            "Open native OS file picker".to_owned(),
                            platform_shortcut("⌘U", "Ctrl+U").to_owned(),
                        ),
                        MentionEntry::AttachKnowledgeFolder {
                            name,
                            indexed_files,
                            enabled,
                            ..
                        } => (
                            IconName::FolderOpen,
                            format!("{name}/"),
                            format!("{indexed_files} indexed files"),
                            if *enabled {
                                "Active".to_owned()
                            } else {
                                "Folder".to_owned()
                            },
                        ),
                        MentionEntry::AddLocalFolder => (
                            IconName::FolderOpen,
                            "Add local folder…".to_owned(),
                            "Index a local folder for offline RAG".to_owned(),
                            "Index".to_owned(),
                        ),
                        MentionEntry::AttachKnowledgePassage(hit) => {
                            let preview: String = hit
                                .excerpt
                                .lines()
                                .next()
                                .unwrap_or("")
                                .trim()
                                .chars()
                                .take(72)
                                .collect();
                            (
                                IconName::BookOpen,
                                format!(
                                    "{}:{}-{}",
                                    hit.relative_path, hit.start_line, hit.end_line
                                ),
                                preview,
                                hit.folder_name.clone(),
                            )
                        }
                        MentionEntry::FetchUrl(url) => (
                            IconName::Globe,
                            if url.is_empty() {
                                "Type an https:// URL to fetch…".to_owned()
                            } else {
                                format!("Fetch {url}")
                            },
                            "SSRF-validated · 512 KiB max · HTML stripped".to_owned(),
                            "Web".to_owned(),
                        ),
                        MentionEntry::AttachMcpResource(resource) => (
                            IconName::HardDrive,
                            short_mcp_label(resource.title.as_deref(), &resource.name),
                            if resource.description.is_empty() {
                                resource.uri.clone()
                            } else {
                                resource.description.clone()
                            },
                            self.state.mcp_server_name(&resource.server_id),
                        ),
                        MentionEntry::FillMcpResourceTemplate(template) => (
                            IconName::HardDrive,
                            format!(
                                "{}…",
                                short_mcp_label(template.title.as_deref(), &template.name)
                            ),
                            template.uri_template.clone(),
                            self.state.mcp_server_name(&template.server_id),
                        ),
                    };

                    list = list.child(
                        div()
                            .id(SharedString::from(format!("mention-item-{idx}")))
                            .role(AccessRole::ListBoxOption)
                            .aria_selected(is_sel)
                            .test_support()
                            .aria_label(primary_label.clone())
                            .relative()
                            .cursor_pointer()
                            .h(px(34.))
                            .mx(px(6.))
                            .pl(px(12.))
                            .pr(px(10.))
                            .rounded(px(6.))
                            .when(is_sel, |this| this.bg(p.elevated))
                            .hover(|s| s.bg(p.sidebar_hover))
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap(px(10.))
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.state.mention_selected = idx;
                                this.apply_selected_mention(window, cx);
                            }))
                            .when(is_sel, |this| {
                                this.child(
                                    div()
                                        .absolute()
                                        .left_0()
                                        .top(px(7.))
                                        .w(px(3.))
                                        .h(px(20.))
                                        .rounded_full()
                                        .bg(p.primary),
                                )
                            })
                            .child(
                                h_flex()
                                    .gap(px(8.))
                                    .items_center()
                                    .min_w_0()
                                    .flex_1()
                                    .child(Icon::new(icon_name).xsmall().text_color(if is_sel {
                                        p.primary
                                    } else {
                                        p.muted_foreground
                                    }))
                                    .child(
                                        div()
                                            .text_size(px(12.5))
                                            .font_family(mono.clone())
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(if is_sel {
                                                p.primary
                                            } else {
                                                p.foreground
                                            })
                                            .whitespace_nowrap()
                                            .flex_shrink_0()
                                            .child(primary_label),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(12.))
                                            .text_color(p.muted_foreground)
                                            .truncate()
                                            .child(secondary_label),
                                    ),
                            )
                            .child(
                                div()
                                    .px(px(6.))
                                    .py(px(2.))
                                    .rounded(px(4.))
                                    .bg(p.surface)
                                    .border_1()
                                    .border_color(p.border_subtle)
                                    .text_size(px(11.))
                                    .font_weight(FontWeight::MEDIUM)
                                    .font_family(mono.clone())
                                    .text_color(p.tertiary)
                                    .whitespace_nowrap()
                                    .flex_shrink_0()
                                    .child(badge),
                            ),
                    );
                }
            }

            v_flex()
                .id("shale-mention-menu")
                .role(AccessRole::ListBox)
                .test_support()
                .aria_label("Context mentions")
                .w_full()
                .max_w(px(760.))
                .mx_auto()
                .rounded(px(10.))
                .bg(p.popover)
                .border_1()
                .border_color(p.border)
                .shadow(popover_shadow(p))
                .overflow_hidden()
                .child(
                    h_flex()
                        .h(px(30.))
                        .px(px(12.))
                        .bg(p.surface)
                        .border_b_1()
                        .border_color(p.border_subtle)
                        .items_center()
                        .justify_between()
                        .child(
                            div()
                                .text_size(px(11.))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(p.tertiary)
                                .whitespace_nowrap()
                                .child(mention_header),
                        )
                        .child(
                            h_flex()
                                .gap(px(6.))
                                .items_center()
                                .child(kbd_chip("↑↓", cx))
                                .child(kbd_chip("Tab", cx))
                                .child(kbd_chip("↵", cx))
                                .child(kbd_chip("Esc", cx)),
                        ),
                )
                .child(list)
        });

        let mut card = v_flex()
            .id("shale-composer-card")
            .test_support()
            .w_full()
            .max_w(px(760.))
            .mx_auto()
            .rounded_md()
            .bg(p.background)
            .border_1()
            .border_color(if is_focused || editing_id.is_some() {
                p.primary
            } else {
                p.border
            })
            .when(is_focused, |this| this.shadow(focus_ring_shadow(p)));

        if editing_id.is_some() {
            card = card.child(
                h_flex()
                    .px(px(12.))
                    .py(px(6.))
                    .bg(p.primary.opacity(0.10))
                    .border_b_1()
                    .border_color(p.border_subtle)
                    .items_center()
                    .justify_between()
                    .gap(px(8.))
                    .child(
                        h_flex()
                            .gap(px(6.))
                            .items_center()
                            .min_w_0()
                            .child(Icon::new(IconName::Undo2).xsmall().text_color(p.primary))
                            .child(
                                div()
                                    .text_size(px(11.5))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(p.primary_on_tint)
                                    .truncate()
                                    .child(
                                        "Editing starts a new branch — earlier replies stay safe",
                                    ),
                            ),
                    )
                    .child(
                        Button::new("cancel-edit-branch")
                            .ghost()
                            .xsmall()
                            .label("Cancel")
                            .tooltip("Cancel editing (Esc)")
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.cancel_edit_and_branch(window, cx);
                            })),
                    ),
            );
        }

        // A restored draft with its own model goes there, and says so itself.
        if self.state.composer_draft_model_notice().is_some() {
            // Shown below.
        } else if let Some(message) = self.state.active_provider_setup_notice() {
            card = card.child(self.render_provider_setup_notice(
                "composer",
                message,
                ProviderSetupTarget {
                    provider_id: self.state.active_provider_id,
                    provider: self.state.active_provider,
                    picker: ModelPickerTarget::ActiveChat,
                    offer_rescan: self.state.active_provider.is_local(),
                },
                cx,
            ));
        } else if let Some(target) = self.state.model_to_return_to() {
            card = card.child(self.render_stand_in_notice(target, cx));
        }

        let held_command = self.state.active_pending_paid_command();
        if self.state.pending_over_budget_confirm || held_command.is_some() {
            let confirm_label =
                held_command.map_or("Send anyway", |held| held.action.confirm_label());
            let regenerated_usd = held_command
                .map(|held| self.state.regenerated_picture_usd(&held.command))
                .filter(|usd| *usd > 0.0);
            let is_draft_image = makes_image && held_command.is_none();
            card = if is_draft_image || regenerated_usd.is_some() {
                let question = image_over_budget_question(
                    self.state.monthly_cost_summary().total_cost_usd,
                    self.state.monthly_budget_usd,
                    if is_draft_image {
                        next_turn_cost
                    } else {
                        regenerated_usd
                    },
                    confirm_label,
                );
                card.child(confirm_banner(
                    "composer-over-budget",
                    confirm_label,
                    question,
                    Self::confirm_over_budget_send,
                    p,
                    cx,
                ))
            } else {
                card.child(self.render_over_budget_banner(
                    "composer",
                    confirm_label,
                    held_command.and_then(|held| held.billed_model_id.as_deref()),
                    Self::confirm_over_budget_send,
                    p,
                    cx,
                ))
            };
        }

        // One folder at a time, so that every folder gets its own answer.
        if let Some(proposal) = self.state.pending_folder_proposals.first() {
            card = card.child(self.render_folder_proposal(proposal, p, cx));
        }

        let images_unsupported = self.state.staged_images_unsupported();
        if self.state.pending_text_only_images_confirm && images_unsupported {
            let has_other_content = !self.composer_input.read(cx).value().trim().is_empty()
                || attachments.iter().any(|a| !a.has_image_data());
            card = card.child(
                h_flex()
                    .id("composer-text-only-images-banner")
                    .test_support()
                    .px(px(12.))
                    .py(px(6.))
                    .bg(p.warning.opacity(0.10))
                    .border_b_1()
                    .border_color(p.warning.opacity(0.35))
                    .items_center()
                    .justify_between()
                    .gap(px(8.))
                    .child(
                        div()
                            .min_w_0()
                            .text_size(px(11.5))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(p.warning)
                            .truncate()
                            .child(format!(
                                "{} does not accept images.",
                                self.state.model_short_name(&composer_model)
                            )),
                    )
                    .child(
                        h_flex()
                            .gap(px(6.))
                            .items_center()
                            .flex_shrink_0()
                            .child(
                                Button::new("composer-images-switch-model")
                                    .outline()
                                    .xsmall()
                                    .label("Switch model")
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.open_model_picker(
                                            crate::state::ModelPickerTarget::ActiveChat,
                                            window,
                                            cx,
                                        );
                                    })),
                            )
                            .child(
                                Button::new("composer-images-drop")
                                    .outline()
                                    .xsmall()
                                    .label(if has_other_content {
                                        "Send without images"
                                    } else {
                                        "Remove images"
                                    })
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.send_without_unsupported_images(window, cx);
                                    })),
                            )
                            .child(
                                Button::new("composer-images-cancel")
                                    .ghost()
                                    .xsmall()
                                    .label("Cancel")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.state.pending_text_only_images_confirm = false;
                                        cx.notify();
                                    })),
                            ),
                    ),
            );
        }

        // Shown here instead of inside the message row so it stays on screen when the row is
        // taller than the viewport.
        let pending_delete_count = self
            .state
            .pending_delete_message_id
            .and_then(|id| Some(self.state.active_tree.as_ref()?.subtree_ids(id).len()))
            .filter(|&count| count > 0);
        if let Some(count) = pending_delete_count {
            let question = match count - 1 {
                0 => "Permanently delete the highlighted message?".to_owned(),
                1 => "Permanently delete the highlighted message and the 1 message below it?"
                    .to_owned(),
                below => format!(
                    "Permanently delete the highlighted message and the {below} messages below it on all branches?"
                ),
            };
            card = card.child(
                h_flex()
                    .id("composer-delete-message-banner")
                    .test_support()
                    .role(AccessRole::Group)
                    .aria_label(question.clone())
                    .px(px(12.))
                    .py(px(6.))
                    .bg(p.danger.opacity(0.10))
                    .border_b_1()
                    .border_color(p.danger.opacity(0.35))
                    .items_center()
                    .justify_between()
                    .gap(px(8.))
                    .child(
                        div()
                            .text_size(px(11.5))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(p.danger_on_tint)
                            .min_w_0()
                            .child(question),
                    )
                    .child(
                        h_flex()
                            .gap(px(6.))
                            .items_center()
                            .flex_shrink_0()
                            .child(
                                Button::new("composer-delete-message-confirm")
                                    .danger()
                                    .xsmall()
                                    .label("Delete")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.confirm_delete_message(cx);
                                    })),
                            )
                            .child(
                                Button::new("composer-delete-message-cancel")
                                    .ghost()
                                    .xsmall()
                                    .label("Cancel")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.state.pending_delete_message_id = None;
                                        cx.notify();
                                    })),
                            ),
                    ),
            );
        }

        if let Some(summary) = self.state.image_send_summary(text_value.as_ref()) {
            let notice = format!("{summary} Price: {next_cost_text}.");
            card = card.child(
                div()
                    .id("composer-image-notice")
                    .test_support()
                    .a11y_static_text(notice.clone())
                    .px(px(12.))
                    .py(px(6.))
                    .border_b_1()
                    .border_color(p.border_subtle)
                    .text_size(px(11.5))
                    .text_color(p.muted_foreground)
                    .child(notice),
            );
        }

        // Context chips: local knowledge folder pills + pending URL and MCP pills + attached files
        let image_total = self.state.composer_image_total();
        if !attachments.is_empty()
            || !knowledge_folders.is_empty()
            || !pending_fetches.is_empty()
            || image_total.is_some()
        {
            let mut chip_row = h_flex().px(px(12.)).pt(px(10.)).gap(px(6.)).flex_wrap();
            for (idx, folder) in knowledge_folders.into_iter().enumerate() {
                let folder_active = self.state.is_knowledge_folder_active(&folder);
                let enabled = folder_active && rag_enabled;
                let folder_id = folder.id.clone();
                let pill_text = format!("{}/ · {} files", folder.name, folder.indexed_files);
                let chip_focus = keyed_focus_handle(("focus-composer-knowledge", idx), window, cx);
                chip_row =
                    chip_row.child(
                        h_flex()
                            .id(SharedString::from(format!("composer-knowledge-{idx}")))
                            .a11y_toggle_button(enabled)
                            .test_support()
                            .aria_label(pill_text.clone())
                            .track_focus(&chip_focus)
                            .tab_index(0)
                            .tab_stop(true)
                            .cursor_pointer()
                            .h(px(24.))
                            .px(px(8.))
                            .gap(px(6.))
                            .rounded(px(6.))
                            .bg(if enabled {
                                p.primary.opacity(0.12)
                            } else {
                                p.elevated
                            })
                            .border_1()
                            .border_color(if enabled {
                                p.primary.opacity(0.38)
                            } else {
                                p.border_subtle
                            })
                            .focus_visible(|s| s.border_color(p.primary))
                            .items_center()
                            .whitespace_nowrap()
                            .flex_shrink_0()
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.set_knowledge_folder_active(&folder_id, !folder_active, cx);
                            }))
                            .child(Icon::new(IconName::FolderOpen).xsmall().text_color(
                                if enabled {
                                    p.primary
                                } else {
                                    p.muted_foreground
                                },
                            ))
                            .child(
                                div()
                                    .text_size(px(11.5))
                                    .font_weight(FontWeight::MEDIUM)
                                    .font_family(mono.clone())
                                    .font_features(tabular_mono_features())
                                    .text_color(if enabled {
                                        p.primary
                                    } else {
                                        p.muted_foreground
                                    })
                                    .whitespace_nowrap()
                                    .child(pill_text),
                            ),
                    );
            }
            for (idx, pending_url) in pending_fetches.into_iter().enumerate() {
                // The rest of the address may hold a token, so only the visible part is exposed.
                let short_url: String = pending_url.chars().take(36).collect();
                let pending_label = SharedString::from(format!("Fetching {short_url}…"));
                chip_row = chip_row.child(
                    h_flex()
                        .id(SharedString::from(format!("composer-pending-url-{idx}")))
                        .test_support()
                        .a11y_static_text(pending_label.clone())
                        .h(px(24.))
                        .px(px(8.))
                        .gap(px(6.))
                        .rounded(px(6.))
                        .bg(p.primary.opacity(0.08))
                        .border_1()
                        .border_color(p.primary.opacity(0.30))
                        .items_center()
                        .whitespace_nowrap()
                        .flex_shrink_0()
                        .child(Icon::new(IconName::Globe).xsmall().text_color(p.primary))
                        .child(
                            div()
                                .text_size(px(11.5))
                                .font_family(mono.clone())
                                .text_color(p.primary_on_tint)
                                .whitespace_nowrap()
                                .child(pending_label),
                        ),
                );
            }
            for (idx, att) in attachments.iter().enumerate() {
                let att_id = att.id;
                let att_tokens = next_turn.attachment_tokens.get(idx).copied().unwrap_or(0);
                let size_str = format_bytes(att.size_bytes);
                let tok_str = format!("~{} tok", format_number(att_tokens as u64));
                let name = att.name.clone();
                let is_snippet =
                    att.kind == AttachmentKind::TextSnippet && att.data_base64.is_some();
                let is_previewed = preview_attachment_id == Some(att_id);
                let is_unsupported = images_unsupported && att.has_image_data();
                let chip_label = if is_unsupported {
                    format!("{name} (not supported by this model)")
                } else {
                    name.clone()
                };
                let kind_icon = if is_unsupported {
                    IconName::TriangleAlert
                } else {
                    attachment_icon(att)
                };
                // An image that the model cannot read shows the warning in place of its picture.
                let thumbnail = (att.kind == AttachmentKind::Image && !is_unsupported).then(|| {
                    let view = cx.entity();
                    composer_picture(
                        &self.attachment_cache,
                        att,
                        PictureSize::Thumbnail,
                        &view,
                        cx,
                    )
                });
                let remove_label = format!("Remove {name}");
                let remove_focus = keyed_focus_handle(("focus-remove-att", idx), window, cx);
                // Keyed by attachment, not index, so the handle stays with its chip when an earlier
                // attachment is removed. The tab stop is set on the handle because GPUI ignores the
                // element's own `.tab_stop(..)` once it tracks a given handle.
                let chip_focus = keyed_focus_handle(
                    ("focus-composer-att", uuid_element_key(att_id.as_uuid(), 0)),
                    window,
                    cx,
                )
                .tab_index(0)
                .tab_stop(true);
                let opener_focus = chip_focus.clone();
                chip_row = chip_row.child(
                    h_flex()
                        .id(SharedString::from(format!("composer-att-{idx}")))
                        .role(AccessRole::Button)
                        .aria_expanded(is_previewed)
                        .test_support()
                        .aria_label(chip_label)
                        .when(is_unsupported, |chip| {
                            chip.tooltip(text_tooltip("The selected model does not accept images"))
                        })
                        .track_focus(&chip_focus)
                        .cursor_pointer()
                        .tab_index(0)
                        .shale_focus_ring(p)
                        .h(px(if thumbnail.is_some() { 48. } else { 24. }))
                        .pl(px(8.))
                        // The remove button is as tall as the chip and sits flush with its right
                        // edge, so no strip of "open preview" is left around it.
                        .pr(px(0.))
                        .gap(px(6.))
                        .rounded(px(6.))
                        .bg(if is_unsupported {
                            p.warning.opacity(0.12)
                        } else if is_previewed {
                            p.primary.opacity(0.12)
                        } else {
                            p.elevated
                        })
                        .border_1()
                        .border_color(if is_unsupported {
                            p.warning.opacity(0.45)
                        } else if is_previewed {
                            p.primary.opacity(0.45)
                        } else {
                            p.border_subtle
                        })
                        .items_center()
                        .whitespace_nowrap()
                        .flex_shrink_0()
                        .on_click(cx.listener(move |this, _, _, cx| {
                            if this.state.preview_attachment_id == Some(att_id) {
                                this.close_attachment_preview();
                            } else {
                                this.state.preview_attachment_id = Some(att_id);
                                this.attachment_preview_opener = Some(opener_focus.clone());
                            }
                            cx.notify();
                        }))
                        .child(match thumbnail {
                            Some(picture) => div()
                                .w(px(64.))
                                .h(px(40.))
                                .overflow_hidden()
                                .rounded(px(3.))
                                .child(render_picture(
                                    format!("composer-att-picture-{idx}"),
                                    &name,
                                    picture,
                                    p,
                                ))
                                .into_any_element(),
                            None => Icon::new(kind_icon)
                                .xsmall()
                                .text_color(if is_unsupported {
                                    p.warning
                                } else if is_previewed {
                                    p.primary
                                } else {
                                    p.muted_foreground
                                })
                                .into_any_element(),
                        })
                        .child(
                            div()
                                .text_size(px(12.))
                                .text_color(p.foreground)
                                .whitespace_nowrap()
                                .child(name),
                        )
                        .child(
                            div()
                                .text_size(px(11.))
                                .font_weight(FontWeight::MEDIUM)
                                .font_family(mono.clone())
                                .font_features(tabular_mono_features())
                                .text_color(if is_previewed {
                                    p.muted_foreground
                                } else {
                                    p.tertiary
                                })
                                .whitespace_nowrap()
                                .child(format!("{size_str} · {tok_str}")),
                        )
                        .when(is_snippet, |this| {
                            this.child(
                                div()
                                    .id(SharedString::from(format!("expand-att-{idx}")))
                                    .role(AccessRole::Button)
                                    .test_support()
                                    .aria_label(format!("Expand {} inline", att.name))
                                    .tooltip(text_tooltip("Expand snippet inline into composer"))
                                    .cursor_pointer()
                                    .h(MIN_POINTER_TARGET)
                                    .flex()
                                    .items_center()
                                    .tab_index(0)
                                    .shale_focus_ring(p)
                                    .px(px(4.))
                                    .rounded(px(3.))
                                    .text_size(px(10.5))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(p.primary_on_tint)
                                    .hover(|s| s.bg(p.sidebar_hover))
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        cx.stop_propagation();
                                        this.expand_snippet_attachment_inline(att_id, window, cx);
                                    }))
                                    .child("Expand"),
                            )
                        })
                        .child(
                            div()
                                .id(SharedString::from(format!("remove-att-{idx}")))
                                .role(AccessRole::Button)
                                .test_support()
                                .aria_label(remove_label)
                                .track_focus(&remove_focus)
                                .tab_index(0)
                                .tab_stop(true)
                                .cursor_pointer()
                                .size(MIN_POINTER_TARGET)
                                .flex()
                                .flex_shrink_0()
                                .items_center()
                                .justify_center()
                                .rounded(px(3.))
                                .border_1()
                                .border_color(gpui_kit::transparent_black())
                                .text_color(p.muted_foreground)
                                .hover(|s| s.text_color(p.foreground))
                                .focus_visible(|s| s.border_color(p.primary))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    cx.stop_propagation();
                                    this.state.composer_attachments.retain(|a| a.id != att_id);
                                    // Without images the banner is gone. A flag left set would
                                    // swallow the next Esc and reopen it for the next image.
                                    if !this.state.staged_images_unsupported() {
                                        this.state.pending_text_only_images_confirm = false;
                                    }
                                    if let Ok(mut cache) =
                                        this.composer_attachment_preview_cache.try_borrow_mut()
                                    {
                                        cache.remove(att_id);
                                    }
                                    if this.state.preview_attachment_id == Some(att_id) {
                                        this.state.preview_attachment_id = None;
                                    }
                                    cx.notify();
                                }))
                                .child(Icon::new(IconName::Close).xsmall()),
                        ),
                );
            }
            if let Some(total) = image_total {
                let label = if total.count == 0 {
                    "Oldest images will not be sent".to_owned()
                } else {
                    format!(
                        "{} image{} · {}{}",
                        total.count,
                        if total.count == 1 { "" } else { "s" },
                        format_bytes(total.size_bytes),
                        if total.is_over_limit {
                            " · oldest images will not be sent"
                        } else {
                            ""
                        }
                    )
                };
                let limit_hint = format!(
                    "This conversation has more images than Shale sends in one request to {}.",
                    self.state.active_provider.display_name()
                );
                chip_row = chip_row.child(
                    div()
                        .id("composer-image-total")
                        .test_support()
                        .a11y_static_text(label.clone())
                        .px(px(4.))
                        .text_size(px(11.))
                        .font_family(mono.clone())
                        .font_features(tabular_mono_features())
                        .text_color(if total.is_over_limit {
                            p.warning
                        } else {
                            p.tertiary
                        })
                        .whitespace_nowrap()
                        .when(total.is_over_limit, |this| {
                            this.tooltip(text_tooltip(limit_hint))
                        })
                        .child(label),
                );
            }
            card = card.child(chip_row);
        }

        // Why connected MCP tools are left out of the next message
        if let Some(notice) = self.state.unsent_mcp_tools_notice() {
            card = card.child(
                h_flex().px(px(12.)).pt(px(8.)).child(
                    h_flex()
                        .id("composer-tools-not-sent-chip")
                        .test_support()
                        .a11y_static_text(notice.clone())
                        .min_w_0()
                        .max_w_full()
                        .px(px(7.))
                        .py(px(3.))
                        .gap(px(5.))
                        .items_center()
                        .rounded_md()
                        .bg(p.warning.opacity(0.12))
                        .border_1()
                        .border_color(p.warning.opacity(0.35))
                        .child(
                            Icon::new(IconName::TriangleAlert)
                                .xsmall()
                                .flex_shrink_0()
                                .text_color(p.warning),
                        )
                        .child(
                            div()
                                .min_w_0()
                                .text_size(px(11.5))
                                .text_color(p.foreground)
                                .child(notice),
                        ),
                ),
            );
        }

        // Compact click-to-preview strip for the selected attachment chip
        if let Some(preview_id) = preview_attachment_id
            && let Some(att) = attachments.iter().find(|a| a.id == preview_id)
        {
            let preview_body =
                cached_attachment_preview_body(&self.composer_attachment_preview_cache, att);
            let preview_picture = (att.kind == AttachmentKind::Image).then(|| {
                let view = cx.entity();
                composer_picture(&self.attachment_cache, att, PictureSize::Preview, &view, cx)
            });
            let close_focus = keyed_focus_handle("focus-composer-att-preview-close", window, cx);
            card = card.child(
                v_flex()
                    .id("composer-att-preview")
                    .role(AccessRole::Group)
                    .aria_label(format!("Preview of {}", att.name))
                    .test_support()
                    .mx(px(12.))
                    .mt(px(8.))
                    .p(px(8.))
                    .rounded(px(6.))
                    .bg(p.surface)
                    .border_1()
                    .border_color(p.border_subtle)
                    .gap(px(4.))
                    .child(
                        h_flex()
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .text_size(px(11.))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .font_family(mono.clone())
                                    .text_color(p.muted_foreground)
                                    .child(att.name.clone()),
                            )
                            .child(
                                Button::new("composer-att-preview-close")
                                    .track_focus(&close_focus)
                                    .ghost()
                                    .xsmall()
                                    .min_w(MIN_POINTER_TARGET)
                                    .min_h(MIN_POINTER_TARGET)
                                    .icon(IconName::Close)
                                    .accessibility_label("Close attachment preview")
                                    .tooltip("Close preview")
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        let opener = this.close_attachment_preview();
                                        // The button disappears with the preview, so it must not
                                        // keep the focus. A mouse click leaves focus elsewhere.
                                        if close_focus.is_focused(window) {
                                            if let Some(opener) = opener {
                                                opener.focus(window, cx);
                                            } else {
                                                this.composer_input.update(cx, |input, cx| {
                                                    input.focus(window, cx);
                                                });
                                            }
                                        }
                                        cx.notify();
                                    })),
                            ),
                    )
                    .when_some(preview_picture, |this, picture| {
                        this.child(div().w_full().h(px(200.)).overflow_hidden().child(
                            render_picture(
                                "composer-att-preview-picture".to_owned(),
                                &att.name,
                                picture,
                                p,
                            ),
                        ))
                    })
                    .child(
                        div()
                            .text_size(px(11.5))
                            .font_family(mono.clone())
                            .text_color(p.foreground)
                            .child(preview_body),
                    ),
            );
        }

        let attach_btn_focus = keyed_focus_handle("focus-composer-attach", window, cx);
        let web_toggle = self.render_composer_web_toggle(window, cx);
        let model_picker_focus = keyed_focus_handle("focus-composer-model-picker", window, cx);
        let preset_pill_focus = keyed_focus_handle("focus-composer-preset-pill", window, cx);
        let mcp_toggle_focus = keyed_focus_handle("focus-composer-mcp-toggle", window, cx);
        let rag_toggle_focus = keyed_focus_handle("focus-composer-rag-toggle", window, cx);
        let send_stop_focus = keyed_focus_handle("focus-composer-send-stop", window, cx);
        let paste_view = cx.entity().downgrade();

        // First messages whose conversation could not be created, with a way to bring them back.
        for (idx, failed) in self.state.failed_sends.iter().enumerate() {
            let request_id = failed.request_id;
            let summary = failed_send_summary(failed);
            card =
                card.child(
                    h_flex()
                        .id(SharedString::from(format!("failed-send-{idx}")))
                        .test_support()
                        .role(AccessRole::Group)
                        .aria_label(format!("Message not sent: {summary}"))
                        .w_full()
                        .px(px(10.))
                        .py(px(6.))
                        .gap(px(8.))
                        .items_center()
                        .bg(p.surface)
                        .border_b_1()
                        .border_color(p.border_subtle)
                        .child(
                            div()
                                .text_size(px(11.))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(p.foreground)
                                .whitespace_nowrap()
                                .flex_shrink_0()
                                .child("Not sent"),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .text_size(px(12.))
                                .text_color(p.muted_foreground)
                                .truncate()
                                .child(summary),
                        )
                        .child(
                            h_flex()
                                .gap(px(4.))
                                .items_center()
                                .flex_shrink_0()
                                .child(
                                    Button::new(SharedString::from(format!(
                                        "failed-send-restore-{idx}"
                                    )))
                                    .primary()
                                    .xsmall()
                                    .label("Restore")
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.restore_failed_send(request_id, window, cx);
                                    })),
                                )
                                .child(
                                    Button::new(SharedString::from(format!(
                                        "failed-send-discard-{idx}"
                                    )))
                                    .ghost()
                                    .xsmall()
                                    .label("Discard")
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.discard_failed_send(request_id, cx);
                                    })),
                                ),
                        ),
                );
        }

        // A restored draft can go to another model than the rest of the window. Say so up front.
        if let Some(notice) = self.state.composer_draft_model_notice() {
            card = card.child(
                div()
                    .id("composer-draft-model")
                    .test_support()
                    .a11y_static_text(notice.clone())
                    .w_full()
                    .px(px(10.))
                    .py(px(6.))
                    .bg(p.surface)
                    .border_b_1()
                    .border_color(p.border_subtle)
                    .text_size(px(12.))
                    .text_color(p.foreground)
                    .child(notice),
            );
        }

        if let Some(ref active_vars) = self.active_prompt_vars {
            let mut fields_row = h_flex()
                .id("prompt-var-fields")
                .test_support()
                .flex_1()
                .min_w_0()
                // Keeps the Insert button and the toolbar in the window when there are many fields.
                .max_h(px(180.))
                .overflow_y_scroll()
                .track_scroll(&active_vars.fields_scroll)
                .flex_wrap()
                .items_center()
                .gap(px(6.));
            for (idx, (field, input_entity)) in active_vars
                .fields
                .iter()
                .zip(active_vars.inputs.iter())
                .enumerate()
            {
                fields_row = fields_row.child(
                    h_flex()
                        .items_center()
                        .gap(px(4.))
                        .child(
                            div()
                                .text_size(px(11.))
                                .font_family(mono.clone())
                                .text_color(p.tertiary)
                                .whitespace_nowrap()
                                .child(if field.required {
                                    format!("{}*:", field.name)
                                } else {
                                    format!("{}:", field.name)
                                }),
                        )
                        .child(
                            // Fields without a default usually take code or other long text.
                            div()
                                .id(SharedString::from(format!("prompt-var-input-{idx}")))
                                .test_support()
                                .w(px(if field.default_value.is_some() {
                                    140.
                                } else {
                                    280.
                                }))
                                .child(
                                    Textarea::new(input_entity)
                                        .small()
                                        .aria_label(format!("Template variable {}", field.name)),
                                ),
                        ),
                );
            }

            card = card.child(
                h_flex()
                    .id("shale-prompt-var-bar")
                    .role(AccessRole::Group)
                    .test_support()
                    .aria_label(format!(
                        "Fill template variables for {}",
                        active_vars.source.label()
                    ))
                    .w_full()
                    .px(px(10.))
                    .py(px(6.))
                    .gap(px(8.))
                    .items_center()
                    .justify_between()
                    .bg(p.surface)
                    .border_b_1()
                    .border_color(p.border_subtle)
                    .child(
                        div()
                            .px(px(6.))
                            .py(px(2.))
                            .rounded(px(4.))
                            .bg(p.primary.opacity(0.12))
                            .text_size(px(11.))
                            .font_family(mono.clone())
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(p.primary_on_tint)
                            .whitespace_nowrap()
                            .flex_shrink_0()
                            .max_w(px(200.))
                            .truncate()
                            .child(active_vars.source.label().to_owned()),
                    )
                    .child(fields_row)
                    .child(
                        h_flex()
                            .gap(px(4.))
                            .items_center()
                            .flex_shrink_0()
                            .child(
                                div()
                                    .text_size(px(10.5))
                                    .text_color(p.tertiary)
                                    .whitespace_nowrap()
                                    .child("⇧↵ newline"),
                            )
                            .child(
                                Button::new("prompt-var-insert-btn")
                                    .primary()
                                    .xsmall()
                                    .label("Insert ↵")
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.commit_prompt_var_fill(window, cx);
                                    })),
                            )
                            .child(
                                Button::new("prompt-var-cancel-btn")
                                    .ghost()
                                    .xsmall()
                                    .label("Esc")
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.cancel_prompt_var_fill(window, cx);
                                    })),
                            ),
                    ),
            );

            if let Some(suggestions) = &active_vars.suggestions {
                let mut row = h_flex()
                    .id("prompt-var-suggestions")
                    .test_support()
                    .role(AccessRole::ListBox)
                    .aria_label("Argument suggestions")
                    .w_full()
                    .px(px(10.))
                    .py(px(4.))
                    .gap(px(4.))
                    .flex_wrap()
                    .items_center()
                    .bg(p.surface)
                    .border_b_1()
                    .border_color(p.border_subtle);
                for (idx, value) in suggestions.values.iter().enumerate() {
                    let is_sel = suggestions.selected == Some(idx);
                    row = row.child(
                        div()
                            .id(SharedString::from(format!("prompt-var-suggestion-{idx}")))
                            .test_support()
                            .role(AccessRole::ListBoxOption)
                            .aria_selected(is_sel)
                            .aria_label(value.clone())
                            .cursor_pointer()
                            .max_w(px(220.))
                            .px(px(6.))
                            .py(px(2.))
                            .rounded(px(4.))
                            .border_1()
                            .border_color(if is_sel { p.primary } else { p.border_subtle })
                            .text_size(px(11.))
                            .font_family(mono.clone())
                            .text_color(if is_sel { p.primary } else { p.foreground })
                            .hover(|s| s.bg(p.sidebar_hover))
                            .truncate()
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.accept_fill_suggestion(idx, window, cx);
                            }))
                            .child(value.clone()),
                    );
                }
                card = card.child(row);
            }
        }

        if let Some(hint) = self.template_draft_hint(&text_value) {
            card = card.child(
                h_flex()
                    .id("composer-template-hint")
                    .test_support()
                    .role(AccessRole::Group)
                    .aria_label(hint.clone())
                    .w_full()
                    .px(px(12.))
                    .pt(px(6.))
                    .gap(px(8.))
                    .items_center()
                    .justify_between()
                    .text_size(px(11.))
                    .text_color(p.muted_foreground)
                    .child(div().flex_1().min_w_0().child(hint))
                    .child(
                        Button::new("composer-keep-as-text-btn")
                            .ghost()
                            .xsmall()
                            .label("Keep as text")
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.keep_draft_as_text(cx);
                                this.composer_input
                                    .update(cx, |input, cx| input.focus(window, cx));
                            })),
                    ),
            );
        }

        card = card
            .children(self.render_folder_setup_line("composer-folder-setup", cx))
            .child(
                div()
                    .id("composer-input-wrap")
                    .role(AccessRole::Group)
                    // Lets `register_keybindings` target this input and no other.
                    .key_context("ShaleComposer")
                    .test_support()
                    .aria_label(send_hint.clone())
                    .tooltip(text_tooltip(send_hint.clone()))
                    .px_3()
                    .py_2()
                    .child(
                        Textarea::new(&self.composer_input)
                            .appearance(false)
                            .aria_label("Message composer")
                            .on_paste(move |item, window, cx| {
                                paste_view
                                    .update(cx, |this, cx| {
                                        this.handle_composer_paste(item, window, cx)
                                    })
                                    .unwrap_or(false)
                            }),
                    ),
            )
            .child(
                h_flex()
                    .id("composer-toolbar")
                    .test_support()
                    .w_full()
                    .min_h(px(32.))
                    .px_2()
                    .pb_1()
                    .items_center()
                    .justify_between()
                    .flex_wrap()
                    .gap_x(px(8.))
                    .gap_y(px(6.))
                    .min_w_0()
                    .child(
                        // Left controls: paperclip attach, model picker, preset pill, MCP toggle, RAG toggle
                        h_flex()
                            .id("composer-toolbar-left")
                            .test_support()
                            .min_w_0()
                            .max_w_full()
                            .flex_wrap()
                            .gap_x(px(6.))
                            .gap_y(px(4.))
                            .items_center()
                            .child(
                                div()
                                    .id("composer-attach-btn")
                                    .role(AccessRole::Button)
                                    .test_support()
                                    .aria_label("Attach file")
                                    .tooltip(text_tooltip(format!(
                                        "Attach file ({}) or type @ for context",
                                        platform_shortcut("⌘U", "Ctrl+U")
                                    )))
                                    .track_focus(&attach_btn_focus)
                                    .tab_index(0)
                                    .cursor_pointer()
                                    .tab_stop(true)
                                    .size(px(24.))
                                    .rounded_md()
                                    .border_1()
                                    .border_color(p.border_subtle)
                                    .hover(|s| s.bg(p.sidebar_hover).border_color(p.border))
                                    .active(|s| s.bg(p.elevated))
                                    .shale_focus_ring(p)
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .flex_shrink_0()
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.prompt_attach_files(window, cx);
                                    }))
                                    .child(
                                        Icon::new(IconName::Plus)
                                            .xsmall()
                                            .text_color(p.muted_foreground),
                                    ),
                            )
                            .child(self.render_dictation_button(window, cx))
                            .child(web_toggle)
                            .child(
                                div()
                                    .id("composer-model-picker")
                                    .role(AccessRole::Button)
                                    .aria_expanded(
                                        self.state.model_picker_target
                                            == Some(crate::state::ModelPickerTarget::ActiveChat),
                                    )
                                    .test_support()
                                    .aria_label(format!("Active model: {model_label}"))
                                    .tooltip(text_tooltip(format!(
                                        "Model: {model_label} (click to choose)"
                                    )))
                                    .track_focus(&model_picker_focus)
                                    .tab_index(0)
                                    .cursor_pointer()
                                    .tab_stop(true)
                                    .h(px(24.))
                                    .w(px(model_pill_w))
                                    .px_2()
                                    .rounded_md()
                                    .bg(p.elevated.opacity(0.75))
                                    .border_1()
                                    .border_color(
                                        if self.state.model_picker_target
                                            == Some(crate::state::ModelPickerTarget::ActiveChat)
                                        {
                                            p.primary
                                        } else {
                                            p.border_subtle
                                        },
                                    )
                                    .hover(|s| s.bg(p.sidebar_hover).border_color(p.border))
                                    .active(|s| s.bg(p.elevated))
                                    .shale_focus_ring(p)
                                    .flex()
                                    .items_center()
                                    .gap(px(6.))
                                    .flex_shrink_0()
                                    .whitespace_nowrap()
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.open_model_picker(
                                            crate::state::ModelPickerTarget::ActiveChat,
                                            window,
                                            cx,
                                        );
                                    }))
                                    .child(provider_dot(provider, cx))
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .text_size(px(12.))
                                            .font_family(mono.clone())
                                            .font_features(tabular_mono_features())
                                            .text_color(p.foreground)
                                            .truncate()
                                            .child(model_label),
                                    )
                                    .child(
                                        Icon::new(IconName::ChevronDown)
                                            .xsmall()
                                            .flex_shrink_0()
                                            .text_color(p.muted_foreground),
                                    ),
                            )
                            .child(
                                div()
                                    .id("composer-preset-pill")
                                    .role(AccessRole::Button)
                                    .test_support()
                                    .aria_label(format!("Preset: {preset_name}"))
                                    .track_focus(&preset_pill_focus)
                                    .tab_index(0)
                                    .cursor_pointer()
                                    .tab_stop(true)
                                    .h(px(24.))
                                    .max_w(px(preset_pill_max_w))
                                    .px_2()
                                    .rounded_md()
                                    .text_size(px(12.))
                                    .border_1()
                                    .border_color(p.border)
                                    .hover(|s| s.bg(p.sidebar_hover))
                                    .active(|s| s.bg(p.elevated))
                                    .shale_focus_ring(p)
                                    .tooltip(text_tooltip(preset_tip))
                                    .flex()
                                    .items_center()
                                    .flex_shrink_0()
                                    .whitespace_nowrap()
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.open_command_palette(window, cx);
                                    }))
                                    .child(
                                        div()
                                            .min_w_0()
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(p.muted_foreground)
                                            .truncate()
                                            .child(preset_name),
                                    ),
                            )
                            .child(
                                div()
                                    .id("composer-mcp-toggle")
                                    .a11y_toggle_button(mcp_enabled)
                                    .test_support()
                                    .aria_label(mcp_label.clone())
                                    .tooltip(text_tooltip(mcp_label))
                                    .track_focus(&mcp_toggle_focus)
                                    .tab_index(0)
                                    .cursor_pointer()
                                    .tab_stop(true)
                                    .h(px(24.))
                                    .px_2()
                                    .rounded_md()
                                    .border_1()
                                    .border_color(if mcp_enabled {
                                        p.primary.opacity(0.35)
                                    } else {
                                        p.border_subtle
                                    })
                                    .when(mcp_enabled, |this| this.bg(p.primary.opacity(0.10)))
                                    .hover(|s| s.bg(p.sidebar_hover))
                                    .active(|s| s.bg(p.elevated))
                                    .shale_focus_ring(p)
                                    .flex()
                                    .items_center()
                                    .gap(px(5.))
                                    .flex_shrink_0()
                                    .whitespace_nowrap()
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.toggle_composer_mcp(window, cx);
                                    }))
                                    .child(Icon::new(IconName::Cpu).xsmall().text_color(
                                        if mcp_enabled {
                                            p.primary
                                        } else {
                                            p.muted_foreground
                                        },
                                    ))
                                    .child(
                                        div()
                                            .text_size(px(11.5))
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(if mcp_enabled {
                                                p.primary
                                            } else {
                                                p.muted_foreground
                                            })
                                            .whitespace_nowrap()
                                            .child("MCP"),
                                    )
                                    .child(
                                        div()
                                            .h(px(16.))
                                            .min_w(px(18.))
                                            .px(px(5.))
                                            .rounded_full()
                                            .bg(if mcp_enabled {
                                                p.primary.opacity(0.20)
                                            } else {
                                                p.elevated
                                            })
                                            .flex()
                                            .items_center()
                                            .justify_center()
                                            .text_size(px(11.))
                                            .font_family(mono.clone())
                                            .font_features(tabular_mono_features())
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(if mcp_enabled {
                                                p.primary
                                            } else {
                                                p.muted_foreground
                                            })
                                            .whitespace_nowrap()
                                            .child(if mcp_enabled {
                                                format!("{mcp_count}")
                                            } else {
                                                "Off".into()
                                            }),
                                    ),
                            )
                            .when(!self.state.knowledge_folders.is_empty(), |this| {
                                // With no folder on in this chat, the button still
                                // shows the setting ("0" or "Off"), because a click
                                // changes it for every chat.
                                let active_rag = rag_enabled && enabled_folder_count > 0;
                                this.child(
                                    div()
                                        .id("composer-knowledge-toggle")
                                        .a11y_toggle_button(active_rag)
                                        .test_support()
                                        .aria_label(if active_rag {
                                            format!(
                                                "Knowledge RAG enabled ({enabled_folder_count})"
                                            )
                                        } else if rag_enabled {
                                            "Knowledge RAG enabled, no folder on in this chat"
                                                .into()
                                        } else {
                                            "Knowledge RAG disabled".into()
                                        })
                                        .track_focus(&rag_toggle_focus)
                                        .tab_index(0)
                                        .cursor_pointer()
                                        .tab_stop(true)
                                        .h(px(24.))
                                        .px_2()
                                        .rounded_md()
                                        .border_1()
                                        .border_color(if active_rag {
                                            p.primary.opacity(0.35)
                                        } else {
                                            p.border_subtle
                                        })
                                        .when(active_rag, |el| el.bg(p.primary.opacity(0.10)))
                                        .hover(|s| s.bg(p.sidebar_hover))
                                        .active(|s| s.bg(p.elevated))
                                        .shale_focus_ring(p)
                                        .flex()
                                        .items_center()
                                        .gap(px(5.))
                                        .flex_shrink_0()
                                        .whitespace_nowrap()
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.toggle_knowledge_rag(cx);
                                        }))
                                        .child(Icon::new(IconName::FolderOpen).xsmall().text_color(
                                            if active_rag {
                                                p.primary
                                            } else {
                                                p.muted_foreground
                                            },
                                        ))
                                        .child(
                                            div()
                                                .id("composer-knowledge-toggle-label")
                                                .test_support()
                                                .text_size(px(11.5))
                                                .font_weight(FontWeight::MEDIUM)
                                                .text_color(if active_rag {
                                                    p.primary
                                                } else {
                                                    p.muted_foreground
                                                })
                                                .whitespace_nowrap()
                                                .child("RAG"),
                                        )
                                        .child(
                                            div()
                                                .h(px(16.))
                                                .min_w(px(18.))
                                                .px(px(5.))
                                                .rounded_full()
                                                .bg(if active_rag {
                                                    p.primary.opacity(0.20)
                                                } else {
                                                    p.elevated
                                                })
                                                .flex()
                                                .items_center()
                                                .justify_center()
                                                .text_size(px(11.))
                                                .font_family(mono.clone())
                                                .font_features(tabular_mono_features())
                                                .font_weight(FontWeight::MEDIUM)
                                                .text_color(if active_rag {
                                                    p.primary
                                                } else {
                                                    p.muted_foreground
                                                })
                                                .whitespace_nowrap()
                                                .child(if rag_enabled {
                                                    format!("{enabled_folder_count}")
                                                } else {
                                                    "Off".into()
                                                }),
                                        ),
                                )
                            }),
                    )
                    .child({
                        let gauge_focus =
                            keyed_focus_handle("focus-composer-context-gauge", window, cx);
                        let compact_chip_focus =
                            keyed_focus_handle("focus-composer-compact-chip", window, cx);
                        let gauge_color = match next_budget.status {
                            shale_core::BudgetStatus::Healthy => p.primary,
                            shale_core::BudgetStatus::Warning => p.warning,
                            shale_core::BudgetStatus::Critical => p.danger,
                        };
                        let compact_chip_text = match next_budget.status {
                            shale_core::BudgetStatus::Warning => p.warning_on_tint,
                            _ => gauge_color,
                        };
                        let gauge_pct_display = next_budget.utilization_pct.round() as u64;
                        let gauge_ratio =
                            (next_budget.utilization_pct / 100.0).clamp(0.0, 1.0) as f32;
                        let gauge_text = if ultra_compact_toolbar {
                            format!("{gauge_pct_display}%")
                        } else {
                            format!(
                                "{gauge_pct_display}% · {}/{}",
                                format_compact_tokens(next_budget.used_tokens),
                                format_compact_tokens(next_budget.limit_tokens),
                            )
                        };
                        let cost_suffix = match next_turn_cost {
                            None if makes_image => " · Price unknown".to_owned(),
                            None => " · cost unknown".to_owned(),
                            Some(_) => format!(" · {next_cost_text}"),
                        };
                        let reserve_suffix = match next_budget.reserved_output_tokens {
                            0 => String::new(),
                            reserved => {
                                format!(" ({} reserved for the reply)", format_compact_tokens(reserved))
                            }
                        };
                        let gauge_tooltip = format!(
                            "System {} + History {} + Attachments {} + Draft {} + Tools {} + Knowledge {} = {} / {}{}{}",
                            format_number(next_budget.breakdown.system_tokens as u64),
                            format_number(next_budget.breakdown.history_tokens as u64),
                            format_number(next_budget.breakdown.attachment_tokens as u64),
                            format_number(next_budget.breakdown.draft_tokens as u64),
                            format_number(next_budget.breakdown.tools_tokens as u64),
                            format_number(next_budget.breakdown.retrieval_tokens as u64),
                            format_compact_tokens(next_budget.used_tokens),
                            format_compact_tokens(next_budget.limit_tokens),
                            reserve_suffix,
                            cost_suffix,
                        );
                        let gauge_aria = format!(
                            "Context window {}% ({} / {} tokens, {})",
                            gauge_pct_display,
                            format_number(next_budget.used_tokens as u64),
                            format_number(next_budget.limit_tokens as u64),
                            ShaleUiState::budget_status_label(next_budget.status),
                        );
                        let show_compact_chip =
                            next_budget.should_suggest_compaction() && has_branch_messages;
                        let compacting = self.state.compaction_in_progress;

                        // Right controls: optional compact chip + live context gauge + draft estimate + Send/Stop
                        h_flex()
                            .id("composer-toolbar-right")
                            .test_support()
                            .min_w_0()
                            .max_w_full()
                            .ml_auto()
                            .flex_wrap()
                            .justify_end()
                            .gap_x(px(6.))
                            .gap_y(px(4.))
                            .items_center()
                            .when(show_compact_chip, |this| {
                                this.child(
                                    div()
                                        .id("composer-compact-branch-chip")
                                        .role(AccessRole::Button)
                                        .test_support()
                                        .aria_label("Compact branch")
                                        .track_focus(&compact_chip_focus)
                                        .tab_index(0)
                                        .tab_stop(true)
                                        .cursor_pointer()
                                        .h(px(24.))
                                        .px(px(7.))
                                        .rounded_md()
                                        .bg(gauge_color.opacity(0.10))
                                        .border_1()
                                        .border_color(gauge_color.opacity(0.42))
                                        .hover(|s| s.bg(gauge_color.opacity(0.14)))
                                        .shale_focus_ring(p)
                                        .tooltip(text_tooltip(format!(
                                            "Summarize & compact active branch ({})",
                                            platform_shortcut("⌘⇧M", "Ctrl+Shift+M")
                                        )))
                                        .flex()
                                        .items_center()
                                        .gap(px(4.))
                                        .flex_shrink_0()
                                        .whitespace_nowrap()
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.compact_active_branch(window, cx);
                                        }))
                                        .child(
                                            div()
                                                .text_size(px(11.))
                                                .font_weight(FontWeight::SEMIBOLD)
                                                .text_color(compact_chip_text)
                                                .whitespace_nowrap()
                                                .child(if compacting {
                                                    "Compacting…"
                                                } else {
                                                    "Compact branch"
                                                }),
                                        ),
                                )
                            })
                            .child(
                                v_flex()
                                    .id("composer-context-gauge")
                                    .role(AccessRole::Button)
                                    .aria_expanded(self.state.context_budget_popover_open)
                                    .test_support()
                                    .aria_label(gauge_aria)
                                    .track_focus(&gauge_focus)
                                    .tab_index(0)
                                    .tab_stop(true)
                                    .cursor_pointer()
                                    .h(px(24.))
                                    .max_w(px(96.))
                                    .px(px(6.))
                                    .py(px(2.))
                                    .rounded_md()
                                    .bg(if self.state.context_budget_popover_open {
                                        p.elevated
                                    } else {
                                        p.elevated.opacity(0.55)
                                    })
                                    .border_1()
                                    .border_color(
                                        if self.state.context_budget_popover_open
                                            || next_budget.status
                                                != shale_core::BudgetStatus::Healthy
                                        {
                                            gauge_color.opacity(0.55)
                                        } else {
                                            p.border_subtle
                                        },
                                    )
                                    .hover(|s| s.bg(p.sidebar_hover))
                                    .shale_focus_ring(p)
                                    .tooltip(text_tooltip(gauge_tooltip))
                                    .justify_center()
                                    .gap(px(2.))
                                    .flex_shrink_0()
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.toggle_context_budget_popover(cx);
                                    }))
                                    .child(
                                        div()
                                            .text_size(px(10.5))
                                            .font_weight(FontWeight::MEDIUM)
                                            .font_family(mono.clone())
                                            .font_features(tabular_mono_features())
                                            .text_color(
                                                if next_budget.status
                                                    == shale_core::BudgetStatus::Healthy
                                                {
                                                    p.muted_foreground
                                                } else {
                                                    gauge_color
                                                },
                                            )
                                            .truncate()
                                            .whitespace_nowrap()
                                            .child(gauge_text),
                                    )
                                    .child(
                                        div()
                                            .w_full()
                                            .h(px(3.))
                                            .rounded_full()
                                            .bg(p.border_subtle)
                                            .overflow_hidden()
                                            .child(
                                                div()
                                                    .h_full()
                                                    .w(relative(gauge_ratio))
                                                    .bg(gauge_color),
                                            ),
                                    ),
                            )
                            .when(tok_est > 0, |this| {
                                let label = format!("~{} tok", format_number(tok_est as u64));
                                this.child(
                                    div()
                                        .id("composer-token-estimate")
                                        .test_support()
                                        .a11y_static_text(label.clone())
                                        .text_size(px(11.))
                                        .font_weight(FontWeight::MEDIUM)
                                        .font_family(mono.clone())
                                        .font_features(tabular_mono_features())
                                        .text_color(p.tertiary)
                                        .whitespace_nowrap()
                                        .flex_shrink_0()
                                        .child(label),
                                )
                            })
                            .child(if is_streaming {
                                div()
                                    .id("composer-stop-btn")
                                    .role(AccessRole::Button)
                                    .test_support()
                                    .aria_label("Stop generation")
                                    .track_focus(&send_stop_focus)
                                    .tab_index(0)
                                    .cursor_pointer()
                                    .tab_stop(true)
                                    .size(px(28.))
                                    .rounded_md()
                                    .bg(p.foreground)
                                    .hover(|s| s.opacity(0.88))
                                    .active(|s| s.opacity(0.72))
                                    .shale_focus_ring_shadow_only(p)
                                    .tooltip(text_tooltip(format!(
                                        "Stop generation ({})",
                                        platform_shortcut("⌘.", "Ctrl+.")
                                    )))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .flex_shrink_0()
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.stop_generation(cx);
                                    }))
                                    .child(
                                        Icon::new(IconName::Square)
                                            .xsmall()
                                            .text_color(p.background),
                                    )
                                    .into_any_element()
                            } else {
                                div()
                                    .id("composer-send-btn")
                                    .role(AccessRole::Button)
                                    .test_support()
                                    .aria_label("Send message")
                                    .track_focus(&send_stop_focus)
                                    .tab_index(0)
                                    .cursor_pointer()
                                    .tab_stop(true)
                                    .size(px(28.))
                                    .rounded_md()
                                    .bg(if has_sendable {
                                        p.foreground
                                    } else {
                                        p.elevated
                                    })
                                    .when(has_sendable, |this| {
                                        this.hover(|s| s.opacity(0.88)).active(|s| s.opacity(0.72))
                                    })
                                    .when(!has_sendable, |this| {
                                        this.hover(|s| s.bg(p.sidebar_hover))
                                            .active(|s| s.bg(p.border))
                                    })
                                    .shale_focus_ring_shadow_only(p)
                                    .tooltip(text_tooltip(send_hint))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .flex_shrink_0()
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.submit_composer(window, cx);
                                    }))
                                    .child(Icon::new(IconName::ArrowUp).xsmall().text_color(
                                        if has_sendable {
                                            p.background
                                        } else {
                                            p.tertiary
                                        },
                                    ))
                                    .into_any_element()
                            })
                    }),
            );

        // Floating Context Budget Breakdown popover
        let context_popover = self.state.context_budget_popover_open.then(|| {
            let b = next_budget.breakdown;
            let row = |label: &'static str, value: String| {
                h_flex()
                    .justify_between()
                    .items_center()
                    .gap(px(12.))
                    .child(
                        div()
                            .text_size(px(11.5))
                            .text_color(p.muted_foreground)
                            .child(label),
                    )
                    .child(
                        div()
                            .text_size(px(11.5))
                            .font_family(mono.clone())
                            .font_features(tabular_mono_features())
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(p.foreground)
                            .whitespace_nowrap()
                            .child(value),
                    )
            };
            v_flex()
                .id("context-budget-popover")
                .role(AccessRole::Group)
                .test_support()
                .aria_label("Context budget breakdown")
                .w(px(280.))
                .ml_auto()
                .p(px(10.))
                .gap(px(5.))
                .rounded(px(8.))
                .bg(p.elevated)
                .border_1()
                .border_color(p.border)
                .shadow_lg()
                .child(
                    h_flex()
                        .justify_between()
                        .items_center()
                        .pb(px(4.))
                        .border_b_1()
                        .border_color(p.border_subtle)
                        .child(
                            div()
                                .text_size(px(11.))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(p.foreground)
                                .child("CONTEXT WINDOW BREAKDOWN"),
                        )
                        .child(
                            div()
                                .text_size(px(11.))
                                .font_family(mono.clone())
                                .font_features(tabular_mono_features())
                                .text_color(p.tertiary)
                                .child(format!("{:.1}%", next_budget.utilization_pct)),
                        ),
                )
                .child(row(
                    "System prompt",
                    format!("{} tok", format_number(b.system_tokens as u64)),
                ))
                .child(row(
                    "Conversation history",
                    format!("{} tok", format_number(b.history_tokens as u64)),
                ))
                .child(row(
                    "Attachments",
                    format!("{} tok", format_number(b.attachment_tokens as u64)),
                ))
                .child(row(
                    "Current draft",
                    format!("{} tok", format_number(b.draft_tokens as u64)),
                ))
                .child(row(
                    "MCP tools",
                    format!("{} tok", format_number(b.tools_tokens as u64)),
                ))
                .child(row(
                    "Knowledge passages (up to)",
                    format!("{} tok", format_number(b.retrieval_tokens as u64)),
                ))
                .child(div().h(px(1.)).bg(p.border_subtle))
                .child(row(
                    "Context size",
                    format!(
                        "{} tok",
                        format_number(self.state.active_context_window() as u64)
                    ),
                ))
                .child(row(
                    "Reserved for the reply",
                    format!(
                        "{} tok",
                        format_number(next_budget.reserved_output_tokens as u64)
                    ),
                ))
                .child(row(
                    "Remaining headroom",
                    format!("{} tok", format_number(next_budget.remaining_tokens as u64)),
                ))
                .child(row("Est. next turn cost", next_cost_text.clone()))
                .when(has_branch_messages, |this| {
                    let compacting = self.state.compaction_in_progress;
                    this.child(
                        h_flex().pt(px(4.)).justify_end().child(
                            Button::new("popover-compact-branch-btn")
                                .outline()
                                .xsmall()
                                .label(if compacting {
                                    "Compacting…"
                                } else {
                                    "Compact branch"
                                })
                                .disabled(compacting || self.state.is_streaming())
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.compact_active_branch(window, cx);
                                })),
                        ),
                    )
                })
        });

        v_flex()
            .id("shale-composer")
            .role(AccessRole::Group)
            .aria_label("Message composer")
            .test_support()
            // Clicks on parts that are not focusable stay in the composer instead of moving focus to
            // the window root, where the approve and deny shortcuts are active.
            .key_context("ShaleComposerArea")
            .track_focus(&self.composer_area_focus)
            .relative()
            .w_full()
            .px_4()
            .pt_1()
            .pb_2()
            .flex_shrink_0()
            .bg(p.background)
            .border_t_1()
            .border_color(p.border_subtle)
            .drag_over::<gpui_kit::ExternalPaths>(move |style, _, _, _| {
                style.border_color(p.primary).bg(p.primary.opacity(0.08))
            })
            .when_some(slash_menu, |this, menu| {
                this.child(
                    div()
                        .absolute()
                        .left_0()
                        .right_0()
                        .bottom(relative(1.0))
                        .px_4()
                        .pb(px(6.))
                        .child(menu),
                )
            })
            .when_some(mention_menu, |this, menu| {
                this.child(
                    div()
                        .absolute()
                        .left_0()
                        .right_0()
                        .bottom(relative(1.0))
                        .px_4()
                        .pb(px(6.))
                        .child(menu),
                )
            })
            .when_some(context_popover, |this, popover| {
                this.child(
                    div()
                        .absolute()
                        .left_0()
                        .right_0()
                        .bottom(relative(1.0))
                        .px_4()
                        .pb(px(6.))
                        .child(div().w_full().max_w(px(760.)).mx_auto().child(popover)),
                )
            })
            .child(card)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn composer_model_pill_width_steps_monotonically_with_center_width() {
        let ultra = composer_model_pill_width(480.0);
        let compact = composer_model_pill_width(600.0);
        let standard = composer_model_pill_width(760.0);

        assert!(ultra < compact);
        assert!(compact < standard);
        assert!(ultra >= 120.0);
        assert!(standard <= 220.0);
    }

    #[test]
    fn composer_preset_pill_max_width_is_bounded() {
        let ultra = composer_preset_pill_max_width(480.0);
        let standard = composer_preset_pill_max_width(760.0);

        assert!(ultra < standard);
        assert!(ultra >= 72.0);
        assert!(standard <= 140.0);
    }

    fn make_text_attachment(id: AttachmentId, name: &str, text: &str) -> Attachment {
        Attachment {
            id,
            name: name.to_owned(),
            mime_type: "text/plain".to_owned(),
            kind: AttachmentKind::TextSnippet,
            size_bytes: text.len() as u64,
            path: None,
            data_base64: Some(shale_core::encode_base64(text.as_bytes())),
        }
    }

    #[test]
    fn attachment_preview_cache_hits_on_repeated_renders_including_large_payloads() {
        let cache = RefCell::new(ComposerAttachmentPreviewCache::default());
        // Multi-megabyte text attachment (>2 MiB raw, >2.6 MiB base64).
        let mut big_text = String::from("line 1\nline 2\nline 3\nline 4\nline 5\n");
        big_text.push_str(&"payload line for stress test\n".repeat(80_000));
        let att = make_text_attachment(AttachmentId::new(), "huge.log", &big_text);

        let first = cached_attachment_preview_body(&cache, &att);
        let second = cached_attachment_preview_body(&cache, &att);
        let third = cached_attachment_preview_body(&cache, &att);

        assert_eq!(first.as_ref(), "line 1\nline 2\nline 3\nline 4");
        // Identical Arc<str> pointer proves O(1) reuse without re-decoding base64.
        assert_eq!(first.as_ptr(), second.as_ptr());
        assert_eq!(first.as_ptr(), third.as_ptr());
        assert_eq!(cache.borrow().computations(), 1);
        assert_eq!(cache.borrow().len(), 1);
    }

    #[test]
    fn attachment_preview_cache_truncates_over_280_chars_and_invalidates_on_change() {
        let cache = RefCell::new(ComposerAttachmentPreviewCache::default());
        let id = AttachmentId::new();
        let long_line = "a".repeat(320);
        let mut att = make_text_attachment(id, "long.txt", &long_line);

        let first = cached_attachment_preview_body(&cache, &att);
        assert_eq!(first.chars().count(), 280);
        assert!(first.ends_with('…'));
        assert_eq!(cache.borrow().computations(), 1);

        // Mutating attachment payload with the same id invalidates and recomputes.
        let updated_text = "updated first line\nsecond line";
        att.data_base64 = Some(shale_core::encode_base64(updated_text.as_bytes()));
        att.size_bytes = updated_text.len() as u64;
        let second = cached_attachment_preview_body(&cache, &att);
        assert_eq!(second.as_ref(), updated_text);
        assert_ne!(first.as_ptr(), second.as_ptr());
        assert_eq!(cache.borrow().computations(), 2);
        assert_eq!(cache.borrow().len(), 1);

        // Explicit removal evicts the cached entry so a subsequent lookup recomputes.
        cache.borrow_mut().remove(id);
        assert_eq!(cache.borrow().len(), 0);
        let third = cached_attachment_preview_body(&cache, &att);
        assert_eq!(third.as_ref(), updated_text);
        assert_eq!(cache.borrow().computations(), 3);
    }

    #[test]
    fn attachment_preview_cache_handles_images_invalid_base64_and_enforces_cap() {
        let cache = RefCell::new(ComposerAttachmentPreviewCache::default());

        let image = Attachment {
            id: AttachmentId::new(),
            name: "shot.png".to_owned(),
            mime_type: "image/png".to_owned(),
            kind: AttachmentKind::Image,
            size_bytes: 2048,
            path: None,
            data_base64: None,
        };
        let img_a = cached_attachment_preview_body(&cache, &image);
        let img_b = cached_attachment_preview_body(&cache, &image);
        assert!(img_a.starts_with("Image attachment (image/png)"));
        assert_eq!(img_a, img_b);
        assert_eq!(cache.borrow().computations(), 1);

        let invalid = Attachment {
            id: AttachmentId::new(),
            name: "broken.bin".to_owned(),
            mime_type: "application/octet-stream".to_owned(),
            kind: AttachmentKind::File,
            size_bytes: 512,
            path: None,
            data_base64: Some("!!!not-valid-base64!!!".to_owned()),
        };
        let fallback_a = cached_attachment_preview_body(&cache, &invalid);
        let fallback_b = cached_attachment_preview_body(&cache, &invalid);
        assert_eq!(fallback_a.as_ref(), "broken.bin (512 B)");
        assert_eq!(fallback_a, fallback_b);
        assert_eq!(cache.borrow().computations(), 2);

        for i in 0..(ComposerAttachmentPreviewCache::CAP + 12) {
            let att = make_text_attachment(
                AttachmentId::new(),
                &format!("file-{i}.txt"),
                &format!("content {i}"),
            );
            let _ = cached_attachment_preview_body(&cache, &att);
        }
        assert_eq!(cache.borrow().len(), ComposerAttachmentPreviewCache::CAP);

        cache.borrow_mut().clear();
        assert_eq!(cache.borrow().len(), 0);
    }
}
