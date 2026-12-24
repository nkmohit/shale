//! Clicks on links in rendered model output, which must not reach the OS shell unchecked.

use gpui_kit::base::test_support;
use gpui_kit::component::WindowExt as _;
use gpui_kit::{
    KeyDownEvent, KeyUpEvent, Keystroke, Modifiers, MouseButton, MouseDownEvent, MouseUpEvent,
    Pixels, Point, VisualTestContext,
};
use shale_ui::STANDALONE_QUICK_ASK_MIN_SIZE;

use super::helpers::*;
use super::*;

const OPEN_ONCE: &str = "link-open-once";
const OPEN_AND_APPROVE: &str = "link-open-and-approve";
const CANCEL: &str = "link-cancel";

/// Shows `markdown`, which must start with a link, as an assistant message and clicks the link.
fn click_leading_link(cx: &mut TestAppContext, markdown: &str) -> WindowHandle<Root> {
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
    // The dialog then stands still from its first frame.
    cx.update(|cx| cx.set_reduce_motion(true));
    cx.run_until_parked();
    click_docs_text(cx, handle);
    handle
}

/// Clicks the first text that starts with "DOCS" and returns where.
fn click_docs_text(cx: &mut TestAppContext, handle: WindowHandle<Root>) -> Point<Pixels> {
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
    let mut window_cx = VisualTestContext::from_window(handle.into(), cx);
    window_cx.simulate_click(position, Modifiers::default());
    window_cx.run_until_parked();
    position
}

/// Draws a frame and returns whether the window asks about a link.
fn is_asking(cx: &mut TestAppContext, handle: WindowHandle<Root>) -> bool {
    cx.run_until_parked();
    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        window.has_active_dialog(cx)
    })
    .unwrap()
}

/// The texts that the window shows, in one string.
fn shown_text(cx: &mut TestAppContext, handle: WindowHandle<Root>) -> String {
    assert!(is_asking(cx, handle), "the link asks");
    cx.update_window(handle.into(), |_, window, _| {
        let texts = test_support::texts(window);
        let texts: Vec<_> = texts
            .iter()
            .filter(|text| text.visible())
            .map(|text| text.text())
            .collect();
        texts.join("\n")
    })
    .unwrap()
}

fn has_button(cx: &mut TestAppContext, handle: WindowHandle<Root>, id: &'static str) -> bool {
    assert!(is_asking(cx, handle), "the link asks");
    cx.update_window(handle.into(), |_, window, _| window.try_find(id).is_some())
        .unwrap()
}

/// Answers the question with one of its buttons, which closes it.
fn answer(cx: &mut TestAppContext, handle: WindowHandle<Root>, button: &'static str) {
    assert!(is_asking(cx, handle), "the link asks");
    cx.update_window(handle.into(), |_, window, cx| window.click(button, cx))
        .unwrap();
    assert!(!is_asking(cx, handle), "{button} closes the question");
}

