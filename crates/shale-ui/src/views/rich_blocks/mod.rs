//! Native GPUI LaTeX math and Mermaid diagram rendering for chat messages.
//!
//! Splits message Markdown with [`shale_core::markdown::split_rich_blocks`], keeps
//! plain Markdown on the single-`TextView` fast path, and renders closed display
//! math (`$$...$$`, `\[...\]`) and Mermaid diagrams (`flowchart`, `sequenceDiagram`,
//! `stateDiagram-v2`) using pure-Rust GPUI primitives and `PathBuilder` vectors.

mod math;
mod mermaid;

use gpui_kit::component::text::TextView;
use gpui_kit::component::v_flex;
use gpui_kit::{
    AnyElement, App, ElementId, IntoElement, ParentElement as _, SharedString, Styled as _,
    WeakEntity, px,
};
use shale_core::MessageId;
use shale_core::markdown::{MarkdownBlockKind, RichBlock, split_rich_blocks};
use shale_core::math::{find_math_spans, render_inline_math_unicode};

use crate::theme::ShalePalette;
use crate::views::ShaleRootView;
use crate::views::thread::{
    build_blockquote_style, build_markdown_style_with_typography, code_block_actions_with_pane,
    code_block_copy_actions,
};

use math::render_math_display_card;
pub(crate) use mermaid::{render_mermaid_diagram_card, render_mermaid_diagram_card_with_id_suffix};

/// Derives a collision-resistant 64-bit integer key from a 128-bit UUID and an optional
/// sub-index salt so GPUI elements can use zero-allocation `(&'static str, u64)`
/// [`ElementId`]s instead of per-frame UUID `format!` string allocations.
#[inline]
#[must_use]
pub(crate) const fn uuid_element_key(uuid: uuid::Uuid, salt: u64) -> u64 {
    let (hi, lo) = uuid.as_u64_pair();
    let mut x = hi ^ lo.rotate_left(29) ^ salt.wrapping_mul(0x9E37_79B9_7F4A_7C15);
    x ^= x >> 30;
    x = x.wrapping_mul(0xBF58_476D_1CE4_E5B9);
    x ^= x >> 27;
    x = x.wrapping_mul(0x94D0_49BB_1331_11EB);
    x ^ (x >> 31)
}

/// Fast ASCII case-insensitive substring check with zero heap allocations.
#[inline]
fn contains_ascii_ignore_case(haystack: &[u8], needle_lower: &[u8]) -> bool {
    let n = needle_lower.len();
    if n == 0 {
        return true;
    }
    if haystack.len() < n {
        return false;
    }
    let first_lower = needle_lower[0];
    let first_upper = first_lower.to_ascii_uppercase();
    let end = haystack.len() - n;
    let mut i = 0usize;
    while i <= end {
        let b = haystack[i];
        if (b == first_lower || b == first_upper)
            && haystack[i..i + n].eq_ignore_ascii_case(needle_lower)
        {
            return true;
        }
        i += 1;
    }
    false
}

/// Cheap byte-level pre-check that returns `false` only when `content` is guaranteed to
/// contain neither LaTeX math (`$`, `$$`, `\[`, `\(`) nor a Mermaid fenced code block
/// (`` ``` `` or `~~~` with case-insensitive `mermaid`).
///
/// Returning `false` allows plain Markdown messages to skip [`split_rich_blocks`] and
/// [`find_math_spans`] completely during render with zero heap allocations.
#[inline]
#[must_use]
pub(crate) fn may_contain_rich_blocks(content: &str) -> bool {
    if content.is_empty() {
        return false;
    }
    // `$` covers inline `$...$` and display `$$...$$` math.
    if content.contains('$') {
        return true;
    }
    // `\[` and `\(` cover bracket/paren LaTeX math delimiters.
    if content.contains('\\') && (content.contains(r"\[") || content.contains(r"\(")) {
        return true;
    }
    // Mermaid diagrams require a fenced block delimiter (``` or ~~~) and a case-insensitive
    // `mermaid` info string.
    (content.contains("```") || content.contains("~~~"))
        && contains_ascii_ignore_case(content.as_bytes(), b"mermaid")
}

