//! Transactional persistence and ID remapping for materialized conversation trees.

use std::collections::{HashMap, HashSet};

use chrono::Utc;
use rusqlite::OptionalExtension;
use shale_core::{
    Conversation, ConversationId, ConversationTree, Message, MessageId, MessageStatus, ReplyRating,
};

use crate::embedded_document::conversation_warning;
use crate::error::StoreResult;
use crate::export::redact_private_details;
use crate::import_chatgpt::extend_active_path_to_leaf;
use crate::repo::{
    advance_conversation_tx, conversation_exists_tx, extend_active_branch_tx,
    imported_conversation_exists_tx, imported_message_exists_tx, insert_branch_choices_tx,
    insert_conversation_tx, insert_message_rating_tx, insert_message_without_spend_tx,
    is_local_chat_tx, keep_branch_choices_before_insert_tx, set_local_only_tx,
};

use super::common::{derive_uuid, format_namespace};
use super::types::{ImportReport, ImportSourceFormat};

/// What happened to entries that were not simply added, counted so that the user gets
/// one line for each kind instead of one for each entry.
#[derive(Default)]
pub(crate) struct PersistNotes {
    pub(crate) already_stored: u64,
    cancelled: u64,
    differing: u64,
    /// Where to put the messages of a chat for a caller that writes them itself, in
    /// several short transactions. Each one comes after its parent.
    pub(crate) unwritten: Option<Vec<Message>>,
    /// Where a stored chat goes once all of `unwritten` is there.
    pub(crate) merged_position: Option<MergedPosition>,
}

/// The place a stored chat takes after messages were added to it.
pub(crate) struct MergedPosition {
    conversation: Conversation,
    /// Every message of the file with its parent, sorted by time, under the stored ids.
    messages: Vec<(Option<MessageId>, MessageId)>,
    /// Those that were stored before.
    stored: HashSet<MessageId>,
}

impl MergedPosition {
    pub(crate) fn apply(&self, tx: &rusqlite::Transaction<'_>) -> StoreResult<()> {
        advance_conversation_tx(tx, &self.conversation)?;
        extend_active_branch_tx(tx, self.conversation.id, &self.messages, &self.stored)
    }
}

impl PersistNotes {
    pub(crate) fn add_to(&self, report: &mut ImportReport) {
        let counted = |count: u64, one: &str, many: &str| {
            format!("{count} {}", if count == 1 { one } else { many })
        };
        if self.already_stored > 0 {
            report.push_leading_warning(format!(
                "skipped {}: already in Shale, with nothing new in the file",
                counted(self.already_stored, "chat", "chats")
            ));
        }
        if self.differing > 0 {
            report.push_leading_warning(format!(
                "kept the stored text of {} that the file has in another version; a reply that \
                 was cut off when it was first imported stays cut off",
                counted(self.differing, "message", "messages")
            ));
        }
        if self.cancelled > 0 {
            report.push_leading_warning(format!(
                "{} cut off in the file, because the export was made during generation; \
                 imported as cancelled",
                counted(self.cancelled, "reply is", "replies are")
            ));
        }
    }
}

/// Conversation title for a warning, shortened because a file can hold any length.
pub(crate) fn quoted_title(full_title: &str) -> String {
    format!("\"{}\"", shortened(full_title))
}

/// Text from the file for a warning, cut after its first characters.
pub(super) fn shortened(text: &str) -> String {
    const MAX_CHARS: usize = 60;
    let mut short: String = text.chars().take(MAX_CHARS).collect();
    if short.len() < text.len() {
        short.push('…');
    }
    short
}

