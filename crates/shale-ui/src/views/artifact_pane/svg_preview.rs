//! Native, sanitized SVG artifact preview rasterization via GPUI's `SvgRenderer`.
//!
//! GPUI's built-in `SvgRenderer` uses `usvg::Options::default()`, whose default
//! image href resolver can read local files referenced by `<image href="...">`.
//! Every SVG artifact therefore passes through [`sanitize_svg_for_preview`] first:
//! it parses strictly with `roxmltree` (DTDs disabled, node/depth/use bounds
//! enforced), enforces explicit element and attribute allowlists for static vector
//! SVG content (excluding scripts, event handlers, foreign namespaces, `<image>`,
//! `<filter>`/`<fe*>`, animations, links, external references, and unknown future
//! elements/attributes), strips processing instructions, comments, and unsafe CSS
//! `url(...)`/`@import`/`filter` rules, validates cycles, nesting depth, and
//! expanded render weight across all `href` and `url(#id)` references (including
//! `<use>`, `<pattern>`, `<mask>`, `<clipPath>`, `<marker>`, presentation
//! attributes, inline `style`, and `<style>` rules), validates dimensions, and
//! re-serializes canonical XML before handing bytes to `SvgRenderer` on a
//! background thread.

use std::collections::hash_map::DefaultHasher;
use std::collections::{HashMap, HashSet, VecDeque};
use std::hash::{Hash, Hasher};
use std::sync::Arc;

use gpui_kit::{DevicePixels, RenderImage, SvgRenderer, SvgSize, size};
use roxmltree::{Document, Node, NodeId, NodeType, ParsingOptions};
use shale_core::MessageId;

/// Maximum raw SVG artifact size accepted for native preview (1 MiB).
pub(crate) const MAX_SVG_PREVIEW_BYTES: usize = 1024 * 1024;

/// Maximum XML nodes permitted by `roxmltree` when parsing an untrusted SVG.
const MAX_SVG_NODES: u32 = 10_000;

/// Maximum element nesting depth allowed during validation and serialization.
const MAX_SVG_DEPTH: usize = 64;

/// Maximum `<use>` elements allowed in a single SVG preview.
const MAX_SVG_USE_ELEMENTS: usize = 64;

/// Maximum expanded element count after resolving `<use>` subtrees
/// (defends against SVG billion-laughs and subtree-amplification bombs).
const MAX_SVG_EXPANDED_NODES: usize = 10_000;

/// Maximum numeric `width`, `height`, or `viewBox` side length accepted.
const MAX_SVG_DIMENSION: f32 = 16_384.0;

/// Maximum effective compounded `font-size` in CSS pixels accepted across DOM,
/// CSS `<style>`, inline `style`, and `<use>` inheritance chains.
const MAX_SVG_FONT_SIZE: f64 = 100_000.0;

/// Maximum width of the rasterized preview texture in device pixels.
const MAX_SVG_RASTER_WIDTH: f32 = 960.0;

/// Maximum height of the rasterized preview texture in device pixels.
const MAX_SVG_RASTER_HEIGHT: f32 = 640.0;

/// Maximum length of an internal `#fragment` identifier.
const MAX_FRAGMENT_ID_LEN: usize = 128;

/// Maximum decoded SVG preview images held in memory at once.
const MAX_CACHED_SVG_PREVIEWS: usize = 16;

const SVG_NS: &str = "http://www.w3.org/2000/svg";
const XLINK_NS: &str = "http://www.w3.org/1999/xlink";
const XML_NS: &str = "http://www.w3.org/XML/1998/namespace";

/// Reason an SVG artifact fell back to the structured text summary card.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SvgFallbackReason {
    TooLarge,
    OversizedDimensions,
    UnsafeStructure,
    Malformed,
}

impl SvgFallbackReason {
    pub(super) fn note(self) -> &'static str {
        match self {
            Self::TooLarge => "SVG exceeds the 1 MiB preview limit. Showing summary.",
            Self::OversizedDimensions => {
                "SVG dimensions are invalid or exceed the preview limit. Showing summary."
            }
            Self::UnsafeStructure => "SVG structure exceeds safe preview limits. Showing summary.",
            Self::Malformed => "SVG could not be rendered safely. Showing summary.",
        }
    }
}

/// Sanitized canonical SVG markup ready for `SvgRenderer::parse_svg`.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct SanitizedSvg {
    pub(crate) xml: String,
    pub(crate) intrinsic_size: Option<(f32, f32)>,
}

/// Cache key identifying a specific SVG artifact revision and content snapshot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SvgPreviewKey {
    message_id: MessageId,
    version: usize,
    block_index: usize,
    byte_len: usize,
    content_hash: u64,
}

impl SvgPreviewKey {
    pub(crate) fn new(
        message_id: MessageId,
        version: usize,
        block_index: usize,
        content: &str,
    ) -> Self {
        let mut hasher = DefaultHasher::new();
        content.hash(&mut hasher);
        Self {
            message_id,
            version,
            block_index,
            byte_len: content.len(),
            content_hash: hasher.finish(),
        }
    }
}

/// Lifecycle state of an SVG preview rasterization.
#[derive(Clone)]
pub(crate) enum SvgPreviewState {
    Loading,
    Ready(Arc<RenderImage>),
    Failed(SvgFallbackReason),
}

/// Bounded LRU cache of rasterized SVG artifact previews.
#[derive(Default)]
pub(crate) struct SvgPreviewCache {
    entries: VecDeque<(SvgPreviewKey, SvgPreviewState)>,
}

impl SvgPreviewCache {
    pub(crate) fn get(&mut self, key: SvgPreviewKey) -> Option<SvgPreviewState> {
        let pos = self.entries.iter().position(|(k, _)| *k == key)?;
        let entry = self.entries.remove(pos)?;
        let state = entry.1.clone();
        self.entries.push_back(entry);
        Some(state)
    }

    /// Inserts `state`, returning any overwritten or evicted GPU image so the caller can drop it.
    pub(crate) fn insert(
        &mut self,
        key: SvgPreviewKey,
        state: SvgPreviewState,
    ) -> Option<Arc<RenderImage>> {
        let replaced = self
            .entries
            .iter()
            .position(|(k, _)| *k == key)
            .and_then(|pos| self.entries.remove(pos))
            .and_then(|(_, old_state)| match old_state {
                SvgPreviewState::Ready(image) => Some(image),
                _ => None,
            });
        self.entries.push_back((key, state));
        if self.entries.len() <= MAX_CACHED_SVG_PREVIEWS {
            return replaced;
        }
        match self.entries.pop_front() {
            Some((_, SvgPreviewState::Ready(image))) => Some(image),
            _ => replaced,
        }
    }
}

/// Sanitizes untrusted SVG text and computes bounded raster dimensions.
///
/// Rejects inputs larger than [`MAX_SVG_PREVIEW_BYTES`], malformed XML, DTDs/entities,
/// non-`<svg>` roots, invalid or oversized dimensions, excessive nesting/node counts,
/// and `href`/`url(#id)` cycles or expansion bombs. Enforces explicit element and
/// attribute allowlists preserving only safe static vector geometry.
pub(crate) fn sanitize_svg_for_preview(raw: &str) -> Result<SanitizedSvg, SvgFallbackReason> {
    if raw.len() > MAX_SVG_PREVIEW_BYTES {
        return Err(SvgFallbackReason::TooLarge);
    }
    let trimmed = raw.trim_start_matches('\u{feff}').trim();
    if trimmed.is_empty() {
        return Err(SvgFallbackReason::Malformed);
    }

    let options = ParsingOptions {
        allow_dtd: false,
        nodes_limit: MAX_SVG_NODES,
        entity_resolver: None,
    };
    let doc =
        Document::parse_with_options(trimmed, options).map_err(|_| SvgFallbackReason::Malformed)?;
    let root = doc.root_element();
    if root.tag_name().name() != "svg" || !is_allowed_svg_namespace(root.tag_name().namespace()) {
        return Err(SvgFallbackReason::Malformed);
    }

    let id_map = collect_id_nodes(root)?;
    let (intrinsic_size, validated_css) = validate_svg_references(root, &id_map)?;

    let max_output_bytes = MAX_SVG_PREVIEW_BYTES.saturating_mul(2);
    let mut xml = String::with_capacity(trimmed.len().min(64 * 1024) + 64);
    serialize_node(
        root,
        0,
        true,
        &id_map,
        &validated_css,
        max_output_bytes,
        &mut xml,
    )?;
    Ok(SanitizedSvg {
        xml,
        intrinsic_size,
    })
}

/// Computes bounded device-pixel dimensions preserving aspect ratio so small icons
/// render crisply and large SVGs stay within [`MAX_SVG_RASTER_WIDTH`] ×
/// [`MAX_SVG_RASTER_HEIGHT`].
#[must_use]
pub(crate) fn compute_svg_raster_size(width: f32, height: f32) -> (i32, i32) {
    let safe_w = width.max(0.01);
    let safe_h = height.max(0.01);
    let scale = (MAX_SVG_RASTER_WIDTH / safe_w).min(MAX_SVG_RASTER_HEIGHT / safe_h);
    let target_w = (safe_w * scale).round().clamp(1.0, MAX_SVG_RASTER_WIDTH) as i32;
    let target_h = (safe_h * scale).round().clamp(1.0, MAX_SVG_RASTER_HEIGHT) as i32;
    (target_w, target_h)
}

/// Sanitizes and rasterizes an untrusted SVG artifact using GPUI's `SvgRenderer`.
pub(crate) fn rasterize_svg_preview(raw: &str, renderer: &SvgRenderer) -> SvgPreviewState {
    let sanitized = match sanitize_svg_for_preview(raw) {
        Ok(sanitized) => sanitized,
        Err(reason) => return SvgPreviewState::Failed(reason),
    };
    let parsed = match renderer.parse_svg(sanitized.xml.as_bytes()) {
        Ok(parsed) => parsed,
        Err(_) => return SvgPreviewState::Failed(SvgFallbackReason::Malformed),
    };
    let target = match sanitized.intrinsic_size {
        Some((w, h)) => {
            let (tw, th) = compute_svg_raster_size(w, h);
            SvgSize::ExactSize(size(DevicePixels(tw), DevicePixels(th)))
        }
        None => SvgSize::Size(size(
            DevicePixels(MAX_SVG_RASTER_HEIGHT as i32),
            DevicePixels(MAX_SVG_RASTER_HEIGHT as i32),
        )),
    };
    match renderer.render_parsed(&parsed, target) {
        Ok(image) => SvgPreviewState::Ready(image),
        Err(_) => SvgPreviewState::Failed(SvgFallbackReason::Malformed),
    }
}

fn is_allowed_svg_namespace(ns: Option<&str>) -> bool {
    matches!(ns, None | Some(SVG_NS))
}

/// Returns the value of an unprefixed (no-namespace) attribute on `node`.
///
/// Never call `roxmltree::Node::attribute(&str)` directly, because it matches
/// attributes in *any* XML namespace by local name and returns the first match,
/// allowing foreign-namespace decoys (e.g. `x:class`, `x:width`, `x:points`,
/// `x:type`) stripped by `serialize_node` to shadow real unprefixed attributes.
fn unprefixed_attr<'a>(node: Node<'a, 'a>, local_name: &str) -> Option<&'a str> {
    node.attributes()
        .find(|attr| attr.namespace().is_none() && attr.name() == local_name)
        .map(|attr| attr.value())
}

/// Returns the exact non-`style` unprefixed XML attribute value that
/// `serialize_node` will emit verbatim, or `None` if absent, disallowed, or
/// dropped by [`is_safe_non_style_attr`].
fn validated_unprefixed_attr<'a>(node: Node<'a, 'a>, local_name: &str) -> Option<&'a str> {
    let val = unprefixed_attr(node, local_name)?;
    if !is_allowed_attribute(node.tag_name().name(), local_name, val) {
        return None;
    }
    if attribute_needs_css_check(local_name, val) && !is_safe_non_style_attr(val) {
        return None;
    }
    Some(val)
}

/// Matches the exact 5 ASCII whitespace bytes skipped by `simplecss::Stream::skip_spaces`.
fn is_css_ascii_whitespace_byte(b: u8) -> bool {
    matches!(b, b' ' | b'\t' | b'\n' | b'\r' | b'\x0C')
}

/// Trims leading and trailing ASCII CSS whitespace (`' ' | '\t' | '\n' | '\r' | '\x0C'`),
/// matching `simplecss` rather than Unicode `str::trim()`.
fn trim_css_ascii(s: &str) -> &str {
    let bytes = s.as_bytes();
    let mut start = 0usize;
    while start < bytes.len() && is_css_ascii_whitespace_byte(bytes[start]) {
        start += 1;
    }
    let mut end = bytes.len();
    while end > start && is_css_ascii_whitespace_byte(bytes[end - 1]) {
        end -= 1;
    }
    &s[start..end]
}

/// Maximum recursion depth for nested CSS at-rules (`@media`, `@supports`, etc.).
const MAX_CSS_NESTING_DEPTH: usize = 8;

/// Maximum CSS rule blocks parsed across all `<style>` elements in one SVG.
const MAX_CSS_BLOCKS: usize = 4_096;

/// Maximum total CSS selectors parsed across all `<style>` elements in one SVG.
const MAX_CSS_SELECTORS: usize = 8_192;

/// Maximum total CSS declarations parsed across all `<style>` elements in one SVG.
const MAX_CSS_DECLARATIONS: usize = 8_192;

/// Maximum total CSS declarations parsed across all inline `style="..."` attributes in one SVG.
const MAX_INLINE_STYLE_DECLARATIONS: usize = 16_384;

/// Maximum total `(selector, effect)` entries expanded across all `<style>` elements.
const MAX_CSS_RULE_ENTRIES: usize = 4_096;

/// Maximum distinct inherited `url(#id)` targets tracked per property on one element.
const MAX_INHERITED_TARGETS_PER_PROP: usize = 32;

/// Maximum total CSS rule matches scanned across the entire SVG tree.
const MAX_TOTAL_CSS_MATCHES: usize = 50_000;

/// Maximum nested `<marker>` depth allowed (e.g. shape -> `<marker>` -> shape -> `<marker>`).
const MAX_MARKER_NESTING_DEPTH: usize = 2;

/// Explicit allowlist of static vector SVG elements safe for native preview.
///
/// Matches canonical XML/SVG case; excludes scripts, event handlers, foreign
/// objects, media, `<image>`, `<filter>`/`<fe*>`, SMIL animations, links, legacy
/// SVG fonts, and any unknown/future elements.
fn is_allowed_element(local_name: &str) -> bool {
    matches!(
        local_name,
        "svg"
            | "g"
            | "defs"
            | "symbol"
            | "use"
            | "title"
            | "desc"
            | "style"
            | "path"
            | "rect"
            | "circle"
            | "ellipse"
            | "line"
            | "polyline"
            | "polygon"
            | "text"
            | "tspan"
            | "textPath"
            | "linearGradient"
            | "radialGradient"
            | "stop"
            | "pattern"
            | "clipPath"
            | "mask"
            | "marker"
    )
}

fn is_css_style_element(node: Node<'_, '_>) -> bool {
    unprefixed_attr(node, "type")
        .is_none_or(|ty| trim_css_ascii(ty).eq_ignore_ascii_case("text/css"))
}

/// Returns `true` if `node` is an allowed SVG element that survives sanitization.
///
/// Drops `<style>` elements whose `type` attribute is present and not `text/css`
/// so non-CSS style payloads are never activated as CSS.
fn is_kept_element(node: Node<'_, '_>) -> bool {
    if !node.is_element() {
        return false;
    }
    let name = node.tag_name().name();
    if !is_allowed_svg_namespace(node.tag_name().namespace()) || !is_allowed_element(name) {
        return false;
    }
    if name == "style" {
        return is_css_style_element(node);
    }
    true
}

fn element_allows_href(local_name: &str) -> bool {
    matches!(
        local_name,
        "use" | "linearGradient" | "radialGradient" | "pattern" | "textPath"
    )
}

fn is_non_rendering_element(local_name: &str) -> bool {
    matches!(
        local_name,
        "defs" | "style" | "title" | "desc" | "linearGradient" | "radialGradient" | "stop"
    )
}

fn is_leaf_non_rendering_element(local_name: &str) -> bool {
    matches!(local_name, "style" | "title" | "desc" | "stop")
}

fn is_markerable_shape(local_name: &str) -> bool {
    matches!(
        local_name,
        "path" | "rect" | "circle" | "ellipse" | "line" | "polyline" | "polygon"
    )
}

fn is_paint_receiving_leaf(local_name: &str) -> bool {
    is_markerable_shape(local_name) || matches!(local_name, "text" | "tspan" | "textPath")
}

/// Explicit allowlist of non-namespaced SVG attributes safe for static preview.
///
/// `href` and `xmlns*` are validated separately; `filter`, `on*`, URL-bearing
/// HTML attributes, and any unknown/future attributes are excluded by default.
fn is_allowed_attribute(element_name: &str, attr_name: &str, value: &str) -> bool {
    if attr_name == "type" {
        return element_name == "style" && trim_css_ascii(value).eq_ignore_ascii_case("text/css");
    }
    matches!(
        attr_name,
        "id" | "class"
            | "style"
            | "x"
            | "y"
            | "x1"
            | "y1"
            | "x2"
            | "y2"
            | "cx"
            | "cy"
            | "r"
            | "rx"
            | "ry"
            | "fx"
            | "fy"
            | "fr"
            | "width"
            | "height"
            | "viewBox"
            | "preserveAspectRatio"
            | "d"
            | "pathLength"
            | "points"
            | "transform"
            | "transform-origin"
            | "offset"
            | "stop-color"
            | "stop-opacity"
            | "gradientUnits"
            | "gradientTransform"
            | "spreadMethod"
            | "patternUnits"
            | "patternContentUnits"
            | "patternTransform"
            | "clipPathUnits"
            | "maskUnits"
            | "maskContentUnits"
            | "mask-type"
            | "markerUnits"
            | "markerWidth"
            | "markerHeight"
            | "refX"
            | "refY"
            | "orient"
            | "clip-path"
            | "clip-rule"
            | "mask"
            | "marker"
            | "marker-start"
            | "marker-mid"
            | "marker-end"
            | "color"
            | "fill"
            | "fill-opacity"
            | "fill-rule"
            | "stroke"
            | "stroke-opacity"
            | "stroke-width"
            | "stroke-linecap"
            | "stroke-linejoin"
            | "stroke-miterlimit"
            | "stroke-dasharray"
            | "stroke-dashoffset"
            | "opacity"
            | "paint-order"
            | "vector-effect"
            | "display"
            | "visibility"
            | "overflow"
            | "shape-rendering"
            | "text-rendering"
            | "color-rendering"
            | "mix-blend-mode"
            | "isolation"
            | "dx"
            | "dy"
            | "rotate"
            | "textLength"
            | "lengthAdjust"
            | "startOffset"
            | "method"
            | "spacing"
            | "font-family"
            | "font-size"
            | "font-style"
            | "font-variant"
            | "font-weight"
            | "font-stretch"
            | "text-anchor"
            | "text-decoration"
            | "dominant-baseline"
            | "alignment-baseline"
            | "baseline-shift"
            | "letter-spacing"
            | "word-spacing"
            | "writing-mode"
            | "direction"
            | "unicode-bidi"
    )
}

fn is_safe_fragment_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= MAX_FRAGMENT_ID_LEN
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

fn is_safe_fragment_ref(value: &str) -> bool {
    value.strip_prefix('#').is_some_and(is_safe_fragment_id)
}

fn is_href_attr(local_name: &str) -> bool {
    local_name == "href"
}

fn extract_href_fragment<'a>(
    node: Node<'a, 'a>,
    id_map: Option<&HashMap<&'a str, Node<'a, 'a>>>,
) -> Option<&'a str> {
    if !element_allows_href(node.tag_name().name()) {
        return None;
    }
    // SVG 2 / usvg precedence: unprefixed `href` takes precedence over `xlink:href`.
    let raw = unprefixed_attr(node, "href")
        .or_else(|| {
            node.attributes()
                .find(|attr| is_href_attr(attr.name()) && attr.namespace() == Some(XLINK_NS))
                .map(|attr| attr.value())
        })
        .map(trim_css_ascii)?;
    let id = raw.strip_prefix('#')?;
    (is_safe_fragment_id(id) && id_map.is_none_or(|map| map.contains_key(id))).then_some(id)
}

/// Collects the first kept element for each safe `id` in forward pre-order so
/// validator ID resolution matches `serialize_node` (which strips duplicate `id`s)
/// and eliminates first-wins vs last-wins differentials in `usvg`.
fn collect_id_nodes<'a>(
    root: Node<'a, 'a>,
) -> Result<HashMap<&'a str, Node<'a, 'a>>, SvgFallbackReason> {
    let mut map = HashMap::new();
    collect_id_nodes_preorder(root, 0, &mut map)?;
    Ok(map)
}

fn collect_id_nodes_preorder<'a>(
    node: Node<'a, 'a>,
    depth: usize,
    map: &mut HashMap<&'a str, Node<'a, 'a>>,
) -> Result<(), SvgFallbackReason> {
    if depth > MAX_SVG_DEPTH {
        return Err(SvgFallbackReason::UnsafeStructure);
    }
    if !is_kept_element(node) {
        return Ok(());
    }
    if let Some(id) = unprefixed_attr(node, "id")
        && is_safe_fragment_id(id)
    {
        map.entry(id).or_insert(node);
    }
    // `<style>` serializes text content only and never recurses into child elements.
    if node.tag_name().name() == "style" {
        return Ok(());
    }
    for child in node.children() {
        if child.is_element() {
            collect_id_nodes_preorder(child, depth + 1, map)?;
        }
    }
    Ok(())
}

const NUM_INHERITABLE_SLOTS: usize = 5;
const NUM_DIRECT_SLOTS: usize = 2;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum InheritableSlot {
    Fill = 0,
    Stroke = 1,
    MarkerStart = 2,
    MarkerMid = 3,
    MarkerEnd = 4,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum DirectSlot {
    Mask = 0,
    ClipPath = 1,
}

/// Maps a property name (with any IE7 `*` prefix already stripped by CSS parsing)
/// to the inheritable paint/marker slots it affects.
///
/// The `marker` shorthand expands into all three marker slots (`marker-start`,
/// `marker-mid`, `marker-end`) matching `usvg` CSS declaration expansion.
fn inheritable_slots_for_name(name: &str) -> &'static [InheritableSlot] {
    if name.eq_ignore_ascii_case("fill") {
        &[InheritableSlot::Fill]
    } else if name.eq_ignore_ascii_case("stroke") {
        &[InheritableSlot::Stroke]
    } else if name.eq_ignore_ascii_case("marker") {
        &[
            InheritableSlot::MarkerStart,
            InheritableSlot::MarkerMid,
            InheritableSlot::MarkerEnd,
        ]
    } else if name.eq_ignore_ascii_case("marker-start") {
        &[InheritableSlot::MarkerStart]
    } else if name.eq_ignore_ascii_case("marker-mid") {
        &[InheritableSlot::MarkerMid]
    } else if name.eq_ignore_ascii_case("marker-end") {
        &[InheritableSlot::MarkerEnd]
    } else {
        &[]
    }
}

/// Returns `true` only for exact lowercase XML presentation attributes recognized
/// by `usvg` (`AId::from_str`).
///
/// Deliberately excludes `"marker"`, because `usvg` has no `AId::Marker` and
/// ignores XML `marker="..."` attributes (expanding `marker` only inside CSS
/// declarations). Allowing XML `marker="none"` to clear inherited `marker-*`
/// would let inherited marker chains bypass cycle and amplification checks.
fn is_exact_lowercase_xml_inheritable_prop(name: &str) -> bool {
    matches!(
        name,
        "fill" | "stroke" | "marker-start" | "marker-mid" | "marker-end"
    )
}

/// Returns `true` only for exact lowercase CSS inheritable property names recognized
/// by `usvg` (`write_declaration`), including the CSS `marker` shorthand.
fn is_exact_lowercase_css_inheritable_prop(name: &str) -> bool {
    matches!(
        name,
        "fill" | "stroke" | "marker" | "marker-start" | "marker-mid" | "marker-end"
    )
}

fn is_context_paint_value(val: &str) -> bool {
    let trimmed = val.trim();
    trimmed.eq_ignore_ascii_case("context-fill") || trimmed.eq_ignore_ascii_case("context-stroke")
}

fn direct_slot_for_name(name: &str) -> Option<DirectSlot> {
    if name.eq_ignore_ascii_case("mask") {
        Some(DirectSlot::Mask)
    } else if name.eq_ignore_ascii_case("clip-path") {
        Some(DirectSlot::ClipPath)
    } else {
        None
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum CssRefProp {
    Inheritable(InheritableSlot),
    Direct(DirectSlot),
    AnyElement,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum CssRuleEffect {
    Url {
        target_id: String,
        prop: CssRefProp,
        important: bool,
    },
    Inherit {
        prop: CssRefProp,
        important: bool,
    },
    ContextPaint {
        slot: InheritableSlot,
        important: bool,
    },
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum FontSizeSpec {
    AbsolutePx(f64),
    RelativeFactor(f64),
}

impl FontSizeSpec {
    fn into_css_effect(self) -> FontCssEffect {
        let canonical = |v: f64| {
            if !v.is_finite() {
                f64::INFINITY.to_bits()
            } else if v == 0.0 {
                0.0_f64.to_bits()
            } else {
                v.to_bits()
            }
        };
        match self {
            Self::AbsolutePx(px) => FontCssEffect::AbsolutePxBits(canonical(px)),
            Self::RelativeFactor(factor) => FontCssEffect::RelativeFactorBits(canonical(factor)),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum FontCssEffect {
    AbsolutePxBits(u64),
    RelativeFactorBits(u64),
    Inherit,
    Unrecognized,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Default)]
struct SubjectMatcher {
    tag: Option<String>,
    classes: Vec<String>,
    ids: Vec<String>,
}

impl SubjectMatcher {
    fn matches(&self, tag_lower: &str, classes: &[&str], id: Option<&str>) -> bool {
        if let Some(ref req_tag) = self.tag
            && req_tag != tag_lower
        {
            return false;
        }
        if !self.ids.is_empty() && !self.ids.iter().all(|req| id == Some(req.as_str())) {
            return false;
        }
        self.classes
            .iter()
            .all(|req| classes.contains(&req.as_str()))
    }
}

struct CssRuleEntry<E> {
    matcher: SubjectMatcher,
    effect: E,
}

struct CssRuleIndex<E> {
    seen: HashSet<(SubjectMatcher, E)>,
    by_id: HashMap<String, Vec<CssRuleEntry<E>>>,
    by_class: HashMap<String, Vec<CssRuleEntry<E>>>,
    by_tag: HashMap<String, Vec<CssRuleEntry<E>>>,
    wildcard: Vec<CssRuleEntry<E>>,
}

impl<E> Default for CssRuleIndex<E> {
    fn default() -> Self {
        Self {
            seen: HashSet::new(),
            by_id: HashMap::new(),
            by_class: HashMap::new(),
            by_tag: HashMap::new(),
            wildcard: Vec::new(),
        }
    }
}

impl<E: Clone + Eq + Hash> CssRuleIndex<E> {
    fn is_empty(&self) -> bool {
        self.seen.is_empty()
    }

    fn insert(&mut self, matcher: SubjectMatcher, effect: E) -> Result<(), SvgFallbackReason> {
        let key = (matcher.clone(), effect.clone());
        if !self.seen.insert(key) {
            return Ok(());
        }
        if self.seen.len() > MAX_CSS_RULE_ENTRIES {
            return Err(SvgFallbackReason::UnsafeStructure);
        }
        let entry = CssRuleEntry { matcher, effect };
        if let Some(id) = entry.matcher.ids.first() {
            self.by_id.entry(id.clone()).or_default().push(entry);
        } else if let Some(cls) = entry.matcher.classes.first() {
            self.by_class.entry(cls.clone()).or_default().push(entry);
        } else if let Some(ref tag) = entry.matcher.tag {
            self.by_tag.entry(tag.clone()).or_default().push(entry);
        } else {
            self.wildcard.push(entry);
        }
        Ok(())
    }

    fn collect_matching<'a>(
        &'a self,
        tag_name: &str,
        classes: &[&str],
        id: Option<&str>,
        total_matches: &mut usize,
        out: &mut Vec<&'a E>,
    ) -> Result<(), SvgFallbackReason> {
        let tag_lower = tag_name.to_ascii_lowercase();
        let mut check_bucket = |rules: &'a [CssRuleEntry<E>]| -> Result<(), SvgFallbackReason> {
            for rule in rules {
                *total_matches = total_matches.saturating_add(1);
                if *total_matches > MAX_TOTAL_CSS_MATCHES {
                    return Err(SvgFallbackReason::UnsafeStructure);
                }
                if rule.matcher.matches(&tag_lower, classes, id) {
                    out.push(&rule.effect);
                }
            }
            Ok(())
        };

        if let Some(id_val) = id
            && let Some(rules) = self.by_id.get(id_val)
        {
            check_bucket(rules)?;
        }
        for cls in classes {
            if let Some(rules) = self.by_class.get(*cls) {
                check_bucket(rules)?;
            }
        }
        if let Some(rules) = self.by_tag.get(&tag_lower) {
            check_bucket(rules)?;
        }
        check_bucket(&self.wildcard)?;
        Ok(())
    }
}

/// Validated CSS payloads shared verbatim between validation and XML serialization
/// so `usvg` / `simplecss` can only ever see the exact CSS analyzed by the validator.
#[derive(Default)]
struct ValidatedCssCache {
    style_elements: HashMap<NodeId, String>,
    inline_styles: HashMap<NodeId, String>,
}

#[derive(Default)]
struct CssParseBudget {
    blocks: usize,
    selectors: usize,
    declarations: usize,
    inline_declarations: usize,
    rule_pairs: usize,
}

fn f64_max_fail_closed(a: f64, b: f64) -> f64 {
    if !a.is_finite() || !b.is_finite() {
        f64::INFINITY
    } else {
        a.max(b)
    }
}

fn parse_font_size_spec(raw: &str) -> Result<Option<FontSizeSpec>, SvgFallbackReason> {
    // Match `svgtypes::Length::from_str` (`v0.16.2`, `src/length.rs:71-129`) byte-for-byte:
    // leading XML spaces only, exact lowercase units (`%`, `em`, `ex`, `px`, `in`, `cm`,
    // `mm`, `pt`, `pc`), no internal whitespace before unit, and no trailing characters.
    if let Some((v, unit)) = parse_svg_length_exact(raw) {
        // Negative `font-size` is invalid CSS/SVG and would otherwise allow double-negative
        // cancellation (`-1e35px * -1em = +1e35px`) or `<rect>` `rx`/`ry` clamp bypasses in `usvg`.
        if v.is_sign_negative() {
            return Err(SvgFallbackReason::UnsafeStructure);
        }
        if v == 0.0 {
            return Ok(None);
        }
        let spec = match unit {
            SvgLengthUnit::Percent => FontSizeSpec::RelativeFactor(v / 100.0),
            SvgLengthUnit::Em | SvgLengthUnit::Ex => FontSizeSpec::RelativeFactor(v),
            SvgLengthUnit::Pt => FontSizeSpec::AbsolutePx(v * (96.0 / 72.0)),
            SvgLengthUnit::Pc => FontSizeSpec::AbsolutePx(v * 16.0),
            SvgLengthUnit::In => FontSizeSpec::AbsolutePx(v * 96.0),
            SvgLengthUnit::Cm => FontSizeSpec::AbsolutePx(v * (96.0 / 2.54)),
            SvgLengthUnit::Mm => FontSizeSpec::AbsolutePx(v * (96.0 / 25.4)),
            SvgLengthUnit::None | SvgLengthUnit::Px => FontSizeSpec::AbsolutePx(v),
        };
        return Ok(Some(spec));
    }

    let trimmed = trim_css_ascii(raw);
    if trimmed.is_empty() {
        return Ok(None);
    }
    // `usvg::parser::units::convert_named_font_size` scales every named keyword
    // relative to `parent_font_size` (`1.2^factor`), including `xx-large` (`1.2^3`).
    if trimmed.eq_ignore_ascii_case("large") || trimmed.eq_ignore_ascii_case("larger") {
        return Ok(Some(FontSizeSpec::RelativeFactor(1.2)));
    }
    if trimmed.eq_ignore_ascii_case("x-large") {
        return Ok(Some(FontSizeSpec::RelativeFactor(1.44)));
    }
    if trimmed.eq_ignore_ascii_case("xx-large") {
        return Ok(Some(FontSizeSpec::RelativeFactor(1.728)));
    }
    if trimmed.eq_ignore_ascii_case("medium")
        || trimmed.eq_ignore_ascii_case("small")
        || trimmed.eq_ignore_ascii_case("x-small")
        || trimmed.eq_ignore_ascii_case("xx-small")
        || trimmed.eq_ignore_ascii_case("smaller")
    {
        return Ok(Some(FontSizeSpec::RelativeFactor(1.0)));
    }
    Ok(None)
}

/// Extracts the `<font-size>` from a CSS `font` shorthand declaration, mirroring
/// `svgtypes::FontShorthand::from_str` (`v0.16.2`, `src/font.rs:142-231`) directly:
/// consumes up to 4 prefix idents with identical backtracking (so `700 italic 1e35px serif`
/// advances past `700` and `italic`), requires numeric sizes to start with an ASCII digit
/// (rejecting leading `.`/`+`/`-`) or match a named size keyword, parses optional
/// `/ <line-height>`, and requires a non-empty `<font-family>` tail (catching space-free
/// forms like `1e35a`, `1e35px'a'`, `1e35px,a`, and `xx-large'a'`, while rejecting
/// family-less shorthands like `font: 1px`).
fn extract_font_shorthand_size_spec(raw: &str) -> Result<Option<FontSizeSpec>, SvgFallbackReason> {
    let mut s = SvgNumberStream::new(raw);
    s.skip_spaces();
    let mut prev_pos = s.pos;

    for _ in 0..4 {
        let ident = s.consume_ascii_ident();
        let is_prefix = matches!(
            ident,
            "normal"
                | "small-caps"
                | "italic"
                | "oblique"
                | "bold"
                | "bolder"
                | "lighter"
                | "100"
                | "200"
                | "300"
                | "400"
                | "500"
                | "600"
                | "700"
                | "800"
                | "900"
                | "ultra-condensed"
                | "extra-condensed"
                | "condensed"
                | "semi-condensed"
                | "semi-expanded"
                | "expanded"
                | "extra-expanded"
                | "ultra-expanded"
        );
        if !is_prefix {
            s.pos = prev_pos;
            break;
        }
        s.skip_spaces();
        prev_pos = s.pos;
    }

    prev_pos = s.pos;
    let Some(curr) = s.curr_byte() else {
        return Ok(None);
    };
    if curr.is_ascii_digit() {
        if s.parse_length().is_none() {
            return Ok(None);
        }
    } else {
        let size = s.consume_ascii_ident();
        if !matches!(
            size,
            "xx-small"
                | "x-small"
                | "small"
                | "medium"
                | "large"
                | "x-large"
                | "xx-large"
                | "larger"
                | "smaller"
        ) {
            return Ok(None);
        }
    }

    let Some(size_slice) = s.text.get(prev_pos..s.pos) else {
        return Ok(None);
    };
    s.skip_spaces();
    let Some(after_size) = s.curr_byte() else {
        return Ok(None);
    };
    if after_size == b'/' {
        s.pos += 1;
        s.skip_spaces();
        if s.parse_length().is_none() {
            return Ok(None);
        }
        s.skip_spaces();
    }
    if s.at_end() {
        return Ok(None);
    }

    parse_font_size_spec(size_slice)
}

struct FontBounds<'a> {
    nodes: Vec<Node<'a, 'a>>,
    intrinsic_size: Option<(f32, f32)>,
    root_viewport_dim: f64,
    root_origin_abs: f64,
    root_origin_is_exact_int: bool,
    node_font_sizes: HashMap<NodeId, f64>,
}

fn collect_kept_elements_preorder<'a>(
    node: Node<'a, 'a>,
    depth: usize,
    out: &mut Vec<Node<'a, 'a>>,
) -> Result<(), SvgFallbackReason> {
    if depth > MAX_SVG_DEPTH {
        return Err(SvgFallbackReason::UnsafeStructure);
    }
    if !is_kept_element(node) {
        return Ok(());
    }
    out.push(node);
    if node.tag_name().name() == "style" {
        return Ok(());
    }
    for child in node.children() {
        if child.is_element() {
            collect_kept_elements_preorder(child, depth + 1, out)?;
        }
    }
    Ok(())
}

fn collect_node_font_effects<'a>(
    node: Node<'a, 'a>,
    id_map: &HashMap<&'a str, Node<'a, 'a>>,
    font_css_index: &CssRuleIndex<FontCssEffect>,
    validated_css: &ValidatedCssCache,
    total_css_matches: &mut usize,
) -> Result<(Vec<FontSizeSpec>, bool, bool), SvgFallbackReason> {
    let mut specs = Vec::new();
    let mut has_inherit = false;
    let mut has_unrecognized = false;

    if let Some(raw_fs) = validated_unprefixed_attr(node, "font-size") {
        let trimmed = trim_css_ascii(raw_fs);
        if raw_fs.trim().eq_ignore_ascii_case("inherit") {
            has_inherit = true;
        } else if let Some(spec) = parse_font_size_spec(raw_fs)? {
            specs.push(spec);
        } else if !trimmed.is_empty() {
            has_unrecognized = true;
        }
    }

    if !font_css_index.is_empty() {
        let classes: Vec<&str> = unprefixed_attr(node, "class")
            .map(|raw| raw.split_ascii_whitespace().collect())
            .unwrap_or_default();
        let effective_id = unprefixed_attr(node, "id")
            .filter(|id| id_map.get(id).is_some_and(|n| n.id() == node.id()));
        let mut matched = Vec::new();
        font_css_index.collect_matching(
            node.tag_name().name(),
            &classes,
            effective_id,
            total_css_matches,
            &mut matched,
        )?;
        for effect in matched {
            match *effect {
                FontCssEffect::AbsolutePxBits(bits) => {
                    specs.push(FontSizeSpec::AbsolutePx(f64::from_bits(bits)));
                }
                FontCssEffect::RelativeFactorBits(bits) => {
                    specs.push(FontSizeSpec::RelativeFactor(f64::from_bits(bits)));
                }
                FontCssEffect::Inherit => {
                    has_inherit = true;
                }
                FontCssEffect::Unrecognized => {
                    has_unrecognized = true;
                }
            }
        }
    }

    if let Some(canonical_style) = validated_css.inline_styles.get(&node.id()) {
        let parsed = parse_simplecss_declarations(canonical_style, None)?;
        for decl in parsed.declarations {
            if decl.name.eq_ignore_ascii_case("font-size") {
                if decl.value.eq_ignore_ascii_case("inherit") {
                    has_inherit = true;
                } else if let Some(spec) = parse_font_size_spec(decl.value)? {
                    specs.push(spec);
                } else if !trim_css_ascii(decl.value).is_empty() {
                    has_unrecognized = true;
                }
            } else if decl.name.eq_ignore_ascii_case("font")
                && let Some(spec) = extract_font_shorthand_size_spec(decl.value)?
            {
                specs.push(spec);
            }
        }
    }

    Ok((specs, has_inherit, has_unrecognized))
}

fn resolve_node_font_state(
    in_font: f64,
    in_rel: f64,
    specs: &[FontSizeSpec],
    has_inherit: bool,
    has_unrecognized: bool,
) -> (f64, f64) {
    // Strictly monotonic non-decreasing (`out_font >= in_font`, `out_rel >= in_rel`),
    // matching `compute_viewport_bounds`'s `out_vp >= in_vp` invariant so no font-size
    // reset differential (XML, inline `style`, `<style>`, or `font` shorthand) can ever
    // shrink the upper bound below an ancestor's.
    let mut out_font = f64_max_fail_closed(in_font, in_font);
    let mut out_rel = f64_max_fail_closed(in_rel, in_rel);
    if has_inherit {
        // `usvg::resolve_inherit` copies the raw ancestor `font-size` string (e.g. `"1000em"`),
        // causing `units::resolve_font_size` to apply the relative multiplier again at this node.
        let inherited_compounded = if in_font.is_finite() && in_rel.is_finite() {
            in_font * in_rel
        } else {
            f64::INFINITY
        };
        out_font = f64_max_fail_closed(out_font, inherited_compounded);
    }
    if has_unrecognized {
        out_font = f64_max_fail_closed(out_font, in_font);
        out_rel = f64_max_fail_closed(out_rel, in_rel);
    }
    for &spec in specs {
        match spec {
            FontSizeSpec::AbsolutePx(px) => {
                out_font = f64_max_fail_closed(out_font, px);
            }
            FontSizeSpec::RelativeFactor(factor) => {
                let scaled = if in_font.is_finite() && factor.is_finite() {
                    in_font * factor
                } else {
                    f64::INFINITY
                };
                out_font = f64_max_fail_closed(out_font, scaled);
                out_rel = f64_max_fail_closed(out_rel, factor);
            }
        }
    }
    (out_font, out_rel)
}

/// Computes compounded `font-size` upper bounds across all kept elements in
/// `O(V + E)` topological order over DOM parent->child and `<use>`->target edges
/// (matching `usvg::parser::units::resolve_font_size`), along with root `<svg>`
/// intrinsic size and initial viewport bound.
///
/// Rejects `<use>`+DOM cycles, negative `font-size` declarations, oversized root
/// `<svg>` dimensions (`> MAX_SVG_DIMENSION`), and compounded font-size blowups
/// (`> MAX_SVG_FONT_SIZE`).
fn compute_font_bounds<'a>(
    root: Node<'a, 'a>,
    id_map: &HashMap<&'a str, Node<'a, 'a>>,
    font_css_index: &CssRuleIndex<FontCssEffect>,
    validated_css: &ValidatedCssCache,
) -> Result<FontBounds<'a>, SvgFallbackReason> {
    let mut nodes = Vec::new();
    collect_kept_elements_preorder(root, 0, &mut nodes)?;
    let n = nodes.len();
    if n == 0 {
        return Err(SvgFallbackReason::Malformed);
    }

    let mut total_css_matches = 0usize;
    let (root_specs, root_inh, root_unrec) = collect_node_font_effects(
        root,
        id_map,
        font_css_index,
        validated_css,
        &mut total_css_matches,
    )?;
    let (root_font_size, root_rel_factor) =
        resolve_node_font_state(16.0, 1.0, &root_specs, root_inh, root_unrec);
    let RootSvgSizeBounds {
        intrinsic_size,
        root_viewport_dim,
        root_origin_abs,
        root_origin_is_exact_int,
    } = validate_and_extract_svg_size(root, root_font_size)?;
    if !root_font_size.is_finite() || root_font_size > MAX_SVG_FONT_SIZE {
        return Err(SvgFallbackReason::UnsafeStructure);
    }

    let mut node_to_idx: HashMap<NodeId, usize> = HashMap::with_capacity(n);
    for (idx, node) in nodes.iter().enumerate() {
        node_to_idx.insert(node.id(), idx);
    }

    let mut adj: Vec<Vec<usize>> = vec![Vec::new(); n];
    let mut in_degree: Vec<usize> = vec![0; n];
    for (u_idx, &node) in nodes.iter().enumerate() {
        let tag = node.tag_name().name();
        if tag != "style" {
            for child in node.children() {
                if child.is_element()
                    && let Some(&v_idx) = node_to_idx.get(&child.id())
                {
                    adj[u_idx].push(v_idx);
                }
            }
        }
        if tag == "use"
            && let Some(frag) = extract_href_fragment(node, Some(id_map))
            && let Some(&target) = id_map.get(frag)
            && let Some(&v_idx) = node_to_idx.get(&target.id())
        {
            adj[u_idx].push(v_idx);
        }
        adj[u_idx].sort_unstable();
        adj[u_idx].dedup();
        for &v_idx in &adj[u_idx] {
            in_degree[v_idx] += 1;
        }
    }

    let mut in_font = vec![0.0f64; n];
    let mut in_rel = vec![1.0f64; n];
    in_font[0] = 16.0;

    let mut queue = VecDeque::new();
    for (idx, &deg) in in_degree.iter().enumerate() {
        if deg == 0 {
            if idx != 0 {
                in_font[idx] = 16.0;
            }
            queue.push_back(idx);
        }
    }

    let mut visited = 0usize;
    let mut node_font_sizes: HashMap<NodeId, f64> = HashMap::with_capacity(n);

    while let Some(u_idx) = queue.pop_front() {
        visited += 1;
        let node = nodes[u_idx];
        let (out_font, out_rel) = if u_idx == 0 {
            (root_font_size, root_rel_factor)
        } else {
            let (specs, has_inh, has_unrec) = collect_node_font_effects(
                node,
                id_map,
                font_css_index,
                validated_css,
                &mut total_css_matches,
            )?;
            let (out_font, out_rel) =
                resolve_node_font_state(in_font[u_idx], in_rel[u_idx], &specs, has_inh, has_unrec);
            if !out_font.is_finite() || out_font > MAX_SVG_FONT_SIZE {
                return Err(SvgFallbackReason::UnsafeStructure);
            }
            (out_font, out_rel)
        };

        node_font_sizes.insert(node.id(), out_font);

        for &v_idx in &adj[u_idx] {
            in_font[v_idx] = f64_max_fail_closed(in_font[v_idx], out_font);
            in_rel[v_idx] = f64_max_fail_closed(in_rel[v_idx], out_rel);
            in_degree[v_idx] = in_degree[v_idx].saturating_sub(1);
            if in_degree[v_idx] == 0 {
                queue.push_back(v_idx);
            }
        }
    }

    if visited < n {
        return Err(SvgFallbackReason::UnsafeStructure);
    }

    Ok(FontBounds {
        nodes,
        intrinsic_size,
        root_viewport_dim,
        root_origin_abs,
        root_origin_is_exact_int,
        node_font_sizes,
    })
}

/// Returns a sound upper bound on `(w32 + x32) - x32` from
/// `tiny_skia_path::NonZeroRect::from_xywh` for any finite `|x32| <= origin_abs`
/// and `0 < w32 <= span`.
///
/// In IEEE-754 `f32`, rounding `w32 + x32` can increase the resulting span by
/// up to `min(0.5 * ULP(|x32| + w32), w32)`, doubling spans at extreme origins
/// (e.g. `x="4e11" width="16384"` -> `actual_w = 32768.0`). When `origin_is_exact_int`
/// holds and `ulp <= 1.0`, every possible runtime origin is an exact multiple of
/// `ulp`, so exact-multiple spans (e.g. integer `x="10"` with `width="16384"`)
/// cannot round above `span`.
fn f32_rect_span_upper_bound(origin_abs: f64, span: f64, origin_is_exact_int: bool) -> f64 {
    if !origin_abs.is_finite() || !span.is_finite() {
        return f64::INFINITY;
    }
    if origin_abs <= 0.0 || span <= 0.0 {
        return span;
    }
    let max_edge = (origin_abs + span) as f32;
    if !max_edge.is_finite() {
        return span * 2.0;
    }
    let ulp = f64::from(max_edge.next_up() - max_edge);
    if !ulp.is_finite() {
        return span * 2.0;
    }
    if ulp <= 1.0 && origin_is_exact_int && (span % ulp) == 0.0 {
        return span;
    }
    span + (0.5 * ulp).min(span)
}

/// Propagates active viewport dimension upper bounds across DOM parent->child
/// edges **plus all resolved `refs` edges** (`<use>`, `mask`, `clip-path`,
/// `<pattern>`, `marker-*`, `href`, CSS rules) in `O(V + E)` topological order,
/// matching how `usvg` propagates `state.view_box` into masks, patterns, markers,
/// clipPaths, `<use>` targets, and nested `<svg>` elements.
///
/// Rejects reference+DOM cycles (`UnsafeStructure`), invalid or `f32`-degenerate
/// nested `viewBox` attributes, and compounding nested `<svg>`/`<symbol>`/`<use>`
/// viewports exceeding `MAX_SVG_DIMENSION` (`OversizedDimensions`).
fn compute_viewport_bounds<'a>(
    nodes: &[Node<'a, 'a>],
    node_font_sizes: &HashMap<NodeId, f64>,
    root_viewport_dim: f64,
    root_origin_abs: f64,
    root_origin_is_exact_int: bool,
    refs: &HashMap<NodeId, Vec<(NodeId, usize)>>,
) -> Result<HashMap<NodeId, f64>, SvgFallbackReason> {
    let n = nodes.len();
    let mut node_to_idx: HashMap<NodeId, usize> = HashMap::with_capacity(n);
    for (idx, node) in nodes.iter().enumerate() {
        node_to_idx.insert(node.id(), idx);
    }

    let mut adj: Vec<Vec<usize>> = vec![Vec::new(); n];
    let mut in_degree: Vec<usize> = vec![0; n];
    for (u_idx, &node) in nodes.iter().enumerate() {
        if node.tag_name().name() != "style" {
            for child in node.children() {
                if child.is_element()
                    && let Some(&v_idx) = node_to_idx.get(&child.id())
                {
                    adj[u_idx].push(v_idx);
                }
            }
        }
        if let Some(edges) = refs.get(&node.id()) {
            for &(target_id, _) in edges {
                if let Some(&v_idx) = node_to_idx.get(&target_id) {
                    adj[u_idx].push(v_idx);
                }
            }
        }
        adj[u_idx].sort_unstable();
        adj[u_idx].dedup();
        for &v_idx in &adj[u_idx] {
            in_degree[v_idx] += 1;
        }
    }

    let mut in_vp = vec![0.0f64; n];
    let mut in_origin_abs = vec![0.0f64; n];
    let mut in_origin_is_exact_int = vec![true; n];
    in_vp[0] = root_viewport_dim;
    in_origin_abs[0] = root_origin_abs;
    in_origin_is_exact_int[0] = root_origin_is_exact_int;

    let mut queue = VecDeque::new();
    for (idx, &deg) in in_degree.iter().enumerate() {
        if deg == 0 {
            if idx != 0 {
                in_vp[idx] = root_viewport_dim;
                in_origin_abs[idx] = root_origin_abs;
                in_origin_is_exact_int[idx] = root_origin_is_exact_int;
            }
            queue.push_back(idx);
        }
    }

    let mut visited = 0usize;
    let mut node_viewport_dims: HashMap<NodeId, f64> = HashMap::with_capacity(n);

    while let Some(u_idx) = queue.pop_front() {
        visited += 1;
        let node = nodes[u_idx];
        let (out_vp, out_origin_abs, out_origin_is_exact_int) = if u_idx == 0 {
            (root_viewport_dim, root_origin_abs, root_origin_is_exact_int)
        } else {
            let mut out_vp = in_vp[u_idx];
            let mut out_origin_abs = in_origin_abs[u_idx];
            let mut out_origin_is_exact_int = in_origin_is_exact_int[u_idx];
            let out_font = node_font_sizes.get(&node.id()).copied().unwrap_or(16.0);
            let tag = node.tag_name().name();
            if matches!(tag, "svg" | "symbol") {
                let vb_attr = validated_unprefixed_attr(node, "viewBox");
                if let Some(vb_raw) = vb_attr {
                    let vb = parse_view_box(vb_raw)?;
                    out_vp = f64_max_fail_closed(
                        out_vp,
                        f64_max_fail_closed(f64::from(vb.width), f64::from(vb.height)),
                    );
                    out_origin_abs = f64_max_fail_closed(out_origin_abs, vb.origin_abs);
                    out_origin_is_exact_int &= vb.origin_is_exact_int;
                }
                if let Some(w_raw) = validated_unprefixed_attr(node, "width")
                    && let Some(w) = parse_positive_arc_length(w_raw, out_font, in_vp[u_idx])
                {
                    out_vp = f64_max_fail_closed(out_vp, w);
                }
                if let Some(h_raw) = validated_unprefixed_attr(node, "height")
                    && let Some(h) = parse_positive_arc_length(h_raw, out_font, in_vp[u_idx])
                {
                    out_vp = f64_max_fail_closed(out_vp, h);
                }
                // Without `viewBox`, `usvg` builds nested `<svg>`'s `state.view_box`
                // via `NonZeroRect::from_xywh(x, y, w, h)` (`use_node.rs:197`).
                if tag == "svg" && vb_attr.is_none() {
                    let mut svg_origin_abs = 0.0f64;
                    let mut svg_origin_exact_int = true;
                    if let Some(x_raw) = validated_unprefixed_attr(node, "x")
                        && let Some((x_abs, x_int)) =
                            parse_abs_coord_length_with_exact_int(x_raw, out_font, in_vp[u_idx])
                    {
                        svg_origin_abs = f64_max_fail_closed(svg_origin_abs, x_abs);
                        svg_origin_exact_int &= x_int;
                    }
                    if let Some(y_raw) = validated_unprefixed_attr(node, "y")
                        && let Some((y_abs, y_int)) =
                            parse_abs_coord_length_with_exact_int(y_raw, out_font, in_vp[u_idx])
                    {
                        svg_origin_abs = f64_max_fail_closed(svg_origin_abs, y_abs);
                        svg_origin_exact_int &= y_int;
                    }
                    if svg_origin_abs > 0.0 || !svg_origin_abs.is_finite() {
                        out_vp =
                            f32_rect_span_upper_bound(svg_origin_abs, out_vp, svg_origin_exact_int);
                        out_origin_abs = f64_max_fail_closed(out_origin_abs, svg_origin_abs);
                        out_origin_is_exact_int &= svg_origin_exact_int;
                    }
                }
                if !out_vp.is_finite() || out_vp > f64::from(MAX_SVG_DIMENSION) {
                    return Err(SvgFallbackReason::OversizedDimensions);
                }
            } else if matches!(tag, "marker" | "pattern") {
                if let Some(vb_raw) = validated_unprefixed_attr(node, "viewBox") {
                    let _vb = parse_view_box(vb_raw)?;
                }
            } else if tag == "use" {
                let mut has_size_override = false;
                if let Some(w_raw) = validated_unprefixed_attr(node, "width")
                    && let Some(w) = parse_positive_arc_length(w_raw, out_font, in_vp[u_idx])
                {
                    out_vp = f64_max_fail_closed(out_vp, w);
                    has_size_override = true;
                }
                if let Some(h_raw) = validated_unprefixed_attr(node, "height")
                    && let Some(h) = parse_positive_arc_length(h_raw, out_font, in_vp[u_idx])
                {
                    out_vp = f64_max_fail_closed(out_vp, h);
                    has_size_override = true;
                }
                // `<use width/height>` targeting `<symbol>` rebuilds `use_state.view_box`
                // with the inherited `(x, y)` origin (`use_node.rs:60-80`).
                if has_size_override
                    && (in_origin_abs[u_idx] > 0.0 || !in_origin_abs[u_idx].is_finite())
                {
                    out_vp = f32_rect_span_upper_bound(
                        in_origin_abs[u_idx],
                        out_vp,
                        in_origin_is_exact_int[u_idx],
                    );
                }
                if !out_vp.is_finite() || out_vp > f64::from(MAX_SVG_DIMENSION) {
                    return Err(SvgFallbackReason::OversizedDimensions);
                }
            }
            (out_vp, out_origin_abs, out_origin_is_exact_int)
        };

        node_viewport_dims.insert(node.id(), out_vp);

        for &v_idx in &adj[u_idx] {
            in_vp[v_idx] = f64_max_fail_closed(in_vp[v_idx], out_vp);
            in_origin_abs[v_idx] = f64_max_fail_closed(in_origin_abs[v_idx], out_origin_abs);
            in_origin_is_exact_int[v_idx] &= out_origin_is_exact_int;
            in_degree[v_idx] = in_degree[v_idx].saturating_sub(1);
            if in_degree[v_idx] == 0 {
                queue.push_back(v_idx);
            }
        }
    }

    if visited < n {
        return Err(SvgFallbackReason::UnsafeStructure);
    }

    Ok(node_viewport_dims)
}

struct UseEdgeRecord {
    node_id: NodeId,
    target_node_id: Option<NodeId>,
    child_inherited: [Vec<NodeId>; NUM_INHERITABLE_SLOTS],
    self_direct: [Vec<NodeId>; NUM_DIRECT_SLOTS],
}

struct ShapeContextPaintRecord {
    node_id: NodeId,
    paint_targets: Vec<NodeId>,
    marker_refs: Vec<(NodeId, bool)>,
}

struct RefCollectCtx {
    refs: HashMap<NodeId, Vec<(NodeId, usize)>>,
    total_ref_edges: usize,
    total_css_matches: usize,
    node_inherits_direct: HashMap<NodeId, [bool; NUM_DIRECT_SLOTS]>,
    leaf_context_paint_slots: HashMap<NodeId, usize>,
    use_context_paint_slots: HashMap<NodeId, usize>,
    node_extra_arc_weight: HashMap<NodeId, usize>,
    use_records: Vec<UseEdgeRecord>,
    shape_mid_records: Vec<(NodeId, Vec<usize>)>,
    shape_context_checks: Vec<ShapeContextPaintRecord>,
    node_font_sizes: HashMap<NodeId, f64>,
}

impl RefCollectCtx {
    fn new(node_font_sizes: HashMap<NodeId, f64>) -> Self {
        Self {
            refs: HashMap::new(),
            total_ref_edges: 0,
            total_css_matches: 0,
            node_inherits_direct: HashMap::new(),
            leaf_context_paint_slots: HashMap::new(),
            use_context_paint_slots: HashMap::new(),
            node_extra_arc_weight: HashMap::new(),
            use_records: Vec::new(),
            shape_mid_records: Vec::new(),
            shape_context_checks: Vec::new(),
            node_font_sizes,
        }
    }

    fn font_size_for(&self, node_id: NodeId) -> f64 {
        self.node_font_sizes.get(&node_id).copied().unwrap_or(16.0)
    }
}

fn validate_svg_references<'a>(
    root: Node<'a, 'a>,
    id_map: &HashMap<&'a str, Node<'a, 'a>>,
) -> Result<(Option<(f32, f32)>, ValidatedCssCache), SvgFallbackReason> {
    let mut use_count = 0usize;
    let mut css_index = CssRuleIndex::<CssRuleEffect>::default();
    let mut font_css_index = CssRuleIndex::<FontCssEffect>::default();
    let mut css_budget = CssParseBudget::default();
    let mut validated_css = ValidatedCssCache::default();

    collect_uses_and_styles(
        root,
        0,
        id_map,
        &mut use_count,
        &mut css_index,
        &mut font_css_index,
        &mut css_budget,
        &mut validated_css,
    )?;

    let font_bounds = compute_font_bounds(root, id_map, &font_css_index, &validated_css)?;
    let intrinsic_size = font_bounds.intrinsic_size;

    let mut ctx = RefCollectCtx::new(font_bounds.node_font_sizes);
    let empty_inherited: [Vec<NodeId>; NUM_INHERITABLE_SLOTS] = Default::default();
    let empty_direct: [Vec<NodeId>; NUM_DIRECT_SLOTS] = Default::default();
    collect_node_references(
        root,
        id_map,
        &css_index,
        &validated_css,
        &empty_inherited,
        [false; 2],
        &empty_direct,
        0,
        &mut ctx,
    )?;
    finalize_use_and_context_edges(
        root.document(),
        &font_bounds.nodes,
        font_bounds.root_viewport_dim,
        font_bounds.root_origin_abs,
        font_bounds.root_origin_is_exact_int,
        id_map,
        &mut ctx,
    )?;

    let mut memo: HashMap<NodeId, (usize, usize, usize)> = HashMap::new();
    let mut visiting: HashSet<NodeId> = HashSet::new();
    let (expanded_nodes, _, _) = measure_node_weight(
        root,
        &ctx.refs,
        &ctx.node_extra_arc_weight,
        &mut memo,
        &mut visiting,
        0,
        0,
    )?;
    if expanded_nodes > MAX_SVG_EXPANDED_NODES {
        return Err(SvgFallbackReason::UnsafeStructure);
    }
    Ok((intrinsic_size, validated_css))
}

#[allow(clippy::too_many_arguments)]
fn collect_uses_and_styles<'a>(
    node: Node<'a, 'a>,
    depth: usize,
    id_map: &HashMap<&'a str, Node<'a, 'a>>,
    use_count: &mut usize,
    css_index: &mut CssRuleIndex<CssRuleEffect>,
    font_css_index: &mut CssRuleIndex<FontCssEffect>,
    css_budget: &mut CssParseBudget,
    validated_css: &mut ValidatedCssCache,
) -> Result<(), SvgFallbackReason> {
    if depth > MAX_SVG_DEPTH {
        return Err(SvgFallbackReason::UnsafeStructure);
    }
    if !is_kept_element(node) {
        return Ok(());
    }
    let name = node.tag_name().name();
    if name == "use" {
        *use_count += 1;
        if *use_count > MAX_SVG_USE_ELEMENTS {
            return Err(SvgFallbackReason::UnsafeStructure);
        }
    } else if name == "style" {
        let raw_css = collect_style_text(node);
        if let Some(stripped_css) =
            parse_style_element_rules(&raw_css, id_map, css_budget, css_index, font_css_index)?
        {
            validated_css.style_elements.insert(node.id(), stripped_css);
        }
        return Ok(());
    }
    if let Some(raw_style) = unprefixed_attr(node, "style")
        && let Some(canonical_style) = sanitize_inline_style(raw_style, css_budget)?
    {
        validated_css
            .inline_styles
            .insert(node.id(), canonical_style);
    }
    for child in node.children() {
        if child.is_element() {
            collect_uses_and_styles(
                child,
                depth + 1,
                id_map,
                use_count,
                css_index,
                font_css_index,
                css_budget,
                validated_css,
            )?;
        }
    }
    Ok(())
}

fn push_ref_edge(
    node_edges: &mut Vec<(NodeId, usize)>,
    target_id: NodeId,
    multiplicity: usize,
    total_ref_edges: &mut usize,
) -> Result<usize, SvgFallbackReason> {
    *total_ref_edges = total_ref_edges.saturating_add(1);
    if *total_ref_edges > MAX_SVG_EXPANDED_NODES {
        return Err(SvgFallbackReason::UnsafeStructure);
    }
    let idx = node_edges.len();
    node_edges.push((target_id, multiplicity.max(1)));
    Ok(idx)
}

fn push_bounded_target(targets: &mut Vec<NodeId>, target: NodeId) -> Result<(), SvgFallbackReason> {
    if targets.contains(&target) {
        return Ok(());
    }
    if targets.len() >= MAX_INHERITED_TARGETS_PER_PROP {
        return Err(SvgFallbackReason::UnsafeStructure);
    }
    targets.push(target);
    Ok(())
}

/// Builds the resolved `href` and `url(#id)` adjacency list across all kept
/// elements in SVG/CSS cascade order: presentation attributes -> `<style>` rules
/// -> canonicalized inline `style="..."`, tracking inheritable paint/marker
/// properties, inherited `context-fill`/`context-stroke` paint slots, and
/// direct-parent `mask`/`clip-path` inheritance.
#[allow(clippy::too_many_arguments)]
fn collect_node_references<'a>(
    node: Node<'a, 'a>,
    id_map: &HashMap<&'a str, Node<'a, 'a>>,
    css_index: &CssRuleIndex<CssRuleEffect>,
    validated_css: &ValidatedCssCache,
    parent_inherited: &[Vec<NodeId>; NUM_INHERITABLE_SLOTS],
    parent_context_paint: [bool; 2],
    parent_direct: &[Vec<NodeId>; NUM_DIRECT_SLOTS],
    depth: usize,
    ctx: &mut RefCollectCtx,
) -> Result<(), SvgFallbackReason> {
    if depth > MAX_SVG_DEPTH {
        return Err(SvgFallbackReason::UnsafeStructure);
    }
    if !is_kept_element(node) {
        return Ok(());
    }

    let local_name = node.tag_name().name();
    if is_leaf_non_rendering_element(local_name) {
        return Ok(());
    }

    let mut node_edges: Vec<(NodeId, usize)> = Vec::new();
    let mut layer1_urls: [Vec<NodeId>; NUM_INHERITABLE_SLOTS] = Default::default();
    let mut layer1_overrides_parent = [false; NUM_INHERITABLE_SLOTS];
    let mut layer1_inherited = [false; NUM_INHERITABLE_SLOTS];
    let mut layer1_context_paint = [false; 2];
    let mut css_urls: [Vec<NodeId>; NUM_INHERITABLE_SLOTS] = Default::default();
    let mut css_important_url = [false; NUM_INHERITABLE_SLOTS];
    let mut css_inherited = [false; NUM_INHERITABLE_SLOTS];
    let mut css_important_inherit = [false; NUM_INHERITABLE_SLOTS];
    let mut css_context_paint = [false; 2];
    let mut css_important_context_paint = [false; 2];
    let mut style_urls: [Vec<NodeId>; NUM_INHERITABLE_SLOTS] = Default::default();
    let mut style_overrides_parent = [false; NUM_INHERITABLE_SLOTS];
    let mut style_overrides_lower = [false; NUM_INHERITABLE_SLOTS];
    let mut style_inherited = [false; NUM_INHERITABLE_SLOTS];
    let mut style_context_paint = [false; 2];
    let mut self_direct: [Vec<NodeId>; NUM_DIRECT_SLOTS] = Default::default();
    let mut inherits_direct = [false; NUM_DIRECT_SLOTS];
    let mut extra_edges: Vec<NodeId> = Vec::new();

    let mut use_target_node: Option<Node<'a, 'a>> = None;
    if let Some(target_id) = extract_href_fragment(node, Some(id_map))
        && let Some(&target_node) = id_map.get(target_id)
    {
        if local_name == "use" {
            use_target_node = Some(target_node);
        }
        push_ref_edge(
            &mut node_edges,
            target_node.id(),
            1,
            &mut ctx.total_ref_edges,
        )?;
    }

    // Layer 1: Unprefixed XML presentation attributes (inline `style` is deferred to Layer 3).
    for attr in node.attributes() {
        if attr.namespace().is_some() {
            continue;
        }
        let attr_name = attr.name();
        let attr_val = attr.value();
        if !is_allowed_attribute(local_name, attr_name, attr_val) || attr_name == "style" {
            continue;
        }
        let needs_css_check = attribute_needs_css_check(attr_name, attr_val);
        if needs_css_check && !is_safe_non_style_attr(attr_val) {
            continue;
        }
        let trimmed = trim_css_ascii(attr_val);
        let urls = if needs_css_check {
            extract_url_fragment_ids(attr_val)
        } else {
            Vec::new()
        };

        let inh_slots = inheritable_slots_for_name(attr_name);
        if !inh_slots.is_empty() {
            let xml_recognized = is_exact_lowercase_xml_inheritable_prop(attr_name);
            if attr_val.trim().eq_ignore_ascii_case("inherit") {
                for &slot in inh_slots {
                    layer1_inherited[slot as usize] = true;
                }
            } else if is_context_paint_value(attr_val) {
                for &slot in inh_slots {
                    let idx = slot as usize;
                    if idx < 2 {
                        layer1_context_paint[idx] = true;
                    }
                    if xml_recognized {
                        layer1_overrides_parent[idx] = true;
                    }
                }
            } else if !urls.is_empty() {
                for &slot in inh_slots {
                    let idx = slot as usize;
                    if xml_recognized {
                        layer1_overrides_parent[idx] = true;
                    }
                    for frag in &urls {
                        if let Some(&target_node) = id_map.get(*frag) {
                            push_bounded_target(&mut layer1_urls[idx], target_node.id())?;
                        }
                    }
                }
            } else if !trimmed.is_empty() && xml_recognized {
                for &slot in inh_slots {
                    layer1_overrides_parent[slot as usize] = true;
                }
            }
            continue;
        }

        if let Some(dslot) = direct_slot_for_name(attr_name) {
            let d_idx = dslot as usize;
            if attr_val.trim().eq_ignore_ascii_case("inherit") {
                inherits_direct[d_idx] = true;
                for &target_id in &parent_direct[d_idx] {
                    push_bounded_target(&mut self_direct[d_idx], target_id)?;
                }
            }
            for frag in urls {
                if let Some(&target_node) = id_map.get(frag) {
                    push_bounded_target(&mut self_direct[d_idx], target_node.id())?;
                }
            }
            continue;
        }

        for frag in urls {
            if let Some(&target_node) = id_map.get(frag) {
                extra_edges.push(target_node.id());
            }
        }
    }

    // Layer 2: Matching `<style>` CSS rules (using unprefixed `class` and winning `id` only).
    let classes: Vec<&str> = unprefixed_attr(node, "class")
        .map(|raw| raw.split_ascii_whitespace().collect())
        .unwrap_or_default();
    let effective_id = unprefixed_attr(node, "id")
        .filter(|id| id_map.get(id).is_some_and(|n| n.id() == node.id()));
    let mut matched_css = Vec::new();
    css_index.collect_matching(
        local_name,
        &classes,
        effective_id,
        &mut ctx.total_css_matches,
        &mut matched_css,
    )?;
    for effect in matched_css {
        match effect {
            CssRuleEffect::Url {
                target_id,
                prop,
                important,
            } => {
                let Some(&target_node) = id_map.get(target_id.as_str()) else {
                    continue;
                };
                match prop {
                    CssRefProp::Inheritable(slot) => {
                        let idx = *slot as usize;
                        push_bounded_target(&mut css_urls[idx], target_node.id())?;
                        if *important {
                            css_important_url[idx] = true;
                        }
                    }
                    CssRefProp::Direct(dslot) => {
                        push_bounded_target(&mut self_direct[*dslot as usize], target_node.id())?;
                    }
                    CssRefProp::AnyElement => {
                        extra_edges.push(target_node.id());
                    }
                }
            }
            CssRuleEffect::Inherit { prop, important } => match prop {
                CssRefProp::Inheritable(slot) => {
                    let idx = *slot as usize;
                    css_inherited[idx] = true;
                    if *important {
                        css_important_inherit[idx] = true;
                    }
                }
                CssRefProp::Direct(dslot) => {
                    let d_idx = *dslot as usize;
                    inherits_direct[d_idx] = true;
                    for &target_id in &parent_direct[d_idx] {
                        push_bounded_target(&mut self_direct[d_idx], target_id)?;
                    }
                }
                CssRefProp::AnyElement => {}
            },
            CssRuleEffect::ContextPaint { slot, important } => {
                let idx = *slot as usize;
                if idx < 2 {
                    css_context_paint[idx] = true;
                    if *important {
                        css_important_context_paint[idx] = true;
                    }
                }
            }
        }
    }

    // Layer 3: Canonicalized inline `style="..."` declarations (guaranteed to match
    // what `serialize_node` emits and what `simplecss::DeclarationTokenizer` parses).
    if let Some(canonical_style) = validated_css.inline_styles.get(&node.id()) {
        let parsed = parse_simplecss_declarations(canonical_style, None)?;
        let mut saw_url_in_style = [false; NUM_INHERITABLE_SLOTS];
        let mut saw_inherit_in_style = [false; NUM_INHERITABLE_SLOTS];

        for decl in parsed.declarations {
            let css_recognized = is_exact_lowercase_css_inheritable_prop(decl.name);
            let urls = extract_url_fragment_ids(decl.value);
            let inh_slots = inheritable_slots_for_name(decl.name);

            if !inh_slots.is_empty() {
                if decl.value.eq_ignore_ascii_case("inherit") {
                    for &slot in inh_slots {
                        let idx = slot as usize;
                        style_inherited[idx] = true;
                        saw_inherit_in_style[idx] = true;
                        style_overrides_parent[idx] = false;
                        if css_recognized {
                            style_overrides_lower[idx] = true;
                        }
                    }
                } else if is_context_paint_value(decl.value) {
                    for &slot in inh_slots {
                        let idx = slot as usize;
                        if idx < 2 {
                            style_context_paint[idx] = true;
                        }
                        if css_recognized && !saw_url_in_style[idx] && !saw_inherit_in_style[idx] {
                            style_overrides_parent[idx] = true;
                            style_overrides_lower[idx] = true;
                        }
                    }
                } else if !urls.is_empty() {
                    for &slot in inh_slots {
                        let idx = slot as usize;
                        saw_url_in_style[idx] = true;
                        if css_recognized {
                            if !saw_inherit_in_style[idx] {
                                style_overrides_parent[idx] = true;
                            }
                            style_overrides_lower[idx] = true;
                        }
                        for frag in &urls {
                            if let Some(&target_node) = id_map.get(*frag) {
                                push_bounded_target(&mut style_urls[idx], target_node.id())?;
                            }
                        }
                    }
                } else if !decl.value.is_empty() && css_recognized {
                    for &slot in inh_slots {
                        let idx = slot as usize;
                        let saw_cf = idx < 2 && style_context_paint[idx];
                        if !saw_url_in_style[idx] && !saw_inherit_in_style[idx] && !saw_cf {
                            style_overrides_parent[idx] = true;
                            style_overrides_lower[idx] = true;
                        }
                    }
                }
                continue;
            }

            if let Some(dslot) = direct_slot_for_name(decl.name) {
                let d_idx = dslot as usize;
                if decl.value.eq_ignore_ascii_case("inherit") {
                    inherits_direct[d_idx] = true;
                    for &target_id in &parent_direct[d_idx] {
                        push_bounded_target(&mut self_direct[d_idx], target_id)?;
                    }
                }
                for frag in urls {
                    if let Some(&target_node) = id_map.get(frag) {
                        push_bounded_target(&mut self_direct[d_idx], target_node.id())?;
                    }
                }
                continue;
            }

            for frag in urls {
                if let Some(&target_node) = id_map.get(frag) {
                    extra_edges.push(target_node.id());
                }
            }
        }
    }

    if inherits_direct.iter().any(|&v| v) {
        ctx.node_inherits_direct.insert(node.id(), inherits_direct);
    }

    // Combine cascade layers conservatively so our target sets are always a superset of `usvg`.
    // Note: `layer1_inherited` / `css_inherited` always keep `inherits_parent = true` because
    // `usvg`'s `resolve_inherit` copies an ancestor's `important: true` flag onto the node,
    // which then outranks even inline `style="..."` declarations.
    let mut child_inherited: [Vec<NodeId>; NUM_INHERITABLE_SLOTS] = Default::default();
    let mut own_inheritable: [Vec<NodeId>; NUM_INHERITABLE_SLOTS] = Default::default();
    let mut child_context_paint = [false; 2];
    for idx in 0..NUM_INHERITABLE_SLOTS {
        let inherits_parent = if style_inherited[idx]
            || css_important_inherit[idx]
            || css_inherited[idx]
            || layer1_inherited[idx]
        {
            true
        } else if style_overrides_parent[idx] {
            false
        } else {
            !layer1_overrides_parent[idx]
        };

        if inherits_parent {
            for &target_id in &parent_inherited[idx] {
                push_bounded_target(&mut child_inherited[idx], target_id)?;
            }
            if idx < 2 && parent_context_paint[idx] {
                child_context_paint[idx] = true;
            }
        }

        if !style_overrides_lower[idx] {
            for &target_id in &layer1_urls[idx] {
                push_bounded_target(&mut child_inherited[idx], target_id)?;
                push_bounded_target(&mut own_inheritable[idx], target_id)?;
            }
            if idx < 2 && layer1_context_paint[idx] {
                child_context_paint[idx] = true;
            }
        }
        if css_important_url[idx] || !style_overrides_lower[idx] {
            for &target_id in &css_urls[idx] {
                push_bounded_target(&mut child_inherited[idx], target_id)?;
                push_bounded_target(&mut own_inheritable[idx], target_id)?;
            }
        }
        if idx < 2
            && (css_important_context_paint[idx] || !style_overrides_lower[idx])
            && css_context_paint[idx]
        {
            child_context_paint[idx] = true;
        }
        for &target_id in &style_urls[idx] {
            push_bounded_target(&mut child_inherited[idx], target_id)?;
            push_bounded_target(&mut own_inheritable[idx], target_id)?;
        }
        if idx < 2 && style_context_paint[idx] {
            child_context_paint[idx] = true;
        }
    }

    let context_paint_slot_count =
        usize::from(child_context_paint[0]) + usize::from(child_context_paint[1]);
    if context_paint_slot_count > 0 {
        if local_name == "use" {
            ctx.use_context_paint_slots
                .insert(node.id(), context_paint_slot_count);
        } else if is_paint_receiving_leaf(local_name) {
            ctx.leaf_context_paint_slots
                .insert(node.id(), context_paint_slot_count);
        }
    }

    if local_name == "use" {
        // Defer `<use>` paint/marker/mask/clip-path edge multiplication until Phase 2,
        // once `node_inherits_direct` and inherited context-paint maps are populated for
        // forward-referenced targets across the entire document.
        ctx.use_records.push(UseEdgeRecord {
            node_id: node.id(),
            target_node_id: use_target_node.map(|n| n.id()),
            child_inherited: child_inherited.clone(),
            self_direct: self_direct.clone(),
        });
    } else if is_paint_receiving_leaf(local_name) {
        let mid_slot_idx = InheritableSlot::MarkerMid as usize;
        let mut mid_edge_indices = Vec::new();

        for (idx, targets) in child_inherited.iter().enumerate() {
            for &target_id in targets {
                let edge_idx =
                    push_ref_edge(&mut node_edges, target_id, 1, &mut ctx.total_ref_edges)?;
                if idx == mid_slot_idx {
                    mid_edge_indices.push(edge_idx);
                }
            }
        }
        if !mid_edge_indices.is_empty() {
            ctx.shape_mid_records.push((node.id(), mid_edge_indices));
        }
        for targets in &self_direct {
            for &target_id in targets {
                push_ref_edge(&mut node_edges, target_id, 1, &mut ctx.total_ref_edges)?;
            }
        }

        if is_markerable_shape(local_name) {
            let mut paint_targets = Vec::new();
            for slot in [InheritableSlot::Fill, InheritableSlot::Stroke] {
                for &tid in &child_inherited[slot as usize] {
                    if !paint_targets.contains(&tid) {
                        paint_targets.push(tid);
                    }
                }
            }
            if !paint_targets.is_empty() {
                let mut marker_refs = Vec::new();
                for slot in [
                    InheritableSlot::MarkerStart,
                    InheritableSlot::MarkerMid,
                    InheritableSlot::MarkerEnd,
                ] {
                    let is_mid = slot == InheritableSlot::MarkerMid;
                    for &mid in &child_inherited[slot as usize] {
                        marker_refs.push((mid, is_mid));
                    }
                }
                if !marker_refs.is_empty() {
                    ctx.shape_context_checks.push(ShapeContextPaintRecord {
                        node_id: node.id(),
                        paint_targets,
                        marker_refs,
                    });
                }
            }
        }
    } else if !is_non_rendering_element(local_name) {
        for targets in &own_inheritable {
            for &target_id in targets {
                push_ref_edge(&mut node_edges, target_id, 1, &mut ctx.total_ref_edges)?;
            }
        }
        for targets in &self_direct {
            for &target_id in targets {
                push_ref_edge(&mut node_edges, target_id, 1, &mut ctx.total_ref_edges)?;
            }
        }
    }

    if !extra_edges.is_empty() {
        let mut seen_extra: HashSet<NodeId> = HashSet::new();
        for target_id in extra_edges {
            if seen_extra.insert(target_id) {
                push_ref_edge(&mut node_edges, target_id, 1, &mut ctx.total_ref_edges)?;
            }
        }
    }

    if !node_edges.is_empty() {
        ctx.refs.insert(node.id(), node_edges);
    }

    for child in node.children() {
        if child.is_element() {
            collect_node_references(
                child,
                id_map,
                css_index,
                validated_css,
                &child_inherited,
                child_context_paint,
                &self_direct,
                depth + 1,
                ctx,
            )?;
        }
    }
    Ok(())
}

/// Phase 2: Resolves multiplicative reference weights, full-graph viewport bounds,
/// arc-subdivision weights, and `context-fill`/`context-stroke` clone multiplicity
/// in four ordered sub-phases:
///
/// - **Pass A**: Insert all base `<use>` `fill`/`stroke`, `marker-*`, and
///   `mask`/`clip-path` edges into `ctx.refs` across the entire document first so
///   forward-referenced nested `<use>` chains have complete outgoing edges.
/// - **Pass B**: Propagate viewport bounds over DOM parent->child edges **plus all
///   resolved `ctx.refs` edges** (`<use>`, `mask`, `clip-path`, `<pattern>`,
///   `marker-*`, `href`), rejecting cycles and compounding viewports `> MAX_SVG_DIMENSION`.
/// - **Pass C**: Evaluate `estimate_shape_arc_cubics`, shape `marker-mid` counts,
///   and `<use>` `marker-mid` counts using each node's resolved active viewport.
/// - **Pass D**: Evaluate `estimate_context_paint_count` across the finalized
///   reference graph for `<use>` elements and marked shapes, adding the resulting
///   `context-fill`/`context-stroke` clone multiplicity to their paint edges.
fn finalize_use_and_context_edges<'a>(
    doc: &'a Document<'a>,
    nodes: &[Node<'a, 'a>],
    root_viewport_dim: f64,
    root_origin_abs: f64,
    root_origin_is_exact_int: bool,
    id_map: &HashMap<&'a str, Node<'a, 'a>>,
    ctx: &mut RefCollectCtx,
) -> Result<(), SvgFallbackReason> {
    const CAP: usize = MAX_SVG_EXPANDED_NODES + 1;

    let mut paint_shape_memo: HashMap<NodeId, usize> = HashMap::new();
    let mut marker_shape_memo: HashMap<NodeId, usize> = HashMap::new();
    let mut mid_memo: HashMap<NodeId, usize> = HashMap::new();
    let mut direct_inherit_memos: [HashMap<NodeId, usize>; NUM_DIRECT_SLOTS] = Default::default();
    let has_context_paint =
        !ctx.leaf_context_paint_slots.is_empty() || !ctx.use_context_paint_slots.is_empty();

    struct PendingUsePostViewport {
        record: UseEdgeRecord,
        marker_shape_mult: usize,
        mid_edge_indices: Vec<usize>,
        mid_mult: usize,
        needs_context_check: bool,
    }
    let mut pending_uses: Vec<PendingUsePostViewport> = Vec::new();

    // Pass A: Populate all `<use>` reference edges across the entire document first
    // (using placeholder `1` for `marker-mid` edges until viewport bounds are resolved).
    let use_records = std::mem::take(&mut ctx.use_records);
    for record in use_records {
        let target_node = record.target_node_id.and_then(|id| doc.get_node(id));

        let has_paint = !record.child_inherited[InheritableSlot::Fill as usize].is_empty()
            || !record.child_inherited[InheritableSlot::Stroke as usize].is_empty();
        let has_end_marker = !record.child_inherited[InheritableSlot::MarkerStart as usize]
            .is_empty()
            || !record.child_inherited[InheritableSlot::MarkerEnd as usize].is_empty();
        let has_mid_marker =
            !record.child_inherited[InheritableSlot::MarkerMid as usize].is_empty();

        let paint_mult = if has_paint {
            if let Some(target) = target_node {
                estimate_use_paint_shape_count(target, id_map, &mut paint_shape_memo)
            } else {
                1
            }
        } else {
            1
        };
        let marker_shape_mult = if has_end_marker {
            if let Some(target) = target_node {
                estimate_use_marker_shape_count(target, id_map, &mut marker_shape_memo)
            } else {
                1
            }
        } else {
            1
        };

        let mut mid_edge_indices = Vec::new();
        let node_edges = ctx.refs.entry(record.node_id).or_default();
        for (idx, targets) in record.child_inherited.iter().enumerate() {
            let mult = match idx {
                0 | 1 => paint_mult,
                2 | 4 => marker_shape_mult,
                _ => 1,
            };
            for &target_id in targets {
                let edge_idx =
                    push_ref_edge(node_edges, target_id, mult, &mut ctx.total_ref_edges)?;
                if idx == InheritableSlot::MarkerMid as usize {
                    mid_edge_indices.push(edge_idx);
                }
            }
        }

        for (d_idx, targets) in record.self_direct.iter().enumerate() {
            if targets.is_empty() {
                continue;
            }
            let inherited_count = if let Some(target) = target_node {
                estimate_use_direct_inherit_count(
                    target,
                    d_idx,
                    id_map,
                    &ctx.node_inherits_direct,
                    &mut direct_inherit_memos[d_idx],
                )
            } else {
                0
            };
            let mult = 1usize.saturating_add(inherited_count).min(CAP);
            for &target_id in targets {
                push_ref_edge(node_edges, target_id, mult, &mut ctx.total_ref_edges)?;
            }
        }

        let needs_context_check = has_context_paint && has_paint;
        if has_mid_marker || needs_context_check {
            pending_uses.push(PendingUsePostViewport {
                record,
                marker_shape_mult,
                mid_edge_indices,
                mid_mult: 1,
                needs_context_check,
            });
        }
    }

    // Pass B: Propagate viewport bounds across DOM parent->child edges PLUS all
    // resolved `ctx.refs` edges (`<use>`, `mask`, `clip-path`, `<pattern>`, `marker-*`).
    let node_viewport_dims = compute_viewport_bounds(
        nodes,
        &ctx.node_font_sizes,
        root_viewport_dim,
        root_origin_abs,
        root_origin_is_exact_int,
        &ctx.refs,
    )?;

    // Pass C: Evaluate shape arc-cubic weights and `marker-mid` multiplicities
    // using each element's finalized active viewport bound.
    for &node in nodes {
        let local_name = node.tag_name().name();
        if is_leaf_non_rendering_element(local_name) {
            continue;
        }
        let node_font_size = ctx.font_size_for(node.id());
        let node_vp = node_viewport_dims
            .get(&node.id())
            .copied()
            .unwrap_or(root_viewport_dim);
        let arc_cubics = estimate_shape_arc_cubics(node, node_font_size, node_vp);
        if arc_cubics > MAX_SVG_EXPANDED_NODES {
            return Err(SvgFallbackReason::UnsafeStructure);
        }
        if arc_cubics > 16 {
            ctx.node_extra_arc_weight.insert(node.id(), arc_cubics - 16);
        }
    }

    let mut shape_mid_mults: HashMap<NodeId, usize> = HashMap::new();
    let shape_mid_records = std::mem::take(&mut ctx.shape_mid_records);
    for (shape_id, edge_indices) in shape_mid_records {
        let Some(shape_node) = doc.get_node(shape_id) else {
            continue;
        };
        let node_font_size = ctx.font_size_for(shape_id);
        let node_vp = node_viewport_dims
            .get(&shape_id)
            .copied()
            .unwrap_or(root_viewport_dim);
        let mid_mult = estimate_marker_mid_count(shape_node, node_font_size, node_vp);
        shape_mid_mults.insert(shape_id, mid_mult);
        if let Some(edges) = ctx.refs.get_mut(&shape_id) {
            for edge_idx in edge_indices {
                if let Some(edge) = edges.get_mut(edge_idx) {
                    edge.1 = mid_mult;
                }
            }
        }
    }

    for pending in &mut pending_uses {
        if pending.mid_edge_indices.is_empty() {
            continue;
        }
        let mid_mult = if let Some(target) = pending
            .record
            .target_node_id
            .and_then(|id| doc.get_node(id))
        {
            estimate_use_mid_count(
                target,
                id_map,
                &ctx.node_font_sizes,
                &node_viewport_dims,
                root_viewport_dim,
                &mut mid_memo,
            )
        } else {
            1
        };
        pending.mid_mult = mid_mult;
        if let Some(edges) = ctx.refs.get_mut(&pending.record.node_id) {
            for &edge_idx in &pending.mid_edge_indices {
                if let Some(edge) = edges.get_mut(edge_idx) {
                    edge.1 = mid_mult;
                }
            }
        }
    }

    // Pass D: Evaluate `context-fill`/`context-stroke` clone multiplicity on the
    // now-complete reference graph (including forward-referenced nested `<use>`+`<marker>`).
    if has_context_paint {
        let mut context_paint_memo: HashMap<NodeId, usize> = HashMap::new();

        for pending in pending_uses {
            if !pending.needs_context_check {
                continue;
            }
            let mut extra_cf = 0usize;
            if let Some(target) = pending
                .record
                .target_node_id
                .and_then(|id| doc.get_node(id))
            {
                let target_cf = estimate_context_paint_count(
                    target,
                    id_map,
                    &ctx.refs,
                    &ctx.leaf_context_paint_slots,
                    &ctx.use_context_paint_slots,
                    &mut paint_shape_memo,
                    &mut context_paint_memo,
                );
                extra_cf = extra_cf.saturating_add(target_cf).min(CAP);
            }

            for slot in [
                InheritableSlot::MarkerStart,
                InheritableSlot::MarkerMid,
                InheritableSlot::MarkerEnd,
            ] {
                let m_mult = if slot == InheritableSlot::MarkerMid {
                    pending.mid_mult
                } else {
                    pending.marker_shape_mult
                };
                for &mid in &pending.record.child_inherited[slot as usize] {
                    if let Some(marker_node) = doc.get_node(mid) {
                        let cf = estimate_context_paint_count(
                            marker_node,
                            id_map,
                            &ctx.refs,
                            &ctx.leaf_context_paint_slots,
                            &ctx.use_context_paint_slots,
                            &mut paint_shape_memo,
                            &mut context_paint_memo,
                        );
                        extra_cf = extra_cf.saturating_add(m_mult.saturating_mul(cf)).min(CAP);
                    }
                }
            }

            for &mask_id in &pending.record.self_direct[DirectSlot::Mask as usize] {
                if let Some(mask_node) = doc.get_node(mask_id)
                    && mask_node.tag_name().name() == "mask"
                {
                    let cf = estimate_context_paint_count(
                        mask_node,
                        id_map,
                        &ctx.refs,
                        &ctx.leaf_context_paint_slots,
                        &ctx.use_context_paint_slots,
                        &mut paint_shape_memo,
                        &mut context_paint_memo,
                    );
                    extra_cf = extra_cf.saturating_add(cf).min(CAP);
                }
            }

            if extra_cf > 0 {
                let mut paint_targets = Vec::new();
                for slot in [InheritableSlot::Fill, InheritableSlot::Stroke] {
                    for &tid in &pending.record.child_inherited[slot as usize] {
                        if !paint_targets.contains(&tid) {
                            paint_targets.push(tid);
                        }
                    }
                }
                let node_edges = ctx.refs.entry(pending.record.node_id).or_default();
                for paint_id in paint_targets {
                    if let Some((_, mult)) = node_edges.iter_mut().find(|(id, _)| *id == paint_id) {
                        *mult = mult.saturating_add(extra_cf).min(CAP);
                    } else {
                        push_ref_edge(node_edges, paint_id, extra_cf, &mut ctx.total_ref_edges)?;
                    }
                }
            }
        }

        let shape_checks = std::mem::take(&mut ctx.shape_context_checks);
        for record in shape_checks {
            let shape_mid_mult = shape_mid_mults.get(&record.node_id).copied().unwrap_or(1);
            let mut extra_cf = 0usize;
            for &(marker_id, is_mid) in &record.marker_refs {
                let marker_mult = if is_mid { shape_mid_mult } else { 1 };
                if let Some(marker_node) = doc.get_node(marker_id) {
                    let cf = estimate_context_paint_count(
                        marker_node,
                        id_map,
                        &ctx.refs,
                        &ctx.leaf_context_paint_slots,
                        &ctx.use_context_paint_slots,
                        &mut paint_shape_memo,
                        &mut context_paint_memo,
                    );
                    extra_cf = extra_cf
                        .saturating_add(marker_mult.saturating_mul(cf))
                        .min(CAP);
                }
            }
            if extra_cf > 0 {
                let node_edges = ctx.refs.entry(record.node_id).or_default();
                for &paint_id in &record.paint_targets {
                    if let Some((_, mult)) = node_edges.iter_mut().find(|(id, _)| *id == paint_id) {
                        *mult = mult.saturating_add(extra_cf).min(CAP);
                    } else {
                        push_ref_edge(node_edges, paint_id, extra_cf, &mut ctx.total_ref_edges)?;
                    }
                }
            }
        }
    }

    Ok(())
}

/// Computes an upper bound on cubic Bezier segments emitted by
/// `kurbo::Arc::to_cubic_beziers(0.1)` for `quarter_arcs` quarter-ellipses of
/// radius `max_radius` (matching `usvg::parser::shapes` and
/// `svgtypes::SimplifyingPathParser`).
fn estimate_arc_cubics(max_radius: f64, quarter_arcs: usize) -> usize {
    const CAP: usize = MAX_SVG_EXPANDED_NODES + 1;
    if quarter_arcs == 0 {
        return 0;
    }
    if !max_radius.is_finite() || max_radius < 0.0 {
        return CAP;
    }
    let scaled_err = max_radius / 0.1;
    if !scaled_err.is_finite() {
        return CAP;
    }
    let n_err = (1.1163 * scaled_err).powf(1.0 / 6.0).max(4.0);
    if !n_err.is_finite() || n_err >= CAP as f64 {
        return CAP;
    }
    let per_quarter = (n_err * 0.25).ceil().max(1.0);
    let total = (per_quarter * quarter_arcs as f64).ceil();
    if !total.is_finite() || total >= CAP as f64 {
        CAP
    } else {
        (total as usize).min(CAP)
    }
}

fn convert_svg_length_upper_bound(
    n: f64,
    unit: SvgLengthUnit,
    font_size: f64,
    viewport_dim: f64,
) -> f64 {
    let factor = match unit {
        SvgLengthUnit::None | SvgLengthUnit::Px => 1.0,
        SvgLengthUnit::Em | SvgLengthUnit::Ex => f64_max_fail_closed(font_size, 16.0),
        SvgLengthUnit::In => 96.0,
        SvgLengthUnit::Cm => 96.0 / 2.54,
        SvgLengthUnit::Mm => 96.0 / 25.4,
        SvgLengthUnit::Pt => 96.0 / 72.0,
        SvgLengthUnit::Pc => 16.0,
        SvgLengthUnit::Percent => {
            if viewport_dim.is_finite() {
                viewport_dim / 100.0
            } else {
                f64::INFINITY
            }
        }
    };
    if !factor.is_finite() {
        return f64::INFINITY;
    }
    let res = n * factor;
    if res.is_finite() { res } else { f64::INFINITY }
}

/// Parses an SVG length attribute matching `svgtypes::Length::from_str` (`v0.16.2`,
/// `src/length.rs:71-129`) byte-for-byte into `(positive_user_unit_upper_bound, is_relative)`,
/// returning `None` when missing, unparseable, negative, or zero (matching
/// `usvg::parser::shapes::resolve_rx_ry`), and `f64::INFINITY` on unit-scaling overflow.
fn parse_positive_arc_length_with_rel(
    raw: &str,
    font_size: f64,
    viewport_dim: f64,
) -> Option<(f64, bool)> {
    let (v, unit) = parse_svg_length_exact(raw)?;
    if v.is_sign_negative() || v == 0.0 {
        return None;
    }
    Some((
        convert_svg_length_upper_bound(v, unit, font_size, viewport_dim),
        unit.is_relative(),
    ))
}

/// Parses an SVG length attribute into a positive user-unit upper bound matching
/// `svgtypes::Length::from_str` (`v0.16.2`, `src/length.rs:71-129`) byte-for-byte.
fn parse_positive_arc_length(raw: &str, font_size: f64, viewport_dim: f64) -> Option<f64> {
    parse_positive_arc_length_with_rel(raw, font_size, viewport_dim).map(|(v, _)| v)
}

/// Parses the magnitude of a potentially negative SVG coordinate length (`cx`, `cy`,
/// `x`, `y`) matching `svgtypes::Length::from_str`, returning `(abs_upper_bound, is_exact_int)`.
fn parse_abs_coord_length_with_exact_int(
    raw: &str,
    font_size: f64,
    viewport_dim: f64,
) -> Option<(f64, bool)> {
    let (v, unit) = parse_svg_length_exact(raw)?;
    let mag = v.abs();
    if mag == 0.0 {
        return None;
    }
    let converted = convert_svg_length_upper_bound(mag, unit, font_size, viewport_dim);
    let is_exact_int = matches!(
        unit,
        SvgLengthUnit::None | SvgLengthUnit::Px | SvgLengthUnit::In | SvgLengthUnit::Pc
    ) && converted.is_finite()
        && converted.fract() == 0.0;
    Some((converted, is_exact_int))
}

/// Parses the magnitude of a potentially negative SVG coordinate length (`cx`, `cy`,
/// `x`, `y`) matching `svgtypes::Length::from_str` to bound `f32` quantization drift
/// in `usvg::parser::shapes`.
fn parse_abs_coord_length(raw: &str, font_size: f64, viewport_dim: f64) -> Option<f64> {
    parse_abs_coord_length_with_exact_int(raw, font_size, viewport_dim).map(|(v, _)| v)
}

/// Applies `f32` quantization-drift scaling for `usvg::parser::shapes` arcs
/// (`ellipse_to_path` / `convert_rect`), where huge `cx`/`cy`/`x`/`y` coordinates
/// paired with tiny `rx`/`ry` (`~2e-5`) can introduce `~coord_scale * f32::EPSILON`
/// endpoint error that `kurbo::Arc::from_svg_arc` amplifies by `drift / min_r`.
fn scale_shape_radius_for_f32_drift(
    rx: f64,
    ry: f64,
    coord_scale: f64,
    has_relative_dim: bool,
) -> f64 {
    let max_r = f64_max_fail_closed(rx, ry);
    if !max_r.is_finite() || !coord_scale.is_finite() {
        return f64::INFINITY;
    }
    let mut min_r = rx.min(ry);
    if min_r > 1e-5 {
        // When coordinates exceed normal viewport range and a radius/dimension used a
        // relative unit (`%`/`em`/`ex`), monotonic upper bounds on `font_size` and
        // `viewport_dim` can overestimate `min_r`; clamp `min_r` down to the `kurbo`
        // straight-line threshold (`1e-5`) to preserve upper-bound soundness.
        if has_relative_dim && coord_scale > f64::from(MAX_SVG_DIMENSION) {
            min_r = min_r.min(1.0001e-5);
        }
        let f32_drift = coord_scale * 1e-6;
        if !f32_drift.is_finite() {
            return f64::INFINITY;
        }
        let scale = (f32_drift / min_r).max(1.0);
        let eff_r = max_r * scale;
        if eff_r.is_finite() {
            eff_r
        } else {
            f64::INFINITY
        }
    } else {
        max_r
    }
}

/// Estimates the total cubic Bezier segments produced by arc conversion on `node`
/// so extreme radii (`r="1e30"`, `A 1e22 2e-5 ...`) are bounded even without markers.
fn estimate_shape_arc_cubics(node: Node<'_, '_>, font_size: f64, viewport_dim: f64) -> usize {
    match node.tag_name().name() {
        "circle" => {
            let Some((r, r_rel)) = validated_unprefixed_attr(node, "r")
                .and_then(|v| parse_positive_arc_length_with_rel(v, font_size, viewport_dim))
            else {
                return 0;
            };
            let cx_abs = validated_unprefixed_attr(node, "cx")
                .and_then(|v| parse_abs_coord_length(v, font_size, viewport_dim))
                .unwrap_or(0.0);
            let cy_abs = validated_unprefixed_attr(node, "cy")
                .and_then(|v| parse_abs_coord_length(v, font_size, viewport_dim))
                .unwrap_or(0.0);
            let coord_scale = f64_max_fail_closed(f64_max_fail_closed(cx_abs, cy_abs), r);
            let eff_r = scale_shape_radius_for_f32_drift(r, r, coord_scale, r_rel);
            estimate_arc_cubics(eff_r, 4)
        }
        "ellipse" => {
            let rx = validated_unprefixed_attr(node, "rx")
                .and_then(|v| parse_positive_arc_length_with_rel(v, font_size, viewport_dim));
            let ry = validated_unprefixed_attr(node, "ry")
                .and_then(|v| parse_positive_arc_length_with_rel(v, font_size, viewport_dim));
            let (rx_val, ry_val, has_rel) = match (rx, ry) {
                (None, None) => return 0,
                (Some((x, rx_rel)), None) => (x, x, rx_rel),
                (None, Some((y, ry_rel))) => (y, y, ry_rel),
                (Some((x, rx_rel)), Some((y, ry_rel))) => (x, y, rx_rel || ry_rel),
            };
            let cx_abs = validated_unprefixed_attr(node, "cx")
                .and_then(|v| parse_abs_coord_length(v, font_size, viewport_dim))
                .unwrap_or(0.0);
            let cy_abs = validated_unprefixed_attr(node, "cy")
                .and_then(|v| parse_abs_coord_length(v, font_size, viewport_dim))
                .unwrap_or(0.0);
            let coord_scale = f64_max_fail_closed(
                f64_max_fail_closed(cx_abs, cy_abs),
                f64_max_fail_closed(rx_val, ry_val),
            );
            let eff_r = scale_shape_radius_for_f32_drift(rx_val, ry_val, coord_scale, has_rel);
            estimate_arc_cubics(eff_r, 4)
        }
        "rect" => {
            // Match `usvg::parser::shapes::resolve_rx_ry`: negative, zero, or unparseable
            // `rx`/`ry` is treated as absent (`None`), copying the other radius before
            // clamping to `width / 2` and `height / 2`.
            let rx = validated_unprefixed_attr(node, "rx")
                .and_then(|v| parse_positive_arc_length_with_rel(v, font_size, viewport_dim));
            let ry = validated_unprefixed_attr(node, "ry")
                .and_then(|v| parse_positive_arc_length_with_rel(v, font_size, viewport_dim));
            let (mut rx_val, mut ry_val, mut has_rel) = match (rx, ry) {
                (None, None) => return 0,
                (Some((x, rx_rel)), None) => (x, x, rx_rel),
                (None, Some((y, ry_rel))) => (y, y, ry_rel),
                (Some((x, rx_rel)), Some((y, ry_rel))) => (x, y, rx_rel || ry_rel),
            };
            let mut coord_scale = f64_max_fail_closed(rx_val, ry_val);
            if let Some(w_raw) = validated_unprefixed_attr(node, "width")
                && let Some((w, w_rel)) =
                    parse_positive_arc_length_with_rel(w_raw, font_size, viewport_dim)
            {
                has_rel |= w_rel;
                coord_scale = f64_max_fail_closed(coord_scale, w);
                let half_w = w * 0.5;
                if half_w.is_finite() && half_w > 0.0 {
                    rx_val = rx_val.min(half_w);
                }
            }
            if let Some(h_raw) = validated_unprefixed_attr(node, "height")
                && let Some((h, h_rel)) =
                    parse_positive_arc_length_with_rel(h_raw, font_size, viewport_dim)
            {
                has_rel |= h_rel;
                coord_scale = f64_max_fail_closed(coord_scale, h);
                let half_h = h * 0.5;
                if half_h.is_finite() && half_h > 0.0 {
                    ry_val = ry_val.min(half_h);
                }
            }
            let x_abs = validated_unprefixed_attr(node, "x")
                .and_then(|v| parse_abs_coord_length(v, font_size, viewport_dim))
                .unwrap_or(0.0);
            let y_abs = validated_unprefixed_attr(node, "y")
                .and_then(|v| parse_abs_coord_length(v, font_size, viewport_dim))
                .unwrap_or(0.0);
            coord_scale = f64_max_fail_closed(coord_scale, f64_max_fail_closed(x_abs, y_abs));
            let eff_r = scale_shape_radius_for_f32_drift(rx_val, ry_val, coord_scale, has_rel);
            estimate_arc_cubics(eff_r, 4)
        }
        "path" => validated_unprefixed_attr(node, "d").map_or(0, estimate_path_arc_cubics),
        _ => 0,
    }
}

/// Computes a conservative upper bound on the number of `marker-mid` instances
/// `usvg` will draw for `node` (at least 1 so cycle detection always stays active).
fn estimate_marker_mid_count(node: Node<'_, '_>, font_size: f64, viewport_dim: f64) -> usize {
    const CAP: usize = MAX_SVG_EXPANDED_NODES + 1;
    match node.tag_name().name() {
        "line" => 1,
        "circle" | "ellipse" => estimate_shape_arc_cubics(node, font_size, viewport_dim).max(4),
        "rect" => {
            let arc_cubics = estimate_shape_arc_cubics(node, font_size, viewport_dim);
            if arc_cubics > 0 {
                4usize.saturating_add(arc_cubics.max(4)).min(CAP)
            } else {
                4
            }
        }
        "polyline" | "polygon" => {
            let pts = validated_unprefixed_attr(node, "points").unwrap_or("");
            let (num_count, _) = scan_svg_numbers(pts);
            let verts = num_count.saturating_div(2);
            let segments = if node.tag_name().name() == "polygon" {
                verts.saturating_add(1)
            } else {
                verts
            };
            segments.saturating_sub(2).clamp(1, CAP)
        }
        "path" => {
            let d = validated_unprefixed_attr(node, "d").unwrap_or("");
            estimate_path_segments(d).saturating_sub(2).clamp(1, CAP)
        }
        _ => 1,
    }
}

/// Estimates the total reachable paint-receiving shapes/text inside a `<use>`
/// target subtree (memoized and capped at `MAX_SVG_EXPANDED_NODES + 1`).
fn estimate_use_paint_shape_count<'a>(
    node: Node<'a, 'a>,
    id_map: &HashMap<&'a str, Node<'a, 'a>>,
    memo: &mut HashMap<NodeId, usize>,
) -> usize {
    let mut visiting = HashSet::new();
    estimate_use_paint_shape_count_rec(node, id_map, memo, &mut visiting, 0).max(1)
}

fn estimate_use_paint_shape_count_rec<'a>(
    node: Node<'a, 'a>,
    id_map: &HashMap<&'a str, Node<'a, 'a>>,
    memo: &mut HashMap<NodeId, usize>,
    visiting: &mut HashSet<NodeId>,
    depth: usize,
) -> usize {
    const CAP: usize = MAX_SVG_EXPANDED_NODES + 1;
    if !is_kept_element(node) {
        return 0;
    }
    if depth > MAX_SVG_DEPTH {
        return CAP;
    }
    let node_id = node.id();
    if let Some(&cached) = memo.get(&node_id) {
        return cached;
    }
    if !visiting.insert(node_id) {
        return CAP;
    }

    let name = node.tag_name().name();
    let mut total = if is_paint_receiving_leaf(name) {
        1
    } else if name == "use" {
        if let Some(frag) = extract_href_fragment(node, Some(id_map))
            && let Some(&target) = id_map.get(frag)
        {
            estimate_use_paint_shape_count_rec(target, id_map, memo, visiting, depth + 1)
        } else {
            0
        }
    } else {
        0
    };

    if name != "style" {
        for child in node.children() {
            if child.is_element() {
                total = total
                    .saturating_add(estimate_use_paint_shape_count_rec(
                        child,
                        id_map,
                        memo,
                        visiting,
                        depth + 1,
                    ))
                    .min(CAP);
            }
        }
    }

    visiting.remove(&node_id);
    memo.insert(node_id, total);
    total
}

/// Estimates the total reachable markerable shapes inside a `<use>` target subtree
/// (memoized and capped at `MAX_SVG_EXPANDED_NODES + 1`).
fn estimate_use_marker_shape_count<'a>(
    node: Node<'a, 'a>,
    id_map: &HashMap<&'a str, Node<'a, 'a>>,
    memo: &mut HashMap<NodeId, usize>,
) -> usize {
    let mut visiting = HashSet::new();
    estimate_use_marker_shape_count_rec(node, id_map, memo, &mut visiting, 0).max(1)
}

fn estimate_use_marker_shape_count_rec<'a>(
    node: Node<'a, 'a>,
    id_map: &HashMap<&'a str, Node<'a, 'a>>,
    memo: &mut HashMap<NodeId, usize>,
    visiting: &mut HashSet<NodeId>,
    depth: usize,
) -> usize {
    const CAP: usize = MAX_SVG_EXPANDED_NODES + 1;
    if !is_kept_element(node) {
        return 0;
    }
    if depth > MAX_SVG_DEPTH {
        return CAP;
    }
    let node_id = node.id();
    if let Some(&cached) = memo.get(&node_id) {
        return cached;
    }
    if !visiting.insert(node_id) {
        return CAP;
    }

    let name = node.tag_name().name();
    let mut total = if is_markerable_shape(name) {
        1
    } else if name == "use" {
        if let Some(frag) = extract_href_fragment(node, Some(id_map))
            && let Some(&target) = id_map.get(frag)
        {
            estimate_use_marker_shape_count_rec(target, id_map, memo, visiting, depth + 1)
        } else {
            0
        }
    } else {
        0
    };

    if name != "style" {
        for child in node.children() {
            if child.is_element() {
                total = total
                    .saturating_add(estimate_use_marker_shape_count_rec(
                        child,
                        id_map,
                        memo,
                        visiting,
                        depth + 1,
                    ))
                    .min(CAP);
            }
        }
    }

    visiting.remove(&node_id);
    memo.insert(node_id, total);
    total
}

/// Estimates the total `marker-mid` vertex multiplicity across all shapes reachable
/// through a `<use>` target subtree (memoized and capped at `MAX_SVG_EXPANDED_NODES + 1`).
fn estimate_use_mid_count<'a>(
    node: Node<'a, 'a>,
    id_map: &HashMap<&'a str, Node<'a, 'a>>,
    node_font_sizes: &HashMap<NodeId, f64>,
    node_viewport_dims: &HashMap<NodeId, f64>,
    default_viewport_dim: f64,
    memo: &mut HashMap<NodeId, usize>,
) -> usize {
    let mut visiting = HashSet::new();
    estimate_use_mid_count_rec(
        node,
        id_map,
        node_font_sizes,
        node_viewport_dims,
        default_viewport_dim,
        memo,
        &mut visiting,
        0,
    )
    .max(1)
}

#[allow(clippy::too_many_arguments)]
fn estimate_use_mid_count_rec<'a>(
    node: Node<'a, 'a>,
    id_map: &HashMap<&'a str, Node<'a, 'a>>,
    node_font_sizes: &HashMap<NodeId, f64>,
    node_viewport_dims: &HashMap<NodeId, f64>,
    default_viewport_dim: f64,
    memo: &mut HashMap<NodeId, usize>,
    visiting: &mut HashSet<NodeId>,
    depth: usize,
) -> usize {
    const CAP: usize = MAX_SVG_EXPANDED_NODES + 1;
    if !is_kept_element(node) {
        return 0;
    }
    if depth > MAX_SVG_DEPTH {
        return CAP;
    }
    let node_id = node.id();
    if let Some(&cached) = memo.get(&node_id) {
        return cached;
    }
    if !visiting.insert(node_id) {
        return CAP;
    }

    let name = node.tag_name().name();
    let mut total = if is_markerable_shape(name) {
        let font_size = node_font_sizes.get(&node_id).copied().unwrap_or(16.0);
        let viewport_dim = node_viewport_dims
            .get(&node_id)
            .copied()
            .unwrap_or(default_viewport_dim);
        estimate_marker_mid_count(node, font_size, viewport_dim)
    } else if name == "use" {
        if let Some(frag) = extract_href_fragment(node, Some(id_map))
            && let Some(&target) = id_map.get(frag)
        {
            estimate_use_mid_count_rec(
                target,
                id_map,
                node_font_sizes,
                node_viewport_dims,
                default_viewport_dim,
                memo,
                visiting,
                depth + 1,
            )
        } else {
            0
        }
    } else {
        0
    };

    if name != "style" {
        for child in node.children() {
            if child.is_element() {
                total = total
                    .saturating_add(estimate_use_mid_count_rec(
                        child,
                        id_map,
                        node_font_sizes,
                        node_viewport_dims,
                        default_viewport_dim,
                        memo,
                        visiting,
                        depth + 1,
                    ))
                    .min(CAP);
            }
        }
    }

    visiting.remove(&node_id);
    memo.insert(node_id, total);
    total
}

/// Counts elements reachable from a `<use>` target along contiguous
/// `mask="inherit"` / `clip-path="inherit"` chains (including nested `<use>`
/// elements that also specify `inherit`), modeling `usvg::parse_svg_use_element`.
fn estimate_use_direct_inherit_count<'a>(
    node: Node<'a, 'a>,
    slot_idx: usize,
    id_map: &HashMap<&'a str, Node<'a, 'a>>,
    node_inherits_direct: &HashMap<NodeId, [bool; NUM_DIRECT_SLOTS]>,
    memo: &mut HashMap<NodeId, usize>,
) -> usize {
    let mut visiting = HashSet::new();
    estimate_use_direct_inherit_count_rec(
        node,
        slot_idx,
        id_map,
        node_inherits_direct,
        memo,
        &mut visiting,
        0,
    )
}

fn estimate_use_direct_inherit_count_rec<'a>(
    node: Node<'a, 'a>,
    slot_idx: usize,
    id_map: &HashMap<&'a str, Node<'a, 'a>>,
    node_inherits_direct: &HashMap<NodeId, [bool; NUM_DIRECT_SLOTS]>,
    memo: &mut HashMap<NodeId, usize>,
    visiting: &mut HashSet<NodeId>,
    depth: usize,
) -> usize {
    const CAP: usize = MAX_SVG_EXPANDED_NODES + 1;
    if !is_kept_element(node) {
        return 0;
    }
    if depth > MAX_SVG_DEPTH {
        return CAP;
    }
    let node_id = node.id();
    if !node_inherits_direct
        .get(&node_id)
        .is_some_and(|flags| flags[slot_idx])
    {
        return 0;
    }
    if let Some(&cached) = memo.get(&node_id) {
        return cached;
    }
    if !visiting.insert(node_id) {
        return CAP;
    }

    let name = node.tag_name().name();
    let mut total = 1usize;
    if name == "use"
        && let Some(frag) = extract_href_fragment(node, Some(id_map))
        && let Some(&target) = id_map.get(frag)
    {
        total = total
            .saturating_add(estimate_use_direct_inherit_count_rec(
                target,
                slot_idx,
                id_map,
                node_inherits_direct,
                memo,
                visiting,
                depth + 1,
            ))
            .min(CAP);
    }

    if name != "style" {
        for child in node.children() {
            if child.is_element() {
                total = total
                    .saturating_add(estimate_use_direct_inherit_count_rec(
                        child,
                        slot_idx,
                        id_map,
                        node_inherits_direct,
                        memo,
                        visiting,
                        depth + 1,
                    ))
                    .min(CAP);
            }
        }
    }

    visiting.remove(&node_id);
    memo.insert(node_id, total);
    total
}

/// Counts reachable paint-slot invocations of `context-fill`/`context-stroke`
/// inside a `<marker>`, `<mask>`, or `<use>` target subtree — including inherited
/// `context-fill`/`context-stroke` across DOM/CSS ancestors, `<use>` targets
/// inheriting context paint, and nested `<marker>`/`<mask>`/`<pattern>` edges —
/// so `usvg`'s `process_context_paint` pattern cloning cannot amplify exponentially.
#[allow(clippy::too_many_arguments)]
fn estimate_context_paint_count<'a>(
    node: Node<'a, 'a>,
    id_map: &HashMap<&'a str, Node<'a, 'a>>,
    refs: &HashMap<NodeId, Vec<(NodeId, usize)>>,
    leaf_context_paint_slots: &HashMap<NodeId, usize>,
    use_context_paint_slots: &HashMap<NodeId, usize>,
    paint_shape_memo: &mut HashMap<NodeId, usize>,
    memo: &mut HashMap<NodeId, usize>,
) -> usize {
    let mut visiting = HashSet::new();
    estimate_context_paint_count_rec(
        node,
        id_map,
        refs,
        leaf_context_paint_slots,
        use_context_paint_slots,
        paint_shape_memo,
        memo,
        &mut visiting,
        0,
    )
}

#[allow(clippy::too_many_arguments)]
fn estimate_context_paint_count_rec<'a>(
    node: Node<'a, 'a>,
    id_map: &HashMap<&'a str, Node<'a, 'a>>,
    refs: &HashMap<NodeId, Vec<(NodeId, usize)>>,
    leaf_context_paint_slots: &HashMap<NodeId, usize>,
    use_context_paint_slots: &HashMap<NodeId, usize>,
    paint_shape_memo: &mut HashMap<NodeId, usize>,
    memo: &mut HashMap<NodeId, usize>,
    visiting: &mut HashSet<NodeId>,
    depth: usize,
) -> usize {
    const CAP: usize = MAX_SVG_EXPANDED_NODES + 1;
    if !is_kept_element(node) {
        return 0;
    }
    if depth > MAX_SVG_DEPTH {
        return CAP;
    }
    let node_id = node.id();
    if let Some(&cached) = memo.get(&node_id) {
        return cached;
    }
    if !visiting.insert(node_id) {
        return CAP;
    }

    let name = node.tag_name().name();
    let mut total = leaf_context_paint_slots.get(&node_id).copied().unwrap_or(0);
    if name == "use"
        && let Some(frag) = extract_href_fragment(node, Some(id_map))
        && let Some(&target) = id_map.get(frag)
    {
        if let Some(&slots) = use_context_paint_slots.get(&node_id) {
            let target_shapes = estimate_use_paint_shape_count(target, id_map, paint_shape_memo);
            total = total
                .saturating_add(slots.saturating_mul(target_shapes))
                .min(CAP);
        }
        total = total
            .saturating_add(estimate_context_paint_count_rec(
                target,
                id_map,
                refs,
                leaf_context_paint_slots,
                use_context_paint_slots,
                paint_shape_memo,
                memo,
                visiting,
                depth + 1,
            ))
            .min(CAP);
    }
    if let Some(edges) = refs.get(&node_id) {
        let doc = node.document();
        for &(target_id, mult) in edges {
            if let Some(target_node) = doc.get_node(target_id)
                && matches!(target_node.tag_name().name(), "marker" | "mask" | "pattern")
            {
                let nested = estimate_context_paint_count_rec(
                    target_node,
                    id_map,
                    refs,
                    leaf_context_paint_slots,
                    use_context_paint_slots,
                    paint_shape_memo,
                    memo,
                    visiting,
                    depth + 1,
                );
                total = total.saturating_add(nested.saturating_mul(mult)).min(CAP);
            }
        }
    }
    if name != "style" {
        for child in node.children() {
            if child.is_element() {
                total = total
                    .saturating_add(estimate_context_paint_count_rec(
                        child,
                        id_map,
                        refs,
                        leaf_context_paint_slots,
                        use_context_paint_slots,
                        paint_shape_memo,
                        memo,
                        visiting,
                        depth + 1,
                    ))
                    .min(CAP);
            }
        }
    }

    visiting.remove(&node_id);
    memo.insert(node_id, total);
    total
}

/// Scans SVG numeric tokens in `s`, returning `(count, sum_abs)` for `<polyline>`/`<polygon>`.
fn scan_svg_numbers(s: &str) -> (usize, f64) {
    let bytes = s.as_bytes();
    let mut i = 0usize;
    let mut count = 0usize;
    let mut sum_abs = 0.0f64;
    while i < bytes.len() {
        while i < bytes.len() && (bytes[i].is_ascii_whitespace() || bytes[i] == b',') {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        let start = i;
        if matches!(bytes[i], b'+' | b'-') {
            i += 1;
        }
        let mut has_digits = false;
        while i < bytes.len() && bytes[i].is_ascii_digit() {
            has_digits = true;
            i += 1;
        }
        if i < bytes.len() && bytes[i] == b'.' {
            i += 1;
            while i < bytes.len() && bytes[i].is_ascii_digit() {
                has_digits = true;
                i += 1;
            }
        }
        if !has_digits {
            i = start + 1;
            continue;
        }
        if i < bytes.len() && matches!(bytes[i], b'e' | b'E') {
            let exp_start = i;
            i += 1;
            if i < bytes.len() && matches!(bytes[i], b'+' | b'-') {
                i += 1;
            }
            let mut exp_digits = false;
            while i < bytes.len() && bytes[i].is_ascii_digit() {
                exp_digits = true;
                i += 1;
            }
            if !exp_digits {
                i = exp_start;
            }
        }
        if let Some(num_str) = s.get(start..i) {
            let val = num_str.parse::<f64>().unwrap_or(f64::INFINITY).abs();
            sum_abs = if val.is_finite() && sum_abs.is_finite() {
                sum_abs + val
            } else {
                f64::INFINITY
            };
        }
        count = count.saturating_add(1);
    }
    (count, sum_abs)
}

fn is_svg_path_cmd(b: u8) -> bool {
    matches!(
        b,
        b'M' | b'm'
            | b'L'
            | b'l'
            | b'H'
            | b'h'
            | b'V'
            | b'v'
            | b'C'
            | b'c'
            | b'S'
            | b's'
            | b'Q'
            | b'q'
            | b'T'
            | b't'
            | b'A'
            | b'a'
            | b'Z'
            | b'z'
    )
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SvgLengthUnit {
    None,
    Em,
    Ex,
    Px,
    In,
    Cm,
    Mm,
    Pt,
    Pc,
    Percent,
}

impl SvgLengthUnit {
    fn is_relative(self) -> bool {
        matches!(self, Self::Em | Self::Ex | Self::Percent)
    }
}

/// Streaming SVG number/length/flag reader matching `svgtypes::Stream` (`v0.16.2`)
/// whitespace, list-separator, number, length, and arc-flag grammar byte-for-byte.
struct SvgNumberStream<'a> {
    text: &'a str,
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> SvgNumberStream<'a> {
    fn new(text: &'a str) -> Self {
        Self {
            text,
            bytes: text.as_bytes(),
            pos: 0,
        }
    }

    fn at_end(&self) -> bool {
        self.pos >= self.bytes.len()
    }

    fn curr_byte(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn skip_spaces(&mut self) {
        while let Some(&b) = self.bytes.get(self.pos) {
            if matches!(b, b' ' | b'\t' | b'\n' | b'\r') {
                self.pos += 1;
            } else {
                break;
            }
        }
    }

    fn skip_digits(&mut self) {
        while let Some(&b) = self.bytes.get(self.pos) {
            if b.is_ascii_digit() {
                self.pos += 1;
            } else {
                break;
            }
        }
    }

    fn parse_number(&mut self) -> Option<f64> {
        self.skip_spaces();
        let start = self.pos;
        let mut c = self.curr_byte()?;
        if matches!(c, b'+' | b'-') {
            self.pos += 1;
            c = self.curr_byte()?;
        }
        match c {
            b'0'..=b'9' => self.skip_digits(),
            b'.' => {}
            _ => return None,
        }
        if self.curr_byte() == Some(b'.') {
            self.pos += 1;
            self.skip_digits();
        }
        if let Some(b'e' | b'E') = self.curr_byte() {
            let next = self.bytes.get(self.pos + 1).copied()?;
            if next != b'm' && next != b'x' {
                self.pos += 1;
                match self.curr_byte()? {
                    b'+' | b'-' => {
                        self.pos += 1;
                        self.skip_digits();
                    }
                    b'0'..=b'9' => self.skip_digits(),
                    _ => return None,
                }
            }
        }
        let slice = self.text.get(start..self.pos)?;
        let n = slice.parse::<f64>().ok()?;
        n.is_finite().then_some(n)
    }

    fn parse_list_number(&mut self) -> Option<f64> {
        if self.at_end() {
            return None;
        }
        let n = self.parse_number()?;
        self.skip_spaces();
        if self.curr_byte() == Some(b',') {
            self.pos += 1;
        }
        Some(n)
    }

    fn starts_with(&self, prefix: &[u8]) -> bool {
        self.bytes
            .get(self.pos..)
            .is_some_and(|tail| tail.starts_with(prefix))
    }

    /// Consumes an ASCII ident matching `svgtypes::Stream::consume_ascii_ident`.
    fn consume_ascii_ident(&mut self) -> &'a str {
        let start = self.pos;
        while let Some(&b) = self.bytes.get(self.pos) {
            if matches!(b, b'0'..=b'9' | b'A'..=b'Z' | b'a'..=b'z' | b'-' | b'_') {
                self.pos += 1;
            } else {
                break;
            }
        }
        self.text.get(start..self.pos).unwrap_or("")
    }

    /// Parses `<number>[unit]` matching `svgtypes::Stream::parse_length` (`v0.16.2`,
    /// `src/length.rs:91-129`) byte-for-byte: leading XML spaces only, finite `f64`
    /// number, and optional exact lowercase unit with no internal whitespace.
    fn parse_length(&mut self) -> Option<(f64, SvgLengthUnit)> {
        self.skip_spaces();
        let n = self.parse_number()?;
        if self.at_end() {
            return Some((n, SvgLengthUnit::None));
        }
        let unit = if self.starts_with(b"%") {
            SvgLengthUnit::Percent
        } else if self.starts_with(b"em") {
            SvgLengthUnit::Em
        } else if self.starts_with(b"ex") {
            SvgLengthUnit::Ex
        } else if self.starts_with(b"px") {
            SvgLengthUnit::Px
        } else if self.starts_with(b"in") {
            SvgLengthUnit::In
        } else if self.starts_with(b"cm") {
            SvgLengthUnit::Cm
        } else if self.starts_with(b"mm") {
            SvgLengthUnit::Mm
        } else if self.starts_with(b"pt") {
            SvgLengthUnit::Pt
        } else if self.starts_with(b"pc") {
            SvgLengthUnit::Pc
        } else {
            SvgLengthUnit::None
        };
        match unit {
            SvgLengthUnit::Percent => self.pos += 1,
            SvgLengthUnit::None => {}
            _ => self.pos += 2,
        }
        Some((n, unit))
    }

    fn parse_flag(&mut self) -> Option<bool> {
        self.skip_spaces();
        let c = self.curr_byte()?;
        match c {
            b'0' | b'1' => {
                self.pos += 1;
                if self.curr_byte() == Some(b',') {
                    self.pos += 1;
                }
                self.skip_spaces();
                Some(c == b'1')
            }
            _ => None,
        }
    }
}

/// Parses a complete SVG `<length>` string matching `svgtypes::Length::from_str`
/// (`v0.16.2`, `src/length.rs:71-80`) byte-for-byte: leading XML spaces only,
/// exact lowercase units, no internal space before unit, and `s.at_end()`.
fn parse_svg_length_exact(raw: &str) -> Option<(f64, SvgLengthUnit)> {
    let mut s = SvgNumberStream::new(raw);
    let len = s.parse_length()?;
    s.at_end().then_some(len)
}

/// Computes `(cubics, eff_r, subnormal_sum_of_sq)` upper bounds for one SVG `A`/`a`
/// arc converted by `kurbo::Arc::from_svg_arc` + `to_cubic_beziers(0.1)`, capturing
/// exact SVG F.6.6.2 anisotropic `rf.sqrt()` radius-ratio scaling, intermediate square
/// overflow, subnormal F.6.5.2 `sum_of_sq` precision loss, and accumulated endpoint
/// cancellation uncertainty `pos_err` from earlier arcs in `svgtypes::SimplifyingPathParser`.
#[allow(clippy::too_many_arguments)]
fn estimate_single_svg_arc_cubics(
    from_x: f64,
    from_y: f64,
    to_x: f64,
    to_y: f64,
    rx: f64,
    ry: f64,
    x_rot_deg: f64,
    pos_err: f64,
) -> (usize, f64, bool) {
    const CAP: usize = MAX_SVG_EXPANDED_NODES + 1;
    if !from_x.is_finite()
        || !from_y.is_finite()
        || !to_x.is_finite()
        || !to_y.is_finite()
        || !rx.is_finite()
        || !ry.is_finite()
        || !x_rot_deg.is_finite()
        || !pos_err.is_finite()
        || pos_err < 0.0
    {
        return (CAP, f64::INFINITY, false);
    }
    let arx = rx.abs();
    let ary = ry.abs();
    // Matches `kurbo::SvgArc::is_straight_line` (`<= 1e-5` emits a single `LineTo`).
    if arx <= 1e-5 || ary <= 1e-5 {
        return (0, 0.0, false);
    }

    let xr = x_rot_deg.to_radians() % (2.0 * std::f64::consts::PI);
    if !xr.is_finite() {
        return (CAP, f64::INFINITY, false);
    }
    let (sin_phi, cos_phi) = xr.sin_cos();
    let hd_x = (from_x - to_x) * 0.5;
    let hd_y = (from_y - to_y) * 0.5;
    if !hd_x.is_finite() || !hd_y.is_finite() {
        return (CAP, f64::INFINITY, false);
    }
    let px = cos_phi * hd_x + sin_phi * hd_y;
    let py = -sin_phi * hd_x + cos_phi * hd_y;
    if !px.is_finite() || !py.is_finite() {
        return (CAP, f64::INFINITY, false);
    }

    // Account for endpoint rounding and cancellation drift accumulated after
    // prior arcs in `SimplifyingPathParser` (`self.prev_x = p.x; self.prev_y = p.y`)
    // without skipping `from == to`, since drifted endpoints defeat `from == to`.
    let coord_scale = from_x
        .abs()
        .max(from_y.abs())
        .max(to_x.abs())
        .max(to_y.abs())
        .max(pos_err);
    let drift = (coord_scale * 1e-13).max(pos_err * 2.0);
    let px_hi = px.abs() + drift;
    let py_hi = py.abs() + drift;
    if !px_hi.is_finite() || !py_hi.is_finite() {
        return (CAP, f64::INFINITY, false);
    }

    // Mirror `kurbo::Arc::from_svg_arc` F.6.6.2 directly (checking both direct squares
    // for overflow to Inf/NaN and `hypot` for overflow-free lower-order scaling).
    let rf_kurbo = (px_hi * px_hi) / (arx * arx) + (py_hi * py_hi) / (ary * ary);
    let scale_hypot = (px_hi / arx).hypot(py_hi / ary);
    if !rf_kurbo.is_finite() || !scale_hypot.is_finite() {
        return (CAP, f64::INFINITY, false);
    }
    let scale = rf_kurbo.sqrt().max(scale_hypot).max(1.0);
    let arx_eff = arx * scale;
    let ary_eff = ary * scale;
    let eff_r = arx_eff.max(ary_eff);
    if !eff_r.is_finite() {
        return (CAP, f64::INFINITY, false);
    }
    // In `kurbo::Arc::from_svg_arc` F.6.5.2, `sum_of_sq = (rx * py)^2 + (ry * px)^2`
    // underflows into `f64` subnormal/zero range when `(rx * py).hypot(ry * px) < 1e-154`,
    // losing center precision and shifting the emitted endpoint by up to `2 * eff_r`.
    let sum_sq_norm = (arx_eff * py).hypot(ary_eff * px);
    let subnormal_sum_of_sq = (from_x != to_x || from_y != to_y || pos_err > 0.0)
        && (!sum_sq_norm.is_finite() || sum_sq_norm < 1e-150);
    (estimate_arc_cubics(eff_r, 4), eff_r, subnormal_sum_of_sq)
}

/// Parses an SVG `d` path string matching `svgtypes::PathParser` and
/// `svgtypes::SimplifyingPathParser`, returning `(total_segments, arc_cubics)`.
fn analyze_svg_path(d: &str) -> (usize, usize) {
    const CAP: usize = MAX_SVG_EXPANDED_NODES + 1;
    let mut s = SvgNumberStream::new(d);
    let mut prev_cmd: Option<u8> = None;
    let mut prev_x = 0.0f64;
    let mut prev_y = 0.0f64;
    let mut prev_mx = 0.0f64;
    let mut prev_my = 0.0f64;
    let mut pos_err = 0.0f64;
    let mut move_err = 0.0f64;
    let mut prev_was_close = false;
    let mut segments = 0usize;
    let mut arc_cubics = 0usize;

    loop {
        s.skip_spaces();
        let Some(first) = s.curr_byte() else {
            break;
        };
        let Some(prev) = prev_cmd else {
            if !matches!(first, b'M' | b'm') {
                break;
            }
            s.pos += 1;
            let (Some(x), Some(y)) = (s.parse_list_number(), s.parse_list_number()) else {
                break;
            };
            prev_x = x;
            prev_y = y;
            prev_mx = x;
            prev_my = y;
            pos_err = 0.0;
            move_err = 0.0;
            prev_was_close = false;
            segments = segments.saturating_add(1).min(CAP);
            prev_cmd = Some(first);
            continue;
        };

        let (cmd, is_implicit_move_to) = if is_svg_path_cmd(first) {
            s.pos += 1;
            (first, false)
        } else if matches!(first, b'0'..=b'9' | b'.' | b'-' | b'+') {
            if matches!(prev, b'Z' | b'z') {
                break;
            }
            if prev == b'M' {
                (b'L', true)
            } else if prev == b'm' {
                (b'l', true)
            } else {
                (prev, false)
            }
        } else {
            break;
        };

        let abs = matches!(
            cmd,
            b'M' | b'Z' | b'L' | b'H' | b'V' | b'C' | b'S' | b'Q' | b'T' | b'A'
        );
        let cmdl = cmd.to_ascii_lowercase();

        match cmdl {
            b'm' => {
                let (Some(mut x), Some(mut y)) = (s.parse_list_number(), s.parse_list_number())
                else {
                    break;
                };
                if !abs {
                    if prev_was_close {
                        x += prev_mx;
                        y += prev_my;
                        pos_err = move_err;
                    } else {
                        x += prev_x;
                        y += prev_y;
                    }
                    move_err = pos_err;
                } else {
                    pos_err = 0.0;
                    move_err = 0.0;
                }
                prev_x = x;
                prev_y = y;
                prev_mx = x;
                prev_my = y;
                prev_was_close = false;
                segments = segments.saturating_add(1).min(CAP);
            }
            b'z' => {
                if !prev_was_close {
                    segments = segments.saturating_add(1).min(CAP);
                    prev_x = prev_mx;
                    prev_y = prev_my;
                    pos_err = move_err;
                    prev_was_close = true;
                }
            }
            b'l' | b't' => {
                let (Some(x), Some(y)) = (s.parse_list_number(), s.parse_list_number()) else {
                    break;
                };
                if prev_was_close {
                    segments = segments.saturating_add(1).min(CAP);
                    prev_x = prev_mx;
                    prev_y = prev_my;
                    pos_err = move_err;
                    prev_was_close = false;
                }
                prev_x = if abs { x } else { prev_x + x };
                prev_y = if abs { y } else { prev_y + y };
                if abs {
                    pos_err = 0.0;
                }
                segments = segments.saturating_add(1).min(CAP);
            }
            b'h' => {
                let Some(x) = s.parse_list_number() else {
                    break;
                };
                if prev_was_close {
                    segments = segments.saturating_add(1).min(CAP);
                    prev_x = prev_mx;
                    prev_y = prev_my;
                    pos_err = move_err;
                    prev_was_close = false;
                }
                prev_x = if abs { x } else { prev_x + x };
                segments = segments.saturating_add(1).min(CAP);
            }
            b'v' => {
                let Some(y) = s.parse_list_number() else {
                    break;
                };
                if prev_was_close {
                    segments = segments.saturating_add(1).min(CAP);
                    prev_x = prev_mx;
                    prev_y = prev_my;
                    pos_err = move_err;
                    prev_was_close = false;
                }
                prev_y = if abs { y } else { prev_y + y };
                segments = segments.saturating_add(1).min(CAP);
            }
            b'q' | b's' => {
                let (Some(_), Some(_), Some(x), Some(y)) = (
                    s.parse_list_number(),
                    s.parse_list_number(),
                    s.parse_list_number(),
                    s.parse_list_number(),
                ) else {
                    break;
                };
                if prev_was_close {
                    segments = segments.saturating_add(1).min(CAP);
                    prev_x = prev_mx;
                    prev_y = prev_my;
                    pos_err = move_err;
                    prev_was_close = false;
                }
                prev_x = if abs { x } else { prev_x + x };
                prev_y = if abs { y } else { prev_y + y };
                if abs {
                    pos_err = 0.0;
                }
                segments = segments.saturating_add(1).min(CAP);
            }
            b'c' => {
                let (Some(_), Some(_), Some(_), Some(_), Some(x), Some(y)) = (
                    s.parse_list_number(),
                    s.parse_list_number(),
                    s.parse_list_number(),
                    s.parse_list_number(),
                    s.parse_list_number(),
                    s.parse_list_number(),
                ) else {
                    break;
                };
                if prev_was_close {
                    segments = segments.saturating_add(1).min(CAP);
                    prev_x = prev_mx;
                    prev_y = prev_my;
                    pos_err = move_err;
                    prev_was_close = false;
                }
                prev_x = if abs { x } else { prev_x + x };
                prev_y = if abs { y } else { prev_y + y };
                if abs {
                    pos_err = 0.0;
                }
                segments = segments.saturating_add(1).min(CAP);
            }
            b'a' => {
                let (Some(rx), Some(ry), Some(x_rot), Some(_large), Some(_sweep), Some(x), Some(y)) = (
                    s.parse_list_number(),
                    s.parse_list_number(),
                    s.parse_list_number(),
                    s.parse_flag(),
                    s.parse_flag(),
                    s.parse_list_number(),
                    s.parse_list_number(),
                ) else {
                    break;
                };
                if prev_was_close {
                    segments = segments.saturating_add(1).min(CAP);
                    prev_x = prev_mx;
                    prev_y = prev_my;
                    pos_err = move_err;
                    prev_was_close = false;
                }
                let tx = if abs { x } else { prev_x + x };
                let ty = if abs { y } else { prev_y + y };
                if prev_x.is_finite()
                    && prev_y.is_finite()
                    && tx.is_finite()
                    && ty.is_finite()
                    && rx.is_finite()
                    && ry.is_finite()
                    && x_rot.is_finite()
                    && pos_err.is_finite()
                    && (rx.abs() <= 1e-5 || ry.abs() <= 1e-5)
                {
                    segments = segments.saturating_add(1).min(CAP);
                    if abs {
                        pos_err = 0.0;
                    }
                } else {
                    let (cubics, eff_r, subnormal_sum_of_sq) = estimate_single_svg_arc_cubics(
                        prev_x, prev_y, tx, ty, rx, ry, x_rot, pos_err,
                    );
                    arc_cubics = arc_cubics.saturating_add(cubics).min(CAP);
                    segments = segments.saturating_add(cubics.max(1)).min(CAP);
                    let x_rot_rad = x_rot.to_radians();
                    if !eff_r.is_finite() || !x_rot.is_finite() || !x_rot_rad.is_finite() {
                        arc_cubics = CAP;
                        segments = CAP;
                        break;
                    }
                    let coord_scale = prev_x
                        .abs()
                        .max(prev_y.abs())
                        .max(tx.abs())
                        .max(ty.abs())
                        .max(eff_r);
                    // `kurbo::Arc::from_svg_arc` reduces `x_rotation % (2*PI)` when
                    // computing `center` while `ArcAppendIter` rotates endpoints via
                    // un-reduced `x_rotation.sin_cos()`, shifting endpoints by up to
                    // `2 * eff_r` for huge `x_axis_rotation`.
                    let rot_phase_err = (x_rot_rad.abs() * 1e-13).min(1.0);
                    let rot_err = 2.0 * eff_r * rot_phase_err;
                    let mut arc_err = (coord_scale * (cubics as f64).max(1.0) * 1e-13).max(rot_err);
                    if subnormal_sum_of_sq {
                        arc_err = arc_err.max(2.0 * eff_r);
                    }
                    let next_pos_err = pos_err + arc_err;
                    if !arc_err.is_finite() || !next_pos_err.is_finite() {
                        arc_cubics = CAP;
                        segments = CAP;
                        break;
                    }
                    pos_err = next_pos_err;
                }
                prev_x = tx;
                prev_y = ty;
            }
            _ => break,
        }

        prev_cmd = Some(if is_implicit_move_to {
            if abs { b'M' } else { b'm' }
        } else {
            cmd
        });

        if segments >= CAP && arc_cubics >= CAP {
            break;
        }
    }

    (segments, arc_cubics)
}

/// Estimates cubic Bezier segments generated by `A`/`a` arc commands in `d`,
/// accounting for `kurbo::Arc::from_svg_arc` anisotropic `rf.sqrt()` scaling.
fn estimate_path_arc_cubics(d: &str) -> usize {
    if !d.as_bytes().iter().any(|&b| matches!(b, b'A' | b'a')) {
        return 0;
    }
    analyze_svg_path(d).1
}

/// Computes an upper bound on the number of path segments `usvg` creates for `d`
/// (including `Close` segments, implicit `MoveTo`s, and arc-to-cubic subdivisions).
fn estimate_path_segments(d: &str) -> usize {
    analyze_svg_path(d).0
}

/// Computes `(expanded_element_count, max_subtree_height, max_marker_depth)` for
/// `node` across DOM children and all resolved `href`/`url(#id)` references in
/// `O(V + E)` time via memoization.
fn measure_node_weight(
    node: Node<'_, '_>,
    refs: &HashMap<NodeId, Vec<(NodeId, usize)>>,
    extra_arc_weight: &HashMap<NodeId, usize>,
    memo: &mut HashMap<NodeId, (usize, usize, usize)>,
    visiting: &mut HashSet<NodeId>,
    depth: usize,
    marker_depth: usize,
) -> Result<(usize, usize, usize), SvgFallbackReason> {
    if depth > MAX_SVG_DEPTH {
        return Err(SvgFallbackReason::UnsafeStructure);
    }
    if !is_kept_element(node) {
        return Ok((0, 0, 0));
    }
    let node_id = node.id();
    if let Some(&(cached_weight, cached_height, cached_marker_depth)) = memo.get(&node_id) {
        if depth.saturating_add(cached_height) > MAX_SVG_DEPTH
            || marker_depth.saturating_add(cached_marker_depth) > MAX_MARKER_NESTING_DEPTH
        {
            return Err(SvgFallbackReason::UnsafeStructure);
        }
        return Ok((cached_weight, cached_height, cached_marker_depth));
    }
    let is_marker = node.tag_name().name() == "marker";
    let next_marker_depth = if is_marker {
        marker_depth.saturating_add(1)
    } else {
        marker_depth
    };
    if next_marker_depth > MAX_MARKER_NESTING_DEPTH {
        return Err(SvgFallbackReason::UnsafeStructure);
    }
    if !visiting.insert(node_id) {
        return Err(SvgFallbackReason::UnsafeStructure);
    }

    let mut weight = 1usize.saturating_add(extra_arc_weight.get(&node_id).copied().unwrap_or(0));
    if weight > MAX_SVG_EXPANDED_NODES {
        visiting.remove(&node_id);
        return Err(SvgFallbackReason::UnsafeStructure);
    }
    let mut max_height = 0usize;
    let mut max_sub_marker_depth = 0usize;

    if let Some(targets) = refs.get(&node_id) {
        let doc = node.document();
        for &(target_id, mult) in targets {
            if let Some(target_node) = doc.get_node(target_id) {
                let (nested_weight, nested_height, nested_marker_depth) = measure_node_weight(
                    target_node,
                    refs,
                    extra_arc_weight,
                    memo,
                    visiting,
                    depth + 1,
                    next_marker_depth,
                )?;
                weight = weight.saturating_add(nested_weight.saturating_mul(mult));
                max_height = max_height.max(nested_height.saturating_add(1));
                max_sub_marker_depth = max_sub_marker_depth.max(nested_marker_depth);
                if weight > MAX_SVG_EXPANDED_NODES {
                    visiting.remove(&node_id);
                    return Err(SvgFallbackReason::UnsafeStructure);
                }
            }
        }
    }

    if node.tag_name().name() != "style" {
        for child in node.children() {
            if !child.is_element() {
                continue;
            }
            let (child_weight, child_height, child_marker_depth) = measure_node_weight(
                child,
                refs,
                extra_arc_weight,
                memo,
                visiting,
                depth + 1,
                next_marker_depth,
            )?;
            if child_weight == 0 {
                continue;
            }
            weight = weight.saturating_add(child_weight);
            max_height = max_height.max(child_height.saturating_add(1));
            max_sub_marker_depth = max_sub_marker_depth.max(child_marker_depth);
            if weight > MAX_SVG_EXPANDED_NODES {
                visiting.remove(&node_id);
                return Err(SvgFallbackReason::UnsafeStructure);
            }
        }
    }

    let node_marker_depth = if is_marker {
        max_sub_marker_depth.saturating_add(1)
    } else {
        max_sub_marker_depth
    };

    visiting.remove(&node_id);
    memo.insert(node_id, (weight, max_height, node_marker_depth));
    Ok((weight, max_height, node_marker_depth))
}

struct RootSvgSizeBounds {
    intrinsic_size: Option<(f32, f32)>,
    root_viewport_dim: f64,
    root_origin_abs: f64,
    root_origin_is_exact_int: bool,
}

fn validate_and_extract_svg_size(
    root: Node<'_, '_>,
    root_font_size: f64,
) -> Result<RootSvgSizeBounds, SvgFallbackReason> {
    let view_box = match unprefixed_attr(root, "viewBox") {
        Some(raw) => Some(parse_view_box(raw)?),
        None => None,
    };
    let width = match unprefixed_attr(root, "width") {
        Some(raw) => Some(parse_svg_length(raw, root_font_size)?),
        None => None,
    };
    let height = match unprefixed_attr(root, "height") {
        Some(raw) => Some(parse_svg_length(raw, root_font_size)?),
        None => None,
    };

    let intrinsic_size = match (width, height) {
        (Some(SvgLen::Absolute(w)), Some(SvgLen::Absolute(h))) => Some((w, h)),
        _ => view_box.map(|vb| (vb.width, vb.height)),
    };

    let (root_viewport_dim, root_origin_abs, root_origin_is_exact_int) = if let Some(vb) = view_box
    {
        (
            f64::from(vb.width).max(f64::from(vb.height)),
            vb.origin_abs,
            vb.origin_is_exact_int,
        )
    } else {
        let fallback_base = f64::from(MAX_SVG_RASTER_WIDTH);
        let resolve_dim = |len: Option<SvgLen>| match len {
            Some(SvgLen::Absolute(v)) => f64::from(v),
            Some(SvgLen::Percent(p)) => {
                (f64::from(p) / 100.0 * fallback_base).min(f64::from(MAX_SVG_DIMENSION))
            }
            None => fallback_base,
        };
        (
            resolve_dim(width).max(resolve_dim(height)).max(100.0),
            0.0,
            true,
        )
    };

    Ok(RootSvgSizeBounds {
        intrinsic_size,
        root_viewport_dim,
        root_origin_abs,
        root_origin_is_exact_int,
    })
}

#[derive(Clone, Copy)]
enum SvgLen {
    Absolute(f32),
    Percent(f32),
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct ParsedViewBox {
    width: f32,
    height: f32,
    origin_abs: f64,
    origin_is_exact_int: bool,
}

/// Evaluates `usvg::SvgNode::parse_viewbox` / `tiny_skia_path::NonZeroRect::from_xywh`
/// in `f32`, returning the exact effective `(actual_w, actual_h)` (`r32 - x32`,
/// `b32 - y32`) or `None` whenever `usvg` discards the `viewBox` (non-finite inputs,
/// non-positive dimensions, `f64 -> f32` underflow/overflow, `x32 + w32 == x32`
/// precision collapse, or non-finite span).
fn non_zero_rect_wh_f32(min_x: f64, min_y: f64, w: f64, h: f64) -> Option<(f32, f32)> {
    if !min_x.is_finite()
        || !min_y.is_finite()
        || !w.is_finite()
        || !h.is_finite()
        || w <= 0.0
        || h <= 0.0
    {
        return None;
    }
    let x32 = min_x as f32;
    let y32 = min_y as f32;
    let w32 = w as f32;
    let h32 = h as f32;
    let r32 = w32 + x32;
    let b32 = h32 + y32;
    let actual_w = r32 - x32;
    let actual_h = b32 - y32;
    if !x32.is_finite()
        || !y32.is_finite()
        || !w32.is_finite()
        || !h32.is_finite()
        || !r32.is_finite()
        || !b32.is_finite()
        || !(x32 < r32 && y32 < b32)
        || !actual_w.is_finite()
        || !actual_h.is_finite()
        || actual_w <= 0.0
        || actual_h <= 0.0
    {
        return None;
    }
    Some((actual_w, actual_h))
}

fn parse_view_box(raw: &str) -> Result<ParsedViewBox, SvgFallbackReason> {
    let mut s = SvgNumberStream::new(raw);
    let (Some(min_x), Some(min_y), Some(w), Some(h)) = (
        s.parse_list_number(),
        s.parse_list_number(),
        s.parse_list_number(),
        s.parse_list_number(),
    ) else {
        return Err(SvgFallbackReason::OversizedDimensions);
    };
    s.skip_spaces();
    if !s.at_end() || w > f64::from(MAX_SVG_DIMENSION) || h > f64::from(MAX_SVG_DIMENSION) {
        return Err(SvgFallbackReason::OversizedDimensions);
    }
    let Some((actual_w, actual_h)) = non_zero_rect_wh_f32(min_x, min_y, w, h) else {
        return Err(SvgFallbackReason::OversizedDimensions);
    };
    if actual_w > MAX_SVG_DIMENSION || actual_h > MAX_SVG_DIMENSION {
        return Err(SvgFallbackReason::OversizedDimensions);
    }
    let x32 = min_x as f32;
    let y32 = min_y as f32;
    let origin_abs = f64::from(x32.abs()).max(f64::from(y32.abs()));
    let origin_is_exact_int = x32.fract() == 0.0 && y32.fract() == 0.0;
    Ok(ParsedViewBox {
        width: actual_w,
        height: actual_h,
        origin_abs,
        origin_is_exact_int,
    })
}

fn parse_svg_length(raw: &str, root_font_size: f64) -> Result<SvgLen, SvgFallbackReason> {
    let Some((value, unit)) = parse_svg_length_exact(raw) else {
        return Err(SvgFallbackReason::OversizedDimensions);
    };
    let raw_f32 = value as f32;
    if !value.is_finite() || value <= 0.0 || !raw_f32.is_finite() || raw_f32 <= 0.0 {
        return Err(SvgFallbackReason::OversizedDimensions);
    }
    let font_px = f64_max_fail_closed(root_font_size, 16.0);
    let px_value = match unit {
        SvgLengthUnit::Percent => {
            if value > 1_000.0 || raw_f32 > 1_000.0 || (raw_f32 / 100.0) <= 0.0 {
                return Err(SvgFallbackReason::OversizedDimensions);
            }
            return Ok(SvgLen::Percent(raw_f32));
        }
        SvgLengthUnit::Pt => value * (96.0 / 72.0),
        SvgLengthUnit::Pc => value * 16.0,
        SvgLengthUnit::In => value * 96.0,
        SvgLengthUnit::Cm => value * (96.0 / 2.54),
        SvgLengthUnit::Mm => value * (96.0 / 25.4),
        SvgLengthUnit::Em => {
            if font_px.is_finite() {
                value * font_px
            } else {
                f64::INFINITY
            }
        }
        SvgLengthUnit::Ex => {
            if font_px.is_finite() {
                value * (font_px * 0.5)
            } else {
                f64::INFINITY
            }
        }
        SvgLengthUnit::None | SvgLengthUnit::Px => value,
    };
    let px_f32 = px_value as f32;
    if value > f64::from(MAX_SVG_DIMENSION)
        || !px_value.is_finite()
        || px_value <= 0.0
        || px_value > f64::from(MAX_SVG_DIMENSION)
        || !px_f32.is_finite()
        || px_f32 <= 0.0
        || px_f32 > MAX_SVG_DIMENSION
    {
        return Err(SvgFallbackReason::OversizedDimensions);
    }
    Ok(SvgLen::Absolute(px_f32))
}

/// Sanitizes and canonicalizes an inline `style="..."` attribute value using the
/// exact `simplecss 0.2.2` declaration grammar so `usvg` can only ever see the
/// exact clean declarations analyzed by the validator.
///
/// Returns `Ok(None)` if the style is unsafe, empty, or fails before yielding any
/// valid ASCII-named declaration (e.g. leading `;` or non-ASCII space before name).
fn sanitize_inline_style(
    raw: &str,
    budget: &mut CssParseBudget,
) -> Result<Option<String>, SvgFallbackReason> {
    let Some(stripped) = strip_css_comments(raw, false) else {
        return Ok(None);
    };
    if !is_safe_css_stripped(&stripped) {
        return Ok(None);
    }
    let parsed = parse_simplecss_declarations(&stripped, None)?;
    budget.inline_declarations = budget
        .inline_declarations
        .saturating_add(parsed.declarations.len());
    if budget.inline_declarations > MAX_INLINE_STYLE_DECLARATIONS {
        return Err(SvgFallbackReason::UnsafeStructure);
    }
    let mut canonical = String::new();
    for decl in parsed.declarations {
        if decl.name.eq_ignore_ascii_case("filter") {
            return Ok(None);
        }
        // `usvg` only recognizes ASCII property names (`AId::from_str`, `marker`, `font`).
        // Dropping non-ASCII names (e.g. `\u{2000}fill`) prevents parser differentials.
        if !decl.name.is_ascii() {
            continue;
        }
        if !canonical.is_empty() {
            canonical.push_str("; ");
        }
        canonical.push_str(decl.name);
        canonical.push_str(": ");
        canonical.push_str(decl.value);
        if decl.important {
            canonical.push_str(" !important");
        }
    }
    Ok((!canonical.is_empty()).then_some(canonical))
}

/// Validates a non-`style` XML presentation attribute (such as `fill="url(#g)"`)
/// without mutating its value.
///
/// Rejects CSS comments (`/*`, `*/`) outright instead of stripping them, because
/// SVG XML attributes do not use CSS comments and post-validation stripping would
/// create a validator/serializer differential (e.g. `r="/*a*/1e38"` -> `r=" 1e38"`).
fn is_safe_non_style_attr(raw: &str) -> bool {
    if raw.contains("/*") || raw.contains("*/") {
        return false;
    }
    let Some(checked) = strip_css_comments(raw, false) else {
        return false;
    };
    checked == raw && is_safe_css_stripped(raw)
}

/// Sanitizes a `<style>` element stylesheet, returning comment-stripped validated
/// CSS or `None` if unsafe or containing `simplecss` desync constructs.
fn sanitize_stylesheet_css(raw: &str) -> Option<String> {
    let stripped = strip_css_comments(raw, true)?;
    is_safe_css_stripped(&stripped).then_some(stripped)
}

/// Validates comment-stripped CSS text, blocking escapes, external imports/fonts,
/// schemes, filter rules, and any non-fragment `url(...)`.
fn is_safe_css_stripped(stripped: &str) -> bool {
    if stripped.contains('\\') {
        return false;
    }
    let lower = stripped.to_ascii_lowercase();
    for forbidden in [
        "@import",
        "@font-face",
        "expression(",
        "image-set(",
        "blur(",
        "drop-shadow(",
        "javascript:",
        "vbscript:",
        "data:",
        "http:",
        "https:",
        "file:",
        "ftp:",
        "//",
    ] {
        if lower.contains(forbidden) {
            return false;
        }
    }
    if contains_css_filter_property(&lower) {
        return false;
    }

    let mut search_from = 0usize;
    while let Some(rel) = lower.get(search_from..).and_then(|s| s.find("url(")) {
        let start = search_from + rel + 4;
        let Some(rest) = stripped.get(start..) else {
            return false;
        };
        let Some(close_rel) = rest.find(')') else {
            return false;
        };
        let inner = trim_css_ascii(&rest[..close_rel]);
        let unquoted = strip_matching_quotes_ascii(inner);
        if !is_safe_fragment_ref(unquoted) {
            return false;
        }
        search_from = start + close_rel + 1;
    }
    true
}

fn strip_matching_quotes_ascii(inner: &str) -> &str {
    if let Some(s) = inner.strip_prefix('"').and_then(|s| s.strip_suffix('"')) {
        trim_css_ascii(s)
    } else if let Some(s) = inner.strip_prefix('\'').and_then(|s| s.strip_suffix('\'')) {
        trim_css_ascii(s)
    } else {
        inner
    }
}

fn strip_matching_quotes_loose(inner: &str) -> &str {
    if let Some(s) = inner.strip_prefix('"').and_then(|s| s.strip_suffix('"')) {
        s.trim()
    } else if let Some(s) = inner.strip_prefix('\'').and_then(|s| s.strip_suffix('\'')) {
        s.trim()
    } else {
        inner
    }
}

fn is_simplecss_name_start(ch: char) -> bool {
    matches!(ch, '_' | 'a'..='z' | 'A'..='Z') || (ch as u32) > 237
}

fn is_simplecss_name_char(ch: char) -> bool {
    matches!(ch, '_' | 'a'..='z' | 'A'..='Z' | '0'..='9' | '-') || (ch as u32) > 237
}

fn skip_simplecss_spaces(bytes: &[u8], mut pos: usize) -> usize {
    while let Some(&b) = bytes.get(pos) {
        if is_css_ascii_whitespace_byte(b) {
            pos += 1;
        } else {
            break;
        }
    }
    pos
}

/// Mirrors `simplecss::Stream::consume_ident` (including advancing past a leading
/// `'-'` before rejecting non-name-start bytes, so term boundary behavior matches
/// `simplecss 0.2.2` byte-for-byte).
fn consume_simplecss_ident<'a>(s: &'a str, pos: &mut usize) -> Option<&'a str> {
    let start = *pos;
    let bytes = s.as_bytes();
    if bytes.get(*pos) == Some(&b'-') {
        *pos += 1;
    }
    let mut iter = s.get(*pos..)?.chars();
    if let Some(c) = iter.next() {
        if is_simplecss_name_start(c) {
            *pos += c.len_utf8();
        } else {
            return None;
        }
    }
    for c in iter {
        if is_simplecss_name_char(c) {
            *pos += c.len_utf8();
        } else {
            break;
        }
    }
    if start == *pos {
        return None;
    }
    s.get(start..*pos)
}

fn consume_simplecss_string(s: &str, pos: &mut usize) -> bool {
    let bytes = s.as_bytes();
    let Some(&quote) = bytes.get(*pos) else {
        return false;
    };
    if quote == b'\'' || quote == b'"' {
        let mut prev = quote;
        *pos += 1;
        while let Some(&curr) = bytes.get(*pos) {
            if curr == quote && prev != b'\\' {
                break;
            }
            prev = curr;
            *pos += 1;
        }
        if bytes.get(*pos) != Some(&quote) {
            return false;
        }
        *pos += 1;
        true
    } else {
        consume_simplecss_ident(s, pos).is_some()
    }
}

fn consume_simplecss_term(s: &str, pos: &mut usize) -> bool {
    let bytes = s.as_bytes();
    let Some(&b) = bytes.get(*pos) else {
        return false;
    };
    match b {
        b'#' => {
            *pos += 1;
            if consume_simplecss_ident(s, pos).is_none() {
                while let Some(&c) = bytes.get(*pos) {
                    if c.is_ascii_hexdigit() {
                        *pos += 1;
                    } else {
                        break;
                    }
                }
            }
        }
        b'+' | b'-' | b'0'..=b'9' | b'.' => {
            *pos += 1;
            while let Some(&c) = bytes.get(*pos) {
                if c.is_ascii_digit() {
                    *pos += 1;
                } else {
                    break;
                }
            }
            if bytes.get(*pos) == Some(&b'.') {
                *pos += 1;
                while let Some(&c) = bytes.get(*pos) {
                    if c.is_ascii_digit() {
                        *pos += 1;
                    } else {
                        break;
                    }
                }
            }
            if bytes.get(*pos) == Some(&b'%') {
                *pos += 1;
            } else {
                let _ = consume_simplecss_ident(s, pos);
            }
        }
        b'\'' | b'"' => {
            if !consume_simplecss_string(s, pos) {
                return false;
            }
        }
        b',' => {
            *pos += 1;
        }
        _ => {
            if consume_simplecss_ident(s, pos).is_none() {
                return false;
            }
            if bytes.get(*pos) == Some(&b'(') {
                while let Some(&c) = bytes.get(*pos) {
                    if c == b')' {
                        break;
                    }
                    *pos += 1;
                }
                if bytes.get(*pos) != Some(&b')') {
                    return false;
                }
                *pos += 1;
            }
        }
    }
    true
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ParsedCssDecl<'a> {
    name: &'a str,
    value: &'a str,
    important: bool,
}

struct ParsedCssDeclList<'a> {
    declarations: Vec<ParsedCssDecl<'a>>,
    had_error: bool,
    unparsed_tail: &'a str,
}

/// Mirrors `simplecss::consume_declaration` (v0.2.2) on comment-stripped input:
/// - Skips ASCII spaces only (`' ' | '\t' | '\n' | '\r' | '\x0C'`).
/// - Strips a single optional leading `*` (IE7 property hack).
/// - Parses `ident : term* [! [important]] ;*` without requiring `;` between
///   declarations after `!`, `!important`, or before `*prop`.
/// - Trims the parsed value span identically to `simplecss` and rejects empty values.
fn consume_simplecss_declaration<'a>(s: &'a str, pos: &mut usize) -> Option<ParsedCssDecl<'a>> {
    let bytes = s.as_bytes();
    *pos = skip_simplecss_spaces(bytes, *pos);

    if bytes.get(*pos) == Some(&b'*') {
        *pos += 1;
    }
    let name = consume_simplecss_ident(s, pos)?;

    *pos = skip_simplecss_spaces(bytes, *pos);
    if bytes.get(*pos) != Some(&b':') {
        return None;
    }
    *pos += 1;
    *pos = skip_simplecss_spaces(bytes, *pos);

    let start = *pos;
    let mut end = *pos;
    while consume_simplecss_term(s, pos) {
        end = *pos;
        *pos = skip_simplecss_spaces(bytes, *pos);
    }
    let value = s.get(start..end)?.trim();

    *pos = skip_simplecss_spaces(bytes, *pos);
    let mut important = false;
    if bytes.get(*pos) == Some(&b'!') {
        *pos += 1;
        *pos = skip_simplecss_spaces(bytes, *pos);
        if s.get(*pos..)
            .is_some_and(|tail| tail.starts_with("important"))
        {
            *pos += "important".len();
            important = true;
        }
    }

    *pos = skip_simplecss_spaces(bytes, *pos);
    while bytes.get(*pos) == Some(&b';') {
        *pos += 1;
        *pos = skip_simplecss_spaces(bytes, *pos);
    }
    *pos = skip_simplecss_spaces(bytes, *pos);

    if value.is_empty() {
        return None;
    }

    Some(ParsedCssDecl {
        name,
        value,
        important,
    })
}

/// Tokenizes a declaration list (either a `<style>` block body or an inline
/// `style="..."` value) identically to `simplecss::DeclarationTokenizer` /
/// `simplecss::consume_declarations`, stopping at the first invalid token.
fn parse_simplecss_declarations<'a>(
    input: &'a str,
    mut stylesheet_budget: Option<&mut CssParseBudget>,
) -> Result<ParsedCssDeclList<'a>, SvgFallbackReason> {
    let bytes = input.as_bytes();
    let mut pos = 0usize;
    let mut declarations = Vec::new();
    let mut had_error = false;
    let mut unparsed_tail = "";

    loop {
        pos = skip_simplecss_spaces(bytes, pos);
        if pos >= bytes.len() {
            break;
        }
        let decl_start = pos;
        let Some(decl) = consume_simplecss_declaration(input, &mut pos) else {
            had_error = true;
            unparsed_tail = input.get(decl_start..).unwrap_or("");
            break;
        };
        if let Some(ref mut budget) = stylesheet_budget {
            budget.declarations = budget.declarations.saturating_add(1);
            if budget.declarations > MAX_CSS_DECLARATIONS {
                return Err(SvgFallbackReason::UnsafeStructure);
            }
        } else if declarations.len() >= MAX_INLINE_STYLE_DECLARATIONS {
            return Err(SvgFallbackReason::UnsafeStructure);
        }
        declarations.push(decl);
    }

    Ok(ParsedCssDeclList {
        declarations,
        had_error,
        unparsed_tail,
    })
}

fn extract_url_fragment_ids(css: &str) -> Vec<&str> {
    let lower = css.to_ascii_lowercase();
    let mut ids = Vec::new();
    let mut search_from = 0usize;
    while let Some(rel) = lower.get(search_from..).and_then(|s| s.find("url(")) {
        let start = search_from + rel + 4;
        let Some(rest) = css.get(start..) else {
            break;
        };
        let Some(close_rel) = rest.find(')') else {
            break;
        };
        let inner = rest[..close_rel].trim();
        let unquoted = strip_matching_quotes_loose(inner);
        if let Some(id) = unquoted.strip_prefix('#')
            && is_safe_fragment_id(id)
        {
            ids.push(id);
        }
        search_from = start + close_rel + 1;
    }
    ids
}

fn collect_style_text(node: Node<'_, '_>) -> String {
    node.children()
        .filter(|c| c.node_type() == NodeType::Text)
        .filter_map(|c| c.text())
        .collect()
}

/// Validates a `<style>` element's CSS, inserts deduplicated bounded reference
/// effects into `css_index`, and returns the comment-stripped validated CSS text.
///
/// Returns:
/// - `Ok(Some(stripped))`: CSS is safe and within budgets; serializer emits `stripped`.
/// - `Ok(None)`: CSS is unsafe or syntactically invalid; serializer drops `<style>`.
/// - `Err(SvgFallbackReason::UnsafeStructure)`: CSS exceeds structural DoS budgets.
fn parse_style_element_rules<'a>(
    raw: &str,
    id_map: &HashMap<&'a str, Node<'a, 'a>>,
    budget: &mut CssParseBudget,
    css_index: &mut CssRuleIndex<CssRuleEffect>,
    font_css_index: &mut CssRuleIndex<FontCssEffect>,
) -> Result<Option<String>, SvgFallbackReason> {
    let Some(stripped) = sanitize_stylesheet_css(raw) else {
        return Ok(None);
    };
    if !parse_css_block_rules(&stripped, 0, id_map, budget, css_index, font_css_index)? {
        return Ok(None);
    }
    Ok(Some(stripped))
}

fn is_valid_at_rule_prelude(trimmed_prelude: &str) -> bool {
    let Some(after_at) = trimmed_prelude.strip_prefix('@') else {
        return false;
    };
    let mut pos = 0usize;
    consume_simplecss_ident(after_at, &mut pos).is_some()
}

fn parse_css_block_rules<'a>(
    css: &str,
    depth: usize,
    id_map: &HashMap<&'a str, Node<'a, 'a>>,
    budget: &mut CssParseBudget,
    css_index: &mut CssRuleIndex<CssRuleEffect>,
    font_css_index: &mut CssRuleIndex<FontCssEffect>,
) -> Result<bool, SvgFallbackReason> {
    if depth > MAX_CSS_NESTING_DEPTH {
        return Ok(false);
    }
    let Some((blocks, statements, trailing)) = split_css_top_level_rules(css) else {
        return Ok(false);
    };
    for stmt in statements {
        let trimmed_stmt = trim_css_ascii(stmt);
        // Top-level `;`-terminated statements in CSS 2.1 must be `@`-rules; a stray `;`
        // inside a selector prelude causes `simplecss::consume_rule_set` to skip to `{`.
        if !trimmed_stmt.is_empty() && !trimmed_stmt.starts_with('@') {
            return Ok(false);
        }
        for frag in extract_url_fragment_ids(stmt) {
            budget.rule_pairs = budget.rule_pairs.saturating_add(1);
            if budget.rule_pairs > MAX_CSS_RULE_ENTRIES {
                return Err(SvgFallbackReason::UnsafeStructure);
            }
            if id_map.contains_key(frag) {
                css_index.insert(
                    SubjectMatcher::default(),
                    CssRuleEffect::Url {
                        target_id: frag.to_owned(),
                        prop: CssRefProp::AnyElement,
                        important: false,
                    },
                )?;
            }
        }
    }
    let trailing_lower = trailing.to_ascii_lowercase();
    if trailing_lower.contains("url(") || trailing_lower.contains("inherit") {
        return Ok(false);
    }

    for (prelude, body) in blocks {
        budget.blocks = budget.blocks.saturating_add(1);
        if budget.blocks > MAX_CSS_BLOCKS {
            return Err(SvgFallbackReason::UnsafeStructure);
        }

        let trimmed_prelude = trim_css_ascii(prelude);
        if trimmed_prelude.starts_with('@') {
            if !is_valid_at_rule_prelude(trimmed_prelude) {
                return Ok(false);
            }
            for frag in extract_url_fragment_ids(trimmed_prelude) {
                budget.rule_pairs = budget.rule_pairs.saturating_add(1);
                if budget.rule_pairs > MAX_CSS_RULE_ENTRIES {
                    return Err(SvgFallbackReason::UnsafeStructure);
                }
                if id_map.contains_key(frag) {
                    css_index.insert(
                        SubjectMatcher::default(),
                        CssRuleEffect::Url {
                            target_id: frag.to_owned(),
                            prop: CssRefProp::AnyElement,
                            important: false,
                        },
                    )?;
                }
            }
            if !parse_css_block_rules(body, depth + 1, id_map, budget, css_index, font_css_index)? {
                return Ok(false);
            }
            continue;
        }

        if css_has_top_level_brace(body) {
            // Non-`@` CSS nesting is invalid in CSS 2.1 / `simplecss`; drop the stylesheet
            // rather than risking partial declaration parsing before the nested `{`.
            return Ok(false);
        }

        let Some(selectors) = split_css_selectors(trimmed_prelude, budget)? else {
            return Ok(false);
        };

        let mut seen_effects: HashSet<CssRuleEffect> = HashSet::new();
        let mut unique_effects: Vec<CssRuleEffect> = Vec::new();
        let mut push_effect = |effect: CssRuleEffect| {
            if seen_effects.insert(effect.clone()) {
                unique_effects.push(effect);
            }
        };
        let mut seen_font_effects: HashSet<FontCssEffect> = HashSet::new();
        let mut unique_font_effects: Vec<FontCssEffect> = Vec::new();
        let mut push_font_effect = |effect: FontCssEffect| {
            if seen_font_effects.insert(effect) {
                unique_font_effects.push(effect);
            }
        };

        let parsed_decls = parse_simplecss_declarations(body, Some(budget))?;
        for decl in parsed_decls.declarations {
            if decl.name.eq_ignore_ascii_case("filter") {
                return Ok(false);
            }
            if decl.name.eq_ignore_ascii_case("font-size") {
                if decl.value.eq_ignore_ascii_case("inherit") {
                    push_font_effect(FontCssEffect::Inherit);
                } else if let Some(spec) = parse_font_size_spec(decl.value)? {
                    push_font_effect(spec.into_css_effect());
                } else if !trim_css_ascii(decl.value).is_empty() {
                    push_font_effect(FontCssEffect::Unrecognized);
                }
            } else if decl.name.eq_ignore_ascii_case("font")
                && let Some(spec) = extract_font_shorthand_size_spec(decl.value)?
            {
                push_font_effect(spec.into_css_effect());
            }
            let urls = extract_url_fragment_ids(decl.value);
            let inh_slots = inheritable_slots_for_name(decl.name);

            if !inh_slots.is_empty() {
                if decl.value.eq_ignore_ascii_case("inherit") {
                    for &slot in inh_slots {
                        push_effect(CssRuleEffect::Inherit {
                            prop: CssRefProp::Inheritable(slot),
                            important: decl.important,
                        });
                    }
                } else if is_context_paint_value(decl.value) {
                    for &slot in inh_slots {
                        if matches!(slot, InheritableSlot::Fill | InheritableSlot::Stroke) {
                            push_effect(CssRuleEffect::ContextPaint {
                                slot,
                                important: decl.important,
                            });
                        }
                    }
                }
                for frag in urls {
                    for &slot in inh_slots {
                        push_effect(CssRuleEffect::Url {
                            target_id: frag.to_owned(),
                            prop: CssRefProp::Inheritable(slot),
                            important: decl.important,
                        });
                    }
                }
                continue;
            }

            if let Some(dslot) = direct_slot_for_name(decl.name) {
                if decl.value.eq_ignore_ascii_case("inherit") {
                    push_effect(CssRuleEffect::Inherit {
                        prop: CssRefProp::Direct(dslot),
                        important: decl.important,
                    });
                }
                for frag in urls {
                    push_effect(CssRuleEffect::Url {
                        target_id: frag.to_owned(),
                        prop: CssRefProp::Direct(dslot),
                        important: decl.important,
                    });
                }
                continue;
            }

            for frag in urls {
                push_effect(CssRuleEffect::Url {
                    target_id: frag.to_owned(),
                    prop: CssRefProp::AnyElement,
                    important: decl.important,
                });
            }
        }
        if parsed_decls.had_error && !parsed_decls.unparsed_tail.is_empty() {
            for frag in extract_url_fragment_ids(parsed_decls.unparsed_tail) {
                push_effect(CssRuleEffect::Url {
                    target_id: frag.to_owned(),
                    prop: CssRefProp::AnyElement,
                    important: false,
                });
            }
        }

        if unique_effects.is_empty() && unique_font_effects.is_empty() {
            continue;
        }

        let total_block_effects = unique_effects
            .len()
            .saturating_add(unique_font_effects.len());
        if selectors.is_empty() {
            budget.rule_pairs = budget.rule_pairs.saturating_add(total_block_effects);
            if budget.rule_pairs > MAX_CSS_RULE_ENTRIES {
                return Err(SvgFallbackReason::UnsafeStructure);
            }
            for effect in unique_effects {
                let keep = match &effect {
                    CssRuleEffect::Url { target_id, .. } => id_map.contains_key(target_id.as_str()),
                    CssRuleEffect::Inherit { .. } | CssRuleEffect::ContextPaint { .. } => true,
                };
                if keep {
                    css_index.insert(SubjectMatcher::default(), effect)?;
                }
            }
            for effect in unique_font_effects {
                font_css_index.insert(SubjectMatcher::default(), effect)?;
            }
            continue;
        }

        let mut seen_matchers: HashSet<SubjectMatcher> = HashSet::new();
        let mut unique_matchers: Vec<SubjectMatcher> = Vec::new();
        for sel in selectors {
            let matcher = parse_subject_matcher(sel);
            if seen_matchers.insert(matcher.clone()) {
                unique_matchers.push(matcher);
            }
        }

        let product = unique_matchers.len().saturating_mul(total_block_effects);
        budget.rule_pairs = budget.rule_pairs.saturating_add(product);
        if budget.rule_pairs > MAX_CSS_RULE_ENTRIES {
            return Err(SvgFallbackReason::UnsafeStructure);
        }

        for matcher in unique_matchers {
            for effect in &unique_effects {
                let keep = match effect {
                    CssRuleEffect::Url { target_id, .. } => id_map.contains_key(target_id.as_str()),
                    CssRuleEffect::Inherit { .. } | CssRuleEffect::ContextPaint { .. } => true,
                };
                if keep {
                    css_index.insert(matcher.clone(), effect.clone())?;
                }
            }
            for &effect in &unique_font_effects {
                font_css_index.insert(matcher.clone(), effect)?;
            }
        }
    }
    Ok(true)
}

type CssTopLevelParts<'a> = (Vec<(&'a str, &'a str)>, Vec<&'a str>, &'a str);

fn split_css_top_level_rules(css: &str) -> Option<CssTopLevelParts<'_>> {
    let mut blocks = Vec::new();
    let mut statements = Vec::new();
    let mut quote: Option<u8> = None;
    let mut paren_depth = 0usize;
    let mut bracket_depth = 0usize;
    let mut brace_depth = 0usize;
    let mut segment_start = 0usize;
    let mut prelude_range: Option<(usize, usize)> = None;
    let mut block_start = 0usize;

    for (i, b) in css.bytes().enumerate() {
        if let Some(q) = quote {
            if b == q {
                quote = None;
            }
            continue;
        }
        match b {
            b'"' | b'\'' => quote = Some(b),
            b'(' => paren_depth += 1,
            b')' => paren_depth = paren_depth.checked_sub(1)?,
            b'[' => bracket_depth += 1,
            b']' => bracket_depth = bracket_depth.checked_sub(1)?,
            b'{' if paren_depth == 0 && bracket_depth == 0 => {
                if brace_depth == 0 {
                    prelude_range = Some((segment_start, i));
                    block_start = i + 1;
                }
                brace_depth += 1;
            }
            b'}' if paren_depth == 0 && bracket_depth == 0 => {
                brace_depth = brace_depth.checked_sub(1)?;
                if brace_depth == 0 {
                    let (ps, pe) = prelude_range.take()?;
                    blocks.push((css.get(ps..pe)?, css.get(block_start..i)?));
                    segment_start = i + 1;
                }
            }
            b';' if brace_depth == 0 && paren_depth == 0 && bracket_depth == 0 => {
                statements.push(css.get(segment_start..i)?);
                segment_start = i + 1;
            }
            _ => {}
        }
    }
    if quote.is_some() || paren_depth != 0 || bracket_depth != 0 || brace_depth != 0 {
        return None;
    }
    let trailing = css.get(segment_start..)?;
    Some((blocks, statements, trailing))
}

fn css_has_top_level_brace(css: &str) -> bool {
    let mut quote: Option<u8> = None;
    let mut paren_depth = 0usize;
    let mut bracket_depth = 0usize;
    for b in css.bytes() {
        if let Some(q) = quote {
            if b == q {
                quote = None;
            }
            continue;
        }
        match b {
            b'"' | b'\'' => quote = Some(b),
            b'(' => paren_depth += 1,
            b')' => paren_depth = paren_depth.saturating_sub(1),
            b'[' => bracket_depth += 1,
            b']' => bracket_depth = bracket_depth.saturating_sub(1),
            b'{' if paren_depth == 0 && bracket_depth == 0 => return true,
            _ => {}
        }
    }
    false
}

fn split_css_selectors<'a>(
    prelude: &'a str,
    budget: &mut CssParseBudget,
) -> Result<Option<Vec<&'a str>>, SvgFallbackReason> {
    let mut quote: Option<u8> = None;
    let mut paren_depth = 0usize;
    let mut bracket_depth = 0usize;
    let mut out = Vec::new();
    let mut start = 0usize;
    for (i, b) in prelude.bytes().enumerate() {
        if let Some(q) = quote {
            if b == q {
                quote = None;
            }
            continue;
        }
        match b {
            b'"' | b'\'' => quote = Some(b),
            b'(' => paren_depth += 1,
            b')' => {
                let Some(next) = paren_depth.checked_sub(1) else {
                    return Ok(None);
                };
                paren_depth = next;
            }
            b'[' => bracket_depth += 1,
            b']' => {
                let Some(next) = bracket_depth.checked_sub(1) else {
                    return Ok(None);
                };
                bracket_depth = next;
            }
            // In `simplecss::SelectorTokenizer`, a bare `/` (not `/*`) finishes the
            // selector without error and `consume_rule_set` skips everything up to `{`.
            // Comments are already stripped, so reject bare `/` in selector preludes.
            b'/' if paren_depth == 0 && bracket_depth == 0 => {
                return Ok(None);
            }
            b',' if paren_depth == 0 && bracket_depth == 0 => {
                let Some(slice) = prelude.get(start..i) else {
                    return Ok(None);
                };
                let piece = trim_css_ascii(slice);
                if !piece.is_empty() {
                    budget.selectors = budget.selectors.saturating_add(1);
                    if budget.selectors > MAX_CSS_SELECTORS {
                        return Err(SvgFallbackReason::UnsafeStructure);
                    }
                    out.push(piece);
                }
                start = i + 1;
            }
            _ => {}
        }
    }
    if quote.is_some() || paren_depth != 0 || bracket_depth != 0 {
        return Ok(None);
    }
    let Some(tail) = prelude.get(start..) else {
        return Ok(None);
    };
    let last = trim_css_ascii(tail);
    if !last.is_empty() {
        budget.selectors = budget.selectors.saturating_add(1);
        if budget.selectors > MAX_CSS_SELECTORS {
            return Err(SvgFallbackReason::UnsafeStructure);
        }
        out.push(last);
    }
    Ok(Some(out))
}

/// Conservatively parses the subject (rightmost) compound selector using
/// `simplecss` ASCII combinator boundaries and `is_simplecss_name_char`
/// identifiers so matching is always a superset of actual `simplecss` matches.
fn parse_subject_matcher(selector: &str) -> SubjectMatcher {
    let trimmed = trim_css_ascii(selector);
    let mut quote: Option<u8> = None;
    let mut paren_depth = 0usize;
    let mut bracket_depth = 0usize;
    let mut subject_start = 0usize;

    for (i, b) in trimmed.bytes().enumerate() {
        if let Some(q) = quote {
            if b == q {
                quote = None;
            }
            continue;
        }
        match b {
            b'"' | b'\'' => quote = Some(b),
            b'(' => paren_depth += 1,
            b')' => paren_depth = paren_depth.saturating_sub(1),
            b'[' => bracket_depth += 1,
            b']' => bracket_depth = bracket_depth.saturating_sub(1),
            b' ' | b'\t' | b'\n' | b'\r' | b'\x0c' | b'>' | b'+' | b'~'
                if paren_depth == 0 && bracket_depth == 0 =>
            {
                subject_start = i + 1;
            }
            _ => {}
        }
    }

    let Some(subject) = trimmed.get(subject_start..) else {
        return SubjectMatcher::default();
    };
    let mut matcher = SubjectMatcher::default();
    let mut chars = subject.char_indices().peekable();

    while let Some((_, ch)) = chars.next() {
        match ch {
            '*' => {
                if let Some((_, '|')) = chars.peek() {
                    chars.next();
                } else {
                    matcher.tag = None;
                }
            }
            '[' => {
                let mut depth = 1usize;
                let mut inner_quote: Option<char> = None;
                for (_, c) in chars.by_ref() {
                    if let Some(q) = inner_quote {
                        if c == q {
                            inner_quote = None;
                        }
                        continue;
                    }
                    match c {
                        '"' | '\'' => inner_quote = Some(c),
                        '[' => depth += 1,
                        ']' => {
                            depth -= 1;
                            if depth == 0 {
                                break;
                            }
                        }
                        _ => {}
                    }
                }
                if depth != 0 || inner_quote.is_some() {
                    return SubjectMatcher::default();
                }
            }
            ':' => {
                if let Some((_, ':')) = chars.peek() {
                    chars.next();
                }
                while let Some(&(_, c)) = chars.peek() {
                    if is_simplecss_name_char(c) {
                        chars.next();
                    } else {
                        break;
                    }
                }
                if let Some(&(_, '(')) = chars.peek() {
                    chars.next();
                    let mut depth = 1usize;
                    let mut inner_quote: Option<char> = None;
                    for (_, c) in chars.by_ref() {
                        if let Some(q) = inner_quote {
                            if c == q {
                                inner_quote = None;
                            }
                            continue;
                        }
                        match c {
                            '"' | '\'' => inner_quote = Some(c),
                            '(' => depth += 1,
                            ')' => {
                                depth -= 1;
                                if depth == 0 {
                                    break;
                                }
                            }
                            _ => {}
                        }
                    }
                    if depth != 0 || inner_quote.is_some() {
                        return SubjectMatcher::default();
                    }
                }
            }
            '.' => {
                let mut ident = String::new();
                while let Some(&(_, c)) = chars.peek() {
                    if is_simplecss_name_char(c) {
                        ident.push(c);
                        chars.next();
                    } else {
                        break;
                    }
                }
                if ident.is_empty() {
                    return SubjectMatcher::default();
                }
                matcher.classes.push(ident);
            }
            '#' => {
                let mut ident = String::new();
                while let Some(&(_, c)) = chars.peek() {
                    if is_simplecss_name_char(c) {
                        ident.push(c);
                        chars.next();
                    } else {
                        break;
                    }
                }
                if ident.is_empty() {
                    return SubjectMatcher::default();
                }
                matcher.ids.push(ident);
            }
            c if is_simplecss_name_start(c) || c == '-' => {
                let mut ident = String::new();
                ident.push(c);
                while let Some(&(_, next_c)) = chars.peek() {
                    if is_simplecss_name_char(next_c) {
                        ident.push(next_c);
                        chars.next();
                    } else {
                        break;
                    }
                }
                if let Some(&(_, '|')) = chars.peek() {
                    chars.next();
                    continue;
                }
                matcher.tag = Some(ident.to_ascii_lowercase());
            }
            _ => return SubjectMatcher::default(),
        }
    }

    matcher.classes.sort();
    matcher.classes.dedup();
    matcher.ids.sort();
    matcher.ids.dedup();
    matcher
}

/// Detects CSS `filter:` property declarations (e.g. `filter: url(#f)` or
/// `filter : blur(10px)`) without rejecting benign names like `.filter-card` or
/// `color-interpolation-filters`.
fn contains_css_filter_property(lower: &str) -> bool {
    const NEEDLE: &str = "filter";
    let mut search_from = 0usize;
    while let Some(rel) = lower.get(search_from..).and_then(|s| s.find(NEEDLE)) {
        let start = search_from + rel;
        let after = start + NEEDLE.len();
        let boundary_before = lower
            .get(..start)
            .and_then(|prefix| prefix.chars().next_back())
            .is_none_or(|ch| !ch.is_ascii_alphanumeric() && ch != '-' && ch != '_');
        if boundary_before
            && lower
                .get(after..)
                .and_then(|rest| rest.chars().find(|ch| !ch.is_whitespace()))
                == Some(':')
        {
            return true;
        }
        search_from = after;
    }
    false
}

/// Strips CSS `/* ... */` comments outside quoted strings and `(...)`/`[...]`
/// while enforcing structural invariants that prevent parser differentials with
/// `simplecss` (rejecting unclosed comments/quotes/delimiters, stray `*/`,
/// backslashes inside strings, `)` inside parenthesized quotes, `{`/`}` inside
/// quotes/parens/brackets, and `;` inside parens/brackets or stylesheet quotes).
fn strip_css_comments(input: &str, strict_stylesheet: bool) -> Option<String> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut quote: Option<u8> = None;
    let mut quote_paren_depth = 0usize;
    let mut paren_depth = 0usize;
    let mut bracket_depth = 0usize;
    let mut i = 0usize;

    while i < bytes.len() {
        let b = bytes[i];
        if let Some(q) = quote {
            if b == b'\\' {
                return None;
            }
            if b == q {
                quote = None;
                out.push(b);
                i += 1;
                continue;
            }
            if matches!(b, b'{' | b'}') {
                return None;
            }
            if strict_stylesheet && b == b';' {
                return None;
            }
            if quote_paren_depth > 0 && b == b')' {
                return None;
            }
            out.push(b);
            i += 1;
            continue;
        }

        if b == b'/' && bytes.get(i + 1) == Some(&b'*') && paren_depth == 0 && bracket_depth == 0 {
            let mut j = i + 2;
            let mut found = false;
            while j + 1 < bytes.len() {
                if bytes[j] == b'*' && bytes[j + 1] == b'/' {
                    i = j + 2;
                    found = true;
                    break;
                }
                j += 1;
            }
            if !found {
                return None;
            }
            out.push(b' ');
            continue;
        }
        if b == b'*' && bytes.get(i + 1) == Some(&b'/') && paren_depth == 0 && bracket_depth == 0 {
            return None;
        }

        match b {
            b'"' | b'\'' => {
                quote = Some(b);
                quote_paren_depth = paren_depth;
                out.push(b);
            }
            b'(' => {
                paren_depth += 1;
                out.push(b);
            }
            b')' => {
                paren_depth = paren_depth.checked_sub(1)?;
                out.push(b);
            }
            b'[' => {
                bracket_depth += 1;
                out.push(b);
            }
            b']' => {
                bracket_depth = bracket_depth.checked_sub(1)?;
                out.push(b);
            }
            b'{' | b'}' => {
                if !strict_stylesheet || paren_depth > 0 || bracket_depth > 0 {
                    return None;
                }
                out.push(b);
            }
            b';' => {
                if paren_depth > 0 || bracket_depth > 0 {
                    return None;
                }
                out.push(b);
            }
            _ => out.push(b),
        }
        i += 1;
    }

    if quote.is_some() || paren_depth != 0 || bracket_depth != 0 {
        return None;
    }
    String::from_utf8(out).ok()
}

fn attribute_needs_css_check(local_name: &str, value: &str) -> bool {
    if local_name == "style" {
        return true;
    }
    if matches!(
        local_name,
        "d" | "points" | "transform" | "id" | "class" | "viewBox"
    ) {
        return false;
    }
    let lower = value.to_ascii_lowercase();
    lower.contains("url(")
        || lower.contains("/*")
        || lower.contains("*/")
        || lower.contains('\\')
        || lower.contains("@import")
        || lower.contains("@font-face")
        || lower.contains("expression(")
        || lower.contains("javascript:")
        || lower.contains("vbscript:")
        || lower.contains("data:")
        || lower.contains("http:")
        || lower.contains("https:")
        || lower.contains("file:")
        || lower.contains("ftp:")
        || lower.contains("//")
}

fn serialize_node<'a>(
    node: Node<'a, 'a>,
    depth: usize,
    is_root: bool,
    id_map: &HashMap<&'a str, Node<'a, 'a>>,
    validated_css: &ValidatedCssCache,
    max_output_bytes: usize,
    out: &mut String,
) -> Result<(), SvgFallbackReason> {
    if depth > MAX_SVG_DEPTH {
        return Err(SvgFallbackReason::UnsafeStructure);
    }
    if out.len() > max_output_bytes {
        return Err(SvgFallbackReason::TooLarge);
    }

    match node.node_type() {
        NodeType::Element => {
            if !is_kept_element(node) {
                return Ok(());
            }
            let local_name = node.tag_name().name();
            let resolved_href = extract_href_fragment(node, Some(id_map));
            if local_name == "use" && resolved_href.is_none() {
                return Ok(());
            }
            let validated_style_css = if local_name == "style" {
                let Some(css) = validated_css.style_elements.get(&node.id()) else {
                    return Ok(());
                };
                Some(css.as_str())
            } else {
                None
            };

            out.push('<');
            out.push_str(local_name);
            if is_root {
                out.push_str(" xmlns=\"");
                out.push_str(SVG_NS);
                out.push('"');
            }

            let mut emitted_href = false;
            for attr in node.attributes() {
                let attr_name = attr.name();
                let attr_ns = attr.namespace();
                if attr_name.eq_ignore_ascii_case("xmlns") || attr_name.starts_with("xmlns:") {
                    continue;
                }
                match attr_ns {
                    None => {
                        if is_href_attr(attr_name) {
                            if !emitted_href && let Some(id) = resolved_href {
                                let mut frag = String::with_capacity(id.len() + 1);
                                frag.push('#');
                                frag.push_str(id);
                                push_xml_attr(out, "href", &frag);
                                emitted_href = true;
                            }
                            continue;
                        }
                        if attr_name == "id" {
                            // Emit only the single winning forward-pre-order `id` so every `id`
                            // in the sanitized XML is safe and unique.
                            if id_map
                                .get(attr.value())
                                .is_some_and(|winner| winner.id() == node.id())
                            {
                                push_xml_attr(out, "id", attr.value());
                            }
                            continue;
                        }
                        // `usvg` ignores XML `marker="..."` (only CSS `marker` shorthand
                        // inside `<style>` / `style="..."` is active); drop it canonically.
                        if attr_name == "marker" {
                            continue;
                        }
                        if !is_allowed_attribute(local_name, attr_name, attr.value()) {
                            continue;
                        }
                        if attr_name == "style" {
                            if let Some(clean_style) = validated_css.inline_styles.get(&node.id()) {
                                push_xml_attr(out, "style", clean_style);
                            }
                            continue;
                        }
                        if attribute_needs_css_check(attr_name, attr.value())
                            && !is_safe_non_style_attr(attr.value())
                        {
                            continue;
                        }
                        push_xml_attr(out, attr_name, attr.value());
                    }
                    Some(XLINK_NS) => {
                        if is_href_attr(attr_name)
                            && !emitted_href
                            && let Some(id) = resolved_href
                        {
                            let mut frag = String::with_capacity(id.len() + 1);
                            frag.push('#');
                            frag.push_str(id);
                            push_xml_attr(out, "href", &frag);
                            emitted_href = true;
                        }
                    }
                    Some(XML_NS) => {
                        // Allow xml:space only; explicitly drop xml:base and xml:id.
                        let trimmed_space = trim_css_ascii(attr.value());
                        if attr_name == "space" && matches!(trimmed_space, "default" | "preserve") {
                            push_xml_attr(out, "xml:space", trimmed_space);
                        }
                    }
                    Some(_) => {}
                }
            }

            out.push('>');
            if let Some(css) = validated_style_css {
                push_xml_escaped(out, css);
            } else {
                for child in node.children() {
                    serialize_node(
                        child,
                        depth + 1,
                        false,
                        id_map,
                        validated_css,
                        max_output_bytes,
                        out,
                    )?;
                }
            }
            out.push_str("</");
            out.push_str(local_name);
            out.push('>');
        }
        NodeType::Text => {
            if let Some(text) = node.text() {
                push_xml_escaped(out, text);
            }
        }
        NodeType::Root | NodeType::Comment | NodeType::PI => {}
    }

    if out.len() > max_output_bytes {
        return Err(SvgFallbackReason::TooLarge);
    }
    Ok(())
}

fn push_xml_attr(out: &mut String, name: &str, value: &str) {
    out.push(' ');
    out.push_str(name);
    out.push_str("=\"");
    push_xml_escaped(out, value);
    out.push('"');
}

fn push_xml_escaped(out: &mut String, text: &str) {
    for ch in text.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            _ => out.push(ch),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitizes_valid_svg_and_strips_active_and_external_content() {
        let dirty = r##"<?xml-stylesheet type="text/css" href="https://evil.example/a.css"?>
<svg xmlns:xlink="http://www.w3.org/1999/xlink" width="64" height="64" viewBox="0 0 64 64" onload="alert(1)">
  <script>fetch('https://evil.example')</script>
  <foreignObject width="10" height="10"><div>bad</div></foreignObject>
  <image href="/etc/passwd" width="10" height="10"/>
  <image xlink:href="https://evil.example/pixel.png" width="10" height="10"/>
  <image href="data:image/svg+xml,&lt;svg/&gt;" width="10" height="10"/>
  <defs>
    <linearGradient id="g1"><stop offset="0%" stop-color="#3b82f6"/></linearGradient>
  </defs>
  <rect id="box" x="4" y="4" width="56" height="56" fill="url(#g1)" onclick="evil()"/>
  <circle cx="32" cy="32" r="12" style="fill: url(https://evil.example/x)"/>
  <style>@import url("https://evil.example/font.css");</style>
  <use xlink:href="#box"/>
  <use href="https://evil.example/x.svg#box"/>
  <text x="8" y="36">OK &amp; Safe</text>
</svg>"##;

        let sanitized = sanitize_svg_for_preview(dirty).expect("sanitized");
        assert_eq!(sanitized.intrinsic_size, Some((64.0, 64.0)));
        let xml = &sanitized.xml;
        assert!(xml.contains("xmlns=\"http://www.w3.org/2000/svg\""));
        assert!(xml.contains("<rect"));
        assert!(xml.contains("fill=\"url(#g1)\""));
        assert!(xml.contains("<use href=\"#box\">"));
        assert!(xml.contains("OK &amp; Safe"));

        for forbidden in [
            "script",
            "foreignObject",
            "image",
            "onload",
            "onclick",
            "passwd",
            "evil.example",
            "data:image",
            "@import",
            "xml-stylesheet",
        ] {
            assert!(
                !xml.to_ascii_lowercase()
                    .contains(&forbidden.to_ascii_lowercase()),
                "sanitized XML leaked {forbidden:?}: {xml}"
            );
        }
    }

    #[test]
    fn rejects_malformed_dtd_oversized_and_use_bomb_svgs() {
        assert_eq!(
            sanitize_svg_for_preview("<svg><circle></svg>"),
            Err(SvgFallbackReason::Malformed)
        );
        assert_eq!(
            sanitize_svg_for_preview("<html><body>not svg</body></html>"),
            Err(SvgFallbackReason::Malformed)
        );
        let dtd = r#"<!DOCTYPE svg [<!ENTITY xxe SYSTEM "file:///etc/passwd">]><svg>&xxe;</svg>"#;
        assert_eq!(
            sanitize_svg_for_preview(dtd),
            Err(SvgFallbackReason::Malformed)
        );

        let too_big = format!("<svg>{}</svg>", " ".repeat(MAX_SVG_PREVIEW_BYTES));
        assert_eq!(
            sanitize_svg_for_preview(&too_big),
            Err(SvgFallbackReason::TooLarge)
        );

        let huge_dim = r#"<svg width="50000" height="50000"><rect width="10" height="10"/></svg>"#;
        assert_eq!(
            sanitize_svg_for_preview(huge_dim),
            Err(SvgFallbackReason::OversizedDimensions)
        );

        let bad_viewbox = r#"<svg viewBox="0 0 -10 10"><rect width="10" height="10"/></svg>"#;
        assert_eq!(
            sanitize_svg_for_preview(bad_viewbox),
            Err(SvgFallbackReason::OversizedDimensions)
        );

        let cycle = r##"<svg viewBox="0 0 10 10"><g id="a"><use href="#b"/></g><g id="b"><use href="#a"/></g><use href="#a"/></svg>"##;
        assert_eq!(
            sanitize_svg_for_preview(cycle),
            Err(SvgFallbackReason::UnsafeStructure)
        );
    }

    #[test]
    fn strips_encoded_hrefs_css_escapes_and_unsafe_std_deviation() {
        let sneaky = r##"<svg viewBox="0 0 40 40">
            <rect width="40" height="40" style="fill: \75 rl(#g)"/>
            <rect width="40" height="40" style="/*c*/fill: url(https://evil.example/a)"/>
            <use href="&#x68;ttps://evil.example/a.svg#x"/>
            <filter id="f"><feGaussianBlur stdDeviation="9999"/></filter>
            <circle cx="20" cy="20" r="10" fill="#22c55e" xml:base="https://evil.example/"/>
        </svg>"##;

        let sanitized = sanitize_svg_for_preview(sneaky).expect("sanitized");
        let xml = &sanitized.xml;
        assert!(!xml.contains("style="));
        assert!(!xml.contains("href="));
        assert!(!xml.contains("stdDeviation="));
        assert!(!xml.contains("xml:base"));
        assert!(xml.contains("fill=\"#22c55e\""));
    }

    #[test]
    fn rasterizes_valid_svg_and_falls_back_on_malformed_svg() {
        let renderer = SvgRenderer::new(Arc::new(()));
        let valid = r##"<svg xmlns="http://www.w3.org/2000/svg" width="48" height="24" viewBox="0 0 48 24"><rect width="48" height="24" rx="4" fill="#2563eb"/><circle cx="12" cy="12" r="6" fill="#ffffff"/></svg>"##;
        match rasterize_svg_preview(valid, &renderer) {
            SvgPreviewState::Ready(image) => {
                let sz = image.size(0);
                assert_eq!(sz.width, DevicePixels(960));
                assert_eq!(sz.height, DevicePixels(480));
            }
            SvgPreviewState::Loading => panic!("expected synchronous ready result"),
            SvgPreviewState::Failed(reason) => panic!("valid SVG failed to rasterize: {reason:?}"),
        }

        match rasterize_svg_preview("<svg><broken", &renderer) {
            SvgPreviewState::Failed(SvgFallbackReason::Malformed) => {}
            _ => panic!("malformed SVG must fall back with Malformed reason"),
        }

        let scripted = r##"<svg width="32" height="32" viewBox="0 0 32 32"><script>alert(1)</script><rect width="32" height="32" fill="#10b981"/></svg>"##;
        assert!(matches!(
            rasterize_svg_preview(scripted, &renderer),
            SvgPreviewState::Ready(_)
        ));
    }

    #[test]
    fn svg_preview_cache_evicts_oldest_and_returns_dropped_image() {
        let renderer = SvgRenderer::new(Arc::new(()));
        let mut cache = SvgPreviewCache::default();
        let svg = r##"<svg width="16" height="16" viewBox="0 0 16 16"><rect width="16" height="16" fill="#000"/></svg>"##;
        let SvgPreviewState::Ready(image) = rasterize_svg_preview(svg, &renderer) else {
            panic!("expected rasterized image");
        };
        let overwritten_key = SvgPreviewKey::new(MessageId::new(), 1, 999, svg);
        assert!(
            cache
                .insert(overwritten_key, SvgPreviewState::Ready(Arc::clone(&image)))
                .is_none()
        );
        assert!(
            cache
                .insert(overwritten_key, SvgPreviewState::Loading)
                .is_some(),
            "overwriting a Ready entry with Loading must return the old image"
        );
        assert!(
            cache
                .insert(overwritten_key, SvgPreviewState::Ready(Arc::clone(&image)))
                .is_none()
        );
        assert!(
            cache
                .insert(overwritten_key, SvgPreviewState::Ready(Arc::clone(&image)))
                .is_some(),
            "overwriting a Ready entry with Ready must return the old image"
        );
        let mut evicted_count = 0usize;
        for idx in 0..(MAX_CACHED_SVG_PREVIEWS + 2) {
            let key = SvgPreviewKey::new(MessageId::new(), 1, idx, svg);
            if cache
                .insert(key, SvgPreviewState::Ready(Arc::clone(&image)))
                .is_some()
            {
                evicted_count += 1;
            }
        }
        assert_eq!(evicted_count, 3);
    }

    #[test]
    fn rejects_non_ascii_width_and_height_without_panicking() {
        for bad in [
            r#"<svg width="1€" height="10"/>"#,
            r#"<svg width="10" height="1€"/>"#,
            r#"<svg width="€px" height="10"/>"#,
            r#"<svg width="1é" height="10"/>"#,
            r#"<svg width="px" height="10"/>"#,
        ] {
            assert_eq!(
                sanitize_svg_for_preview(bad),
                Err(SvgFallbackReason::OversizedDimensions),
                "unexpected result for {bad}"
            );
        }

        let valid = r#"<svg width="12.5px" height="24pt"><rect width="10" height="10"/></svg>"#;
        let sanitized = sanitize_svg_for_preview(valid).expect("valid SVG dimensions");
        assert_eq!(sanitized.intrinsic_size, Some((12.5, 32.0)));
    }

    #[test]
    fn strips_filter_dos_and_overflow_payloads_safely() {
        let renderer = SvgRenderer::new(Arc::new(()));
        let payloads = [
            // feTurbulence unbounded numOctaves + stitchTiles i32 overflow
            r##"<svg width="64" height="64" viewBox="0 0 64 64"><defs><filter id="f"><feTurbulence numOctaves="100000000" stitchTiles="stitch"/></filter></defs><rect width="64" height="64" filter="url(#f)"/></svg>"##,
            // feMorphology O(W * H * rx * ry) DoS
            r##"<svg width="64" height="64" viewBox="0 0 64 64"><defs><filter id="f"><feMorphology operator="dilate" radius="1000"/></filter></defs><rect width="64" height="64" filter="url(#f)"/></svg>"##,
            // feConvolveMatrix O(W * H * orderX * orderY) DoS
            r##"<svg width="64" height="64" viewBox="0 0 64 64"><defs><filter id="f"><feConvolveMatrix order="500 500" kernelMatrix="1"/></filter></defs><rect width="64" height="64" filter="url(#f)"/></svg>"##,
            // CSS blur() / drop-shadow() / filter: rules + extreme scale paired with blur
            r##"<svg width="64" height="64" viewBox="0 0 64 64">
                <defs><filter id="f"><feGaussianBlur stdDeviation="200"/></filter></defs>
                <style>.filter-card { fill: #22c55e; }</style>
                <style>rect { filter/*c*/: drop-shadow(0 0 1e20 red); }</style>
                <rect width="10" height="10" filter="blur(1e20)"/>
                <rect width="10" height="10" filter="drop-shadow(0 0 1e20 red)"/>
                <rect width="10" height="10" style="filter: blur(1e20)"/>
                <rect width="10" height="10" style="fill: #123456"/>
                <rect class="filter-card" width="1e-18" height="1e-18" filter="url(#f)" transform="scale(1e20)"/>
            </svg>"##,
        ];

        for payload in payloads {
            let sanitized = sanitize_svg_for_preview(payload).expect("sanitized");
            let lower = sanitized.xml.to_ascii_lowercase();
            for forbidden in [
                "<filter",
                "feturbulence",
                "femorphology",
                "feconvolvematrix",
                "fegaussianblur",
                "filter=",
                "blur(",
                "drop-shadow(",
            ] {
                assert!(
                    !lower.contains(forbidden),
                    "sanitized XML leaked {forbidden:?}: {}",
                    sanitized.xml
                );
            }
            assert!(matches!(
                rasterize_svg_preview(payload, &renderer),
                SvgPreviewState::Ready(_)
            ));
        }

        let styled = sanitize_svg_for_preview(payloads[3]).expect("sanitized");
        assert!(styled.xml.contains(".filter-card { fill: #22c55e; }"));
        assert!(styled.xml.contains("style=\"fill: #123456\""));
    }

    #[test]
    fn rejects_use_subtree_flat_and_dag_amplification_bombs() {
        // Flat bomb: 9,900 rects inside #big referenced 64 times -> 633,600 nodes.
        let mut flat = String::from(r#"<svg viewBox="0 0 10 10"><defs><g id="big">"#);
        for _ in 0..9_900 {
            flat.push_str("<rect/>");
        }
        flat.push_str("</g></defs>");
        for _ in 0..64 {
            flat.push_str(r##"<use href="#big"/>"##);
        }
        flat.push_str("</svg>");
        assert_eq!(
            sanitize_svg_for_preview(&flat),
            Err(SvgFallbackReason::UnsafeStructure)
        );

        // Doubling DAG bomb: 5,000 rects in #L0 doubled 8 times -> 1,280,000 nodes.
        let mut dag = String::from(r#"<svg viewBox="0 0 10 10"><defs><g id="L0">"#);
        for _ in 0..5_000 {
            dag.push_str("<rect/>");
        }
        dag.push_str("</g>");
        for level in 1..=8 {
            let prev = level - 1;
            dag.push_str(&format!(
                r##"<g id="L{level}"><use href="#L{prev}"/><use href="#L{prev}"/></g>"##
            ));
        }
        dag.push_str(r##"</defs><use href="#L8"/></svg>"##);
        assert_eq!(
            sanitize_svg_for_preview(&dag),
            Err(SvgFallbackReason::UnsafeStructure)
        );

        // Valid bounded reuse remains allowed.
        let valid = r##"<svg viewBox="0 0 20 20"><defs><g id="dot"><circle r="2"/></g></defs><use href="#dot"/><use href="#dot"/><use href="#dot"/><use href="#dot"/></svg>"##;
        assert!(sanitize_svg_for_preview(valid).is_ok());

        // Combined DOM + <use> depth beyond MAX_SVG_DEPTH is rejected.
        let mut deep_chain = String::from(r#"<svg viewBox="0 0 10 10"><defs><g id="deep">"#);
        deep_chain.push_str(&"<g>".repeat(39));
        deep_chain.push_str("<rect/>");
        deep_chain.push_str(&"</g>".repeat(39));
        deep_chain.push_str("</g></defs>");
        deep_chain.push_str(&"<g>".repeat(30));
        deep_chain.push_str(r##"<use href="#deep"/>"##);
        deep_chain.push_str(&"</g>".repeat(30));
        deep_chain.push_str("</svg>");
        assert_eq!(
            sanitize_svg_for_preview(&deep_chain),
            Err(SvgFallbackReason::UnsafeStructure)
        );
    }

    #[test]
    fn allowlist_strips_unknown_future_elements_and_attributes() {
        let renderer = SvgRenderer::new(Arc::new(()));
        let dirty = r##"<svg xmlns="http://www.w3.org/2000/svg" width="80" height="80" viewBox="0 0 80 80" future-attr="1" data-payload="secret" aria-label="ignored">
            <title>Diagram</title>
            <desc>Static vector test</desc>
            <meshgradient id="mg"><rect width="10" height="10"/></meshgradient>
            <hatch id="h"><path d="M0 0 L10 10"/></hatch>
            <futureWidget x="0" y="0"><circle id="hidden" r="5"/></futureWidget>
            <SCRIPT>alert(1)</SCRIPT>
            <a href="#box"><rect width="10" height="10"/></a>
            <style type="text/javascript">.unused { fill: red; }</style>
            <style>.unclosed { fill: url(#bg);</style>
            <style type="text/css">.accent { fill: url(#bg); }</style>
            <defs>
                <linearGradient id="bg" x1="0" y1="0" x2="1" y2="1">
                    <stop offset="0%" stop-color="#3b82f6"/>
                    <stop offset="100%" stop-color="#1d4ed8"/>
                </linearGradient>
                <radialGradient id="rg" cx="50%" cy="50%" r="50%">
                    <stop offset="0%" stop-color="#fff"/>
                    <stop offset="100%" stop-color="#cbd5e1"/>
                </radialGradient>
                <pattern id="grid" width="10" height="10" patternUnits="userSpaceOnUse">
                    <path d="M10 0 L0 0 0 10" fill="none" stroke="#94a3b8" stroke-width="0.5"/>
                </pattern>
                <clipPath id="clip"><rect x="2" y="2" width="76" height="76" rx="6"/></clipPath>
                <mask id="fade"><rect width="80" height="80" fill="#fff"/></mask>
                <marker id="arrow" viewBox="0 0 10 10" refX="8" refY="5" markerWidth="6" markerHeight="6" orient="auto">
                    <path d="M0 0 L10 5 L0 10 z" fill="#0f172a"/>
                </marker>
                <path id="curve" d="M10 60 Q40 20 70 60"/>
            </defs>
            <g clip-path="url(#clip)" mask="url(#fade)">
                <rect id="box" width="80" height="80" fill="url(#grid)" href="#bg" xml:id="badid"/>
                <rect class="accent" x="8" y="8" width="32" height="32" rx="4" future-style="x"/>
                <circle cx="56" cy="24" r="10" fill="url(#rg)"/>
                <ellipse cx="40" cy="60" rx="18" ry="8" fill="none" stroke="#0f172a"/>
                <polyline points="10,70 30,65 50,70" fill="none" stroke="#0f172a"/>
                <polygon points="60,65 70,75 50,75" fill="#10b981"/>
                <line x1="12" y1="48" x2="68" y2="48" stroke="#0f172a" marker-end="url(#arrow)"/>
                <text x="10" y="20" xml:space="preserve">Hi <tspan font-weight="bold">SVG</tspan></text>
                <text xml:space="bogus"><textPath href="#curve">Path</textPath></text>
                <use href="#hidden"/>
                <USE href="#box"/>
                <use HREF="#box"/>
            </g>
        </svg>"##;

        let sanitized = sanitize_svg_for_preview(dirty).expect("sanitized");
        let xml = &sanitized.xml;
        for forbidden in [
            "meshgradient",
            "hatch",
            "futureWidget",
            "future-attr",
            "future-style",
            "data-payload",
            "aria-label",
            "SCRIPT",
            "<a ",
            "text/javascript",
            ".unclosed",
            "xml:id",
            "xml:space=\"bogus\"",
            "hidden",
            "<USE",
            "HREF=",
            "<rect id=\"box\" width=\"80\" height=\"80\" fill=\"url(#grid)\" href=",
        ] {
            assert!(
                !xml.contains(forbidden),
                "sanitized XML leaked {forbidden:?}: {xml}"
            );
        }
        assert!(xml.contains("type=\"text/css\""));
        assert!(xml.contains("xml:space=\"preserve\""));
        assert!(xml.contains("clip-path=\"url(#clip)\""));
        assert!(xml.contains("mask=\"url(#fade)\""));
        assert!(xml.contains("marker-end=\"url(#arrow)\""));
        assert!(xml.contains("fill=\"url(#grid)\""));
        assert!(xml.contains("<textPath href=\"#curve\">"));
        assert!(matches!(
            rasterize_svg_preview(dirty, &renderer),
            SvgPreviewState::Ready(_)
        ));

        // Universal selector painting a gradient must not create a false cycle on <linearGradient>.
        let gradient_css = r##"<svg viewBox="0 0 20 20"><defs><linearGradient id="g"><stop offset="0%" stop-color="#000"/></linearGradient></defs><style>* { fill: url(#g); }</style><rect width="20" height="20"/></svg>"##;
        assert!(sanitize_svg_for_preview(gradient_css).is_ok());
    }

    #[test]
    fn rejects_direct_and_mutual_url_cycles_across_paint_servers_and_styles() {
        let renderer = SvgRenderer::new(Arc::new(()));
        let cyclic_payloads = [
            // Direct <pattern> cycles via fill, stroke, style, and href.
            r##"<svg viewBox="0 0 10 10"><defs><pattern id="p" width="4" height="4"><rect width="4" height="4" fill="url(#p)"/></pattern></defs><rect width="10" height="10" fill="url(#p)"/></svg>"##,
            r##"<svg viewBox="0 0 10 10"><defs><pattern id="p" width="4" height="4"><rect width="4" height="4" stroke="url(#p)"/></pattern></defs><rect width="10" height="10" fill="url(#p)"/></svg>"##,
            r##"<svg viewBox="0 0 10 10"><defs><pattern id="p" width="4" height="4"><rect width="4" height="4" style="fill: url(#p)"/></pattern></defs><rect width="10" height="10" fill="url(#p)"/></svg>"##,
            r##"<svg viewBox="0 0 10 10"><defs><pattern id="p1" href="#p2"/><pattern id="p2" href="#p1"/></defs></svg>"##,
            // Direct <mask> and <clipPath> cycles.
            r##"<svg viewBox="0 0 10 10"><defs><mask id="m"><rect width="10" height="10" mask="url(#m)"/></mask></defs><rect width="10" height="10" mask="url(#m)"/></svg>"##,
            r##"<svg viewBox="0 0 10 10"><defs><clipPath id="c"><rect width="10" height="10" clip-path="url(#c)"/></clipPath></defs><rect width="10" height="10" clip-path="url(#c)"/></svg>"##,
            r##"<svg viewBox="0 0 10 10"><defs><clipPath id="c" clip-path="url(#c)"><rect width="10" height="10"/></clipPath></defs></svg>"##,
            // Direct <marker> cycles via marker shorthand and marker-start/mid/end.
            r##"<svg viewBox="0 0 10 10"><defs><marker id="mk"><path d="M0 0 L1 1" marker-end="url(#mk)"/></marker></defs><path d="M0 0 L5 5" marker-end="url(#mk)"/></svg>"##,
            r##"<svg viewBox="0 0 10 10"><defs><marker id="mk"><path d="M0 0 L1 1" marker-start="url(#mk)"/></marker></defs></svg>"##,
            r##"<svg viewBox="0 0 10 10"><defs><marker id="mk"><path d="M0 0 L1 1" marker-mid="url(#mk)"/></marker></defs></svg>"##,
            r##"<svg viewBox="0 0 10 10"><defs><marker id="mk"><path d="M0 0 L1 1" marker="url(#mk)"/></marker></defs></svg>"##,
            // Gradient href cycle.
            r##"<svg viewBox="0 0 10 10"><defs><linearGradient id="g1" href="#g2"/><radialGradient id="g2" href="#g1"/></defs></svg>"##,
            // Mutual cross-element cycle: pattern -> mask -> clipPath -> marker -> pattern.
            r##"<svg viewBox="0 0 10 10"><defs>
                <pattern id="p" width="4" height="4"><rect width="4" height="4" mask="url(#m)"/></pattern>
                <mask id="m"><rect width="4" height="4" clip-path="url(#c)"/></mask>
                <clipPath id="c"><path d="M0 0 L4 4" marker-end="url(#mk)"/></clipPath>
                <marker id="mk"><rect width="2" height="2" fill="url(#p)"/></marker>
            </defs><rect width="10" height="10" fill="url(#p)"/></svg>"##,
            // Cross-mechanism cycle: pattern -> use -> pattern.
            r##"<svg viewBox="0 0 10 10"><defs>
                <pattern id="p" width="4" height="4"><use href="#g"/></pattern>
                <g id="g"><rect width="4" height="4" fill="url(#p)"/></g>
            </defs><rect width="10" height="10" fill="url(#p)"/></svg>"##,
            // <style> rule cycles (tag, class, id, @media).
            r##"<svg viewBox="0 0 10 10"><defs><pattern id="p" width="4" height="4"><rect width="4" height="4"/></pattern></defs><style>rect { fill: url(#p); }</style><rect width="10" height="10"/></svg>"##,
            r##"<svg viewBox="0 0 10 10"><defs><mask id="m" class="self"><rect width="4" height="4"/></mask></defs><style>.self { mask: url(#m); }</style></svg>"##,
            r##"<svg viewBox="0 0 10 10"><defs><clipPath id="a"><rect width="4" height="4"/></clipPath><clipPath id="b"><rect width="4" height="4"/></clipPath></defs><style>#a { clip-path: url(#b); } #b { clip-path: url(#a); }</style></svg>"##,
            r##"<svg viewBox="0 0 10 10"><defs><pattern id="p" width="4" height="4"><rect width="4" height="4"/></pattern></defs><style>@media all { rect { fill: url(#p); } }</style></svg>"##,
            // Inherited paint server cycle from <svg> into <pattern> child.
            r##"<svg viewBox="0 0 10 10" fill="url(#p)"><defs><pattern id="p" width="4" height="4"><rect width="4" height="4"/></pattern></defs><rect width="10" height="10"/></svg>"##,
        ];

        for payload in cyclic_payloads {
            assert_eq!(
                sanitize_svg_for_preview(payload),
                Err(SvgFallbackReason::UnsafeStructure),
                "expected cycle rejection for: {payload}"
            );
        }
        assert!(matches!(
            rasterize_svg_preview(cyclic_payloads[0], &renderer),
            SvgPreviewState::Failed(SvgFallbackReason::UnsafeStructure)
        ));

        // Inherited gradient overridden by solid fill inside <pattern> remains allowed.
        let non_cyclic = r##"<svg viewBox="0 0 10 10" fill="url(#p)"><defs><pattern id="p" width="4" height="4"><rect width="4" height="4" fill="#000"/></pattern></defs><rect width="10" height="10"/></svg>"##;
        assert!(sanitize_svg_for_preview(non_cyclic).is_ok());
    }

    #[test]
    fn rejects_url_dag_amplification_and_excessive_depth_in_bounded_time() {
        // Exponential <pattern> DAG: 20 doubling levels (2^20+ expansion).
        let mut pat_dag = String::from(
            r#"<svg viewBox="0 0 20 20"><defs><pattern id="p0" width="2" height="2">"#,
        );
        for _ in 0..16 {
            pat_dag.push_str(r#"<rect width="1" height="1"/>"#);
        }
        pat_dag.push_str("</pattern>");
        for level in 1..=20 {
            let prev = level - 1;
            pat_dag.push_str(&format!(
                r##"<pattern id="p{level}" width="2" height="2"><rect width="2" height="2" fill="url(#p{prev})" stroke="url(#p{prev})"/></pattern>"##
            ));
        }
        pat_dag.push_str(r##"</defs><rect width="20" height="20" fill="url(#p20)"/></svg>"##);
        assert_eq!(
            sanitize_svg_for_preview(&pat_dag),
            Err(SvgFallbackReason::UnsafeStructure)
        );

        // Exponential <mask> DAG.
        let mut mask_dag = String::from(r#"<svg viewBox="0 0 20 20"><defs><mask id="m0">"#);
        for _ in 0..16 {
            mask_dag.push_str(r#"<rect width="1" height="1"/>"#);
        }
        mask_dag.push_str("</mask>");
        for level in 1..=16 {
            let prev = level - 1;
            mask_dag.push_str(&format!(
                r##"<mask id="m{level}"><rect width="2" height="2" mask="url(#m{prev})"/><rect width="2" height="2" mask="url(#m{prev})"/></mask>"##
            ));
        }
        mask_dag.push_str(r##"</defs><rect width="20" height="20" mask="url(#m16)"/></svg>"##);
        assert_eq!(
            sanitize_svg_for_preview(&mask_dag),
            Err(SvgFallbackReason::UnsafeStructure)
        );

        // Exponential <clipPath> DAG.
        let mut clip_dag = String::from(r#"<svg viewBox="0 0 20 20"><defs><clipPath id="c0">"#);
        for _ in 0..16 {
            clip_dag.push_str(r#"<rect width="1" height="1"/>"#);
        }
        clip_dag.push_str("</clipPath>");
        for level in 1..=16 {
            let prev = level - 1;
            clip_dag.push_str(&format!(
                r##"<clipPath id="c{level}"><rect width="2" height="2" clip-path="url(#c{prev})"/><rect width="2" height="2" clip-path="url(#c{prev})"/></clipPath>"##
            ));
        }
        clip_dag.push_str(r##"</defs><rect width="20" height="20" clip-path="url(#c16)"/></svg>"##);
        assert_eq!(
            sanitize_svg_for_preview(&clip_dag),
            Err(SvgFallbackReason::UnsafeStructure)
        );

        // Exponential <marker> DAG.
        let mut marker_dag = String::from(r#"<svg viewBox="0 0 20 20"><defs><marker id="k0">"#);
        for _ in 0..16 {
            marker_dag.push_str(r#"<path d="M0 0 L1 1"/>"#);
        }
        marker_dag.push_str("</marker>");
        for level in 1..=16 {
            let prev = level - 1;
            marker_dag.push_str(&format!(
                r##"<marker id="k{level}"><path d="M0 0 L1 1" marker-start="url(#k{prev})" marker-end="url(#k{prev})"/></marker>"##
            ));
        }
        marker_dag.push_str(r##"</defs><path d="M0 0 L10 10" marker-end="url(#k16)"/></svg>"##);
        assert_eq!(
            sanitize_svg_for_preview(&marker_dag),
            Err(SvgFallbackReason::UnsafeStructure)
        );

        // Exponential DAG expressed via <style> class rules.
        let mut css_dag = String::from(
            r#"<svg viewBox="0 0 20 20"><defs><pattern id="s0" width="2" height="2">"#,
        );
        for _ in 0..16 {
            css_dag.push_str(r#"<rect width="1" height="1"/>"#);
        }
        css_dag.push_str("</pattern>");
        let mut css = String::new();
        for level in 1..=16 {
            let prev = level - 1;
            css_dag.push_str(&format!(
                r#"<pattern id="s{level}" width="2" height="2"><rect class="l{level}" width="2" height="2"/></pattern>"#
            ));
            css.push_str(&format!(
                ".l{level} {{ fill: url(#s{prev}); stroke: url(#s{prev}); }} "
            ));
        }
        css_dag.push_str(&format!(
            r##"</defs><style>{css}</style><rect class="l16" width="20" height="20"/></svg>"##
        ));
        assert_eq!(
            sanitize_svg_for_preview(&css_dag),
            Err(SvgFallbackReason::UnsafeStructure)
        );

        // Linear url(#id) chain exceeding MAX_SVG_DEPTH.
        let mut deep = String::from(
            r#"<svg viewBox="0 0 10 10"><defs><clipPath id="d0"><rect width="1" height="1"/></clipPath>"#,
        );
        for level in 1..=70 {
            let prev = level - 1;
            deep.push_str(&format!(
                r##"<clipPath id="d{level}"><rect width="1" height="1" clip-path="url(#d{prev})"/></clipPath>"##
            ));
        }
        deep.push_str(r##"</defs><rect width="10" height="10" clip-path="url(#d70)"/></svg>"##);
        assert_eq!(
            sanitize_svg_for_preview(&deep),
            Err(SvgFallbackReason::UnsafeStructure)
        );

        // Duplicate <style> rules are deduplicated and handled cleanly.
        let mut dup_css = String::from(
            r##"<svg viewBox="0 0 20 20"><defs><pattern id="dp" width="2" height="2"><rect width="1" height="1" fill="#000"/></pattern></defs><style>"##,
        );
        for _ in 0..2_000 {
            dup_css.push_str(".a{fill:url(#dp)}");
        }
        dup_css.push_str(r#"</style><rect class="a" width="10" height="10"/></svg>"#);
        assert!(sanitize_svg_for_preview(&dup_css).is_ok());
    }

    #[test]
    fn blocks_quoted_css_comment_bypass_and_emits_comment_stripped_css() {
        // Inline style quoted "/*" / "*/" hiding filter: blur(...) must be stripped.
        let inline_filter = r##"<svg viewBox="0 0 64 64">
            <defs><pattern id="p" width="4" height="4"><rect width="4" height="4" fill="#000"/></pattern></defs>
            <rect width="64" height="64" style="a: '/*'; fill: url(#p); filter: blur(1e20); b: '*/'"/>
        </svg>"##;
        let sanitized = sanitize_svg_for_preview(inline_filter).expect("sanitized");
        assert!(!sanitized.xml.contains("filter"));
        assert!(!sanitized.xml.contains("blur("));
        assert!(!sanitized.xml.contains("style="));

        // Inline style quoted "/*" / "*/" hiding a pattern cycle must be rejected.
        let inline_cycle = r##"<svg viewBox="0 0 10 10">
            <defs><pattern id="p" width="4" height="4"><rect width="4" height="4" style="a: '/*'; fill: url(#p); b: '*/'"/></pattern></defs>
            <rect width="10" height="10" fill="url(#p)"/>
        </svg>"##;
        assert_eq!(
            sanitize_svg_for_preview(inline_cycle),
            Err(SvgFallbackReason::UnsafeStructure)
        );

        // <style> quoted "/*" / "*/" hiding filter: blur(...) must drop <style>.
        let style_filter = r##"<svg viewBox="0 0 64 64">
            <defs><pattern id="p" width="4" height="4"><rect width="4" height="4" fill="#000"/></pattern></defs>
            <style>.x { a: "/*"; } rect { filter: blur(1e20); fill: url(#p); } .y { b: "*/"; }</style>
            <rect width="64" height="64"/>
        </svg>"##;
        let sanitized = sanitize_svg_for_preview(style_filter).expect("sanitized");
        assert!(!sanitized.xml.contains("<style"));
        assert!(!sanitized.xml.contains("filter"));
        assert!(!sanitized.xml.contains("blur("));

        // <style> quoted "/*" / "*/" hiding a cycle must be rejected.
        let style_cycle = r##"<svg viewBox="0 0 10 10">
            <defs><pattern id="p" width="4" height="4"><rect width="4" height="4"/></pattern></defs>
            <style>.x { a: "/*"; } rect { fill: url(#p); } .y { b: "*/"; }</style>
            <rect width="10" height="10"/>
        </svg>"##;
        assert_eq!(
            sanitize_svg_for_preview(style_cycle),
            Err(SvgFallbackReason::UnsafeStructure)
        );

        // Parenthesized quotes / comments (`foo(")` / `foo(/*)`) must not hide filter declarations.
        for sneaky in [
            r##"<svg viewBox="0 0 64 64"><rect width="64" height="64" style='a: foo("); filter: blur(1e20); b: bar(")'/></svg>"##,
            r##"<svg viewBox="0 0 64 64"><rect width="64" height="64" style="a: foo(/*); filter: blur(1e20); b: bar(*/)"/></svg>"##,
        ] {
            let sanitized = sanitize_svg_for_preview(sneaky).expect("sanitized");
            assert!(
                !sanitized.xml.contains("style="),
                "leaked style: {}",
                sanitized.xml
            );
            assert!(
                !sanitized.xml.contains("filter"),
                "leaked filter: {}",
                sanitized.xml
            );
        }

        // Benign CSS comments are stripped in serialized output so validator and serializer match.
        let commented = r##"<svg viewBox="0 0 20 20">
            <style>/* leading */ rect { fill: /* mid */ #22c55e; }</style>
            <rect width="20" height="20" style="/* inline */ stroke: #000"/>
        </svg>"##;
        let sanitized = sanitize_svg_for_preview(commented).expect("sanitized");
        assert!(!sanitized.xml.contains("/*"));
        assert!(!sanitized.xml.contains("*/"));
        assert!(sanitized.xml.contains("#22c55e"));
        assert!(sanitized.xml.contains("stroke: #000"));
    }

    #[test]
    fn prevents_duplicate_id_resolution_differentials() {
        let renderer = SvgRenderer::new(Arc::new(()));

        // Decoy empty <g id="..."/> after each cyclic <g> must not mask the first-wins <use> cycle.
        let decoy_after_cycle = r##"<svg viewBox="0 0 10 10">
            <g id="a"><use href="#b"/></g><g id="a"/>
            <g id="b"><use href="#c"/></g><g id="b"/>
            <g id="c"><use href="#a"/></g><g id="c"/>
            <use href="#a"/>
        </svg>"##;
        assert_eq!(
            sanitize_svg_for_preview(decoy_after_cycle),
            Err(SvgFallbackReason::UnsafeStructure)
        );

        // Decoy <g id="Lk"/> after each doubling DAG node must not mask exponential <use> expansion.
        let mut decoy_dag = String::from(r#"<svg viewBox="0 0 10 10"><defs><g id="L0">"#);
        for _ in 0..200 {
            decoy_dag.push_str("<rect/>");
        }
        decoy_dag.push_str(r#"</g><g id="L0"/>"#);
        for level in 1..=8 {
            let prev = level - 1;
            decoy_dag.push_str(&format!(
                r##"<g id="L{level}"><use href="#L{prev}"/><use href="#L{prev}"/></g><g id="L{level}"/>"##
            ));
        }
        decoy_dag.push_str(r##"</defs><use href="#L8"/></svg>"##);
        assert_eq!(
            sanitize_svg_for_preview(&decoy_dag),
            Err(SvgFallbackReason::UnsafeStructure)
        );

        // Decoy before cyclic <pattern> (exploiting usvg's last-wins doc.links): duplicate `id`
        // is stripped from the second <pattern> so every emitted `id` is unique and safe.
        let decoy_before_pattern = r##"<svg width="16" height="16" viewBox="0 0 16 16">
            <defs>
                <pattern id="p" width="4" height="4"/>
                <pattern id="p" width="4" height="4"><rect width="4" height="4" fill="url(#p)"/></pattern>
            </defs>
            <rect width="16" height="16" fill="url(#p)"/>
        </svg>"##;
        let sanitized = sanitize_svg_for_preview(decoy_before_pattern).expect("sanitized");
        assert_eq!(
            sanitized.xml.matches(r#"id="p""#).count(),
            1,
            "duplicate id must be stripped: {}",
            sanitized.xml
        );
        assert!(matches!(
            rasterize_svg_preview(decoy_before_pattern, &renderer),
            SvgPreviewState::Ready(_)
        ));
    }

    #[test]
    fn blocks_simplecss_quoted_brace_desync_and_ie7_star_property_prefix() {
        // Quoted `}` after an invalid declaration must cause `<style>` to be dropped cleanly.
        let quoted_brace = r##"<svg viewBox="0 0 10 10">
            <defs><pattern id="p" width="4" height="4"><rect width="4" height="4"/></pattern></defs>
            <style>#decoy { :; a: "} rect { fill: url(#p); } .z { b: " }</style>
            <rect width="10" height="10"/>
        </svg>"##;
        let sanitized = sanitize_svg_for_preview(quoted_brace).expect("sanitized");
        assert!(!sanitized.xml.contains("<style"));
        assert!(!sanitized.xml.contains("url(#p)"));

        // IE7 `*fill` prefix in inline `style` doubling DAG must propagate to children and reject.
        let mut star_inline_dag = String::from(
            r#"<svg viewBox="0 0 20 20"><defs><pattern id="p0" width="2" height="2"><rect width="1" height="1"/></pattern>"#,
        );
        for level in 1..=16 {
            let prev = level - 1;
            star_inline_dag.push_str(&format!(
                r##"<pattern id="p{level}" width="2" height="2"><g style="*fill: url(#p{prev})"><rect width="1" height="1"/><rect width="1" height="1"/></g></pattern>"##
            ));
        }
        star_inline_dag
            .push_str(r##"</defs><rect width="20" height="20" fill="url(#p16)"/></svg>"##);
        assert_eq!(
            sanitize_svg_for_preview(&star_inline_dag),
            Err(SvgFallbackReason::UnsafeStructure)
        );

        // IE7 `*fill` prefix in `<style>` doubling DAG must propagate to children and reject.
        let mut star_css_dag = String::from(
            r#"<svg viewBox="0 0 20 20"><defs><pattern id="q0" width="2" height="2"><rect width="1" height="1"/></pattern>"#,
        );
        let mut css = String::new();
        for level in 1..=16 {
            let prev = level - 1;
            star_css_dag.push_str(&format!(
                r#"<pattern id="q{level}" width="2" height="2"><g class="lk{level}"><rect width="1" height="1"/><rect width="1" height="1"/></g></pattern>"#
            ));
            css.push_str(&format!(".lk{level} {{ *fill: url(#q{prev}); }} "));
        }
        star_css_dag.push_str(&format!(
            r##"</defs><style>{css}</style><rect width="20" height="20" fill="url(#q16)"/></svg>"##
        ));
        assert_eq!(
            sanitize_svg_for_preview(&star_css_dag),
            Err(SvgFallbackReason::UnsafeStructure)
        );

        // IE7 `*filter:` must still be stripped.
        let star_filter = r#"<svg viewBox="0 0 10 10"><rect width="10" height="10" style="*filter: blur(1e20)"/></svg>"#;
        let sanitized = sanitize_svg_for_preview(star_filter).expect("sanitized");
        assert!(!sanitized.xml.contains("filter"));
        assert!(!sanitized.xml.contains("style="));
    }

    #[test]
    fn enforces_cascade_precedence_important_empty_decl_and_direct_inherit() {
        let bypass_payloads = [
            // XML `fill="#000"` after inline `style="fill: url(#p)"` must not wipe style paint.
            r##"<svg viewBox="0 0 10 10"><defs><pattern id="p" width="4" height="4"><g style="fill: url(#p)" fill="#000"><rect width="4" height="4"/></g></pattern></defs><rect width="10" height="10" fill="url(#p)"/></svg>"##,
            // `!important` paint followed by non-important override in inline `style`.
            r##"<svg viewBox="0 0 10 10"><defs><pattern id="p" width="4" height="4"><g style="fill: url(#p) !important; fill: #000"><rect width="4" height="4"/></g></pattern></defs><rect width="10" height="10" fill="url(#p)"/></svg>"##,
            // Empty declaration (`fill: ;`) after `fill: url(#p)` must not wipe paint.
            r##"<svg viewBox="0 0 10 10"><defs><pattern id="p" width="4" height="4"><g style="fill: url(#p); fill: ;"><rect width="4" height="4"/></g></pattern></defs><rect width="10" height="10" fill="url(#p)"/></svg>"##,
            // Invalid earlier declaration in inline `style` causes simplecss to stop before `fill: #000`.
            r##"<svg viewBox="0 0 10 10" fill="url(#p)"><defs><pattern id="p" width="4" height="4"><rect width="4" height="4" style="a: ???; fill: #000"/></pattern></defs><rect width="10" height="10"/></svg>"##,
            // `fill: inherit !important` must preserve inherited paint server.
            r##"<svg viewBox="0 0 10 10" fill="url(#p)"><defs><pattern id="p" width="4" height="4"><rect width="4" height="4" style="fill: inherit !important"/></pattern></defs><rect width="10" height="10"/></svg>"##,
            // `<style>` `!important` overrides non-important inline `style="fill: #000"`.
            r##"<svg viewBox="0 0 10 10"><defs><pattern id="p" width="4" height="4"><g style="fill: #000"><rect width="4" height="4"/></g></pattern></defs><style>g { fill: url(#p) !important; }</style><rect width="10" height="10"/></svg>"##,
            // `<style>` `fill: inherit` overrides XML `fill="#000"`.
            r##"<svg viewBox="0 0 10 10" fill="url(#p)"><defs><pattern id="p" width="4" height="4"><rect class="c" width="4" height="4" fill="#000"/></pattern></defs><style>.c { fill: inherit; }</style><rect width="10" height="10"/></svg>"##,
            // Direct-parent `mask="inherit"` cycle propagated through `<defs>`.
            r##"<svg viewBox="0 0 10 10" mask="url(#m)"><defs mask="inherit"><mask id="m" mask="inherit"><rect width="10" height="10"/></mask></defs></svg>"##,
            // Direct-parent `clip-path="inherit"` cycle via inline `style` and `<style>`.
            r##"<svg viewBox="0 0 10 10" clip-path="url(#c)"><defs style="clip-path: inherit !important"><clipPath id="c" class="ci"><rect width="10" height="10"/></clipPath></defs><style>.ci { clip-path: inherit; }</style></svg>"##,
        ];
        for payload in bypass_payloads {
            assert_eq!(
                sanitize_svg_for_preview(payload),
                Err(SvgFallbackReason::UnsafeStructure),
                "expected rejection for cascade/inherit bypass: {payload}"
            );
        }

        // Exponential 3^16 `mask="inherit"` DAG must be rejected.
        let mut mask_inherit_dag = String::from(
            r#"<svg viewBox="0 0 20 20"><defs><mask id="m0"><rect width="2" height="2"/></mask>"#,
        );
        for level in 1..=16 {
            let prev = level - 1;
            mask_inherit_dag.push_str(&format!(
                r##"<mask id="m{level}"><g mask="url(#m{prev})"><rect width="2" height="2" mask="inherit"/><rect width="2" height="2" mask="inherit"/></g></mask>"##
            ));
        }
        mask_inherit_dag
            .push_str(r##"</defs><rect width="20" height="20" mask="url(#m16)"/></svg>"##);
        assert_eq!(
            sanitize_svg_for_preview(&mask_inherit_dag),
            Err(SvgFallbackReason::UnsafeStructure)
        );
    }

    #[test]
    fn bounds_css_selector_declaration_explosion_and_non_rendering_work() {
        // Massive repeated selector × declaration Cartesian bomb must fail closed immediately.
        let mut oom_bomb = String::from(
            r#"<svg viewBox="0 0 10 10"><defs><pattern id="x" width="2" height="2"><rect width="1" height="1"/></pattern></defs><style>"#,
        );
        for i in 0..12_000 {
            if i > 0 {
                oom_bomb.push(',');
            }
            oom_bomb.push_str(".a");
        }
        oom_bomb.push('{');
        for _ in 0..4_000 {
            oom_bomb.push_str("fill:url(#x);");
        }
        oom_bomb.push_str(r#"}</style><rect class="a" width="10" height="10"/></svg>"#);
        assert_eq!(
            sanitize_svg_for_preview(&oom_bomb),
            Err(SvgFallbackReason::UnsafeStructure)
        );

        // Distinct selector × distinct declaration cross-product exceeding MAX_CSS_RULE_ENTRIES.
        let mut distinct_bomb = String::from(r#"<svg viewBox="0 0 10 10"><style>"#);
        for i in 0..100 {
            if i > 0 {
                distinct_bomb.push(',');
            }
            distinct_bomb.push_str(&format!(".c{i}"));
        }
        distinct_bomb.push('{');
        for j in 0..60 {
            distinct_bomb.push_str(&format!("fill:url(#p{j});"));
        }
        distinct_bomb.push_str(r#"}</style><rect width="10" height="10"/></svg>"#);
        assert_eq!(
            sanitize_svg_for_preview(&distinct_bomb),
            Err(SvgFallbackReason::UnsafeStructure)
        );

        // Thousands of `<stop/>` nodes paired with wildcard CSS rules must stay bounded.
        let mut stop_fanout =
            String::from(r#"<svg viewBox="0 0 10 10"><defs><linearGradient id="g0">"#);
        for _ in 0..2_000 {
            stop_fanout.push_str(r##"<stop offset="0%" stop-color="#000"/>"##);
        }
        stop_fanout.push_str(r#"</linearGradient></defs><style>"#);
        for i in 0..100 {
            stop_fanout.push_str(&format!("* {{ fill: url(#g0); stroke: url(#m{i}); }}"));
        }
        stop_fanout.push_str(r#"</style><rect width="10" height="10"/></svg>"#);
        assert!(sanitize_svg_for_preview(&stop_fanout).is_ok());

        // Excessive inherited targets per property on rendering elements is rejected cleanly.
        let mut wide_inherit = String::from(r#"<svg viewBox="0 0 10 10"><defs>"#);
        for i in 0..40 {
            wide_inherit.push_str(&format!(
                r##"<linearGradient id="lg{i}"><stop offset="0%" stop-color="#000"/></linearGradient>"##
            ));
        }
        wide_inherit.push_str("</defs><style>");
        for i in 0..40 {
            wide_inherit.push_str(&format!("rect {{ fill: url(#lg{i}); }}"));
        }
        wide_inherit.push_str(r#"</style><rect width="10" height="10"/></svg>"#);
        assert_eq!(
            sanitize_svg_for_preview(&wide_inherit),
            Err(SvgFallbackReason::UnsafeStructure)
        );
    }

    #[test]
    fn rejects_marker_shorthand_and_multi_vertex_marker_mid_amplification() {
        // 1. `marker` shorthand 3^20 amplification bomb.
        let mut shorthand_dag = String::from(
            r#"<svg viewBox="0 0 20 20"><defs><marker id="k0"><path d="M0 0 L1 1"/></marker>"#,
        );
        for level in 1..=20 {
            let prev = level - 1;
            shorthand_dag.push_str(&format!(
                r##"<marker id="k{level}"><path d="M0 0 L1 1 L2 2" style="marker: url(#k{prev})"/></marker>"##
            ));
        }
        shorthand_dag
            .push_str(r##"</defs><path d="M0 0 L5 5 L10 10" style="marker: url(#k20)"/></svg>"##);
        assert_eq!(
            sanitize_svg_for_preview(&shorthand_dag),
            Err(SvgFallbackReason::UnsafeStructure)
        );

        // 2. `marker-mid` 2^26 multi-vertex amplification bomb.
        let mut mid_dag = String::from(
            r#"<svg viewBox="0 0 20 20"><defs><marker id="k0"><path d="M0 0 L1 1"/></marker>"#,
        );
        for level in 1..=25 {
            let prev = level - 1;
            mid_dag.push_str(&format!(
                r##"<marker id="k{level}"><path d="M0 0 L1 1 L2 2 L3 3" marker-mid="url(#k{prev})"/></marker>"##
            ));
        }
        mid_dag
            .push_str(r##"</defs><path d="M0 0 L1 1 L2 2 L3 3" marker-mid="url(#k25)"/></svg>"##);
        assert_eq!(
            sanitize_svg_for_preview(&mid_dag),
            Err(SvgFallbackReason::UnsafeStructure)
        );

        // 3. Single-level flat `marker-mid` vertex amplification bomb (no nested markers).
        let mut flat_mid = String::from(r#"<svg viewBox="0 0 20 20"><defs><marker id="k0">"#);
        for _ in 0..400 {
            flat_mid.push_str(r#"<rect width="1" height="1"/>"#);
        }
        flat_mid.push_str(r#"</marker></defs><polyline points=""#);
        for v in 0..40 {
            if v > 0 {
                flat_mid.push(' ');
            }
            flat_mid.push_str(&format!("{v},{v}"));
        }
        flat_mid.push_str(r##"" marker-mid="url(#k0)"/></svg>"##);
        assert_eq!(
            sanitize_svg_for_preview(&flat_mid),
            Err(SvgFallbackReason::UnsafeStructure)
        );

        // 4. `<use>` inheriting `marker-mid` onto a multi-vertex `<polyline>` must also be bounded.
        let mut use_mid = String::from(r#"<svg viewBox="0 0 20 20"><defs><marker id="k0">"#);
        for _ in 0..400 {
            use_mid.push_str(r#"<rect width="1" height="1"/>"#);
        }
        use_mid.push_str(r#"</marker><polyline id="poly" points=""#);
        for v in 0..40 {
            if v > 0 {
                use_mid.push(' ');
            }
            use_mid.push_str(&format!("{v},{v}"));
        }
        use_mid.push_str(r##""/></defs><g marker-mid="url(#k0)"><use href="#poly"/></g></svg>"##);
        assert_eq!(
            sanitize_svg_for_preview(&use_mid),
            Err(SvgFallbackReason::UnsafeStructure)
        );

        // 5. Benign 1-level marker on a multi-vertex path remains allowed.
        let benign = r##"<svg viewBox="0 0 20 20"><defs><marker id="dot"><circle r="1"/></marker></defs><path d="M0 0 L5 5 L10 0 L15 5" marker-mid="url(#dot)" marker-end="url(#dot)"/></svg>"##;
        assert!(sanitize_svg_for_preview(benign).is_ok());
    }

    #[test]
    fn drops_non_css_style_elements_and_serializes_style_text_only() {
        let dirty = r##"<svg viewBox="0 0 20 20">
            <style type="text/javascript">.unused { fill: red; }</style>
            <style type="text/css">.ok { fill: #22c55e; }<rect id="sneaky" width="5" height="5"/></style>
            <rect class="ok" width="20" height="20"/>
        </svg>"##;
        let sanitized = sanitize_svg_for_preview(dirty).expect("sanitized");
        assert!(!sanitized.xml.contains("text/javascript"));
        assert!(!sanitized.xml.contains(".unused"));
        assert!(!sanitized.xml.contains("sneaky"));
        assert!(sanitized.xml.contains(".ok { fill: #22c55e; }"));
    }

    #[test]
    fn prevents_foreign_namespace_attribute_shadowing() {
        // 1a. `x:class` decoy must not hide real unprefixed `class` in CSS cycle or DAG checks.
        let ns_class_cycle = r##"<svg xmlns:x="urn:x" viewBox="0 0 10 10">
            <defs>
                <pattern id="p" width="4" height="4">
                    <rect x:class="decoy" class="boom" width="4" height="4"/>
                </pattern>
            </defs>
            <style>.boom { fill: url(#p); }</style>
            <rect width="10" height="10" fill="url(#p)"/>
        </svg>"##;
        assert_eq!(
            sanitize_svg_for_preview(ns_class_cycle),
            Err(SvgFallbackReason::UnsafeStructure)
        );

        let mut ns_class_dag = String::from(
            r#"<svg xmlns:x="urn:x" viewBox="0 0 20 20"><defs><pattern id="s0" width="2" height="2"><rect width="1" height="1"/></pattern>"#,
        );
        let mut css = String::new();
        for level in 1..=16 {
            let prev = level - 1;
            ns_class_dag.push_str(&format!(
                r#"<pattern id="s{level}" width="2" height="2"><rect x:class="decoy" class="l{level}" width="2" height="2"/></pattern>"#
            ));
            css.push_str(&format!(
                ".l{level} {{ fill: url(#s{prev}); stroke: url(#s{prev}); }} "
            ));
        }
        ns_class_dag.push_str(&format!(
            r##"</defs><style>{css}</style><rect x:class="decoy" class="l16" width="20" height="20"/></svg>"##
        ));
        assert_eq!(
            sanitize_svg_for_preview(&ns_class_dag),
            Err(SvgFallbackReason::UnsafeStructure)
        );

        // 1b. `x:points` and `x:d` decoys must not hide real vertex counts for `marker-mid`.
        let mut marker_def = String::from(r#"<defs><marker id="k0">"#);
        for _ in 0..400 {
            marker_def.push_str(r#"<rect width="1" height="1"/>"#);
        }
        marker_def.push_str("</marker></defs>");

        let mut poly_pts = String::new();
        let mut path_d = String::from("M0 0");
        for v in 0..50 {
            if v > 0 {
                poly_pts.push(' ');
                path_d.push_str(&format!(" L{v} {v}"));
            }
            poly_pts.push_str(&format!("{v},{v}"));
        }
        let ns_points = format!(
            r##"<svg xmlns:x="urn:x" viewBox="0 0 20 20">{marker_def}<polyline x:points="" points="{poly_pts}" marker-mid="url(#k0)"/></svg>"##
        );
        assert_eq!(
            sanitize_svg_for_preview(&ns_points),
            Err(SvgFallbackReason::UnsafeStructure)
        );
        let ns_path_d = format!(
            r##"<svg xmlns:x="urn:x" viewBox="0 0 20 20">{marker_def}<path x:d="" d="{path_d}" marker-mid="url(#k0)"/></svg>"##
        );
        assert_eq!(
            sanitize_svg_for_preview(&ns_path_d),
            Err(SvgFallbackReason::UnsafeStructure)
        );

        // 1c. `x:width`/`x:height`/`x:viewBox` decoys must not bypass `MAX_SVG_DIMENSION`.
        let ns_dims = r#"<svg xmlns:x="urn:x" x:width="10" x:height="10" x:viewBox="0 0 10 10" width="999999" height="999999" viewBox="0 0 999999 999999"><rect width="10" height="10"/></svg>"#;
        assert_eq!(
            sanitize_svg_for_preview(ns_dims),
            Err(SvgFallbackReason::OversizedDimensions)
        );

        // 1d. `x:type="text/css"` decoy must not activate `<style type="text/javascript">`.
        let ns_style_type = r##"<svg xmlns:x="urn:x" viewBox="0 0 20 20">
            <style x:type="text/css" type="text/javascript">.bad { fill: #f00; }</style>
            <rect class="bad" width="20" height="20"/>
        </svg>"##;
        let sanitized = sanitize_svg_for_preview(ns_style_type).expect("sanitized");
        assert!(!sanitized.xml.contains("<style"));
        assert!(!sanitized.xml.contains(".bad"));

        // 1e. `x:id` decoy must not hide real `id` in cycle detection.
        let ns_id_cycle = r##"<svg xmlns:x="urn:x" viewBox="0 0 10 10">
            <defs><pattern x:id="decoy" id="p" width="4" height="4"><rect width="4" height="4" fill="url(#p)"/></pattern></defs>
            <rect width="10" height="10" fill="url(#p)"/>
        </svg>"##;
        assert_eq!(
            sanitize_svg_for_preview(ns_id_cycle),
            Err(SvgFallbackReason::UnsafeStructure)
        );

        // 1f. `x:r` decoy must not hide huge radius `r="1e18"` in arc subdivision checks.
        let ns_radius = format!(
            r##"<svg xmlns:x="urn:x" viewBox="0 0 20 20">{marker_def}<circle x:r="1" r="1e18" marker-mid="url(#k0)"/></svg>"##
        );
        assert_eq!(
            sanitize_svg_for_preview(&ns_radius),
            Err(SvgFallbackReason::UnsafeStructure)
        );
    }

    #[test]
    fn closes_simplecss_declaration_and_selector_parser_differentials() {
        // 2a. Declarations without `;` after `!`, `!important`, `!important<prop>`, or before `*prop`.
        let no_semi_cycles = [
            r##"<svg viewBox="0 0 10 10" mask="url(#m)"><defs style="a: 1 ! mask: inherit"><mask id="m" style="a: 1 ! mask: inherit"><rect width="10" height="10"/></mask></defs></svg>"##,
            r##"<svg viewBox="0 0 10 10" mask="url(#m)"><defs style="a: 1 !important mask: inherit"><mask id="m" style="a: 1 !important mask: inherit"><rect width="10" height="10"/></mask></defs></svg>"##,
            r##"<svg viewBox="0 0 10 10" mask="url(#m)"><defs style="a: 1 !importantmask: inherit"><mask id="m" style="a: 1 !importantmask: inherit"><rect width="10" height="10"/></mask></defs></svg>"##,
            r##"<svg viewBox="0 0 10 10" mask="url(#m)"><defs style="a: 1 *mask: inherit"><mask id="m" style="a: 1 *mask: inherit"><rect width="10" height="10"/></mask></defs></svg>"##,
            r##"<svg viewBox="0 0 10 10" clip-path="url(#c)"><defs style="a: 1 ! clip-path: inherit"><clipPath id="c" style="a: 1 *clip-path: inherit"><rect width="10" height="10"/></clipPath></defs></svg>"##,
            // `<style>` rule smuggling `fill: inherit !important` after `!`.
            r##"<svg viewBox="0 0 10 10" fill="url(#p)"><defs><pattern id="p" width="4" height="4"><rect class="c" width="4" height="4" style="fill: #000"/></pattern></defs><style>.c { a: 1 ! fill: inherit !important }</style><rect width="10" height="10"/></svg>"##,
            // `<style>` rule smuggling `*fill: inherit !important`.
            r##"<svg viewBox="0 0 10 10" fill="url(#p)"><defs><pattern id="p" width="4" height="4"><rect class="c" width="4" height="4" style="fill: #000"/></pattern></defs><style>.c { a: 1 *fill: inherit !important }</style><rect width="10" height="10"/></svg>"##,
        ];
        for payload in no_semi_cycles {
            assert_eq!(
                sanitize_svg_for_preview(payload),
                Err(SvgFallbackReason::UnsafeStructure),
                "expected no-semicolon smuggling rejection for: {payload}"
            );
        }

        // 2a (DAG): `3^16` mask inherit DAG smuggled after `!` and `*`.
        let mut smuggled_mask_dag = String::from(
            r#"<svg viewBox="0 0 20 20"><defs><mask id="m0"><rect width="2" height="2"/></mask>"#,
        );
        for level in 1..=16 {
            let prev = level - 1;
            smuggled_mask_dag.push_str(&format!(
                r##"<mask id="m{level}"><g mask="url(#m{prev})"><rect width="2" height="2" style="a: 1 ! mask: inherit"/><rect width="2" height="2" style="a: 1 *mask: inherit"/></g></mask>"##
            ));
        }
        smuggled_mask_dag
            .push_str(r##"</defs><rect width="20" height="20" mask="url(#m16)"/></svg>"##);
        assert_eq!(
            sanitize_svg_for_preview(&smuggled_mask_dag),
            Err(SvgFallbackReason::UnsafeStructure)
        );

        // 2a (DAG): inherited paint DAG smuggled after `!` and `*`.
        let mut smuggled_pat_dag = String::from(
            r#"<svg viewBox="0 0 20 20"><defs><pattern id="p0" width="2" height="2"><rect width="1" height="1"/></pattern>"#,
        );
        for level in 1..=16 {
            let prev = level - 1;
            smuggled_pat_dag.push_str(&format!(
                r##"<pattern id="p{level}" width="2" height="2"><g style="a: 1 ! fill: url(#p{prev})"><rect width="1" height="1"/><rect width="1" height="1"/></g></pattern>"##
            ));
        }
        smuggled_pat_dag
            .push_str(r##"</defs><rect width="20" height="20" fill="url(#p16)"/></svg>"##);
        assert_eq!(
            sanitize_svg_for_preview(&smuggled_pat_dag),
            Err(SvgFallbackReason::UnsafeStructure)
        );

        // 2a (`marker-mid`): vertex amplification smuggled after `!` / `*` in inline style & `<style>`.
        let mut marker_def = String::from(r#"<defs><marker id="k0">"#);
        for _ in 0..400 {
            marker_def.push_str(r#"<rect width="1" height="1"/>"#);
        }
        marker_def.push_str("</marker></defs>");
        let mut pts = String::new();
        for v in 0..40 {
            if v > 0 {
                pts.push(' ');
            }
            pts.push_str(&format!("{v},{v}"));
        }
        for smuggled_mid in [
            format!(
                r##"<svg viewBox="0 0 20 20">{marker_def}<polyline points="{pts}" style="a: 1 ! marker-mid: url(#k0)"/></svg>"##
            ),
            format!(
                r##"<svg viewBox="0 0 20 20">{marker_def}<polyline points="{pts}" style="a: 1 *marker-mid: url(#k0)"/></svg>"##
            ),
            format!(
                r##"<svg viewBox="0 0 20 20">{marker_def}<style>polyline {{ a: 1 ! marker-mid: url(#k0) }}</style><polyline points="{pts}"/></svg>"##
            ),
        ] {
            assert_eq!(
                sanitize_svg_for_preview(&smuggled_mid),
                Err(SvgFallbackReason::UnsafeStructure)
            );
        }

        // 2b. Leading `;` in inline `style` aborts `simplecss::DeclarationTokenizer` and must not clear.
        let leading_semi_cycle = r##"<svg viewBox="0 0 10 10" fill="url(#p)"><defs><pattern id="p" width="4" height="4"><rect width="4" height="4" style="; fill: #000"/></pattern></defs><rect width="10" height="10"/></svg>"##;
        assert_eq!(
            sanitize_svg_for_preview(leading_semi_cycle),
            Err(SvgFallbackReason::UnsafeStructure)
        );

        let mut leading_semi_dag = String::from(
            r#"<svg viewBox="0 0 20 20"><defs><pattern id="p0" width="2" height="2"><rect width="1" height="1"/></pattern>"#,
        );
        for level in 1..=20 {
            let prev = level - 1;
            leading_semi_dag.push_str(&format!(
                r##"<pattern id="p{level}" width="2" height="2"><g fill="url(#p{prev})" style="; fill: #000"><rect width="1" height="1"/><rect width="1" height="1"/></g></pattern>"##
            ));
        }
        leading_semi_dag
            .push_str(r##"</defs><rect width="20" height="20" fill="url(#p20)"/></svg>"##);
        assert_eq!(
            sanitize_svg_for_preview(&leading_semi_dag),
            Err(SvgFallbackReason::UnsafeStructure)
        );

        // 2c. Non-ASCII Unicode whitespace (`&#xa0;`, `&#x2000;`) and invalid `/` tokens must not falsely clear.
        let unicode_ws_bypasses = [
            r##"<svg viewBox="0 0 10 10" fill="url(#p)"><defs><pattern id="p" width="4" height="4"><rect width="4" height="4" style="&#xa0;fill: #000"/></pattern></defs><rect width="10" height="10"/></svg>"##,
            r##"<svg viewBox="0 0 10 10" fill="url(#p)"><defs><pattern id="p" width="4" height="4"><rect width="4" height="4" style="fill&#xa0;: #000"/></pattern></defs><rect width="10" height="10"/></svg>"##,
            r##"<svg viewBox="0 0 10 10" fill="url(#p)"><defs><pattern id="p" width="4" height="4"><rect width="4" height="4" style="&#x2000;fill: #000"/></pattern></defs><rect width="10" height="10"/></svg>"##,
            r##"<svg viewBox="0 0 10 10" fill="url(#p)"><defs><pattern id="p" width="4" height="4"><rect width="4" height="4" style="a: 1&#xa0;; fill: #000"/></pattern></defs><rect width="10" height="10"/></svg>"##,
            r##"<svg viewBox="0 0 10 10" fill="url(#p)"><defs><pattern id="p" width="4" height="4"><rect width="4" height="4" style="a: 1/2; fill: #000"/></pattern></defs><rect width="10" height="10"/></svg>"##,
            // Non-ASCII `\u{2000}` before `inherit` IS trimmed by `simplecss` value `.trim()`.
            r##"<svg viewBox="0 0 10 10" mask="url(#m)"><defs style="mask: &#x2000;inherit"><mask id="m" style="mask: &#x2000;inherit"><rect width="10" height="10"/></mask></defs></svg>"##,
            // Non-ASCII `\u{2000}` inside a CSS class selector must still match the class in `<style>`.
            r##"<svg viewBox="0 0 10 10"><defs><pattern id="p" width="4" height="4"><rect class="a&#x2000;b" width="4" height="4"/></pattern></defs><style>.a&#x2000;b { fill: url(#p); }</style><rect width="10" height="10"/></svg>"##,
            // Uppercase `FILL: url(#harmless)` / `FILL: inherit` ignored by `usvg` must not wipe inherited/XML paint.
            r##"<svg viewBox="0 0 10 10" fill="url(#p)"><defs><pattern id="h" width="2" height="2"><rect width="1" height="1" fill="#000"/></pattern><pattern id="p" width="4" height="4"><rect width="4" height="4" style="FILL: url(#h)"/></pattern></defs><rect width="10" height="10"/></svg>"##,
            r##"<svg viewBox="0 0 10 10"><defs><pattern id="p" width="4" height="4"><g fill="url(#p)" style="FILL: inherit"><rect width="4" height="4"/></g></pattern></defs><rect width="10" height="10"/></svg>"##,
            // `resolve_inherit` copies `!important` from an ancestor onto XML `fill="inherit"`.
            r##"<svg viewBox="0 0 10 10"><defs><pattern id="p" width="4" height="4"><g style="fill: url(#p) !important"><rect width="4" height="4" fill="inherit" style="fill: #000"/></g></pattern></defs><rect width="10" height="10"/></svg>"##,
        ];
        for payload in unicode_ws_bypasses {
            assert_eq!(
                sanitize_svg_for_preview(payload),
                Err(SvgFallbackReason::UnsafeStructure),
                "expected rejection for simplecss/usvg differential: {payload}"
            );
        }

        // 2d. `<style>` selector truncation via bare `/` or stray top-level `;` must drop `<style>`.
        for broken_style in [
            r##"<svg viewBox="0 0 10 10"><defs><pattern id="p" width="4" height="4"><rect width="4" height="4"/></pattern></defs><style>rect/ .decoy { fill: url(#p); }</style><rect width="10" height="10"/></svg>"##,
            r##"<svg viewBox="0 0 10 10"><defs><pattern id="p" width="4" height="4"><rect width="4" height="4"/></pattern></defs><style>rect; .decoy { fill: url(#p); }</style><rect width="10" height="10"/></svg>"##,
        ] {
            let sanitized = sanitize_svg_for_preview(broken_style).expect("sanitized");
            assert!(
                !sanitized.xml.contains("<style"),
                "broken selector <style> must be dropped: {}",
                sanitized.xml
            );
        }

        // Canonical serialization normalizes benign styles and strips leading-semicolon styles.
        let benign = r##"<svg viewBox="0 0 20 20">
            <rect width="10" height="10" style="a: 1 ! fill: #123456"/>
            <rect width="10" height="10" style="; fill: #000"/>
        </svg>"##;
        let sanitized = sanitize_svg_for_preview(benign).expect("sanitized");
        assert!(sanitized.xml.contains(r#"style="a: 1; fill: #123456""#));
        assert!(!sanitized.xml.contains("; fill: #000"));
    }

    #[test]
    fn ignores_xml_marker_presentation_attribute_for_inheritance_clearing() {
        // 3a. Nested `<marker>` depth & `2^26` `marker-mid` bypass using `<defs>` + XML `marker="none"`.
        let mut defs_marker_bomb = String::from(
            r#"<svg viewBox="0 0 20 20"><defs><marker id="k0"><path d="M0 0 L1 1"/></marker></defs>"#,
        );
        for level in 1..=25 {
            let prev = level - 1;
            defs_marker_bomb.push_str(&format!(
                r##"<defs marker-mid="url(#k{prev})"><marker id="k{level}"><path d="M0 0 L1 1 L2 2 L3 3" marker="none"/></marker></defs>"##
            ));
        }
        defs_marker_bomb.push_str(
            r##"<g marker-mid="url(#k25)"><path d="M0 0 L1 1 L2 2 L3 3" marker="none"/></g></svg>"##,
        );
        assert_eq!(
            sanitize_svg_for_preview(&defs_marker_bomb),
            Err(SvgFallbackReason::UnsafeStructure)
        );

        // 3b. Same bypass using XML `marker="url(#harmless)"` must also fail to suppress inheritance.
        let mut defs_marker_url_bomb = String::from(
            r#"<svg viewBox="0 0 20 20"><defs><marker id="harmless"/><marker id="k0"><path d="M0 0 L1 1"/></marker></defs>"#,
        );
        for level in 1..=10 {
            let prev = level - 1;
            defs_marker_url_bomb.push_str(&format!(
                r##"<defs marker-mid="url(#k{prev})"><marker id="k{level}"><path d="M0 0 L1 1 L2 2 L3 3" marker="url(#harmless)"/></marker></defs>"##
            ));
        }
        defs_marker_url_bomb.push_str(
            r##"<g marker-mid="url(#k10)"><path d="M0 0 L1 1 L2 2 L3 3" marker="url(#harmless)"/></g></svg>"##,
        );
        assert_eq!(
            sanitize_svg_for_preview(&defs_marker_url_bomb),
            Err(SvgFallbackReason::UnsafeStructure)
        );

        // 3c. Single-level flat `marker-mid` vertex bypass using XML `marker="none"`.
        let mut flat_xml_marker_none =
            String::from(r#"<svg viewBox="0 0 20 20"><defs><marker id="k0">"#);
        for _ in 0..400 {
            flat_xml_marker_none.push_str(r#"<rect width="1" height="1"/>"#);
        }
        flat_xml_marker_none
            .push_str(r##"</marker></defs><g marker-mid="url(#k0)"><polyline points=""##);
        for v in 0..50 {
            if v > 0 {
                flat_xml_marker_none.push(' ');
            }
            flat_xml_marker_none.push_str(&format!("{v},{v}"));
        }
        flat_xml_marker_none.push_str(r#"" marker="none"/></g></svg>"#);
        assert_eq!(
            sanitize_svg_for_preview(&flat_xml_marker_none),
            Err(SvgFallbackReason::UnsafeStructure)
        );

        // 3d. Benign SVG drops ignored XML `marker="none"` while keeping CSS `marker` shorthand.
        let benign = r##"<svg viewBox="0 0 20 20">
            <defs><marker id="dot"><circle r="1"/></marker></defs>
            <path d="M0 0 L10 10" marker="none" style="marker: url(#dot)"/>
        </svg>"##;
        let sanitized = sanitize_svg_for_preview(benign).expect("sanitized");
        assert!(!sanitized.xml.contains(r#"marker="none""#));
        assert!(sanitized.xml.contains(r#"style="marker: url(#dot)""#));
    }

    #[test]
    fn bounds_use_multiplicative_amplification_and_context_paint_bombs() {
        let renderer = SvgRenderer::new(Arc::new(()));

        // 4a. `<use>` inheriting `fill` into multi-shape target (`2^24` `<pattern>` deep-clone bomb).
        let mut use_pat_bomb = String::from(
            r#"<svg viewBox="0 0 20 20"><defs><g id="two"><rect width="1" height="1"/><rect width="1" height="1"/></g><pattern id="p0" width="2" height="2"><rect width="1" height="1"/></pattern>"#,
        );
        for level in 1..=24 {
            let prev = level - 1;
            use_pat_bomb.push_str(&format!(
                r##"<pattern id="p{level}" width="2" height="2"><use href="#two" fill="url(#p{prev})"/></pattern>"##
            ));
        }
        use_pat_bomb.push_str(r##"</defs><rect width="20" height="20" fill="url(#p24)"/></svg>"##);
        assert_eq!(
            sanitize_svg_for_preview(&use_pat_bomb),
            Err(SvgFallbackReason::UnsafeStructure)
        );

        // 4b-1. 1-level `<use>` inheriting `marker-end` onto 2,000 lines × 2,000 rects = 4,000,000 rects.
        let mut use_marker_1 = String::from(r#"<svg viewBox="0 0 20 20"><defs><marker id="k0">"#);
        for _ in 0..2_000 {
            use_marker_1.push_str(r#"<rect width="1" height="1"/>"#);
        }
        use_marker_1.push_str(r#"</marker><g id="lines">"#);
        for _ in 0..2_000 {
            use_marker_1.push_str(r#"<line x1="0" y1="0" x2="1" y2="1"/>"#);
        }
        use_marker_1.push_str(r##"</g></defs><use href="#lines" marker-end="url(#k0)"/></svg>"##);
        assert_eq!(
            sanitize_svg_for_preview(&use_marker_1),
            Err(SvgFallbackReason::UnsafeStructure)
        );

        // 4b-2. 2-level `<use>` inheriting `marker-start` & `marker-end` (`marker_depth = 2`).
        let mut use_marker_2 = String::from(r#"<svg viewBox="0 0 20 20"><defs><marker id="k0">"#);
        for _ in 0..500 {
            use_marker_2.push_str(r#"<rect width="1" height="1"/>"#);
        }
        use_marker_2.push_str(r#"</marker><g id="lines">"#);
        for _ in 0..500 {
            use_marker_2.push_str(r#"<line x1="0" y1="0" x2="1" y2="1"/>"#);
        }
        use_marker_2.push_str(
            r##"</g><marker id="k1"><use href="#lines" marker-start="url(#k0)" marker-end="url(#k0)"/></marker></defs><use href="#lines" marker-start="url(#k1)" marker-end="url(#k1)"/></svg>"##,
        );
        assert_eq!(
            sanitize_svg_for_preview(&use_marker_2),
            Err(SvgFallbackReason::UnsafeStructure)
        );

        // 4c-1. `<use>` propagating `mask="inherit"` into target subtree (`4^16` bomb, including forward ref).
        let mut use_mask_bomb = String::from(
            r#"<svg viewBox="0 0 20 20"><defs><mask id="m0"><rect width="2" height="2"/></mask>"#,
        );
        for level in 1..=16 {
            let prev = level - 1;
            use_mask_bomb.push_str(&format!(
                r##"<mask id="m{level}"><use href="#wrap" mask="url(#m{prev})"/></mask>"##
            ));
        }
        use_mask_bomb.push_str(
            r##"<g id="wrap" mask="inherit"><rect width="2" height="2" mask="inherit"/><rect width="2" height="2" mask="inherit"/></g></defs><rect width="20" height="20" mask="url(#m16)"/></svg>"##,
        );
        assert_eq!(
            sanitize_svg_for_preview(&use_mask_bomb),
            Err(SvgFallbackReason::UnsafeStructure)
        );

        // 4c-2. `<use>` propagating `clip-path="inherit"` via `<style>` (`4^16` bomb).
        let mut use_clip_bomb = String::from(
            r#"<svg viewBox="0 0 20 20"><defs><clipPath id="c0" clipPathUnits="objectBoundingBox"><rect width="1" height="1"/></clipPath><g id="cwrap" class="ci"><rect width="1" height="1" class="ci"/><rect width="1" height="1" class="ci"/></g>"#,
        );
        for level in 1..=16 {
            let prev = level - 1;
            use_clip_bomb.push_str(&format!(
                r##"<clipPath id="c{level}" clipPathUnits="objectBoundingBox"><use href="#cwrap" clip-path="url(#c{prev})"/></clipPath>"##
            ));
        }
        use_clip_bomb.push_str(
            r##"</defs><style>.ci { clip-path: inherit; }</style><rect width="20" height="20" clip-path="url(#c16)"/></svg>"##,
        );
        assert_eq!(
            sanitize_svg_for_preview(&use_clip_bomb),
            Err(SvgFallbackReason::UnsafeStructure)
        );

        // 4d. `context-fill` inside `<marker>` (`3^24` pattern deep-clone bomb directly and via `<use>`).
        let mut cf_marker_bomb = String::from(
            r#"<svg viewBox="0 0 20 20"><defs><marker id="two_cf"><rect width="1" height="1" fill="context-fill"/><rect width="1" height="1" fill="context-fill"/></marker><pattern id="p0" width="2" height="2"><rect width="1" height="1"/></pattern>"#,
        );
        for level in 1..=20 {
            let prev = level - 1;
            cf_marker_bomb.push_str(&format!(
                r##"<pattern id="p{level}" width="2" height="2"><path d="M0 0 L2 2" fill="url(#p{prev})" marker-end="url(#two_cf)"/></pattern>"##
            ));
        }
        cf_marker_bomb
            .push_str(r##"</defs><rect width="20" height="20" fill="url(#p20)"/></svg>"##);
        assert_eq!(
            sanitize_svg_for_preview(&cf_marker_bomb),
            Err(SvgFallbackReason::UnsafeStructure)
        );

        let mut use_cf_marker_bomb = String::from(
            r##"<svg viewBox="0 0 20 20"><defs><marker id="two_cf"><rect width="1" height="1" fill="context-fill"/><rect width="1" height="1" fill="context-fill"/></marker><g id="one"><path d="M0 0 L2 2" marker-end="url(#two_cf)"/></g><pattern id="p0" width="2" height="2"><rect width="1" height="1"/></pattern>"##,
        );
        for level in 1..=20 {
            let prev = level - 1;
            use_cf_marker_bomb.push_str(&format!(
                r##"<pattern id="p{level}" width="2" height="2"><use href="#one" fill="url(#p{prev})"/></pattern>"##
            ));
        }
        use_cf_marker_bomb
            .push_str(r##"</defs><rect width="20" height="20" fill="url(#p20)"/></svg>"##);
        assert_eq!(
            sanitize_svg_for_preview(&use_cf_marker_bomb),
            Err(SvgFallbackReason::UnsafeStructure)
        );

        // Benign `<use>` with gradient fill, mask, and marker remains allowed and rasterizes cleanly.
        let benign = r##"<svg width="48" height="48" viewBox="0 0 48 48">
            <defs>
                <linearGradient id="g"><stop offset="0%" stop-color="#3b82f6"/><stop offset="100%" stop-color="#1d4ed8"/></linearGradient>
                <mask id="fade"><rect width="48" height="48" fill="#fff"/></mask>
                <marker id="dot"><circle r="1" fill="#000"/></marker>
                <g id="icon"><rect x="4" y="4" width="16" height="16"/><line x1="24" y1="8" x2="40" y2="40" stroke="#000"/></g>
            </defs>
            <use href="#icon" fill="url(#g)" mask="url(#fade)" marker-end="url(#dot)"/>
        </svg>"##;
        assert!(sanitize_svg_for_preview(benign).is_ok());
        assert!(matches!(
            rasterize_svg_preview(benign, &renderer),
            SvgPreviewState::Ready(_)
        ));
    }

    #[test]
    fn bounds_large_radius_arc_subdivision_for_markers_and_paths() {
        let renderer = SvgRenderer::new(Arc::new(()));
        let mut marker_def = String::from(r#"<defs><marker id="k0">"#);
        for _ in 0..10 {
            marker_def.push_str(r#"<rect width="1" height="1"/>"#);
        }
        marker_def.push_str("</marker></defs>");

        // Large-radius circle, ellipse, rounded rect, and path arcs with `marker-mid`
        // (kurbo subdivides `r=1e18` into ~1,496 cubics × 11 marker weight > 10,000).
        let huge_arc_payloads = [
            format!(
                r##"<svg viewBox="0 0 20 20">{marker_def}<circle cx="10" cy="10" r="1e18" marker-mid="url(#k0)"/></svg>"##
            ),
            format!(
                r##"<svg viewBox="0 0 20 20">{marker_def}<ellipse cx="10" cy="10" rx="1e18" ry="10" marker-mid="url(#k0)"/></svg>"##
            ),
            format!(
                r##"<svg viewBox="0 0 20 20">{marker_def}<rect width="1e18" height="1e18" rx="1e18" marker-mid="url(#k0)"/></svg>"##
            ),
            format!(
                r##"<svg viewBox="0 0 20 20">{marker_def}<path d="M 0 0 A 1e18 1e18 0 1 1 1 0" marker-mid="url(#k0)"/></svg>"##
            ),
            // Huge chord distance scales small `rx`/`ry` up to `1e18` inside `kurbo::Arc::from_svg_arc`.
            format!(
                r##"<svg viewBox="0 0 20 20">{marker_def}<path d="M -1e18 0 A 1 1 0 1 1 1e18 0" marker-mid="url(#k0)"/></svg>"##
            ),
            // Direct `kurbo::Arc::to_cubic_beziers(0.1)` OOM bomb without any markers.
            r#"<svg viewBox="0 0 20 20"><path d="M 0 0 A 1e100 1e100 0 1 1 1 0"/></svg>"#
                .to_owned(),
            r#"<svg viewBox="0 0 20 20"><circle r="1em" font-size="1e24"/></svg>"#.to_owned(),
        ];
        for payload in huge_arc_payloads {
            assert_eq!(
                sanitize_svg_for_preview(&payload),
                Err(SvgFallbackReason::UnsafeStructure),
                "expected large-radius arc rejection for: {payload}"
            );
        }

        // Benign circles, pill-shaped rounded rects (`rx="999"` clamped to `width/2`),
        // and normal path arcs with `marker-mid` remain allowed and rasterize cleanly.
        let benign = r##"<svg width="64" height="64" viewBox="0 0 64 64">
            <defs><marker id="dot"><circle r="1" fill="#000"/></marker></defs>
            <circle cx="20" cy="20" r="12" fill="none" stroke="#000" marker-mid="url(#dot)"/>
            <rect x="4" y="40" width="56" height="16" rx="999" fill="#3b82f6" marker-mid="url(#dot)"/>
            <path d="M 10 32 A 20 20 0 0 1 50 32" fill="none" stroke="#000" marker-mid="url(#dot)"/>
        </svg>"##;
        assert!(sanitize_svg_for_preview(benign).is_ok());
        assert!(matches!(
            rasterize_svg_preview(benign, &renderer),
            SvgPreviewState::Ready(_)
        ));
    }

    #[test]
    fn bounds_inherited_context_paint_and_forward_use_marker_chains() {
        let renderer = SvgRenderer::new(Arc::new(()));

        // 1a. Inherited `<defs fill="context-fill">` -> `<marker>` -> `3^24` pattern DAG bomb.
        let mut defs_cf_bomb = String::from(
            r#"<svg viewBox="0 0 20 20"><defs fill="context-fill"><marker id="two_cf"><rect width="1" height="1"/><rect width="1" height="1"/></marker></defs><defs><pattern id="p0" width="2" height="2"><rect width="1" height="1"/></pattern>"#,
        );
        for level in 1..=24 {
            let prev = level - 1;
            defs_cf_bomb.push_str(&format!(
                r##"<pattern id="p{level}" width="2" height="2"><path d="M0 0 L2 2" fill="url(#p{prev})" marker-end="url(#two_cf)"/></pattern>"##
            ));
        }
        defs_cf_bomb.push_str(r##"</defs><rect width="20" height="20" fill="url(#p24)"/></svg>"##);
        assert_eq!(
            sanitize_svg_for_preview(&defs_cf_bomb),
            Err(SvgFallbackReason::UnsafeStructure)
        );

        // 1b. Inherited `<marker fill="context-fill">`, `<g fill="context-fill">`, and
        // `<use fill="context-fill"/>` / `<marker fill="context-fill"><use href="#rects"/></marker>`
        // single-level 1,500 × 1,500 = 2,250,000 deep pattern-clone bombs.
        let mut rects_1500 = String::new();
        for _ in 0..1_500 {
            rects_1500.push_str(r#"<rect width="1" height="1"/>"#);
        }
        let inherited_marker_bombs = [
            format!(
                r##"<svg viewBox="0 0 20 20"><defs><marker id="m_cf" fill="context-fill">{rects_1500}</marker><pattern id="p0" width="2" height="2" patternUnits="userSpaceOnUse">{rects_1500}</pattern></defs><path d="M0 0 L2 2" fill="url(#p0)" marker-end="url(#m_cf)"/></svg>"##
            ),
            format!(
                r##"<svg viewBox="0 0 20 20"><defs><marker id="m_cf"><g fill="context-fill">{rects_1500}</g></marker><pattern id="p0" width="2" height="2" patternUnits="userSpaceOnUse">{rects_1500}</pattern></defs><path d="M0 0 L2 2" fill="url(#p0)" marker-end="url(#m_cf)"/></svg>"##
            ),
            format!(
                r##"<svg viewBox="0 0 20 20"><defs><g id="rects">{rects_1500}</g><marker id="m_cf"><use href="#rects" fill="context-fill"/></marker><pattern id="p0" width="2" height="2" patternUnits="userSpaceOnUse">{rects_1500}</pattern></defs><path d="M0 0 L2 2" fill="url(#p0)" marker-end="url(#m_cf)"/></svg>"##
            ),
            format!(
                r##"<svg viewBox="0 0 20 20"><defs><g id="rects">{rects_1500}</g><marker id="m_cf" fill="context-fill"><use href="#rects"/></marker><pattern id="p0" width="2" height="2" patternUnits="userSpaceOnUse">{rects_1500}</pattern></defs><path d="M0 0 L2 2" fill="url(#p0)" marker-end="url(#m_cf)"/></svg>"##
            ),
            format!(
                r##"<svg viewBox="0 0 20 20"><style>marker {{ fill: context-fill; }}</style><defs><marker id="m_cf">{rects_1500}</marker><pattern id="p0" width="2" height="2" patternUnits="userSpaceOnUse">{rects_1500}</pattern></defs><path d="M0 0 L2 2" fill="url(#p0)" marker-end="url(#m_cf)"/></svg>"##
            ),
            format!(
                r##"<svg viewBox="0 0 20 20"><defs><marker id="m_cf" fill="&#x2000;context-fill">{rects_1500}</marker><pattern id="p0" width="2" height="2" patternUnits="userSpaceOnUse">{rects_1500}</pattern></defs><path d="M0 0 L2 2" fill="url(#p0)" marker-end="url(#m_cf)"/></svg>"##
            ),
        ];
        for payload in inherited_marker_bombs {
            assert_eq!(
                sanitize_svg_for_preview(&payload),
                Err(SvgFallbackReason::UnsafeStructure)
            );
        }

        // 1c. Dual-slot leaf (`fill="context-fill" stroke="context-stroke"`) counts as 2 clones.
        let mut dual_slot_bomb = String::from(
            r#"<svg viewBox="0 0 20 20"><defs><marker id="dual_cf"><rect width="1" height="1" fill="context-fill" stroke="context-stroke"/></marker><pattern id="p0" width="2" height="2"><rect width="1" height="1"/></pattern>"#,
        );
        for level in 1..=20 {
            let prev = level - 1;
            dual_slot_bomb.push_str(&format!(
                r##"<pattern id="p{level}" width="2" height="2"><path d="M0 0 L2 2" fill="url(#p{prev})" stroke="url(#p{prev})" marker-end="url(#dual_cf)"/></pattern>"##
            ));
        }
        dual_slot_bomb
            .push_str(r##"</defs><rect width="20" height="20" fill="url(#p20)"/></svg>"##);
        assert_eq!(
            sanitize_svg_for_preview(&dual_slot_bomb),
            Err(SvgFallbackReason::UnsafeStructure)
        );

        // 1d. Forward-referenced nested `<use>` carrying `marker-end="url(#two_cf)"` (`3^20` bomb).
        let mut fwd_use_cf_bomb = String::from(
            r#"<svg viewBox="0 0 20 20"><defs><marker id="two_cf"><rect width="1" height="1" fill="context-fill"/><rect width="1" height="1" fill="context-fill"/></marker><pattern id="p0" width="2" height="2"><rect width="1" height="1"/></pattern>"#,
        );
        for level in 1..=20 {
            let prev = level - 1;
            fwd_use_cf_bomb.push_str(&format!(
                r##"<pattern id="p{level}" width="2" height="2"><use href="#outer" fill="url(#p{prev})"/></pattern>"##
            ));
        }
        fwd_use_cf_bomb.push_str(
            r##"<g id="outer"><use href="#line_only" marker-end="url(#two_cf)"/></g><path id="line_only" d="M0 0 L2 2"/></defs><rect width="20" height="20" fill="url(#p20)"/></svg>"##,
        );
        assert_eq!(
            sanitize_svg_for_preview(&fwd_use_cf_bomb),
            Err(SvgFallbackReason::UnsafeStructure)
        );

        // 1e. Context-paint inside a `<mask>` attached to `<use fill="url(#p{prev})"/>`.
        let mut mask_cf_bomb = String::from(
            r#"<svg viewBox="0 0 20 20"><defs><mask id="mk_cf"><rect width="2" height="2" fill="context-fill"/><rect width="2" height="2" fill="context-fill"/></mask><rect id="r" width="2" height="2"/><pattern id="p0" width="2" height="2"><rect width="1" height="1"/></pattern>"#,
        );
        for level in 1..=20 {
            let prev = level - 1;
            mask_cf_bomb.push_str(&format!(
                r##"<pattern id="p{level}" width="2" height="2"><use href="#r" fill="url(#p{prev})" mask="url(#mk_cf)"/></pattern>"##
            ));
        }
        mask_cf_bomb.push_str(r##"</defs><rect width="20" height="20" fill="url(#p20)"/></svg>"##);
        assert_eq!(
            sanitize_svg_for_preview(&mask_cf_bomb),
            Err(SvgFallbackReason::UnsafeStructure)
        );

        // Benign inherited `context-stroke` arrow marker remains allowed and rasterizes cleanly.
        let benign = r##"<svg width="48" height="48" viewBox="0 0 48 48">
            <defs>
                <marker id="arrow" viewBox="0 0 10 10" refX="5" refY="5" markerWidth="6" markerHeight="6" orient="auto" fill="context-stroke">
                    <path d="M 0 0 L 10 5 L 0 10 Z"/>
                </marker>
            </defs>
            <path d="M 6 24 L 40 24" stroke="#2563eb" stroke-width="2" marker-end="url(#arrow)"/>
        </svg>"##;
        assert!(sanitize_svg_for_preview(benign).is_ok());
        assert!(matches!(
            rasterize_svg_preview(benign, &renderer),
            SvgPreviewState::Ready(_)
        ));
    }

    #[test]
    fn bounds_anisotropic_path_arc_scaling_and_multi_arc_weight() {
        let renderer = SvgRenderer::new(Arc::new(()));

        let anisotropic_payloads = [
            // Exact 72-byte OOM repro (`rf.sqrt()` scales `rx` to `2.5e48` -> 87M cubics).
            r#"<svg viewBox="0 0 20 20"><path d="M 0 0 A 1e22 2e-5 0 1 1 0 1e22"/></svg>"#,
            // Smaller anisotropic scaling bomb (`rx_new = 2.5e28` -> ~40k cubics).
            r#"<svg viewBox="0 0 20 20"><path d="M 0 0 A 1e12 2e-5 0 1 1 0 1e12"/></svg>"#,
            // Relative `a` with glued flags (`110` -> large_arc=1, sweep=1, x=0).
            r#"<svg viewBox="0 0 20 20"><path d="M 0 0 a 1e22 2e-5 0 110 1e22"/></svg>"#,
            // Rotated anisotropic arc.
            r#"<svg viewBox="0 0 20 20"><path d="M 0 0 A 1e22 2e-5 45 1 1 1e22 1e22"/></svg>"#,
            // Intermediate `px*px / (rx*rx)` overflow to `Inf/Inf = NaN`.
            r#"<svg viewBox="0 0 20 20"><path d="M 0 0 A 1e200 1e200 0 1 1 0 1e200"/></svg>"#,
            // Endpoint rounding-drift amplification (`from == to` at huge coordinates).
            r#"<svg viewBox="0 0 20 20"><path d="M 0 0 L 1e16 1e16 A 1e22 2e-5 0 1 1 1e16 1e16"/></svg>"#,
            // Multiple sub-threshold huge-radius arcs whose combined cubics exceed budget.
            r#"<svg viewBox="0 0 20 20"><path d="M 0 0 A 1e22 1e22 0 1 1 1 0"/><path d="M 0 0 A 1e22 1e22 0 1 1 1 0"/></svg>"#,
            // `<use>` cloning a sub-threshold huge-radius arc twice.
            r##"<svg viewBox="0 0 20 20"><defs><path id="p" d="M 0 0 A 1e22 1e22 0 1 1 1 0"/></defs><use href="#p"/><use href="#p"/></svg>"##,
        ];
        for payload in anisotropic_payloads {
            assert_eq!(
                sanitize_svg_for_preview(payload),
                Err(SvgFallbackReason::UnsafeStructure),
                "expected anisotropic/large arc rejection for: {payload}"
            );
        }

        // Benign small arcs including glued flags remain allowed and rasterize cleanly.
        let benign = r##"<svg width="48" height="48" viewBox="0 0 48 48">
            <path d="M 3.5 8 a .5 .5 0 01.5-.5 h 8 a .5 .5 0 010 1 H 4 a .5 .5 0 01-.5-.5 z" fill="#10b981"/>
            <path d="M 6 30 A 18 8 15 0 1 42 30" fill="none" stroke="#2563eb" stroke-width="2"/>
        </svg>"##;
        assert!(sanitize_svg_for_preview(benign).is_ok());
        assert!(matches!(
            rasterize_svg_preview(benign, &renderer),
            SvgPreviewState::Ready(_)
        ));
    }

    #[test]
    fn bounds_nested_viewports_font_shorthand_compounding_and_negative_rect_radii() {
        let renderer = SvgRenderer::new(Arc::new(()));

        // 3a. Nested `<svg>` / `<symbol>` / `<use>` huge viewports and font-relative root `<svg>`.
        let oversized_viewport_payloads = [
            r#"<svg viewBox="0 0 20 20"><svg viewBox="0 0 1e35 1e35"><circle cx="0" cy="0" r="50%"/></svg></svg>"#.to_owned(),
            r#"<svg viewBox="0 0 20 20"><svg viewBox="0-0 1e35 1e35"><circle cx="0" cy="0" r="50%"/></svg></svg>"#.to_owned(),
            r#"<svg viewBox="0 0 20 20"><svg width="1e35" height="1e35"><circle r="50%"/></svg></svg>"#.to_owned(),
            r##"<svg viewBox="0 0 20 20"><defs><symbol id="sym"><circle r="50%"/></symbol></defs><use width="1e35" height="1e35" href="#sym"/></svg>"##.to_owned(),
            r#"<svg width="1em" height="1em" font-size="1e35"><circle r="50%"/></svg>"#.to_owned(),
            r#"<svg width="1ex" height="1ex" font-size="1e35"><circle r="50%"/></svg>"#.to_owned(),
            r#"<svg width="1em" height="1em" style="font: 1e35px serif"><circle r="50%"/></svg>"#.to_owned(),
            r#"<svg width="1em" height="1em"><style>svg { font-size: 1e35px; }</style><circle r="50%"/></svg>"#.to_owned(),
            // Compounding nested `<svg width="1000%" height="1000%">` (20 * 10^6 = 2e7 > MAX_SVG_DIMENSION).
            format!(
                r#"<svg viewBox="0 0 20 20">{}<circle r="50%"/>{}</svg>"#,
                r#"<svg width="1000%" height="1000%">"#.repeat(6),
                "</svg>".repeat(6)
            ),
        ];
        for payload in oversized_viewport_payloads {
            assert_eq!(
                sanitize_svg_for_preview(&payload),
                Err(SvgFallbackReason::OversizedDimensions),
                "expected oversized viewport rejection for: {payload}"
            );
        }

        // 3b. CSS `font` shorthand, compounding `%` / `em` / `<style>` / `<use>` / `inherit` /
        // `xx-large` font sizes, and negative/invalid `<rect rx`/`ry>`.
        let nested_pct_font = format!(
            r#"<svg viewBox="0 0 20 20">{}<circle r="1em"/>{}</svg>"#,
            r#"<g font-size="10000%">"#.repeat(18),
            "</g>".repeat(18)
        );
        let nested_css_em_font = format!(
            r#"<svg viewBox="0 0 20 20"><style>.b {{ font-size: 1000em; }}</style>{}<circle r="1em"/>{}</svg>"#,
            r#"<g class="b">"#.repeat(12),
            "</g>".repeat(12)
        );
        let nested_xx_large = format!(
            r#"<svg viewBox="0 0 20 20">{}<circle r="1em"/>{}</svg>"#,
            r#"<g font-size="xx-large">"#.repeat(24),
            "</g>".repeat(24)
        );
        let mut use_chained_font = String::from(
            r#"<svg viewBox="0 0 20 20"><defs><g id="f0" font-size="1000em"><circle r="1em"/></g>"#,
        );
        for level in 1..=6 {
            let prev = level - 1;
            use_chained_font.push_str(&format!(
                r##"<g id="f{level}" font-size="1000em"><use href="#f{prev}"/></g>"##
            ));
        }
        use_chained_font.push_str(r##"</defs><use href="#f6"/></svg>"##);

        let unsafe_font_and_rect_payloads = [
            r#"<svg viewBox="0 0 20 20"><circle r="1em" style="font: 1e35px serif"/></svg>"#
                .to_owned(),
            r#"<svg viewBox="0 0 20 20"><circle r="1em" style="font: bold 700 1e35px serif"/></svg>"#
                .to_owned(),
            r#"<svg viewBox="0 0 20 20"><style>.f { font: 1e35px serif; }</style><circle class="f" r="1em"/></svg>"#
                .to_owned(),
            nested_pct_font,
            nested_css_em_font,
            nested_xx_large,
            use_chained_font,
            // `usvg::resolve_inherit` copies raw `"1000em"` onto child `<g font-size="inherit">`.
            r#"<svg viewBox="0 0 20 20" font-size="1000em"><g font-size="inherit"><circle r="1em"/></g></svg>"#
                .to_owned(),
            // Negative / invalid / `-0` `<rect rx`/`ry>` copies the other radius before clamping.
            r#"<svg viewBox="0 0 20 20"><rect width="1e38" height="10" rx="-1" ry="1e38"/></svg>"#
                .to_owned(),
            r#"<svg viewBox="0 0 20 20"><rect width="1e38" height="10" rx="invalid" ry="1e38"/></svg>"#
                .to_owned(),
            r#"<svg viewBox="0 0 20 20"><rect width="1e38" height="10" rx="-0" ry="1e38"/></svg>"#
                .to_owned(),
            r#"<svg viewBox="0 0 20 20"><rect width="10" height="1e38" rx="1e38" ry="-1"/></svg>"#
                .to_owned(),
        ];
        for payload in unsafe_font_and_rect_payloads {
            assert_eq!(
                sanitize_svg_for_preview(&payload),
                Err(SvgFallbackReason::UnsafeStructure),
                "expected font/rect arc rejection for: {payload}"
            );
        }

        // Legitimate nested `<svg>`, `<symbol>`+`<use>`, rounded `<rect>`, CSS `font` shorthand,
        // and modest `em`/`%` font sizes remain allowed and rasterize cleanly.
        let benign = r##"<svg width="64" height="64" viewBox="0 0 64 64">
            <defs>
                <symbol id="badge" viewBox="0 0 16 16">
                    <circle cx="8" cy="8" r="40%" fill="#10b981"/>
                </symbol>
            </defs>
            <svg x="0" y="0" width="32" height="32" viewBox="0 0 100 100">
                <circle cx="50" cy="50" r="30%" fill="#3b82f6"/>
            </svg>
            <use x="32" y="0" width="32" height="32" href="#badge"/>
            <rect x="4" y="38" width="56" height="20" rx="4" fill="#1e293b"/>
            <rect x="8" y="42" width="48" height="12" rx="-1" ry="4" fill="#f8fafc"/>
            <g font-size="120%">
                <text x="12" y="52" style="font: bold 700 10px sans-serif" font-size="1.1em">OK</text>
            </g>
        </svg>"##;
        assert!(sanitize_svg_for_preview(benign).is_ok());
        assert!(matches!(
            rasterize_svg_preview(benign, &renderer),
            SvgPreviewState::Ready(_)
        ));
    }

    #[test]
    fn drops_comment_smuggled_xml_attributes_without_post_validation_mutation() {
        let renderer = SvgRenderer::new(Arc::new(()));

        // Non-style XML attributes containing CSS comments (`/*...*/`) must be
        // dropped verbatim rather than stripped into valid huge lengths/radii.
        let comment_smuggled_payloads = [
            r#"<svg viewBox="0 0 20 20"><circle r="/*a*/1e38"/></svg>"#,
            r#"<svg viewBox="0 0 20 20"><circle font-size="/*a*/1e38px" r="1em"/></svg>"#,
            r#"<svg viewBox="0 0 20 20"><svg width="/*a*/1e35" height="/*a*/1e35"><circle r="50%"/></svg></svg>"#,
            r##"<svg viewBox="0 0 20 20"><defs><symbol id="sym"><circle r="50%"/></symbol></defs><use width="/*a*/1e35" height="/*a*/1e35" href="#sym"/></svg>"##,
            r#"<svg viewBox="0 0 20 20"><ellipse rx="/*a*/1e38" ry="10"/></svg>"#,
            r#"<svg viewBox="0 0 20 20"><rect width="/*a*/1e38" height="10" rx="/*a*/1e38"/></svg>"#,
        ];
        for payload in comment_smuggled_payloads {
            let sanitized = sanitize_svg_for_preview(payload)
                .expect("comment-bearing non-root XML attrs should be dropped safely");
            assert!(
                !sanitized.xml.contains("/*")
                    && !sanitized.xml.contains("*/")
                    && !sanitized.xml.contains("1e38")
                    && !sanitized.xml.contains("1e35"),
                "comment-smuggled attribute leaked into serialized XML: {}",
                sanitized.xml
            );
            assert!(
                renderer.parse_svg(sanitized.xml.as_bytes()).is_ok(),
                "sanitized XML should parse cleanly in usvg: {}",
                sanitized.xml
            );
        }

        // Root `<svg>` with comment-smuggled dimensions is rejected outright.
        assert_eq!(
            sanitize_svg_for_preview(
                r#"<svg width="/*a*/1e35" height="/*a*/1e35"><circle r="50%"/></svg>"#
            ),
            Err(SvgFallbackReason::OversizedDimensions)
        );

        // Dropping `rx="/*a*/1"` causes `resolve_rx_ry` to copy `ry="1e38"`;
        // validator sees the exact same dropped `rx` and rejects.
        assert_eq!(
            sanitize_svg_for_preview(
                r#"<svg viewBox="0 0 20 20"><rect width="1e38" height="10" rx="/*a*/1" ry="1e38"/></svg>"#
            ),
            Err(SvgFallbackReason::UnsafeStructure)
        );

        // Inline `style` and `<style>` strip CSS comments BEFORE validation, so
        // comment-prefixed huge font sizes are rejected during validation.
        assert_eq!(
            sanitize_svg_for_preview(
                r#"<svg viewBox="0 0 20 20"><circle style="/*a*/font-size: 1e38px" r="1em"/></svg>"#
            ),
            Err(SvgFallbackReason::UnsafeStructure)
        );
        assert_eq!(
            sanitize_svg_for_preview(
                r#"<svg viewBox="0 0 20 20"><style>/*a*/ circle { font-size: 1e38px; }</style><circle r="1em"/></svg>"#
            ),
            Err(SvgFallbackReason::UnsafeStructure)
        );

        // Benign `fill="url(#g)"` and commented inline CSS remain allowed.
        let benign = r##"<svg width="40" height="40" viewBox="0 0 40 40">
            <defs><linearGradient id="g"><stop offset="0%" stop-color="#3b82f6"/></linearGradient></defs>
            <circle cx="20" cy="20" r="12" fill="url(#g)" style="/* ok */ stroke: #0f172a"/>
        </svg>"##;
        let sanitized = sanitize_svg_for_preview(benign).expect("benign SVG should pass");
        assert!(sanitized.xml.contains(r##"fill="url(#g)""##));
        assert!(matches!(
            rasterize_svg_preview(benign, &renderer),
            SvgPreviewState::Ready(_)
        ));
    }

    #[test]
    fn rejects_negative_font_size_double_negative_and_clamp_bypasses() {
        let nested_neg_pct = format!(
            r#"<svg viewBox="0 0 20 20">{}<circle r="1em"/>{}</svg>"#,
            r#"<g font-size="-10000%">"#.repeat(18),
            "</g>".repeat(18)
        );
        let negative_font_payloads = [
            // Single-element double-negative cancellation (`-1e35px * -1em = +1e35px`).
            r#"<svg viewBox="0 0 20 20"><circle font-size="-1e35px" r="-1em"/></svg>"#.to_owned(),
            // Nested double-negative `font-size` with positive `r="1em"`.
            r#"<svg viewBox="0 0 20 20"><g font-size="-1e35px"><g font-size="-1em"><circle r="1em"/></g></g></svg>"#
                .to_owned(),
            // Small negative `font-size` × huge negative `em`.
            r#"<svg viewBox="0 0 20 20"><circle font-size="-100px" r="-1e33em"/></svg>"#.to_owned(),
            // Compounding negative `%` across 18 nested `<g>` elements (`(-100)^18 > 0`).
            nested_neg_pct,
            // Small negative `font-size` + negative `em` nested `<svg>` viewport.
            r#"<svg viewBox="0 0 20 20" font-size="-100px"><svg width="-1e33em" height="-1e33em"><ellipse rx="50%" ry="50%"/></svg></svg>"#
                .to_owned(),
            // Negative `font-size` bypasses `rx > width / 2.0` clamp on `<rect>` before `kurbo` takes `abs()`.
            r#"<svg viewBox="0 0 20 20"><rect width="10" height="10" rx="1e35em" font-size="-1px"/></svg>"#
                .to_owned(),
            // Inline `style` and `<style>` negative `font-size`.
            r#"<svg viewBox="0 0 20 20"><circle style="font-size: -100px" r="-1e33em"/></svg>"#
                .to_owned(),
            r#"<svg viewBox="0 0 20 20"><style>circle { font-size: -100px; }</style><circle r="-1e33em"/></svg>"#
                .to_owned(),
            r#"<svg viewBox="0 0 20 20"><circle font-size="-0px" r="-1em"/></svg>"#.to_owned(),
        ];
        for payload in negative_font_payloads {
            assert_eq!(
                sanitize_svg_for_preview(&payload),
                Err(SvgFallbackReason::UnsafeStructure),
                "expected negative font-size rejection for: {payload}"
            );
        }
    }

    #[test]
    fn bounds_css_font_shorthand_weight_prefixes_and_space_free_tails() {
        let renderer = SvgRenderer::new(Arc::new(()));

        let nested_xx_large_no_space = format!(
            r#"<svg viewBox="0 0 20 20">{}<circle r="1em"/>{}</svg>"#,
            r#"<g style="font: xx-large'a'">"#.repeat(24),
            "</g>".repeat(24)
        );
        let unsafe_shorthand_payloads = [
            // Weight number followed by another prefix keyword (`700 italic 1e35px serif`).
            r#"<svg viewBox="0 0 20 20"><circle r="1em" style="font: 700 italic 1e35px serif"/></svg>"#
                .to_owned(),
            r#"<svg viewBox="0 0 20 20"><style>circle { font: 700 italic 1e35px serif; }</style><circle r="1em"/></svg>"#
                .to_owned(),
            r#"<svg viewBox="0 0 20 20"><circle r="1em" style="font: 700 small-caps oblique condensed 1e35px serif"/></svg>"#
                .to_owned(),
            // Space-free `<font-size><font-family>` forms accepted by `simplecss` + `svgtypes`.
            r#"<svg viewBox="0 0 20 20"><circle r="1em" style="font: 1e35a"/></svg>"#.to_owned(),
            r#"<svg viewBox="0 0 20 20"><circle r="1em" style="font: 1e35px'a'"/></svg>"#
                .to_owned(),
            r#"<svg viewBox="0 0 20 20"><circle r="1em" style="font: 1e35px,a"/></svg>"#.to_owned(),
            r#"<svg viewBox="0 0 20 20"><circle r="1em" style="font: 1e35pxa"/></svg>"#.to_owned(),
            r#"<svg viewBox="0 0 20 20"><circle r="1em" style="font: 100000000000000000000000000000000000%a"/></svg>"#
                .to_owned(),
            r#"<svg viewBox="0 0 20 20"><style>circle { font: 1e35a; }</style><circle r="1em"/></svg>"#
                .to_owned(),
            nested_xx_large_no_space,
        ];
        for payload in unsafe_shorthand_payloads {
            assert_eq!(
                sanitize_svg_for_preview(&payload),
                Err(SvgFallbackReason::UnsafeStructure),
                "expected CSS font shorthand rejection for: {payload}"
            );
        }

        // Same `font` shorthand bypasses applied to root `<svg width="1em" height="1em">`.
        let oversized_root_payloads = [
            r#"<svg width="1em" height="1em" style="font: 700 italic 1e35px serif"><ellipse rx="50%" ry="50%"/></svg>"#,
            r#"<svg width="1em" height="1em" style="font: 1e35a"><ellipse rx="50%" ry="50%"/></svg>"#,
            r#"<svg width="1em" height="1em" style="font: 1e35px'a'"><ellipse rx="50%" ry="50%"/></svg>"#,
        ];
        for payload in oversized_root_payloads {
            assert_eq!(
                sanitize_svg_for_preview(payload),
                Err(SvgFallbackReason::OversizedDimensions),
                "expected oversized root dimension rejection for: {payload}"
            );
        }

        // Benign `font` shorthands with weight-before-keyword and space-free quoted families.
        let benign = r##"<svg width="64" height="32" viewBox="0 0 64 32">
            <text x="4" y="16" style="font: 700 italic 12px serif">A</text>
            <text x="24" y="16" style="font: small-caps 600 10px'sans-serif'">B</text>
        </svg>"##;
        assert!(sanitize_svg_for_preview(benign).is_ok());
        assert!(matches!(
            rasterize_svg_preview(benign, &renderer),
            SvgPreviewState::Ready(_)
        ));
    }

    #[test]
    fn bounds_compounding_percent_viewports_across_resource_ref_chains() {
        let renderer = SvgRenderer::new(Arc::new(()));

        // 12-level `<mask>` chain compounding `<svg width="100000%" height="100000%">`
        // (`10 * 1000^12 = 1e37` in `usvg` via `state.view_box` propagation).
        let mut mask_chain = String::from(
            r#"<svg viewBox="0 0 10 10"><defs><mask id="m0"><svg width="100000%" height="100000%"><ellipse rx="50%" ry="50%"/></svg></mask>"#,
        );
        for level in 1..=11 {
            let prev = level - 1;
            mask_chain.push_str(&format!(
                r##"<mask id="m{level}"><svg width="100000%" height="100000%"><rect width="1" height="1" mask="url(#m{prev})"/></svg></mask>"##
            ));
        }
        mask_chain.push_str(r##"</defs><rect width="10" height="10" mask="url(#m11)"/></svg>"##);

        // 12-level `<pattern patternUnits="userSpaceOnUse">` chain compounding `%` viewports.
        let mut pattern_chain = String::from(
            r#"<svg viewBox="0 0 10 10"><defs><pattern id="p0" width="10" height="10" patternUnits="userSpaceOnUse"><svg width="100000%" height="100000%"><ellipse rx="50%" ry="50%"/></svg></pattern>"#,
        );
        for level in 1..=11 {
            let prev = level - 1;
            pattern_chain.push_str(&format!(
                r##"<pattern id="p{level}" width="10" height="10" patternUnits="userSpaceOnUse"><svg width="100000%" height="100000%"><rect width="1" height="1" fill="url(#p{prev})"/></svg></pattern>"##
            ));
        }
        pattern_chain.push_str(r##"</defs><rect width="10" height="10" fill="url(#p11)"/></svg>"##);

        // `<marker>` chain compounding `%` viewports.
        let marker_chain = r##"<svg viewBox="0 0 10 10">
            <defs>
                <marker id="mk0"><svg width="100000%" height="100000%"><ellipse rx="50%" ry="50%"/></svg></marker>
                <marker id="mk1"><svg width="100000%" height="100000%"><path d="M0 0 L1 1" marker-end="url(#mk0)"/></svg></marker>
            </defs>
            <path d="M0 0 L1 1" marker-end="url(#mk1)"/>
        </svg>"##.to_owned();

        // `<clipPath>` chain compounding `%` viewports.
        let clip_chain = r##"<svg viewBox="0 0 10 10">
            <defs>
                <clipPath id="c0"><svg width="100000%" height="100000%"><ellipse rx="50%" ry="50%"/></svg></clipPath>
                <clipPath id="c1"><svg width="100000%" height="100000%"><rect width="1" height="1" clip-path="url(#c0)"/></svg></clipPath>
            </defs>
            <rect width="10" height="10" clip-path="url(#c1)"/>
        </svg>"##.to_owned();

        // `<use width="100000%" href="#sym"/>` inside a `<mask>` chain.
        let use_in_mask_chain = r##"<svg viewBox="0 0 10 10">
            <defs>
                <symbol id="sym"><ellipse rx="50%" ry="50%"/></symbol>
                <mask id="m0"><use width="100000%" height="100000%" href="#sym"/></mask>
                <mask id="m1"><svg width="100000%" height="100000%"><rect width="1" height="1" mask="url(#m0)"/></svg></mask>
            </defs>
            <rect width="10" height="10" mask="url(#m1)"/>
        </svg>"##.to_owned();

        // CSS `<style>`-wired `<mask>` compounding chain.
        let css_mask_chain = r##"<svg viewBox="0 0 10 10">
            <style>.a { mask: url(#m1); } .b { mask: url(#m0); }</style>
            <defs>
                <mask id="m0"><svg width="100000%" height="100000%"><ellipse rx="50%" ry="50%"/></svg></mask>
                <mask id="m1"><svg width="100000%" height="100000%"><rect class="b" width="1" height="1"/></svg></mask>
            </defs>
            <rect class="a" width="10" height="10"/>
        </svg>"##.to_owned();

        for payload in [
            mask_chain,
            pattern_chain,
            marker_chain,
            clip_chain,
            use_in_mask_chain,
            css_mask_chain,
        ] {
            assert_eq!(
                sanitize_svg_for_preview(&payload),
                Err(SvgFallbackReason::OversizedDimensions),
                "expected compounding resource-chain viewport rejection for: {payload}"
            );
        }

        // Benign `<mask>` + `<pattern>` + `<clipPath>` with `%` shapes rasterize cleanly.
        let benign = r##"<svg width="48" height="48" viewBox="0 0 48 48">
            <defs>
                <pattern id="pat" width="8" height="8" patternUnits="userSpaceOnUse">
                    <circle cx="4" cy="4" r="3" fill="#3b82f6"/>
                </pattern>
                <mask id="mk">
                    <rect width="100%" height="100%" fill="#fff"/>
                </mask>
                <clipPath id="cp">
                    <circle cx="24" cy="24" r="40%"/>
                </clipPath>
            </defs>
            <rect width="48" height="48" fill="url(#pat)" mask="url(#mk)" clip-path="url(#cp)"/>
        </svg>"##;
        assert!(sanitize_svg_for_preview(benign).is_ok());
        assert!(matches!(
            rasterize_svg_preview(benign, &renderer),
            SvgPreviewState::Ready(_)
        ));
    }

    #[test]
    fn bounds_chained_arc_endpoint_cancellation_drift_and_shape_f32_drift() {
        let renderer = SvgRenderer::new(Arc::new(()));

        let chained_drift_payloads = [
            // Exact 5-arc snowball reproducer (snowballs `rf.sqrt()` to 20M+ cubics in kurbo).
            r#"<svg viewBox="0 0 20 20"><path d="M 0 0 A 1e16 1e16 0 0 1 1 0 A 2e-5 1e16 0 1 1 1 0 A 1e16 2e-5 0 1 1 1 0 A 2e-5 1e16 0 1 1 1 0 A 1e16 2e-5 0 1 1 1 0"/></svg>"#,
            // Absolute `H` between chained arcs preserves `y` drift and must not clear `pos_err`.
            r#"<svg viewBox="0 0 20 20"><path d="M 0 0 A 1e16 1e16 0 0 1 1 0 H 1 A 2e-5 1e16 0 1 1 1 0 A 1e16 2e-5 0 1 1 1 0"/></svg>"#,
            // Relative `a` chain preserving cumulative drift.
            r#"<svg viewBox="0 0 20 20"><path d="M 0 0 a 1e16 1e16 0 0 1 1 0 a 2e-5 1e16 0 1 1 0 0 a 1e16 2e-5 0 1 1 0 0"/></svg>"#,
            // Smuggling drifted subpath start via relative `m 0 0` + absolute `L` + `Z`.
            r#"<svg viewBox="0 0 20 20"><path d="M 0 0 A 1e16 1e16 0 0 1 1 0 m 0 0 L 1 0 Z A 2e-5 1e16 0 1 1 1 0"/></svg>"#,
            // Smaller initial radius (`1e10`) chained across alternating anisotropic arcs.
            r#"<svg viewBox="0 0 20 20"><path d="M 0 0 A 1e10 1e10 0 0 1 1 0 A 2e-5 1e10 0 1 1 1 0 A 1e10 2e-5 0 1 1 1 0 A 2e-5 1e10 0 1 1 1 0 A 1e10 2e-5 0 1 1 1 0 A 2e-5 1e10 0 1 1 1 0 A 1e10 2e-5 0 1 1 1 0"/></svg>"#,
            // Huge coordinate `f32` quantization drift paired with tiny `ry`/`rx` on `<ellipse>` and `<rect>`.
            r#"<svg viewBox="0 0 20 20"><ellipse cx="0" cy="1e35" rx="1e10" ry="2e-5"/></svg>"#,
            r#"<svg viewBox="0 0 20 20"><rect x="1e25" y="1e25" width="1e17" height="1e17" rx="1e10" ry="2e-5"/></svg>"#,
        ];
        for payload in chained_drift_payloads {
            assert_eq!(
                sanitize_svg_for_preview(payload),
                Err(SvgFallbackReason::UnsafeStructure),
                "expected chained/coord arc drift rejection for: {payload}"
            );
        }

        // Benign chained arcs remain allowed and rasterize cleanly with zero false positives.
        let benign = r##"<svg width="48" height="48" viewBox="0 0 48 48">
            <path d="M 10 24 A 14 14 0 0 1 24 10 A 14 14 0 0 1 38 24 A 14 14 0 0 1 24 38 A 14 14 0 0 1 10 24 Z" fill="#10b981"/>
            <path d="M 4 24 A 20 6 0 0 1 24 18 A 20 6 0 0 1 44 24" fill="none" stroke="#2563eb" stroke-width="2"/>
        </svg>"##;
        assert!(sanitize_svg_for_preview(benign).is_ok());
        assert!(matches!(
            rasterize_svg_preview(benign, &renderer),
            SvgPreviewState::Ready(_)
        ));
    }

    #[test]
    fn monotonic_font_size_blocks_fake_reset_differentials() {
        let renderer = SvgRenderer::new(Arc::new(()));

        let build_chain = |head: &str, reset_open: &str| {
            format!(
                r#"<svg viewBox="0 0 20 20">{head}{}{}<circle r="1em"/>{}</svg>"#,
                format!(r#"<g font-size="1000em">{reset_open}"#).repeat(12),
                "",
                "</g>".repeat(24),
            )
        };

        let payloads = [
            // 1. Unrecognized `<style>` `font-size` overwriting XML `font-size="1px"`.
            build_chain(
                r#"<style>.x { font-size: bogus; }</style>"#,
                r#"<g class="x" font-size="1px">"#,
            ),
            // 2. `parse_font_size_spec` vs `svgtypes::Length::from_str` differentials.
            build_chain("", r#"<g font-size="1PX">"#),
            build_chain("", r#"<g font-size="1px ">"#),
            build_chain("", r#"<g font-size="1 px">"#),
            build_chain("", r#"<g font-size="0.001ch">"#),
            build_chain("", r#"<g font-size="0.001rem">"#),
            build_chain("", r#"<g font-size="1e-3 %">"#),
            // 3. `extract_font_shorthand_size_spec` vs `svgtypes::FontShorthand::from_str` differentials.
            build_chain("", r#"<g style="font: 1px">"#),
            build_chain(r#"<style>.r { font: 1px; }</style>"#, r#"<g class="r">"#),
            build_chain("", r#"<g style="font: .1px serif">"#),
            build_chain("", r#"<g style="font: +1px serif">"#),
            build_chain("", r#"<g style="font: 1px/1 serif">"#),
        ];

        for payload in payloads {
            assert_eq!(
                sanitize_svg_for_preview(&payload),
                Err(SvgFallbackReason::UnsafeStructure),
                "expected monotonic font-size rejection for: {payload}"
            );
            assert!(
                matches!(
                    rasterize_svg_preview(&payload, &renderer),
                    SvgPreviewState::Failed(SvgFallbackReason::UnsafeStructure)
                ),
                "expected fallback on live rasterize for: {payload}"
            );
        }

        // Legitimate nested decreasing `font-size` and valid `font` shorthands rasterize cleanly.
        let benign = r##"<svg width="64" height="64" viewBox="0 0 64 64" font-size="16">
            <g font-size="12">
                <text x="4" y="20" style="font: bold 10px/1.2 sans-serif">OK</text>
                <circle cx="32" cy="40" r="1em" fill="#3b82f6"/>
            </g>
        </svg>"##;
        assert!(sanitize_svg_for_preview(benign).is_ok());
        assert!(matches!(
            rasterize_svg_preview(benign, &renderer),
            SvgPreviewState::Ready(_)
        ));
    }

    #[test]
    fn exact_svg_length_blocks_rect_resolve_rx_ry_copy_before_clamp_differentials() {
        let renderer = SvgRenderer::new(Arc::new(()));

        let rect_differentials = [
            // Invalid `rx` fails `svgtypes::Length::from_str` so `usvg` copies `ry = 1e28`
            // into `rx` before clamping to `width / 2 = 5e27`.
            r#"<svg viewBox="0 0 20 20"><rect width="1e28" height="2e10" rx="1e10PX" ry="1e28"/></svg>"#,
            r#"<svg viewBox="0 0 20 20"><rect width="1e28" height="2e10" rx="1e10 " ry="1e28"/></svg>"#,
            r#"<svg viewBox="0 0 20 20"><rect width="1e28" height="2e10" rx="1e10 px" ry="1e28"/></svg>"#,
            r#"<svg viewBox="0 0 20 20"><rect width="1e28" height="2e10" rx="1e9ch" ry="1e28"/></svg>"#,
            r#"<svg viewBox="0 0 20 20"><rect width="1e28" height="2e10" rx="1e9rem" ry="1e28"/></svg>"#,
            // Symmetric `ry` differentials with swapped `width` and `height`.
            r#"<svg viewBox="0 0 20 20"><rect width="2e10" height="1e28" rx="1e28" ry="1e10PX"/></svg>"#,
            r#"<svg viewBox="0 0 20 20"><rect width="2e10" height="1e28" rx="1e28" ry="1e10 "/></svg>"#,
            r#"<svg viewBox="0 0 20 20"><rect width="2e10" height="1e28" rx="1e28" ry="1e10 px"/></svg>"#,
            r#"<svg viewBox="0 0 20 20"><rect width="2e10" height="1e28" rx="1e28" ry="1e9ch"/></svg>"#,
            // 4-rect `marker-mid` amplification via `rx="1e10PX"`.
            r##"<svg viewBox="0 0 20 20"><defs><marker id="m"><rect width="1" height="1"/><rect width="1" height="1"/><rect width="1" height="1"/><rect width="1" height="1"/></marker></defs><rect width="1e24" height="2e10" rx="1e10PX" ry="1e24" marker-mid="url(#m)"/></svg>"##,
            // Monotonic viewport upper bound must not underestimate `f32_drift / min_r` for relative `ry`.
            r#"<svg viewBox="0 0 10000 10000"><svg viewBox="0 0 1 1"><ellipse cx="1e18" rx="1e8" ry="1.5e-3%"/></svg></svg>"#,
        ];

        for payload in rect_differentials {
            assert_eq!(
                sanitize_svg_for_preview(payload),
                Err(SvgFallbackReason::UnsafeStructure),
                "expected exact length parser rejection for: {payload}"
            );
            assert!(
                matches!(
                    rasterize_svg_preview(payload, &renderer),
                    SvgPreviewState::Failed(SvgFallbackReason::UnsafeStructure)
                ),
                "expected fallback on live rasterize for: {payload}"
            );
        }

        // Root `<svg>` dimensions also enforce exact `svgtypes::Length`/`ViewBox` syntax.
        let root_invalid_dims = [
            r#"<svg width="100PX" height="100" viewBox="0 0 100 100"><rect width="10" height="10"/></svg>"#,
            r#"<svg width="100px " height="100" viewBox="0 0 100 100"><rect width="10" height="10"/></svg>"#,
            r#"<svg width="100 px" height="100" viewBox="0 0 100 100"><rect width="10" height="10"/></svg>"#,
            r#"<svg width="100ch" height="100" viewBox="0 0 100 100"><rect width="10" height="10"/></svg>"#,
            r#"<svg viewBox="0,,0,100,100"><rect width="10" height="10"/></svg>"#,
        ];
        for payload in root_invalid_dims {
            assert_eq!(
                sanitize_svg_for_preview(payload),
                Err(SvgFallbackReason::OversizedDimensions),
                "expected root dimension syntax rejection for: {payload}"
            );
        }

        // Benign rounded `<rect>` with valid lowercase units and leading XML space rasterizes cleanly.
        let benign = r##"<svg width=" 48px" height="48px" viewBox="0 0 48 48">
            <rect x="4" y="4" width="40" height="40" rx=" 6px" ry="10%" fill="#0ea5e9"/>
        </svg>"##;
        assert!(sanitize_svg_for_preview(benign).is_ok());
        assert!(matches!(
            rasterize_svg_preview(benign, &renderer),
            SvgPreviewState::Ready(_)
        ));
    }

    #[test]
    fn bounds_kurbo_x_axis_rotation_range_reduction_and_subnormal_arc_drift() {
        let renderer = SvgRenderer::new(Arc::new(()));

        let payloads = [
            // Exact 2-arc `x_axis_rotation` range-reduction mismatch reproducer (212k+ verbs in kurbo).
            r#"<svg viewBox="0 0 20 20"><path d="M 0 0 A 2e6 2e6 1e20 0 1 1 0 A 1e22 1.01e-5 0 1 1 1 0"/></svg>"#,
            // Negative huge `x_axis_rotation` variant.
            r#"<svg viewBox="0 0 20 20"><path d="M 0 0 A 2e6 2e6 -1e20 0 1 1 0 A 1e22 1.01e-5 0 1 1 1 0"/></svg>"#,
            // Exact 2-level `<marker>` 347-byte reproducer (109k+ nodes / OOM in usvg).
            r##"<svg viewBox="0 0 20 20">
              <defs>
                <marker id="m2"><rect width="1" height="1"/></marker>
                <marker id="m1"><path d="M 0 0 A 1e5 1e5 1e20 0 1 1 0 A 1e5 1.01e-5 0 1 1 1 0" marker-mid="url(#m2)"/></marker>
              </defs>
              <path d="M 0 0 A 1e5 1e5 1e20 0 1 1 0 A 1e5 1.01e-5 0 1 1 1 0" marker-mid="url(#m1)"/>
            </svg>"##,
            // Subnormal `sum_of_sq` precision loss in `kurbo::Arc::from_svg_arc` F.6.5.2.
            r#"<svg viewBox="0 0 20 20"><path d="M 0 0 A 1e6 1e6 0 0 1 1e-160 0 A 1e22 1.01e-5 0 1 1 1e-160 0"/></svg>"#,
        ];

        for payload in payloads {
            assert_eq!(
                sanitize_svg_for_preview(payload),
                Err(SvgFallbackReason::UnsafeStructure),
                "expected kurbo x_axis_rotation/subnormal arc rejection for: {payload}"
            );
            assert!(
                matches!(
                    rasterize_svg_preview(payload, &renderer),
                    SvgPreviewState::Failed(SvgFallbackReason::UnsafeStructure)
                ),
                "expected fallback on live rasterize for: {payload}"
            );
        }

        // Normal rotated arcs rasterize cleanly with zero false positives.
        let benign = r##"<svg width="48" height="48" viewBox="0 0 48 48">
            <path d="M 8 24 A 16 8 30 0 1 40 24 A 16 8 -45 0 1 8 24 Z" fill="none" stroke="#16a34a" stroke-width="2"/>
            <path d="M 10 10 A 12 6 360 1 0 38 38" fill="none" stroke="#7c3aed" stroke-width="2"/>
        </svg>"##;
        assert!(sanitize_svg_for_preview(benign).is_ok());
        assert!(matches!(
            rasterize_svg_preview(benign, &renderer),
            SvgPreviewState::Ready(_)
        ));
    }

    #[test]
    fn rejects_f32_non_zero_rect_viewbox_and_length_underflow_differentials() {
        let renderer = SvgRenderer::new(Arc::new(()));

        // All payloads below must be rejected fail-closed with `OversizedDimensions`
        // both by `sanitize_svg_for_preview` and by live `rasterize_svg_preview`.
        let oversized_payloads = [
            // Root `f64 -> f32` underflow without `width`/`height` (55B reproducer).
            r#"<svg viewBox="0 0 1e-50 1e-50"><circle r="1e30%"/></svg>"#,
            // Root `f64 -> f32` underflow with valid `width`/`height` (79B reproducer).
            r#"<svg width="100" height="100" viewBox="0 0 1e-50 1e-50"><circle r="1e36%"/></svg>"#,
            // Root `NonZeroRect::from_xywh` `x32 + w32 == x32` collapse and `min_x`/`min_y` overflow (87B reproducers).
            r#"<svg width="16000" height="16000" viewBox="1e10 0 1e-35 1e-35"><circle r="1e34%"/></svg>"#,
            r#"<svg width="16000" height="16000" viewBox="1e-20 0 1e-35 1e-35"><circle r="1e34%"/></svg>"#,
            r#"<svg width="16000" height="16000" viewBox="0 1e10 1e-35 1e-35"><circle r="1e34%"/></svg>"#,
            r#"<svg width="16000" height="16000" viewBox="1e100 0 1e-35 1e-35"><circle r="1e34%"/></svg>"#,
            // Root `NonZeroRect::from_xywh` `r32 - x32 = 32768.0 > MAX_SVG_DIMENSION` rounding blowup.
            r#"<svg viewBox="4e11 0 16384 16384"><rect width="10" height="10"/></svg>"#,
            r#"<svg viewBox="0 4e11 16384 16384"><rect width="10" height="10"/></svg>"#,
            // Root `width`/`height` `f64 -> f32` underflow (absolute, percentage, and unit-scaled).
            r#"<svg width="1e-50" height="100"><rect width="10" height="10"/></svg>"#,
            r#"<svg width="100" height="1e-50"><rect width="10" height="10"/></svg>"#,
            r#"<svg width="1e-50%" height="100%"><rect width="10" height="10"/></svg>"#,
            r#"<svg width="1e-45%" height="100%"><rect width="10" height="10"/></svg>"#,
            r#"<svg width="1e-46in" height="100"><rect width="10" height="10"/></svg>"#,
            // 1-level `<marker>` amplification under `viewBox` underflow (150B reproducer).
            r##"<svg width="100" height="100" viewBox="0 0 1e-50 1e-50"><defs><marker id="m"><rect width="1" height="1"/></marker></defs><circle r="1e26%" marker-mid="url(#m)"/></svg>"##,
            // 2-level `<marker>` amplification under `viewBox` underflow (215B reproducer).
            r##"<svg width="100" height="100" viewBox="0 0 1e-50 1e-50"><defs><marker id="m2"><rect width="1" height="1"/></marker><marker id="m1"><circle r="1e18%" marker-mid="url(#m2)"/></marker></defs><circle r="1e18%" marker-mid="url(#m1)"/></svg>"##,
            // Nested `<svg>` with `f32`-degenerate or rounded-up `viewBox`.
            r#"<svg width="16000" height="16000"><svg viewBox="0 0 1e-50 1e-50"><circle r="1e34%"/></svg></svg>"#,
            r#"<svg width="16000" height="16000"><svg viewBox="1e10 0 1e-35 1e-35"><circle r="1e34%"/></svg></svg>"#,
            r#"<svg viewBox="0 0 100 100"><svg viewBox="4e11 0 16384 16384"><circle r="10%"/></svg></svg>"#,
            // Nested `<svg>` without `viewBox` whose `x`/`y` origin rounds `NonZeroRect::from_xywh` past `MAX_SVG_DIMENSION`.
            r#"<svg viewBox="0 0 100 100"><svg x="4e11" width="16384" height="16384"><circle r="10%"/></svg></svg>"#,
            // `<use>` overriding `<symbol>` size against a large inherited `viewBox` origin.
            r##"<svg viewBox="68719472640 0 4096 4096"><defs><symbol id="s"><circle r="10%"/></symbol></defs><use href="#s" width="16384" height="16384"/></svg>"##,
            // Degenerate or rounded-up `viewBox` on `<symbol>`, `<marker>`, and `<pattern>`.
            r##"<svg viewBox="0 0 100 100"><defs><symbol id="s" viewBox="0 0 1e-50 1e-50"><circle r="10%"/></symbol></defs><use href="#s"/></svg>"##,
            r##"<svg viewBox="0 0 100 100"><defs><marker id="m" viewBox="4e11 0 16384 16384"><rect width="1" height="1"/></marker></defs><path d="M0 0 L10 10" marker-end="url(#m)"/></svg>"##,
            r##"<svg viewBox="0 0 100 100"><defs><pattern id="p" width="10" height="10" viewBox="0 0 1e-50 1e-50"><rect width="10" height="10"/></pattern></defs><rect width="10" height="10" fill="url(#p)"/></svg>"##,
        ];

        for payload in oversized_payloads {
            assert_eq!(
                sanitize_svg_for_preview(payload),
                Err(SvgFallbackReason::OversizedDimensions),
                "expected OversizedDimensions rejection for: {payload}"
            );
            assert!(
                matches!(
                    rasterize_svg_preview(payload, &renderer),
                    SvgPreviewState::Failed(SvgFallbackReason::OversizedDimensions)
                ),
                "expected OversizedDimensions fallback on live rasterize for: {payload}"
            );
        }

        // Exact `f32` `NonZeroRect` dimensions returned for benign negative/fractional `viewBox`.
        let parsed = parse_view_box("-20 -30 64.5 48.25").expect("benign negative viewBox");
        assert_eq!(parsed.width, 64.5_f32);
        assert_eq!(parsed.height, 48.25_f32);

        // Benign negative-origin / fractional root & nested `viewBox` plus integer-origin boundary SVGs rasterize cleanly.
        let benign_negative = r##"<svg width="64.5" height="48.25" viewBox="-20 -30 64.5 48.25">
            <defs>
                <symbol id="badge" viewBox="-4 -4 8 8">
                    <circle cx="0" cy="0" r="3" fill="#2563eb"/>
                </symbol>
                <marker id="arrow" viewBox="-5 -5 10 10" markerWidth="6" markerHeight="6" orient="auto">
                    <path d="M -4 -4 L 4 0 L -4 4 Z" fill="#16a34a"/>
                </marker>
                <pattern id="pat" width="8" height="8" patternUnits="userSpaceOnUse" viewBox="0 0 4 4">
                    <rect width="2" height="2" fill="#e2e8f0"/>
                </pattern>
            </defs>
            <rect x="-20" y="-30" width="64.5" height="48.25" fill="url(#pat)"/>
            <svg x="10" y="-10" width="16" height="16" viewBox="0 0 16 16">
                <use href="#badge" width="16" height="16"/>
            </svg>
            <path d="M -10 0 L 20 0" stroke="#16a34a" stroke-width="2" marker-end="url(#arrow)"/>
        </svg>"##;
        assert!(sanitize_svg_for_preview(benign_negative).is_ok());
        assert!(matches!(
            rasterize_svg_preview(benign_negative, &renderer),
            SvgPreviewState::Ready(_)
        ));

        let benign_max_boundary = r##"<svg viewBox="0 0 16384 16384">
            <svg x="10" y="20" width="16384" height="16384">
                <rect width="100" height="100" fill="#0ea5e9"/>
            </svg>
        </svg>"##;
        assert!(sanitize_svg_for_preview(benign_max_boundary).is_ok());
        assert!(matches!(
            rasterize_svg_preview(benign_max_boundary, &renderer),
            SvgPreviewState::Ready(_)
        ));
    }
}
