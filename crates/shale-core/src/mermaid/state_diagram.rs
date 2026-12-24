//! Parser for `stateDiagram` and `stateDiagram-v2`.

use super::flowchart::{parse_direction_token, strip_outer_quotes};
use super::graph::ParsedGraph;
use super::sequence::{split_as_alias, strip_keyword_ci};
use super::types::{EdgeStyle, FlowDirection, NodeShape};

pub(super) fn is_state_header(header: &str) -> bool {
    let first = header
        .split_ascii_whitespace()
        .next()
        .unwrap_or("")
        .trim_end_matches(';');
    first.eq_ignore_ascii_case("stateDiagram-v2") || first.eq_ignore_ascii_case("stateDiagram")
}

// ---------------------------------------------------------------------------
// State Diagram Parser
// ---------------------------------------------------------------------------

pub(super) fn parse_state_diagram(lines: &[String]) -> ParsedGraph {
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
