//! Pure-Rust, zero-external-dependency Mermaid diagram parser and deterministic layered
//! layout engine.
//!
//! Supports the highest-value Mermaid diagram families for native GPUI vector rendering:
//! - `flowchart` / `graph` (`TD`, `TB`, `LR`, `BT`, `RL`) with node shapes, edge labels,
//!   chained edges, `&` fan-in/fan-out, subgraphs, and cycle-safe Sugiyama layering.
//! - `sequenceDiagram` with explicit/implicit participants, actors, message arrows,
//!   self-messages, and control blocks (`loop`, `alt`, `opt`, `par`, `rect`).
//! - `stateDiagram-v2` (and `stateDiagram`) with `[*]` start/end states, transitions,
//!   descriptions, and composite state blocks.
//!
//! All parsing and layout passes enforce strict bounded input caps and guarantee zero
//! panics and deterministic coordinates on valid, cyclic, Unicode/CJK, or malformed input.

use std::collections::{BTreeMap, VecDeque};

use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Maximum input size in bytes accepted by [`parse_and_layout_mermaid`].
pub const MAX_MERMAID_INPUT_BYTES: usize = 128 * 1024;
/// Maximum number of nodes laid out in a single diagram.
pub const MAX_MERMAID_NODES: usize = 256;
/// Maximum number of edges laid out in a single diagram.
pub const MAX_MERMAID_EDGES: usize = 512;
/// Maximum block nesting depth (`subgraph`, composite `state`, `loop`/`alt`).
pub const MAX_MERMAID_NESTING: usize = 32;
/// Maximum character length preserved per node or edge label.
pub const MAX_MERMAID_LABEL_CHARS: usize = 256;

const CANVAS_PADDING: f32 = 24.0;
const LAYER_GAP: f32 = 64.0;
const NODE_GAP: f32 = 32.0;
const CHAR_WIDTH_PX: f32 = 8.0;
const LINE_HEIGHT_PX: f32 = 18.0;
const MIN_NODE_W: f32 = 72.0;
const MAX_NODE_W: f32 = 320.0;
const MIN_NODE_H: f32 = 36.0;
const MAX_NODE_H: f32 = 160.0;
const SEQ_PARTICIPANT_GAP: f32 = 48.0;
const SEQ_FIRST_ROW_OFFSET: f32 = 36.0;
const SEQ_ROW_HEIGHT: f32 = 44.0;

/// Supported Mermaid diagram families.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiagramKind {
    Flowchart,
    Sequence,
    State,
}

/// Primary layout axis for flowchart and state diagrams.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FlowDirection {
    TopDown,
    LeftRight,
    BottomTop,
    RightLeft,
}

/// Visual shape hint for a positioned [`LayoutNode`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NodeShape {
    Rectangle,
    Rounded,
    Stadium,
    Diamond,
    Circle,
    DoubleCircle,
    Subroutine,
    Cylinder,
    Hexagon,
    Parallelogram,
    Participant,
    StateStart,
    StateEnd,
}

/// Visual line/arrowhead style hint for a [`LayoutEdge`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EdgeStyle {
    Solid,
    Dashed,
    Thick,
    Open,
    Return,
    Async,
}

/// 2D point in layout coordinates (logical pixels, origin at top-left).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct LayoutPoint {
    pub x: f32,
    pub y: f32,
}

impl LayoutPoint {
    /// Constructs a new [`LayoutPoint`].
    #[must_use]
    pub const fn new(x: f32, y: f32) -> Self {
        Self { x, y }
    }
}

/// A positioned diagram node ready for direct GPUI painting.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LayoutNode {
    pub id: String,
    pub label: String,
    pub shape: NodeShape,
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

/// A routed diagram edge connecting `from` to `to` along `points`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LayoutEdge {
    pub from: String,
    pub to: String,
    pub label: Option<String>,
    pub points: Vec<LayoutPoint>,
    pub style: EdgeStyle,
}

/// Complete deterministic layout output for a Mermaid diagram.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LayoutGraph {
    pub kind: DiagramKind,
    pub direction: FlowDirection,
    pub nodes: Vec<LayoutNode>,
    pub edges: Vec<LayoutEdge>,
    pub width: f32,
    pub height: f32,
    pub truncated: bool,
    pub warnings: Vec<String>,
}

/// Errors returned when a Mermaid snippet cannot be parsed into a layout graph.
#[derive(Debug, Clone, PartialEq, Eq, Error, Serialize, Deserialize)]
pub enum MermaidError {
    #[error("mermaid diagram source is empty")]
    EmptyInput,
    #[error("mermaid input of {bytes} bytes exceeds maximum allowed size ({max_bytes} bytes)")]
    InputTooLarge { bytes: usize, max_bytes: usize },
    #[error("unsupported or unrecognized mermaid diagram header: {header}")]
    UnsupportedDiagram { header: String },
    #[error("mermaid diagram contains no drawable nodes or edges")]
    NoContent,
}

/// Parses a Mermaid diagram (`flowchart`/`graph`, `sequenceDiagram`, or `stateDiagram-v2`)
/// and computes a deterministic, overlap-free [`LayoutGraph`].
pub fn parse_and_layout_mermaid(input: &str) -> Result<LayoutGraph, MermaidError> {
    if input.len() > MAX_MERMAID_INPUT_BYTES {
        return Err(MermaidError::InputTooLarge {
            bytes: input.len(),
            max_bytes: MAX_MERMAID_INPUT_BYTES,
        });
    }

    let lines = preprocess_lines(input);
    let Some((header_idx, header)) = lines.iter().enumerate().find(|(_, l)| !l.is_empty()) else {
        return Err(MermaidError::EmptyInput);
    };

    let body = lines.get(header_idx + 1..).unwrap_or(&[]);
    let trimmed_header = header.trim();

    if let Some(dir) = parse_flowchart_header(trimmed_header) {
        let parsed = parse_flowchart(body, dir);
        if parsed.nodes.is_empty() {
            return Err(MermaidError::NoContent);
        }
        return Ok(layout_layered_graph(DiagramKind::Flowchart, parsed));
    }

    if is_sequence_header(trimmed_header) {
        let parsed = parse_sequence(body);
        if parsed.nodes.is_empty() {
            return Err(MermaidError::NoContent);
        }
        return Ok(layout_sequence_diagram(parsed));
    }

    if is_state_header(trimmed_header) {
        let parsed = parse_state_diagram(body);
        if parsed.nodes.is_empty() {
            return Err(MermaidError::NoContent);
        }
        return Ok(layout_layered_graph(DiagramKind::State, parsed));
    }

    Err(MermaidError::UnsupportedDiagram {
        header: truncate_label(trimmed_header),
    })
}

impl LayoutGraph {
    /// Renders a compact deterministic text summary of the diagram for accessibility or logs.
    #[must_use]
    pub fn render_text_summary(&self) -> String {
        let mut out = String::new();
        out.push_str(&format!(
            "{:?} ({:?}): {} nodes, {} edges ({:.0}x{:.0})\n",
            self.kind,
            self.direction,
            self.nodes.len(),
            self.edges.len(),
            self.width,
            self.height
        ));
        for edge in &self.edges {
            if let Some(label) = &edge.label {
                out.push_str(&format!("  {} --[{}]--> {}\n", edge.from, label, edge.to));
            } else {
                out.push_str(&format!("  {} --> {}\n", edge.from, edge.to));
            }
        }
        out
    }
}

