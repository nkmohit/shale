//! Recovery that is stopped or fails at every step.
//!
//! A stop is a real one: the test starts its own executable again, and that
//! process exits inside [`step`] without running any cleanup code.

use std::cell::RefCell;
use std::process::{Command, Stdio};
use std::time::Duration;

use shale_core::{Conversation, Message};

use super::exchange::{DATABASE_FILE_SUFFIXES, resolve_interrupted_exchange};
use super::*;
use crate::cli::{OpenedStore, acknowledge_startup_notice, open_store_within};

type StepHook = Box<dyn FnMut(usize) -> io::Result<()>>;

thread_local! {
    static STEP_HOOK: RefCell<Option<(usize, StepHook)>> = const { RefCell::new(None) };
}

/// Stands in for the empty function of the same name in normal builds.
pub(super) fn step() -> io::Result<()> {
    STEP_HOOK.with_borrow_mut(|hook| match hook {
        Some((count, hook)) => {
            *count += 1;
            hook(*count)
        }
        None => Ok(()),
    })
}

/// Calls `hook` with the number of each step that `run` takes, starting at 1.
/// Returns the result and the number of steps.
fn with_step_hook<T>(
    hook: impl FnMut(usize) -> io::Result<()> + 'static,
    run: impl FnOnce() -> T,
) -> (T, usize) {
    STEP_HOOK.set(Some((0, Box::new(hook))));
    let result = run();
    let steps = STEP_HOOK.take().map_or(0, |(count, _)| count);
    (result, steps)
}

const CHILD_JOB: &str = "SHALE_TEST_RECOVERY_JOB";
const CHILD_STOP_AT: &str = "SHALE_TEST_RECOVERY_STOP_AT";
const CHILD_DB_PATH: &str = "SHALE_TEST_RECOVERY_DB_PATH";
const STOPPED: i32 = 77;

/// Runs one job in a process that exits at step `stop_at`. Returns `false` if the
/// job finished before that step.
fn stop_in_child(job: &str, stop_at: usize, db_path: &Path) -> bool {
    let output = Command::new(std::env::current_exe().expect("test executable"))
        .args(["--exact", "recovery::tests::job_in_child_process"])
        .env(CHILD_JOB, job)
        .env(CHILD_STOP_AT, stop_at.to_string())
        .env(CHILD_DB_PATH, db_path)
        .stdin(Stdio::null())
        .output()
        .expect("start child process");
    match output.status.code() {
        Some(STOPPED) => true,
        Some(0) => false,
        _ => panic!("child failed: {output:?}"),
    }
}

/// Does nothing unless [`stop_in_child`] started this process.
#[test]
fn job_in_child_process() {
    let Ok(job) = std::env::var(CHILD_JOB) else {
        return;
    };
    let stop_at: usize = std::env::var(CHILD_STOP_AT)
        .expect("step")
        .parse()
        .expect("step number");
    let db_path = PathBuf::from(std::env::var_os(CHILD_DB_PATH).expect("path"));
    with_step_hook(
        move |count| {
            if count == stop_at {
                std::process::exit(STOPPED);
            }
            Ok(())
        },
        || match job.as_str() {
            "start" => drop(start(&db_path).expect("start")),
            "exchange" => exchange_placeholder_files(&db_path).expect("exchange"),
            "resolve" => drop(resolve_interrupted_exchange(&db_path).expect("resolve")),
            other => panic!("unknown job {other}"),
        },
    );
}

fn start(db_path: &Path) -> anyhow::Result<OpenedStore> {
    start_with(db_path, HistoryLoss::AskFirst, Duration::from_secs(60))
}

fn start_with(
    db_path: &Path,
    history_loss: HistoryLoss,
    lock_timeout: Duration,
) -> anyhow::Result<OpenedStore> {
    let secrets = Arc::new(MemorySecretStore::new());
    open_store_within(db_path, secrets, history_loss, lock_timeout)
}

