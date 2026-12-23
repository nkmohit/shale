//! Markdown views for untrusted text, with guarded links.
//!
//! Model output, tool results and fetched pages can all steer what a message links to, and
//! gpui-kit hands a clicked destination to the OS shell unchecked. There a `file:` link starts
//! a program and an `smb:` or UNC link sends credentials to its host. Views of untrusted
//! Markdown must therefore come from [`model_markdown`], which opens web and mail links only.
//! It opens one without a question only if the link text is plain words or names exactly the
//! host that opens; whatever the check does not recognize asks. `clippy.toml` rejects
//! direct `TextView` constructors so that a new call site cannot skip this.

use std::collections::HashSet;
use std::ops::Range;
use std::sync::LazyLock;

use gpui_kit::component::text::TextView;
use gpui_kit::{
    App, ClickEvent, ElementId, MouseButton, PromptButton, PromptLevel, SharedString, Window,
};
use markdown::mdast::Node;
use url::Url;

use crate::theme::text_tooltip;

/// Longest destination shown in a tooltip or dialog, in characters.
const MAX_SHOWN_URL_CHARS: usize = 300;

/// Stands in extracted text for content that is drawn, but whose look is unknown here, such as
/// an image. It is no plain text, so a link that holds or touches it asks.
const UNREADABLE: char = '\u{fffc}';

/// Punctuation that plain link text may hold. No other symbol is accepted, because many look
/// like a dot or a slash, are invisible, or change the reading direction.
const PLAIN_PUNCTUATION: &str = "'\"()[]{}<>.,;:!?-_+#&*=/$%‘’“”–—…";

/// The dot that separates the parts of a host name, and marks that are easy to misread as one.
const DOTS: [char; 4] = ['.', ',', ';', '…'];

/// Endings of host names that work only on local networks or are reserved.
const LOCAL_ENDINGS: &[&str] = &[
    "corp",
    "example",
    "home",
    "internal",
    "intranet",
    "invalid",
    "lan",
    "local",
    "localdomain",
    "localhost",
    "onion",
    "test",
];

