//! Native GPUI LaTeX math and Mermaid diagram rendering for chat messages.
//!
//! Splits message Markdown with [`shale_core::markdown::split_rich_blocks`], keeps
//! plain Markdown on the single-`TextView` fast path, and renders display math
//! (`$$...$$`, `\[...\]`) and Mermaid diagrams (`flowchart`, `sequenceDiagram`,
//! `stateDiagram-v2`) using pure-Rust GPUI primitives and `PathBuilder` vectors.
//! A block that is still open shows its source while the message streams, then gets a
//! best-effort render once the stream has ended (see [`BlockProgress`]).

use std::borrow::{Borrow, Cow};
use std::cell::RefCell;
use std::collections::HashMap;
use std::hash::Hash;
use std::sync::Arc;

use gpui_kit::TestSupportExt as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::scroll::{Scrollbar, ScrollbarMode};
use gpui_kit::component::{ActiveTheme as _, IconName, Sizable as _, h_flex, v_flex};
use gpui_kit::{
    AnyElement, App, ClipboardItem, ElementId, FontWeight, Hsla, IntoElement, ParentElement as _,
    PathBuilder, ScrollHandle, SharedString, Styled as _, WeakEntity, Window, canvas, div, point,
    prelude::*, px,
};
use shale_core::MessageId;
use shale_core::markdown::{
    ListTextDedenter, MarkdownBlockKind, RichBlock, escape_math_fences, split_finished_rich_blocks,
    split_rich_blocks,
};
use shale_core::math::{
    AccentKind, MathNode, MathSpace, MathStyle, MatrixStyle, ParsedMath, find_math_spans,
    parse_latex_detailed, render_inline_math_unicode,
};
use shale_core::mermaid::{
    DiagramKind, EdgeStyle, FlowDirection, LayoutGraph, LayoutPoint, MermaidError, NodeShape,
    parse_and_layout_mermaid,
};

use crate::theme::{ShalePalette, UiFontScale, tabular_mono_features};
use crate::views::ShaleRootView;
use crate::views::a11y::{AccessRole, AccessibleElementExt as _};
use crate::views::model_markdown::model_markdown;
use crate::views::thread::{
    build_blockquote_style, build_markdown_style_with_typography, code_block_actions_with_pane,
    code_block_copy_actions,
};

/// Maximum recursion depth when translating a [`MathNode`] AST into nested GPUI boxes.
const MAX_MATH_RENDER_DEPTH: usize = 16;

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

/// Element id of the `chunk_idx`-th Markdown `TextView` of a message body.
///
/// Chunk 0 is also the id of the single `TextView` on the plain path. A streaming body
/// moves from the plain to the rich path when its first formula or diagram arrives, and
/// sharing the id keeps the keyed `TextViewState` alive across that move. A new state
/// would lose its fade tracking and, above gpui-kit's synchronous parse limit (4 KiB),
/// lay out an empty document until the background parse lands.
fn markdown_chunk_id(msg_id: MessageId, chunk_idx: usize) -> ElementId {
    (
        "msg-md",
        uuid_element_key(msg_id.as_uuid(), chunk_idx as u64),
    )
        .into()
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
    let tv = model_markdown(markdown_chunk_id(msg_id, 0), content)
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

/// Entries per generation in the LaTeX AST cache (total max entries = `2 * 64 = 128`).
const MATH_PARSE_CACHE_GEN_CAP: usize = 64;
/// Maximum input byte length eligible for memoization in the LaTeX AST cache.
const MAX_CACHED_MATH_BYTES: usize = 16 * 1024;

/// Entries per generation in the Mermaid layout cache (total max entries = `2 * 32 = 64`).
const MERMAID_LAYOUT_CACHE_GEN_CAP: usize = 32;
/// Maximum input byte length eligible for memoization in the Mermaid layout cache.
const MAX_CACHED_MERMAID_BYTES: usize = 32 * 1024;

/// Entries per generation in the inline math cache (total max entries = `2 * 128 = 256`).
const INLINE_MATH_CACHE_GEN_CAP: usize = 128;
/// Maximum input byte length eligible for memoization in the inline math cache.
const MAX_CACHED_INLINE_MATH_BYTES: usize = 16 * 1024;

/// Strictly bounded two-generation cache with `O(1)` average lookup and insertion.
///
/// Entries live in `current` until it reaches `gen_cap` or `gen_weight_cap`, at which
/// point `current` rotates into `previous` (dropping the older `previous` generation).
/// Hits in `previous` promote back into `current`, retaining hot working sets while
/// keeping total entry count strictly `<= 2 * gen_cap` and total retained weight
/// strictly `<= 2 * gen_weight_cap`.
#[derive(Debug)]
pub(crate) struct BoundedGenCache<K, V> {
    gen_cap: usize,
    gen_weight_cap: usize,
    current_weight: usize,
    previous_weight: usize,
    current: HashMap<K, (V, usize)>,
    previous: HashMap<K, (V, usize)>,
}

impl<K, V> BoundedGenCache<K, V> {
    /// Creates a new cache storing at most `2 * gen_cap` entries across two generations.
    #[must_use]
    pub(crate) fn new(gen_cap: usize) -> Self {
        Self::with_weight_cap(gen_cap, usize::MAX)
    }

    /// Creates a new cache bounded by both entry count (`<= 2 * gen_cap`) and retained
    /// weight (`<= 2 * gen_weight_cap`) across two generations.
    #[must_use]
    pub(crate) fn with_weight_cap(gen_cap: usize, gen_weight_cap: usize) -> Self {
        assert!(gen_cap > 0, "BoundedGenCache gen_cap must be non-zero");
        assert!(
            gen_weight_cap > 0,
            "BoundedGenCache gen_weight_cap must be non-zero"
        );
        Self {
            gen_cap,
            gen_weight_cap,
            current_weight: 0,
            previous_weight: 0,
            current: HashMap::new(),
            previous: HashMap::new(),
        }
    }

    /// Maximum retained weight permitted within a single generation.
    #[must_use]
    pub(crate) const fn gen_weight_cap(&self) -> usize {
        self.gen_weight_cap
    }

    /// Maximum number of entries retained across both generations.
    #[cfg(test)]
    #[must_use]
    pub(crate) const fn max_entries(&self) -> usize {
        self.gen_cap.saturating_mul(2)
    }

    /// Maximum total weight retained across both generations.
    #[cfg(test)]
    #[must_use]
    pub(crate) const fn max_weight(&self) -> usize {
        self.gen_weight_cap.saturating_mul(2)
    }

    /// Current number of cached entries across both generations.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn len(&self) -> usize {
        self.current.len() + self.previous.len()
    }

    /// Current retained weight across both generations.
    #[cfg(test)]
    #[must_use]
    pub(crate) const fn retained_weight(&self) -> usize {
        self.current_weight.saturating_add(self.previous_weight)
    }

    /// Drops all cached entries across both generations and releases table capacity.
    pub(crate) fn clear(&mut self) {
        self.current = HashMap::new();
        self.previous = HashMap::new();
        self.current_weight = 0;
        self.previous_weight = 0;
    }

    fn rotate(&mut self) {
        self.previous = std::mem::take(&mut self.current);
        self.previous_weight = std::mem::take(&mut self.current_weight);
    }
}

impl<K, V> BoundedGenCache<K, V>
where
    K: Eq + Hash,
{
    /// Looks up `key` without allocating an owned key, promoting hits from `previous`
    /// into `current` and cloning the cached value (`Arc`/handle refcount bump).
    pub(crate) fn get_cloned<Q>(&mut self, key: &Q) -> Option<V>
    where
        K: Borrow<Q>,
        Q: ?Sized + Eq + Hash,
        V: Clone,
    {
        if let Some((value, _)) = self.current.get(key) {
            return Some(value.clone());
        }
        if let Some((owned_key, (value, weight))) = self.previous.remove_entry(key) {
            self.previous_weight = self.previous_weight.saturating_sub(weight);
            let out = value.clone();
            if self.current.len() >= self.gen_cap
                || self.current_weight.saturating_add(weight) > self.gen_weight_cap
            {
                self.rotate();
            }
            self.current.insert(owned_key, (value, weight));
            self.current_weight = self.current_weight.saturating_add(weight);
            return Some(out);
        }
        None
    }

    /// Inserts `(key, value)` into `current`, rotating generations when `current` is full.
    pub(crate) fn insert(&mut self, key: K, value: V) {
        self.insert_weighted(key, value, 0);
    }

    /// Inserts `(key, value)` with an associated `weight`, rotating generations whenever
    /// adding the entry would exceed either `gen_cap` or `gen_weight_cap`.
    ///
    /// Entries whose individual `weight` exceeds `gen_weight_cap` are not admitted.
    pub(crate) fn insert_weighted(&mut self, key: K, value: V, weight: usize) {
        if let Some((_, old_weight)) = self.previous.remove(&key) {
            self.previous_weight = self.previous_weight.saturating_sub(old_weight);
        }
        if let Some((_, old_weight)) = self.current.remove(&key) {
            self.current_weight = self.current_weight.saturating_sub(old_weight);
        }
        if weight > self.gen_weight_cap {
            return;
        }
        if self.current.len() >= self.gen_cap
            || self.current_weight.saturating_add(weight) > self.gen_weight_cap
        {
            self.rotate();
        }
        self.current.insert(key, (value, weight));
        self.current_weight = self.current_weight.saturating_add(weight);
    }
}

/// Cached output of [`parse_latex_detailed`] plus its precomputed Unicode label.
#[derive(Debug, Clone)]
struct CachedParsedMath {
    parsed: Arc<ParsedMath>,
    unicode_label: SharedString,
}

#[derive(Debug)]
struct MathParseCache {
    inner: BoundedGenCache<Box<str>, CachedParsedMath>,
}

impl Default for MathParseCache {
    fn default() -> Self {
        Self {
            inner: BoundedGenCache::new(MATH_PARSE_CACHE_GEN_CAP),
        }
    }
}

impl MathParseCache {
    #[cfg(test)]
    fn with_gen_cap(gen_cap: usize) -> Self {
        Self {
            inner: BoundedGenCache::new(gen_cap),
        }
    }