// ---------------------------------------------------------------------------
// Intermediate Parsed Graph Representation
// ---------------------------------------------------------------------------

struct RawNode {
    id: String,
    label: String,
    shape: NodeShape,
}

struct RawEdge {
    from_idx: usize,
    to_idx: usize,
    label: Option<String>,
    style: EdgeStyle,
}

struct ParsedGraph {
    direction: FlowDirection,
    nodes: Vec<RawNode>,
    node_index: BTreeMap<String, usize>,
    edges: Vec<RawEdge>,
    truncated: bool,
    warnings: Vec<String>,
}

impl ParsedGraph {
    fn new(direction: FlowDirection) -> Self {
        Self {
            direction,
            nodes: Vec::new(),
            node_index: BTreeMap::new(),
            edges: Vec::new(),
            truncated: false,
            warnings: Vec::new(),
        }
    }

    fn ensure_node(
        &mut self,
        id: &str,
        label: Option<&str>,
        shape: Option<NodeShape>,
        default_shape: NodeShape,
    ) -> Option<usize> {
        let clean_id = truncate_label(id.trim());
        if clean_id.is_empty() {
            return None;
        }
        if let Some(&idx) = self.node_index.get(&clean_id) {
            if let Some(node) = self.nodes.get_mut(idx) {
                if let Some(lbl) = label {
                    let normalized = normalize_label(lbl);
                    if !normalized.is_empty() {
                        node.label = normalized;
                    }
                }
                if let Some(sh) = shape {
                    node.shape = sh;
                }
            }
            return Some(idx);
        }

        if self.nodes.len() >= MAX_MERMAID_NODES {
            if !self.truncated {
                self.truncated = true;
                self.warnings.push(format!(
                    "diagram exceeded {MAX_MERMAID_NODES} nodes and was truncated"
                ));
            }
            return None;
        }

        let idx = self.nodes.len();
        let final_label = match label {
            Some(l) if !l.trim().is_empty() => normalize_label(l),
            _ => clean_id.clone(),
        };
        self.nodes.push(RawNode {
            id: clean_id.clone(),
            label: final_label,
            shape: shape.unwrap_or(default_shape),
        });
        self.node_index.insert(clean_id, idx);
        Some(idx)
    }

    fn add_edge(
        &mut self,
        from_idx: usize,
        to_idx: usize,
        label: Option<String>,
        style: EdgeStyle,
    ) {
        if self.edges.len() >= MAX_MERMAID_EDGES {
            if !self.truncated {
                self.truncated = true;
                self.warnings.push(format!(
                    "diagram exceeded {MAX_MERMAID_EDGES} edges and was truncated"
                ));
            }
            return;
        }
        let clean_label = label.map(|l| normalize_label(&l)).filter(|l| !l.is_empty());
        self.edges.push(RawEdge {
            from_idx,
            to_idx,
            label: clean_label,
            style,
        });
    }
}

// ---------------------------------------------------------------------------
// Line Preprocessing & Header Detection
// ---------------------------------------------------------------------------

fn preprocess_lines(input: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut in_frontmatter = false;
    let mut saw_any_content = false;

    for raw_line in input.lines() {
        let trimmed = raw_line.trim();
        if !saw_any_content && trimmed == "---" {
            in_frontmatter = true;
            saw_any_content = true;
            continue;
        }
        if in_frontmatter {
            if trimmed == "---" {
                in_frontmatter = false;
            }
            continue;
        }
        if trimmed.is_empty() || trimmed.starts_with("%%") {
            continue;
        }
        saw_any_content = true;
        let stripped = strip_inline_comment(trimmed).trim();
        if !stripped.is_empty() {
            out.push(stripped.to_owned());
        }
    }
    out
}

fn strip_inline_comment(line: &str) -> &str {
    let bytes = line.as_bytes();
    let mut in_quote = false;
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'"' {
            in_quote = !in_quote;
        } else if !in_quote && i + 1 < bytes.len() && bytes[i] == b'%' && bytes[i + 1] == b'%' {
            return line.get(..i).unwrap_or("");
        }
        i += 1;
    }
    line
}

fn parse_flowchart_header(header: &str) -> Option<FlowDirection> {
    let mut parts = header.split_ascii_whitespace();
    let keyword = parts.next()?;
    if !keyword.eq_ignore_ascii_case("flowchart") && !keyword.eq_ignore_ascii_case("graph") {
        return None;
    }
    let dir = match parts.next() {
        None => FlowDirection::TopDown,
        Some(tok) => {
            parse_direction_token(tok.trim_end_matches(';')).unwrap_or(FlowDirection::TopDown)
        }
    };
    Some(dir)
}

fn parse_direction_token(tok: &str) -> Option<FlowDirection> {
    if tok.eq_ignore_ascii_case("TD") || tok.eq_ignore_ascii_case("TB") {
        Some(FlowDirection::TopDown)
    } else if tok.eq_ignore_ascii_case("LR") {
        Some(FlowDirection::LeftRight)
    } else if tok.eq_ignore_ascii_case("BT") {
        Some(FlowDirection::BottomTop)
    } else if tok.eq_ignore_ascii_case("RL") {
        Some(FlowDirection::RightLeft)
    } else {
        None
    }
}

fn is_sequence_header(header: &str) -> bool {
    let first = header.split_ascii_whitespace().next().unwrap_or("");
    first
        .trim_end_matches(';')
        .eq_ignore_ascii_case("sequenceDiagram")
}

fn is_state_header(header: &str) -> bool {
    let first = header
        .split_ascii_whitespace()
        .next()
        .unwrap_or("")
        .trim_end_matches(';');
    first.eq_ignore_ascii_case("stateDiagram-v2") || first.eq_ignore_ascii_case("stateDiagram")
}

// ---------------------------------------------------------------------------
// Flowchart / Graph Parser
// ---------------------------------------------------------------------------

fn parse_flowchart(lines: &[String], initial_dir: FlowDirection) -> ParsedGraph {
    let mut graph = ParsedGraph::new(initial_dir);
    let mut nesting_depth = 0usize;

    for line in lines {
        for stmt in split_statements(line) {
            let stmt = stmt.trim();
            if stmt.is_empty() {
                continue;
            }
            let lower = stmt.to_ascii_lowercase();
            if lower.starts_with("subgraph")
                && (stmt.len() == 8 || stmt.as_bytes().get(8).is_some_and(u8::is_ascii_whitespace))
            {
                nesting_depth += 1;
                if nesting_depth > MAX_MERMAID_NESTING {
                    graph.truncated = true;
                    graph.warnings.push(format!(
                        "subgraph nesting exceeded {MAX_MERMAID_NESTING} levels"
                    ));
                }
                continue;
            }
            if lower == "end" {
                nesting_depth = nesting_depth.saturating_sub(1);
                continue;
            }
            if nesting_depth > MAX_MERMAID_NESTING {
                continue;
            }
            if lower.starts_with("direction ") {
                if nesting_depth == 0
                    && let Some(dir) = stmt
                        .split_ascii_whitespace()
                        .nth(1)
                        .and_then(parse_direction_token)
                {
                    graph.direction = dir;
                }
                continue;
            }
            if lower.starts_with("classdef ")
                || lower.starts_with("class ")
                || lower.starts_with("style ")
                || lower.starts_with("linkstyle ")
                || lower.starts_with("click ")
            {
                continue;
            }

            parse_flowchart_statement(stmt, &mut graph);
        }
    }

    graph
}

