//! Tests of message texts, their counts and previews.

use std::sync::Arc;

use shale_core::{
    Conversation, ConversationTree, CoreEvent, DEFAULT_MODEL_ID, Message, MessageId, MessageStatus,
    ProviderKind,
};

use super::super::ShaleUiState;
use super::super::message_text::{
    MAX_CACHED_MESSAGE_TEXTS, MessageTextCounts, format_branch_preview, word_count,
};

#[test]
fn format_branch_preview_strips_markdown_syntax_and_truncates() {
    assert_eq!(
        format_branch_preview("### Variable-Height Virtualized List", 64),
        "Variable-Height Virtualized List"
    );
    assert_eq!(
        format_branch_preview(
            "> **Bold** *italic* `code` and [Shale](https://example.com)",
            64
        ),
        "Bold italic code and Shale"
    );
    assert_eq!(
        format_branch_preview("- ~~struck~~ ![diagram](img.png)\nsecond line", 64),
        "struck diagram second line"
    );
    assert_eq!(
        format_branch_preview("### Heading with a very long title", 12),
        "Heading with…"
    );
}

#[test]
fn word_count_handles_scripts_without_spaces() {
    for (text, expected) in [
        ("", 0),
        (" \n\t", 0),
        // Spaced scripts keep plain whitespace-delimited counting.
        ("Hello world, don't stop - ever.", 6),
        ("Привет мир, это тест.", 4),
        ("naïve café — déjà-vu", 4),
        ("🚀 done", 2),
        ("你好世界", 4),
        ("你好，世界。", 4),
        ("こんにちは\u{3000}カタカナー", 10),
        ("한국어 단어", 5),
        // Marks belong to the character they modify.
        ("สวัสดี", 4),
        ("น้ำ", 1),
        ("か\u{3099}", 1),
        ("\u{1112}\u{1161}\u{11AB}", 1),
        ("ｶﾞ", 1),
        // Mixed tokens count Latin and digit runs once, and punctuation never.
        ("**你好**!", 2),
        ("使用Rust（2024版）编写", 7),
    ] {
        assert_eq!(word_count(text), expected, "{text:?}");
    }
    assert_eq!(word_count(&"漢".repeat(500)), 500);
}

#[test]
fn message_text_counts_scan_only_changed_text() {
    let mut state = ShaleUiState::default();
    let conv = Conversation::new("Counts");
    let conv_id = conv.id;
    let reply = Message::assistant(
        conv_id,
        None,
        ProviderKind::OpenAiCompatible,
        "local-model",
        "你好",
        MessageStatus::Streaming,
    );
    let reply_id = reply.id;
    state.apply_core_event(CoreEvent::ConversationLoaded {
        tree: Box::new(ConversationTree::from_messages(conv, vec![reply]).expect("tree")),
    });
    let counts = |state: &ShaleUiState| {
        let tree = state.active_tree.as_ref().expect("tree");
        let content = &tree.get(reply_id).expect("reply").content;
        state.message_text_counts(reply_id, content)
    };
    let scans = |state: &ShaleUiState| state.message_text_cache.borrow().count_scans;

    for _frame in 0..10 {
        assert_eq!(
            counts(&state),
            MessageTextCounts {
                words: 2,
                tokens: 2
            }
        );
    }
    assert_eq!(scans(&state), 1);

    state.apply_core_event(CoreEvent::StreamDelta {
        conversation_id: conv_id,
        message_id: reply_id,
        text_delta: "世界".into(),
        reasoning_delta: None,
    });
    assert_eq!(scans(&state), 1, "applying a delta must not scan the reply");
    for _frame in 0..10 {
        assert_eq!(
            counts(&state),
            MessageTextCounts {
                words: 4,
                tokens: 4
            }
        );
    }
    assert_eq!(scans(&state), 2);
}

