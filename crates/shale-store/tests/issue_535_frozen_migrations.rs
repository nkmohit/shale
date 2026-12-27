//! Regression tests for issue #535: shipped migrations are append-only.
//!
//! A database that has recorded a version in `schema_migrations` never runs that
//! migration again, so editing its SQL changes fresh installs only and lets
//! existing databases diverge silently. Upgrade tests that build their "legacy"
//! database from `MIGRATIONS` cannot see such an edit, because the legacy side
//! changes with it. These tests compare against data that does not come from the
//! current migration code: pinned hashes, and the schema dumps in
//! `tests/fixtures/schema_v<N>.sql`.
//!
//! Each dump was made by running the migration SQL found in the commit that
//! shipped that version (named in the file header) and writing out the `sql`
//! column of `sqlite_master`, without `sqlite_*` objects and FTS5 shadow tables,
//! which SQLite recreates by itself.
//!
//! When a new migration ships, append an entry to [`SHIPPED`] and add its dump.
//! Never change an existing entry or dump to make a test pass: put the schema
//! change in a new migration instead.

#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::path::Path;
use std::sync::Arc;

use rusqlite::Connection;
use rusqlite::functions::{Aggregate, Context, FunctionFlags};
use shale_store::{
    ExistingFile, MemorySecretStore, Store, backup_database_file, migrations,
    restore_database_from_backup,
};
use tempfile::tempdir;

struct ShippedMigration {
    version: i64,
    name: &'static str,
    /// [`migration_hash`] of the migration as it was shipped.
    hash: u64,
    /// Complete schema of a database last opened by a build at this version.
    schema: &'static str,
}

