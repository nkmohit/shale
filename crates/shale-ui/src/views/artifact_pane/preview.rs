//! The preview of an artifact.

use gpui_kit::TestSupportExt as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::checkbox::Checkbox;
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::{IconName, Sizable as _, h_flex, v_flex};
use gpui_kit::{
    AnyElement, ClickEvent, Context, FontWeight, ObjectFit, ParentElement as _, SharedString,
    Styled as _, div, img, prelude::*, px, rgb,
};
use shale_core::{ArtifactKind, ArtifactRevision};

use crate::theme::{ShalePalette, count_label};
use crate::views::ShaleRootView;
use crate::views::a11y::AccessRole;
use crate::views::model_markdown::model_markdown;
use crate::views::rich_blocks::{BlockProgress, render_mermaid_diagram_card_with_id_suffix};
use crate::views::thread::{build_blockquote_style, build_markdown_style, code_block_copy_actions};

use super::svg_preview::SvgPreviewState;

impl ShaleRootView {
    pub(super) fn render_preview_body(
        &self,
        rev: &ArtifactRevision,
        pane_width: f32,
        p: ShalePalette,
        mono: SharedString,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let mut container = v_flex()
            .id("artifact-preview-scroll")
            .size_full()
            .min_w_0()
            .overflow_y_scrollbar()
            .p(px(14.))
            .gap(px(10.));

        if rev.is_markdown() {
            let md_style = build_markdown_style(p);
            let bq_style = build_blockquote_style(p);
            let id: SharedString = format!(
                "artifact-md-preview-{}-v{}",
                rev.message_id.as_uuid(),
                rev.version
            )
            .into();
            container = container.child(
                model_markdown(id, rev.content.clone())
                    .style(md_style)
                    .blockquote_style(bq_style)
                    .selectable(true)
                    .code_block_actions(code_block_copy_actions),
            );
            return container.into_any_element();
        }

        if rev.kind == ArtifactKind::Mermaid {
            let id_suffix = format!(
                "artifact-{}-v{}-b{}",
                rev.message_id.as_uuid(),
                rev.version,
                rev.block_index
            );
            // Account for container padding (`p(14)` -> 28px) and card border (2px).
            let available_card_width = (pane_width - 30.0).max(180.0);
            container = container.child(render_mermaid_diagram_card_with_id_suffix(
                &id_suffix,
                &rev.content,
                self.artifact_progress(rev),
                Some(available_card_width),
                p,
                cx,
            ));
            return container.into_any_element();
        }

        if rev.kind == ArtifactKind::Svg {
            let (_, summary_title, details) = summarize_svg_preview(&rev.content);
            let card = if self.artifact_progress(rev) == BlockProgress::Streaming {
                render_summary_card(
                    SummaryCardProps {
                        id: "artifact-svg-summary-fallback",
                        badge: "SVG".into(),
                        summary_title,
                        details,
                        footer_note: "Waiting for the SVG block to finish before rendering preview.",
                        action: None,
                    },
                    p,
                    mono,
                )
            } else {
                match self.svg_preview(rev, cx) {
                    SvgPreviewState::Ready(image) => v_flex()
                        .id("artifact-svg-preview-card")
                        .test_support()
                        .w_full()
                        .min_w_0()
                        .p(px(14.))
                        .gap(px(10.))
                        .rounded(px(8.))
                        .bg(p.elevated)
                        .border_1()
                        .border_color(p.border)
                        .child(render_card_header("SVG", summary_title, p, mono.clone()))
                        .child(
                            h_flex()
                                .id("artifact-svg-preview-image")
                                .test_support()
                                .role(AccessRole::Image)
                                .aria_label("Rendered SVG preview")
                                .w_full()
                                .min_h(px(120.))
                                .max_h(px(480.))
                                .p(px(12.))
                                .items_center()
                                .justify_center()
                                .overflow_hidden()
                                .rounded(px(6.))
                                .bg(rgb(0xFFFFFF))
                                .border_1()
                                .border_color(p.border)
                                .child(
                                    img(image)
                                        .w_full()
                                        .max_h(px(456.))
                                        .object_fit(ObjectFit::Contain),
                                ),
                        )
                        .children(details.into_iter().map(|line| {
                            div()
                                .text_size(px(12.))
                                .text_color(p.muted_foreground)
                                .whitespace_normal()
                                .child(line)
                        }))
                        .child(
                            div()
                                .pt(px(2.))
                                .text_size(px(11.))
                                .font_family(mono)
                                .text_color(p.tertiary)
                                .child("Native GPUI SVG preview (sanitized, zero WebView). Switch to Code for full syntax-highlighted source."),
                        )
                        .into_any_element(),
                    SvgPreviewState::Loading => render_summary_card(
                        SummaryCardProps {
                            id: "artifact-svg-preview-loading",
                            badge: "SVG".into(),
                            summary_title,
                            details,
                            footer_note: "Rendering SVG preview…",
                            action: None,
                        },
                        p,
                        mono,
                    ),
                    SvgPreviewState::Failed(reason) => render_summary_card(
                        SummaryCardProps {
                            id: "artifact-svg-summary-fallback",
                            badge: "SVG".into(),
                            summary_title,
                            details,
                            footer_note: reason.note(),
                            action: None,
                        },
                        p,
                        mono,
                    ),
                }
            };
            container = container.child(card);
            return container.into_any_element();
        }

        if rev.kind == ArtifactKind::Html {
            let (badge, summary_title, details) = summarize_html_preview(&rev.content);
            let allow_scripts = self
                .state
                .artifact_pane
                .allows_html_preview_scripts_for(rev);
            let awaiting_local_confirm = self
                .state
                .artifact_pane
                .pending_html_preview_confirm
                .as_ref()
                .is_some_and(|pending| {
                    crate::state::ArtifactPaneState::html_preview_revisions_match(pending, rev)
                });

            let mut action_stack = v_flex().w_full().min_w_0().gap(px(10.)).child(
                h_flex().w_full().min_w_0().items_center().child(
                    Checkbox::new("artifact-html-preview-allow-scripts")
                        .label("Allow scripts in preview")
                        .checked(allow_scripts)
                        .on_change(cx.listener(|this, checked: &bool, _, cx| {
                            this.state.artifact_pane.html_preview_allow_scripts = if *checked {
                                this.state
                                    .active_artifact_revision()
                                    .map(|(_, active)| active)
                                    .filter(|active| active.kind == ArtifactKind::Html)
                            } else {
                                None
                            };
                            this.state.artifact_pane.pending_html_preview_confirm = None;
                            cx.notify();
                        })),
                ),
            );

            if allow_scripts {
                action_stack = action_stack.child(
                    v_flex()
                        .id("artifact-html-preview-scripts-warning")
                        .test_support()
                        .role(AccessRole::Region)
                        .aria_label("HTML preview scripts warning")
                        .w_full()
                        .min_w_0()
                        .p(px(10.))
                        .gap(px(6.))
                        .rounded(px(6.))
                        .bg(p.warning.opacity(0.12))
                        .border_1()
                        .border_color(p.warning.opacity(0.45))
                        .child(
                            h_flex()
                                .items_center()
                                .gap(px(6.))
                                .child(
                                    gpui_kit::component::Icon::new(IconName::TriangleAlert)
                                        .xsmall()
                                        .text_color(p.text_on_tint(p.warning, 0.12, p.elevated)),
                                )
                                .child(
                                    div()
                                        .text_size(px(12.))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(p.text_on_tint(p.warning, 0.12, p.elevated))
                                        .child("Scripts enabled — navigation risk"),
                                ),
                        )
                        .child(
                            div()
                                .text_size(px(11.5))
                                .text_color(p.foreground)
                                .whitespace_normal()
                                .child("Browser CSP cannot block script-driven frame navigation (such as window.location). Untrusted HTML with scripts enabled can navigate the preview to external URLs and send data in the address. Only enable scripts for HTML you trust."),
                        ),
                );
            }

            let launch_control = if awaiting_local_confirm {
                let local_warning_body = if allow_scripts {
                    "This chat or preset is set to stay local. Opening this HTML artifact launches your default browser outside Shale with scripts enabled, which can navigate the preview to external URLs without clicking a link."
                } else {
                    "This chat or preset is set to stay local. Opening this HTML artifact launches your default browser outside Shale. Scripts are disabled and meta refresh is neutralized, but links you click in the browser or browser features can still reach external sites."
                };
                v_flex()
                    .id("artifact-html-preview-local-warning")
                    .test_support()
                    .role(AccessRole::Region)
                    .aria_label("Local-only HTML preview warning")
                    .w_full()
                    .min_w_0()
                    .p(px(10.))
                    .gap(px(8.))
                    .rounded(px(6.))
                    .bg(p.warning.opacity(0.12))
                    .border_1()
                    .border_color(p.warning.opacity(0.45))
                    .child(
                        h_flex()
                            .items_center()
                            .gap(px(6.))
                            .child(
                                gpui_kit::component::Icon::new(IconName::TriangleAlert)
                                    .xsmall()
                                    .text_color(p.text_on_tint(p.warning, 0.12, p.elevated)),
                            )
                            .child(
                                div()
                                    .text_size(px(12.))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(p.text_on_tint(p.warning, 0.12, p.elevated))
                                    .child("Local-only mode warning"),
                            ),
                    )
                    .child(
                        div()
                            .text_size(px(11.5))
                            .text_color(p.foreground)
                            .whitespace_normal()
                            .child(local_warning_body),
                    )
                    .child(
                        h_flex()
                            .gap(px(6.))
                            .items_center()
                            .child(
                                Button::new("artifact-html-preview-cancel")
                                    .ghost()
                                    .small()
                                    .label("Cancel")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.cancel_html_artifact_preview(cx);
                                    })),
                            )
                            .child(
                                Button::new("artifact-html-preview-confirm-open")
                                    .primary()
                                    .small()
                                    .icon(IconName::ExternalLink)
                                    .label("Open in browser")
                                    .on_click(cx.listener(|this, event: &ClickEvent, _, cx| {
                                        // Guard against double clicks spawning duplicate browser tabs.
                                        if event.click_count() > 1 {
                                            return;
                                        }
                                        this.confirm_html_artifact_preview(cx);
                                    })),
                            ),
                    )
                    .into_any_element()
            } else {
                let (label, tooltip) = if allow_scripts {
                    (
                        "Open preview with scripts",
                        "Open a sandboxed preview with inline scripts enabled in your default browser",
                    )
                } else {
                    (
                        "Open preview in browser",
                        "Open a static sandboxed preview in your default browser",
                    )
                };
                h_flex()
                    .items_center()
                    .child(
                        Button::new("artifact-open-html-preview")
                            .primary()
                            .small()
                            .icon(IconName::ExternalLink)
                            .label(label)
                            .tooltip(tooltip)
                            .on_click(cx.listener(|this, event: &ClickEvent, _, cx| {
                                // Guard against double clicks spawning duplicate browser tabs.
                                if event.click_count() > 1 {
                                    return;
                                }
                                this.preview_active_html_artifact(cx);
                            })),
                    )
                    .into_any_element()
            };

            action_stack = action_stack.child(launch_control);
            container = container.child(render_summary_card(
                SummaryCardProps {
                    id: "artifact-html-preview-card",
                    badge: badge.into(),
                    summary_title,
                    details,
                    footer_note: "Static previews disable scripts and neutralize meta refresh by default. Browser CSP blocks resource fetches and forms, but cannot block all navigation (such as clicked links, or script-driven redirects if you opt in to scripts). Switch to Code for full syntax-highlighted source.",
                    action: Some(action_stack.into_any_element()),
                },
                p,
                mono,
            ));
            return container.into_any_element();
        }

        container = container.child(render_summary_card(
            SummaryCardProps {
                id: "artifact-generic-preview-card",
                badge: "Preview".into(),
                summary_title: rev.title.clone(),
                details: vec![count_label(rev.line_count as u64, "line", "lines")],
                footer_note: "Native GPUI preview (zero WebView). Switch to Code for full syntax-highlighted source.",
                action: None,
            },
            p,
            mono,
        ));

        container.into_any_element()
    }
}

