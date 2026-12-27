#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::sync::Arc;

use serde_json::json;
#[cfg(any(unix, windows))]
use shale_core::Conversation;
#[cfg(unix)]
use shale_core::Message;
#[cfg(any(unix, windows))]
use shale_store::db::write_private_file;
use shale_store::import_chatgpt::{MAX_CONVERSATION_NODES, MAX_JSON_NESTING_DEPTH};
#[cfg(unix)]
use shale_store::import_chatgpt_export;
use shale_store::{MemorySecretStore, Store, StoreError, import_chatgpt_reader};
#[cfg(any(unix, windows))]
use tempfile::tempdir;

fn mem_store() -> Store {
    Store::open_in_memory(Arc::new(MemorySecretStore::new())).unwrap()
}

#[cfg(unix)]
fn minimal_valid_export_json(conv_id: &str, text: &str) -> Vec<u8> {
    serde_json::to_vec(&json!([{
        "conversation_id": conv_id,
        "title": "Valid Chat",
        "create_time": 1700000000.0,
        "mapping": {
            "node-1": {
                "id": "node-1",
                "parent": null,
                "children": [],
                "message": {
                    "id": "node-1",
                    "author": { "role": "user" },
                    "create_time": 1700000001.0,
                    "recipient": "all",
                    "content": { "content_type": "text", "parts": [text] },
                    "metadata": {}
                }
            }
        }
    }]))
    .unwrap()
}

#[cfg(unix)]
#[test]
fn store_open_enforces_unix_0700_dir_and_0600_db_and_sidecars() {
    use std::os::unix::fs::PermissionsExt;

    let tmp = tempdir().unwrap();
    let data_dir = tmp.path().join("app_data").join("shale");
    let db_path = data_dir.join("shale.db");
    let secrets = Arc::new(MemorySecretStore::new());

    {
        let store = Store::open(&db_path, secrets.clone()).unwrap();

        let dir_mode = std::fs::symlink_metadata(&data_dir)
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(dir_mode, 0o700, "parent data dir must be 0o700");

        let db_mode = std::fs::symlink_metadata(&db_path)
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(db_mode, 0o600, "SQLite db file must be 0o600");

        // Trigger a write so WAL/SHM sidecars are active and check their modes.
        let conv = Conversation::new("Permissions Test");
        let conv_id = conv.id;
        store.create_conversation(&conv).unwrap();
        let msg = Message::user(conv_id, None, "hello");
        store.insert_message(&msg).unwrap();

        for suffix in ["-wal", "-shm"] {
            let mut sidecar = db_path.as_os_str().to_os_string();
            sidecar.push(suffix);
            let sidecar_path = std::path::PathBuf::from(sidecar);
            if sidecar_path.exists() {
                let mode = std::fs::symlink_metadata(&sidecar_path)
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777;
                assert_eq!(mode, 0o600, "SQLite sidecar {suffix} must be 0o600");
            }
        }
    }

    // Widen file permissions to simulate an older installation, then reopen and verify tightening.
    std::fs::set_permissions(&db_path, std::fs::Permissions::from_mode(0o644)).unwrap();
    let mut wal_os = db_path.as_os_str().to_os_string();
    wal_os.push("-wal");
    let wal_path = std::path::PathBuf::from(wal_os);
    std::fs::write(&wal_path, b"").unwrap();
    std::fs::set_permissions(&wal_path, std::fs::Permissions::from_mode(0o644)).unwrap();

    let _reopened = Store::open(&db_path, secrets).unwrap();
    assert_eq!(
        std::fs::symlink_metadata(&db_path)
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o600
    );
    if wal_path.exists() {
        assert_eq!(
            std::fs::symlink_metadata(&wal_path)
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
    }
}

/// Permission bits of `path`, including setuid, setgid and sticky.
#[cfg(unix)]
fn unix_mode(path: &std::path::Path) -> u32 {
    use std::os::unix::fs::PermissionsExt;

    std::fs::symlink_metadata(path)
        .unwrap()
        .permissions()
        .mode()
        & 0o7777
}

#[cfg(unix)]
#[test]
fn store_open_keeps_mode_of_existing_custom_directory() {
    use std::os::unix::fs::PermissionsExt;

    let tmp = tempdir().unwrap();
    // An ordinary directory such as $HOME, and a setgid group-shared one.
    for (name, requested_mode) in [("project", 0o755), ("team", 0o2775)] {
        let custom_dir = tmp.path().join(name);
        std::fs::create_dir(&custom_dir).unwrap();
        std::fs::set_permissions(&custom_dir, std::fs::Permissions::from_mode(requested_mode))
            .unwrap();
        // Read the mode back: the OS may drop setgid when the test user is not
        // a member of the directory's group.
        let mode_before = unix_mode(&custom_dir);
        assert_eq!(mode_before & 0o777, requested_mode & 0o777);

        let db_path = custom_dir.join("work.db");
        // Open twice so both a new and an existing database are covered.
        for _ in 0..2 {
            let store = Store::open(&db_path, Arc::new(MemorySecretStore::new())).unwrap();
            store
                .create_conversation(&Conversation::new("Custom directory"))
                .unwrap();

            assert_eq!(unix_mode(&custom_dir), mode_before, "{name} mode changed");
            for file in ["work.db", "work.db-wal", "work.db-shm"] {
                assert_eq!(unix_mode(&custom_dir.join(file)), 0o600, "{name}/{file}");
            }
        }
    }
}

/// The default location comes from `HOME` / `XDG_DATA_HOME`. Changing those in
/// this process would race with other tests, so the test runs itself again in a
/// child process whose home is a temporary directory.
#[cfg(unix)]
#[test]
fn store_open_tightens_existing_default_data_directory() {
    use std::os::unix::fs::PermissionsExt;

    const CHILD_HOME_ENV: &str = "SHALE_TEST_DEFAULT_DATA_DIR_HOME";

    let Some(home) = std::env::var_os(CHILD_HOME_ENV) else {
        let tmp = tempdir().unwrap();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "store_open_tightens_existing_default_data_directory",
                "--nocapture",
            ])
            .env(CHILD_HOME_ENV, tmp.path())
            .env("HOME", tmp.path())
            .env("XDG_DATA_HOME", tmp.path().join("data"))
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "child failed:\n{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        // Proves that the child ran the checks below instead of matching no test.
        assert!(
            String::from_utf8_lossy(&output.stdout).contains("1 passed"),
            "child did not run the test"
        );
        return;
    };

    let db_path = shale_store::db::default_db_path().unwrap();
    // Never touch a real profile if the platform ignores the variables above.
    assert!(
        db_path.starts_with(&home),
        "default path is outside the temporary home"
    );
    let data_dir = db_path.parent().unwrap();
    std::fs::create_dir_all(data_dir).unwrap();
    std::fs::set_permissions(data_dir, std::fs::Permissions::from_mode(0o755)).unwrap();

    let _store = Store::open(&db_path, Arc::new(MemorySecretStore::new())).unwrap();
    assert_eq!(unix_mode(data_dir), 0o700);
    assert_eq!(unix_mode(&db_path), 0o600);
}