/// Append-only. A migration that is newer than the last entry is not checked by
/// hash until it is added here, but every frozen schema is still upgraded
/// through it.
const SHIPPED: &[ShippedMigration] = &[
    ShippedMigration {
        version: 1,
        name: "initial_schema",
        hash: 0xeda6_dccd_9983_7b42,
        schema: include_str!("fixtures/schema_v1.sql"),
    },
    ShippedMigration {
        version: 2,
        name: "local_knowledge_base",
        hash: 0x3a0e_9a0b_02e1_6c5d,
        schema: include_str!("fixtures/schema_v2.sql"),
    },
    ShippedMigration {
        version: 3,
        name: "mcp_tool_timeout",
        hash: 0x8cdd_08e2_2f31_82af,
        schema: include_str!("fixtures/schema_v3.sql"),
    },
    ShippedMigration {
        version: 4,
        name: "knowledge_folders_unique_root_path",
        hash: 0xf704_68e3_c8cf_64f2,
        schema: include_str!("fixtures/schema_v4.sql"),
    },
    ShippedMigration {
        version: 5,
        name: "defer_streaming_fts",
        hash: 0xd1e8_8d1a_d63f_a1f9,
        schema: include_str!("fixtures/schema_v5.sql"),
    },
    ShippedMigration {
        version: 6,
        name: "perf_sidebar_and_cost_indexes",
        hash: 0x5203_d836_0502_7ce3,
        schema: include_str!("fixtures/schema_v6.sql"),
    },
    ShippedMigration {
        version: 7,
        name: "knowledge_semantic_embeddings",
        hash: 0x8c9e_dbff_a73d_3329,
        schema: include_str!("fixtures/schema_v7.sql"),
    },
    ShippedMigration {
        version: 8,
        name: "prompt_templates",
        hash: 0x4415_3352_3ac2_ca58,
        schema: include_str!("fixtures/schema_v8.sql"),
    },
    ShippedMigration {
        version: 9,
        name: "fts_unspaced_scripts",
        hash: 0x24be_3c8a_7599_adbf,
        schema: include_str!("fixtures/schema_v9.sql"),
    },
    ShippedMigration {
        version: 10,
        name: "usage_ledger",
        hash: 0xf08d_af8e_5c4d_3995,
        schema: include_str!("fixtures/schema_v10.sql"),
    },
    ShippedMigration {
        version: 11,
        name: "message_reasoning_origin",
        hash: 0x9776_3338_d2c8_8414,
        schema: include_str!("fixtures/schema_v11.sql"),
    },
    ShippedMigration {
        version: 12,
        name: "knowledge_index_report",
        hash: 0x5cf2_d0a7_1118_9fc9,
        schema: include_str!("fixtures/schema_v12.sql"),
    },
    ShippedMigration {
        version: 13,
        name: "conversation_knowledge_folders",
        hash: 0x4630_c40d_e7d6_88b7,
        schema: include_str!("fixtures/schema_v13.sql"),
    },
    ShippedMigration {
        version: 14,
        name: "message_citations",
        hash: 0x3ac0_08c9_3470_93c1,
        schema: include_str!("fixtures/schema_v14.sql"),
    },
    ShippedMigration {
        version: 15,
        name: "conversation_title_source",
        hash: 0xccac_f34f_44dc_de78,
        schema: include_str!("fixtures/schema_v15.sql"),
    },
    ShippedMigration {
        version: 16,
        name: "branch_choices",
        hash: 0x355f_ccd1_dad7_5366,
        schema: include_str!("fixtures/schema_v16.sql"),
    },
    ShippedMigration {
        version: 17,
        name: "arena_context",
        hash: 0xc026_eb64_c388_558c,
        schema: include_str!("fixtures/schema_v17.sql"),
    },
    ShippedMigration {
        version: 18,
        name: "fts_purge_queue",
        hash: 0xfe2d_3706_4834_6d6d,
        schema: include_str!("fixtures/schema_v18.sql"),
    },
    ShippedMigration {
        version: 19,
        name: "message_outside_origins",
        hash: 0x15f8_a7e9_e3dc_6565,
        schema: include_str!("fixtures/schema_v19.sql"),
    },
    ShippedMigration {
        version: 20,
        name: "generated_images",
        hash: 0x27ad_62ef_fa73_a762,
        schema: include_str!("fixtures/schema_v20.sql"),
    },
    ShippedMigration {
        version: 21,
        name: "reply_pricing",
        hash: 0xebe2_ffdb_0d41_6794,
        schema: include_str!("fixtures/schema_v21.sql"),
    },
    ShippedMigration {
        version: 22,
        name: "conversation_model_binding",
        hash: 0x3ba1_e9e5_0402_30d6,
        schema: include_str!("fixtures/schema_v22.sql"),
    },
    ShippedMigration {
        version: 23,
        name: "folder_instructions",
        hash: 0x1b5d_63e0_c570_1fea,
        schema: include_str!("fixtures/schema_v23.sql"),
    },
    ShippedMigration {
        version: 24,
        name: "reply_ratings",
        hash: 0x6ca5_3570_39d6_1b9e,
        schema: include_str!("fixtures/schema_v24.sql"),
    },
    ShippedMigration {
        version: 25,
        name: "sync",
        hash: 0xb2cd_2f6a_fd23_935b,
        schema: include_str!("fixtures/schema_v25.sql"),
    },
    ShippedMigration {
        version: 26,
        name: "fts_extended_fields",
        hash: 0xfe08_fbb1_18a3_635b,
        schema: include_str!("fixtures/schema_v26.sql"),
    },
    ShippedMigration {
        version: 27,
        name: "message_error_kind",
        hash: 0x2d95_380c_e7ea_e4fe,
        schema: include_str!("fixtures/schema_v27.sql"),
    },
    ShippedMigration {
        version: 28,
        name: "arena_winner_blind",
        hash: 0x4816_8385_4bad_6b71,
        schema: include_str!("fixtures/schema_v28.sql"),
    },
    ShippedMigration {
        version: 29,
        name: "message_fallback_from_model",
        hash: 0xca4a_210f_1123_34c3,
        schema: include_str!("fixtures/schema_v29.sql"),
    },
    ShippedMigration {
        version: 30,
        name: "attachment_blobs",
        hash: 0x254f_8cdb_c0ca_546b,
        schema: include_str!("fixtures/schema_v30.sql"),
    },
    ShippedMigration {
        version: 31,
        name: "message_request_snapshots",
        hash: 0x782e_1122_6890_6a71,
        schema: include_str!("fixtures/schema_v31.sql"),
    },
    ShippedMigration {
        version: 32,
        name: "sidebar_organization",
        hash: 0xdc7d_8796_26aa_14ed,
        schema: include_str!("fixtures/schema_v32.sql"),
    },
];

