//! Markdown views for untrusted text, with guarded links.
//!
//! Model output, tool results and fetched pages can all steer what a message links to, and
//! gpui-kit hands a clicked destination to the OS shell unchecked. There a `file:` link starts
//! a program and an `smb:` or UNC link sends credentials to its host. Views of untrusted
//! Markdown must therefore come from [`model_markdown`], which opens web and mail links only.
//! It opens one without a question only if the link text is plain words or names exactly the
//! host that opens; whatever the check does not recognize asks. A site that the user agreed to
//! open is not asked about again until Shale closes. `clippy.toml` rejects direct `TextView`
//! constructors so that a new call site cannot skip this.

use std::collections::HashSet;
use std::net::Ipv6Addr;
use std::ops::Range;
use std::sync::LazyLock;

use gpui_kit::component::text::TextView;
use gpui_kit::{
    App, ClickEvent, ElementId, Global, MouseButton, PromptButton, PromptLevel, SharedString,
    Window,
};
use markdown::ParseOptions;
use markdown::mdast::{Node, Text};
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

/// Hosts of web links that the user agreed to open. Kept in memory only, so that the question
/// comes back after a restart.
#[derive(Default)]
struct ApprovedHosts(HashSet<String>);

impl Global for ApprovedHosts {}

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
        /// Whether agreeing once is enough for other links to the same `target`.
        can_remember: bool,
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
        LinkDecision::Confirm {
            target,
            url,
            can_remember: true,
        } if cx
            .try_global::<ApprovedHosts>()
            .is_some_and(|approved| approved.0.contains(&target)) =>
        {
            cx.open_url(&url);
        }
        LinkDecision::Confirm {
            target,
            url,
            can_remember,
        } => {
            let note = if can_remember {
                "\n\nIf you open it, Shale will not ask about this site again until you quit."
            } else {
                ""
            };
            let answer = window.prompt(
                PromptLevel::Warning,
                &format!("Open a link to {target}?"),
                Some(&format!(
                    "Check that this is where you want to go. The full address is:\n\n{}{note}",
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
                    cx.update(|cx| {
                        if can_remember {
                            cx.default_global::<ApprovedHosts>().0.insert(target);
                        }
                        cx.open_url(&url);
                    });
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
    let (target, trusted, can_remember) = match url.scheme() {
        "http" | "https" => {
            let Some(host) = url.host_str() else {
                return LinkDecision::Block;
            };
            // `https://github.com@evil.example/` reads like a link to github.com.
            let has_user_info = !url.username().is_empty() || url.password().is_some();
            let honest = labels
                .is_some_and(|labels| labels.iter().all(|label| is_honest_web_label(label, host)));
            (host.to_owned(), honest && !has_user_info, !has_user_info)
        }
        "mailto" => {
            // A query can add recipients, text and, in some mail programs, attachments.
            let honest = url.query().is_none()
                && labels.is_some_and(|labels| {
                    labels
                        .iter()
                        .all(|label| trim_punctuation(label).eq_ignore_ascii_case(url.path()))
                });
            (printable(url.path()), honest, false)
        }
        _ => return LinkDecision::Block,
    };
    let url = String::from(url);
    if trusted {
        LinkDecision::Open(url)
    } else {
        LinkDecision::Confirm {
            target,
            url,
            can_remember,
        }
    }
}

/// The visible texts of all links to `raw_url` in `source`, each with the text that touches it.
///
/// Returns `None` when the text of a link to it may be missing from the list: for raw HTML
/// links, and links between double dollar signs, which the parser takes for math.
fn link_labels(source: &str, raw_url: &str) -> Option<Vec<String>> {
    // The same constructs that gpui-kit parses with, so that both see the same links.
    let mut options = ParseOptions::gfm();
    options.constructs.math_text = true;
    options.constructs.math_flow = true;
    let mut root = markdown::to_mdast(source, &options).ok()?;
    options.constructs.math_text = false;
    options.constructs.math_flow = false;
    replace_inline_math(&mut root, source, &options);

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

/// Replaces inline math by what gpui-kit draws for it. "$5 and $10" parses as math, so gpui-kit
/// parses the piece again as prose, and keeps the source text if that finds nothing but text.
fn replace_inline_math(node: &mut Node, source: &str, prose: &ParseOptions) {
    let Some(children) = node.children_mut() else {
        return;
    };
    let mut index = 0;
    while index < children.len() {
        let drawn = match &children[index] {
            Node::InlineMath(math) => math
                .position
                .as_ref()
                .and_then(|position| source.get(position.start.offset..position.end.offset))
                .map(|literal| parse_as_prose(literal, prose)),
            _ => None,
        };
        if let Some(drawn) = drawn {
            let count = drawn.len();
            children.splice(index..=index, drawn);
            index += count;
        } else {
            replace_inline_math(&mut children[index], source, prose);
            index += 1;
        }
    }
}

fn parse_as_prose(literal: &str, prose: &ParseOptions) -> Vec<Node> {
    if let Ok(Node::Root(mut root)) = markdown::to_mdast(literal, prose)
        && let [Node::Paragraph(paragraph)] = root.children.as_mut_slice()
        && !paragraph
            .children
            .iter()
            .all(|child| matches!(child, Node::Text(_)))
    {
        return std::mem::take(&mut paragraph.children);
    }
    vec![Node::Text(Text {
        value: literal.to_owned(),
        position: None,
    })]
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
            // `replace_inline_math` leaves none, unless its place in the source is unknown.
            Node::InlineMath(_) => return None,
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
            // Images and their HTML form can show any text.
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
                || host_written_in(word).is_some_and(|named| {
                    named.eq_ignore_ascii_case(host) && !named.split('.').any(hides_i_or_l)
                })
        })
}

/// Whether the mix of capital and small letters in one part of a host name makes an `i` look
/// like an `l`, or the reverse: `paypaI` is `paypai`, and `OpenAl` is `openal`.
fn hides_i_or_l(part: &str) -> bool {
    let letters = part.as_bytes();
    let has_small_letter = letters.iter().any(u8::is_ascii_lowercase);
    let has_capital = letters.iter().any(u8::is_ascii_uppercase);
    letters.iter().enumerate().any(|(index, letter)| {
        let is_capital_or_edge =
            |neighbor: Option<&u8>| neighbor.is_none_or(|letter| !letter.is_ascii_lowercase());
        match letter {
            b'I' => has_small_letter,
            b'l' => {
                has_capital
                    && is_capital_or_edge(index.checked_sub(1).and_then(|i| letters.get(i)))
                    && is_capital_or_edge(letters.get(index + 1))
            }
            _ => false,
        }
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
        && !lower.replace("vv", "w").contains("www.")
        && !lower.contains("xn--")
        && !holds_ip_address(word)
        && !holds_scheme_or_port(word)
        && !holds_localhost(word)
        && !holds_domain_ending(word)
}

/// Finds IPv4 and IPv6 addresses, also with letters that look like their digits.
fn holds_ip_address(word: &str) -> bool {
    let word: String = word
        .chars()
        .map(|c| match c {
            'I' | 'l' | '!' => '1',
            'O' | 'o' => '0',
            _ => c,
        })
        .collect();
    let holds_v4 = word
        .split(|c: char| !c.is_ascii_digit() && c != '.')
        .any(|run| run.split('.').filter(|part| !part.is_empty()).count() >= 4);
    // `std::fs` does not parse as an address. Addresses without `::` have single colons, which
    // `holds_scheme_or_port` finds.
    let holds_v6 = word
        .split(|c: char| !c.is_alphanumeric() && !matches!(c, ':' | '.'))
        .map(|run| run.trim_end_matches('.'))
        .filter(|run| run.contains("::") && run.contains(char::is_alphanumeric))
        .any(|run| {
            let without_colon = run.strip_suffix(':').unwrap_or(run);
            run.parse::<Ipv6Addr>().is_ok() || without_colon.parse::<Ipv6Addr>().is_ok()
        });
    holds_v4 || holds_v6 || word.contains("[::]")
}

/// `localhost` is the one well-known host name without a dot.
fn holds_localhost(word: &str) -> bool {
    word.split(|c: char| !c.is_alphanumeric() && c != '!')
        .any(|part| can_be_read_as(part.trim_end_matches('!'), "localhost"))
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

/// Whether a dot in `word` starts something that is, or looks like, the end of a host name.
fn holds_domain_ending(word: &str) -> bool {
    word.match_indices(DOTS).any(|(index, dot)| {
        let rest = &word[index + dot.len()..];
        let prefix_while =
            |accepts: fn(char) -> bool| &rest[..rest.find(|c| !accepts(c)).unwrap_or(rest.len())];
        let part = prefix_while(char::is_alphanumeric);
        if part.is_empty() {
            // Only closing punctuation may follow, or another dot, which is checked by itself.
            return !rest.starts_with(DOTS) && rest.contains(char::is_alphanumeric);
        }
        if !part.is_ascii() || TOP_LEVEL_DOMAINS.contains(part.to_ascii_lowercase().as_str()) {
            return true;
        }
        // Digits alone are a version or an amount, and `1.1k` is an amount too.
        if !part.contains(|c: char| c.is_ascii_alphabetic()) || is_amount(&word[..index], part) {
            return false;
        }
        // In `on!ine` the mark poses as a letter, in `yarn.lock!` it ends a sentence.
        let with_marks = prefix_while(|c| c.is_alphanumeric() || c == '!');
        TOP_LEVEL_DOMAINS
            .iter()
            .chain(LOCAL_ENDINGS)
            .any(|ending| can_be_read_as(part, ending) || can_be_read_as(with_marks, ending))
    })
}

/// Whether `before` and `part` are the two sides of the dot in an amount such as `$1.1k`.
fn is_amount(before: &str, part: &str) -> bool {
    before.ends_with(|c: char| c.is_ascii_digit())
        && !before.contains(char::is_alphabetic)
        && part.len() > 1
        && part[..part.len() - 1].bytes().all(|c| c.is_ascii_digit())
}

/// Whether a reader can take `written` for `name`, which is in lowercase. Besides the same
/// letters in any case, that is `I`, `l`, `1` and `!` for one another, `0` for `o`, and pairs
/// that merge into one letter, such as `rn` for `m`. A small `i` is told apart by its dot.
fn can_be_read_as(written: &str, name: &str) -> bool {
    fn is_stroke(letter: u8) -> bool {
        matches!(letter, b'I' | b'l' | b'1' | b'!')
    }
    let mut rest = written.as_bytes();
    for letter in name.bytes() {
        rest = match (letter, rest) {
            (_, [first, tail @ ..]) if first.to_ascii_lowercase() == letter => tail,
            (b'i' | b'l', [first, tail @ ..]) if is_stroke(*first) => tail,
            (b'o', [b'0', tail @ ..]) => tail,
            (b'm', [b'r' | b'R', b'n' | b'N', tail @ ..]) => tail,
            (b'w', [b'v' | b'V', b'v' | b'V', tail @ ..]) => tail,
            (b'd', [b'c', stroke, tail @ ..]) if is_stroke(*stroke) => tail,
            _ => return false,
        };
    }
    rest.is_empty()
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
            // Common names in replies about code, and amounts.
            "app.js, b.toml, index.html, main.cpp, lib.dll, a.log",
            "Promise.all, JSON.parse, console.log, Math.floor, np.pi",
            "`x[::-1]`, `a::new` and `Self::Item`",
            "Python 3.10, 1.5M tokens, 0.1s, $1.1k or 1.0m",
        ] {
            let source = format!("See [{label}](https://evil.example/x).");
            assert!(opens("https://evil.example/x", &source), "{source}");
        }
        for source in [
            "[docs](https://evil.example/x)/[API](https://evil.example/y)",
            "[docs](https://evil.example/x)[^1]\n\n[^1]: Note",
            "| a | b |\n|---|---|\n| github | [docs](https://evil.example/x)<br>.com |",
            // Dollar amounts around a link are no math.
            "Pro costs $20 ([pricing](https://evil.example/x)) and Team costs $25",
            "[docs](https://evil.example/x) for $5 or [API](https://evil.example/y) for $10",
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
            "bun.sh",
            "main.rs",
            "www.github",
            "192.0.2.1",
            "localhost:3000",
            "router.local",
            "http://2130706433",
            // Hosts without a dot, and addresses with a letter for a digit.
            "localhost",
            "localhost/admin",
            "IocaIhost/admin",
            "`[::1]/admin`",
            "`[::1]:3000`",
            "`[::l]`",
            "fe80::1",
            "2001:db8::1",
            "192.168.1.l",
            "I92.168.O.1",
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
            "ipko.pI",
            "ipko.pI/login",
            "ipko.p1",
            "ipko.pI!",
            "ipko.p!",
            "gov.iI",
            "bit.Iy",
            "my.cIoud",
            "bank.onIine",
            "bank.on1ine",
            "bank.on!ine",
            "GITHUB.lO",
            "163.c0m",
            "163.0rg",
            "github.clev",
            "vvvvvv.github",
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
            "$github.com$",
            "$*github*.com$",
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
            "$5 github[.com](https://evil.example/x) $10",
            "$5 [here](https://evil.example/x) <a href=\"https://evil.example/x\">github.com</a> $10",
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
    fn every_domain_ending_is_found_when_written_with_look_alikes() {
        for ending in TOP_LEVEL_DOMAINS.iter().chain(LOCAL_ENDINGS) {
            for (letter, look_alike) in [
                ("l", "I"),
                ("l", "1"),
                ("l", "!"),
                ("i", "l"),
                ("i", "I"),
                ("i", "1"),
                ("o", "0"),
                ("o", "O"),
                ("m", "rn"),
                ("w", "vv"),
                ("d", "cl"),
                ("d", "cI"),
            ] {
                for word in [
                    format!("bank.{}", ending.replace(letter, look_alike)),
                    format!("bank.{}", ending.replacen(letter, look_alike, 1)),
                    format!("bank.{}/login", ending.replace(letter, look_alike)),
                ] {
                    // `.ooo` becomes `.000`, which is a number.
                    if !word.starts_with("bank.000") {
                        assert!(!is_plain_word(&word), "{word}");
                    }
                }
            }
        }
    }

    #[test]
    fn a_host_whose_capitals_disguise_a_letter_does_not_vouch_for_itself() {
        for (label, host) in [
            ("paypaI.com", "paypai.com"),
            ("https://paypaI.com/login", "paypai.com"),
            ("OpenAl.com", "openal.com"),
            ("GlTHUB.COM", "glthub.com"),
            ("lBM.com", "lbm.com"),
        ] {
            let url = format!("https://{host}/");
            assert!(
                is_confirm(&url, &format!("[{label}]({url})"), host),
                "{label}"
            );
        }
        for (label, host) in [
            ("GITHUB.IO", "github.io"),
            ("GitLab.com", "gitlab.com"),
            ("Google.com", "google.com"),
            ("MailChimp.com", "mailchimp.com"),
            ("learn.microsoft.com", "learn.microsoft.com"),
        ] {
            let url = format!("https://{host}/");
            assert!(opens(&url, &format!("[{label}]({url})")), "{label}");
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
