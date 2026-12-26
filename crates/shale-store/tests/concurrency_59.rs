#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::collections::BTreeMap;
use std::sync::{Arc, Barrier, Mutex};
use std::thread;

use rusqlite::{Connection, OpenFlags};
use shale_core::{
    AssistantPreset, Conversation, ConversationId, CoreError, CoreResult, McpServerConfig,
    McpTransport, Message, MessageId, ModelParams, PresetId, ProviderConfig, ProviderId,
    ProviderKind, SecretKey, SecretStore,
};
use shale_store::repo::mcp_env_account;
use shale_store::search::SNIPPET_MAX_CHARS;
use shale_store::{MemorySecretStore, SNIPPET_CLOSE, SNIPPET_OPEN, Store, StoreError, migrations};
use tempfile::tempdir;

#[derive(Default)]
struct FaultInjectingSecretStore {
    inner: MemorySecretStore,
    fail_set_account: Mutex<Option<String>>,
    fail_delete_account: Mutex<Option<String>>,
}

impl FaultInjectingSecretStore {
    fn fail_set_on(&self, account: Option<&str>) {
        *self.fail_set_account.lock().expect("fault mutex") = account.map(str::to_owned);
    }

    fn fail_delete_on(&self, account: Option<&str>) {
        *self.fail_delete_account.lock().expect("fault mutex") = account.map(str::to_owned);
    }
}

impl SecretStore for FaultInjectingSecretStore {
    fn get(&self, account: &str) -> CoreResult<Option<SecretKey>> {
        self.inner.get(account)
    }

    fn set(&self, account: &str, secret: &SecretKey) -> CoreResult<()> {
        if self
            .fail_set_account
            .lock()
            .expect("fault mutex")
            .as_deref()
            == Some(account)
        {
            return Err(CoreError::SecretStoreUnavailable(format!(
                "injected set failure for {account}"
            )));
        }
        self.inner.set(account, secret)
    }

    fn delete(&self, account: &str) -> CoreResult<()> {
        if self
            .fail_delete_account
            .lock()
            .expect("fault mutex")
            .as_deref()
            == Some(account)
        {
            return Err(CoreError::SecretStoreUnavailable(format!(
                "injected delete failure for {account}"
            )));
        }
        self.inner.delete(account)
    }
}

#[test]
fn concurrent_migrations_serialize_without_busy_or_ddl_races() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("concurrent_migrations.db");

    let threads = 8usize;
    let barrier = Arc::new(Barrier::new(threads));
    let mut handles = Vec::with_capacity(threads);

    for _ in 0..threads {
        let path = db_path.clone();
        let barrier = barrier.clone();
        handles.push(thread::spawn(move || -> shale_store::StoreResult<i64> {
            let mut conn = Connection::open(&path)?;
            // Configure busy_timeout first, then retry `PRAGMA journal_mode = WAL`
            // on transient SQLITE_BUSY/SQLITE_LOCKED (SQLite can return SQLITE_BUSY
            // without invoking the busy handler when multiple connections race on
            // the initial DELETE -> WAL transition on a fresh file).
            conn.execute_batch(
                "PRAGMA busy_timeout = 5000;
                 PRAGMA foreign_keys = ON;",
            )?;
            const MAX_WAL_RETRIES: usize = 100;
            for attempt in 0..MAX_WAL_RETRIES {
                match conn.execute_batch("PRAGMA journal_mode = WAL;") {
                    Ok(()) => break,
                    Err(rusqlite::Error::SqliteFailure(err, _))
                        if matches!(
                            err.code,
                            rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked
                        ) && attempt + 1 < MAX_WAL_RETRIES =>
                    {
                        thread::sleep(std::time::Duration::from_millis(15));
                    }
                    Err(err) => return Err(err.into()),
                }
            }
            barrier.wait();
            migrations::run(&mut conn)?;
            migrations::current_version(&conn)
        }));
    }

    let latest = migrations::latest_version();
    for handle in handles {
        let version = handle.join().expect("migration thread panicked").unwrap();
        assert_eq!(version, latest);
    }

    // Read-only connection can query schema version without taking a write lock.
    let ro_conn = Connection::open_with_flags(&db_path, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
    assert_eq!(migrations::current_version(&ro_conn).unwrap(), latest);
}