fn write_placeholder_files(dir: &Path) -> PathBuf {
    let db_path = dir.join("shale.db");
    for suffix in DATABASE_FILE_SUFFIXES {
        let content = format!("content of {suffix}");
        std::fs::write(append_path_suffix(&db_path, suffix), content).expect("write file");
    }
    db_path
}

fn exchange_placeholder_files(db_path: &Path) -> Result<(), ExchangeError> {
    let undone = ExchangeError::Undone;
    let work_dir = WorkDir::create(db_path).map_err(undone)?;
    std::fs::write(work_dir.recovered_file(), "recovered").expect("write file");
    let exchange = Exchange::plan(db_path).map_err(undone)?;
    exchange.run(work_dir, "report")
}

fn file_names(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .expect("list")
        .map(|entry| {
            let name = entry.expect("entry").file_name();
            name.into_string().expect("name")
        })
        .collect();
    names.sort();
    names
}

fn assert_placeholder_files_at(db_path: &Path) {
    for suffix in DATABASE_FILE_SUFFIXES {
        assert_eq!(
            std::fs::read_to_string(append_path_suffix(db_path, suffix)).expect("read file"),
            format!("content of {suffix}")
        );
    }
}

/// Checks that the damaged files are together, and that a recovered database and a
/// report exist only if they were moved aside. Returns whether they were.
fn assert_consistent(db_path: &Path) -> bool {
    let dir = db_path.parent().expect("folder");
    let kept = exchange::newest_kept_database(db_path).expect("list");
    match &kept {
        Some(kept) => {
            assert_placeholder_files_at(kept);
            assert_eq!(std::fs::read_to_string(db_path).expect("read"), "recovered");
            assert_eq!(
                std::fs::read_to_string(append_path_suffix(kept, ".report.txt")).expect("report"),
                "report"
            );
            assert_eq!(file_names(dir).len(), 6, "{:?}", file_names(dir));
        }
        None => {
            assert_placeholder_files_at(db_path);
            assert_eq!(file_names(dir).len(), 4, "{:?}", file_names(dir));
        }
    }
    kept.is_some()
}

#[test]
fn a_failure_at_any_step_of_the_exchange_leaves_all_files_together() {
    let mut outcomes = Vec::new();
    for failing in 1.. {
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = write_placeholder_files(dir.path());
        let (result, steps) = with_step_hook(
            move |count| {
                if count == failing {
                    return Err(io::ErrorKind::PermissionDenied.into());
                }
                Ok(())
            },
            || exchange_placeholder_files(&db_path),
        );
        // Cleaning up may have failed, which the next start makes up for.
        resolve_interrupted_exchange(&db_path).expect("resolve");
        assert_eq!(assert_consistent(&db_path), result.is_ok(), "{failing}");
        outcomes.push(result.is_ok());
        if steps < failing {
            break;
        }
    }
    assert!(
        outcomes.len() > 10 && outcomes.contains(&false),
        "{outcomes:?}"
    );
}

#[test]
fn a_stop_at_any_step_of_the_exchange_and_of_its_repair_is_repaired() {
    let repaired = std::thread::scope(|scope| {
        let stops: Vec<_> = (1..=20)
            .map(|stop_at| {
                scope.spawn(move || {
                    let mut outcomes = Vec::new();
                    for repair_stop in 1.. {
                        let dir = tempfile::tempdir().expect("tempdir");
                        let db_path = write_placeholder_files(dir.path());
                        if !stop_in_child("exchange", stop_at, &db_path) {
                            break;
                        }
                        let stopped_again = stop_in_child("resolve", repair_stop, &db_path);
                        resolve_interrupted_exchange(&db_path).expect("resolve");
                        // What a recovery leaves before there is a marker is
                        // removed when the next recovery starts.
                        drop(WorkDir::create(&db_path).expect("work folder"));
                        outcomes.push(assert_consistent(&db_path));
                        if !stopped_again {
                            break;
                        }
                    }
                    outcomes
                })
            })
            .collect();
        stops
            .into_iter()
            .map(|stop| stop.join().expect("stop"))
            .collect::<Vec<_>>()
    });
    assert_eq!(repaired.last(), Some(&Vec::new()), "all steps are covered");
    let outcomes = repaired.concat();
    assert!(outcomes.contains(&true) && outcomes.contains(&false));
}

