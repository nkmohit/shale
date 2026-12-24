//! Transactional persistence and ID remapping for materialized conversation trees.

use std::collections::{HashMap, HashSet};

use rusqlite::OptionalExtension;
use shale_core::{ConversationId, ConversationTree, Message, MessageId};

use crate::error::StoreResult;
use crate::export::redact_private_details;
use crate::repo::{
    imported_conversation_exists_tx, imported_message_exists_tx, insert_conversation_tx,
    insert_message_tx,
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
    let orig_conv_id = tree.conversation().id;
    let exists = imported_conversation_exists_tx(tx, orig_conv_id)?;
    if exists && skip_existing {
        report.skipped += 1;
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
                "cleared missing folder_id {folder_id} on imported conversation {}",
                conv.id
            ));
        }
    }

    let mut messages: Vec<&Message> = tree.all_messages().collect();
    messages.sort_by(|a, b| a.created_at.cmp(&b.created_at).then(a.id.cmp(&b.id)));

    insert_conversation_tx(tx, &conv)?;
    for msg in &messages {
        // Exports written by older versions contain local paths and secret URLs.
        insert_message_tx(tx, &redact_private_details(msg))?;
    }

    report.conversations_imported += 1;
    report.messages_imported += messages.len() as u64;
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
            // clear usage and latency so cost analytics do not double-count spend.
            msg.usage = None;
            msg.latency = None;
        }
    }
    conv.active_leaf = conv.active_leaf.and_then(|lid| id_map.get(&lid).copied());

    Ok(ConversationTree::from_messages(conv, sorted)?)
}
