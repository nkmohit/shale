//! Multi-device scenarios. Every "device" is a separate store with its own
//! in-memory keychain, and all of them share one folder.

use std::collections::BTreeMap;
use std::sync::{Arc, LazyLock};

use shale_core::{
    AppPreferences, Attachment, AttachmentId, AttachmentKind, Conversation, Folder,
    McpServerConfig, McpTransport, Message, MessageId, MessageStatus, PromptTemplate, ProviderKind,
    SendMode, ToolCallRecord, builtin_presets,
};
use tempfile::TempDir;

use super::*;
use crate::MemorySecretStore;

pub(super) const PASSPHRASE: &str = "correct horse battery";

pub(super) struct Rig {
    pub(super) root: TempDir,
}

impl Rig {
    pub(super) fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir(root.path().join("shared")).unwrap();
        Self { root }
    }

    pub(super) fn shared(&self) -> PathBuf {
        self.root.path().join("shared")
    }

    pub(super) fn plain_device(&self, name: &str) -> Store {
        let path = self.root.path().join(name).join("shale.db");
        Store::open(path, Arc::new(MemorySecretStore::new())).unwrap()
    }

    pub(super) fn device(&self, name: &str) -> Store {
        let store = self.plain_device(name);
        self.enable(&store);
        store
    }

    pub(super) fn enable(&self, store: &Store) {
        enable(store, &self.shared());
    }

    pub(super) fn segment_files(&self, store: &Store) -> Vec<PathBuf> {
        let dir = self
            .shared()
            .join("shale-sync/devices")
            .join(profile(store).device_id);
        let mut files: Vec<PathBuf> = std::fs::read_dir(dir)
            .map(|entries| entries.map(|e| e.unwrap().path()).collect())
            .unwrap_or_default();
        files.sort();
        files
    }

    /// Decrypts everything on the target.
    pub(super) fn decrypted_log(&self, store: &Store) -> String {
        let target = FolderTarget::open(&self.shared()).unwrap();
        let bytes = target.read_manifest().unwrap().unwrap();
        let key = store.secrets().get(SYNC_KEY_ACCOUNT).unwrap().unwrap();
        let vault = VaultManifest::parse(&bytes, MANIFEST_NAME)
            .unwrap()
            .unlock(&key)
            .unwrap();
        let mut log = String::new();
        for (device, segments) in target.list_segments().unwrap() {
            for (seq, id) in segments {
                let bytes = target.read_segment(&device, seq, &id).unwrap().unwrap();
                let name = segment_name(&device, seq, &id);
                let plain = vault.unseal(&name, &bytes).unwrap();
                log.push_str(&String::from_utf8(plain).unwrap());
            }
        }
        log
    }
}

/// Turns sync on like [`Store::enable_sync`]. The key is derived only once for
/// all tests, because that takes long without compiler optimisations.
pub(super) fn enable(store: &Store, folder: &Path) {
    static VAULT: LazyLock<(Vec<u8>, SecretKey)> = LazyLock::new(|| {
        let (manifest, key) = VaultManifest::create(&SecretKey::new(PASSPHRASE)).unwrap();
        (serde_json::to_vec_pretty(&manifest).unwrap(), key)
    });
    let (manifest, key) = &*VAULT;
    let target = FolderTarget::open(folder).unwrap();
    let joining = match target.read_manifest().unwrap() {
        Some(existing) => {
            assert_eq!(existing, *manifest);
            true
        }
        None => {
            assert!(!target.is_in_use().unwrap());
            target.write_manifest(manifest).unwrap();
            false
        }
    };
    let manifest = VaultManifest::parse(manifest, MANIFEST_NAME).unwrap();
    store.use_vault(folder, manifest, key, joining).unwrap();
}

pub(super) fn profile(store: &Store) -> SyncProfile {
    store.with_read_conn(load_profile).unwrap().unwrap()
}

pub(super) fn sync(store: &Store) -> SyncReport {
    let report = store.run_sync(&|| false).unwrap();
    assert_eq!(report.issues, Vec::<String>::new());
    report
}

/// Syncs until a full round changes nothing, and asserts that this is quick.
pub(super) fn settle(stores: &[&Store]) {
    for _ in 0..6 {
        let mut quiet = true;
        for store in stores {
            let report = sync(store);
            quiet &= report.changes_sent == 0 && report.changes_received == 0;
            assert_eq!(report.waiting_devices, 0);
        }
        if quiet {
            return;
        }
    }
    panic!("devices keep sending changes to each other");
}

/// Everything that is meant to be equal on all devices.
pub(super) fn snapshot(store: &Store) -> BTreeMap<String, String> {
    store
        .with_read_conn(|conn| {
            let mut out = BTreeMap::new();
            for key in [
                ("folders", records::RecordKind::Folder),
                ("presets", records::RecordKind::Preset),
                ("prompt_templates", records::RecordKind::PromptTemplate),
                ("conversations", records::RecordKind::ConversationTitle),
                ("conversations", records::RecordKind::ConversationPinned),
                ("conversations", records::RecordKind::ConversationArchived),
                ("conversations", records::RecordKind::ConversationTags),
                ("conversations", records::RecordKind::ConversationFolder),
                ("conversations", records::RecordKind::ConversationPreset),
                ("messages", records::RecordKind::Message),
            ] {
                let mut stmt = conn.prepare(&format!("SELECT id FROM {}", key.0))?;
                let ids: Vec<String> = stmt
                    .query_map([], |r| r.get(0))?
                    .collect::<Result<_, _>>()?;
                for id in ids {
                    let local = records::read_local(conn, &records::RecordKey::new(key.1, &id))?;
                    out.insert(
                        format!("{}/{id}", key.1.as_str()),
                        local.map(|l| l.payload.to_string()).unwrap_or_default(),
                    );
                }
            }
            Ok(out)
        })
        .unwrap()
}

pub(super) fn assert_converged(stores: &[&Store]) {
    settle(stores);
    let first = snapshot(stores[0]);
    for store in &stores[1..] {
        assert_eq!(first, snapshot(store));
        assert_eq!(
            store.count_messages().unwrap(),
            stores[0].count_messages().unwrap()
        );
    }
}

/// Inserts a message and returns it as stored. The clock has nanoseconds on
/// Linux but not on macOS, and the database keeps microseconds, so a sub-micro
/// part is always added here to get the same behaviour on every platform.
pub(super) fn insert(store: &Store, mut message: Message) -> Message {
    message.created_at += chrono::Duration::nanoseconds(57);
    store.insert_message(&message).unwrap();
    store.get_message(message.id).unwrap()
}

pub(super) fn chat(store: &Store, title: &str) -> (Conversation, Message) {
    let conversation = Conversation::new(title);
    store.create_conversation(&conversation).unwrap();
    let prompt = Message::user(conversation.id, None, format!("{title} prompt"));
    let prompt = insert(store, prompt);
    store
        .set_active_leaf(conversation.id, Some(prompt.id))
        .unwrap();
    (conversation, prompt)
}

pub(super) fn reply(store: &Store, parent: &Message, text: &str) -> Message {
    let message = Message::assistant(
        parent.conversation_id,
        Some(parent.id),
        ProviderKind::OpenAi,
        "gpt-4.1",
        text,
        MessageStatus::Complete,
    );
    insert(store, message)
}

#[test]
fn spending_on_another_device_never_enters_the_ledger() {
    let ledger_rows = |store: &Store| -> i64 {
        store
            .with_conn(|c| Ok(c.query_row("SELECT COUNT(*) FROM usage_ledger", [], |r| r.get(0))?))
            .unwrap()
    };
    let usage = shale_core::TokenUsage {
        input_tokens: 100,
        output_tokens: 10,
        reasoning_tokens: 0,
        cached_tokens: 0,
        cache_creation_tokens: 0,
        provider_cost_usd: None,
    };
    let rig = Rig::new();
    let (a, b) = (rig.device("a"), rig.device("b"));
    let (chat, prompt) = chat(&a, "Costs");
    let mut inserted = Message::assistant(
        chat.id,
        Some(prompt.id),
        ProviderKind::OpenAi,
        "gpt-4.1",
        "with usage",
        MessageStatus::Complete,
    );
    inserted.usage = Some(usage);
    a.insert_message(&inserted).unwrap();
    let mut updated = reply(&a, &prompt, "usage comes later");
    settle(&[&a, &b]);
    updated.usage = Some(usage);
    a.update_message(&updated).unwrap();
    settle(&[&a, &b]);
    assert_eq!((ledger_rows(&a), ledger_rows(&b)), (2, 0));

    // Saving them here later does not count them either, and edits that come
    // back do not touch the entries of the device that paid.
    for message in [&mut inserted, &mut updated] {
        message.content.push_str(", edited");
        b.update_message(message).unwrap();
    }
    settle(&[&a, &b]);
    assert_eq!((ledger_rows(&a), ledger_rows(&b)), (2, 0));
}

