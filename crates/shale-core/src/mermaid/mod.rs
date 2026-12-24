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

mod flowchart;
mod graph;
mod layout;
mod sequence;
mod state_diagram;
mod text;
mod types;

use flowchart::{parse_flowchart, parse_flowchart_header};
use layout::layout_layered_graph;
use sequence::{is_sequence_header, layout_sequence_diagram, parse_sequence};
use state_diagram::{is_state_header, parse_state_diagram};
use text::{preprocess_lines, truncate_label};
pub use types::{
    DiagramKind, EdgeStyle, FlowDirection, LayoutEdge, LayoutGraph, LayoutGroup, LayoutNode,
    LayoutPoint, MAX_MERMAID_EDGES, MAX_MERMAID_INPUT_BYTES, MAX_MERMAID_LABEL_CHARS,
    MAX_MERMAID_NESTING, MAX_MERMAID_NODES, MermaidError, NodeShape,
};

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
