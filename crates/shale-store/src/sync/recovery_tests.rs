//! Restored backups, late or missing files, and edits made while offline.

use std::collections::BTreeMap;
use std::sync::Arc;

use shale_core::{
    AppPreferences, Conversation, Message, MessageId, MessageStatus, PromptTemplate, ProviderKind,
    SendMode, builtin_presets,
};

use super::capture::SCANS;
use super::tests::{
    PASSPHRASE, Rig, assert_converged, chat, enable, insert, profile, reply, settle, snapshot, sync,
};
use super::*;
use crate::{MemorySecretStore, migrations};

/// Copies the database as a backup tool would. Open it later with [`restore`].
pub(super) fn back_up(rig: &Rig, store: &Store, name: &str) -> PathBuf {
    let copy = rig.root.path().join(name).join("shale.db");
    std::fs::create_dir(copy.parent().unwrap()).unwrap();
    store
        .with_conn(|c| {
            c.execute("VACUUM INTO ?1", params![copy.to_str().unwrap()])?;
            Ok(())
        })
        .unwrap();
    copy
}

pub(super) fn restore(backup: &Path, original: &Store) -> Store {
    Store::open(backup, Arc::clone(original.secrets())).unwrap()
}

#[test]
fn a_restored_backup_keeps_receiving_after_its_newest_change_was_superseded() {
    for deleted_by_peer in [false, true] {
        let rig = Rig::new();
        let (a, b) = (rig.device("a"), rig.device("b"));
        settle(&[&a, &b]);
        let (first, prompt) = chat(&a, "First");
        sync(&a);
        sync(&b);
        // B takes over the newest record that A ever sent.
        if deleted_by_peer {
            b.delete_conversation(first.id).unwrap();
        } else {
            b.update_message_content(prompt.id, "edited on b", None)
                .unwrap();
        }
        sync(&b);
        sync(&a);
        let backup = back_up(&rig, &a, "restored");

        let (from_b, _) = chat(&b, "From B");
        sync(&b);
        sync(&a);
        let (from_a, _) = chat(&a, "From A");
        sync(&a);

        let restored = restore(&backup, &a);
        let (own, _) = chat(&restored, "On restored");
        assert_converged(&[&restored, &b]);
        for store in [&restored, &b] {
            for id in [from_a.id, from_b.id, own.id] {
                assert!(store.conversation_exists(id).unwrap());
            }
        }
    }
}

#[test]
fn a_restored_backup_does_not_reuse_numbers_of_files_that_arrive_later() {
    let rig = Rig::new();
    let (a, b) = (rig.device("a"), rig.device("b"));
    chat(&a, "Base");
    settle(&[&a, &b]);
    let backup = back_up(&rig, &a, "restored");
    let known = rig.segment_files(&a);
    let (original, _) = chat(&a, "Original");
    sync(&a);

    // The cloud client has not delivered the newest file to the new machine.
    let late: Vec<(PathBuf, Vec<u8>)> = rig
        .segment_files(&a)
        .into_iter()
        .filter(|file| !known.contains(file))
        .map(|file| (file.clone(), std::fs::read(file).unwrap()))
        .collect();
    assert!(!late.is_empty());
    for (file, _) in &late {
        std::fs::remove_file(file).unwrap();
    }
    let restored = restore(&backup, &a);
    let (own, prompt) = chat(&restored, "On restored");
    sync(&restored);
    for (file, bytes) in &late {
        std::fs::write(file, bytes).unwrap();
    }

    assert_converged(&[&restored, &b]);
    reply(&restored, &prompt, "one more reply");
    assert_converged(&[&restored, &b]);
    for store in [&restored, &b] {
        assert!(store.conversation_exists(original.id).unwrap());
        assert_eq!(store.load_tree(own.id).unwrap().len(), 2);
    }
}

#[test]
fn saving_one_preference_during_the_first_sync_does_not_reset_the_others() {
    let rig = Rig::new();
    let a = rig.device("a");
    a.set_setting_json(
        PREFERENCES_SETTING_KEY,
        &AppPreferences {
            send_mode: SendMode::ModEnterSends,
            monthly_budget_usd: 99.5,
            confirm_over_budget_send: true,
            ..AppPreferences::default()
        },
    )
    .unwrap();
    sync(&a);
    let b = rig.device("b");
    sync(&b);
    // B's window has not been told about the merge yet and still shows, and
    // saves, the values it started with.
    let shown = AppPreferences::default();
    let wanted = AppPreferences {
        sidebar_collapsed: !shown.sidebar_collapsed,
        ..shown.clone()
    };
    save_from_window(&b, &shown, &wanted);
    settle(&[&a, &b]);

    for store in [&a, &b] {
        let stored: AppPreferences = store
            .get_setting_json(PREFERENCES_SETTING_KEY)
            .unwrap()
            .unwrap();
        assert_eq!(stored.send_mode, SendMode::ModEnterSends);
        assert!((stored.monthly_budget_usd - 99.5).abs() < f64::EPSILON);
        assert!(stored.confirm_over_budget_send);
        assert_eq!(
            stored.sidebar_collapsed,
            (store.path() == b.path()) == wanted.sidebar_collapsed,
        );
    }
}

/// Saves `wanted` the way the engine does for a window that showed `shown`.
fn save_from_window(store: &Store, shown: &AppPreferences, wanted: &AppPreferences) {
    store
        .update_preferences(|stored| {
            stored.apply_changes(shown, wanted);
            Ok(())
        })
        .unwrap();
}

/// Restores a backup by writing it into the existing file, which then looks
/// unchanged. Only the sync folder can tell that something is different.
pub(super) fn restore_in_place(backup: &Path, original: Store) -> Store {
    let path = original.path().unwrap().to_owned();
    let secrets = Arc::clone(original.secrets());
    let identity = original.file_identity();
    drop(original);
    for suffix in ["-wal", "-shm"] {
        let sidecar = path.with_file_name(format!("shale.db{suffix}"));
        if sidecar.exists() {
            std::fs::remove_file(sidecar).unwrap();
        }
    }
    let bytes = std::fs::read(backup).unwrap();
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .truncate(true)
        .open(&path)
        .unwrap();
    std::io::Write::write_all(&mut file, &bytes).unwrap();
    drop(file);
    let store = Store::open(&path, secrets).unwrap();
    assert_eq!(store.file_identity(), identity);
    store
}

/// Takes the files after `known` out of the folder, as if they were late.
fn hold_back(rig: &Rig, store: &Store, known: &[PathBuf]) -> Vec<(PathBuf, Vec<u8>)> {
    let late: Vec<(PathBuf, Vec<u8>)> = rig
        .segment_files(store)
        .into_iter()
        .filter(|file| !known.contains(file))
        .map(|file| (file.clone(), std::fs::read(file).unwrap()))
        .collect();
    assert!(!late.is_empty());
    for (file, _) in &late {
        std::fs::remove_file(file).unwrap();
    }
    late
}

