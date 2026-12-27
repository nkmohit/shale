//! Native GPUI LaTeX math and Mermaid diagram rendering for chat messages.
//!
//! Splits message Markdown with [`shale_core::markdown::split_rich_blocks`], keeps
//! plain Markdown on the single-`TextView` fast path, and renders display math
//! (`$$...$$`, `\[...\]`) and Mermaid diagrams (`flowchart`, `sequenceDiagram`,
//! `stateDiagram-v2`) using pure-Rust GPUI primitives and `PathBuilder` vectors.
//! A block that is still open shows its source while the message streams, then gets a
//! best-effort render once the stream has ended (see [`BlockProgress`]).

mod cache;
mod math;
mod mermaid;
#[cfg(test)]
mod nested_content_tests;
#[cfg(test)]
mod tests;

use std::borrow::Cow;

use gpui_kit::base::text::TextViewState;
use gpui_kit::component::text::{TextView, TextViewStyle};
use gpui_kit::component::v_flex;
use gpui_kit::{
    AnyElement, App, ElementId, Entity, IntoElement, ParentElement as _, SharedString,
    StyleRefinement, Styled as _, WeakEntity, px,
};
use shale_core::markdown::{
    ListTextDedenter, MarkdownBlockKind, RichBlock, escape_math_fences, split_finished_rich_blocks,
    split_rich_blocks,
};
use shale_core::{ArenaSessionId, MessageId};

use crate::theme::{ShalePalette, UiFontScale};
use crate::views::ShaleRootView;
use crate::views::model_markdown::{
    model_markdown, model_markdown_base, model_markdown_base_state, stream_fade_motion,
};
use crate::views::thread::{
    cached_base_markdown_style, code_block_actions_with_pane, code_block_copy_actions,
};

use cache::cached_inline_math_block;
pub(crate) use cache::{BoundedGenCache, clear_rich_block_caches};
use math::render_math_display_card_with_id_suffix;
pub(crate) use mermaid::render_mermaid_diagram_card_with_id_suffix;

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

/// Identifies which surface owns a rich Markdown body so element IDs and code-block
/// actions never collide across chat rows and Arena columns.
pub(super) enum RichBodyTarget {
    Message {
        msg_id: MessageId,
        row_ix: usize,
        workspace: Option<WeakEntity<ShaleRootView>>,
    },
    ArenaColumn {
        session_id: ArenaSessionId,
        col_idx: usize,
    },
}

impl RichBodyTarget {
    /// Element id of the `chunk_idx`-th Markdown `TextView` of a body.
    ///
    /// Chunk 0 is also the id of the single `TextView` on the plain path. A streaming body
    /// moves from the plain to the rich path when its first formula or diagram arrives, and
    /// sharing the id keeps the keyed `TextViewState` alive across that move. A new state
    /// would lose its fade tracking and, above gpui-kit's synchronous parse limit (4 KiB),
    /// lay out an empty document until the background parse lands.
    pub(super) fn markdown_chunk_id(&self, chunk_idx: usize) -> ElementId {
        match *self {
            Self::Message { msg_id, .. } => (
                "msg-md",
                uuid_element_key(msg_id.as_uuid(), chunk_idx as u64),
            )
                .into(),
            Self::ArenaColumn {
                session_id,
                col_idx,
            } if chunk_idx == 0 => (
                "arena-col-md",
                uuid_element_key(session_id.as_uuid(), col_idx as u64),
            )
                .into(),
            Self::ArenaColumn {
                session_id,
                col_idx,
            } => (
                "arena-col-md-part",
                uuid_element_key(
                    session_id.as_uuid(),
                    ((col_idx as u64) << 32) ^ (chunk_idx as u64),
                ),
            )
                .into(),
        }
    }

    pub(super) fn card_id_suffix(&self, block_idx: usize) -> String {
        match *self {
            Self::Message { row_ix, .. } => format!("r{row_ix}-b{block_idx}"),
            Self::ArenaColumn {
                session_id,
                col_idx,
            } => format!("arena-{}-c{col_idx}-b{block_idx}", session_id.as_uuid()),
        }
    }