/// Fills `dir` with a library as a crash leaves it: the index that every start
/// reads is damaged, and the newest message exists only in the WAL.
fn write_damaged_library(dir: &Path) -> PathBuf {
    const PAGE_SIZE: usize = 4096;
    let source_dir = tempfile::tempdir().expect("tempdir");
    let source = source_dir.path().join("shale.db");
    let store = Store::open(&source, Arc::new(MemorySecretStore::new())).expect("create");
    let conversation = Conversation::new("Chat");
    store.create_conversation(&conversation).expect("chat");
    let first = Message::user(conversation.id, None, "in the main file");
    store.insert_message(&first).expect("message");
    checkpoint_store_wal(&store).expect("checkpoint");
    let root_page: usize = rusqlite::Connection::open(&source)
        .and_then(|conn| {
            conn.query_row(
                "SELECT rootpage FROM sqlite_master WHERE name = 'sqlite_autoindex_app_settings_1'",
                [],
                |r| r.get::<_, i64>(0),
            )
        })
        .expect("root page")
        .try_into()
        .expect("page number");
    let second = Message::user(conversation.id, Some(first.id), "only in the WAL");
    store.insert_message(&second).expect("message");

    let db_path = dir.join("shale.db");
    let mut raw = std::fs::read(&source).expect("read");
    raw[(root_page - 1) * PAGE_SIZE..root_page * PAGE_SIZE].fill(0xFF);
    std::fs::write(&db_path, raw).expect("write");
    std::fs::copy(
        append_path_suffix(&source, "-wal"),
        append_path_suffix(&db_path, "-wal"),
    )
    .expect("copy WAL");
    db_path
}

fn message_count(store: &Store) -> usize {
    let conversations = store.list_conversations().expect("list");
    conversations
        .iter()
        .map(|conversation| {
            let tree = store.load_tree(conversation.id).expect("load");
            tree.current_active_path().len()
        })
        .sum()
}

#[test]
fn a_start_after_a_stop_at_any_step_has_the_whole_history_and_says_so() {
    let steps = std::thread::scope(|scope| {
        let stops: Vec<_> = (1..=24)
            .map(|stop_at| {
                scope.spawn(move || {
                    let dir = tempfile::tempdir().expect("tempdir");
                    let db_path = write_damaged_library(dir.path());
                    let read = |path: &Path| std::fs::read(path).expect("read");
                    let wal = |path: &Path| append_path_suffix(path, "-wal");
                    let damaged = (read(&db_path), read(&wal(&db_path)));
                    let stopped = stop_in_child("start", stop_at, &db_path);

                    let opened = start(&db_path).expect("start again");
                    assert_eq!(message_count(&opened.store), 2, "stop at {stop_at}");
                    assert_eq!(opened.notices.len(), 1, "stop at {stop_at}");
                    let kept = exchange::newest_kept_database(&db_path)
                        .expect("list")
                        .expect("the original is kept");
                    assert!(damaged == (read(&kept), read(&wal(&kept))));
                    let names = file_names(dir.path());
                    let count =
                        |suffix: &str| names.iter().filter(|name| name.ends_with(suffix)).count();
                    assert_eq!(count(".report.txt"), 1, "{names:?}");
                    assert_eq!(count(".recovery-work"), 0, "{names:?}");
                    assert_eq!(count(".recovery-pending"), 0, "{names:?}");
                    stopped
                })
            })
            .collect();
        stops
            .into_iter()
            .map(|stop| stop.join().expect("stop"))
            .collect::<Vec<_>>()
    });
    assert_eq!(steps.last(), Some(&false), "all steps are covered");
    assert!(steps.iter().filter(|stopped| **stopped).count() > 10);
}

