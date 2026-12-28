//! Content-addressed, SHA-256 deduplicated raw BLOB storage for message attachments.
//!
//! Message rows keep only attachment metadata and `blob_sha256` inside
//! `messages.attachments_json`, while the raw decoded bytes live once per unique
//! digest in `attachment_blobs`. Reference tracking lives in `message_attachment_blobs` (so `attachment_blobs`
//! rows stay immutable and SQLite never rewrites multi-MB overflow pages);
//! deleting a message or conversation cascades away its links and immediately
//! deletes (and zeroes under `PRAGMA secure_delete = ON`) any blob with no
//! remaining reference.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::fmt::Write as _;
use std::path::Path;

use rusqlite::{Connection, OpenFlags, OptionalExtension as _, params};
use sha2::{Digest as _, Sha256};
use shale_core::{Attachment, ConversationTree, Message, decode_base64, encode_base64};

use crate::db::Store;
use crate::error::{StoreError, StoreResult};
use crate::integrity::IntegrityCheckCancel;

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

/// Read-only summary of attachment blob and link consistency across a database.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct AttachmentBlobAuditReport {
    /// Total rows currently in `attachment_blobs`.
    pub total_blobs: u64,
    /// Total raw bytes stored across `attachment_blobs`.
    pub total_blob_bytes: u64,
    /// Total rows currently in `message_attachment_blobs`.
    pub total_links: u64,
    /// Attachment entries in `messages.attachments_json` whose `blob_sha256` is
    /// invalid or absent from `attachment_blobs`.
    pub dangling_blob_refs: u64,
    /// Distinct messages that contain at least one dangling `blob_sha256` reference.
    pub messages_with_dangling_refs: u64,
    /// Distinct `(message_id, sha256)` references in `messages.attachments_json`
    /// whose blob exists in `attachment_blobs` but has no row in `message_attachment_blobs`.
    pub missing_links: u64,
    /// Rows in `message_attachment_blobs` that are not referenced by any live readable
    /// message (including rows pointing to nonexistent messages or missing blobs).
    pub stale_links: u64,
    /// Rows in `attachment_blobs` not referenced by any live message, unreadable message,
    /// saved composer draft, or arena session.
    pub unreferenced_blobs: u64,
    /// Total raw bytes across `unreferenced_blobs`.
    pub unreferenced_blob_bytes: u64,
    /// Messages whose `attachments_json` could not be parsed as JSON attachment metadata.
    /// Existing links and matched blobs for these messages are conservatively kept live.
    pub unreadable_messages: u64,
}

impl AttachmentBlobAuditReport {
    /// Returns `true` when no dangling references, link drift, unreferenced blobs,
    /// or unreadable attachment rows were detected.
    #[must_use]
    pub fn is_consistent(&self) -> bool {
        self.dangling_blob_refs == 0
            && self.missing_links == 0
            && self.stale_links == 0
            && self.unreferenced_blobs == 0
            && self.unreadable_messages == 0
    }

    /// Returns `true` when non-destructive link repair or orphan blob GC has work to do.
    #[must_use]
    pub fn has_repairable_issues(&self) -> bool {
        self.missing_links > 0 || self.stale_links > 0 || self.unreferenced_blobs > 0
    }
}

/// Summary of a non-destructive attachment-blob link repair and orphan GC pass.
///
/// Message rows (`messages.attachments_json`) are never modified or deleted;
/// any dangling `blob_sha256` references are only reported in [`Self::audit`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct AttachmentBlobGcReport {
    /// Consistency snapshot measured inside the write transaction immediately before repairs.
    pub audit: AttachmentBlobAuditReport,
    /// Missing rows inserted into `message_attachment_blobs`.
    pub links_rebuilt: u64,
    /// Stale rows removed from `message_attachment_blobs`.
    pub stale_links_removed: u64,
    /// Unreferenced rows deleted from `attachment_blobs` (zeroed when `secure_delete = ON`).
    pub orphaned_blobs_deleted: u64,
    /// Total raw blob bytes reclaimed by deleting `orphaned_blobs_deleted`.
    pub reclaimed_bytes: u64,
}

