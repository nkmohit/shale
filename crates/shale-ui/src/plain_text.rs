//! Conversion of Markdown replies to plain text for "Copy plain".
//!
//! Block structure comes from [`split_rich_blocks`], the parser that the chat timeline
//! renders with, so text is only treated as prose where the timeline shows it as prose.
//! Code is copied unchanged, except for the indentation that belongs to an enclosing list
//! item or to the fence itself.

use std::collections::HashMap;

use shale_core::markdown::{MarkdownBlock, MarkdownBlockKind, RichBlock, split_rich_blocks};

/// Deepest blockquote nesting that is parsed. Deeper text is kept, with its `>` markers.
const MAX_QUOTE_DEPTH: usize = 16;

/// Column distance between tab stops.
const TAB_STOP: usize = 4;

/// Strips Markdown formatting into clean plain text for `"Copy plain"`.
#[must_use]
pub fn strip_markdown_plain(md: &str) -> String {
    let mut pieces = Vec::new();
    convert(md, 0, &mut pieces);

    // Only blank prose is trimmed at the ends: code may start with indentation.
    let is_text = |piece: &Piece| !matches!(piece, Piece::BlankLine);
    let start = pieces.iter().position(is_text).unwrap_or(pieces.len());
    let end = pieces.iter().rposition(is_text).map_or(start, |ix| ix + 1);
    let lines: Vec<&str> = pieces
        .get(start..end)
        .unwrap_or_default()
        .iter()
        .map(|piece| match piece {
            Piece::BlankLine => "",
            Piece::Text(text) => text.as_str(),
        })
        .collect();
    lines.join("\n")
}

/// One or more complete output lines.
enum Piece {
    BlankLine,
    Text(String),
}

fn push_text(text: String, out: &mut Vec<Piece>) {
    if !text.is_empty() {
        out.push(Piece::Text(text));
    }
}

fn convert(md: &str, quote_depth: usize, out: &mut Vec<Piece>) {
    let mut offset = 0usize;
    // A nested fence can end inside a block that the parser, which only knows top-level
    // fences, cut differently. The rest of the text is then parsed again.
    while let Some(rest) = md.get(offset..).filter(|rest| !rest.is_empty()) {
        offset += convert_until_resync(rest, quote_depth, out);
    }
}

/// Converts `md` and returns how many bytes were consumed.
fn convert_until_resync(md: &str, quote_depth: usize, out: &mut Vec<Piece>) -> usize {
    let mut consumed = 0usize;
    for block in split_rich_blocks(md) {
        let range = block.byte_range();
        if range.end <= consumed {
            continue;
        }
        let raw = block.as_str(md);
        let fence_closed = match &block {
            RichBlock::Mermaid { closed, .. }
            | RichBlock::Markdown(MarkdownBlock {
                kind: MarkdownBlockKind::CodeFence { closed, .. },
                ..
            }) => Some(*closed),
            _ => None,
        };
        if range.start < consumed && fence_closed.is_some() {
            return consumed;
        }
        let gap = md.get(consumed..range.start).unwrap_or("");
        out.extend(gap.matches('\n').map(|_| Piece::BlankLine));

        if let Some(closed) = fence_closed {
            push_text(fence_body(raw, closed), out);
            consumed = range.end;
            continue;
        }
        let kind = match block {
            RichBlock::Markdown(block) => block.kind,
            _ => {
                // Display math: its TeX source is the plain text.
                push_text(raw.trim_end().to_owned(), out);
                consumed = range.end;
                continue;
            }
        };
        if matches!(kind, MarkdownBlockKind::Blockquote) && quote_depth < MAX_QUOTE_DEPTH {
            let inner: String = raw.split_inclusive('\n').map(strip_quote_marker).collect();
            convert(&inner, quote_depth + 1, out);
            consumed = range.end;
            continue;
        }

        let mut prose = String::new();
        let mut at = consumed.max(range.start);
        let mut row = 0usize;
        while at < range.end {
            let Some(line) = md.get(at..).and_then(|s| s.split_inclusive('\n').next()) else {
                break;
            };
            if let Some((code, len)) = nested_fence(md.get(at..).unwrap_or("")) {
                push_text(strip_inline(&std::mem::take(&mut prose)), out);
                push_text(code, out);
                at += len;
                continue;
            }
            // Row 1 of a table is its `|---|---|` delimiter.
            if !(matches!(kind, MarkdownBlockKind::Table { .. }) && row == 1) {
                if !prose.is_empty() {
                    prose.push('\n');
                }
                prose.push_str(&strip_line_markers(&kind, line.trim()));
            }
            row += 1;
            at += line.len();
        }
        push_text(
            if matches!(kind, MarkdownBlockKind::ThematicBreak) {
                prose
            } else {
                strip_inline(&prose)
            },
            out,
        );
        consumed = at;
    }
    md.len()
}

