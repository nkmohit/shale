//! Moving the default database with real processes and, on Windows, with real
//! network paths and junctions.

#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::io::{BufRead as _, BufReader, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;

use shale_core::{Conversation, Message};
use shale_store::db::FormerLocation;
use shale_store::relocate::prepare_database_at;
use shale_store::{DefaultDatabaseStatus, MemorySecretStore, Store};
use tempfile::{TempDir, tempdir};

const CHILD_ROLE: &str = "SHALE_TEST_488_ROLE";
const CHILD_LEGACY: &str = "SHALE_TEST_488_LEGACY";
const CHILD_TARGET: &str = "SHALE_TEST_488_TARGET";

struct Profile {
    _dir: TempDir,
    legacy: PathBuf,
    target: PathBuf,
}

impl Profile {
    fn new() -> Self {
        let dir = tempdir().unwrap();
        for base in ["Roaming", "Local"] {
            std::fs::create_dir(dir.path().join(base)).unwrap();
        }
        Self {
            legacy: dir.path().join("Roaming").join("shale").join("shale.db"),
            target: dir.path().join("Local").join("shale").join("shale.db"),
            _dir: dir,
        }
    }
}

fn open(path: &Path) -> Store {
    Store::open(path, Arc::new(MemorySecretStore::new())).unwrap()
}

fn add_chat(store: &Store, title: &str) {
    let conversation = Conversation::new(title);
    store.create_conversation(&conversation).unwrap();
    store
        .insert_message(&Message::user(conversation.id, None, "hello"))
        .unwrap();
}

fn titles(path: &Path) -> Vec<String> {
    let mut titles: Vec<String> = open(path)
        .list_conversations()
        .unwrap()
        .into_iter()
        .map(|conversation| conversation.title)
        .collect();
    titles.sort();
    titles
}

/// Runs [`child_process`] of this test binary in a second process.
fn spawn_child(role: &str, profile: &Profile) -> Child {
    Command::new(std::env::current_exe().unwrap())
        .args(["child_process", "--exact", "--nocapture"])
        .env(CHILD_ROLE, role)
        .env(CHILD_LEGACY, &profile.legacy)
        .env(CHILD_TARGET, &profile.target)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap()
}

fn wait_for_line(child: &mut Child, wanted: &str) {
    let lines = BufReader::new(child.stdout.as_mut().unwrap()).lines();
    for line in lines {
        if line.unwrap().contains(wanted) {
            return;
        }
    }
    panic!("the child ended without printing {wanted}");
}

/// Does nothing in a normal test run. See [`spawn_child`].
#[test]
fn child_process() {
    let Ok(role) = std::env::var(CHILD_ROLE) else {
        return;
    };
    let legacy = PathBuf::from(std::env::var_os(CHILD_LEGACY).unwrap());
    let target = PathBuf::from(std::env::var_os(CHILD_TARGET).unwrap());
    let wait_for_parent = || std::io::stdin().read_line(&mut String::new()).unwrap();
    if role == "hold" {
        let _store = open(&legacy);
        println!("\nholding");
        wait_for_parent();
    } else {
        println!("\nready");
        wait_for_parent();
        let prepared = prepare_database_at(&target, &FormerLocation::At(legacy)).unwrap();
        let store = open(&prepared.database.path);
        drop(prepared);
        add_chat(&store, &role);
    }
}

#[test]
fn processes_that_start_together_share_one_database() {
    let profile = Profile::new();
    add_chat(&open(&profile.legacy), "0 history");

    let roles = ["1", "2", "3", "4"];
    let mut children = roles.map(|role| spawn_child(role, &profile));
    for child in &mut children {
        wait_for_line(child, "ready");
    }
    for child in &mut children {
        child.stdin.as_mut().unwrap().write_all(b"go\n").unwrap();
    }
    for mut child in children {
        assert!(child.wait().unwrap().success());
    }

    assert!(!profile.legacy.exists());
    assert_eq!(titles(&profile.target), ["0 history", "1", "2", "3", "4"]);
}

