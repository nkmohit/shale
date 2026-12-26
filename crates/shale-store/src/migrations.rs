//! Versioned schema migrations tracked in the `schema_migrations` table.
//!
//! All pending migrations run in one transaction together with their bookkeeping
//! rows, so a crash never leaves a half-applied schema. Migrations are
//! append-only: never edit a released migration, add a new one.
//! `tests/issue_535_frozen_migrations.rs` pins every released migration; add an
//! entry and a schema fixture there when a new one ships.

use rusqlite::{Connection, TransactionBehavior, params};

use crate::error::{StoreError, StoreResult};
use crate::fts_text;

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

/// Schema version 2: local folder knowledge base tables, vector blobs, and
/// external-content FTS5 index with sync triggers.
const V2_LOCAL_KNOWLEDGE: &str = r#"
CREATE TABLE knowledge_folders (
    id              TEXT PRIMARY KEY NOT NULL,
    name            TEXT NOT NULL,
    root_path       TEXT NOT NULL,
    enabled         INTEGER NOT NULL DEFAULT 1,
    doc_count       INTEGER NOT NULL DEFAULT 0,
    chunk_count     INTEGER NOT NULL DEFAULT 0,
    last_indexed_at INTEGER
);
CREATE INDEX idx_knowledge_folders_enabled ON knowledge_folders(enabled, name);

CREATE TABLE knowledge_documents (
    id            TEXT PRIMARY KEY NOT NULL,
    folder_id     TEXT NOT NULL REFERENCES knowledge_folders(id) ON DELETE CASCADE,
    relative_path TEXT NOT NULL,
    content_hash  TEXT NOT NULL,
    byte_size     INTEGER NOT NULL,
    modified_unix INTEGER NOT NULL,
    line_count    INTEGER NOT NULL,
    UNIQUE(folder_id, relative_path)
);
CREATE INDEX idx_knowledge_documents_folder ON knowledge_documents(folder_id);

CREATE TABLE knowledge_chunks (
    seq           INTEGER PRIMARY KEY AUTOINCREMENT,
    id            TEXT NOT NULL UNIQUE,
    folder_id     TEXT NOT NULL REFERENCES knowledge_folders(id) ON DELETE CASCADE,
    document_id   TEXT NOT NULL REFERENCES knowledge_documents(id) ON DELETE CASCADE,
    relative_path TEXT NOT NULL,
    start_line    INTEGER NOT NULL,
    end_line      INTEGER NOT NULL,
    content       TEXT NOT NULL,
    vector_blob   BLOB NOT NULL
);
CREATE INDEX idx_knowledge_chunks_folder   ON knowledge_chunks(folder_id);
CREATE INDEX idx_knowledge_chunks_document ON knowledge_chunks(document_id);

CREATE VIRTUAL TABLE knowledge_chunks_fts USING fts5(
    content,
    relative_path,
    content='knowledge_chunks',
    content_rowid='seq',
    tokenize='porter unicode61'
);

CREATE TRIGGER knowledge_chunks_fts_insert AFTER INSERT ON knowledge_chunks BEGIN
    INSERT INTO knowledge_chunks_fts(rowid, content, relative_path)
    VALUES (new.seq, new.content, new.relative_path);
END;

CREATE TRIGGER knowledge_chunks_fts_delete AFTER DELETE ON knowledge_chunks BEGIN
    INSERT INTO knowledge_chunks_fts(knowledge_chunks_fts, rowid, content, relative_path)
    VALUES ('delete', old.seq, old.content, old.relative_path);
END;

CREATE TRIGGER knowledge_chunks_fts_update AFTER UPDATE OF content, relative_path ON knowledge_chunks BEGIN
    INSERT INTO knowledge_chunks_fts(knowledge_chunks_fts, rowid, content, relative_path)
    VALUES ('delete', old.seq, old.content, old.relative_path);
    INSERT INTO knowledge_chunks_fts(rowid, content, relative_path)
    VALUES (new.seq, new.content, new.relative_path);
END;
"#;

/// Schema version 3: optional per-server MCP tool-call timeout override.
const V3_MCP_TOOL_TIMEOUT: &str = r#"
ALTER TABLE mcp_servers ADD COLUMN tool_timeout_secs INTEGER;
"#;

/// Schema version 4: deduplicate any pre-existing `knowledge_folders` rows
/// sharing the same canonical `root_path` and enforce uniqueness going forward.
const V4_KNOWLEDGE_FOLDERS_UNIQUE_ROOT_PATH: &str = r#"
DELETE FROM knowledge_chunks
WHERE folder_id IN (
    SELECT kf.id FROM knowledge_folders kf
    WHERE kf.rowid NOT IN (
        SELECT MIN(rowid) FROM knowledge_folders GROUP BY root_path
    )
);

DELETE FROM knowledge_documents
WHERE folder_id IN (
    SELECT kf.id FROM knowledge_folders kf
    WHERE kf.rowid NOT IN (
        SELECT MIN(rowid) FROM knowledge_folders GROUP BY root_path
    )
);

DELETE FROM knowledge_folders
WHERE rowid NOT IN (
    SELECT MIN(rowid) FROM knowledge_folders GROUP BY root_path
);

CREATE UNIQUE INDEX IF NOT EXISTS idx_knowledge_folders_root_path
    ON knowledge_folders(root_path);
"#;

/// Schema version 5: defer FTS5 indexing for in-progress (`pending`/`streaming`)
/// messages until they transition to a finalized state (`complete`, `cancelled`,
/// `error`), avoiding quadratic FTS5 delete/tokenize/insert churn during
/// streaming checkpoints while keeping finalized edits and crash recovery
/// indexed automatically.
const V5_DEFER_STREAMING_FTS: &str = r#"
DROP TRIGGER IF EXISTS messages_fts_insert;
DROP TRIGGER IF EXISTS messages_fts_update;
DROP TRIGGER IF EXISTS messages_fts_update_to_in_progress;

DELETE FROM messages_fts
WHERE rowid IN (
    SELECT seq FROM messages
    WHERE json_extract(status_json, '$.status') IN ('pending', 'streaming')
);

CREATE TRIGGER messages_fts_insert AFTER INSERT ON messages
WHEN COALESCE(json_extract(new.status_json, '$.status'), '') NOT IN ('pending', 'streaming')
BEGIN
    INSERT INTO messages_fts(rowid, content, conversation_id, message_id)
    VALUES (new.seq, new.content, new.conversation_id, new.id);
END;

CREATE TRIGGER messages_fts_update AFTER UPDATE OF content, conversation_id, status_json ON messages
WHEN COALESCE(json_extract(new.status_json, '$.status'), '') NOT IN ('pending', 'streaming')
 AND (
    COALESCE(json_extract(old.status_json, '$.status'), '') IN ('pending', 'streaming')
    OR new.content != old.content
    OR new.conversation_id != old.conversation_id
 )
BEGIN
    DELETE FROM messages_fts WHERE rowid = old.seq;
    INSERT INTO messages_fts(rowid, content, conversation_id, message_id)
    VALUES (new.seq, new.content, new.conversation_id, new.id);
END;

CREATE TRIGGER messages_fts_update_to_in_progress AFTER UPDATE OF status_json ON messages
WHEN COALESCE(json_extract(old.status_json, '$.status'), '') NOT IN ('pending', 'streaming')
 AND COALESCE(json_extract(new.status_json, '$.status'), '') IN ('pending', 'streaming')
BEGIN
    DELETE FROM messages_fts WHERE rowid = old.seq;
END;
"#;

/// Schema version 6: denormalized sidebar summary columns on `conversations`,
/// real `status` and token-count columns on `messages`, and partial indexes
/// for fast startup recovery and SQL `GROUP BY` cost aggregation.
const V6_PERF_SIDEBAR_AND_COST_INDEXES: &str = r#"
ALTER TABLE conversations ADD COLUMN message_count INTEGER NOT NULL DEFAULT 0;
ALTER TABLE conversations ADD COLUMN last_preview TEXT;