fn deliver(files: &[(PathBuf, Vec<u8>)]) {
    for (file, bytes) in files {
        std::fs::write(file, bytes).unwrap();
    }
}

/// Pretends that everything that is missing now has been for a long time.
pub(super) fn an_hour_passes(store: &Store) {
    store
        .with_conn(|c| {
            let long_ago = Utc::now().timestamp_micros() - LONG_WAIT_MICROS - 1_000_000;
            c.execute("UPDATE sync_missing SET since = ?1", [long_ago])?;
            Ok(())
        })
        .unwrap();
}

#[test]
fn a_number_that_is_used_twice_loses_nothing_on_either_side() {
    // The computer writes one or two files, is rolled back unnoticed, and uses
    // the same numbers again before the first files are back in the folder.
    for (files, read_before, read_between) in [
        (1, true, false),
        (1, false, true),
        (1, false, false),
        (2, true, false),
        (2, false, true),
        (2, false, false),
    ] {
        let rig = Rig::new();
        let (a, b) = (rig.device("a"), rig.device("b"));
        let (_, base) = chat(&a, "Base");
        settle(&[&a, &b]);
        let backup = back_up(&rig, &a, "backup");
        let known = rig.segment_files(&a);
        let old_id = profile(&a).device_id;
        let mut prompts = Vec::new();
        for number in 0..files {
            prompts.push(chat(&a, &format!("Original {number}")).1);
            a.update_message_content(base.id, &format!("original edit {number}"), None)
                .unwrap();
            sync(&a);
        }
        if read_before {
            sync(&b);
        }
        let late = hold_back(&rig, &a, &known);

        let restored = restore_in_place(&backup, a);
        let own = chat(&restored, "On restored").1;
        restored
            .update_message_content(base.id, "restored edit", None)
            .unwrap();
        prompts.push(own);
        restored.run_sync(&|| false).unwrap();
        assert_eq!(profile(&restored).device_id, old_id);
        if read_between {
            sync(&b);
        }
        deliver(&late);
        assert_converged(&[&restored, &b]);
        assert_ne!(profile(&restored).device_id, old_id);

        for (number, prompt) in prompts.iter().enumerate() {
            let store = if number % 2 == 0 { &b } else { &restored };
            reply(store, prompt, "one more reply");
        }
        assert_converged(&[&restored, &b]);
        let joining = rig.device("joining");
        assert_converged(&[&restored, &b, &joining]);
        for store in [&restored, &b, &joining] {
            for prompt in &prompts {
                assert_eq!(store.load_tree(prompt.conversation_id).unwrap().len(), 2);
            }
            let conversation = store.get_conversation(base.conversation_id).unwrap();
            let texts = contents(store, &conversation);
            assert!(texts.contains(&"restored edit".to_owned()), "{texts:?}");
            assert!(
                texts.contains(&format!("original edit {}", files - 1)),
                "{texts:?}"
            );
        }
    }
}

#[test]
fn files_of_other_devices_reveal_that_a_log_went_on() {
    let rig = Rig::new();
    let (a, b) = (rig.device("a"), rig.device("b"));
    chat(&a, "Base");
    settle(&[&a, &b]);
    let backup = back_up(&rig, &a, "backup");
    let known = rig.segment_files(&a);
    let old_id = profile(&a).device_id;
    let (original, prompt) = chat(&a, "Original");
    sync(&a);
    sync(&b);
    reply(&b, &prompt, "answer from b");
    sync(&b);
    let late = hold_back(&rig, &a, &known);

    let restored = restore_in_place(&backup, a);
    let (own, _) = chat(&restored, "On restored");
    let report = sync(&restored);
    assert_eq!(report.waiting_devices, 1);
    assert_ne!(profile(&restored).device_id, old_id);

    deliver(&late);
    assert_converged(&[&restored, &b]);
    for store in [&restored, &b] {
        assert_eq!(store.load_tree(original.id).unwrap().len(), 2);
        assert!(store.conversation_exists(own.id).unwrap());
    }
}

#[test]
fn missing_own_files_stop_sending_until_they_are_back() {
    let rig = Rig::new();
    let (a, b) = (rig.device("a"), rig.device("b"));
    chat(&a, "Base");
    settle(&[&a, &b]);
    let before = profile(&a);
    let newest = rig.segment_files(&a).pop().unwrap();
    let bytes = std::fs::read(&newest).unwrap();
    let (later, _) = chat(&a, "Later");

    // Gone, and half arrived.
    for content in [None, Some(&bytes[..10]), Some(&bytes[..bytes.len() / 2])] {
        match content {
            None => std::fs::remove_file(&newest).unwrap(),
            Some(part) => std::fs::write(&newest, part).unwrap(),
        }
        let files = rig.segment_files(&a);
        let report = a.run_sync(&|| false).unwrap();
        if content.is_some_and(|part| part.len() > 10) {
            // The start of the file shows that it is the right one.
            assert_eq!(report.issues, Vec::<String>::new());
            continue;
        }
        assert_eq!(report.issues, [SyncError::OwnFilesMissing.to_string()]);
        assert_eq!(report.changes_sent, 0);
        assert_eq!(rig.segment_files(&a), files);
        assert_eq!(profile(&a).last_synced_at, before.last_synced_at);
    }

    std::fs::write(&newest, &bytes).unwrap();
    assert_converged(&[&a, &b]);
    assert_eq!(profile(&a).device_id, before.device_id);
    assert!(b.conversation_exists(later.id).unwrap());
}

#[test]
fn a_file_that_is_not_downloaded_yet_is_waited_for() {
    let rig = Rig::new();
    let (a, b) = (rig.device("a"), rig.device("b"));
    settle(&[&a, &b]);
    let up_to_date = profile(&b).last_synced_at;
    let (conversation, _) = chat(&a, "In the cloud");
    sync(&a);
    // iCloud Drive shows a file like this until it has been downloaded.
    let file = rig.segment_files(&a).pop().unwrap();
    let name = file.file_name().unwrap().to_str().unwrap();
    let placeholder = file.with_file_name(format!(".{name}.icloud"));
    std::fs::rename(&file, &placeholder).unwrap();

    let report = sync(&b);
    assert_eq!((report.waiting_devices, report.changes_received), (1, 0));
    assert_eq!(profile(&b).last_synced_at, up_to_date);

    std::fs::rename(&placeholder, &file).unwrap();
    assert_converged(&[&a, &b]);
    assert!(b.conversation_exists(conversation.id).unwrap());
}

