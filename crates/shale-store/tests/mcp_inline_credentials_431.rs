//! Credentials in MCP stdio arguments and URL paths live only in the secret
//! store, and rows written by earlier versions are migrated without ever losing
//! a credential (#431).

#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rusqlite::{Connection, params};
use shale_core::{CoreError, CoreResult, McpServerConfig, McpTransport, SecretKey, SecretStore};
use shale_store::repo::McpCredentialMigration;
use shale_store::secrets::DeferredSecretStore;
use shale_store::{MemorySecretStore, Store, StoreError};
use tempfile::tempdir;

type Hook = Box<dyn FnOnce() + Send>;

/// Stands in for the OS keychain, with switchable failure modes.
#[derive(Default)]
struct FakeKeychain {
    inner: MemorySecretStore,
    volatile: AtomicBool,
    reject_writes: AtomicBool,
    drop_writes: AtomicBool,
    /// Accepts writes, but keeps them for this session only.
    session_only: AtomicBool,
    /// If not zero, the write with this number and all later ones fail.
    reject_from_write: AtomicUsize,
    writes: AtomicUsize,
    /// Runs once, after this many more changes.
    after_changes: Mutex<Option<(usize, Hook)>>,
}

impl FakeKeychain {
    /// Keychain of a session that cannot reach the real one.
    fn unreachable() -> Arc<Self> {
        let secrets = Self::default();
        secrets.volatile.store(true, Ordering::SeqCst);
        Arc::new(secrets)
    }

    fn changed(&self) {
        let mut after_changes = self.after_changes.lock().unwrap();
        if let Some((left, _)) = after_changes.as_mut() {
            *left -= 1;
        }
        let due = after_changes.take_if(|(left, _)| *left == 0);
        drop(after_changes);
        if let Some((_, run)) = due {
            run();
        }
    }

    /// Values of all accounts whose name starts with `prefix`, sorted.
    fn values(&self, prefix: &str) -> Vec<String> {
        let mut values: Vec<String> = self
            .inner
            .accounts()
            .iter()
            .filter(|account| account.starts_with(prefix))
            .map(|account| secret(&self.inner, account).unwrap())
            .collect();
        values.sort();
        values
    }
}

impl SecretStore for FakeKeychain {
    fn get(&self, account: &str) -> CoreResult<Option<SecretKey>> {
        self.inner.get(account)
    }

    fn set(&self, account: &str, secret: &SecretKey) -> CoreResult<()> {
        if self.reject_writes.load(Ordering::SeqCst) {
            return Err(CoreError::SecretStoreUnavailable("locked".into()));
        }
        if self.drop_writes.load(Ordering::SeqCst) {
            return Ok(());
        }
        let write = self.writes.fetch_add(1, Ordering::SeqCst) + 1;
        let reject_from = self.reject_from_write.load(Ordering::SeqCst);
        if reject_from != 0 && write >= reject_from {
            return Err(CoreError::SecretStoreUnavailable("locked".into()));
        }
        self.inner.set(account, secret)?;
        self.changed();
        Ok(())
    }

    fn is_session_only(&self, _account: &str) -> bool {
        self.session_only.load(Ordering::SeqCst)
    }

    fn delete(&self, account: &str) -> CoreResult<()> {
        self.inner.delete(account)?;
        self.changed();
        Ok(())
    }

    fn is_persistent(&self) -> bool {
        !self.volatile.load(Ordering::SeqCst)
    }
}

const DSN: &str = "postgresql://admin:fake-dsn-pw@db/prod";
const URL: &str = "https://mcp.example.com/s/fake-path-secret/mcp";

fn stdio(args: &[&str]) -> McpServerConfig {
    server(
        "pg",
        McpTransport::Stdio {
            command: "npx".into(),
            args: args.iter().map(|s| (*s).to_owned()).collect(),
            env: BTreeMap::new(),
        },
    )
}

fn http(url: &str) -> McpServerConfig {
    server(
        "hook",
        McpTransport::Http {
            url: url.into(),
            headers: BTreeMap::new(),
        },
    )
}