UPDATE conversations
SET
    message_count = (SELECT COUNT(*) FROM messages m WHERE m.conversation_id = conversations.id),
    last_preview = (
        SELECT substr(m.content, 1, 160)
        FROM messages m
        WHERE m.conversation_id = conversations.id
        ORDER BY m.created_at DESC, m.seq DESC
        LIMIT 1
    );

CREATE TRIGGER messages_conv_summary_insert AFTER INSERT ON messages BEGIN
    UPDATE conversations
    SET
        message_count = message_count + 1,
        last_preview = (
            SELECT substr(m.content, 1, 160)
            FROM messages m
            WHERE m.conversation_id = new.conversation_id
            ORDER BY m.created_at DESC, m.seq DESC
            LIMIT 1
        )
    WHERE id = new.conversation_id;
END;

CREATE TRIGGER messages_conv_summary_update AFTER UPDATE OF content ON messages
WHEN old.content IS NOT new.content
BEGIN
    UPDATE conversations
    SET last_preview = (
        SELECT substr(m.content, 1, 160)
        FROM messages m
        WHERE m.conversation_id = new.conversation_id
        ORDER BY m.created_at DESC, m.seq DESC
        LIMIT 1
    )
    WHERE id = new.conversation_id;
END;

CREATE TRIGGER messages_conv_summary_delete AFTER DELETE ON messages BEGIN
    UPDATE conversations
    SET
        message_count = MAX(0, message_count - 1),
        last_preview = (
            SELECT substr(m.content, 1, 160)
            FROM messages m
            WHERE m.conversation_id = old.conversation_id
            ORDER BY m.created_at DESC, m.seq DESC
            LIMIT 1
        )
    WHERE id = old.conversation_id;
END;

ALTER TABLE messages ADD COLUMN status TEXT NOT NULL DEFAULT 'complete';
UPDATE messages
SET status = COALESCE(json_extract(status_json, '$.status'), 'complete');

CREATE INDEX idx_messages_in_progress
    ON messages(status)
    WHERE status IN ('pending', 'streaming');

ALTER TABLE messages ADD COLUMN usage_input_tokens INTEGER;
ALTER TABLE messages ADD COLUMN usage_output_tokens INTEGER;
ALTER TABLE messages ADD COLUMN usage_reasoning_tokens INTEGER;
ALTER TABLE messages ADD COLUMN usage_cached_tokens INTEGER;
ALTER TABLE messages ADD COLUMN usage_cache_creation_tokens INTEGER;

UPDATE messages
SET
    usage_input_tokens = CAST(COALESCE(json_extract(usage_json, '$.input_tokens'), 0) AS INTEGER),
    usage_output_tokens = CAST(COALESCE(json_extract(usage_json, '$.output_tokens'), 0) AS INTEGER),
    usage_reasoning_tokens = CAST(COALESCE(json_extract(usage_json, '$.reasoning_tokens'), 0) AS INTEGER),
    usage_cached_tokens = CAST(COALESCE(json_extract(usage_json, '$.cached_tokens'), 0) AS INTEGER),
    usage_cache_creation_tokens = CAST(COALESCE(json_extract(usage_json, '$.cache_creation_tokens'), 0) AS INTEGER)
WHERE usage_json IS NOT NULL
  AND json_valid(usage_json)
  AND json_type(usage_json, '$.input_tokens') = 'integer'
  AND json_type(usage_json, '$.output_tokens') = 'integer';

CREATE INDEX idx_messages_usage_period
    ON messages(created_at, provider_id, model_id)
    WHERE usage_input_tokens IS NOT NULL
      AND provider_id IS NOT NULL
      AND model_id IS NOT NULL;
"#;

/// Schema version 7: optional neural semantic embedding storage on
/// `knowledge_chunks` alongside the built-in 256-byte lexical feature-hashed
/// `vector_blob` fallback.
const V7_KNOWLEDGE_SEMANTIC_EMBEDDINGS: &str = r#"
ALTER TABLE knowledge_chunks ADD COLUMN semantic_vector_blob BLOB;
ALTER TABLE knowledge_chunks ADD COLUMN semantic_model TEXT;
CREATE INDEX idx_knowledge_chunks_semantic_model
    ON knowledge_chunks(folder_id, semantic_model)
    WHERE semantic_vector_blob IS NOT NULL;
"#;