#[test]
fn a_half_arrived_vault_is_not_replaced_by_a_new_one() {
    let rig = Rig::new();
    let a = rig.device("a");
    sync(&a);
    let b = rig.plain_device("b");
    let root = rig.shared().join(ROOT_DIR);
    let manifest = std::fs::read(root.join(MANIFEST_NAME)).unwrap();
    std::fs::remove_dir_all(&root).unwrap();
    std::fs::create_dir(&root).unwrap();
    assert!(matches!(
        b.enable_sync(&rig.shared(), &SecretKey::new(PASSPHRASE)),
        Err(StoreError::Sync(SyncError::TargetUnavailable(_)))
    ));
    assert!(!root.join(MANIFEST_NAME).exists());
    std::fs::write(root.join(MANIFEST_NAME), manifest).unwrap();
    rig.enable(&b);
}

#[test]
fn a_device_that_was_set_up_too_early_leaves_no_lasting_problem() {
    let rig = Rig::new();
    let a = rig.device("a");
    chat(&a, "On A");
    sync(&a);
    // B's copy of the folder was still empty, so B created a vault of its own.
    let b = rig.plain_device("b");
    let early = rig.root.path().join("early");
    std::fs::create_dir(&early).unwrap();
    b.enable_sync(&early, &SecretKey::new(PASSPHRASE)).unwrap();
    let (own, _) = chat(&b, "On B");
    sync(&b);
    // Then the folders merge and A's vault stays.
    let id = profile(&b).device_id;
    let devices = Path::new(ROOT_DIR).join("devices");
    let from = early.join(&devices).join(&id);
    let to = rig.shared().join(&devices).join(&id);
    std::fs::create_dir_all(&to).unwrap();
    for file in std::fs::read_dir(&from).unwrap() {
        let file = file.unwrap();
        std::fs::copy(file.path(), to.join(file.file_name())).unwrap();
    }
    b.disable_sync().unwrap();
    rig.enable(&b);

    let c = rig.device("c");
    assert_converged(&[&a, &b, &c]);
    assert!(c.conversation_exists(own.id).unwrap());
}

#[test]
fn waiting_for_a_removed_device_becomes_a_problem() {
    let rig = Rig::new();
    let (retired, a) = (rig.device("retired"), rig.device("a"));
    chat(&retired, "Old");
    settle(&[&retired, &a]);
    chat(&a, "New");
    sync(&a);
    let directory = rig.segment_files(&retired)[0].parent().unwrap().to_owned();
    std::fs::remove_dir_all(directory).unwrap();

    let joining = rig.device("joining");
    for store in [&joining, &a] {
        // At first this looks like a slow download, but never like success.
        let synced_at = profile(store).last_synced_at;
        assert_eq!(sync(store).waiting_devices, 1);
        assert_eq!(profile(store).last_synced_at, synced_at);
        store
            .with_conn(|c| {
                let long_ago = Utc::now().timestamp_micros() - LONG_WAIT_MICROS - 1_000_000;
                c.execute("UPDATE sync_missing SET since = ?1", [long_ago])?;
                Ok(())
            })
            .unwrap();
        let report = store.run_sync(&|| false).unwrap();
        assert_eq!(report.issues, [SyncError::FilesOverdue(1).to_string()]);
    }
}

#[test]
fn deleting_a_chat_removes_its_conflict_values_while_sync_is_off() {
    let rig = Rig::new();
    let (a, b) = (rig.device("a"), rig.device("b"));
    let (conversation, prompt) = chat(&a, "Conflict");
    let (other, _) = chat(&a, "Other");
    settle(&[&a, &b]);
    for (store, text) in [(&a, "from a"), (&b, "from b")] {
        store.update_message_content(prompt.id, text, None).unwrap();
        store.rename_conversation(conversation.id, text).unwrap();
        store.rename_conversation(other.id, text).unwrap();
    }
    assert_converged(&[&a, &b]);
    assert_eq!(a.list_sync_conflicts().unwrap().len(), 3);

    for store in [&a, &b] {
        store.disable_sync().unwrap();
        assert!(store.delete_conversation(conversation.id).unwrap());
        let left = store.list_sync_conflicts().unwrap();
        assert_eq!(left.len(), 1);
        assert_eq!(left[0].record_id, other.id.to_string());
    }
    let deleted = a.delete_conversation(other.id).unwrap();
    assert!(deleted);
    assert_eq!(a.list_sync_conflicts().unwrap(), []);
}

#[test]
fn a_change_to_a_chat_deleted_during_the_run_leaves_no_text() {
    let rig = Rig::new();
    let (a, b) = (rig.device("a"), rig.device("b"));
    let (conversation, prompt) = chat(&a, "Doomed");
    settle(&[&a, &b]);
    a.update_message_content(prompt.id, "from a", None).unwrap();
    sync(&a);
    b.update_message_content(prompt.id, "from b", None).unwrap();
    // The user deletes the chat after B captured its edit and before it merges.
    let polls = std::cell::Cell::new(0);
    let report = b
        .run_sync(&|| {
            polls.set(polls.get() + 1);
            if polls.get() == 2 {
                b.delete_conversation(conversation.id).unwrap();
            }
            false
        })
        .unwrap();
    assert_eq!(report.issues, Vec::<String>::new());
    assert!(!b.conversation_exists(conversation.id).unwrap());
    assert_eq!(b.list_sync_conflicts().unwrap(), []);
}

#[test]
fn a_new_device_shows_an_answer_written_on_a_slower_clock() {
    let rig = Rig::new();
    let a = rig.device("a");
    let (conversation, prompt) = chat(&a, "Clocks");
    let mut answer = Message::user(conversation.id, Some(prompt.id), "follow-up");
    answer.created_at = prompt.created_at - chrono::Duration::seconds(3);
    let answer = insert(&a, answer);
    sync(&a);
    let b = rig.device("b");
    sync(&b);
    let tree = b.load_tree(conversation.id).unwrap();
    assert_eq!(tree.conversation().active_leaf, Some(answer.id));
}

#[test]
fn an_idle_run_does_not_look_through_the_history() {
    let rig = Rig::new();
    let (a, b) = (rig.device("a"), rig.device("b"));
    let (conversation, _) = chat(&a, "Idle");
    settle(&[&a, &b]);
    let scans = || SCANS.with(std::cell::Cell::get);
    let before = scans();
    for _ in 0..3 {
        sync(&a);
    }
    assert_eq!(scans(), before);

    // Any write ends that, also one of another process.
    let other = Store::open(a.path().unwrap(), Arc::clone(a.secrets())).unwrap();
    for (writer, title) in [(&a, "Same process"), (&other, "Other process")] {
        writer.rename_conversation(conversation.id, title).unwrap();
        assert_eq!(sync(&a).changes_sent, 1);
        assert_converged(&[&a, &b]);
        assert_eq!(b.get_conversation(conversation.id).unwrap().title, title);
        let before = scans();
        sync(&a);
        assert_eq!(scans(), before);
    }
}