    fn finish_markdown(&self, tv: TextView) -> AnyElement {
        match self {
            Self::Message {
                msg_id,
                workspace: Some(ws),
                ..
            } => {
                let ws = ws.clone();
                let msg_id = *msg_id;
                tv.code_block_actions(move |block, window, cx| {
                    code_block_actions_with_pane(block, ws.clone(), msg_id, window, cx)
                })
                .into_any_element()
            }
            Self::Message {
                workspace: None, ..
            }
            | Self::ArenaColumn { .. } => tv
                .code_block_actions(code_block_copy_actions)
                .into_any_element(),
        }
    }

    fn finish_base_markdown(&self, tv: gpui_kit::base::TextView) -> AnyElement {
        match self {
            Self::Message {
                msg_id,
                workspace: Some(ws),
                ..
            } => {
                let ws = ws.clone();
                let msg_id = *msg_id;
                tv.code_block_actions(move |block, window, cx| {
                    code_block_actions_with_pane(block, ws.clone(), msg_id, window, cx)
                })
                .into_any_element()
            }
            Self::Message {
                workspace: None, ..
            }
            | Self::ArenaColumn { .. } => tv
                .code_block_actions(code_block_copy_actions)
                .into_any_element(),
        }
    }
}

/// How far a delimited block (display math, Mermaid or artifact fence) has got.
///
/// A missing closing delimiter only means "more is coming" while its message is still
/// being generated. After a stop, a `max_tokens` cut-off or an author's typo the
/// delimiter never arrives, so the block must stop claiming to be streaming.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BlockProgress {
    /// The closing delimiter has been seen.
    Closed,
    /// No closing delimiter yet, and the message is still being generated.
    Streaming,
    /// No closing delimiter, and the message will not grow any further.
    Unterminated,
}

impl BlockProgress {
    /// Combines the parser's `closed` flag with the state of the owning message.
    #[must_use]
    pub(crate) const fn new(closed: bool, is_streaming: bool) -> Self {
        match (closed, is_streaming) {
            (true, _) => Self::Closed,
            (false, true) => Self::Streaming,
            (false, false) => Self::Unterminated,
        }
    }

    /// Suffix appended to a block's label, empty for a closed block.
    #[must_use]
    pub(crate) const fn label_suffix(self) -> &'static str {
        match self {
            Self::Closed => "",
            Self::Streaming => " · streaming",
            Self::Unterminated => " · unterminated",
        }
    }
}

/// Returns `true` when the source of an unterminated math block is plausibly a cut-off
/// formula, rather than prose that follows a stray `$$` (e.g. `$$$ is a lot`).
///
/// An unterminated block runs to the end of the message, and typesetting prose as LaTeX
/// drops its spaces and line breaks. LaTeX allows neither a blank line nor an unescaped
/// `$` in display math, and a formula nearly always has a command, script or relation.
/// When in doubt the answer is `false`, because the source is always readable.
fn looks_like_partial_formula(source: &str) -> bool {
    let has_blank_line = source.lines().any(|line| line.trim().is_empty());
    let has_bare_dollar = source.replace(r"\$", "").contains('$');
    !has_blank_line
        && !has_bare_dollar
        && source.contains(['\\', '^', '_', '=', '+', '<', '>'])
        && !has_prose_word(source)
}