/// Renders a plain Markdown message body on the single-`TextView` fast path with zero
/// UUID `format!` allocations and zero `String` body clones.
fn render_plain_markdown(
    msg_id: MessageId,
    content: SharedString,
    md_style: gpui_kit::component::text::TextViewStyle,
    bq_style: gpui_kit::StyleRefinement,
    enable_stream_fade: bool,
    workspace: Option<WeakEntity<ShaleRootView>>,
) -> AnyElement {
    let md_id: ElementId = ("msg-md", uuid_element_key(msg_id.as_uuid(), 0)).into();
    let tv = TextView::markdown(md_id, content)
        .style(md_style)
        .blockquote_style(bq_style)
        .selectable(true)
        .stream_fade(enable_stream_fade);
    if let Some(ws) = workspace {
        tv.code_block_actions(move |block, window, cx| {
            code_block_actions_with_pane(block, ws.clone(), msg_id, window, cx)
        })
        .into_any_element()
    } else {
        tv.code_block_actions(code_block_copy_actions)
            .into_any_element()
    }
}

/// Inputs required to render a rich message body (Markdown, LaTeX math, and Mermaid).
pub(crate) struct RichMessageBodyProps {
    pub(crate) msg_id: MessageId,
    pub(crate) row_ix: usize,
    pub(crate) content: SharedString,
    pub(crate) is_assistant: bool,
    pub(crate) is_streaming: bool,
    pub(crate) reduced_motion: bool,
    pub(crate) workspace: Option<WeakEntity<ShaleRootView>>,
    pub(crate) prose_size_px: f32,
    pub(crate) line_height: f32,
    pub(crate) p: ShalePalette,
}

