//! The preview of an artifact.

use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::{h_flex, v_flex};
use gpui_kit::{
    AnyElement, Context, FontWeight, ParentElement as _, SharedString, Styled as _, div,
    prelude::*, px,
};
use shale_core::{ArtifactKind, ArtifactRevision};

use crate::theme::ShalePalette;
use crate::views::ShaleRootView;
use crate::views::model_markdown::model_markdown;
use crate::views::rich_blocks::render_mermaid_diagram_card_with_id_suffix;
use crate::views::thread::{build_blockquote_style, build_markdown_style, code_block_copy_actions};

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

        // Native pure-Rust HTML / SVG structured preview (zero WebView).
        let (badge, summary_title, details) = match rev.kind {
            ArtifactKind::Svg => summarize_svg_preview(&rev.content),
            ArtifactKind::Html => summarize_html_preview(&rev.content),
            _ => (
                "Preview".to_owned(),
                rev.title.clone(),
                vec![format!("{} lines", rev.line_count)],
            ),
        };

        container = container.child(
            v_flex()
                .w_full()
                .p(px(14.))
                .gap(px(8.))
                .rounded(px(8.))
                .bg(p.elevated)
                .border_1()
                .border_color(p.border)
                .child(
                    h_flex()
                        .items_center()
                        .justify_between()
                        .child(
                            div()
                                .text_size(px(13.))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(p.foreground)
                                .child(summary_title),
                        )
                        .child(
                            div()
                                .px(px(6.))
                                .py(px(2.))
                                .rounded(px(4.))
                                .bg(p.primary.opacity(0.16))
                                .text_size(px(10.5))
                                .font_family(mono.clone())
                                .text_color(p.text_on_tint(p.primary, 0.16, p.elevated))
                                .child(badge),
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
                        .pt(px(4.))
                        .text_size(px(11.))
                        .font_family(mono)
                        .text_color(p.tertiary)
                        .child("Native GPUI preview (zero WebView). Switch to Code for full syntax-highlighted source."),
                ),
        );

        container.into_any_element()
    }
}

fn summarize_html_preview(html: &str) -> (String, String, Vec<String>) {
    let title = extract_tag_inner(html, "title").unwrap_or_else(|| "HTML Document".to_owned());
    let mut details = Vec::new();
    if let Some(h1) = extract_tag_inner(html, "h1") {
        details.push(format!("Heading: {h1}"));
    }
    let tag_count = html.matches('<').count();
    details.push(format!(
        "{} lines · ~{} markup tags",
        html.lines().count(),
        tag_count / 2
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
        "Primitives: {paths} paths, {rects} rects, {circles} circles, {texts} text nodes"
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