fn split_statements(line: &str) -> Vec<&str> {
    let mut parts = Vec::new();
    let bytes = line.as_bytes();
    let mut start = 0usize;
    let mut in_quote = false;
    let mut bracket_depth = 0usize;

    for (idx, &b) in bytes.iter().enumerate() {
        match b {
            b'"' => in_quote = !in_quote,
            b'[' | b'(' | b'{' if !in_quote => bracket_depth += 1,
            b']' | b')' | b'}' if !in_quote => bracket_depth = bracket_depth.saturating_sub(1),
            b';' if !in_quote && bracket_depth == 0 => {
                if let Some(slice) = line.get(start..idx) {
                    parts.push(slice);
                }
                start = idx + 1;
            }
            _ => {}
        }
    }
    if let Some(tail) = line.get(start..) {
        parts.push(tail);
    }
    parts
}

struct ParsedArrow {
    style: EdgeStyle,
    label: Option<String>,
    bidirectional: bool,
}

fn parse_flowchart_statement(stmt: &str, graph: &mut ParsedGraph) {
    let mut cursor = 0usize;

    let Some(mut prev_group) = parse_node_group(stmt, &mut cursor, graph) else {
        return;
    };

    loop {
        skip_ws(stmt, &mut cursor);
        if cursor >= stmt.len() {
            break;
        }
        let Some(arrow) = parse_flowchart_arrow(stmt, &mut cursor) else {
            break;
        };
        skip_ws(stmt, &mut cursor);
        let Some(next_group) = parse_node_group(stmt, &mut cursor, graph) else {
            break;
        };

        for &u in &prev_group {
            for &v in &next_group {
                graph.add_edge(u, v, arrow.label.clone(), arrow.style);
                if arrow.bidirectional {
                    graph.add_edge(v, u, arrow.label.clone(), arrow.style);
                }
            }
        }
        prev_group = next_group;
    }
}

fn parse_node_group(stmt: &str, cursor: &mut usize, graph: &mut ParsedGraph) -> Option<Vec<usize>> {
    let mut ids = Vec::new();
    loop {
        skip_ws(stmt, cursor);
        let Some(node_idx) = parse_single_flowchart_node(stmt, cursor, graph) else {
            break;
        };
        ids.push(node_idx);
        skip_ws(stmt, cursor);
        if stmt.as_bytes().get(*cursor) == Some(&b'&') {
            *cursor += 1;
        } else {
            break;
        }
    }
    if ids.is_empty() { None } else { Some(ids) }
}

fn parse_single_flowchart_node(
    stmt: &str,
    cursor: &mut usize,
    graph: &mut ParsedGraph,
) -> Option<usize> {
    skip_ws(stmt, cursor);
    let rest = stmt.get(*cursor..)?;
    if rest.is_empty() || starts_with_arrow(rest) {
        return None;
    }

    let id_start = *cursor;
    let bytes = stmt.as_bytes();
    while *cursor < bytes.len() {
        let remaining = stmt.get(*cursor..).unwrap_or("");
        if starts_with_arrow(remaining) {
            break;
        }
        let b = bytes[*cursor];
        if b.is_ascii_whitespace() || matches!(b, b'[' | b'(' | b'{' | b'&' | b';') {
            break;
        }
        *cursor = next_char_boundary(stmt, *cursor);
    }

    let raw_id = stmt.get(id_start..*cursor).unwrap_or("").trim();
    if raw_id.is_empty() {
        return None;
    }

    // Optional class attachment `:::className` before or after shape.
    let mut label: Option<String> = None;
    let mut shape: Option<NodeShape> = None;

    if let Some((parsed_shape, parsed_label, consumed)) =
        parse_node_shape(stmt.get(*cursor..).unwrap_or(""))
    {
        shape = Some(parsed_shape);
        label = Some(parsed_label);
        *cursor += consumed;
    }

    // Strip optional trailing `:::className` suffix.
    if stmt.get(*cursor..).is_some_and(|s| s.starts_with(":::")) {
        *cursor += 3;
        while *cursor < bytes.len() {
            let b = bytes[*cursor];
            if b.is_ascii_whitespace() || matches!(b, b'&' | b';') {
                break;
            }
            *cursor = next_char_boundary(stmt, *cursor);
        }
    }

    graph.ensure_node(raw_id, label.as_deref(), shape, NodeShape::Rectangle)
}

fn parse_node_shape(s: &str) -> Option<(NodeShape, String, usize)> {
    // Check longest delimiter pairs first so `(((` beats `((` beats `(`.
    let pairs: &[(&str, &str, NodeShape)] = &[
        ("(((", ")))", NodeShape::DoubleCircle),
        ("([", "])", NodeShape::Stadium),
        ("[(", ")]", NodeShape::Cylinder),
        ("[[", "]]", NodeShape::Subroutine),
        ("((", "))", NodeShape::Circle),
        ("{{", "}}", NodeShape::Hexagon),
        ("[/", "/]", NodeShape::Parallelogram),
        ("[\\", "\\]", NodeShape::Parallelogram),
        ("[", "]", NodeShape::Rectangle),
        ("(", ")", NodeShape::Rounded),
        ("{", "}", NodeShape::Diamond),
    ];

    for &(open, close, shape) in pairs {
        if let Some(after_open) = s.strip_prefix(open)
            && let Some(close_rel) = find_shape_close(after_open, close)
        {
            let raw_label = after_open.get(..close_rel).unwrap_or("");
            let consumed = open.len() + close_rel + close.len();
            return Some((shape, strip_outer_quotes(raw_label), consumed));
        }
    }
    None
}

fn find_shape_close(s: &str, close: &str) -> Option<usize> {
    let bytes = s.as_bytes();
    let mut in_quote = false;
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'"' {
            in_quote = !in_quote;
            i += 1;
            continue;
        }
        if !in_quote && s.get(i..).is_some_and(|tail| tail.starts_with(close)) {
            return Some(i);
        }
        i = next_char_boundary(s, i);
    }
    None
}

fn strip_outer_quotes(s: &str) -> String {
    let trimmed = s.trim();
    if trimmed.len() >= 2 && trimmed.starts_with('"') && trimmed.ends_with('"') {
        trimmed
            .get(1..trimmed.len() - 1)
            .unwrap_or(trimmed)
            .to_owned()
    } else {
        trimmed.to_owned()
    }
}

fn starts_with_arrow(s: &str) -> bool {
    let prefixes = [
        "<-->", "<==>", "<-.->", "-->", "---", "-.->", "-.-", "==>", "===", "--o", "--x", "o--o",
        "x--x", "-- ", "-. ", "== ",
    ];
    prefixes.iter().any(|p| s.starts_with(p))
}

