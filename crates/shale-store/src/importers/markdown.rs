//! Parser for structured Markdown chat transcripts (`# Title`, `## User`, `**Assistant:**`, etc.).

use chrono::{DateTime, Utc};
use shale_core::Role;

use crate::error::{StoreError, StoreResult};
use crate::export::{
    MARKDOWN_META_END, MARKDOWN_META_START, MARKDOWN_V2_EXPORT_MARKER, MarkdownMarkers,
};

use super::common::{
    ParsedBody, ParsedConversation, ParsedMessage, infer_provider, parse_role, parse_timestamp_str,
};
use super::types::ImportReport;

pub(super) struct MarkdownTurnHeader {
    pub(super) role: Role,
    pub(super) model_id: Option<String>,
    pub(super) inline_text: Option<String>,
}

pub(crate) fn update_fence_state(line: &str, active_fence: &mut Option<(char, usize)>) -> bool {
    let trimmed = trim_up_to_3_spaces(line);
    if let Some((fence_ch, min_len)) = *active_fence {
        let count = trimmed.chars().take_while(|&c| c == fence_ch).count();
        if count >= min_len && trimmed[count * fence_ch.len_utf8()..].trim().is_empty() {
            *active_fence = None;
            return true;
        }
        return false;
    }
    let first = match trimmed.chars().next() {
        Some(c @ ('`' | '~')) => c,
        _ => return false,
    };
    let count = trimmed.chars().take_while(|&c| c == first).count();
    if count >= 3 {
        let info = &trimmed[count * first.len_utf8()..];
        if first == '`' && info.contains('`') {
            return false;
        }
        *active_fence = Some((first, count));
        return true;
    }
    false
}

fn trim_up_to_3_spaces(line: &str) -> &str {
    let mut s = line;
    for _ in 0..3 {
        if let Some(rest) = s.strip_prefix(' ') {
            s = rest;
        } else {
            break;
        }
    }
    s
}

pub(super) fn parse_markdown_turn_header(line: &str) -> Option<MarkdownTurnHeader> {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return None;
    }

    // Form 1: ATX heading `## Role ...` or `### Role ...`
    if let Some(rest) = trimmed
        .strip_prefix("### ")
        .or_else(|| trimmed.strip_prefix("## "))
    {
        let heading = rest.trim().trim_end_matches('#').trim();
        return parse_role_and_model_label(heading).map(|(role, model_id)| MarkdownTurnHeader {
            role,
            model_id,
            inline_text: None,
        });
    }

    // Form 2: Bold speaker prefix `**User:** text`, `**User**: text`, `**Assistant (gpt-4o):** text`
    if let Some(after_open) = trimmed.strip_prefix("**")
        && let Some(close_idx) = after_open.find("**")
    {
        let inside = after_open[..close_idx].trim();
        let after_close = &after_open[close_idx + 2..];
        let (label, remainder) = if let Some(stripped) = inside.strip_suffix(':') {
            (stripped.trim(), after_close.trim())
        } else {
            let stripped = after_close.trim_start().strip_prefix(':')?;
            (inside, stripped.trim())
        };

        if let Some((role, model_id)) = parse_role_and_model_label(label) {
            let inline = (!remainder.is_empty()).then(|| remainder.to_owned());
            return Some(MarkdownTurnHeader {
                role,
                model_id,
                inline_text: inline,
            });
        }
    }

    None
}

fn parse_role_and_model_label(label: &str) -> Option<(Role, Option<String>)> {
    let label = label.trim();
    if label.is_empty() {
        return None;
    }

    // Strip Shale branch suffix (` — branch 2 of 3`) if present.
    let without_branch = label.split(" — branch ").next().unwrap_or(label).trim();

    // Check `Role · model-id` (Shale export format).
    if let Some((role_part, model_part)) = without_branch.split_once('·') {
        let role = parse_role(role_part.trim())?;
        let model = model_part.trim();
        return Some((role, (!model.is_empty()).then(|| model.to_owned())));
    }

    // Check `Role (model-id)` format.
    if let Some(open) = without_branch.find('(')
        && let Some(close) = without_branch.rfind(')')
        && close > open
        && without_branch[close + 1..].trim().is_empty()
    {
        let role_part = without_branch[..open].trim();
        let model_part = without_branch[open + 1..close].trim();
        if let Some(role) = parse_role(role_part) {
            return Some((
                role,
                (!model_part.is_empty()).then(|| model_part.to_owned()),
            ));
        }
    }

    let role = parse_role(without_branch)?;
    Some((role, None))
}

