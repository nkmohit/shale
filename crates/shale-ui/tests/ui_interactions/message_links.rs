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
fn an_honest_web_link_opens_without_a_question(cx: &mut TestAppContext) {
    click_leading_link(cx, "[DOCS link](https://docs.rs/serde) here");
    assert!(!cx.has_pending_prompt());
    assert_eq!(cx.opened_url().as_deref(), Some("https://docs.rs/serde"));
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

#[gpui_kit::test]
fn an_approved_host_is_not_asked_about_again(cx: &mut TestAppContext) {
    let first = "[DOCS on https://github.com](https://evil.example/login) here";
    click_leading_link(cx, first);
    cx.simulate_prompt_answer("Cancel");
    cx.run_until_parked();

    // Only "Open Link" counts as approval.
    click_leading_link(cx, first);
    cx.simulate_prompt_answer("Open Link");
    cx.run_until_parked();

    click_leading_link(cx, "[DOCS.rs](https://evil.example/other) here");
    assert!(!cx.has_pending_prompt());
    assert_eq!(
        cx.opened_url().as_deref(),
        Some("https://evil.example/other")
    );

    // Another host, and user info that poses as a host, still ask.
    for url in [
        "https://www.evil.example/",
        "https://github.com@evil.example/",
    ] {
        click_leading_link(cx, &format!("[DOCS.rs]({url}) here"));
        assert!(cx.has_pending_prompt(), "{url}");
        cx.simulate_prompt_answer("Cancel");
        cx.run_until_parked();
    }
}
