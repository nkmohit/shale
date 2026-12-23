//! Markdown views for untrusted text, with guarded links.
//!
//! Model output, tool results and fetched pages can all steer what a message links to, and
//! gpui-kit hands a clicked destination to the OS shell unchecked. There a `file:` link starts
//! a program and an `smb:` or UNC link sends credentials to its host. Views of untrusted
//! Markdown must therefore come from [`model_markdown`], which opens web and mail links only,
//! and asks first when the link text does not match the destination. `clippy.toml` rejects
//! direct `TextView` constructors so that a new call site cannot skip this.

use gpui_kit::component::text::TextView;
use gpui_kit::{
    App, ClickEvent, ElementId, MouseButton, PromptButton, PromptLevel, SharedString, Window,
};
use markdown::mdast::Node;
use url::Url;

use crate::theme::text_tooltip;

/// Longest destination shown in a tooltip or dialog, in characters.
const MAX_SHOWN_URL_CHARS: usize = 300;

/// Endings of common file names. `main.rs` or `README.md` as link text names a file, even
/// though `rs` and `md` are also top-level domains.
const FILE_NAME_ENDINGS: &[&str] = &[
    "c", "cc", "cpp", "css", "csv", "go", "h", "hpp", "htm", "html", "java", "js", "json", "jsx",
    "kt", "lock", "log", "md", "ml", "mov", "pdf", "php", "pl", "ps", "py", "rb", "rs", "sh", "so",
    "toml", "ts", "tsx", "txt", "xml", "yaml", "yml", "zip",
];

/// What to do with a clicked link.
#[derive(Debug, Clone, PartialEq, Eq)]
enum LinkDecision {
    /// Open this normalized URL.
    Open(String),
    /// Show the real destination and open `url` only if the user agrees.
    Confirm {
        /// Host or mail address that the link really leads to.
        target: String,
        /// Normalized URL.
        url: String,
    },
    /// Never open it.
    Block,
}

/// Creates a view of untrusted Markdown whose links are safe to click.
// `expect` and not `allow`: clippy then also reports it if the rule in `clippy.toml` stops matching.
#[expect(
    clippy::disallowed_methods,
    reason = "this is where the link guard is added"
)]
pub(crate) fn model_markdown(
    id: impl Into<ElementId>,
    content: impl Into<SharedString>,
) -> TextView {
    let content = content.into();
    let source = content.clone();
    TextView::markdown(id, content)
        .on_link_click(move |url, event, window, cx| {
            if is_activation(event) {
                follow_link(url, &source, window, cx);
            }
        })
        .link_tooltip(|url, window, cx| text_tooltip(describe_destination(url))(window, cx))
}

/// Whether `event` is one that opens links: a primary or middle click, a tap, or a key press.
fn is_activation(event: &ClickEvent) -> bool {
    match event {
        ClickEvent::Mouse(click) => {
            matches!(click.up.button, MouseButton::Left | MouseButton::Middle)
        }
        ClickEvent::Keyboard(_) => true,
        ClickEvent::Touch(click) => !click.long_press,
    }
}

fn follow_link(raw_url: &str, source: &str, window: &mut Window, cx: &mut App) {
    match decide(raw_url, source) {
        LinkDecision::Open(url) => cx.open_url(&url),
        LinkDecision::Confirm { target, url } => {
            let answer = window.prompt(
                PromptLevel::Warning,
                &format!("Open a link to {target}?"),
                Some(&format!(
                    "Check that this is where you want to go. The full address is:\n\n{}",
                    printable(&url)
                )),
                &[
                    PromptButton::ok("Open Link"),
                    PromptButton::cancel("Cancel"),
                ],
                cx,
            );
            cx.spawn(async move |cx| {
                if answer.await == Ok(0) {
                    cx.update(|cx| cx.open_url(&url));
                }
            })
            .detach();
        }
        LinkDecision::Block => {
            // Nothing depends on the answer: there is only a button to close the dialog.
            drop(window.prompt(
                PromptLevel::Warning,
                "Link blocked",
                Some(&format!(
                    "Shale opens only web and email links from messages. This one points to:\n\n{}",
                    printable(raw_url)
                )),
                &[PromptButton::ok("OK")],
                cx,
            ));
        }
    }
}