#[test]
fn sync_is_off_until_enabled_and_writes_nothing() {
    let rig = Rig::new();
    let store = rig.plain_device("a");
    chat(&store, "Local only");
    assert_eq!(store.sync_setup().unwrap(), None);
    assert!(matches!(
        store.run_sync(&|| false),
        Err(StoreError::Sync(SyncError::NotConfigured))
    ));
    assert_eq!(std::fs::read_dir(rig.shared()).unwrap().count(), 0);
    let rows: i64 = store
        .with_read_conn(|c| {
            Ok(c.query_row(
                "SELECT (SELECT COUNT(*) FROM sync_records) + (SELECT COUNT(*) FROM sync_outbox)",
                [],
                |r| r.get(0),
            )?)
        })
        .unwrap();
    assert_eq!(rows, 0);
}

#[test]
fn everything_reaches_a_second_device_and_search_works_there() {
    let rig = Rig::new();
    let a = rig.device("a");
    let folder = Folder::new("Research", 3);
    a.create_folder(&folder).unwrap();
    let (conversation, prompt) = chat(&a, "Quantum");
    a.move_conversation_to_folder(conversation.id, Some(folder.id))
        .unwrap();
    a.set_conversation_pinned(conversation.id, true).unwrap();
    let mut answer = reply(&a, &prompt, "zebrafish answer");
    answer.latency = Some(shale_core::ResponseLatency::from_metrics(123, 1777, 333));
    a.update_message(&answer).unwrap();
    let mut preset = builtin_presets()[0].clone();
    preset.id = shale_core::PresetId::new();
    preset.name = "Mine".into();
    preset.default_params.temperature = Some(0.7);
    a.upsert_preset(&preset).unwrap();
    a.upsert_prompt_template(&PromptTemplate::new("/mine", "Mine", "Body"))
        .unwrap();
    a.set_setting_json(
        PREFERENCES_SETTING_KEY,
        &AppPreferences {
            send_mode: SendMode::ModEnterSends,
            monthly_budget_usd: 99.5,
            keep_in_tray: true,
            ..AppPreferences::default()
        },
    )
    .unwrap();
    sync(&a);

    let b = rig.device("b");
    let report = sync(&b);
    assert_eq!(report.conversations_changed, vec![conversation.id]);
    assert!(report.preferences_changed);
    assert_eq!(report.conflicts, Vec::<String>::new());
    let tree = b.load_tree(conversation.id).unwrap();
    assert_eq!(tree.len(), 2);
    assert_eq!(tree.conversation().title, "Quantum");
    assert!(tree.conversation().pinned);
    assert_eq!(tree.conversation().folder_id, Some(folder.id));
    assert_eq!(tree.conversation().active_leaf, Some(answer.id));
    assert_eq!(b.search_messages("zebrafish", 5).unwrap().0.len(), 1);
    assert_eq!(b.get_preset(preset.id).unwrap(), preset);
    assert_eq!(b.get_prompt_template("/mine").unwrap().body, "Body");
    let preferences: AppPreferences = b
        .get_setting_json(PREFERENCES_SETTING_KEY)
        .unwrap()
        .unwrap();
    assert_eq!(preferences.send_mode, SendMode::ModEnterSends);
    assert!((preferences.monthly_budget_usd - 99.5).abs() < f64::EPSILON);
    assert!(!preferences.keep_in_tray, "device-specific settings stay");
    assert_converged(&[&a, &b]);
}

#[test]
fn concurrent_branches_merge_without_conflict() {
    let rig = Rig::new();
    let (a, b) = (rig.device("a"), rig.device("b"));
    let (conversation, prompt) = chat(&a, "Branches");
    settle(&[&a, &b]);

    let from_a = reply(&a, &prompt, "answer from a");
    let from_b = reply(&b, &prompt, "answer from b");
    // Each user keeps looking at the branch they were on.
    a.set_active_leaf(conversation.id, Some(from_a.id)).unwrap();
    b.set_active_leaf(conversation.id, Some(from_b.id)).unwrap();
    for store in [&a, &b, &a] {
        assert_eq!(sync(store).conflicts, Vec::<String>::new());
    }
    assert_converged(&[&a, &b]);
    for (store, leaf) in [(&a, from_a.id), (&b, from_b.id)] {
        let tree = store.load_tree(conversation.id).unwrap();
        assert_eq!(tree.len(), 3);
        assert_eq!(tree.sibling_slice(from_a.id).1, 2);
        assert_eq!(tree.conversation().active_leaf, Some(leaf));
    }
}

#[test]
fn different_fields_merge_and_the_same_field_keeps_the_loser() {
    let rig = Rig::new();
    let (a, b) = (rig.device("a"), rig.device("b"));
    let (one, _) = chat(&a, "One");
    let (two, _) = chat(&a, "Two");
    settle(&[&a, &b]);

    a.rename_conversation(one.id, "Renamed on A").unwrap();
    b.set_conversation_pinned(one.id, true).unwrap();
    a.rename_conversation(two.id, "Title A").unwrap();
    b.rename_conversation(two.id, "Title B").unwrap();
    assert_converged(&[&a, &b]);

    let merged = b.get_conversation(one.id).unwrap();
    assert_eq!(merged.title, "Renamed on A");
    assert!(merged.pinned);
    // B captured its rename later, so it wins everywhere.
    assert_eq!(a.get_conversation(two.id).unwrap().title, "Title B");
    for store in [&a, &b] {
        let conflicts = store.list_sync_conflicts().unwrap();
        assert_eq!(conflicts.len(), 1);
        assert_eq!(conflicts[0].record_id, two.id.to_string());
        assert_eq!(conflicts[0].payload_json, "\"Title A\"");
    }

    // Deleting the chat also removes its recorded conflict values.
    a.delete_conversation(two.id).unwrap();
    assert_converged(&[&a, &b]);
    for store in [&a, &b] {
        assert_eq!(store.list_sync_conflicts().unwrap(), []);
    }
}

#[test]
fn concurrent_content_edits_keep_both_versions_on_both_devices() {
    let rig = Rig::new();
    let (a, b) = (rig.device("a"), rig.device("b"));
    let (conversation, prompt) = chat(&a, "Edits");
    a.upsert_prompt_template(&PromptTemplate::new("/both", "Both", "base"))
        .unwrap();
    let mut preset = builtin_presets()[0].clone();
    settle(&[&a, &b]);

    for (store, text) in [(&a, "from a"), (&b, "from b")] {
        store.update_message_content(prompt.id, text, None).unwrap();
        let mut template = store.get_prompt_template("/both").unwrap();
        template.body = text.into();
        store.upsert_prompt_template(&template).unwrap();
        preset.system_prompt = text.into();
        store.upsert_preset(&preset).unwrap();
    }
    assert_converged(&[&a, &b]);

    for store in [&a, &b] {
        let tree = store.load_tree(conversation.id).unwrap();
        let mut texts: Vec<String> = tree.all_messages().map(|m| m.content.clone()).collect();
        texts.sort();
        assert_eq!(texts, ["from a", "from b"]);
        let mut bodies: Vec<String> = store
            .list_prompt_templates()
            .unwrap()
            .into_iter()
            .map(|t| t.body)
            .filter(|body| body.starts_with("from"))
            .collect();
        bodies.sort();
        assert_eq!(bodies, ["from a", "from b"]);
        let copies = store
            .list_presets()
            .unwrap()
            .into_iter()
            .filter(|p| p.system_prompt.starts_with("from"))
            .count();
        assert_eq!(copies, 2);
    }
}

#[test]
fn deletions_propagate_but_never_remove_unseen_work() {
    let rig = Rig::new();
    let (a, b, c) = (rig.device("a"), rig.device("b"), rig.device("c"));
    let folder = Folder::new("Doomed", 0);
    a.create_folder(&folder).unwrap();
    let (gone, _) = chat(&a, "Gone");
    a.move_conversation_to_folder(gone.id, Some(folder.id))
        .unwrap();
    let (kept, prompt) = chat(&a, "Kept");
    a.move_conversation_to_folder(kept.id, Some(folder.id))
        .unwrap();
    settle(&[&a, &b, &c]);

    let unsent = shale_core::UnsentDraft {
        text: "unsent".into(),
        attachments: Vec::new(),
    };
    b.save_composer_draft(Some(gone.id), &unsent, true).unwrap();
    a.delete_conversation(gone.id).unwrap();
    a.delete_conversation(kept.id).unwrap();
    a.delete_folder(folder.id).unwrap();
    let unseen = reply(&b, &prompt, "written while offline");
    sync(&a);
    // C applies the deletion before B's reply exists anywhere.
    assert_eq!(sync(&c).conversations_deleted.len(), 2);
    let report = sync(&b);
    assert_eq!(report.conversations_deleted, vec![gone.id]);
    assert!(b.composer_draft(Some(gone.id)).unwrap().is_empty());
    assert_eq!(report.conflicts.len(), 1);
    assert_eq!(b.get_message(unseen.id).unwrap(), unseen);

    assert_converged(&[&a, &b, &c]);
    for store in [&a, &b, &c] {
        assert!(!store.conversation_exists(gone.id).unwrap());
        let tree = store.load_tree(kept.id).unwrap();
        assert_eq!(tree.conversation().title, "Kept");
        assert_eq!(tree.conversation().folder_id, None);
        assert_eq!(tree.len(), 2);
        assert!(store.list_folders().unwrap().is_empty());
    }
}

