#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::collections::BTreeMap;
use std::sync::Arc;
use std::thread;

use shale_core::{McpServerConfig, McpTransport, SecretKey, SecretStore};
use shale_store::repo::{McpServerImport, mcp_env_account, mcp_header_account};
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

/// The only value of `account`. A server that is added while secrets do not survive a restart
/// gets entries whose names have an id at the end.
fn value_under(secrets: &MemorySecretStore, account: &str) -> String {
    let accounts = secrets.accounts();
    let found: Vec<&String> = accounts
        .iter()
        .filter(|name| name.starts_with(account))
        .collect();
    assert_eq!(found.len(), 1, "{accounts:?}");
    let value = secrets.get(found[0]).unwrap().unwrap();
    value.expose().to_owned()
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
        tool_timeout_secs: None,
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
        tool_timeout_secs: None,
    };

    store.upsert_mcp_server(&stdio_server).unwrap();
    store.upsert_mcp_server(&http_server).unwrap();

    // 1. SecretStore holds the values under the accounts of their server.
    assert_eq!(
        secrets
            .get(&mcp_env_account("github", "GITHUB_PERSONAL_ACCESS_TOKEN"))
            .unwrap()
            .unwrap()
            .expose(),
        stdio_secret
    );
    let header_account = mcp_header_account("remote-docs", "Authorization");
    assert_eq!(value_under(&secrets, &header_account), http_secret);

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
        tool_timeout_secs: None,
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

#[test]
fn mcp_http_url_rejects_userinfo_isolates_query_tokens_and_preserves_redacted_roundtrip() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("shale.db");
    let secrets = Arc::new(MemorySecretStore::new());
    let store = Store::open(&db_path, secrets.clone()).unwrap();

    // 1. Embedded userinfo credentials must be rejected outright.
    let bad_userinfo = McpServerConfig {
        id: "bad-http".into(),
        name: "Bad HTTP".into(),
        transport: McpTransport::Http {
            url: "https://alice:topsecret@mcp.example.com/v1".into(),
            headers: BTreeMap::new(),
        },
        enabled: true,
        tool_timeout_secs: None,
    };
    let err = store.upsert_mcp_server(&bad_userinfo).unwrap_err();
    assert!(matches!(
        err,
        shale_store::StoreError::Core(shale_core::CoreError::InvalidMcpConfig(_))
    ));

    // 2. Query tokens and fragments are stripped from SQLite; query is isolated in SecretStore.
    let query_canary = "canary_query_token_987654";
    let frag_canary = "canary_fragment_123456";
    let header_canary = "Bearer canary_header_secret_555";
    let mut headers = BTreeMap::new();
    headers.insert("Authorization".into(), header_canary.into());
    let http_srv = McpServerConfig {
        id: "remote-q".into(),
        name: "Remote Query".into(),
        transport: McpTransport::Http {
            url: format!("https://mcp.example.com/v1?api_key={query_canary}#{frag_canary}"),
            headers,
        },
        enabled: true,
        tool_timeout_secs: None,
    };
    store.upsert_mcp_server(&http_srv).unwrap();

    let query_account = shale_store::repo::mcp_url_query_account("remote-q");
    assert_eq!(
        value_under(&secrets, &query_account),
        format!("api_key={query_canary}")
    );

    // Rehydration returns the query string (without fragment) and header secret.
    let rehydrated = store.get_mcp_server("remote-q").unwrap();
    assert_eq!(
        rehydrated.transport,
        McpTransport::Http {
            url: format!("https://mcp.example.com/v1?api_key={query_canary}"),
            headers: BTreeMap::from([("Authorization".into(), header_canary.into())]),
        }
    );

    // 3. Round-tripping redacted_for_ui() (e.g. toggling enabled/renaming) preserves secrets!
    let mut redacted = rehydrated.redacted_for_ui();
    redacted.name = "Remote Query Renamed".into();
    redacted.enabled = false;
    store.upsert_mcp_server(&redacted).unwrap();

    let after_redacted_save = store.get_mcp_server("remote-q").unwrap();
    assert_eq!(after_redacted_save.name, "Remote Query Renamed");
    assert!(!after_redacted_save.enabled);
    assert_eq!(after_redacted_save.transport, rehydrated.transport);

    // 4. set_mcp_server_enabled toggles enabled cleanly without touching secrets.
    let toggled = store.set_mcp_server_enabled("remote-q", true).unwrap();
    assert!(toggled.enabled);
    assert_eq!(toggled.transport, rehydrated.transport);

    // 5. Raw SQLite bytes must contain ZERO occurrences of query, fragment, or header canaries.
    drop(store);
    for entry in std::fs::read_dir(dir.path()).unwrap() {
        let p = entry.unwrap().path();
        if p.is_file() {
            let bytes = std::fs::read(&p).unwrap();
            for canary in [query_canary, frag_canary, header_canary] {
                assert!(
                    !bytes.windows(canary.len()).any(|w| w == canary.as_bytes()),
                    "secret canary `{canary}` leaked into {}",
                    p.display()
                );
            }
        }
    }

    // 6. Deleting the server removes its query and header secrets from SecretStore.
    let store = Store::open(&db_path, secrets.clone()).unwrap();
    assert!(store.delete_mcp_server("remote-q").unwrap());
    assert_eq!(
        secrets
            .get(&shale_store::repo::mcp_url_query_account("remote-q"))
            .unwrap(),
        None
    );
    assert_eq!(
        secrets
            .get(&mcp_header_account("remote-q", "Authorization"))
            .unwrap(),
        None
    );
}

