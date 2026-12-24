//! Renders documents embedded in provider exports (ChatGPT Canvas, Claude
//! Artifacts, extracted attachment text) as Markdown message content, which
//! keeps them readable in the timeline and searchable through FTS5.

use std::collections::HashMap;

use shale_core::Conversation;

/// Longest document name kept in headings and fence titles, in characters.
const MAX_NAME_CHARS: usize = 200;

/// Total length of the names repeated in headings and titles of one conversation, in
/// bytes. An edit does not carry the name of its document, so a file with one long name
/// and very many tiny edits would otherwise become many times its size.
const MAX_REPEATED_NAME_BYTES: usize = 256 * 1024;

/// Length of a name after [`MAX_REPEATED_NAME_BYTES`] is used up, in characters.
const SHORT_NAME_CHARS: usize = 12;

/// Longest chat title repeated in an import warning, in characters.
const MAX_WARNING_TITLE_CHARS: usize = 80;

/// Name shown for a document whose export entry carries no usable title.
const UNTITLED: &str = "Untitled";

/// Normalizes an untrusted document name so it stays on one line and cannot
/// break out of a fence info string (backticks) or its quoted title (`"`).
pub(crate) fn clean_document_name(raw: &str) -> String {
    let single_line = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    let name: String = single_line
        .chars()
        .filter(|c| !c.is_control() && *c != '`')
        .map(|c| if c == '"' { '\'' } else { c })
        .take(MAX_NAME_CHARS)
        .collect();
    let name = name.trim();
    if name.is_empty() {
        UNTITLED.to_owned()
    } else {
        name.to_owned()
    }
}

/// Maps a ChatGPT Canvas type (`document`, `code/python`) or a Claude Artifact
/// MIME type to a fence language. Unknown types fall back to `text`.
pub(crate) fn language_for_document_type(document_type: &str) -> String {
    let normalized = document_type.trim().to_ascii_lowercase();
    let language = match normalized.as_str() {
        "document" | "text/markdown" => "markdown",
        "text/html" => "html",
        "image/svg+xml" => "svg",
        "application/vnd.ant.mermaid" => "mermaid",
        "application/vnd.ant.react" | "code/react" => "jsx",
        other => other.strip_prefix("code/").unwrap_or("text"),
    };
    if language == "other" {
        return "text".to_owned();
    }
    clean_language(language)
}

/// Accepts a language tag only when it is a single safe info-string token.
pub(crate) fn clean_language(raw: &str) -> String {
    let language = raw.trim().to_ascii_lowercase();
    let is_safe = !language.is_empty()
        && language.len() <= 32
        && language
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '#' | '_' | '.'));
    if is_safe { language } else { "text".to_owned() }
}

/// Renders a complete document as a heading plus a titled fenced block.
///
/// The heading is needed because the timeline does not display fence titles;
/// the title lets the artifact pane name the block and group its revisions.
/// `name` must come from [`clean_document_name`].
pub(crate) fn render_document(label: &str, name: &str, language: &str, body: &str) -> String {
    format!(
        "**{label}: {name}**\n\n{}",
        fenced(&format!("{language} title=\"{name}\""), body)
    )
}

/// Numbers the edit fragments of one conversation, separately for each document.
#[derive(Default)]
pub(crate) struct EditNumbers {
    /// Fragments seen so far by lowercase document name, because the artifact pane
    /// compares titles without regard to ASCII case.
    seen: HashMap<String, usize>,
    /// Bytes of the names shown so far.
    name_bytes: usize,
}

impl EditNumbers {
    /// Returns `name` as it may be shown, shortened once this conversation has
    /// repeated too much text in names.
    pub(crate) fn shown_name(&mut self, name: String) -> String {
        if self.name_bytes + name.len() <= MAX_REPEATED_NAME_BYTES {
            self.name_bytes += name.len();
            return name;
        }
        match name.char_indices().nth(SHORT_NAME_CHARS) {
            Some((end, _)) => format!("{}…", &name[..end]),
            None => name,
        }
    }

