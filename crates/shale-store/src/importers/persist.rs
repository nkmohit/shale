//! Transactional persistence and ID remapping for materialized conversation trees.

use std::collections::{HashMap, HashSet};

use rusqlite::OptionalExtension;
use shale_core::{ConversationId, ConversationTree, Message, MessageId, MessageStatus};

use crate::error::StoreResult;
use crate::repo::{
    advance_conversation_tx, conversation_exists_tx, insert_conversation_tx, insert_message_tx,
};

use super::common::{derive_uuid, format_namespace};
use super::types::{ImportReport, ImportSourceFormat};

pub(super) fn persist_tree_tx(
    tx: &rusqlite::Transaction<'_>,
    format: ImportSourceFormat,
    mut tree: ConversationTree,
    skip_existing: bool,
    report: &mut ImportReport,
) -> StoreResult<()> {
    cancel_in_progress_messages(&mut tree);
    let orig_conv_id = tree.conversation().id;
    let exists = conversation_exists_tx(tx, orig_conv_id)?;
    let needs_remap = if exists {
        if skip_existing {
            if format == ImportSourceFormat::ShaleJson {
                return merge_new_messages_tx(tx, &tree, report);
            }
            report.skipped += 1;
            return Ok(());
        }
        true
    } else {
        let mut msg_collision = false;
        for msg in tree.all_messages() {
            if message_exists_tx(tx, msg.id)? {
                msg_collision = true;
                break;
            }
        }
        msg_collision
    };

    if needs_remap {
        tree = remap_tree_ids(tree, exists, format)?;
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
                "cleared missing folder_id {folder_id} on imported conversation {}",
                conv.id
            ));
        }
    }

    let mut messages: Vec<&Message> = tree.all_messages().collect();
    messages.sort_by(|a, b| a.created_at.cmp(&b.created_at).then(a.id.cmp(&b.id)));

    insert_conversation_tx(tx, &conv)?;
    for msg in &messages {
        insert_message_tx(tx, msg)?;
    }

    report.conversations_imported += 1;
    report.messages_imported += messages.len() as u64;
    Ok(())
}

/// Marks messages that were still being generated at export time as cancelled.
///
/// No stream will ever finish them here, and the UI would show the conversation as
/// generating until the next start.
fn cancel_in_progress_messages(tree: &mut ConversationTree) {
    let in_progress: Vec<MessageId> = tree
        .all_messages()
        .filter(|m| m.status.is_in_progress())
        .map(|m| m.id)
        .collect();
    for id in in_progress {
        if let Some(msg) = tree.get_mut(id) {
            msg.status = MessageStatus::Cancelled;
        }
    }
}

fn message_exists_tx(tx: &rusqlite::Transaction<'_>, id: MessageId) -> StoreResult<bool> {
    let hit: Option<i64> = tx
        .prepare_cached("SELECT 1 FROM messages WHERE id = ?1")?
        .query_row([id.to_string()], |r| r.get(0))
        .optional()?;
    Ok(hit.is_some())
}

/// Adds the messages of a Shale export that its already stored conversation lacks.
///
/// Message IDs are stable, so an ID that exists locally is the same message and its
/// row is left untouched. `tree` is a valid tree, so the parent of every new message
/// is either stored already or inserted here as well.
fn merge_new_messages_tx(
    tx: &rusqlite::Transaction<'_>,
    tree: &ConversationTree,
    report: &mut ImportReport,
) -> StoreResult<()> {
    let conv = tree.conversation();
    let stored: HashSet<String> = tx
        .prepare_cached("SELECT id FROM messages WHERE conversation_id = ?1")?
        .query_map([conv.id.to_string()], |r| r.get(0))?
        .collect::<Result<_, _>>()?;
    let mut new_messages: Vec<&Message> = tree
        .all_messages()
        .filter(|m| !stored.contains(&m.id.to_string()))
        .collect();
    if new_messages.is_empty() {
        report.skipped += 1;
        return Ok(());
    }
    // An earlier import that found these IDs in use stored this conversation under
    // new message IDs. Its messages cannot be matched up, so merging would duplicate
    // them or attach replies to another conversation.
    for msg in &new_messages {
        if message_exists_tx(tx, msg.id)? {
            report.skipped += 1;
            report.push_warning(format!(
                "skipped existing conversation {}: its message ids are used by another conversation",
                conv.id
            ));
            return Ok(());
        }
    }

    new_messages.sort_by(|a, b| a.created_at.cmp(&b.created_at).then(a.id.cmp(&b.id)));
    for msg in &new_messages {
        insert_message_tx(tx, msg)?;
    }
    advance_conversation_tx(tx, conv)?;

    report.messages_merged += new_messages.len() as u64;
    if !report.merged_conversations.contains(&conv.id) {
        report.merged_conversations.push(conv.id);
    }
    Ok(())
}

fn remap_tree_ids(
    tree: ConversationTree,
    new_conversation_id: bool,
    format: ImportSourceFormat,
) -> StoreResult<ConversationTree> {
    let mut conv = tree.conversation().clone();
    if new_conversation_id {
        conv.id = ConversationId::new();
    }
    let conv_key = conv.id.to_string();
    let ns = format!("{}-remapped-message", format_namespace(format));

    let mut sorted: Vec<Message> = tree.all_messages().cloned().collect();
    sorted.sort_by(|a, b| a.created_at.cmp(&b.created_at).then(a.id.cmp(&b.id)));

    let mut id_map: HashMap<MessageId, MessageId> = HashMap::with_capacity(sorted.len());
    for (idx, msg) in sorted.iter().enumerate() {
        let new_id = if new_conversation_id {
            MessageId::new()
        } else {
            MessageId::from_uuid(derive_uuid(&ns, &conv_key, &format!("{}:{idx}", msg.id)))
        };
        id_map.insert(msg.id, new_id);
    }

    for msg in &mut sorted {
        msg.conversation_id = conv.id;
        if let Some(&mapped) = id_map.get(&msg.id) {
            msg.id = mapped;
        }
        msg.parent_id = msg.parent_id.and_then(|pid| id_map.get(&pid).copied());
        // Remapped trees duplicate existing conversation/message rows in this store;
        // clear usage and latency so cost analytics do not double-count spend.
        msg.usage = None;
        msg.latency = None;
    }
    conv.active_leaf = conv.active_leaf.and_then(|lid| id_map.get(&lid).copied());

    Ok(ConversationTree::from_messages(conv, sorted)?)
}
