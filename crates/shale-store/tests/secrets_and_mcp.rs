use std::collections::BTreeMap;
use std::sync::Arc;
use std::thread;

use shale_core::{McpServerConfig, McpTransport, SecretKey, SecretStore};
use shale_store::repo::{mcp_env_account, mcp_header_account};
use shale_store::{MemorySecretStore, Store};
use tempfile::tempdir;

#[test]
fn memory_secret_store_crud_redaction_and_concurrency() {
    let secrets = Arc::new(MemorySecretStore::new());
    assert!(secrets.is_empty());
    assert_eq!(secrets.get("missing").unwrap(), None);
    assert!(!secrets.has("missing").unwrap());
    // Deleting absent entry succeeds.
    secrets.delete("missing").unwrap();

    let secret_val = "sk-live-super-secret-value-999";
    secrets.set("openai", &SecretKey::new(secret_val)).unwrap();
    assert!(secrets.has("openai").unwrap());
    assert_eq!(secrets.get("openai").unwrap().unwrap().expose(), secret_val);

    // Debug output must never leak secret values.
    let dbg = format!("{secrets:?}");
    assert!(!dbg.contains(secret_val));

    // Empty secret counts as not-has.
    secrets.set("empty", &SecretKey::new("")).unwrap();
    assert!(!secrets.has("empty").unwrap());

    // Overwrite & delete
    secrets
        .set("openai", &SecretKey::new("sk-rotated-value"))
        .unwrap();
    assert_eq!(
        secrets.get("openai").unwrap().unwrap().expose(),
        "sk-rotated-value"
    );
    secrets.delete("openai").unwrap();
    assert_eq!(secrets.get("openai").unwrap(), None);

    // Concurrent reads/writes
    let handles: Vec<_> = (0..8)
        .map(|i| {
            let s = secrets.clone();
            thread::spawn(move || {
                let acct = format!("worker-{i}");
                let val = format!("secret-{i}");
                s.set(&acct, &SecretKey::new(val.clone())).unwrap();
                assert_eq!(s.get(&acct).unwrap().unwrap().expose(), val);
            })
        })
        .collect();
    for h in handles {
        h.join().unwrap();
    }
    assert!(secrets.len() >= 8);
}

#[test]
fn mcp_secrets_are_stripped_from_sqlite_file_and_rehydrated_from_secret_store() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("shale.db");
    let secrets = Arc::new(MemorySecretStore::new());
    let store = Store::open(&db_path, secrets.clone()).unwrap();

    let stdio_secret = "ghp_SUPER_SECRET_GITHUB_TOKEN_424242";
    let http_secret = "Bearer sk-mcp-http-secret-token-777777";

    let mut env = BTreeMap::new();
    env.insert("GITHUB_PERSONAL_ACCESS_TOKEN".into(), stdio_secret.into());
    env.insert("EMPTY_VAR".into(), String::new());
    let stdio_server = McpServerConfig {
        id: "github".into(),
        name: "GitHub MCP".into(),
        transport: McpTransport::Stdio {
            command: "npx".into(),
            args: vec!["-y".into(), "@modelcontextprotocol/server-github".into()],
            env,
        },
        enabled: true,
    };

    let mut headers = BTreeMap::new();
    headers.insert("Authorization".into(), http_secret.into());
    let http_server = McpServerConfig {
        id: "remote-docs".into(),
        name: "Remote Docs".into(),
        transport: McpTransport::Http {
            url: "https://mcp.example.com/v1".into(),
            headers,
        },
        enabled: true,
    };

    store.upsert_mcp_server(&stdio_server).unwrap();
    store.upsert_mcp_server(&http_server).unwrap();

    // 1. SecretStore holds the exact account keys.
    assert_eq!(
        secrets
            .get(&mcp_env_account("github", "GITHUB_PERSONAL_ACCESS_TOKEN"))
            .unwrap()
            .unwrap()
            .expose(),
        stdio_secret
    );
    assert_eq!(
        secrets
            .get(&mcp_header_account("remote-docs", "Authorization"))
            .unwrap()
            .unwrap()
            .expose(),
        http_secret
    );

    // 2. Rehydration returns identical configs.
    assert_eq!(store.get_mcp_server("github").unwrap(), stdio_server);
    assert_eq!(store.get_mcp_server("remote-docs").unwrap(), http_server);
    assert_eq!(store.list_mcp_servers().unwrap().len(), 2);

    // 3. Raw SQLite database bytes (and any WAL/SHM files) contain ZERO secret strings!
    drop(store);
    for entry in std::fs::read_dir(dir.path()).unwrap() {
        let p = entry.unwrap().path();
        if p.is_file() {
            let bytes = std::fs::read(&p).unwrap();
            assert!(
                !bytes
                    .windows(stdio_secret.len())
                    .any(|w| w == stdio_secret.as_bytes()),
                "stdio secret leaked into file {}",
                p.display()
            );
            assert!(
                !bytes
                    .windows(http_secret.len())
                    .any(|w| w == http_secret.as_bytes()),
                "http secret leaked into file {}",
                p.display()
            );
        }
    }

    // 4. Reopen, update to remove env var, verify stale keychain entry is cleaned up.
    let store = Store::open(&db_path, secrets.clone()).unwrap();
    let updated = McpServerConfig {
        id: "github".into(),
        name: "GitHub MCP".into(),
        transport: McpTransport::Stdio {
            command: "npx".into(),
            args: vec![],
            env: BTreeMap::new(),
        },
        enabled: false,
    };
    store.upsert_mcp_server(&updated).unwrap();
    assert_eq!(
        secrets
            .get(&mcp_env_account("github", "GITHUB_PERSONAL_ACCESS_TOKEN"))
            .unwrap(),
        None
    );

    // 5. Delete HTTP server -> verify its header secret is deleted too.
    assert!(store.delete_mcp_server("remote-docs").unwrap());
    assert!(!store.delete_mcp_server("remote-docs").unwrap());
    assert_eq!(
        secrets
            .get(&mcp_header_account("remote-docs", "Authorization"))
            .unwrap(),
        None
    );
}

#[cfg(feature = "system-keyring")]
#[test]
fn keyring_secret_store_constructs_with_shale_service() {
    assert_eq!(shale_store::secrets::KEYCHAIN_SERVICE, "shale");
    let _kr = shale_store::KeyringSecretStore::new();
    let _custom = shale_store::KeyringSecretStore::with_service("shale-test");
}
