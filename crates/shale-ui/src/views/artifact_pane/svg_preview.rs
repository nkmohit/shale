//! Native, sanitized SVG artifact preview rasterization via GPUI's `SvgRenderer`.
//!
//! GPUI's built-in `SvgRenderer` uses `usvg::Options::default()`, whose default
//! image href resolver can read local files referenced by `<image href="...">`.
//! Every SVG artifact therefore passes through [`sanitize_svg_for_preview`] first:
//! it parses strictly with `roxmltree` (DTDs disabled, node/depth/use bounds
//! enforced), strips scripts, event handlers, foreign namespaces, `<image>`/`<feImage>`,
//! processing instructions, comments, external `href`/`xlink:href`, and unsafe CSS
//! `url(...)`/`@import` rules, validates dimensions, and re-serializes canonical XML
//! before handing bytes to `SvgRenderer` on a background thread.

use std::collections::hash_map::DefaultHasher;
use std::collections::{HashMap, HashSet, VecDeque};
use std::hash::{Hash, Hasher};
use std::sync::Arc;

use gpui_kit::{DevicePixels, RenderImage, SvgRenderer, SvgSize, size};
use roxmltree::{Document, Node, NodeType, ParsingOptions};
use shale_core::MessageId;

/// Maximum raw SVG artifact size accepted for native preview (1 MiB).
pub(crate) const MAX_SVG_PREVIEW_BYTES: usize = 1024 * 1024;

/// Maximum XML nodes permitted by `roxmltree` when parsing an untrusted SVG.
const MAX_SVG_NODES: u32 = 10_000;

/// Maximum element nesting depth allowed during validation and serialization.
const MAX_SVG_DEPTH: usize = 64;

/// Maximum `<use>` elements allowed in a single SVG preview.
const MAX_SVG_USE_ELEMENTS: usize = 64;

/// Maximum expanded `<use>` weight allowed (defends against SVG billion-laughs).
const MAX_SVG_USE_EXPANSION: usize = 512;

/// Maximum numeric `width`, `height`, or `viewBox` side length accepted.
const MAX_SVG_DIMENSION: f32 = 16_384.0;

/// Maximum Gaussian blur `stdDeviation` accepted in filter primitives.
const MAX_SVG_STD_DEVIATION: f32 = 200.0;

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

    /// Inserts `state`, returning any evicted GPU image so the caller can drop it.
    pub(crate) fn insert(
        &mut self,
        key: SvgPreviewKey,
        state: SvgPreviewState,
    ) -> Option<Arc<RenderImage>> {
        self.entries.retain(|(k, _)| *k != key);
        self.entries.push_back((key, state));
        if self.entries.len() <= MAX_CACHED_SVG_PREVIEWS {
            return None;
        }
        match self.entries.pop_front() {
            Some((_, SvgPreviewState::Ready(image))) => Some(image),
            _ => None,
        }
    }
}

/// Sanitizes untrusted SVG text and computes bounded raster dimensions.
///
/// Rejects inputs larger than [`MAX_SVG_PREVIEW_BYTES`], malformed XML, DTDs/entities,
/// non-`<svg>` roots, invalid or oversized dimensions, excessive nesting/node counts,
/// and `<use>` cycles or expansion bombs. Strips active/external constructs while
/// preserving safe vector geometry.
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
    validate_use_expansion(root, &id_map)?;

    let max_output_bytes = MAX_SVG_PREVIEW_BYTES.saturating_mul(2);
    let mut xml = String::with_capacity(trimmed.len().min(64 * 1024) + 64);
    serialize_node(root, 0, true, &id_map, max_output_bytes, &mut xml)?;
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

fn is_blocked_element(local_name: &str) -> bool {
    let lower = local_name.to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "script"
            | "foreignobject"
            | "iframe"
            | "object"
            | "embed"
            | "audio"
            | "video"
            | "image"
            | "feimage"
            | "animate"
            | "animatemotion"
            | "animatetransform"
            | "set"
            | "discard"
            | "mpath"
            | "handler"
            | "listener"
    )
}

fn is_blocked_attribute(local_name: &str) -> bool {
    let lower = local_name.to_ascii_lowercase();
    lower.starts_with("on")
        || matches!(
            lower.as_str(),
            "src"
                | "action"
                | "formaction"
                | "background"
                | "poster"
                | "ping"
                | "data"
                | "codebase"
                | "manifest"
        )
}