/// Inserts a reply that is cut off, as the database holds it while the model is
/// still writing.
fn streaming(store: &Store, parent: &Message, text: &str) -> Message {
    let message = Message::assistant(
        parent.conversation_id,
        Some(parent.id),
        ProviderKind::OpenAi,
        "gpt-4.1",
        text,
        MessageStatus::Streaming,
    );
    insert(store, message)
}

/// Syncs a restored computer and the other one in either order.
fn converge_after_restore(restored: &Store, other: &Store, other_first: bool) {
    if other_first {
        assert_converged(&[other, restored]);
    } else {
        assert_converged(&[restored, other]);
    }
}

pub(super) fn contents(store: &Store, conversation: &Conversation) -> Vec<String> {
    let tree = store.load_tree(conversation.id).unwrap();
    let mut out: Vec<String> = tree.all_messages().map(|m| m.content.clone()).collect();
    out.sort();
    out
}

#[test]
fn a_restored_backup_does_not_cut_off_a_finished_reply() {
    // The files written after the backup can also reach the restored computer
    // only after it has sent its own state.
    for (other_first, files_are_late) in
        [(false, false), (true, false), (false, true), (true, true)]
    {
        let rig = Rig::new();
        let (a, b) = (rig.device("a"), rig.device("b"));
        let (conversation, prompt) = chat(&a, "Reply");
        settle(&[&a, &b]);
        let mut answer = streaming(&a, &prompt, "The answer");
        let backup = back_up(&rig, &a, "restored");
        let known = rig.segment_files(&a);
        answer.content = "The answer is complete.".into();
        answer.status = MessageStatus::Complete;
        a.update_message(&answer).unwrap();
        sync(&a);
        sync(&b);

        let restored = restore(&backup, &a);
        assert_eq!(restored.recover_interrupted_messages().unwrap(), 1);
        if files_are_late {
            let late: Vec<(PathBuf, Vec<u8>)> = rig
                .segment_files(&a)
                .into_iter()
                .filter(|file| !known.contains(file))
                .map(|file| (file.clone(), std::fs::read(file).unwrap()))
                .collect();
            for (file, _) in &late {
                std::fs::remove_file(file).unwrap();
            }
            assert!(sync(&restored).changes_sent > 0);
            for (file, bytes) in &late {
                std::fs::write(file, bytes).unwrap();
            }
        }
        converge_after_restore(&restored, &b, other_first);
        for store in [&restored, &b] {
            assert_eq!(store.get_message(answer.id).unwrap(), answer);
            // The cut-off text is part of the finished one, so no copy is kept.
            assert_eq!(
                contents(store, &conversation),
                ["Reply prompt", "The answer is complete."]
            );
            assert_eq!(store.list_sync_conflicts().unwrap(), []);
        }
    }
}

#[test]
fn a_restored_backup_does_not_bring_back_a_deleted_chat() {
    for other_first in [false, true] {
        for deleted_by_other in [false, true] {
            let rig = Rig::new();
            let (a, b) = (rig.device("a"), rig.device("b"));
            let (old, prompt) = chat(&a, "Old");
            settle(&[&a, &b]);
            // None of this has been sent when the backup is made.
            let (new, new_prompt) = chat(&a, "New");
            let late_reply = reply(&a, &prompt, "first version");
            let mut preset = builtin_presets()[0].clone();
            preset.id = shale_core::PresetId::new();
            preset.name = "Mine".into();
            a.upsert_preset(&preset).unwrap();
            let backup = back_up(&rig, &a, "restored");
            // Two values change again, so the restored ones are in no file.
            for id in [late_reply.id, new_prompt.id] {
                a.update_message_content(id, "second version", None)
                    .unwrap();
            }
            preset.system_prompt = "second version".into();
            a.upsert_preset(&preset).unwrap();
            sync(&a);
            sync(&b);
            let deleting = if deleted_by_other { &b } else { &a };
            deleting.delete_conversation(new.id).unwrap();
            deleting.delete_conversation(old.id).unwrap();
            deleting.delete_preset(preset.id).unwrap();
            settle(&[&a, &b]);

            let restored = restore(&backup, &a);
            converge_after_restore(&restored, &b, other_first);
            for store in [&restored, &b] {
                assert!(!store.conversation_exists(new.id).unwrap());
                assert!(!store.conversation_exists(old.id).unwrap());
                assert_eq!(store.list_presets().unwrap().len(), builtin_presets().len());
                assert_eq!(store.list_sync_conflicts().unwrap(), []);
            }
        }
    }
}

#[test]
fn work_done_after_a_restore_survives_an_earlier_deletion() {
    let rig = Rig::new();
    let (a, b) = (rig.device("a"), rig.device("b"));
    let (conversation, prompt) = chat(&a, "Deleted later");
    settle(&[&a, &b]);
    let backup = back_up(&rig, &a, "restored");
    a.delete_conversation(conversation.id).unwrap();
    settle(&[&a, &b]);

    // The restored database is used before the folder is available again.
    let restored = restore(&backup, &a);
    std::thread::sleep(std::time::Duration::from_millis(5));
    let written = reply(&restored, &prompt, "written after the restore");
    assert_converged(&[&restored, &b]);
    for store in [&restored, &b] {
        assert_eq!(store.get_message(written.id).unwrap(), written);
    }
}

#[test]
fn newer_values_win_over_a_restored_backup_and_unordered_text_is_kept() {
    for other_first in [false, true] {
        let rig = Rig::new();
        let (a, b) = (rig.device("a"), rig.device("b"));
        let (conversation, prompt) = chat(&a, "Values");
        a.upsert_prompt_template(&PromptTemplate::new("/mine", "Mine", "base"))
            .unwrap();
        settle(&[&a, &b]);
        let edit = |text: &str| {
            a.rename_conversation(conversation.id, text).unwrap();
            a.update_message_content(prompt.id, text, None).unwrap();
            let mut template = a.get_prompt_template("/mine").unwrap();
            template.body = text.into();
            a.upsert_prompt_template(&template).unwrap();
        };
        edit("in the backup");
        let backup = back_up(&rig, &a, "restored");
        edit("newest");
        sync(&a);
        sync(&b);

        let restored = restore(&backup, &a);
        converge_after_restore(&restored, &b, other_first);
        for store in [&restored, &b] {
            assert_eq!(
                store.get_conversation(conversation.id).unwrap().title,
                "newest"
            );
            assert_eq!(store.get_message(prompt.id).unwrap().content, "newest");
            assert_eq!(store.get_prompt_template("/mine").unwrap().body, "newest");
            // Nobody can tell whether this was edited before or after the
            // restore, so it stays visible next to the newer text.
            assert_eq!(contents(store, &conversation), ["in the backup", "newest"]);
            let bodies: Vec<String> = store
                .list_prompt_templates()
                .unwrap()
                .into_iter()
                .filter(|t| t.id.starts_with("conflict:"))
                .map(|t| t.body)
                .collect();
            assert_eq!(bodies, ["in the backup"]);
        }
    }
}