#[test]
fn write_permitted_file_sets_private_mode_and_rejects_symlinks() {
    let dir = tempdir().unwrap();
    let target = dir.path().join("export.md");

    let save = |path: &std::path::Path, contents: &[u8]| {
        let permission = shale_store::permission_for_existing_file(path);
        shale_store::write_permitted_file(path, contents, &permission)
    };
    save(&target, b"# Private Transcript\n").unwrap();
    assert_eq!(
        std::fs::read_to_string(&target).unwrap(),
        "# Private Transcript\n"
    );

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::symlink_metadata(&target)
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600, "atomic export must have 0o600 permissions");

        // Overwrite existing regular file atomically, leaving no temp files behind.
        save(&target, b"# Updated Transcript\n").unwrap();
        assert_eq!(
            std::fs::read_to_string(&target).unwrap(),
            "# Updated Transcript\n"
        );
        let entries: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(entries.len(), 1, "no temporary export files may remain");

        // Symlink destination must be rejected without modifying the symlink target.
        let victim = dir.path().join("victim.txt");
        std::fs::write(&victim, b"untouched").unwrap();
        let link = dir.path().join("symlink_export.md");
        std::os::unix::fs::symlink(&victim, &link).unwrap();

        let err = save(&link, b"overwritten").unwrap_err();
        assert!(matches!(err, shale_store::StoreError::Io(_)));
        assert_eq!(std::fs::read_to_string(&victim).unwrap(), "untouched");
    }
}

fn sorted_file_names(dir: &std::path::Path) -> Vec<String> {
    let mut names: Vec<_> = std::fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    names
}

/// What happens to the target between the dialog's answer and the write.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Between {
    Nothing,
    /// The same file gets other contents of the same size.
    Edited,
    /// Another file takes the name. Size and time are those of the old one.
    Swapped,
    Deleted,
}

