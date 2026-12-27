-- Frozen Shale schema version 32, as shipped by pull request #955.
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
, instructions TEXT, default_preset_id TEXT, parent_id TEXT REFERENCES folders(id) ON DELETE SET NULL);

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
, message_count INTEGER NOT NULL DEFAULT 0, last_preview TEXT, title_source TEXT, provider_id TEXT, provider_kind TEXT, model_id TEXT, endpoint_class TEXT, scanned_url TEXT, model_chosen INTEGER NOT NULL DEFAULT 0, params_json TEXT, folder_context_json TEXT, archived INTEGER NOT NULL DEFAULT 0, tags_json TEXT NOT NULL DEFAULT '[]');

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
, status TEXT NOT NULL DEFAULT 'complete', usage_input_tokens INTEGER, usage_output_tokens INTEGER, usage_reasoning_tokens INTEGER, usage_cached_tokens INTEGER, usage_cache_creation_tokens INTEGER, usage_ledger_id INTEGER, reasoning_origin TEXT, citations_json TEXT NOT NULL DEFAULT '[]', outside_origins_json TEXT, generated_images INTEGER NOT NULL DEFAULT 0, pricing_json TEXT, error_kind_json TEXT, fallback_from_model TEXT);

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
, usage_ledger_ids_json TEXT NOT NULL DEFAULT '{}', context_json TEXT, winner_blind INTEGER NOT NULL DEFAULT 0);

CREATE INDEX idx_arena_sessions_created ON arena_sessions(created_at DESC);

CREATE TABLE app_settings (
    key   TEXT PRIMARY KEY NOT NULL,
    value TEXT NOT NULL
);

CREATE TABLE knowledge_folders (
    id              TEXT PRIMARY KEY NOT NULL,
    name            TEXT NOT NULL,
    root_path       TEXT NOT NULL,
    enabled         INTEGER NOT NULL DEFAULT 1,
    doc_count       INTEGER NOT NULL DEFAULT 0,
    chunk_count     INTEGER NOT NULL DEFAULT 0,
    last_indexed_at INTEGER
, index_report_json TEXT);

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
, semantic_vector_blob BLOB, semantic_model TEXT);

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

CREATE INDEX idx_messages_in_progress
    ON messages(status)
    WHERE status IN ('pending', 'streaming');

CREATE INDEX idx_messages_usage_period
    ON messages(created_at, provider_id, model_id)
    WHERE usage_input_tokens IS NOT NULL
      AND provider_id IS NOT NULL
      AND model_id IS NOT NULL;

CREATE INDEX idx_knowledge_chunks_semantic_model
    ON knowledge_chunks(folder_id, semantic_model)
    WHERE semantic_vector_blob IS NOT NULL;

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
, generated_images INTEGER NOT NULL DEFAULT 0, pricing_json TEXT);

CREATE INDEX idx_usage_ledger_occurred ON usage_ledger(occurred_at);

CREATE TABLE conversation_knowledge_folders (
    conversation_id TEXT NOT NULL REFERENCES conversations(id) ON DELETE CASCADE,
    folder_id       TEXT NOT NULL REFERENCES knowledge_folders(id) ON DELETE CASCADE,
    enabled         INTEGER NOT NULL,
    PRIMARY KEY (conversation_id, folder_id)
) WITHOUT ROWID;

CREATE INDEX idx_conversation_knowledge_folders_folder
    ON conversation_knowledge_folders(folder_id);

CREATE TABLE branch_choices (
    conversation_id TEXT NOT NULL REFERENCES conversations(id) ON DELETE CASCADE,
    parent_id       TEXT NOT NULL,
    child_id        TEXT NOT NULL,
    PRIMARY KEY (conversation_id, parent_id)
) WITHOUT ROWID;

CREATE TABLE fts_purge_queue (
    fts_table TEXT PRIMARY KEY NOT NULL
) WITHOUT ROWID;

CREATE TRIGGER messages_fts_purge_after_delete AFTER DELETE ON messages BEGIN
    INSERT OR IGNORE INTO fts_purge_queue(fts_table) VALUES ('messages_fts');
END;

CREATE TRIGGER knowledge_fts_purge_after_delete AFTER DELETE ON knowledge_chunks BEGIN
    INSERT OR IGNORE INTO fts_purge_queue(fts_table) VALUES ('knowledge_chunks_fts');
END;

CREATE TRIGGER knowledge_fts_purge_after_update
AFTER UPDATE OF content, relative_path ON knowledge_chunks BEGIN
    INSERT OR IGNORE INTO fts_purge_queue(fts_table) VALUES ('knowledge_chunks_fts');
END;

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

CREATE TRIGGER sync_conflicts_conversation_deleted
AFTER DELETE ON conversations BEGIN
    DELETE FROM sync_conflicts WHERE conversation_id = old.id;
END;

CREATE TRIGGER sync_conflicts_message_deleted
AFTER DELETE ON messages BEGIN
    DELETE FROM sync_conflicts WHERE kind = 'message' AND record_id = old.id;
END;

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

CREATE TRIGGER messages_fts_delete AFTER DELETE ON messages BEGIN
    DELETE FROM messages_fts WHERE rowid = old.seq;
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

CREATE INDEX idx_folders_parent ON folders(parent_id);

CREATE INDEX idx_conversations_archived ON conversations(archived, pinned DESC, updated_at DESC);

CREATE TABLE conversation_tags (
    conversation_id TEXT NOT NULL REFERENCES conversations(id) ON DELETE CASCADE,
    tag             TEXT NOT NULL,
    PRIMARY KEY (conversation_id, tag)
) WITHOUT ROWID;

CREATE INDEX idx_conversation_tags_tag ON conversation_tags(tag, conversation_id);

INSERT INTO schema_migrations (version, name, applied_at) VALUES
    (1, 'initial_schema', 0),
    (2, 'local_knowledge_base', 0),
    (3, 'mcp_tool_timeout', 0),
    (4, 'knowledge_folders_unique_root_path', 0),
    (5, 'defer_streaming_fts', 0),
    (6, 'perf_sidebar_and_cost_indexes', 0),
    (7, 'knowledge_semantic_embeddings', 0),
    (8, 'prompt_templates', 0),
    (9, 'fts_unspaced_scripts', 0),
    (10, 'usage_ledger', 0),
    (11, 'message_reasoning_origin', 0),
    (12, 'knowledge_index_report', 0),
    (13, 'conversation_knowledge_folders', 0),
    (14, 'message_citations', 0),
    (15, 'conversation_title_source', 0),
    (16, 'branch_choices', 0),
    (17, 'arena_context', 0),
    (18, 'fts_purge_queue', 0),
    (19, 'message_outside_origins', 0),
    (20, 'generated_images', 0),
    (21, 'reply_pricing', 0),
    (22, 'conversation_model_binding', 0),
    (23, 'folder_instructions', 0),
    (24, 'reply_ratings', 0),
    (25, 'sync', 0),
    (26, 'fts_extended_fields', 0),
    (27, 'message_error_kind', 0),
    (28, 'arena_winner_blind', 0),
    (29, 'message_fallback_from_model', 0),
    (30, 'attachment_blobs', 0),
    (31, 'message_request_snapshots', 0),
    (32, 'sidebar_organization', 0);