/// Schema version 8: persisted `/` slash-command prompt template library.
const V8_PROMPT_TEMPLATES: &str = r#"
CREATE TABLE prompt_templates (
    id          TEXT PRIMARY KEY NOT NULL,
    slug        TEXT NOT NULL UNIQUE,
    title       TEXT NOT NULL,
    description TEXT NOT NULL DEFAULT '',
    category    TEXT NOT NULL DEFAULT 'custom',
    body        TEXT NOT NULL,
    tags_json   TEXT NOT NULL DEFAULT '[]',
    is_global   INTEGER NOT NULL DEFAULT 1,
    is_builtin  INTEGER NOT NULL DEFAULT 0,
    use_count   INTEGER NOT NULL DEFAULT 0,
    updated_at  INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX idx_prompt_templates_usage ON prompt_templates(use_count DESC, slug ASC);
"#;

/// Schema version 9: index Chinese, Japanese, Korean, Thai and similar text one
/// character per token, so words inside an unspaced sentence can be found.
///
/// `shale_fts_text` is the application-defined function from [`crate::fts_text`].
/// The triggers are otherwise identical to version 5.
///
/// Rows indexed before this version are not converted here, because that can take
/// seconds and migrations run before the first window opens. The setting written
/// at the end (`fts_text::REINDEX_BEFORE_SETTING_KEY`) marks them as pending for
/// `Store::reindex_unspaced_text_batch`, which the app runs in the background.
const V9_FTS_UNSPACED_SCRIPTS: &str = r#"
DROP TRIGGER IF EXISTS messages_fts_insert;
DROP TRIGGER IF EXISTS messages_fts_update;

CREATE TRIGGER messages_fts_insert AFTER INSERT ON messages
WHEN COALESCE(json_extract(new.status_json, '$.status'), '') NOT IN ('pending', 'streaming')
BEGIN
    INSERT INTO messages_fts(rowid, content, conversation_id, message_id)
    VALUES (new.seq, shale_fts_text(new.content), new.conversation_id, new.id);
END;

CREATE TRIGGER messages_fts_update AFTER UPDATE OF content, conversation_id, status_json ON messages
WHEN COALESCE(json_extract(new.status_json, '$.status'), '') NOT IN ('pending', 'streaming')
 AND (
    COALESCE(json_extract(old.status_json, '$.status'), '') IN ('pending', 'streaming')
    OR new.content != old.content
    OR new.conversation_id != old.conversation_id
 )
BEGIN
    DELETE FROM messages_fts WHERE rowid = old.seq;
    INSERT INTO messages_fts(rowid, content, conversation_id, message_id)
    VALUES (new.seq, shale_fts_text(new.content), new.conversation_id, new.id);
END;

INSERT OR REPLACE INTO app_settings (key, value)
SELECT 'search.unspaced_reindex_before', CAST(MAX(seq) + 1 AS TEXT)
FROM messages
HAVING MAX(seq) IS NOT NULL;
"#;

/// Schema version 10: usage ledger that keeps spend after its chat or Arena
/// session is deleted.
///
/// `usage_ledger` deliberately stores no conversation, message, or session
/// identifier. The link runs the other way (`messages.usage_ledger_id`,
/// `arena_sessions.usage_ledger_ids_json`), so it disappears with the deleted
/// row and leaves only amounts, model, source, and time behind.
const V10_USAGE_LEDGER: &str = r#"
CREATE TABLE usage_ledger (
    id                    INTEGER PRIMARY KEY AUTOINCREMENT,
    source                TEXT NOT NULL,
    provider_id           TEXT NOT NULL,
    model_id              TEXT NOT NULL,
    occurred_at           INTEGER NOT NULL,
    input_tokens          INTEGER NOT NULL DEFAULT 0,
    output_tokens         INTEGER NOT NULL DEFAULT 0,
    reasoning_tokens      INTEGER NOT NULL DEFAULT 0,
    cached_tokens         INTEGER NOT NULL DEFAULT 0,
    cache_creation_tokens INTEGER NOT NULL DEFAULT 0,
    cost_usd              REAL,
    request_count         INTEGER NOT NULL DEFAULT 1
);
CREATE INDEX idx_usage_ledger_occurred ON usage_ledger(occurred_at);

ALTER TABLE messages ADD COLUMN usage_ledger_id INTEGER;
ALTER TABLE arena_sessions ADD COLUMN usage_ledger_ids_json TEXT NOT NULL DEFAULT '{}';

-- Reusing messages.seq as the ledger id links each seeded pair directly.
INSERT INTO usage_ledger (id, source, provider_id, model_id, occurred_at, input_tokens,
    output_tokens, reasoning_tokens, cached_tokens, cache_creation_tokens, request_count)
SELECT seq, 'chat', provider_id, model_id, created_at, usage_input_tokens,
    COALESCE(usage_output_tokens, 0), COALESCE(usage_reasoning_tokens, 0),
    COALESCE(usage_cached_tokens, 0), COALESCE(usage_cache_creation_tokens, 0),
    CASE WHEN json_valid(tool_calls_json) AND json_array_length(tool_calls_json) > 0
         THEN (SELECT MAX(COALESCE(json_extract(call.value, '$.round_index'), 0))
               FROM json_each(tool_calls_json) call) + 1 + (status = 'complete')
         ELSE 1 END
FROM messages
WHERE usage_input_tokens IS NOT NULL AND provider_id IS NOT NULL AND model_id IS NOT NULL;

UPDATE messages SET usage_ledger_id = seq
WHERE usage_input_tokens IS NOT NULL AND provider_id IS NOT NULL AND model_id IS NOT NULL;

CREATE TEMP TABLE usage_ledger_arena_seed AS
SELECT (SELECT COALESCE(MAX(id), 0) FROM usage_ledger)
           + ROW_NUMBER() OVER (ORDER BY a.created_at, a.id, col.key) AS ledger_id,
       a.id AS session_id,
       a.created_at AS occurred_at,
       col.key AS column_index,
       col.value AS column_json
FROM arena_sessions a,
     json_each(CASE WHEN json_valid(a.columns_json) THEN a.columns_json ELSE '[]' END) col
WHERE col.type = 'object'
  AND json_type(col.value, '$.usage') = 'object'
  AND json_type(col.value, '$.provider_kind') = 'text'
  AND COALESCE(json_extract(col.value, '$.model_id'), '') != '';

INSERT INTO usage_ledger (id, source, provider_id, model_id, occurred_at, input_tokens,
    output_tokens, reasoning_tokens, cached_tokens, cache_creation_tokens, cost_usd)
SELECT ledger_id, 'arena',
    json_extract(column_json, '$.provider_kind'),
    json_extract(column_json, '$.model_id'),
    occurred_at,
    CAST(COALESCE(json_extract(column_json, '$.usage.input_tokens'), 0) AS INTEGER),
    CAST(COALESCE(json_extract(column_json, '$.usage.output_tokens'), 0) AS INTEGER),
    CAST(COALESCE(json_extract(column_json, '$.usage.reasoning_tokens'), 0) AS INTEGER),
    CAST(COALESCE(json_extract(column_json, '$.usage.cached_tokens'), 0) AS INTEGER),
    CAST(COALESCE(json_extract(column_json, '$.usage.cache_creation_tokens'), 0) AS INTEGER),
    CASE WHEN json_type(column_json, '$.cost_usd') IN ('integer', 'real')
              AND json_extract(column_json, '$.cost_usd') >= 0
         THEN json_extract(column_json, '$.cost_usd') END
FROM usage_ledger_arena_seed;

UPDATE arena_sessions
SET usage_ledger_ids_json = (
    SELECT json_group_object(CAST(column_index AS TEXT), ledger_id)
    FROM usage_ledger_arena_seed WHERE session_id = arena_sessions.id
)
WHERE id IN (SELECT session_id FROM usage_ledger_arena_seed);

DROP TABLE usage_ledger_arena_seed;
"#;

/// The part of migration 10 that fills an empty ledger from stored messages and Arena
/// sessions, for a database rescue: there the migration ran before the rows were copied.
pub(crate) fn usage_ledger_backfill() -> &'static str {
    let start = V10_USAGE_LEDGER
        .find("-- Reusing messages.seq")
        .unwrap_or_default();
    &V10_USAGE_LEDGER[start..]
}

/// Schema version 11: which provider card and endpoint wrote a message's
/// reasoning. Existing rows stay `NULL` (unknown), so theirs is never replayed.
const V11_MESSAGE_REASONING_ORIGIN: &str = r#"
ALTER TABLE messages ADD COLUMN reasoning_origin TEXT;
"#;

/// Schema version 12: JSON report of the files the last index run of a knowledge
/// folder left out (`NULL` until the folder is indexed by a build that writes it).
const V12_KNOWLEDGE_INDEX_REPORT: &str = r#"
ALTER TABLE knowledge_folders ADD COLUMN index_report_json TEXT;
"#;

/// Schema version 13: per-conversation knowledge folder overrides.
///
/// Rows are sparse. A conversation without a row for a folder follows
/// `knowledge_folders.enabled`, so conversations that predate this migration
/// keep retrieving from the folders they already used.
const V13_CONVERSATION_KNOWLEDGE_FOLDERS: &str = r#"
CREATE TABLE conversation_knowledge_folders (
    conversation_id TEXT NOT NULL REFERENCES conversations(id) ON DELETE CASCADE,
    folder_id       TEXT NOT NULL REFERENCES knowledge_folders(id) ON DELETE CASCADE,
    enabled         INTEGER NOT NULL,
    PRIMARY KEY (conversation_id, folder_id)
) WITHOUT ROWID;
CREATE INDEX idx_conversation_knowledge_folders_folder
    ON conversation_knowledge_folders(folder_id);
"#;

/// Schema version 14: the sources each reply was based on, as a
/// JSON array of `shale_core::KnowledgeCitation`. Older replies keep an empty
/// list, because their sources were never saved.
const V14_MESSAGE_CITATIONS: &str = r#"
ALTER TABLE messages ADD COLUMN citations_json TEXT NOT NULL DEFAULT '[]';
"#;

/// Schema version 15: where a conversation title came from, so that deleting the message
/// behind an automatic title can replace the title too.
///
/// `NULL` means not recorded (every title written before this version), `user` means typed
/// by the user, anything else is the id of the deepest message the title was made from.
const V15_CONVERSATION_TITLE_SOURCE: &str = r#"
ALTER TABLE conversations ADD COLUMN title_source TEXT;
"#;

/// Schema version 16: the child last viewed at each fork, so branch choices off
/// the active path survive a reload.
///
/// There is deliberately no foreign key on the message ids: loading ignores
/// stale pairs, and the conversation cascade removes the rows. Existing
/// databases only know their active path, so that is recorded here before the
/// next branch switch moves `active_leaf` away from it. Conversations without a
/// fork cannot produce a row, so their messages are not read.
const V16_BRANCH_CHOICES: &str = r#"
CREATE TABLE branch_choices (
    conversation_id TEXT NOT NULL REFERENCES conversations(id) ON DELETE CASCADE,
    parent_id       TEXT NOT NULL,
    child_id        TEXT NOT NULL,
    PRIMARY KEY (conversation_id, parent_id)
) WITHOUT ROWID;