/// Synthetic rows that use only version 1 columns, so they fit every schema.
const LEGACY_ROWS: &str = r#"
INSERT INTO conversations (id, title, pinned, created_at, updated_at, active_leaf)
VALUES ('00000000-0000-4000-8000-000000000001', 'Legacy chat', 1, 1000, 2000,
        '00000000-0000-4000-8000-000000000003');
INSERT INTO messages (id, conversation_id, parent_id, role, content, status_json, created_at)
VALUES ('00000000-0000-4000-8000-000000000002', '00000000-0000-4000-8000-000000000001',
        NULL, 'user', 'legacy question', '{"status":"complete"}', 1000),
       ('00000000-0000-4000-8000-000000000003', '00000000-0000-4000-8000-000000000001',
        '00000000-0000-4000-8000-000000000002', 'assistant', 'legacy answer',
        '{"status":"complete"}', 2000);
INSERT INTO mcp_servers (id, name, transport_json)
VALUES ('legacy', 'Legacy Server', '{"type":"stdio","command":"echo"}');
INSERT INTO app_settings (key, value) VALUES ('ui.theme', 'slate-dark');
"#;

/// 64-bit FNV-1a over `version NUL name NUL sql`. It only has to notice edits,
/// not resist an attacker, so it does not justify a hashing dependency.
fn migration_hash(migration: &migrations::Migration) -> u64 {
    let input = format!(
        "{}\0{}\0{}",
        migration.version, migration.name, migration.sql
    );
    input.bytes().fold(0xcbf2_9ce4_8422_2325, |hash, byte| {
        (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3)
    })
}

/// Every schema object as `(type, name, table, sql)`, in a stable order.
fn schema_objects(conn: &Connection) -> Vec<(String, String, String, Option<String>)> {
    conn.prepare("SELECT type, name, tbl_name, sql FROM sqlite_master ORDER BY type, name")
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
}

fn recorded_migrations(conn: &Connection) -> Vec<(i64, String)> {
    conn.prepare("SELECT version, name FROM schema_migrations ORDER BY version")
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
}

#[test]
fn shipped_migrations_are_never_edited() {
    assert!(
        migrations::MIGRATIONS
            .windows(2)
            .all(|pair| pair[0].version < pair[1].version),
        "migrations must be listed in ascending version order"
    );
    assert!(
        migrations::MIGRATIONS.len() >= SHIPPED.len(),
        "a shipped migration was removed"
    );
    for (shipped, current) in SHIPPED.iter().zip(migrations::MIGRATIONS) {
        assert_eq!(
            (current.version, current.name),
            (shipped.version, shipped.name),
            "shipped migrations must keep their position, version and name"
        );
        assert_eq!(
            migration_hash(current),
            shipped.hash,
            "migration {} ({}) was edited after it shipped. Existing databases never run it \
             again, so restore its SQL and add a new migration instead of updating this hash",
            shipped.version,
            shipped.name
        );
    }
}

struct LegacyFtsJoin;

impl Aggregate<(), String> for LegacyFtsJoin {
    fn init(&self, _ctx: &mut Context<'_>) -> rusqlite::Result<()> {
        Ok(())
    }

    fn step(&self, _ctx: &mut Context<'_>, _acc: &mut ()) -> rusqlite::Result<()> {
        Ok(())
    }

    fn finalize(&self, _ctx: &mut Context<'_>, _acc: Option<()>) -> rusqlite::Result<String> {
        Ok(String::new())
    }
}

fn write_legacy_database(path: &Path, shipped: &ShippedMigration) {
    let conn = Connection::open(path).unwrap();
    // SQLite stores DDL text verbatim, so a CRLF checkout of the fixture
    // would otherwise differ from the LF text compiled into the crate.
    conn.execute_batch(&shipped.schema.replace("\r\n", "\n"))
        .unwrap();
    // The FTS triggers call these functions since versions 9, 26, and 30.
    // Shale registers the real ones; for LEGACY_ROWS (plain ASCII, empty tools
    // and attachments) these stubs produce the same indexed values.
    let flags = FunctionFlags::SQLITE_UTF8
        | FunctionFlags::SQLITE_DETERMINISTIC
        | FunctionFlags::SQLITE_INNOCUOUS;
    conn.create_scalar_function("shale_fts_text", 1, flags, |ctx| ctx.get::<String>(0))
        .unwrap();
    conn.create_scalar_function("shale_fts_tool_text", 1, flags, |_ctx| Ok(String::new()))
        .unwrap();
    conn.create_scalar_function("shale_fts_attachment_text", 1, flags, |_ctx| {
        Ok(String::new())
    })
    .unwrap();
    conn.create_scalar_function("shale_fts_is_textual_attachment", 3, flags, |_ctx| {
        Ok(0_i64)
    })
    .unwrap();
    conn.create_scalar_function("shale_fts_attachment_entry", 7, flags, |_ctx| {
        Ok(String::new())
    })
    .unwrap();
    conn.create_aggregate_function("shale_fts_join_bounded", 1, flags, LegacyFtsJoin)
        .unwrap();
    conn.execute_batch(LEGACY_ROWS).unwrap();
    assert_eq!(migrations::current_version(&conn).unwrap(), shipped.version);
}