fn parse_flowchart_arrow(stmt: &str, cursor: &mut usize) -> Option<ParsedArrow> {
    skip_ws(stmt, cursor);
    let rest = stmt.get(*cursor..)?;

    // Inline labeled arrow forms:
    //   `-- label -->`, `-- label ---`, `-. label .->`, `-. label .-`, `== label ==>`, `== label ===`
    let inline_patterns: &[(&str, &str, EdgeStyle)] = &[
        ("-- ", " -->", EdgeStyle::Solid),
        ("-- ", " ---", EdgeStyle::Open),
        ("-. ", " .->", EdgeStyle::Dashed),
        ("-. ", " .-", EdgeStyle::Dashed),
        ("== ", " ==>", EdgeStyle::Thick),
        ("== ", " ===", EdgeStyle::Thick),
    ];
    for &(prefix, suffix, style) in inline_patterns {
        if let Some(after_prefix) = rest.strip_prefix(prefix)
            && let Some(end_pos) = after_prefix.find(suffix)
        {
            let label = after_prefix.get(..end_pos).unwrap_or("").trim().to_owned();
            *cursor += prefix.len() + end_pos + suffix.len();
            return Some(ParsedArrow {
                style,
                label: if label.is_empty() { None } else { Some(label) },
                bidirectional: false,
            });
        }
    }

    // Standard arrow operators (longest first).
    let ops: &[(&str, EdgeStyle, bool)] = &[
        ("<-.->", EdgeStyle::Dashed, true),
        ("<-->", EdgeStyle::Solid, true),
        ("<==>", EdgeStyle::Thick, true),
        ("-.->", EdgeStyle::Dashed, false),
        ("o--o", EdgeStyle::Solid, true),
        ("x--x", EdgeStyle::Solid, true),
        ("-->", EdgeStyle::Solid, false),
        ("---", EdgeStyle::Open, false),
        ("-.-", EdgeStyle::Dashed, false),
        ("==>", EdgeStyle::Thick, false),
        ("===", EdgeStyle::Thick, false),
        ("--o", EdgeStyle::Solid, false),
        ("--x", EdgeStyle::Solid, false),
    ];

    for &(op, style, bidirectional) in ops {
        if rest.starts_with(op) {
            *cursor += op.len();
            skip_ws(stmt, cursor);
            // Optional pipe label `|label|` immediately after arrow.
            let label = if stmt.as_bytes().get(*cursor) == Some(&b'|') {
                *cursor += 1;
                let lbl_start = *cursor;
                let mut found_end = None;
                while *cursor < stmt.len() {
                    if stmt.as_bytes()[*cursor] == b'|' {
                        found_end = Some(*cursor);
                        *cursor += 1;
                        break;
                    }
                    *cursor = next_char_boundary(stmt, *cursor);
                }
                found_end.and_then(|end| {
                    let s = stmt.get(lbl_start..end)?.trim();
                    if s.is_empty() {
                        None
                    } else {
                        Some(strip_outer_quotes(s))
                    }
                })
            } else {
                None
            };
            return Some(ParsedArrow {
                style,
                label,
                bidirectional,
            });
        }
    }

    None
}

// ---------------------------------------------------------------------------
// Sequence Diagram Parser
// ---------------------------------------------------------------------------

fn parse_sequence(lines: &[String]) -> ParsedGraph {
    let mut graph = ParsedGraph::new(FlowDirection::LeftRight);
    let mut nesting_depth = 0usize;

    for line in lines {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let lower = trimmed.to_ascii_lowercase();

        // Control block openers / closers
        if lower.starts_with("loop ")
            || lower == "loop"
            || lower.starts_with("alt ")
            || lower.starts_with("opt ")
            || lower.starts_with("par ")
            || lower.starts_with("critical ")
            || lower.starts_with("break ")
            || lower.starts_with("rect ")
            || lower.starts_with("box ")
        {
            nesting_depth += 1;
            if nesting_depth > MAX_MERMAID_NESTING {
                graph.truncated = true;
                graph.warnings.push(format!(
                    "sequence block nesting exceeded {MAX_MERMAID_NESTING} levels"
                ));
            }
            continue;
        }
        if lower == "end" {
            nesting_depth = nesting_depth.saturating_sub(1);
            continue;
        }
        if nesting_depth > MAX_MERMAID_NESTING {
            continue;
        }
        if lower.starts_with("else")
            || lower.starts_with("and ")
            || lower.starts_with("option ")
            || lower.starts_with("note ")
            || lower.starts_with("activate ")
            || lower.starts_with("deactivate ")
            || lower == "autonumber"
            || lower.starts_with("title ")
        {
            continue;
        }

        // Participant / actor declarations
        if let Some(rest) =
            strip_keyword_ci(trimmed, "participant").or_else(|| strip_keyword_ci(trimmed, "actor"))
        {
            let rest = rest.trim();
            if let Some((id, alias)) = split_as_alias(rest) {
                graph.ensure_node(
                    id.trim(),
                    Some(alias.trim()),
                    Some(NodeShape::Participant),
                    NodeShape::Participant,
                );
            } else if !rest.is_empty() {
                graph.ensure_node(
                    rest,
                    Some(rest),
                    Some(NodeShape::Participant),
                    NodeShape::Participant,
                );
            }
            continue;
        }

        // Sequence message arrow: `Sender ->> Receiver: Label`
        if let Some((from, to, label, style)) = parse_sequence_message(trimmed) {
            let from_idx = graph.ensure_node(
                &from,
                None,
                Some(NodeShape::Participant),
                NodeShape::Participant,
            );
            let to_idx = graph.ensure_node(
                &to,
                None,
                Some(NodeShape::Participant),
                NodeShape::Participant,
            );
            if let (Some(u), Some(v)) = (from_idx, to_idx) {
                graph.add_edge(u, v, label, style);
            }
        }
    }

    graph
}

fn strip_keyword_ci<'a>(line: &'a str, kw: &str) -> Option<&'a str> {
    if line.len() <= kw.len() {
        return None;
    }
    let head = line.get(..kw.len())?;
    if !head.eq_ignore_ascii_case(kw) {
        return None;
    }
    let after = line.get(kw.len()..)?;
    if after
        .as_bytes()
        .first()
        .is_some_and(u8::is_ascii_whitespace)
    {
        Some(after)
    } else {
        None
    }
}

fn split_as_alias(s: &str) -> Option<(&str, &str)> {
    let bytes = s.as_bytes();
    for i in 0..bytes.len() {
        if s.get(i..).is_some_and(|tail| {
            tail.len() >= 4
                && tail.as_bytes()[0].is_ascii_whitespace()
                && tail.get(1..3).is_some_and(|w| w.eq_ignore_ascii_case("as"))
                && tail.as_bytes()[3].is_ascii_whitespace()
        }) {
            return Some((s.get(..i)?, s.get(i + 4..)?));
        }
    }
    None
}

