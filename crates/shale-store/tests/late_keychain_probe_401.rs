//! Regression tests for Issue #401: an OS keychain probe that answers after its
//! timeout must upgrade the session to the keychain instead of being discarded.

use std::collections::BTreeMap;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use shale_core::{CoreError, CoreResult, McpServerConfig, McpTransport, SecretKey, SecretStore};
use shale_store::repo::mcp_header_account;
use shale_store::secrets::{DeferredSecretStore, LateProbeReport, SecretBackendStatus};
use shale_store::{MemorySecretStore, Store, StoreError, StoreResult};

const PROBE_TIMEOUT: Duration = Duration::from_millis(20);
const TEST_DEADLINE: Duration = Duration::from_secs(10);

type ProbeResult = StoreResult<Arc<dyn SecretStore>>;

/// Store whose probe has already timed out and answers only when told to.
fn timed_out_store() -> (Arc<DeferredSecretStore>, Sender<ProbeResult>) {
    let (answer, probe) = mpsc::channel::<ProbeResult>();
    let deferred = DeferredSecretStore::from_probe_fn(PROBE_TIMEOUT, move || {
        probe.recv().expect("test answers the probe")
    });
    assert!(deferred.wait_status().is_volatile());
    (deferred, answer)
}

fn late_reports(deferred: &DeferredSecretStore) -> Receiver<LateProbeReport> {
    let (tx, rx) = mpsc::channel();
    deferred.on_late_probe(move |report| {
        let _ = tx.send(report);
    });
    rx
}

fn value(store: &dyn SecretStore, account: &str) -> Option<String> {
    store
        .get(account)
        .unwrap()
        .map(|secret| secret.expose().to_owned())
}

/// Keychain that rejects writes to `rejected` until it is cleared.
struct RejectingKeychain {
    inner: MemorySecretStore,
    rejected: Mutex<Vec<&'static str>>,
}

impl RejectingKeychain {
    fn check(&self, account: &str) -> CoreResult<()> {
        if self.rejected.lock().unwrap().contains(&account) {
            return Err(CoreError::SecretStoreUnavailable("write rejected".into()));
        }
        Ok(())
    }
}

impl SecretStore for RejectingKeychain {
    fn get(&self, account: &str) -> CoreResult<Option<SecretKey>> {
        self.inner.get(account)
    }

    fn set(&self, account: &str, secret: &SecretKey) -> CoreResult<()> {
        self.check(account)?;
        self.inner.set(account, secret)
    }

    fn delete(&self, account: &str) -> CoreResult<()> {
        self.check(account)?;
        self.inner.delete(account)
    }
}

#[test]
fn late_probe_success_upgrades_to_the_keychain_and_moves_session_changes() {
    let keychain = Arc::new(MemorySecretStore::new());
    for account in ["saved", "replaced", "removed"] {
        keychain.set(account, &SecretKey::new("old")).unwrap();
    }

    let (deferred, answer) = timed_out_store();
    let reports = late_reports(&deferred);
    let resolved = deferred.wait_resolved();
    assert_eq!(value(&*deferred, "saved"), None);
    deferred.set("replaced", &SecretKey::new("new")).unwrap();
    deferred.set("added", &SecretKey::new("new")).unwrap();
    deferred.delete("removed").unwrap();

    answer.send(Ok(Arc::clone(&keychain) as _)).unwrap();
    let report = reports.recv_timeout(TEST_DEADLINE).unwrap();
    assert_eq!(
        report,
        LateProbeReport {
            status: SecretBackendStatus::Keychain,
            saved_keys: 2,
            unsaved_accounts: Vec::new(),
        }
    );
    assert_eq!(deferred.try_status(), Some(SecretBackendStatus::Keychain));

    for (account, expected) in [
        ("saved", Some("old")),
        ("replaced", Some("new")),
        ("added", Some("new")),
        ("removed", None),
    ] {
        let expected = expected.map(str::to_owned);
        assert_eq!(value(&*deferred, account), expected, "{account}");
        assert_eq!(value(&*keychain, account), expected, "{account}");
    }

    // Later writes persist, also through a handle resolved before the upgrade.
    deferred.set("later", &SecretKey::new("x")).unwrap();
    resolved
        .store()
        .set("resolved", &SecretKey::new("y"))
        .unwrap();
    assert_eq!(value(&*keychain, "later").as_deref(), Some("x"));
    assert_eq!(value(&*keychain, "resolved").as_deref(), Some("y"));
}