#[test]
fn a_second_start_uses_the_database_that_the_first_one_recovered() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db_path = write_damaged_library(dir.path());
    let recoveries: usize = std::thread::scope(|scope| {
        let starts: Vec<_> = (0..3)
            .map(|index| {
                let db_path = &db_path;
                scope.spawn(move || {
                    let opened = start(db_path).expect("start");
                    let written = Conversation::new(format!("Written by {index}"));
                    opened.store.create_conversation(&written).expect("write");
                    usize::from(opened.recovery_notice.is_some())
                })
            })
            .collect();
        starts
            .into_iter()
            .map(|start| start.join().expect("start"))
            .sum()
    });
    assert_eq!(recoveries, 1);
    let opened = start(&db_path).expect("start");
    assert_eq!(opened.store.list_conversations().expect("list").len(), 4);
}

#[test]
fn a_start_during_a_recovery_stops_with_a_message() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db_path = write_damaged_library(dir.path());
    let lock = StartupLock::acquire(&db_path, Duration::ZERO).expect("lock");
    let before = file_names(dir.path());
    let err = start_with(&db_path, HistoryLoss::AskFirst, Duration::ZERO)
        .err()
        .expect("must stop")
        .to_string();
    assert!(err.contains("Another Shale"), "{err}");
    assert_eq!(file_names(dir.path()), before);
    drop(lock);
    start(&db_path).expect("start");
}

#[test]
fn a_database_that_changes_during_the_recovery_is_not_replaced() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db_path = write_damaged_library(dir.path());
    let wal = append_path_suffix(&db_path, "-wal");
    let other_program = {
        let wal = wal.clone();
        move |count| {
            // After the copy was made and before the files are exchanged.
            if count == 4 {
                let mut content = std::fs::read(&wal)?;
                content.extend([0; 32]);
                std::fs::write(&wal, content)?;
            }
            Ok(())
        }
    };
    let (result, _) = with_step_hook(other_program, || start(&db_path));
    let err = result.err().expect("must stop").to_string();
    assert!(err.contains("changed in the meantime"), "{err}");
    assert!(
        exchange::newest_kept_database(&db_path)
            .expect("list")
            .is_none()
    );
    assert!(start(&db_path).expect("start").recovery_notice.is_some());
}

#[test]
fn the_notice_returns_at_every_start_until_it_is_dismissed() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db_path = write_damaged_library(dir.path());
    let notice = start(&db_path)
        .expect("start")
        .recovery_notice
        .expect("notice");
    let report = std::fs::read_to_string(&notice.report_path).expect("report");
    assert!(report.contains("Recovered messages: 2"), "{report}");
    assert!(report.contains(&notice.quarantine_path.display().to_string()));

    for _ in 0..2 {
        let opened = start(&db_path).expect("start");
        assert!(opened.recovery_notice.is_none());
        assert_eq!(opened.notices.len(), 1);
        assert_eq!(opened.notices[0].message, notice.notification_message());
    }
    let opened = start(&db_path).expect("start");
    acknowledge_startup_notice(&opened.store, &opened.notices[0].acknowledge_id).expect("dismiss");
    drop(opened);
    assert!(start(&db_path).expect("start").notices.is_empty());
}

