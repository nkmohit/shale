//! Docked hairline chat composer with slash-command picker, knowledge pill, attachments, and toolbar.
//!
//! The field follows the GPUI `input` example (flat inset, border chrome). Send uses the
//! gpui.rs counter's inverted button. Shortcut text lives in tooltips.

use gpui_kit::TestSupportExt as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::Textarea;
use gpui_kit::component::{ActiveTheme as _, Icon, IconName, Sizable as _, h_flex, v_flex};
use gpui_kit::{
    Context, Focusable as _, FontWeight, InteractiveElement as _, IntoElement, ParentElement as _,
    SharedString, Styled as _, Window, div, prelude::*, px, relative,
};

use shale_core::{
    AppCommand, AttachmentKind, MentionCategory, decode_base64_utf8, estimate_attachment_tokens,
};

use crate::state::{MentionEntry, SendMode, filtered_slash_commands, short_preset_label};
use crate::theme::{
    ShalePalette, focus_ring_shadow, format_bytes, format_number, kbd_chip, platform_shortcut,
    popover_shadow, provider_dot, tabular_mono_features, text_tooltip,
};
use crate::views::{ShaleRootView, keyed_focus_handle};

/// Center pane width below which the composer toolbar uses compact pill widths.
const COMPACT_TOOLBAR_WIDTH: f32 = 640.0;
/// Center pane width below which the composer toolbar hides secondary chip text.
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

impl ShaleRootView {
    pub(crate) fn render_composer(
        &self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let p = ShalePalette::from_app(cx);
        let mono = cx.theme().mono_font_family.clone();
        let text_value = self.composer_input.read(cx).value();
        let has_text = !text_value.trim().is_empty();
        let tok_est = self.state.composer_token_estimate(&text_value);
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

        let model_label = self.state.active_model_short_name();
        let provider = self.state.active_provider;
        let preset_name = self
            .state
            .active_preset()
            .map(|pr| short_preset_label(&pr.name))
            .unwrap_or_else(|| "General".into());
        let preset_slot = self
            .state
            .active_preset()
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
        let mcp_enabled = self.state.mcp_enabled_in_composer;
        let rag_enabled = self.state.knowledge_rag_enabled;
        let enabled_folder_count = self
            .state
            .knowledge_folders
            .iter()
            .filter(|f| f.enabled)
            .count();
        let attachments = self.state.composer_attachments.clone();
        let has_sendable = has_text || !attachments.is_empty();
        let pending_urls = self.state.pending_url_fetches.clone();
        let preview_attachment_id = self.state.preview_attachment_id;
        let drag_over_composer = self.state.drag_over_composer;
        let knowledge_folders = self.state.knowledge_folders.clone();
        let editing_id = self.state.editing_message_id;

        // Floating Slash Command Picker (`/`)
        let slash_commands = if self.state.slash_menu_open {
            filtered_slash_commands(&text_value)
        } else {
            Vec::new()
        };
        let slash_selected = if slash_commands.is_empty() {
            0
        } else {
            self.state.slash_menu_selected.min(slash_commands.len() - 1)
        };

        let slash_menu = (!slash_commands.is_empty()).then(|| {
            let mut list = v_flex().w_full().py(px(6.));
            for (idx, cmd) in slash_commands.iter().enumerate() {
                let is_sel = idx == slash_selected;
                let cmd_name = cmd.name;
                list = list.child(
                    div()
                        .id(SharedString::from(format!("slash-cmd-{idx}")))
                        .test_support()
                        .aria_label(cmd_name)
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
                                        .child(cmd.name),
                                )
                                .child(
                                    div()
                                        .text_size(px(12.))
                                        .text_color(p.muted_foreground)
                                        .truncate()
                                        .child(cmd.description),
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
                                .child(cmd.category),
                        ),
                );
            }

            v_flex()
                .id("shale-slash-menu")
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
        });