#[test]
fn rejected_session_changes_are_reported_and_stay_in_effect_for_the_session() {
    let keychain = Arc::new(RejectingKeychain {
        inner: MemorySecretStore::new(),
        rejected: Mutex::new(vec!["key", "removed"]),
    });
    keychain
        .inner
        .set("removed", &SecretKey::new("old"))
        .unwrap();

    let (deferred, answer) = timed_out_store();
    let reports = late_reports(&deferred);
    deferred.set("key", &SecretKey::new("sk-session")).unwrap();
    deferred.set("ok", &SecretKey::new("fine")).unwrap();
    deferred.delete("removed").unwrap();
    answer.send(Ok(Arc::clone(&keychain) as _)).unwrap();

    let report = reports.recv_timeout(TEST_DEADLINE).unwrap();
    assert_eq!(report.status, SecretBackendStatus::Keychain);
    assert_eq!(report.saved_keys, 1);
    assert_eq!(report.unsaved_accounts, ["key", "removed"]);
    assert!(!format!("{report:?}").contains("sk-session"));
    assert_eq!(value(&*deferred, "key").as_deref(), Some("sk-session"));
    assert_eq!(value(&*deferred, "removed"), None);

    // Saving again once the keychain accepts writes makes it authoritative.
    keychain.rejected.lock().unwrap().clear();
    deferred.set("key", &SecretKey::new("sk-final")).unwrap();
    assert_eq!(value(&*deferred, "key").as_deref(), Some("sk-final"));
    assert_eq!(value(&*keychain, "key").as_deref(), Some("sk-final"));
}

#[test]
fn late_probe_failure_reports_the_real_reason_and_keeps_session_keys() {
    let (deferred, answer) = timed_out_store();
    let reports = late_reports(&deferred);
    deferred.set("key", &SecretKey::new("session")).unwrap();
    answer
        .send(Err(StoreError::SecretStore("prompt dismissed".into())))
        .unwrap();

    let report = reports.recv_timeout(TEST_DEADLINE).unwrap();
    let reason = report.status.fallback_reason().unwrap();
    assert!(reason.contains("prompt dismissed"), "{reason}");
    assert_eq!(deferred.try_status(), Some(report.status));
    assert_eq!(value(&*deferred, "key").as_deref(), Some("session"));
}

#[test]
fn observers_run_immediately_after_a_late_probe_and_never_after_a_timely_one() {
    let (deferred, answer) = timed_out_store();
    let first = late_reports(&deferred);
    answer
        .send(Ok(Arc::new(MemorySecretStore::new()) as _))
        .unwrap();
    let report = first.recv_timeout(TEST_DEADLINE).unwrap();
    assert_eq!(late_reports(&deferred).try_recv(), Ok(report));

    let timely = DeferredSecretStore::from_probe_fn(TEST_DEADLINE, || {
        Ok(Arc::new(MemorySecretStore::new()) as _)
    });
    let reports = late_reports(&timely);
    assert_eq!(timely.wait_status(), SecretBackendStatus::Keychain);
    assert!(reports.try_recv().is_err());
}

fn docs_server(headers: &[(&str, &str)]) -> McpServerConfig {
    McpServerConfig {
        id: "docs".to_owned(),
        name: "Docs".to_owned(),
        transport: McpTransport::Http {
            url: "http://127.0.0.1:9/mcp".to_owned(),
            headers: headers
                .iter()
                .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
                .collect::<BTreeMap<_, _>>(),
        },
        enabled: true,
        tool_timeout_secs: None,
    }
}

/// Makes every later write to `mcp_servers` fail at commit time, which is after
/// the store has already changed the secrets.
fn fail_mcp_commits(db_path: &std::path::Path) {
    rusqlite::Connection::open(db_path)
        .unwrap()
        .execute_batch(
            "CREATE TABLE commit_parent (id INTEGER PRIMARY KEY);
             CREATE TABLE commit_child (
                 id INTEGER REFERENCES commit_parent(id) DEFERRABLE INITIALLY DEFERRED
             );
             CREATE TRIGGER fail_update AFTER UPDATE ON mcp_servers
                 BEGIN INSERT INTO commit_child VALUES (1); END;
             CREATE TRIGGER fail_delete AFTER DELETE ON mcp_servers
                 BEGIN INSERT INTO commit_child VALUES (1); END;",
        )
        .unwrap();
}