    fn get_or_parse_with(
        &mut self,
        trimmed: &str,
        parse: impl FnOnce(&str) -> ParsedMath,
    ) -> CachedParsedMath {
        if trimmed.len() > MAX_CACHED_MATH_BYTES {
            let parsed = parse(trimmed);
            let unicode_label = SharedString::from(parsed.ast.render_unicode());
            return CachedParsedMath {
                parsed: Arc::new(parsed),
                unicode_label,
            };
        }
        if let Some(hit) = self.inner.get_cloned(trimmed) {
            return hit;
        }
        let parsed = parse(trimmed);
        let unicode_label = SharedString::from(parsed.ast.render_unicode());
        let entry = CachedParsedMath {
            parsed: Arc::new(parsed),
            unicode_label,
        };
        self.inner.insert(trimmed.into(), entry.clone());
        entry
    }
}

#[derive(Debug)]
struct MermaidLayoutCache {
    inner: BoundedGenCache<Box<str>, Option<Arc<LayoutGraph>>>,
}

impl Default for MermaidLayoutCache {
    fn default() -> Self {
        Self {
            inner: BoundedGenCache::new(MERMAID_LAYOUT_CACHE_GEN_CAP),
        }
    }
}

impl MermaidLayoutCache {
    #[cfg(test)]
    fn with_gen_cap(gen_cap: usize) -> Self {
        Self {
            inner: BoundedGenCache::new(gen_cap),
        }
    }

    fn get_or_layout_with(
        &mut self,
        trimmed: &str,
        layout: impl FnOnce(&str) -> Result<LayoutGraph, MermaidError>,
    ) -> Option<Arc<LayoutGraph>> {
        if trimmed.len() > MAX_CACHED_MERMAID_BYTES {
            return layout(trimmed).ok().map(Arc::new);
        }
        if let Some(hit) = self.inner.get_cloned(trimmed) {
            return hit;
        }
        let entry = layout(trimmed).ok().map(Arc::new);
        self.inner.insert(trimmed.into(), entry.clone());
        entry
    }
}

#[derive(Debug)]
struct InlineMathCache {
    inner: BoundedGenCache<Box<str>, Option<SharedString>>,
}

impl Default for InlineMathCache {
    fn default() -> Self {
        Self {
            inner: BoundedGenCache::new(INLINE_MATH_CACHE_GEN_CAP),
        }
    }
}

impl InlineMathCache {
    #[cfg(test)]
    fn with_gen_cap(gen_cap: usize) -> Self {
        Self {
            inner: BoundedGenCache::new(gen_cap),
        }
    }

    fn get_or_render_with(
        &mut self,
        raw: &str,
        render: impl FnOnce(&str) -> Option<SharedString>,
    ) -> Option<SharedString> {
        if !may_contain_inline_math(raw) {
            return None;
        }
        if raw.len() > MAX_CACHED_INLINE_MATH_BYTES {
            return render(raw);
        }
        if let Some(hit) = self.inner.get_cloned(raw) {
            return hit;
        }
        let entry = render(raw);
        self.inner.insert(raw.into(), entry.clone());
        entry
    }
}

thread_local! {
    static MATH_PARSE_CACHE: RefCell<MathParseCache> = RefCell::new(MathParseCache::default());
    static MERMAID_LAYOUT_CACHE: RefCell<MermaidLayoutCache> =
        RefCell::new(MermaidLayoutCache::default());
    static INLINE_MATH_CACHE: RefCell<InlineMathCache> =
        RefCell::new(InlineMathCache::default());
}

/// Drops memoized LaTeX ASTs, Mermaid layouts, and inline-math blocks when switching
/// or closing a conversation so switched-away rich blocks do not stay resident in RAM.
pub(crate) fn clear_rich_block_caches() {
    MATH_PARSE_CACHE.with(|cache| {
        if let Ok(mut cache) = cache.try_borrow_mut() {
            cache.inner.clear();
        }
    });
    MERMAID_LAYOUT_CACHE.with(|cache| {
        if let Ok(mut cache) = cache.try_borrow_mut() {
            cache.inner.clear();
        }
    });
    INLINE_MATH_CACHE.with(|cache| {
        if let Ok(mut cache) = cache.try_borrow_mut() {
            cache.inner.clear();
        }
    });
}

fn may_contain_inline_math(text: &str) -> bool {
    text.contains('$') || text.contains(r"\[") || text.contains(r"\(")
}

fn render_inline_math_block(raw: &str) -> Option<SharedString> {
    if find_math_spans(raw).is_empty() {
        None
    } else {
        Some(SharedString::from(render_inline_math_unicode(raw)))
    }
}

fn cached_parse_latex_detailed(trimmed: &str) -> CachedParsedMath {
    MATH_PARSE_CACHE.with(|cache| {
        if let Ok(mut cache) = cache.try_borrow_mut() {
            cache.get_or_parse_with(trimmed, parse_latex_detailed)
        } else {
            let parsed = parse_latex_detailed(trimmed);
            let unicode_label = SharedString::from(parsed.ast.render_unicode());
            CachedParsedMath {
                parsed: Arc::new(parsed),
                unicode_label,
            }
        }
    })
}

fn cached_parse_and_layout_mermaid(trimmed: &str) -> Option<Arc<LayoutGraph>> {
    MERMAID_LAYOUT_CACHE.with(|cache| {
        if let Ok(mut cache) = cache.try_borrow_mut() {
            cache.get_or_layout_with(trimmed, parse_and_layout_mermaid)
        } else {
            parse_and_layout_mermaid(trimmed).ok().map(Arc::new)
        }
    })
}

