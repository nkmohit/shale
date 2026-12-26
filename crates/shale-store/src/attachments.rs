//! Content-addressed, SHA-256 deduplicated raw BLOB storage for message attachments.
//!
//! Message rows keep only attachment metadata and `blob_sha256` inside
//! `messages.attachments_json`, while the raw decoded bytes live once per unique
//! digest in `attachment_blobs`. Reference tracking lives in `message_attachment_blobs` (so `attachment_blobs`
//! rows stay immutable and SQLite never rewrites multi-MB overflow pages);
//! deleting a message or conversation cascades away its links and immediately
//! deletes (and zeroes under `PRAGMA secure_delete = ON`) any blob with no
//! remaining reference.

use std::collections::{BTreeSet, HashMap};
use std::fmt::Write as _;

use rusqlite::{Connection, OptionalExtension as _, params};
use sha2::{Digest as _, Sha256};
use shale_core::{Attachment, ConversationTree, Message, decode_base64, encode_base64};

use crate::db::Store;
use crate::error::{StoreError, StoreResult};

/// Computes the lowercase 64-character SHA-256 hex digest of `bytes`.
pub(crate) fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(digest.len() * 2);
    for byte in digest {
        let _ = write!(out, "{byte:02x}");
    }
    out
}

/// Returns `true` if `digest` is a lowercase 64-character ASCII hex SHA-256 digest.
pub(crate) fn is_valid_sha256_hex(digest: &str) -> bool {
    digest.len() == 64
        && digest
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

/// Extracts canonical, non-empty raw bytes from `raw_b64` if it round-trips
/// bit-for-bit through [`encode_base64`].
fn decode_canonical_base64(raw_b64: &str) -> Option<Vec<u8>> {
    let trimmed = raw_b64.trim();
    if trimmed.is_empty() {
        return None;
    }
    let bytes = decode_base64(trimmed)?;
    if bytes.is_empty() || encode_base64(&bytes) != trimmed {
        return None;
    }
    Some(bytes)
}

/// Stores raw attachment payloads in `attachment_blobs` and returns the metadata-only
/// `attachments_json` together with the unique blob digests to link once the message
/// row exists.
pub(crate) fn prepare_attachments_tx(
    conn: &Connection,
    attachments: &[Attachment],
) -> StoreResult<(String, BTreeSet<String>)> {
    if attachments.is_empty() {
        return Ok(("[]".to_owned(), BTreeSet::new()));
    }

    let mut stored = Vec::with_capacity(attachments.len());
    let mut desired: BTreeSet<String> = BTreeSet::new();

    for att in attachments {
        if let Some(raw_b64) = att.data_base64.as_deref() {
            if let Some(bytes) = decode_canonical_base64(raw_b64) {
                let sha256 = sha256_hex(&bytes);
                let exists: bool = conn
                    .prepare_cached("SELECT 1 FROM attachment_blobs WHERE sha256 = ?1")?
                    .exists(params![sha256])?;
                if !exists {
                    let size = i64::try_from(bytes.len()).unwrap_or(i64::MAX);
                    conn.prepare_cached(
                        "INSERT INTO attachment_blobs (sha256, mime, size, bytes)
                         VALUES (?1, ?2, ?3, ?4)",
                    )?
                    .execute(params![sha256, att.mime_type, size, bytes])?;
                }
                desired.insert(sha256.clone());
                let mut meta = att.clone();
                meta.data_base64 = None;
                meta.blob_sha256 = Some(sha256);
                stored.push(meta);
            } else {
                // Keep empty or non-canonical/invalid base64 inline so nothing is dropped or altered.
                let mut inline = att.clone();
                inline.blob_sha256 = None;
                stored.push(inline);
            }
        } else if let Some(sha256) = att.blob_sha256.as_deref() {
            if !is_valid_sha256_hex(sha256) {
                return Err(StoreError::corrupt(
                    "attachment blob",
                    "invalid sha256 digest",
                ));
            }
            let exists: bool = conn
                .prepare_cached("SELECT 1 FROM attachment_blobs WHERE sha256 = ?1")?
                .exists(params![sha256])?;
            if !exists {
                return Err(StoreError::corrupt(
                    "attachment blob",
                    format!("missing blob {sha256}"),
                ));
            }
            desired.insert(sha256.to_owned());
            let mut meta = att.clone();
            meta.data_base64 = None;
            stored.push(meta);
        } else {
            stored.push(att.clone());
        }
    }

    Ok((serde_json::to_string(&stored)?, desired))
}

/// Links `desired` blob digests to an existing `messages` row and, when
/// `sync_existing_links` is true, unlinks any stale references (triggering GC).
pub(crate) fn link_message_attachments_tx(
    conn: &Connection,
    message_id: &str,
    desired: &BTreeSet<String>,
    sync_existing_links: bool,
) -> StoreResult<()> {
    if !desired.is_empty() {
        let mut insert_link = conn.prepare_cached(
            "INSERT OR IGNORE INTO message_attachment_blobs (message_id, sha256)
             VALUES (?1, ?2)",
        )?;
        for sha256 in desired {
            insert_link.execute(params![message_id, sha256])?;
        }
    }

    if sync_existing_links {
        remove_stale_links_tx(conn, message_id, desired)?;
    }
    Ok(())
}

/// Moves inline base64 attachment payloads into `attachment_blobs`, links an
/// existing `message_id` in `message_attachment_blobs`, and returns the
/// metadata-only JSON string to persist in `messages.attachments_json`.
pub(crate) fn store_and_link_attachments_tx(
    conn: &Connection,
    message_id: &str,
    attachments: &[Attachment],
    sync_existing_links: bool,
) -> StoreResult<String> {
    let (json, desired) = prepare_attachments_tx(conn, attachments)?;
    link_message_attachments_tx(conn, message_id, &desired, sync_existing_links)?;
    Ok(json)
}

fn remove_stale_links_tx(
    conn: &Connection,
    message_id: &str,
    desired: &BTreeSet<String>,
) -> StoreResult<()> {
    if desired.is_empty() {
        conn.prepare_cached("DELETE FROM message_attachment_blobs WHERE message_id = ?1")?
            .execute(params![message_id])?;
        return Ok(());
    }
    let existing: Vec<String> = conn
        .prepare_cached("SELECT sha256 FROM message_attachment_blobs WHERE message_id = ?1")?
        .query_map(params![message_id], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    let mut delete_link = conn.prepare_cached(
        "DELETE FROM message_attachment_blobs WHERE message_id = ?1 AND sha256 = ?2",
    )?;
    for sha256 in existing {
        if !desired.contains(&sha256) {
            delete_link.execute(params![message_id, sha256])?;
        }
    }
    Ok(())
}

/// Loads `(mime, raw_bytes)` for a single blob digest, or `None` if invalid or absent.
pub(crate) fn get_attachment_blob_conn(
    conn: &Connection,
    sha256: &str,
) -> StoreResult<Option<(String, Vec<u8>)>> {
    if !is_valid_sha256_hex(sha256) {
        return Ok(None);
    }
    Ok(conn
        .prepare_cached("SELECT mime, bytes FROM attachment_blobs WHERE sha256 = ?1")?
        .query_row(params![sha256], |r| Ok((r.get(0)?, r.get(1)?)))
        .optional()?)
}

fn hydrate_attachments_with_cache(
    conn: &Connection,
    attachments: &mut [Attachment],
    cache: &mut HashMap<String, Option<String>>,
) -> StoreResult<()> {
    for att in attachments {
        if att.data_base64.is_some() {
            continue;
        }
        let Some(sha256) = att.blob_sha256.clone() else {
            continue;
        };
        let encoded = if let Some(cached) = cache.get(&sha256) {
            cached.clone()
        } else {
            let loaded = get_attachment_blob_conn(conn, &sha256)?
                .map(|(_mime, bytes)| encode_base64(&bytes));
            cache.insert(sha256.clone(), loaded.clone());
            loaded
        };
        match encoded {
            Some(data_base64) => {
                att.data_base64 = Some(data_base64);
                att.blob_sha256 = None;
            }
            None => {
                tracing::warn!(
                    blob_sha256 = %sha256,
                    "attachment blob missing from store; leaving attachment without data"
                );
                att.blob_sha256 = None;
            }
        }
    }
    Ok(())
}

/// Hydrates lazy attachments in a single slice using one lookup/encode per unique digest.
pub(crate) fn hydrate_attachments_conn(
    conn: &Connection,
    attachments: &mut [Attachment],
) -> StoreResult<()> {
    if !attachments
        .iter()
        .any(|att| att.data_base64.is_none() && att.blob_sha256.is_some())
    {
        return Ok(());
    }
    let mut cache = HashMap::new();
    hydrate_attachments_with_cache(conn, attachments, &mut cache)
}

/// Hydrates lazy attachments across `messages`, reading and encoding each unique blob once.
pub(crate) fn hydrate_messages_conn(
    conn: &Connection,
    messages: &mut [Message],
) -> StoreResult<()> {
    let mut cache = HashMap::new();
    for message in messages {
        if message
            .attachments
            .iter()
            .any(|att| att.data_base64.is_none() && att.blob_sha256.is_some())
        {
            hydrate_attachments_with_cache(conn, &mut message.attachments, &mut cache)?;
        }
    }
    Ok(())
}

/// Hydrates lazy attachments across every message in `tree`, reading and encoding each unique blob once.
pub(crate) fn hydrate_tree_conn(conn: &Connection, tree: &mut ConversationTree) -> StoreResult<()> {
    let mut cache = HashMap::new();
    let mut first_err: Option<StoreError> = None;
    tree.for_each_attachments_mut(|attachments| {
        if first_err.is_some()
            || !attachments
                .iter()
                .any(|att| att.data_base64.is_none() && att.blob_sha256.is_some())
        {
            return;
        }
        if let Err(err) = hydrate_attachments_with_cache(conn, attachments, &mut cache) {
            first_err = Some(err);
        }
    });
    match first_err {
        Some(err) => Err(err),
        None => Ok(()),
    }
}

/// Moves pre-V30 inline base64 payloads inside `messages.attachments_json` into
/// `attachment_blobs` and `message_attachment_blobs`.
///
/// Streams one row at a time (collecting only candidate message IDs upfront) so
/// peak memory stays bounded to a single row, and wraps each row in a savepoint
/// so a partially processed row with a corrupt later entry leaves no orphan blob.
/// Unparseable legacy rows are skipped with a warning so damaged JSON never
/// blocks a schema upgrade.
pub(crate) fn migrate_legacy_inline_attachments_tx(conn: &Connection) -> StoreResult<()> {
    let candidate_ids: Vec<String> = {
        let mut stmt = conn.prepare(
            "SELECT id FROM messages
             WHERE attachments_json != '[]' AND attachments_json LIKE '%data_base64%'",
        )?;
        stmt.query_map([], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?
    };
    if candidate_ids.is_empty() {
        return Ok(());
    }
    let mut select_row =
        conn.prepare_cached("SELECT attachments_json FROM messages WHERE id = ?1")?;
    let mut update_row =
        conn.prepare_cached("UPDATE messages SET attachments_json = ?2 WHERE id = ?1")?;
    for message_id in candidate_ids {
        let Some(raw_json): Option<String> = select_row
            .query_row(params![message_id], |r| r.get(0))
            .optional()?
        else {
            continue;
        };
        let Ok(attachments) = serde_json::from_str::<Vec<Attachment>>(&raw_json) else {
            tracing::warn!(
                message_id = %message_id,
                "skipped unreadable attachments_json during attachment blob migration"
            );
            continue;
        };
        if !attachments.iter().any(|att| att.data_base64.is_some()) {
            continue;
        }
        // Only migrate inline base64 payloads; any unexpected blob_sha256 on a
        // pre-V30 row is cleared before checking/inserting.
        let sanitized: Vec<Attachment> = attachments
            .into_iter()
            .map(|mut att| {
                if att.data_base64.is_some() {
                    att.blob_sha256 = None;
                }
                att
            })
            .collect();
        conn.execute_batch("SAVEPOINT migrate_attachment_row;")?;
        let outcome = (|| -> StoreResult<()> {
            let migrated_json = store_and_link_attachments_tx(conn, &message_id, &sanitized, true)?;
            if migrated_json != raw_json {
                update_row.execute(params![message_id, migrated_json])?;
            }
            Ok(())
        })();
        match outcome {
            Ok(()) => {
                conn.execute_batch("RELEASE SAVEPOINT migrate_attachment_row;")?;
            }
            Err(StoreError::Corrupt { .. }) => {
                conn.execute_batch(
                    "ROLLBACK TO SAVEPOINT migrate_attachment_row;
                     RELEASE SAVEPOINT migrate_attachment_row;",
                )?;
                tracing::warn!(
                    message_id = %message_id,
                    "skipped invalid attachment blob reference during migration"
                );
            }
            Err(err) => {
                let _ = conn.execute_batch(
                    "ROLLBACK TO SAVEPOINT migrate_attachment_row;
                     RELEASE SAVEPOINT migrate_attachment_row;",
                );
                return Err(err);
            }
        }
    }
    Ok(())
}

/// Repairs attachment blob links and reference counts after database salvage.
///
/// Called with triggers and foreign-key enforcement disabled: rebuilds
/// `message_attachment_blobs` strictly from `messages.attachments_json`, clears
/// dangling `blob_sha256` references whose blob was lost, migrates any legacy
/// inline rows, and removes unreferenced blobs.
pub(crate) fn repair_attachment_blobs_tx(conn: &Connection) -> StoreResult<()> {
    conn.execute_batch("DELETE FROM message_attachment_blobs;")?;

    let message_ids: Vec<String> = {
        let mut stmt = conn.prepare(
            "SELECT id FROM messages
             WHERE attachments_json != '[]' AND attachments_json LIKE '%blob_sha256%'",
        )?;
        stmt.query_map([], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?
    };

    let mut select_msg =
        conn.prepare_cached("SELECT attachments_json FROM messages WHERE id = ?1")?;
    let mut blob_exists =
        conn.prepare_cached("SELECT 1 FROM attachment_blobs WHERE sha256 = ?1")?;
    let mut insert_link = conn.prepare_cached(
        "INSERT OR IGNORE INTO message_attachment_blobs (message_id, sha256)
         VALUES (?1, ?2)",
    )?;
    let mut update_msg =
        conn.prepare_cached("UPDATE messages SET attachments_json = ?2 WHERE id = ?1")?;

    for message_id in message_ids {
        let Some(raw_json): Option<String> = select_msg
            .query_row(params![message_id], |r| r.get(0))
            .optional()?
        else {
            continue;
        };
        let Ok(mut attachments) = serde_json::from_str::<Vec<Attachment>>(&raw_json) else {
            continue;
        };
        let mut changed = false;
        for att in &mut attachments {
            if att.data_base64.is_some() {
                continue;
            }
            let Some(sha256) = att.blob_sha256.clone() else {
                continue;
            };
            let present = is_valid_sha256_hex(&sha256) && blob_exists.exists(params![sha256])?;
            if present {
                insert_link.execute(params![message_id, sha256])?;
            } else {
                att.blob_sha256 = None;
                changed = true;
            }
        }
        if changed {
            update_msg.execute(params![message_id, serde_json::to_string(&attachments)?])?;
        }
    }

    migrate_legacy_inline_attachments_tx(conn)?;

    conn.execute_batch(
        "DELETE FROM message_attachment_blobs
         WHERE message_id NOT IN (SELECT id FROM messages)
            OR sha256 NOT IN (SELECT sha256 FROM attachment_blobs);
         DELETE FROM attachment_blobs
         WHERE NOT EXISTS (
             SELECT 1 FROM message_attachment_blobs mab
             WHERE mab.sha256 = attachment_blobs.sha256
         );",
    )?;
    Ok(())
}

/// Content-addressed attachment blob operations.
impl Store {
    /// Reads `(mime, raw_bytes)` for a stored blob by its lowercase SHA-256 hex digest.
    pub fn get_attachment_blob(&self, sha256: &str) -> StoreResult<Option<(String, Vec<u8>)>> {
        self.with_read_conn(|conn| get_attachment_blob_conn(conn, sha256))
    }

    /// Populates `data_base64` on lazy blob-backed attachments in `attachments`.
    pub fn hydrate_attachments(&self, attachments: &mut [Attachment]) -> StoreResult<()> {
        if !attachments
            .iter()
            .any(|att| att.data_base64.is_none() && att.blob_sha256.is_some())
        {
            return Ok(());
        }
        self.with_read_snapshot(|conn| hydrate_attachments_conn(conn, attachments))
    }

    /// Populates `data_base64` on lazy blob-backed attachments for `messages`
    /// (for example, only the active branch path before a provider request).
    pub fn hydrate_messages(&self, messages: &mut [Message]) -> StoreResult<()> {
        let needs_hydration = messages.iter().any(|msg| {
            msg.attachments
                .iter()
                .any(|att| att.data_base64.is_none() && att.blob_sha256.is_some())
        });
        if !needs_hydration {
            return Ok(());
        }
        self.with_read_snapshot(|conn| hydrate_messages_conn(conn, messages))
    }

    /// Populates `data_base64` on lazy blob-backed attachments across all messages in `tree`.
    pub fn hydrate_tree(&self, tree: &mut ConversationTree) -> StoreResult<()> {
        let needs_hydration = tree.all_messages().any(|msg| {
            msg.attachments
                .iter()
                .any(|att| att.data_base64.is_none() && att.blob_sha256.is_some())
        });
        if !needs_hydration {
            return Ok(());
        }
        self.with_read_snapshot(|conn| hydrate_tree_conn(conn, tree))
    }
}
