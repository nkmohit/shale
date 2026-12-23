-- Frozen Shale schema version 1, as shipped by commit
-- 982947dc4bc845801eedbce683b86533a4ce0eec.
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

INSERT INTO schema_migrations (version, name, applied_at) VALUES
    (1, 'initial_schema', 0);