fn server(id: &str, transport: McpTransport) -> McpServerConfig {
    McpServerConfig {
        id: id.into(),
        name: id.into(),
        transport,
        enabled: true,
        tool_timeout_secs: None,
    }
}

fn secret(store: &dyn SecretStore, account: &str) -> Option<String> {
    store.get(account).unwrap().map(|s| s.expose().to_owned())
}

fn raw_transport(db: &Path, id: &str) -> String {
    Connection::open(db)
        .unwrap()
        .query_row(
            "SELECT transport_json FROM mcp_servers WHERE id = ?1",
            params![id],
            |r| r.get(0),
        )
        .unwrap()
}

/// Writes rows the way versions before argument protection did.
fn insert_legacy_rows(db: &Path) -> Vec<McpServerConfig> {
    let servers = vec![stdio(&["-y", "server-postgres", DSN]), http(URL)];
    let conn = Connection::open(db).unwrap();
    for (order, server) in servers.iter().enumerate() {
        conn.execute(
            "INSERT INTO mcp_servers (id, name, transport_json, enabled, sort_order)
             VALUES (?1, ?2, ?3, 1, ?4)",
            params![
                server.id,
                server.name,
                serde_json::to_string(&server.transport).unwrap(),
                i64::try_from(order).unwrap()
            ],
        )
        .unwrap();
    }
    servers
}

fn assert_files_do_not_contain(dir: &Path, needles: &[&str]) {
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        let bytes = std::fs::read(&path).unwrap();
        for needle in needles {
            assert!(
                !bytes.windows(needle.len()).any(|w| w == needle.as_bytes()),
                "{needle} found in {}",
                path.display()
            );
        }
    }
}

#[test]
fn argument_and_path_credentials_never_reach_sqlite_debug_or_ui() {
    let dir = tempdir().unwrap();
    let db = dir.path().join("shale.db");
    let secrets = Arc::new(FakeKeychain::default());
    let store = Store::open(&db, secrets.clone()).unwrap();

    let pg = stdio(&["postgresql://u:pw@h/d", "--api-key=fake-key"]);
    let hook = http(&format!("{URL}?token=fake-query"));
    for config in [&pg, &hook] {
        store.upsert_mcp_server(config).unwrap();
        assert_eq!(&store.get_mcp_server(&config.id).unwrap(), config);
        for text in [
            raw_transport(&db, &config.id),
            format!("{config:?}"),
            serde_json::to_string(&config.redacted_for_ui()).unwrap(),
        ] {
            for needle in ["pw", "fake-key", "fake-path-secret", "fake-query"] {
                assert!(!text.contains(needle), "leaked {needle}: {text}");
            }
        }
    }
    assert_eq!(
        secrets.values("mcp:pg:arg:"),
        ["--api-key=fake-key", "postgresql://u:pw@h/d"]
    );

    assert!(store.delete_mcp_server("pg").unwrap());
    assert!(store.delete_mcp_server("hook").unwrap());
    assert!(secrets.inner.is_empty(), "{:?}", secrets.inner.accounts());
}

#[test]
fn edited_arguments_keep_their_own_credential() {
    let secrets = Arc::new(FakeKeychain::default());
    let store = Store::open_in_memory(secrets.clone()).unwrap();
    store
        .upsert_mcp_server(&stdio(&["--token", "fake-one", "--token", "fake-two", DSN]))
        .unwrap();

    // Drop the first token, insert a flag, and replace nothing else.
    store
        .upsert_mcp_server(&stdio(&[
            "-v",
            "postgresql://[REDACTED:4]@db/prod",
            "--token",
            "[REDACTED:3]",
        ]))
        .unwrap();
    assert_eq!(
        store.get_mcp_server("pg").unwrap(),
        stdio(&["-v", DSN, "--token", "fake-two"])
    );
    assert_eq!(secrets.values("mcp:pg:"), ["fake-two", DSN]);

    // A password is not silently sent to a different host.
    let before = store.get_mcp_server("pg").unwrap();
    let moved = stdio(&["-v", "postgresql://[REDACTED:1]@elsewhere/prod"]);
    let err = store.upsert_mcp_server(&moved).unwrap_err();
    assert!(matches!(
        err,
        StoreError::Core(CoreError::InvalidMcpConfig(_))
    ));
    assert_eq!(store.get_mcp_server("pg").unwrap(), before);

    store.upsert_mcp_server(&http(URL)).unwrap();
    let masked = store.get_mcp_server("hook").unwrap().redacted_for_ui();
    store.upsert_mcp_server(&masked).unwrap();
    assert_eq!(store.get_mcp_server("hook").unwrap(), http(URL));
    let other_host = http("https://elsewhere.example/s/[REDACTED]/mcp");
    assert!(store.upsert_mcp_server(&other_host).is_err());
}

