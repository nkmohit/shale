//! Pure-Rust, zero-external-dependency Mermaid diagram parser and deterministic layered
//! layout engine.
//!
//! Supports the highest-value Mermaid diagram families for native GPUI vector rendering:
//! - `flowchart` / `graph` (`TD`, `TB`, `LR`, `BT`, `RL`) with node shapes, edge labels,
//!   links of any length, chained edges, `&` fan-in/fan-out, titled (and nested) subgraph
//!   containers that edges can target, and cycle-safe Sugiyama layering.
//! - `sequenceDiagram` with explicit/implicit participants, actors, message arrows,
//!   self-messages, and control blocks (`loop`, `alt`, `opt`, `par`, `rect`).
//! - `stateDiagram-v2` (and `stateDiagram`) with `[*]` start/end states, transitions,
//!   descriptions, `<<fork>>`/`<<join>>`/`<<choice>>` pseudo-states, and composite state
//!   containers with their own scoped `[*]` start/end states.
//!
//! All parsing and layout passes enforce strict bounded input caps and guarantee zero
//! panics and deterministic coordinates on valid, cyclic, Unicode/CJK, or malformed input.

use std::collections::{BTreeMap, VecDeque};

use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Maximum input size in bytes accepted by [`parse_and_layout_mermaid`].
pub const MAX_MERMAID_INPUT_BYTES: usize = 128 * 1024;
/// Maximum number of nodes laid out in a single diagram. Subgraphs and composite states
/// count against the same budget.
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
/// Space between a group's border and its members.
const GROUP_PADDING: f32 = 20.0;
/// Extra strip above a titled group's members that holds the title.
const GROUP_TITLE_H: f32 = 20.0;
/// Distance by which back-edges and self-loops may leave the box of the node they start from.
const EDGE_DETOUR: f32 = 28.0;
const FORK_BAR_LENGTH: f32 = 72.0;
const FORK_BAR_THICKNESS: f32 = 8.0;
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
    /// `<<fork>>` / `<<join>>` synchronization bar, drawn without its label.
    StateFork,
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

/// A titled container drawn around its members (`subgraph` or composite `state`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LayoutGroup {
    pub id: String,
    /// Single-line title. Empty when the source gives the group neither an id nor a title.
    pub title: String,
    /// Id of the directly enclosing group, if any.
    pub parent: Option<String>,
    /// Ids of the nodes directly inside this group (nested groups name it as `parent`).
    pub members: Vec<String>,
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

/// A routed diagram edge connecting `from` to `to` along `points`. Either end may be the id
/// of a [`LayoutNode`] or of a [`LayoutGroup`].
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
    /// Containers in paint order: an enclosing group always precedes the groups inside it.
    #[serde(default)]
    pub groups: Vec<LayoutGroup>,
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
        if parsed.is_empty() {
            return Err(MermaidError::NoContent);
        }
        return Ok(layout_layered_graph(
            DiagramKind::Flowchart,
            parsed.resolve_groups(NodeShape::Rectangle),
        ));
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
        if parsed.is_empty() {
            return Err(MermaidError::NoContent);
        }
        return Ok(layout_layered_graph(
            DiagramKind::State,
            parsed.resolve_groups(NodeShape::Rounded),
        ));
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
        for group in &self.groups {
            out.push_str(&format!(
                "  group {} [{}]: {}\n",
                group.id,
                group.title,
                group.members.join(", ")
            ));
        }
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
    /// Innermost group that mentions this node (index into [`ParsedGraph::groups`]).
    group: Option<usize>,
}