fn is_safe_fragment_ref(value: &str) -> bool {
    let Some(id) = value.strip_prefix('#') else {
        return false;
    };
    !id.is_empty()
        && id.len() <= MAX_FRAGMENT_ID_LEN
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

fn is_href_attr(local_name: &str) -> bool {
    local_name.eq_ignore_ascii_case("href")
}

fn extract_use_fragment<'a>(node: Node<'a, 'a>) -> Option<&'a str> {
    node.attributes()
        .find(|attr| is_href_attr(attr.name()) && matches!(attr.namespace(), None | Some(XLINK_NS)))
        .and_then(|attr| {
            let trimmed = attr.value().trim();
            if is_safe_fragment_ref(trimmed) {
                trimmed.strip_prefix('#')
            } else {
                None
            }
        })
}

fn collect_id_nodes<'a>(
    root: Node<'a, 'a>,
) -> Result<HashMap<&'a str, Node<'a, 'a>>, SvgFallbackReason> {
    let mut map = HashMap::new();
    let mut stack = vec![(root, 0usize)];
    while let Some((node, depth)) = stack.pop() {
        if depth > MAX_SVG_DEPTH {
            return Err(SvgFallbackReason::UnsafeStructure);
        }
        if node.is_element()
            && is_allowed_svg_namespace(node.tag_name().namespace())
            && !is_blocked_element(node.tag_name().name())
        {
            if let Some(id) = node.attribute("id")
                && !id.is_empty()
            {
                map.entry(id).or_insert(node);
            }
            for child in node.children() {
                if child.is_element() {
                    stack.push((child, depth + 1));
                }
            }
        }
    }
    Ok(map)
}

fn validate_use_expansion<'a>(
    root: Node<'a, 'a>,
    id_map: &HashMap<&'a str, Node<'a, 'a>>,
) -> Result<(), SvgFallbackReason> {
    let mut use_count = 0usize;
    let mut stack = vec![root];
    let mut targets = Vec::new();
    while let Some(node) = stack.pop() {
        if !node.is_element()
            || !is_allowed_svg_namespace(node.tag_name().namespace())
            || is_blocked_element(node.tag_name().name())
        {
            continue;
        }
        if node.tag_name().name().eq_ignore_ascii_case("use") {
            use_count += 1;
            if use_count > MAX_SVG_USE_ELEMENTS {
                return Err(SvgFallbackReason::UnsafeStructure);
            }
            if let Some(target_id) = extract_use_fragment(node) {
                targets.push(target_id);
            }
        }
        for child in node.children() {
            if child.is_element() {
                stack.push(child);
            }
        }
    }

    let mut memo: HashMap<&'a str, usize> = HashMap::new();
    let mut visiting: HashSet<&'a str> = HashSet::new();
    let mut total_weight = 0usize;
    for target_id in targets {
        let weight = measure_referenced_weight(target_id, id_map, &mut memo, &mut visiting, 0)?;
        total_weight = total_weight.saturating_add(weight);
        if total_weight > MAX_SVG_USE_EXPANSION {
            return Err(SvgFallbackReason::UnsafeStructure);
        }
    }
    Ok(())
}