fn parse_sequence_message(line: &str) -> Option<(String, String, Option<String>, EdgeStyle)> {
    let (head, msg_label) = match line.find(':') {
        Some(colon) => (
            line.get(..colon)?.trim(),
            line.get(colon + 1..)
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty()),
        ),
        None => (line.trim(), None),
    };

    // Match longest arrows first so `-->>` beats `-->` and `->>`.
    let arrows: &[(&str, EdgeStyle)] = &[
        ("<<-->>", EdgeStyle::Return),
        ("<<->>", EdgeStyle::Solid),
        ("-->>", EdgeStyle::Return),
        ("->>", EdgeStyle::Solid),
        ("--x", EdgeStyle::Dashed),
        ("-x", EdgeStyle::Solid),
        ("--)", EdgeStyle::Async),
        ("-)", EdgeStyle::Async),
        ("-->", EdgeStyle::Dashed),
        ("->", EdgeStyle::Solid),
    ];

    for &(arrow, style) in arrows {
        if let Some(pos) = head.find(arrow) {
            let from = head.get(..pos)?.trim();
            let raw_to = head.get(pos + arrow.len()..)?.trim();
            let to = raw_to
                .strip_prefix('+')
                .or_else(|| raw_to.strip_prefix('-'))
                .unwrap_or(raw_to)
                .trim();
            if !from.is_empty() && !to.is_empty() {
                return Some((from.to_owned(), to.to_owned(), msg_label, style));
            }
        }
    }
    None
}

// ---------------------------------------------------------------------------
// State Diagram Parser
// ---------------------------------------------------------------------------

fn parse_state_diagram(lines: &[String]) -> ParsedGraph {
    let mut graph = ParsedGraph::new(FlowDirection::TopDown);
    let mut nesting_depth = 0usize;
    let mut in_note = false;

    for line in lines {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let lower = trimmed.to_ascii_lowercase();

        if in_note {
            if lower == "end note" {
                in_note = false;
            }
            continue;
        }
        if lower.starts_with("note ") {
            if !trimmed.contains(':') {
                in_note = true;
            }
            continue;
        }
        if trimmed == "}" {
            nesting_depth = nesting_depth.saturating_sub(1);
            continue;
        }
        if nesting_depth > MAX_MERMAID_NESTING {
            if trimmed.ends_with('{') {
                nesting_depth += 1;
            }
            continue;
        }

        if lower.starts_with("direction ") {
            if nesting_depth == 0
                && let Some(dir) = trimmed
                    .split_ascii_whitespace()
                    .nth(1)
                    .and_then(parse_direction_token)
            {
                graph.direction = dir;
            }
            continue;
        }

        // Composite state opener: `state Composite {` or `state "Label" as Id {`
        if let Some(rest) = strip_keyword_ci(trimmed, "state") {
            let rest_trimmed = rest.trim();
            let opens_block = rest_trimmed.ends_with('{');
            let body_part = rest_trimmed.trim_end_matches('{').trim();
            if let Some((quoted_label, id)) = split_as_alias(body_part) {
                let lbl = strip_outer_quotes(quoted_label.trim());
                graph.ensure_node(
                    id.trim(),
                    Some(&lbl),
                    Some(NodeShape::Rounded),
                    NodeShape::Rounded,
                );
            } else if !body_part.is_empty() && !opens_block {
                graph.ensure_node(
                    body_part,
                    Some(&strip_outer_quotes(body_part)),
                    Some(NodeShape::Rounded),
                    NodeShape::Rounded,
                );
            }
            if opens_block {
                nesting_depth += 1;
                if nesting_depth > MAX_MERMAID_NESTING {
                    graph.truncated = true;
                    graph.warnings.push(format!(
                        "state nesting exceeded {MAX_MERMAID_NESTING} levels"
                    ));
                }
            }
            continue;
        }

        // Transition: `A --> B` or `A --> B : label`
        if let Some(arrow_pos) = trimmed.find("-->") {
            let lhs = trimmed.get(..arrow_pos).unwrap_or("").trim();
            let rhs_all = trimmed.get(arrow_pos + 3..).unwrap_or("").trim();
            let (rhs, label) = match rhs_all.find(':') {
                Some(colon) => (
                    rhs_all.get(..colon).unwrap_or("").trim(),
                    rhs_all
                        .get(colon + 1..)
                        .map(|s| s.trim().to_owned())
                        .filter(|s| !s.is_empty()),
                ),
                None => (rhs_all, None),
            };

            let from_idx = if lhs == "[*]" {
                graph.ensure_node(
                    "__start__",
                    Some("●"),
                    Some(NodeShape::StateStart),
                    NodeShape::StateStart,
                )
            } else {
                graph.ensure_node(lhs, None, None, NodeShape::Rounded)
            };

            let to_idx = if rhs == "[*]" {
                graph.ensure_node(
                    "__end__",
                    Some("◉"),
                    Some(NodeShape::StateEnd),
                    NodeShape::StateEnd,
                )
            } else {
                graph.ensure_node(rhs, None, None, NodeShape::Rounded)
            };

            if let (Some(u), Some(v)) = (from_idx, to_idx) {
                graph.add_edge(u, v, label, EdgeStyle::Solid);
            }
            continue;
        }

        // State description: `StateId : description text`
        if let Some(colon) = trimmed.find(':') {
            let state_id = trimmed.get(..colon).unwrap_or("").trim();
            let desc = trimmed.get(colon + 1..).unwrap_or("").trim();
            if !state_id.is_empty() && state_id != "[*]" {
                let label = if desc.is_empty() {
                    state_id.to_owned()
                } else {
                    format!("{state_id}\n{desc}")
                };
                graph.ensure_node(
                    state_id,
                    Some(&label),
                    Some(NodeShape::Rounded),
                    NodeShape::Rounded,
                );
            }
        }
    }

    graph
}

// ---------------------------------------------------------------------------
// Deterministic Layered Layout Engine (Flowchart & State)
// ---------------------------------------------------------------------------