#[test]
fn concurrent_store_open_fresh_db_migrates_and_seeds_without_busy() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("concurrent_open.db");
    let secrets = Arc::new(MemorySecretStore::new());

    let threads = 6usize;
    let barrier = Arc::new(Barrier::new(threads));
    let mut handles = Vec::with_capacity(threads);

    for _ in 0..threads {
        let path = db_path.clone();
        let secrets = secrets.clone();
        let barrier = barrier.clone();
        handles.push(thread::spawn(move || {
            barrier.wait();
            let store = Store::open(&path, secrets)?;
            let version = store.schema_version()?;
            let presets = store.list_presets()?.len();
            let providers = store.list_provider_configs()?.len();
            Ok::<_, StoreError>((version, presets, providers))
        }));
    }

    let latest = migrations::latest_version();
    let expected_presets = shale_core::builtin_presets().len();
    let expected_providers = ProviderKind::ALL.len();
    for handle in handles {
        let res = handle.join().expect("Store::open thread panicked");
        let (version, presets, providers) =
            res.unwrap_or_else(|e| panic!("concurrent Store::open failed: {e}"));
        assert_eq!(version, latest);
        assert_eq!(presets, expected_presets);
        assert_eq!(providers, expected_providers);
    }
}

#[test]
fn concurrent_immediate_write_transactions_across_connections_never_busy() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("concurrent_writes.db");
    let secrets = Arc::new(MemorySecretStore::new());

    // Initialize schema and a shared conversation once, then open multiple
    // independent Store handles (separate SQLite connections) to contend on writes.
    let init_store = Store::open(&db_path, secrets.clone()).unwrap();
    let baseline_presets = init_store.list_presets().unwrap().len();
    let baseline_providers = init_store.list_provider_configs().unwrap().len();
    let conv = Conversation::new("Concurrent Contention Chat");
    init_store.create_conversation(&conv).unwrap();
    let root = Message::user(conv.id, None, "Root prompt");
    init_store.insert_message(&root).unwrap();
    drop(init_store);

    let workers = 6usize;
    let iters_per_worker = 20usize;
    let stores: Vec<Store> = (0..workers)
        .map(|_| Store::open(&db_path, secrets.clone()).unwrap())
        .collect();

    let barrier = Arc::new(Barrier::new(workers));
    let mut handles = Vec::with_capacity(workers);

    for (worker_idx, store) in stores.into_iter().enumerate() {
        let barrier = barrier.clone();
        let conv_id = conv.id;
        let root_id = root.id;
        handles.push(thread::spawn(move || {
            barrier.wait();
            for iter in 0..iters_per_worker {
                let preset = AssistantPreset {
                    id: PresetId::new(),
                    name: format!("Preset w{worker_idx}-{iter}"),
                    description: "Contention test preset".into(),
                    icon: "sparkles".into(),
                    system_prompt: "Be concise.".into(),
                    default_provider: Some(ProviderKind::OpenAi),
                    default_instance: None,
                    default_model: Some("gpt-4.1".into()),
                    default_params: ModelParams::default(),
                    enabled_mcp_servers: Vec::new(),
                    fallback: Vec::new(),
                    hotkey_slot: None,
                };
                store.upsert_preset(&preset)?;

                let provider = ProviderConfig {
                    id: ProviderId::new(),
                    kind: ProviderKind::OpenAiCompatible,
                    display_name: format!("Provider w{worker_idx}-{iter}"),
                    base_url: "https://api.example.com/v1".into(),
                    enabled: true,
                    keychain_account: format!("acct-w{worker_idx}-{iter}"),
                };
                store.upsert_provider_config(&provider)?;

                let mut env = BTreeMap::new();
                env.insert("API_KEY".into(), format!("tok-{worker_idx}-{iter}"));
                let mcp = McpServerConfig {
                    id: format!("mcp-w{worker_idx}-{iter}"),
                    name: format!("MCP {worker_idx}-{iter}"),
                    transport: McpTransport::Stdio {
                        command: "echo".into(),
                        args: vec!["ok".into()],
                        env,
                    },
                    enabled: true,
                    tool_timeout_secs: None,
                };
                store.upsert_mcp_server(&mcp)?;

                let msg = Message::user(
                    conv_id,
                    Some(root_id),
                    format!("Worker {worker_idx} message {iter}"),
                );
                store.insert_message(&msg)?;
                store.set_active_leaf(conv_id, Some(msg.id))?;
            }
            Ok::<(), StoreError>(())
        }));
    }

    for handle in handles {
        let res = handle.join().expect("worker thread panicked");
        assert!(res.is_ok(), "concurrent write failed: {:?}", res.err());
    }

    let verifier = Store::open(&db_path, secrets).unwrap();
    let total_added = workers * iters_per_worker;
    assert_eq!(
        verifier.list_presets().unwrap().len(),
        baseline_presets + total_added
    );
    assert_eq!(
        verifier.list_provider_configs().unwrap().len(),
        baseline_providers + total_added
    );
    assert_eq!(verifier.list_mcp_servers().unwrap().len(), total_added);
    assert_eq!(verifier.count_messages().unwrap(), (total_added + 1) as u64);
    assert_eq!(verifier.load_tree(conv.id).unwrap().len(), total_added + 1);
}