WITH RECURSIVE ancestry(conversation_id, child_id, parent_id) AS (
    SELECT c.id, m.id, m.parent_id
    FROM conversations c
    JOIN messages m ON m.id = c.active_leaf AND m.conversation_id = c.id
    WHERE c.id IN (
        SELECT f.conversation_id FROM messages f WHERE f.id IN (
            SELECT parent_id FROM messages WHERE parent_id IS NOT NULL
            GROUP BY parent_id HAVING COUNT(*) > 1
        )
    )
    UNION
    SELECT a.conversation_id, m.id, m.parent_id
    FROM ancestry a
    JOIN messages m ON m.id = a.parent_id
)
INSERT OR IGNORE INTO branch_choices (conversation_id, parent_id, child_id)
SELECT a.conversation_id, a.parent_id, a.child_id
FROM ancestry a
WHERE EXISTS (
    SELECT 1 FROM messages s WHERE s.parent_id = a.parent_id AND s.id <> a.child_id
);
"#;

/// The part of migration 16 that records the active path of every conversation, for a
/// database rescue: there the migration ran before the rows were copied.
pub(crate) fn branch_choices_backfill() -> &'static str {
    let start = V16_BRANCH_CHOICES
        .find("WITH RECURSIVE")
        .unwrap_or_default();
    &V16_BRANCH_CHOICES[start..]
}

/// Schema version 17: conversation that an Arena run continues.
const V17_ARENA_CONTEXT: &str = r#"
ALTER TABLE arena_sessions ADD COLUMN context_json TEXT;
"#;

/// Schema version 18: remember which FTS5 indexes still hold deleted words.
///
/// Deleting an FTS5 row only appends a tombstone. The words and positions of
/// the deleted text stay readable in older index segments until those are
/// merged. The triggers record that durably, in the same transaction as the
/// delete, and [`crate::maintenance::StorageMaintenance`] merges the segments
/// in the background. FTS5's own `secure-delete` option is not used because it
/// makes each deleted message take several milliseconds on a large index.
///
/// Both indexes start out queued, to clear what earlier versions left behind.
const V18_FTS_PURGE_QUEUE: &str = r#"
CREATE TABLE fts_purge_queue (
    fts_table TEXT PRIMARY KEY NOT NULL
) WITHOUT ROWID;
INSERT INTO fts_purge_queue(fts_table) VALUES ('messages_fts'), ('knowledge_chunks_fts');

CREATE TRIGGER messages_fts_purge_after_delete AFTER DELETE ON messages BEGIN
    INSERT OR IGNORE INTO fts_purge_queue(fts_table) VALUES ('messages_fts');
END;

CREATE TRIGGER messages_fts_purge_after_update AFTER UPDATE OF content, status_json ON messages
WHEN COALESCE(json_extract(old.status_json, '$.status'), '') NOT IN ('pending', 'streaming')
 AND (
    new.content != old.content
    OR COALESCE(json_extract(new.status_json, '$.status'), '') IN ('pending', 'streaming')
 )
BEGIN
    INSERT OR IGNORE INTO fts_purge_queue(fts_table) VALUES ('messages_fts');
END;

CREATE TRIGGER knowledge_fts_purge_after_delete AFTER DELETE ON knowledge_chunks BEGIN
    INSERT OR IGNORE INTO fts_purge_queue(fts_table) VALUES ('knowledge_chunks_fts');
END;

CREATE TRIGGER knowledge_fts_purge_after_update
AFTER UPDATE OF content, relative_path ON knowledge_chunks BEGIN
    INSERT OR IGNORE INTO fts_purge_queue(fts_table) VALUES ('knowledge_chunks_fts');
END;
"#;

/// Schema version 19: where the text came from that a reply or summary was written from, as a JSON
/// list. `NULL` for messages saved before this was recorded.
const V19_MESSAGE_OUTSIDE_ORIGINS: &str = r#"
ALTER TABLE messages ADD COLUMN outside_origins_json TEXT;
"#;

/// Schema version 20: number of pictures that a reply made, for its price.
///
/// The ledger has it too, because some models are sold per picture.
const V20_GENERATED_IMAGES: &str = r#"
ALTER TABLE messages ADD COLUMN generated_images INTEGER NOT NULL DEFAULT 0;
ALTER TABLE usage_ledger ADD COLUMN generated_images INTEGER NOT NULL DEFAULT 0;
"#;

/// Schema version 21: the price that was decided when a reply was made
/// ([`shale_core::ReplyPricing`]). Existing replies keep NULL and are priced by model name,
/// because nothing tells which server they came from.
const V21_REPLY_PRICING: &str = r#"
ALTER TABLE messages ADD COLUMN pricing_json TEXT;
ALTER TABLE usage_ledger ADD COLUMN pricing_json TEXT;
"#;

/// Schema version 22: what each conversation continues with, so reopening a chat keeps its
/// provider card, model, parameters and system prompt.
///
/// `endpoint_class` and `model_chosen` are not needed to send a message. They record whether the
/// chat ran on this machine and whether the user picked the model, which cannot be found out
/// once the card is gone. Existing chats keep `NULL`, because nothing recorded it for them.
const V22_CONVERSATION_MODEL_BINDING: &str = r#"
ALTER TABLE conversations ADD COLUMN provider_id TEXT;
ALTER TABLE conversations ADD COLUMN provider_kind TEXT;
ALTER TABLE conversations ADD COLUMN model_id TEXT;
ALTER TABLE conversations ADD COLUMN endpoint_class TEXT;
ALTER TABLE conversations ADD COLUMN scanned_url TEXT;
ALTER TABLE conversations ADD COLUMN model_chosen INTEGER NOT NULL DEFAULT 0;
ALTER TABLE conversations ADD COLUMN params_json TEXT;
"#;

/// Schema version 23: instructions and default preset of a folder, and the copy that
/// each chat keeps of them.
///
/// `default_preset_id` has no foreign key, like `conversations.preset_id`: a preset that
/// no longer exists is skipped when the instructions are resolved.
const V23_FOLDER_INSTRUCTIONS: &str = r#"
ALTER TABLE folders ADD COLUMN instructions TEXT;
ALTER TABLE folders ADD COLUMN default_preset_id TEXT;
ALTER TABLE conversations ADD COLUMN folder_context_json TEXT;
"#;

/// Schema version 24: ratings the user gives to chat replies and Arena columns, one row per rated reply.
///
/// `provider_id`, `model_id` and `replied_at` are copied from the reply, where they
/// never change once it is finished, so the per-model summary walks one covering
/// index, already in group order, however many messages there are. `conversation_id` serves
/// loading a chat.
/// Rows go away with their reply through the foreign keys.
const V24_REPLY_RATINGS: &str = r#"
CREATE TABLE reply_ratings (
    id               INTEGER PRIMARY KEY,
    message_id       TEXT UNIQUE REFERENCES messages(id) ON DELETE CASCADE,
    conversation_id  TEXT,
    arena_session_id TEXT REFERENCES arena_sessions(id) ON DELETE CASCADE,
    arena_column     INTEGER,
    provider_id      TEXT NOT NULL,
    model_id         TEXT NOT NULL,
    replied_at       INTEGER NOT NULL,
    rating           INTEGER NOT NULL CHECK (rating IN (-1, 1)),
    note             TEXT,
    UNIQUE (arena_session_id, arena_column),
    CHECK ((message_id IS NULL) <> (arena_session_id IS NULL))
);
CREATE INDEX idx_reply_ratings_conversation ON reply_ratings(conversation_id);
CREATE INDEX idx_reply_ratings_summary
    ON reply_ratings(provider_id, model_id, replied_at, rating);
"#;