struct SummaryCardProps {
    id: &'static str,
    badge: SharedString,
    summary_title: String,
    details: Vec<String>,
    footer_note: &'static str,
    action: Option<AnyElement>,
}

fn render_card_header(
    badge: impl Into<SharedString>,
    summary_title: String,
    p: ShalePalette,
    mono: SharedString,
) -> impl IntoElement {
    h_flex()
        .items_center()
        .justify_between()
        .gap(px(8.))
        .child(
            div()
                .min_w_0()
                .truncate()
                .text_size(px(13.))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(p.foreground)
                .child(summary_title),
        )
        .child(
            div()
                .flex_shrink_0()
                .px(px(6.))
                .py(px(2.))
                .rounded(px(4.))
                .bg(p.primary.opacity(0.16))
                .text_size(px(10.5))
                .font_family(mono)
                .text_color(p.text_on_tint(p.primary, 0.16, p.elevated))
                .child(badge.into()),
        )
}

fn render_summary_card(props: SummaryCardProps, p: ShalePalette, mono: SharedString) -> AnyElement {
    let mut card = v_flex()
        .id(props.id)
        .test_support()
        .w_full()
        .min_w_0()
        .p(px(14.))
        .gap(px(8.))
        .rounded(px(8.))
        .bg(p.elevated)
        .border_1()
        .border_color(p.border)
        .child(render_card_header(
            props.badge,
            props.summary_title,
            p,
            mono.clone(),
        ))
        .children(props.details.into_iter().map(|line| {
            div()
                .text_size(px(12.))
                .text_color(p.muted_foreground)
                .whitespace_normal()
                .child(line)
        }));
    if let Some(action) = props.action {
        card = card.child(h_flex().pt(px(2.)).child(action));
    }
    card.child(
        div()
            .pt(px(4.))
            .text_size(px(11.))
            .font_family(mono)
            .text_color(p.tertiary)
            .whitespace_normal()
            .child(props.footer_note),
    )
    .into_any_element()
}