#[test]
fn cross_conversation_parent_and_invalid_active_leaf_are_rejected() {
    let store = Store::open_in_memory(Arc::new(MemorySecretStore::new())).unwrap();

    let c1 = Conversation::new("Conversation One");
    let c2 = Conversation::new("Conversation Two");
    store.create_conversation(&c1).unwrap();
    store.create_conversation(&c2).unwrap();

    let m1 = Message::user(c1.id, None, "Message in c1");
    let m2 = Message::user(c2.id, None, "Message in c2");
    store.insert_message(&m1).unwrap();
    store.insert_message(&m2).unwrap();

    // 1. Cross-conversation parent_id in insert_message must fail cleanly.
    let cross_child = Message::user(c2.id, Some(m1.id), "Illegal cross-conversation child");
    let err = store.insert_message(&cross_child).unwrap_err();
    assert!(matches!(
        err,
        StoreError::Core(CoreError::ConversationMismatch {
            message_id,
            expected,
            actual,
        }) if message_id == m1.id && expected == c2.id && actual == c1.id
    ));
    assert_eq!(store.load_tree(c2.id).unwrap().len(), 1);

    // 2. Non-existent parent_id must fail with ParentNotFound.
    let missing_parent = MessageId::new();
    let orphan = Message::user(c1.id, Some(missing_parent), "Orphan");
    let err = store.insert_message(&orphan).unwrap_err();
    assert!(matches!(
        err,
        StoreError::Core(CoreError::ParentNotFound(id)) if id == missing_parent
    ));

    // 3. Self-parent cycle must fail with CycleDetected.
    let mut self_parent = Message::user(c1.id, None, "Self cycle");
    self_parent.parent_id = Some(self_parent.id);
    let err = store.insert_message(&self_parent).unwrap_err();
    assert!(matches!(
        err,
        StoreError::Core(CoreError::CycleDetected(id)) if id == self_parent.id
    ));

    // 4. insert_messages must reject cross-conversation parent and roll back the entire batch.
    let valid_in_batch = Message::user(c2.id, Some(m2.id), "Valid sibling in batch");
    let bad_in_batch = Message::user(c2.id, Some(m1.id), "Bad cross-conv in batch");
    let err = store
        .insert_messages(&[valid_in_batch.clone(), bad_in_batch])
        .unwrap_err();
    assert!(matches!(
        err,
        StoreError::Core(CoreError::ConversationMismatch { .. })
    ));
    assert!(matches!(
        store.get_message(valid_in_batch.id),
        Err(StoreError::NotFound {
            entity: "message",
            ..
        })
    ));

    // 5. insert_messages still accepts valid batches where child appears before parent.
    let parent_later = Message::user(c1.id, Some(m1.id), "Parent inserted second");
    let child_first = Message::user(c1.id, Some(parent_later.id), "Child inserted first");
    store
        .insert_messages(&[child_first.clone(), parent_later.clone()])
        .unwrap();
    let tree = store.load_tree(c1.id).unwrap();
    assert_eq!(tree.len(), 3);
    assert_eq!(
        tree.get(child_first.id).unwrap().parent_id,
        Some(parent_later.id)
    );

    // 6. set_active_leaf rejects cross-conversation message, missing message, and missing conv.
    let err = store.set_active_leaf(c1.id, Some(m2.id)).unwrap_err();
    assert!(matches!(
        err,
        StoreError::Core(CoreError::ConversationMismatch {
            message_id,
            expected,
            actual,
        }) if message_id == m2.id && expected == c1.id && actual == c2.id
    ));

    let missing_leaf = MessageId::new();
    let err = store
        .set_active_leaf(c1.id, Some(missing_leaf))
        .unwrap_err();
    assert!(matches!(
        err,
        StoreError::Core(CoreError::MessageNotFound(id)) if id == missing_leaf
    ));

    let missing_conv = ConversationId::new();
    let err = store
        .set_active_leaf(missing_conv, Some(m1.id))
        .unwrap_err();
    assert!(matches!(
        err,
        StoreError::NotFound {
            entity: "conversation",
            ..
        }
    ));

    // Valid active_leaf updates succeed (Some and None).
    store.set_active_leaf(c1.id, Some(child_first.id)).unwrap();
    assert_eq!(
        store.get_conversation(c1.id).unwrap().active_leaf,
        Some(child_first.id)
    );
    store.set_active_leaf(c1.id, None).unwrap();
    assert_eq!(store.get_conversation(c1.id).unwrap().active_leaf, None);
}

