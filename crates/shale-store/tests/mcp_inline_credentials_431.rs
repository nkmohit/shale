//! Credentials in MCP stdio arguments and URL paths live only in the secret
//! store, and rows written by earlier versions are migrated without ever losing
//! a credential (#431).

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use rusqlite::{Connection, params};
use shale_core::{CoreError, CoreResult, McpServerConfig, McpTransport, SecretKey, SecretStore};
use shale_store::repo::{McpCredentialMigration, mcp_arg_account, mcp_url_path_account};
use shale_store::{MemorySecretStore, Store, StoreError};
use tempfile::tempdir;

/// Stands in for the OS keychain, with switchable failure modes.
#[derive(Default)]
struct FakeKeychain {
    inner: MemorySecretStore,
    volatile: AtomicBool,
    reject_writes: AtomicBool,
    drop_writes: AtomicBool,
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
        self.inner.set(account, secret)
    }

    fn delete(&self, account: &str) -> CoreResult<()> {
        self.inner.delete(account)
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
        secret(secrets.as_ref(), &mcp_arg_account("pg", 0)).as_deref(),
        Some("postgresql://u:pw@h/d")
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
    assert_eq!(
        secrets.inner.accounts(),
        [mcp_arg_account("pg", 1), mcp_arg_account("pg", 3)]
    );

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
    assert_eq!(store.list_mcp_servers().unwrap(), servers);
    assert_eq!(
        secret(secrets.as_ref(), &mcp_url_path_account("hook")).as_deref(),
        Some(URL)
    );
    assert_files_do_not_contain(dir.path(), &["fake-dsn-pw", "fake-path-secret"]);

    assert_eq!(
        store.migrate_inline_mcp_credentials().unwrap(),
        McpCredentialMigration::default(),
        "a second run has nothing to do"
    );
}

#[test]
fn migration_keeps_the_row_when_the_keychain_cannot_hold_the_credential() {
    let failures: [fn(&FakeKeychain) -> &AtomicBool; 3] =
        [|k| &k.volatile, |k| &k.reject_writes, |k| &k.drop_writes];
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