/// Schema version 25: bookkeeping for opt-in multi-device sync. Every table stays
/// empty until the user turns sync on, and none of them holds key material.
///
/// * `sync_profile`: the single row describing this device's setup.
/// * `sync_own_ids`: every device id this database has ever used.
/// * `sync_files`: every change file written or applied here, and its place in
///   its log. `causes` is kept for files that delete something or follow a gap.
/// * `sync_chains`: a log, or the part of one that branched off another.
/// * `sync_missing`: files that are known to exist but could not be read, and
///   since when. `given_up` means that later files no longer wait for them.
/// * `sync_records`: last synced version of every record. `absent` means that
///   there is no local row for it, because it was deleted or is being fetched.
/// * `sync_deletions`: every deletion found in the log.
/// * `sync_incomplete`: chats that exist but lack content that is in the log.
/// * `sync_outbox`: sealed files not uploaded yet.
/// * `sync_backup`: unsent content that a restored database started with.
/// * `sync_history`: values found while the log is read again, until that is done.
/// * `sync_conflicts`: losing values of concurrent edits, kept for recovery.
const V25_SYNC: &str = r#"
CREATE TABLE sync_profile (
    id             INTEGER PRIMARY KEY NOT NULL CHECK (id = 1),
    folder         TEXT NOT NULL,
    vault_id       TEXT NOT NULL,
    device_id      TEXT NOT NULL,
    next_seq       INTEGER NOT NULL,
    last_hlc       INTEGER NOT NULL,
    joining        INTEGER NOT NULL,
    rereading      INTEGER NOT NULL,
    restored_from  TEXT,
    last_synced_at INTEGER,
    database_file  TEXT
);

CREATE TABLE sync_own_ids (
    device_id TEXT PRIMARY KEY NOT NULL
);

CREATE TABLE sync_files (
    file_id       TEXT PRIMARY KEY NOT NULL,
    device_id     TEXT NOT NULL,
    seq           INTEGER NOT NULL,
    chain         INTEGER NOT NULL,
    previous_id   TEXT,
    restored_from TEXT,
    causes        TEXT
) WITHOUT ROWID;
CREATE INDEX idx_sync_files_chain ON sync_files(chain, seq);
CREATE INDEX idx_sync_files_device ON sync_files(device_id, seq);

CREATE TABLE sync_chains (
    chain        INTEGER PRIMARY KEY NOT NULL,
    parent_chain INTEGER,
    parent_seq   INTEGER NOT NULL
);

CREATE TABLE sync_missing (
    file_id   TEXT PRIMARY KEY NOT NULL,
    device_id TEXT NOT NULL,
    seq       INTEGER NOT NULL,
    chain     INTEGER,
    since     INTEGER NOT NULL,
    given_up  INTEGER NOT NULL
);

CREATE TABLE sync_records (
    kind            TEXT NOT NULL,
    id              TEXT NOT NULL,
    conversation_id TEXT,
    hash            TEXT NOT NULL,
    hlc             INTEGER NOT NULL,
    file_id         TEXT NOT NULL,
    absent          INTEGER NOT NULL,
    PRIMARY KEY (kind, id)
) WITHOUT ROWID;
CREATE INDEX idx_sync_records_conversation
    ON sync_records(conversation_id)
    WHERE conversation_id IS NOT NULL;

CREATE TABLE sync_deletions (
    kind    TEXT NOT NULL,
    id      TEXT NOT NULL,
    file_id TEXT NOT NULL,
    hlc     INTEGER NOT NULL,
    PRIMARY KEY (kind, id, file_id)
) WITHOUT ROWID;

CREATE TABLE sync_incomplete (
    conversation_id TEXT PRIMARY KEY NOT NULL
);

CREATE TABLE sync_outbox (
    position INTEGER PRIMARY KEY NOT NULL,
    file_id  TEXT NOT NULL,
    changes  INTEGER NOT NULL,
    sealed   BLOB NOT NULL
);

CREATE TABLE sync_backup (
    kind TEXT NOT NULL,
    id   TEXT NOT NULL,
    hash TEXT NOT NULL,
    PRIMARY KEY (kind, id)
) WITHOUT ROWID;

CREATE TABLE sync_history (
    kind    TEXT NOT NULL,
    id      TEXT NOT NULL,
    hash    TEXT NOT NULL,
    hlc     INTEGER NOT NULL,
    file_id TEXT NOT NULL,
    PRIMARY KEY (kind, id, hash)
) WITHOUT ROWID;

CREATE TABLE sync_conflicts (
    kind            TEXT NOT NULL,
    record_id       TEXT NOT NULL,
    file_id         TEXT NOT NULL,
    hlc             INTEGER NOT NULL,
    conversation_id TEXT,
    payload_json    TEXT NOT NULL,
    hash            TEXT NOT NULL,
    recorded_at     INTEGER NOT NULL,
    own             INTEGER NOT NULL,
    unsettled       INTEGER NOT NULL,
    PRIMARY KEY (kind, record_id, file_id, hlc)
);
CREATE INDEX idx_sync_conflicts_conversation
    ON sync_conflicts(conversation_id)
    WHERE conversation_id IS NOT NULL;

-- Conflict values outlive sync itself, so a deleted chat must take its own text
-- along on every path, also while sync is off.
CREATE TRIGGER sync_conflicts_conversation_deleted
AFTER DELETE ON conversations BEGIN
    DELETE FROM sync_conflicts WHERE conversation_id = old.id;
END;

CREATE TRIGGER sync_conflicts_message_deleted
AFTER DELETE ON messages BEGIN
    DELETE FROM sync_conflicts WHERE kind = 'message' AND record_id = old.id;
END;
"#;

/// Schema version 26: extend `messages_fts` to index `reasoning`, flattened
/// tool-call metadata/arguments/outputs (`tool_text`), and attachment names and
/// clean decoded text (`attachment_text`), and add `conversations_fts` (keyed
/// by a `VACUUM`-stable `conversations_fts_keys` rowid map) for conversation titles.
///
/// Preserves existing `messages_fts.content` verbatim (so any pending V9
/// background unspaced-script re-index stays accurate), preserves V5 streaming
/// deferral (`pending`/`streaming` messages are excluded until finalized), and
/// wires `fts_purge_queue` for every indexed column so deleted text leaves the
/// database during background maintenance.
const V26_FTS_EXTENDED_FIELDS: &str = r#"
CREATE TEMP TABLE old_messages_fts_content (
    rowid   INTEGER PRIMARY KEY,
    content TEXT NOT NULL
);
INSERT INTO old_messages_fts_content(rowid, content)
SELECT rowid, content FROM messages_fts;

DROP TRIGGER IF EXISTS messages_fts_insert;
DROP TRIGGER IF EXISTS messages_fts_delete;
DROP TRIGGER IF EXISTS messages_fts_update;
DROP TRIGGER IF EXISTS messages_fts_update_to_in_progress;
DROP TRIGGER IF EXISTS messages_fts_purge_after_update;
DROP TABLE messages_fts;

CREATE VIRTUAL TABLE messages_fts USING fts5(
    content,
    reasoning,
    tool_text,
    attachment_text,
    conversation_id UNINDEXED,
    message_id UNINDEXED,
    tokenize = 'porter unicode61'
);
INSERT INTO messages_fts(messages_fts, rank) VALUES('rank', 'bm25(4.0, 1.5, 2.0, 2.0)');

INSERT INTO messages_fts(rowid, content, reasoning, tool_text, attachment_text, conversation_id, message_id)
SELECT
    m.seq,
    COALESCE(old.content, shale_fts_text(m.content)),
    shale_fts_text(COALESCE(m.reasoning, '')),
    shale_fts_text(shale_fts_tool_text(m.tool_calls_json)),
    shale_fts_text(shale_fts_attachment_text(m.attachments_json)),
    m.conversation_id,
    m.id
FROM messages m
LEFT JOIN old_messages_fts_content old ON old.rowid = m.seq
WHERE COALESCE(json_extract(m.status_json, '$.status'), '') NOT IN ('pending', 'streaming');

DROP TABLE old_messages_fts_content;

CREATE TRIGGER messages_fts_insert AFTER INSERT ON messages
WHEN COALESCE(json_extract(new.status_json, '$.status'), '') NOT IN ('pending', 'streaming')
BEGIN
    INSERT INTO messages_fts(rowid, content, reasoning, tool_text, attachment_text, conversation_id, message_id)
    VALUES (
        new.seq,
        shale_fts_text(new.content),
        shale_fts_text(COALESCE(new.reasoning, '')),
        shale_fts_text(shale_fts_tool_text(new.tool_calls_json)),
        shale_fts_text(shale_fts_attachment_text(new.attachments_json)),
        new.conversation_id,
        new.id
    );
END;

