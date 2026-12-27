//! Markdown views for untrusted text, and the guard that every opened link passes.
//!
//! Model output, tool results and fetched pages can all steer what a message links to, and
//! gpui-kit hands a clicked destination to the OS shell unchecked. There a `file:` link starts
//! a program and an `smb:` or UNC link sends credentials to its host. Views of untrusted
//! Markdown must therefore come from [`model_markdown`], which opens web and mail links only.
//! It asks first and shows the real address, unless the user chose not to be asked again for
//! exactly this site. `clippy.toml` rejects direct `TextView` constructors so that a new call
//! site cannot skip this. Links outside Markdown, such as the addresses under Sources, go through
//! [`follow_link`]. A test below fails if any other file opens an address.
//!
//! Nothing here looks at the text of a link. It can imitate any address in more ways than a
//! check can know, so only the destination and the answers of the user count.

use std::collections::HashSet;
use std::rc::Rc;

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::dialog::DialogFooter;
use gpui_kit::component::label::Label;
use gpui_kit::component::text::TextView;
use gpui_kit::component::{ActiveTheme as _, TITLE_BAR_HEIGHT, WindowExt as _, v_flex};
use gpui_kit::{
    App, ClickEvent, ElementId, Global, InteractiveElement as _, MouseButton, ParentElement as _,
    PromptButton, PromptLevel, SharedString, Styled as _, TestSupportExt as _, Window, px,
};
use url::{Origin, Position, Url, form_urlencoded};

use crate::theme::text_tooltip;

/// Longest destination shown in a tooltip, a title or the refusal, in characters.
const MAX_SHORT_URL_CHARS: usize = 300;

/// Longest host name or mail address in the title of the question, in characters. A longer one would
/// push the address out of view in a small window with large text.
const MAX_TITLE_TARGET_CHARS: usize = 40;

/// Longest address that the question shows in full, in characters. Laying out text takes time on
/// the UI thread, and common servers and browsers reject longer addresses anyway.
const MAX_ASKED_URL_CHARS: usize = 8_192;

/// Origins (scheme, host and port) whose links open without a question, because the user chose
/// so. Kept in memory only, so that the question comes back after a restart.
#[derive(Default)]
struct ApprovedOrigins(HashSet<Origin>);

impl Global for ApprovedOrigins {}

/// What to do with a clicked link.
#[derive(Debug, Clone, PartialEq, Eq)]
enum LinkDecision {
    /// Open this address at once.
    Open(Url),
    /// Show the address and open it only if the user agrees.
    Ask(LinkQuestion),
    /// Never open it.
    Block,
}

/// The question before a link opens.
#[derive(Debug, Clone, PartialEq, Eq)]
struct LinkQuestion {
    url: Url,
    /// Host or mail addresses that the link really leads to.
    target: String,
    /// Set if a mail link names more than one recipient.
    has_several_recipients: bool,
    /// Set if the user may choose not to be asked again for this origin.
    can_approve: Option<Origin>,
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
    TextView::markdown(id, content)
        .on_link_click(|url, event, window, cx| follow_link(url, event, window, cx))
        .link_tooltip(|url, window, cx| text_tooltip(describe_destination(url))(window, cx))
}

/// Returns the stream-fade motion policy matching `gpui_kit::component::text::TextView::stream_fade`.
#[must_use]
pub(crate) fn stream_fade_motion(enable: bool) -> gpui_kit::base::text::TextViewMotion {
    use std::time::Duration;
    if !enable {
        return gpui_kit::base::text::TextViewMotion::default();
    }
    gpui_kit::base::text::TextViewMotion::default()
        .with_stream_fade(Duration::from_millis(280))
        .with_stream_fade_stagger(Duration::from_millis(10))
        .with_stream_fade_easing(gpui_kit::base::Easing::EaseOut)
}

/// Creates a base [`gpui_kit::base::TextView`] for untrusted Markdown with the link guard
/// and Shale's fast theme-aware code block highlighter attached.
pub(crate) fn model_markdown_base(
    id: impl Into<ElementId>,
    content: impl Into<SharedString>,
    cx: &App,
) -> gpui_kit::base::TextView {
    gpui_kit::base::TextView::markdown(id, content)
        .shared_code_block_highlighter(crate::views::thread::shared_code_block_highlighter(
            &cx.theme().highlight_theme,
        ))
        .on_link_click(|url, event, window, cx| follow_link(url, event, window, cx))
        .link_tooltip(|url, window, cx| text_tooltip(describe_destination(url))(window, cx))
}