/// A permission covers the file that existed when the dialog closed, and nothing else.
#[test]
fn write_permitted_file_replaces_only_the_file_the_user_agreed_to_426() {
    use shale_store::{PermittedWrite, permission_for_existing_file, write_permitted_file};

    for existed in [false, true] {
        for between in [
            Between::Nothing,
            Between::Edited,
            Between::Swapped,
            Between::Deleted,
        ] {
            let case = format!("existed: {existed}, then {between:?}");
            let dir = tempdir().unwrap();
            let target = dir.path().join("notes.md");
            if existed {
                std::fs::write(&target, "old").unwrap();
            }
            let permission = permission_for_existing_file(&target);
            let modified =
                |path: &std::path::Path| std::fs::metadata(path).and_then(|meta| meta.modified());
            let set_modified = |path: &std::path::Path, time| {
                let file = std::fs::File::options().write(true).open(path).unwrap();
                file.set_modified(time).unwrap();
            };
            match between {
                Between::Nothing => {}
                Between::Edited => {
                    let before = modified(&target).unwrap_or(std::time::SystemTime::UNIX_EPOCH);
                    std::fs::write(&target, "new").unwrap();
                    // Some file systems only store whole seconds.
                    set_modified(&target, before + std::time::Duration::from_secs(5));
                }
                Between::Swapped => {
                    let other = dir.path().join("other.md");
                    std::fs::write(&other, "new").unwrap();
                    if let Ok(time) = modified(&target) {
                        set_modified(&other, time);
                    }
                    std::fs::rename(&other, &target).unwrap();
                }
                Between::Deleted => {
                    let _ = std::fs::remove_file(&target);
                }
            }

            let result = write_permitted_file(&target, b"export", &permission).unwrap();
            let changed = matches!(between, Between::Edited | Between::Swapped);
            if changed {
                assert!(matches!(result, PermittedWrite::Taken(_)), "{case}");
                assert_eq!(std::fs::read_to_string(&target).unwrap(), "new", "{case}");
            } else {
                assert_eq!(result, PermittedWrite::Written(target.clone()), "{case}");
                assert_eq!(std::fs::read_to_string(&target).unwrap(), "export");
            }
            assert_eq!(sorted_file_names(dir.path()), ["notes.md"], "{case}");

            // The answer to the question about the new file covers that file.
            if let PermittedWrite::Taken(existing) = result {
                let replace = shale_core::SavePermission::Replace(existing);
                for (contents, written) in [("again", true), ("stale", false)] {
                    let result =
                        write_permitted_file(&target, contents.as_bytes(), &replace).unwrap();
                    assert_eq!(matches!(result, PermittedWrite::Written(_)), written);
                }
                assert_eq!(std::fs::read_to_string(&target).unwrap(), "again");
                let keep_both = shale_core::SavePermission::KeepBoth;
                let result = write_permitted_file(&target, b"both", &keep_both).unwrap();
                let numbered = dir.path().join("notes (2).md");
                assert_eq!(result, PermittedWrite::Written(numbered));
                assert_eq!(std::fs::read_to_string(&target).unwrap(), "again");
            }
        }
    }
}

/// Two windows that write at the same moment must not both use the permission for one file.
#[test]
fn parallel_permitted_writes_replace_a_file_once_426() {
    use shale_store::{PermittedWrite, permission_for_existing_file, write_permitted_file};

    for existed in [false, true] {
        for _ in 0..20 {
            let dir = tempdir().unwrap();
            let target = dir.path().join("notes.md");
            if existed {
                std::fs::write(&target, "old").unwrap();
            }
            let permission = permission_for_existing_file(&target);
            let start = std::sync::Barrier::new(2);
            let written = thread::scope(|scope| {
                let writers = ["window 1", "window 2"].map(|contents| {
                    let (target, permission, start) = (&target, &permission, &start);
                    scope.spawn(move || {
                        start.wait();
                        let result =
                            write_permitted_file(target, contents.as_bytes(), permission).unwrap();
                        matches!(result, PermittedWrite::Written(_)).then_some(contents)
                    })
                });
                let results = writers.map(|writer| writer.join().unwrap());
                results.into_iter().flatten().collect::<Vec<_>>()
            });
            assert_eq!(written.len(), 1, "existed: {existed}, {written:?}");
            assert_eq!(std::fs::read_to_string(&target).unwrap(), written[0]);
            assert_eq!(sorted_file_names(dir.path()), ["notes.md"]);
        }
    }
}