#[cfg(unix)]
#[test]
fn store_open_refuses_symlinks_for_db_sidecars_and_parent_dir() {
    use std::os::unix::fs::symlink;

    let tmp = tempdir().unwrap();
    let secrets = Arc::new(MemorySecretStore::new());

    // 1. Existing file targeted by symlink DB path.
    let victim = tmp.path().join("victim.txt");
    std::fs::write(&victim, b"do not overwrite").unwrap();
    let link_db = tmp.path().join("shale.db");
    symlink(&victim, &link_db).unwrap();

    let err = Store::open(&link_db, secrets.clone()).unwrap_err();
    assert!(matches!(err, StoreError::Io(_)));
    assert_eq!(std::fs::read(&victim).unwrap(), b"do not overwrite");

    // 2. Dangling symlink DB path must not create target file.
    let dangling_target = tmp.path().join("never_created.db");
    let dangling_db = tmp.path().join("dangling.db");
    symlink(&dangling_target, &dangling_db).unwrap();

    let err = Store::open(&dangling_db, secrets.clone()).unwrap_err();
    assert!(matches!(err, StoreError::Io(_)));
    assert!(!dangling_target.exists());

    // 3. Symlinked WAL sidecar must be rejected before touching target.
    let real_db = tmp.path().join("real.db");
    let wal_link = tmp.path().join("real.db-wal");
    symlink(&victim, &wal_link).unwrap();

    let err = Store::open(&real_db, secrets.clone()).unwrap_err();
    assert!(matches!(err, StoreError::Io(_)));
    assert_eq!(std::fs::read(&victim).unwrap(), b"do not overwrite");

    // 4. Symlinked parent directory must be rejected.
    let real_dir = tmp.path().join("real_dir");
    std::fs::create_dir(&real_dir).unwrap();
    let link_dir = tmp.path().join("link_dir");
    symlink(&real_dir, &link_dir).unwrap();

    let err = Store::open(link_dir.join("shale.db"), secrets).unwrap_err();
    assert!(matches!(err, StoreError::Io(_)));
    assert!(!real_dir.join("shale.db").exists());
}