/// Removes the syntax at the start of a trimmed prose line, and the pipes of a table row.
fn strip_line_markers(kind: &MarkdownBlockKind, line: &str) -> String {
    match kind {
        MarkdownBlockKind::Heading { .. } => line.trim_start_matches('#').trim_start().to_owned(),
        MarkdownBlockKind::Table { .. } => table_cells(line).join(" — "),
        MarkdownBlockKind::ThematicBreak => line.to_owned(),
        _ => ["- ", "* ", "+ "]
            .iter()
            .find_map(|marker| line.strip_prefix(marker))
            .unwrap_or(line)
            .trim_start()
            .to_owned(),
    }
}

fn table_cells(row: &str) -> Vec<String> {
    let mut cells = vec![String::new()];
    let mut chars = row.strip_prefix('|').unwrap_or(row).chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '\\' if chars.peek() == Some(&'|') => {
                chars.next();
                if let Some(cell) = cells.last_mut() {
                    cell.push('|');
                }
            }
            // The outer closing pipe does not start another cell.
            '|' if chars.peek().is_none() => {}
            '|' => cells.push(String::new()),
            _ => {
                if let Some(cell) = cells.last_mut() {
                    cell.push(ch);
                }
            }
        }
    }
    cells.iter().map(|cell| cell.trim().to_owned()).collect()
}

/// Removes one `>` marker and the space after it.
fn strip_quote_marker(line: &str) -> &str {
    let Some(rest) = line.trim_start_matches(' ').strip_prefix('>') else {
        return line;
    };
    rest.strip_prefix(' ').unwrap_or(rest)
}

/// Returns the code of a fenced block that the parser found.
fn fence_body(raw: &str, closed: bool) -> String {
    let mut lines: Vec<&str> = raw.split_inclusive('\n').collect();
    let indent = lines.first().map_or(0, |line| indent_columns(line));
    if closed {
        lines.pop();
    }
    dedent(lines.get(1..).unwrap_or_default(), indent)
}

/// Reads a fenced block that sits inside a list item, where the parser sees only list or
/// paragraph text. Returns its code and its length in bytes.
///
/// A block without a closing fence reaches to the end of `text`: keeping a few Markdown
/// characters is better than damaging code.
fn nested_fence(text: &str) -> Option<(String, usize)> {
    let mut lines = text.split_inclusive('\n');
    let first = lines.next()?;
    let opening = skip_list_markers(first.trim_end());
    let (fence_char, fence_len) = fence_marker(opening)?;
    let info = opening.get(fence_len..).unwrap_or("");
    if fence_char == '`' && info.contains('`') {
        return None;
    }
    // List markers are ASCII, so bytes before the fence are columns, except for tabs.
    let prefix_len = first.trim_end().len() - opening.len();
    let column = first
        .get(..prefix_len)
        .unwrap_or("")
        .chars()
        .fold(0, advance_column);

    let mut body = Vec::new();
    let mut len = first.len();
    for line in lines {
        len += line.len();
        let trimmed = line.trim();
        let closes = fence_marker(trimmed)
            .is_some_and(|(ch, run)| ch == fence_char && run >= fence_len && run == trimmed.len());
        if closes && indent_columns(line) < column + TAB_STOP {
            break;
        }
        body.push(line);
    }
    Some((dedent(&body, column), len))
}

/// Skips indentation and any list markers, as in `` - ```rust `` or `` 1. ```sh ``.
fn skip_list_markers(line: &str) -> &str {
    let mut rest = line.trim_start();
    loop {
        let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
        let after_marker = if digits == 0 {
            rest.strip_prefix(['-', '*', '+'])
        } else {
            rest.get(digits..)
                .and_then(|tail| tail.strip_prefix(['.', ')']))
        };
        match after_marker.filter(|tail| tail.starts_with([' ', '\t'])) {
            Some(tail) => rest = tail.trim_start(),
            None => return rest,
        }
    }
}

/// Returns the character and length of the fence that `line` starts with.
fn fence_marker(line: &str) -> Option<(char, usize)> {
    let fence_char = line.chars().next().filter(|ch| matches!(ch, '`' | '~'))?;
    let len = line.chars().take_while(|&ch| ch == fence_char).count();
    (len >= 3).then_some((fence_char, len))
}

fn advance_column(column: usize, ch: char) -> usize {
    if ch == '\t' {
        (column / TAB_STOP + 1) * TAB_STOP
    } else {
        column + 1
    }
}

fn indent_columns(line: &str) -> usize {
    line.chars()
        .take_while(|ch| matches!(ch, ' ' | '\t'))
        .fold(0, advance_column)
}