#[test]
fn write_private_file_unique_numbers_taken_names_and_keeps_existing_files() {
    let dir = tempdir().unwrap();
    let target = dir.path().join("main.py");
    std::fs::write(&target, "original").unwrap();
    // A folder that holds a numbered name is skipped too.
    std::fs::create_dir(dir.path().join("main (2).py")).unwrap();

    let written = shale_store::write_private_file_unique(&target, b"generated").unwrap();
    assert_eq!(written, dir.path().join("main (3).py"));
    assert_eq!(std::fs::read_to_string(&target).unwrap(), "original");
    assert_eq!(std::fs::read_to_string(&written).unwrap(), "generated");

    let no_extension = dir.path().join("LICENSE");
    for expected in ["LICENSE", "LICENSE (2)"] {
        let written = shale_store::write_private_file_unique(&no_extension, b"text").unwrap();
        assert_eq!(written, dir.path().join(expected));
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&written).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "numbered exports must stay private");
    }
    assert_eq!(
        sorted_file_names(dir.path()),
        [
            "LICENSE",
            "LICENSE (2)",
            "main (2).py",
            "main (3).py",
            "main.py"
        ],
        "no temporary files may remain"
    );
}

#[test]
fn write_private_file_unique_shortens_the_stem_of_overlong_numbered_names() {
    let dir = tempdir().unwrap();
    // 255 bytes: the longest name that fits, so a number only fits on a shorter stem.
    let target = dir.path().join(format!("{}.md", "é".repeat(126)));
    let first = shale_store::write_private_file_unique(&target, b"1").unwrap();
    let second = shale_store::write_private_file_unique(&target, b"2").unwrap();
    assert_eq!(first, target);
    let name = second.file_name().unwrap().to_str().unwrap();
    assert!(name.len() <= 255 && name.ends_with("é (2).md"), "{name}");
    assert_eq!(std::fs::read_to_string(&first).unwrap(), "1");
}

#[test]
fn write_private_file_unique_gives_parallel_writers_different_files() {
    const WRITERS: usize = 16;
    let dir = tempdir().unwrap();
    let target = dir.path().join("new-chat.md");
    let barrier = std::sync::Barrier::new(WRITERS);

    std::thread::scope(|scope| {
        let writers: Vec<_> = (0..WRITERS)
            .map(|writer| {
                let (target, barrier) = (&target, &barrier);
                scope.spawn(move || {
                    let body = format!("export {writer}");
                    barrier.wait();
                    let path =
                        shale_store::write_private_file_unique(target, body.as_bytes()).unwrap();
                    (path, body)
                })
            })
            .collect();
        let results: Vec<_> = writers.into_iter().map(|w| w.join().unwrap()).collect();
        for (path, body) in results {
            assert_eq!(std::fs::read_to_string(path).unwrap(), body);
        }
    });
    assert_eq!(sorted_file_names(dir.path()).len(), WRITERS);
}

#[test]
fn untrusted_files_are_marked_as_downloaded_and_replace_nothing() {
    let dir = tempdir().unwrap();
    let target = dir.path().join("artifact.js");
    std::fs::write(&target, b"old").unwrap();
    let taken = target;
    let target = shale_store::write_untrusted_file_unique(&taken, b"alert(1)").unwrap();
    assert_eq!(target, dir.path().join("artifact (2).js"));
    assert_eq!(std::fs::read_to_string(&taken).unwrap(), "old");
    assert_eq!(std::fs::read_to_string(&target).unwrap(), "alert(1)");

    #[cfg(target_os = "macos")]
    {
        let output = std::process::Command::new("/usr/bin/xattr")
            .args(["-p", "com.apple.quarantine"])
            .arg(&target)
            .output()
            .unwrap();
        let value = String::from_utf8(output.stdout).unwrap();
        assert!(
            value.starts_with("0081;") && value.contains(";Shale;"),
            "{value:?}"
        );
    }
    #[cfg(windows)]
    {
        let mut stream = target.into_os_string();
        stream.push(":Zone.Identifier");
        let mark = std::fs::read_to_string(stream).unwrap();
        assert!(mark.contains("ZoneId=3"), "{mark:?}");
    }
}