#[test]
fn mcp_delete_and_upsert_preserve_secrets_when_sqlite_fails() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("mcp_sqlite_failure.db");
    let secrets = Arc::new(MemorySecretStore::new());
    let store = Store::open(&db_path, secrets.clone()).unwrap();

    let mut env = BTreeMap::new();
    env.insert("TOKEN_A".into(), "secret-alpha".into());
    env.insert("TOKEN_B".into(), "secret-beta".into());
    let original = McpServerConfig {
        id: "github".into(),
        name: "GitHub".into(),
        transport: McpTransport::Stdio {
            command: "npx".into(),
            args: vec!["server".into()],
            env,
        },
        enabled: true,
        tool_timeout_secs: None,
    };
    store.upsert_mcp_server(&original).unwrap();

    // Inject SQLite failure on DELETE and UPDATE via triggers on a side connection.
    let admin = Connection::open(&db_path).unwrap();
    admin
        .execute_batch(
            "CREATE TRIGGER block_mcp_delete BEFORE DELETE ON mcp_servers BEGIN
                 SELECT RAISE(ABORT, 'simulated delete failure');
             END;
             CREATE TRIGGER block_mcp_update BEFORE UPDATE ON mcp_servers BEGIN
                 SELECT RAISE(ABORT, 'simulated update failure');
             END;",
        )
        .unwrap();

    // 1. Failing delete_mcp_server must NOT wipe keychain secrets.
    let del_err = store.delete_mcp_server("github").unwrap_err();
    assert!(matches!(del_err, StoreError::Sqlite(_)));
    assert_eq!(
        secrets
            .get(&mcp_env_account("github", "TOKEN_A"))
            .unwrap()
            .unwrap()
            .expose(),
        "secret-alpha"
    );
    assert_eq!(
        secrets
            .get(&mcp_env_account("github", "TOKEN_B"))
            .unwrap()
            .unwrap()
            .expose(),
        "secret-beta"
    );
    assert_eq!(store.get_mcp_server("github").unwrap(), original);

    // 2. Failing upsert_mcp_server must NOT mutate or delete existing secrets or add new ones.
    let mut new_env = BTreeMap::new();
    new_env.insert("TOKEN_A".into(), "secret-alpha-rotated".into());
    new_env.insert("TOKEN_C".into(), "secret-gamma".into());
    let updated = McpServerConfig {
        id: "github".into(),
        name: "GitHub Updated".into(),
        transport: McpTransport::Stdio {
            command: "npx".into(),
            args: vec!["server-v2".into()],
            env: new_env,
        },
        enabled: false,
        tool_timeout_secs: None,
    };
    let upsert_err = store.upsert_mcp_server(&updated).unwrap_err();
    assert!(matches!(upsert_err, StoreError::Sqlite(_)));
    assert_eq!(
        secrets
            .get(&mcp_env_account("github", "TOKEN_A"))
            .unwrap()
            .unwrap()
            .expose(),
        "secret-alpha"
    );
    assert_eq!(
        secrets
            .get(&mcp_env_account("github", "TOKEN_B"))
            .unwrap()
            .unwrap()
            .expose(),
        "secret-beta"
    );
    assert_eq!(
        secrets.get(&mcp_env_account("github", "TOKEN_C")).unwrap(),
        None
    );
    assert_eq!(store.get_mcp_server("github").unwrap(), original);

    // Drop triggers and confirm normal upsert and delete succeed cleanly.
    admin
        .execute_batch("DROP TRIGGER block_mcp_delete; DROP TRIGGER block_mcp_update;")
        .unwrap();
    store.upsert_mcp_server(&updated).unwrap();
    assert_eq!(store.get_mcp_server("github").unwrap(), updated);
    assert_eq!(
        secrets.get(&mcp_env_account("github", "TOKEN_B")).unwrap(),
        None
    );
    assert!(store.delete_mcp_server("github").unwrap());
    assert_eq!(
        secrets.get(&mcp_env_account("github", "TOKEN_A")).unwrap(),
        None
    );
    assert_eq!(
        secrets.get(&mcp_env_account("github", "TOKEN_C")).unwrap(),
        None
    );
}

