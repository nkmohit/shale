//! Transactional persistence and ID remapping for materialized conversation trees.

use std::collections::HashMap;

use rusqlite::OptionalExtension;
use shale_core::{ConversationId, ConversationTree, Message, MessageId};

use crate::error::StoreResult;
use crate::export::redact_private_details;
use crate::repo::{conversation_exists_tx, insert_conversation_tx, insert_message_tx};

use super::common::{derive_uuid, format_namespace};
use super::types::{ImportReport, ImportSourceFormat};

/// Quotes a title or name from an imported file, cut so that a warning stays readable.
fn quoted_title(full_title: &str) -> String {
    const MAX_TITLE_CHARS: usize = 60;
    let mut title: String = full_title.chars().take(MAX_TITLE_CHARS).collect();
    if full_title.chars().nth(MAX_TITLE_CHARS).is_some() {
        title.push('…');
    }
    format!("\"{title}\"")
}

pub(super) fn persist_tree_tx(
    tx: &rusqlite::Transaction<'_>,
    format: ImportSourceFormat,
    mut tree: ConversationTree,
    skip_existing: bool,
    report: &mut ImportReport,
) -> StoreResult<()> {
    let orig_conv_id = tree.conversation().id;
    let exists = conversation_exists_tx(tx, orig_conv_id)?;
    let needs_remap = if exists {
        if skip_existing {
            report.skipped += 1;
            return Ok(());
        }
        true
    } else {
        let mut msg_collision = false;
        for msg in tree.all_messages() {
            let hit: Option<i64> = tx
                .query_row(
                    "SELECT 1 FROM messages WHERE id = ?1",
                    [msg.id.to_string()],
                    |r| r.get(0),
                )
                .optional()?;
            if hit.is_some() {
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

    // Whoever made the file may have written the instructions, and the preset may name a
    // hosted model, so neither is used until the user accepts them in the chat.
    if let Some(context) = &mut conv.folder_context {
        context.imported = true;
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