#[test]
fn mcp_server_tool_timeout_round_trips_and_migrates_from_v2() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("legacy_v2.db");

    // 1. Create a genuine v2 database without `tool_timeout_secs` column and insert a legacy row.
    {
        let conn = rusqlite::Connection::open(&db_path).unwrap();
        conn.execute_batch(
            "CREATE TABLE schema_migrations (
                version    INTEGER PRIMARY KEY NOT NULL,
                name       TEXT NOT NULL,
                applied_at INTEGER NOT NULL
            );",
        )
        .unwrap();
        for migration in &shale_store::migrations::MIGRATIONS[..2] {
            conn.execute_batch(migration.sql).unwrap();
            conn.execute(
                "INSERT INTO schema_migrations (version, name, applied_at) VALUES (?1, ?2, 0)",
                rusqlite::params![migration.version, migration.name],
            )
            .unwrap();
        }
        conn.execute(
            "INSERT INTO mcp_servers (id, name, transport_json, enabled, sort_order)
             VALUES ('legacy', 'Legacy Server', '{\"type\":\"stdio\",\"command\":\"echo\"}', 1, 0)",
            [],
        )
        .unwrap();
    }

    // 2. Opening Store applies v3 migration seamlessly and loads legacy row with None timeout.
    let secrets = Arc::new(MemorySecretStore::new());
    let store = Store::open(&db_path, secrets).unwrap();
    let legacy = store.get_mcp_server("legacy").unwrap();
    assert_eq!(legacy.tool_timeout_secs, None);
    assert_eq!(
        legacy.effective_tool_timeout_secs(),
        shale_core::DEFAULT_MCP_TOOL_TIMEOUT_SECS
    );

    // 3. Upserting a custom timeout persists and reloads across get/list.
    let mut updated = legacy;
    updated.tool_timeout_secs = Some(240);
    store.upsert_mcp_server(&updated).unwrap();
    assert_eq!(
        store.get_mcp_server("legacy").unwrap().tool_timeout_secs,
        Some(240)
    );
    assert_eq!(
        store.list_mcp_servers().unwrap()[0].tool_timeout_secs,
        Some(240)
    );

    // 4. Clearing back to None works cleanly.
    updated.tool_timeout_secs = None;
    store.upsert_mcp_server(&updated).unwrap();
    assert_eq!(
        store.get_mcp_server("legacy").unwrap().tool_timeout_secs,
        None
    );
}

fn http_server(id: &str, url: &str, authorization: &str) -> McpServerConfig {
    McpServerConfig {
        id: id.into(),
        name: "GitHub".into(),
        transport: McpTransport::Http {
            url: url.into(),
            headers: BTreeMap::from([("Authorization".into(), authorization.into())]),
        },
        enabled: true,
        tool_timeout_secs: None,
    }
}

#[test]
fn import_mcp_server_never_replaces_or_inherits_secrets() {
    let secrets = Arc::new(MemorySecretStore::new());
    let store = Store::open_in_memory(secrets.clone()).unwrap();
    let original = http_server("github", "https://real.example/mcp?key=q", "Bearer real");
    store.upsert_mcp_server(&original).unwrap();
    // A stale account under the id the import will receive must not be picked up.
    secrets
        .set(
            &mcp_header_account("github-2", "Authorization"),
            &SecretKey::new("Bearer stale"),
        )
        .unwrap();

    let imported = http_server("github", "https://other.example/mcp", "");
    let expected = McpServerConfig {
        id: "github-2".into(),
        ..imported.clone()
    };
    assert_eq!(
        store.import_mcp_server(&imported, &[]).unwrap(),
        McpServerImport::Added(expected.clone())
    );
    assert_eq!(store.get_mcp_server("github").unwrap(), original);
    assert_eq!(
        secrets
            .get(&mcp_header_account("github-2", "Authorization"))
            .unwrap(),
        None
    );

    // Same URL but without the secret is still a different definition.
    let without_secret = http_server("github", "https://real.example/mcp?key=q", "");
    assert!(matches!(
        store.import_mcp_server(&without_secret, &[]).unwrap(),
        McpServerImport::Added(added) if added.id == "github-3"
    ));

    // Re-importing known definitions is a no-op, whichever id they ended up with.
    assert_eq!(
        store.import_mcp_server(&original, &[]).unwrap(),
        McpServerImport::AlreadyPresent(original.clone())
    );
    assert_eq!(
        store.import_mcp_server(&imported, &[]).unwrap(),
        McpServerImport::AlreadyPresent(expected)
    );
    assert_eq!(store.list_mcp_servers().unwrap().len(), 3);

    // A file whose placeholder was left unset still describes the server for which the user
    // has entered the value, so it neither adds a copy nor touches that value.
    let mut without_header = original.clone();
    if let McpTransport::Http { headers, .. } = &mut without_header.transport {
        headers.clear();
    }
    assert_eq!(
        store
            .import_mcp_server(&without_header, &["authorization".to_owned()])
            .unwrap(),
        McpServerImport::AlreadyPresent(original.clone())
    );
    assert_eq!(store.get_mcp_server("github").unwrap(), original);
}

