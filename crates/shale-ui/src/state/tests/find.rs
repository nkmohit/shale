//! Tests of the search in the open chat.

use shale_core::{
    Conversation, ConversationId, ConversationTree, CoreEvent, DEFAULT_MODEL_ID, Message,
    MessageId, MessageStatus, ProviderKind,
};

use super::super::ShaleUiState;
use super::super::find::{InChatFindField, find_case_insensitive_ranges};

use super::window_state;

#[test]
fn find_case_insensitive_ranges_counts_multiple_occurrences_and_handles_unicode() {
    let text = "Verified once, VERIFIED twice, verified thrice.";
    let ranges = find_case_insensitive_ranges(text, "verified");
    assert_eq!(ranges.len(), 3);
    let slices: Vec<&str> = ranges.iter().map(|r| &text[r.clone()]).collect();
    assert_eq!(slices, vec!["Verified", "VERIFIED", "verified"]);

    // Non-overlapping matches
    assert_eq!(find_case_insensitive_ranges("aaaa", "aa"), vec![0..2, 2..4]);

    // Unicode case-folding that changes UTF-8 byte length ('İ' = 2 bytes -> "i\u{307}" = 3 bytes)
    let unicode = "İstanbul café ÉCLAIR — istanbul";
    let ist_ranges = find_case_insensitive_ranges(unicode, "istanbul");
    // Lowercase of 'İ' is "i\u{307}", so ASCII "istanbul" matches the second occurrence cleanly
    // and every returned range must be a valid UTF-8 boundary.
    assert_eq!(ist_ranges.len(), 1);
    assert_eq!(&unicode[ist_ranges[0].clone()], "istanbul");

    let ist_dotted = find_case_insensitive_ranges(unicode, "İSTANBUL");
    assert_eq!(ist_dotted.len(), 1);
    assert_eq!(&unicode[ist_dotted[0].clone()], "İstanbul");

    let eclair = find_case_insensitive_ranges(unicode, "éclair");
    assert_eq!(eclair.len(), 1);
    assert_eq!(&unicode[eclair[0].clone()], "ÉCLAIR");

    // Empty / whitespace query produces no matches
    assert!(find_case_insensitive_ranges(text, "   ").is_empty());
}

#[test]
fn recompute_in_chat_find_matches_counts_every_occurrence_across_messages_and_reasoning() {
    let conv = Conversation::new("Find occurrence count test");
    let conv_id = conv.id;
    let m0 = Message::user(
        conv_id,
        None,
        "First verified item and second VERIFIED item.",
    );
    let mut m1 = Message::assistant(
        conv_id,
        Some(m0.id),
        ProviderKind::Anthropic,
        DEFAULT_MODEL_ID,
        "Body verified #1, verified #2, and VERIFIED #3.",
        MessageStatus::Complete,
    );
    m1.reasoning = Some("Thought step: verified in reasoning.".into());
    let m2 = Message::user(conv_id, Some(m1.id), "Final verified check.");

    let m0_id = m0.id;
    let m1_id = m1.id;
    let tree =
        ConversationTree::from_messages(conv, vec![m0, m1, m2]).expect("valid conversation tree");

    let mut state = ShaleUiState {
        active_tree: Some(tree),
        in_chat_find_open: true,
        in_chat_find_query: "verified".into(),
        ..ShaleUiState::default()
    };
    state.recompute_in_chat_find_matches();

    // 2 (m0 content) + 1 (m1 reasoning) + 3 (m1 content) + 1 (m2 content) = 7 occurrences across 3 messages
    assert_eq!(state.in_chat_find_matches.len(), 7);
    assert_eq!(state.in_chat_find_matched_rows, vec![0, 1, 2]);
    assert_eq!(
        state.in_chat_find_matches_by_message.get(&m0_id),
        Some(&(0..2))
    );
    assert_eq!(
        state.in_chat_find_matches_by_message.get(&m1_id),
        Some(&(2..6))
    );
    assert_eq!(state.in_chat_find_current, 0);
    assert_eq!(state.highlighted_message_id, Some(m0_id));

    assert_eq!(state.in_chat_find_matches[0].row_ix, 0);
    assert_eq!(
        state.in_chat_find_matches[0].field,
        InChatFindField::Content
    );
    assert_eq!(state.in_chat_find_matches[1].row_ix, 0);
    assert_eq!(
        state.in_chat_find_matches[1].field,
        InChatFindField::Content
    );
    assert!(state.in_chat_find_matches[0].end <= state.in_chat_find_matches[1].start);

    assert_eq!(state.in_chat_find_matches[2].row_ix, 1);
    assert_eq!(
        state.in_chat_find_matches[2].field,
        InChatFindField::Reasoning
    );
    assert_eq!(state.in_chat_find_matches[3].row_ix, 1);
    assert_eq!(
        state.in_chat_find_matches[3].field,
        InChatFindField::Content
    );
    assert_eq!(state.in_chat_find_matches[4].row_ix, 1);
    assert_eq!(state.in_chat_find_matches[5].row_ix, 1);
    assert_eq!(state.in_chat_find_matches[6].row_ix, 2);

    let m1_reasoning = state.in_chat_find_matches_for_message(m1_id, InChatFindField::Reasoning);
    assert_eq!(m1_reasoning.len(), 1);
    assert_eq!(m1_reasoning[0].0, 2);

    let m1_content = state.in_chat_find_matches_for_message(m1_id, InChatFindField::Content);
    assert_eq!(m1_content.len(), 3);
    assert_eq!(
        m1_content.iter().map(|(ix, _)| *ix).collect::<Vec<_>>(),
        vec![3, 4, 5]
    );
}

