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

    let intrinsic_size = validate_and_extract_svg_size(root)?;
    let id_map = collect_id_nodes(root)?;
    let validated_styles = validate_svg_references(root, &id_map)?;

    let max_output_bytes = MAX_SVG_PREVIEW_BYTES.saturating_mul(2);
    let mut xml = String::with_capacity(trimmed.len().min(64 * 1024) + 64);
    serialize_node(
        root,
        0,
        true,
        &id_map,
        &validated_styles,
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

/// Maximum recursion depth for nested CSS at-rules (`@media`, `@supports`, etc.).
const MAX_CSS_NESTING_DEPTH: usize = 8;

/// Maximum CSS rule blocks parsed across all `<style>` elements in one SVG.
const MAX_CSS_BLOCKS: usize = 4_096;

/// Maximum total CSS selectors parsed across all `<style>` elements in one SVG.
const MAX_CSS_SELECTORS: usize = 8_192;

/// Maximum total CSS declarations parsed across all `<style>` elements in one SVG.
const MAX_CSS_DECLARATIONS: usize = 8_192;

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
    node.attribute("type")
        .is_none_or(|ty| ty.trim().eq_ignore_ascii_case("text/css"))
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

fn receives_inherited_paint(local_name: &str) -> bool {
    matches!(
        local_name,
        "path"
            | "rect"
            | "circle"
            | "ellipse"
            | "line"
            | "polyline"
            | "polygon"
            | "text"
            | "tspan"
            | "textPath"
            | "use"
    )
}

/// Explicit allowlist of non-namespaced SVG attributes safe for static preview.
///
/// `href` and `xmlns*` are validated separately; `filter`, `on*`, URL-bearing
/// HTML attributes, and any unknown/future attributes are excluded by default.
fn is_allowed_attribute(element_name: &str, attr_name: &str, value: &str) -> bool {
    if attr_name == "type" {
        return element_name == "style" && value.trim().eq_ignore_ascii_case("text/css");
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
    let raw = node
        .attributes()
        .find(|attr| is_href_attr(attr.name()) && attr.namespace().is_none())
        .or_else(|| {
            node.attributes()
                .find(|attr| is_href_attr(attr.name()) && attr.namespace() == Some(XLINK_NS))
        })
        .map(|attr| attr.value().trim())?;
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
    if let Some(id) = node.attribute("id")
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

/// Normalizes a CSS property name to match `simplecss::consume_declaration`,
/// which strips a single leading `*` (IE7 property hack).
fn normalize_css_prop_name(raw: &str) -> &str {
    let trimmed = raw.trim();
    trimmed.strip_prefix('*').unwrap_or(trimmed)
}

/// Maps a normalized property name to the inheritable paint/marker slots it affects.
///
/// The `marker` shorthand expands into all three marker slots (`marker-start`,
/// `marker-mid`, `marker-end`) matching `usvg`.
fn inheritable_slots_for_name(name: &str) -> &'static [InheritableSlot] {
    let norm = normalize_css_prop_name(name);
    if norm.eq_ignore_ascii_case("fill") {
        &[InheritableSlot::Fill]
    } else if norm.eq_ignore_ascii_case("stroke") {
        &[InheritableSlot::Stroke]
    } else if norm.eq_ignore_ascii_case("marker") {
        &[
            InheritableSlot::MarkerStart,
            InheritableSlot::MarkerMid,
            InheritableSlot::MarkerEnd,
        ]
    } else if norm.eq_ignore_ascii_case("marker-start") {
        &[InheritableSlot::MarkerStart]
    } else if norm.eq_ignore_ascii_case("marker-mid") {
        &[InheritableSlot::MarkerMid]
    } else if norm.eq_ignore_ascii_case("marker-end") {
        &[InheritableSlot::MarkerEnd]
    } else {
        &[]
    }
}

/// Returns `true` only for exact lowercase inheritable property names recognized by `usvg`,
/// so mixed-case property names cannot clear an inherited paint server.
fn is_exact_lowercase_inheritable_prop(norm: &str) -> bool {
    matches!(
        norm,
        "fill" | "stroke" | "marker" | "marker-start" | "marker-mid" | "marker-end"
    )
}

fn direct_slot_for_name(name: &str) -> Option<DirectSlot> {
    let norm = normalize_css_prop_name(name);
    if norm.eq_ignore_ascii_case("mask") {
        Some(DirectSlot::Mask)
    } else if norm.eq_ignore_ascii_case("clip-path") {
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

struct CssRuleEntry {
    matcher: SubjectMatcher,
    effect: CssRuleEffect,
}

#[derive(Default)]
struct CssRuleIndex {
    seen: HashSet<(SubjectMatcher, CssRuleEffect)>,
    by_id: HashMap<String, Vec<CssRuleEntry>>,
    by_class: HashMap<String, Vec<CssRuleEntry>>,
    by_tag: HashMap<String, Vec<CssRuleEntry>>,
    wildcard: Vec<CssRuleEntry>,
}

impl CssRuleIndex {
    fn insert(
        &mut self,
        matcher: SubjectMatcher,
        effect: CssRuleEffect,
    ) -> Result<(), SvgFallbackReason> {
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
        out: &mut Vec<&'a CssRuleEffect>,
    ) -> Result<(), SvgFallbackReason> {
        let tag_lower = tag_name.to_ascii_lowercase();
        let mut check_bucket = |rules: &'a [CssRuleEntry]| -> Result<(), SvgFallbackReason> {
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

#[derive(Default)]
struct CssParseBudget {
    blocks: usize,
    selectors: usize,
    declarations: usize,
    rule_pairs: usize,
}

#[derive(Default)]
struct RefCollectCtx {
    refs: HashMap<NodeId, Vec<(NodeId, usize)>>,
    total_ref_edges: usize,
    total_css_matches: usize,
    use_mid_memo: HashMap<NodeId, usize>,
}

fn validate_svg_references<'a>(
    root: Node<'a, 'a>,
    id_map: &HashMap<&'a str, Node<'a, 'a>>,
) -> Result<HashMap<NodeId, String>, SvgFallbackReason> {
    let mut use_count = 0usize;
    let mut css_index = CssRuleIndex::default();
    let mut css_budget = CssParseBudget::default();
    let mut validated_styles: HashMap<NodeId, String> = HashMap::new();

    collect_uses_and_styles(
        root,
        0,
        id_map,
        &mut use_count,
        &mut css_index,
        &mut css_budget,
        &mut validated_styles,
    )?;

    let mut ctx = RefCollectCtx::default();
    let empty_inherited: [Vec<NodeId>; NUM_INHERITABLE_SLOTS] = Default::default();
    let empty_direct: [Vec<NodeId>; NUM_DIRECT_SLOTS] = Default::default();
    collect_node_references(
        root,
        id_map,
        &css_index,
        &empty_inherited,
        &empty_direct,
        0,
        &mut ctx,
    )?;

    let mut memo: HashMap<NodeId, (usize, usize, usize)> = HashMap::new();
    let mut visiting: HashSet<NodeId> = HashSet::new();
    let (expanded_nodes, _, _) =
        measure_node_weight(root, &ctx.refs, &mut memo, &mut visiting, 0, 0)?;
    if expanded_nodes > MAX_SVG_EXPANDED_NODES {
        return Err(SvgFallbackReason::UnsafeStructure);
    }
    Ok(validated_styles)
}

fn collect_uses_and_styles<'a>(
    node: Node<'a, 'a>,
    depth: usize,
    id_map: &HashMap<&'a str, Node<'a, 'a>>,
    use_count: &mut usize,
    css_index: &mut CssRuleIndex,
    css_budget: &mut CssParseBudget,
    validated_styles: &mut HashMap<NodeId, String>,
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
            parse_style_element_rules(&raw_css, id_map, css_budget, css_index)?
        {
            validated_styles.insert(node.id(), stripped_css);
        }
        return Ok(());
    }
    for child in node.children() {
        if child.is_element() {
            collect_uses_and_styles(
                child,
                depth + 1,
                id_map,
                use_count,
                css_index,
                css_budget,
                validated_styles,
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
) -> Result<(), SvgFallbackReason> {
    *total_ref_edges = total_ref_edges.saturating_add(1);
    if *total_ref_edges > MAX_SVG_EXPANDED_NODES {
        return Err(SvgFallbackReason::UnsafeStructure);
    }
    node_edges.push((target_id, multiplicity.max(1)));
    Ok(())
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
/// -> inline `style="..."`, tracking inheritable paint/marker properties and
/// direct-parent `mask`/`clip-path` inheritance.
fn collect_node_references<'a>(
    node: Node<'a, 'a>,
    id_map: &HashMap<&'a str, Node<'a, 'a>>,
    css_index: &CssRuleIndex,
    parent_inherited: &[Vec<NodeId>; NUM_INHERITABLE_SLOTS],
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
    let mut layer1_cleared = [false; NUM_INHERITABLE_SLOTS];
    let mut layer1_inherited = [false; NUM_INHERITABLE_SLOTS];
    let mut css_urls: [Vec<NodeId>; NUM_INHERITABLE_SLOTS] = Default::default();
    let mut css_important_url = [false; NUM_INHERITABLE_SLOTS];
    let mut css_inherited = [false; NUM_INHERITABLE_SLOTS];
    let mut css_important_inherit = [false; NUM_INHERITABLE_SLOTS];
    let mut style_urls: [Vec<NodeId>; NUM_INHERITABLE_SLOTS] = Default::default();
    let mut style_cleared = [false; NUM_INHERITABLE_SLOTS];
    let mut style_inherited = [false; NUM_INHERITABLE_SLOTS];
    let mut saw_invalid_decl_in_style = false;
    let mut self_direct: [Vec<NodeId>; NUM_DIRECT_SLOTS] = Default::default();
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

    // Layer 1: XML presentation attributes (defer inline `style` to Layer 3).
    let mut inline_style_raw: Option<&str> = None;
    for attr in node.attributes() {
        if attr.namespace().is_some() {
            continue;
        }
        let attr_name = attr.name();
        let attr_val = attr.value();
        if !is_allowed_attribute(local_name, attr_name, attr_val) {
            continue;
        }
        if attr_name == "style" {
            inline_style_raw = Some(attr_val);
            continue;
        }
        let sanitized_opt = if attribute_needs_css_check(attr_name, attr_val) {
            let Some(clean) = sanitize_css_attr(attr_val) else {
                continue;
            };
            Some(clean)
        } else {
            None
        };
        let val_str = sanitized_opt.as_deref().unwrap_or(attr_val);
        let trimmed = val_str.trim();
        let urls = if sanitized_opt.is_some() {
            extract_url_fragment_ids(val_str)
        } else {
            Vec::new()
        };

        let inh_slots = inheritable_slots_for_name(attr_name);
        if !inh_slots.is_empty() {
            if trimmed.eq_ignore_ascii_case("inherit") {
                for &slot in inh_slots {
                    layer1_inherited[slot as usize] = true;
                }
            } else if !urls.is_empty() {
                for &slot in inh_slots {
                    for frag in &urls {
                        if let Some(&target_node) = id_map.get(*frag) {
                            push_bounded_target(&mut layer1_urls[slot as usize], target_node.id())?;
                        }
                    }
                }
            } else if !trimmed.is_empty() && is_exact_lowercase_inheritable_prop(attr_name) {
                for &slot in inh_slots {
                    layer1_cleared[slot as usize] = true;
                }
            }
            continue;
        }

        if let Some(dslot) = direct_slot_for_name(attr_name) {
            let d_idx = dslot as usize;
            if trimmed.eq_ignore_ascii_case("inherit") {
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

    // Layer 2: Matching `<style>` CSS rules (using the deduplicated winning `id` only).
    let classes: Vec<&str> = node
        .attribute("class")
        .map(|raw| raw.split_ascii_whitespace().collect())
        .unwrap_or_default();
    let effective_id = node
        .attribute("id")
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
                    for &target_id in &parent_direct[d_idx] {
                        push_bounded_target(&mut self_direct[d_idx], target_id)?;
                    }
                }
                CssRefProp::AnyElement => {}
            },
        }
    }

    // Layer 3: Inline `style="..."` attribute (highest precedence except `!important` CSS).
    if let Some(attr_val) = inline_style_raw
        && let Some(stripped) = sanitize_inline_style(attr_val)
    {
        let mut saw_url_in_style = [false; NUM_INHERITABLE_SLOTS];
        let mut saw_inherit_in_style = [false; NUM_INHERITABLE_SLOTS];

        for decl in split_css_declarations(&stripped) {
            let trimmed_decl = decl.trim();
            if trimmed_decl.is_empty() {
                continue;
            }
            let Some((prop_raw, val_raw)) = trimmed_decl.split_once(':') else {
                saw_invalid_decl_in_style = true;
                for frag in extract_url_fragment_ids(trimmed_decl) {
                    if let Some(&target_node) = id_map.get(frag) {
                        extra_edges.push(target_node.id());
                    }
                }
                continue;
            };
            let decl_valid = is_simplecss_valid_declaration(prop_raw, val_raw);
            if !decl_valid {
                saw_invalid_decl_in_style = true;
            }
            let prop_norm = normalize_css_prop_name(prop_raw);
            let (val_clean, _) = split_css_important(val_raw);
            let urls = extract_url_fragment_ids(val_clean);

            let inh_slots = inheritable_slots_for_name(prop_norm);
            if !inh_slots.is_empty() {
                if val_clean.eq_ignore_ascii_case("inherit") {
                    for &slot in inh_slots {
                        let idx = slot as usize;
                        style_inherited[idx] = true;
                        saw_inherit_in_style[idx] = true;
                        style_cleared[idx] = false;
                    }
                } else if !urls.is_empty() {
                    for &slot in inh_slots {
                        let idx = slot as usize;
                        saw_url_in_style[idx] = true;
                        style_cleared[idx] = false;
                        for frag in &urls {
                            if let Some(&target_node) = id_map.get(*frag) {
                                push_bounded_target(&mut style_urls[idx], target_node.id())?;
                            }
                        }
                    }
                } else if !val_clean.is_empty()
                    && decl_valid
                    && !saw_invalid_decl_in_style
                    && is_exact_lowercase_inheritable_prop(prop_norm)
                {
                    for &slot in inh_slots {
                        let idx = slot as usize;
                        if !saw_url_in_style[idx] && !saw_inherit_in_style[idx] {
                            style_cleared[idx] = true;
                        }
                    }
                }
                continue;
            }

            if let Some(dslot) = direct_slot_for_name(prop_norm) {
                let d_idx = dslot as usize;
                if val_clean.eq_ignore_ascii_case("inherit") {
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

    // Combine cascade layers conservatively so our target sets are always a superset of `usvg`.
    let mut child_inherited: [Vec<NodeId>; NUM_INHERITABLE_SLOTS] = Default::default();
    let mut own_inheritable: [Vec<NodeId>; NUM_INHERITABLE_SLOTS] = Default::default();
    for idx in 0..NUM_INHERITABLE_SLOTS {
        let style_set_url = !style_urls[idx].is_empty();
        let layer1_set_url = !layer1_urls[idx].is_empty();
        let clean_style_override =
            !saw_invalid_decl_in_style && (style_cleared[idx] || style_set_url);

        let inherits_parent = if style_inherited[idx] || css_important_inherit[idx] {
            true
        } else if clean_style_override {
            false
        } else if css_inherited[idx] || layer1_inherited[idx] {
            true
        } else {
            !layer1_cleared[idx] && !layer1_set_url
        };

        if inherits_parent {
            for &target_id in &parent_inherited[idx] {
                push_bounded_target(&mut child_inherited[idx], target_id)?;
            }
        }

        let style_cleanly_replaces_lower = !saw_invalid_decl_in_style
            && (style_cleared[idx] || style_set_url || style_inherited[idx]);
        if !style_cleanly_replaces_lower {
            for &target_id in &layer1_urls[idx] {
                push_bounded_target(&mut child_inherited[idx], target_id)?;
                push_bounded_target(&mut own_inheritable[idx], target_id)?;
            }
        }
        if css_important_url[idx] || !style_cleanly_replaces_lower {
            for &target_id in &css_urls[idx] {
                push_bounded_target(&mut child_inherited[idx], target_id)?;
                push_bounded_target(&mut own_inheritable[idx], target_id)?;
            }
        }
        for &target_id in &style_urls[idx] {
            push_bounded_target(&mut child_inherited[idx], target_id)?;
            push_bounded_target(&mut own_inheritable[idx], target_id)?;
        }
    }

    let mid_slot_idx = InheritableSlot::MarkerMid as usize;
    let needs_mid_mult =
        receives_inherited_paint(local_name) && !child_inherited[mid_slot_idx].is_empty();
    let mid_mult = if needs_mid_mult {
        if let Some(target_node) = use_target_node {
            estimate_use_mid_count(target_node, id_map, &mut ctx.use_mid_memo)
        } else {
            estimate_marker_mid_count(node)
        }
    } else {
        1
    };

    if receives_inherited_paint(local_name) {
        for (idx, targets) in child_inherited.iter().enumerate() {
            let mult = if idx == mid_slot_idx { mid_mult } else { 1 };
            for &target_id in targets {
                push_ref_edge(&mut node_edges, target_id, mult, &mut ctx.total_ref_edges)?;
            }
        }
    } else if !is_non_rendering_element(local_name) {
        for targets in &own_inheritable {
            for &target_id in targets {
                push_ref_edge(&mut node_edges, target_id, 1, &mut ctx.total_ref_edges)?;
            }
        }
    }

    if !is_non_rendering_element(local_name) {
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
                &child_inherited,
                &self_direct,
                depth + 1,
                ctx,
            )?;
        }
    }
    Ok(())
}

/// Computes a conservative upper bound on the number of `marker-mid` instances
/// `usvg` will draw for `node` (at least 1 so cycle detection always stays active).
fn estimate_marker_mid_count(node: Node<'_, '_>) -> usize {
    match node.tag_name().name() {
        "line" => 1,
        "circle" | "ellipse" => 4,
        "rect" => {
            if node.attribute("rx").is_some() || node.attribute("ry").is_some() {
                20
            } else {
                4
            }
        }
        "polyline" | "polygon" => {
            let pts = node.attribute("points").unwrap_or("");
            let verts = count_svg_numbers(pts).saturating_div(2);
            let segments = if node.tag_name().name() == "polygon" {
                verts.saturating_add(1)
            } else {
                verts
            };
            segments.saturating_sub(2).max(1)
        }
        "path" => {
            let d = node.attribute("d").unwrap_or("");
            estimate_path_segments(d).saturating_sub(2).max(1)
        }
        _ => 1,
    }
}

/// Estimates the total `marker-mid` vertex multiplicity across all shapes reachable
/// through a `<use>` target subtree (memoized and capped at `MAX_SVG_EXPANDED_NODES + 1`).
fn estimate_use_mid_count<'a>(
    node: Node<'a, 'a>,
    id_map: &HashMap<&'a str, Node<'a, 'a>>,
    memo: &mut HashMap<NodeId, usize>,
) -> usize {
    let mut visiting = HashSet::new();
    estimate_use_mid_count_rec(node, id_map, memo, &mut visiting, 0).max(1)
}

fn estimate_use_mid_count_rec<'a>(
    node: Node<'a, 'a>,
    id_map: &HashMap<&'a str, Node<'a, 'a>>,
    memo: &mut HashMap<NodeId, usize>,
    visiting: &mut HashSet<NodeId>,
    depth: usize,
) -> usize {
    const CAP: usize = MAX_SVG_EXPANDED_NODES + 1;
    if depth > MAX_SVG_DEPTH || !is_kept_element(node) {
        return 0;
    }
    let node_id = node.id();
    if let Some(&cached) = memo.get(&node_id) {
        return cached;
    }
    if !visiting.insert(node_id) {
        return CAP;
    }

    let name = node.tag_name().name();
    let mut total = match name {
        "path" | "rect" | "circle" | "ellipse" | "line" | "polyline" | "polygon" => {
            estimate_marker_mid_count(node)
        }
        "use" => {
            if let Some(frag) = extract_href_fragment(node, Some(id_map))
                && let Some(&target) = id_map.get(frag)
            {
                estimate_use_mid_count_rec(target, id_map, memo, visiting, depth + 1)
            } else {
                0
            }
        }
        _ => 0,
    };

    for child in node.children() {
        if child.is_element() {
            total = total
                .saturating_add(estimate_use_mid_count_rec(
                    child,
                    id_map,
                    memo,
                    visiting,
                    depth + 1,
                ))
                .min(CAP);
        }
    }

    visiting.remove(&node_id);
    memo.insert(node_id, total);
    total
}

fn count_svg_numbers(s: &str) -> usize {
    let bytes = s.as_bytes();
    let mut i = 0usize;
    let mut count = 0usize;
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
        count = count.saturating_add(1);
    }
    count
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

/// Computes an upper bound on the number of path segments `usvg` creates for `d`
/// (including `Close` segments and arc-to-cubic subdivisions).
fn estimate_path_segments(d: &str) -> usize {
    let bytes = d.as_bytes();
    let mut i = 0usize;
    let mut segments = 0usize;
    while i < bytes.len() {
        while i < bytes.len() && !is_svg_path_cmd(bytes[i]) {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        let cmd = bytes[i];
        i += 1;
        let args_start = i;
        while i < bytes.len() && !is_svg_path_cmd(bytes[i]) {
            i += 1;
        }
        if matches!(cmd, b'Z' | b'z') {
            segments = segments.saturating_add(1);
            continue;
        }
        let nums = count_svg_numbers(&d[args_start..i]);
        let added = match cmd {
            b'H' | b'h' | b'V' | b'v' => nums,
            b'M' | b'm' | b'L' | b'l' | b'T' | b't' => nums.div_ceil(2),
            b'Q' | b'q' | b'S' | b's' => nums.div_ceil(4),
            b'C' | b'c' => nums.div_ceil(6),
            // Each arc consumes >=5 numeric tokens (even with glued flags) and yields <=4 cubics.
            b'A' | b'a' => nums,
            _ => 0,
        };
        segments = segments.saturating_add(added);
    }
    segments
}

/// Computes `(expanded_element_count, max_subtree_height, max_marker_depth)` for
/// `node` across DOM children and all resolved `href`/`url(#id)` references in
/// `O(V + E)` time via memoization.
fn measure_node_weight(
    node: Node<'_, '_>,
    refs: &HashMap<NodeId, Vec<(NodeId, usize)>>,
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

    let mut weight = 1usize;
    let mut max_height = 0usize;
    let mut max_sub_marker_depth = 0usize;

    if let Some(targets) = refs.get(&node_id) {
        let doc = node.document();
        for &(target_id, mult) in targets {
            if let Some(target_node) = doc.get_node(target_id) {
                let (nested_weight, nested_height, nested_marker_depth) = measure_node_weight(
                    target_node,
                    refs,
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
            let (child_weight, child_height, child_marker_depth) =
                measure_node_weight(child, refs, memo, visiting, depth + 1, next_marker_depth)?;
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

fn validate_and_extract_svg_size(
    root: Node<'_, '_>,
) -> Result<Option<(f32, f32)>, SvgFallbackReason> {
    let view_box = match root.attribute("viewBox") {
        Some(raw) => Some(parse_view_box(raw)?),
        None => None,
    };
    let width = match root.attribute("width") {
        Some(raw) => Some(parse_svg_length(raw)?),
        None => None,
    };
    let height = match root.attribute("height") {
        Some(raw) => Some(parse_svg_length(raw)?),
        None => None,
    };

    match (width, height) {
        (Some(SvgLen::Absolute(w)), Some(SvgLen::Absolute(h))) => Ok(Some((w, h))),
        _ => Ok(view_box),
    }
}

enum SvgLen {
    Absolute(f32),
    Percent,
}

fn parse_view_box(raw: &str) -> Result<(f32, f32), SvgFallbackReason> {
    let parts: Vec<&str> = raw
        .split(|c: char| c.is_ascii_whitespace() || c == ',')
        .filter(|s| !s.is_empty())
        .collect();
    if parts.len() != 4 {
        return Err(SvgFallbackReason::OversizedDimensions);
    }
    let min_x: f32 = parts[0]
        .parse()
        .map_err(|_| SvgFallbackReason::OversizedDimensions)?;
    let min_y: f32 = parts[1]
        .parse()
        .map_err(|_| SvgFallbackReason::OversizedDimensions)?;
    let w: f32 = parts[2]
        .parse()
        .map_err(|_| SvgFallbackReason::OversizedDimensions)?;
    let h: f32 = parts[3]
        .parse()
        .map_err(|_| SvgFallbackReason::OversizedDimensions)?;
    if !min_x.is_finite()
        || !min_y.is_finite()
        || !w.is_finite()
        || !h.is_finite()
        || w <= 0.0
        || h <= 0.0
        || w > MAX_SVG_DIMENSION
        || h > MAX_SVG_DIMENSION
    {
        return Err(SvgFallbackReason::OversizedDimensions);
    }
    Ok((w, h))
}

fn parse_svg_length(raw: &str) -> Result<SvgLen, SvgFallbackReason> {
    let trimmed = raw.trim();
    if let Some(pct) = trimmed.strip_suffix('%') {
        let value: f32 = pct
            .trim()
            .parse()
            .map_err(|_| SvgFallbackReason::OversizedDimensions)?;
        if !value.is_finite() || value <= 0.0 || value > 1_000.0 {
            return Err(SvgFallbackReason::OversizedDimensions);
        }
        return Ok(SvgLen::Percent);
    }

    let (numeric, unit_suffix) = ["px", "pt", "pc", "cm", "mm", "in", "em", "rem", "ex", "ch"]
        .iter()
        .copied()
        .find_map(|u| {
            let split = trimmed.len().checked_sub(u.len())?;
            if split == 0 {
                return None;
            }
            let tail = trimmed.get(split..)?;
            tail.eq_ignore_ascii_case(u)
                .then_some((trimmed.get(..split)?, Some(u)))
        })
        .unwrap_or((trimmed, None));
    let value: f32 = numeric
        .trim()
        .parse()
        .map_err(|_| SvgFallbackReason::OversizedDimensions)?;
    if !value.is_finite() || value <= 0.0 || value > MAX_SVG_DIMENSION {
        return Err(SvgFallbackReason::OversizedDimensions);
    }
    let px_value = match unit_suffix {
        Some(u) if u.eq_ignore_ascii_case("pt") => value * (96.0 / 72.0),
        Some(u) if u.eq_ignore_ascii_case("pc") => value * 16.0,
        Some(u) if u.eq_ignore_ascii_case("in") => value * 96.0,
        Some(u) if u.eq_ignore_ascii_case("cm") => value * (96.0 / 2.54),
        Some(u) if u.eq_ignore_ascii_case("mm") => value * (96.0 / 25.4),
        Some(u) if u.eq_ignore_ascii_case("em") || u.eq_ignore_ascii_case("rem") => value * 16.0,
        _ => value,
    };
    if !px_value.is_finite() || px_value <= 0.0 || px_value > MAX_SVG_DIMENSION {
        return Err(SvgFallbackReason::OversizedDimensions);
    }
    Ok(SvgLen::Absolute(px_value))
}

/// Sanitizes an inline `style="..."` attribute value, returning comment-stripped
/// validated CSS or `None` if unsafe or structurally malformed.
fn sanitize_inline_style(raw: &str) -> Option<String> {
    let stripped = strip_css_comments(raw, false)?;
    is_safe_css_stripped(&stripped).then_some(stripped)
}

/// Sanitizes a CSS-checked presentation attribute value (such as `fill="url(#g)"`),
/// returning comment-stripped validated text or `None` if unsafe or malformed.
fn sanitize_css_attr(raw: &str) -> Option<String> {
    let stripped = strip_css_comments(raw, false)?;
    is_safe_css_stripped(&stripped).then_some(stripped)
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
        let inner = rest[..close_rel].trim();
        let unquoted = strip_matching_quotes(inner);
        if !is_safe_fragment_ref(unquoted) {
            return false;
        }
        search_from = start + close_rel + 1;
    }
    true
}

fn strip_matching_quotes(inner: &str) -> &str {
    if let Some(s) = inner.strip_prefix('"').and_then(|s| s.strip_suffix('"')) {
        s.trim()
    } else if let Some(s) = inner.strip_prefix('\'').and_then(|s| s.strip_suffix('\'')) {
        s.trim()
    } else {
        inner
    }
}

/// Splits an optional trailing `!important` priority suffix from a CSS value.
fn split_css_important(val_raw: &str) -> (&str, bool) {
    let trimmed = val_raw.trim();
    if let Some(prefix_len) = trimmed.len().checked_sub("important".len())
        && let Some(tail) = trimmed.get(prefix_len..)
        && tail.eq_ignore_ascii_case("important")
        && let Some(before_word) = trimmed.get(..prefix_len)
        && let Some(before_bang) = before_word.trim_end().strip_suffix('!')
    {
        return (before_bang.trim_end(), true);
    }
    (trimmed, false)
}

fn is_simplecss_name_start(ch: char) -> bool {
    matches!(ch, '_' | 'a'..='z' | 'A'..='Z') || (ch as u32) > 237
}

fn is_simplecss_name_char(ch: char) -> bool {
    matches!(ch, '_' | 'a'..='z' | 'A'..='Z' | '0'..='9' | '-') || (ch as u32) > 237
}

fn consume_simplecss_ident(s: &str, mut pos: usize) -> Option<usize> {
    let bytes = s.as_bytes();
    let start = pos;
    if bytes.get(pos) == Some(&b'-') {
        pos += 1;
    }
    let mut chars = s.get(pos..)?.chars();
    let first = chars.next()?;
    if !is_simplecss_name_start(first) {
        return None;
    }
    pos += first.len_utf8();
    for ch in chars {
        if is_simplecss_name_char(ch) {
            pos += ch.len_utf8();
        } else {
            break;
        }
    }
    (pos > start).then_some(pos)
}

fn skip_simplecss_spaces(bytes: &[u8], mut pos: usize) -> usize {
    while let Some(&b) = bytes.get(pos) {
        if matches!(b, b' ' | b'\t' | b'\n' | b'\r' | b'\x0C') {
            pos += 1;
        } else {
            break;
        }
    }
    pos
}

/// Returns `true` iff `(prop_raw, val_raw)` would be accepted without error by
/// `simplecss::consume_declaration` (matching its exact ident, term, and
/// case-sensitive `!important` grammar so malformed inline declarations cannot
/// falsely clear inherited paints).
fn is_simplecss_valid_declaration(prop_raw: &str, val_raw: &str) -> bool {
    let prop = normalize_css_prop_name(prop_raw);
    let Some(prop_end) = consume_simplecss_ident(prop, 0) else {
        return false;
    };
    if prop_end != prop.len() {
        return false;
    }

    let trimmed_val = val_raw.trim();
    // `simplecss` only recognizes exact lowercase `important`.
    let value_part = if let Some(prefix_len) = trimmed_val.len().checked_sub("important".len())
        && trimmed_val.get(prefix_len..) == Some("important")
        && let Some(before_word) = trimmed_val.get(..prefix_len)
        && let Some(before_bang) = before_word.trim_end().strip_suffix('!')
    {
        before_bang.trim_end()
    } else {
        trimmed_val
    };
    if value_part.is_empty() {
        return false;
    }

    let bytes = value_part.as_bytes();
    let mut pos = skip_simplecss_spaces(bytes, 0);
    let mut terms = 0usize;
    while pos < bytes.len() {
        let b = bytes[pos];
        match b {
            b'#' => {
                pos += 1;
                if let Some(next_pos) = consume_simplecss_ident(value_part, pos) {
                    pos = next_pos;
                } else {
                    while let Some(&c) = bytes.get(pos) {
                        if c.is_ascii_hexdigit() {
                            pos += 1;
                        } else {
                            break;
                        }
                    }
                }
            }
            b'+' | b'-' | b'0'..=b'9' | b'.' => {
                pos += 1;
                while let Some(&c) = bytes.get(pos) {
                    if c.is_ascii_digit() {
                        pos += 1;
                    } else {
                        break;
                    }
                }
                if bytes.get(pos) == Some(&b'.') {
                    pos += 1;
                    while let Some(&c) = bytes.get(pos) {
                        if c.is_ascii_digit() {
                            pos += 1;
                        } else {
                            break;
                        }
                    }
                }
                if bytes.get(pos) == Some(&b'%') {
                    pos += 1;
                } else if let Some(next_pos) = consume_simplecss_ident(value_part, pos) {
                    pos = next_pos;
                }
            }
            b'\'' | b'"' => {
                pos += 1;
                let mut closed = false;
                while let Some(&c) = bytes.get(pos) {
                    pos += 1;
                    if c == b {
                        closed = true;
                        break;
                    }
                }
                if !closed {
                    return false;
                }
            }
            b',' => {
                pos += 1;
            }
            _ => {
                let Some(next_pos) = consume_simplecss_ident(value_part, pos) else {
                    return false;
                };
                pos = next_pos;
                if bytes.get(pos) == Some(&b'(') {
                    pos += 1;
                    while let Some(&c) = bytes.get(pos) {
                        if c == b')' {
                            break;
                        }
                        pos += 1;
                    }
                    if bytes.get(pos) != Some(&b')') {
                        return false;
                    }
                    pos += 1;
                }
            }
        }
        terms += 1;
        pos = skip_simplecss_spaces(bytes, pos);
    }
    terms > 0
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
        let unquoted = strip_matching_quotes(inner);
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
    css_index: &mut CssRuleIndex,
) -> Result<Option<String>, SvgFallbackReason> {
    let Some(stripped) = sanitize_stylesheet_css(raw) else {
        return Ok(None);
    };
    if !parse_css_block_rules(&stripped, 0, id_map, budget, css_index)? {
        return Ok(None);
    }
    Ok(Some(stripped))
}

fn is_valid_at_rule_prelude(trimmed_prelude: &str) -> bool {
    let Some(after_at) = trimmed_prelude.strip_prefix('@') else {
        return false;
    };
    consume_simplecss_ident(after_at, 0).is_some()
}

fn parse_css_block_rules<'a>(
    css: &str,
    depth: usize,
    id_map: &HashMap<&'a str, Node<'a, 'a>>,
    budget: &mut CssParseBudget,
    css_index: &mut CssRuleIndex,
) -> Result<bool, SvgFallbackReason> {
    if depth > MAX_CSS_NESTING_DEPTH {
        return Ok(false);
    }
    let Some((blocks, statements, trailing)) = split_css_top_level_rules(css) else {
        return Ok(false);
    };
    for stmt in statements {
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

        let trimmed_prelude = prelude.trim();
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
            if !parse_css_block_rules(body, depth + 1, id_map, budget, css_index)? {
                return Ok(false);
            }
            continue;
        }

        if css_has_top_level_brace(body) {
            // Conservatively attach nested CSS rule url(#id) refs to all elements.
            let mut seen_nested: HashSet<&str> = HashSet::new();
            for frag in extract_url_fragment_ids(body) {
                if !seen_nested.insert(frag) {
                    continue;
                }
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
            continue;
        }

        let mut seen_effects: HashSet<CssRuleEffect> = HashSet::new();
        let mut unique_effects: Vec<CssRuleEffect> = Vec::new();
        let mut push_effect = |effect: CssRuleEffect| {
            if seen_effects.insert(effect.clone()) {
                unique_effects.push(effect);
            }
        };

        for decl in split_css_declarations(body) {
            let trimmed_decl = decl.trim();
            if trimmed_decl.is_empty() {
                continue;
            }
            budget.declarations = budget.declarations.saturating_add(1);
            if budget.declarations > MAX_CSS_DECLARATIONS {
                return Err(SvgFallbackReason::UnsafeStructure);
            }
            let Some((prop_raw, val_raw)) = trimmed_decl.split_once(':') else {
                for frag in extract_url_fragment_ids(trimmed_decl) {
                    push_effect(CssRuleEffect::Url {
                        target_id: frag.to_owned(),
                        prop: CssRefProp::AnyElement,
                        important: false,
                    });
                }
                continue;
            };
            let prop_norm = normalize_css_prop_name(prop_raw);
            let (val_clean, important) = split_css_important(val_raw);
            let urls = extract_url_fragment_ids(val_clean);

            let inh_slots = inheritable_slots_for_name(prop_norm);
            if !inh_slots.is_empty() {
                if val_clean.eq_ignore_ascii_case("inherit") {
                    for &slot in inh_slots {
                        push_effect(CssRuleEffect::Inherit {
                            prop: CssRefProp::Inheritable(slot),
                            important,
                        });
                    }
                }
                for frag in urls {
                    for &slot in inh_slots {
                        push_effect(CssRuleEffect::Url {
                            target_id: frag.to_owned(),
                            prop: CssRefProp::Inheritable(slot),
                            important,
                        });
                    }
                }
                continue;
            }

            if let Some(dslot) = direct_slot_for_name(prop_norm) {
                if val_clean.eq_ignore_ascii_case("inherit") {
                    push_effect(CssRuleEffect::Inherit {
                        prop: CssRefProp::Direct(dslot),
                        important,
                    });
                }
                for frag in urls {
                    push_effect(CssRuleEffect::Url {
                        target_id: frag.to_owned(),
                        prop: CssRefProp::Direct(dslot),
                        important,
                    });
                }
                continue;
            }

            for frag in urls {
                push_effect(CssRuleEffect::Url {
                    target_id: frag.to_owned(),
                    prop: CssRefProp::AnyElement,
                    important,
                });
            }
        }

        let Some(selectors) = split_css_selectors(trimmed_prelude, budget)? else {
            return Ok(false);
        };
        if unique_effects.is_empty() {
            continue;
        }

        if selectors.is_empty() {
            budget.rule_pairs = budget.rule_pairs.saturating_add(unique_effects.len());
            if budget.rule_pairs > MAX_CSS_RULE_ENTRIES {
                return Err(SvgFallbackReason::UnsafeStructure);
            }
            for effect in unique_effects {
                let keep = match &effect {
                    CssRuleEffect::Url { target_id, .. } => id_map.contains_key(target_id.as_str()),
                    CssRuleEffect::Inherit { .. } => true,
                };
                if keep {
                    css_index.insert(SubjectMatcher::default(), effect)?;
                }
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

        let product = unique_matchers.len().saturating_mul(unique_effects.len());
        budget.rule_pairs = budget.rule_pairs.saturating_add(product);
        if budget.rule_pairs > MAX_CSS_RULE_ENTRIES {
            return Err(SvgFallbackReason::UnsafeStructure);
        }

        for matcher in unique_matchers {
            for effect in &unique_effects {
                let keep = match effect {
                    CssRuleEffect::Url { target_id, .. } => id_map.contains_key(target_id.as_str()),
                    CssRuleEffect::Inherit { .. } => true,
                };
                if keep {
                    css_index.insert(matcher.clone(), effect.clone())?;
                }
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

fn split_css_declarations(block: &str) -> Vec<&str> {
    split_css_outside_delims(block, b';')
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
            b',' if paren_depth == 0 && bracket_depth == 0 => {
                let Some(slice) = prelude.get(start..i) else {
                    return Ok(None);
                };
                let piece = slice.trim();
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
    let last = tail.trim();
    if !last.is_empty() {
        budget.selectors = budget.selectors.saturating_add(1);
        if budget.selectors > MAX_CSS_SELECTORS {
            return Err(SvgFallbackReason::UnsafeStructure);
        }
        out.push(last);
    }
    Ok(Some(out))
}

fn split_css_outside_delims(input: &str, delim: u8) -> Vec<&str> {
    let mut quote: Option<u8> = None;
    let mut paren_depth = 0usize;
    let mut bracket_depth = 0usize;
    let mut out = Vec::new();
    let mut start = 0usize;
    for (i, b) in input.bytes().enumerate() {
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
            ch if ch == delim && paren_depth == 0 && bracket_depth == 0 => {
                if let Some(piece) = input.get(start..i) {
                    out.push(piece);
                }
                start = i + 1;
            }
            _ => {}
        }
    }
    if let Some(last) = input.get(start..) {
        out.push(last);
    }
    out
}

fn is_css_ident_char(ch: char) -> bool {
    ch.is_alphanumeric() || ch == '-' || ch == '_'
}

/// Conservatively parses the subject (rightmost) compound selector so matching
/// is always a superset of actual CSS selector matches (ignoring ancestor
/// combinators, attribute selectors, and pseudo-classes/pseudo-elements).
fn parse_subject_matcher(selector: &str) -> SubjectMatcher {
    let trimmed = selector.trim();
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
                    if is_css_ident_char(c) {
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
                    if is_css_ident_char(c) {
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
                    if is_css_ident_char(c) {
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
            c if c.is_alphabetic() || c == '_' || c == '-' => {
                let mut ident = String::new();
                ident.push(c);
                while let Some(&(_, next_c)) = chars.peek() {
                    if is_css_ident_char(next_c) {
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
            c if c.is_whitespace() => {}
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
    validated_styles: &HashMap<NodeId, String>,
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
                let Some(css) = validated_styles.get(&node.id()) else {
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
                        if !is_allowed_attribute(local_name, attr_name, attr.value()) {
                            continue;
                        }
                        if attr_name == "style" {
                            if let Some(clean_style) = sanitize_inline_style(attr.value()) {
                                push_xml_attr(out, "style", &clean_style);
                            }
                            continue;
                        }
                        if attribute_needs_css_check(attr_name, attr.value()) {
                            if let Some(clean_val) = sanitize_css_attr(attr.value()) {
                                push_xml_attr(out, attr_name, &clean_val);
                            }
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
                        if attr_name == "space"
                            && matches!(attr.value().trim(), "default" | "preserve")
                        {
                            push_xml_attr(out, "xml:space", attr.value().trim());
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
                        validated_styles,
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
}