#[test]
fn a_reply_that_is_still_streaming_protects_its_conversation() {
    let rig = Rig::new();
    let (a, b) = (rig.device("a"), rig.device("b"));
    let (conversation, prompt) = chat(&a, "Live");
    settle(&[&a, &b]);
    a.delete_conversation(conversation.id).unwrap();
    sync(&a);

    let mut streaming = Message::assistant(
        conversation.id,
        Some(prompt.id),
        ProviderKind::OpenAi,
        "gpt-4.1",
        "partial",
        MessageStatus::Streaming,
    );
    b.insert_message(&streaming).unwrap();
    sync(&b);
    assert!(b.conversation_exists(conversation.id).unwrap());
    assert!(!rig.decrypted_log(&b).contains("partial"));

    streaming.status = MessageStatus::Complete;
    streaming.content = "finished".into();
    b.update_message(&streaming).unwrap();
    assert_converged(&[&a, &b]);
    assert_eq!(a.get_message(streaming.id).unwrap().content, "finished");
}

#[test]
fn edits_made_between_capture_and_apply_are_not_overwritten() {
    let rig = Rig::new();
    let (a, b) = (rig.device("a"), rig.device("b"));
    let (conversation, _) = chat(&a, "Race");
    settle(&[&a, &b]);
    a.rename_conversation(conversation.id, "Remote").unwrap();
    sync(&a);

    // `cancelled` is polled between steps, so it can play the user who renames
    // the chat after B has captured its changes and before it merges.
    let renamed = std::cell::Cell::new(false);
    let report = b
        .run_sync(&|| {
            if !renamed.replace(true) {
                b.rename_conversation(conversation.id, "Local").unwrap();
            }
            false
        })
        .unwrap();
    assert_eq!(report.conflicts.len(), 1);
    assert_converged(&[&a, &b]);
    assert_eq!(a.get_conversation(conversation.id).unwrap().title, "Local");
    assert_eq!(
        a.list_sync_conflicts().unwrap()[0].payload_json,
        "\"Remote\""
    );
}

#[test]
fn a_joining_device_does_not_override_or_resurrect() {
    let rig = Rig::new();
    let a = rig.device("a");
    let mut customised = builtin_presets()[0].clone();
    customised.system_prompt = "customised".into();
    a.upsert_preset(&customised).unwrap();
    let removed = builtin_presets()[1].id;
    sync(&a);
    a.delete_preset(removed).unwrap();
    sync(&a);

    let b = rig.plain_device("b");
    let (own, _) = chat(&b, "Already on B");
    rig.enable(&b);
    assert_converged(&[&a, &b]);
    for store in [&a, &b] {
        assert_eq!(store.get_preset(customised.id).unwrap(), customised);
        assert!(store.get_preset(removed).is_err());
        assert!(store.conversation_exists(own.id).unwrap());
        assert_eq!(
            store.list_presets().unwrap().len(),
            builtin_presets().len() - 1
        );
    }
}

#[test]
fn the_same_command_created_twice_is_renamed_identically() {
    let rig = Rig::new();
    let (a, b) = (rig.device("a"), rig.device("b"));
    for (store, id) in [(&a, "custom:1"), (&b, "custom:2")] {
        let mut template = PromptTemplate::new("/same", id, id);
        template.id = id.into();
        store.upsert_prompt_template(&template).unwrap();
    }
    assert_converged(&[&a, &b]);
    assert_eq!(a.get_prompt_template("/same").unwrap().id, "custom:1");
    assert_eq!(
        a.list_prompt_templates()
            .unwrap()
            .iter()
            .filter(|t| t.id.starts_with("custom:"))
            .count(),
        2
    );
}

#[test]
fn damaged_and_partial_files_change_nothing_and_recover() {
    let rig = Rig::new();
    let (a, b) = (rig.device("a"), rig.device("b"));
    settle(&[&a, &b]);
    let (first, _) = chat(&a, "First");
    sync(&a);
    let (second, _) = chat(&a, "Second");
    sync(&a);
    let (mine, _) = chat(&b, "Mine");

    let files = rig.segment_files(&a);
    let damaged = &files[files.len() - 2];
    let good = std::fs::read(damaged).unwrap();
    let last = std::fs::read(&files[files.len() - 1]).unwrap();
    let mut flipped = good.clone();
    *flipped.last_mut().unwrap() ^= 0xff;
    // Truncated, empty, corrupted, unrelated, and a valid file from elsewhere.
    for bad in [
        &good[..good.len() / 2],
        b"",
        &flipped,
        b"not a segment",
        &last,
    ] {
        std::fs::write(damaged, bad).unwrap();
        let report = b.run_sync(&|| false).unwrap();
        assert_eq!(report.issues.len(), 1, "{:?}", report.issues);
        assert!(!b.conversation_exists(first.id).unwrap());
        // Later files are not applied out of order.
        assert!(!b.conversation_exists(second.id).unwrap());
    }
    // B's own changes still went out.
    assert!(b.with_read_conn(pending_files).unwrap().is_empty());
    assert!(!rig.segment_files(&b).is_empty());

    // The file is missing altogether, as while a cloud folder downloads.
    std::fs::remove_file(damaged).unwrap();
    let report = b.run_sync(&|| false).unwrap();
    assert_eq!((report.issues.len(), report.waiting_devices), (0, 1));

    // Stray files of sync tools are ignored.
    std::fs::write(damaged.with_extension("shalesync.tmp"), b"junk").unwrap();
    std::fs::write(damaged, &good).unwrap();
    assert_converged(&[&a, &b]);
    for id in [first.id, second.id, mine.id] {
        assert!(b.conversation_exists(id).unwrap());
    }
}

#[test]
fn effects_wait_for_their_causes() {
    let rig = Rig::new();
    let (a, b, c) = (rig.device("a"), rig.device("b"), rig.device("c"));
    settle(&[&a, &b, &c]);
    let (conversation, prompt) = chat(&a, "Order");
    sync(&a);
    sync(&b);
    reply(&b, &prompt, "reply from b");
    sync(&b);

    // The cloud folder delivers B's reply to C before A's prompt.
    let cause = rig.segment_files(&a).pop().unwrap();
    let bytes = std::fs::read(&cause).unwrap();
    std::fs::remove_file(&cause).unwrap();
    let report = sync(&c);
    assert_eq!(report.waiting_devices, 1);
    assert!(!c.conversation_exists(conversation.id).unwrap());

    std::fs::write(&cause, bytes).unwrap();
    assert_converged(&[&a, &b, &c]);
    assert_eq!(c.load_tree(conversation.id).unwrap().len(), 2);
}

