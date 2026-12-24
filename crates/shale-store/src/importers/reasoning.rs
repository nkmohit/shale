//! Separates inline reasoning markup from the visible answer of imported messages.
//!
//! Open WebUI stores reasoning as leading `<details type="reasoning">` blocks in
//! `content`, and several clients save raw `<think>…</think>` output. Both must
//! land in `Message.reasoning` so the answer stays clean and full-text search does
//! not index chain of thought as answer text.

use shale_core::{Role, ThinkSegment, ThinkTagSplitter};

const DETAILS_OPEN: &str = "<details";
const DETAILS_CLOSE: &str = "</details>";

/// Moves leading reasoning markup of an assistant message into its reasoning text.
///
/// Reasoning that the export already stored separately is kept, followed by the
/// inline reasoning unless both are the same text. Messages from other roles are
/// returned unchanged, because markup there was typed by a person.
pub(super) fn separate_inline_reasoning(
    role: Role,
    content: String,
    reasoning: Option<String>,
) -> (String, Option<String>) {
    if role != Role::Assistant {
        return (content, reasoning);
    }
    let Some((answer, inline)) = split_leading_reasoning(&content) else {
        return (content, reasoning);
    };
    let merged = match reasoning {
        Some(stored) if stored.trim() == inline => stored,
        Some(stored) if !stored.trim().is_empty() => format!("{stored}\n\n{inline}"),
        _ => inline,
    };
    (answer, (!merged.is_empty()).then_some(merged))
}

/// Returns `(answer, reasoning)` when `content` starts with complete reasoning markup.
///
/// Returns `None`, so the caller keeps the original text, when there is no such
/// markup, when it is never closed, or when nothing would be left as the answer:
/// messages without content are dropped later, which would lose the reasoning too.
fn split_leading_reasoning(content: &str) -> Option<(String, String)> {
    let mut rest = content.trim_start();
    // Tool-call blocks can sit between reasoning blocks. They are not reasoning, so
    // they stay in the answer, but must not hide a reasoning block that follows.
    let mut kept_blocks = String::new();
    let mut reasoning: Vec<String> = Vec::new();
    let mut found = false;

    while let Some(block) = parse_leading_details(rest) {
        match block.kind {
            Some("reasoning") => {
                found = true;
                let text = details_reasoning_text(block.body);
                if !text.is_empty() {
                    reasoning.push(text);
                }
            }
            Some("tool_calls") => {
                kept_blocks.push_str(block.raw);
                kept_blocks.push('\n');
            }
            _ => break,
        }
        rest = block.rest.trim_start_matches(['\n', '\r']);
        if !block.balanced {
            break;
        }
    }

    // The splitter only recognizes one leading block, so one pass is enough.
    let mut answer = rest.to_owned();
    if let Some((after_think, thought)) = split_think(rest) {
        found = true;
        answer = after_think;
        if !thought.is_empty() {
            reasoning.push(thought);
        }
    }

    if !found {
        return None;
    }
    let answer = format!("{kept_blocks}{answer}");
    (!answer.trim().is_empty()).then(|| (answer, reasoning.join("\n\n")))
}

fn split_think(text: &str) -> Option<(String, String)> {
    // Cheap check first: most messages carry no tag and need no copy.
    if !text.trim_start().starts_with("<think>") {
        return None;
    }
    let mut splitter = ThinkTagSplitter::new();
    let mut segments = Vec::new();
    splitter.push(text, &mut segments);
    if splitter.is_inside() {
        return None;
    }
    splitter.finish(&mut segments);

    let mut answer = String::new();
    let mut thought = String::new();
    for segment in segments {
        match segment {
            ThinkSegment::Text(t) => answer.push_str(&t),
            ThinkSegment::Reasoning(r) => thought.push_str(&r),
            ThinkSegment::TextWasReasoning => thought.push_str(&std::mem::take(&mut answer)),
        }
    }
    Some((answer, thought.trim().to_owned()))
}

struct DetailsBlock<'a> {
    /// Value of the `type` attribute.
    kind: Option<&'a str>,
    /// Text between the opening and closing tags.
    body: &'a str,
    /// The whole block including its tags.
    raw: &'a str,
    /// Everything after the closing tag.
    rest: &'a str,
    /// Whether nested `<details>` tags were balanced.
    balanced: bool,
}