#[test]
fn mcp_upsert_and_delete_roll_back_both_stores_when_secret_store_fails() {
    let secrets = Arc::new(FaultInjectingSecretStore::default());
    let store = Store::open_in_memory(secrets.clone()).unwrap();

    let mut env = BTreeMap::new();
    env.insert("A_KEY".into(), "old-a".into());
    env.insert("B_KEY".into(), "old-b".into());
    let original = McpServerConfig {
        id: "srv".into(),
        name: "Initial Server".into(),
        transport: McpTransport::Stdio {
            command: "node".into(),
            args: vec!["index.js".into()],
            env,
        },
        enabled: true,
        tool_timeout_secs: None,
    };
    store.upsert_mcp_server(&original).unwrap();

    // 1. Inject failure on the second secret set ("C_KEY" sorts after "A_KEY").
    secrets.fail_set_on(Some(&mcp_env_account("srv", "C_KEY")));
    let mut updated_env = BTreeMap::new();
    updated_env.insert("A_KEY".into(), "new-a".into());
    updated_env.insert("C_KEY".into(), "new-c".into());
    let attempted = McpServerConfig {
        id: "srv".into(),
        name: "Attempted Update".into(),
        transport: McpTransport::Stdio {
            command: "node".into(),
            args: vec!["v2.js".into()],
            env: updated_env,
        },
        enabled: false,
        tool_timeout_secs: None,
    };
    let err = store.upsert_mcp_server(&attempted).unwrap_err();
    assert!(matches!(
        err,
        StoreError::Core(CoreError::SecretStoreUnavailable(_))
    ));
    secrets.fail_set_on(None);

    // Both SQLite and SecretStore must remain at exact pre-call state.
    assert_eq!(
        secrets
            .get(&mcp_env_account("srv", "A_KEY"))
            .unwrap()
            .unwrap()
            .expose(),
        "old-a"
    );
    assert_eq!(
        secrets
            .get(&mcp_env_account("srv", "B_KEY"))
            .unwrap()
            .unwrap()
            .expose(),
        "old-b"
    );
    assert_eq!(secrets.get(&mcp_env_account("srv", "C_KEY")).unwrap(), None);
    assert_eq!(store.get_mcp_server("srv").unwrap(), original);

    // 2. Inject failure on the second secret delete ("B_KEY" sorts after "A_KEY").
    secrets.fail_delete_on(Some(&mcp_env_account("srv", "B_KEY")));
    let err = store.delete_mcp_server("srv").unwrap_err();
    assert!(matches!(
        err,
        StoreError::Core(CoreError::SecretStoreUnavailable(_))
    ));
    secrets.fail_delete_on(None);

    // First deleted secret ("A_KEY") must be restored AND the SQLite row must still exist.
    assert_eq!(
        secrets
            .get(&mcp_env_account("srv", "A_KEY"))
            .unwrap()
            .unwrap()
            .expose(),
        "old-a"
    );
    assert_eq!(
        secrets
            .get(&mcp_env_account("srv", "B_KEY"))
            .unwrap()
            .unwrap()
            .expose(),
        "old-b"
    );
    assert_eq!(store.get_mcp_server("srv").unwrap(), original);

    // Retrying delete now succeeds cleanly and removes every secret.
    assert!(store.delete_mcp_server("srv").unwrap());
    assert_eq!(secrets.get(&mcp_env_account("srv", "A_KEY")).unwrap(), None);
    assert_eq!(secrets.get(&mcp_env_account("srv", "B_KEY")).unwrap(), None);
}