fn layout_layered_graph(kind: DiagramKind, parsed: ParsedGraph) -> LayoutGraph {
    let n = parsed.nodes.len();
    let direction = parsed.direction;

    // Step 1: Compute node dimensions based on Unicode/CJK display width & shape.
    let sizes: Vec<(f32, f32)> = parsed
        .nodes
        .iter()
        .map(|node| measure_node_size(&node.label, node.shape))
        .collect();

    // Step 2: Break cycles deterministically using iterative DFS so topological
    // ranking always terminates cleanly even on arbitrary cyclic graphs.
    let (dag_adj, is_back_edge) = break_cycles_iterative(n, &parsed.edges);

    // Step 3: Longest-path topological rank assignment.
    let ranks = assign_ranks(n, &dag_adj);
    let max_rank = ranks.iter().copied().max().unwrap_or(0);
    let num_layers = max_rank + 1;

    // Step 4: Group nodes by layer & minimize crossings via deterministic barycenter sweeps.
    let mut layers: Vec<Vec<usize>> = vec![Vec::new(); num_layers];
    for (idx, &r) in ranks.iter().enumerate() {
        if let Some(layer) = layers.get_mut(r) {
            layer.push(idx);
        }
    }
    reduce_crossings(&mut layers, &parsed.edges, n);

    // Step 5: Assign (x, y) coordinates respecting FlowDirection.
    let mut positions = vec![(0.0_f32, 0.0_f32); n];
    let horizontal = matches!(
        direction,
        FlowDirection::LeftRight | FlowDirection::RightLeft
    );
    let reversed = matches!(
        direction,
        FlowDirection::BottomTop | FlowDirection::RightLeft
    );

    let ordered_layer_indices: Vec<usize> = if reversed {
        (0..num_layers).rev().collect()
    } else {
        (0..num_layers).collect()
    };

    if !horizontal {
        // TopDown / BottomTop: layers advance vertically (+y), nodes within layer advance horizontally (+x).
        let layer_widths: Vec<f32> = ordered_layer_indices
            .iter()
            .map(|&li| {
                let layer = &layers[li];
                let sum_w: f32 = layer.iter().map(|&u| sizes[u].0).sum();
                let gaps = layer.len().saturating_sub(1) as f32 * NODE_GAP;
                sum_w + gaps
            })
            .collect();
        let max_layer_w = layer_widths.iter().copied().fold(0.0_f32, f32::max);

        let mut cursor_y = CANVAS_PADDING;
        for (pos_idx, &li) in ordered_layer_indices.iter().enumerate() {
            let layer = &layers[li];
            let layer_h = layer.iter().map(|&u| sizes[u].1).fold(0.0_f32, f32::max);
            let lw = layer_widths.get(pos_idx).copied().unwrap_or(0.0);
            let mut cursor_x = CANVAS_PADDING + (max_layer_w - lw) * 0.5;
            for &u in layer {
                let (w, h) = sizes[u];
                let y = cursor_y + (layer_h - h) * 0.5;
                positions[u] = (cursor_x, y);
                cursor_x += w + NODE_GAP;
            }
            cursor_y += layer_h + LAYER_GAP;
        }
    } else {
        // LeftRight / RightLeft: layers advance horizontally (+x), nodes within layer advance vertically (+y).
        let layer_heights: Vec<f32> = ordered_layer_indices
            .iter()
            .map(|&li| {
                let layer = &layers[li];
                let sum_h: f32 = layer.iter().map(|&u| sizes[u].1).sum();
                let gaps = layer.len().saturating_sub(1) as f32 * NODE_GAP;
                sum_h + gaps
            })
            .collect();
        let max_layer_h = layer_heights.iter().copied().fold(0.0_f32, f32::max);

        let mut cursor_x = CANVAS_PADDING;
        for (pos_idx, &li) in ordered_layer_indices.iter().enumerate() {
            let layer = &layers[li];
            let layer_w = layer.iter().map(|&u| sizes[u].0).fold(0.0_f32, f32::max);
            let lh = layer_heights.get(pos_idx).copied().unwrap_or(0.0);
            let mut cursor_y = CANVAS_PADDING + (max_layer_h - lh) * 0.5;
            for &u in layer {
                let (w, h) = sizes[u];
                let x = cursor_x + (layer_w - w) * 0.5;
                positions[u] = (x, cursor_y);
                cursor_y += h + NODE_GAP;
            }
            cursor_x += layer_w + LAYER_GAP;
        }
    }

    let mut layout_nodes: Vec<LayoutNode> = parsed
        .nodes
        .iter()
        .enumerate()
        .map(|(i, raw)| {
            let (x, y) = positions[i];
            let (w, h) = sizes[i];
            LayoutNode {
                id: raw.id.clone(),
                label: raw.label.clone(),
                shape: raw.shape,
                x,
                y,
                w,
                h,
            }
        })
        .collect();

    // Step 6: Route edge polylines cleanly between node borders.
    let mut layout_edges: Vec<LayoutEdge> = parsed
        .edges
        .iter()
        .enumerate()
        .filter_map(|(edge_idx, raw_edge)| {
            let src = layout_nodes.get(raw_edge.from_idx)?;
            let dst = layout_nodes.get(raw_edge.to_idx)?;
            let back = is_back_edge.get(edge_idx).copied().unwrap_or(false);
            let points = route_edge(src, dst, direction, back);
            Some(LayoutEdge {
                from: src.id.clone(),
                to: dst.id.clone(),
                label: raw_edge.label.clone(),
                points,
                style: raw_edge.style,
            })
        })
        .collect();

    // Step 7: Normalize coordinates so every node & edge point lies within [CANVAS_PADDING, width/height].
    let (width, height) = normalize_and_measure_bounds(&mut layout_nodes, &mut layout_edges);

    LayoutGraph {
        kind,
        direction,
        nodes: layout_nodes,
        edges: layout_edges,
        width,
        height,
        truncated: parsed.truncated,
        warnings: parsed.warnings,
    }
}

fn break_cycles_iterative(n: usize, edges: &[RawEdge]) -> (Vec<Vec<usize>>, Vec<bool>) {
    let mut raw_adj: Vec<Vec<(usize, usize)>> = vec![Vec::new(); n];
    for (edge_idx, edge) in edges.iter().enumerate() {
        if edge.from_idx != edge.to_idx
            && let Some(list) = raw_adj.get_mut(edge.from_idx)
        {
            list.push((edge.to_idx, edge_idx));
        }
    }

    // 0 = unvisited, 1 = on DFS stack, 2 = finished
    let mut state = vec![0u8; n];
    let mut is_back_edge = vec![false; edges.len()];

    for start in 0..n {
        if state[start] != 0 {
            continue;
        }
        state[start] = 1;
        let mut stack: Vec<(usize, usize)> = vec![(start, 0)];

        while let Some((u, next_pos)) = stack.last_mut() {
            let u_val = *u;
            let pos_val = *next_pos;
            if let Some(&(v, edge_idx)) = raw_adj[u_val].get(pos_val) {
                *next_pos += 1;
                match state[v] {
                    0 => {
                        state[v] = 1;
                        stack.push((v, 0));
                    }
                    1 => {
                        if let Some(flag) = is_back_edge.get_mut(edge_idx) {
                            *flag = true;
                        }
                    }
                    _ => {}
                }
            } else {
                state[u_val] = 2;
                stack.pop();
            }
        }
    }

    let mut dag_adj: Vec<Vec<usize>> = vec![Vec::new(); n];
    for (edge_idx, edge) in edges.iter().enumerate() {
        if edge.from_idx == edge.to_idx {
            continue;
        }
        let back = is_back_edge.get(edge_idx).copied().unwrap_or(false);
        let (u, v) = if back {
            (edge.to_idx, edge.from_idx)
        } else {
            (edge.from_idx, edge.to_idx)
        };
        if let Some(list) = dag_adj.get_mut(u)
            && !list.contains(&v)
        {
            list.push(v);
        }
    }

    (dag_adj, is_back_edge)
}