#[cfg(unix)]
#[test]
fn write_private_file_enforces_0600_and_refuses_symlinks() {
    use std::os::unix::fs::{PermissionsExt, symlink};

    let tmp = tempdir().unwrap();
    let export_path = tmp.path().join("exports").join("chat.md");

    write_private_file(&export_path, b"# Export\n").unwrap();
    assert_eq!(std::fs::read(&export_path).unwrap(), b"# Export\n");
    assert_eq!(
        std::fs::symlink_metadata(&export_path)
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o600
    );

    // Overwriting an existing permissive regular file tightens mode to 0o600.
    std::fs::set_permissions(&export_path, std::fs::Permissions::from_mode(0o644)).unwrap();
    write_private_file(&export_path, b"# Updated\n").unwrap();
    assert_eq!(
        std::fs::symlink_metadata(&export_path)
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o600
    );

    // Existing symlink target must not be overwritten.
    let victim = tmp.path().join("victim.md");
    std::fs::write(&victim, b"original").unwrap();
    let link_export = tmp.path().join("link_export.md");
    symlink(&victim, &link_export).unwrap();
    let err = write_private_file(&link_export, b"pwned").unwrap_err();
    assert!(matches!(err, StoreError::Io(_)));
    assert_eq!(std::fs::read(&victim).unwrap(), b"original");

    // Dangling symlink must not create target file.
    let nonexistent = tmp.path().join("should_not_exist.md");
    let dangling = tmp.path().join("dangling_export.md");
    symlink(&nonexistent, &dangling).unwrap();
    let err = write_private_file(&dangling, b"pwned").unwrap_err();
    assert!(matches!(err, StoreError::Io(_)));
    assert!(!nonexistent.exists());
}

#[cfg(unix)]
#[test]
fn chatgpt_import_refuses_symlink_file_dir_and_shard() {
    use std::os::unix::fs::symlink;

    let tmp = tempdir().unwrap();
    let store = mem_store();

    let outside_secret = tmp.path().join("secret.json");
    std::fs::write(
        &outside_secret,
        minimal_valid_export_json("11111111-1111-4111-8111-111111111111", "secret payload"),
    )
    .unwrap();

    // 1. Direct symlink file path rejected.
    let direct_link = tmp.path().join("conversations.json");
    symlink(&outside_secret, &direct_link).unwrap();
    let err = import_chatgpt_export(&store, &direct_link).unwrap_err();
    assert!(matches!(err, StoreError::Import(msg) if msg.contains("symlink")));

    // 2. Direct symlink directory path rejected.
    let real_dir = tmp.path().join("real_export");
    std::fs::create_dir(&real_dir).unwrap();
    std::fs::write(
        real_dir.join("conversations.json"),
        minimal_valid_export_json("22222222-2222-4222-8222-222222222222", "real data"),
    )
    .unwrap();
    let dir_link = tmp.path().join("linked_export");
    symlink(&real_dir, &dir_link).unwrap();
    let err = import_chatgpt_export(&store, &dir_link).unwrap_err();
    assert!(matches!(err, StoreError::Import(msg) if msg.contains("symlink")));

    // 3. Directory containing a symlinked conversations-001.json shard alongside a regular shard.
    let mixed_dir = tmp.path().join("mixed_export");
    std::fs::create_dir(&mixed_dir).unwrap();
    std::fs::write(
        mixed_dir.join("conversations-000.json"),
        minimal_valid_export_json("33333333-3333-4333-8333-333333333333", "legit shard"),
    )
    .unwrap();
    symlink(&outside_secret, mixed_dir.join("conversations-001.json")).unwrap();
    let err = import_chatgpt_export(&store, &mixed_dir).unwrap_err();
    assert!(matches!(err, StoreError::Import(msg) if msg.contains("symlink")));
    assert!(store.list_conversations().unwrap().is_empty());

    // 4. Unrelated symlink in directory does not block importing a valid regular shard.
    let ok_dir = tmp.path().join("ok_export");
    std::fs::create_dir(&ok_dir).unwrap();
    std::fs::write(
        ok_dir.join("conversations-000.json"),
        minimal_valid_export_json("44444444-4444-4444-8444-444444444444", "clean shard"),
    )
    .unwrap();
    symlink(&outside_secret, ok_dir.join("unrelated.txt")).unwrap();
    let report = import_chatgpt_export(&store, &ok_dir).unwrap();
    assert_eq!(report.imported_conversations, 1);
    assert_eq!(report.imported_messages, 1);
}