/// A backup keeps the version of its database and is upgraded when it is opened (#305).
#[test]
fn a_backup_of_every_shipped_version_can_be_restored() {
    let dir = tempdir().unwrap();
    for shipped in SHIPPED {
        let version = shipped.version;
        let path = |name: &str| dir.path().join(format!("{name}_v{version}.db"));
        write_legacy_database(&path("legacy"), shipped);
        let backup =
            backup_database_file(&path("legacy"), &path("backup"), ExistingFile::Keep).unwrap();
        assert_eq!(backup.schema_version, version);
        let restored = restore_database_from_backup(&path("backup"), &path("restored")).unwrap();
        assert_eq!(restored.schema_version, version);

        let store = Store::open(path("restored"), Arc::new(MemorySecretStore::new())).unwrap();
        assert_eq!(
            store.schema_version().unwrap(),
            migrations::latest_version()
        );
        assert_eq!(store.list_conversations().unwrap()[0].title, "Legacy chat");
        let (hits, _) = store.search_messages("legacy question", 10).unwrap();
        assert_eq!(hits.len(), 1, "from v{version}");
    }
}

#[test]
fn every_shipped_schema_upgrades_to_the_fresh_schema() {
    let dir = tempdir().unwrap();
    let open_store = |path: &Path| Store::open(path, Arc::new(MemorySecretStore::new())).unwrap();

    let fresh_path = dir.path().join("fresh.db");
    drop(open_store(&fresh_path));
    let fresh = Connection::open(&fresh_path).unwrap();
    let fresh_objects = schema_objects(&fresh);
    let fresh_migrations = recorded_migrations(&fresh);

    for shipped in SHIPPED {
        let version = shipped.version;
        let path = dir.path().join(format!("legacy_v{version}.db"));
        write_legacy_database(&path, shipped);

        let store = open_store(&path);
        assert_eq!(
            store.schema_version().unwrap(),
            migrations::latest_version()
        );

        let conversations = store.list_conversations().unwrap();
        assert_eq!(conversations.len(), 1, "from v{version}");
        assert_eq!(conversations[0].title, "Legacy chat");
        assert!(conversations[0].pinned);
        assert_eq!(conversations[0].message_count, 2, "from v{version}");
        assert_eq!(conversations[0].preview.as_deref(), Some("legacy answer"));
        let (hits, _) = store.search_messages("legacy question", 10).unwrap();
        assert_eq!(hits.len(), 1, "from v{version}");
        let question = store.get_message(hits[0].message_id.unwrap()).unwrap();
        assert_eq!(question.content, "legacy question");
        assert_eq!(
            store.get_mcp_server("legacy").unwrap().name,
            "Legacy Server"
        );
        assert_eq!(
            store.get_setting("ui.theme").unwrap().as_deref(),
            Some("slate-dark")
        );
        drop(store);

        let upgraded = Connection::open(&path).unwrap();
        assert_eq!(recorded_migrations(&upgraded), fresh_migrations);
        let upgraded_objects = schema_objects(&upgraded);
        let only_upgraded: Vec<_> = upgraded_objects
            .iter()
            .filter(|object| !fresh_objects.contains(object))
            .collect();
        let only_fresh: Vec<_> = fresh_objects
            .iter()
            .filter(|object| !upgraded_objects.contains(object))
            .collect();
        assert!(
            only_upgraded.is_empty() && only_fresh.is_empty(),
            "a database upgraded from v{version} does not match a fresh one.\n\
             only in upgraded: {only_upgraded:#?}\nonly in fresh: {only_fresh:#?}"
        );
    }
}
