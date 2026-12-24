//! Diagram kinds, the finished layout, and the limits and sizes that all passes share.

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

pub(super) const CANVAS_PADDING: f32 = 24.0;
pub(super) const LAYER_GAP: f32 = 64.0;
pub(super) const NODE_GAP: f32 = 32.0;
pub(super) const CHAR_WIDTH_PX: f32 = 8.0;
pub(super) const LINE_HEIGHT_PX: f32 = 18.0;
pub(super) const MIN_NODE_W: f32 = 72.0;
pub(super) const MAX_NODE_W: f32 = 320.0;
pub(super) const MIN_NODE_H: f32 = 36.0;
pub(super) const MAX_NODE_H: f32 = 160.0;
/// Space between a group's border and its members.
pub(super) const GROUP_PADDING: f32 = 20.0;
/// Extra strip above a titled group's members that holds the title.
pub(super) const GROUP_TITLE_H: f32 = 20.0;
/// Distance by which back-edges and self-loops may leave the box of the node they start from.
pub(super) const EDGE_DETOUR: f32 = 28.0;
pub(super) const FORK_BAR_LENGTH: f32 = 72.0;
pub(super) const FORK_BAR_THICKNESS: f32 = 8.0;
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