/// Returns `true` if LaTeX `source` has a word of three or more letters that is neither a
/// command nor the argument of a command that takes text, such as `\text` or `\begin`.
fn has_prose_word(source: &str) -> bool {
    const TEXT_COMMANDS: [&str; 6] = ["text", "math", "operatorname", "begin", "end", "tag"];

    let mut rest = source;
    while let Some(ch) = rest.chars().next() {
        if ch == '\\' {
            let after = &rest[1..];
            let name_len = after.bytes().take_while(u8::is_ascii_alphabetic).count();
            let (name, after_name) = after.split_at(name_len);
            rest = if name.is_empty() {
                // An escaped symbol such as `\{`.
                let mut chars = after.chars();
                chars.next();
                chars.as_str()
            } else if TEXT_COMMANDS.iter().any(|text| name.starts_with(text)) {
                after_name.strip_prefix('{').map_or(after_name, |arg| {
                    arg.find('}').map_or("", |end| &arg[end..])
                })
            } else {
                after_name
            };
            continue;
        }
        let word_len = rest
            .find(|c: char| !c.is_alphabetic())
            .unwrap_or(rest.len());
        if rest[..word_len].chars().count() >= 3 {
            return true;
        }
        rest = &rest[word_len.max(ch.len_utf8())..];
    }
    false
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

/// Renders a Markdown chunk using either the base `TextView` (with cached style and fast
/// code-block highlighter) or the component `TextView` (for Arena callers).
fn render_markdown_chunk(
    target: &RichBodyTarget,
    chunk_idx: usize,
    content: SharedString,
    style: &RichBodyStyle<'_>,
    enable_stream_fade: bool,
    managed_state: Option<&Entity<TextViewState>>,
    cx: &App,
) -> AnyElement {
    match style {
        RichBodyStyle::Base(base_style) => {
            let tv = match managed_state {
                Some(state) if chunk_idx == 0 => model_markdown_base_state(state, cx),
                _ => model_markdown_base(target.markdown_chunk_id(chunk_idx), content, cx),
            }
            .style((*base_style).clone())
            .selectable(true)
            .motion(stream_fade_motion(enable_stream_fade));
            target.finish_base_markdown(tv)
        }
        RichBodyStyle::Component { md_style, bq_style } => {
            let tv = model_markdown(target.markdown_chunk_id(chunk_idx), content)
                .style((*md_style).clone())
                .blockquote_style((*bq_style).clone())
                .selectable(true)
                .stream_fade(enable_stream_fade);
            target.finish_markdown(tv)
        }
    }
}

/// Computes the exact first Markdown chunk (`chunk_idx == 0`) that [`render_rich_message_body`]
/// renders for `content`, so a managed streaming [`TextViewState`] can keep its parsed document
/// across a plain-to-rich transition without blanking.
#[must_use]
pub(crate) fn first_rich_markdown_chunk(content: &str, is_streaming: bool) -> Option<String> {
    if !may_contain_rich_blocks(content) {
        return Some(content.to_owned());
    }
    let blocks = split_message_blocks(content, is_streaming);
    let (has_rich_card, has_inline_math, inline_math_rendered) =
        analyze_rich_blocks(content, &blocks, cached_inline_math_block);
    if !has_rich_card && !has_inline_math {
        return Some(escape_math_fences(content).into_owned());
    }
    rich_message_parts(content, blocks, inline_math_rendered)
        .into_iter()
        .find_map(|part| match part {
            RichPart::Markdown(chunk) => Some(chunk),
            RichPart::Card(..) => None,
        })
}

/// Scans `blocks` once to detect rich cards and pre-resolve inline math for
/// non-code-fence Markdown blocks, eliminating duplicate `find_math_spans` passes.
fn analyze_rich_blocks(
    content: &str,
    blocks: &[RichBlock],
    mut resolve_inline: impl FnMut(&str) -> Option<SharedString>,
) -> (bool, bool, Vec<Option<SharedString>>) {
    let mut has_rich_card = false;
    let mut has_inline_math = false;
    let mut inline_math_rendered: Vec<Option<SharedString>> = Vec::new();

    for (idx, block) in blocks.iter().enumerate() {
        match block {
            RichBlock::MathDisplay { .. } | RichBlock::Mermaid { .. } => {
                has_rich_card = true;
            }
            RichBlock::Markdown(mb) if !matches!(mb.kind, MarkdownBlockKind::CodeFence { .. }) => {
                if let Some(rendered) = resolve_inline(mb.as_str(content)) {
                    has_inline_math = true;
                    if inline_math_rendered.is_empty() {
                        inline_math_rendered.resize(blocks.len(), None);
                    }
                    inline_math_rendered[idx] = Some(rendered);
                }
            }
            RichBlock::Markdown(_) => {}
        }
    }

    (has_rich_card, has_inline_math, inline_math_rendered)
}

/// Splits a message into blocks. Only a streaming message can still close a formula in a list.
pub(super) fn split_message_blocks(content: &str, is_streaming: bool) -> Vec<RichBlock> {
    if is_streaming {
        split_rich_blocks(content)
    } else {
        split_finished_rich_blocks(content)
    }
}

/// One piece of a rich message body, in display order.
#[derive(Debug)]
enum RichPart {
    /// Markdown between two cards, parsed as one document.
    Markdown(String),
    /// A math or diagram card with its index among the message's blocks.
    Card(usize, RichBlock),
}

/// Joins the Markdown between cards. `inline_math_rendered` replaces the source of the blocks
/// that contain inline math, as resolved by [`analyze_rich_blocks`]. Delimiters that are left over
/// after that are text, and are escaped once the Markdown around them is complete.
fn rich_message_parts(
    content: &str,
    blocks: Vec<RichBlock>,
    mut inline_math_rendered: Vec<Option<SharedString>>,
) -> Vec<RichPart> {
    let mut parts = Vec::with_capacity(blocks.len());
    let mut md_buf = String::new();
    let mut dedenter = ListTextDedenter::between_cards();

    for (block_idx, block) in blocks.into_iter().enumerate() {
        let rendered = inline_math_rendered
            .get_mut(block_idx)
            .and_then(Option::take);
        let markdown = rendered
            .as_ref()
            .map_or_else(|| block.as_str(content), SharedString::as_str);
        let markdown = dedenter.dedent(content, &block, markdown);
        if matches!(block, RichBlock::Markdown(_)) {
            if !md_buf.is_empty() && !md_buf.ends_with("\n\n") {
                if md_buf.ends_with('\n') {
                    md_buf.push('\n');
                } else {
                    md_buf.push_str("\n\n");
                }
            }
            md_buf.push_str(&markdown);
        } else {
            parts.push(RichPart::Markdown(std::mem::take(&mut md_buf)));
            parts.push(RichPart::Card(block_idx, block));
        }
    }
    parts.push(RichPart::Markdown(md_buf));
    for part in &mut parts {
        if let RichPart::Markdown(text) = part
            && let Cow::Owned(escaped) = escape_math_fences(text)
        {
            *text = escaped;
        }
    }
    parts.retain(|part| !matches!(part, RichPart::Markdown(text) if text.trim().is_empty()));
    parts
}

/// A message body and how to draw it.
pub(crate) struct RichMessageBodyProps {
    pub(crate) msg_id: MessageId,
    pub(crate) row_ix: usize,
    pub(crate) content: SharedString,
    pub(crate) is_assistant: bool,
    pub(crate) is_streaming: bool,
    pub(crate) reduced_motion: bool,
    pub(crate) workspace: Option<WeakEntity<ShaleRootView>>,
    pub(crate) managed_stream_state: Option<Entity<TextViewState>>,
    pub(crate) prose_size_px: f32,
    pub(crate) line_height: f32,
    pub(crate) available_width: Option<f32>,
    pub(crate) p: ShalePalette,
}

/// An Arena column body and how to draw it.
pub(crate) struct RichArenaColumnBodyProps {
    pub(crate) session_id: ArenaSessionId,
    pub(crate) col_idx: usize,
    pub(crate) content: SharedString,
    pub(crate) is_streaming: bool,
    pub(crate) enable_stream_fade: bool,
    pub(crate) md_style: TextViewStyle,
    pub(crate) bq_style: StyleRefinement,
    pub(crate) available_width: Option<f32>,
    pub(crate) p: ShalePalette,
}

enum RichBodyStyle<'a> {
    Base(&'a gpui_kit::base::TextViewStyle),
    Component {
        md_style: &'a TextViewStyle,
        bq_style: &'a StyleRefinement,
    },
}

struct RichBodyOptions<'a> {
    content: SharedString,
    is_streaming: bool,
    enable_stream_fade: bool,
    style: RichBodyStyle<'a>,
    managed_stream_state: Option<Entity<TextViewState>>,
    available_width: Option<f32>,
    p: ShalePalette,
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
        managed_stream_state,
        prose_size_px,
        line_height,
        available_width,
        p,
    } = props;

    let base_style =
        cached_base_markdown_style(p, prose_size_px, line_height, UiFontScale::from_app(cx), cx);
    let enable_stream_fade = is_assistant && is_streaming && !reduced_motion;

    render_rich_body(
        &RichBodyTarget::Message {
            msg_id,
            row_ix,
            workspace,
        },
        RichBodyOptions {
            content,
            is_streaming,
            enable_stream_fade,
            style: RichBodyStyle::Base(&base_style),
            managed_stream_state,
            available_width,
            p,
        },
        cx,
    )
}