#[test]
fn fts5_snippets_are_bounded_on_whitespace_free_json_and_cjk_blobs() {
    let store = Store::open_in_memory(Arc::new(MemorySecretStore::new())).unwrap();
    let conv = Conversation::new("Bounded Snippets");
    store.create_conversation(&conv).unwrap();

    // 1. 50 KB whitespace-free ASCII blob with match in the middle.
    let ascii_blob = format!("{}-needle_alpha-{}", "a".repeat(25_000), "b".repeat(25_000));
    store
        .insert_message(&Message::user(conv.id, None, ascii_blob))
        .unwrap();

    // 2. 50 KB minified JSON payload with embedded marker.
    let json_blob = format!(
        r#"{{"prefix":"{}","target":"obsidian_marker","suffix":"{}"}}"#,
        "x".repeat(25_000),
        "y".repeat(25_000)
    );
    store
        .insert_message(&Message::user(conv.id, None, json_blob))
        .unwrap();

    // 3. Long CJK paragraph with zero ASCII whitespace.
    let cjk_blob = format!(
        "{}、日本語検索、{}",
        "東".repeat(15_000),
        "京".repeat(15_000)
    );
    store
        .insert_message(&Message::user(conv.id, None, cjk_blob))
        .unwrap();

    // 4. Match at the very start and very end of whitespace-free blobs.
    let start_blob = format!("startneedle-{}", "z".repeat(10_000));
    let end_blob = format!("{}-endneedle", "w".repeat(10_000));
    store
        .insert_messages(&[
            Message::user(conv.id, None, start_blob),
            Message::user(conv.id, None, end_blob),
        ])
        .unwrap();

    let (hits, _) = store.search_messages("needle_alpha", 10).unwrap();
    assert_eq!(hits.len(), 1);
    let snippet = &hits[0].snippet;
    assert!(
        snippet.chars().count() <= SNIPPET_MAX_CHARS,
        "ASCII blob snippet exceeded cap: {} chars",
        snippet.chars().count()
    );
    assert!(snippet.contains(&format!("{SNIPPET_OPEN}needle_alpha{SNIPPET_CLOSE}")));
    assert!(snippet.starts_with('…'));
    assert!(snippet.ends_with('…'));

    let (hits, _) = store.search_messages("obsidian_marker", 10).unwrap();
    assert_eq!(hits.len(), 1);
    let snippet = &hits[0].snippet;
    assert!(snippet.chars().count() <= SNIPPET_MAX_CHARS);
    assert!(snippet.contains(&format!("{SNIPPET_OPEN}obsidian_marker{SNIPPET_CLOSE}")));

    let (hits, _) = store.search_messages("日本語検索", 10).unwrap();
    assert_eq!(hits.len(), 1);
    let snippet = &hits[0].snippet;
    assert!(
        snippet.chars().count() <= SNIPPET_MAX_CHARS,
        "CJK snippet exceeded cap: {} chars",
        snippet.chars().count()
    );
    assert!(snippet.contains(&format!("{SNIPPET_OPEN}日本語検索{SNIPPET_CLOSE}")));
    assert!(snippet.starts_with('…'));
    assert!(snippet.ends_with('…'));

    let (hits, _) = store.search_messages("startneedle", 10).unwrap();
    assert_eq!(hits.len(), 1);
    assert!(hits[0].snippet.chars().count() <= SNIPPET_MAX_CHARS);
    assert!(!hits[0].snippet.starts_with('…'));
    assert!(hits[0].snippet.ends_with('…'));
    assert!(
        hits[0]
            .snippet
            .contains(&format!("{SNIPPET_OPEN}startneedle{SNIPPET_CLOSE}"))
    );

    let (hits, _) = store.search_messages("endneedle", 10).unwrap();
    assert_eq!(hits.len(), 1);
    assert!(hits[0].snippet.chars().count() <= SNIPPET_MAX_CHARS);
    assert!(hits[0].snippet.starts_with('…'));
    assert!(!hits[0].snippet.ends_with('…'));
    assert!(
        hits[0]
            .snippet
            .contains(&format!("{SNIPPET_OPEN}endneedle{SNIPPET_CLOSE}"))
    );
}