/// Returns a store whose keychain holds the credentials of a saved MCP server
/// with headers `A` and `B`, reopened in a session whose probe timed out.
struct McpSession {
    _dir: tempfile::TempDir,
    db_path: std::path::PathBuf,
    keychain: Arc<MemorySecretStore>,
    deferred: Arc<DeferredSecretStore>,
    answer: Sender<ProbeResult>,
    store: Store,
}

impl McpSession {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("shale.db");
        let keychain = Arc::new(MemorySecretStore::new());
        Store::open(&db_path, Arc::clone(&keychain) as _)
            .unwrap()
            .upsert_mcp_server(&docs_server(&[("A", "saved-a"), ("B", "saved-b")]))
            .unwrap();
        let (deferred, answer) = timed_out_store();
        let store = Store::open(&db_path, Arc::clone(&deferred) as _).unwrap();
        Self {
            _dir: dir,
            db_path,
            keychain,
            deferred,
            answer,
            store,
        }
    }

    /// Lets the probe succeed and returns the keychain values of `A` and `B`.
    fn upgrade(&self) -> [Option<String>; 2] {
        let reports = late_reports(&self.deferred);
        self.answer
            .send(Ok(Arc::clone(&self.keychain) as _))
            .unwrap();
        let report = reports.recv_timeout(TEST_DEADLINE).unwrap();
        assert_eq!(report.status, SecretBackendStatus::Keychain);
        ["A", "B"].map(|key| value(&*self.keychain, &mcp_header_account("docs", key)))
    }
}

#[test]
fn rolled_back_mcp_changes_never_touch_saved_credentials_on_upgrade() {
    let session = McpSession::new();
    fail_mcp_commits(&session.db_path);

    // Overwrites A and removes B, then fails to commit.
    session
        .store
        .upsert_mcp_server(&docs_server(&[("A", "never-committed")]))
        .expect_err("the commit must fail");
    session
        .store
        .delete_mcp_server("docs")
        .expect_err("the commit must fail");

    assert_eq!(
        session.upgrade(),
        [Some("saved-a".to_owned()), Some("saved-b".to_owned())]
    );
}

#[test]
fn rolled_back_mcp_change_keeps_earlier_session_changes() {
    let session = McpSession::new();
    // The user replaces A and removes B; a later save then fails to commit.
    session
        .store
        .upsert_mcp_server(&docs_server(&[("A", "new-a")]))
        .unwrap();
    fail_mcp_commits(&session.db_path);
    session
        .store
        .upsert_mcp_server(&docs_server(&[("A", "never"), ("B", "never")]))
        .expect_err("the commit must fail");

    assert_eq!(session.upgrade(), [Some("new-a".to_owned()), None]);
}

#[test]
fn committed_mcp_removal_is_replayed_on_upgrade() {
    let session = McpSession::new();
    assert!(session.store.delete_mcp_server("docs").unwrap());
    assert_eq!(session.upgrade(), [None, None]);
}

#[test]
fn late_probe_waits_for_an_open_transaction_that_may_roll_back() {
    let keychain = Arc::new(MemorySecretStore::new());
    keychain.set("key", &SecretKey::new("saved")).unwrap();
    let (deferred, answer) = timed_out_store();
    let reports = late_reports(&deferred);

    let mut transaction = deferred.begin_transaction().expect("session-only store");
    transaction.set("key", &SecretKey::new("undone")).unwrap();
    answer.send(Ok(Arc::clone(&keychain) as _)).unwrap();
    assert!(
        reports.recv_timeout(Duration::from_millis(100)).is_err(),
        "the upgrade must not replay changes that can still be undone"
    );
    transaction.rollback();

    reports.recv_timeout(TEST_DEADLINE).unwrap();
    assert_eq!(value(&*keychain, "key").as_deref(), Some("saved"));
    assert!(
        deferred.begin_transaction().is_none(),
        "the keychain shows prior values, so callers undo changes themselves"
    );
}