struct AttachmentBlobPlan {
    audit: AttachmentBlobAuditReport,
    missing_links: Vec<(String, String)>,
    removable_stale_links: Vec<(String, String)>,
    orphan_blobs: Vec<(String, u64)>,
}

fn table_exists(conn: &Connection, name: &str) -> StoreResult<bool> {
    Ok(conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1)",
        params![name],
        |row| row.get(0),
    )?)
}

fn interrupted_error() -> StoreError {
    StoreError::Sqlite(rusqlite::Error::SqliteFailure(
        rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_INTERRUPT),
        Some("attachment blob audit cancelled".to_owned()),
    ))
}

fn check_cancelled(cancel: Option<&IntegrityCheckCancel>) -> StoreResult<()> {
    if cancel.is_some_and(IntegrityCheckCancel::is_cancelled) {
        return Err(interrupted_error());
    }
    Ok(())
}

/// Recursively collects any valid `blob_sha256` fields from arbitrary JSON metadata
/// (such as saved composer drafts or arena session columns).
fn collect_blob_sha256_from_json(value: &serde_json::Value, out: &mut HashSet<String>) {
    match value {
        serde_json::Value::Array(items) => {
            for item in items {
                collect_blob_sha256_from_json(item, out);
            }
        }
        serde_json::Value::Object(map) => {
            for (key, val) in map {
                if key == "blob_sha256"
                    && let Some(digest) = val.as_str()
                    && is_valid_sha256_hex(digest)
                {
                    out.insert(digest.to_owned());
                } else {
                    collect_blob_sha256_from_json(val, out);
                }
            }
        }
        _ => {}
    }
}

/// Conservatively marks any existing blob whose SHA-256 hex digest appears verbatim
/// inside unparseable JSON text so damaged rows never cause live blob deletion.
fn collect_blob_sha256_substrings(
    raw: &str,
    blobs: &HashMap<String, u64>,
    out: &mut HashSet<String>,
) {
    for sha256 in blobs.keys() {
        if raw.contains(sha256.as_str()) {
            out.insert(sha256.clone());
        }
    }
}

fn collect_extra_live_blobs(
    conn: &Connection,
    blobs: &HashMap<String, u64>,
    cancel: Option<&IntegrityCheckCancel>,
) -> StoreResult<HashSet<String>> {
    let mut extra = HashSet::new();
    if blobs.is_empty() {
        return Ok(extra);
    }

    if table_exists(conn, "app_settings")? {
        let mut stmt = conn.prepare(
            "SELECT value FROM app_settings
             WHERE key LIKE 'composer_draft_attachments:%'
               AND value LIKE '%blob_sha256%'",
        )?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            check_cancelled(cancel)?;
            let raw: String = row.get(0)?;
            match serde_json::from_str::<serde_json::Value>(&raw) {
                Ok(parsed) => collect_blob_sha256_from_json(&parsed, &mut extra),
                Err(_) => collect_blob_sha256_substrings(&raw, blobs, &mut extra),
            }
        }
    }

    if table_exists(conn, "arena_sessions")? {
        let mut stmt = conn.prepare(
            "SELECT columns_json FROM arena_sessions
             WHERE columns_json LIKE '%blob_sha256%'",
        )?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            check_cancelled(cancel)?;
            let raw: String = row.get(0)?;
            match serde_json::from_str::<serde_json::Value>(&raw) {
                Ok(parsed) => collect_blob_sha256_from_json(&parsed, &mut extra),
                Err(_) => collect_blob_sha256_substrings(&raw, blobs, &mut extra),
            }
        }
    }

    Ok(extra)
}

