//! Regression tests for Issue #401: an OS keychain probe that answers after its
//! timeout must upgrade the session to the keychain instead of being discarded.

#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use shale_core::{
    Conversation, CoreError, CoreResult, McpServerConfig, McpTransport, SecretKey, SecretStore,
};
use shale_store::repo::{mcp_env_account, mcp_header_account, mcp_url_query_account};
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

/// The value of an MCP server that was added while the keychain was out of reach. The name of
/// its entry has an id after `account`.
fn value_added_without_keychain(keychain: &MemorySecretStore, account: &str) -> Option<String> {
    let accounts = keychain.accounts();
    let mut found = accounts.iter().filter(|name| name.starts_with(account));
    let entry = found.next()?;
    assert_eq!(found.next(), None, "{accounts:?}");
    assert_ne!(
        entry, account,
        "an earlier server could have left a value there"
    );
    value(keychain, entry)
}

/// Keychain that keeps its values, and rejects writes to accounts that start with
/// one of the names in `rejected` until it is cleared.
#[derive(Default)]
struct RejectingKeychain {
    inner: MemorySecretStore,
    rejected: Mutex<Vec<&'static str>>,
}

impl RejectingKeychain {
    fn check(&self, account: &str) -> CoreResult<()> {
        let rejected = self.rejected.lock().unwrap();
        if rejected.iter().any(|name| account.starts_with(name)) {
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

    fn is_persistent(&self) -> bool {
        true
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
            unremoved_accounts: Vec::new(),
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
    assert_eq!(report.unsaved_accounts, ["key"]);
    assert_eq!(report.unremoved_accounts, ["removed"]);
    assert!(!format!("{report:?}").contains("sk-session"));
    assert_eq!(value(&*deferred, "key").as_deref(), Some("sk-session"));
    assert_eq!(value(&*deferred, "removed"), None);

    // Saving again once the keychain accepts writes makes it authoritative.
    keychain.rejected.lock().unwrap().clear();
    deferred.set("key", &SecretKey::new("sk-final")).unwrap();
    assert_eq!(value(&*deferred, "key").as_deref(), Some("sk-final"));
    assert_eq!(value(&*keychain, "key").as_deref(), Some("sk-final"));
}

/// Keychain without a default keyring: existing entries work, but the user
/// declines to create a place for new ones while `declining` is set. Agreeing once
/// creates the keyring, so there is no prompt after that.
struct NoDefaultKeyring {
    inner: MemorySecretStore,
    declining: AtomicBool,
    has_keyring: AtomicBool,
    prompts: AtomicUsize,
}

impl SecretStore for NoDefaultKeyring {
    fn get(&self, account: &str) -> CoreResult<Option<SecretKey>> {
        self.inner.get(account)
    }

    fn set(&self, account: &str, secret: &SecretKey) -> CoreResult<()> {
        if self.inner.get(account)?.is_none() && !self.has_keyring.load(Ordering::SeqCst) {
            self.prompts.fetch_add(1, Ordering::SeqCst);
            if self.declining.load(Ordering::SeqCst) {
                return Err(CoreError::SecretStorageDeclined("prompt dismissed".into()));
            }
            self.has_keyring.store(true, Ordering::SeqCst);
        }
        self.inner.set(account, secret)
    }

    fn delete(&self, account: &str) -> CoreResult<()> {
        self.inner.delete(account)
    }

    fn stores_new_secrets_without_prompt(&self) -> bool {
        self.has_keyring.load(Ordering::SeqCst)
    }
}

impl NoDefaultKeyring {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            inner: MemorySecretStore::new(),
            declining: AtomicBool::new(true),
            has_keyring: AtomicBool::new(false),
            prompts: AtomicUsize::new(0),
        })
    }
}

