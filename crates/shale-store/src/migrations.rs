//! Versioned schema migrations tracked in the `schema_migrations` table.
//!
//! Each migration runs inside its own transaction together with its bookkeeping
//! row, so a crash never leaves a half-applied schema. Migrations are
//! append-only: never edit a released migration, add a new one.

use rusqlite::{Connection, params};

use crate::error::{StoreError, StoreResult};

/// One forward-only schema migration.
pub struct Migration {
    pub version: i64,
    pub name: &'static str,
    pub sql: &'static str,
}

/// Schema version 1: core tables, indexes, FTS5 index and sync triggers.
///
/// Notes on invariants:
/// * `provider_configs` holds only the *name* of the keychain account, never a key.
/// * `mcp_servers.transport_json` holds env/header *names* only; values live in
///   the OS keychain under `mcp:<id>:env:<KEY>` / `mcp:<id>:header:<KEY>`.
/// * `messages.seq` is a stable integer rowid used as the FTS5 rowid so triggers
///   can update the index in O(log n). Attachments (possibly base64 blobs) live
///   in `attachments_json` and are never indexed.
const V1_INITIAL: &str = r#"
CREATE TABLE folders (
    id         TEXT PRIMARY KEY NOT NULL,
    name       TEXT NOT NULL,
    sort_order INTEGER NOT NULL DEFAULT 0
);

CREATE TABLE presets (
    id          TEXT PRIMARY KEY NOT NULL,
    name        TEXT NOT NULL,
    hotkey_slot INTEGER,
    sort_order  INTEGER NOT NULL DEFAULT 0,
    data_json   TEXT NOT NULL
);

CREATE TABLE conversations (
    id          TEXT PRIMARY KEY NOT NULL,
    title       TEXT NOT NULL,
    folder_id   TEXT REFERENCES folders(id) ON DELETE SET NULL,
    pinned      INTEGER NOT NULL DEFAULT 0,
    preset_id   TEXT,
    created_at  INTEGER NOT NULL,
    updated_at  INTEGER NOT NULL,
    active_leaf TEXT
);
CREATE INDEX idx_conversations_list   ON conversations(pinned DESC, updated_at DESC);
CREATE INDEX idx_conversations_folder ON conversations(folder_id);

CREATE TABLE messages (
    seq              INTEGER PRIMARY KEY AUTOINCREMENT,
    id               TEXT NOT NULL UNIQUE,
    conversation_id  TEXT NOT NULL REFERENCES conversations(id) ON DELETE CASCADE,
    parent_id        TEXT REFERENCES messages(id) DEFERRABLE INITIALLY DEFERRED,
    role             TEXT NOT NULL,
    content          TEXT NOT NULL,
    reasoning        TEXT,
    model_id         TEXT,
    provider_id      TEXT,
    attachments_json TEXT NOT NULL DEFAULT '[]',
    tool_calls_json  TEXT NOT NULL DEFAULT '[]',
    usage_json       TEXT,
    latency_json     TEXT,
    status_json      TEXT NOT NULL,
    created_at       INTEGER NOT NULL
);
CREATE INDEX idx_messages_conversation ON messages(conversation_id, created_at, seq);
CREATE INDEX idx_messages_parent       ON messages(parent_id);

CREATE TABLE provider_configs (
    id               TEXT PRIMARY KEY NOT NULL,
    kind             TEXT NOT NULL,
    display_name     TEXT NOT NULL,
    base_url         TEXT NOT NULL,
    enabled          INTEGER NOT NULL DEFAULT 1,
    keychain_account TEXT NOT NULL,
    sort_order       INTEGER NOT NULL DEFAULT 0
);

CREATE TABLE mcp_servers (
    id             TEXT PRIMARY KEY NOT NULL,
    name           TEXT NOT NULL,
    transport_json TEXT NOT NULL,
    enabled        INTEGER NOT NULL DEFAULT 1,
    sort_order     INTEGER NOT NULL DEFAULT 0
);

CREATE TABLE arena_sessions (
    id           TEXT PRIMARY KEY NOT NULL,
    prompt       TEXT NOT NULL,
    columns_json TEXT NOT NULL,
    winner       INTEGER,
    created_at   INTEGER NOT NULL
);
CREATE INDEX idx_arena_sessions_created ON arena_sessions(created_at DESC);

CREATE TABLE app_settings (
    key   TEXT PRIMARY KEY NOT NULL,
    value TEXT NOT NULL
);

CREATE VIRTUAL TABLE messages_fts USING fts5(
    content,
    conversation_id UNINDEXED,
    message_id UNINDEXED,
    tokenize = 'porter unicode61'
);

CREATE TRIGGER messages_fts_insert AFTER INSERT ON messages BEGIN
    INSERT INTO messages_fts(rowid, content, conversation_id, message_id)
    VALUES (new.seq, new.content, new.conversation_id, new.id);
END;

CREATE TRIGGER messages_fts_delete AFTER DELETE ON messages BEGIN
    DELETE FROM messages_fts WHERE rowid = old.seq;
END;

CREATE TRIGGER messages_fts_update AFTER UPDATE OF content, conversation_id ON messages BEGIN
    DELETE FROM messages_fts WHERE rowid = old.seq;
    INSERT INTO messages_fts(rowid, content, conversation_id, message_id)
    VALUES (new.seq, new.content, new.conversation_id, new.id);
END;
"#;

/// All migrations in ascending version order.
pub const MIGRATIONS: &[Migration] = &[Migration {
    version: 1,
    name: "initial_schema",
    sql: V1_INITIAL,
}];

/// Latest schema version known to this build.
#[must_use]
pub fn latest_version() -> i64 {
    MIGRATIONS.last().map_or(0, |m| m.version)
}

/// Returns the highest applied schema version (0 for a fresh database).
pub fn current_version(conn: &Connection) -> StoreResult<i64> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS schema_migrations (
            version    INTEGER PRIMARY KEY NOT NULL,
            name       TEXT NOT NULL,
            applied_at INTEGER NOT NULL
        );",
    )?;
    let v: Option<i64> = conn.query_row("SELECT MAX(version) FROM schema_migrations", [], |r| {
        r.get(0)
    })?;
    Ok(v.unwrap_or(0))
}

/// Applies every pending migration.
pub fn run(conn: &mut Connection) -> StoreResult<()> {
    let applied = current_version(conn)?;
    let latest = latest_version();
    if applied > latest {
        return Err(StoreError::SchemaTooNew {
            found: applied,
            supported: latest,
        });
    }
    for migration in MIGRATIONS.iter().filter(|m| m.version > applied) {
        let tx = conn.transaction()?;
        tx.execute_batch(migration.sql)?;
        tx.execute(
            "INSERT INTO schema_migrations (version, name, applied_at) VALUES (?1, ?2, ?3)",
            params![
                migration.version,
                migration.name,
                chrono::Utc::now().timestamp_micros()
            ],
        )?;
        tx.commit()?;
        tracing::debug!(
            version = migration.version,
            name = migration.name,
            "applied migration"
        );
    }
    Ok(())
}