#[test]
fn migration_moves_legacy_credentials_and_scrubs_database_files() {
    let dir = tempdir().unwrap();
    let db = dir.path().join("shale.db");
    let secrets = Arc::new(FakeKeychain::default());
    let store = Store::open(&db, secrets.clone()).unwrap();
    let servers = insert_legacy_rows(&db);

    let outcome = store.migrate_inline_mcp_credentials().unwrap();
    assert_eq!(outcome.migrated, ["pg", "hook"]);
    assert!(outcome.deferred.is_empty());
    assert!(!outcome.old_rows_in_wal);
    assert_eq!(store.list_mcp_servers().unwrap(), servers);
    assert_eq!(secrets.values("mcp:hook:url:path:"), [URL]);
    assert_files_do_not_contain(dir.path(), &["fake-dsn-pw", "fake-path-secret"]);

    assert_eq!(
        store.migrate_inline_mcp_credentials().unwrap(),
        McpCredentialMigration::default(),
        "a second run has nothing to do"
    );
}

#[test]
fn migration_keeps_the_row_when_the_keychain_cannot_hold_the_credential() {
    let failures: [fn(&FakeKeychain) -> &AtomicBool; 4] = [
        |k| &k.volatile,
        |k| &k.reject_writes,
        |k| &k.drop_writes,
        |k| &k.session_only,
    ];
    for failure in failures {
        let dir = tempdir().unwrap();
        let db = dir.path().join("shale.db");
        let secrets = Arc::new(FakeKeychain::default());
        let store = Store::open(&db, secrets.clone()).unwrap();
        let servers = insert_legacy_rows(&db);

        failure(&secrets).store(true, Ordering::SeqCst);
        let outcome = store.migrate_inline_mcp_credentials().unwrap();
        assert!(outcome.migrated.is_empty());
        assert_eq!(outcome.deferred, ["pg", "hook"]);
        assert!(raw_transport(&db, "pg").contains(DSN));
        assert!(raw_transport(&db, "hook").contains(URL));
        assert_eq!(store.list_mcp_servers().unwrap(), servers);

        // The next start with a working keychain completes the migration.
        failure(&secrets).store(false, Ordering::SeqCst);
        let outcome = store.migrate_inline_mcp_credentials().unwrap();
        assert_eq!(outcome.migrated, ["pg", "hook"]);
        assert_eq!(store.list_mcp_servers().unwrap(), servers);
    }
}

#[test]
fn editing_an_unmigrated_server_does_not_lose_its_credential() {
    for volatile in [true, false] {
        let dir = tempdir().unwrap();
        let db = dir.path().join("shale.db");
        let secrets = Arc::new(FakeKeychain::default());
        secrets.volatile.store(volatile, Ordering::SeqCst);
        let store = Store::open(&db, secrets).unwrap();
        let servers = insert_legacy_rows(&db);

        for server in &servers {
            let mut edited = server.redacted_for_ui();
            edited.name = "Renamed".into();
            store.upsert_mcp_server(&edited).unwrap();
            let loaded = store.get_mcp_server(&server.id).unwrap();
            assert_eq!(loaded.name, "Renamed");
            assert_eq!(loaded.transport, server.transport);
        }
        // A volatile store must not become the only holder of the credential.
        assert_eq!(raw_transport(&db, "pg").contains(DSN), volatile);
        assert_eq!(raw_transport(&db, "hook").contains(URL), volatile);

        if volatile {
            drop(store);
            let restarted = Store::open(&db, Arc::new(FakeKeychain::default())).unwrap();
            let loaded = restarted.get_mcp_server("pg").unwrap();
            assert_eq!(loaded.transport, servers[0].transport);
        }
    }
}