fn parse_leading_details(text: &str) -> Option<DetailsBlock<'_>> {
    let after_name = text.strip_prefix(DETAILS_OPEN)?;
    if !after_name.starts_with(|c: char| c.is_ascii_whitespace() || c == '>') {
        return None;
    }
    let (kind, tag_len) = parse_type_attribute(after_name)?;
    let inner = &after_name[tag_len..];
    let (body_len, balanced) = find_details_end(inner)?;
    let rest = &inner[body_len + DETAILS_CLOSE.len()..];
    Some(DetailsBlock {
        kind,
        body: &inner[..body_len],
        raw: &text[..text.len() - rest.len()],
        rest,
        balanced,
    })
}

/// Reads tag attributes up to the closing `>`, which may also occur inside quoted
/// values. Returns the `type` value and the length consumed including the `>`.
fn parse_type_attribute(attributes: &str) -> Option<(Option<&str>, usize)> {
    let mut kind = None;
    let mut pos = 0usize;
    loop {
        let tail = &attributes[pos..];
        let stop = tail.find(['>', '"', '\''])?;
        if tail[stop..].starts_with('>') {
            return Some((kind, pos + stop + 1));
        }
        let quote = if tail[stop..].starts_with('"') {
            '"'
        } else {
            '\''
        };
        let value_start = pos + stop + 1;
        let value_len = attributes[value_start..].find(quote)?;
        let name = tail[..stop].trim();
        if kind.is_none() && name.eq_ignore_ascii_case("type=") {
            kind = Some(&attributes[value_start..value_start + value_len]);
        }
        pos = value_start + value_len + 1;
    }
}

/// Finds the `</details>` that closes the current block, honoring nested blocks.
///
/// Reasoning text may mention a literal `<details` that is never closed. The first
/// closing tag is used then and the block is reported as unbalanced, so the caller
/// stops there and total work stays linear in the message length.
fn find_details_end(inner: &str) -> Option<(usize, bool)> {
    let first_close = inner.find(DETAILS_CLOSE)?;
    let mut depth = 1usize;
    for (pos, _) in inner.match_indices('<') {
        let tag = &inner[pos..];
        if tag.starts_with(DETAILS_CLOSE) {
            depth -= 1;
            if depth == 0 {
                return Some((pos, true));
            }
        } else if tag.starts_with(DETAILS_OPEN) {
            depth += 1;
        }
    }
    Some((first_close, false))
}

/// Drops the `<summary>` label and the blockquote prefix Open WebUI may add per line.
fn details_reasoning_text(body: &str) -> String {
    let body = body.trim();
    let text = body
        .strip_prefix("<summary>")
        .and_then(|rest| rest.split_once("</summary>"))
        .map_or(body, |(_, after)| after)
        .trim();
    // Newer Open WebUI releases escape the text, so its quote prefix is `&gt;`. Older ones
    // do not, and there an entity is what the model wrote.
    let is_escaped = !text.is_empty()
        && text
            .lines()
            .all(|line| line.trim().is_empty() || line.starts_with("&gt;"));
    let unescaped = is_escaped.then(|| unescape_html(text));
    let text = unescaped.as_deref().unwrap_or(text);
    let is_quoted = text
        .lines()
        .all(|line| line.trim().is_empty() || line.starts_with('>'));
    if !is_quoted {
        return text.to_owned();
    }
    let lines: Vec<&str> = text
        .lines()
        .map(|line| {
            let line = line.strip_prefix('>').unwrap_or(line);
            line.strip_prefix(' ').unwrap_or(line)
        })
        .collect();
    lines.join("\n").trim().to_owned()
}

