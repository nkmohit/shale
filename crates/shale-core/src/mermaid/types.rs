//! Public layout types, errors, limits, and intermediate parsed graph structures.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use thiserror::Error;

use super::parser::{normalize_label, truncate_label};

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

pub(super) const CANVAS_PADDING: f32 = 24.0;
pub(super) const LAYER_GAP: f32 = 64.0;
pub(super) const NODE_GAP: f32 = 32.0;
pub(super) const CHAR_WIDTH_PX: f32 = 8.0;
pub(super) const LINE_HEIGHT_PX: f32 = 18.0;
pub(super) const MIN_NODE_W: f32 = 72.0;
pub(super) const MAX_NODE_W: f32 = 320.0;
pub(super) const MIN_NODE_H: f32 = 36.0;
pub(super) const MAX_NODE_H: f32 = 160.0;
pub(super) const SEQ_PARTICIPANT_GAP: f32 = 48.0;
pub(super) const SEQ_FIRST_ROW_OFFSET: f32 = 36.0;
pub(super) const SEQ_ROW_HEIGHT: f32 = 44.0;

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

pub(super) struct RawNode {
    pub(super) id: String,
    pub(super) label: String,
    pub(super) shape: NodeShape,
}

pub(super) struct RawEdge {
    pub(super) from_idx: usize,
    pub(super) to_idx: usize,
    pub(super) label: Option<String>,
    pub(super) style: EdgeStyle,
}

pub(super) struct ParsedGraph {
    pub(super) direction: FlowDirection,
    pub(super) nodes: Vec<RawNode>,
    node_index: BTreeMap<String, usize>,
    pub(super) edges: Vec<RawEdge>,
    pub(super) truncated: bool,
    pub(super) warnings: Vec<String>,
}

impl ParsedGraph {
    pub(super) fn new(direction: FlowDirection) -> Self {
        Self {
            direction,
            nodes: Vec::new(),
            node_index: BTreeMap::new(),
            edges: Vec::new(),
            truncated: false,
            warnings: Vec::new(),
        }
    }

    pub(super) fn ensure_node(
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

    pub(super) fn add_edge(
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
