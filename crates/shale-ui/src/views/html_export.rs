//! The part of the export card that shares a conversation as one HTML file.

use crate::views::a11y::{AccessRole, AccessibleElementExt as _};
use gpui_kit::TestSupportExt as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::checkbox::Checkbox;
use gpui_kit::component::{Disableable as _, Sizable as _, h_flex, v_flex};
use gpui_kit::{
    ClickEvent, ClipboardItem, Context, FontWeight, InteractiveElement as _, IntoElement,
    ParentElement as _, Styled as _, div, prelude::*, px,
};
use shale_core::{
    AppCommand, ConversationId, ExportFormat, HtmlExportOptions, NotificationLevel,
    REDACTION_FINDS, REDACTION_MISSES,
};

use crate::theme::ShalePalette;
use crate::views::ShaleRootView;

/// One checkbox: its id, its label, and the option that it sets.
type OptionBox = (
    &'static str,
    &'static str,
    fn(&mut HtmlExportOptions) -> &mut bool,
);

const CONTENT_OPTIONS: &[OptionBox] = &[
    ("html-export-branches", "All branches", |o| {
        &mut o.all_branches
    }),
    ("html-export-tools", "Tool calls and results", |o| {
        &mut o.tool_calls
    }),
    ("html-export-reasoning", "Reasoning", |o| &mut o.reasoning),
    ("html-export-system-prompt", "System prompt", |o| {
        &mut o.system_prompt
    }),
    ("html-export-attachments", "Attachments", |o| {
        &mut o.attachments
    }),
    ("html-export-model", "Model and cost", |o| {
        &mut o.model_and_cost
    }),
];

const REDACT_OPTION: OptionBox = (
    "html-export-redact",
    "Replace private details in known forms",
    |o| &mut o.redact,
);

impl ShaleRootView {
    pub(crate) fn render_html_export(
        &self,
        active_id: Option<ConversationId>,
        p: ShalePalette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let options = self.state.html_export_options;
        let report = self.state.last_html_export.as_ref().filter(|report| {
            Some(report.conversation_id) == active_id && report.options == options
        });
        let count = report.map(|report| {
            format!(
                "At the last check: {}. Other private details can remain.",
                report.redactions.summary()
            )
        });
        let saved_path = report.and_then(|report| report.saved_path.clone());
        let note = |text: String| {
            div()
                .text_size(px(12.))
                .text_color(p.muted_foreground)
                .child(text)
        };

        v_flex()
            .id("settings-html-export")
            .test_support()
            .role(AccessRole::Group)
            .aria_label("Share as a web page")
            .w_full()
            .pt(px(10.))
            .gap(px(8.))
            .border_t_1()
            .border_color(p.border_subtle)
            .child(
                div()
                    .text_size(px(13.))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(p.foreground)
                    .child("Share as a Web Page"),
            )
            .child(note(
                "Writes one HTML file that opens in any browser without a network. It always includes your messages and the replies, the time of each message, and the error text of replies that failed. Choose what else goes in:"
                    .to_owned(),
            ))
            .child(
                h_flex().gap_x(px(16.)).gap_y(px(8.)).flex_wrap().children(
                    CONTENT_OPTIONS
                        .iter()
                        .map(|option| self.html_export_checkbox(*option, active_id, cx)),
                ),
            )
            .child(self.html_export_checkbox(REDACT_OPTION, active_id, cx))
            .child(note(format!("{REDACTION_FINDS} {REDACTION_MISSES}")))
            .when_some(count.filter(|_| options.redact), |this, count| {
                this.child(
                    note(count.clone())
                        .id("html-export-count")
                        .test_support()
                        .a11y_static_text(count),
                )
            })
            .child(
                h_flex()
                    .gap(px(8.))
                    .flex_wrap()
                    .child(
                        Button::new("export-html-btn")
                            .outline()
                            .small()
                            .label("Export HTML")
                            .disabled(active_id.is_none())
                            .on_click(cx.listener(move |this, event: &ClickEvent, _, cx| {
                                // The second click of a double click would export a
                                // second, numbered copy.
                                if event.click_count() > 1 {
                                    return;
                                }
                                if let Some(conversation_id) = active_id {
                                    let custom = this.export_path_input().read(cx).value();
                                    this.emit_command(AppCommand::ExportConversation {
                                        conversation_id,
                                        format: ExportFormat::Html(this.state.html_export_options),
                                        // If this is empty, the engine names the file after the
                                        // title that is left after redaction.
                                        destination_path: custom.trim().to_owned(),
                                    });
                                }
                                cx.notify();
                            })),
                    )
                    .child(
                        Button::new("html-export-count-btn")
                            .ghost()
                            .small()
                            .label("Count Private Details")
                            .disabled(active_id.is_none() || !options.redact)
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.count_html_export_redactions(active_id);
                                cx.notify();
                            })),
                    )
                    .when_some(saved_path, |this, path| {
                        this.child(
                            Button::new("html-export-copy-path-btn")
                                .ghost()
                                .small()
                                .label("Copy File Path")
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    cx.write_to_clipboard(ClipboardItem::new_string(path.clone()));
                                    this.state.push_notification(
                                        NotificationLevel::Success,
                                        "Copied file path",
                                        path.clone(),
                                    );
                                    cx.notify();
                                })),
                        )
                    }),
            )
    }

    fn html_export_checkbox(
        &self,
        (id, label, field): OptionBox,
        active_id: Option<ConversationId>,
        cx: &mut Context<Self>,
    ) -> Checkbox {
        let mut options = self.state.html_export_options;
        Checkbox::new(id)
            .small()
            .label(label)
            .checked(*field(&mut options))
            .on_change(cx.listener(move |this, checked: &bool, _, cx| {
                *field(&mut this.state.html_export_options) = *checked;
                this.count_html_export_redactions(active_id);
                cx.notify();
            }))
    }

    /// Asks the engine how much the chosen content would redact. The count needs the stored
    /// conversation and can take a while, so it does not run here.
    fn count_html_export_redactions(&mut self, active_id: Option<ConversationId>) {
        let options = self.state.html_export_options;
        if let Some(conversation_id) = active_id.filter(|_| options.redact) {
            self.emit_command(AppCommand::CountHtmlExportRedactions {
                conversation_id,
                options,
            });
        }
    }
}