/// Creates a base [`gpui_kit::base::TextView`] backed by an existing managed [`TextViewState`],
/// with the link guard and Shale's fast theme-aware code block highlighter attached.
pub(crate) fn model_markdown_base_state(
    state: &gpui_kit::Entity<gpui_kit::base::text::TextViewState>,
    cx: &App,
) -> gpui_kit::base::TextView {
    gpui_kit::base::TextView::new(state)
        .shared_code_block_highlighter(crate::views::thread::shared_code_block_highlighter(
            &cx.theme().highlight_theme,
        ))
        .on_link_click(|url, event, window, cx| follow_link(url, event, window, cx))
        .link_tooltip(|url, window, cx| text_tooltip(describe_destination(url))(window, cx))
}

/// Whether `event` is one that opens links: a primary or middle click, a tap, or a key press.
pub(crate) fn is_activation(event: &ClickEvent) -> bool {
    match event {
        ClickEvent::Mouse(click) => {
            matches!(click.up.button, MouseButton::Left | MouseButton::Middle)
        }
        ClickEvent::Keyboard(_) => true,
        ClickEvent::Touch(click) => !click.long_press,
    }
}

/// Opens a page of Shale's own choice without a question. The address must be fixed in the source.
pub(crate) fn open_fixed_page(url: &'static str, cx: &mut App) {
    cx.open_url(url);
}

/// Classification of a release page URL before handing it to the OS browser.
#[derive(Debug, Clone, PartialEq, Eq)]
enum ReleaseUrlDecision {
    /// Verified official Shale release page on `https://github.com/nkmohit/shale/releases/...`.
    OpenDirectly(Url),
    /// Another valid `https://` URL without credentials; confirm via [`follow_link`].
    ConfirmHttps(Url),
    /// Unsafe scheme, malformed URL, control characters, or embedded credentials.
    Block,
}

/// Returns `true` if the authority of `raw` contains `@`, which marks embedded
/// credentials even when they are empty (`https://@host`) and `Url::parse`
/// strips them.
fn authority_has_at(raw: &str) -> bool {
    let rest = if let Some(rest) = raw.strip_prefix("//") {
        rest
    } else if let Some((_, after_colon)) = raw.split_once(':') {
        after_colon.trim_start_matches(['/', '\\'])
    } else {
        return false;
    };
    let authority = rest.split(['/', '\\', '?', '#']).next().unwrap_or(rest);
    authority.contains('@')
}

/// Returns `true` if both the raw pre-normalization path and parsed URL path
/// strictly reside under `/nkmohit/shale/releases` with safe allowlisted
/// segments (no dot-segments, backslashes, or percent-encoded traversal).
fn is_safe_official_release_path(raw_url: &str, parsed_path: &str) -> bool {
    let Some((scheme, after_scheme)) = raw_url.split_once("://") else {
        return false;
    };
    if !scheme.eq_ignore_ascii_case("https") {
        return false;
    }
    let after_auth_idx = after_scheme
        .find(['/', '\\', '?', '#'])
        .unwrap_or(after_scheme.len());
    let after_auth = &after_scheme[after_auth_idx..];
    if !after_auth.starts_with('/') {
        return false;
    }
    let raw_path_end = after_auth.find(['?', '#']).unwrap_or(after_auth.len());
    let raw_path = &after_auth[..raw_path_end];
    if raw_path != parsed_path {
        return false;
    }

    let Some(rest) = parsed_path.strip_prefix("/nkmohit/shale/releases") else {
        return false;
    };
    if rest.is_empty() || rest == "/" {
        return true;
    }
    let Some(tail) = rest.strip_prefix('/') else {
        return false;
    };
    let tail = tail.strip_suffix('/').unwrap_or(tail);
    if tail.is_empty() {
        return false;
    }
    tail.split('/').all(|segment| {
        !segment.is_empty()
            && segment != "."
            && segment != ".."
            && !segment.contains("..")
            && segment
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'+' | b'-'))
    })
}

