//! Regression tests for issue #556: message order must survive a system clock
//! that moves backwards.

#![allow(clippy::expect_used, clippy::unwrap_used)]

use chrono::{DateTime, Duration, TimeZone, Utc};
use shale_core::{
    Conversation, ConversationId, ConversationTree, Message, MessageId, MessageStatus,
    ProviderKind, TokenUsage, estimate_cost_for_model,
};

fn correct_time() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 6, 1, 12, 0, 0).unwrap()
}

fn reply_at(
    conversation_id: ConversationId,
    parent: MessageId,
    text: &str,
    created_at: DateTime<Utc>,
) -> Message {
    let mut reply = Message::assistant(
        conversation_id,
        Some(parent),
        ProviderKind::OpenAi,
        "gpt-4.1",
        text,
        MessageStatus::Complete,
    );
    reply.created_at = created_at;
    reply
}

/// A prompt and one reply, both written while the clock was three hours fast.
fn chat_from_fast_clock() -> (ConversationTree, MessageId, MessageId) {
    let fast = correct_time() + Duration::hours(3);
    let conversation = Conversation::new("Clock jump");
    let conversation_id = conversation.id;
    let mut tree = ConversationTree::new(conversation);
    let mut prompt = Message::user(conversation_id, None, "Prompt");
    prompt.created_at = fast;
    let prompt_id = tree.insert_new_message(prompt).unwrap().id;
    let old_reply = reply_at(
        conversation_id,
        prompt_id,
        "Old",
        fast + Duration::seconds(5),
    );
    let old_reply_id = tree.insert_new_message(old_reply).unwrap().id;
    (tree, prompt_id, old_reply_id)
}

fn reload(tree: &ConversationTree) -> ConversationTree {
    ConversationTree::from_messages(
        tree.conversation().clone(),
        tree.all_messages().cloned().collect(),
    )
    .unwrap()
}

#[test]
fn reply_written_after_clock_correction_is_the_last_sibling() {
    let (mut tree, prompt_id, old_reply_id) = chat_from_fast_clock();
    let conversation_id = tree.conversation().id;

    let regenerated = reply_at(conversation_id, prompt_id, "New", correct_time());
    let stored = tree.insert_new_message(regenerated).unwrap();

    let expected = (1, 2, vec![old_reply_id, stored.id]);
    assert_eq!(tree.siblings(stored.id), expected);
    assert_eq!(tree.get(stored.id), Some(&stored));
    assert_eq!(reload(&tree).siblings(stored.id), expected);
    // Only the order inside the conversation is protected from the old timestamps.
    assert_eq!(tree.conversation().updated_at, correct_time());

    // With no remembered branch, the fallback must descend into the newest reply.
    let mut reloaded = reload(&tree);
    reloaded.conversation_mut().active_leaf = Some(prompt_id);
    let mut reloaded = reload(&reloaded);
    assert_eq!(reloaded.switch_to_branch(prompt_id).unwrap(), stored.id);
}

#[test]
fn edit_after_clock_correction_is_the_last_sibling() {
    let conversation = Conversation::new("Edit");
    let conversation_id = conversation.id;
    let mut tree = ConversationTree::new(conversation);
    let mut prompt = Message::user(conversation_id, None, "Prompt");
    prompt.created_at = Utc::now() + Duration::hours(3);
    let prompt_id = tree.insert_message(prompt).unwrap();

    let edited_id = tree
        .edit_and_branch(prompt_id, "Edited".into(), Vec::new())
        .unwrap();

    assert_eq!(tree.children_of(None), &[prompt_id, edited_id]);
    assert_eq!(reload(&tree).children_of(None), &[prompt_id, edited_id]);
}

#[test]
fn siblings_written_in_the_same_microsecond_keep_their_order_in_storage() {
    let (mut tree, prompt_id, _) = chat_from_fast_clock();
    let conversation_id = tree.conversation().id;
    let base = correct_time() + Duration::hours(4);

    // The first id sorts after the second, so a timestamp tie would swap them.
    let mut first = reply_at(
        conversation_id,
        prompt_id,
        "First",
        base + Duration::nanoseconds(100),
    );
    first.id = MessageId::from_uuid(uuid::Uuid::from_u128(u128::MAX));
    let mut second = reply_at(
        conversation_id,
        prompt_id,
        "Second",
        base + Duration::nanoseconds(900),
    );
    second.id = MessageId::from_uuid(uuid::Uuid::from_u128(1));

    let first = tree.insert_new_message(first).unwrap();
    let second = tree.insert_new_message(second).unwrap();
    assert!(first.created_at.timestamp_micros() < second.created_at.timestamp_micros());
}