/// Agreeing to a keyring for one secret saves the ones declined before it, and
/// never opens a prompt for them.
#[test]
fn declined_secrets_are_saved_once_the_user_agrees_to_a_keyring() {
    let keychain = NoDefaultKeyring::new();
    keychain.inner.set("saved", &SecretKey::new("old")).unwrap();
    let probed = Arc::clone(&keychain);
    let deferred = DeferredSecretStore::from_probe_fn(TEST_DEADLINE, move || Ok(probed as _));
    deferred.set("first", &SecretKey::new("one")).unwrap();
    deferred.set("second", &SecretKey::new("two")).unwrap();
    assert_eq!(keychain.prompts.load(Ordering::SeqCst), 2);

    // Updating an entry in another keyring says nothing about a default one.
    deferred.set("saved", &SecretKey::new("rotated")).unwrap();
    assert!(deferred.is_session_only("first"));
    assert_eq!(keychain.prompts.load(Ordering::SeqCst), 2);

    keychain.declining.store(false, Ordering::SeqCst);
    deferred.set("third", &SecretKey::new("three")).unwrap();
    assert_eq!(keychain.prompts.load(Ordering::SeqCst), 3);
    for (account, secret) in [("first", "one"), ("second", "two"), ("third", "three")] {
        assert!(!deferred.is_session_only(account), "{account}");
        assert_eq!(value(&*keychain, account).as_deref(), Some(secret));
        assert_eq!(value(&*deferred, account).as_deref(), Some(secret));
    }
}

/// The same when the later agreement comes from saving a form with a blank field.
#[test]
fn saving_a_declined_secret_again_also_saves_the_other_ones() {
    let keychain = NoDefaultKeyring::new();
    let probed = Arc::clone(&keychain);
    let deferred = DeferredSecretStore::from_probe_fn(TEST_DEADLINE, move || Ok(probed as _));
    deferred.set("first", &SecretKey::new("one")).unwrap();
    deferred.set("second", &SecretKey::new("two")).unwrap();
    deferred.set("removed", &SecretKey::new("gone")).unwrap();
    deferred.delete("removed").unwrap();

    keychain.declining.store(false, Ordering::SeqCst);
    deferred.persist_session_change("second").unwrap();
    assert_eq!(value(&*keychain, "first").as_deref(), Some("one"));
    assert_eq!(value(&*keychain, "second").as_deref(), Some("two"));
    assert_eq!(value(&*keychain, "removed"), None);
    assert_eq!(keychain.prompts.load(Ordering::SeqCst), 4);
}

/// A declined secret had no entry, so an entry that exists later is newer: another
/// Shale process stored it.
#[test]
fn a_declined_secret_never_replaces_an_entry_stored_by_another_process() {
    let keychain = NoDefaultKeyring::new();
    let probed = Arc::clone(&keychain);
    let deferred = DeferredSecretStore::from_probe_fn(TEST_DEADLINE, move || Ok(probed as _));
    for account in ["moved", "saved-again", "typed-again"] {
        deferred.set(account, &SecretKey::new("declined")).unwrap();
    }

    keychain.has_keyring.store(true, Ordering::SeqCst);
    for account in ["moved", "saved-again", "typed-again"] {
        keychain
            .inner
            .set(account, &SecretKey::new("newer"))
            .unwrap();
    }
    // Saving with a blank field, typing a key, and a change to another secret.
    deferred.persist_session_change("saved-again").unwrap();
    deferred
        .set("typed-again", &SecretKey::new("newest"))
        .unwrap();
    deferred.set("other", &SecretKey::new("other")).unwrap();

    for (account, expected) in [
        ("moved", "newer"),
        ("saved-again", "newer"),
        ("typed-again", "newest"),
    ] {
        assert!(!deferred.is_session_only(account), "{account}");
        assert_eq!(value(&*keychain, account).as_deref(), Some(expected));
        assert_eq!(value(&*deferred, account).as_deref(), Some(expected));
    }
}

/// Keys that were declined while a late probe moved them are not left out.
#[test]
fn keys_declined_during_a_late_upgrade_are_saved_with_the_next_one() {
    let keychain = NoDefaultKeyring::new();
    let (deferred, answer) = timed_out_store();
    let reports = late_reports(&deferred);
    deferred.set("key", &SecretKey::new("typed")).unwrap();
    answer.send(Ok(Arc::clone(&keychain) as _)).unwrap();
    let report = reports.recv_timeout(TEST_DEADLINE).unwrap();
    assert_eq!(report.unsaved_accounts, ["key"]);
    assert!(deferred.is_session_only("key"));

    keychain.declining.store(false, Ordering::SeqCst);
    deferred.set("other", &SecretKey::new("new")).unwrap();
    assert!(!deferred.is_session_only("key"));
    assert_eq!(value(&*keychain, "key").as_deref(), Some("typed"));
}