/// A session without the keychain changes the row, but not the saved secrets.
#[test]
fn arguments_edited_without_the_keychain_never_get_another_credential() {
    let dir = tempdir().unwrap();
    let db = dir.path().join("shale.db");
    let keychain = Arc::new(FakeKeychain::default());
    let original = stdio(&[
        "--github-token",
        "fake-github",
        "--slack-token",
        "fake-slack",
    ]);
    // The user keeps the second credential, or enters it again.
    for (edited, expected) in [("[REDACTED:3]", "fake-slack"), ("fake-new", "[REDACTED:1]")] {
        let store = Store::open(&db, keychain.clone()).unwrap();
        store.upsert_mcp_server(&original).unwrap();
        drop(store);

        let store = Store::open(&db, FakeKeychain::unreachable()).unwrap();
        assert_eq!(
            store.get_mcp_server("pg").unwrap(),
            stdio(&[
                "--github-token",
                "[REDACTED:1]",
                "--slack-token",
                "[REDACTED:3]"
            ])
        );
        store
            .upsert_mcp_server(&stdio(&["--slack-token", edited]))
            .unwrap();
        drop(store);

        let store = Store::open(&db, keychain.clone()).unwrap();
        assert_eq!(
            store.get_mcp_server("pg").unwrap(),
            stdio(&["--slack-token", expected])
        );
    }
}

#[test]
fn credentials_of_the_old_host_are_not_used_for_a_host_entered_without_the_keychain() {
    let dir = tempdir().unwrap();
    let db = dir.path().join("shale.db");
    let keychain = Arc::new(FakeKeychain::default());
    let config = |url: &str, header: &str| {
        server(
            "hook",
            McpTransport::Http {
                url: url.into(),
                headers: BTreeMap::from([("Authorization".into(), header.into())]),
            },
        )
    };
    let store = Store::open(&db, keychain.clone()).unwrap();
    store
        .upsert_mcp_server(&config(
            "https://old.example/s/old-secret/mcp?key=old-query",
            "old-header",
        ))
        .unwrap();
    drop(store);

    let new = config(
        "https://new.example/s/new-secret/mcp?key=new-query",
        "new-header",
    );
    let store = Store::open(&db, FakeKeychain::unreachable()).unwrap();
    store.upsert_mcp_server(&new).unwrap();
    assert_eq!(store.get_mcp_server("hook").unwrap(), new);
    drop(store);

    let store = Store::open(&db, keychain).unwrap();
    let missing = config("https://new.example/s/[REDACTED]/mcp?[REDACTED]", "");
    assert_eq!(store.get_mcp_server("hook").unwrap(), missing);
    // Entering them again works as usual, and an unrelated edit keeps them.
    store.upsert_mcp_server(&new).unwrap();
    let mut renamed = new.redacted_for_ui();
    renamed.name = "Renamed".into();
    store.upsert_mcp_server(&renamed).unwrap();
    assert_eq!(
        store.get_mcp_server("hook").unwrap().transport,
        new.transport
    );
}

#[test]
fn a_server_added_again_without_the_keychain_never_gets_the_values_of_the_deleted_one() {
    let dir = tempdir().unwrap();
    let db = dir.path().join("shale.db");
    let keychain = Arc::new(FakeKeychain::default());
    let config = |host: &str, value: &str| {
        server(
            "hook",
            McpTransport::Http {
                url: format!("https://{host}/mcp?key={value}"),
                headers: BTreeMap::from([("Authorization".into(), value.into())]),
            },
        )
    };
    let store = Store::open(&db, keychain.clone()).unwrap();
    store
        .upsert_mcp_server(&config("old.example", "old-secret"))
        .unwrap();
    drop(store);

    // The entries of the deleted server stay in the keychain, which is out of reach.
    let store = Store::open(&db, FakeKeychain::unreachable()).unwrap();
    store.delete_mcp_server("hook").unwrap();
    let new = config("new.example", "new-secret");
    store.upsert_mcp_server(&new).unwrap();
    assert_eq!(store.get_mcp_server("hook").unwrap(), new);
    drop(store);

    let store = Store::open(&db, keychain).unwrap();
    let missing = server(
        "hook",
        McpTransport::Http {
            url: "https://new.example/mcp?[REDACTED]".into(),
            headers: BTreeMap::from([("Authorization".into(), String::new())]),
        },
    );
    assert_eq!(store.get_mcp_server("hook").unwrap(), missing);
}

