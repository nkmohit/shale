//! Regression tests for issue #543: branch choices below an inactive branch
//! must survive rebuilding a [`ConversationTree`] from its messages.

use chrono::{DateTime, Duration, TimeZone, Utc};
use shale_core::{
    Conversation, ConversationId, ConversationTree, Message, MessageId, MessageStatus, ProviderKind,
};

struct BranchedTree {
    tree: ConversationTree,
    a1: MessageId,
    a1_regenerated: MessageId,
    u2a: MessageId,
    a2a: MessageId,
    a2b: MessageId,
}

fn at(seconds: i64) -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap() + Duration::seconds(seconds)
}

fn user(conv: ConversationId, parent: Option<MessageId>, text: &str, seconds: i64) -> Message {
    let mut msg = Message::user(conv, parent, text);
    msg.created_at = at(seconds);
    msg
}

fn assistant(conv: ConversationId, parent: MessageId, text: &str, seconds: i64) -> Message {
    let mut msg = Message::assistant(
        conv,
        Some(parent),
        ProviderKind::OpenAi,
        "gpt-4.1",
        text,
        MessageStatus::Complete,
    );
    msg.created_at = at(seconds);
    msg
}

/// Builds the tree from the issue: the user edits U2a into U2b, goes back to
/// U2a, then regenerates A1 so that the whole U2 fork is off the active path.
fn branched_tree() -> BranchedTree {
    let mut tree = ConversationTree::new(Conversation::new("Branches"));
    let conv = tree.conversation().id;
    let u1 = tree.insert_message(user(conv, None, "u1", 0)).unwrap();
    let a1 = tree.insert_message(assistant(conv, u1, "a1", 1)).unwrap();
    let u2a = tree.insert_message(user(conv, Some(a1), "u2a", 2)).unwrap();
    let a2a = tree.insert_message(assistant(conv, u2a, "a2a", 3)).unwrap();
    let u2b = tree.insert_message(user(conv, Some(a1), "u2b", 4)).unwrap();
    let a2b = tree.insert_message(assistant(conv, u2b, "a2b", 5)).unwrap();
    assert_eq!(tree.switch_sibling(u2b, -1).unwrap(), a2a);
    let a1_regenerated = tree
        .insert_message(assistant(conv, u1, "a1 regenerated", 6))
        .unwrap();
    BranchedTree {
        tree,
        a1,
        a1_regenerated,
        u2a,
        a2a,
        a2b,
    }
}

fn rebuild(tree: &ConversationTree) -> ConversationTree {
    ConversationTree::from_messages(
        tree.conversation().clone(),
        tree.all_messages().cloned().collect(),
    )
    .unwrap()
}

#[test]
fn branch_choices_off_the_active_path_survive_a_rebuild() {
    let BranchedTree {
        tree,
        a1_regenerated,
        a2a,
        ..
    } = branched_tree();

    let mut reloaded = rebuild(&tree);
    reloaded.restore_branch_choices(tree.branch_choices());

    assert_eq!(
        reloaded, tree,
        "a rebuilt tree must equal the one it was saved from"
    );
    assert_eq!(reloaded.switch_sibling(a1_regenerated, -1).unwrap(), a2a);
}

#[test]
fn restoring_ignores_stale_choices_and_never_overrides_the_active_path() {
    let BranchedTree {
        mut tree,
        a1,
        a1_regenerated,
        u2a,
        a2a,
        a2b,
    } = branched_tree();
    assert_eq!(tree.switch_sibling(a1_regenerated, -1).unwrap(), a2a);

    let u2b = tree.get(a2b).unwrap().parent_id.unwrap();
    let mut reloaded = rebuild(&tree);
    reloaded.restore_branch_choices([
        // Contradicts the active path, which runs through U2a.
        (a1, u2b),
        // Not a direct child of the named parent.
        (u2a, a2b),
        // Messages that are not in this conversation.
        (MessageId::new(), MessageId::new()),
        (a1_regenerated, MessageId::new()),
    ]);

    assert_eq!(reloaded, tree);
    assert_eq!(reloaded.switch_to_branch(a1).unwrap(), a2a);
}
