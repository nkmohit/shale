//! Parser and layout for `sequenceDiagram`.

use super::graph::ParsedGraph;
use super::layout::{measure_node_size, normalize_and_measure_bounds};
use super::types::{
    CANVAS_PADDING, DiagramKind, EdgeStyle, FlowDirection, LayoutEdge, LayoutGraph, LayoutNode,
    LayoutPoint, MAX_MERMAID_NESTING, MIN_NODE_H, NodeShape, SEQ_FIRST_ROW_OFFSET,
    SEQ_PARTICIPANT_GAP, SEQ_ROW_HEIGHT,
};

pub(super) fn is_sequence_header(header: &str) -> bool {
    let first = header.split_ascii_whitespace().next().unwrap_or("");
    first
        .trim_end_matches(';')
        .eq_ignore_ascii_case("sequenceDiagram")
}

// ---------------------------------------------------------------------------
// Sequence Diagram Parser
// ---------------------------------------------------------------------------

pub(super) fn parse_sequence(lines: &[String]) -> ParsedGraph {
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

pub(super) fn strip_keyword_ci<'a>(line: &'a str, kw: &str) -> Option<&'a str> {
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

pub(super) fn split_as_alias(s: &str) -> Option<(&str, &str)> {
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
// Deterministic Sequence Diagram Layout Engine
// ---------------------------------------------------------------------------

pub(super) fn layout_sequence_diagram(parsed: ParsedGraph) -> LayoutGraph {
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