#[test]
fn declining_to_create_a_keyring_keeps_only_the_new_secrets_in_memory() {
    let keychain = NoDefaultKeyring::new();
    keychain.inner.set("saved", &SecretKey::new("old")).unwrap();
    let probed = Arc::clone(&keychain);
    let deferred = DeferredSecretStore::from_probe_fn(TEST_DEADLINE, move || Ok(probed as _));

    deferred.set("new", &SecretKey::new("typed")).unwrap();
    assert!(deferred.is_session_only("new"));
    assert_eq!(value(&*deferred, "new").as_deref(), Some("typed"));
    assert_eq!(value(&*keychain, "new"), None);
    // Everything that already is in the keychain keeps using it.
    assert_eq!(deferred.try_status(), Some(SecretBackendStatus::Keychain));
    deferred.set("saved", &SecretKey::new("rotated")).unwrap();
    assert!(!deferred.is_session_only("saved"));
    assert_eq!(value(&*keychain, "saved").as_deref(), Some("rotated"));

    // A server with a header can be saved, and saved again with a blank field.
    let store = Store::open_in_memory(Arc::clone(&deferred) as _).unwrap();
    let mut server = docs_server(&[("A", "typed-a")]);
    let account = mcp_header_account("docs", "A");
    for _ in 0..2 {
        store.upsert_mcp_server(&server).unwrap();
        assert!(store.mcp_server_has_session_only_secret("docs").unwrap());
        assert_eq!(value(&*deferred, &account).as_deref(), Some("typed-a"));
        assert_eq!(value(&*keychain, &account), None);
        server = server.redacted_for_ui();
    }

    // The user can remove a session-only secret.
    deferred.delete("new").unwrap();
    assert!(!deferred.is_session_only("new"));
    assert_eq!(value(&*deferred, "new"), None);

    // Saving again after agreeing to a keyring stores the secret for good.
    keychain.declining.store(false, Ordering::SeqCst);
    store.upsert_mcp_server(&server).unwrap();
    assert!(!store.mcp_server_has_session_only_secret("docs").unwrap());
    assert_eq!(value(&*keychain, &account).as_deref(), Some("typed-a"));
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
    keychain: Arc<RejectingKeychain>,
    deferred: Arc<DeferredSecretStore>,
    answer: Sender<ProbeResult>,
    store: Store,
}

impl McpSession {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("shale.db");
        let keychain = Arc::new(RejectingKeychain::default());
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

fn server(id: &str, transport: McpTransport) -> McpServerConfig {
    McpServerConfig {
        id: id.to_owned(),
        name: id.to_owned(),
        transport,
        enabled: true,
        tool_timeout_secs: None,
    }
}

fn remote_server(url: &str) -> McpServerConfig {
    let headers = BTreeMap::from([("Authorization".to_owned(), "saved-header".to_owned())]);
    let url = url.to_owned();
    server("remote", McpTransport::Http { url, headers })
}

/// A session whose probe timed out, with one server per transport saved earlier.
/// Between them they use every kind of MCP secret: URL query, header, and env.
struct SavedSecretsSession {
    _dir: tempfile::TempDir,
    db_path: std::path::PathBuf,
    keychain: Arc<RejectingKeychain>,
    deferred: Arc<DeferredSecretStore>,
    answer: Sender<ProbeResult>,
    store: Store,
}

impl SavedSecretsSession {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("shale.db");
        let keychain = Arc::new(RejectingKeychain::default());
        let earlier = Store::open(&db_path, Arc::clone(&keychain) as _).unwrap();
        earlier
            .upsert_mcp_server(&remote_server("https://x.example/mcp?token=saved"))
            .unwrap();
        earlier
            .upsert_mcp_server(&server(
                "local",
                McpTransport::Stdio {
                    command: "mcp-local".to_owned(),
                    args: Vec::new(),
                    env: BTreeMap::from([("API_KEY".to_owned(), "saved-env".to_owned())]),
                },
            ))
            .unwrap();
        drop(earlier);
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