struct RawGroup {
    id: String,
    /// Explicit title from the source; `None` falls back to the label or id.
    title: Option<String>,
    parent: Option<usize>,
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
    groups: Vec<RawGroup>,
    group_index: BTreeMap<String, usize>,
    /// Group that receives new nodes at each open block level (at most
    /// [`MAX_MERMAID_NESTING`] entries).
    open_blocks: Vec<Option<usize>>,
    /// Open blocks beyond [`MAX_MERMAID_NESTING`]; their content is skipped.
    overflow_blocks: usize,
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
            groups: Vec::new(),
            group_index: BTreeMap::new(),
            open_blocks: Vec::new(),
            overflow_blocks: 0,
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
        self.ensure_node_with_exact_id(truncate_label(id.trim()), label, shape, default_shape)
    }

    /// Like [`Self::ensure_node`] for an id that is already bounded, so that a suffix added by
    /// the parser is never truncated away.
    fn ensure_node_with_exact_id(
        &mut self,
        clean_id: String,
        label: Option<&str>,
        shape: Option<NodeShape>,
        default_shape: NodeShape,
    ) -> Option<usize> {
        if clean_id.is_empty() {
            return None;
        }
        let current_group = self.current_group();
        if let Some(&idx) = self.node_index.get(&clean_id) {
            // As in Mermaid, a node belongs to the first group that mentions it, and a group
            // nested inside that one may still claim it.
            let claimed_by = self.nodes.get(idx).and_then(|node| node.group);
            let claims_node = current_group.is_some_and(|group| {
                claimed_by.is_none_or(|owner| self.group_encloses(owner, group))
            });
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
                if claims_node {
                    node.group = current_group;
                }
            }
            return Some(idx);
        }

        if !self.has_node_budget() {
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
            group: current_group,
        });
        self.node_index.insert(clean_id, idx);
        Some(idx)
    }

    fn is_empty(&self) -> bool {
        self.nodes.is_empty() && self.groups.is_empty()
    }

    /// Checks the budget shared by nodes and groups, recording the truncation when it is spent.
    fn has_node_budget(&mut self) -> bool {
        if self.nodes.len() + self.groups.len() < MAX_MERMAID_NODES {
            return true;
        }
        if !self.truncated {
            self.truncated = true;
            self.warnings.push(format!(
                "diagram exceeded {MAX_MERMAID_NODES} nodes and was truncated"
            ));
        }
        false
    }

    fn current_group(&self) -> Option<usize> {
        self.open_blocks.last().copied().flatten()
    }

    /// Whether `outer` is a strict ancestor of `inner`.
    fn group_encloses(&self, outer: usize, inner: usize) -> bool {
        let mut cursor = self.groups[inner].parent;
        while let Some(group) = cursor {
            if group == outer {
                return true;
            }
            cursor = self.groups[group].parent;
        }
        false
    }

    /// Enters a `subgraph` / composite `state` block. An empty `id` gets a generated one, and
    /// an id that was already declared reopens that group.
    fn open_group(&mut self, id: &str, title: Option<&str>) {
        if self.open_blocks.len() >= MAX_MERMAID_NESTING {
            if !self.truncated {
                self.truncated = true;
                self.warnings.push(format!(
                    "block nesting exceeded {MAX_MERMAID_NESTING} levels"
                ));
            }
            self.overflow_blocks += 1;
            return;
        }

        let parent = self.current_group();
        let mut clean_id = truncate_label(id.trim());
        if clean_id.is_empty() {
            clean_id = format!("subGraph{}", self.groups.len());
        }
        let title = title.map(normalize_label);
        let group = if let Some(&existing) = self.group_index.get(&clean_id) {
            if title.is_some() {
                self.groups[existing].title = title;
            }
            Some(existing)
        } else if self.has_node_budget() {
            let idx = self.groups.len();
            self.groups.push(RawGroup {
                id: clean_id.clone(),
                title,
                parent,
            });
            self.group_index.insert(clean_id, idx);
            Some(idx)
        } else {
            // Out of budget: keep the block balanced and let its content join the parent.
            parent
        };
        self.open_blocks.push(group);
    }

    fn close_group(&mut self) {
        if self.overflow_blocks > 0 {
            self.overflow_blocks -= 1;
        } else {
            self.open_blocks.pop();
        }
    }

    /// Whether the parser is inside a block that is nested too deeply to be kept.
    fn is_skipping_content(&self) -> bool {
        self.overflow_blocks > 0
    }

    /// Number of group levels in the subtree rooted at `group`, including itself.
    fn group_height(&self, group: usize) -> usize {
        (0..self.groups.len())
            .filter_map(|candidate| {
                let mut levels = 1usize;
                let mut cursor = candidate;
                while cursor != group {
                    cursor = self.groups[cursor].parent?;
                    levels += 1;
                }
                Some(levels)
            })
            .max()
            .unwrap_or(1)
    }

    fn group_depth(&self, group: usize) -> usize {
        let mut depth = 1usize;
        let mut cursor = self.groups[group].parent;
        while let Some(parent) = cursor {
            depth += 1;
            cursor = self.groups[parent].parent;
        }
        depth
    }

    /// Turns the parsed source into the graph that is laid out.
    ///
    /// A statement can name a group before or after the block that declares it, so the parser
    /// records every mention as an ordinary node. Here those stand-ins are replaced by the
    /// group itself, which is what attaches edges to containers. A group without any members
    /// becomes a plain node, as in Mermaid.
    fn resolve_groups(mut self, empty_group_shape: NodeShape) -> GroupedGraph {
        let stand_ins: Vec<Option<usize>> = self
            .groups
            .iter()
            .map(|group| self.node_index.get(&group.id).copied())
            .collect();

        // `subgraph outer` may list a group that is declared elsewhere: nest it there, unless
        // that would form a cycle or exceed the nesting bound.
        for (group, stand_in) in stand_ins.iter().enumerate() {
            let Some(new_parent) = stand_in.and_then(|node| self.nodes[node].group) else {
                continue;
            };
            let refines_parent = self.groups[group]
                .parent
                .is_none_or(|parent| self.group_encloses(parent, new_parent));
            if refines_parent
                && new_parent != group
                && !self.group_encloses(group, new_parent)
                && self.group_depth(new_parent) + self.group_height(group) <= MAX_MERMAID_NESTING
            {
                self.groups[group].parent = Some(new_parent);
            }
        }

        let mut group_of_stand_in = vec![None; self.nodes.len()];
        for (group, stand_in) in stand_ins.iter().enumerate() {
            if let Some(node) = *stand_in {
                group_of_stand_in[node] = Some(group);
            }
        }

        // A childless group is demoted to a node, so any group with a child stays a container.
        let mut is_container = vec![false; self.groups.len()];
        for (node, raw) in self.nodes.iter().enumerate() {
            if group_of_stand_in[node].is_none()
                && let Some(group) = raw.group
            {
                is_container[group] = true;
            }
        }
        for group in &self.groups {
            if let Some(parent) = group.parent {
                is_container[parent] = true;
            }
        }

        for (group, stand_in) in stand_ins.iter().enumerate() {
            let raw = &self.groups[group];
            let title = match (&raw.title, stand_in) {
                (Some(title), _) => title.clone(),
                (None, Some(node)) => self.nodes[*node].label.clone(),
                (None, None) => raw.id.clone(),
            };
            if !is_container[group] {
                let label = if title.is_empty() {
                    raw.id.clone()
                } else {
                    title.clone()
                };
                let demoted = RawNode {
                    id: raw.id.clone(),
                    label,
                    shape: empty_group_shape,
                    group: raw.parent,
                };
                if let Some(node) = *stand_in {
                    self.nodes[node] = demoted;
                    group_of_stand_in[node] = None;
                } else {
                    self.nodes.push(demoted);
                    group_of_stand_in.push(None);
                }
            }
            self.groups[group].title = Some(title.replace('\n', " "));
        }

        // Renumber into items: remaining nodes first, then containers.
        let node_count = group_of_stand_in.iter().filter(|g| g.is_none()).count();
        let mut container_item = vec![None; self.groups.len()];
        let mut next_item = node_count;
        for (group, _) in is_container.iter().enumerate().filter(|(_, c)| **c) {
            container_item[group] = Some(next_item);
            next_item += 1;
        }
        let item_of_group = |group: Option<usize>| group.and_then(|g| container_item[g]);

        let mut nodes = Vec::with_capacity(node_count);
        let mut parents = Vec::with_capacity(next_item);
        let mut item_of_node = Vec::with_capacity(self.nodes.len());
        for (raw, stand_in_for) in self.nodes.into_iter().zip(&group_of_stand_in) {
            if stand_in_for.is_some() {
                item_of_node.push(item_of_group(*stand_in_for));
            } else {
                item_of_node.push(Some(nodes.len()));
                parents.push(item_of_group(raw.group));
                nodes.push(raw);
            }
        }
        let mut containers = Vec::with_capacity(next_item - node_count);
        for (group, raw) in self.groups.into_iter().enumerate() {
            if is_container[group] {
                parents.push(item_of_group(raw.parent));
                containers.push(Container {
                    id: raw.id,
                    title: raw.title.unwrap_or_default(),
                });
            }
        }

        let edges = self
            .edges
            .into_iter()
            .filter_map(|edge| {
                Some(RawEdge {
                    from_idx: (*item_of_node.get(edge.from_idx)?)?,
                    to_idx: (*item_of_node.get(edge.to_idx)?)?,
                    ..edge
                })
            })
            .collect();

        GroupedGraph {
            direction: self.direction,
            nodes,
            containers,
            parents,
            edges,
            truncated: self.truncated,
            warnings: self.warnings,
        }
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

struct Container {
    id: String,
    title: String,
}

/// Parsed graph with every group mention resolved. An *item* is either a node (index into
/// `nodes`) or, from `nodes.len()` on, a container; edges and `parents` use item indices.
struct GroupedGraph {
    direction: FlowDirection,
    nodes: Vec<RawNode>,
    containers: Vec<Container>,
    /// Enclosing container item of each item. Acyclic and at most [`MAX_MERMAID_NESTING`] deep.
    parents: Vec<Option<usize>>,
    edges: Vec<RawEdge>,
    truncated: bool,
    warnings: Vec<String>,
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
                let (id, title) = parse_subgraph_heading(stmt.get(8..).unwrap_or(""));
                graph.open_group(&id, title.as_deref());
                continue;
            }
            if lower == "end" {
                graph.close_group();
                continue;
            }
            if graph.is_skipping_content() {
                continue;
            }
            if lower.starts_with("direction ") {
                if graph.open_blocks.is_empty()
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

/// Splits the text after `subgraph` into an id and an explicit title. The id is empty when a
/// free-form title is all there is, since such a title cannot be an edge target.
fn parse_subgraph_heading(heading: &str) -> (String, Option<String>) {
    let heading = heading.trim();
    if !heading.starts_with('"')
        && let Some(open) = heading.find('[')
        && let Some(title) = heading.get(open + 1..).and_then(|t| t.strip_suffix(']'))
    {
        let id = heading.get(..open).unwrap_or("").trim().to_owned();
        return (id, Some(strip_outer_quotes(title)));
    }
    let text = strip_outer_quotes(heading);
    if text.is_empty() || text.contains(char::is_whitespace) {
        (String::new(), Some(text))
    } else {
        (text, None)
    }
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

/// Line family of a flowchart link.
#[derive(Clone, Copy, PartialEq, Eq)]
enum LinkLine {
    Normal,
    Dotted,
    Thick,
}

/// A link operator at the start of a string. Links may be any length (`-->`, `---->`, `-..->`).
struct LinkToken {
    line: LinkLine,
    len: usize,
    /// `>`, `x`, or `o` at the end of the link.
    head: Option<u8>,
    /// `true` for `--`, `==`, and `-.`, which only start a link whose label follows inline.
    opens_label: bool,
}

impl LinkToken {
    fn style(&self) -> EdgeStyle {
        match self.line {
            LinkLine::Normal if self.head.is_none() => EdgeStyle::Open,
            LinkLine::Normal => EdgeStyle::Solid,
            LinkLine::Dotted => EdgeStyle::Dashed,
            LinkLine::Thick => EdgeStyle::Thick,
        }
    }
}

fn count_leading(bytes: &[u8], wanted: u8) -> usize {
    bytes.iter().take_while(|&&b| b == wanted).count()
}

/// Reads the head after a link body. `x` and `o` can also begin the target id (`A---order`),
/// so they count as heads only before a separator, or when `required` because the body alone
/// is not a complete link (`--x`).
fn link_head(after_body: &[u8], required: bool) -> Option<u8> {
    match after_body.first() {
        Some(b'>') => Some(b'>'),
        Some(&head @ (b'x' | b'o'))
            if required
                || after_body
                    .get(1)
                    .is_some_and(|b| b.is_ascii_whitespace() || *b == b'|') =>
        {
            Some(head)
        }
        _ => None,
    }
}

/// Matches a link body and end head (without a start head) at the beginning of `bytes`.
fn match_link(bytes: &[u8]) -> Option<LinkToken> {
    let first = *bytes.first()?;
    if first == b'-' && bytes.get(1) == Some(&b'.') {
        let body = 1 + count_leading(&bytes[1..], b'.');
        if bytes.get(body) != Some(&b'-') {
            return Some(LinkToken {
                line: LinkLine::Dotted,
                len: 2,
                head: None,
                opens_label: true,
            });
        }
        let head = link_head(&bytes[body + 1..], false);
        return Some(LinkToken {
            line: LinkLine::Dotted,
            len: body + 1 + usize::from(head.is_some()),
            head,
            opens_label: false,
        });
    }

    let line = match first {
        b'-' => LinkLine::Normal,
        b'=' => LinkLine::Thick,
        _ => return None,
    };
    let body = count_leading(bytes, first);
    if body < 2 {
        return None;
    }
    let head = link_head(&bytes[body..], body == 2);
    Some(LinkToken {
        line,
        len: body + usize::from(head.is_some()),
        head,
        opens_label: body == 2 && head.is_none(),
    })
}

/// Finds the link that ends an inline label (`-- label -->`), returning its offset in `s`.
fn find_label_close(s: &str, line: LinkLine) -> Option<(usize, LinkToken)> {
    let bytes = s.as_bytes();
    // A quoted label may itself contain link characters.
    let quote_start = bytes.iter().take_while(|b| b.is_ascii_whitespace()).count();
    let mut i = 0usize;
    if bytes.get(quote_start) == Some(&b'"')
        && let Some(quoted_len) = s.get(quote_start + 1..).and_then(|rest| rest.find('"'))
    {
        i = quote_start + quoted_len + 2;
    }

    // Every step skips a whole run, so the scan stays linear on untrusted input.
    while i < bytes.len() {
        let byte = bytes[i];
        match line {
            LinkLine::Dotted if byte == b'.' => {
                let dots = count_leading(&bytes[i..], b'.');
                if bytes.get(i + dots) == Some(&b'-') {
                    let head = link_head(&bytes[i + dots + 1..], false);
                    let token = LinkToken {
                        line,
                        len: dots + 1 + usize::from(head.is_some()),
                        head,
                        opens_label: false,
                    };
                    return Some((i, token));
                }
                i += dots;
            }
            LinkLine::Normal | LinkLine::Thick if matches!(byte, b'-' | b'=') => {
                if let Some(token) = match_link(&bytes[i..])
                    && token.line == line
                    && !token.opens_label
                {
                    return Some((i, token));
                }
                i += count_leading(&bytes[i..], byte);
            }
            _ => i += 1,
        }
    }
    None
}

fn starts_with_arrow(s: &str) -> bool {
    let bytes = s.as_bytes();
    // `x` and `o` start heads are not recognized here: they would split ids such as `box-->A`.
    match_link(bytes.strip_prefix(b"<").unwrap_or(bytes)).is_some()
}

fn parse_flowchart_arrow(stmt: &str, cursor: &mut usize) -> Option<ParsedArrow> {
    skip_ws(stmt, cursor);
    let bytes = stmt.as_bytes();
    let start_head = bytes
        .get(*cursor)
        .copied()
        .filter(|b| matches!(b, b'<' | b'x' | b'o'));
    let body_start = *cursor + usize::from(start_head.is_some());
    let mut link = match_link(bytes.get(body_start..)?)?;
    *cursor = body_start + link.len;

    let label = if link.opens_label {
        // Inline label: `-- label -->`, `-. label .->`, `== label ==>`.
        let rest = stmt.get(*cursor..)?;
        let (label_len, close) = find_label_close(rest, link.line)?;
        let mut label = rest.get(..label_len)?.trim();
        if close.line == LinkLine::Dotted {
            // `-. label -.->` closes with a full dotted link.
            label = label.strip_suffix('-').unwrap_or(label);
        }
        *cursor += label_len + close.len;
        link = close;
        Some(strip_outer_quotes(label))
    } else {
        parse_pipe_label(stmt, cursor)
    };

    Some(ParsedArrow {
        style: link.style(),
        label: label.filter(|l| !l.is_empty()),
        bidirectional: matches!(
            (start_head, link.head),
            (Some(b'<'), Some(b'>')) | (Some(b'x'), Some(b'x')) | (Some(b'o'), Some(b'o'))
        ),
    })
}

/// Parses an optional `|label|` immediately after a link.
fn parse_pipe_label(stmt: &str, cursor: &mut usize) -> Option<String> {
    skip_ws(stmt, cursor);
    let after_pipe = stmt.get(*cursor..)?.strip_prefix('|')?;
    let Some(label_len) = after_pipe.find('|') else {
        *cursor = stmt.len();
        return None;
    };
    *cursor += label_len + 2;
    after_pipe.get(..label_len).map(strip_outer_quotes)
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
            graph.close_group();
            continue;
        }
        if graph.is_skipping_content() {
            if trimmed.ends_with('{') {
                graph.open_group("", None);
            }
            continue;
        }

        if lower.starts_with("direction ") {
            if graph.open_blocks.is_empty()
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
            let (body_part, stereotype) = split_state_stereotype(body_part);
            let (id, label) = match split_as_alias(body_part) {
                Some((quoted_label, id)) => (id.trim(), Some(strip_outer_quotes(quoted_label))),
                None => (body_part, None),
            };
            if opens_block {
                graph.open_group(id, label.as_deref());
            } else {
                let shape = stereotype.unwrap_or(NodeShape::Rounded);
                let label = label.unwrap_or_else(|| strip_outer_quotes(id));
                graph.ensure_node(id, Some(&label), Some(shape), shape);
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

            let from_idx = ensure_transition_state(&mut graph, lhs, NodeShape::StateStart);
            let to_idx = ensure_transition_state(&mut graph, rhs, NodeShape::StateEnd);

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

/// Resolves one side of a transition. `[*]` means the start or end state of the innermost
/// composite state, so each composite gets its own pair (`Running.__start__`).
fn ensure_transition_state(
    graph: &mut ParsedGraph,
    id: &str,
    pseudo_state: NodeShape,
) -> Option<usize> {
    if id != "[*]" {
        return graph.ensure_node(id, None, None, NodeShape::Rounded);
    }
    let (name, label) = if pseudo_state == NodeShape::StateStart {
        ("__start__", "●")
    } else {
        ("__end__", "◉")
    };
    let scoped_id = match graph.current_group() {
        Some(group) => format!("{}.{name}", graph.groups[group].id),
        None => name.to_owned(),
    };
    graph.ensure_node_with_exact_id(scoped_id, Some(label), Some(pseudo_state), pseudo_state)
}

/// Splits a trailing `<<fork>>`, `<<join>>`, or `<<choice>>` (also spelled `[[fork]]`) from a
/// state declaration. Unknown stereotypes are dropped from the name as well.
fn split_state_stereotype(declaration: &str) -> (&str, Option<NodeShape>) {
    for (open, close) in [("<<", ">>"), ("[[", "]]")] {
        if let Some(body) = declaration.strip_suffix(close)
            && let Some(start) = body.rfind(open)
        {
            let name = body.get(start + open.len()..).unwrap_or("").trim();
            let shape = match name.to_ascii_lowercase().as_str() {
                "fork" | "join" => Some(NodeShape::StateFork),
                "choice" => Some(NodeShape::Diamond),
                _ => None,
            };
            return (body.get(..start).unwrap_or("").trim(), shape);
        }
    }
    (declaration, None)
}

// ---------------------------------------------------------------------------
// Deterministic Layered Layout Engine (Flowchart & State)
// ---------------------------------------------------------------------------

/// Edge between two siblings of one scope, as positions in that scope's child list.
type SiblingEdge = (usize, usize);

/// Lays out the graph scope by scope, innermost containers first. Each container is arranged
/// like a small diagram of its own and then takes part in its parent's layering as one box.
/// Containers therefore enclose exactly their members, and siblings never overlap.
fn layout_layered_graph(kind: DiagramKind, parsed: GroupedGraph) -> LayoutGraph {
    let node_count = parsed.nodes.len();
    let item_count = node_count + parsed.containers.len();
    let direction = parsed.direction;
    let horizontal = matches!(
        direction,
        FlowDirection::LeftRight | FlowDirection::RightLeft
    );

    // Node dimensions follow Unicode/CJK display width & shape. Container sizes are filled in
    // as their contents are laid out.
    let mut rects: Vec<Rect> = parsed
        .nodes
        .iter()
        .map(|node| {
            let (mut w, mut h) = measure_node_size(&node.label, node.shape);
            if node.shape == NodeShape::StateFork && horizontal {
                // The bar lies across the flow direction.
                std::mem::swap(&mut w, &mut h);
            }
            Rect {
                w,
                h,
                ..Rect::default()
            }
        })
        .collect();
    rects.resize(item_count, Rect::default());

    // Scope 0 is the canvas and scope `1 + c` is container `c`.
    let scope_of = |item: usize| parsed.parents[item].map_or(0, |parent| parent - node_count + 1);
    let mut children: Vec<Vec<usize>> = vec![Vec::new(); parsed.containers.len() + 1];
    let mut slot_in_scope = vec![0usize; item_count];
    for (item, slot) in slot_in_scope.iter_mut().enumerate() {
        let scope = scope_of(item);
        *slot = children[scope].len();
        children[scope].push(item);
    }

    // An edge between different groups constrains the two boxes that hold its ends inside the
    // innermost scope that contains both.
    let boxes_of_edges: Vec<(usize, usize)> = parsed
        .edges
        .iter()
        .map(|edge| sibling_boxes(&parsed.parents, edge.from_idx, edge.to_idx))
        .collect();
    let mut scope_edges: Vec<Vec<SiblingEdge>> = vec![Vec::new(); children.len()];
    let mut edge_slots = Vec::with_capacity(parsed.edges.len());
    for &(from_box, to_box) in &boxes_of_edges {
        let edges = &mut scope_edges[scope_of(from_box)];
        edge_slots.push(edges.len());
        edges.push((slot_in_scope[from_box], slot_in_scope[to_box]));
    }

    // Containers ordered from the outside in.
    let mut containers_by_depth: Vec<(usize, usize)> = (node_count..item_count)
        .map(|item| {
            let depth = std::iter::successors(parsed.parents[item], |&p| parsed.parents[p]).count();
            (depth, item)
        })
        .collect();
    containers_by_depth.sort_unstable();

    let mut back_edges: Vec<Vec<bool>> = vec![Vec::new(); children.len()];
    let inner_scopes = containers_by_depth
        .iter()
        .rev()
        .map(|&(_, item)| item - node_count + 1);
    for scope in inner_scopes.chain([0]) {
        let origin = if scope == 0 { CANVAS_PADDING } else { 0.0 };
        let sizes: Vec<(f32, f32)> = children[scope]
            .iter()
            .map(|&item| (rects[item].w, rects[item].h))
            .collect();
        let (positions, is_back_edge) =
            arrange_layers(&sizes, &scope_edges[scope], direction, origin);
        for (&item, &(x, y)) in children[scope].iter().zip(&positions) {
            rects[item].x = x;
            rects[item].y = y;
        }

        if scope > 0 {
            let container = node_count + scope - 1;
            let content_w = extent(children[scope].iter().map(|&item| rects[item].right()));
            let content_h = extent(children[scope].iter().map(|&item| rects[item].bottom()));

            // Leave room for back-edges and self-loops to run inside the border.
            let has_back_edge = is_back_edge.contains(&true);
            let has_self_loop = parsed
                .edges
                .iter()
                .any(|edge| edge.from_idx == edge.to_idx && scope_of(edge.from_idx) == scope);
            let detour = EDGE_DETOUR + 8.0;
            let pad_right = if has_self_loop || (has_back_edge && !horizontal) {
                detour
            } else {
                GROUP_PADDING
            };
            let pad_bottom = if has_back_edge && horizontal {
                detour
            } else {
                GROUP_PADDING
            };

            let title = &parsed.containers[scope - 1].title;
            let (title_w, title_h) = if title.is_empty() {
                (0.0, 0.0)
            } else {
                (
                    measure_node_size(title, NodeShape::Rectangle).0,
                    GROUP_TITLE_H,
                )
            };
            let spare_w = (title_w - (GROUP_PADDING + content_w + pad_right)).max(0.0);
            for &item in &children[scope] {
                rects[item].x += GROUP_PADDING + spare_w * 0.5;
                rects[item].y += GROUP_PADDING + title_h;
            }
            rects[container].w = GROUP_PADDING + content_w + pad_right + spare_w;
            rects[container].h = GROUP_PADDING + title_h + content_h + pad_bottom;
        }
        back_edges[scope] = is_back_edge;
    }

    // Positions so far are relative to the enclosing container.
    for &(_, container) in &containers_by_depth {
        let Rect { x, y, .. } = rects[container];
        for &item in &children[container - node_count + 1] {
            rects[item].x += x;
            rects[item].y += y;
        }
    }

    let item_id = |item: usize| match parsed.nodes.get(item) {
        Some(node) => node.id.clone(),
        None => parsed.containers[item - node_count].id.clone(),
    };
    let mut layout_edges: Vec<LayoutEdge> = parsed
        .edges
        .iter()
        .enumerate()
        .map(|(edge_idx, edge)| {
            let (from_box, to_box) = boxes_of_edges[edge_idx];
            let is_back_edge = back_edges[scope_of(from_box)][edge_slots[edge_idx]];
            let (src, dst) = (rects[edge.from_idx], rects[edge.to_idx]);
            let points = if edge.from_idx == edge.to_idx {
                route_self_loop(src)
            } else if from_box == to_box {
                route_to_enclosing_group(src, dst, edge.from_idx == from_box)
            } else {
                let boxes = (rects[from_box], rects[to_box]);
                route_edge(src, dst, boxes, direction, is_back_edge)
            };
            LayoutEdge {
                from: item_id(edge.from_idx),
                to: item_id(edge.to_idx),
                label: edge.label.clone(),
                points,
                style: edge.style,
            }
        })
        .collect();

    let mut layout_groups: Vec<LayoutGroup> = containers_by_depth
        .iter()
        .map(|&(_, item)| {
            let Rect { x, y, w, h } = rects[item];
            LayoutGroup {
                id: item_id(item),
                title: parsed.containers[item - node_count].title.clone(),
                parent: parsed.parents[item].map(item_id),
                members: children[item - node_count + 1]
                    .iter()
                    .filter_map(|&child| parsed.nodes.get(child).map(|node| node.id.clone()))
                    .collect(),
                x,
                y,
                w,
                h,
            }
        })
        .collect();

    let mut layout_nodes: Vec<LayoutNode> = parsed
        .nodes
        .iter()
        .zip(&rects)
        .map(|(raw, &Rect { x, y, w, h })| LayoutNode {
            id: raw.id.clone(),
            label: raw.label.clone(),
            shape: raw.shape,
            x,
            y,
            w,
            h,
        })
        .collect();

    // Normalize coordinates so everything lies within [CANVAS_PADDING, width/height].
    let (width, height) =
        normalize_and_measure_bounds(&mut layout_nodes, &mut layout_groups, &mut layout_edges);

    LayoutGraph {
        kind,
        direction,
        nodes: layout_nodes,
        groups: layout_groups,
        edges: layout_edges,
        width,
        height,
        truncated: parsed.truncated,
        warnings: parsed.warnings,
    }
}

#[derive(Debug, Clone, Copy, Default)]
struct Rect {
    x: f32,
    y: f32,
    w: f32,
    h: f32,
}

impl Rect {
    fn right(self) -> f32 {
        self.x + self.w
    }

    fn bottom(self) -> f32 {
        self.y + self.h
    }

    fn center(self) -> (f32, f32) {
        (self.x + self.w * 0.5, self.y + self.h * 0.5)
    }
}

fn extent(ends: impl Iterator<Item = f32>) -> f32 {
    ends.fold(0.0_f32, f32::max)
}

/// Finds the sibling items that hold `a` and `b` in the innermost scope containing both. The
/// result is the same item twice when one end is the other or encloses it.
fn sibling_boxes(parents: &[Option<usize>], a: usize, b: usize) -> (usize, usize) {
    let chain = |item: usize| std::iter::successors(Some(item), |&i| parents[i]);
    for box_a in chain(a) {
        if let Some(box_b) = chain(b).find(|&box_b| parents[box_b] == parents[box_a]) {
            return (box_a, box_b);
        }
    }
    // Unreachable: the outermost items of both chains share the canvas as their scope.
    (a, b)
}

/// Assigns layered positions, starting at `origin`, to the boxes of one scope. Also reports
/// which edges run against the flow.
fn arrange_layers(
    sizes: &[(f32, f32)],
    edges: &[SiblingEdge],
    direction: FlowDirection,
    origin: f32,
) -> (Vec<(f32, f32)>, Vec<bool>) {
    let n = sizes.len();

    // Step 1: Break cycles deterministically using iterative DFS so topological
    // ranking always terminates cleanly even on arbitrary cyclic graphs.
    let (dag_adj, is_back_edge) = break_cycles_iterative(n, edges);

    // Step 2: Longest-path topological rank assignment.
    let ranks = assign_ranks(n, &dag_adj);
    let max_rank = ranks.iter().copied().max().unwrap_or(0);
    let num_layers = max_rank + 1;

    // Step 3: Group nodes by layer & minimize crossings via deterministic barycenter sweeps.
    let mut layers: Vec<Vec<usize>> = vec![Vec::new(); num_layers];
    for (idx, &r) in ranks.iter().enumerate() {
        if let Some(layer) = layers.get_mut(r) {
            layer.push(idx);
        }
    }
    reduce_crossings(&mut layers, edges, n);

    // Step 4: Assign (x, y) coordinates respecting FlowDirection.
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

        let mut cursor_y = origin;
        for (pos_idx, &li) in ordered_layer_indices.iter().enumerate() {
            let layer = &layers[li];
            let layer_h = layer.iter().map(|&u| sizes[u].1).fold(0.0_f32, f32::max);
            let lw = layer_widths.get(pos_idx).copied().unwrap_or(0.0);
            let mut cursor_x = origin + (max_layer_w - lw) * 0.5;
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

        let mut cursor_x = origin;
        for (pos_idx, &li) in ordered_layer_indices.iter().enumerate() {
            let layer = &layers[li];
            let layer_w = layer.iter().map(|&u| sizes[u].0).fold(0.0_f32, f32::max);
            let lh = layer_heights.get(pos_idx).copied().unwrap_or(0.0);
            let mut cursor_y = origin + (max_layer_h - lh) * 0.5;
            for &u in layer {
                let (w, h) = sizes[u];
                let x = cursor_x + (layer_w - w) * 0.5;
                positions[u] = (x, cursor_y);
                cursor_y += h + NODE_GAP;
            }
            cursor_x += layer_w + LAYER_GAP;
        }
    }

    (positions, is_back_edge)
}

fn break_cycles_iterative(n: usize, edges: &[SiblingEdge]) -> (Vec<Vec<usize>>, Vec<bool>) {
    let mut raw_adj: Vec<Vec<(usize, usize)>> = vec![Vec::new(); n];
    for (edge_idx, &(from, to)) in edges.iter().enumerate() {
        if from != to
            && let Some(list) = raw_adj.get_mut(from)
        {
            list.push((to, edge_idx));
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
    for (edge_idx, &(from, to)) in edges.iter().enumerate() {
        if from == to {
            continue;
        }
        let back = is_back_edge.get(edge_idx).copied().unwrap_or(false);
        let (u, v) = if back { (to, from) } else { (from, to) };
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

fn reduce_crossings(layers: &mut [Vec<usize>], edges: &[SiblingEdge], n: usize) {
    if layers.len() <= 1 {
        return;
    }

    let mut undirected: Vec<Vec<usize>> = vec![Vec::new(); n];
    for &(from, to) in edges {
        if from != to {
            undirected[from].push(to);
            undirected[to].push(from);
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

/// Compact orthogonal loop off the right side of a box.
fn route_self_loop(rect: Rect) -> Vec<LayoutPoint> {
    let right = rect.right();
    let (_, cy) = rect.center();
    let loop_w = 26.0;
    let loop_half_h = (rect.h * 0.35).clamp(8.0, 18.0);
    vec![
        LayoutPoint::new(right, cy - loop_half_h * 0.5),
        LayoutPoint::new(right + loop_w, cy - loop_half_h),
        LayoutPoint::new(right + loop_w, cy + loop_half_h),
        LayoutPoint::new(right, cy + loop_half_h * 0.5),
    ]
}

/// Connects a group and something inside it with a straight line to the group's right border.
fn route_to_enclosing_group(src: Rect, dst: Rect, src_is_group: bool) -> Vec<LayoutPoint> {
    let (_, y) = if src_is_group { dst } else { src }.center();
    vec![
        LayoutPoint::new(src.right(), y),
        LayoutPoint::new(dst.right(), y),
    ]
}

/// Routes an edge between two boxes. `src_box` and `dst_box` are the sibling boxes that hold
/// the ends (the ends themselves when both share a scope); bends are placed relative to those,
/// so a line turns in the gap between containers instead of inside one.
fn route_edge(
    src: Rect,
    dst: Rect,
    (src_box, dst_box): (Rect, Rect),
    direction: FlowDirection,
    is_back_edge: bool,
) -> Vec<LayoutPoint> {
    let (src_cx, src_cy) = src.center();
    let (dst_cx, dst_cy) = dst.center();

    match direction {
        FlowDirection::TopDown | FlowDirection::BottomTop => {
            if is_back_edge {
                // Route back-edges cleanly along the outer right margin so they don't collide with forward lines.
                let start = LayoutPoint::new(src.x + src.w, src_cy);
                let end = LayoutPoint::new(dst.x + dst.w, dst_cy);
                let detour_x = src_box.right().max(dst_box.right()) + EDGE_DETOUR;
                return vec![
                    start,
                    LayoutPoint::new(detour_x, src_cy),
                    LayoutPoint::new(detour_x, dst_cy),
                    end,
                ];
            }

            let going_down = dst_box.center().1 >= src_box.center().1;
            let start_y = if going_down { src.y + src.h } else { src.y };
            let end_y = if going_down { dst.y } else { dst.y + dst.h };
            let start = LayoutPoint::new(src_cx, start_y);
            let end = LayoutPoint::new(dst_cx, end_y);
            if (src_cx - dst_cx).abs() < 1.0 {
                vec![start, end]
            } else {
                let mid_y = if going_down {
                    (src_box.bottom() + dst_box.y) * 0.5
                } else {
                    (src_box.y + dst_box.bottom()) * 0.5
                };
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
                let detour_y = src_box.bottom().max(dst_box.bottom()) + EDGE_DETOUR;
                return vec![
                    start,
                    LayoutPoint::new(src_cx, detour_y),
                    LayoutPoint::new(dst_cx, detour_y),
                    end,
                ];
            }

            let going_right = dst_box.center().0 >= src_box.center().0;
            let start_x = if going_right { src.x + src.w } else { src.x };
            let end_x = if going_right { dst.x } else { dst.x + dst.w };
            let start = LayoutPoint::new(start_x, src_cy);
            let end = LayoutPoint::new(end_x, dst_cy);
            if (src_cy - dst_cy).abs() < 1.0 {
                vec![start, end]
            } else {
                let mid_x = if going_right {
                    (src_box.right() + dst_box.x) * 0.5
                } else {
                    (src_box.x + dst_box.right()) * 0.5
                };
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

    let (width, height) =
        normalize_and_measure_bounds(&mut layout_nodes, &mut [], &mut layout_edges);

    LayoutGraph {
        kind: DiagramKind::Sequence,
        direction: FlowDirection::LeftRight,
        nodes: layout_nodes,
        groups: Vec::new(),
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

fn normalize_and_measure_bounds(
    nodes: &mut [LayoutNode],
    groups: &mut [LayoutGroup],
    edges: &mut [LayoutEdge],
) -> (f32, f32) {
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
    for group in groups.iter() {
        min_x = min_x.min(group.x);
        min_y = min_y.min(group.y);
        max_x = max_x.max(group.x + group.w);
        max_y = max_y.max(group.y + group.h);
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
        for group in groups.iter_mut() {
            group.x += shift_x;
            group.y += shift_y;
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
    if shape == NodeShape::StateFork {
        return (FORK_BAR_LENGTH, FORK_BAR_THICKNESS);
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