/// Stores the chat `tree`. Of its parameters, only [`shale_core::ModelParams::local_only`]
/// counts. An import never removes that from a chat that is here already.
pub(crate) fn persist_tree_tx(
    tx: &rusqlite::Transaction<'_>,
    format: ImportSourceFormat,
    mut tree: ConversationTree,
    warnings: Vec<String>,
    skip_existing: bool,
    report: &mut ImportReport,
    notes: &mut PersistNotes,
) -> StoreResult<()> {
    let cancelled = cancel_in_progress_messages(&mut tree);
    // Before the merge into an existing chat, which returns early below.
    tree.clamp_future_timestamps(Utc::now());
    extend_active_path_to_leaf(&mut tree)?;
    let orig_conv_id = tree.conversation().id;
    let exists = imported_conversation_exists_tx(tx, orig_conv_id)?;
    if exists && skip_existing {
        if format == ImportSourceFormat::ShaleJson {
            return merge_new_messages_tx(tx, &tree, &cancelled, report, notes);
        }
        report.skipped += 1;
        notes.already_stored += 1;
        return Ok(());
    }
    let mut message_ids = HashSet::with_capacity(tree.len());
    let mut has_own_ids = !orig_conv_id.is_foreign();
    let mut collides = false;
    for msg in tree.all_messages() {
        has_own_ids |= !msg.id.is_foreign();
        if !message_ids.insert(msg.id.to_foreign()) || imported_message_exists_tx(tx, msg.id)? {
            collides = true;
            break;
        }
    }

    if exists {
        tree = remap_tree_ids(tree, NewIds::Copy, format)?;
    } else if collides {
        tree = remap_tree_ids(tree, NewIds::Messages, format)?;
    } else if has_own_ids {
        tree = remap_tree_ids(tree, NewIds::MarkForeign, format)?;
    }

    // Ensure foreign-key integrity if an imported Shale conversation references a folder
    // that does not exist in the destination database.
    let mut conv = tree.conversation().clone();
    if let Some(folder_id) = conv.folder_id {
        let folder_exists: Option<i64> = tx
            .query_row(
                "SELECT 1 FROM folders WHERE id = ?1",
                [folder_id.to_string()],
                |r| r.get(0),
            )
            .optional()?;
        if folder_exists.is_none() {
            conv.folder_id = None;
            report.push_warning(format!(
                "chat {} was imported without a folder: its folder_id does not exist here",
                quoted_title(&conv.title)
            ));
        }
    }

    // Whoever made the file may have written the instructions, and the preset may name a
    // hosted model, so neither is used until the user accepts them in the chat.
    if let Some(context) = &mut conv.folder_context {
        context.imported = true;
        // The name is part of the line by which the user decides.
        let name = shale_core::strip_invisible_chars(&context.folder_name).0;
        let name = name.split_whitespace().collect::<Vec<_>>().join(" ");
        context.folder_name = shale_core::truncate_conversation_title(&name);
        if let Some(text) = &mut context.instructions {
            *text = shale_core::strip_invisible_chars(text).0;
        }
        let parts = match (&context.instructions, context.preset_id) {
            (Some(_), Some(_)) => "instructions and a preset",
            (Some(_), None) => "instructions",
            _ => "a preset",
        };
        report.push_warning(format!(
            "The chat {} came with {parts} from folder {}. Shale does not use them until you \
             open the chat and choose \"Use them\".",
            quoted_title(&conv.title),
            quoted_title(&context.folder_name)
        ));
    }

    // A preset can bring a prompt and a hosted model, so only "Use them" may give the chat one, and
    // it takes the one of the copy. "Local Private" stays: it keeps the chat on this computer.
    conv.preset_id = conv
        .preset_id
        .filter(|id| *id == shale_core::LOCAL_PRIVATE_PRESET_ID);

    let mut messages: Vec<&Message> = tree.all_messages().collect();
    messages.sort_by(|a, b| a.created_at.cmp(&b.created_at).then(a.id.cmp(&b.id)));

    let local_only = conv
        .model_params
        .take()
        .is_some_and(|params| params.local_only);
    insert_conversation_tx(tx, &conv)?;
    if local_only {
        set_local_only_tx(tx, conv.id, true)?;
    }
    write_messages(tx, &messages, notes)?;
    let mut ratings_imported = 0u64;
    // They refer to the messages, and a caller that writes those itself has none.
    if notes.unwritten.is_none() {
        insert_branch_choices_tx(tx, &tree)?;
        if format == ImportSourceFormat::ShaleJson {
            for msg in &messages {
                if let Some(rating) = tree.rating(msg.id)
                    && insert_message_rating_tx(tx, conv.id, msg.id, rating)?
                {
                    ratings_imported += 1;
                }
            }
        }
    }

    for warning in warnings {
        report.push_warning(conversation_warning(format.display_name(), &conv, &warning));
    }
    report.conversations_imported += 1;
    report.messages_imported += messages.len() as u64;
    report.ratings_imported += ratings_imported;
    notes.cancelled += cancelled.len() as u64;
    Ok(())
}

/// Marks messages that were still being generated at export time as cancelled, and
/// returns their IDs.
///
/// No stream will ever finish them here, and the UI would show the conversation as
/// generating until the next start.
fn cancel_in_progress_messages(tree: &mut ConversationTree) -> HashSet<MessageId> {
    let in_progress: HashSet<MessageId> = tree
        .all_messages()
        .filter(|m| m.status.is_in_progress())
        .map(|m| m.id)
        .collect();
    for &id in &in_progress {
        if let Some(msg) = tree.get_mut(id) {
            msg.status = MessageStatus::Cancelled;
        }
        tree.set_rating(id, None);
    }
    in_progress
}