#[test]
fn chatgpt_import_rejects_deeply_nested_json_without_stack_overflow() {
    let store = mem_store();

    // 1. Extreme top-level nesting (10,000 levels) returns clean Import error, no crash.
    let extreme = format!("{}{}", "[".repeat(10_000), "]".repeat(10_000));
    let err = import_chatgpt_reader(&store, extreme.as_bytes()).unwrap_err();
    assert!(matches!(err, StoreError::Import(_)));

    // 2. Deeply nested JSON inside an assistant `thoughts` content object (past MAX_JSON_NESTING_DEPTH
    //    but below serde_json's default 128-level limit) is rejected cleanly without stack overflow.
    let extra_depth = MAX_JSON_NESTING_DEPTH + 12;
    let nested_payload = format!(
        "{}\"leaf\"{}",
        "[".repeat(extra_depth),
        "]".repeat(extra_depth)
    );
    let deep_conv = format!(
        r#"[{{
            "conversation_id": "55555555-5555-4555-8555-555555555555",
            "title": "Deep Thoughts",
            "mapping": {{
                "t1": {{
                    "parent": null,
                    "children": [],
                    "message": {{
                        "author": {{ "role": "assistant" }},
                        "content": {{
                            "content_type": "thoughts",
                            "thoughts": {nested_payload}
                        }}
                    }}
                }}
            }}
        }}]"#
    );
    let err = import_chatgpt_reader(&store, deep_conv.as_bytes()).unwrap_err();
    assert!(matches!(err, StoreError::Import(msg) if msg.contains("nesting depth")));
}

#[test]
fn chatgpt_import_enforces_max_conversation_nodes_and_continues() {
    let store = mem_store();

    let mut oversized_mapping = serde_json::Map::with_capacity(MAX_CONVERSATION_NODES + 5);
    for i in 0..(MAX_CONVERSATION_NODES + 5) {
        oversized_mapping.insert(
            format!("n{i}"),
            json!({
                "parent": null,
                "children": [],
                "message": null
            }),
        );
    }

    let payload = serde_json::to_vec(&json!([
        {
            "conversation_id": "66666666-6666-4666-8666-666666666666",
            "title": "Oversized Mapping",
            "mapping": oversized_mapping
        },
        {
            "conversation_id": "77777777-7777-4777-8777-777777777777",
            "title": "Small Valid Conversation",
            "create_time": 1700000000.0,
            "mapping": {
                "u1": {
                    "parent": null,
                    "children": [],
                    "message": {
                        "author": { "role": "user" },
                        "create_time": 1700000001.0,
                        "recipient": "all",
                        "content": { "content_type": "text", "parts": ["still imported"] },
                        "metadata": {}
                    }
                }
            }
        }
    ]))
    .unwrap();

    let report = import_chatgpt_reader(&store, payload.as_slice()).unwrap();
    assert_eq!(report.skipped_invalid, 1);
    assert_eq!(report.imported_conversations, 1);
    assert_eq!(report.imported_messages, 1);
}