#[test]
fn wal_read_pool_serves_concurrent_reads_while_write_tx_is_held() {
    use std::sync::mpsc;
    use std::time::Duration;

    use shale_core::{MessageStatus, TokenUsage};

    let dir = tempdir().unwrap();
    let db_path = dir.path().join("wal_concurrent_reads.db");
    let docs_dir = dir.path().join("docs");
    std::fs::create_dir_all(&docs_dir).unwrap();
    std::fs::write(
        docs_dir.join("wal.md"),
        "# WAL Concurrency\nReaders proceed in parallel while a write transaction is held.\n",
    )
    .unwrap();

    let store = Arc::new(Store::open(&db_path, Arc::new(MemorySecretStore::new())).unwrap());
    assert!(
        store.read_pool_size() >= 2,
        "file-backed store must initialize a WAL read pool"
    );

    let conv = Conversation::new("WAL Reader Pool Chat");
    store.create_conversation(&conv).unwrap();
    let mut msg = Message::assistant(
        conv.id,
        None,
        ProviderKind::OpenAi,
        "gpt-4.1",
        "WAL snapshot isolation keyword_alpha",
        MessageStatus::Complete,
    );
    msg.usage = Some(TokenUsage {
        input_tokens: 120,
        output_tokens: 45,
        ..TokenUsage::default()
    });
    store.insert_message(&msg).unwrap();
    store.set_setting("ui.density", "compact").unwrap();

    let folder = store.add_knowledge_folder("WAL Docs", &docs_dir).unwrap();
    store.index_knowledge_folder(&folder.id).unwrap();

    // Hold an uncommitted BEGIN IMMEDIATE write transaction on a separate connection.
    let mut writer_conn = Connection::open(&db_path).unwrap();
    writer_conn
        .execute_batch("PRAGMA busy_timeout = 5000;")
        .unwrap();
    let tx = writer_conn
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .unwrap();
    tx.execute(
        "INSERT OR REPLACE INTO app_settings (key, value) VALUES (?1, ?2)",
        rusqlite::params!["tx.uncommitted", "yes"],
    )
    .unwrap();

    let reader_count = 6usize;
    let barrier = Arc::new(Barrier::new(reader_count));
    let (done_tx, done_rx) = mpsc::channel();
    let mut handles = Vec::with_capacity(reader_count);

    for _ in 0..reader_count {
        let store = Arc::clone(&store);
        let barrier = Arc::clone(&barrier);
        let done_tx = done_tx.clone();
        let conv_id = conv.id;
        let folder_id = folder.id.clone();
        handles.push(thread::spawn(move || {
            barrier.wait();
            for _ in 0..10 {
                assert_eq!(store.list_conversations().unwrap().len(), 1);
                assert_eq!(store.load_tree(conv_id).unwrap().len(), 1);
                let (hits, _) = store.search_messages("keyword_alpha", 10).unwrap();
                assert_eq!(hits.len(), 1);
                let cost = store.compute_cost_summary().unwrap();
                assert_eq!(cost.total_requests, 1);
                assert_eq!(
                    store.get_setting("ui.density").unwrap().as_deref(),
                    Some("compact")
                );
                assert_eq!(store.get_setting("tx.uncommitted").unwrap(), None);
                assert_eq!(
                    store.get_knowledge_folder(&folder_id).unwrap().id,
                    folder_id
                );
                let kb = store
                    .query_knowledge(None, "parallel write transaction", 5)
                    .unwrap();
                assert!(!kb.passages.is_empty());
            }
            done_tx.send(()).unwrap();
        }));
    }
    drop(done_tx);

    // All reader threads must complete while the write transaction is still held.
    for _ in 0..reader_count {
        done_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("concurrent readers should not block on held write transaction");
    }
    for handle in handles {
        handle.join().expect("reader thread panicked");
    }

    // Commit and verify immediate visibility via the read pool.
    tx.commit().unwrap();
    assert_eq!(
        store.get_setting("tx.uncommitted").unwrap().as_deref(),
        Some("yes")
    );
}

#[test]
fn concurrent_readers_and_writers_on_shared_store_never_deadlock_or_busy() {
    use shale_core::MessageStatus;

    let dir = tempdir().unwrap();
    let db_path = dir.path().join("shared_store_rw.db");
    let store = Arc::new(Store::open(&db_path, Arc::new(MemorySecretStore::new())).unwrap());

    let conv = Conversation::new("Streaming Checkpoint Chat");
    store.create_conversation(&conv).unwrap();
    let root = Message::user(conv.id, None, "Initial prompt with searchable_token");
    store.insert_message(&root).unwrap();
    let streaming_msg = Message::assistant(
        conv.id,
        Some(root.id),
        ProviderKind::OpenAi,
        "gpt-4.1",
        "partial 0",
        MessageStatus::Streaming,
    );
    store.insert_message(&streaming_msg).unwrap();

    let readers = 4usize;
    let writers = 3usize;
    let barrier = Arc::new(Barrier::new(readers + writers));
    let mut handles = Vec::with_capacity(readers + writers);

    for _ in 0..readers {
        let store = Arc::clone(&store);
        let barrier = Arc::clone(&barrier);
        let conv_id = conv.id;
        handles.push(thread::spawn(move || {
            barrier.wait();
            for _ in 0..25 {
                let list = store.list_conversations()?;
                assert!(!list.is_empty());
                let tree = store.load_tree(conv_id)?;
                assert!(tree.len() >= 2);
                let (hits, _) = store.search_messages("searchable_token", 10)?;
                assert!(!hits.is_empty());
                let _ = store.compute_cost_summary()?;
                let _ = store.list_presets()?;
            }
            Ok::<(), StoreError>(())
        }));
    }

    for writer_idx in 0..writers {
        let store = Arc::clone(&store);
        let barrier = Arc::clone(&barrier);
        let conv_id = conv.id;
        let root_id = root.id;
        let streaming_id = streaming_msg.id;
        handles.push(thread::spawn(move || {
            barrier.wait();
            for iter in 0..25 {
                if writer_idx == 0 {
                    // Simulate periodic streaming checkpoint writes.
                    store.update_message_content(
                        streaming_id,
                        &format!("partial checkpoint {iter} searchable_token"),
                        None,
                    )?;
                } else {
                    let msg = Message::user(
                        conv_id,
                        Some(root_id),
                        format!("writer {writer_idx} iter {iter} searchable_token"),
                    );
                    store.insert_message(&msg)?;
                    store.set_active_leaf(conv_id, Some(msg.id))?;
                }
            }
            Ok::<(), StoreError>(())
        }));
    }

    for handle in handles {
        let res = handle.join().expect("rw worker panicked");
        assert!(res.is_ok(), "concurrent rw failed: {:?}", res.err());
    }

    // 2 initial messages + 2 writer threads * 25 inserted messages = 52.
    assert_eq!(store.count_messages().unwrap(), 52);
    let report = shale_store::secrets::checkpoint_store_wal(&store).unwrap();
    assert_eq!(report.busy, 0, "WAL checkpoint should not be blocked");
}