fn classify_release_url(raw_url: &str) -> ReleaseUrlDecision {
    if raw_url.bytes().any(|b| b < 0x20 || b == 0x7f) {
        return ReleaseUrlDecision::Block;
    }
    let trimmed = raw_url.trim();
    if trimmed.is_empty() || authority_has_at(trimmed) {
        return ReleaseUrlDecision::Block;
    }
    let Some(url) = parse_link(trimmed) else {
        return ReleaseUrlDecision::Block;
    };
    if url.scheme() != "https" || has_user_info(&url) {
        return ReleaseUrlDecision::Block;
    }
    if url.port().is_none()
        && let Some(url::Host::Domain(domain)) = url.host()
        && domain
            .strip_suffix('.')
            .unwrap_or(domain)
            .eq_ignore_ascii_case("github.com")
        && is_safe_official_release_path(trimmed, url.path())
    {
        return ReleaseUrlDecision::OpenDirectly(url);
    }
    if url.host().is_some() {
        ReleaseUrlDecision::ConfirmHttps(url)
    } else {
        ReleaseUrlDecision::Block
    }
}

/// Opens a release page link safely: verified official Shale GitHub release URLs
/// (`https://github.com/nkmohit/shale/releases/...`) open directly over HTTPS,
/// other credential-free `https://` URLs pass through [`follow_link`] for
/// confirmation, and non-HTTPS or malformed URLs are blocked.
pub(crate) fn open_verified_release_url(
    raw_url: &str,
    event: &ClickEvent,
    window: &mut Window,
    cx: &mut App,
) {
    if !is_activation(event) || event.click_count() > 1 {
        return;
    }
    match classify_release_url(raw_url) {
        ReleaseUrlDecision::OpenDirectly(url) => cx.open_url(url.as_str()),
        ReleaseUrlDecision::ConfirmHttps(url) => follow_link(url.as_str(), event, window, cx),
        ReleaseUrlDecision::Block => {
            drop(window.prompt(
                PromptLevel::Warning,
                "Link blocked",
                Some(&format!(
                    "Shale opens release pages over HTTPS only. This link points to:\n\n{}",
                    printable(raw_url, MAX_SHORT_URL_CHARS)
                )),
                &[PromptButton::ok("OK")],
                cx,
            ));
        }
    }
}

/// Answers a click on a link from untrusted text: opens it, asks first, or refuses.
pub(crate) fn follow_link(raw_url: &str, event: &ClickEvent, window: &mut Window, cx: &mut App) {
    // The second half of a double click must not ask or open again.
    if !is_activation(event) || event.click_count() > 1 {
        return;
    }
    // gpui-kit follows footnote links itself on a primary click. Other clicks on them, and links
    // to headings, have nothing to open, and are nothing to warn about.
    if raw_url.starts_with('#') {
        return;
    }
    let nothing_approved = HashSet::new();
    let approved = cx
        .try_global::<ApprovedOrigins>()
        .map_or(&nothing_approved, |approved| &approved.0);
    match decide(raw_url, approved) {
        LinkDecision::Open(url) => cx.open_url(url.as_str()),
        LinkDecision::Ask(question) => ask(question, window, cx),
        LinkDecision::Block => {
            // Nothing depends on the answer: there is only a button to close the dialog.
            drop(window.prompt(
                PromptLevel::Warning,
                "Link blocked",
                Some(&format!(
                    "Shale opens only web and email links from messages. This one points to:\n\n{}",
                    printable(raw_url, MAX_SHORT_URL_CHARS)
                )),
                &[PromptButton::ok("OK")],
                cx,
            ));
        }
    }
}

/// Decides what a click on a link to `raw_url` may do.
fn decide(raw_url: &str, approved: &HashSet<Origin>) -> LinkDecision {
    // Everything that is not on this list is refused, including relative and UNC paths, which
    // do not parse as absolute URLs.
    let Some(url) = parse_link(raw_url) else {
        return LinkDecision::Block;
    };
    let mut has_several_recipients = false;
    let (target, can_approve) = match (url.scheme(), url.host_str()) {
        // `https://github.com@evil.example/` reads like github.com, so user info always asks.
        ("http" | "https", Some(host)) => (
            host.to_owned(),
            (!has_user_info(&url)).then(|| url.origin()),
        ),
        ("mailto", _) => {
            let recipients = mail_recipients(&url);
            has_several_recipients = recipients.len() > 1;
            let target = if recipients.is_empty() {
                "an email without a recipient".to_owned()
            } else {
                recipients.join(", ")
            };
            (target, None)
        }
        _ => return LinkDecision::Block,
    };
    if can_approve
        .as_ref()
        .is_some_and(|origin| approved.contains(origin))
    {
        return LinkDecision::Open(url);
    }
    LinkDecision::Ask(LinkQuestion {
        target: printable(&target, MAX_SHORT_URL_CHARS),
        has_several_recipients,
        can_approve,
        url,
    })
}