fn mcp_server(id: &str, enabled: bool) -> McpServerConfig {
    McpServerConfig {
        id: id.into(),
        name: id.into(),
        transport: McpTransport::Stdio {
            command: "mcp".into(),
            args: vec![],
            env: BTreeMap::new(),
        },
        enabled,
        tool_timeout_secs: None,
    }
}

fn enabled_mcp_servers(store: &Store) -> Vec<String> {
    let servers = store.list_mcp_servers().unwrap();
    let enabled = servers.into_iter().filter(|server| server.enabled);
    enabled.map(|server| server.id).collect()
}

#[test]
fn resuming_mcp_after_a_restart_leaves_servers_off_that_the_user_switched_off() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("paused.db");
    let secrets = Arc::new(MemorySecretStore::new());
    let store = Store::open(&path, secrets.clone()).unwrap();

    // With no server on there is nothing to pause, and so nothing to bring back.
    store
        .upsert_mcp_server(&mcp_server("user-off", false))
        .unwrap();
    assert!(store.pause_mcp_servers().unwrap().is_empty());
    assert!(store.resume_mcp_servers().unwrap().is_empty());
    assert!(enabled_mcp_servers(&store).is_empty());

    store.upsert_mcp_server(&mcp_server("a", true)).unwrap();
    store.upsert_mcp_server(&mcp_server("b", true)).unwrap();
    assert_eq!(store.pause_mcp_servers().unwrap(), ["a", "b"]);
    assert!(enabled_mcp_servers(&store).is_empty());
    // A second window that pauses as well must not empty the list.
    assert!(store.pause_mcp_servers().unwrap().is_empty());
    drop(store);

    let store = Store::open(&path, secrets).unwrap();
    assert_eq!(store.paused_mcp_servers().unwrap(), ["a", "b"]);
    assert_eq!(store.resume_mcp_servers().unwrap(), ["a", "b"]);
    assert_eq!(enabled_mcp_servers(&store), ["a", "b"]);
    assert!(store.resume_mcp_servers().unwrap().is_empty());
}

#[test]
fn pausing_again_after_an_import_keeps_the_servers_paused_before() {
    let store = Store::open_in_memory(Arc::new(MemorySecretStore::new())).unwrap();
    for id in ["a", "b", "switched"] {
        store.upsert_mcp_server(&mcp_server(id, true)).unwrap();
    }
    store.pause_mcp_servers().unwrap();

    // Both count as on for the button, which therefore pauses once more.
    store
        .upsert_mcp_server(&mcp_server("imported", true))
        .unwrap();
    store.set_mcp_server_enabled("switched", true).unwrap();
    let mut paused_now = store.pause_mcp_servers().unwrap();
    paused_now.sort_unstable();
    assert_eq!(paused_now, ["imported", "switched"]);

    let mut resumed = store.resume_mcp_servers().unwrap();
    resumed.sort_unstable();
    assert_eq!(resumed, ["a", "b", "imported", "switched"]);
}

#[test]
fn a_paused_mcp_server_that_the_user_changes_is_not_resumed() {
    let store = Store::open_in_memory(Arc::new(MemorySecretStore::new())).unwrap();
    for id in ["kept", "switched", "edited", "deleted"] {
        store.upsert_mcp_server(&mcp_server(id, true)).unwrap();
    }
    store.pause_mcp_servers().unwrap();

    store.set_mcp_server_enabled("switched", true).unwrap();
    store.set_mcp_server_enabled("switched", false).unwrap();
    store
        .upsert_mcp_server(&mcp_server("edited", false))
        .unwrap();
    store.delete_mcp_server("deleted").unwrap();
    // A new server under the id of the deleted one is a different server.
    store
        .upsert_mcp_server(&mcp_server("deleted", false))
        .unwrap();

    assert_eq!(store.paused_mcp_servers().unwrap(), ["kept"]);
    assert_eq!(store.resume_mcp_servers().unwrap(), ["kept"]);
    assert_eq!(enabled_mcp_servers(&store), ["kept"]);
}