#[test]
fn message_from_a_steady_clock_keeps_its_own_timestamp() {
    let (mut tree, prompt_id, _) = chat_from_fast_clock();
    let conversation_id = tree.conversation().id;
    let later = correct_time() + Duration::hours(5);
    let stored = tree
        .insert_new_message(reply_at(conversation_id, prompt_id, "Later", later))
        .unwrap();
    assert_eq!(stored.created_at, later);
}

#[test]
fn fork_of_a_path_with_a_clock_jump_is_in_path_order() {
    let (mut tree, prompt_id, old_reply_id) = chat_from_fast_clock();
    let conversation_id = tree.conversation().id;
    // `insert_message` keeps the raw time, like a row saved before this fix.
    let follow_up = reply_at(conversation_id, old_reply_id, "Follow-up", correct_time());
    let follow_up_id = tree.insert_message(follow_up).unwrap();
    assert_eq!(tree.active_path(follow_up_id)[0].id, prompt_id);

    let before = Utc::now();
    let fork = tree.fork_from(follow_up_id, "Fork").unwrap();
    let times: Vec<_> = fork
        .current_active_path()
        .iter()
        .map(|m| m.created_at)
        .collect();
    assert_eq!(times.len(), 3);
    assert!(times.is_sorted_by(|a, b| a < b), "{times:?}");
    let updated_at = fork.conversation().updated_at;
    assert!(updated_at >= before && updated_at <= Utc::now());
}

#[test]
fn clamping_future_timestamps_keeps_order_and_leaves_the_past_alone() {
    let now = correct_time();
    let conversation = Conversation::new("Import");
    let conversation_id = conversation.id;
    let mut tree = ConversationTree::new(conversation);
    let mut prompt = Message::user(conversation_id, None, "Past");
    prompt.created_at = now - Duration::days(1);
    let prompt_id = tree.insert_message(prompt).unwrap();
    for hours in [1, 2, 3] {
        let reply = reply_at(
            conversation_id,
            prompt_id,
            "Future",
            now + Duration::hours(hours),
        );
        tree.insert_message(reply).unwrap();
    }
    tree.conversation_mut().updated_at = now + Duration::hours(3);
    let order = tree.children_of(Some(prompt_id)).to_vec();

    tree.clamp_future_timestamps(now);

    assert!(tree.all_messages().all(|m| m.created_at <= now));
    assert_eq!(
        tree.get(prompt_id).unwrap().created_at,
        now - Duration::days(1)
    );
    assert_eq!(tree.conversation().updated_at, now);
    assert_eq!(reload(&tree).children_of(Some(prompt_id)), order);
}

/// Every announced price change is behind a message dated ten years ahead, but the reply
/// is written today and must cost what it costs today.
#[test]
fn reply_stamped_in_the_future_is_priced_at_the_rates_of_today() {
    let usage = TokenUsage {
        input_tokens: 1_000_000,
        output_tokens: 1_000_000,
        ..TokenUsage::default()
    };
    let conversation = Conversation::new("Year ahead");
    let conversation_id = conversation.id;
    let mut tree = ConversationTree::new(conversation);
    let mut prompt = Message::user(conversation_id, None, "Prompt");
    prompt.created_at = Utc::now() + Duration::days(3650);
    let prompt_id = tree.insert_message(prompt).unwrap();

    let mut reply = reply_at(conversation_id, prompt_id, "Reply", Utc::now());
    reply.provider_id = Some(ProviderKind::Google);
    reply.model_id = Some("gemini-3.8-flash".into());
    reply.usage = Some(usage);
    let reply = tree.insert_new_message(reply).unwrap();
    assert!(reply.created_at > Utc::now());

    let today = estimate_cost_for_model(ProviderKind::Google, "gemini-3.8-flash", &usage);
    assert!(today.is_some());
    assert_eq!(reply.estimated_cost_usd(), today);
}