fn press(cx: &mut TestAppContext, handle: WindowHandle<Root>, key: &str) {
    let mut window_cx = VisualTestContext::from_window(handle.into(), cx);
    window_cx.simulate_keystrokes(key);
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
        let window = click_leading_link(cx, &format!("[DOCS link]({url}) here"));
        assert!(!is_asking(cx, window), "{url}");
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
fn opening_once_is_not_remembered(cx: &mut TestAppContext) {
    // The text names another site, which makes no difference.
    for url in ["https://evil.example/a", "https://evil.example/b"] {
        let window = click_leading_link(cx, &format!("[DOCS on https://github.com]({url}) here"));
        let text = shown_text(cx, window);
        assert!(text.contains(url), "{text}");
        assert!(
            text.contains("every link to https://evil.example:443,"),
            "{text}"
        );
        assert_ne!(cx.opened_url().as_deref(), Some(url), "nothing opens yet");
        answer(cx, window, OPEN_ONCE);
        assert_eq!(cx.opened_url().as_deref(), Some(url));
    }
}

#[gpui_kit::test]
fn everything_but_the_open_buttons_cancels(cx: &mut TestAppContext) {
    let link = "[DOCS link](https://docs.rs/serde) here";

    let window = click_leading_link(cx, link);
    answer(cx, window, CANCEL);

    let window = click_leading_link(cx, link);
    assert!(is_asking(cx, window));
    press(cx, window, "escape");
    assert!(!is_asking(cx, window), "Escape closes the question");

    let window = click_leading_link(cx, link);
    assert!(is_asking(cx, window));
    let mut window_cx = VisualTestContext::from_window(window.into(), cx);
    // Below the title bar and left of the dialog.
    window_cx.simulate_click(point(px(20.), px(300.)), Modifiers::default());
    assert!(
        !is_asking(cx, window),
        "a click outside closes the question"
    );

    assert_eq!(cx.opened_url(), None);
    // None of these answers was taken for an approval.
    let window = click_leading_link(cx, link);
    assert!(is_asking(cx, window));
}

#[gpui_kit::test]
fn a_key_that_is_held_down_opens_nothing(cx: &mut TestAppContext) {
    for key in ["enter", "space"] {
        // Before and after the first frame of the dialog, which moves the focus into it.
        for is_drawn in [false, true] {
            let window = click_leading_link(cx, "[DOCS link](https://docs.rs/serde) here");
            if is_drawn {
                assert!(is_asking(cx, window));
            }
            let keystroke = Keystroke::parse(key).unwrap();
            let mut window_cx = VisualTestContext::from_window(window.into(), cx);
            window_cx.simulate_event(KeyDownEvent {
                keystroke: keystroke.clone(),
                is_held: true,
                prefer_character_input: false,
            });
            window_cx.simulate_event(KeyUpEvent { keystroke });
            is_asking(cx, window);
            assert_eq!(cx.opened_url(), None, "{key}");
        }
    }
}

#[gpui_kit::test]
fn the_keyboard_can_choose_each_answer(cx: &mut TestAppContext) {
    // Cancel has the focus at first.
    let window = click_leading_link(cx, "[DOCS link](https://docs.rs/once) here");
    assert!(is_asking(cx, window));
    press(cx, window, "tab tab enter");
    assert!(!is_asking(cx, window));
    assert_eq!(cx.opened_url().as_deref(), Some("https://docs.rs/once"));

    let window = click_leading_link(cx, "[DOCS link](https://docs.rs/approved) here");
    assert!(is_asking(cx, window), "opening once approved nothing");
    press(cx, window, "tab enter");
    assert!(!is_asking(cx, window));
    assert_eq!(cx.opened_url().as_deref(), Some("https://docs.rs/approved"));

    let window = click_leading_link(cx, "[DOCS link](https://docs.rs/later) here");
    assert!(!is_asking(cx, window), "the site was approved");
    assert_eq!(cx.opened_url().as_deref(), Some("https://docs.rs/later"));
}

#[gpui_kit::test]
fn an_approval_covers_every_link_to_its_origin_only(cx: &mut TestAppContext) {
    let window = click_leading_link(cx, "[DOCS page](https://evil.example/login) here");
    assert!(is_asking(cx, window));
    assert_eq!(cx.opened_url(), None);
    answer(cx, window, OPEN_AND_APPROVE);
    assert_eq!(
        cx.opened_url().as_deref(),
        Some("https://evil.example/login")
    );

    // The same scheme, host and port open at once, whatever the text says.
    for (text, url) in [
        ("DOCS", "https://evil.example/other"),
        ("DOCS on https://github.com", "https://evil.example/text"),
        ("DOCS `code`", "https://evil.example/code"),
    ] {
        let window = click_leading_link(cx, &format!("[{text}]({url}) here"));
        assert!(!is_asking(cx, window), "{url}");
        assert_eq!(cx.opened_url().as_deref(), Some(url));
    }

    let last_opened = cx.opened_url();
    for (url, can_approve) in [
        ("http://evil.example/login", true),
        ("https://evil.example:8443/login", true),
        ("https://www.evil.example/login", true),
        ("https://github.com@evil.example/login", false),
        ("mailto:a@evil.example", false),
    ] {
        let window = click_leading_link(cx, &format!("[DOCS page]({url}) here"));
        assert!(shown_text(cx, window).contains(url), "{url}");
        assert_eq!(
            has_button(cx, window, OPEN_AND_APPROVE),
            can_approve,
            "{url}"
        );
        assert_eq!(cx.opened_url(), last_opened, "{url} opens nothing yet");
        answer(cx, window, CANCEL);
        assert_eq!(cx.opened_url(), last_opened, "{url}");
    }
}

#[gpui_kit::test]
fn mail_links_and_user_names_ask_every_time(cx: &mut TestAppContext) {
    for url in ["mailto:a@evil.example", "https://github.com@evil.example/"] {
        for _ in 0..2 {
            let window = click_leading_link(cx, &format!("[DOCS page]({url}) here"));
            assert!(!has_button(cx, window, OPEN_AND_APPROVE), "{url}");
            answer(cx, window, OPEN_ONCE);
            assert_eq!(cx.opened_url().as_deref(), Some(url));
        }
    }
}

#[gpui_kit::test]
fn an_invisible_character_in_an_address_is_shown(cx: &mut TestAppContext) {
    let window = click_leading_link(cx, "[DOCS](https://evil.example/a\u{200b}b) here");
    let text = shown_text(cx, window);
    assert!(text.contains("https://evil.example/a%E2%80%8Bb"), "{text}");
    assert_eq!(cx.opened_url(), None);
}

/// Presses and releases the left button as the second half of a double click.
fn finish_double_click(
    cx: &mut TestAppContext,
    handle: WindowHandle<Root>,
    position: Point<Pixels>,
) {
    let mut window_cx = VisualTestContext::from_window(handle.into(), cx);
    window_cx.simulate_event(MouseDownEvent {
        position,
        modifiers: Modifiers::default(),
        button: MouseButton::Left,
        click_count: 2,
        first_mouse: false,
    });
    window_cx.simulate_event(MouseUpEvent {
        position,
        modifiers: Modifiers::default(),
        button: MouseButton::Left,
        click_count: 2,
    });
}

#[gpui_kit::test]
fn a_double_click_on_a_link_keeps_the_question_open(cx: &mut TestAppContext) {
    let window = click_leading_link(cx, "[DOCS link](https://docs.rs/serde) here");
    assert!(is_asking(cx, window));
    // Below the title bar and left of the dialog, like a link that the dialog does not cover.
    let outside = point(px(20.), px(300.));
    finish_double_click(cx, window, outside);
    assert!(is_asking(cx, window), "the second click is no answer");
    assert_eq!(cx.opened_url(), None);

    let mut window_cx = VisualTestContext::from_window(window.into(), cx);
    window_cx.simulate_click(outside, Modifiers::default());
    assert!(!is_asking(cx, window), "a new click outside still cancels");
    assert_eq!(cx.opened_url(), None);
}

#[gpui_kit::test]
fn the_address_is_in_view_in_the_smallest_quick_ask_window(cx: &mut TestAppContext) {
    // Close to the longest host name that DNS allows, with narrow and with wide letters.
    for (letter, scale) in [("a", 1.0_f32), ("a", 1.4), ("m", 1.4)] {
        let host = format!(
            "{}evil.example",
            format!("{}.", letter.repeat(59)).repeat(4)
        );
        let mut state = shale_ui::ShaleUiState::default();
        state.standalone_quick_ask = true;
        state.quick_ask.response = format!("[DOCS link](https://{host}/login) here");
        let (width, height) = STANDALONE_QUICK_ASK_MIN_SIZE;
        let (window, view, _commands) =
            mount_window_with_size(cx, state, size(px(width), px(height)));
        cx.update(|cx| {
            cx.set_reduce_motion(true);
            view.update(cx, |view, cx| view.set_ui_font_scale(scale, cx));
        });
        click_docs_text(cx, window);

        assert!(is_asking(cx, window));
        cx.update_window(window.into(), |_, window, _| {
            let texts = test_support::texts(window);
            assert!(texts.iter().any(|text| text.text().contains(&host)));
            let address = window.find("link-address").bounds();
            let buttons = window.find(CANCEL).bounds();
            assert!(
                address.top() + px(40.) * scale <= buttons.top(),
                "{letter} at {scale}: a line of the address {address:?} shows above the buttons \
                 {buttons:?}"
            );
            assert!(buttons.bottom() <= px(height));
        })
        .unwrap();
    }
}

/// Shows a message with one web source at `url` and opens its Sources list.
fn show_source(cx: &mut TestAppContext, url: &str) -> WindowHandle<Root> {
    let mut state = demo_showcase_state();
    for citations in state.message_citations.values_mut() {
        citations.truncate(1);
        citations[0].url = Some(url.to_owned());
    }
    // Tall enough to show the whole cited message.
    let (handle, view, _commands) = mount_window_with_size(cx, state, size(px(1440.), px(2000.)));
    cx.update(|cx| cx.set_reduce_motion(true));
    cx.update_window(handle.into(), |_, window, cx| {
        let scroller = view.read(cx).scroller().clone();
        scroller.update(cx, |scroller, cx| {
            scroller.scroll_to_offset(
                gpui_kit::ListOffset {
                    item_ix: 1,
                    offset_in_item: px(0.),
                },
                cx,
            );
        });
        window.render_frame(cx);
        window.click("citation-pill-1", cx);
        window.render_frame(cx);
    })
    .unwrap();
    handle
}

/// The id of the only source link that the window shows.
fn source_link(window: &gpui_kit::Window) -> gpui_kit::ElementId {
    test_support::snapshots(window)
        .iter()
        .filter_map(|element| element.path().last())
        .find(|id| matches!(id, gpui_kit::ElementId::NamedInteger(name, _) if name == "citation-link"))
        .expect("the source has a link")
        .clone()
}

#[gpui_kit::test]
fn an_address_under_sources_asks_like_any_link(cx: &mut TestAppContext) {
    let url = "https://github.com@evil.example/a\u{202e}b";
    let address = "https://github.com@evil.example/a%E2%80%AEb";
    let window = show_source(cx, url);
    cx.update_window(window.into(), |_, window, cx| {
        let link = source_link(window);
        assert_eq!(
            window.find(link.clone()).label(),
            Some(format!("Open evil.example ({address})").as_str())
        );
        window.click(link, cx);
    })
    .unwrap();
    assert!(shown_text(cx, window).contains(address));
    assert_eq!(cx.opened_url(), None, "nothing opens before the answer");
    answer(cx, window, OPEN_ONCE);
    assert_eq!(cx.opened_url().as_deref(), Some(address));
}

/// Enter answers when it goes down. While it is still down it must not press the link again.
#[gpui_kit::test]
fn holding_enter_on_an_answer_does_not_use_the_link_again(cx: &mut TestAppContext) {
    let url = "https://docs.rs/once";
    let window = show_source(cx, url);
    let enter = Keystroke::parse("enter").unwrap();
    let mut presses = 0;
    loop {
        press(cx, window, "tab");
        let is_on_link = cx
            .update_window(window.into(), |_, window, cx| {
                window.render_frame(cx);
                let link = source_link(window);
                window.find(link).focused() == Some(true)
            })
            .unwrap();
        if is_on_link {
            break;
        }
        presses += 1;
        assert!(presses < 200, "the keyboard reaches the link");
    }
    press(cx, window, "enter");
    VisualTestContext::from_window(window.into(), cx).simulate_event(KeyUpEvent {
        keystroke: enter.clone(),
    });
    assert!(is_asking(cx, window));
    press(cx, window, "tab tab");
    for is_held in [false, true, true] {
        let mut window_cx = VisualTestContext::from_window(window.into(), cx);
        window_cx.simulate_event(KeyDownEvent {
            keystroke: enter.clone(),
            is_held,
            prefer_character_input: false,
        });
        assert!(!is_asking(cx, window));
        assert_eq!(cx.opened_url().as_deref(), Some(url));
    }
    let mut window_cx = VisualTestContext::from_window(window.into(), cx);
    window_cx.simulate_event(KeyUpEvent { keystroke: enter });
    assert!(!is_asking(cx, window), "the held key asked again");
}

#[gpui_kit::test]
fn a_source_with_another_scheme_is_refused(cx: &mut TestAppContext) {
    let window = show_source(cx, "file:///etc/passwd");
    cx.update_window(window.into(), |_, window, cx| {
        let link = source_link(window);
        window.click(link, cx);
    })
    .unwrap();
    assert!(!is_asking(cx, window));
    assert_eq!(cx.opened_url(), None);
    let (title, _) = cx.pending_prompt().expect("a refusal is shown");
    assert_eq!(title, "Link blocked");
}
