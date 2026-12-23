//! Per-conversation knowledge folder selection layered over the folder defaults.

use rusqlite::{OptionalExtension, params};
use shale_core::{ConversationId, ConversationKnowledgeOverride};

use crate::db::Store;
use crate::error::{StoreError, StoreResult};
use crate::repo::conversations::conversation_exists_tx;
use crate::repo::parse_id;

impl Store {
    /// Turns a knowledge folder on or off for one conversation, or removes that
    /// choice when `enabled` is `None`, so the conversation follows the default.
    ///
    /// A choice is stored even if it equals the current default. The default may be
    /// about to change, and dropping the choice would then widen what is searched.
    pub fn set_conversation_knowledge_folder(
        &self,
        conversation_id: ConversationId,
        folder_id: &str,
        enabled: Option<bool>,
    ) -> StoreResult<()> {
        self.with_tx(|tx| {
            if !conversation_exists_tx(tx, conversation_id)? {
                return Err(StoreError::not_found("conversation", conversation_id));
            }
            tx.query_row(
                "SELECT 1 FROM knowledge_folders WHERE id = ?1",
                params![folder_id],
                |_| Ok(()),
            )
            .optional()?
            .ok_or_else(|| StoreError::not_found("knowledge folder", folder_id))?;
            if let Some(enabled) = enabled {
                tx.execute(
                    "INSERT INTO conversation_knowledge_folders (conversation_id, folder_id, enabled)
                     VALUES (?1, ?2, ?3)
                     ON CONFLICT(conversation_id, folder_id) DO UPDATE SET enabled = excluded.enabled",
                    params![conversation_id.to_string(), folder_id, enabled],
                )?;
            } else {
                tx.execute(
                    "DELETE FROM conversation_knowledge_folders
                     WHERE conversation_id = ?1 AND folder_id = ?2",
                    params![conversation_id.to_string(), folder_id],
                )?;
            }
            Ok(())
        })
    }

    /// Resolves the folders a conversation retrieves from: its own overrides
    /// first, then each remaining folder's default.
    pub fn conversation_knowledge_folder_ids(
        &self,
        conversation_id: ConversationId,
    ) -> StoreResult<Vec<String>> {
        self.with_read_conn(|conn| {
            let mut stmt = conn.prepare_cached(
                "SELECT kf.id
                 FROM knowledge_folders kf
                 LEFT JOIN conversation_knowledge_folders o
                   ON o.folder_id = kf.id AND o.conversation_id = ?1
                 WHERE COALESCE(o.enabled, kf.enabled) = 1
                 ORDER BY kf.id",
            )?;
            let ids = stmt
                .query_map(params![conversation_id.to_string()], |r| r.get(0))?
                .collect::<Result<Vec<_>, _>>()?;
            Ok(ids)
        })
    }

    /// Lists every stored per-conversation folder override.
    pub fn list_conversation_knowledge_overrides(
        &self,
    ) -> StoreResult<Vec<ConversationKnowledgeOverride>> {
        self.with_read_conn(|conn| {
            let mut stmt = conn.prepare_cached(
                "SELECT conversation_id, folder_id, enabled
                 FROM conversation_knowledge_folders
                 ORDER BY conversation_id, folder_id",
            )?;
            let rows = stmt
                .query_map([], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, bool>(2)?,
                    ))
                })?
                .collect::<Result<Vec<_>, _>>()?;
            rows.into_iter()
                .map(|(conversation_id, folder_id, enabled)| {
                    Ok(ConversationKnowledgeOverride {
                        conversation_id: parse_id("conversation id", &conversation_id)?,
                        folder_id,
                        enabled,
                    })
                })
                .collect()
        })
    }

    /// Copies one conversation's folder overrides to another, so a fork keeps
    /// the same knowledge scope as its source.
    pub fn copy_conversation_knowledge_overrides(
        &self,
        source: ConversationId,
        target: ConversationId,
    ) -> StoreResult<()> {
        self.with_conn(|conn| {
            conn.execute(
                "INSERT OR REPLACE INTO conversation_knowledge_folders (conversation_id, folder_id, enabled)
                 SELECT ?2, folder_id, enabled
                 FROM conversation_knowledge_folders
                 WHERE conversation_id = ?1",
                params![source.to_string(), target.to_string()],
            )?;
            Ok(())
        })
    }
}