#[test]
fn a_backup_written_in_place_counts_as_old_too() {
    let rig = Rig::new();
    let (a, b) = (rig.device("a"), rig.device("b"));
    let (conversation, prompt) = chat(&a, "In place");
    settle(&[&a, &b]);
    a.rename_conversation(conversation.id, "In the backup")
        .unwrap();
    let backup = back_up(&rig, &a, "backup");
    let known = rig.segment_files(&a);
    a.rename_conversation(conversation.id, "Newest").unwrap();
    sync(&a);
    sync(&b);
    reply(&b, &prompt, "answer from b");
    sync(&b);
    // Only the file of B shows that this log went on.
    let late = hold_back(&rig, &a, &known);
    let restored = restore_in_place(&backup, a);
    sync(&restored);
    deliver(&late);

    assert_converged(&[&restored, &b]);
    for store in [&restored, &b] {
        assert_eq!(
            store.get_conversation(conversation.id).unwrap().title,
            "Newest"
        );
    }
}

#[test]
fn turning_sync_off_and_on_again_makes_no_copies() {
    let rig = Rig::new();
    let (a, b) = (rig.device("a"), rig.device("b"));
    let (conversation, prompt) = chat(&a, "Edited often");
    a.upsert_prompt_template(&PromptTemplate::new("/mine", "Mine", "version 0"))
        .unwrap();
    let mut preset = builtin_presets()[0].clone();
    let mut edit = |version: usize| {
        let text = format!("version {version}");
        preset.system_prompt.clone_from(&text);
        a.upsert_preset(&preset).unwrap();
        let mut template = a.get_prompt_template("/mine").unwrap();
        template.body.clone_from(&text);
        a.upsert_prompt_template(&template).unwrap();
        a.update_message_content(prompt.id, &text, None).unwrap();
        a.rename_conversation(conversation.id, &text).unwrap();
        settle(&[&a, &b]);
    };
    (1..4).for_each(&mut edit);
    let mut before = snapshot(&a);
    for (round, store) in [&a, &b, &a, &b].into_iter().enumerate() {
        store.disable_sync().unwrap();
        rig.enable(store);
        assert_eq!(sync(store).conflicts, Vec::<String>::new());
        assert_converged(&[&a, &b]);
        assert_eq!(snapshot(&a), before);
        // The copy of the data that was just written is now out of date.
        edit(4 + round);
        before = snapshot(&a);
    }
    for store in [&a, &b] {
        assert_eq!(snapshot(store), before);
        assert_eq!(store.list_sync_conflicts().unwrap(), []);
    }
}

#[test]
fn an_edit_made_under_a_former_id_gets_its_copy() {
    let rig = Rig::new();
    let (a, b) = (rig.device("a"), rig.device("b"));
    let (conversation, prompt) = chat(&a, "Former id");
    settle(&[&a, &b]);
    for (store, text) in [(&a, "from a"), (&b, "from b")] {
        store.update_message_content(prompt.id, text, None).unwrap();
    }
    // A sends its edit and changes its id before it learns about B's.
    sync(&a);
    a.disable_sync().unwrap();
    sync(&b);
    rig.enable(&a);
    assert_converged(&[&a, &b]);
    for store in [&a, &b] {
        assert_eq!(contents(store, &conversation), ["from a", "from b"]);
    }

    // Reading the log once more does not make another one.
    a.disable_sync().unwrap();
    rig.enable(&a);
    assert_converged(&[&a, &b]);
    assert_eq!(contents(&b, &conversation), ["from a", "from b"]);
}

#[test]
fn an_edit_made_while_sync_was_off_survives_a_deletion_elsewhere() {
    let rig = Rig::new();
    let (a, b) = (rig.device("a"), rig.device("b"));
    let (conversation, prompt) = chat(&a, "Offline");
    settle(&[&a, &b]);
    a.disable_sync().unwrap();
    a.update_message_content(prompt.id, "edited while off", None)
        .unwrap();
    b.delete_conversation(conversation.id).unwrap();
    sync(&b);
    rig.enable(&a);
    assert_converged(&[&a, &b]);
    for store in [&a, &b] {
        assert!(contents(store, &conversation).contains(&"edited while off".to_owned()));
    }
}

#[test]
fn a_message_written_before_the_first_sync_survives_a_later_deletion() {
    // The database is used after a restore, or on a second computer, while sync
    // cannot run yet. Meanwhile the chat is deleted elsewhere, before or after
    // the message is written, by a computer whose clock may be ahead.
    for other_first in [false, true] {
        for deleted_first in [false, true] {
            for hours_ahead in [0, 5] {
                let rig = Rig::new();
                let (a, b) = (rig.device("a"), rig.device("b"));
                let (conversation, prompt) = chat(&a, "Shared");
                let (doomed, _) = chat(&a, "Doomed");
                settle(&[&a, &b]);
                run_clock_ahead(&b, hours_ahead);
                let backup = back_up(&rig, &a, "restored");
                chat(&a, "Sent after the backup");
                sync(&a);
                sync(&b);
                let restored = restore(&backup, &a);
                let delete = || {
                    b.delete_conversation(conversation.id).unwrap();
                    b.delete_conversation(doomed.id).unwrap();
                    sync(&b);
                };
                if deleted_first {
                    delete();
                }
                let written = reply(&restored, &prompt, "written before the first sync");
                if !deleted_first {
                    delete();
                }
                converge_after_restore(&restored, &b, other_first);
                assert_converged(&[&a, &restored, &b]);
                for store in [&a, &restored, &b] {
                    assert_eq!(store.get_message(written.id).unwrap(), written);
                    assert_eq!(store.get_message(prompt.id).unwrap(), prompt);
                    assert_eq!(
                        store.get_conversation(conversation.id).unwrap().title,
                        "Shared"
                    );
                    assert!(!store.conversation_exists(doomed.id).unwrap());
                }
            }
        }
    }
}

#[test]
fn an_edit_or_rename_after_a_restore_protects_the_chat() {
    let rig = Rig::new();
    let (a, b) = (rig.device("a"), rig.device("b"));
    let (edited, prompt) = chat(&a, "Edited");
    let (renamed, _) = chat(&a, "Renamed");
    settle(&[&a, &b]);
    let backup = back_up(&rig, &a, "restored");
    chat(&a, "Later");
    // The other computer replaces the same text, so the restored edit loses.
    a.update_message_content(prompt.id, "from a", None).unwrap();
    sync(&a);
    sync(&b);
    for id in [edited.id, renamed.id] {
        b.delete_conversation(id).unwrap();
    }
    sync(&b);
    let restored = restore(&backup, &a);
    restored
        .update_message_content(prompt.id, "after the restore", None)
        .unwrap();
    restored
        .rename_conversation(renamed.id, "After the restore")
        .unwrap();
    assert_converged(&[&restored, &b]);
    for store in [&restored, &b] {
        assert!(contents(store, &edited).contains(&"after the restore".to_owned()));
        assert_eq!(
            store.get_conversation(renamed.id).unwrap().title,
            "After the restore"
        );
    }
}