CREATE TRIGGER messages_fts_delete AFTER DELETE ON messages BEGIN
    DELETE FROM messages_fts WHERE rowid = old.seq;
END;

CREATE TRIGGER messages_fts_update
AFTER UPDATE OF content, reasoning, tool_calls_json, attachments_json, conversation_id, status_json ON messages
WHEN COALESCE(json_extract(new.status_json, '$.status'), '') NOT IN ('pending', 'streaming')
 AND (
    COALESCE(json_extract(old.status_json, '$.status'), '') IN ('pending', 'streaming')
    OR new.content != old.content
    OR COALESCE(new.reasoning, '') != COALESCE(old.reasoning, '')
    OR new.tool_calls_json != old.tool_calls_json
    OR new.attachments_json != old.attachments_json
    OR new.conversation_id != old.conversation_id
 )
BEGIN
    DELETE FROM messages_fts WHERE rowid = old.seq;
    INSERT INTO messages_fts(rowid, content, reasoning, tool_text, attachment_text, conversation_id, message_id)
    VALUES (
        new.seq,
        shale_fts_text(new.content),
        shale_fts_text(COALESCE(new.reasoning, '')),
        shale_fts_text(shale_fts_tool_text(new.tool_calls_json)),
        shale_fts_text(shale_fts_attachment_text(new.attachments_json)),
        new.conversation_id,
        new.id
    );
END;

CREATE TRIGGER messages_fts_update_to_in_progress AFTER UPDATE OF status_json ON messages
WHEN COALESCE(json_extract(old.status_json, '$.status'), '') NOT IN ('pending', 'streaming')
 AND COALESCE(json_extract(new.status_json, '$.status'), '') IN ('pending', 'streaming')
BEGIN
    DELETE FROM messages_fts WHERE rowid = old.seq;
END;

CREATE TRIGGER messages_fts_purge_after_update
AFTER UPDATE OF content, reasoning, tool_calls_json, attachments_json, status_json ON messages
WHEN COALESCE(json_extract(old.status_json, '$.status'), '') NOT IN ('pending', 'streaming')
 AND (
    new.content != old.content
    OR COALESCE(new.reasoning, '') != COALESCE(old.reasoning, '')
    OR new.tool_calls_json != old.tool_calls_json
    OR new.attachments_json != old.attachments_json
    OR COALESCE(json_extract(new.status_json, '$.status'), '') IN ('pending', 'streaming')
 )
BEGIN
    INSERT OR IGNORE INTO fts_purge_queue(fts_table) VALUES ('messages_fts');
END;

CREATE TABLE conversations_fts_keys (
    fts_rowid       INTEGER PRIMARY KEY AUTOINCREMENT,
    conversation_id TEXT NOT NULL UNIQUE
);

CREATE VIRTUAL TABLE conversations_fts USING fts5(
    title,
    conversation_id UNINDEXED,
    tokenize = 'porter unicode61'
);

INSERT INTO conversations_fts_keys(conversation_id)
SELECT id FROM conversations;

INSERT INTO conversations_fts(rowid, title, conversation_id)
SELECT k.fts_rowid, shale_fts_text(c.title), c.id
FROM conversations c
JOIN conversations_fts_keys k ON k.conversation_id = c.id;

CREATE TRIGGER conversations_fts_insert AFTER INSERT ON conversations BEGIN
    INSERT OR IGNORE INTO conversations_fts_keys(conversation_id) VALUES (new.id);
    INSERT INTO conversations_fts(rowid, title, conversation_id)
    SELECT fts_rowid, shale_fts_text(new.title), new.id
    FROM conversations_fts_keys
    WHERE conversation_id = new.id;
END;

CREATE TRIGGER conversations_fts_delete AFTER DELETE ON conversations BEGIN
    DELETE FROM conversations_fts
    WHERE rowid = (SELECT fts_rowid FROM conversations_fts_keys WHERE conversation_id = old.id);
    DELETE FROM conversations_fts_keys WHERE conversation_id = old.id;
END;

CREATE TRIGGER conversations_fts_update AFTER UPDATE OF title ON conversations
WHEN new.title != old.title
BEGIN
    INSERT OR IGNORE INTO conversations_fts_keys(conversation_id) VALUES (new.id);
    DELETE FROM conversations_fts
    WHERE rowid = (SELECT fts_rowid FROM conversations_fts_keys WHERE conversation_id = old.id);
    INSERT INTO conversations_fts(rowid, title, conversation_id)
    SELECT fts_rowid, shale_fts_text(new.title), new.id
    FROM conversations_fts_keys
    WHERE conversation_id = new.id;
END;

CREATE TRIGGER conversations_fts_purge_after_delete AFTER DELETE ON conversations BEGIN
    INSERT OR IGNORE INTO fts_purge_queue(fts_table) VALUES ('conversations_fts');
END;

CREATE TRIGGER conversations_fts_purge_after_update AFTER UPDATE OF title ON conversations
WHEN new.title != old.title
BEGIN
    INSERT OR IGNORE INTO fts_purge_queue(fts_table) VALUES ('conversations_fts');
END;
"#;

/// Schema version 30: content-addressed raw BLOB storage for message attachments.
///
/// `messages.attachments_json` retains only attachment metadata and `blob_sha256`,
/// while raw decoded bytes live once per unique SHA-256 digest in `attachment_blobs`.
/// Reference tracking lives in `message_attachment_blobs` rather than a mutable
/// `refcount` column on `attachment_blobs`: SQLite rewrites a row's overflow pages
/// on `UPDATE`, which would double disk growth and rewrite multi-MB blobs on every
/// paste or delete. Deleting a message (directly or via `conversations` cascade)
/// removes its rows from `message_attachment_blobs` and deletes any blob with no
/// remaining link (zeroed on disk by `PRAGMA secure_delete = ON`).
///
/// Replaces `messages_fts_insert` and `messages_fts_update` so textual attachment
/// bodies are read from `attachment_blobs` (falling back to inline `data_base64`
/// when present) without touching binary/image/PDF blobs. Existing inline
/// `data_base64` payloads are migrated in the same transaction by
/// [`crate::attachments::migrate_legacy_inline_attachments_tx`].
const V30_ATTACHMENT_BLOBS: &str = r#"
CREATE TABLE attachment_blobs (
    sha256 TEXT PRIMARY KEY NOT NULL,
    mime   TEXT NOT NULL,
    size   INTEGER NOT NULL,
    bytes  BLOB NOT NULL
);

CREATE TABLE message_attachment_blobs (
    message_id TEXT NOT NULL REFERENCES messages(id) ON DELETE CASCADE,
    sha256     TEXT NOT NULL REFERENCES attachment_blobs(sha256),
    PRIMARY KEY (message_id, sha256)
) WITHOUT ROWID;
CREATE INDEX idx_message_attachment_blobs_sha256
    ON message_attachment_blobs(sha256);

CREATE TRIGGER message_attachment_blobs_after_delete
AFTER DELETE ON message_attachment_blobs BEGIN
    DELETE FROM attachment_blobs
    WHERE sha256 = old.sha256
      AND NOT EXISTS (
          SELECT 1 FROM message_attachment_blobs WHERE sha256 = old.sha256
      );
END;

DROP TRIGGER IF EXISTS messages_fts_insert;
DROP TRIGGER IF EXISTS messages_fts_update;

