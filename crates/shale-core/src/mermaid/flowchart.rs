//! Parser for `flowchart` and `graph` diagrams.

use super::graph::ParsedGraph;
use super::text::{next_char_boundary, skip_ws};
use super::types::{EdgeStyle, FlowDirection, NodeShape};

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

pub(super) fn parse_direction_token(tok: &str) -> Option<FlowDirection> {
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

// ---------------------------------------------------------------------------
// Flowchart / Graph Parser
// ---------------------------------------------------------------------------

pub(super) fn parse_flowchart(lines: &[String], initial_dir: FlowDirection) -> ParsedGraph {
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
    pub(super) style: EdgeStyle,
    pub(super) label: Option<String>,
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

pub(super) fn strip_outer_quotes(s: &str) -> String {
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