/// Decides what a click on a link to `raw_url` in the Markdown `source` may do.
fn decide(raw_url: &str, source: &str) -> LinkDecision {
    // Everything that is not on this list is refused, including relative and UNC paths, which
    // do not parse as absolute URLs.
    let Ok(url) = Url::parse(raw_url) else {
        return LinkDecision::Block;
    };
    let labels = link_labels(source, raw_url);
    let (target, trusted) = match url.scheme() {
        "http" | "https" => {
            let Some(host) = url.host_str() else {
                return LinkDecision::Block;
            };
            // `https://github.com@evil.example/` reads like a link to github.com.
            let has_user_info = !url.username().is_empty() || url.password().is_some();
            let honest = labels.is_some_and(|labels| {
                labels.iter().all(|label| {
                    hosts_named_in(label)
                        .iter()
                        .all(|named| host_covers(named, host))
                })
            });
            (host.to_owned(), honest && !has_user_info)
        }
        "mailto" => {
            // A query can add recipients, text and, in some mail programs, attachments.
            let honest = url.query().is_none()
                && labels.is_some_and(|labels| {
                    labels
                        .iter()
                        .all(|label| label.trim().eq_ignore_ascii_case(url.path()))
                });
            (printable(url.path()), honest)
        }
        _ => return LinkDecision::Block,
    };
    let url = String::from(url);
    if trusted {
        LinkDecision::Open(url)
    } else {
        LinkDecision::Confirm { target, url }
    }
}

/// The visible texts of all links to `raw_url` in `source`.
///
/// Returns `None` when the text of a link to it may be missing from the list: for linked
/// images, raw HTML links, and links between dollar signs, which the parser takes for math.
fn link_labels(source: &str, raw_url: &str) -> Option<Vec<String>> {
    // The same constructs that gpui-kit parses with, so that both see the same links.
    let mut options = markdown::ParseOptions::gfm();
    options.constructs.math_text = true;
    options.constructs.math_flow = true;
    let root = markdown::to_mdast(source, &options).ok()?;

    let mut identifiers = Vec::new();
    collect_definitions(&root, raw_url, &mut identifiers);
    let mut labels = Vec::new();
    collect_labels(&root, raw_url, &identifiers, &mut labels)?;
    (!labels.is_empty()).then_some(labels)
}

/// Collects the identifiers of the reference definitions that point to `raw_url`.
fn collect_definitions<'a>(node: &'a Node, raw_url: &str, identifiers: &mut Vec<&'a str>) {
    if let Node::Definition(definition) = node
        && definition.url == raw_url
    {
        identifiers.push(&definition.identifier);
    }
    for child in node.children().into_iter().flatten() {
        collect_definitions(child, raw_url, identifiers);
    }
}

/// Collects link texts into `labels`, or returns `None` if one cannot be read.
fn collect_labels(
    node: &Node,
    raw_url: &str,
    identifiers: &[&str],
    labels: &mut Vec<String>,
) -> Option<()> {
    let is_match = match node {
        Node::Link(link) => link.url == raw_url,
        Node::LinkReference(link) => identifiers.contains(&link.identifier.as_str()),
        Node::Html(html) if html.value.to_ascii_lowercase().contains("<a") => return None,
        Node::InlineMath(math) if may_hold_link(&math.value) => return None,
        Node::Math(math) if may_hold_link(&math.value) => return None,
        _ => false,
    };
    if is_match {
        let mut label = String::new();
        append_visible_text(node, &mut label)?;
        labels.push(label);
        return Some(());
    }
    for child in node.children().into_iter().flatten() {
        collect_labels(child, raw_url, identifiers, labels)?;
    }
    Some(())
}

fn may_hold_link(math: &str) -> bool {
    math.contains(['[', ']', '<', '@']) || math.contains("://") || math.contains("www.")
}

/// Appends the text that `node` shows, or returns `None` if it shows an image.
fn append_visible_text(node: &Node, text: &mut String) -> Option<()> {
    match node {
        Node::Text(value) => text.push_str(&value.value),
        Node::InlineCode(value) => text.push_str(&value.value),
        Node::InlineMath(value) => text.push_str(&value.value),
        Node::Break(_) => text.push(' '),
        Node::Image(_) | Node::ImageReference(_) => return None,
        _ => {}
    }
    for child in node.children().into_iter().flatten() {
        append_visible_text(child, text)?;
    }
    Some(())
}

