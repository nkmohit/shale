//! Unsent composer contents, kept with the chat they were written for.
//!
//! Drafts live in `app_settings`: the text as it is under `composer_draft:<chat id>`, and the
//! attachments as JSON under a key of their own, so that a pause in typing does not rewrite
//! large files. Exports never read that table for a conversation, so drafts stay on the device.

use rusqlite::Connection;
use shale_core::{Attachment, ConversationId, UnsentDraft};

use crate::db::Store;
use crate::error::StoreResult;

use super::settings::{delete_setting_tx, get_setting_tx, set_setting_tx};
use super::{conversation_exists_tx, parse_json};

/// Stands in for the chat id in the draft written while no chat is open.
const NEW_CHAT: &str = "new";

fn slot_name(id: Option<ConversationId>) -> String {
    id.map_or_else(|| NEW_CHAT.to_owned(), |id| id.to_string())
}

/// `app_settings` key of a chat's unsent composer text.
pub(super) fn composer_draft_key(id: Option<ConversationId>) -> String {
    format!("composer_draft:{}", slot_name(id))
}

/// `app_settings` key of the attachments staged with that text.
fn composer_draft_attachments_key(id: Option<ConversationId>) -> String {
    format!("composer_draft_attachments:{}", slot_name(id))
}

/// Forgets a chat's draft.
pub(crate) fn delete_composer_draft_tx(
    conn: &Connection,
    id: Option<ConversationId>,
) -> StoreResult<()> {
    delete_setting_tx(conn, &composer_draft_key(id))?;
    delete_setting_tx(conn, &composer_draft_attachments_key(id))?;
    Ok(())
}

impl Store {
    /// Reads the draft stored for a chat, or for the composer without a chat (`None`). It is
    /// empty when nothing is stored.
    pub fn composer_draft(&self, id: Option<ConversationId>) -> StoreResult<UnsentDraft> {
        self.with_read_conn(|conn| {
            let text = get_setting_tx(conn, &composer_draft_key(id))?.unwrap_or_default();
            let attachments = match get_setting_tx(conn, &composer_draft_attachments_key(id))? {
                Some(json) => parse_json::<Vec<Attachment>>("composer draft attachments", &json)?,
                None => Vec::new(),
            };
            Ok(UnsentDraft { text, attachments })
        })
    }

    /// Replaces the draft stored for a chat; an empty draft is deleted. The stored attachments
    /// are left alone unless `write_attachments` is set.
    ///
    /// Returns `false` without storing anything when the chat does not exist, so that a late
    /// save cannot leave a draft behind for a deleted chat.
    pub fn save_composer_draft(
        &self,
        id: Option<ConversationId>,
        draft: &UnsentDraft,
        write_attachments: bool,
    ) -> StoreResult<bool> {
        self.with_tx(|tx| {
            if let Some(id) = id
                && !conversation_exists_tx(tx, id)?
            {
                return Ok(false);
            }
            if draft.is_empty() {
                delete_composer_draft_tx(tx, id)?;
                return Ok(true);
            }
            set_setting_tx(tx, &composer_draft_key(id), &draft.text)?;
            if write_attachments {
                let key = composer_draft_attachments_key(id);
                if draft.attachments.is_empty() {
                    delete_setting_tx(tx, &key)?;
                } else {
                    set_setting_tx(tx, &key, &serde_json::to_string(&draft.attachments)?)?;
                }
            }
            Ok(true)
        })
    }
}