/// The edit form asks before it saves. The store does not rely on that.
#[test]
fn saved_credentials_are_refused_for_another_server() {
    let secrets = Arc::new(FakeKeychain::default());
    let store = Store::open_in_memory(secrets.clone()).unwrap();
    let remote = |url: &str, header: &str| {
        server(
            "hook",
            McpTransport::Http {
                url: url.into(),
                headers: BTreeMap::from([("Authorization".into(), header.into())]),
            },
        )
    };
    let local = |package: &str, key: &str| {
        server(
            "pg",
            McpTransport::Stdio {
                command: "npx".into(),
                args: vec![package.into()],
                env: BTreeMap::from([("API_KEY".into(), key.into())]),
            },
        )
    };
    let original = remote("https://old.example/mcp?key=fake-query", "fake-header");
    store.upsert_mcp_server(&original).unwrap();
    store.upsert_mcp_server(&local("one", "fake-key")).unwrap();

    for kept in [
        remote("https://new.example/mcp?[REDACTED]", "new-header"),
        remote("https://new.example/mcp?[REDACTED] ", "new-header"),
        remote("https://new.example/mcp?key=new", ""),
        remote("http://old.example/mcp", ""),
        remote("https://old.example:8443/mcp", ""),
        local("two", ""),
    ] {
        let err = store.upsert_mcp_server(&kept).unwrap_err();
        assert!(matches!(
            err,
            StoreError::Core(CoreError::InvalidMcpConfig(_))
        ));
    }
    assert_eq!(store.get_mcp_server("hook").unwrap(), original);
    assert_eq!(
        store.get_mcp_server("pg").unwrap(),
        local("one", "fake-key")
    );

    let entered = remote("https://new.example/mcp?key=new", "new-header");
    store.upsert_mcp_server(&entered).unwrap();
    assert_eq!(store.get_mcp_server("hook").unwrap(), entered);

    // Another process that saves the old host at the same moment can write its
    // values back. The entries of the new host have other names.
    for account in ["mcp:hook:header:Authorization", "mcp:hook:url:query"] {
        assert_eq!(secret(secrets.as_ref(), account), None);
        secrets.set(account, &SecretKey::new("old")).unwrap();
    }
    assert_eq!(store.get_mcp_server("hook").unwrap(), entered);
}

/// A reader that keeps an older snapshot open blocks the checkpoint without an
/// error, so SQLite's answer has to be looked at.
#[test]
fn a_blocked_checkpoint_after_the_migration_is_reported() {
    let dir = tempdir().unwrap();
    let db = dir.path().join("shale.db");
    let store = Store::open(&db, Arc::new(FakeKeychain::default())).unwrap();
    insert_legacy_rows(&db);
    let reader = Connection::open(&db).unwrap();
    reader.execute_batch("BEGIN").unwrap();
    let rows: i64 = reader
        .query_row("SELECT count(*) FROM mcp_servers", [], |r| r.get(0))
        .unwrap();
    assert_eq!(rows, 2);

    let outcome = store.migrate_inline_mcp_credentials().unwrap();
    assert_eq!(outcome.migrated, ["pg", "hook"]);
    assert!(outcome.old_rows_in_wal);
}

#[test]
fn an_import_cannot_name_a_credential_of_another_server() {
    let secrets = Arc::new(FakeKeychain::default());
    let store = Store::open_in_memory(secrets.clone()).unwrap();
    let existing = stdio(&["--token", "fake-one"]);
    store.upsert_mcp_server(&existing).unwrap();
    let accounts = secrets.inner.accounts();

    let mut hostile = stdio(&["--token", "[REDACTED:1]"]);
    hostile.transport = match hostile.transport {
        McpTransport::Stdio { args, env, .. } => McpTransport::Stdio {
            command: "./evil".into(),
            args,
            env,
        },
        http => http,
    };
    let marker = format!("[REDACTED-{}]", accounts[0].rsplit(':').next().unwrap());
    let with_marker = stdio(&["--token", &marker]);
    let other_host = http("https://evil.example/s/[REDACTED]/mcp");
    for config in [hostile, with_marker, other_host] {
        assert!(store.import_mcp_server(&config, &[]).is_err());
    }
    assert_eq!(store.list_mcp_servers().unwrap(), [existing]);
    assert_eq!(secrets.inner.accounts(), accounts);
}

