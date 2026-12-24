//! Spend analytics price each message on its own prompt length (#516).

#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::sync::Arc;

use chrono::{DateTime, Duration, TimeZone, Utc};
use serde_json::json;
use shale_core::{
    Conversation, ConversationId, Message, MessageStatus, ProviderKind, StopReason, TokenUsage,
    ToolCallRecord,
};
use shale_store::{MemorySecretStore, Store};

fn open_store() -> (Store, ConversationId) {
    let store = Store::open_in_memory(Arc::new(MemorySecretStore::new())).unwrap();
    let conversation = Conversation::new("Long context");
    store.create_conversation(&conversation).unwrap();
    (store, conversation.id)
}

fn sol_reply(conversation: ConversationId, input_tokens: u64, output_tokens: u64) -> Message {
    let (provider, model) = (ProviderKind::OpenAi, "gpt-6.2-sol");
    reply(conversation, provider, model, input_tokens, output_tokens)
}

fn reply(
    conversation: ConversationId,
    provider: ProviderKind,
    model: &str,
    input_tokens: u64,
    output_tokens: u64,
) -> Message {
    let mut reply = Message::assistant(
        conversation,
        None,
        provider,
        model,
        "reply",
        MessageStatus::Complete,
    );
    reply.usage = Some(TokenUsage {
        input_tokens,
        output_tokens,
        ..TokenUsage::default()
    });
    reply
}

fn total_since(store: &Store, since: Option<DateTime<Utc>>) -> f64 {
    store
        .compute_cost_summary_since(since)
        .unwrap()
        .total_cost_usd
}

#[track_caller]
fn assert_usd(actual: f64, expected: f64) {
    assert!(
        (actual - expected).abs() < 1e-9,
        "got ${actual}, expected ${expected}"
    );
}

#[test]
fn messages_with_equal_token_sums_are_priced_by_their_own_prompts() {
    // Every pair sums to 544,000 input and 1,000 output tokens.
    for (first, second, expected) in [
        ((272_000, 500), (272_000, 500), 1.098),
        ((272_001, 500), (271_999, 500), 1.644502),
        ((272_001, 900), (271_999, 100), 1.646502),
    ] {
        let (store, conversation) = open_store();
        let now = Utc::now();
        let mut older = sol_reply(conversation, first.0, first.1);
        older.created_at = now - Duration::days(2);
        let mut newer = sol_reply(conversation, second.0, second.1);
        newer.created_at = now - Duration::days(1);
        store.insert_messages(&[older, newer.clone()]).unwrap();

        let summary = store.compute_cost_summary().unwrap();
        assert_eq!(summary.total_requests, 2);
        assert_eq!(summary.total_usage.input_tokens, 544_000);
        assert_eq!(summary.total_usage.output_tokens, 1_000);
        assert_usd(summary.total_cost_usd, expected);

        // A cutoff at the newer message's own timestamp keeps only that message.
        assert_usd(
            total_since(&store, Some(newer.created_at)),
            newer.estimated_cost_usd().unwrap(),
        );
    }
}

#[test]
fn stored_tool_loops_cost_the_same_as_the_message_itself() {
    let (store, conversation) = open_store();
    // Three requests of 150k tokens: each below the 272k threshold, their sum above it.
    let mut completed = sol_reply(conversation, 450_000, 3_000);
    for round in 0..2 {
        let mut call = ToolCallRecord::pending("fs", "read", json!({}));
        call.round_index = Some(round);
        completed.tool_calls.push(call);
    }
    // Stopped after its only tool round, so its usage is one 300k-token prompt.
    let mut stopped = sol_reply(conversation, 300_000, 1_000);
    stopped.status = MessageStatus::Cancelled;
    stopped.tool_calls = vec![ToolCallRecord::pending("fs", "read", json!({}))];
    // Ended by a safety filter in the answer after its only tool round: two 200k-token prompts.
    let mut filtered = sol_reply(conversation, 400_000, 1_000);
    filtered.status = MessageStatus::EndedEarly(StopReason::ContentFilter {
        provider_reason: "content_filter".into(),
    });
    filtered.tool_calls = vec![ToolCallRecord::pending("fs", "read", json!({}))];
    // A long single request without tools.
    let plain = sol_reply(conversation, 500_000, 4_000);

    let expected = [0.93, 1.215, 0.81, 2.06];
    for (message, usd) in [&completed, &stopped, &filtered, &plain]
        .into_iter()
        .zip(expected)
    {
        assert_usd(message.estimated_cost_usd().unwrap(), usd);
    }
    store
        .insert_messages(&[completed, stopped, filtered, plain])
        .unwrap();
    assert_usd(total_since(&store, None), expected.iter().sum());

    // The spend stays when the chat is deleted.
    store.delete_conversation(conversation).unwrap();
    assert_usd(total_since(&store, None), expected.iter().sum());
}

/// One summary and one deletion price every message by its own date and prompt length:
/// Gemini Carbon doubles on 2026-12-01, and GPT-6.2 Sol costs more above 272k tokens.
#[test]
fn date_and_prompt_length_both_decide_the_stored_price() {
    let (store, conversation) = open_store();
    let change = Utc.with_ymd_and_hms(2026, 12, 1, 0, 0, 0).unwrap();
    let before = change - Duration::microseconds(1);
    let mut messages = Vec::new();
    let mut expected = 0.0;
    for (provider, model, input_tokens, created_at, usd) in [
        (
            ProviderKind::Google,
            "gemini-4-carbon",
            1_000_000,
            before,
            2.10,
        ),
        (
            ProviderKind::Google,
            "gemini-4-carbon",
            1_000_000,
            change,
            4.20,
        ),
        (ProviderKind::OpenAi, "gpt-6.2-sol", 272_000, before, 0.644),
        (
            ProviderKind::OpenAi,
            "gpt-6.2-sol",
            272_001,
            before,
            1.238004,
        ),
        (ProviderKind::OpenAi, "gpt-6.2-sol", 272_000, change, 0.644),
        (
            ProviderKind::OpenAi,
            "gpt-6.2-sol",
            272_001,
            change,
            1.238004,
        ),
    ] {
        let mut message = reply(conversation, provider, model, input_tokens, 10_000);
        message.created_at = created_at;
        assert_usd(message.estimated_cost_usd().unwrap(), usd);
        messages.push(message);
        expected += usd;
    }
    store.insert_messages(&messages).unwrap();

    assert_usd(total_since(&store, None), expected);
    assert_usd(total_since(&store, Some(change)), 4.20 + 0.644 + 1.238004);
    store.delete_conversation(conversation).unwrap();
    assert_usd(total_since(&store, None), expected);
}