fn extract_leading_reasoning_block(content: &str, has_v2_marker: bool) -> (String, Option<String>) {
    let trimmed = content.trim();
    let Some(rest) = trimmed.strip_prefix("<details>") else {
        return (trimmed.to_owned(), None);
    };
    let rest_trimmed = rest.trim_start();
    let Some(after_summary) = rest_trimmed.strip_prefix("<summary>Reasoning</summary>") else {
        return (trimmed.to_owned(), None);
    };
    // Version 2 exports always put blank lines around their closing tag, which
    // tells it apart from most `</details>` text inside the reasoning.
    const V2_CLOSE: &str = "\n\n</details>\n\n";
    const ANY_CLOSE: &str = "</details>";
    let Some((reasoning, remaining)) = has_v2_marker
        .then(|| after_summary.split_once(V2_CLOSE))
        .flatten()
        .or_else(|| after_summary.split_once(ANY_CLOSE))
    else {
        return (trimmed.to_owned(), None);
    };
    let reasoning = reasoning.trim();
    let remaining = remaining.trim();
    if reasoning.is_empty() || remaining.is_empty() {
        return (trimmed.to_owned(), None);
    }
    (remaining.to_owned(), Some(reasoning.to_owned()))
}

fn is_marked_shale_meta_line(trimmed: &str) -> bool {
    (trimmed.starts_with("<!-- shale:meta") && trimmed.ends_with("-->"))
        || trimmed.ends_with("<!-- shale:meta -->")
}

fn is_legacy_shale_trailer(trimmed: &str) -> bool {
    if trimmed == "_(generation cancelled)_" {
        return true;
    }
    if let Some(inner) = trimmed
        .strip_prefix("_(generation failed: ")
        .and_then(|s| s.strip_suffix(")_"))
    {
        return !inner.trim().is_empty();
    }
    if let Some(inner) = trimmed
        .strip_prefix("_Attachments: ")
        .and_then(|s| s.strip_suffix('_'))
    {
        return !inner.trim().is_empty();
    }
    if let Some(inner) = trimmed
        .strip_prefix("_Model: ")
        .and_then(|s| s.strip_suffix('_'))
    {
        return !inner.trim().is_empty();
    }
    if let Some(inner) = trimmed
        .strip_prefix("_Tool call: `")
        .and_then(|s| s.strip_suffix("`_"))
        && let Some((tool_name, server_id)) = inner.split_once("` on `")
    {
        return !tool_name.trim().is_empty() && !server_id.trim().is_empty();
    }
    if let Some(inner) = trimmed
        .strip_prefix("_Tokens: ")
        .and_then(|s| s.strip_suffix(" out_"))
        && let Some((in_toks, out_toks)) = inner.split_once(" in / ")
    {
        return !in_toks.is_empty()
            && !out_toks.is_empty()
            && in_toks.bytes().all(|b| b.is_ascii_digit())
            && out_toks.bytes().all(|b| b.is_ascii_digit());
    }
    false
}

/// Returns the prefix length of `lines` after stripping trailing Shale export
/// metadata blocks (and, for legacy exports without a v2 marker, unmarked
/// trailing Shale metadata lines outside fenced code blocks).
fn strip_shale_export_trailers(lines: &[(String, bool)], has_v2_marker: bool) -> usize {
    let mut end = lines.len();

    let trim_trailing_blanks = |end: &mut usize| {
        while *end > 0 {
            let (ref line, in_fence) = lines[*end - 1];
            if !in_fence && line.trim().is_empty() {
                *end -= 1;
            } else {
                break;
            }
        }
    };

    trim_trailing_blanks(&mut end);

    let mut stripped_marked = false;
    loop {
        if end == 0 {
            return 0;
        }
        let (ref last_line, in_fence) = lines[end - 1];
        if in_fence {
            break;
        }
        let trimmed = last_line.trim();
        if trimmed == MARKDOWN_META_END {
            let mut found_start = None;
            let mut idx = end - 1;
            while idx > 0 {
                idx -= 1;
                let (ref candidate, cand_in_fence) = lines[idx];
                if !cand_in_fence && candidate.trim() == MARKDOWN_META_START {
                    found_start = Some(idx);
                    break;
                }
            }
            if let Some(start_idx) = found_start {
                end = start_idx;
                stripped_marked = true;
                trim_trailing_blanks(&mut end);
                continue;
            }
            break;
        }
        if is_marked_shale_meta_line(trimmed) {
            end -= 1;
            stripped_marked = true;
            trim_trailing_blanks(&mut end);
            continue;
        }
        break;
    }

    if has_v2_marker || stripped_marked {
        return end;
    }

    while end > 0 {
        let (ref last_line, in_fence) = lines[end - 1];
        if in_fence {
            break;
        }
        if is_legacy_shale_trailer(last_line.trim()) {
            end -= 1;
            trim_trailing_blanks(&mut end);
        } else {
            break;
        }
    }

    end
}