CREATE TRIGGER messages_fts_insert AFTER INSERT ON messages
WHEN COALESCE(json_extract(new.status_json, '$.status'), '') NOT IN ('pending', 'streaming')
BEGIN
    INSERT INTO messages_fts(rowid, content, reasoning, tool_text, attachment_text, conversation_id, message_id)
    VALUES (
        new.seq,
        shale_fts_text(new.content),
        shale_fts_text(COALESCE(new.reasoning, '')),
        shale_fts_text(shale_fts_tool_text(new.tool_calls_json)),
        CASE WHEN new.attachments_json = '[]' THEN '' ELSE COALESCE((
            SELECT shale_fts_text(COALESCE(
                shale_fts_join_bounded(
                    shale_fts_attachment_entry(
                        json_extract(j.value, '$.name'),
                        json_extract(j.value, '$.mime_type'),
                        json_extract(j.value, '$.kind'),
                        json_extract(j.value, '$.path'),
                        json_extract(j.value, '$.data_base64'),
                        CASE WHEN ab.sha256 IS NOT NULL THEN substr(ab.bytes, 1, 131072) END,
                        ab.size
                    )
                ),
                ''
            ))
            FROM json_each(
                CASE
                    WHEN json_valid(new.attachments_json)
                     AND json_type(new.attachments_json) = 'array'
                    THEN new.attachments_json
                    ELSE '[]'
                END
            ) j
            LEFT JOIN attachment_blobs ab
              ON json_type(j.value) = 'object'
             AND json_extract(j.value, '$.data_base64') IS NULL
             AND ab.sha256 = json_extract(j.value, '$.blob_sha256')
             AND shale_fts_is_textual_attachment(
                    json_extract(j.value, '$.name'),
                    json_extract(j.value, '$.mime_type'),
                    json_extract(j.value, '$.kind')
                 ) = 1
        ), '') END,
        new.conversation_id,
        new.id
    );
END;

CREATE TRIGGER messages_fts_update
AFTER UPDATE OF content, reasoning, tool_calls_json, attachments_json, conversation_id, status_json ON messages
WHEN COALESCE(json_extract(new.status_json, '$.status'), '') NOT IN ('pending', 'streaming')
 AND (
    COALESCE(json_extract(old.status_json, '$.status'), '') IN ('pending', 'streaming')
    OR new.content != old.content
    OR COALESCE(new.reasoning, '') != COALESCE(old.reasoning, '')
    OR new.tool_calls_json != old.tool_calls_json
    OR new.attachments_json != old.attachments_json
    OR new.conversation_id != old.conversation_id
 )
BEGIN
    DELETE FROM messages_fts WHERE rowid = old.seq;
    INSERT INTO messages_fts(rowid, content, reasoning, tool_text, attachment_text, conversation_id, message_id)
    VALUES (
        new.seq,
        shale_fts_text(new.content),
        shale_fts_text(COALESCE(new.reasoning, '')),
        shale_fts_text(shale_fts_tool_text(new.tool_calls_json)),
        CASE WHEN new.attachments_json = '[]' THEN '' ELSE COALESCE((
            SELECT shale_fts_text(COALESCE(
                shale_fts_join_bounded(
                    shale_fts_attachment_entry(
                        json_extract(j.value, '$.name'),
                        json_extract(j.value, '$.mime_type'),
                        json_extract(j.value, '$.kind'),
                        json_extract(j.value, '$.path'),
                        json_extract(j.value, '$.data_base64'),
                        CASE WHEN ab.sha256 IS NOT NULL THEN substr(ab.bytes, 1, 131072) END,
                        ab.size
                    )
                ),
                ''
            ))
            FROM json_each(
                CASE
                    WHEN json_valid(new.attachments_json)
                     AND json_type(new.attachments_json) = 'array'
                    THEN new.attachments_json
                    ELSE '[]'
                END
            ) j
            LEFT JOIN attachment_blobs ab
              ON json_type(j.value) = 'object'
             AND json_extract(j.value, '$.data_base64') IS NULL
             AND ab.sha256 = json_extract(j.value, '$.blob_sha256')
             AND shale_fts_is_textual_attachment(
                    json_extract(j.value, '$.name'),
                    json_extract(j.value, '$.mime_type'),
                    json_extract(j.value, '$.kind')
                 ) = 1
        ), '') END,
        new.conversation_id,
        new.id
    );
END;
"#;

/// All migrations in ascending version order.
pub const MIGRATIONS: &[Migration] = &[
    Migration {
        version: 1,
        name: "initial_schema",
        sql: V1_INITIAL,
    },
    Migration {
        version: 2,
        name: "local_knowledge_base",
        sql: V2_LOCAL_KNOWLEDGE,
    },
    Migration {
        version: 3,
        name: "mcp_tool_timeout",
        sql: V3_MCP_TOOL_TIMEOUT,
    },
    Migration {
        version: 4,
        name: "knowledge_folders_unique_root_path",
        sql: V4_KNOWLEDGE_FOLDERS_UNIQUE_ROOT_PATH,
    },
    Migration {
        version: 5,
        name: "defer_streaming_fts",
        sql: V5_DEFER_STREAMING_FTS,
    },
    Migration {
        version: 6,
        name: "perf_sidebar_and_cost_indexes",
        sql: V6_PERF_SIDEBAR_AND_COST_INDEXES,
    },
    Migration {
        version: 7,
        name: "knowledge_semantic_embeddings",
        sql: V7_KNOWLEDGE_SEMANTIC_EMBEDDINGS,
    },
    Migration {
        version: 8,
        name: "prompt_templates",
        sql: V8_PROMPT_TEMPLATES,
    },
    Migration {
        version: 9,
        name: "fts_unspaced_scripts",
        sql: V9_FTS_UNSPACED_SCRIPTS,
    },
    Migration {
        version: 10,
        name: "usage_ledger",
        sql: V10_USAGE_LEDGER,
    },
    Migration {
        version: 11,
        name: "message_reasoning_origin",
        sql: V11_MESSAGE_REASONING_ORIGIN,
    },
    Migration {
        version: 12,
        name: "knowledge_index_report",
        sql: V12_KNOWLEDGE_INDEX_REPORT,
    },
    Migration {
        version: 13,
        name: "conversation_knowledge_folders",
        sql: V13_CONVERSATION_KNOWLEDGE_FOLDERS,
    },
    Migration {
        version: 14,
        name: "message_citations",
        sql: V14_MESSAGE_CITATIONS,
    },
    Migration {
        version: 15,
        name: "conversation_title_source",
        sql: V15_CONVERSATION_TITLE_SOURCE,
    },
    Migration {
        version: 16,
        name: "branch_choices",
        sql: V16_BRANCH_CHOICES,
    },
    Migration {
        version: 17,
        name: "arena_context",
        sql: V17_ARENA_CONTEXT,
    },
    Migration {
        version: 18,
        name: "fts_purge_queue",
        sql: V18_FTS_PURGE_QUEUE,
    },
    Migration {
        version: 19,
        name: "message_outside_origins",
        sql: V19_MESSAGE_OUTSIDE_ORIGINS,
    },
    Migration {
        version: 20,
        name: "generated_images",
        sql: V20_GENERATED_IMAGES,
    },
    Migration {
        version: 21,
        name: "reply_pricing",
        sql: V21_REPLY_PRICING,
    },
    Migration {
        version: 22,
        name: "conversation_model_binding",
        sql: V22_CONVERSATION_MODEL_BINDING,
    },
    Migration {
        version: 23,
        name: "folder_instructions",
        sql: V23_FOLDER_INSTRUCTIONS,
    },
    Migration {
        version: 24,
        name: "reply_ratings",
        sql: V24_REPLY_RATINGS,
    },
    Migration {
        version: 25,
        name: "sync",
        sql: V25_SYNC,
    },
    Migration {
        version: 26,
        name: "fts_extended_fields",
        sql: V26_FTS_EXTENDED_FIELDS,
    },
    Migration {
        version: 27,
        name: "message_error_kind",
        sql: V27_MESSAGE_ERROR_KIND,
    },
    Migration {
        version: 28,
        name: "arena_winner_blind",
        sql: V28_ARENA_WINNER_BLIND,
    },
    Migration {
        version: 29,
        name: "message_fallback_from_model",
        sql: V29_MESSAGE_FALLBACK,
    },
    Migration {
        version: 30,
        name: "attachment_blobs",
        sql: V30_ATTACHMENT_BLOBS,
    },
    Migration {
        version: 31,
        name: "message_request_snapshots",
        sql: V31_MESSAGE_REQUEST_SNAPSHOTS,
    },
    Migration {
        version: 32,
        name: "sidebar_organization",
        sql: V32_SIDEBAR_ORGANIZATION,
    },
];