/// Renders an Arena column body using the same Markdown, math, and Mermaid pipeline as chat,
/// keyed by Arena session and column index so states never collide across sessions or columns.
#[must_use]
pub(crate) fn render_rich_arena_column_body(
    props: RichArenaColumnBodyProps,
    cx: &App,
) -> AnyElement {
    let RichArenaColumnBodyProps {
        session_id,
        col_idx,
        content,
        is_streaming,
        enable_stream_fade,
        md_style,
        bq_style,
        available_width,
        p,
    } = props;

    render_rich_body(
        &RichBodyTarget::ArenaColumn {
            session_id,
            col_idx,
        },
        RichBodyOptions {
            content,
            is_streaming,
            enable_stream_fade,
            style: RichBodyStyle::Component {
                md_style: &md_style,
                bq_style: &bq_style,
            },
            managed_stream_state: None,
            available_width,
            p,
        },
        cx,
    )
}

fn render_rich_body(target: &RichBodyTarget, opts: RichBodyOptions<'_>, cx: &App) -> AnyElement {
    let RichBodyOptions {
        content,
        is_streaming,
        enable_stream_fade,
        style,
        managed_stream_state,
        available_width,
        p,
    } = opts;
    // O(N) byte-level fast path for plain Markdown bodies (zero Vec/String allocations,
    // skips split_rich_blocks() and find_math_spans() completely on plain text).
    if !may_contain_rich_blocks(content.as_str()) {
        return render_markdown_chunk(
            target,
            0,
            content,
            &style,
            enable_stream_fade,
            managed_stream_state.as_ref(),
            cx,
        );
    }

    let raw_content = content.as_str();
    let blocks = split_message_blocks(raw_content, is_streaming);

    let (has_rich_card, has_inline_math, inline_math_rendered) =
        analyze_rich_blocks(raw_content, &blocks, cached_inline_math_block);

    // Fallback fast path when delimiters appeared (e.g. `$100` currency or `mermaid` in a code
    // block body) but no actual math spans or Mermaid cards were produced.
    if !has_rich_card && !has_inline_math {
        let escaped = match escape_math_fences(raw_content) {
            Cow::Owned(escaped) => Some(SharedString::from(escaped)),
            Cow::Borrowed(_) => None,
        };
        return render_markdown_chunk(
            target,
            0,
            escaped.unwrap_or(content),
            &style,
            enable_stream_fade,
            managed_stream_state.as_ref(),
            cx,
        );
    }

    let parts = rich_message_parts(raw_content, blocks, inline_math_rendered);
    let mut children: Vec<AnyElement> = Vec::with_capacity(parts.len());
    let mut md_chunk_idx = 0usize;

    for part in parts {
        match part {
            RichPart::Markdown(chunk) => {
                children.push(render_markdown_chunk(
                    target,
                    md_chunk_idx,
                    chunk.into(),
                    &style,
                    enable_stream_fade,
                    managed_stream_state.as_ref(),
                    cx,
                ));
                md_chunk_idx += 1;
            }
            RichPart::Card(block_idx, RichBlock::MathDisplay { source, closed, .. }) => {
                let progress = BlockProgress::new(closed, is_streaming);
                let id_suffix = target.card_id_suffix(block_idx);
                children.push(
                    render_math_display_card_with_id_suffix(&id_suffix, &source, progress, p, cx)
                        .into_any_element(),
                );
            }
            RichPart::Card(block_idx, RichBlock::Mermaid { source, closed, .. }) => {
                let progress = BlockProgress::new(closed, is_streaming);
                let id_suffix = target.card_id_suffix(block_idx);
                children.push(
                    render_mermaid_diagram_card_with_id_suffix(
                        &id_suffix,
                        &source,
                        progress,
                        available_width,
                        p,
                        cx,
                    )
                    .into_any_element(),
                );
            }
            RichPart::Card(_, RichBlock::Markdown(_)) => {}
        }
    }

    v_flex()
        .w_full()
        .min_w_0()
        .gap(px(10.))
        .children(children)
        .into_any_element()
}