#[derive(Clone, Copy)]
enum DelimitedSection {
    Reasoning { fenced: bool },
    Content { fence_closed: bool },
}

/// Recovers the original text of a section from the raw lines between its markers.
fn read_delimited_section(raw: &str, section: DelimitedSection, crlf: bool) -> String {
    let is_fence = |line: &str| line.trim().starts_with("```") || line.trim().starts_with("~~~");
    let mut body = raw.strip_suffix('\n').unwrap_or(raw);
    // Shale writes `\n`, so `\r\n` around a marker means that a tool converted
    // the whole file. Otherwise any `\r` belongs to the message.
    if crlf {
        body = body.strip_suffix('\r').unwrap_or(body);
    }
    // Fence lines are checked before removal so that a hand-edited file never
    // loses a line of real text.
    if matches!(section, DelimitedSection::Reasoning { fenced: true })
        && let Some((first, rest)) = body.split_once('\n')
        && is_fence(first)
    {
        body = rest;
    }
    if matches!(
        section,
        DelimitedSection::Reasoning { fenced: true }
            | DelimitedSection::Content { fence_closed: true }
    ) && let Some((rest, last)) = body.rsplit_once('\n')
        && is_fence(last)
    {
        body = rest;
        if crlf {
            body = body.strip_suffix('\r').unwrap_or(body);
        }
    }
    if crlf {
        body.replace("\r\n", "\n")
    } else {
        body.to_owned()
    }
}

/// Parses the turns of a version 3 Shale export, given the text after its
/// document marker. Only the export's own markers are structural.
fn parse_delimited_turns(text: &str, markers: &MarkdownMarkers) -> Vec<ParsedMessage> {
    struct OpenSection {
        section: DelimitedSection,
        end_marker: String,
        body_start: usize,
        crlf: bool,
    }

    fn close_section(turn: &mut ParsedMessage, open: &OpenSection, text: &str, body_end: usize) {
        let raw = &text[open.body_start..body_end];
        let body = read_delimited_section(raw, open.section, open.crlf);
        match open.section {
            DelimitedSection::Reasoning { .. } => turn.reasoning = Some(body),
            DelimitedSection::Content { .. } => turn.content = body,
        }
    }

    let turn_markers = [Role::System, Role::User, Role::Assistant, Role::Tool]
        .map(|role| (markers.turn(role), role));
    let section_markers = [false, true].map(|flag| {
        [
            (
                markers.reasoning_start(flag),
                markers.reasoning_end(),
                DelimitedSection::Reasoning { fenced: flag },
            ),
            (
                markers.content_start(flag),
                markers.content_end(),
                DelimitedSection::Content { fence_closed: flag },
            ),
        ]
    });

    let mut turns: Vec<ParsedMessage> = Vec::new();
    let mut open_section: Option<OpenSection> = None;
    let mut expects_heading = false;
    let mut next_line_start = 0;

    for raw_line in text.split_inclusive('\n') {
        let line_start = next_line_start;
        next_line_start += raw_line.len();
        let line = raw_line.trim();

        if let Some((_, role)) = turn_markers.iter().find(|(marker, _)| marker == line) {
            // Only a damaged file starts a turn before closing a section.
            if let (Some(open), Some(turn)) = (open_section.take(), turns.last_mut()) {
                close_section(turn, &open, text, line_start);
            }
            turns.push(ParsedMessage {
                source_id: None,
                role: *role,
                content: String::new(),
                reasoning: None,
                model_id: None,
                provider_id: None,
                created_at: None,
                attachments: Vec::new(),
            });
            expects_heading = true;
            continue;
        }
        let Some(turn) = turns.last_mut() else {
            continue;
        };
        if let Some(open) = &open_section {
            if line == open.end_marker {
                close_section(turn, open, text, line_start);
                open_section = None;
            }
            continue;
        }
        if let Some((_, end_marker, section)) = section_markers
            .iter()
            .flatten()
            .find(|(start_marker, _, _)| start_marker == line)
        {
            open_section = Some(OpenSection {
                section: *section,
                end_marker: end_marker.clone(),
                body_start: next_line_start,
                crlf: raw_line.ends_with("\r\n"),
            });
            expects_heading = false;
        } else if expects_heading && let Some(header) = parse_markdown_turn_header(line) {
            if turn.role == Role::Assistant {
                turn.model_id = header.model_id;
            }
            expects_heading = false;
        }
    }
    if let (Some(open), Some(turn)) = (open_section, turns.last_mut()) {
        close_section(turn, &open, text, text.len());
    }

    for turn in &mut turns {
        turn.provider_id = infer_provider(turn.role, turn.model_id.as_deref(), None);
    }
    turns
}