#[test]
fn no_secret_reaches_the_folder_or_the_database() {
    let rig = Rig::new();
    let a = rig.device("a");
    a.secrets()
        .set("openai", &SecretKey::new("sk-provider-secret"))
        .unwrap();
    a.upsert_mcp_server(&McpServerConfig {
        id: "srv".into(),
        name: "Server".into(),
        enabled: true,
        tool_timeout_secs: None,
        transport: McpTransport::Stdio {
            command: "mcp-command".into(),
            args: vec![],
            env: BTreeMap::from([("TOKEN".to_owned(), "mcp-env-secret".to_owned())]),
        },
    })
    .unwrap();
    a.set_setting_json(
        PREFERENCES_SETTING_KEY,
        &AppPreferences {
            always_allow_tools: vec!["srv::dangerous_tool".into()],
            send_mode: SendMode::ModEnterSends,
            ..AppPreferences::default()
        },
    )
    .unwrap();
    let (conversation, _) = chat(&a, "Visible title");
    let mut with_file = Message::user(conversation.id, None, "see file");
    with_file.attachments.push(Attachment {
        id: AttachmentId::new(),
        name: "notes.txt".into(),
        mime_type: "text/plain".into(),
        kind: AttachmentKind::File,
        size_bytes: 2,
        path: Some("/private/location/notes.txt".into()),
        data_base64: Some("aGk=".into()),
        blob_sha256: None,
    });
    a.insert_message(&with_file).unwrap();
    sync(&a);

    let log = rig.decrypted_log(&a);
    assert!(log.contains("Visible title") && log.contains("aGk="));
    let sync_key = a.secrets().get(SYNC_KEY_ACCOUNT).unwrap().unwrap();
    for secret in [
        "sk-provider-secret",
        "mcp-env-secret",
        "mcp-command",
        "dangerous_tool",
        "/private/location",
        "api.openai.com",
        PASSPHRASE,
        sync_key.expose(),
    ] {
        assert!(!log.contains(secret), "{secret} was synced");
    }

    // On disk nothing is readable at all, and the key stays in the keychain.
    let contains =
        |bytes: &[u8], text: &str| bytes.windows(text.len()).any(|w| w == text.as_bytes());
    let mut files = rig.segment_files(&a);
    files.push(rig.shared().join("shale-sync/vault.json"));
    for file in files {
        let bytes = std::fs::read(file).unwrap();
        for text in ["Visible title", PASSPHRASE, sync_key.expose()] {
            assert!(!contains(&bytes, text));
        }
    }
    for file in std::fs::read_dir(rig.root.path().join("a")).unwrap() {
        let bytes = std::fs::read(file.unwrap().path()).unwrap();
        assert!(!contains(&bytes, sync_key.expose()));
        assert!(!contains(&bytes, PASSPHRASE));
    }

    // The other device never learns the path, and an edit that comes back does
    // not save it again.
    let b = rig.device("b");
    sync(&b);
    assert_eq!(
        b.get_message(with_file.id).unwrap().attachments[0].path,
        None
    );
    b.update_message_content(with_file.id, "edited", None)
        .unwrap();
    settle(&[&a, &b]);
    let local = a.get_message(with_file.id).unwrap();
    assert_eq!(local.content, "edited");
    with_file.attachments[0].path = None;
    assert_eq!(local.attachments, with_file.attachments);
}

#[test]
fn attachments_do_not_reveal_where_they_came_from() {
    let rig = Rig::new();
    let a = rig.device("a");
    let (conversation, _) = chat(&a, "Sources");
    // Rows as older versions wrote them.
    let old_rows = [
        (
            "files.example.com/s/link-secret/a.txt",
            "https://user:pw-secret@files.example.com:8443/s/link-secret/a.txt?key=query-secret",
        ),
        ("notes.txt", "/home/somebody/private-folder/notes.txt"),
        ("plan.txt", r"C:\Users\somebody\private-folder\plan.txt"),
        (
            "relative/part.md",
            "file:///home/somebody/private-folder/part.md",
        ),
    ];
    let mut message = Message::user(conversation.id, None, "see files");
    message.attachments = old_rows
        .iter()
        .map(|(name, path)| Attachment {
            id: AttachmentId::new(),
            name: (*name).into(),
            mime_type: "text/plain".into(),
            kind: AttachmentKind::File,
            size_bytes: 2,
            path: Some((*path).into()),
            data_base64: Some("aGk=".into()),
            blob_sha256: None,
        })
        .collect();
    a.insert_message(&message).unwrap();
    sync(&a);

    let log = rig.decrypted_log(&a);
    assert!(log.contains("notes.txt") && log.contains("aGk="));
    // The host alone says that the text is from the web.
    assert_eq!(log.matches("\"path\"").count(), 1);
    assert!(log.contains("\"path\":\"https://files.example.com:8443\""));
    for hidden in [
        "link-secret",
        "pw-secret",
        "query-secret",
        "somebody",
        "private-folder",
    ] {
        assert!(!log.contains(hidden), "{hidden} was sent");
    }

    let b = rig.device("b");
    sync(&b);
    let received = b.get_message(message.id).unwrap().attachments;
    let names: Vec<&str> = received.iter().map(|a| a.name.as_str()).collect();
    assert_eq!(
        names,
        [
            "files.example.com/\u{2026}",
            "notes.txt",
            "plan.txt",
            "relative/part.md"
        ]
    );
    let expected_paths = [
        Some("https://files.example.com:8443".to_owned()),
        None,
        None,
        None,
    ];
    let paths = |attachments: Vec<Attachment>| -> Vec<Option<String>> {
        attachments.into_iter().map(|a| a.path).collect()
    };
    assert_eq!(paths(received), expected_paths);

    // An edit that comes back does not save the old sources again.
    b.update_message_content(message.id, "edited", None)
        .unwrap();
    assert_converged(&[&a, &b]);
    for store in [&a, &b] {
        let stored = store.get_message(message.id).unwrap().attachments;
        assert_eq!(paths(stored), expected_paths);
    }
}

#[test]
fn tool_calls_do_not_reveal_the_search_server_or_any_source() {
    let rig = Rig::new();
    let a = rig.device("a");
    let (_, prompt) = chat(&a, "Search");
    let mut call = ToolCallRecord::pending("web", "web_search", serde_json::json!({"query": "q"}));
    call.destination = Some("search.private-host.example".into());
    let page = Attachment {
        id: AttachmentId::new(),
        name: "files.example.com/s/link-secret".into(),
        mime_type: "text/plain".into(),
        kind: AttachmentKind::File,
        size_bytes: 2,
        path: Some("https://files.example.com/s/link-secret".into()),
        data_base64: Some("aGk=".into()),
        blob_sha256: None,
    };
    let file = Attachment {
        id: AttachmentId::new(),
        name: "notes.txt".into(),
        path: Some("/home/somebody/notes.txt".into()),
        ..page.clone()
    };
    // The first has no attachment, so only its tool call needs a change. The
    // path of the last is already reduced to the host, which an export keeps.
    let mut reduced = page.clone();
    reduced.redact_source();
    let mut messages = Vec::new();
    for attachments in [vec![], vec![page, file], vec![reduced]] {
        let mut message = Message::assistant(
            prompt.conversation_id,
            Some(prompt.id),
            ProviderKind::OpenAi,
            "gpt-4.1",
            "found",
            MessageStatus::Complete,
        );
        message.tool_calls = vec![call.clone()];
        message.attachments = attachments;
        a.insert_message(&message).unwrap();
        messages.push(message);
    }
    sync(&a);

    let log = rig.decrypted_log(&a);
    assert_eq!(log.matches("\"web_search\"").count(), messages.len());
    let host_only = "\"path\":\"https://files.example.com\"";
    assert_eq!(log.matches(host_only).count(), 2);
    assert_eq!(log.matches("\"path\"").count(), 2);
    for hidden in ["\"destination\"", "private-host", "link-secret", "somebody"] {
        assert!(!log.contains(hidden), "{hidden} was sent");
    }

    // What is left out is no change either, so nothing goes back and forth.
    let b = rig.device("b");
    assert_converged(&[&a, &b]);
    for message in &messages {
        let kept = a.get_message(message.id).unwrap().tool_calls;
        assert_eq!(kept, message.tool_calls);
        let received = b.get_message(message.id).unwrap().tool_calls;
        assert_eq!(received[0].destination, None);
    }
}

#[test]
fn passphrase_and_folder_problems_are_reported_without_side_effects() {
    let rig = Rig::new();
    let a = rig.device("a");
    sync(&a);
    let b = rig.plain_device("b");
    assert!(matches!(
        b.enable_sync(&rig.shared(), &SecretKey::new("short")),
        Err(StoreError::Sync(SyncError::WeakPassphrase(_)))
    ));
    assert!(matches!(
        b.enable_sync(&rig.shared(), &SecretKey::new("wrong horse battery")),
        Err(StoreError::Sync(SyncError::WrongPassphrase))
    ));
    for path in ["relative/path".into(), rig.root.path().join("missing")] {
        assert!(matches!(
            b.enable_sync(&path, &SecretKey::new(PASSPHRASE)),
            Err(StoreError::Sync(SyncError::TargetUnavailable(_)))
        ));
    }
    assert_eq!(b.sync_setup().unwrap(), None);

    // An emptied folder is not mistaken for "everything was deleted".
    let (conversation, _) = chat(&a, "Safe");
    std::fs::rename(
        rig.shared().join("shale-sync"),
        rig.root.path().join("elsewhere"),
    )
    .unwrap();
    assert!(a.run_sync(&|| false).is_err());
    assert!(!rig.shared().join("shale-sync").exists());
    assert!(a.conversation_exists(conversation.id).unwrap());
    std::fs::rename(
        rig.root.path().join("elsewhere"),
        rig.shared().join("shale-sync"),
    )
    .unwrap();

    // A lost keychain entry is repaired by entering the passphrase again.
    a.secrets().delete(SYNC_KEY_ACCOUNT).unwrap();
    assert!(matches!(
        a.run_sync(&|| false),
        Err(StoreError::Sync(SyncError::MissingKey))
    ));
    let before = profile(&a).device_id;
    rig.enable(&a);
    sync(&a);
    assert_eq!(profile(&a).device_id, before);

    a.disable_sync().unwrap();
    assert_eq!(a.sync_setup().unwrap(), None);
    assert!(a.secrets().get(SYNC_KEY_ACCOUNT).unwrap().is_none());
    assert!(a.conversation_exists(conversation.id).unwrap());
}

