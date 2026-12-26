//! Questions and notices above the composer: folder setup, budget and failed messages.

use gpui_kit::TestSupportExt as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::{Sizable as _, h_flex, v_flex};
use gpui_kit::{
    ClickEvent, Context, FontWeight, InteractiveElement as _, IntoElement, ParentElement as _,
    SharedString, Styled as _, Window, div, prelude::*, px,
};

use crate::state::{PendingSend, SlashMenuItem};
use crate::theme::{ShalePalette, UiFontScale, count_label, format_usd};
use crate::views::ShaleRootView;
use crate::views::a11y::{AccessRole, AccessibleElementExt as _};

use super::BANNER_TEXT_MIN_WIDTH;

fn folder_proposal_message(
    proposal: &shale_core::KnowledgeFolderProposal,
    embedding_host: Option<&str>,
) -> String {
    let count = count_label(
        u64::try_from(proposal.file_count).unwrap_or(u64::MAX),
        "file",
        "files",
    );
    let scope = if proposal.file_limit_reached {
        format!("This folder is very large. Only the first {count}")
    } else if proposal.file_count == 1 {
        count
    } else {
        format!("Up to {count}")
    };
    let upload = embedding_host
        .map(|host| format!(" and sent to {host} for embeddings"))
        .unwrap_or_default();
    format!(
        "Add \"{}\" as a knowledge source for all chats? {scope} will be indexed{upload}.",
        proposal.name
    )
}

/// Text for the estimated cost of the next message. Pictures get a third decimal, because
/// most cost a few cents.
pub(super) fn next_cost_label(cost_usd: Option<f64>, makes_image: bool) -> String {
    match cost_usd {
        Some(usd) if usd <= 0.0 => "Local ($0.00)".to_owned(),
        Some(usd) if makes_image => format!("~${usd:.3} per image"),
        Some(usd) => format!("~{}", format_usd(usd)),
        None => "Unknown".to_owned(),
    }
}

/// The over-budget question for a draft that asks for a picture.
pub(super) fn image_over_budget_question(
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
pub(in crate::views) fn confirm_banner(
    prefix: &str,
    confirm_label: &'static str,
    question: String,
    on_confirm: fn(&mut ShaleRootView, &mut Window, &mut Context<ShaleRootView>),
    p: ShalePalette,
    cx: &mut Context<ShaleRootView>,
) -> impl IntoElement + use<> {
    let ui = UiFontScale::from_app(cx);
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
        // In a narrow column the buttons go below the text.
        .flex_wrap()
        .gap(px(8.))
        .child(
            // Wraps instead of truncating: the model name is at the end of the question.
            div()
                .id(SharedString::from(format!("{prefix}-question")))
                .test_support()
                .a11y_static_text(question.clone())
                .flex_1()
                .min_w(ui.px(BANNER_TEXT_MIN_WIDTH))
                .text_size(ui.px(11.5))
                .font_weight(FontWeight::MEDIUM)
                .text_color(p.danger_on_tint)
                .child(question),
        )
        .child(
            h_flex()
                .ml_auto()
                .gap(px(6.))
                .items_center()
                .max_w_full()
                .flex_wrap()
                .justify_end()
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

/// Heading of the group in the `/` menu that `item` belongs to.
pub(super) fn slash_group_header(item: &SlashMenuItem) -> std::borrow::Cow<'static, str> {
    match item {
        SlashMenuItem::Prompt(_) => std::borrow::Cow::Borrowed("PROMPTS"),
        SlashMenuItem::McpPrompt(item) => {
            std::borrow::Cow::Owned(format!("MCP · {}", item.server_name.to_uppercase()))
        }
        SlashMenuItem::Action(_) => std::borrow::Cow::Borrowed("COMMANDS"),
    }
}

/// One-line description of a failed first message: its opening text, else its attachment names.
pub(super) fn failed_send_summary(failed: &PendingSend) -> String {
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
    pub(super) fn render_folder_proposal(
        &self,
        proposal: &shale_core::KnowledgeFolderProposal,
        p: ShalePalette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let ui = UiFontScale::from_app(cx);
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
            .aria_label("Add knowledge folder")
            .px(px(12.))
            .py(px(6.))
            .bg(p.primary.opacity(0.10))
            .border_b_1()
            .border_color(p.border_subtle)
            .items_center()
            .justify_between()
            // In a narrow column the buttons go below the text.
            .flex_wrap()
            .gap(px(8.))
            .child(
                v_flex()
                    .flex_1()
                    .min_w(ui.px(BANNER_TEXT_MIN_WIDTH))
                    .gap(px(2.))
                    .child(
                        // Wraps instead of truncating: the endpoint must stay visible.
                        div()
                            .id("composer-folder-proposal-question")
                            .test_support()
                            .a11y_static_text(message.clone())
                            .text_size(ui.px(11.5))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(p.foreground)
                            .child(message),
                    )
                    .child(
                        div()
                            .text_size(ui.px(11.))
                            .text_color(p.muted_foreground)
                            .truncate()
                            .child(proposal.path.clone()),
                    ),
            )
            .child(
                h_flex()
                    .ml_auto()
                    .gap(px(6.))
                    .items_center()
                    .max_w_full()
                    .flex_wrap()
                    .justify_end()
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
}