#[test]
fn database_open_in_another_process_is_used_in_place() {
    let profile = Profile::new();
    add_chat(&open(&profile.legacy), "busy");
    let former = FormerLocation::At(profile.legacy.clone());
    let mut holder = spawn_child("hold", &profile);
    wait_for_line(&mut holder, "holding");

    let prepared = prepare_database_at(&profile.target, &former).unwrap();
    assert_eq!(prepared.database.path, profile.legacy);
    assert!(matches!(
        prepared.database.status,
        DefaultDatabaseStatus::MoveFailed { .. }
    ));
    assert!(!profile.target.exists());
    drop(prepared);

    // Ends without closing the database, like a crash or the Task Manager.
    holder.kill().unwrap();
    holder.wait().unwrap();
    let prepared = prepare_database_at(&profile.target, &former).unwrap();
    assert!(matches!(
        prepared.database.status,
        DefaultDatabaseStatus::Moved { .. }
    ));
    assert_eq!(titles(&profile.target), ["busy"]);
}

#[cfg(windows)]
mod windows {
    use shale_store::StoreError;

    use super::*;

    /// The same file through the administrative share of its drive, which SQLite
    /// and Windows treat as a network path. Only administrators can use it, so
    /// this returns `None` on other computers, but must work in CI.
    fn through_network_share(path: &Path) -> Option<PathBuf> {
        let text = path.to_str().unwrap();
        let (drive, rest) = text.split_once(":\\").unwrap();
        let share = PathBuf::from(format!(r"\\localhost\{drive}$\{rest}"));
        let reachable = std::fs::read_dir(share.parent().unwrap().parent().unwrap()).is_ok();
        assert!(
            reachable || std::env::var_os("CI").is_none(),
            "the administrative share is not available"
        );
        reachable.then_some(share)
    }

    #[test]
    fn missing_network_share_is_unreachable_instead_of_absent() {
        let profile = Profile::new();
        let offline = PathBuf::from(r"\\localhost\shale-no-such-share\Roaming\shale\shale.db");
        let former = FormerLocation::At(offline.clone());
        // Windows itself reports "not found" here, which is why this matters.
        assert_eq!(
            std::fs::symlink_metadata(&offline).unwrap_err().kind(),
            std::io::ErrorKind::NotFound
        );

        let refused = prepare_database_at(&profile.target, &former);
        assert!(
            matches!(refused, Err(StoreError::DatabaseUnreachable { .. })),
            "{refused:?}"
        );
        assert!(!profile.target.exists());

        // An empty database from an earlier offline start does not count.
        drop(open(&profile.target));
        assert!(prepare_database_at(&profile.target, &former).is_err());

        add_chat(&open(&profile.target), "local");
        let prepared = prepare_database_at(&profile.target, &former).unwrap();
        assert_eq!(prepared.database.path, profile.target);
        assert!(matches!(
            prepared.database.status,
            DefaultDatabaseStatus::LegacyUnreachable { .. }
        ));
    }

    #[test]
    fn database_on_a_network_share_is_copied_and_the_original_kept() {
        let profile = Profile::new();
        add_chat(&open(&profile.legacy), "redirected");
        let Some(share) = through_network_share(&profile.legacy) else {
            return;
        };

        let prepared =
            prepare_database_at(&profile.target, &FormerLocation::At(share.clone())).unwrap();
        let DefaultDatabaseStatus::Moved {
            kept_copy: Some(kept_copy),
            ..
        } = prepared.database.status
        else {
            panic!("{prepared:?}");
        };
        assert!(!profile.legacy.exists());
        assert_eq!(titles(&profile.target), ["redirected"]);
        assert_eq!(titles(&kept_copy), ["redirected"]);
    }

    #[test]
    fn one_database_seen_through_two_paths_survives() {
        let profile = Profile::new();
        add_chat(&open(&profile.target), "only copy");
        let Some(share) = through_network_share(&profile.target) else {
            return;
        };
        let prepared = prepare_database_at(&profile.target, &FormerLocation::At(share)).unwrap();
        assert_eq!(prepared.database.path, profile.target);
        drop(prepared);
        assert_eq!(titles(&profile.target), ["only copy"]);
    }

    #[test]
    fn junction_to_the_new_folder_is_one_database() {
        let profile = Profile::new();
        add_chat(&open(&profile.target), "only copy");
        let status = Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(profile.legacy.parent().unwrap())
            .arg(profile.target.parent().unwrap())
            .status()
            .unwrap();
        assert!(status.success());

        let former = FormerLocation::At(profile.legacy.clone());
        let prepared = prepare_database_at(&profile.target, &former).unwrap();
        assert_eq!(prepared.database.status, DefaultDatabaseStatus::Current);
        drop(prepared);
        assert_eq!(titles(&profile.target), ["only copy"]);
    }
}