/// Saves `messages`, which are sorted by time, or leaves that to the caller.
///
/// The file may come from another person or computer, or hold spend that the ledger kept
/// when the chat was deleted, so it never adds spend. Exports written by older versions
/// contain local paths and secret URLs.
fn write_messages(
    tx: &rusqlite::Transaction<'_>,
    messages: &[&Message],
    notes: &mut PersistNotes,
) -> StoreResult<()> {
    let Some(unwritten) = &mut notes.unwritten else {
        for msg in messages {
            insert_message_without_spend_tx(tx, &redact_private_details(msg))?;
        }
        return Ok(());
    };
    // With a wrong clock, a reply can be older than the message it answers. The database
    // accepts that only within one transaction.
    let ids: HashSet<MessageId> = messages.iter().map(|m| m.id).collect();
    let mut waiting: HashMap<MessageId, Vec<&Message>> = HashMap::new();
    let mut written: HashSet<MessageId> = HashSet::with_capacity(messages.len());
    for msg in messages {
        if let Some(parent) = msg.parent_id
            && ids.contains(&parent)
            && !written.contains(&parent)
        {
            waiting.entry(parent).or_default().push(msg);
            continue;
        }
        let mut ready = vec![*msg];
        while let Some(msg) = ready.pop() {
            unwritten.push(redact_private_details(msg).into_owned());
            written.insert(msg.id);
            ready.extend(waiting.remove(&msg.id).into_iter().flatten().rev());
        }
    }
    Ok(())
}

/// Adds the messages of a Shale export that its already stored conversation lacks.
///
/// Message IDs are stable, so a message that is stored under one of its two known forms
/// is the same message, and its row is left untouched. The others get a foreign ID, also
/// in a conversation of the user, because that marks their text as imported. `tree` is a
/// valid tree, so the parent of every new message is either stored already or inserted
/// here as well.
fn merge_new_messages_tx(
    tx: &rusqlite::Transaction<'_>,
    tree: &ConversationTree,
    cancelled: &HashSet<MessageId>,
    report: &mut ImportReport,
    notes: &mut PersistNotes,
) -> StoreResult<()> {
    let mut conv = tree.conversation().clone();
    for id in conv.id.known_forms() {
        if conversation_exists_tx(tx, id)? {
            conv.id = id;
            break;
        }
    }
    let by_foreign_id: HashMap<MessageId, &Message> = tree
        .all_messages()
        .map(|message| (message.id.to_foreign(), message))
        .collect();
    if by_foreign_id.len() < tree.len() {
        report.skipped += 1;
        report.push_warning(format!(
            "skipped chat {}: two of its messages have the same id",
            quoted_title(&conv.title)
        ));
        return Ok(());
    }
    // From the ID in the file to the one that is stored, or will be.
    let mut stored: HashMap<MessageId, MessageId> = HashMap::new();
    let mut has_stored_messages = false;
    let mut differing = 0;
    let mut statement =
        tx.prepare_cached("SELECT id, content FROM messages WHERE conversation_id = ?1")?;
    let mut rows = statement.query([conv.id.to_string()])?;
    while let Some(row) = rows.next()? {
        has_stored_messages = true;
        let Ok(id) = row.get::<_, String>(0)?.parse::<MessageId>() else {
            continue;
        };
        if let Some(message) = by_foreign_id.get(&id.to_foreign()) {
            // Borrowed from the row, so a long conversation is not copied.
            if row.get_ref(1)?.as_bytes().ok() != Some(message.content.as_bytes()) {
                differing += 1;
            }
            stored.insert(message.id, id);
        }
    }

    // An earlier import that found these IDs in use stored this conversation under
    // new message IDs. Its messages cannot be matched up, so merging would add the
    // whole history again, even after the other conversation was deleted.
    if has_stored_messages && stored.is_empty() {
        report.skipped += 1;
        report.push_warning(format!(
            "skipped chat {}: it is already in Shale, but under different message ids, so its \
             history would be duplicated",
            quoted_title(&conv.title)
        ));
        return Ok(());
    }
    let mut new_messages: Vec<Message> = tree
        .all_messages()
        .filter(|m| !stored.contains_key(&m.id))
        .cloned()
        .collect();
    if new_messages.is_empty() {
        report.skipped += 1;
        notes.already_stored += 1;
        notes.differing += differing;
        return Ok(());
    }
    // Replies must never be attached to another conversation.
    for msg in &new_messages {
        if imported_message_exists_tx(tx, msg.id)? {
            report.skipped += 1;
            report.push_warning(format!(
                "skipped chat {}: its message ids are used by another chat",
                quoted_title(&conv.title)
            ));
            return Ok(());
        }
    }
    let cancelled_count = new_messages
        .iter()
        .filter(|m| cancelled.contains(&m.id))
        .count() as u64;
    let stored_id = |id: MessageId| stored.get(&id).copied().unwrap_or(id.to_foreign());
    let mut new_ratings: Vec<(MessageId, &ReplyRating)> = Vec::new();
    for msg in &mut new_messages {
        let orig_id = msg.id;
        msg.id = stored_id(msg.id);
        msg.parent_id = msg.parent_id.map(stored_id);
        msg.conversation_id = conv.id;
        if let Some(rating) = tree.rating(orig_id) {
            new_ratings.push((msg.id, rating));
        }
    }
    conv.active_leaf = conv.active_leaf.map(stored_id);

    new_messages.sort_by(|a, b| a.created_at.cmp(&b.created_at).then(a.id.cmp(&b.id)));
    let new_messages: Vec<&Message> = new_messages.iter().collect();
    // Without new messages, the chat stays as the user has it.
    let local_only = conv
        .model_params
        .take()
        .is_some_and(|params| params.local_only);
    if local_only && !is_local_chat_tx(tx, conv.id)? {
        set_local_only_tx(tx, conv.id, true)?;
        report.push_warning(format!(
            "chat {} may only be sent to this computer or the local network, because the file \
             says so",
            quoted_title(&conv.title)
        ));
    }
    keep_branch_choices_before_insert_tx(tx, new_messages.iter().copied())?;
    write_messages(tx, &new_messages, notes)?;
    // All messages, because an import that was cut off can have stored the first ones already.
    let mut messages: Vec<&Message> = tree.all_messages().collect();
    messages.sort_by(|a, b| a.created_at.cmp(&b.created_at).then(a.id.cmp(&b.id)));
    let position = MergedPosition {
        conversation: conv.clone(),
        messages: messages
            .iter()
            .map(|m| (m.parent_id.map(stored_id), stored_id(m.id)))
            .collect(),
        stored: stored.values().copied().collect(),
    };
    let mut ratings_imported = 0u64;
    if notes.unwritten.is_none() {
        for (message_id, rating) in new_ratings {
            if insert_message_rating_tx(tx, conv.id, message_id, rating)? {
                ratings_imported += 1;
            }
        }
        position.apply(tx)?;
    } else {
        notes.merged_position = Some(position);
    }

    report.messages_merged += new_messages.len() as u64;
    report.ratings_imported += ratings_imported;
    notes.differing += differing;
    notes.cancelled += cancelled_count;
    if !report.merged_conversations.contains(&conv.id) {
        report.merged_conversations.push(conv.id);
    }
    Ok(())
}