/// Timestamps only move forward, so this has the effect of a fast clock.
pub(super) fn run_clock_ahead(store: &Store, hours: i64) {
    store
        .with_conn(|c| {
            let ahead = (Utc::now().timestamp_millis() + hours * 3_600_000) << 16;
            c.execute(
                "UPDATE sync_profile SET last_hlc = MAX(last_hlc, ?1)",
                [ahead],
            )?;
            Ok(())
        })
        .unwrap();
}

#[test]
fn a_rescued_database_deletes_nothing_elsewhere() {
    for keeps_sync_state in [false, true] {
        let rig = Rig::new();
        let (a, b) = (rig.device("a"), rig.device("b"));
        let (lost, _) = chat(&a, "Lost");
        let (partial, prompt) = chat(&a, "Partial");
        let answer = reply(&a, &prompt, "lost answer");
        let mut preset = builtin_presets()[0].clone();
        preset.id = shale_core::PresetId::new();
        a.upsert_preset(&preset).unwrap();
        a.upsert_prompt_template(&PromptTemplate::new("/mine", "Mine", "body"))
            .unwrap();
        let folder = shale_core::Folder::new("Folder", 0);
        a.create_folder(&folder).unwrap();
        settle(&[&a, &b]);
        let before = snapshot(&b);

        // Rows disappear without a trace, as when a damaged database is copied.
        a.with_conn(|c| {
            let mut statements = vec![
                "PRAGMA foreign_keys = OFF".to_owned(),
                format!("DELETE FROM messages WHERE conversation_id = '{}'", lost.id),
                format!("DELETE FROM conversations WHERE id = '{}'", lost.id),
                format!(
                    "UPDATE conversations SET active_leaf = '{}' WHERE id = '{}'",
                    prompt.id, partial.id
                ),
                format!("DELETE FROM messages WHERE id = '{}'", answer.id),
                format!("DELETE FROM presets WHERE id = '{}'", preset.id),
                format!("DELETE FROM folders WHERE id = '{}'", folder.id),
                "DELETE FROM prompt_templates WHERE slug = 'mine'".to_owned(),
            ];
            if !keeps_sync_state {
                // The copy has to leave out every table of sync.
                let mut stmt = c.prepare(
                    "SELECT name FROM sqlite_master WHERE type = 'table' AND name GLOB 'sync_*'",
                )?;
                for table in stmt.query_map([], |r| r.get::<_, String>(0))? {
                    statements.push(format!("DELETE FROM {}", table?));
                }
            }
            for statement in statements {
                c.execute_batch(&statement)?;
            }
            Ok(())
        })
        .unwrap();
        let backup = back_up(&rig, &a, "rescued");
        let rescued = restore(&backup, &a);
        drop(a);
        assert!(!rescued.conversation_exists(lost.id).unwrap());
        if !keeps_sync_state {
            assert_eq!(rescued.sync_setup().unwrap(), None);
            rig.enable(&rescued);
        }
        assert_converged(&[&rescued, &b]);
        assert_eq!(snapshot(&b), before);
        assert_eq!(rescued.load_tree(partial.id).unwrap().len(), 2);
        assert!(!rig.decrypted_log(&b).contains("\"deleted\":true"));
    }
}

#[test]
fn a_restored_backup_does_not_take_a_chat_out_of_its_folder() {
    let rig = Rig::new();
    let (a, b) = (rig.device("a"), rig.device("b"));
    let folder = shale_core::Folder::new("Folder", 0);
    a.create_folder(&folder).unwrap();
    let (conversation, _) = chat(&a, "In the folder");
    a.move_conversation_to_folder(conversation.id, Some(folder.id))
        .unwrap();
    settle(&[&a, &b]);
    let before = snapshot(&b);

    // Neither deletion is sent before the backup is made.
    a.delete_conversation(conversation.id).unwrap();
    a.delete_folder(folder.id).unwrap();
    let backup = back_up(&rig, &a, "restored");
    let restored = restore(&backup, &a);
    drop(a);

    assert_converged(&[&restored, &b]);
    assert_eq!(snapshot(&b), before);
    for store in [&restored, &b] {
        let stored = store.get_conversation(conversation.id).unwrap();
        assert_eq!(stored.folder_id, Some(folder.id));
    }
}

#[test]
fn deleting_a_folder_does_not_bring_back_a_chat_that_was_in_it() {
    for order in [[0, 1, 2], [2, 1, 0], [1, 2, 0]] {
        let rig = Rig::new();
        let devices = [rig.device("a"), rig.device("b"), rig.device("c")];
        let [a, b, _] = &devices;
        let folder = shale_core::Folder::new("Folder", 0);
        a.create_folder(&folder).unwrap();
        let (conversation, _) = chat(a, "In the folder");
        a.move_conversation_to_folder(conversation.id, Some(folder.id))
            .unwrap();
        settle(&[&devices[0], &devices[1], &devices[2]]);
        a.delete_conversation(conversation.id).unwrap();
        b.delete_folder(folder.id).unwrap();
        assert_converged(&order.map(|device: usize| &devices[device]));
        for store in &devices {
            assert!(!store.conversation_exists(conversation.id).unwrap());
        }
    }
}

#[test]
fn a_message_that_arrives_after_its_chat_was_deleted_brings_all_of_it_back() {
    let rig = Rig::new();
    let (a, b) = (rig.device("a"), rig.device("b"));
    let (conversation, prompt) = chat(&a, "Rolled back");
    a.set_conversation_pinned(conversation.id, true).unwrap();
    settle(&[&a, &b]);
    let backup = back_up(&rig, &a, "restored");
    let known = rig.segment_files(&a);
    let written = reply(&a, &prompt, "sent just before the disk failed");
    sync(&a);
    let late = hold_back(&rig, &a, &known);
    // The computer that wrote it is gone, and both others delete the chat.
    let restored = restore(&backup, &a);
    drop(a);
    sync(&restored);
    b.delete_conversation(conversation.id).unwrap();
    assert_converged(&[&b, &restored]);
    assert!(!restored.conversation_exists(conversation.id).unwrap());

    deliver(&late);
    assert_converged(&[&b, &restored]);
    let joining = rig.device("joining");
    assert_converged(&[&b, &restored, &joining]);
    for store in [&b, &restored, &joining] {
        assert_eq!(store.get_message(written.id).unwrap(), written);
        assert_eq!(store.get_message(prompt.id).unwrap(), prompt);
        assert!(store.get_conversation(conversation.id).unwrap().pinned);
    }
}

