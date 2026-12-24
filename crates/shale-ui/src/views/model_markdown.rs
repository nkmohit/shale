//! Markdown views for untrusted text, with guarded links.
//!
//! Model output, tool results and fetched pages can all steer what a message links to, and
//! gpui-kit hands a clicked destination to the OS shell unchecked. There a `file:` link starts
//! a program and an `smb:` or UNC link sends credentials to its host. Views of untrusted
//! Markdown must therefore come from [`model_markdown`], which opens web and mail links only.
//! It asks first and shows the real address, unless the user chose not to be asked again for
//! exactly this site. `clippy.toml` rejects direct `TextView` constructors so that a new call
//! site cannot skip this.
//!
//! Nothing here looks at the text of a link. It can imitate any address in more ways than a
//! check can know, so only the destination and the answers of the user count.

use std::collections::HashSet;
use std::rc::Rc;

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::dialog::DialogFooter;
use gpui_kit::component::label::Label;
use gpui_kit::component::text::TextView;
use gpui_kit::component::{ActiveTheme as _, WindowExt as _, v_flex};
use gpui_kit::{
    App, ClickEvent, ElementId, Global, MouseButton, ParentElement as _, PromptButton, PromptLevel,
    SharedString, Styled as _, Window, px,
};
use url::{Origin, Url};

use crate::theme::text_tooltip;

/// Longest destination shown in a tooltip, a title or the refusal, in characters.
const MAX_SHORT_URL_CHARS: usize = 300;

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
    /// Host or mail address that the link really leads to.
    target: String,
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
        .on_link_click(|url, event, window, cx| {
            if is_activation(event) {
                follow_link(url, window, cx);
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

fn follow_link(raw_url: &str, window: &mut Window, cx: &mut App) {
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
    let Ok(url) = Url::parse(raw_url) else {
        return LinkDecision::Block;
    };
    let (target, can_approve) = match (url.scheme(), url.host_str()) {
        // `https://github.com@evil.example/` reads like github.com, so user info always asks.
        ("http" | "https", Some(host)) => (host, (!has_user_info(&url)).then(|| url.origin())),
        ("mailto", _) => (url.path(), None),
        _ => return LinkDecision::Block,
    };
    if can_approve
        .as_ref()
        .is_some_and(|origin| approved.contains(origin))
    {
        return LinkDecision::Open(url);
    }
    LinkDecision::Ask(LinkQuestion {
        target: printable(target, MAX_SHORT_URL_CHARS),
        can_approve,
        url,
    })
}

fn has_user_info(url: &Url) -> bool {
    !url.username().is_empty() || url.password().is_some()
}

impl LinkQuestion {
    fn title(&self) -> String {
        format!("Open a link to {}?", self.target)
    }

    /// The whole address, as it will be opened.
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
                    .label("Open and Don\u{2019}t Ask Again")
                    .track_focus(&approve_focus),
            );
        }
        footer = footer.child(
            open_button("link-open-once", false)
                .primary()
                .label("Open Once")
                .track_focus(&open_once_focus),
        );

        let mut body = v_flex()
            .w_full()
            .gap_3()
            .text_sm()
            .child(Label::new(
                "Check that this is where you want to go. The full address is:",
            ))
            .child(
                v_flex()
                    .w_full()
                    .p_2()
                    .rounded(cx.theme().radius)
                    .bg(cx.theme().muted)
                    .font_family(cx.theme().mono_font_family.clone())
                    .child(Label::new(question.address())),
            );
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
fn describe_destination(raw_url: &str) -> String {
    let shown = |url: &str| printable(url, MAX_SHORT_URL_CHARS);
    if raw_url.starts_with('#') {
        return format!("Within this message: {}", shown(raw_url));
    }
    match Url::parse(raw_url) {
        Ok(url) if matches!(url.scheme(), "http" | "https") && url.has_host() => {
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
        Ok(url) if url.scheme() == "mailto" => shown(url.as_str()),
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
    fn links_within_the_message_are_not_reported_as_blocked() {
        assert_eq!(describe_destination("#fn-1"), "Within this message: #fn-1");
    }
}