pub(super) fn parse_markdown(
    text: &str,
    default_title: Option<&str>,
    report: &mut ImportReport,
) -> StoreResult<Vec<ParsedConversation>> {
    let mut title: Option<String> = None;
    let mut created_at: Option<DateTime<Utc>> = None;
    let mut updated_at: Option<DateTime<Utc>> = None;
    let mut has_v2_marker = false;
    let mut is_delimited = false;
    let mut next_line_start = 0;
    let mut active_fence: Option<(char, usize)> = None;

    let mut messages: Vec<ParsedMessage> = Vec::new();
    let mut current_role: Option<Role> = None;
    let mut current_model: Option<String> = None;
    let mut current_lines: Vec<(String, bool)> = Vec::new();

    let flush_turn = |role_slot: &mut Option<Role>,
                      model_slot: &mut Option<String>,
                      lines: &mut Vec<(String, bool)>,
                      has_v2_marker: bool,
                      out: &mut Vec<ParsedMessage>| {
        let Some(role) = role_slot.take() else {
            lines.clear();
            *model_slot = None;
            return;
        };
        let model_id = model_slot.take();
        let kept_len = strip_shale_export_trailers(lines, has_v2_marker);
        let raw_body = lines[..kept_len]
            .iter()
            .map(|(line, _)| line.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        lines.clear();
        let trimmed = raw_body.trim();
        if trimmed.is_empty() {
            return;
        }
        let (content, reasoning) = if role == Role::Assistant {
            extract_leading_reasoning_block(trimmed, has_v2_marker)
        } else {
            (trimmed.to_owned(), None)
        };
        let provider_id = infer_provider(role, model_id.as_deref(), None);
        out.push(ParsedMessage {
            source_id: None,
            role,
            content,
            reasoning,
            model_id: (role == Role::Assistant).then_some(model_id).flatten(),
            provider_id,
            created_at: None,
            attachments: Vec::new(),
        });
    };

    for raw_line in text.split_inclusive('\n') {
        next_line_start += raw_line.len();
        let line = raw_line.strip_suffix('\n').unwrap_or(raw_line);
        let line = line.strip_suffix('\r').unwrap_or(line);
        let was_in_fence = active_fence.is_some();
        let fence_toggled = update_fence_state(line, &mut active_fence);

        if was_in_fence || fence_toggled {
            if current_role.is_some() {
                current_lines.push((line.to_owned(), true));
            }
            continue;
        }

        // Before the first turn, inspect `# Title` and optional Shale metadata lines.
        if current_role.is_none() {
            let trimmed = line.trim();
            if let Some(markers) = MarkdownMarkers::from_document_marker(trimmed) {
                messages = parse_delimited_turns(&text[next_line_start..], &markers);
                is_delimited = !messages.is_empty();
                if is_delimited {
                    break;
                }
                continue;
            }
            if trimmed == MARKDOWN_V2_EXPORT_MARKER {
                has_v2_marker = true;
                continue;
            }
            if title.is_none()
                && let Some(h1) = trimmed.strip_prefix("# ")
                && !h1.starts_with('#')
            {
                let t = h1.trim();
                if !t.is_empty() {
                    title = Some(t.to_owned());
                }
                continue;
            }
            if let Some(rest) = trimmed.strip_prefix("- **Created:**") {
                if created_at.is_none() {
                    created_at = parse_timestamp_str(rest);
                }
                continue;
            }
            if let Some(rest) = trimmed.strip_prefix("- **Updated:**") {
                if updated_at.is_none() {
                    updated_at = parse_timestamp_str(rest);
                }
                continue;
            }
        }

        if let Some(header) = parse_markdown_turn_header(line) {
            flush_turn(
                &mut current_role,
                &mut current_model,
                &mut current_lines,
                has_v2_marker,
                &mut messages,
            );
            current_role = Some(header.role);
            current_model = header.model_id;
            if let Some(inline) = header.inline_text {
                current_lines.push((inline, false));
            }
            continue;
        }

        if current_role.is_some() {
            current_lines.push((line.to_owned(), false));
        }
    }

    flush_turn(
        &mut current_role,
        &mut current_model,
        &mut current_lines,
        has_v2_marker,
        &mut messages,
    );

    if messages.is_empty() {
        return Err(StoreError::Import(
            "Markdown input contained no recognizable conversation turns".to_owned(),
        ));
    }

    let final_title = title.or_else(|| {
        default_title
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
    });

    if final_title.is_none() {
        report
            .push_warning("Markdown transcript had no `# Title`; derived title from first message");
    }

    Ok(vec![ParsedConversation {
        source_id: None,
        title: final_title,
        created_at,
        updated_at,
        body: if is_delimited {
            ParsedBody::DelimitedLinear(messages)
        } else {
            ParsedBody::Linear(messages)
        },
        warnings: Vec::new(),
    }])
}
