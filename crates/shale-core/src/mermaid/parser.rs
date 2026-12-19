//! Mermaid line preprocessing and flowchart, sequence, and state diagram parsers.

use super::types::{
    EdgeStyle, FlowDirection, MAX_MERMAID_LABEL_CHARS, MAX_MERMAID_NESTING, NodeShape, ParsedGraph,
};

// ---------------------------------------------------------------------------
// Line Preprocessing & Header Detection
// ---------------------------------------------------------------------------

pub(super) fn preprocess_lines(input: &str) -> Vec<String> {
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

pub(super) fn parse_flowchart_header(header: &str) -> Option<FlowDirection> {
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

pub(super) fn is_sequence_header(header: &str) -> bool {
    let first = header.split_ascii_whitespace().next().unwrap_or("");
    first
        .trim_end_matches(';')
        .eq_ignore_ascii_case("sequenceDiagram")
}

pub(super) fn is_state_header(header: &str) -> bool {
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

pub(super) fn parse_flowchart(lines: &[String], initial_dir: FlowDirection) -> ParsedGraph {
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

pub(super) fn parse_state_diagram(lines: &[String]) -> ParsedGraph {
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

pub(super) fn normalize_label(raw: &str) -> String {
    let unquoted = strip_outer_quotes(raw);
    let normalized = unquoted
        .replace("<br/>", "\n")
        .replace("<br />", "\n")
        .replace("<br>", "\n")
        .replace("<BR/>", "\n")
        .replace("<BR>", "\n");
    truncate_label(normalized.trim())
}

pub(super) fn truncate_label(s: &str) -> String {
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