    /// The configs that the edit forms are filled from.
    fn open_forms(&self) -> Vec<McpServerConfig> {
        let servers = self.store.list_mcp_servers().unwrap();
        assert_eq!(servers.len(), 2);
        servers
            .iter()
            .map(McpServerConfig::redacted_for_ui)
            .collect()
    }

    /// Saves the forms after changing only fields that hold no secret.
    fn save_forms(&self, forms: &[McpServerConfig]) {
        for form in forms {
            let mut edited = form.clone();
            edited.name.push_str(" renamed");
            edited.tool_timeout_secs = Some(120);
            self.store.upsert_mcp_server(&edited).unwrap();
        }
    }

    fn upgrade(&self) {
        let reports = late_reports(&self.deferred);
        self.answer
            .send(Ok(Arc::clone(&self.keychain) as _))
            .unwrap();
        let report = reports.recv_timeout(TEST_DEADLINE).unwrap();
        assert_eq!(report.status, SecretBackendStatus::Keychain);
        assert!(report.unsaved_accounts.is_empty());
    }

    /// Keychain values of the URL query, the header, and the env variable.
    fn keychain_values(&self) -> [Option<String>; 3] {
        [
            mcp_url_query_account("remote"),
            mcp_header_account("remote", "Authorization"),
            mcp_env_account("local", "API_KEY"),
        ]
        .map(|account| value(&*self.keychain, &account))
    }

