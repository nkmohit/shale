//! Markdown views for untrusted text, with guarded links.
//!
//! Model output, tool results and fetched pages can all steer what a message links to, and
//! gpui-kit hands a clicked destination to the OS shell unchecked. There a `file:` link starts
//! a program and an `smb:` or UNC link sends credentials to its host. Views of untrusted
//! Markdown must therefore come from [`model_markdown`], which opens web and mail links only.
//! It asks first and shows the real address, unless [`question_for`] can prove that the link is
//! plain and the user approved its origin before. `clippy.toml` rejects direct `TextView`
//! constructors so that a new call site cannot skip this.

use std::collections::HashSet;
use std::ops::Range;

use gpui_kit::component::text::TextView;
use gpui_kit::{
    App, ClickEvent, ElementId, Global, MouseButton, PromptButton, PromptLevel, SharedString,
    Window,
};
use markdown::ParseOptions;
use markdown::mdast::{Node, Text};
use url::{Origin, Url};

use crate::theme::text_tooltip;

/// Longest destination shown in a tooltip or dialog, in characters.
const MAX_SHOWN_URL_CHARS: usize = 300;

/// Longest message whose links are checked, in bytes. The check parses the message on the UI
/// thread, so links in longer ones ask instead.
const MAX_CHECKED_SOURCE_BYTES: usize = 256 * 1024;

/// Most characters that may be markup in a message whose links are checked. The time that the
/// `markdown` crate needs grows with the square of the number of links and similar elements.
const MAX_CHECKED_MARKERS: usize = 4_000;

/// Most bytes that the parser may have to read again because of markup, see [`rereading_work`].
const MAX_CHECKED_REREADING: usize = 8 * 1024 * 1024;

/// Most quotes and lists within one another that one line of a checked message may start.
const MAX_CHECKED_CONTAINERS: usize = 64;

/// Stands in extracted text for content that is drawn, but whose look is unknown here, such as
/// an image. It is no plain text, so a link that touches it asks.
const UNREADABLE: char = '\u{fffc}';

/// Punctuation that plain link text may hold. No other symbol is accepted, because many look
/// like a dot or a slash, are invisible, change the reading direction or are markup.
const PLAIN_PUNCTUATION: &str = "'\"():;,.!?-_+#&=/%‘’“”–—…";

/// Punctuation that a sentence puts before and after a word.
const OPENING_PUNCTUATION: [char; 5] = ['(', '"', '\'', '“', '‘'];
const CLOSING_PUNCTUATION: [char; 12] =
    [')', '"', '\'', '”', '’', '.', ',', ';', ':', '!', '?', '…'];

/// The dot that separates the parts of a host name, and marks that are easy to misread as one.
const DOTS: [char; 4] = ['.', ',', ';', '…'];

/// Invisible characters that belong to some emoji: the emoji style selector and the joiner.
const EMOJI_JOINERS: [char; 2] = ['\u{fe0f}', '\u{200d}'];

/// Origins (scheme, host and port) of plain web links that the user agreed to open. Kept in
/// memory only, so that the question comes back after a restart.
#[derive(Default)]
struct ApprovedOrigins(HashSet<Origin>);

impl Global for ApprovedOrigins {}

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
        /// Set if agreeing once is enough for plain links to this origin.
        remember_as: Option<Origin>,
    },
    /// Never open it.
    Block,
}

