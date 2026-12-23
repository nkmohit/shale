-- Frozen Shale schema version 5, as shipped by commit
-- 4d98921af8eb6a7d566329c65b588455dd41d1df.
-- Never edit this file: it stands for databases that already exist on disk.

CREATE TABLE schema_migrations (
            version    INTEGER PRIMARY KEY NOT NULL,
            name       TEXT NOT NULL,
            applied_at INTEGER NOT NULL
        );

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
, tool_timeout_secs INTEGER);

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

CREATE TRIGGER messages_fts_delete AFTER DELETE ON messages BEGIN
    DELETE FROM messages_fts WHERE rowid = old.seq;
END;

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

CREATE UNIQUE INDEX idx_knowledge_folders_root_path
    ON knowledge_folders(root_path);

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

INSERT INTO schema_migrations (version, name, applied_at) VALUES
    (1, 'initial_schema', 0),
    (2, 'local_knowledge_base', 0),
    (3, 'mcp_tool_timeout', 0),
    (4, 'knowledge_folders_unique_root_path', 0),
    (5, 'defer_streaming_fts', 0);