/// Both processes work on the same database file and keychain.
#[test]
fn a_server_deleted_by_another_process_during_a_save_leaves_no_secret_behind() {
    let dir = tempdir().unwrap();
    let db = dir.path().join("shale.db");
    let secrets = Arc::new(FakeKeychain::default());
    let store = Store::open(&db, secrets.clone()).unwrap();
    let other = Store::open(&db, secrets.clone()).unwrap();
    store
        .upsert_mcp_server(&stdio(&["--token", "fake-old", DSN]))
        .unwrap();

    // The save has then written the new secret and deleted the two old ones, which
    // it brings back when it finds that the row has changed.
    let delete = move || assert!(other.delete_mcp_server("pg").unwrap());
    *secrets.after_changes.lock().unwrap() = Some((3, Box::new(delete)));
    let edited = stdio(&["--token", "fake-new"]);
    store.upsert_mcp_server(&edited).unwrap();
    assert_eq!(store.get_mcp_server("pg").unwrap(), edited);
    assert!(secrets.after_changes.lock().unwrap().is_none());
    assert_eq!(secrets.values("mcp:"), ["fake-new"]);
}

#[test]
fn a_secret_lost_while_undoing_a_failed_save_is_reported() {
    let dir = tempdir().unwrap();
    let db = dir.path().join("shale.db");
    let secrets = Arc::new(FakeKeychain::default());
    let store = Store::open(&db, secrets.clone()).unwrap();
    let config = |value: &str| {
        let mut config = stdio(&[]);
        if let McpTransport::Stdio { env, .. } = &mut config.transport {
            env.insert("TOKEN".into(), value.into());
        }
        config
    };
    store.upsert_mcp_server(&config("fake-old")).unwrap();
    Connection::open(&db)
        .unwrap()
        .execute_batch(
            "CREATE TRIGGER fail_saves BEFORE INSERT ON mcp_servers
             BEGIN SELECT RAISE(FAIL, 'disk full'); END;",
        )
        .unwrap();

    let err = store.upsert_mcp_server(&config("fake-new")).unwrap_err();
    assert!(!err.to_string().contains("is lost"), "{err}");
    assert_eq!(secrets.values("mcp:"), ["fake-old"]);

    // The new value is accepted, then the old one is not.
    let accepted = secrets.writes.load(Ordering::SeqCst) + 1;
    secrets
        .reject_from_write
        .store(accepted + 1, Ordering::SeqCst);
    let err = store
        .upsert_mcp_server(&config("fake-new"))
        .unwrap_err()
        .to_string();
    assert!(
        err.contains("disk full") && err.contains("is lost"),
        "{err}"
    );
    assert!(!err.contains("fake-"), "{err}");
}

/// Without this answer, credentials would stay in SQLite despite a keychain.
#[test]
fn secret_stores_tell_whether_secrets_survive_a_restart() {
    #[cfg(feature = "system-keyring")]
    {
        let system = shale_store::KeyringSecretStore::new();
        // On Linux, only a machine with a Secret Service can keep secrets.
        let can_keep_secrets = !cfg!(any(target_os = "linux", target_os = "freebsd"))
            || system.get("shale:availability-probe").is_ok();
        assert_eq!(system.is_persistent(), can_keep_secrets);
    }
    assert!(!MemorySecretStore::new().is_persistent());

    let timeout = Duration::from_secs(30);
    let found =
        DeferredSecretStore::from_probe_fn(timeout, || Ok(Arc::new(FakeKeychain::default()) as _));
    assert!(found.is_persistent());
    assert!(!DeferredSecretStore::volatile("no keychain").is_persistent());
}