/// A database restored from a backup, or copied to another machine, must not
/// reuse segment numbers that already hold something else.
#[test]
fn a_restored_backup_gets_a_new_identity_and_loses_nothing() {
    for offline_first in [false, true] {
        let rig = Rig::new();
        let (a, b) = (rig.device("a"), rig.device("b"));
        chat(&a, "Base");
        settle(&[&a, &b]);

        let backup = rig.root.path().join("restored/shale.db");
        std::fs::create_dir(backup.parent().unwrap()).unwrap();
        a.with_conn(|c| {
            c.execute("VACUUM INTO ?1", params![backup.to_str().unwrap()])?;
            Ok(())
        })
        .unwrap();
        let (after_backup, _) = chat(&a, "After backup");
        sync(&a);

        let restored = Store::open(&backup, Arc::clone(a.secrets())).unwrap();
        let old_id = profile(&a).device_id;
        let (on_restored, _) = chat(&restored, "On restored");
        if offline_first {
            // Changes were captured before the target could be checked.
            let manifest = std::fs::read(rig.shared().join("shale-sync/vault.json")).unwrap();
            let key = a.secrets().get(SYNC_KEY_ACCOUNT).unwrap().unwrap();
            let vault = VaultManifest::parse(&manifest, MANIFEST_NAME)
                .unwrap()
                .unlock(&key)
                .unwrap();
            capture_changes(&restored, &vault, &|| false).unwrap();
        }
        sync(&restored);
        assert_ne!(profile(&restored).device_id, old_id);
        assert_converged(&[&restored, &b]);
        for store in [&restored, &b] {
            assert!(store.conversation_exists(after_backup.id).unwrap());
            assert!(store.conversation_exists(on_restored.id).unwrap());
        }
    }
}

#[test]
fn an_interrupted_upload_is_resumed() {
    let rig = Rig::new();
    let a = rig.device("a");
    let (conversation, _) = chat(&a, "Resume");
    // Stop after the capture: the change is in the outbox, not on the target.
    let polls = std::cell::Cell::new(0);
    a.run_sync(&|| {
        polls.set(polls.get() + 1);
        polls.get() > 1
    })
    .unwrap();
    assert!(rig.segment_files(&a).is_empty());
    assert!(!a.with_read_conn(pending_files).unwrap().is_empty());
    // A half-written file of our own is replaced, not treated as foreign.
    let id = profile(&a).device_id;
    let file = a.with_read_conn(pending_files).unwrap().remove(0);
    let name = segment_name(&id, file.seq, &file.file_id);
    let partial = rig.shared().join("shale-sync").join(name);
    std::fs::create_dir_all(partial.parent().unwrap()).unwrap();
    std::fs::write(&partial, b"SHALESV1half").unwrap();
    sync(&a);
    assert_eq!(profile(&a).device_id, id);
    let b = rig.device("b");
    sync(&b);
    assert!(b.conversation_exists(conversation.id).unwrap());
}

#[test]
fn large_trees_span_segments_with_parents_first() {
    let rig = Rig::new();
    let a = rig.device("a");
    let (conversation, prompt) = chat(&a, "Large");
    // Children are inserted before their parents on purpose.
    let ids: Vec<MessageId> = (0..2_500).map(|_| MessageId::new()).collect();
    let messages: Vec<Message> = (0..ids.len())
        .rev()
        .map(|i| {
            let parent = if i == 0 { prompt.id } else { ids[i - 1] };
            let mut m = Message::user(conversation.id, Some(parent), format!("m{i}"));
            m.id = ids[i];
            m
        })
        .collect();
    a.insert_messages(&messages).unwrap();
    sync(&a);
    assert!(rig.segment_files(&a).len() >= 3);
    let b = rig.device("b");
    assert_converged(&[&a, &b]);
    assert_eq!(b.load_tree(conversation.id).unwrap().len(), 2_501);
}

#[test]
fn a_failed_upload_still_reports_what_was_merged() {
    let rig = Rig::new();
    let (a, b) = (rig.device("a"), rig.device("b"));
    settle(&[&a, &b]);
    let (remote, _) = chat(&a, "Remote");
    sync(&a);
    let (own, _) = chat(&b, "Own");

    let own_dir = rig.segment_files(&b)[0].parent().unwrap().to_owned();
    // A file in place of the directory makes every upload fail.
    let aside = rig.root.path().join("aside");
    std::fs::rename(&own_dir, &aside).unwrap();
    std::fs::write(&own_dir, b"").unwrap();
    let report = b.run_sync(&|| false).unwrap();
    std::fs::remove_file(&own_dir).unwrap();
    std::fs::rename(&aside, &own_dir).unwrap();
    assert_eq!(report.conversations_changed, vec![remote.id]);
    assert_eq!(report.issues.len(), 1);

    assert_converged(&[&a, &b]);
    assert!(a.conversation_exists(own.id).unwrap());
}

#[test]
fn nested_folders_sync_when_child_sorts_and_orders_before_parent() {
    let rig = Rig::new();
    let a = rig.device("a");

    // Force child.id < parent.id AND child.sort_order < parent.sort_order.
    let child_id = shale_core::FolderId::from_uuid(uuid::Uuid::from_u128(1));
    let parent_id = shale_core::FolderId::from_uuid(uuid::Uuid::from_u128(2));
    assert!(child_id.to_string() < parent_id.to_string());

    let parent = Folder {
        id: parent_id,
        name: "Parent".to_owned(),
        sort_order: 10,
        parent_id: None,
        instructions: None,
        default_preset_id: None,
    };
    let child = Folder {
        id: child_id,
        name: "Child".to_owned(),
        sort_order: 0,
        parent_id: Some(parent_id),
        instructions: None,
        default_preset_id: None,
    };
    a.create_folder(&parent).unwrap();
    a.create_folder(&child).unwrap();
    sync(&a);

    let b = rig.device("b");
    sync(&b);

    let b_folders = b.list_folders().unwrap();
    let b_child = b_folders.iter().find(|f| f.id == child_id).unwrap();
    assert_eq!(b_child.parent_id, Some(parent_id));

    // Syncing back from B to A must not flatten nesting on A either.
    sync(&b);
    sync(&a);
    let a_folders = a.list_folders().unwrap();
    let a_child = a_folders.iter().find(|f| f.id == child_id).unwrap();
    assert_eq!(a_child.parent_id, Some(parent_id));
}

#[test]
fn sync_out_of_order_folder_segment_and_absent_parent_do_not_flatten() {
    let rig = Rig::new();
    let a = rig.device("a");
    let parent_id = shale_core::FolderId::from_uuid(uuid::Uuid::from_u128(20));
    let child_id = shale_core::FolderId::from_uuid(uuid::Uuid::from_u128(10));
    let orphan_id = shale_core::FolderId::from_uuid(uuid::Uuid::from_u128(30));
    let missing_parent_id = shale_core::FolderId::from_uuid(uuid::Uuid::from_u128(99));

    // Hand-crafted segment placing child before parent AND an orphan whose parent is absent
    // (not deleted).
    use super::records::RecordKind;
    let seg = super::log::Segment {
        version: 1,
        device_id: "remote-device".to_owned(),
        seq: 1,
        file_id: "seg-out-of-order".to_owned(),
        causes: super::log::Causes {
            previous: None,
            seen: Vec::new(),
        },
        restored_from: None,
        ops: vec![
            super::state::ChangeOp {
                kind: RecordKind::Folder,
                id: child_id.to_string(),
                hlc: 1,
                deleted: false,
                payload: serde_json::json!({
                    "name": "Child",
                    "sort_order": 0,
                    "parent_id": parent_id.to_string(),
                }),
            },
            super::state::ChangeOp {
                kind: RecordKind::Folder,
                id: parent_id.to_string(),
                hlc: 2,
                deleted: false,
                payload: serde_json::json!({
                    "name": "Parent",
                    "sort_order": 1,
                    "parent_id": null,
                }),
            },
            super::state::ChangeOp {
                kind: RecordKind::Folder,
                id: orphan_id.to_string(),
                hlc: 3,
                deleted: false,
                payload: serde_json::json!({
                    "name": "Orphan",
                    "sort_order": 2,
                    "parent_id": missing_parent_id.to_string(),
                }),
            },
        ],
    };

    let mut changes = Changes::default();
    let outcome = a
        .with_tx(|tx| apply_segment(tx, &seg, &mut changes))
        .unwrap();
    assert_eq!(outcome, ApplyOutcome::Applied);

    let folders = a.list_folders().unwrap();
    assert_eq!(
        folders.iter().find(|f| f.id == child_id).unwrap().parent_id,
        Some(parent_id),
        "child delivered before parent in the same segment must still link to parent"
    );
    assert_eq!(
        folders
            .iter()
            .find(|f| f.id == orphan_id)
            .unwrap()
            .parent_id,
        None
    );
    // Next capture must NOT treat the absent non-deleted parent as an adjustment to rebroadcast.
    let unsent = a.with_read_conn(capture::changed_keys).unwrap();
    assert!(
        !unsent
            .iter()
            .any(|k| k.kind == RecordKind::Folder && k.id == orphan_id.to_string()),
        "absent non-deleted parent must not queue a flattening broadcast: {unsent:?}"
    );
}