/// Which identifiers an imported tree gets. All of them are foreign, whatever the file
/// says, because that is what marks a chat as imported.
#[derive(Clone, Copy, PartialEq, Eq)]
enum NewIds {
    /// New ones for a second copy of a stored conversation.
    Copy,
    /// The conversation keeps its own, but its messages collide with stored ones.
    Messages,
    /// The same ones, marked as foreign.
    MarkForeign,
}

fn remap_tree_ids(
    tree: ConversationTree,
    new_ids: NewIds,
    format: ImportSourceFormat,
) -> StoreResult<ConversationTree> {
    let mut conv = tree.conversation().clone();
    conv.id = match new_ids {
        NewIds::Copy => ConversationId::new_foreign(),
        NewIds::Messages | NewIds::MarkForeign => conv.id.to_foreign(),
    };
    let conv_key = conv.id.to_string();
    let ns = format!("{}-remapped-message", format_namespace(format));

    let mut sorted: Vec<Message> = tree.all_messages().cloned().collect();
    sorted.sort_by(|a, b| a.created_at.cmp(&b.created_at).then(a.id.cmp(&b.id)));

    let mut id_map: HashMap<MessageId, MessageId> = HashMap::with_capacity(sorted.len());
    for (idx, msg) in sorted.iter().enumerate() {
        let new_id = match new_ids {
            NewIds::Copy => MessageId::new_foreign(),
            NewIds::Messages => {
                MessageId::from_uuid(derive_uuid(&ns, &conv_key, &format!("{}:{idx}", msg.id)))
            }
            NewIds::MarkForeign => msg.id.to_foreign(),
        };
        id_map.insert(msg.id, new_id);
    }

    for msg in &mut sorted {
        msg.conversation_id = conv.id;
        if let Some(&mapped) = id_map.get(&msg.id) {
            msg.id = mapped;
        }
        msg.parent_id = msg.parent_id.and_then(|pid| id_map.get(&pid).copied());
        if new_ids != NewIds::MarkForeign {
            // These trees duplicate existing conversation/message rows in this store;
            // clear usage and latency so the copy does not claim them again.
            msg.usage = None;
            msg.latency = None;
            msg.pricing = None;
        }
    }
    conv.active_leaf = conv.active_leaf.and_then(|lid| id_map.get(&lid).copied());

    let mut remapped = ConversationTree::from_messages(conv, sorted)?;
    for (&old_id, &new_id) in &id_map {
        if let Some(rating) = tree.rating(old_id) {
            remapped.set_rating(new_id, Some(rating.clone()));
        }
    }
    Ok(remapped)
}
