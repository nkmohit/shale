//! Clicks on links in rendered model output, which must not reach the OS shell unchecked.

use gpui_kit::base::test_support;

use super::helpers::*;
use super::*;

/// Shows `markdown`, which must start with a link, as an assistant message and clicks the link.
fn click_leading_link(cx: &mut TestAppContext, markdown: &str) {
    let mut tree = ConversationTree::new(Conversation::new("Links"));
    let conversation_id = tree.conversation().id;
    let question = tree
        .insert_message(Message::user(conversation_id, None, "Where are the docs?"))
        .unwrap();
    tree.insert_message(Message::assistant(
        conversation_id,
        Some(question),
        ProviderKind::Anthropic,
        "claude-sonnet-4-6",
        markdown,
        MessageStatus::Complete,
    ))
    .unwrap();
    let mut state = shale_ui::ShaleUiState::default();
    state.active_tree = Some(tree);
    let (handle, _view, _commands) = mount_window(cx, state);
    cx.run_until_parked();

    let position = cx
        .update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            let text = test_support::texts(window)
                .into_iter()
                .find(|text| text.visible() && text.text().starts_with("DOCS"))
                .expect("the message text is painted");
            text.bounds().origin + point(px(12.), px(8.))
        })
        .unwrap();
    let mut window_cx = gpui_kit::VisualTestContext::from_window(handle.into(), cx);
    window_cx.simulate_click(position, gpui_kit::Modifiers::default());
    window_cx.run_until_parked();
}

#[gpui_kit::test]
fn links_with_other_schemes_never_reach_the_system(cx: &mut TestAppContext) {
    for url in [
        "file:///System/Applications/Calculator.app",
        "x-apple.systempreferences:com.apple.preference.security",
        "smb://192.0.2.10/share",
        "vscode://file/x",
    ] {
        click_leading_link(cx, &format!("[DOCS link]({url}) here"));
        assert_eq!(cx.opened_url(), None, "{url}");
        let (title, detail) = cx.pending_prompt().expect("a refusal is shown");
        assert_eq!(title, "Link blocked");
        assert!(detail.contains(url), "{detail}");
        cx.simulate_prompt_answer("OK");
        cx.run_until_parked();
        assert_eq!(cx.opened_url(), None, "{url}");
    }
}

#[gpui_kit::test]
fn a_plain_web_link_asks_once_per_origin(cx: &mut TestAppContext) {
    let markdown = "[DOCS link](https://docs.rs/serde) here";
    click_leading_link(cx, markdown);
    let (title, _) = cx.pending_prompt().expect("the first link asks");
    assert!(title.contains("docs.rs"), "{title}");
    assert_eq!(cx.opened_url(), None);
    cx.simulate_prompt_answer("Open Link");
    cx.run_until_parked();
    assert_eq!(cx.opened_url().as_deref(), Some("https://docs.rs/serde"));

    click_leading_link(cx, "[DOCS link](https://docs.rs/url) here");
    assert!(!cx.has_pending_prompt());
    assert_eq!(cx.opened_url().as_deref(), Some("https://docs.rs/url"));
}

#[gpui_kit::test]
fn a_link_that_names_another_host_opens_only_after_confirmation(cx: &mut TestAppContext) {
    let markdown = "[DOCS on https://github.com](https://evil.example/login) here";

    click_leading_link(cx, markdown);
    let (title, detail) = cx.pending_prompt().expect("the real host is shown");
    assert!(title.contains("evil.example"), "{title}");
    assert!(detail.contains("https://evil.example/login"), "{detail}");
    cx.simulate_prompt_answer("Cancel");
    cx.run_until_parked();
    assert_eq!(cx.opened_url(), None);

    click_leading_link(cx, markdown);
    cx.simulate_prompt_answer("Open Link");
    cx.run_until_parked();
    assert_eq!(
        cx.opened_url().as_deref(),
        Some("https://evil.example/login")
    );
}

#[gpui_kit::test]
fn disguised_link_text_asks_before_anything_opens(cx: &mut TestAppContext) {
    for markdown in [
        "[DOCS https://git\u{200e}hub.com/login](https://evil.example/login) here",
        "[DOCS](https://evil.example/login)[.github](https://evil.example/b)[.com](https://evil.example/c)",
        "[DOCS.rs](https://evil.example/login) here",
    ] {
        click_leading_link(cx, markdown);
        let (title, _) = cx.pending_prompt().expect("the real host is shown");
        assert!(title.contains("evil.example"), "{title}");
        assert_eq!(cx.opened_url(), None, "{markdown}");
        cx.simulate_prompt_answer("Cancel");
        cx.run_until_parked();
    }
}