    fn next_title(&mut self, name: &str) -> String {
        let number = self.seen.entry(name.to_ascii_lowercase()).or_insert(0);
        *number += 1;
        format!("{name} (edit {number})")
    }
}

/// Renders the replacement text of an edit that cannot be replayed against the
/// full document. Every fragment gets a title of its own, so that the artifact
/// pane shows it neither as a revision of the document nor, as it does for
/// untitled blocks of one kind, as a revision of an unrelated fragment.
pub(crate) fn render_partial_edit(
    label: &str,
    name: &str,
    language: &str,
    replacements: &[&str],
    edit_numbers: &mut EditNumbers,
) -> String {
    let mut out = format!("**{label} edit: {name}**");
    for replacement in replacements.iter().filter(|r| !r.trim().is_empty()) {
        let shown = edit_numbers.shown_name(name.to_owned());
        let title = edit_numbers.next_title(&shown);
        out.push_str("\n\n");
        out.push_str(&fenced(
            &format!("{language} title=\"{title}\""),
            replacement,
        ));
    }
    out
}

/// Words a warning about one imported chat.
///
/// `conversation` is the chat as it is stored, so an untitled one appears under
/// the title that the sidebar shows. Titles can repeat, so the ID is named too.
pub(crate) fn conversation_warning(
    source: &str,
    conversation: &Conversation,
    what: &str,
) -> String {
    let mut title: String = conversation
        .title
        .chars()
        .take(MAX_WARNING_TITLE_CHARS)
        .collect();
    if title.len() < conversation.title.len() {
        title.push('…');
    }
    format!(
        "{source} conversation {title:?}: {what} (id {})",
        conversation.id
    )
}

/// Wraps `body` in a code fence that the body itself cannot close.
pub(crate) fn fenced(info: &str, body: &str) -> String {
    // The fence must be longer than any backtick run inside the document, or a
    // Markdown body with its own code blocks would close it early.
    let mut longest_run = 0usize;
    let mut run = 0usize;
    for byte in body.bytes() {
        run = if byte == b'`' { run + 1 } else { 0 };
        longest_run = longest_run.max(run);
    }
    let fence = "`".repeat((longest_run + 1).max(3));
    let line_break = if body.ends_with('\n') { "" } else { "\n" };
    format!("{fence}{info}\n{body}{line_break}{fence}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn document_names_cannot_escape_the_fence_info_string() {
        assert_eq!(clean_document_name(" a\n`b`  \"c\" "), "a b 'c'");
        assert_eq!(clean_document_name(" \n "), "Untitled");
        assert_eq!(clean_document_name(&"é".repeat(500)).chars().count(), 200);
    }

    #[test]
    fn document_types_map_to_fence_languages() {
        for (document_type, language) in [
            ("document", "markdown"),
            ("code/python", "python"),
            ("code/c++", "c++"),
            ("code/other", "text"),
            ("code/bad lang`", "text"),
            ("text/html", "html"),
            ("image/svg+xml", "svg"),
            ("application/vnd.ant.mermaid", "mermaid"),
            ("application/vnd.ant.react", "jsx"),
            ("something/else", "text"),
        ] {
            assert_eq!(language_for_document_type(document_type), language);
        }
    }

    #[test]
    fn nested_fences_stay_inside_one_titled_artifact() {
        let body = "# Notes\n\n````md\n```rust\nfn main() {}\n```\n````\nend";
        let rendered = render_document("Canvas", "My Notes", "markdown", body);
        let artifacts = shale_core::extract_fenced_artifacts(&rendered);
        assert_eq!(artifacts.len(), 1);
        assert_eq!(artifacts[0].filename.as_deref(), Some("My Notes"));
        assert_eq!(artifacts[0].content.trim_end(), body);
    }
}
