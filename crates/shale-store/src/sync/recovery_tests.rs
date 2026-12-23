//! Restored backups, late or missing files, and edits made while offline.

use std::sync::Arc;

use shale_core::{AppPreferences, SendMode};

use super::tests::{Rig, assert_converged, chat, reply, settle, sync};
use super::*;

/// Copies the database as a backup tool would. Open it later with [`restore`].
fn back_up(rig: &Rig, store: &Store, name: &str) -> PathBuf {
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

fn restore(backup: &Path, original: &Store) -> Store {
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
fn save_from_window(store: &Store, _shown: &AppPreferences, wanted: &AppPreferences) {
    store
        .set_setting_json(PREFERENCES_SETTING_KEY, wanted)
        .unwrap();
}