        // Floating `@` Context Mention Popover (`@file`, `@folder`, `@knowledge`, `@url`)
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
                    };

                    list = list.child(
                        div()
                            .id(SharedString::from(format!("mention-item-{idx}")))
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
                                    .text_color(p.primary)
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

        // Drag-and-drop overlay banner when external paths are dragged over the composer
        if drag_over_composer {
            card = card.child(
                h_flex()
                    .id("composer-drop-overlay")
                    .test_support()
                    .aria_label("Drop files to attach or folders to index locally")
                    .px(px(12.))
                    .py(px(6.))
                    .bg(p.primary.opacity(0.12))
                    .border_b_1()
                    .border_color(p.primary.opacity(0.45))
                    .items_center()
                    .gap(px(8.))
                    .child(
                        Icon::new(IconName::FolderOpen)
                            .xsmall()
                            .text_color(p.primary),
                    )
                    .child(
                        div()
                            .text_size(px(11.5))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(p.primary)
                            .child("Drop files to attach · Drop folders to index locally"),
                    ),
            );
        }

        // Context chips: local knowledge folder pills + pending URL pills + attached files
        if !attachments.is_empty() || !knowledge_folders.is_empty() || !pending_urls.is_empty() {
            let mut chip_row = h_flex().px(px(12.)).pt(px(10.)).gap(px(6.)).flex_wrap();
            for (idx, folder) in knowledge_folders.into_iter().enumerate() {
                let enabled = folder.enabled && rag_enabled;
                let folder_id = folder.id.clone();
                let pill_text = format!("{}/ · {} files", folder.name, folder.indexed_files);
                let chip_focus = keyed_focus_handle(("focus-composer-knowledge", idx), window, cx);
                chip_row =
                    chip_row.child(
                        h_flex()
                            .id(SharedString::from(format!("composer-knowledge-{idx}")))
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
                                if let Some(f) = this.state.knowledge_folders.get_mut(idx) {
                                    f.enabled = !f.enabled;
                                    let next = f.enabled;
                                    this.emit_command(AppCommand::ToggleKnowledgeFolder {
                                        folder_id: folder_id.clone(),
                                        enabled: next,
                                    });
                                }
                                cx.notify();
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
            for (idx, pending_url) in pending_urls.into_iter().enumerate() {
                let short_url: String = pending_url.chars().take(36).collect();
                chip_row = chip_row.child(
                    h_flex()
                        .id(SharedString::from(format!("composer-pending-url-{idx}")))
                        .test_support()
                        .aria_label(format!("Fetching {pending_url}"))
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
                                .text_color(p.primary)
                                .whitespace_nowrap()
                                .child(format!("Fetching {short_url}…")),
                        ),
                );
            }
            for (idx, att) in attachments.iter().enumerate() {
                let att_id = att.id;
                let att_tokens = estimate_attachment_tokens(att);
                let size_str = format_bytes(att.size_bytes);
                let tok_str = format!("~{} tok", format_number(att_tokens as u64));
                let name = att.name.clone();
                let is_snippet =
                    att.kind == AttachmentKind::TextSnippet && att.data_base64.is_some();
                let is_previewed = preview_attachment_id == Some(att_id);
                let kind_icon =
                    match att.kind {
                        AttachmentKind::Image => IconName::Palette,
                        AttachmentKind::TextSnippet => {
                            if att.path.as_deref().is_some_and(|u| {
                                u.starts_with("http://") || u.starts_with("https://")
                            }) {
                                IconName::Globe
                            } else {
                                IconName::SquareTerminal
                            }
                        }
                        AttachmentKind::File => IconName::FileText,
                    };
                let remove_label = format!("Remove {name}");
                let remove_focus = keyed_focus_handle(("focus-remove-att", idx), window, cx);
                chip_row = chip_row.child(
                    h_flex()
                        .id(SharedString::from(format!("composer-att-{idx}")))
                        .test_support()
                        .aria_label(name.clone())
                        .cursor_pointer()
                        .h(px(24.))
                        .px(px(8.))
                        .gap(px(6.))
                        .rounded(px(6.))
                        .bg(if is_previewed {
                            p.primary.opacity(0.12)
                        } else {
                            p.elevated
                        })
                        .border_1()
                        .border_color(if is_previewed {
                            p.primary.opacity(0.45)
                        } else {
                            p.border_subtle
                        })
                        .items_center()
                        .whitespace_nowrap()
                        .flex_shrink_0()
                        .on_click(cx.listener(move |this, _, _, cx| {
                            if this.state.preview_attachment_id == Some(att_id) {
                                this.state.preview_attachment_id = None;
                            } else {
                                this.state.preview_attachment_id = Some(att_id);
                            }
                            cx.notify();
                        }))
                        .child(Icon::new(kind_icon).xsmall().text_color(if is_previewed {
                            p.primary
                        } else {
                            p.muted_foreground
                        }))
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
                                .text_color(p.tertiary)
                                .whitespace_nowrap()
                                .child(format!("{size_str} · {tok_str}")),
                        )
                        .when(is_snippet, |this| {
                            this.child(
                                div()
                                    .id(SharedString::from(format!("expand-att-{idx}")))
                                    .test_support()
                                    .aria_label("Expand inline")
                                    .tooltip(text_tooltip("Expand snippet inline into composer"))
                                    .cursor_pointer()
                                    .px(px(4.))
                                    .py(px(1.))
                                    .rounded(px(3.))
                                    .text_size(px(10.5))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(p.primary)
                                    .hover(|s| s.bg(p.primary.opacity(0.14)))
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
                                .test_support()
                                .aria_label(remove_label)
                                .track_focus(&remove_focus)
                                .tab_index(0)
                                .tab_stop(true)
                                .cursor_pointer()
                                .rounded(px(3.))
                                .border_1()
                                .border_color(gpui_kit::transparent_black())
                                .text_color(p.muted_foreground)
                                .hover(|s| s.text_color(p.foreground))
                                .focus_visible(|s| s.border_color(p.primary))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    cx.stop_propagation();
                                    this.state.composer_attachments.retain(|a| a.id != att_id);
                                    if this.state.preview_attachment_id == Some(att_id) {
                                        this.state.preview_attachment_id = None;
                                    }
                                    cx.notify();
                                }))
                                .child(Icon::new(IconName::Close).xsmall()),
                        ),
                );
            }
            card = card.child(chip_row);
        }

        // Compact click-to-preview strip for the selected attachment chip
        if let Some(preview_id) = preview_attachment_id
            && let Some(att) = attachments.iter().find(|a| a.id == preview_id)
        {
            let preview_body = match att.kind {
                AttachmentKind::Image => format!(
                    "Image attachment ({}) · {} · ~{} tok",
                    att.mime_type,
                    format_bytes(att.size_bytes),
                    format_number(estimate_attachment_tokens(att) as u64)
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
            card = card.child(
                v_flex()
                    .id("composer-att-preview")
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
                                div()
                                    .id("composer-att-preview-close")
                                    .cursor_pointer()
                                    .text_color(p.muted_foreground)
                                    .hover(|s| s.text_color(p.foreground))
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.state.preview_attachment_id = None;
                                        cx.notify();
                                    }))
                                    .child(Icon::new(IconName::Close).xsmall()),
                            ),
                    )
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
        let model_picker_focus = keyed_focus_handle("focus-composer-model-picker", window, cx);
        let preset_pill_focus = keyed_focus_handle("focus-composer-preset-pill", window, cx);
        let mcp_toggle_focus = keyed_focus_handle("focus-composer-mcp-toggle", window, cx);
        let rag_toggle_focus = keyed_focus_handle("focus-composer-rag-toggle", window, cx);
        let send_stop_focus = keyed_focus_handle("focus-composer-send-stop", window, cx);
        let paste_view = cx.entity().downgrade();

        card = card
            .child(
                div()
                    .id("composer-input-wrap")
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
                    .h(px(32.))
                    .px_2()
                    .pb_1()
                    .items_center()
                    .justify_between()
                    .gap(px(8.))
                    .min_w_0()
                    .child(
                        // Left controls: paperclip attach, model picker, preset pill, MCP toggle
                        h_flex()
                            .flex_1()
                            .min_w_0()
                            .overflow_hidden()
                            .gap(px(6.))
                            .items_center()
                            .child(
                                div()
                                    .id("composer-attach-btn")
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
                                    .focus_visible(|s| {
                                        s.border_color(p.primary).shadow(focus_ring_shadow(p))
                                    })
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
                            .child(
                                div()
                                    .id("composer-model-picker")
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
                                    .focus_visible(|s| {
                                        s.border_color(p.primary).shadow(focus_ring_shadow(p))
                                    })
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
                                    .text_sm()
                                    .border_1()
                                    .border_color(p.border)
                                    .hover(|s| s.bg(p.sidebar_hover))
                                    .active(|s| s.bg(p.elevated))
                                    .focus_visible(|s| {
                                        s.border_color(p.primary).shadow(focus_ring_shadow(p))
                                    })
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
                                    .test_support()
                                    .aria_label(if mcp_enabled {
                                        format!("MCP tools enabled ({mcp_count})")
                                    } else {
                                        "MCP tools disabled".into()
                                    })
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
                                    .focus_visible(|s| {
                                        s.border_color(p.primary).shadow(focus_ring_shadow(p))
                                    })
                                    .flex()
                                    .items_center()
                                    .gap(px(5.))
                                    .flex_shrink_0()
                                    .whitespace_nowrap()
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.toggle_composer_mcp(cx);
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
                                let active_rag = rag_enabled && enabled_folder_count > 0;
                                this.child(
                                    div()
                                        .id("composer-knowledge-toggle")
                                        .test_support()
                                        .aria_label(if active_rag {
                                            format!(
                                                "Knowledge RAG enabled ({enabled_folder_count})"
                                            )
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
                                        .focus_visible(|s| {
                                            s.border_color(p.primary).shadow(focus_ring_shadow(p))
                                        })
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
                                        .when(!ultra_compact_toolbar, |el| {
                                            el.child(
                                                div()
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
                                        })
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
                                                .child(if active_rag {
                                                    format!("{enabled_folder_count}")
                                                } else {
                                                    "Off".into()
                                                }),
                                        ),
                                )
                            }),
                    )
                    .child(
                        // Right controls: token estimate + Send/Stop button
                        h_flex()
                            .gap(px(6.))
                            .items_center()
                            .flex_shrink_0()
                            .when(tok_est > 0, |this| {
                                let label = format!("~{} tok", format_number(tok_est as u64));
                                this.child(
                                    div()
                                        .id("composer-token-estimate")
                                        .test_support()
                                        .aria_label(label.clone())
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
                                    .focus_visible(|s| s.shadow(focus_ring_shadow(p)))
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
                                    .focus_visible(|s| s.shadow(focus_ring_shadow(p)))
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
                            }),
                    ),
            );

        v_flex()
            .id("shale-composer")
            .test_support()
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
                style.border_color(p.primary).bg(p.primary.opacity(0.05))
            })
            .on_drop(cx.listener(|this, paths: &gpui_kit::ExternalPaths, _, cx| {
                this.handle_dropped_paths(paths.paths().to_vec(), cx);
            }))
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
}