/// Joins code lines without the indentation that all of them share, up to `max_columns`, and
/// without the final line ending.
///
/// Models often write some lines at column 0 inside a list item. Removing only shared
/// indentation keeps such lines aligned with the others.
fn dedent(lines: &[&str], max_columns: usize) -> String {
    let columns = lines
        .iter()
        .filter(|line| !line.trim().is_empty())
        .map(|line| indent_columns(line))
        .min()
        .unwrap_or(0)
        .min(max_columns);
    let mut code = String::with_capacity(lines.iter().map(|line| line.len()).sum());
    for line in lines {
        let mut column = 0usize;
        let mut rest = *line;
        while let Some(ch) = rest.chars().next().filter(|ch| matches!(ch, ' ' | '\t')) {
            let next = advance_column(column, ch);
            // A tab that reaches past the shared indentation belongs to the code.
            if next > columns {
                break;
            }
            column = next;
            rest = rest.get(1..).unwrap_or("");
        }
        code.push_str(rest);
    }
    if code.ends_with('\n') {
        code.pop();
        if code.ends_with('\r') {
            code.pop();
        }
    }
    code
}

/// Removes bold markers and the backticks of code spans. The text of a code span is copied
/// unchanged, and markers without a partner are ordinary characters, as in `2**10`.
fn strip_inline(text: &str) -> String {
    // Last start of every backtick run length, so that a run without a partner costs no scan.
    let mut last_runs: HashMap<usize, usize> = HashMap::new();
    let mut at = 0usize;
    while let Some(start) = text.get(at..).and_then(|s| s.find('`')).map(|ix| at + ix) {
        let len = backtick_run(text, start);
        last_runs.insert(len, start);
        at = start + len;
    }

    let mut out = String::with_capacity(text.len());
    let mut open_stars: Vec<usize> = Vec::new();
    let mut open_underscores: Vec<usize> = Vec::new();
    let mut removed: Vec<usize> = Vec::new();
    let mut previous: Option<char> = None;
    let mut at = 0usize;
    while let Some(ch) = text.get(at..).and_then(|s| s.chars().next()) {
        let rest = text.get(at..).unwrap_or("");
        if ch == '\\'
            && let Some(escaped) = rest.chars().nth(1).filter(char::is_ascii_punctuation)
        {
            // Escapes stay: `\(` and `\[` are TeX delimiters far more often than escapes.
            out.push(ch);
            out.push(escaped);
            previous = Some(escaped);
            at += 1 + escaped.len_utf8();
            continue;
        }
        if ch == '`' {
            let len = backtick_run(text, at);
            let body_start = at + len;
            let closing = last_runs
                .get(&len)
                .filter(|&&last| last > at)
                .and_then(|_| find_backtick_run(text, body_start, len));
            if let Some(end) = closing {
                let body = text.get(body_start..end).unwrap_or("");
                // `` ` `` needs a space on both sides, which is not part of the code.
                let inner = body
                    .strip_prefix(' ')
                    .and_then(|body| body.strip_suffix(' '))
                    .filter(|inner| !inner.trim().is_empty())
                    .unwrap_or(body);
                out.push_str(inner);
                at = end + len;
            } else {
                out.push_str(rest.get(..len).unwrap_or(""));
                at = body_start;
            }
            previous = Some('`');
            continue;
        }
        if rest.starts_with("**") || rest.starts_with("__") {
            let next = rest.chars().nth(2);
            let touches = |side: Option<char>| side.is_some_and(|c| !c.is_whitespace());
            let in_word = |side: Option<char>| ch == '_' && side.is_some_and(char::is_alphanumeric);
            let open = if ch == '*' {
                &mut open_stars
            } else {
                &mut open_underscores
            };
            if touches(previous)
                && !in_word(next)
                && let Some(opening) = open.pop_if(|opening| *opening + 2 < out.len())
            {
                removed.push(opening);
                removed.push(out.len());
            } else if touches(next) && !in_word(previous) {
                open.push(out.len());
            }
            out.push(ch);
            out.push(ch);
            previous = Some(ch);
            at += 2;
            continue;
        }
        out.push(ch);
        previous = Some(ch);
        at += ch.len_utf8();
    }

    removed.sort_unstable();
    let mut plain = String::with_capacity(out.len());
    let mut kept_until = 0usize;
    for marker in removed {
        plain.push_str(out.get(kept_until..marker).unwrap_or(""));
        kept_until = marker + 2;
    }
    plain.push_str(out.get(kept_until..).unwrap_or(""));
    plain
}

fn backtick_run(text: &str, start: usize) -> usize {
    text.bytes().skip(start).take_while(|&b| b == b'`').count()
}