fn summarize_html_preview(html: &str) -> (String, String, Vec<String>) {
    let title = extract_tag_inner(html, "title").unwrap_or_else(|| "HTML Document".to_owned());
    let mut details = Vec::new();
    if let Some(h1) = extract_tag_inner(html, "h1") {
        details.push(format!("Heading: {h1}"));
    }
    let tag_count = html.matches('<').count();
    details.push(format!(
        "{} · ~{}",
        count_label(html.lines().count() as u64, "line", "lines"),
        count_label((tag_count / 2) as u64, "markup tag", "markup tags"),
    ));
    ("HTML".to_owned(), title, details)
}

fn summarize_svg_preview(svg: &str) -> (String, String, Vec<String>) {
    let mut details = Vec::new();
    if let Some(vb_start) = svg.find("viewBox=\"") {
        let rest = svg.get(vb_start + 9..).unwrap_or("");
        if let Some(vb_end) = rest.find('"')
            && let Some(vb) = rest.get(..vb_end)
        {
            details.push(format!("viewBox: {vb}"));
        }
    }
    let paths = svg.matches("<path").count();
    let rects = svg.matches("<rect").count();
    let circles = svg.matches("<circle").count();
    let texts = svg.matches("<text").count();
    details.push(format!(
        "Primitives: {}, {}, {}, {}",
        count_label(paths as u64, "path", "paths"),
        count_label(rects as u64, "rect", "rects"),
        count_label(circles as u64, "circle", "circles"),
        count_label(texts as u64, "text node", "text nodes"),
    ));
    ("SVG".to_owned(), "SVG Vector Graphic".to_owned(), details)
}

fn extract_tag_inner(source: &str, tag: &str) -> Option<String> {
    let lower = source.to_ascii_lowercase();
    let open = format!("<{tag}");
    let close = format!("</{tag}>");
    let open_idx = lower.find(&open)?;
    let after_open = source.get(open_idx + open.len()..)?;
    let gt = after_open.find('>')?;
    let body = after_open.get(gt + 1..)?;
    let lower_body = body.to_ascii_lowercase();
    let close_idx = lower_body.find(&close)?;
    let inner = body.get(..close_idx)?.trim();
    if inner.is_empty() {
        None
    } else {
        Some(inner.to_owned())
    }
}