    fn assert_nothing_lost(&self) {
        assert_eq!(
            self.keychain_values(),
            ["token=saved", "saved-header", "saved-env"].map(|v| Some(v.to_owned()))
        );
        let remote = self.store.get_mcp_server("remote").unwrap();
        assert_eq!(remote.name, "remote renamed");
        assert_eq!(
            remote.transport,
            remote_server("https://x.example/mcp?token=saved").transport
        );
        let local = self.store.get_mcp_server("local").unwrap();
        assert!(matches!(
            local.transport,
            McpTransport::Stdio { env, .. } if env["API_KEY"] == "saved-env"
        ));
    }
}

#[test]
fn forms_saved_before_the_upgrade_keep_secrets_that_could_not_be_read() {
    let session = SavedSecretsSession::new();
    session.save_forms(&session.open_forms());
    // Saving twice must not lose what the first save kept.
    let mut again = session.open_forms();
    for form in &mut again {
        form.name = form.id.clone();
    }
    session.save_forms(&again);
    session.upgrade();
    session.assert_nothing_lost();
}

#[test]
fn forms_opened_before_and_saved_after_the_upgrade_keep_secrets() {
    let session = SavedSecretsSession::new();
    let forms = session.open_forms();
    session.upgrade();
    session.save_forms(&forms);
    session.assert_nothing_lost();
}

#[test]
fn explicit_changes_to_unreadable_secrets_still_apply() {
    for save_after_upgrade in [false, true] {
        let session = SavedSecretsSession::new();
        let mut forms = session.open_forms();
        for form in &mut forms {
            match &mut form.transport {
                // The user deletes the query and types a new header value.
                McpTransport::Http { url, headers } => {
                    assert_eq!(url, "https://x.example/mcp?[REDACTED]");
                    *url = "https://x.example/mcp".to_owned();
                    headers.insert("Authorization".to_owned(), "new-header".to_owned());
                }
                // The user removes the variable.
                McpTransport::Stdio { env, .. } => env.clear(),
            }
        }
        if save_after_upgrade {
            session.upgrade();
            session.save_forms(&forms);
        } else {
            session.save_forms(&forms);
            session.upgrade();
        }
        assert_eq!(
            session.keychain_values(),
            [None, Some("new-header".to_owned()), None],
            "save_after_upgrade: {save_after_upgrade}"
        );
    }
}

#[test]
fn query_typed_while_the_saved_one_is_unreadable_replaces_it() {
    let session = SavedSecretsSession::new();
    let mut form = session
        .store
        .get_mcp_server("remote")
        .unwrap()
        .redacted_for_ui();
    if let McpTransport::Http { url, .. } = &mut form.transport {
        *url = "https://x.example/mcp?token=new".to_owned();
    }
    session.store.upsert_mcp_server(&form).unwrap();
    session.upgrade();
    assert_eq!(session.keychain_values()[0].as_deref(), Some("token=new"));
}

/// Rows as earlier versions wrote them, including one that lost its marker
/// because it was edited in a session without the keychain.
#[test]
fn rows_from_earlier_versions_never_lose_saved_secrets_on_save() {
    for stored_url in ["https://x.example/mcp?[REDACTED]", "https://x.example/mcp"] {
        for save_after_upgrade in [false, true] {
            let session = SavedSecretsSession::new();
            let row = format!(
                r#"{{"type":"http","url":"{stored_url}","headers":{{"Authorization":""}}}}"#
            );
            rusqlite::Connection::open(&session.db_path)
                .unwrap()
                .execute(
                    "UPDATE mcp_servers SET transport_json = ?1 WHERE id = 'remote'",
                    [row],
                )
                .unwrap();
            let forms = session.open_forms();
            if save_after_upgrade {
                session.upgrade();
                session.save_forms(&forms);
            } else {
                session.save_forms(&forms);
                session.upgrade();
            }
            assert_eq!(
                session.keychain_values(),
                ["token=saved", "saved-header", "saved-env"].map(|v| Some(v.to_owned())),
                "{stored_url}, save_after_upgrade: {save_after_upgrade}"
            );
        }
    }
}

/// The form never shows existing secrets, so saving it again passes them blank.
#[test]
fn saving_an_mcp_form_again_writes_the_secrets_that_the_keychain_rejected() {
    let query = "mcp:remote:url:query";
    let header = "mcp:remote:header:Authorization";
    let keychain = Arc::new(RejectingKeychain {
        inner: MemorySecretStore::new(),
        rejected: Mutex::new(vec![query, header]),
    });
    let (deferred, answer) = timed_out_store();
    let store = Store::open_in_memory(Arc::clone(&deferred) as _).unwrap();
    store
        .upsert_mcp_server(&remote_server("https://x.example/mcp?token=typed"))
        .unwrap();
    let reports = late_reports(&deferred);
    answer.send(Ok(Arc::clone(&keychain) as _)).unwrap();
    let report = reports.recv_timeout(TEST_DEADLINE).unwrap();
    let unsaved = &report.unsaved_accounts;
    assert!(
        unsaved.len() == 2 && unsaved[0].starts_with(header) && unsaved[1].starts_with(query),
        "{unsaved:?}"
    );

    let mut form = store.get_mcp_server("remote").unwrap().redacted_for_ui();
    assert!(matches!(
        &form.transport,
        McpTransport::Http { url, headers }
            if url == "https://x.example/mcp?[REDACTED]" && headers["Authorization"].is_empty()
    ));
    form.name = "renamed".to_owned();
    // The header is written first, so this covers a failure of either secret.
    for still_rejected in [vec![query, header], vec![query]] {
        *keychain.rejected.lock().unwrap() = still_rejected;
        store
            .upsert_mcp_server(&form)
            .expect_err("a secret that was not written must not be reported as saved");
        let current = store.get_mcp_server("remote").unwrap();
        assert_eq!(current.name, "remote");
        assert_eq!(
            current.transport,
            remote_server("https://x.example/mcp?token=typed").transport,
            "the session keeps using the secrets"
        );
    }

    keychain.rejected.lock().unwrap().clear();
    store.upsert_mcp_server(&form).unwrap();
    for (account, typed) in [(header, "saved-header"), (query, "token=typed")] {
        let saved = value_added_without_keychain(&keychain.inner, account);
        assert_eq!(saved.as_deref(), Some(typed), "{account}");
    }
    assert_eq!(store.get_mcp_server("remote").unwrap().name, "renamed");
}

/// Keychain whose changes wait, like an unlock prompt, until the test allows them.
#[derive(Default)]
struct PromptingKeychain {
    inner: MemorySecretStore,
    prompting: Mutex<bool>,
    answered: Condvar,
    waiting: AtomicUsize,
}

impl PromptingKeychain {
    fn set_prompting(&self, prompting: bool) {
        *self.prompting.lock().unwrap() = prompting;
        self.answered.notify_all();
    }