/// Parses an absolute URL. The parser keeps spaces in mail addresses, where a row of them could
/// push a second recipient out of view, so they are encoded here.
fn parse_link(raw_url: &str) -> Option<Url> {
    let url = Url::parse(raw_url).ok()?;
    if url.as_str().contains(' ') {
        Url::parse(&url.as_str().replace(' ', "%20")).ok()
    } else {
        Some(url)
    }
}

/// Every recipient of a mail link: those before the `?`, and those in its `to`, `cc` and `bcc`
/// fields.
fn mail_recipients(url: &Url) -> Vec<String> {
    let path = url[Position::AfterScheme..Position::AfterPath].trim_start_matches(':');
    // Reads the first part like one more field. A plus sign is no space in mail links.
    let fields = format!(
        "to={}&{}",
        path.replace('&', "%26"),
        url.query().unwrap_or_default()
    )
    .replace('+', "%2B");
    form_urlencoded::parse(fields.as_bytes())
        .filter(|(name, _)| {
            ["to", "cc", "bcc"]
                .iter()
                .any(|field| name.trim().eq_ignore_ascii_case(field))
        })
        .flat_map(|(_, value)| {
            value
                .split([',', ';'])
                .map(|recipient| recipient.split_whitespace().collect::<Vec<_>>().join(" "))
                .filter(|recipient| !recipient.is_empty())
                .collect::<Vec<_>>()
        })
        .collect()
}

fn has_user_info(url: &Url) -> bool {
    !url.username().is_empty() || url.password().is_some()
}

impl LinkQuestion {
    /// Names the target. A long one is cut at its start, because the end of a host name tells who
    /// owns it. The address below the title always shows the whole host.
    fn title(&self) -> String {
        let length = self.target.chars().count();
        if length <= MAX_TITLE_TARGET_CHARS {
            return format!("Open a link to {}?", self.target);
        }
        let end: String = self
            .target
            .chars()
            .skip(length - MAX_TITLE_TARGET_CHARS)
            .collect();
        format!("Open a link to …{end}?")
    }

    fn is_address_cut(&self) -> bool {
        self.url.as_str().chars().nth(MAX_ASKED_URL_CHARS).is_some()
    }

    /// The line next to the address: above it if it is cut, else below it.
    fn introduction(&self) -> String {
        if self.is_address_cut() {
            format!(
                "Check that this is where you want to go. The address is too long to show in \
                 full. These are only its first {MAX_ASKED_URL_CHARS} characters:"
            )
        } else {
            "This is the full address. Check that it is where you want to go.".to_owned()
        }
    }

    /// The address as it will be opened, cut if it is extremely long.
    fn address(&self) -> String {
        printable(self.url.as_str(), MAX_ASKED_URL_CHARS)
    }

    /// What the user should know before answering.
    fn note(&self) -> Option<String> {
        if self.can_approve.is_some() {
            Some(format!(
                "\u{201c}Open and Don\u{2019}t Ask Again\u{201d} applies to every link to {}, \
                 whatever its text says, until you quit Shale.",
                site(&self.url)
            ))
        } else if self.has_several_recipients {
            Some(
                "This email may go to more than one recipient. Check all of them in the address."
                    .to_owned(),
            )
        } else if has_user_info(&self.url) {
            Some(format!(
                "The part before the @ is a user name. The link leads to {}.",
                self.target
            ))
        } else {
            None
        }
    }

    /// Opens the link after the user agreed.
    fn open(&self, is_approval: bool, cx: &mut App) {
        if is_approval && let Some(origin) = &self.can_approve {
            cx.default_global::<ApprovedOrigins>()
                .0
                .insert(origin.clone());
        }
        cx.open_url(self.url.as_str());
    }
}

/// Scheme, host and port of a web address. Names the port even if it is the usual one.
fn site(url: &Url) -> String {
    let host = printable(url.host_str().unwrap_or_default(), MAX_SHORT_URL_CHARS);
    let port = url
        .port_or_known_default()
        .map_or_else(String::new, |port| format!(":{port}"));
    format!("{}://{host}{port}", url.scheme())
}

