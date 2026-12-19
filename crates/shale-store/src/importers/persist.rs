//! Transactional persistence and ID remapping for materialized conversation trees.

use std::collections::HashMap;

use rusqlite::OptionalExtension;
use shale_core::{ConversationId, ConversationTree, Message, MessageId};

use crate::error::{StoreError, StoreResult};
use crate::repo::{conversation_exists_tx, insert_conversation_tx, insert_message_tx};

use super::common::{ParsedConversation, derive_uuid, format_namespace};
use super::materialize::materialize_conversation;
use super::types::{ImportReport, ImportSourceFormat};

/// Atomic single-transaction streaming persister.
///
/// Conversations are materialized and written one-by-one into a single SQLite
/// `BEGIN IMMEDIATE` WAL transaction and immediately dropped from RAM. Concurrent
/// WAL readers observe the consistent pre-import snapshot until commit, and any
/// mid-stream error (message limit exceeded, truncated JSON, depth violation,
/// invalid UTF-8, or DB constraint error) rolls back the entire transaction
/// natively without exposing partial state or relying on compensating deletes.
pub(super) struct TxPersister<'tx, 'conn> {
    tx: &'tx rusqlite::Transaction<'conn>,
    format: ImportSourceFormat,
    skip_existing: bool,
    max_messages: usize,
    cumulative_messages: usize,
    report: ImportReport,
}

impl<'tx, 'conn> TxPersister<'tx, 'conn> {
    pub(super) fn new(
        tx: &'tx rusqlite::Transaction<'conn>,
        format: ImportSourceFormat,
        skip_existing: bool,
        max_messages: usize,
    ) -> Self {
        Self {
            tx,
            format,
            skip_existing,
            max_messages,
            cumulative_messages: 0,
            report: ImportReport::new(format),
        }
    }

    pub(super) fn record_skipped(&mut self, warning: Option<String>) {
        self.report.skipped += 1;
        if let Some(msg) = warning {
            self.report.push_warning(msg);
        }
    }

    pub(super) fn push_warning(&mut self, msg: impl Into<String>) {
        self.report.push_warning(msg);
    }

    pub(super) fn report_mut(&mut self) -> &mut ImportReport {
        &mut self.report
    }

    pub(super) fn check_additional_messages(&self, additional: usize) -> StoreResult<()> {
        if self.cumulative_messages.saturating_add(additional) > self.max_messages {
            return Err(StoreError::Import(format!(
                "import exceeds maximum allowed message count of {}",
                self.max_messages
            )));
        }
        Ok(())
    }

    pub(super) fn push_parsed(&mut self, parsed: ParsedConversation) -> StoreResult<()> {
        let Some(tree) = materialize_conversation(self.format, parsed, &mut self.report) else {
            self.report.skipped += 1;
            return Ok(());
        };
        self.cumulative_messages = self.cumulative_messages.saturating_add(tree.len());
        if self.cumulative_messages > self.max_messages {
            return Err(StoreError::Import(format!(
                "import exceeds maximum allowed message count of {}",
                self.max_messages
            )));
        }
        persist_tree_tx(
            self.tx,
            self.format,
            tree,
            self.skip_existing,
            &mut self.report,
        )
    }

    pub(super) fn into_report(self) -> ImportReport {
        self.report
    }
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