fn measure_referenced_weight<'a>(
    id: &'a str,
    id_map: &HashMap<&'a str, Node<'a, 'a>>,
    memo: &mut HashMap<&'a str, usize>,
    visiting: &mut HashSet<&'a str>,
    depth: usize,
) -> Result<usize, SvgFallbackReason> {
    if depth > MAX_SVG_DEPTH {
        return Err(SvgFallbackReason::UnsafeStructure);
    }
    if let Some(&cached) = memo.get(id) {
        return Ok(cached);
    }
    let Some(&node) = id_map.get(id) else {
        return Ok(0);
    };
    if !visiting.insert(id) {
        return Err(SvgFallbackReason::UnsafeStructure);
    }

    let mut weight = 1usize;
    let mut stack = vec![node];
    while let Some(cur) = stack.pop() {
        if !cur.is_element()
            || !is_allowed_svg_namespace(cur.tag_name().namespace())
            || is_blocked_element(cur.tag_name().name())
        {
            continue;
        }
        if cur.tag_name().name().eq_ignore_ascii_case("use")
            && let Some(nested_id) = extract_use_fragment(cur)
        {
            let nested = measure_referenced_weight(nested_id, id_map, memo, visiting, depth + 1)?;
            weight = weight.saturating_add(nested);
            if weight > MAX_SVG_USE_EXPANSION {
                visiting.remove(id);
                return Err(SvgFallbackReason::UnsafeStructure);
            }
        }
        for child in cur.children() {
            if child.is_element() {
                stack.push(child);
            }
        }
    }

    visiting.remove(id);
    memo.insert(id, weight);
    Ok(weight)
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

    let unit_suffix = ["px", "pt", "pc", "cm", "mm", "in", "em", "rem", "ex", "ch"]
        .iter()
        .find(|u| {
            trimmed.len() > u.len() && trimmed[trimmed.len() - u.len()..].eq_ignore_ascii_case(u)
        })
        .copied();
    let numeric = match unit_suffix {
        Some(unit) => &trimmed[..trimmed.len() - unit.len()],
        None => trimmed,
    };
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

fn is_safe_std_deviation(raw: &str) -> bool {
    let parts: Vec<&str> = raw
        .split(|c: char| c.is_ascii_whitespace() || c == ',')
        .filter(|s| !s.is_empty())
        .collect();
    if parts.is_empty() || parts.len() > 2 {
        return false;
    }
    parts.into_iter().all(|part| {
        part.parse::<f32>()
            .is_ok_and(|v| v.is_finite() && (0.0..=MAX_SVG_STD_DEVIATION).contains(&v))
    })
}

/// Validates CSS text in `<style>` elements and presentation attributes, blocking
/// escapes, external imports/fonts, schemes, and any non-fragment `url(...)`.
fn is_safe_css(raw: &str) -> bool {
    let Some(stripped) = strip_css_comments(raw) else {
        return false;
    };
    if stripped.contains('\\') {
        return false;
    }
    let lower = stripped.to_ascii_lowercase();
    for forbidden in [
        "@import",
        "@font-face",
        "expression(",
        "image-set(",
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
        let unquoted = if let Some(s) = inner.strip_prefix('"').and_then(|s| s.strip_suffix('"')) {
            s.trim()
        } else if let Some(s) = inner.strip_prefix('\'').and_then(|s| s.strip_suffix('\'')) {
            s.trim()
        } else {
            inner
        };
        if !is_safe_fragment_ref(unquoted) {
            return false;
        }
        search_from = start + close_rel + 1;
    }
    true
}

fn strip_css_comments(input: &str) -> Option<String> {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(open) = rest.find("/*") {
        out.push_str(&rest[..open]);
        let after_open = rest.get(open + 2..)?;
        let close = after_open.find("*/")?;
        rest = after_open.get(close + 2..)?;
        out.push(' ');
    }
    out.push_str(rest);
    Some(out)
}

fn attribute_needs_css_check(local_name: &str, value: &str) -> bool {
    if local_name.eq_ignore_ascii_case("style") {
        return true;
    }
    if matches!(
        local_name.to_ascii_lowercase().as_str(),
        "d" | "points" | "transform" | "id" | "class" | "viewbox"
    ) {
        return false;
    }
    let lower = value.to_ascii_lowercase();
    lower.contains("url(")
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
            let local_name = node.tag_name().name();
            if !is_allowed_svg_namespace(node.tag_name().namespace())
                || is_blocked_element(local_name)
            {
                return Ok(());
            }
            if local_name.eq_ignore_ascii_case("use") {
                let Some(target) = extract_use_fragment(node) else {
                    return Ok(());
                };
                if !id_map.contains_key(target) {
                    return Ok(());
                }
            }
            if local_name.eq_ignore_ascii_case("style") {
                let css: String = node
                    .children()
                    .filter(|c| c.node_type() == NodeType::Text)
                    .filter_map(|c| c.text())
                    .collect();
                if !is_safe_css(&css) {
                    return Ok(());
                }
            }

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
                if is_blocked_attribute(attr_name) {
                    continue;
                }
                match attr_ns {
                    None => {
                        if is_href_attr(attr_name) {
                            let val = attr.value().trim();
                            if !emitted_href && is_safe_fragment_ref(val) {
                                push_xml_attr(out, "href", val);
                                emitted_href = true;
                            }
                            continue;
                        }
                        if attr_name.eq_ignore_ascii_case("stdDeviation")
                            && !is_safe_std_deviation(attr.value())
                        {
                            continue;
                        }
                        if attribute_needs_css_check(attr_name, attr.value())
                            && !is_safe_css(attr.value())
                        {
                            continue;
                        }
                        push_xml_attr(out, attr_name, attr.value());
                    }
                    Some(XLINK_NS) => {
                        if is_href_attr(attr_name) {
                            let val = attr.value().trim();
                            if !emitted_href && is_safe_fragment_ref(val) {
                                push_xml_attr(out, "href", val);
                                emitted_href = true;
                            }
                        }
                    }
                    Some(XML_NS) => {
                        // Allow xml:space only; explicitly drop xml:base.
                        if attr_name.eq_ignore_ascii_case("space") {
                            push_xml_attr(out, "xml:space", attr.value());
                        }
                    }
                    Some(_) => {}
                }
            }

            out.push('>');
            for child in node.children() {
                serialize_node(child, depth + 1, false, id_map, max_output_bytes, out)?;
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
        assert_eq!(evicted_count, 2);
    }
}