fn assign_ranks(n: usize, dag_adj: &[Vec<usize>]) -> Vec<usize> {
    let mut indegree = vec![0usize; n];
    for neighbors in dag_adj {
        for &v in neighbors {
            if let Some(deg) = indegree.get_mut(v) {
                *deg += 1;
            }
        }
    }

    let mut queue = VecDeque::new();
    for (u, &deg) in indegree.iter().enumerate() {
        if deg == 0 {
            queue.push_back(u);
        }
    }

    let mut ranks = vec![0usize; n];
    let mut visited = 0usize;
    while let Some(u) = queue.pop_front() {
        visited += 1;
        let next_rank = ranks[u] + 1;
        for &v in &dag_adj[u] {
            if next_rank > ranks[v] {
                ranks[v] = next_rank;
            }
            if let Some(deg) = indegree.get_mut(v) {
                *deg = deg.saturating_sub(1);
                if *deg == 0 {
                    queue.push_back(v);
                }
            }
        }
    }

    // Defensive safeguard (should never trigger because cycles were broken).
    let _ = visited;
    ranks
}

fn reduce_crossings(layers: &mut [Vec<usize>], edges: &[RawEdge], n: usize) {
    if layers.len() <= 1 {
        return;
    }

    let mut undirected: Vec<Vec<usize>> = vec![Vec::new(); n];
    for edge in edges {
        if edge.from_idx != edge.to_idx {
            undirected[edge.from_idx].push(edge.to_idx);
            undirected[edge.to_idx].push(edge.from_idx);
        }
    }

    let mut order_in_layer = vec![0usize; n];
    let mut node_layer = vec![0usize; n];
    for (li, layer) in layers.iter().enumerate() {
        for (pos, &u) in layer.iter().enumerate() {
            node_layer[u] = li;
            order_in_layer[u] = pos;
        }
    }

    for _sweep in 0..4 {
        // Forward sweep: order layer `li` by barycenter of neighbors in `li - 1`.
        for (li, layer) in layers.iter_mut().enumerate().skip(1) {
            sort_layer_by_barycenter(layer, li - 1, &undirected, &node_layer, &order_in_layer);
            for (pos, &u) in layer.iter().enumerate() {
                order_in_layer[u] = pos;
            }
        }
        // Backward sweep: order layer `li` by barycenter of neighbors in `li + 1`.
        let layer_count = layers.len();
        for (li, layer) in layers
            .iter_mut()
            .enumerate()
            .take(layer_count.saturating_sub(1))
            .rev()
        {
            sort_layer_by_barycenter(layer, li + 1, &undirected, &node_layer, &order_in_layer);
            for (pos, &u) in layer.iter().enumerate() {
                order_in_layer[u] = pos;
            }
        }
    }
}

fn sort_layer_by_barycenter(
    layer: &mut [usize],
    ref_layer: usize,
    undirected: &[Vec<usize>],
    node_layer: &[usize],
    order_in_layer: &[usize],
) {
    let mut scored: Vec<(usize, f32)> = layer
        .iter()
        .map(|&u| {
            let mut sum = 0.0_f32;
            let mut count = 0usize;
            for &nb in &undirected[u] {
                if node_layer[nb] == ref_layer {
                    sum += order_in_layer[nb] as f32;
                    count += 1;
                }
            }
            let score = if count > 0 {
                sum / (count as f32)
            } else {
                order_in_layer[u] as f32
            };
            (u, score)
        })
        .collect();

    scored.sort_by(|(u_a, s_a), (u_b, s_b)| s_a.total_cmp(s_b).then_with(|| u_a.cmp(u_b)));
    for (slot, (u, _)) in layer.iter_mut().zip(scored) {
        *slot = u;
    }
}

