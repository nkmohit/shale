//! Parser for structured Markdown chat transcripts (`# Title`, `## User`, `**Assistant:**`, etc.).

use chrono::{DateTime, Utc};
use shale_core::Role;

use crate::error::{StoreError, StoreResult};
use crate::export::{MARKDOWN_EXPORT_MARKER, MARKDOWN_META_END, MARKDOWN_META_START};

use super::common::{
    ParsedBody, ParsedConversation, ParsedMessage, infer_provider, parse_role, parse_timestamp_str,
};
use super::types::ImportReport;

pub(super) struct MarkdownTurnHeader {
    pub(super) role: Role,
    pub(super) model_id: Option<String>,
    pub(super) inline_text: Option<String>,
}

pub(super) fn update_fence_state(line: &str, active_fence: &mut Option<(char, usize)>) -> bool {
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

fn extract_leading_reasoning_block(content: &str) -> (String, Option<String>) {
    let trimmed = content.trim();
    let Some(rest) = trimmed.strip_prefix("<details>") else {
        return (trimmed.to_owned(), None);
    };
    let rest_trimmed = rest.trim_start();
    let Some(after_summary) = rest_trimmed.strip_prefix("<summary>Reasoning</summary>") else {
        return (trimmed.to_owned(), None);
    };
    let Some(end_idx) = after_summary.find("</details>") else {
        return (trimmed.to_owned(), None);
    };
    let reasoning = after_summary[..end_idx].trim();
    let remaining = after_summary[end_idx + "</details>".len()..].trim();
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

pub(super) fn parse_markdown(
    text: &str,
    default_title: Option<&str>,
    report: &mut ImportReport,
) -> StoreResult<Vec<ParsedConversation>> {
    let mut title: Option<String> = None;
    let mut created_at: Option<DateTime<Utc>> = None;
    let mut updated_at: Option<DateTime<Utc>> = None;
    let mut has_v2_marker = false;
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
            extract_leading_reasoning_block(trimmed)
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

    for line in text.lines() {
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
            if trimmed == MARKDOWN_EXPORT_MARKER {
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
        body: ParsedBody::Linear(messages),
        warnings: Vec::new(),
    }])
}