#[test]
fn chunked_knowledge_indexing_and_bulk_import_interleave_cleanly_with_streaming_writes() {
    use shale_core::MessageStatus;

    let dir = tempdir().unwrap();
    let db_path = dir.path().join("chunked_jobs.db");
    let docs_dir = dir.path().join("bulk_docs");
    std::fs::create_dir_all(&docs_dir).unwrap();

    // 70 files exceeds the per-transaction knowledge indexing batch size (32).
    for i in 0..70 {
        std::fs::write(
            docs_dir.join(format!("doc_{i:03}.md")),
            format!("# Document {i}\nChunked indexing content marker_{i}.\n"),
        )
        .unwrap();
    }

    // 70 JSONL conversations exceeds the per-transaction import batch size (32).
    let mut jsonl = String::new();
    for i in 0..70 {
        jsonl.push_str(&format!(
            "{{\"conversation_id\":\"bulk-conv-{i}\",\"role\":\"user\",\"content\":\"Bulk import body {i}\"}}\n"
        ));
    }

    let store = Arc::new(Store::open(&db_path, Arc::new(MemorySecretStore::new())).unwrap());
    let stream_conv = Conversation::new("Active Stream");
    store.create_conversation(&stream_conv).unwrap();
    let stream_msg = Message::assistant(
        stream_conv.id,
        None,
        ProviderKind::OpenAi,
        "gpt-4.1",
        "token 0",
        MessageStatus::Streaming,
    );
    store.insert_message(&stream_msg).unwrap();

    let folder = store.add_knowledge_folder("Bulk Docs", &docs_dir).unwrap();

    let barrier = Arc::new(Barrier::new(3));

    let s1 = Arc::clone(&store);
    let b1 = Arc::clone(&barrier);
    let folder_id = folder.id.clone();
    let indexer = thread::spawn(move || {
        b1.wait();
        s1.index_knowledge_folder(&folder_id)
    });

    let s2 = Arc::clone(&store);
    let b2 = Arc::clone(&barrier);
    let importer = thread::spawn(move || {
        b2.wait();
        s2.import_auto(jsonl.as_bytes(), shale_store::ImportOptions::default())
    });

    let s3 = Arc::clone(&store);
    let b3 = Arc::clone(&barrier);
    let stream_msg_id = stream_msg.id;
    let streamer = thread::spawn(move || {
        b3.wait();
        for step in 1..=30 {
            s3.update_message_content(stream_msg_id, &format!("token {step}"), None)?;
            let _ = s3.list_conversations()?;
            let _ = s3.search_messages("token", 5)?;
        }
        Ok::<(), StoreError>(())
    });

    let index_stats = indexer.join().expect("indexer panicked").unwrap();
    let import_report = importer.join().expect("importer panicked").unwrap();
    streamer.join().expect("streamer panicked").unwrap();

    assert_eq!(index_stats.files_indexed, 70);
    assert_eq!(import_report.conversations_imported, 70);
    assert_eq!(import_report.messages_imported, 70);
    assert_eq!(
        store.get_knowledge_folder(&folder.id).unwrap().doc_count,
        70
    );
    assert_eq!(
        store.get_message(stream_msg.id).unwrap().content,
        "token 30"
    );
    assert_eq!(store.list_conversations().unwrap().len(), 71);
}