fn inspect_attachment_blobs_conn(
    conn: &Connection,
    cancel: Option<&IntegrityCheckCancel>,
) -> StoreResult<AttachmentBlobPlan> {
    check_cancelled(cancel)?;

    if !table_exists(conn, "schema_migrations")? || !table_exists(conn, "messages")? {
        return Err(StoreError::corrupt(
            "database",
            "missing Shale schema tables (not a Shale database)",
        ));
    }

    if !table_exists(conn, "attachment_blobs")? || !table_exists(conn, "message_attachment_blobs")?
    {
        return Ok(AttachmentBlobPlan {
            audit: AttachmentBlobAuditReport::default(),
            missing_links: Vec::new(),
            removable_stale_links: Vec::new(),
            orphan_blobs: Vec::new(),
        });
    }

    let mut blobs: HashMap<String, u64> = HashMap::new();
    let mut total_blob_bytes: u64 = 0;
    {
        let mut stmt = conn.prepare("SELECT sha256, size FROM attachment_blobs")?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            check_cancelled(cancel)?;
            let sha256: String = row.get(0)?;
            let size = u64::try_from(row.get::<_, i64>(1)?).unwrap_or(0);
            total_blob_bytes = total_blob_bytes.saturating_add(size);
            blobs.insert(sha256, size);
        }
    }

    let mut existing_links: HashSet<(String, String)> = HashSet::new();
    {
        let mut stmt = conn.prepare("SELECT message_id, sha256 FROM message_attachment_blobs")?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            check_cancelled(cancel)?;
            existing_links.insert((row.get(0)?, row.get(1)?));
        }
    }

    let mut extra_live_blobs = collect_extra_live_blobs(conn, &blobs, cancel)?;

    let mut desired_links: HashSet<(String, String)> = HashSet::new();
    let mut unreadable_message_ids: HashSet<String> = HashSet::new();
    let mut dangling_blob_refs: u64 = 0;
    let mut messages_with_dangling_refs: u64 = 0;
    let mut unreadable_messages: u64 = 0;

    {
        let mut stmt = conn
            .prepare("SELECT id, attachments_json FROM messages WHERE attachments_json != '[]'")?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            check_cancelled(cancel)?;
            let message_id: String = row.get(0)?;
            let raw_json: String = row.get(1)?;
            let Ok(attachments) = serde_json::from_str::<Vec<Attachment>>(&raw_json) else {
                unreadable_messages = unreadable_messages.saturating_add(1);
                collect_blob_sha256_substrings(&raw_json, &blobs, &mut extra_live_blobs);
                unreadable_message_ids.insert(message_id);
                continue;
            };
            let mut msg_has_dangling = false;
            for att in attachments {
                if att.data_base64.is_some() {
                    continue;
                }
                let Some(sha256) = att.blob_sha256 else {
                    continue;
                };
                if is_valid_sha256_hex(&sha256) && blobs.contains_key(&sha256) {
                    desired_links.insert((message_id.clone(), sha256));
                } else {
                    dangling_blob_refs = dangling_blob_refs.saturating_add(1);
                    msg_has_dangling = true;
                }
            }
            if msg_has_dangling {
                messages_with_dangling_refs = messages_with_dangling_refs.saturating_add(1);
            }
        }
    }

    let mut missing_links: Vec<(String, String)> = desired_links
        .iter()
        .filter(|pair| !existing_links.contains(*pair))
        .cloned()
        .collect();
    missing_links.sort();

    let mut message_live_blobs: HashSet<&str> = HashSet::new();
    for (_msg_id, sha) in &desired_links {
        message_live_blobs.insert(sha.as_str());
    }

    let mut preserved_unreadable_links: HashSet<(&str, &str)> = HashSet::new();
    for (msg_id, sha) in &existing_links {
        if unreadable_message_ids.contains(msg_id) && blobs.contains_key(sha) {
            preserved_unreadable_links.insert((msg_id.as_str(), sha.as_str()));
            message_live_blobs.insert(sha.as_str());
        }
    }

    let mut removable_stale_links: Vec<(String, String)> = Vec::new();
    for (msg_id, sha) in &existing_links {
        if desired_links.contains(&(msg_id.clone(), sha.clone()))
            || preserved_unreadable_links.contains(&(msg_id.as_str(), sha.as_str()))
        {
            continue;
        }
        // Removing the last link for a blob that is still referenced by a draft, arena session,
        // or unreadable message would fire `message_attachment_blobs_after_delete` and delete the
        // blob. Keep that link intact while the non-message reference exists.
        if extra_live_blobs.contains(sha) && !message_live_blobs.contains(sha.as_str()) {
            continue;
        }
        removable_stale_links.push((msg_id.clone(), sha.clone()));
    }
    removable_stale_links.sort();

    let mut orphan_blobs: Vec<(String, u64)> = blobs
        .iter()
        .filter(|(sha, _)| {
            !message_live_blobs.contains(sha.as_str()) && !extra_live_blobs.contains(*sha)
        })
        .map(|(sha, size)| (sha.clone(), *size))
        .collect();
    orphan_blobs.sort_by(|a, b| a.0.cmp(&b.0));

    let unreferenced_blob_bytes = orphan_blobs
        .iter()
        .map(|(_, size)| *size)
        .fold(0u64, u64::saturating_add);

    let audit = AttachmentBlobAuditReport {
        total_blobs: blobs.len() as u64,
        total_blob_bytes,
        total_links: existing_links.len() as u64,
        dangling_blob_refs,
        messages_with_dangling_refs,
        missing_links: missing_links.len() as u64,
        stale_links: removable_stale_links.len() as u64,
        unreferenced_blobs: orphan_blobs.len() as u64,
        unreferenced_blob_bytes,
        unreadable_messages,
    };

    Ok(AttachmentBlobPlan {
        audit,
        missing_links,
        removable_stale_links,
        orphan_blobs,
    })
}