/// The hosts that link text appears to name, in normalized form.
fn hosts_named_in(label: &str) -> Vec<String> {
    label
        .split(|c: char| {
            c.is_whitespace()
                || matches!(c, '(' | ')' | '[' | ']' | '<' | '>' | '{' | '}')
                || matches!(
                    c,
                    '"' | '\'' | '`' | ',' | ';' | '|' | '“' | '”' | '‘' | '’'
                )
        })
        .map(|word| word.trim_matches(['.', ':', '!', '?', '…', '*', '_']))
        .filter_map(host_named_by)
        .collect()
}

fn host_named_by(word: &str) -> Option<String> {
    // Reading every address as https keeps the rules the same for all of them.
    if let Some((_, address)) = word.split_once("://") {
        let url = Url::parse(&format!("https://{address}")).ok()?;
        return url.host_str().map(str::to_owned);
    }
    let has_path = word.contains('/');
    // Skip a prefix such as `site:` but keep a port.
    word.split(':').find_map(|part| {
        // The parser also maps look-alikes such as a full-width dot to what they stand for.
        let url = Url::parse(&format!("https://{part}")).ok()?;
        let host = url.host_str()?.trim_end_matches('.');
        if matches!(url.host(), Some(url::Host::Ipv4(_))) {
            // The parser reads any number, such as version `1.2`, as an address.
            let written_in_full = part.split(['/', '?', '#']).next()? == host;
            return written_in_full.then(|| host.to_owned());
        }
        let (_, ending) = host.rsplit_once('.')?;
        let is_domain = ending.len() >= 2 && ending.starts_with(|c: char| c.is_ascii_alphabetic());
        let is_file_name =
            !has_path && !host.starts_with("www.") && FILE_NAME_ENDINGS.contains(&ending);
        (is_domain && !is_file_name).then(|| host.to_owned())
    })
}

/// Whether a link whose text names `named` may lead to `host`: the same host, or one below it.
fn host_covers(named: &str, host: &str) -> bool {
    let normalize = |host: &str| {
        let host = host.trim_end_matches('.');
        host.strip_prefix("www.").unwrap_or(host).to_owned()
    };
    let (named, host) = (normalize(named), normalize(host));
    host == named
        || host
            .strip_suffix(&named)
            .is_some_and(|parent| parent.ends_with('.'))
}

/// Tooltip text for a link: its real destination, and whether Shale will refuse to open it.
fn describe_destination(raw_url: &str) -> String {
    match Url::parse(raw_url) {
        Ok(url) if matches!(url.scheme(), "http" | "https") && url.has_host() => {
            let shown = printable(url.as_str());
            if url.username().is_empty() && url.password().is_none() {
                shown
            } else {
                // The part before the `@` looks like a host but is not one.
                format!("{} ({shown})", url.host_str().unwrap_or_default())
            }
        }
        Ok(url) if url.scheme() == "mailto" => printable(url.as_str()),
        _ => format!("Blocked: {}", printable(raw_url)),
    }
}

/// Makes a URL safe to show: escapes everything but printable ASCII, so that no invisible or
/// text-reversing character can disguise it, and shortens it.
fn printable(url: &str) -> String {
    let mut shown = String::new();
    for (index, c) in url.chars().enumerate() {
        if index == MAX_SHOWN_URL_CHARS {
            shown.push('…');
            break;
        }
        if c == ' ' || c.is_ascii_graphic() {
            shown.push(c);
        } else {
            shown.extend(c.escape_unicode());
        }
    }
    shown
}

#[cfg(test)]
mod tests {
    use super::*;

    fn is_confirm(raw_url: &str, source: &str, expected_target: &str) -> bool {
        matches!(decide(raw_url, source), LinkDecision::Confirm { target, .. } if target == expected_target)
    }

    fn opens(raw_url: &str, source: &str) -> bool {
        matches!(decide(raw_url, source), LinkDecision::Open(_))
    }

    #[test]
    fn only_web_and_mail_links_can_open() {
        for url in [
            "file:///System/Applications/Calculator.app",
            "FILE:///C:/Users/me/Downloads/Invoice.pdf.bat",
            "file://192.0.2.10/share/a",
            "smb://192.0.2.10/share",
            "\\\\192.0.2.10\\share\\a.txt",
            "//192.0.2.10/share/a.txt",
            "C:\\Windows\\System32\\calc.exe",
            "/Applications/Utilities/Terminal.app",
            "ms-settings:privacy",
            "search-ms:query=x",
            "ms-msdt:/id",
            "x-apple.systempreferences:com.apple.preference.security",
            "vscode://file/etc/passwd",
            "javascript:alert(1)",
            "data:text/html,<script>alert(1)</script>",
            "view-source:https://example.com",
            " \tfile:///etc/passwd",
            "docs/README.md",
            "#section",
            "",
        ] {
            let source = format!("[docs](<{url}>)");
            assert_eq!(decide(url, &source), LinkDecision::Block, "{url}");
            assert!(describe_destination(url).starts_with("Blocked: "), "{url}");
        }
    }