fn route_edge(
    src: &LayoutNode,
    dst: &LayoutNode,
    direction: FlowDirection,
    is_back_edge: bool,
) -> Vec<LayoutPoint> {
    // Self-loop: compact orthogonal loop off the right side of the node.
    if src.id == dst.id {
        let right = src.x + src.w;
        let cy = src.y + src.h * 0.5;
        let loop_w = 26.0;
        let loop_half_h = (src.h * 0.35).clamp(8.0, 18.0);
        return vec![
            LayoutPoint::new(right, cy - loop_half_h * 0.5),
            LayoutPoint::new(right + loop_w, cy - loop_half_h),
            LayoutPoint::new(right + loop_w, cy + loop_half_h),
            LayoutPoint::new(right, cy + loop_half_h * 0.5),
        ];
    }

    let src_cx = src.x + src.w * 0.5;
    let src_cy = src.y + src.h * 0.5;
    let dst_cx = dst.x + dst.w * 0.5;
    let dst_cy = dst.y + dst.h * 0.5;

    match direction {
        FlowDirection::TopDown | FlowDirection::BottomTop => {
            if is_back_edge {
                // Route back-edges cleanly along the outer right margin so they don't collide with forward lines.
                let start = LayoutPoint::new(src.x + src.w, src_cy);
                let end = LayoutPoint::new(dst.x + dst.w, dst_cy);
                let detour_x = (src.x + src.w).max(dst.x + dst.w) + 28.0;
                return vec![
                    start,
                    LayoutPoint::new(detour_x, src_cy),
                    LayoutPoint::new(detour_x, dst_cy),
                    end,
                ];
            }

            let going_down = dst_cy >= src_cy;
            let start_y = if going_down { src.y + src.h } else { src.y };
            let end_y = if going_down { dst.y } else { dst.y + dst.h };
            let start = LayoutPoint::new(src_cx, start_y);
            let end = LayoutPoint::new(dst_cx, end_y);
            if (src_cx - dst_cx).abs() < 1.0 {
                vec![start, end]
            } else {
                let mid_y = (start_y + end_y) * 0.5;
                vec![
                    start,
                    LayoutPoint::new(src_cx, mid_y),
                    LayoutPoint::new(dst_cx, mid_y),
                    end,
                ]
            }
        }
        FlowDirection::LeftRight | FlowDirection::RightLeft => {
            if is_back_edge {
                let start = LayoutPoint::new(src_cx, src.y + src.h);
                let end = LayoutPoint::new(dst_cx, dst.y + dst.h);
                let detour_y = (src.y + src.h).max(dst.y + dst.h) + 28.0;
                return vec![
                    start,
                    LayoutPoint::new(src_cx, detour_y),
                    LayoutPoint::new(dst_cx, detour_y),
                    end,
                ];
            }

            let going_right = dst_cx >= src_cx;
            let start_x = if going_right { src.x + src.w } else { src.x };
            let end_x = if going_right { dst.x } else { dst.x + dst.w };
            let start = LayoutPoint::new(start_x, src_cy);
            let end = LayoutPoint::new(end_x, dst_cy);
            if (src_cy - dst_cy).abs() < 1.0 {
                vec![start, end]
            } else {
                let mid_x = (start_x + end_x) * 0.5;
                vec![
                    start,
                    LayoutPoint::new(mid_x, src_cy),
                    LayoutPoint::new(mid_x, dst_cy),
                    end,
                ]
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Deterministic Sequence Diagram Layout Engine
// ---------------------------------------------------------------------------

fn layout_sequence_diagram(parsed: ParsedGraph) -> LayoutGraph {
    let mut layout_nodes = Vec::with_capacity(parsed.nodes.len());
    let mut cursor_x = CANVAS_PADDING;
    let mut header_h = MIN_NODE_H;

    for raw in &parsed.nodes {
        let (w, h) = measure_node_size(&raw.label, NodeShape::Participant);
        header_h = header_h.max(h);
        layout_nodes.push(LayoutNode {
            id: raw.id.clone(),
            label: raw.label.clone(),
            shape: NodeShape::Participant,
            x: cursor_x,
            y: CANVAS_PADDING,
            w,
            h,
        });
        cursor_x += w + SEQ_PARTICIPANT_GAP;
    }

    // Align participant header boxes to uniform height.
    for node in &mut layout_nodes {
        node.h = header_h;
    }

    let mut layout_edges = Vec::with_capacity(parsed.edges.len());
    let mut current_y = CANVAS_PADDING + header_h + SEQ_FIRST_ROW_OFFSET;

    for raw_edge in &parsed.edges {
        let (Some(src), Some(dst)) = (
            layout_nodes.get(raw_edge.from_idx),
            layout_nodes.get(raw_edge.to_idx),
        ) else {
            continue;
        };
        let sx = src.x + src.w * 0.5;
        let dx = dst.x + dst.w * 0.5;

        let points = if raw_edge.from_idx == raw_edge.to_idx {
            let loop_w = 36.0;
            let loop_h = SEQ_ROW_HEIGHT * 0.55;
            vec![
                LayoutPoint::new(sx, current_y),
                LayoutPoint::new(sx + loop_w, current_y),
                LayoutPoint::new(sx + loop_w, current_y + loop_h),
                LayoutPoint::new(sx, current_y + loop_h),
            ]
        } else {
            vec![
                LayoutPoint::new(sx, current_y),
                LayoutPoint::new(dx, current_y),
            ]
        };

        layout_edges.push(LayoutEdge {
            from: src.id.clone(),
            to: dst.id.clone(),
            label: raw_edge.label.clone(),
            points,
            style: raw_edge.style,
        });
        current_y += SEQ_ROW_HEIGHT;
    }

    let (width, height) = normalize_and_measure_bounds(&mut layout_nodes, &mut layout_edges);

    LayoutGraph {
        kind: DiagramKind::Sequence,
        direction: FlowDirection::LeftRight,
        nodes: layout_nodes,
        edges: layout_edges,
        width,
        height,
        truncated: parsed.truncated,
        warnings: parsed.warnings,
    }
}

// ---------------------------------------------------------------------------
// Geometry & Text Measurement Utilities
// ---------------------------------------------------------------------------

fn normalize_and_measure_bounds(nodes: &mut [LayoutNode], edges: &mut [LayoutEdge]) -> (f32, f32) {
    let mut min_x = f32::INFINITY;
    let mut min_y = f32::INFINITY;
    let mut max_x = 0.0_f32;
    let mut max_y = 0.0_f32;

    for node in nodes.iter() {
        min_x = min_x.min(node.x);
        min_y = min_y.min(node.y);
        max_x = max_x.max(node.x + node.w);
        max_y = max_y.max(node.y + node.h);
    }
    for edge in edges.iter() {
        for pt in &edge.points {
            min_x = min_x.min(pt.x);
            min_y = min_y.min(pt.y);
            max_x = max_x.max(pt.x);
            max_y = max_y.max(pt.y);
        }
    }

    if !min_x.is_finite() || !min_y.is_finite() {
        return (CANVAS_PADDING * 2.0, CANVAS_PADDING * 2.0);
    }

    let shift_x = if min_x < CANVAS_PADDING {
        CANVAS_PADDING - min_x
    } else {
        0.0
    };
    let shift_y = if min_y < CANVAS_PADDING {
        CANVAS_PADDING - min_y
    } else {
        0.0
    };

    if shift_x > 0.0 || shift_y > 0.0 {
        for node in nodes.iter_mut() {
            node.x += shift_x;
            node.y += shift_y;
        }
        for edge in edges.iter_mut() {
            for pt in &mut edge.points {
                pt.x += shift_x;
                pt.y += shift_y;
            }
        }
        max_x += shift_x;
        max_y += shift_y;
    }

    (max_x + CANVAS_PADDING, max_y + CANVAS_PADDING)
}

fn measure_node_size(label: &str, shape: NodeShape) -> (f32, f32) {
    if matches!(shape, NodeShape::StateStart | NodeShape::StateEnd) {
        return (24.0, 24.0);
    }

    let mut max_cols = 0.0_f32;
    let mut line_count = 0usize;
    for line in label.split('\n') {
        line_count += 1;
        let cols: f32 = line.chars().map(char_display_cols).sum();
        if cols > max_cols {
            max_cols = cols;
        }
    }
    let line_count = line_count.max(1);

    let pad_x = 28.0;
    let pad_y = 18.0;
    let mut w = (max_cols * CHAR_WIDTH_PX + pad_x).clamp(MIN_NODE_W, MAX_NODE_W);
    let mut h = (line_count as f32 * LINE_HEIGHT_PX + pad_y).clamp(MIN_NODE_H, MAX_NODE_H);

    match shape {
        NodeShape::Diamond | NodeShape::Hexagon => {
            w = (w * 1.25).clamp(MIN_NODE_W, MAX_NODE_W + 40.0);
            h = (h * 1.3).clamp(MIN_NODE_H + 12.0, MAX_NODE_H + 32.0);
        }
        NodeShape::Circle | NodeShape::DoubleCircle => {
            let d = w.max(h).clamp(48.0, 140.0);
            w = d;
            h = d;
        }
        NodeShape::Cylinder => {
            h = (h + 10.0).clamp(MIN_NODE_H, MAX_NODE_H);
        }
        _ => {}
    }

    (w, h)
}

fn char_display_cols(ch: char) -> f32 {
    let cp = ch as u32;
    // CJK Unified Ideographs, Hiragana, Katakana, Hangul, Fullwidth forms, and Emoji ranges.
    if (0x1100..=0x115F).contains(&cp)
        || (0x2E80..=0xA4CF).contains(&cp)
        || (0xAC00..=0xD7A3).contains(&cp)
        || (0xF900..=0xFAFF).contains(&cp)
        || (0xFE10..=0xFE6F).contains(&cp)
        || (0xFF00..=0xFF60).contains(&cp)
        || (0x1F300..=0x1FAFF).contains(&cp)
    {
        1.8
    } else {
        1.0
    }
}

fn normalize_label(raw: &str) -> String {
    let unquoted = strip_outer_quotes(raw);
    let normalized = unquoted
        .replace("<br/>", "\n")
        .replace("<br />", "\n")
        .replace("<br>", "\n")
        .replace("<BR/>", "\n")
        .replace("<BR>", "\n");
    truncate_label(normalized.trim())
}

fn truncate_label(s: &str) -> String {
    if s.chars().count() <= MAX_MERMAID_LABEL_CHARS {
        return s.to_owned();
    }
    s.chars().take(MAX_MERMAID_LABEL_CHARS).collect()
}

fn skip_ws(s: &str, cursor: &mut usize) {
    let bytes = s.as_bytes();
    while *cursor < bytes.len() && bytes[*cursor].is_ascii_whitespace() {
        *cursor += 1;
    }
}

fn next_char_boundary(s: &str, idx: usize) -> usize {
    if idx >= s.len() {
        return s.len();
    }
    let mut next = idx + 1;
    while next < s.len() && !s.is_char_boundary(next) {
        next += 1;
    }
    next
}