#[test]
fn sync_deferred_folder_parent_relinks_across_segments_and_restart() {
    use super::records::{RecordKey, RecordKind};

    let rig = Rig::new();
    let db_path = rig.root.path().join("a").join("shale.db");
    let a = rig.device("a");
    let secrets = Arc::clone(a.secrets());
    let parent_id = shale_core::FolderId::from_uuid(uuid::Uuid::from_u128(100));
    let child_id = shale_core::FolderId::from_uuid(uuid::Uuid::from_u128(101));

    let seg1 = super::log::Segment {
        version: 1,
        device_id: "remote-device".to_owned(),
        seq: 1,
        file_id: "seg-child-only".to_owned(),
        causes: super::log::Causes::default(),
        restored_from: None,
        ops: vec![super::state::ChangeOp {
            kind: RecordKind::Folder,
            id: child_id.to_string(),
            hlc: 10,
            deleted: false,
            payload: serde_json::json!({
                "name": "Child",
                "sort_order": 0,
                "parent_id": parent_id.to_string(),
            }),
        }],
    };

    let mut changes = Changes::default();
    let outcome = a
        .with_tx(|tx| apply_segment(tx, &seg1, &mut changes))
        .unwrap();
    assert_eq!(outcome, ApplyOutcome::Applied);

    let folders = a.list_folders().unwrap();
    assert_eq!(
        folders.iter().find(|f| f.id == child_id).unwrap().parent_id,
        None
    );
    let unsent_after_seg1 = a.with_read_conn(capture::changed_keys).unwrap();
    assert!(
        !unsent_after_seg1
            .iter()
            .any(|k| k.kind == RecordKind::Folder && k.id == child_id.to_string()),
        "waiting for an absent parent must not rebroadcast parent_id = NULL: {unsent_after_seg1:?}"
    );
    assert!(
        a.get_setting(DEFERRED_FOLDER_PARENTS_SETTING_KEY)
            .unwrap()
            .is_some(),
        "unresolved folder parent link must be persisted durably"
    );

    // Simulate an app restart between segment 1 and segment 2.
    drop(a);
    let a = Store::open(&db_path, secrets).unwrap();

    let seg2 = super::log::Segment {
        version: 1,
        device_id: "remote-device".to_owned(),
        seq: 2,
        file_id: "seg-parent-arrives".to_owned(),
        causes: super::log::Causes {
            previous: Some(super::log::Tip {
                device: "remote-device".to_owned(),
                lineage: vec![(1, "seg-child-only".to_owned())],
                missing: Vec::new(),
            }),
            seen: Vec::new(),
        },
        restored_from: None,
        ops: vec![super::state::ChangeOp {
            kind: RecordKind::Folder,
            id: parent_id.to_string(),
            hlc: 20,
            deleted: false,
            payload: serde_json::json!({
                "name": "Parent",
                "sort_order": 1,
                "parent_id": null,
            }),
        }],
    };

    let outcome = a
        .with_tx(|tx| apply_segment(tx, &seg2, &mut changes))
        .unwrap();
    assert_eq!(outcome, ApplyOutcome::Applied);

    let folders = a.list_folders().unwrap();
    assert_eq!(
        folders.iter().find(|f| f.id == child_id).unwrap().parent_id,
        Some(parent_id),
        "child must re-link once parent arrives in a later segment after restart"
    );

    // Shadow hash must match the re-linked local row, with zero spurious outbound changes.
    let child_key = RecordKey::new(RecordKind::Folder, child_id.to_string());
    let (local_hash, shadow_hash) = a
        .with_read_conn(|conn| {
            let local = records::read_local(conn, &child_key)?.unwrap();
            let shadow = state::get_shadow(conn, &child_key)?.unwrap();
            Ok((local.hash, shadow.hash))
        })
        .unwrap();
    assert_eq!(shadow_hash, local_hash);

    let unsent_after_seg2 = a.with_read_conn(capture::changed_keys).unwrap();
    assert!(
        !unsent_after_seg2
            .iter()
            .any(|k| k.kind == RecordKind::Folder),
        "re-linking must not leave spurious folder changes queued: {unsent_after_seg2:?}"
    );
    assert_eq!(
        a.get_setting(DEFERRED_FOLDER_PARENTS_SETTING_KEY).unwrap(),
        None,
        "resolved deferred link must be pruned from persisted metadata"
    );
}

#[test]
fn sync_deferred_folder_parent_cleared_by_newer_child_or_covering_parent_deletion() {
    use super::records::RecordKind;

    let rig = Rig::new();
    let a = rig.device("a");
    let parent1_id = shale_core::FolderId::from_uuid(uuid::Uuid::from_u128(200));
    let child1_id = shale_core::FolderId::from_uuid(uuid::Uuid::from_u128(201));
    let parent2_id = shale_core::FolderId::from_uuid(uuid::Uuid::from_u128(202));
    let child2_id = shale_core::FolderId::from_uuid(uuid::Uuid::from_u128(203));

    // Segment 1: both children reference absent parents.
    let seg1 = super::log::Segment {
        version: 1,
        device_id: "remote-device".to_owned(),
        seq: 1,
        file_id: "seg-clear-1".to_owned(),
        causes: super::log::Causes::default(),
        restored_from: None,
        ops: vec![
            super::state::ChangeOp {
                kind: RecordKind::Folder,
                id: child1_id.to_string(),
                hlc: 10,
                deleted: false,
                payload: serde_json::json!({
                    "name": "Child One",
                    "sort_order": 0,
                    "parent_id": parent1_id.to_string(),
                }),
            },
            super::state::ChangeOp {
                kind: RecordKind::Folder,
                id: child2_id.to_string(),
                hlc: 11,
                deleted: false,
                payload: serde_json::json!({
                    "name": "Child Two",
                    "sort_order": 1,
                    "parent_id": parent2_id.to_string(),
                }),
            },
        ],
    };

    let mut changes = Changes::default();
    assert_eq!(
        a.with_tx(|tx| apply_segment(tx, &seg1, &mut changes))
            .unwrap(),
        ApplyOutcome::Applied
    );
    assert!(
        a.get_setting(DEFERRED_FOLDER_PARENTS_SETTING_KEY)
            .unwrap()
            .is_some()
    );

    // Segment 2:
    // - child1 gets a newer version explicitly moving it to top-level with identical other fields
    //   (matching the current local hash with parent_id = NULL).
    // - parent2 receives a covering deletion (causally after seg1).
    let seg2 = super::log::Segment {
        version: 1,
        device_id: "remote-device".to_owned(),
        seq: 2,
        file_id: "seg-clear-2".to_owned(),
        causes: super::log::Causes {
            previous: Some(super::log::Tip {
                device: "remote-device".to_owned(),
                lineage: vec![(1, "seg-clear-1".to_owned())],
                missing: Vec::new(),
            }),
            seen: Vec::new(),
        },
        restored_from: None,
        ops: vec![
            super::state::ChangeOp {
                kind: RecordKind::Folder,
                id: child1_id.to_string(),
                hlc: 20,
                deleted: false,
                payload: serde_json::json!({
                    "name": "Child One",
                    "sort_order": 0,
                    "parent_id": null,
                    "instructions": null,
                    "default_preset_id": null,
                }),
            },
            super::state::ChangeOp {
                kind: RecordKind::Folder,
                id: parent2_id.to_string(),
                hlc: 21,
                deleted: true,
                payload: serde_json::Value::Null,
            },
        ],
    };
    assert_eq!(
        a.with_tx(|tx| apply_segment(tx, &seg2, &mut changes))
            .unwrap(),
        ApplyOutcome::Applied
    );
    assert_eq!(
        a.get_setting(DEFERRED_FOLDER_PARENTS_SETTING_KEY).unwrap(),
        None,
        "both newer child version and covering parent deletion must clear pending links"
    );

    // child2's shadow hash should now carry the remote hash so the flattening propagates,
    // while child1's explicit NULL update matches local state cleanly.
    let unsent = a.with_read_conn(capture::changed_keys).unwrap();
    assert!(
        !unsent
            .iter()
            .any(|k| k.kind == RecordKind::Folder && k.id == child1_id.to_string()),
        "child1 explicitly moved to root must not be marked dirty: {unsent:?}"
    );
    assert!(
        unsent
            .iter()
            .any(|k| k.kind == RecordKind::Folder && k.id == child2_id.to_string()),
        "child2 whose parent deletion covered it must propagate flattening: {unsent:?}"
    );

    // Segment 3: parent1 finally arrives; child1 must stay at top-level.
    let seg3 = super::log::Segment {
        version: 1,
        device_id: "remote-device".to_owned(),
        seq: 3,
        file_id: "seg-clear-3".to_owned(),
        causes: super::log::Causes {
            previous: Some(super::log::Tip {
                device: "remote-device".to_owned(),
                lineage: vec![(2, "seg-clear-2".to_owned()), (1, "seg-clear-1".to_owned())],
                missing: Vec::new(),
            }),
            seen: Vec::new(),
        },
        restored_from: None,
        ops: vec![super::state::ChangeOp {
            kind: RecordKind::Folder,
            id: parent1_id.to_string(),
            hlc: 30,
            deleted: false,
            payload: serde_json::json!({
                "name": "Parent One",
                "sort_order": 2,
                "parent_id": null,
            }),
        }],
    };
    assert_eq!(
        a.with_tx(|tx| apply_segment(tx, &seg3, &mut changes))
            .unwrap(),
        ApplyOutcome::Applied
    );
    let folders = a.list_folders().unwrap();
    assert_eq!(
        folders
            .iter()
            .find(|f| f.id == child1_id)
            .unwrap()
            .parent_id,
        None,
        "superseded deferred link must not re-attach child1 when parent1 arrives later"
    );
    assert_eq!(
        folders
            .iter()
            .find(|f| f.id == child2_id)
            .unwrap()
            .parent_id,
        None
    );
}