/// Asks whether to open a link. Everything but the two buttons that open it means no: Cancel,
/// Escape, a click outside, and Enter while neither of those buttons has the focus.
///
/// This is not a system prompt, because those differ: Enter answers with the first button on
/// macOS, and the prompt that Linux gets ignores the keyboard.
fn ask(question: LinkQuestion, window: &mut Window, cx: &mut App) {
    let question = Rc::new(question);
    let open_once_focus = cx.focus_handle();
    let approve_focus = cx.focus_handle();
    window.open_dialog(cx, move |dialog, _, cx| {
        let open_button = |id: &'static str, is_approval: bool| {
            let question = question.clone();
            Button::new(id).on_click(move |event, window, cx| {
                // The second half of a double click on the link is no answer.
                if event.click_count() > 1 {
                    return;
                }
                window.close_dialog(cx);
                question.open(is_approval, cx);
            })
        };
        // The dialog gives the focus to its first control, so Cancel comes first. An Enter or
        // Space that was held down before the dialog came up then opens nothing.
        let mut footer = DialogFooter::new().flex_wrap().child(
            Button::new("link-cancel")
                .outline()
                .label("Cancel")
                .on_click(|_, window, cx| window.close_dialog(cx)),
        );
        if question.can_approve.is_some() {
            footer = footer.child(
                open_button("link-open-and-approve", true)
                    .outline()
                    .label("Open and don\u{2019}t ask again")
                    .track_focus(&approve_focus),
            );
        }
        footer = footer.child(
            open_button("link-open-once", false)
                .primary()
                .label("Open once")
                .track_focus(&open_once_focus),
        );

        let mut body = v_flex()
            .w_full()
            .gap_3()
            .text_sm()
            // The second press of a double click on the link lands outside the dialog, which would
            // cancel it. This runs before the dialog sees the press. It leaves the title bar alone,
            // where a press never cancels.
            .on_mouse_down_out(|event, _, cx| {
                if event.click_count > 1 && event.position.y >= TITLE_BAR_HEIGHT {
                    cx.stop_propagation();
                }
            });
        let introduction = Label::new(question.introduction());
        let address = v_flex()
            .id("link-address")
            .test_support()
            .w_full()
            .p_2()
            .rounded(cx.theme().radius)
            .bg(cx.theme().muted)
            .font_family(cx.theme().mono_font_family.clone())
            .child(Label::new(question.address()));
        // The address comes first, so that it is in view in a small window with large text.
        body = if question.is_address_cut() {
            body.child(introduction).child(address)
        } else {
            body.child(address).child(introduction)
        };
        if let Some(note) = question.note() {
            body = body.child(Label::new(note));
        }

        let confirmed = question.clone();
        let open_once_focus = open_once_focus.clone();
        let approve_focus = approve_focus.clone();
        dialog
            .title(question.title())
            .w(px(520.))
            .close_button(false)
            // The dialog takes Enter before a focused button sees it, so the answer depends on
            // the focus here.
            .on_ok(move |_, window, cx| {
                if approve_focus.is_focused(window) {
                    confirmed.open(true, cx);
                } else if open_once_focus.is_focused(window) {
                    confirmed.open(false, cx);
                }
                true
            })
            .child(body)
            .footer(footer)
    });
}

/// Tooltip text for a link: its real destination, and whether Shale will refuse to open it.
pub(crate) fn describe_destination(raw_url: &str) -> String {
    let shown = |url: &str| printable(url, MAX_SHORT_URL_CHARS);
    if raw_url.starts_with('#') {
        return format!("Within this message: {}", shown(raw_url));
    }
    match parse_link(raw_url) {
        Some(url) if matches!(url.scheme(), "http" | "https") && url.has_host() => {
            if has_user_info(&url) {
                // The part before the `@` looks like a host but is not one.
                format!(
                    "{} ({})",
                    shown(url.host_str().unwrap_or_default()),
                    shown(url.as_str())
                )
            } else {
                shown(url.as_str())
            }
        }
        Some(url) if url.scheme() == "mailto" => shown(url.as_str()),
        _ => format!("Blocked: {}", shown(raw_url)),
    }
}