/// Runs a read-only attachment-blob consistency audit on an existing SQLite connection.
pub(crate) fn audit_attachment_blobs_conn(
    conn: &Connection,
    cancel: Option<&IntegrityCheckCancel>,
) -> StoreResult<AttachmentBlobAuditReport> {
    Ok(inspect_attachment_blobs_conn(conn, cancel)?.audit)
}

/// Runs a non-destructive attachment-blob link repair and orphan GC pass inside an
/// active write transaction (`BEGIN IMMEDIATE`) with triggers and foreign keys enabled.
///
/// Order of operations is critical:
/// 1. Insert all missing `message_attachment_blobs` links FIRST so every live blob is
///    anchored before any `DELETE` trigger runs.
/// 2. Remove stale `message_attachment_blobs` rows (firing `message_attachment_blobs_after_delete`
///    only for blobs with no remaining live link).
/// 3. Delete any remaining unreferenced `attachment_blobs` rows that had zero link rows,
///    double-checking `NOT EXISTS` in `message_attachment_blobs`.
///
/// `messages.attachments_json` is never mutated; dangling `blob_sha256` references are only
/// reported in [`AttachmentBlobGcReport::audit`].
pub(crate) fn gc_attachment_blobs_tx(
    conn: &Connection,
    cancel: Option<&IntegrityCheckCancel>,
) -> StoreResult<AttachmentBlobGcReport> {
    let plan = inspect_attachment_blobs_conn(conn, cancel)?;
    if !plan.audit.has_repairable_issues() {
        return Ok(AttachmentBlobGcReport {
            audit: plan.audit,
            links_rebuilt: 0,
            stale_links_removed: 0,
            orphaned_blobs_deleted: 0,
            reclaimed_bytes: 0,
        });
    }

    let mut links_rebuilt: u64 = 0;
    if !plan.missing_links.is_empty() {
        let mut insert_link = conn.prepare_cached(
            "INSERT OR IGNORE INTO message_attachment_blobs (message_id, sha256)
             VALUES (?1, ?2)",
        )?;
        for (message_id, sha256) in &plan.missing_links {
            check_cancelled(cancel)?;
            links_rebuilt = links_rebuilt
                .saturating_add(insert_link.execute(params![message_id, sha256])? as u64);
        }
    }

    let mut stale_links_removed: u64 = 0;
    if !plan.removable_stale_links.is_empty() {
        let mut delete_link = conn.prepare_cached(
            "DELETE FROM message_attachment_blobs WHERE message_id = ?1 AND sha256 = ?2",
        )?;
        for (message_id, sha256) in &plan.removable_stale_links {
            check_cancelled(cancel)?;
            stale_links_removed = stale_links_removed
                .saturating_add(delete_link.execute(params![message_id, sha256])? as u64);
        }
    }

    if !plan.orphan_blobs.is_empty() {
        let mut delete_blob = conn.prepare_cached(
            "DELETE FROM attachment_blobs
             WHERE sha256 = ?1
               AND NOT EXISTS (
                   SELECT 1 FROM message_attachment_blobs WHERE sha256 = ?1
               )",
        )?;
        for (sha256, _size) in &plan.orphan_blobs {
            check_cancelled(cancel)?;
            delete_blob.execute(params![sha256])?;
        }
    }

    let mut orphaned_blobs_deleted: u64 = 0;
    let mut reclaimed_bytes: u64 = 0;
    if !plan.orphan_blobs.is_empty() {
        let mut blob_exists =
            conn.prepare_cached("SELECT 1 FROM attachment_blobs WHERE sha256 = ?1")?;
        for (sha256, size) in &plan.orphan_blobs {
            check_cancelled(cancel)?;
            if !blob_exists.exists(params![sha256])? {
                orphaned_blobs_deleted = orphaned_blobs_deleted.saturating_add(1);
                reclaimed_bytes = reclaimed_bytes.saturating_add(*size);
            }
        }
    }

    Ok(AttachmentBlobGcReport {
        audit: plan.audit,
        links_rebuilt,
        stale_links_removed,
        orphaned_blobs_deleted,
        reclaimed_bytes,
    })
}