#[test]
fn sync_deferred_folder_parent_multilevel_nesting_across_segments() {
    use super::records::RecordKind;

    let rig = Rig::new();
    let a = rig.device("a");
    let root_id = shale_core::FolderId::from_uuid(uuid::Uuid::from_u128(300));
    let child_id = shale_core::FolderId::from_uuid(uuid::Uuid::from_u128(301));
    let grandchild_id = shale_core::FolderId::from_uuid(uuid::Uuid::from_u128(302));

    let seg1 = super::log::Segment {
        version: 1,
        device_id: "remote-device".to_owned(),
        seq: 1,
        file_id: "seg-multi-1".to_owned(),
        causes: super::log::Causes::default(),
        restored_from: None,
        ops: vec![super::state::ChangeOp {
            kind: RecordKind::Folder,
            id: grandchild_id.to_string(),
            hlc: 10,
            deleted: false,
            payload: serde_json::json!({
                "name": "Grandchild",
                "sort_order": 0,
                "parent_id": child_id.to_string(),
            }),
        }],
    };
    let seg2 = super::log::Segment {
        version: 1,
        device_id: "remote-device".to_owned(),
        seq: 2,
        file_id: "seg-multi-2".to_owned(),
        causes: super::log::Causes {
            previous: Some(super::log::Tip {
                device: "remote-device".to_owned(),
                lineage: vec![(1, "seg-multi-1".to_owned())],
                missing: Vec::new(),
            }),
            seen: Vec::new(),
        },
        restored_from: None,
        ops: vec![super::state::ChangeOp {
            kind: RecordKind::Folder,
            id: child_id.to_string(),
            hlc: 20,
            deleted: false,
            payload: serde_json::json!({
                "name": "Child",
                "sort_order": 1,
                "parent_id": root_id.to_string(),
            }),
        }],
    };
    let seg3 = super::log::Segment {
        version: 1,
        device_id: "remote-device".to_owned(),
        seq: 3,
        file_id: "seg-multi-3".to_owned(),
        causes: super::log::Causes {
            previous: Some(super::log::Tip {
                device: "remote-device".to_owned(),
                lineage: vec![(2, "seg-multi-2".to_owned()), (1, "seg-multi-1".to_owned())],
                missing: Vec::new(),
            }),
            seen: Vec::new(),
        },
        restored_from: None,
        ops: vec![super::state::ChangeOp {
            kind: RecordKind::Folder,
            id: root_id.to_string(),
            hlc: 30,
            deleted: false,
            payload: serde_json::json!({
                "name": "Root",
                "sort_order": 2,
                "parent_id": null,
            }),
        }],
    };

    let mut changes = Changes::default();
    assert_eq!(
        a.with_tx(|tx| apply_segment(tx, &seg1, &mut changes))
            .unwrap(),
        ApplyOutcome::Applied
    );
    assert_eq!(
        a.with_tx(|tx| apply_segment(tx, &seg2, &mut changes))
            .unwrap(),
        ApplyOutcome::Applied
    );
    let folders_after_seg2 = a.list_folders().unwrap();
    assert_eq!(
        folders_after_seg2
            .iter()
            .find(|f| f.id == grandchild_id)
            .unwrap()
            .parent_id,
        Some(child_id)
    );
    assert_eq!(
        folders_after_seg2
            .iter()
            .find(|f| f.id == child_id)
            .unwrap()
            .parent_id,
        None
    );
    assert!(
        !a.with_read_conn(capture::changed_keys)
            .unwrap()
            .iter()
            .any(|k| k.kind == RecordKind::Folder)
    );

    assert_eq!(
        a.with_tx(|tx| apply_segment(tx, &seg3, &mut changes))
            .unwrap(),
        ApplyOutcome::Applied
    );
    let folders_after_seg3 = a.list_folders().unwrap();
    assert_eq!(
        folders_after_seg3
            .iter()
            .find(|f| f.id == root_id)
            .unwrap()
            .parent_id,
        None
    );
    assert_eq!(
        folders_after_seg3
            .iter()
            .find(|f| f.id == child_id)
            .unwrap()
            .parent_id,
        Some(root_id)
    );
    assert_eq!(
        folders_after_seg3
            .iter()
            .find(|f| f.id == grandchild_id)
            .unwrap()
            .parent_id,
        Some(child_id)
    );
    assert!(
        !a.with_read_conn(capture::changed_keys)
            .unwrap()
            .iter()
            .any(|k| k.kind == RecordKind::Folder)
    );
    assert_eq!(
        a.get_setting(DEFERRED_FOLDER_PARENTS_SETTING_KEY).unwrap(),
        None
    );
}