#[test]
fn a_damaged_notice_does_not_stop_the_next_recovery() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db_path = dir.path().join("shale.db");
    let store = Store::open(&db_path, Arc::new(MemorySecretStore::new())).expect("create");
    store
        .set_setting(RECOVERY_NOTICES_SETTING, "[{")
        .expect("setting");
    let exchange = Exchange::plan(&db_path).expect("plan");
    drop(store);
    let notice = DbRecoveryNotice {
        original_path: db_path.clone(),
        quarantine_path: exchange.kept_path(),
        report_path: exchange.report_path(),
        reason: "damaged".to_owned(),
        salvage: SalvageReport::default(),
    };
    record_notice(&db_path, "id", &notice).expect("record");
    assert_eq!(start(&db_path).expect("start").notices.len(), 1);
}

#[test]
fn a_missing_database_next_to_a_kept_original_is_replaced_only_after_consent() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db_path = dir.path().join("shale.db");
    let kept = dir.path().join("shale.db.corrupt.20260102T030405Z");
    std::fs::write(&kept, "damaged").expect("write");
    for main_file in [None, Some("")] {
        if let Some(content) = main_file {
            std::fs::write(&db_path, content).expect("write");
        }
        let err = start(&db_path)
            .err()
            .expect("the user must be asked")
            .downcast::<DamagedDatabaseError>()
            .expect("typed error");
        assert_eq!(err.kept_original.as_deref(), Some(kept.as_path()));
        assert!(err.to_string().contains(&kept.display().to_string()));
    }
    start_with(&db_path, HistoryLoss::Accepted, Duration::ZERO).expect("start");
    start(&db_path).expect("the new library is not questioned again");
    assert_eq!(std::fs::read(&kept).expect("read"), b"damaged");
}

#[test]
fn an_old_wal_is_not_moved_next_to_a_restored_backup() {
    // Stopped after the WAL moved and before the main file did.
    let dir = tempfile::tempdir().expect("tempdir");
    let db_path = write_placeholder_files(dir.path());
    let wal = append_path_suffix(&db_path, "-wal");
    let stopped_between = (1..20).any(|stop_at| {
        stop_in_child("exchange", stop_at, &db_path);
        if !wal.exists() {
            return true;
        }
        resolve_interrupted_exchange(&db_path).expect("resolve");
        false
    });
    assert!(stopped_between && db_path.exists());
    for suffix in ["", "-journal", "-shm"] {
        let path = append_path_suffix(&db_path, suffix);
        if path.exists() {
            std::fs::remove_file(path).expect("remove");
        }
    }
    std::fs::write(&db_path, "backup of the user").expect("write");
    let before = file_names(dir.path());

    let unresolved = resolve_interrupted_exchange(&db_path).expect_err("must stop");
    assert!(
        unresolved.to_string().contains("changed or replaced"),
        "{unresolved}"
    );
    assert_eq!(file_names(dir.path()), before);
}

#[test]
fn files_that_no_interrupted_exchange_leaves_are_not_touched() {
    // Another program created a database after the damaged one was moved aside.
    let dir = tempfile::tempdir().expect("tempdir");
    let db_path = write_placeholder_files(dir.path());
    let stopped_after_main_file_moved = (1..20).any(|stop_at| {
        stop_in_child("exchange", stop_at, &db_path);
        if !db_path.exists() {
            return true;
        }
        resolve_interrupted_exchange(&db_path).expect("resolve");
        false
    });
    assert!(stopped_after_main_file_moved);
    std::fs::write(&db_path, "newer database").expect("write");
    let before = file_names(dir.path());

    let err = start(&db_path).err().expect("must stop").to_string();
    assert!(err.contains("another file is there"), "{err}");
    let after: Vec<_> = file_names(dir.path())
        .into_iter()
        .filter(|name| !name.ends_with(".recovery.lock"))
        .collect();
    assert_eq!(after, before);
    assert_eq!(
        std::fs::read_to_string(&db_path).expect("read"),
        "newer database"
    );

    // Following the message: with the newer file out of the way, it is undone.
    std::fs::remove_file(&db_path).expect("remove");
    resolve_interrupted_exchange(&db_path).expect("resolve");
    assert_placeholder_files_at(&db_path);
}