#[test]
fn find_case_insensitive_ranges_matches_greek_final_sigma_and_non_ascii_fast_path() {
    // Uppercase Greek "ΟΔΟΣ" must match both "ΟΔΟΣ" and lowercase final-sigma "οδος"
    let greek = "ΟΔΟΣ και οδος και Οδος";
    let upper_query = find_case_insensitive_ranges(greek, "ΟΔΟΣ");
    let upper_slices: Vec<&str> = upper_query.iter().map(|r| &greek[r.clone()]).collect();
    assert_eq!(upper_slices, vec!["ΟΔΟΣ", "οδος", "Οδος"]);

    let lower_query = find_case_insensitive_ranges(greek, "οδος");
    let lower_slices: Vec<&str> = lower_query.iter().map(|r| &greek[r.clone()]).collect();
    assert_eq!(lower_slices, vec!["ΟΔΟΣ", "οδος", "Οδος"]);

    // Exact self-match on "ΟΔΟΣ"
    assert_eq!(
        find_case_insensitive_ranges("ΟΔΟΣ", "ΟΔΟΣ"),
        vec![0.."ΟΔΟΣ".len()]
    );
    assert_eq!(
        find_case_insensitive_ranges("οδος", "ΟΔΟΣ"),
        vec![0.."οδος".len()]
    );

    // Common LLM non-ASCII punctuation & emoji (1:1 same-byte-length fast path, no byte_map)
    let llm_text = "Here’s a summary — Verified 🦀 and VERIFIED…";
    let llm_ranges = find_case_insensitive_ranges(llm_text, "verified");
    let llm_slices: Vec<&str> = llm_ranges.iter().map(|r| &llm_text[r.clone()]).collect();
    assert_eq!(llm_slices, vec!["Verified", "VERIFIED"]);
}

/// Chat with one finished exchange and a reply that is about to stream.
fn chat_with_streaming_reply() -> (ShaleUiState, ConversationId, MessageId) {
    let conversation = Conversation::new("Find");
    let conversation_id = conversation.id;
    let mut tree = ConversationTree::new(conversation);
    let mut parent = None;
    for text in ["foo and foo", "Foo again"] {
        parent = Some(
            tree.insert_message(Message::user(conversation_id, parent, text))
                .unwrap(),
        );
    }
    let mut state = window_state();
    state.active_tree = Some(tree);
    state.rebuild_active_path_cache();
    state.in_chat_find_open = true;
    state.in_chat_find_query = "foo".into();
    state.recompute_in_chat_find_matches();
    state.in_chat_find_current = 2;

    let reply = Message::assistant(
        conversation_id,
        parent,
        ProviderKind::OpenAi,
        "gpt-4.1",
        "",
        MessageStatus::Streaming,
    );
    let reply_id = reply.id;
    state.apply_core_event(CoreEvent::MessageAdded {
        conversation_id,
        message: Box::new(reply),
    });
    (state, conversation_id, reply_id)
}