/// Whether a click on a web or mail link asks before the link opens.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Question {
    Never,
    /// Agreeing approves the origin of the link.
    UntilApproved,
    Always,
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
    let nothing_approved = HashSet::new();
    let approved = cx
        .try_global::<ApprovedOrigins>()
        .map_or(&nothing_approved, |approved| &approved.0);
    match decide(raw_url, source, approved) {
        LinkDecision::Open(url) => cx.open_url(&url),
        LinkDecision::Confirm {
            target,
            url,
            remember_as,
        } => {
            let note = remember_as.as_ref().map_or_else(String::new, |origin| {
                format!(
                    "\n\nIf you open it, Shale will ask less about links to {} until you quit. It \
                     still asks when the text of a link is not plain or may show another address.",
                    printable(&origin.ascii_serialization())
                )
            });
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
                        if let Some(origin) = remember_as {
                            cx.default_global::<ApprovedOrigins>().0.insert(origin);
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
fn decide(raw_url: &str, source: &str, approved: &HashSet<Origin>) -> LinkDecision {
    // Everything that is not on this list is refused, including relative and UNC paths, which
    // do not parse as absolute URLs.
    let Ok(url) = Url::parse(raw_url) else {
        return LinkDecision::Block;
    };
    let target = match (url.scheme(), url.host_str()) {
        ("http" | "https", Some(host)) => host.to_owned(),
        ("mailto", _) => printable(url.path()),
        _ => return LinkDecision::Block,
    };
    let question = question_for(&url, raw_url, source, approved);
    if question == Question::Never {
        return LinkDecision::Open(url.into());
    }
    LinkDecision::Confirm {
        target,
        remember_as: (question == Question::UntilApproved).then(|| url.origin()),
        url: url.into(),
    }
}

/// The rule for opening a link without a question. Asking is the normal case, and nothing here
/// looks for suspicious texts: a text that nobody thought of ends in a question. A click opens
/// the link at once only if all of this is proven:
///
/// 1. It is a web link without user info: `https://github.com@evil.example/` reads like
///    github.com. Mail links always ask.
/// 2. The message was parsed within the limits of [`is_quick_to_check`].
/// 3. Exactly one link of the parsed message leads to this address, so it is the clicked one.
/// 4. Its text is simple: only text, without markup, a link inside or around it, brackets,
///    pictures or formulas ([`only_link_text`]).
/// 5. That text, with what touches it, shows no address or name of a site other than the real
///    one ([`shows_no_other_address`]).
/// 6. The user approved this origin (scheme, host and port) before.
///
/// If only the approval is missing, agreeing gives it. In all other cases agreeing opens the
/// link once and approves nothing.
fn question_for(url: &Url, raw_url: &str, source: &str, approved: &HashSet<Origin>) -> Question {
    let is_plain_web_address = matches!(url.scheme(), "http" | "https")
        && url.username().is_empty()
        && url.password().is_none();
    let is_proven = is_plain_web_address
        && only_link_text(source, raw_url).is_some_and(|text| shows_no_other_address(&text, url));
    match (is_proven, approved.contains(&url.origin())) {
        (true, true) => Question::Never,
        (true, false) => Question::UntilApproved,
        (false, _) => Question::Always,
    }
}

/// The text of the link to `raw_url` in `source`, with what touches it on both sides up to the
/// next space: a reader cannot see where one of two touching links ends.
///
/// Returns `None` unless there is exactly one such link and its text is simple. Also returns
/// `None` if another one may be missing from the syntax tree, and for a `source` that would take
/// too long to check.
fn only_link_text(source: &str, raw_url: &str) -> Option<String> {
    if !is_quick_to_check(source) {
        return None;
    }
    // The same constructs that gpui-kit parses with, so that both see the same links.
    let mut options = ParseOptions::gfm();
    options.constructs.math_text = true;
    options.constructs.math_flow = true;
    let mut root = markdown::to_mdast(source, &options).ok()?;
    options.constructs.math_text = false;
    options.constructs.math_flow = false;
    replace_inline_math(&mut root, source, &options);

    let mut identifiers = HashSet::new();
    collect_definitions(&root, raw_url, &mut identifiers);
    let is_match = |node: &Node| match node {
        Node::Link(link) => link.url == raw_url,
        Node::LinkReference(link) => identifiers.contains(link.identifier.as_str()),
        _ => false,
    };
    let mut found = None;
    find_only_link(&root, &is_match, &mut found)?;
    found
}

/// Whether the check of `source` cannot hold up the window. This reads `source` a fixed number
/// of times and does not parse it.
fn is_quick_to_check(source: &str) -> bool {
    // What starts or ends links, emphasis, code, math, HTML, table cells, lines and bare URLs.
    const MARKERS: &[u8] = b"[]*_~`<>$!&\\|:@\r\n";
    let bytes = source.as_bytes();
    if bytes.len() > MAX_CHECKED_SOURCE_BYTES {
        return false;
    }
    let markers = bytes.iter().filter(|byte| MARKERS.contains(byte)).count();
    let bare_hosts = bytes
        .windows(4)
        .filter(|window| window.eq_ignore_ascii_case(b"www."))
        .count();
    markers + bare_hosts <= MAX_CHECKED_MARKERS
        && rereading_work(source) <= MAX_CHECKED_REREADING
        && source
            .split(['\n', '\r'])
            .all(|line| containers_started_by(line) <= MAX_CHECKED_CONTAINERS)
}

/// The most bytes that the parser may read more than once. At each `]` it copies everything since
/// the matching `[`, and at each `<`, `$` and backtick it may look for the end of the tag, formula
/// or code in vain. None of them reaches beyond an empty line, so each counts with the length of
/// its paragraph. This is a limit from above, and most texts need far less.
fn rereading_work(source: &str) -> usize {
    let (mut work, mut length, mut markers) = (0_usize, 0, 0);
    for line in source.split('\n') {
        // Only spaces and tabs make an empty line. A single `\r` ends a line for the parser but not
        // here, which can only make the result larger.
        if line
            .trim_end_matches('\r')
            .trim_matches([' ', '\t'])
            .is_empty()
        {
            work = work.saturating_add(length * markers);
            (length, markers) = (0, 0);
        } else {
            length += line.len() + 1;
            markers += line.matches([']', '<', '$', '`']).count();
        }
    }
    work.saturating_add(length * markers)
}

/// The most quotes and list items that the markers at the start of `line` can open.
fn containers_started_by(line: &str) -> usize {
    let end = line
        .find(|c: char| !c.is_ascii_digit() && !" \t>-+*.)".contains(c))
        .unwrap_or(line.len());
    let markers = &line[..end];
    markers.matches('>').count() + markers.split_ascii_whitespace().count()
}

/// Replaces inline math by what gpui-kit draws for it. "$5 and $10" parses as math, so gpui-kit
/// parses the piece again as prose, and keeps the source text if that finds nothing but text.
fn replace_inline_math(node: &mut Node, source: &str, prose: &ParseOptions) {
    let Some(children) = node.children_mut() else {
        return;
    };
    // Builds a new list, because inserting into a long one moves everything behind it each time.
    for mut child in std::mem::take(children) {
        let literal = match &child {
            Node::InlineMath(math) => math
                .position
                .as_ref()
                .and_then(|position| source.get(position.start.offset..position.end.offset)),
            _ => None,
        };
        if let Some(literal) = literal {
            children.extend(parse_as_prose(literal, prose));
        } else {
            replace_inline_math(&mut child, source, prose);
            children.push(child);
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
fn collect_definitions<'a>(node: &'a Node, raw_url: &str, identifiers: &mut HashSet<&'a str>) {
    if let Node::Definition(definition) = node
        && definition.url == raw_url
    {
        identifiers.insert(&definition.identifier);
    }
    for child in node.children().into_iter().flatten() {
        collect_definitions(child, raw_url, identifiers);
    }
}

/// Puts the text of the only matching link into `found`. Returns `None` if there is a second one,
/// if its text is not simple, or if a link may be missing from the syntax tree: raw HTML links,
/// and links between double dollar signs, which the parser takes for math.
fn find_only_link(
    node: &Node,
    is_match: &dyn Fn(&Node) -> bool,
    found: &mut Option<String>,
) -> Option<()> {
    match node {
        Node::Paragraph(_) | Node::Heading(_) | Node::TableCell(_) => {
            let mut line = InlineText::default();
            line.append(node, false, is_match)?;
            if let Some(link) = &line.link {
                if found.is_some() {
                    return None;
                }
                *found = Some(line.text_around(link).to_owned());
            }
            return Some(());
        }
        Node::Html(html) if holds_html_link(&html.value) => return None,
        Node::Math(math) if may_hold_link(&math.value) => return None,
        _ => {}
    }
    for child in node.children().into_iter().flatten() {
        find_only_link(child, is_match, found)?;
    }
    Some(())
}

fn holds_html_link(html: &str) -> bool {
    html.to_ascii_lowercase().contains("<a")
}

fn may_hold_link(math: &str) -> bool {
    math.contains(['[', ']', '<', '@'])
        || math.contains("://")
        || math.to_ascii_lowercase().contains("www.")
}

/// The text that one block draws, and where the matching link is in it.
#[derive(Default)]
struct InlineText {
    text: String,
    link: Option<Range<usize>>,
}

impl InlineText {
    /// Appends what `node` draws. Returns `None` for the same reasons as [`find_only_link`].
    fn append(
        &mut self,
        node: &Node,
        is_in_link: bool,
        is_match: &dyn Fn(&Node) -> bool,
    ) -> Option<()> {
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
                let is_in_link =
                    is_in_link || matches!(node, Node::Link(_) | Node::LinkReference(_));
                for child in node.children().into_iter().flatten() {
                    self.append(child, is_in_link, is_match)?;
                }
            }
            // Images and their HTML form can show any text.
            _ => self.text.push(UNREADABLE),
        }
        if is_match(node) {
            let is_simple = !is_in_link
                && node
                    .children()
                    .into_iter()
                    .flatten()
                    .all(|child| matches!(child, Node::Text(_)))
                && !self.text[start..].trim().is_empty();
            if !is_simple || self.link.is_some() {
                return None;
            }
            self.link = Some(start..self.text.len());
        }
        Some(())
    }

    /// The text of `link` and what touches it on both sides.
    fn text_around(&self, link: &Range<usize>) -> &str {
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

/// Whether every word of `text`, the text of a link to `url`, is a plain word or names exactly the
/// host that opens.
fn shows_no_other_address(text: &str, url: &Url) -> bool {
    // Mixed reading directions can draw words in another order than they are checked in.
    let is_mixed_direction = text
        .chars()
        .any(|c| script_of(c) == Some(Script::RightToLeft))
        && text.contains(|c: char| c.is_ascii_alphanumeric());
    !is_mixed_direction
        && !text.contains(['[', ']'])
        && text
            .split(is_word_separator)
            .filter(|word| !word.is_empty())
            .all(|word| is_plain_word(word) || names_host(word, url))
}

/// Whether `word` names exactly the host of `url`, without letters that disguise it.
fn names_host(word: &str, url: &Url) -> bool {
    host_written_in(word).is_some_and(|(host, port)| {
        url.host_str()
            .is_some_and(|real_host| host.eq_ignore_ascii_case(real_host))
            && !host.split('.').any(hides_i_or_l)
            && (port.is_empty() || port.parse().ok() == url.port_or_known_default())
    })
}

/// Emoji and arrows, and quotation marks and brackets of other languages. They are drawn as what
/// they are, which cannot be said of every symbol. The ranges leave out digits in circles, bars
/// and crosses, which can pose as a digit or a letter.
fn is_symbol(c: char) -> bool {
    matches!(
        c,
        '«' | '»' | '¿' | '„' | '《' | '》' | '「' | '」' | '『' | '』' | '【' | '】' | '（' | '）'
            | '\u{2190}'..='\u{21ff}'
            | '\u{231a}'..='\u{231b}'
            | '\u{23e9}'..='\u{23f3}'
            | '\u{2600}'..='\u{2625}'
            | '\u{2629}'..='\u{2718}'
            | '\u{2721}'..='\u{2757}'
            | '\u{2763}'..='\u{2767}'
            | '\u{2794}'..='\u{27bf}'
            | '\u{2934}'..='\u{2935}'
            | '\u{2b05}'..='\u{2b07}'
            | '\u{2b1b}'..='\u{2b1c}'
            | '\u{2b50}'
            | '\u{2b55}'
            | '\u{1f300}'..='\u{1f518}'
            | '\u{1f525}'..='\u{1f64f}'
            | '\u{1f680}'..='\u{1f6ff}'
            | '\u{1f7e0}'..='\u{1f7eb}'
            | '\u{1f900}'..='\u{1f9ff}'
            | '\u{1fa70}'..='\u{1faff}'
    )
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
    Devanagari,
    Thai,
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
        '\u{901}'..='\u{902}' | '\u{904}'..='\u{94d}' => Script::Devanagari,
        '\u{e01}'..='\u{e3a}' | '\u{e40}'..='\u{e4e}' => Script::Thai,
        _ => return None,
    })
}

/// Whether `word` holds only letters, digits and ordinary punctuation, with symbols at most around
/// it, and cannot be read as a host, a URL or a mail address.
///
/// Every dot or colon inside a word counts as part of an address, except in a number. That asks
/// for `Node.js` too, but a list of domain endings, and of all ways to disguise one, never ends.
fn is_plain_word(word: &str) -> bool {
    let mut previous = ' ';
    for c in word.chars() {
        // Anywhere but in an emoji, these are hidden characters.
        if EMOJI_JOINERS.contains(&c) && !is_symbol(previous) && !EMOJI_JOINERS.contains(&previous)
        {
            return false;
        }
        previous = c;
    }
    // A dot before a closing symbol stays, because there the symbol can pose as a letter.
    let inner = word
        .trim_end_matches(CLOSING_PUNCTUATION)
        .trim_end_matches(|c| is_symbol(c) || EMOJI_JOINERS.contains(&c))
        .trim_start_matches(|c| {
            is_symbol(c) || EMOJI_JOINERS.contains(&c) || OPENING_PUNCTUATION.contains(&c)
        });

    let mut script = None;
    let mut script_changes = 0;
    for c in inner.chars() {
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
    // `GitHub-репозиторий` is fine, but a foreign letter between Latin ones poses as one of them.
    script_changes <= 1
        && !inner.contains(':')
        && !inner.contains("//")
        && (!inner.contains(DOTS) || is_number(inner))
        && !holds_localhost(word)
}

/// Whether `word` is a number or a version, such as `1,000`, `3.10` or `v1.2.3`. Four parts could
/// be an IP address.
fn is_number(word: &str) -> bool {
    let mut parts = word.strip_prefix('v').unwrap_or(word).split(DOTS);
    parts.clone().count() <= 3
        && parts.all(|part| !part.is_empty() && part.chars().all(|c| c.is_ascii_digit()))
}

/// `localhost` is the one well-known host name without a dot. Also finds it with letters that look
/// alike, or with a symbol in place of the first or last one.
fn holds_localhost(word: &str) -> bool {
    let word: String = word
        .chars()
        .map(|c| match c.to_ascii_lowercase() {
            'i' | '1' | '!' => 'l',
            '0' => 'o',
            other => other,
        })
        .collect();
    word.contains("ocalhost") || word.contains("localhos")
}

/// The host and the port, which may be empty, in a word that is a plain web address, with or
/// without scheme and path. Anything unusual, such as user info or a character outside ASCII,
/// gives `None`.
fn host_written_in(word: &str) -> Option<(&str, &str)> {
    let address = word
        .trim_start_matches(OPENING_PUNCTUATION)
        .trim_end_matches(CLOSING_PUNCTUATION);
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
    (is_host && port.chars().all(|c| c.is_ascii_digit())).then_some((host, port))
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

    fn approve(url: &str) -> HashSet<Origin> {
        Url::parse(url)
            .map(|url| url.origin())
            .into_iter()
            .collect()
    }

    /// The decision for a user who approved the origin of `raw_url` before.
    fn decide_approved(raw_url: &str, source: &str) -> LinkDecision {
        decide(raw_url, source, &approve(raw_url))
    }

    /// Whether the link asks although its origin is approved, and agreeing approves nothing.
    fn always_asks(raw_url: &str, source: &str, expected_target: &str) -> bool {
        [approve(raw_url), HashSet::new()].iter().all(|approved| {
            matches!(
                decide(raw_url, source, approved),
                LinkDecision::Confirm { target, remember_as: None, .. } if target == expected_target
            )
        })
    }

    /// Whether the link asks once, and opens at once after its origin was approved.
    fn asks_once(raw_url: &str, source: &str) -> bool {
        matches!(
            decide(raw_url, source, &HashSet::new()),
            LinkDecision::Confirm {
                remember_as: Some(_),
                ..
            }
        ) && matches!(decide_approved(raw_url, source), LinkDecision::Open(_))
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
            assert_eq!(decide_approved(url, &source), LinkDecision::Block, "{url}");
            assert!(describe_destination(url).starts_with("Blocked: "), "{url}");
        }
    }

    #[test]
    fn web_links_open_in_normalized_form() {
        assert_eq!(
            decide_approved("HTTPS://Docs.rs\\serde", "[docs](HTTPS://Docs.rs\\serde)"),
            LinkDecision::Open("https://docs.rs/serde".into())
        );
        for (url, source) in [
            ("https://github.com/a", "[GitHub](https://github.com/a)"),
            ("https://github.com/a", "<https://github.com/a>"),
            ("https://github.com/a", "See https://github.com/a."),
            ("http://www.example.com", "See www.example.com."),
        ] {
            assert!(asks_once(url, source), "{source}");
        }
    }

    #[test]
    fn plain_words_and_the_real_host_ask_once() {
        for label in [
            "docs",
            "Rust 1.80, v1.2.3 and 1,000 more: (50% faster!)",
            "Python 3.10! Read this...",
            "“What’s new” – don't miss it",
            "TCP/IP & C++ or C#",
            "snake_case and kebab-case",
            "Überblick für Anfänger",
            "GitHub-репозиторий",
            "Οδηγός",
            "GitHubのドキュメント",
            "사용 설명서",
            "اقرأ المزيد",
            "दस्तावेज़",
            "เอกสาร",
            "evil.example",
            "EVIL.example:443/login",
            "evil.example/another/page?q=1#top",
            "the page (evil.example).",
            // Emoji, also with invisible parts, arrows, and punctuation of other languages.
            "\u{1f4da} docs",
            "docs\u{1f517}",
            "❤️ docs ⚙️",
            "🗂️docs",
            "👩\u{200d}💻 (docs ✅).",
            "⚡ docs ❌",
            "Learn more →",
            "→",
            "«docs».",
            "《ドキュメント》",
            "（docs）",
            "¿docs?",
        ] {
            let source = format!("See [{label}](https://evil.example/x).");
            assert!(asks_once("https://evil.example/x", &source), "{source}");
        }
        for source in [
            "[docs](https://evil.example/x)/[API](https://evil.example/y)",
            "**[docs](https://evil.example/x)**: *[API](https://evil.example/y)*",
            "- [ ] [docs][x]\n\n[x]: https://evil.example/x",
            "[docs](https://evil.example/x) and [github.com](https://github.com/)",
            "[docs](https://evil.example/x)[^1]\n\n[^1]: Note",
            "| a | b |\n|---|---|\n| github | [docs](https://evil.example/x)<br>.com |",
            // Dollar amounts around a link are no math.
            "Pro costs $20 ([pricing](https://evil.example/x)) and Team costs $25",
            "[docs](https://evil.example/x) for $5 or [API](https://evil.example/y) for $10",
            // Images elsewhere in the paragraph do not matter.
            "![logo](https://evil.example/i.png) [docs](https://evil.example/x)",
        ] {
            assert!(asks_once("https://evil.example/x", source), "{source}");
        }
    }

    #[test]
    fn link_text_that_is_not_plain_always_asks() {
        let url = "https://evil.example/x";
        for label in [
            // Links within the link, also as math or as a bare address.
            "Sign in at github.com $ [x](https://evil.example/x)$",
            "Sign in to github.com at https://evil.example/x",
            "docs $ [x](https://evil.example/x)$",
            "docs $ [x](https://other.example/)$",
            "docs https://evil.example/x",
            "docs [x](https://evil.example/x)",
            "docs me@evil.example",
            // The parser makes a link of its own from this one, too.
            "https://evil.example/x",
            // Markup, brackets and formulas, whatever they show.
            "**Read** the docs",
            "*docs*",
            "~~docs~~",
            "`docs`",
            "docs  \nhere",
            "docs [here]",
            "docs \\[here\\]",
            "docs &#91;here]",
            "evil.example/a[1]",
            "Vec\\<T>",
            "docs $x$",
            "docs for \\$5",
            // Names with a dot, also where it is no host.
            "Node.js",
            "package.json",
            "e.g. this",
            ".NET",
            "1.5M tokens",
            "1.2.3.4",
            "std::fs",
            "app:42",
            // Another port of the same host.
            "evil.example:8443",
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
            "bank.1!nk",
            "bank.1!ve/login",
            "163.1!nk",
            "163.0n!ine",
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
            // Symbols that can pose as a dot or a letter, and hidden characters.
            "«github.com»",
            "\u{1f4da} github.com",
            "github\u{1f534}com",
            "github→com",
            "bank.i\u{2b55}",
            "github.\u{1f534}rg",
            "github.\u{2705}",
            "localhos\u{271d}",
            "\u{2758}ocalhost",
            "docs\u{200d}",
            "\u{fe0f}docs",
            "192.168.1.\u{2776}",
            "🇬🇧 docs",
            "",
            " ",
        ] {
            let source = format!("[{label}]({url})");
            assert!(always_asks(url, &source, "evil.example"), "{source}");
        }
    }

    /// Nests a text in random markup in all possible ways to find a combination that nobody
    /// thought of. The seed is fixed, so every run tests the same texts.
    #[test]
    fn no_random_nesting_of_markup_opens_a_link() {
        const URL: &str = "https://evil.example/x";
        let mut state = 0x5eed_u64;
        let mut pick = |count: usize| {
            // The constants of Knuth's MMIX generator. Its high bits are the random ones.
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            usize::try_from(state >> 33).unwrap() % count
        };
        let wrappers = [
            ("**", "**"),
            ("*", "*"),
            ("~~", "~~"),
            ("`", "`"),
            ("$", "$"),
            ("$ ", "$"),
            ("$$", "$$"),
            ("[", "]"),
            ("\\[", "\\]"),
            ("[", "](https://evil.example/x)"),
            ("[", "](https://other.example/)"),
            ("[", "][u]"),
            ("![", "](https://evil.example/x)"),
            ("<b>", "</b>"),
            ("<a href=\"https://evil.example/x\">", "</a>"),
            ("https://evil.example/x ", ""),
            ("", " https://evil.example/x"),
            ("<https://evil.example/x> ", ""),
        ];
        for round in 0..4_000 {
            // Even the harmless word must ask here, because there is always markup around it.
            let word = ["docs", "Sign in at github.com", "github.com"][pick(3)];
            let mut text = word.to_owned();
            for _ in 0..=pick(5) {
                let (before, after) = wrappers[pick(wrappers.len())];
                text = match pick(4) {
                    0 => format!("{word} {before}{text}{after}"),
                    1 => format!("{before}{text}{after} {word}"),
                    _ => format!("{before}{text}{after}"),
                };
            }
            let end = ["](https://evil.example/x)", "][u]"][pick(2)];
            let source = format!("[{text}{end}\n\n[u]: {URL}");
            assert!(
                always_asks(URL, &source, "evil.example"),
                "round {round}: {source}"
            );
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
            // Two links to one address cannot be told apart, so none is known to be the clicked one.
            "[docs](https://evil.example/x) [here](https://evil.example/x)",
            "[docs](https://evil.example/x)\n\n- [here][x]\n\n[x]: https://evil.example/x",
            "$$\n[github.com](https://evil.example/x)\n$$\n\n[docs](https://evil.example/x)",
            "no such link",
        ] {
            assert!(always_asks(url, source, "evil.example"), "{source}");
        }
        // Each of the touching links asks, not only the first.
        let source =
            "[https:](https://a.example/)[//github](https://b.example/)[.com](https://c.example/)";
        for host in ["a.example", "b.example", "c.example"] {
            assert!(always_asks(&format!("https://{host}/"), source, host));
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
                always_asks(&url, &format!("[{label}]({url})"), host),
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
            assert!(asks_once(&url, &format!("[{label}]({url})")), "{label}");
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
            assert!(always_asks(&url, &format!("[github.com]({url})"), host));
        }
        let look_alike = "https://g\u{456}thub.com/";
        let source = format!("[g\u{456}thub.com]({look_alike})");
        assert!(always_asks(look_alike, &source, "xn--gthub-n2e.com"));
    }

    #[test]
    fn an_approval_covers_only_its_origin() {
        let approved = approve("https://evil.example/x");
        for (url, opens) in [
            ("https://evil.example/other", true),
            ("https://evil.example:443/", true),
            ("http://evil.example/x", false),
            ("https://evil.example:8443/x", false),
            ("https://www.evil.example/x", false),
        ] {
            let decision = decide(url, &format!("[docs]({url})"), &approved);
            assert_eq!(matches!(decision, LinkDecision::Open(_)), opens, "{url}");
        }
    }

    /// The longest texts of their kind that are checked at all. The time for the check itself
    /// once grew with the square of their length.
    #[test]
    fn the_longest_checked_messages_do_not_hold_up_the_window() {
        let url = "https://evil.example/x";
        let end = "\n\n[u]: https://evil.example/x";
        let fill = |piece: &str| {
            let markers = piece.matches(['[', ']', ':', '*', '$', '\n', '@']).count();
            let by_markers = (MAX_CHECKED_MARKERS - 20)
                .checked_div(markers)
                .unwrap_or(usize::MAX);
            let count = by_markers.min(100 * 1024 / piece.len());
            // The work grows with the square of the count. The 40 stand for the text around it.
            let rereading = piece.len() * piece.matches([']', '$']).count();
            let count = (1..=count)
                .take_while(|count| (count + 40).pow(2) * rereading <= MAX_CHECKED_REREADING)
                .last()
                .unwrap_or(1);
            piece.repeat(count)
        };
        // Nested brackets, and tags, code and formulas that never end, up to the limit.
        let rereading = |marker: &str, letter: &str| {
            let count = 60;
            let rereading = marker.matches(['[', '<', '`']).count() * count;
            let length = MAX_CHECKED_REREADING / rereading - 1_000;
            format!(
                "[docs][u]\n\n{}{}{}{end}",
                marker.repeat(count),
                letter.repeat(length / letter.len()),
                if marker == "[" {
                    "]".repeat(count)
                } else {
                    String::new()
                },
            )
        };
        for (name, source) in [
            ("touching", format!("{}{end}", fill("[a.qz][u]"))),
            ("separate", format!("{}{end}", fill("[a.qz][u] "))),
            (
                "empty",
                format!("a{}{end}", fill("[](https://evil.example/x)")),
            ),
            ("mail", format!("[docs][u] {}{end}", fill("a@b.co "))),
            ("dots", format!("[{}][u]{end}", fill("a.-"))),
            ("colons", format!("[{}.{}][u]{end}", fill("a"), fill(":1"))),
            ("prices", format!("[docs][u] {}{end}", fill("$5 *a* $"))),
            ("lines", format!("[docs][u]\n{}{end}", fill("a\n"))),
            ("nested", rereading("[", "a")),
            ("nested Cyrillic", rereading("[", "ж")),
            ("tags", rereading("<!--", "a ")),
            ("code", rereading("a` ``b ", "a ")),
        ] {
            assert!(is_quick_to_check(&source), "{name}");
            let started = std::time::Instant::now();
            let decision = decide_approved(url, &source);
            let elapsed = started.elapsed();
            println!("{name}: {} bytes in {elapsed:?}", source.len());
            assert_ne!(decision, LinkDecision::Block, "{name}");
            // Far above the expected time, also for a slow machine and a debug build.
            assert!(elapsed.as_secs() < 10, "{name} took {elapsed:?}");
        }
    }

    #[test]
    fn the_text_of_a_link_includes_what_touches_it() {
        let text = |source: &str| only_link_text(source, "https://evil.example/x");
        let link = "[b c](https://evil.example/x)";
        assert_eq!(text(&format!("a x{link}d e")).as_deref(), Some("xb cd"));
        assert_eq!(text(&format!("a {link} d")).as_deref(), Some("b c"));
        assert_eq!(text(&format!("{link} {link}")), None);
    }

    #[test]
    fn links_in_a_message_that_is_too_long_to_check_ask() {
        let url = "https://evil.example/x";
        let link = format!("[docs]({url}) ");
        let source = format!("{link}{}", "a ".repeat(MAX_CHECKED_SOURCE_BYTES / 2));
        assert!(always_asks(url, &source, "evil.example"));
        assert!(asks_once(url, &source[..MAX_CHECKED_SOURCE_BYTES]));

        // 11,000 touching links in 100 KB would keep the parser busy for a long time.
        let mut sources: Vec<_> = [link.trim_end(), "[docs][u]", "*a* ", "www.a.b ", "a\n"]
            .iter()
            .map(|piece| format!("{link}{}", piece.repeat(MAX_CHECKED_MARKERS + 1)))
            .collect();
        // Few markers, but the parser copies the long text once per closing bracket.
        for letter in ["a", "ж"] {
            let text = letter.repeat(250_000 / letter.len());
            let (open, close) = ("[".repeat(1_900), "]".repeat(1_900));
            sources.push(format!("{link}\n\n{open}{text}{close}"));
        }
        // The same with line ends that look like an empty line, but are none.
        let lines = format!("{}\r\n", "a".repeat(1_000)).repeat(200);
        sources.push(format!(
            "{link}{}{lines}{}",
            "[".repeat(900),
            "]".repeat(900)
        ));
        // Lists within lists on one line.
        sources.push(format!("{link}\n\n{}a", "- ".repeat(1_000)));
        for source in sources {
            // Refused before anything is parsed. A time limit here would only measure how busy the
            // machine is.
            assert!(!is_quick_to_check(&source), "{}", &source[..60]);
            assert!(
                always_asks(url, &source, "evil.example"),
                "{}",
                &source[..60]
            );
        }
    }

    #[test]
    fn links_within_the_message_are_not_reported_as_blocked() {
        assert_eq!(describe_destination("#fn-1"), "Within this message: #fn-1");
    }

    #[test]
    fn user_info_and_unexpected_mail_need_confirmation() {
        let url = "https://github.com@evil.example/";
        assert!(always_asks(url, &format!("[docs]({url})"), "evil.example"));
        assert!(describe_destination(url).starts_with("evil.example ("));

        for (url, source) in [
            ("mailto:a@evil.example", "Write to a@evil.example."),
            (
                "mailto:a@evil.example",
                "[support@github.com](mailto:a@evil.example)",
            ),
            (
                "mailto:a@evil.example?attach=/etc/passwd",
                "[a@evil.example](mailto:a@evil.example?attach=/etc/passwd)",
            ),
        ] {
            assert!(always_asks(url, source, "a@evil.example"), "{source}");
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