/// Clicks a plain link and agrees.
fn approve_evil_example(cx: &mut TestAppContext) {
    click_leading_link(cx, "[DOCS page](https://evil.example/login) here");
    let (_, detail) = cx.pending_prompt().expect("the first link asks");
    assert!(
        detail.contains("ask less about links to https://evil.example until"),
        "{detail}"
    );
    cx.simulate_prompt_answer("Open Link");
    cx.run_until_parked();
    assert_eq!(
        cx.opened_url().as_deref(),
        Some("https://evil.example/login")
    );
}

#[gpui_kit::test]
fn an_approval_covers_plain_links_to_the_same_origin(cx: &mut TestAppContext) {
    // Only "Open Link" counts as approval.
    click_leading_link(cx, "[DOCS page](https://evil.example/login) here");
    cx.simulate_prompt_answer("Cancel");
    cx.run_until_parked();
    assert_eq!(cx.opened_url(), None);

    approve_evil_example(cx);
    for (text, url) in [
        ("DOCS", "https://evil.example/other"),
        // 443 is the port of `https` anyway.
        ("DOCS «2»", "https://evil.example:443/more"),
        ("DOCS ❤️ ⚙️", "https://evil.example/emoji"),
        ("DOCS →", "https://evil.example/arrow"),
    ] {
        click_leading_link(cx, &format!("[{text}]({url}) here"));
        assert!(!cx.has_pending_prompt(), "{text}");
        assert_eq!(cx.opened_url(), Some(url.replace(":443", "")));
    }
}

#[gpui_kit::test]
fn an_approval_does_not_cover_another_origin_or_a_misleading_text(cx: &mut TestAppContext) {
    approve_evil_example(cx);
    for link in [
        // Another scheme, port or host.
        "[DOCS page](http://evil.example/login)",
        "[DOCS page](https://evil.example:8443/login)",
        "[DOCS page](https://www.evil.example/login)",
        "[DOCS page](https://github.com@evil.example/login)",
        // The approved origin, but the text shows another address or a look-alike.
        "[DOCS https://rustup.rs](https://evil.example/rustup-init.exe)",
        "[DOCS.rs](https://evil.example/login)",
        "[DOCS «github.com»](https://evil.example/login)",
        "[DOCS github.corn](https://evil.example/login)",
        "[DOCS git\u{200e}hub](https://evil.example/login)",
        // A link within the link, as math and as a bare address.
        "[DOCS at github.com $ [x](https://evil.example/x)$](https://evil.example/x)",
        "[DOCS on github.com at https://evil.example/x](https://evil.example/x)",
        "[DOCS <img src=x alt=github.com>](https://evil.example/login)",
    ] {
        click_leading_link(cx, &format!("{link} here"));
        let (title, _) = cx.pending_prompt().unwrap_or_else(|| panic!("{link} asks"));
        assert!(title.contains("evil.example"), "{title}");
        cx.simulate_prompt_answer("Cancel");
        cx.run_until_parked();
    }

    // Agreeing to a misleading text is not remembered at all.
    let misleading = "[DOCS https://rustup.rs](https://evil.example/tool) here";
    click_leading_link(cx, misleading);
    cx.simulate_prompt_answer("Open Link");
    cx.run_until_parked();
    assert_eq!(
        cx.opened_url().as_deref(),
        Some("https://evil.example/tool")
    );
    click_leading_link(cx, misleading);
    assert!(cx.has_pending_prompt());
    cx.simulate_prompt_answer("Cancel");
    cx.run_until_parked();

    // A dangerous scheme is refused as before.
    for url in ["file://evil.example/login", "smb://evil.example/login"] {
        click_leading_link(cx, &format!("[DOCS page]({url}) here"));
        let (title, _) = cx.pending_prompt().expect("a refusal is shown");
        assert_eq!(title, "Link blocked");
        cx.simulate_prompt_answer("OK");
        cx.run_until_parked();
    }
    assert_eq!(
        cx.opened_url().as_deref(),
        Some("https://evil.example/tool")
    );
}