#[test]
fn message_text_cache_reuses_arc_buffers_and_bounds_entries() {
    let mut state = ShaleUiState::default();
    let conv1 = Conversation::new("Thread 1");
    let conv1_id = conv1.id;
    let u1 = Message::user(conv1_id, None, "Hello plain markdown");
    let u1_id = u1.id;
    let a1 = Message::assistant(
        conv1_id,
        Some(u1_id),
        ProviderKind::Anthropic,
        DEFAULT_MODEL_ID,
        "Initial reply",
        MessageStatus::Streaming,
    );
    let a1_id = a1.id;
    let tree1 = ConversationTree::from_messages(conv1, vec![u1, a1]).expect("tree1");

    state.apply_core_event(CoreEvent::ConversationLoaded {
        tree: Box::new(tree1),
    });

    let u1_first = {
        let msg = state
            .active_tree
            .as_ref()
            .and_then(|t| t.get(u1_id))
            .expect("u1");
        state.message_content_shared(u1_id, &msg.content)
    };
    let a1_first = {
        let msg = state
            .active_tree
            .as_ref()
            .and_then(|t| t.get(a1_id))
            .expect("a1");
        state.message_content_shared(a1_id, &msg.content)
    };
    assert_eq!(state.message_content_cache_allocations(), 2);

    // Repeated frame reads reuse the exact same Arc<str> pointer with zero allocations.
    let u1_second = {
        let msg = state
            .active_tree
            .as_ref()
            .and_then(|t| t.get(u1_id))
            .expect("u1");
        state.message_content_shared(u1_id, &msg.content)
    };
    let a1_second = {
        let msg = state
            .active_tree
            .as_ref()
            .and_then(|t| t.get(a1_id))
            .expect("a1");
        state.message_content_shared(a1_id, &msg.content)
    };
    assert!(Arc::ptr_eq(&u1_first, &u1_second));
    assert!(Arc::ptr_eq(&a1_first, &a1_second));
    assert_eq!(state.message_content_cache_allocations(), 2);

    // Reasoning-only delta must not reallocate cached content Arc<str>.
    state.apply_core_event(CoreEvent::StreamDelta {
        conversation_id: conv1_id,
        message_id: a1_id,
        text_delta: String::new(),
        reasoning_delta: Some("thinking...".into()),
    });
    let a1_after_reasoning = {
        let msg = state
            .active_tree
            .as_ref()
            .and_then(|t| t.get(a1_id))
            .expect("a1");
        state.message_content_shared(a1_id, &msg.content)
    };
    assert!(Arc::ptr_eq(&a1_first, &a1_after_reasoning));
    assert_eq!(state.message_content_cache_allocations(), 2);

    // Non-empty text delta reallocates only the streaming message; sibling stays cached.
    state.apply_core_event(CoreEvent::StreamDelta {
        conversation_id: conv1_id,
        message_id: a1_id,
        text_delta: " with more tokens.".into(),
        reasoning_delta: None,
    });
    let u1_after_delta = {
        let msg = state
            .active_tree
            .as_ref()
            .and_then(|t| t.get(u1_id))
            .expect("u1");
        state.message_content_shared(u1_id, &msg.content)
    };
    let a1_after_delta = {
        let msg = state
            .active_tree
            .as_ref()
            .and_then(|t| t.get(a1_id))
            .expect("a1");
        state.message_content_shared(a1_id, &msg.content)
    };
    assert!(Arc::ptr_eq(&u1_first, &u1_after_delta));
    assert!(!Arc::ptr_eq(&a1_first, &a1_after_delta));
    assert_eq!(a1_after_delta.as_ref(), "Initial reply with more tokens.");
    assert_eq!(state.message_content_cache_allocations(), 3);

    // Bounded eviction caps retained entries at MAX_CACHED_MESSAGE_TEXTS on long threads.
    for i in 0..(MAX_CACHED_MESSAGE_TEXTS + 32) {
        let id = MessageId::new();
        let text = format!("Plain message body {i}");
        let _ = state.message_content_shared(id, &text);
    }
    assert!(
        state.message_text_cache.borrow().entries.len() <= MAX_CACHED_MESSAGE_TEXTS,
        "message text cache must stay bounded at MAX_CACHED_MESSAGE_TEXTS"
    );

    // Switching conversations clears the cache.
    let conv2 = Conversation::new("Thread 2");
    let conv2_id = conv2.id;
    let u2 = Message::user(conv2_id, None, "Second conversation");
    let tree2 = ConversationTree::from_messages(conv2, vec![u2]).expect("tree2");
    state.apply_core_event(CoreEvent::ConversationLoaded {
        tree: Box::new(tree2),
    });
    assert!(state.message_text_cache.borrow().entries.is_empty());
}