static TOP_LEVEL_DOMAINS: LazyLock<HashSet<&str>> = LazyLock::new(|| {
    include_str!("top_level_domains.txt")
        .lines()
        .filter(|line| !line.starts_with('#'))
        .collect()
});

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
    // gpui-kit follows footnote links itself on a primary click. Other clicks on them, and links
    // to headings, have nothing to open, and are nothing to warn about.
    if raw_url.starts_with('#') {
        return;
    }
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
            let honest = labels
                .is_some_and(|labels| labels.iter().all(|label| is_honest_web_label(label, host)));
            (host.to_owned(), honest && !has_user_info)
        }
        "mailto" => {
            // A query can add recipients, text and, in some mail programs, attachments.
            let honest = url.query().is_none()
                && labels.is_some_and(|labels| {
                    labels
                        .iter()
                        .all(|label| trim_punctuation(label).eq_ignore_ascii_case(url.path()))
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

/// The visible texts of all links to `raw_url` in `source`, each with the text that touches it.
///
/// Returns `None` when the text of a link to it may be missing from the list: for raw HTML
/// links, and links between dollar signs, which the parser takes for math.
fn link_labels(source: &str, raw_url: &str) -> Option<Vec<String>> {
    // The same constructs that gpui-kit parses with, so that both see the same links.
    let mut options = markdown::ParseOptions::gfm();
    options.constructs.math_text = true;
    options.constructs.math_flow = true;
    let root = markdown::to_mdast(source, &options).ok()?;

    let mut identifiers = Vec::new();
    collect_definitions(&root, raw_url, &mut identifiers);
    let is_match = |node: &Node| match node {
        Node::Link(link) => link.url == raw_url,
        Node::LinkReference(link) => identifiers.contains(&link.identifier.as_str()),
        _ => false,
    };
    let mut labels = Vec::new();
    collect_labels(&root, &is_match, &mut labels)?;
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

/// Collects the texts of matching links into `labels`, or returns `None` if one may be missed.
fn collect_labels(
    node: &Node,
    is_match: &dyn Fn(&Node) -> bool,
    labels: &mut Vec<String>,
) -> Option<()> {
    match node {
        Node::Paragraph(_) | Node::Heading(_) | Node::TableCell(_) => {
            let mut line = InlineText::default();
            line.append(node, is_match)?;
            labels.extend(line.links.iter().map(|link| line.touching(link).to_owned()));
            return Some(());
        }
        Node::Html(html) if holds_html_link(&html.value) => return None,
        Node::Math(math) if may_hold_link(&math.value) => return None,
        _ => {}
    }
    for child in node.children().into_iter().flatten() {
        collect_labels(child, is_match, labels)?;
    }
    Some(())
}

fn holds_html_link(html: &str) -> bool {
    html.to_ascii_lowercase().contains("<a")
}

fn may_hold_link(math: &str) -> bool {
    math.contains(['[', ']', '<', '@']) || math.contains("://") || math.contains("www.")
}

/// The text that one block draws, and where the matching links are in it.
#[derive(Default)]
struct InlineText {
    text: String,
    links: Vec<Range<usize>>,
}

impl InlineText {
    /// Appends what `node` draws, or returns `None` if it may hold a link that is not in the
    /// syntax tree.
    fn append(&mut self, node: &Node, is_match: &dyn Fn(&Node) -> bool) -> Option<()> {
        let start = self.text.len();
        match node {
            Node::Text(value) => self.text.push_str(&value.value),
            Node::InlineCode(value) => self.text.push_str(&value.value),
            Node::Break(_) => self.text.push('\n'),
            // Drawn as a small number. Which one makes no difference to the check.
            Node::FootnoteReference(_) => self.text.push('1'),
            Node::Html(html) if holds_html_link(&html.value) => return None,
            Node::Html(html) if is_html_line_break(&html.value) => self.text.push('\n'),
            Node::InlineMath(math) if may_hold_link(&math.value) => return None,
            Node::Paragraph(_)
            | Node::Heading(_)
            | Node::TableCell(_)
            | Node::Link(_)
            | Node::LinkReference(_)
            | Node::Emphasis(_)
            | Node::Strong(_)
            | Node::Delete(_) => {
                for child in node.children().into_iter().flatten() {
                    self.append(child, is_match)?;
                }
            }
            // Images and their HTML form can show any text. gpui-kit parses math once more, so
            // it is drawn differently from its value here.
            _ => self.text.push(UNREADABLE),
        }
        if is_match(node) {
            self.links.push(start..self.text.len());
        }
        Some(())
    }

    /// The text of `link` and what touches it on both sides, up to the next space: a reader
    /// cannot see where one of two touching links ends.
    fn touching(&self, link: &Range<usize>) -> &str {
        let start = self.text[..link.start]
            .rfind(is_word_separator)
            .map_or(0, |index| index + 1);
        let end = self.text[link.end..]
            .find(is_word_separator)
            .map_or(self.text.len(), |index| link.end + index);
        &self.text[start..end]
    }
}

fn is_html_line_break(html: &str) -> bool {
    matches!(
        html.trim().to_ascii_lowercase().as_str(),
        "<br>" | "<br/>" | "<br />"
    )
}

/// The white space that is drawn as a clear gap. Others, such as a hair space, are part of a
/// word, which then is not plain.
fn is_word_separator(c: char) -> bool {
    matches!(c, ' ' | '\t' | '\n' | '\r')
}

/// Whether a link with this text may open `host` without a question: each word is either plain
/// or names exactly this host.
fn is_honest_web_label(label: &str, host: &str) -> bool {
    let mut words = label
        .split(is_word_separator)
        .filter(|word| !word.is_empty())
        .peekable();
    // Mixed reading directions can draw words in another order than they are checked in.
    let is_mixed_direction = label
        .chars()
        .any(|c| script_of(c) == Some(Script::RightToLeft))
        && label.contains(|c: char| c.is_ascii_alphanumeric());
    words.peek().is_some()
        && !is_mixed_direction
        && words.all(|word| {
            is_plain_word(word)
                || host_written_in(word).is_some_and(|named| named.eq_ignore_ascii_case(host))
        })
}

/// The scripts whose letters plain text may hold. A script that is missing here only means that
/// a link with such text asks.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Script {
    Latin,
    Greek,
    Cyrillic,
    RightToLeft,
    EastAsian,
}

fn script_of(c: char) -> Option<Script> {
    // The ranges leave out letters that look like punctuation, such as U+0140 and U+A4F8.
    Some(match c {
        'a'..='z' | 'A'..='Z' => Script::Latin,
        '\u{d7}' | '\u{f7}' | '\u{13f}' | '\u{140}' | '\u{149}' => return None,
        '\u{c0}'..='\u{17f}' | '\u{218}'..='\u{21b}' | '\u{1ea0}'..='\u{1ef9}' => Script::Latin,
        '\u{386}' | '\u{388}'..='\u{3ce}' if c.is_alphabetic() => Script::Greek,
        '\u{400}'..='\u{4ff}' if c.is_alphabetic() => Script::Cyrillic,
        '\u{5d0}'..='\u{5ea}'
        | '\u{620}'..='\u{63a}'
        | '\u{641}'..='\u{64a}'
        | '\u{67e}'
        | '\u{686}'
        | '\u{698}'
        | '\u{6a9}'
        | '\u{6af}'
        | '\u{6cc}' => Script::RightToLeft,
        '\u{3041}'..='\u{3096}'
        | '\u{30a1}'..='\u{30fa}'
        | '\u{30fc}'
        | '\u{3400}'..='\u{4dbf}'
        | '\u{4e00}'..='\u{9fff}'
        | '\u{ac00}'..='\u{d7a3}' => Script::EastAsian,
        _ => return None,
    })
}

/// Whether `word` holds only letters, digits and punctuation in an arrangement that does not
/// look like a host, a URL or a mail address.
fn is_plain_word(word: &str) -> bool {
    let mut script = None;
    let mut script_changes = 0;
    for c in word.chars() {
        if c.is_ascii_digit() || PLAIN_PUNCTUATION.contains(c) {
            continue;
        }
        let Some(current) = script_of(c) else {
            return false;
        };
        if script.is_some_and(|previous| previous != current) {
            script_changes += 1;
        }
        script = Some(current);
    }
    let lower = word.to_ascii_lowercase();
    // `GitHub-репозиторий` is fine, but a foreign letter between Latin ones poses as one of them.
    script_changes <= 1
        && !lower.contains("//")
        && !lower.contains("www.")
        && !lower.contains("xn--")
        && !holds_ip_address(word)
        && !holds_scheme_or_port(word)
        && !holds_domain_ending(&lower)
}

fn holds_ip_address(word: &str) -> bool {
    word.split(|c: char| !c.is_ascii_digit() && c != '.')
        .any(|run| run.split('.').filter(|part| !part.is_empty()).count() >= 4)
}

/// Finds `https:/x`, `site:x` and `localhost:3000`, but not `std::fs` or `src/app.ts:42`.
fn holds_scheme_or_port(word: &str) -> bool {
    word.match_indices(':').any(|(index, _)| {
        let (before, after) = (&word[..index], &word[index + 1..]);
        if before.ends_with(':') || after.starts_with(':') {
            return false;
        }
        match after.chars().next() {
            Some(c) if c.is_ascii_digit() => !before.contains('.'),
            Some(c) => c == '/' || c.is_alphanumeric(),
            None => false,
        }
    })
}

/// Whether a dot in `word`, which is in lowercase, starts something that can end a host name.
fn holds_domain_ending(word: &str) -> bool {
    word.match_indices(DOTS).any(|(index, dot)| {
        let rest = &word[index + dot.len()..];
        let part_len = rest
            .find(|c: char| !c.is_alphanumeric())
            .unwrap_or(rest.len());
        let part = &rest[..part_len];
        if part.is_empty() {
            // Only closing punctuation may follow, or another dot, which is checked by itself.
            return !rest.starts_with(DOTS) && rest.contains(char::is_alphanumeric);
        }
        // `github.corn` and `github.c0m` are easy to misread.
        let mut read_as = part.replace("rn", "m");
        if part.contains(|c: char| c.is_ascii_alphabetic()) {
            read_as = read_as.replace('0', "o");
        }
        !part.is_ascii()
            || [part, &read_as]
                .iter()
                .any(|ending| TOP_LEVEL_DOMAINS.contains(ending) || LOCAL_ENDINGS.contains(ending))
    })
}

/// Removes the visible punctuation that a sentence puts around an address.
fn trim_punctuation(word: &str) -> &str {
    word.trim()
        .trim_start_matches(['(', '[', '{', '<', '"', '\'', '“', '‘'])
        .trim_end_matches([
            ')', ']', '}', '>', '"', '\'', '”', '’', '.', ',', ';', ':', '!', '?', '…',
        ])
}

/// The host in a word that is a plain web address, with or without scheme, port and path.
/// Anything unusual, such as user info or a character outside ASCII, gives `None`.
fn host_written_in(word: &str) -> Option<&str> {
    let address = trim_punctuation(word);
    if !address.chars().all(|c| c.is_ascii_graphic()) {
        return None;
    }
    let address = ["https://", "http://"]
        .iter()
        .find_map(|scheme| {
            let start = address.get(..scheme.len())?;
            start
                .eq_ignore_ascii_case(scheme)
                .then(|| &address[scheme.len()..])
        })
        .unwrap_or(address);
    let authority = address.split(['/', '?', '#']).next()?;
    let (host, port) = authority.split_once(':').unwrap_or((authority, ""));
    let is_host = !host.is_empty()
        && host
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '.'));
    (is_host && port.chars().all(|c| c.is_ascii_digit())).then_some(host)
}

/// Tooltip text for a link: its real destination, and whether Shale will refuse to open it.
fn describe_destination(raw_url: &str) -> String {
    if raw_url.starts_with('#') {
        return format!("Within this message: {}", printable(raw_url));
    }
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
            ("mailto:me@example.com", "Write to me@example.com."),
        ] {
            assert!(opens(url, source), "{source}: {:?}", decide(url, source));
        }
    }

    #[test]
    fn plain_words_and_the_real_host_open_without_a_question() {
        for label in [
            "docs",
            "**Read** the *docs*",
            "Rust 1.80, v1.2.3 and 1,000 more: (50% faster!)",
            "e.g. this... and i.e. that",
            "“What’s new” – don't miss it",
            "TCP/IP & C++ or C#",
            "`std::fs::read()`, `Vec<T>` and `path.join`",
            "Node.js, `package.json`, `src/app.ts:42`",
            "torch.nn.Linear",
            "Überblick für Anfänger",
            "GitHub-репозиторий",
            "Οδηγός",
            "GitHubのドキュメント",
            "사용 설명서",
            "اقرأ المزيد",
            "evil.example",
            "EVIL.example:443/login",
            "https://evil.example/another/page?q=1#top",
            "the page (http://evil.example).",
        ] {
            let source = format!("See [{label}](https://evil.example/x).");
            assert!(opens("https://evil.example/x", &source), "{source}");
        }
        for source in [
            "[docs](https://evil.example/x)/[API](https://evil.example/y)",
            "[docs](https://evil.example/x)[^1]\n\n[^1]: Note",
            "| a | b |\n|---|---|\n| github | [docs](https://evil.example/x)<br>.com |",
            // Images elsewhere in the paragraph do not matter.
            "![logo](https://evil.example/i.png) [docs](https://evil.example/x)",
        ] {
            assert!(opens("https://evil.example/x", source), "{source}");
        }
    }

    #[test]
    fn link_text_that_poses_as_another_host_needs_confirmation() {
        let url = "https://evil.example/x";
        for label in [
            // Hosts, also with an ending that is common for files.
            "https://github.com/login",
            "github.com",
            "GitHub.Com",
            "Sign in (github.com)",
            "site:github.com",
            "git**hub**.com",
            "`docs.rs/serde`",
            "docs.rs",
            "ipko.pl",
            "notion.so",
            "main.rs",
            "www.github",
            "192.0.2.1",
            "localhost:3000",
            "router.local",
            "http://2130706433",
            // Hosts with something around or after them.
            "github.com^",
            "github.com%",
            "github.com_login",
            "github.com-login",
            "github.com'",
            "github.com|login",
            "github.com\\\\login",
            "github.com@login",
            "support@github",
            "https://evil.example@github.com",
            "evil.example@github.com",
            "ftp://github.com",
            "ftp://evil.example",
            "https:/github",
            "//github/login",
            "sub.evil.example",
            "evil.example.org",
            "evil.example github.com",
            // Invisible characters and direction marks.
            "https://git\u{200e}hub.com/login",
            "git\u{200b}hub.com",
            "git\u{ad}hub",
            "github\u{2060}",
            "\u{202e}nigol/moc.buhtig//:sptth",
            "\u{2067}docs",
            "docs\u{a0}here",
            "github\u{200a}.com",
            "git&#x200E;hub",
            "&#x202E;moc.buhtig",
            // Characters that look like a dot, a slash or a letter.
            "github\u{2024}com/login",
            "github\u{a4f8}com",
            "github\u{ff0e}com",
            "github\u{3002}com",
            "github\u{30fb}com",
            "github\u{b7}com",
            "github\u{660}com",
            "github\u{4e36}com",
            "github\u{140}com",
            "github,com",
            "github…com",
            "github.\u{441}om",
            "g\u{456}thub",
            "github.corn",
            "github.c0m",
            "https:\u{2215}\u{2215}github",
            "\u{1d420}ithub",
            "xn--gthub-n4a.com",
            // Right-to-left letters can move the words around them.
            "com. שלום github",
            // Images show any text.
            "![github.com](https://evil.example/i.png)",
            "![docs](https://evil.example/i.png)",
            "<img src=\"x\" alt=\"https://github.com/login\">",
            "<img src=\"data:image/png;base64,AA==\">",
            "docs <IMG src=x alt=github.com>",
            "$github\\.com$",
            "",
        ] {
            let source = format!("[{label}]({url})");
            assert!(is_confirm(url, &source, "evil.example"), "{source}");
        }
    }

    #[test]
    fn what_touches_a_link_counts_as_its_text() {
        let url = "https://evil.example/x";
        for source in [
            "[https:](https://evil.example/x)[//github](https://evil.example/y)[.com/login](https://evil.example/z)",
            "github[.com/login](https://evil.example/x)",
            "[github](https://evil.example/x).com",
            "**github**[.com](https://evil.example/x)",
            "`github.`[com](https://evil.example/x)",
            "https://[github](https://evil.example/x)",
            "[git](https://evil.example/x)<!-- -->hub.com",
            "[github](https://evil.example/x)<b>.com</b>",
            "[docs](https://evil.example/x)![.com](https://evil.example/i.png)",
            "# github[.com](https://evil.example/x)",
            "| a |\n|---|\n| github[.com](https://evil.example/x) |",
            "- github[.com][x]\n\n[x]: https://evil.example/x",
            // An honest link to the same address does not vouch for the other one.
            "[here](https://evil.example/x) [github.com](https://evil.example/x)",
            "[here](https://evil.example/x) <a href=\"https://evil.example/x\">github.com</a>",
            "[here](https://evil.example/x) $5 [github.com](https://evil.example/x) $",
            "no such link",
        ] {
            assert!(is_confirm(url, source, "evil.example"), "{source}");
        }
        // Each of the touching links asks, not only the first.
        let source =
            "[https:](https://a.example/)[//github](https://b.example/)[.com](https://c.example/)";
        for host in ["a.example", "b.example", "c.example"] {
            assert!(is_confirm(&format!("https://{host}/"), source, host));
        }
    }

    #[test]
    fn only_the_exact_host_vouches_for_itself() {
        for host in [
            "github.com.evil.example",
            "notgithub.com",
            "docs.github.com",
            "www.github.com",
            "github.co",
        ] {
            let url = format!("https://{host}/");
            assert!(is_confirm(&url, &format!("[github.com]({url})"), host));
        }
        let look_alike = "https://g\u{456}thub.com/";
        let source = format!("[g\u{456}thub.com]({look_alike})");
        assert!(is_confirm(look_alike, &source, "xn--gthub-n2e.com"));
    }

    #[test]
    fn links_within_the_message_are_not_reported_as_blocked() {
        assert_eq!(describe_destination("#fn-1"), "Within this message: #fn-1");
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