/// Runs a non-destructive read-only attachment-blob consistency audit on `store`.
pub fn audit_attachment_blobs(store: &Store) -> StoreResult<AttachmentBlobAuditReport> {
    store.audit_attachment_blobs()
}

/// Runs a non-destructive read-only attachment-blob consistency audit against `path`
/// using a dedicated read-only SQLite connection without migrating or modifying the file.
///
/// Rejects symlinks, non-regular files, symlinked or non-regular `-wal`/`-shm`/`-journal`
/// sidecars, empty or non-SQLite files, and unrelated or newer-schema databases without
/// modifying them.
pub fn audit_attachment_blobs_readonly_path(path: &Path) -> StoreResult<AttachmentBlobAuditReport> {
    crate::backup::validate_sqlite_file_header_with_context(path, "database", "database")?;
    let conn = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    conn.execute_batch("PRAGMA busy_timeout = 5000; PRAGMA query_only = ON;")?;
    let tx = conn.unchecked_transaction()?;
    crate::backup::validate_shale_schema_on_conn_with_context(&tx, "database")?;
    let report = audit_attachment_blobs_conn(&tx, None)?;
    tx.commit()?;
    Ok(report)
}

/// Runs a non-destructive attachment-blob link repair and orphan GC pass on `store`
/// inside a single `BEGIN IMMEDIATE` transaction without running full salvage.
pub fn gc_attachment_blobs(store: &Store) -> StoreResult<AttachmentBlobGcReport> {
    store.gc_attachment_blobs()
}

/// Content-addressed attachment blob operations.
impl Store {
    /// Reads `(mime, raw_bytes)` for a stored blob by its lowercase SHA-256 hex digest.
    pub fn get_attachment_blob(&self, sha256: &str) -> StoreResult<Option<(String, Vec<u8>)>> {
        self.with_read_conn(|conn| get_attachment_blob_conn(conn, sha256))
    }

    /// Runs a read-only attachment-blob consistency audit on a consistent WAL snapshot.
    pub fn audit_attachment_blobs(&self) -> StoreResult<AttachmentBlobAuditReport> {
        self.with_read_snapshot(|conn| audit_attachment_blobs_conn(conn, None))
    }

    /// Rebuilds missing `message_attachment_blobs` links, drops stale links, and
    /// garbage-collects unreferenced `attachment_blobs` atomically inside one
    /// `BEGIN IMMEDIATE` transaction without modifying `messages.attachments_json`.
    pub fn gc_attachment_blobs(&self) -> StoreResult<AttachmentBlobGcReport> {
        self.with_bookkeeping_tx(|tx| gc_attachment_blobs_tx(tx, None))
    }

    /// Background maintenance variant of [`Self::gc_attachment_blobs`] that checks
    /// `cancel` cooperatively and bounds `busy_timeout` so transient locks defer cleanly.
    pub(crate) fn gc_attachment_blobs_background(
        &self,
        cancel: &IntegrityCheckCancel,
    ) -> StoreResult<AttachmentBlobGcReport> {
        check_cancelled(Some(cancel))?;
        self.with_bookkeeping_tx_timeout(Some(std::time::Duration::from_millis(250)), |tx| {
            gc_attachment_blobs_tx(tx, Some(cancel))
        })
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