/// Renders a message body, seamlessly mixing Markdown, native LaTeX math display cards,
/// inline Unicode math, and native GPUI Mermaid vector diagrams.
#[must_use]
pub(crate) fn render_rich_message_body(props: RichMessageBodyProps, cx: &App) -> AnyElement {
    let RichMessageBodyProps {
        msg_id,
        row_ix,
        content,
        is_assistant,
        is_streaming,
        reduced_motion,
        workspace,
        prose_size_px,
        line_height,
        p,
    } = props;
    let md_style = build_markdown_style_with_typography(p, prose_size_px, line_height);
    let bq_style = build_blockquote_style(p);
    let enable_stream_fade = is_assistant && is_streaming && !reduced_motion;

    // O(N) byte-level fast path for plain Markdown messages (zero Vec/String allocations,
    // skips split_rich_blocks() and find_math_spans() completely on 10k-message threads).
    if !may_contain_rich_blocks(content.as_str()) {
        return render_plain_markdown(
            msg_id,
            content,
            md_style,
            bq_style,
            enable_stream_fade,
            workspace,
        );
    }

    let raw_content = content.as_str();
    let blocks = split_rich_blocks(raw_content);

    let has_rich_card = blocks
        .iter()
        .any(|b| matches!(b, RichBlock::MathDisplay { .. } | RichBlock::Mermaid { .. }));

    let has_inline_math = !has_rich_card
        && blocks.iter().any(|b| match b {
            RichBlock::Markdown(mb) if !matches!(mb.kind, MarkdownBlockKind::CodeFence { .. }) => {
                !find_math_spans(mb.as_str(raw_content)).is_empty()
            }
            _ => false,
        });

    // Fallback fast path when delimiters appeared (e.g. `$100` currency or `mermaid` in a code
    // block body) but no actual math spans or Mermaid cards were produced.
    if !has_rich_card && !has_inline_math {
        return render_plain_markdown(
            msg_id,
            content,
            md_style,
            bq_style,
            enable_stream_fade,
            workspace,
        );
    }

    let mut children: Vec<AnyElement> = Vec::with_capacity(blocks.len());
    let mut md_buf = String::new();
    let mut md_chunk_idx = 0usize;

    let flush_markdown = |buf: &mut String, chunk_idx: &mut usize, out: &mut Vec<AnyElement>| {
        if buf.trim().is_empty() {
            buf.clear();
            return;
        }
        let chunk = std::mem::take(buf);
        let id: ElementId = (
            "msg-md-chunk",
            uuid_element_key(msg_id.as_uuid(), *chunk_idx as u64),
        )
            .into();
        *chunk_idx += 1;
        let tv = TextView::markdown(id, chunk)
            .style(md_style.clone())
            .blockquote_style(bq_style.clone())
            .selectable(true)
            .stream_fade(enable_stream_fade);
        if let Some(ws) = workspace.clone() {
            out.push(
                tv.code_block_actions(move |block, window, cx| {
                    code_block_actions_with_pane(block, ws.clone(), msg_id, window, cx)
                })
                .into_any_element(),
            );
        } else {
            out.push(
                tv.code_block_actions(code_block_copy_actions)
                    .into_any_element(),
            );
        }
    };

    for (block_idx, block) in blocks.into_iter().enumerate() {
        match block {
            RichBlock::Markdown(mb) => {
                let raw = mb.as_str(raw_content);
                if !md_buf.is_empty() && !md_buf.ends_with("\n\n") {
                    if md_buf.ends_with('\n') {
                        md_buf.push('\n');
                    } else {
                        md_buf.push_str("\n\n");
                    }
                }
                if matches!(mb.kind, MarkdownBlockKind::CodeFence { .. }) {
                    md_buf.push_str(raw);
                } else if !find_math_spans(raw).is_empty() {
                    md_buf.push_str(&render_inline_math_unicode(raw));
                } else {
                    md_buf.push_str(raw);
                }
            }
            RichBlock::MathDisplay { source, closed, .. } => {
                flush_markdown(&mut md_buf, &mut md_chunk_idx, &mut children);
                children.push(
                    render_math_display_card(row_ix, block_idx, &source, closed, p, cx)
                        .into_any_element(),
                );
            }
            RichBlock::Mermaid { source, closed, .. } => {
                flush_markdown(&mut md_buf, &mut md_chunk_idx, &mut children);
                children.push(
                    render_mermaid_diagram_card(row_ix, block_idx, &source, closed, p, cx)
                        .into_any_element(),
                );
            }
        }
    }

    flush_markdown(&mut md_buf, &mut md_chunk_idx, &mut children);

    v_flex()
        .w_full()
        .gap(px(10.))
        .children(children)
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use shale_core::markdown::{MarkdownBlockKind, RichBlock, split_rich_blocks};
    use shale_core::math::find_math_spans;

    use super::{may_contain_rich_blocks, uuid_element_key};

    #[test]
    fn may_contain_rich_blocks_detects_all_math_triggers() {
        let math_cases = [
            "Inline $x^2 + y^2 = z^2$ equation",
            "Single dollar $a$",
            "Display $$\n\\frac{a}{b}\n$$",
            "Single-line display $$E = mc^2$$",
            "Unclosed streaming display $$\n\\sum_{i=1}^n i",
            r"Bracket display \[x^2 + 1 = 0\]",
            "Multi-line bracket display:\n\\[\n\\int_0^1 x\\,dx\n\\]",
            r"Unclosed streaming bracket \[\alpha + \beta",
            r"Inline paren math \(a^2 + b^2 = c^2\)",
            r"Nested prose with \(x\) and text",
        ];

        for case in math_cases {
            assert!(
                may_contain_rich_blocks(case),
                "fast-reject guard must detect math trigger in: {case:?}"
            );
        }
    }

    #[test]
    fn may_contain_rich_blocks_detects_mermaid_fences_case_insensitively() {
        let mermaid_cases = [
            "```mermaid\nflowchart TD\nA --> B\n```",
            "```MERMAID\nsequenceDiagram\nAlice->>Bob: Hi\n```",
            "```MeRmAiD\nstateDiagram-v2\n[*] --> Idle\n```",
            "~~~mermaid\nflowchart LR\nX --> Y\n~~~",
            "~~~MERMAID\nflowchart LR\nX --> Y\n~~~",
            "~~~~Mermaid\nflowchart TD\nA --> B\n~~~~",
            "````mermaid\nflowchart TD\nA --> B",
            "   ```   MerMaid\nflowchart TD\nA --> B\n   ```",
            "Intro paragraph\n\n```mermaid\nflowchart TD\nStart --> End",
        ];

        for case in mermaid_cases {
            assert!(
                may_contain_rich_blocks(case),
                "fast-reject guard must detect Mermaid fence in: {case:?}"
            );
        }
    }

    #[test]
    fn may_contain_rich_blocks_fast_skips_plain_markdown() {
        let plain_cases = [
            "",
            "Hello, world!",
            "# Heading 1\n\nA paragraph with **bold**, *italic*, and [a link](https://example.com).",
            "- item 1\n- item 2\n  - nested\n\n> blockquote line",
            "| Col A | Col B |\n| ----- | ----- |\n| 1     | 2     |",
            "Inline `code_span()` and ``double backticks`` mentioning mermaid.",
            "Here is Rust:\n\n```rust\nfn main() {\n    println!(\"hello\");\n}\n```",
            "Tilde code fence:\n\n~~~python\ndef fib(n):\n    return n if n < 2 else fib(n - 1) + fib(n - 2)\n~~~",
            r"Windows paths C:\Users\dev\notes.md and escaped \*asterisks\* or \n sequences.",
            "We discussed Mermaid diagrams in prose without any fenced code block.",
            "Strikethrough ~~deleted~~ text mentioning mermaid.",
            "Just a backslash at end \\",
            "Brackets [not math] and parens (not math) without backslash prefix.",
        ];

        for case in plain_cases {
            assert!(
                !may_contain_rich_blocks(case),
                "fast-reject guard must fast-skip plain Markdown: {case:?}"
            );
        }
    }

    #[test]
    fn may_contain_rich_blocks_has_zero_false_negatives_against_parsers() {
        let corpus = [
            "",
            "Plain prose message with **formatting**.",
            "```rust\nlet x = 42;\n```",
            "```mermaid\nflowchart TD\nA-->B\n```",
            "```MERMAID\nflowchart LR\nA-->B\n```",
            "~~~mErMaId\nstateDiagram-v2\n[*]-->S1\n~~~",
            "```mermaid\nflowchart TD\nA-->B",
            "Inline $x + 1$ in prose",
            "Multiple $a$ and $b$ spans",
            "Display $$\\frac{1}{2}$$",
            "Display\n$$\n\\sum_{k=1}^{n} k\n$$",
            "Unclosed display\n$$\n\\alpha + \\beta",
            "Bracket display \\[a^2 + b^2 = c^2\\]",
            "Multi-line bracket\n\\[\nE = mc^2\n\\]",
            "Unclosed bracket\n\\[\n\\sqrt{2}",
            "Inline paren \\(x + y\\)",
            "Currency $100 and $200",
            "Escaped \\$100 and \\\\[not math\\\\]",
            "Code with dollar:\n```bash\necho $HOME\n```",
            "Code with mermaid word:\n```text\nmermaid\n```",
            "Mixed prose, $x^2$, and\n```Mermaid\nflowchart TD\nA-->B\n```",
        ];

        for input in corpus {
            let blocks = split_rich_blocks(input);
            let has_rich_card = blocks
                .iter()
                .any(|b| matches!(b, RichBlock::MathDisplay { .. } | RichBlock::Mermaid { .. }));
            let has_inline_math = blocks.iter().any(|b| match b {
                RichBlock::Markdown(mb)
                    if !matches!(mb.kind, MarkdownBlockKind::CodeFence { .. }) =>
                {
                    !find_math_spans(mb.as_str(input)).is_empty()
                }
                _ => false,
            });

            if has_rich_card || has_inline_math {
                assert!(
                    may_contain_rich_blocks(input),
                    "FALSE NEGATIVE: parser found rich content but guard returned false for: {input:?}"
                );
            }
        }
    }

    #[test]
    fn uuid_element_key_is_deterministic_and_distinct() {
        let u1 = uuid::Uuid::now_v7();
        let u2 = uuid::Uuid::now_v7();
        assert_eq!(uuid_element_key(u1, 0), uuid_element_key(u1, 0));
        assert_ne!(uuid_element_key(u1, 0), uuid_element_key(u2, 0));
        assert_ne!(uuid_element_key(u1, 0), uuid_element_key(u1, 1));
        assert_ne!(uuid_element_key(u1, 1), uuid_element_key(u1, 2));
    }
}