#[cfg(windows)]
fn grant_broad_parent_dacl(dir: &std::path::Path) {
    let output = std::process::Command::new("icacls")
        .arg(dir)
        .arg("/grant")
        .arg("*S-1-5-32-545:(OI)(CI)F")
        .arg("/grant")
        .arg("*S-1-1-0:(OI)(CI)R")
        .output()
        .expect("invoke icacls on directory");
    assert!(
        output.status.success(),
        "icacls grant on {} failed:\nstdout: {}\nstderr: {}",
        dir.display(),
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[cfg(windows)]
fn grant_users_file_dacl(file: &std::path::Path) {
    let output = std::process::Command::new("icacls")
        .arg(file)
        .arg("/grant")
        .arg("*S-1-5-32-545:M")
        .output()
        .expect("invoke icacls on file");
    assert!(
        output.status.success(),
        "icacls grant on {} failed:\nstdout: {}\nstderr: {}",
        file.display(),
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[cfg(windows)]
fn assert_protected_owner_only_dacl(path: &std::path::Path, expect_dir_inheritance: bool) {
    let snapshot = shale_store::windows_acl::inspect_path_dacl(path)
        .unwrap_or_else(|err| panic!("inspect_path_dacl failed for {}: {err}", path.display()));
    assert!(
        snapshot.is_protected,
        "expected SE_DACL_PROTECTED on {}, got {snapshot:?}",
        path.display()
    );
    assert!(
        !snapshot.has_inherited_aces,
        "expected no inherited ACEs on {}, got {snapshot:?}",
        path.display()
    );
    assert!(
        snapshot.has_current_user_full_control,
        "expected current user FILE_ALL_ACCESS on {}, got {snapshot:?}",
        path.display()
    );
    assert!(
        snapshot.has_system_full_control,
        "expected SYSTEM FILE_ALL_ACCESS on {}, got {snapshot:?}",
        path.display()
    );
    assert!(
        !snapshot.has_builtin_users_ace,
        "BUILTIN\\Users ACE must be absent on {}, got {snapshot:?}",
        path.display()
    );
    assert!(
        !snapshot.has_everyone_ace,
        "Everyone ACE must be absent on {}, got {snapshot:?}",
        path.display()
    );
    assert!(
        !snapshot.has_authenticated_users_ace,
        "Authenticated Users ACE must be absent on {}, got {snapshot:?}",
        path.display()
    );
    assert!(
        !snapshot.has_unexpected_trustees,
        "unexpected non-owner trustee ACE found on {}, got {snapshot:?}",
        path.display()
    );
    assert!(
        (1..=2).contains(&snapshot.ace_count),
        "expected 1 or 2 owner-only ACEs on {}, got {snapshot:?}",
        path.display()
    );
    if expect_dir_inheritance {
        assert!(
            snapshot.all_aces_inheritable,
            "expected directory ACEs on {} to carry (OI)(CI), got {snapshot:?}",
            path.display()
        );
    }
}

#[cfg(windows)]
#[test]
fn windows_store_open_applies_owner_only_dacl_to_db_sidecars_and_new_dirs() {
    let tmp = tempdir().unwrap();
    let shared_dir = tmp.path().join("shared_drive");
    std::fs::create_dir(&shared_dir).unwrap();
    grant_broad_parent_dacl(&shared_dir);

    // Control check: an ordinary std::fs::write inherits the broad parent DACL.
    let control = shared_dir.join("control.txt");
    std::fs::write(&control, b"unprotected").unwrap();
    let control_dacl = shale_store::windows_acl::inspect_path_dacl(&control).unwrap();
    assert!(
        control_dacl.has_builtin_users_ace || control_dacl.has_everyone_ace,
        "control file should inherit broad parent ACEs: {control_dacl:?}"
    );

    // 1. Opening a DB inside an existing custom folder protects DB + WAL + SHM
    //    without altering the existing custom folder's DACL.
    let db_path = shared_dir.join("work.db");
    for _ in 0..2 {
        let store = Store::open(&db_path, Arc::new(MemorySecretStore::new())).unwrap();
        store
            .create_conversation(&Conversation::new("Windows DACL test"))
            .unwrap();

        let dir_dacl = shale_store::windows_acl::inspect_path_dacl(&shared_dir).unwrap();
        assert!(
            dir_dacl.has_builtin_users_ace,
            "existing custom --db folder DACL must remain unchanged: {dir_dacl:?}"
        );
        for name in ["work.db", "work.db-wal", "work.db-shm"] {
            assert_protected_owner_only_dacl(&shared_dir.join(name), false);
        }
    }

    // 2. Opening a DB inside a missing subdirectory creates the subdirectory with
    //    a protected inheritable owner-only DACL as well.
    let created_dir = shared_dir.join("created_parent").join("nested");
    let nested_db = created_dir.join("shale.db");
    let store = Store::open(&nested_db, Arc::new(MemorySecretStore::new())).unwrap();
    store
        .create_conversation(&Conversation::new("Nested DB"))
        .unwrap();
    assert_protected_owner_only_dacl(&shared_dir.join("created_parent"), true);
    assert_protected_owner_only_dacl(&created_dir, true);
    for name in ["shale.db", "shale.db-wal", "shale.db-shm"] {
        assert_protected_owner_only_dacl(&created_dir.join(name), false);
    }
}

#[cfg(windows)]
#[test]
fn windows_private_writes_exports_and_backups_strip_broad_parent_aces() {
    use shale_core::SavePermission;
    use shale_store::{
        ExistingFile, backup_database_file, permission_for_existing_file,
        restore_database_from_backup, write_permitted_file, write_private_file_unique,
        write_untrusted_file_unique,
    };

    let tmp = tempdir().unwrap();
    let shared_dir = tmp.path().join("broad_parent");
    std::fs::create_dir(&shared_dir).unwrap();
    grant_broad_parent_dacl(&shared_dir);

    // 1. write_private_file creates missing dirs and files with owner-only DACLs,
    //    and re-tightens an existing file whose DACL was broadened.
    let direct_dir = shared_dir.join("direct_exports");
    let direct_file = direct_dir.join("chat.md");
    write_private_file(&direct_file, b"# Private Export\n").unwrap();
    assert_protected_owner_only_dacl(&direct_dir, true);
    assert_protected_owner_only_dacl(&direct_file, false);

    grant_users_file_dacl(&direct_file);
    assert!(
        shale_store::windows_acl::inspect_path_dacl(&direct_file)
            .unwrap()
            .has_builtin_users_ace
    );
    write_private_file(&direct_file, b"# Tightened\n").unwrap();
    assert_protected_owner_only_dacl(&direct_file, false);

    // 2. write_private_file_unique, write_untrusted_file_unique, and write_permitted_file
    //    (all via write_private_temp_sibling) strip broad parent ACEs.
    let unique_path = write_private_file_unique(shared_dir.join("export.md"), b"secret").unwrap();
    assert_protected_owner_only_dacl(&unique_path, false);

    let untrusted_path =
        write_untrusted_file_unique(shared_dir.join("artifact.txt"), b"model output").unwrap();
    assert_protected_owner_only_dacl(&untrusted_path, false);

    let permitted_target = shared_dir.join("chosen.json");
    write_permitted_file(&permitted_target, b"{}", &SavePermission::CreateOnly).unwrap();
    assert_protected_owner_only_dacl(&permitted_target, false);
    let replace_perm = permission_for_existing_file(&permitted_target);
    write_permitted_file(&permitted_target, b"{\"v\":2}", &replace_perm).unwrap();
    assert_protected_owner_only_dacl(&permitted_target, false);

    // 3. Backups and restores in a broad-ACL folder strip inherited Users/Everyone ACEs
    //    while leaving the existing parent directory's DACL unchanged.
    let source_dir = tmp.path().join("source");
    let source_db = source_dir.join("shale.db");
    {
        let store = Store::open(&source_db, Arc::new(MemorySecretStore::new())).unwrap();
        store
            .create_conversation(&Conversation::new("Backup confidentiality"))
            .unwrap();
    }

    let backup_path = shared_dir.join("backup.db");
    backup_database_file(&source_db, &backup_path, ExistingFile::Keep).unwrap();
    assert_protected_owner_only_dacl(&backup_path, false);
    assert!(
        shale_store::windows_acl::inspect_path_dacl(&shared_dir)
            .unwrap()
            .has_builtin_users_ace,
        "backup must preserve existing parent directory DACL"
    );

    // Overwriting a permissive backup file restores owner-only DACL.
    grant_users_file_dacl(&backup_path);
    backup_database_file(&source_db, &backup_path, ExistingFile::Replace).unwrap();
    assert_protected_owner_only_dacl(&backup_path, false);

    // Restoring into an existing broad directory and into a newly created directory.
    let restored_in_broad = shared_dir.join("restored.db");
    restore_database_from_backup(&backup_path, &restored_in_broad).unwrap();
    assert_protected_owner_only_dacl(&restored_in_broad, false);
    assert!(
        shale_store::windows_acl::inspect_path_dacl(&shared_dir)
            .unwrap()
            .has_builtin_users_ace
    );

    let new_restore_dir = shared_dir.join("new_restore_dir");
    let restored_in_new = new_restore_dir.join("shale.db");
    restore_database_from_backup(&backup_path, &restored_in_new).unwrap();
    assert_protected_owner_only_dacl(&new_restore_dir, true);
    assert_protected_owner_only_dacl(&restored_in_new, false);
}