    #[test]
    fn web_links_open_in_normalized_form() {
        assert_eq!(
            decide("HTTPS://Docs.rs\\serde", "[docs](HTTPS://Docs.rs\\serde)"),
            LinkDecision::Open("https://docs.rs/serde".into())
        );
        for (url, source) in [
            ("https://github.com/a", "[GitHub](https://github.com/a)"),
            ("https://github.com/a", "<https://github.com/a>"),
            ("https://github.com/a", "See https://github.com/a."),
            ("http://www.example.com", "See www.example.com."),
            (
                "https://docs.github.com/",
                "[github.com](https://docs.github.com/)",
            ),
            (
                "https://github.com/a",
                "[src/main.rs](https://github.com/a)",
            ),
            (
                "https://github.com/a",
                "[main.rs, v1.2.3 and 1.2](https://github.com/a)",
            ),
            (
                "https://github.com/a",
                "[Node.js e.g. here][x]\n\n[x]: https://github.com/a",
            ),
            ("mailto:me@example.com", "Write to me@example.com."),
        ] {
            assert!(opens(url, source), "{source}: {:?}", decide(url, source));
        }
    }

    #[test]
    fn text_that_names_another_host_needs_confirmation() {
        let url = "https://evil.example/x";
        for source in [
            "[https://github.com/login](https://evil.example/x)",
            "[github.com](https://evil.example/x)",
            "[Sign in (github.com)](https://evil.example/x)",
            "[site:github.com](https://evil.example/x)",
            "[git**hub**.com](https://evil.example/x)",
            "[`docs.rs/serde`](https://evil.example/x)",
            "[github\u{ff0e}com](https://evil.example/x)",
            "[git\u{200b}hub.com](https://evil.example/x)",
            "[ftp://github.com](https://evil.example/x)",
            "[192.0.2.1](https://evil.example/x)",
            "[github.com][x]\n\n[x]: https://evil.example/x",
            // An honest link to the same address does not vouch for the other one.
            "[here](https://evil.example/x) [github.com](https://evil.example/x)",
            "[here](https://evil.example/x) <a href=\"https://evil.example/x\">github.com</a>",
            "[here](https://evil.example/x) $5 [github.com](https://evil.example/x) $",
            // The text of an image cannot be read.
            "[![github.com](https://evil.example/i.png)](https://evil.example/x)",
            "no such link",
        ] {
            assert!(is_confirm(url, source, "evil.example"), "{source}");
        }
        assert!(is_confirm(
            "https://github.com.evil.example/",
            "[github.com](https://github.com.evil.example/)",
            "github.com.evil.example"
        ));
        assert!(is_confirm(
            "https://notgithub.com/",
            "[github.com](https://notgithub.com/)",
            "notgithub.com"
        ));
    }

    #[test]
    fn user_info_and_unexpected_mail_need_confirmation() {
        let url = "https://github.com@evil.example/";
        assert!(is_confirm(url, &format!("[docs]({url})"), "evil.example"));
        assert!(describe_destination(url).starts_with("evil.example ("));

        for (url, source) in [
            (
                "mailto:a@evil.example",
                "[support@github.com](mailto:a@evil.example)",
            ),
            (
                "mailto:a@evil.example?attach=/etc/passwd",
                "[a@evil.example](mailto:a@evil.example?attach=/etc/passwd)",
            ),
        ] {
            assert!(is_confirm(url, source, "a@evil.example"), "{source}");
        }
    }

    #[test]
    fn shown_destinations_reveal_hidden_characters_and_stay_short() {
        assert_eq!(
            printable("file:///a\u{202e}b\n"),
            "file:///a\\u{202e}b\\u{a}"
        );
        assert!(describe_destination("https://\u{430}pple.com").starts_with("https://xn--"));
        let long = describe_destination(&format!("https://example.com/{}", "a".repeat(5_000)));
        assert!(long.chars().count() <= MAX_SHOWN_URL_CHARS + 1);
        assert!(long.starts_with("https://example.com/a"));
    }
}