#[test]
fn find_in_chat_follows_a_streaming_reply_and_keeps_the_chosen_match() {
    let (mut state, conversation_id, reply_id) = chat_with_streaming_reply();
    let chosen = state.current_in_chat_find_match();
    assert_eq!(state.in_chat_find_matches.len(), 3);

    // Matches split between deltas, in either field, in text of any byte length.
    for (text, reasoning) in [
        ("", Some("thinking fo")),
        ("A f", Some("o, foofo")),
        ("oo é f\u{212a} fO", Some("o")),
        ("O. fooo", None),
        ("oo", None),
        ("foo", Some(" foo")),
    ] {
        state.apply_core_event(CoreEvent::StreamDelta {
            conversation_id,
            message_id: reply_id,
            text_delta: text.into(),
            reasoning_delta: reasoning.map(Into::into),
        });
        // Same result as searching the whole chat again.
        let mut searched_again = state.clone();
        searched_again.recompute_in_chat_find_matches();
        assert_eq!(
            state.in_chat_find_matches,
            searched_again.in_chat_find_matches
        );
        assert_eq!(
            state.in_chat_find_matches_by_message,
            searched_again.in_chat_find_matches_by_message
        );
        assert_eq!(
            state.in_chat_find_matched_rows,
            searched_again.in_chat_find_matched_rows
        );
        assert_eq!(state.current_in_chat_find_match(), chosen);
    }
    assert!(state.in_chat_find_matches.len() > 3);
    for field in [InChatFindField::Reasoning, InChatFindField::Content] {
        assert!(
            !state
                .in_chat_find_matches_for_message(reply_id, field)
                .is_empty()
        );
    }
}

#[test]
fn find_in_chat_keeps_the_chosen_match_when_an_earlier_reply_grows() {
    let (mut state, conversation_id, reply_id) = chat_with_streaming_reply();
    let follow_up = Message::user(conversation_id, Some(reply_id), "foo last");
    let follow_up_id = follow_up.id;
    state.apply_core_event(CoreEvent::MessageAdded {
        conversation_id,
        message: Box::new(follow_up),
    });
    assert_eq!(state.in_chat_find_matches.len(), 4);
    state.in_chat_find_current = 3;

    state.apply_core_event(CoreEvent::StreamDelta {
        conversation_id,
        message_id: reply_id,
        text_delta: "foo foo".into(),
        reasoning_delta: None,
    });
    assert_eq!(state.in_chat_find_current, 5);
    let chosen = state.current_in_chat_find_match().expect("chosen match");
    assert_eq!(chosen.message_id, follow_up_id);
    assert_eq!(
        state.in_chat_find_matches_for_message(follow_up_id, InChatFindField::Content),
        [(5, 0..3)]
    );
}

#[test]
fn recompute_in_chat_find_matches_scans_tool_call_text_in_reading_order() {
    use shale_core::{ToolApprovalState, ToolCallOutput, ToolCallRecord};

    let conv = Conversation::new("Tool Find");
    let mut msg = Message::assistant(
        conv.id,
        None,
        ProviderKind::Anthropic,
        DEFAULT_MODEL_ID,
        "Body mentions ECONNREFUSED last.",
        MessageStatus::Complete,
    );
    msg.reasoning = Some("Thought mentions ECONNREFUSED first.".into());
    let mut tc = ToolCallRecord::pending(
        "postgres-mcp",
        "diagnose_econnrefused",
        serde_json::json!({ "expected_error": "ECONNREFUSED" }),
    );
    tc.approval = ToolApprovalState::Approved;
    tc.output = Some(ToolCallOutput {
        content: "dial tcp: ECONNREFUSED".into(),
        is_error: true,
        structured_content: None,
        parts: Vec::new(),
    });
    let tc_id = tc.id;
    let msg_id = msg.id;
    msg.tool_calls.push(tc);

    let tree = ConversationTree::from_messages(conv, vec![msg]).expect("valid tree");
    let mut state = ShaleUiState {
        active_tree: Some(tree),
        in_chat_find_open: true,
        in_chat_find_query: "econnrefused".into(),
        ..ShaleUiState::default()
    };
    state.recompute_in_chat_find_matches();

    let fields: Vec<InChatFindField> = state.in_chat_find_matches.iter().map(|m| m.field).collect();
    assert_eq!(
        fields,
        vec![
            InChatFindField::Reasoning,
            InChatFindField::ToolName(tc_id),
            InChatFindField::ToolArguments(tc_id),
            InChatFindField::ToolOutput(tc_id),
            InChatFindField::Content,
        ]
    );
    let output_hits =
        state.in_chat_find_matches_for_message(msg_id, InChatFindField::ToolOutput(tc_id));
    assert_eq!(output_hits.len(), 1);
    assert_eq!(output_hits[0].0, 3);
}
