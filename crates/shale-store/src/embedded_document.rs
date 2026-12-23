//! Renders documents embedded in provider exports (ChatGPT Canvas, Claude
//! Artifacts, extracted attachment text) as Markdown message content, which
//! keeps them readable in the timeline and searchable through FTS5.

/// Longest document name kept in headings and fence titles, in characters.
const MAX_NAME_CHARS: usize = 200;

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

/// Renders the replacement text of an edit that cannot be replayed against the
/// full document. The blocks are untitled so that the artifact pane does not
/// mistake a fragment for a complete revision of the document.
pub(crate) fn render_partial_edit(
    label: &str,
    name: &str,
    language: &str,
    replacements: &[&str],
) -> String {
    let mut out = format!("**{label} edit: {name}**");
    for replacement in replacements.iter().filter(|r| !r.trim().is_empty()) {
        out.push_str("\n\n");
        out.push_str(&fenced(language, replacement));
    }
    out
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