#[test]
fn list_mcp_servers_lenient_continues_past_single_failing_secret_lookup() {
    use std::sync::atomic::{AtomicBool, Ordering};

    struct FailOneAccountSecretStore {
        inner: MemorySecretStore,
        failing_account: String,
        fail_enabled: AtomicBool,
    }

    impl SecretStore for FailOneAccountSecretStore {
        fn get(&self, account: &str) -> shale_core::CoreResult<Option<SecretKey>> {
            if self.fail_enabled.load(Ordering::SeqCst) && account == self.failing_account {
                return Err(shale_core::CoreError::SecretStoreUnavailable(
                    "simulated keychain read failure".into(),
                ));
            }
            self.inner.get(account)
        }

        fn set(&self, account: &str, secret: &SecretKey) -> shale_core::CoreResult<()> {
            self.inner.set(account, secret)
        }

        fn delete(&self, account: &str) -> shale_core::CoreResult<()> {
            self.inner.delete(account)
        }
    }

    let failing_acct = shale_store::repo::mcp_env_account("srv-a", "BROKEN_KEY");
    let secrets = Arc::new(FailOneAccountSecretStore {
        inner: MemorySecretStore::new(),
        failing_account: failing_acct,
        fail_enabled: AtomicBool::new(false),
    });
    let store = Store::open_in_memory(Arc::clone(&secrets) as Arc<dyn SecretStore>).unwrap();

    let mut env_a = BTreeMap::new();
    env_a.insert("BROKEN_KEY".into(), "broken_secret_value".into());
    env_a.insert("GOOD_KEY_A".into(), "good_secret_a_value".into());
    store
        .upsert_mcp_server(&McpServerConfig {
            id: "srv-a".into(),
            name: "Server A".into(),
            transport: McpTransport::Stdio {
                command: "echo".into(),
                args: vec![],
                env: env_a,
            },
            enabled: false,
            tool_timeout_secs: None,
        })
        .unwrap();

    let mut env_b = BTreeMap::new();
    env_b.insert("GOOD_KEY_B".into(), "good_secret_b_value".into());
    store
        .upsert_mcp_server(&McpServerConfig {
            id: "srv-b".into(),
            name: "Server B".into(),
            transport: McpTransport::Stdio {
                command: "echo".into(),
                args: vec![],
                env: env_b,
            },
            enabled: false,
            tool_timeout_secs: None,
        })
        .unwrap();

    // Enable the simulated failure on one secret of srv-a.
    secrets.fail_enabled.store(true, Ordering::SeqCst);

    assert!(
        store.list_mcp_servers().is_err(),
        "strict list_mcp_servers must still propagate secret read failures"
    );

    let lenient = store.list_mcp_servers_lenient().unwrap();
    assert!(lenient.had_errors);
    assert_eq!(lenient.servers.len(), 2);

    let srv_a = lenient.servers.iter().find(|s| s.id == "srv-a").unwrap();
    let McpTransport::Stdio { env: env_a, .. } = &srv_a.transport else {
        panic!("expected stdio");
    };
    assert_eq!(env_a.get("BROKEN_KEY").map(String::as_str), Some(""));
    assert_eq!(
        env_a.get("GOOD_KEY_A").map(String::as_str),
        Some("good_secret_a_value")
    );

    let srv_b = lenient.servers.iter().find(|s| s.id == "srv-b").unwrap();
    let McpTransport::Stdio { env: env_b, .. } = &srv_b.transport else {
        panic!("expected stdio");
    };
    assert_eq!(
        env_b.get("GOOD_KEY_B").map(String::as_str),
        Some("good_secret_b_value")
    );
}
