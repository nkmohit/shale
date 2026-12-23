//! The rule that keeps the child last viewed at each fork of a conversation.
//!
//! A conversation is changed in two places: in memory by
//! [`ConversationTree`](crate::tree::ConversationTree) and in the database by
//! `shale-store`. Both implement [`BranchChoices`] and call the functions here, so
//! they cannot disagree about which branch ‹ › returns to.
//!
//! The choices along the active path are implied by the active leaf and may be
//! missing from the record. They would be lost in two situations, and each has one
//! function that must be called **before** the change:
//!
//! * the active leaf moves, for whatever reason: [`before_active_leaf_moves`]
//! * a message is added that is not activated in the same step:
//!   [`before_message_is_added`]

use crate::ids::MessageId;
use crate::tree::IdSet;

/// Read access to the messages of one conversation and write access to its record
/// of branch choices.
pub trait BranchChoices {
    /// Error of the underlying storage.
    type Error;

    /// Parent of `id`, or `None` for a root or a message that does not exist.
    fn parent_of(&self, id: MessageId) -> Result<Option<MessageId>, Self::Error>;

    /// Whether `parent` has another child besides `child`.
    fn has_other_child(&self, parent: MessageId, child: MessageId) -> Result<bool, Self::Error>;

    /// Newest child of `parent`, which opens when no choice is recorded.
    fn newest_child(&self, parent: MessageId) -> Result<Option<MessageId>, Self::Error>;

    /// Recorded choice at `parent`.
    fn recorded_choice(&self, parent: MessageId) -> Result<Option<MessageId>, Self::Error>;

    /// Records `child` as the choice at `parent`, replacing an earlier one.
    fn record_choice(&mut self, parent: MessageId, child: MessageId) -> Result<(), Self::Error>;
}

/// Records the choices on the path to the `next` active leaf, and those on the path
/// to the `previous` one that the move would otherwise forget. Where both paths
/// pass through the same fork, `next` wins.
///
/// The walk ends at `previous` when `next` continues below it, so appending a turn
/// is `O(1)` however long the conversation is. Any other move is `O(depth)`.
pub fn before_active_leaf_moves<C: BranchChoices>(
    choices: &mut C,
    previous: Option<MessageId>,
    next: Option<MessageId>,
) -> Result<(), C::Error> {
    if previous == next {
        return Ok(());
    }

    // Parents whose choice is settled. A repeated one also ends the walk in a
    // corrupt database whose messages form a cycle.
    let mut settled = IdSet::default();

    let mut cursor = next;
    while let Some(child) = cursor {
        let Some(parent) = choices.parent_of(child)? else {
            break;
        };
        record_if_fork(choices, parent, child)?;
        if Some(parent) == previous {
            return Ok(());
        }
        if !settled.insert(parent) {
            break;
        }
        cursor = Some(parent);
    }

    let mut cursor = previous;
    while let Some(child) = cursor {
        let Some(parent) = choices.parent_of(child)? else {
            break;
        };
        // From a settled parent upwards, both paths are the same.
        if !settled.insert(parent) {
            break;
        }
        record_if_fork(choices, parent, child)?;
        if Some(parent) == next {
            break;
        }
        cursor = Some(parent);
    }
    Ok(())
}

/// Records the child that `parent` opens now, so that a new and therefore newest
/// child does not take its place unless it is activated.
///
/// When adding several messages at once, call this for all of them before adding
/// the first: a child from the same batch has never been viewed.
pub fn before_message_is_added<C: BranchChoices>(
    choices: &mut C,
    parent: MessageId,
) -> Result<(), C::Error> {
    if let Some(current) = choices.newest_child(parent)?
        && choices.recorded_choice(parent)?.is_none()
    {
        choices.record_choice(parent, current)?;
    }
    Ok(())
}

/// A parent with one child needs no record, because there is nothing to choose.
fn record_if_fork<C: BranchChoices>(
    choices: &mut C,
    parent: MessageId,
    child: MessageId,
) -> Result<(), C::Error> {
    if choices.has_other_child(parent, child)? {
        choices.record_choice(parent, child)?;
    }
    Ok(())
}