#[test]
fn sync_deferred_folder_parent_cycles_completion_local_edits_and_cleanup() {
    use super::records::{RecordKey, RecordKind};

    let rig = Rig::new();
    let a = rig.device("a");

    // 1. Cross-segment cycle is rejected cleanly and cleared from deferred metadata.
    let cyc_a = shale_core::FolderId::from_uuid(uuid::Uuid::from_u128(400));
    let cyc_b = shale_core::FolderId::from_uuid(uuid::Uuid::from_u128(401));
    let seg_cyc1 = super::log::Segment {
        version: 1,
        device_id: "remote-cyc".to_owned(),
        seq: 1,
        file_id: "seg-cyc-1".to_owned(),
        causes: super::log::Causes::default(),
        restored_from: None,
        ops: vec![super::state::ChangeOp {
            kind: RecordKind::Folder,
            id: cyc_a.to_string(),
            hlc: 10,
            deleted: false,
            payload: serde_json::json!({
                "name": "Cycle A",
                "sort_order": 0,
                "parent_id": cyc_b.to_string(),
            }),
        }],
    };
    let seg_cyc2 = super::log::Segment {
        version: 1,
        device_id: "remote-cyc".to_owned(),
        seq: 2,
        file_id: "seg-cyc-2".to_owned(),
        causes: super::log::Causes {
            previous: Some(super::log::Tip {
                device: "remote-cyc".to_owned(),
                lineage: vec![(1, "seg-cyc-1".to_owned())],
                missing: Vec::new(),
            }),
            seen: Vec::new(),
        },
        restored_from: None,
        ops: vec![super::state::ChangeOp {
            kind: RecordKind::Folder,
            id: cyc_b.to_string(),
            hlc: 20,
            deleted: false,
            payload: serde_json::json!({
                "name": "Cycle B",
                "sort_order": 1,
                "parent_id": cyc_a.to_string(),
            }),
        }],
    };
    let mut changes = Changes::default();
    assert_eq!(
        a.with_tx(|tx| apply_segment(tx, &seg_cyc1, &mut changes))
            .unwrap(),
        ApplyOutcome::Applied
    );
    assert_eq!(
        a.with_tx(|tx| apply_segment(tx, &seg_cyc2, &mut changes))
            .unwrap(),
        ApplyOutcome::Applied
    );
    let folders = a.list_folders().unwrap();
    assert_eq!(
        folders.iter().find(|f| f.id == cyc_b).unwrap().parent_id,
        Some(cyc_a)
    );
    assert_eq!(
        folders.iter().find(|f| f.id == cyc_a).unwrap().parent_id,
        None
    );
    assert_eq!(
        a.get_setting(DEFERRED_FOLDER_PARENTS_SETTING_KEY).unwrap(),
        None
    );
    let unsent = a.with_read_conn(capture::changed_keys).unwrap();
    assert!(
        unsent
            .iter()
            .any(|k| k.kind == RecordKind::Folder && k.id == cyc_a.to_string()),
        "cycle-rejected deferred link must propagate flattening: {unsent:?}"
    );

    // 2. Parent arriving via `complete_records` re-links a previously deferred child.
    let parent_id = shale_core::FolderId::from_uuid(uuid::Uuid::from_u128(410));
    let child_id = shale_core::FolderId::from_uuid(uuid::Uuid::from_u128(411));
    let seg_child = super::log::Segment {
        version: 1,
        device_id: "remote-complete".to_owned(),
        seq: 1,
        file_id: "seg-comp-child".to_owned(),
        causes: super::log::Causes::default(),
        restored_from: None,
        ops: vec![super::state::ChangeOp {
            kind: RecordKind::Folder,
            id: child_id.to_string(),
            hlc: 30,
            deleted: false,
            payload: serde_json::json!({
                "name": "Deferred Child",
                "sort_order": 2,
                "parent_id": parent_id.to_string(),
            }),
        }],
    };
    assert_eq!(
        a.with_tx(|tx| apply_segment(tx, &seg_child, &mut changes))
            .unwrap(),
        ApplyOutcome::Applied
    );
    assert!(
        a.get_setting(DEFERRED_FOLDER_PARENTS_SETTING_KEY)
            .unwrap()
            .is_some()
    );

    let parent_key = RecordKey::new(RecordKind::Folder, parent_id.to_string());
    let parent_version = state::Version {
        hlc: 31,
        file_id: "seg-comp-parent".to_owned(),
    };
    let parent_payload = serde_json::json!({
        "name": "Completed Parent",
        "sort_order": 3,
        "parent_id": null,
    });
    a.with_tx(|tx| {
        state::put_shadow(
            tx,
            &parent_key,
            None,
            &state::Shadow {
                hash: records::payload_hash(&parent_payload)?,
                version: parent_version.clone(),
                absent: true,
            },
        )?;
        let mut found = HashMap::new();
        found.insert(parent_key.clone(), (parent_version.clone(), parent_payload));
        complete_records(tx, found, &mut changes)
    })
    .unwrap();
    let folders = a.list_folders().unwrap();
    assert_eq!(
        folders.iter().find(|f| f.id == child_id).unwrap().parent_id,
        Some(parent_id),
        "parent restored via complete_records must re-link persisted deferred child"
    );
    assert_eq!(
        a.get_setting(DEFERRED_FOLDER_PARENTS_SETTING_KEY).unwrap(),
        None
    );

    // 3. Local child deletion and local child edit before parent arrives are never clobbered.
    let parent_local = shale_core::FolderId::from_uuid(uuid::Uuid::from_u128(420));
    let child_deleted = shale_core::FolderId::from_uuid(uuid::Uuid::from_u128(421));
    let child_edited = shale_core::FolderId::from_uuid(uuid::Uuid::from_u128(422));
    let seg_local_1 = super::log::Segment {
        version: 1,
        device_id: "remote-local".to_owned(),
        seq: 1,
        file_id: "seg-local-1".to_owned(),
        causes: super::log::Causes::default(),
        restored_from: None,
        ops: vec![
            super::state::ChangeOp {
                kind: RecordKind::Folder,
                id: child_deleted.to_string(),
                hlc: 40,
                deleted: false,
                payload: serde_json::json!({
                    "name": "Will Delete Locally",
                    "sort_order": 4,
                    "parent_id": parent_local.to_string(),
                }),
            },
            super::state::ChangeOp {
                kind: RecordKind::Folder,
                id: child_edited.to_string(),
                hlc: 41,
                deleted: false,
                payload: serde_json::json!({
                    "name": "Will Edit Locally",
                    "sort_order": 5,
                    "parent_id": parent_local.to_string(),
                }),
            },
        ],
    };
    assert_eq!(
        a.with_tx(|tx| apply_segment(tx, &seg_local_1, &mut changes))
            .unwrap(),
        ApplyOutcome::Applied
    );
    assert!(a.delete_folder(child_deleted).unwrap());
    a.move_folder(child_edited, Some(parent_id)).unwrap();

    let seg_local_2 = super::log::Segment {
        version: 1,
        device_id: "remote-local".to_owned(),
        seq: 2,
        file_id: "seg-local-2".to_owned(),
        causes: super::log::Causes {
            previous: Some(super::log::Tip {
                device: "remote-local".to_owned(),
                lineage: vec![(1, "seg-local-1".to_owned())],
                missing: Vec::new(),
            }),
            seen: Vec::new(),
        },
        restored_from: None,
        ops: vec![super::state::ChangeOp {
            kind: RecordKind::Folder,
            id: parent_local.to_string(),
            hlc: 42,
            deleted: false,
            payload: serde_json::json!({
                "name": "Late Parent",
                "sort_order": 6,
                "parent_id": null,
            }),
        }],
    };
    assert_eq!(
        a.with_tx(|tx| apply_segment(tx, &seg_local_2, &mut changes))
            .unwrap(),
        ApplyOutcome::Applied
    );
    let folders = a.list_folders().unwrap();
    assert!(folders.iter().all(|f| f.id != child_deleted));
    assert_eq!(
        folders
            .iter()
            .find(|f| f.id == child_edited)
            .unwrap()
            .parent_id,
        Some(parent_id),
        "locally re-parented folder must not be clobbered when deferred parent arrives"
    );
    assert_eq!(
        a.get_setting(DEFERRED_FOLDER_PARENTS_SETTING_KEY).unwrap(),
        None
    );

    // 4. Salvage and disable_sync both clear stale persisted deferred links cleanly.
    let stale_child = shale_core::FolderId::from_uuid(uuid::Uuid::from_u128(430));
    let stale_parent = shale_core::FolderId::from_uuid(uuid::Uuid::from_u128(431));
    let seg_stale = super::log::Segment {
        version: 1,
        device_id: "remote-stale".to_owned(),
        seq: 1,
        file_id: "seg-stale-1".to_owned(),
        causes: super::log::Causes::default(),
        restored_from: None,
        ops: vec![super::state::ChangeOp {
            kind: RecordKind::Folder,
            id: stale_child.to_string(),
            hlc: 50,
            deleted: false,
            payload: serde_json::json!({
                "name": "Stale Pending",
                "sort_order": 7,
                "parent_id": stale_parent.to_string(),
            }),
        }],
    };
    assert_eq!(
        a.with_tx(|tx| apply_segment(tx, &seg_stale, &mut changes))
            .unwrap(),
        ApplyOutcome::Applied
    );
    assert!(
        a.get_setting(DEFERRED_FOLDER_PARENTS_SETTING_KEY)
            .unwrap()
            .is_some()
    );

    let salvage_dir = rig.root.path().join("salvage-work");
    std::fs::create_dir(&salvage_dir).unwrap();
    let salvaged = crate::salvage_database(a.path().unwrap(), &salvage_dir).unwrap();
    let salvaged_store = Store::open(&salvaged.path, Arc::new(MemorySecretStore::new())).unwrap();
    assert_eq!(
        salvaged_store
            .get_setting(DEFERRED_FOLDER_PARENTS_SETTING_KEY)
            .unwrap(),
        None,
        "salvaged database must not inherit stale sync deferred folder parent metadata"
    );

    a.disable_sync().unwrap();
    assert_eq!(
        a.get_setting(DEFERRED_FOLDER_PARENTS_SETTING_KEY).unwrap(),
        None,
        "disable_sync must clear persisted deferred folder parent metadata"
    );
}