/// Makes a URL safe to show: escapes everything but printable ASCII, so that no invisible or
/// text-reversing character can disguise it, and cuts it after `max_chars` characters.
fn printable(url: &str, max_chars: usize) -> String {
    let mut shown = String::new();
    for (index, c) in url.chars().enumerate() {
        if index == max_chars {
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
    use std::path::Path;

    use super::*;

    fn approve(url: &str) -> HashSet<Origin> {
        HashSet::from([Url::parse(url).unwrap().origin()])
    }

    /// The question that a click on a link to `raw_url` asks, with `approved` origins.
    fn question(raw_url: &str, approved: &HashSet<Origin>) -> LinkQuestion {
        match decide(raw_url, approved) {
            LinkDecision::Ask(question) => question,
            other => panic!("{raw_url} must ask, but got {other:?}"),
        }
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
            assert_eq!(decide(url, &HashSet::new()), LinkDecision::Block, "{url}");
            assert!(describe_destination(url).starts_with("Blocked: "), "{url}");
        }
        // The approval of a site opens no other scheme on the same host.
        let approved = approve("https://evil.example/");
        for url in ["file://evil.example/a", "smb://evil.example/a"] {
            assert_eq!(decide(url, &approved), LinkDecision::Block, "{url}");
        }
    }

    #[test]
    fn web_links_ask_with_the_normalized_address() {
        for (raw_url, address) in [
            ("https://docs.rs/serde", "https://docs.rs/serde"),
            ("HTTP://Example.COM", "http://example.com/"),
            ("https:\\\\example.com\\a", "https://example.com/a"),
            ("ht\ntps://exam\tple.com/", "https://example.com/"),
        ] {
            let question = question(raw_url, &HashSet::new());
            assert_eq!(question.address(), address);
            assert_eq!(question.url.as_str(), address);
            assert!(question.can_approve.is_some(), "{raw_url}");
        }
        let question = question("https://docs.rs/serde", &HashSet::new());
        assert_eq!(question.title(), "Open a link to docs.rs?");
        let note = question.note().unwrap();
        assert!(
            note.contains("every link to https://docs.rs:443,"),
            "{note}"
        );
    }

    #[test]
    fn the_title_keeps_the_end_of_a_long_host() {
        let host = format!("{}evil.example", "github.com.".repeat(8));
        let question = question(&format!("https://{host}/"), &HashSet::new());
        let title = question.title();
        assert!(title.starts_with("Open a link to …"), "{title}");
        assert!(title.ends_with(".evil.example?"), "{title}");
        assert!(question.address().contains(&host));
    }

    #[test]
    fn an_approval_covers_exactly_its_origin() {
        let approved = approve("https://evil.example/login");
        for url in [
            "https://evil.example/other?a=b#c",
            "https://evil.example:443/",
            "HTTPS://EVIL.example/",
        ] {
            assert!(
                matches!(decide(url, &approved), LinkDecision::Open(_)),
                "{url}"
            );
        }
        for url in [
            "http://evil.example/login",
            "http://evil.example:443/login",
            "https://evil.example:8443/login",
            "https://www.evil.example/login",
            "https://evil.example./login",
            "https://example/login",
        ] {
            assert!(question(url, &approved).can_approve.is_some(), "{url}");
        }
    }

    #[test]
    fn user_names_and_mail_always_ask_and_cannot_be_approved() {
        let approved = approve("https://evil.example/");
        for url in [
            "https://github.com@evil.example/",
            "https://github.com:x@evil.example/",
            "https://:x@evil.example/",
        ] {
            let question = question(url, &approved);
            assert_eq!(question.can_approve, None, "{url}");
            assert_eq!(question.target, "evil.example");
            assert!(question.note().unwrap().contains("leads to evil.example."));
            assert!(describe_destination(url).starts_with("evil.example ("));
        }
        let question = question("mailto:a@evil.example?attach=/etc/passwd", &approved);
        assert_eq!(question.can_approve, None);
        assert_eq!(question.target, "a@evil.example");
        assert_eq!(
            question.address(),
            "mailto:a@evil.example?attach=/etc/passwd"
        );
        assert_eq!(question.note(), None);
    }

    #[test]
    fn hidden_characters_in_an_address_are_shown() {
        for (raw_url, address) in [
            (
                "https://evil.example/a\u{202e}b\u{200b}c",
                "https://evil.example/a%E2%80%AEb%E2%80%8Bc",
            ),
            (
                "mailto:a\u{200b}b@evil.example",
                "mailto:a%E2%80%8Bb@evil.example",
            ),
            // The Cyrillic letter looks like a Latin one.
            ("https://\u{430}pple.com/", "https://xn--pple-43d.com/"),
        ] {
            assert_eq!(question(raw_url, &HashSet::new()).address(), address);
            assert_eq!(describe_destination(raw_url), address);
        }
        assert_eq!(
            describe_destination("file:///a\u{202e}b\n"),
            "Blocked: file:///a\\u{202e}b\\u{a}"
        );
    }

    #[test]
    fn the_question_shows_long_addresses_that_the_tooltip_cuts() {
        let url = format!("https://example.com/{}?end", "a".repeat(5_000));
        assert_eq!(question(&url, &HashSet::new()).address(), url);
        let tooltip = describe_destination(&url);
        assert_eq!(tooltip.chars().count(), MAX_SHORT_URL_CHARS + 1);

        let url = format!("https://example.com/{}", "a".repeat(100_000));
        let address = question(&url, &HashSet::new()).address();
        assert_eq!(address.chars().count(), MAX_ASKED_URL_CHARS + 1);
        assert!(address.ends_with('…'));
    }

    #[test]
    fn only_an_address_that_is_shown_whole_is_called_full() {
        let start = "https://example.com/";
        for (length, is_full) in [
            (MAX_ASKED_URL_CHARS, true),
            (MAX_ASKED_URL_CHARS + 1, false),
        ] {
            let url = format!("{start}{}", "a".repeat(length - start.len()));
            let question = question(&url, &HashSet::new());
            let introduction = question.introduction();
            assert_eq!(question.address() == url, is_full);
            assert_eq!(introduction.contains("This is the full address"), is_full);
            assert_eq!(introduction.contains("only its first 8192"), !is_full);
        }
    }

    #[test]
    fn mail_links_name_every_recipient_and_show_spaces() {
        for (raw_url, target, has_several) in [
            ("mailto:a@x.example", "a@x.example", false),
            ("mailto:a+b@x.example?subject=c,d", "a+b@x.example", false),
            (
                "mailto:a@x.example?cc=b@y.example&BCC=c%40z.example",
                "a@x.example, b@y.example, c@z.example",
                true,
            ),
            ("mailto:?to=b@y.example", "b@y.example", false),
            (
                "mailto:a@x.example?%63c=b@y.example",
                "a@x.example, b@y.example",
                true,
            ),
            (
                "mailto:a@x.example%2Cb@y.example",
                "a@x.example, b@y.example",
                true,
            ),
            ("mailto:?subject=x", "an email without a recipient", false),
        ] {
            let question = question(raw_url, &HashSet::new());
            assert_eq!(question.target, target, "{raw_url}");
            assert_eq!(question.note().is_some(), has_several, "{raw_url}");
        }

        let raw_url = format!("mailto:a@x.example,{}b@y.example", " ".repeat(500));
        let question = question(&raw_url, &HashSet::new());
        assert_eq!(question.target, "a@x.example, b@y.example");
        let address = format!("mailto:a@x.example,{}b@y.example", "%20".repeat(500));
        assert_eq!(question.address(), address);
        assert_eq!(question.url.as_str(), address, "it opens as it is shown");
        assert!(!describe_destination(&raw_url).contains(' '));
    }

    /// Calls `visit` with the path and content of every Rust file below `folder`.
    #[expect(clippy::disallowed_methods, reason = "a test may read the sources")]
    fn visit_sources(folder: &Path, visit: &mut impl FnMut(&Path, &str)) {
        for entry in std::fs::read_dir(folder).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                visit_sources(&path, visit);
            } else if path.extension().is_some_and(|extension| extension == "rs") {
                visit(&path, &std::fs::read_to_string(&path).unwrap());
            }
        }
    }

    #[test]
    #[expect(clippy::disallowed_methods, reason = "a test may read the sources")]
    fn no_other_file_opens_an_address() {
        const THIS_FILE: &str = "shale-ui/src/views/model_markdown.rs";
        // The error window opens the folder with the user's own data, which is not an address.
        const ERROR_WINDOW: &str = "shale-app/src/startup_error_window.rs";
        // The card of a server's request shows the whole vetted address and is the question itself.
        const SERVER_REQUEST: &str = "shale-ui/src/views/elicitation.rs";
        const EXCEPTIONS: [(&str, &str); 2] = [
            ("open_with_system", ERROR_WINDOW),
            (".open_url(", SERVER_REQUEST),
        ];
        // GPUI and gpui-kit functions that hand something to the system.
        const OPENERS: [&str; 7] = [
            ".open_url(",
            "open_with_system",
            ".href(",
            ".link(",
            ".link_with_",
            "PopupMenuItem::link",
            "reveal_path",
        ];
        let crates = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
        let mut has_seen_this_file = false;
        let mut offenders = Vec::new();
        for entry in std::fs::read_dir(crates).unwrap() {
            let sources = entry.unwrap().path().join("src");
            if !sources.is_dir() {
                continue;
            }
            visit_sources(&sources, &mut |path, content| {
                if path.ends_with(THIS_FILE) {
                    has_seen_this_file = true;
                    return;
                }
                for (index, line) in content.lines().enumerate() {
                    for opener in OPENERS.iter().filter(|opener| line.contains(**opener)) {
                        let is_known = EXCEPTIONS
                            .iter()
                            .any(|(known, file)| known == opener && path.ends_with(file));
                        if !is_known {
                            offenders.push(format!("{}:{}: {opener}", path.display(), index + 1));
                        }
                    }
                }
            });
        }
        assert!(has_seen_this_file, "the sources were found");
        assert!(
            offenders.is_empty(),
            "use `follow_link`, or `open_fixed_page` for an address of Shale itself: {offenders:#?}"
        );
    }

    #[test]
    fn links_within_the_message_are_not_reported_as_blocked() {
        assert_eq!(describe_destination("#fn-1"), "Within this message: #fn-1");
    }

    #[test]
    fn release_url_classifier_allows_official_github_and_blocks_unsafe_schemes() {
        for direct in [
            "https://github.com/nkmohit/shale/releases/tag/v0.2.0",
            "https://github.com/nkmohit/shale/releases/tag/v0.2.0-rc.1+build.4",
            "https://github.com/nkmohit/shale/releases/latest",
            "https://github.com/nkmohit/shale/releases",
            "https://github.com/nkmohit/shale/releases/",
            "https://github.com./nkmohit/shale/releases/tag/v0.2.0",
        ] {
            assert!(
                matches!(
                    classify_release_url(direct),
                    ReleaseUrlDecision::OpenDirectly(_)
                ),
                "must open directly: `{direct}`"
            );
        }

        // Non-official hosts, multi-dot hosts, and raw or percent-encoded path traversal
        // out of /nkmohit/shale/releases/ must require confirmation rather than opening directly.
        for confirm in [
            "https://releases.example.com/shale/v0.2.0",
            "https://github.com.evil.com/nkmohit/shale/releases/tag/v0.1.0",
            "https://github.com../nkmohit/shale/releases/tag/v0.1.0",
            "https://github.com/nkmohit/shale/releases/../../other/repo",
            "https://github.com/nkmohit/shale/releases/%2e%2e%2f%2e%2e%2fother/repo",
            "https://github.com/nkmohit/shale/releases/%2E%2E%5C%2E%2E%5Cother/repo",
            "https://github.com/nkmohit/shale/releases/..%2f..%2fother/repo",
            "https://github.com/nkmohit/shale/releases/tag/v1%2f..%2f..%2fother/repo",
            "https://github.com/nkmohit/shale/releases/tag/v1%252f..%252f..%252fother/repo",
            "https://github.com/nkmohit/shale/releases/tag/v0.2.0/..",
            "https://github.com/nkmohit/shale/releases/./tag/v0.2.0",
            r"https://github.com/nkmohit/shale/releases\tag\v0.2.0",
        ] {
            assert!(
                matches!(
                    classify_release_url(confirm),
                    ReleaseUrlDecision::ConfirmHttps(_)
                ),
                "must require confirmation (not open directly): `{confirm}`"
            );
        }

        for blocked in [
            "",
            "http://github.com/nkmohit/shale/releases/tag/v0.2.0",
            "file:///etc/passwd",
            "javascript:alert(1)",
            "mailto:security@example.com",
            "https://user:pass@github.com/nkmohit/shale/releases/tag/v0.2.0",
            "https://github.com@evil.com/nkmohit/shale/releases/tag/v0.1.0",
            "https://@github.com/nkmohit/shale/releases/tag/v0.1.0",
            "https://:@github.com/nkmohit/shale/releases/tag/v0.1.0",
            "https://github.com/nkmohit/shale/releases/tag/v0.2.0\n",
        ] {
            assert_eq!(
                classify_release_url(blocked),
                ReleaseUrlDecision::Block,
                "must block `{blocked}`"
            );
        }
    }
}
