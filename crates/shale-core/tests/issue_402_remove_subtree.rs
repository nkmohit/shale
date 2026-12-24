//! Regression tests for issue #402: removing a message together with the branch below it.

#![allow(clippy::expect_used, clippy::unwrap_used)]

use chrono::{Duration, Utc};
use shale_core::{Conversation, ConversationTree, CoreError, Message, MessageId};

/// Builds messages with increasing timestamps so sibling order is deterministic.
struct Builder {
    tree: ConversationTree,
    step: i64,
}

impl Builder {
    fn new() -> Self {
        Self {
            tree: ConversationTree::new(Conversation::new("Remove subtree")),
            step: 0,
        }
    }

    fn add(&mut self, parent: Option<MessageId>) -> MessageId {
        self.step += 1;
        let mut msg = Message::user(
            self.tree.conversation().id,
            parent,
            format!("message {}", self.step),
        );
        msg.created_at = Utc::now() + Duration::seconds(self.step);
        self.tree.insert_message(msg).expect("insert message")
    }
}

fn leaf(tree: &ConversationTree) -> Option<MessageId> {
    tree.conversation().active_leaf
}

#[test]
fn removing_the_active_branch_falls_back_to_a_sibling_and_renumbers() {
    let mut b = Builder::new();
    let root = b.add(None);
    let first = b.add(Some(root));
    let second = b.add(Some(root));
    let second_reply = b.add(Some(second));
    let third = b.add(Some(root));
    let third_reply = b.add(Some(third));
    let mut tree = b.tree;
    assert_eq!(leaf(&tree), Some(third_reply));

    // Active leaf is below the removed node: previous sibling, down to its leaf.
    assert_eq!(
        tree.remove_subtree(third).expect("remove third"),
        vec![third, third_reply]
    );
    assert_eq!(leaf(&tree), Some(second_reply));
    assert_eq!(tree.siblings(second), (1, 2, vec![first, second]));

    // Removing the first sibling falls forward to the next one.
    tree.switch_to_branch(first).expect("activate first");
    tree.remove_subtree(first).expect("remove first");
    assert_eq!(leaf(&tree), Some(second_reply));
    assert_eq!(tree.siblings(second), (0, 1, vec![second]));

    // No sibling left: the parent becomes the leaf.
    tree.remove_subtree(second).expect("remove second");
    assert_eq!(leaf(&tree), Some(root));
    assert!(tree.children_of(Some(root)).is_empty());

    // Removing the only root empties the conversation.
    tree.remove_subtree(root).expect("remove root");
    assert_eq!(leaf(&tree), None);
    assert!(tree.is_empty());
    assert!(tree.children_of(None).is_empty());
}

#[test]
fn removing_an_inactive_branch_keeps_the_leaf_and_repairs_the_preferred_child() {
    let mut b = Builder::new();
    let root_a = b.add(None);
    let a1 = b.add(Some(root_a));
    let a2 = b.add(Some(root_a));
    let a3 = b.add(Some(root_a));
    let root_b = b.add(None);
    let mut tree = b.tree;

    // `root_a` remembers `a2`, then the user moves to the other root.
    tree.switch_to_branch(a2).expect("visit a2");
    tree.switch_to_branch(root_b).expect("visit root b");

    tree.remove_subtree(a2).expect("remove a2");
    assert_eq!(leaf(&tree), Some(root_b), "inactive removal keeps the leaf");
    assert_eq!(tree.siblings(a3), (1, 2, vec![a1, a3]));

    // Returning to `root_a` opens the branch next to the removed one, not a dangling id.
    assert_eq!(tree.switch_to_branch(root_a).expect("return"), a1);
}

#[test]
fn removing_an_unknown_message_changes_nothing() {
    let mut b = Builder::new();
    b.add(None);
    let before = b.tree.clone();
    let missing = MessageId::new();
    assert!(matches!(
        b.tree.remove_subtree(missing),
        Err(CoreError::MessageNotFound(id)) if id == missing
    ));
    assert_eq!(b.tree, before);
}

#[test]
fn removing_a_deep_thread_does_not_recurse() {
    let mut b = Builder::new();
    let root = b.add(None);
    let child = b.add(Some(root));
    let mut parent = child;
    for _ in 0..20_000 {
        parent = b.add(Some(parent));
    }
    assert_eq!(b.tree.subtree_ids(child).len(), 20_001);
    assert_eq!(b.tree.remove_subtree(child).expect("remove").len(), 20_001);
    assert_eq!(leaf(&b.tree), Some(root));
}