/// Finds the next run of exactly `len` backticks at or after `from`.
fn find_backtick_run(text: &str, from: usize, len: usize) -> Option<usize> {
    let mut at = from;
    loop {
        let start = at + text.get(at..)?.find('`')?;
        let run = backtick_run(text, start);
        if run == len {
            return Some(start);
        }
        at = start + run;
    }
}

#[cfg(test)]
mod tests {
    use super::strip_markdown_plain;

    const PYTHON: &str = "#!/usr/bin/env python\n# comment\nclass A:\n    def __init__(self, **kwargs):\n        if 2**10 > 1:\n            print(`x`)\n\n- not a list\n> not a quote\n| a | b |\n** **";

    #[test]
    fn fenced_code_is_copied_byte_for_byte() {
        for fence in ["```", "~~~", "````"] {
            let md = format!("## **Title**\n\n{fence}python\n{PYTHON}\n{fence}\n\nDone `now`.");
            assert_eq!(
                strip_markdown_plain(&md),
                format!("Title\n\n{PYTHON}\n\nDone now.")
            );
            let crlf = strip_markdown_plain(&md.replace('\n', "\r\n"));
            assert_eq!(
                crlf.replace("\r\n", "\n"),
                format!("Title\n\n{PYTHON}\n\nDone now.")
            );
        }
    }

    #[test]
    fn code_at_the_ends_keeps_its_indentation_and_unclosed_code_is_kept() {
        assert_eq!(
            strip_markdown_plain("\n```\n    indented  \n```\n\n"),
            "    indented  "
        );
        assert_eq!(
            strip_markdown_plain("Text\n```py\n  # a\n  **b"),
            "Text\n  # a\n  **b"
        );
        assert_eq!(strip_markdown_plain("```\n```"), "");
        assert_eq!(
            strip_markdown_plain("```mermaid\ngraph TD\n  A-->B\n```"),
            "graph TD\n  A-->B"
        );
    }

    #[test]
    fn fences_in_list_items_and_quotes_are_copied_without_container_indentation() {
        let code = "# note\n\nif a:\n    b(**c)";
        for (lead, indent) in [
            ("1. **Step**\n", "    "),
            ("- **Step**\n\n", "  "),
            ("- a\n  - **Step**\n\n", "      "),
            ("- **Step**\n", "\t"),
            ("> **Step**\n", "> "),
        ] {
            let fenced: String = format!("```py\n{code}\n```\n")
                .lines()
                .map(|line| format!("{indent}{line}\n"))
                .collect();
            let plain = strip_markdown_plain(&format!("{lead}{fenced}\n**After**"));
            assert!(
                plain.contains(&format!("Step\n{code}\n"))
                    || plain.contains(&format!("Step\n\n{code}\n")),
                "{plain:?}"
            );
            assert!(plain.ends_with("\n\nAfter"), "{plain:?}");
        }
        assert_eq!(
            strip_markdown_plain("- ```sh\n  # x\n  ls **/*.rs\n  ```\n- **b**"),
            "# x\nls **/*.rs\nb"
        );
    }

    #[test]
    fn a_shallower_closing_fence_does_not_swallow_the_text_after_it() {
        assert_eq!(
            strip_markdown_plain("1. a\n     ```py\n     # x\n   ```\n**bold**\n\n```\n**c**\n```"),
            "1. a\n# x\nbold\n\n**c**"
        );
    }

    #[test]
    fn prose_loses_its_syntax_and_nothing_else() {
        assert_eq!(
            strip_markdown_plain("### Heading\n> **Bold** `code` text"),
            "Heading\nBold code text"
        );
        assert_eq!(
            strip_markdown_plain("| A | B |\n|---|:-:|\n| `x \\| y` | **2** |"),
            "A — B\nx | y — 2"
        );
        assert_eq!(
            strip_markdown_plain("- one\n* two\n1. three\n\n**over\ntwo lines**"),
            "one\ntwo\n1. three\n\nover\ntwo lines"
        );
        assert_eq!(
            strip_markdown_plain("#702 and `def f(**kwargs)`, `__init__`, 2**10, a__b"),
            "#702 and def f(**kwargs), __init__, 2**10, a__b"
        );
        assert_eq!(strip_markdown_plain("a `` ` `` b ` c"), "a ` b ` c");
        assert_eq!(strip_markdown_plain("> > - **a**"), "a");
        assert_eq!(strip_markdown_plain(" \n\t\n"), "");
    }

    #[test]
    fn hostile_input_neither_panics_nor_loses_text() {
        for unit in [
            "> ", "- ", "`", "**", "__", "~~~\n", "- ```\n", "\\", "é**", "|",
        ] {
            let _ = strip_markdown_plain(&unit.repeat(3_000));
        }
        let varied: String = (1..300).map(|n| format!("{} ", "`".repeat(n))).collect();
        assert_eq!(strip_markdown_plain(&varied), varied.trim());
    }
}