    fn wait_for_answer(&self) {
        self.waiting.fetch_add(1, Ordering::SeqCst);
        let mut prompting = self.prompting.lock().unwrap();
        while *prompting {
            prompting = self.answered.wait(prompting).unwrap();
        }
        self.waiting.fetch_sub(1, Ordering::SeqCst);
    }

    fn wait_until_prompted(&self) {
        let deadline = Instant::now() + TEST_DEADLINE;
        while self.waiting.load(Ordering::SeqCst) == 0 {
            assert!(Instant::now() < deadline, "the keychain was never called");
            thread::sleep(Duration::from_millis(1));
        }
    }
}

impl SecretStore for PromptingKeychain {
    fn get(&self, account: &str) -> CoreResult<Option<SecretKey>> {
        self.inner.get(account)
    }

    fn set(&self, account: &str, secret: &SecretKey) -> CoreResult<()> {
        self.wait_for_answer();
        self.inner.set(account, secret)
    }

    fn delete(&self, account: &str) -> CoreResult<()> {
        self.wait_for_answer();
        self.inner.delete(account)
    }

    fn is_persistent(&self) -> bool {
        true
    }
}

type McpChange = fn(&Store) -> StoreResult<()>;

const MCP_CHANGES: [McpChange; 2] = [
    |store| store.upsert_mcp_server(&docs_server(&[("A", "new-a")])),
    |store| store.delete_mcp_server("docs").map(drop),
];

/// Runs `change` while the keychain waits for the user, and checks that other
/// data can be written before the prompt is answered.
fn assert_database_stays_writable(
    store: &Arc<Store>,
    keychain: &PromptingKeychain,
    change: McpChange,
) {
    let changing = {
        let store = Arc::clone(store);
        thread::spawn(move || change(&store))
    };
    keychain.wait_until_prompted();
    // Lets the change reach the point where it waits in either scenario.
    thread::sleep(Duration::from_millis(100));

    let (tx, written) = mpsc::channel();
    let writer = {
        let store = Arc::clone(store);
        thread::spawn(move || tx.send(store.create_conversation(&Conversation::new("chat"))))
    };
    let result = written.recv_timeout(Duration::from_secs(2));
    let change_waited = !changing.is_finished();
    // Answer the prompt before asserting, so that a failure cannot hang the test.
    keychain.set_prompting(false);
    changing.join().unwrap().unwrap();
    writer.join().unwrap().unwrap();
    result
        .expect("database writes must not wait for the keychain prompt")
        .unwrap();
    assert!(change_waited, "the MCP change must wait for the keychain");
}

#[test]
fn mcp_changes_waiting_for_a_keychain_prompt_do_not_block_the_database() {
    for change in MCP_CHANGES {
        let keychain = Arc::new(PromptingKeychain::default());
        let store = Arc::new(Store::open_in_memory(Arc::clone(&keychain) as _).unwrap());
        store
            .upsert_mcp_server(&docs_server(&[("A", "saved-a")]))
            .unwrap();
        keychain.set_prompting(true);
        assert_database_stays_writable(&store, &keychain, change);
    }
}

#[test]
fn mcp_changes_waiting_for_the_replay_do_not_block_the_database() {
    for (change, expected) in MCP_CHANGES.into_iter().zip([Some("new-a"), None]) {
        let keychain = Arc::new(PromptingKeychain::default());
        let (deferred, answer) = timed_out_store();
        let store = Arc::new(Store::open_in_memory(Arc::clone(&deferred) as _).unwrap());
        store
            .upsert_mcp_server(&docs_server(&[("A", "typed-a")]))
            .unwrap();
        // The replay now holds the store's own lock during the prompt.
        keychain.set_prompting(true);
        answer.send(Ok(Arc::clone(&keychain) as _)).unwrap();
        keychain.wait_until_prompted();
        assert_database_stays_writable(&store, &keychain, change);
        let account = mcp_header_account("docs", "A");
        assert_eq!(
            value_added_without_keychain(&keychain.inner, &account).as_deref(),
            expected
        );
    }
}

#[test]
fn moving_a_rejected_key_never_overwrites_a_newer_one() {
    /// Rejects the replay, then prompts.
    struct Keychain {
        prompting: PromptingKeychain,
        rejecting: Mutex<bool>,
    }
    impl SecretStore for Keychain {
        fn get(&self, account: &str) -> CoreResult<Option<SecretKey>> {
            self.prompting.get(account)
        }
        fn set(&self, account: &str, secret: &SecretKey) -> CoreResult<()> {
            if *self.rejecting.lock().unwrap() {
                return Err(CoreError::SecretStoreUnavailable("write rejected".into()));
            }
            self.prompting.set(account, secret)
        }
        fn delete(&self, account: &str) -> CoreResult<()> {
            self.prompting.delete(account)
        }
    }

    let keychain = Arc::new(Keychain {
        prompting: PromptingKeychain::default(),
        rejecting: Mutex::new(true),
    });
    let (deferred, answer) = timed_out_store();
    let reports = late_reports(&deferred);
    deferred.set("key", &SecretKey::new("older")).unwrap();
    answer.send(Ok(Arc::clone(&keychain) as _)).unwrap();
    let report = reports.recv_timeout(TEST_DEADLINE).unwrap();
    assert_eq!(report.unsaved_accounts, ["key"]);

    *keychain.rejecting.lock().unwrap() = false;
    keychain.prompting.set_prompting(true);
    let moving = {
        let deferred = Arc::clone(&deferred);
        thread::spawn(move || deferred.persist_session_change("key"))
    };
    keychain.prompting.wait_until_prompted();
    let saving = {
        let deferred = Arc::clone(&deferred);
        thread::spawn(move || deferred.set("key", &SecretKey::new("newer")))
    };
    thread::sleep(Duration::from_millis(100));
    let concurrent_writes = keychain.prompting.waiting.load(Ordering::SeqCst);
    keychain.prompting.set_prompting(false);
    moving.join().unwrap().unwrap();
    saving.join().unwrap().unwrap();
    assert_eq!(concurrent_writes, 1, "the newer write must come second");
    assert_eq!(value(&*keychain, "key").as_deref(), Some("newer"));
    assert_eq!(value(&*deferred, "key").as_deref(), Some("newer"));
}

/// Another process can replace the row while the keychain waits for the user.
#[test]
fn mcp_save_starts_over_when_the_row_changed_during_the_prompt() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("shale.db");
    let keychain = Arc::new(PromptingKeychain::default());
    let store = Arc::new(Store::open(&db_path, Arc::clone(&keychain) as _).unwrap());
    store
        .upsert_mcp_server(&docs_server(&[("A", "saved-a")]))
        .unwrap();

    keychain.set_prompting(true);
    let saving = {
        let store = Arc::clone(&store);
        thread::spawn(move || store.upsert_mcp_server(&docs_server(&[("A", "new-a")])))
    };
    keychain.wait_until_prompted();
    let added = mcp_header_account("docs", "ADDED");
    keychain
        .inner
        .set(&added, &SecretKey::new("other"))
        .unwrap();
    rusqlite::Connection::open(&db_path)
        .unwrap()
        .execute(
            r#"UPDATE mcp_servers SET transport_json =
               '{"type":"http","url":"http://127.0.0.1:9/mcp","headers":{"A":"","ADDED":""}}'"#,
            [],
        )
        .unwrap();
    keychain.set_prompting(false);
    saving.join().unwrap().unwrap();

    let saved = store.get_mcp_server("docs").unwrap();
    assert_eq!(saved.transport, docs_server(&[("A", "new-a")]).transport);
    assert_eq!(
        value(&*keychain, &added),
        None,
        "no orphaned secret is left"
    );
}