#[test]
fn a_damaged_or_missing_file_holds_up_the_others_only_for_a_while() {
    for damaged in [false, true] {
        let rig = Rig::new();
        let (a, b) = (rig.device("a"), rig.device("b"));
        let (shared, shared_prompt) = chat(&a, "Shared");
        settle(&[&a, &b]);
        let known = rig.segment_files(&a);
        let (lost, lost_prompt) = chat(&a, "In the bad file");
        let unseen = reply(&a, &shared_prompt, "also in the bad file");
        sync(&a);
        let bad = hold_back(&rig, &a, &known);
        if damaged {
            std::fs::write(&bad[0].0, b"not a change file").unwrap();
        }
        // More bad files than are looked at in a row, then good ones.
        let mut more = Vec::new();
        for number in 0..LOOKAHEAD + 2 {
            let known = rig.segment_files(&a);
            a.rename_conversation(shared.id, &format!("Title {number}"))
                .unwrap();
            // The newest own file has to be there for the next run.
            deliver(&bad);
            deliver(&more);
            sync(&a);
            let new: Vec<PathBuf> = rig
                .segment_files(&a)
                .into_iter()
                .filter(|file| !known.contains(file) && bad.iter().all(|(bad, _)| bad != file))
                .filter(|file| more.iter().all(|(known, _)| known != file))
                .collect();
            more.extend(new.into_iter().map(|file| {
                let bytes = std::fs::read(&file).unwrap();
                (file, bytes)
            }));
        }
        let (later, _) = chat(&a, "Later");
        let below = reply(&a, &lost_prompt, "below a message in the bad file");
        sync(&a);
        for (file, _) in bad.iter().chain(&more) {
            if damaged {
                std::fs::write(file, b"not a change file").unwrap();
            } else {
                std::fs::remove_file(file).unwrap();
            }
        }

        let report = b.run_sync(&|| false).unwrap();
        assert_eq!(report.changes_received, 0);
        // One more round per file whose damage is only found on the way.
        for _ in 0..=more.len() {
            an_hour_passes(&b);
            assert_ne!(b.run_sync(&|| false).unwrap().issues, Vec::<String>::new());
        }
        assert!(b.conversation_exists(later.id).unwrap());
        assert!(!b.conversation_exists(lost.id).unwrap());
        // B does not claim to know the unread message, so this keeps it.
        b.delete_conversation(shared.id).unwrap();
        b.run_sync(&|| false).unwrap();
        assert!(!b.conversation_exists(shared.id).unwrap());

        deliver(&bad);
        deliver(&more);
        assert_converged(&[&a, &b]);
        for store in [&a, &b] {
            assert_eq!(store.get_message(below.id).unwrap(), below);
            assert_eq!(store.get_message(unseen.id).unwrap(), unseen);
            assert_eq!(store.load_tree(shared.id).unwrap().len(), 2);
        }
    }
}

#[test]
fn a_restored_computer_makes_its_copies_although_a_file_stays_damaged() {
    let rig = Rig::new();
    let (a, b) = (rig.device("a"), rig.device("b"));
    let (conversation, prompt) = chat(&a, "Copies");
    settle(&[&a, &b]);
    a.update_message_content(prompt.id, "in the backup", None)
        .unwrap();
    let backup = back_up(&rig, &a, "restored");
    a.update_message_content(prompt.id, "newest", None).unwrap();
    sync(&a);
    chat(&b, "Unreadable");
    sync(&b);
    let bad = rig.segment_files(&b).pop().unwrap();
    std::fs::write(&bad, b"not a change file").unwrap();
    let restored = restore(&backup, &a);
    restored.run_sync(&|| false).unwrap();
    assert_eq!(contents(&restored, &conversation), ["newest"]);
    an_hour_passes(&restored);
    let report = restored.run_sync(&|| false).unwrap();
    // Nothing was received, but the window has to be told about the copy.
    assert_eq!(report.changes_received, 0);
    assert!(report.changed_local_data());
    assert_eq!(
        contents(&restored, &conversation),
        ["in the backup", "newest"]
    );
}

#[test]
fn a_reply_below_a_message_that_was_deleted_here_does_not_stop_the_log() {
    let rig = Rig::new();
    let (a, b) = (rig.device("a"), rig.device("b"));
    let (conversation, prompt) = chat(&a, "Branches");
    let answer = reply(&a, &prompt, "answer");
    settle(&[&a, &b]);
    // Deletes a single message, as #743 does.
    a.with_conn(|c| {
        c.execute(
            "UPDATE conversations SET active_leaf = ?1",
            [prompt.id.to_string()],
        )?;
        c.execute(
            "DELETE FROM messages WHERE id = ?1",
            [answer.id.to_string()],
        )?;
        Ok(())
    })
    .unwrap();
    let below = reply(&b, &answer, "below the deleted message");
    let (later, _) = chat(&b, "Later");
    sync(&b);
    sync(&a);
    assert!(a.conversation_exists(later.id).unwrap());
    assert_converged(&[&a, &b]);
    assert_eq!(a.get_message(below.id).unwrap(), below);
    assert_eq!(a.load_tree(conversation.id).unwrap().len(), 3);
}

#[test]
fn decimals_of_a_preset_are_no_conflict() {
    let rig = Rig::new();
    let (a, b) = (rig.device("a"), rig.device("b"));
    let mut presets = Vec::new();
    for hundredths in [46_u8, 92] {
        let mut preset = builtin_presets()[0].clone();
        preset.id = shale_core::PresetId::new();
        preset.name = format!("Temperature {hundredths}");
        preset.default_params.temperature = Some(f32::from(hundredths) / 100.0);
        a.upsert_preset(&preset).unwrap();
        presets.push(preset);
    }
    settle(&[&a, &b]);
    a.disable_sync().unwrap();
    b.delete_preset(presets[1].id).unwrap();
    sync(&b);
    rig.enable(&a);
    assert_converged(&[&a, &b]);
    for store in [&a, &b] {
        assert_eq!(
            store.list_presets().unwrap().len(),
            builtin_presets().len() + 1
        );
    }
}