/// Reverts the escaping of `&`, `<`, `>` and quotation marks, once.
fn unescape_html(text: &str) -> String {
    const ENTITIES: [(&str, char); 6] = [
        ("&amp;", '&'),
        ("&lt;", '<'),
        ("&gt;", '>'),
        ("&quot;", '"'),
        ("&#x27;", '\''),
        ("&#39;", '\''),
    ];
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find('&') {
        out.push_str(&rest[..start]);
        rest = &rest[start..];
        let entity = ENTITIES.iter().find(|(name, _)| rest.starts_with(name));
        let (name, character) = entity.copied().unwrap_or(("&", '&'));
        out.push(character);
        rest = &rest[name.len()..];
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn split(content: &str) -> (String, Option<String>) {
        separate_inline_reasoning(Role::Assistant, content.to_owned(), None)
    }

    #[test]
    fn splits_details_and_think_blocks() {
        for content in [
            "<details type=\"reasoning\" done=\"true\" duration=\"3\">\n<summary>Thought for 3 seconds</summary>\n> Check A.\n> Check B.\n</details>\nAnswer.",
            "<think>\nCheck A.\nCheck B.\n</think>\n\nAnswer.",
            "\n<details open data-x='a>b' type='reasoning'>Check A.\nCheck B.</details>Answer.",
        ] {
            assert_eq!(
                split(content),
                ("Answer.".to_owned(), Some("Check A.\nCheck B.".to_owned())),
                "{content}"
            );
        }
    }

    #[test]
    fn unescapes_reasoning_only_when_its_quote_prefix_is_escaped() {
        let details = |body: &str| {
            split(&format!(
                "<details type=\"reasoning\" done=\"true\">\n<summary>Thought for 2 seconds</summary>\n{body}\n</details>\nAnswer."
            ))
            .1
            .unwrap_or_default()
        };
        assert_eq!(
            details(
                "&gt; It&#x27;s &lt;b&gt; &amp;amp; &quot;c&quot; &copy;\n&gt;\n\n&gt; &gt; End"
            ),
            "It's <b> &amp; \"c\" &copy;\n\n\n> End"
        );
        assert_eq!(
            details("> Write &gt; as &amp;gt;"),
            "Write &gt; as &amp;gt;"
        );
        assert_eq!(details("Plain &gt; text"), "Plain &gt; text");
    }

    #[test]
    fn joins_reasoning_around_tool_call_blocks_and_keeps_the_tool_call() {
        let tool =
            "<details type=\"tool_calls\" name=\"search\">\n<summary>Done</summary>\n</details>";
        let content = format!(
            "<details type=\"reasoning\"><summary>s</summary>one</details>\n{tool}\n<details type=\"reasoning\"><summary>s</summary>two</details>\nAnswer."
        );
        assert_eq!(
            split(&content),
            (format!("{tool}\nAnswer."), Some("one\n\ntwo".to_owned()))
        );
    }

    #[test]
    fn handles_nested_and_unbalanced_details() {
        assert_eq!(
            split("<details type=\"reasoning\">a <details>b</details> c</details>Answer."),
            (
                "Answer.".to_owned(),
                Some("a <details>b</details> c".to_owned())
            )
        );
        assert_eq!(
            split("<details type=\"reasoning\">use a <details> tag</details>Answer."),
            ("Answer.".to_owned(), Some("use a <details> tag".to_owned()))
        );
    }

    #[test]
    fn keeps_content_that_is_not_complete_leading_reasoning() {
        for content in [
            "Plain answer.",
            "Use <think>tags</think> here.",
            "<think>never closed",
            "<think>only reasoning</think>",
            "<details type=\"reasoning\">never closed",
            "<details type=\"reasoning\">only reasoning</details>",
            "<details><summary>Hint</summary>Body</details>",
            "<detailsx type=\"reasoning\">a</detailsx>",
            "<details type=\"reasoning",
        ] {
            assert_eq!(split(content), (content.to_owned(), None), "{content}");
        }
        let typed = "<think>typed by a person</think> ok";
        assert_eq!(
            separate_inline_reasoning(Role::User, typed.to_owned(), None),
            (typed.to_owned(), None)
        );
    }

    #[test]
    fn merges_with_separately_stored_reasoning() {
        let merge = |stored: &str| {
            separate_inline_reasoning(
                Role::Assistant,
                "<think>inline</think>Answer.".to_owned(),
                Some(stored.to_owned()),
            )
            .1
        };
        assert_eq!(merge("inline").as_deref(), Some("inline"));
        assert_eq!(merge("stored").as_deref(), Some("stored\n\ninline"));
    }
}