fn cached_inline_math_block(raw: &str) -> Option<SharedString> {
    if !may_contain_inline_math(raw) {
        return None;
    }
    INLINE_MATH_CACHE.with(|cache| {
        if let Ok(mut cache) = cache.try_borrow_mut() {
            cache.get_or_render_with(raw, render_inline_math_block)
        } else {
            render_inline_math_block(raw)
        }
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

/// Renders a message body, seamlessly mixing Markdown, native LaTeX math display cards,
/// inline Unicode math, and native GPUI Mermaid vector diagrams.
#[must_use]
#[allow(clippy::too_many_arguments)]
pub(crate) fn render_rich_message_body(
    msg_id: MessageId,
    row_ix: usize,
    content: SharedString,
    is_assistant: bool,
    is_streaming: bool,
    reduced_motion: bool,
    workspace: Option<WeakEntity<ShaleRootView>>,
    prose_size_px: f32,
    line_height: f32,
    available_width: Option<f32>,
    p: ShalePalette,
    cx: &App,
) -> AnyElement {
    let md_style = build_markdown_style_with_typography(
        p,
        prose_size_px,
        line_height,
        UiFontScale::from_app(cx),
    );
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
        return render_plain_markdown(
            msg_id,
            escaped.unwrap_or(content),
            md_style,
            bq_style,
            enable_stream_fade,
            workspace,
        );
    }

    let parts = rich_message_parts(raw_content, blocks, inline_math_rendered);
    let mut children: Vec<AnyElement> = Vec::with_capacity(parts.len());
    let mut md_chunk_idx = 0usize;

    for part in parts {
        match part {
            RichPart::Markdown(chunk) => {
                let id = markdown_chunk_id(msg_id, md_chunk_idx);
                md_chunk_idx += 1;
                let tv = model_markdown(id, chunk)
                    .style(md_style.clone())
                    .blockquote_style(bq_style.clone())
                    .selectable(true)
                    .stream_fade(enable_stream_fade);
                children.push(if let Some(ws) = workspace.clone() {
                    tv.code_block_actions(move |block, window, cx| {
                        code_block_actions_with_pane(block, ws.clone(), msg_id, window, cx)
                    })
                    .into_any_element()
                } else {
                    tv.code_block_actions(code_block_copy_actions)
                        .into_any_element()
                });
            }
            RichPart::Card(block_idx, RichBlock::MathDisplay { source, closed, .. }) => {
                let progress = BlockProgress::new(closed, is_streaming);
                children.push(
                    render_math_display_card(row_ix, block_idx, &source, progress, p, cx)
                        .into_any_element(),
                );
            }
            RichPart::Card(block_idx, RichBlock::Mermaid { source, closed, .. }) => {
                let progress = BlockProgress::new(closed, is_streaming);
                children.push(
                    render_mermaid_diagram_card(
                        row_ix,
                        block_idx,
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
        .gap(px(10.))
        .children(children)
        .into_any_element()
}

/// Renders a display LaTeX math block inside a centered hairline card with `Math` badge
/// and a `Copy LaTeX` action. An unterminated block always shows its source, and is typeset
/// above it only when it still looks like a formula.
fn render_math_display_card(
    row_ix: usize,
    block_idx: usize,
    source: &str,
    progress: BlockProgress,
    p: ShalePalette,
    cx: &App,
) -> impl IntoElement {
    let mono = cx.theme().mono_font_family.clone();
    let ui = UiFontScale::from_app(cx);
    let trimmed = source.trim();
    let copy_latex = trimmed.to_owned();

    let typeset = match progress {
        BlockProgress::Closed => true,
        BlockProgress::Streaming => false,
        BlockProgress::Unterminated => looks_like_partial_formula(trimmed),
    };
    let parsed = typeset.then(|| cached_parse_latex_detailed(trimmed));
    let label_suffix = progress.label_suffix();
    let formula_text = match &parsed {
        Some(pm) => pm.unicode_label.clone(),
        None => SharedString::from(trimmed.to_owned()),
    };

    let card_id: SharedString = format!("math-card-r{row_ix}-b{block_idx}").into();
    let copy_id: SharedString = format!("copy-latex-r{row_ix}-b{block_idx}").into();
    let unterminated_source = (typeset && progress == BlockProgress::Unterminated).then(|| {
        render_unterminated_source(
            &format!("math-r{row_ix}-b{block_idx}"),
            trimmed,
            p,
            ui,
            &mono,
        )
    });

    let body = if let Some(pm) = parsed {
        if pm.parsed.ast.is_empty() {
            div()
                .mx_auto()
                .text_size(ui.px(13.))
                .font_family(mono.clone())
                .text_color(p.muted_foreground)
                .child(trimmed.to_owned())
                .into_any_element()
        } else {
            // Auto margins center a formula that fits and, unlike `justify_center`, keep the start
            // of an enlarged one reachable by scrolling.
            div()
                .mx_auto()
                .flex_shrink_0()
                .child(render_math_node(&pm.parsed.ast, 0, p, ui, &mono, false))
                .into_any_element()
        }
    } else {
        div()
            .w_full()
            .text_size(ui.px(12.5))
            .font_family(mono.clone())
            .text_color(p.muted_foreground)
            .child(trimmed.to_owned())
            .into_any_element()
    };

    v_flex()
        .id(card_id)
        .role(AccessRole::Group)
        .test_support()
        .aria_label(format!("Math formula{label_suffix}"))
        .w_full()
        .rounded(px(8.))
        .bg(p.surface)
        .border_1()
        .border_color(p.border)
        .overflow_hidden()
        .child(
            h_flex()
                .h(ui.px(30.))
                .px(px(12.))
                .bg(p.muted)
                .border_b_1()
                .border_color(p.border_subtle)
                .items_center()
                .justify_between()
                .gap(px(8.))
                .child(
                    h_flex()
                        .gap(px(7.))
                        .items_center()
                        .child(
                            div()
                                .px(px(6.))
                                .py(px(1.))
                                .rounded(px(4.))
                                .bg(p.primary.opacity(0.14))
                                .border_1()
                                .border_color(p.primary.opacity(0.35))
                                .text_size(ui.px(10.5))
                                .font_weight(FontWeight::SEMIBOLD)
                                .font_family(mono.clone())
                                .text_color(p.primary_on_tint)
                                .whitespace_nowrap()
                                .child("Math"),
                        )
                        .child(
                            div()
                                .text_size(ui.px(11.))
                                .font_weight(FontWeight::MEDIUM)
                                .font_family(mono)
                                .text_color(p.tertiary)
                                .whitespace_nowrap()
                                .child(format!("LaTeX{label_suffix}")),
                        ),
                )
                .child(
                    Button::new(copy_id)
                        .ghost()
                        .xsmall()
                        .icon(IconName::Copy)
                        .label("Copy LaTeX")
                        .on_click(move |_, _, cx| {
                            cx.write_to_clipboard(ClipboardItem::new_string(copy_latex.clone()));
                        }),
                ),
        )
        .child(
            div()
                .id(SharedString::from(format!(
                    "math-scroll-r{row_ix}-b{block_idx}"
                )))
                .test_support()
                .a11y_static_text(formula_text)
                .w_full()
                .overflow_x_scroll()
                .px(px(20.))
                .py(px(18.))
                .flex()
                .items_center()
                .child(body),
        )
        .children(unterminated_source)
}

/// Shows the whole source of an unterminated block below its best-effort render.
///
/// Such a block runs to the end of the message, so it can hold ordinary text that the math
/// or Mermaid parser skips or distorts. The source keeps all of it readable.
fn render_unterminated_source(
    id_suffix: &str,
    source: &str,
    p: ShalePalette,
    ui: UiFontScale,
    mono: &SharedString,
) -> impl IntoElement + use<> {
    let source = SharedString::from(source.to_owned());
    div()
        .id(SharedString::from(format!("source-{id_suffix}")))
        .test_support()
        .a11y_static_text(source.clone())
        .w_full()
        .px(px(14.))
        .py(px(10.))
        .border_t_1()
        .border_color(p.border_subtle)
        .font_family(mono.clone())
        .text_size(ui.px(12.))
        .line_height(ui.px(18.))
        .text_color(p.muted_foreground)
        .child(source)
}

/// Translates a [`MathNode`] AST into crisp nested GPUI flex/box primitives with real
/// stacked fractions, radical overbars, script offsets, and delimited matrices.
fn render_math_node(
    node: &MathNode,
    depth: usize,
    p: ShalePalette,
    ui: UiFontScale,
    mono: &SharedString,
    compact: bool,
) -> AnyElement {
    let base_px = if compact { 13.0 } else { 17.0 };
    let script_px = if compact { 10.5 } else { 12.0 };

    if depth >= MAX_MATH_RENDER_DEPTH {
        return div()
            .text_size(ui.px(base_px))
            .font_weight(FontWeight::MEDIUM)
            .text_color(p.foreground)
            .whitespace_nowrap()
            .child(node.render_unicode())
            .into_any_element();
    }

    match node {
        MathNode::Row(items) => {
            let mut row = h_flex().items_center().gap(px(2.));
            for item in items {
                row = row.child(render_math_node(item, depth + 1, p, ui, mono, compact));
            }
            row.into_any_element()
        }
        MathNode::Number(n) => div()
            .text_size(ui.px(base_px))
            .font_weight(FontWeight::MEDIUM)
            .font_features(tabular_mono_features())
            .text_color(p.foreground)
            .whitespace_nowrap()
            .child(n.clone())
            .into_any_element(),
        MathNode::Identifier(ident) => div()
            .text_size(ui.px(base_px))
            .font_weight(FontWeight::MEDIUM)
            .text_color(p.foreground)
            .whitespace_nowrap()
            .child(ident.clone())
            .into_any_element(),
        MathNode::Operator(op) => {
            let is_big_op = matches!(
                op.as_str(),
                "∑" | "∫"
                    | "∏"
                    | "∮"
                    | "∬"
                    | "∭"
                    | "⨁"
                    | "⨂"
                    | "⨀"
                    | "⨄"
                    | "⨆"
                    | "⋁"
                    | "⋀"
            );
            let is_rel = node.is_spaced_operator();
            div()
                .px(px(if is_rel { 4. } else { 1. }))
                .text_size(ui.px(if is_big_op { base_px + 5.0 } else { base_px }))
                .font_weight(if is_big_op {
                    FontWeight::NORMAL
                } else {
                    FontWeight::MEDIUM
                })
                .text_color(if is_big_op { p.primary } else { p.foreground })
                .whitespace_nowrap()
                .child(op.clone())
                .into_any_element()
        }
        MathNode::Text(t) => div()
            .px(px(2.))
            .text_size(ui.px(base_px - 1.5))
            .text_color(p.muted_foreground)
            .whitespace_nowrap()
            .child(t.clone())
            .into_any_element(),
        MathNode::Tag(tag) => div()
            .pl(px(16.))
            .text_size(ui.px(base_px - 1.5))
            .text_color(p.muted_foreground)
            .whitespace_nowrap()
            .child(tag.clone())
            .into_any_element(),
        MathNode::Boxed(body) => div()
            .flex_shrink_0()
            .mx(px(4.))
            .px(px(6.))
            .py(px(3.))
            .rounded(px(3.))
            .border_1()
            .border_color(p.foreground.opacity(0.75))
            .child(render_math_node(body, depth + 1, p, ui, mono, compact))
            .into_any_element(),
        MathNode::Stacked { base, over, under } => {
            // Both label slots are always reserved so that the base stays level with the
            // rest of the row, which is centered vertically.
            let label_slot = |label: &Option<Box<MathNode>>| {
                h_flex()
                    .h(ui.px(script_px + 3.0))
                    .items_center()
                    .justify_center()
                    .text_size(ui.px(script_px))
                    .line_height(ui.px(script_px + 3.0))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(p.muted_foreground)
                    .whitespace_nowrap()
                    .when_some(label.as_ref(), |this, label| {
                        this.child(label.render_unicode())
                    })
            };
            v_flex()
                .items_center()
                .flex_shrink_0()
                .px(px(2.))
                .child(label_slot(over))
                .child(render_math_node(base, depth + 1, p, ui, mono, compact))
                .child(label_slot(under))
                .into_any_element()
        }
        MathNode::RawFallback(raw) => div()
            .px(px(4.))
            .text_size(ui.px(base_px - 2.0))
            .font_family(mono.clone())
            .text_color(p.muted_foreground)
            .whitespace_nowrap()
            .child(raw.clone())
            .into_any_element(),
        MathNode::Space(space) => {
            let w = match space {
                MathSpace::Negative => 0.0,
                MathSpace::Thin => 3.0,
                MathSpace::Medium => 6.0,
                MathSpace::Thick => 8.0,
                MathSpace::Quad => 14.0,
                MathSpace::QQuad => 24.0,
            };
            div().w(ui.px(w)).flex_shrink_0().into_any_element()
        }
        MathNode::Fraction {
            numerator,
            denominator,
        } => v_flex()
            .items_center()
            .justify_center()
            .px(px(5.))
            .gap(px(2.))
            .flex_shrink_0()
            .child(div().px(px(3.)).child(render_math_node(
                numerator,
                depth + 1,
                p,
                ui,
                mono,
                true,
            )))
            .child(
                div()
                    .w_full()
                    .min_w(px(18.))
                    .h(px(1.25))
                    .bg(p.foreground.opacity(0.75)),
            )
            .child(div().px(px(3.)).child(render_math_node(
                denominator,
                depth + 1,
                p,
                ui,
                mono,
                true,
            )))
            .into_any_element(),
        MathNode::Radical { index, radicand } => h_flex()
            .items_center()
            .flex_shrink_0()
            .when_some(index.as_ref(), |this, idx| {
                this.child(
                    div()
                        .pb(ui.px(9.))
                        .text_size(ui.px(script_px))
                        .text_color(p.muted_foreground)
                        .child(idx.render_unicode()),
                )
            })
            .child(
                div()
                    .text_size(ui.px(base_px + 2.0))
                    .text_color(p.primary)
                    .child("√"),
            )
            .child(
                div()
                    .border_t_1()
                    .border_color(p.foreground.opacity(0.70))
                    .pt(px(1.))
                    .px(px(3.))
                    .child(render_math_node(radicand, depth + 1, p, ui, mono, compact)),
            )
            .into_any_element(),
        MathNode::Superscript { base, sup } => h_flex()
            .items_start()
            .flex_shrink_0()
            .child(render_math_node(base, depth + 1, p, ui, mono, compact))
            .child(
                div()
                    .mt(ui.px(-3.))
                    .text_size(ui.px(script_px))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(p.foreground)
                    .whitespace_nowrap()
                    .child(sup.render_unicode()),
            )
            .into_any_element(),
        MathNode::Subscript { base, sub } => h_flex()
            .items_end()
            .flex_shrink_0()
            .child(render_math_node(base, depth + 1, p, ui, mono, compact))
            .child(
                div()
                    .mb(ui.px(-3.))
                    .text_size(ui.px(script_px))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(p.muted_foreground)
                    .whitespace_nowrap()
                    .child(sub.render_unicode()),
            )
            .into_any_element(),
        MathNode::SubSuperscript { base, sub, sup } => h_flex()
            .items_center()
            .gap(px(1.))
            .flex_shrink_0()
            .child(render_math_node(base, depth + 1, p, ui, mono, compact))
            .child(
                v_flex()
                    .justify_between()
                    .gap(px(1.))
                    .child(
                        div()
                            .text_size(ui.px(script_px - 1.0))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(p.foreground)
                            .whitespace_nowrap()
                            .child(sup.render_unicode()),
                    )
                    .child(
                        div()
                            .text_size(ui.px(script_px - 1.0))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(p.muted_foreground)
                            .whitespace_nowrap()
                            .child(sub.render_unicode()),
                    ),
            )
            .into_any_element(),
        MathNode::Delimited { left, right, body } => {
            let is_tall = matches!(
                body.as_ref(),
                MathNode::Fraction { .. } | MathNode::Matrix { .. }
            );
            let delim_px = if is_tall {
                base_px + 13.0
            } else {
                base_px + 2.0
            };
            h_flex()
                .items_center()
                .gap(px(2.))
                .flex_shrink_0()
                .when(!left.is_empty(), |this| {
                    this.child(
                        div()
                            .text_size(ui.px(delim_px))
                            .font_weight(if is_tall {
                                FontWeight::LIGHT
                            } else {
                                FontWeight::NORMAL
                            })
                            .text_color(p.muted_foreground)
                            .child(left.clone()),
                    )
                })
                .child(render_math_node(body, depth + 1, p, ui, mono, compact))
                .when(!right.is_empty(), |this| {
                    this.child(
                        div()
                            .text_size(ui.px(delim_px))
                            .font_weight(if is_tall {
                                FontWeight::LIGHT
                            } else {
                                FontWeight::NORMAL
                            })
                            .text_color(p.muted_foreground)
                            .child(right.clone()),
                    )
                })
                .into_any_element()
        }
        MathNode::Accent {
            kind: kind @ (AccentKind::Overbrace | AccentKind::Underbrace),
            body,
        } => {
            // A flat bracket spans the body at any width. The opposite side reserves the same
            // height to keep the body level with the rest of the row.
            let bracket = || {
                div()
                    .w_full()
                    .h(px(5.))
                    .border_l_1()
                    .border_r_1()
                    .border_color(p.foreground.opacity(0.75))
            };
            let spacer = || div().h(px(5.));
            let is_over = *kind == AccentKind::Overbrace;
            v_flex()
                .items_center()
                .flex_shrink_0()
                .gap(px(2.))
                .child(if is_over {
                    bracket().border_t_1()
                } else {
                    spacer()
                })
                .child(render_math_node(body, depth + 1, p, ui, mono, compact))
                .child(if is_over {
                    spacer()
                } else {
                    bracket().border_b_1()
                })
                .into_any_element()
        }
        MathNode::Accent { kind, body } => {
            let rendered = MathNode::Accent {
                kind: *kind,
                body: body.clone(),
            }
            .render_unicode();
            let overline = matches!(kind, AccentKind::Overline | AccentKind::Bar);
            div()
                .when(
                    overline && body.render_unicode().chars().count() > 1,
                    |this| this.border_t_1().border_color(p.foreground.opacity(0.75)),
                )
                .text_size(ui.px(base_px))
                .font_weight(FontWeight::MEDIUM)
                .text_color(p.foreground)
                .whitespace_nowrap()
                .child(if overline && body.render_unicode().chars().count() > 1 {
                    body.render_unicode()
                } else {
                    rendered
                })
                .into_any_element()
        }
        MathNode::Matrix { style, rows } => {
            let mut grid = v_flex().gap(px(6.)).px(px(6.));
            for row in rows {
                let mut r_el = h_flex().gap(px(14.)).items_center().justify_center();
                for cell in row {
                    r_el = r_el.child(render_math_node(cell, depth + 1, p, ui, mono, true));
                }
                grid = grid.child(r_el);
            }
            let (left_border, right_border) = match style {
                MatrixStyle::Bracket | MatrixStyle::Paren | MatrixStyle::Pipe => (true, true),
                MatrixStyle::DoublePipe => (true, true),
                MatrixStyle::Cases => (true, false),
                MatrixStyle::Brace => (true, true),
                MatrixStyle::Plain | MatrixStyle::Aligned => (false, false),
            };
            let radius = match style {
                MatrixStyle::Paren => px(8.),
                MatrixStyle::Brace | MatrixStyle::Cases => px(6.),
                _ => px(2.),
            };
            div()
                .px(px(4.))
                .py(px(4.))
                .rounded(radius)
                .when(left_border, |this| {
                    this.border_l_2().border_color(p.muted_foreground)
                })
                .when(right_border, |this| {
                    this.border_r_2().border_color(p.muted_foreground)
                })
                .child(grid)
                .into_any_element()
        }
        MathNode::Styled { style, body } => {
            let rendered = MathNode::Styled {
                style: *style,
                body: body.clone(),
            }
            .render_unicode();
            let mut el = div()
                .text_size(ui.px(base_px))
                .text_color(p.foreground)
                .whitespace_nowrap();
            if *style == MathStyle::Bold {
                el = el.font_weight(FontWeight::BOLD);
            } else if *style == MathStyle::Monospace {
                el = el.font_family(mono.clone());
            } else {
                el = el.font_weight(FontWeight::MEDIUM);
            }
            el.child(rendered).into_any_element()
        }
    }
}

/// Minimum readable scale factor for Mermaid diagrams so node labels stay crisp
/// (`>= 10.5px`) rather than shrinking to illegible truncated text.
pub(crate) const MERMAID_MIN_READABLE_SCALE: f32 = 0.76;
/// Fallback target fit width when no narrower viewport width is supplied.
const MERMAID_DEFAULT_MAX_FIT_WIDTH: f32 = 680.0;
/// Horizontal padding inside the Mermaid scroll viewport on each side of the canvas.
const MERMAID_CANVAS_PAD_X: f32 = 12.0;
/// Top padding inside the Mermaid scroll viewport.
const MERMAID_CANVAS_PAD_TOP: f32 = 12.0;
/// Bottom padding inside the Mermaid scroll viewport (leaves room for the horizontal scrollbar).
const MERMAID_CANVAS_PAD_BOTTOM: f32 = 16.0;

/// Computed rendering geometry for a laid-out Mermaid diagram inside its card viewport.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct MermaidCanvasMetrics {
    /// Applied scale factor in `[MERMAID_MIN_READABLE_SCALE, 1.0]`.
    pub(crate) scale: f32,
    /// Rendered stage width in logical pixels.
    pub(crate) canvas_w: f32,
    /// Rendered stage height in logical pixels.
    pub(crate) canvas_h: f32,
    /// True when the scaled canvas exceeds the viewport's inner width and requires
    /// horizontal scrolling.
    pub(crate) needs_horizontal_scroll: bool,
}

/// Computes the readable scale factor, stage dimensions, and horizontal-overflow flag
/// for a Mermaid [`LayoutGraph`] inside a card of `available_width` inner pixels.
#[must_use]
pub(crate) fn compute_mermaid_canvas_metrics(
    graph_width: f32,
    graph_height: f32,
    available_width: Option<f32>,
) -> MermaidCanvasMetrics {
    let target_fit_w = available_width
        .filter(|w| w.is_finite() && *w > 0.0)
        .map(|w| (w - MERMAID_CANVAS_PAD_X * 2.0).max(180.0))
        .unwrap_or(MERMAID_DEFAULT_MAX_FIT_WIDTH);
    let scale = if graph_width > target_fit_w {
        (target_fit_w / graph_width).clamp(MERMAID_MIN_READABLE_SCALE, 1.0)
    } else {
        1.0
    };
    let canvas_w = (graph_width * scale).max(180.0);
    let canvas_h = (graph_height * scale).max(96.0);
    let needs_horizontal_scroll = canvas_w > target_fit_w + 0.5;
    MermaidCanvasMetrics {
        scale,
        canvas_w,
        canvas_h,
        needs_horizontal_scroll,
    }
}

/// Renders a Mermaid fenced block natively in GPUI using [`parse_and_layout_mermaid`],
/// painting directional edges/arrowheads on a GPUI `canvas` and placing styled `LayoutNode`
/// cards/pills at deterministic coordinates. Degrades cleanly on malformed syntax.
/// An unterminated block draws whatever part of the diagram arrived, with its source below.
pub(crate) fn render_mermaid_diagram_card(
    row_ix: usize,
    block_idx: usize,
    source: &str,
    progress: BlockProgress,
    available_width: Option<f32>,
    p: ShalePalette,
    cx: &App,
) -> impl IntoElement {
    render_mermaid_diagram_card_with_id_suffix(
        &format!("r{row_ix}-b{block_idx}"),
        source,
        progress,
        available_width,
        p,
        cx,
    )
}

/// Renders a Mermaid fenced block with a caller-supplied element ID suffix so
/// non-thread surfaces (such as the Artifact Pane preview) never collide with
/// chat row element IDs.
pub(crate) fn render_mermaid_diagram_card_with_id_suffix(
    id_suffix: &str,
    source: &str,
    progress: BlockProgress,
    available_width: Option<f32>,
    p: ShalePalette,
    cx: &App,
) -> impl IntoElement + use<> {
    let mono = cx.theme().mono_font_family.clone();
    let ui = UiFontScale::from_app(cx);
    let trimmed = source.trim();
    let copy_source = trimmed.to_owned();
    let card_id: SharedString = format!("mermaid-card-{id_suffix}").into();
    let copy_id: SharedString = format!("copy-mermaid-{id_suffix}").into();

    let label_suffix = progress.label_suffix();

    if progress == BlockProgress::Streaming {
        return render_mermaid_fallback_card(
            card_id,
            copy_id,
            format!("Mermaid{label_suffix}").into(),
            trimmed,
            copy_source,
            p,
            cx,
        )
        .into_any_element();
    }

    let Some(graph) = cached_parse_and_layout_mermaid(trimmed) else {
        let subtitle = if progress == BlockProgress::Closed {
            SharedString::new_static("Mermaid source")
        } else {
            format!("Mermaid{label_suffix}").into()
        };
        return render_mermaid_fallback_card(
            card_id,
            copy_id,
            subtitle,
            trimmed,
            copy_source,
            p,
            cx,
        )
        .into_any_element();
    };

    let kind_label = match (graph.kind, graph.direction) {
        (DiagramKind::Flowchart, FlowDirection::TopDown) => "flowchart · TD",
        (DiagramKind::Flowchart, FlowDirection::LeftRight) => "flowchart · LR",
        (DiagramKind::Flowchart, FlowDirection::BottomTop) => "flowchart · BT",
        (DiagramKind::Flowchart, FlowDirection::RightLeft) => "flowchart · RL",
        (DiagramKind::Sequence, _) => "sequenceDiagram",
        (DiagramKind::State, _) => "stateDiagram-v2",
    };
    let mut stats_label = format!("{} nodes · {} edges", graph.nodes.len(), graph.edges.len());
    if !graph.groups.is_empty() {
        let plural = if graph.groups.len() == 1 { "" } else { "s" };
        stats_label.push_str(&format!(" · {} group{plural}", graph.groups.len()));
    }
    stats_label.push_str(label_suffix);
    let metrics = compute_mermaid_canvas_metrics(graph.width, graph.height, available_width);
    let scroll_hint_id: SharedString = format!("mermaid-scroll-hint-{id_suffix}").into();

    let diagram_body = render_mermaid_canvas(graph, metrics, id_suffix, p, &mono);
    let mono_hint = mono.clone();
    let unterminated_source = (progress == BlockProgress::Unterminated).then(|| {
        render_unterminated_source(&format!("mermaid-{id_suffix}"), trimmed, p, ui, &mono)
    });

    v_flex()
        .id(card_id)
        .role(AccessRole::Group)
        .test_support()
        .aria_label(format!("Mermaid {kind_label} ({stats_label})"))
        .w_full()
        .rounded(px(8.))
        .bg(p.surface)
        .border_1()
        .border_color(p.border)
        .overflow_hidden()
        .child(
            h_flex()
                .h(ui.px(32.))
                .px(px(12.))
                .bg(p.muted)
                .border_b_1()
                .border_color(p.border_subtle)
                .items_center()
                .justify_between()
                .gap(px(8.))
                .child(
                    h_flex()
                        .gap(px(8.))
                        .items_center()
                        .min_w_0()
                        .child(
                            div()
                                .px(px(6.))
                                .py(px(1.))
                                .rounded(px(4.))
                                .bg(p.primary.opacity(0.14))
                                .border_1()
                                .border_color(p.primary.opacity(0.35))
                                .text_size(ui.px(10.5))
                                .font_weight(FontWeight::SEMIBOLD)
                                .font_family(mono.clone())
                                .text_color(p.primary_on_tint)
                                .whitespace_nowrap()
                                .child("Mermaid"),
                        )
                        .child(
                            div()
                                .text_size(ui.px(11.))
                                .font_weight(FontWeight::MEDIUM)
                                .font_family(mono.clone())
                                .text_color(p.muted_foreground)
                                .whitespace_nowrap()
                                .child(kind_label),
                        )
                        .child(
                            div()
                                .text_size(ui.px(11.))
                                .font_weight(FontWeight::MEDIUM)
                                .font_family(mono)
                                .font_features(tabular_mono_features())
                                .text_color(p.tertiary)
                                .whitespace_nowrap()
                                .child(stats_label),
                        ),
                )
                .child(
                    h_flex()
                        .gap(px(6.))
                        .items_center()
                        .flex_shrink_0()
                        .when(metrics.needs_horizontal_scroll, |this| {
                            this.child(
                                div()
                                    .id(scroll_hint_id)
                                    .test_support()
                                    .a11y_static_text("Scroll horizontally to view full diagram")
                                    .px(px(6.))
                                    .py(px(1.))
                                    .rounded(px(4.))
                                    .bg(p.elevated)
                                    .border_1()
                                    .border_color(p.border_subtle)
                                    .text_size(ui.px(10.5))
                                    .font_weight(FontWeight::MEDIUM)
                                    .font_family(mono_hint)
                                    .text_color(p.muted_foreground)
                                    .whitespace_nowrap()
                                    .child("Scroll →"),
                            )
                        })
                        .child(
                            Button::new(copy_id)
                                .ghost()
                                .xsmall()
                                .icon(IconName::Copy)
                                .label("Copy source")
                                .on_click(move |_, _, cx| {
                                    cx.write_to_clipboard(ClipboardItem::new_string(
                                        copy_source.clone(),
                                    ));
                                }),
                        ),
                ),
        )
        .child(diagram_body)
        .children(unterminated_source)
        .into_any_element()
}

fn render_mermaid_fallback_card(
    card_id: SharedString,
    copy_id: SharedString,
    subtitle: SharedString,
    source: &str,
    copy_source: String,
    p: ShalePalette,
    cx: &App,
) -> impl IntoElement + use<> {
    let mono = cx.theme().mono_font_family.clone();
    let ui = UiFontScale::from_app(cx);
    v_flex()
        .id(card_id)
        .role(AccessRole::Group)
        .test_support()
        .aria_label(subtitle.clone())
        .w_full()
        .rounded(px(8.))
        .bg(p.surface)
        .border_1()
        .border_color(p.border)
        .overflow_hidden()
        .child(
            h_flex()
                .h(ui.px(30.))
                .px(px(12.))
                .bg(p.muted)
                .border_b_1()
                .border_color(p.border_subtle)
                .items_center()
                .justify_between()
                .child(
                    h_flex()
                        .gap(px(7.))
                        .items_center()
                        .child(
                            div()
                                .px(px(6.))
                                .py(px(1.))
                                .rounded(px(4.))
                                .bg(p.elevated)
                                .border_1()
                                .border_color(p.border)
                                .text_size(ui.px(10.5))
                                .font_weight(FontWeight::SEMIBOLD)
                                .font_family(mono.clone())
                                .text_color(p.muted_foreground)
                                .child("Mermaid"),
                        )
                        .child(
                            div()
                                .text_size(ui.px(11.))
                                .font_family(mono.clone())
                                .text_color(p.tertiary)
                                .child(subtitle),
                        ),
                )
                .child(
                    Button::new(copy_id)
                        .ghost()
                        .xsmall()
                        .icon(IconName::Copy)
                        .label("Copy source")
                        .on_click(move |_, _, cx| {
                            cx.write_to_clipboard(ClipboardItem::new_string(copy_source.clone()));
                        }),
                ),
        )
        .child(
            div()
                .w_full()
                .px(px(14.))
                .py(px(10.))
                .font_family(mono)
                .text_size(ui.px(12.))
                .line_height(ui.px(18.))
                .text_color(p.muted_foreground)
                .child(source.to_owned()),
        )
}

/// Horizontal scroll viewport for Mermaid diagrams that centers diagrams that fit while
/// left-aligning wider diagrams at `scroll_offset.x = 0` with an always-visible horizontal
/// scrollbar whenever overflow is present.
struct MermaidScrollViewport {
    scroll_id: SharedString,
    surface: Hsla,
    stage: AnyElement,
}

impl IntoElement for MermaidScrollViewport {
    type Element = gpui_kit::ViewElement<Self>;

    fn into_element(self) -> Self::Element {
        gpui_kit::ViewElement::new(self)
    }
}

impl gpui_kit::RenderOnce for MermaidScrollViewport {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let scroll_handle = window
            .use_keyed_state(self.scroll_id.clone(), cx, |_, _| ScrollHandle::default())
            .read(cx)
            .clone();
        let area_id: SharedString = format!("{}-area", self.scroll_id).into();
        let content_id: SharedString = format!("{}-content", self.scroll_id).into();
        let scrollbar_id: SharedString = format!("{}-scrollbar", self.scroll_id).into();

        // Safe horizontal centering:
        // Applying `justify_center()` directly on an `overflow_x_scroll()` container causes
        // Flexbox/Taffy to place oversized children at negative X offsets, cropping both the
        // start and end nodes on initial paint and making the left edge unreachable because
        // GPUI clamps `scroll_offset.x <= 0`.
        //
        // Placing a `flex_none().w_auto().min_w_full()` wrapper inside a start-aligned
        // horizontal scroll area centers diagrams that fit while starting wider diagrams
        // flush at the left padding edge so the entry node is completely visible and
        // horizontal scrolling reaches the end node.
        div()
            .id(self.scroll_id)
            .test_support()
            .relative()
            .w_full()
            .min_w_0()
            .bg(self.surface)
            .overflow_hidden()
            .child(
                div()
                    .id(area_id)
                    .w_full()
                    .min_w_0()
                    .flex()
                    .flex_row()
                    .overflow_x_scroll()
                    .restrict_scroll_to_axis()
                    .track_scroll(&scroll_handle)
                    .child(
                        div()
                            .id(content_id)
                            .flex_none()
                            .w_auto()
                            .min_w_full()
                            .px(px(MERMAID_CANVAS_PAD_X))
                            .pt(px(MERMAID_CANVAS_PAD_TOP))
                            .pb(px(MERMAID_CANVAS_PAD_BOTTOM))
                            .flex()
                            .justify_center()
                            .child(self.stage),
                    ),
            )
            .child(
                div().absolute().inset_0().child(
                    Scrollbar::horizontal(&scroll_handle)
                        .id(scrollbar_id)
                        .mode(ScrollbarMode::Always)
                        .viewport_from_layout(),
                ),
            )
    }
}

fn render_mermaid_canvas(
    graph: Arc<LayoutGraph>,
    metrics: MermaidCanvasMetrics,
    id_suffix: &str,
    p: ShalePalette,
    mono: &SharedString,
) -> impl IntoElement + use<> {
    let scale = metrics.scale;
    let canvas_w = metrics.canvas_w;
    let canvas_h = metrics.canvas_h;

    let graph_for_paint = Arc::clone(&graph);
    let lifelines: Vec<(f32, f32, f32)> = if graph.kind == DiagramKind::Sequence {
        let bottom_y = (graph.height - 14.0).max(40.0);
        graph
            .nodes
            .iter()
            .map(|n| {
                (
                    (n.x + n.w * 0.5) * scale,
                    (n.y + n.h) * scale,
                    bottom_y * scale,
                )
            })
            .collect()
    } else {
        Vec::new()
    };

    let solid_color = p.primary.opacity(0.72);
    let dashed_color = p.muted_foreground.opacity(0.78);
    let lifeline_color = p.border;

    let edge_layer = canvas(
        move |_bounds, _window, _cx| (),
        move |bounds, (), window, _cx| {
            // Paint sequence diagram lifelines underneath messages.
            for &(lx, start_y, end_y) in &lifelines {
                paint_dashed_segment(
                    window,
                    bounds.origin.x + px(lx),
                    bounds.origin.y + px(start_y),
                    bounds.origin.x + px(lx),
                    bounds.origin.y + px(end_y),
                    1.2,
                    lifeline_color,
                );
            }

            // Paint every routed edge polyline + arrowhead.
            for edge in &graph_for_paint.edges {
                if edge.points.len() < 2 {
                    continue;
                }
                let (stroke_w, stroke_color, is_dashed) = match edge.style {
                    EdgeStyle::Thick => (2.2_f32, solid_color, false),
                    EdgeStyle::Solid => (1.5_f32, solid_color, false),
                    EdgeStyle::Open => (1.5_f32, dashed_color, false),
                    EdgeStyle::Dashed | EdgeStyle::Return | EdgeStyle::Async => {
                        (1.4_f32, dashed_color, true)
                    }
                };

                if is_dashed {
                    for seg in edge.points.windows(2) {
                        let a = seg[0];
                        let b = seg[1];
                        paint_dashed_segment(
                            window,
                            bounds.origin.x + px(a.x * scale),
                            bounds.origin.y + px(a.y * scale),
                            bounds.origin.x + px(b.x * scale),
                            bounds.origin.y + px(b.y * scale),
                            stroke_w,
                            stroke_color,
                        );
                    }
                } else {
                    let mut builder = PathBuilder::stroke(px(stroke_w));
                    for (pt_idx, pt) in edge.points.iter().enumerate() {
                        let gp = point(
                            bounds.origin.x + px(pt.x * scale),
                            bounds.origin.y + px(pt.y * scale),
                        );
                        if pt_idx == 0 {
                            builder.move_to(gp);
                        } else {
                            builder.line_to(gp);
                        }
                    }
                    if let Ok(path) = builder.build() {
                        window.paint_path(path, stroke_color);
                    }
                }

                // Directional arrowhead on the terminal segment.
                if edge.style != EdgeStyle::Open
                    && let (Some(prev), Some(tip)) = (
                        edge.points.get(edge.points.len().saturating_sub(2)),
                        edge.points.last(),
                    )
                {
                    paint_arrowhead(
                        window,
                        bounds.origin.x,
                        bounds.origin.y,
                        *prev,
                        *tip,
                        scale,
                        stroke_color,
                    );
                }
            }
        },
    )
    .absolute()
    .inset_0();

    let mut stage = div()
        .relative()
        .w(px(canvas_w))
        .h(px(canvas_h))
        .flex_shrink_0();

    // Paint subgraph / composite-state containers underneath the edges, outermost first.
    for (g_idx, group) in graph.groups.iter().enumerate() {
        stage = stage.child(
            div()
                .id(SharedString::from(format!(
                    "mermaid-group-{id_suffix}-{g_idx}"
                )))
                .test_support()
                .a11y_static_text(group.title.clone())
                .absolute()
                .left(px(group.x * scale))
                .top(px(group.y * scale))
                .w(px(group.w * scale))
                .h(px(group.h * scale))
                .px(px(10. * scale))
                .pt(px(6. * scale))
                .rounded(px(8.))
                .bg(p.muted.opacity(0.45))
                .border_1()
                .border_color(p.border)
                .overflow_hidden()
                .child(
                    div()
                        .w_full()
                        .text_size(px((11.5 * scale).clamp(10.0, 11.5)))
                        .line_height(px(16. * scale))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(p.muted_foreground)
                        .truncate()
                        .child(group.title.clone()),
                ),
        );
    }
    stage = stage.child(edge_layer);

    // Paint positioned LayoutNode cards/pills.
    for (n_idx, node) in graph.nodes.iter().enumerate() {
        let nx = node.x * scale;
        let ny = node.y * scale;
        let nw = (node.w * scale).max(20.0);
        let nh = (node.h * scale).max(20.0);
        let font_sz = (12.0 * scale).clamp(10.5, 12.5);

        let node_el = match node.shape {
            NodeShape::StateStart => div()
                .id(SharedString::from(format!(
                    "mermaid-node-{id_suffix}-{n_idx}"
                )))
                .test_support()
                .a11y_static_text("Start state")
                .absolute()
                .left(px(nx))
                .top(px(ny))
                .w(px(nw))
                .h(px(nh))
                .flex()
                .items_center()
                .justify_center()
                .child(div().w(px(14.)).h(px(14.)).rounded_full().bg(p.primary))
                .into_any_element(),
            NodeShape::StateEnd => div()
                .id(SharedString::from(format!(
                    "mermaid-node-{id_suffix}-{n_idx}"
                )))
                .test_support()
                .a11y_static_text("End state")
                .absolute()
                .left(px(nx))
                .top(px(ny))
                .w(px(nw))
                .h(px(nh))
                .flex()
                .items_center()
                .justify_center()
                .child(
                    div()
                        .w(px(18.))
                        .h(px(18.))
                        .rounded_full()
                        .border_2()
                        .border_color(p.primary)
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(div().w(px(8.)).h(px(8.)).rounded_full().bg(p.primary)),
                )
                .into_any_element(),
            // The bar keeps its laid-out thickness, which is below the minimum card size.
            NodeShape::StateFork => div()
                .id(SharedString::from(format!(
                    "mermaid-node-{id_suffix}-{n_idx}"
                )))
                .test_support()
                .a11y_static_text(node.label.clone())
                .absolute()
                .left(px(nx))
                .top(px(ny))
                .w(px(node.w * scale))
                .h(px(node.h * scale))
                .rounded(px(2.))
                .bg(p.primary)
                .into_any_element(),
            shape => {
                let (radius, bg, border, is_participant, is_decision) = match shape {
                    NodeShape::Stadium | NodeShape::Circle | NodeShape::DoubleCircle => (
                        px(999.),
                        p.primary.opacity(0.12),
                        p.primary.opacity(0.48),
                        false,
                        false,
                    ),
                    NodeShape::Diamond => (
                        px(10.),
                        p.warning_tint(0.12),
                        p.warning.opacity(0.50),
                        false,
                        true,
                    ),
                    NodeShape::Rounded => (px(10.), p.elevated, p.input_border, false, false),
                    NodeShape::Participant => {
                        (px(6.), p.elevated, p.primary.opacity(0.45), true, false)
                    }
                    _ => (px(6.), p.elevated, p.input_border, false, false),
                };

                div()
                    .id(SharedString::from(format!(
                        "mermaid-node-{id_suffix}-{n_idx}"
                    )))
                    .test_support()
                    .a11y_static_text(node.label.clone())
                    .absolute()
                    .left(px(nx))
                    .top(px(ny))
                    .w(px(nw))
                    .h(px(nh))
                    .px(px(8.))
                    .rounded(radius)
                    .bg(bg)
                    .border_1()
                    .border_color(border)
                    .when(is_participant, |this| {
                        this.border_t_2().border_color(p.primary)
                    })
                    .flex()
                    .items_center()
                    .justify_center()
                    .overflow_hidden()
                    .child(
                        div()
                            .w_full()
                            .text_center()
                            .text_size(px(font_sz))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(if is_decision {
                                p.warning_on_tint
                            } else {
                                p.foreground
                            })
                            .truncate()
                            .child(node.label.clone()),
                    )
                    .into_any_element()
            }
        };

        stage = stage.child(node_el);
    }

    // Paint positioned edge label pills above the edge lines.
    for (e_idx, edge) in graph.edges.iter().enumerate() {
        let Some(label) = edge.label.as_deref().filter(|s| !s.is_empty()) else {
            continue;
        };
        let Some(mid) = polyline_midpoint(&edge.points) else {
            continue;
        };
        let est_w = ((label.chars().count() as f32) * 6.4 + 14.0).clamp(28.0, 180.0);
        let pill_h = 18.0_f32;
        let lx = (mid.x * scale - est_w * 0.5).clamp(4.0, (canvas_w - est_w - 4.0).max(4.0));
        let ly = (mid.y * scale - pill_h * 0.5).clamp(4.0, (canvas_h - pill_h - 4.0).max(4.0));

        stage = stage.child(
            div()
                .id(SharedString::from(format!(
                    "mermaid-edge-lbl-{id_suffix}-{e_idx}"
                )))
                .absolute()
                .left(px(lx))
                .top(px(ly))
                .h(px(pill_h))
                .max_w(px(180.))
                .px(px(5.))
                .rounded(px(4.))
                .bg(p.background)
                .border_1()
                .border_color(p.border)
                .flex()
                .items_center()
                .justify_center()
                .text_size(px(10.5))
                .font_weight(FontWeight::MEDIUM)
                .font_family(mono.clone())
                .text_color(p.muted_foreground)
                .truncate()
                .child(label.to_owned()),
        );
    }

    MermaidScrollViewport {
        scroll_id: SharedString::from(format!("mermaid-scroll-{id_suffix}")),
        surface: p.surface,
        stage: stage.into_any_element(),
    }
}

fn polyline_midpoint(points: &[LayoutPoint]) -> Option<LayoutPoint> {
    if points.len() < 2 {
        return points.first().copied();
    }
    let mid_seg = (points.len() - 1) / 2;
    let a = points.get(mid_seg)?;
    let b = points.get(mid_seg + 1)?;
    Some(LayoutPoint::new((a.x + b.x) * 0.5, (a.y + b.y) * 0.5))
}

fn paint_dashed_segment(
    window: &mut gpui_kit::Window,
    x0: gpui_kit::Pixels,
    y0: gpui_kit::Pixels,
    x1: gpui_kit::Pixels,
    y1: gpui_kit::Pixels,
    stroke_w: f32,
    color: Hsla,
) {
    let dx = f32::from(x1) - f32::from(x0);
    let dy = f32::from(y1) - f32::from(y0);
    let dist = dx.hypot(dy);
    if dist < 1.0 {
        return;
    }
    let dash = 5.0_f32;
    let gap = 3.5_f32;
    let step = dash + gap;
    let ux = dx / dist;
    let uy = dy / dist;

    let mut pos = 0.0_f32;
    while pos < dist {
        let seg_end = (pos + dash).min(dist);
        let mut builder = PathBuilder::stroke(px(stroke_w));
        builder.move_to(point(
            px(f32::from(x0) + ux * pos),
            px(f32::from(y0) + uy * pos),
        ));
        builder.line_to(point(
            px(f32::from(x0) + ux * seg_end),
            px(f32::from(y0) + uy * seg_end),
        ));
        if let Ok(path) = builder.build() {
            window.paint_path(path, color);
        }
        pos += step;
    }
}

fn paint_arrowhead(
    window: &mut gpui_kit::Window,
    origin_x: gpui_kit::Pixels,
    origin_y: gpui_kit::Pixels,
    prev: LayoutPoint,
    tip: LayoutPoint,
    scale: f32,
    color: Hsla,
) {
    let dx = (tip.x - prev.x) * scale;
    let dy = (tip.y - prev.y) * scale;
    let dist = dx.hypot(dy);
    if dist < 1.0 {
        return;
    }
    let ux = dx / dist;
    let uy = dy / dist;
    let head_len = (7.5 * scale).clamp(5.5, 8.5);
    let head_half_w = (4.2 * scale).clamp(3.0, 5.0);

    let tx = f32::from(origin_x) + tip.x * scale;
    let ty = f32::from(origin_y) + tip.y * scale;
    let bx = tx - ux * head_len;
    let by = ty - uy * head_len;
    let px_perp = -uy * head_half_w;
    let py_perp = ux * head_half_w;

    let mut builder = PathBuilder::fill();
    builder.move_to(point(px(tx), px(ty)));
    builder.line_to(point(px(bx + px_perp), px(by + py_perp)));
    builder.line_to(point(px(bx - px_perp), px(by - py_perp)));
    builder.close();
    if let Ok(path) = builder.build() {
        window.paint_path(path, color);
    }
}

#[cfg(test)]
mod nested_content_tests;

#[cfg(test)]
mod tests {
    use super::nested_content_tests::message_parts;
    use super::*;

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
    fn block_progress_only_streams_while_the_message_does() {
        assert_eq!(BlockProgress::new(true, true).label_suffix(), "");
        assert_eq!(BlockProgress::new(true, false).label_suffix(), "");
        assert_eq!(
            BlockProgress::new(false, true).label_suffix(),
            " · streaming"
        );
        assert_eq!(
            BlockProgress::new(false, false).label_suffix(),
            " · unterminated"
        );
    }

    #[test]
    fn partial_formula_check_separates_cut_off_math_from_prose() {
        for formula in [
            r"\frac{1}{x",
            "E = mc^2",
            "a_1 + a_2\n+ a_3",
            r"\text{total cost} = \$5",
            r"\begin{aligned} x &= 1 \\",
            r"x \in \{a, b",
            r"y = \text{number of",
        ] {
            assert!(looks_like_partial_formula(formula), "{formula:?}");
        }
        for prose in [
            "",
            "$ is a lot",
            "is a lot of money",
            "x = 1\n\nThe next paragraph is prose.",
            "a = $5 and more",
            "E = mc^2\nHere m is the mass and c is the speed of light in a vacuum.",
            "= process ID of the current shell",
            r"\frac{1}{x and the rest is prose",
            "x = 1 это формула",
        ] {
            assert!(!looks_like_partial_formula(prose), "{prose:?}");
        }
    }

    #[test]
    fn quoted_display_math_stays_in_one_blockquote_without_stray_markers() {
        let content = "> **Theorem.**\n> $$\n> a^2 + b^2 = c^2\n> $$";
        let blocks = split_rich_blocks(content);
        assert!(
            matches!(
                blocks.as_slice(),
                [RichBlock::Markdown(mb)] if mb.kind == MarkdownBlockKind::Blockquote
            ),
            "expected a single blockquote, got {blocks:?}"
        );

        let (_, has_inline_math, rendered) =
            analyze_rich_blocks(content, &blocks, render_inline_math_block);
        assert!(has_inline_math);
        assert_eq!(
            rendered[0].as_ref().map(SharedString::as_ref),
            Some("> **Theorem.**\n> a² + b² = c²")
        );
    }

    fn markdown_after_first_card(content: &str) -> String {
        let mut parts = message_parts(content, false).into_iter();
        parts
            .by_ref()
            .find(|part| matches!(part, RichPart::Card(..)))
            .expect("no card");
        match parts.next() {
            Some(RichPart::Markdown(text)) => text,
            other => panic!("expected Markdown after the card, got {other:?}"),
        }
    }

    #[test]
    fn markdown_after_nested_card_is_dedented_out_of_its_list() {
        let cases = [
            (
                "- a\n    - b\n      $$x$$\n      more\n    - c\n        - e\n- d\n",
                "more\n- c\n    - e\n\n- d\n",
            ),
            // Text directly below a formula continues it, however far it is indented.
            ("- a\n    $$x$$\n          more\n", "more\n"),
            // Code inside the item stays code, and so does code after the list.
            ("- a\n    $$x$$\n\n      code\n", "    code\n"),
            (
                "- a\n    $$x$$\n\nDone.\n\n    code\n",
                "Done.\n\n    code\n",
            ),
            // Not nested at all: unchanged.
            ("$$x$$\n    code\n", "    code\n"),
            // The item stays open after a paragraph line with too little indentation.
            ("- a\n    $$x$$\nlazy\n\n    more\n", "lazy\n\nmore\n"),
            ("- a\n\t$$x$$\n\n\tmore\n", "more\n"),
            // Math and diagrams indented up to three spaces are in the list, too.
            ("- a\n  $$x$$\n    - b\n", "  - b\n"),
            (
                "- a\n  ```mermaid\n  flowchart TD\n  ```\n    - b\n",
                "  - b\n",
            ),
        ];
        for (content, expected) in cases {
            assert_eq!(markdown_after_first_card(content), expected, "{content:?}");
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

    #[test]
    fn bounded_gen_cache_promotes_hot_entries_and_enforces_cap() {
        let mut cache: BoundedGenCache<Box<str>, usize> = BoundedGenCache::new(4);
        assert_eq!(cache.max_entries(), 8);

        for i in 0..4 {
            cache.insert(format!("k{i}").into_boxed_str(), i);
        }
        assert_eq!(cache.len(), 4);

        // Insert 4 more to rotate k0..k3 into `previous`.
        for i in 4..8 {
            cache.insert(format!("k{i}").into_boxed_str(), i);
        }
        assert_eq!(cache.len(), 8);

        // Touch `k0` while in `previous` so it promotes to `current`.
        assert_eq!(cache.get_cloned("k0"), Some(0));

        // Insert many unique keys and verify strict entry bound is never exceeded.
        for i in 8..200 {
            cache.insert(format!("k{i}").into_boxed_str(), i);
            assert!(
                cache.len() <= cache.max_entries(),
                "cache length {} exceeded bound {}",
                cache.len(),
                cache.max_entries()
            );
        }
        assert!(cache.len() <= cache.max_entries());
    }

    #[test]
    fn bounded_gen_cache_enforces_weight_budget_across_rotations_and_promotions() {
        let mut cache: BoundedGenCache<Box<str>, usize> = BoundedGenCache::with_weight_cap(16, 100);
        assert_eq!(cache.max_weight(), 200);

        // Two entries of weight 40 fit in `current` (weight 80 <= 100).
        cache.insert_weighted("a".into(), 1, 40);
        cache.insert_weighted("b".into(), 2, 40);
        assert_eq!(cache.retained_weight(), 80);

        // Third entry of weight 40 rotates `a,b` into `previous` and places `c` in `current`.
        cache.insert_weighted("c".into(), 3, 40);
        assert_eq!(cache.retained_weight(), 120);
        assert!(cache.retained_weight() <= cache.max_weight());

        // Promoting `a` from `previous` (40) into `current` (40) fits within 100 without rotating.
        assert_eq!(cache.get_cloned("a"), Some(1));
        assert_eq!(cache.retained_weight(), 120);

        // Entry exceeding `gen_weight_cap` is not admitted.
        cache.insert_weighted("huge".into(), 99, 101);
        assert_eq!(cache.get_cloned("huge"), None);
        assert_eq!(cache.retained_weight(), 120);

        // Cycling many weighted entries strictly enforces both generation and total weight caps.
        for i in 0..200 {
            let weight = 10 + (i % 70);
            cache.insert_weighted(format!("w{i}").into_boxed_str(), i, weight);
            assert!(
                cache.retained_weight() <= cache.max_weight(),
                "retained weight {} exceeded max {}",
                cache.retained_weight(),
                cache.max_weight()
            );
            assert!(cache.len() <= cache.max_entries());
        }

        cache.clear();
        assert_eq!(cache.len(), 0);
        assert_eq!(cache.retained_weight(), 0);
    }

    #[test]
    fn math_parse_cache_hits_and_enforces_eviction_bound() {
        let mut cache = MathParseCache::with_gen_cap(4);
        let expr = r"\frac{-b \pm \sqrt{b^2 - 4ac}}{2a}";
        let mut parse_calls = 0usize;

        let first = cache.get_or_parse_with(expr, |src| {
            parse_calls += 1;
            parse_latex_detailed(src)
        });
        let second = cache.get_or_parse_with(expr, |src| {
            parse_calls += 1;
            parse_latex_detailed(src)
        });

        assert_eq!(parse_calls, 1, "repeated render must hit math parse cache");
        assert!(Arc::ptr_eq(&first.parsed, &second.parsed));
        assert_eq!(first.unicode_label.as_ptr(), second.unicode_label.as_ptr());
        assert_eq!(cache.inner.len(), 1);

        // Thread-local helper also returns identical Arc allocation on repeated calls.
        let tl_first = cached_parse_latex_detailed(expr);
        let tl_second = cached_parse_latex_detailed(expr);
        assert!(Arc::ptr_eq(&tl_first.parsed, &tl_second.parsed));

        // Many unique expressions remain strictly bounded.
        for i in 0..64 {
            let unique = format!(r"x_{{{i}}} + \frac{{{i}}}{{2}}");
            let _ = cache.get_or_parse_with(&unique, parse_latex_detailed);
            assert!(cache.inner.len() <= cache.inner.max_entries());
        }
        assert!(cache.inner.len() <= cache.inner.max_entries());
    }

    #[test]
    fn mermaid_layout_cache_hits_valid_and_invalid_and_enforces_bound() {
        let mut cache = MermaidLayoutCache::with_gen_cap(4);
        let diagram = "flowchart TD\n    A[Start] --> B[End]";
        let mut layout_calls = 0usize;

        let first = cache.get_or_layout_with(diagram, |src| {
            layout_calls += 1;
            parse_and_layout_mermaid(src)
        });
        let second = cache.get_or_layout_with(diagram, |src| {
            layout_calls += 1;
            parse_and_layout_mermaid(src)
        });

        assert_eq!(
            layout_calls, 1,
            "repeated render must hit mermaid layout cache"
        );
        let g1 = first.expect("valid diagram should lay out");
        let g2 = second.expect("cached diagram should return Some");
        assert!(Arc::ptr_eq(&g1, &g2));

        // Malformed syntax is also memoized as `None` so it does not re-parse every frame.
        let bad = "not a valid diagram header";
        let mut bad_calls = 0usize;
        let b1 = cache.get_or_layout_with(bad, |src| {
            bad_calls += 1;
            parse_and_layout_mermaid(src)
        });
        let b2 = cache.get_or_layout_with(bad, |src| {
            bad_calls += 1;
            parse_and_layout_mermaid(src)
        });
        assert!(b1.is_none());
        assert!(b2.is_none());
        assert_eq!(bad_calls, 1, "malformed mermaid should not re-parse");

        // Thread-local helper returns identical Arc on repeated calls.
        let tl1 = cached_parse_and_layout_mermaid(diagram).expect("valid mermaid");
        let tl2 = cached_parse_and_layout_mermaid(diagram).expect("cached mermaid");
        assert!(Arc::ptr_eq(&tl1, &tl2));

        // Many unique diagrams stay strictly within the cap.
        for i in 0..48 {
            let unique = format!("flowchart LR\n    N{i}[Node {i}] --> M{i}[Out {i}]");
            let _ = cache.get_or_layout_with(&unique, parse_and_layout_mermaid);
            assert!(cache.inner.len() <= cache.inner.max_entries());
        }
        assert!(cache.inner.len() <= cache.inner.max_entries());
    }

    #[test]
    fn inline_math_cache_and_single_pass_block_analysis() {
        let mut cache = InlineMathCache::with_gen_cap(4);
        let content = concat!(
            "Plain prose paragraph without math.\n\n",
            "Inline formula $x^2 + y^2 = z^2$ here.\n\n",
            "```rust\nlet cost = \"$x$\";\n```\n\n",
            "Currency only: $50 and $100.\n"
        );
        let blocks = split_rich_blocks(content);

        // Verify `analyze_rich_blocks` inspects each non-code-fence Markdown block ONCE.
        let mut per_block_calls = 0usize;
        let mut cache_misses = 0usize;
        let (has_rich_card, has_inline_math, rendered) =
            analyze_rich_blocks(content, &blocks, |raw| {
                per_block_calls += 1;
                cache.get_or_render_with(raw, |s| {
                    cache_misses += 1;
                    render_inline_math_block(s)
                })
            });

        assert!(!has_rich_card);
        assert!(has_inline_math);
        // 3 non-code-fence blocks (plain, inline math, currency); code fence is skipped.
        assert_eq!(per_block_calls, 3);
        // Plain prose has no `$`, `\[`, or `\(` and bypasses the cache; only the 2 `$`-bearing blocks miss.
        assert_eq!(cache_misses, 2);
        assert_eq!(cache.inner.len(), 2);
        assert!(rendered.iter().flatten().count() == 1);

        // Second render pass hits cache for every block (zero misses).
        let (has_rich_2, has_inline_2, rendered_2) = analyze_rich_blocks(content, &blocks, |raw| {
            cache.get_or_render_with(raw, |s| {
                cache_misses += 1;
                render_inline_math_block(s)
            })
        });
        assert!(!has_rich_2);
        assert!(has_inline_2);
        assert_eq!(cache_misses, 2, "second render must hit inline math cache");
        let first_str = rendered.iter().flatten().next().expect("rendered math");
        let second_str = rendered_2.iter().flatten().next().expect("cached math");
        assert_eq!(first_str.as_ptr(), second_str.as_ptr());

        // Eviction bound holds under many unique inline math blocks.
        for i in 0..48 {
            let unique = format!("Value $\\alpha_{{{i}}}$ computed");
            let _ = cache.get_or_render_with(&unique, render_inline_math_block);
            assert!(cache.inner.len() <= cache.inner.max_entries());
        }
        assert!(cache.inner.len() <= cache.inner.max_entries());
    }

    #[test]
    fn inline_math_block_renders_paren_delimiters_and_keeps_escaped_brackets() {
        let render = |raw: &str| {
            InlineMathCache::with_gen_cap(4).get_or_render_with(raw, render_inline_math_block)
        };
        assert_eq!(
            render(r"The area is \(\pi r^2\).").as_deref(),
            Some("The area is πr².")
        );
        // `None` leaves the block to the Markdown parser, which shows `[1]`.
        assert_eq!(render(r"See \[1\] for details."), None);
    }

    #[test]
    fn mermaid_canvas_metrics_fit_narrow_and_medium_diagrams_without_scroll() {
        // Narrow diagram fits natively at 1.0 scale.
        let narrow = compute_mermaid_canvas_metrics(380.0, 140.0, Some(626.0));
        assert!((narrow.scale - 1.0).abs() < 1e-4);
        assert!((narrow.canvas_w - 380.0).abs() < 1e-3);
        assert!(!narrow.needs_horizontal_scroll);

        // Medium diagram (680px) inside a 900x600 chat card (626px inner -> 602px target)
        // scales smoothly above MERMAID_MIN_READABLE_SCALE (602/680 = 0.885) and fits cleanly.
        let medium = compute_mermaid_canvas_metrics(680.0, 160.0, Some(626.0));
        assert!(medium.scale >= MERMAID_MIN_READABLE_SCALE);
        assert!(medium.scale < 1.0);
        assert!((medium.canvas_w - 602.0).abs() < 0.5);
        assert!(!medium.needs_horizontal_scroll);
    }

    #[test]
    fn mermaid_canvas_metrics_clamp_wide_diagrams_to_readable_scale_and_enable_scroll() {
        let demo_lr = concat!(
            "flowchart LR\n",
            "    Prompt([User Prompt]) --> Hybrid{Hybrid Search}\n",
            "    Hybrid -->|BM25| FTS[SQLite FTS5]\n",
            "    Hybrid -->|Cosine| Vec[Chunk Vectors]\n",
            "    FTS --> RRF[RRF Ranker]\n",
            "    Vec --> RRF\n",
            "    RRF --> Cite([Cited Context])"
        );
        let graph = parse_and_layout_mermaid(demo_lr).expect("demo LR flowchart lays out");
        assert!(
            graph.width > 800.0,
            "expected wide LR flowchart, got width {}",
            graph.width
        );

        // At 900x600 with sidebar open (626px card inner width -> 602px target), the diagram
        // stays at MERMAID_MIN_READABLE_SCALE and enables horizontal scrolling instead of
        // shrinking to illegible text.
        let narrow_w =
            crate::views::thread::estimate_thread_card_inner_width(900.0, false, false, 0.0);
        let narrow_metrics =
            compute_mermaid_canvas_metrics(graph.width, graph.height, Some(narrow_w));
        assert!((narrow_metrics.scale - MERMAID_MIN_READABLE_SCALE).abs() < 1e-4);
        assert!(narrow_metrics.needs_horizontal_scroll);
        assert!(narrow_metrics.canvas_w > narrow_w - MERMAID_CANVAS_PAD_X * 2.0);

        // At 1440x900 (758px card inner width -> 734px target), the demo diagram fits cleanly
        // without horizontal scrolling.
        let wide_w =
            crate::views::thread::estimate_thread_card_inner_width(1440.0, false, true, 0.0);
        let wide_metrics = compute_mermaid_canvas_metrics(graph.width, graph.height, Some(wide_w));
        assert!(wide_metrics.scale >= MERMAID_MIN_READABLE_SCALE);
        assert!(!wide_metrics.needs_horizontal_scroll);
        assert!(wide_metrics.canvas_w <= wide_w - MERMAID_CANVAS_PAD_X * 2.0 + 0.5);

        // Extra-wide diagrams clamp cleanly to MERMAID_MIN_READABLE_SCALE even on wide windows.
        let extra_wide = compute_mermaid_canvas_metrics(1800.0, 180.0, Some(wide_w));
        assert!((extra_wide.scale - MERMAID_MIN_READABLE_SCALE).abs() < 1e-4);
        assert!(extra_wide.needs_horizontal_scroll);
    }

    #[test]
    fn estimate_thread_card_inner_width_accounts_for_side_panes_and_max_column() {
        let w_900_open =
            crate::views::thread::estimate_thread_card_inner_width(900.0, false, false, 0.0);
        let w_900_collapsed =
            crate::views::thread::estimate_thread_card_inner_width(900.0, true, false, 0.0);
        let w_1440 =
            crate::views::thread::estimate_thread_card_inner_width(1440.0, false, true, 0.0);
        let w_with_artifact =
            crate::views::thread::estimate_thread_card_inner_width(1440.0, false, false, 460.0);

        assert!((w_900_open - 626.0).abs() < 1.0, "got {w_900_open}");
        assert!(w_900_collapsed > w_900_open);
        assert!((w_1440 - 758.0).abs() < 1.0, "got {w_1440}");
        assert!(w_with_artifact < w_1440);
    }
}