#[test]
fn a_database_of_the_previous_version_can_turn_sync_on() {
    let rig = Rig::new();
    let path = rig.root.path().join("old.db");
    let conversation = Conversation::new("Before the upgrade");
    {
        let mut conn = rusqlite::Connection::open(&path).unwrap();
        conn.execute_batch(
            "CREATE TABLE schema_migrations (
                version    INTEGER PRIMARY KEY NOT NULL,
                name       TEXT NOT NULL,
                applied_at INTEGER NOT NULL
             );",
        )
        .unwrap();
        // Chosen by name, so that renumbering the migration needs no change here.
        for migration in migrations::MIGRATIONS
            .iter()
            .take_while(|m| m.name != "sync")
        {
            conn.execute_batch(migration.sql).unwrap();
            conn.execute(
                "INSERT INTO schema_migrations (version, name, applied_at) VALUES (?1, ?2, 0)",
                params![migration.version, migration.name],
            )
            .unwrap();
        }
        conn.execute(
            "INSERT INTO conversations (id, title, pinned, created_at, updated_at)
             VALUES (?1, ?2, 0, 1, 1)",
            params![conversation.id.to_string(), conversation.title],
        )
        .unwrap();
        migrations::run(&mut conn).unwrap();
    }
    let a = Store::open(&path, Arc::new(MemorySecretStore::new())).unwrap();
    assert_eq!(a.sync_setup().unwrap(), None);
    rig.enable(&a);
    let b = rig.device("b");
    assert_converged(&[&a, &b]);
    assert_eq!(
        b.get_conversation(conversation.id).unwrap().title,
        conversation.title
    );
}

/// Small deterministic generator, so a failing history can be repeated.
pub(super) struct Dice(pub(super) u64);

impl Dice {
    pub(super) fn below(&mut self, limit: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 % limit as u64) as usize
    }
}

/// Devices that each have their own copy of the folder, as with a real cloud
/// client. Files travel one by one, late, and in any order.
struct Cloud {
    rig: Rig,
    server: BTreeMap<PathBuf, Vec<u8>>,
}

impl Cloud {
    fn folder(&self, device: usize) -> PathBuf {
        self.rig.root.path().join(format!("copy-{device}"))
    }

    fn files(&self, device: usize) -> Vec<PathBuf> {
        let folder = self.folder(device);
        let devices = folder.join(ROOT_DIR).join("devices");
        let mut out = Vec::new();
        for directory in std::fs::read_dir(devices).into_iter().flatten() {
            for file in std::fs::read_dir(directory.unwrap().path()).unwrap() {
                let path = file.unwrap().path();
                out.push(path.strip_prefix(&folder).unwrap().to_owned());
            }
        }
        out
    }

    /// No file may ever be written twice with different content.
    fn upload(&mut self, device: usize) {
        for file in self.files(device) {
            let bytes = std::fs::read(self.folder(device).join(&file)).unwrap();
            let stored = self.server.entry(file).or_insert_with(|| bytes.clone());
            assert!(*stored == bytes, "a file number was used twice");
        }
    }

    /// Delivers a random part of the outstanding files, or all of them.
    fn download(&self, device: usize, dice: &mut Dice, everything: bool) {
        for (file, bytes) in &self.server {
            let path = self.folder(device).join(file);
            if !path.exists() && (everything || dice.below(2) == 0) {
                std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                std::fs::write(path, bytes).unwrap();
            }
        }
    }
}

/// Plays a random history on three devices whose clocks are hours apart. They
/// edit while offline, get files late and in any order, and one of them is
/// replaced by a backup before its newest files are back.
fn random_history(seed: u64) {
    let mut dice = Dice(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1);
    let mut cloud = Cloud {
        rig: Rig::new(),
        server: BTreeMap::new(),
    };
    let mut stores = Vec::new();
    for device in 0..3 {
        std::fs::create_dir_all(cloud.folder(device).join(ROOT_DIR)).unwrap();
        let store = cloud.rig.plain_device(&format!("device-{device}"));
        if device == 0 {
            std::fs::remove_dir(cloud.folder(0).join(ROOT_DIR)).unwrap();
        } else {
            let manifest = Path::new(ROOT_DIR).join(MANIFEST_NAME);
            std::fs::copy(
                cloud.folder(0).join(&manifest),
                cloud.folder(device).join(&manifest),
            )
            .unwrap();
        }
        enable(&store, &cloud.folder(device));
        sync(&store);
        // Timestamps only move forward, so this device's clock runs ahead.
        store
            .with_conn(|c| {
                let ahead = (Utc::now().timestamp_millis() + device as i64 * 7_200_000) << 16;
                c.execute("UPDATE sync_profile SET last_hlc = ?1", [ahead])?;
                Ok(())
            })
            .unwrap();
        stores.push(store);
    }

    let mut written: Vec<Message> = Vec::new();
    let mut backup = None;
    for step in 0..36 {
        if step == 12 {
            backup = Some(back_up(&cloud.rig, &stores[0], "backup"));
        }
        if step == 24 {
            sync(&stores[0]);
            cloud.upload(0);
            let devices = cloud.folder(0).join(ROOT_DIR).join("devices");
            std::fs::remove_dir_all(devices).unwrap();
            stores[0] = restore(backup.as_ref().unwrap(), &stores[0]);
        }
        let device = dice.below(3);
        let store = &stores[device];
        let known: Vec<&Message> = written
            .iter()
            .filter(|m| store.get_message(m.id).is_ok())
            .collect();
        let target = (!known.is_empty()).then(|| known[dice.below(known.len())].clone());
        let skew = chrono::Duration::hours(2 * device as i64);
        match (dice.below(7), target) {
            (0, _) | (_, None) => written.push(chat(store, &format!("chat {step}")).1),
            (1 | 2, Some(parent)) => {
                let text = format!("reply {step}");
                let mut message = Message::user(parent.conversation_id, Some(parent.id), text);
                message.created_at += skew;
                written.push(insert(store, message));
            }
            (3, Some(message)) => store
                .rename_conversation(message.conversation_id, &format!("title {step}"))
                .unwrap(),
            (4, Some(message)) => store
                .update_message_content(message.id, &format!("edit {step}"), None)
                .unwrap(),
            _ => {
                cloud.download(device, &mut dice, false);
                sync(store);
                cloud.upload(device);
            }
        }
    }

    let mut quiet = 0;
    for _ in 0..12 {
        let mut idle = true;
        for (device, store) in stores.iter().enumerate() {
            cloud.download(device, &mut dice, true);
            let report = sync(store);
            idle &= report.changes_sent + report.changes_received + report.waiting_devices == 0;
            cloud.upload(device);
        }
        quiet = if idle { quiet + 1 } else { 0 };
        if quiet == 2 {
            break;
        }
    }
    assert_eq!(quiet, 2, "seed {seed}: the devices do not settle");
    let expected = snapshot(&stores[0]);
    for store in &stores {
        assert!(snapshot(store) == expected, "seed {seed}: devices differ");
        let missing: Vec<MessageId> = written
            .iter()
            .map(|m| m.id)
            .filter(|id| store.get_message(*id).is_err())
            .collect();
        assert_eq!(missing, [], "seed {seed}: messages were lost");
    }
}

#[test]
fn offline_edits_converge_with_skewed_clocks_and_files_in_any_order() {
    for seed in 1..=6 {
        random_history(seed);
    }
}