/// Version 27: persist structured provider error categories alongside `MessageStatus::Error`.
const V27_MESSAGE_ERROR_KIND: &str = r#"
ALTER TABLE messages ADD COLUMN error_kind_json TEXT;
"#;

/// Schema version 28: whether an Arena winner was picked while blind mode hid model identities.
const V28_ARENA_WINNER_BLIND: &str = r#"
ALTER TABLE arena_sessions ADD COLUMN winner_blind INTEGER NOT NULL DEFAULT 0;
"#;

/// Schema version 29: primary model ID recorded when a reply was answered via fallback.
/// Existing rows keep NULL (answered directly or recorded before fallback existed).
const V29_MESSAGE_FALLBACK: &str = r#"
ALTER TABLE messages ADD COLUMN fallback_from_model TEXT;
"#;

/// Schema version 31: bounded, redacted per-message provider request snapshots for the Inspector.
///
/// Kept in a separate table so loading conversation trees never pulls request payloads into RAM.
/// Rows cascade away when their message or conversation is deleted.
const V31_MESSAGE_REQUEST_SNAPSHOTS: &str = r#"
CREATE TABLE message_request_snapshots (
    message_id      TEXT PRIMARY KEY NOT NULL REFERENCES messages(id) ON DELETE CASCADE,
    conversation_id TEXT NOT NULL REFERENCES conversations(id) ON DELETE CASCADE,
    payload_json    TEXT NOT NULL,
    payload_bytes   INTEGER NOT NULL,
    captured_at     INTEGER NOT NULL
);
CREATE INDEX idx_message_request_snapshots_captured
    ON message_request_snapshots(captured_at, message_id);
CREATE INDEX idx_message_request_snapshots_conversation
    ON message_request_snapshots(conversation_id);
"#;

/// Schema version 32: nested folder links (`folders.parent_id`), conversation
/// archive state (`conversations.archived`), denormalized `conversations.tags_json`,
/// and normalized `conversation_tags` lookup table for indexed tag filtering.
const V32_SIDEBAR_ORGANIZATION: &str = r#"
ALTER TABLE folders ADD COLUMN parent_id TEXT REFERENCES folders(id) ON DELETE SET NULL;
CREATE INDEX idx_folders_parent ON folders(parent_id);

ALTER TABLE conversations ADD COLUMN archived INTEGER NOT NULL DEFAULT 0;
ALTER TABLE conversations ADD COLUMN tags_json TEXT NOT NULL DEFAULT '[]';
CREATE INDEX idx_conversations_archived ON conversations(archived, pinned DESC, updated_at DESC);

CREATE TABLE conversation_tags (
    conversation_id TEXT NOT NULL REFERENCES conversations(id) ON DELETE CASCADE,
    tag             TEXT NOT NULL,
    PRIMARY KEY (conversation_id, tag)
) WITHOUT ROWID;
CREATE INDEX idx_conversation_tags_tag ON conversation_tags(tag, conversation_id);
"#;

/// Latest schema version known to this build.
#[must_use]
pub fn latest_version() -> i64 {
    MIGRATIONS.last().map_or(0, |m| m.version)
}

/// Creates the `schema_migrations` tracking table if it does not already exist.
fn ensure_migrations_table(conn: &Connection) -> StoreResult<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS schema_migrations (
            version    INTEGER PRIMARY KEY NOT NULL,
            name       TEXT NOT NULL,
            applied_at INTEGER NOT NULL
        );",
    )?;
    Ok(())
}

/// Returns the highest applied schema version (0 for a fresh database).
///
/// This query is read-only and does not create tables or acquire a write lock.
pub fn current_version(conn: &Connection) -> StoreResult<i64> {
    let table_exists: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'schema_migrations')",
        [],
        |r| r.get(0),
    )?;
    if !table_exists {
        return Ok(0);
    }
    let v: Option<i64> = conn.query_row("SELECT MAX(version) FROM schema_migrations", [], |r| {
        r.get(0)
    })?;
    Ok(v.unwrap_or(0))
}

/// Returns `true` for transient SQLite lock contention errors that can surface
/// even with `busy_timeout` configured (for example, during concurrent
/// `DELETE -> WAL` journal transitions or heavy first-run contention).
fn is_transient_busy(err: &rusqlite::Error) -> bool {
    matches!(
        err,
        rusqlite::Error::SqliteFailure(sqlite_err, _)
            if matches!(
                sqlite_err.code,
                rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked
            )
    )
}

/// Applies every pending migration.
///
/// All pending migrations run inside a single `BEGIN IMMEDIATE` write
/// transaction that re-checks the applied schema version before executing DDL
/// so concurrent connections opening the same database serialize cleanly via
/// `busy_timeout` (plus bounded retry on transient `SQLITE_BUSY` /
/// `SQLITE_LOCKED`), a crash never leaves a half-applied schema, and fresh
/// databases commit once instead of once per historical migration.
///
/// Also registers the SQL function used by the `messages_fts` triggers on
/// `conn`. A connection that has not been passed here cannot insert messages or
/// update their content or status.
///
/// # Blocking Invariant
/// Synchronous DDL execution and busy-retry backoff may block the calling
/// thread. Never call directly on a Tokio multi-threaded async worker thread;
/// run on a dedicated blocking thread or inside `tokio::task::spawn_blocking`.
pub fn run(conn: &mut Connection) -> StoreResult<()> {
    run_with_migrations(conn, MIGRATIONS)
}

pub(crate) fn run_with_migrations(
    conn: &mut Connection,
    migrations: &[Migration],
) -> StoreResult<()> {
    const MAX_BUSY_RETRIES: usize = 100;
    const BUSY_BACKOFF: std::time::Duration = std::time::Duration::from_millis(15);

    crate::db::assert_not_tokio_async_worker("migrations::run");
    fts_text::register_sql_function(conn)?;

    let latest = migrations.last().map_or(0, |m| m.version);
    let applied = {
        let mut attempt = 0;
        loop {
            match current_version(conn) {
                Ok(v) => break v,
                Err(StoreError::Sqlite(err))
                    if is_transient_busy(&err) && attempt + 1 < MAX_BUSY_RETRIES =>
                {
                    attempt += 1;
                    crate::db::sleep_for_sqlite_retry(BUSY_BACKOFF, "migrations::run");
                }
                Err(err) => return Err(err),
            }
        }
    };
    if applied > latest {
        return Err(StoreError::SchemaTooNew {
            found: applied,
            supported: latest,
        });
    }
    if applied == latest {
        return Ok(());
    }

    let mut attempt = 0;
    loop {
        match conn.transaction_with_behavior(TransactionBehavior::Immediate) {
            Ok(tx) => {
                ensure_migrations_table(&tx)?;
                let current = current_version(&tx)?;
                if current > latest {
                    return Err(StoreError::SchemaTooNew {
                        found: current,
                        supported: latest,
                    });
                }
                if current == latest {
                    tx.commit()?;
                    return Ok(());
                }
                let applied_at = chrono::Utc::now().timestamp_micros();
                for migration in migrations {
                    if migration.version <= current {
                        continue;
                    }
                    tx.execute_batch(migration.sql)?;
                    if migration.version == 30 {
                        crate::attachments::migrate_legacy_inline_attachments_tx(&tx)?;
                    }
                    tx.execute(
                        "INSERT INTO schema_migrations (version, name, applied_at) VALUES (?1, ?2, ?3)",
                        params![migration.version, migration.name, applied_at],
                    )?;
                    tracing::debug!(
                        version = migration.version,
                        name = migration.name,
                        "applied migration"
                    );
                }
                tx.commit()?;
                return Ok(());
            }
            Err(err) if is_transient_busy(&err) && attempt + 1 < MAX_BUSY_RETRIES => {
                attempt += 1;
                crate::db::sleep_for_sqlite_retry(BUSY_BACKOFF, "migrations::run");
            }
            Err(err) => return Err(err.into()),
        }
    }
}
