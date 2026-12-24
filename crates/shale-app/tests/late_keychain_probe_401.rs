//! Regression test for Issue #401: when the OS keychain probe answers after its
//! timeout, the engine announces the new backend and reloads the provider and
//! MCP credentials that looked missing until then.

#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, mpsc as std_mpsc};
use std::time::Duration;

use shale_app::{CoreEventReceiver, EngineConfig, ShaleEngine};
use shale_core::{
    AppCommand, CoreError, CoreEvent, CoreResult, McpServerConfig, McpServerStatus, McpTransport,
    NotificationLevel, ProviderConfig, ProviderKind, SecretKey, SecretStore, WebSearchBackend,
    late_keychain_note,
};
use shale_store::secrets::DeferredSecretStore;
use shale_store::{MemorySecretStore, Store, StoreError};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::TcpListener;
use tokio::sync::mpsc;

const TEST_DEADLINE: Duration = Duration::from_secs(20);

async fn recv_until(
    rx: &mut CoreEventReceiver,
    mut pred: impl FnMut(&CoreEvent) -> bool,
) -> CoreEvent {
    tokio::time::timeout(TEST_DEADLINE, async {
        loop {
            let event = rx.recv().await.expect("engine event channel closed");
            if pred(&event) {
                return event;
            }
        }
    })
    .await
    .expect("timed out waiting for expected CoreEvent")
}

/// Loopback endpoint that forwards each raw request and refuses it.
async fn spawn_recording_endpoint() -> (String, mpsc::UnboundedReceiver<String>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/mcp", listener.local_addr().unwrap());
    let (tx, rx) = mpsc::unbounded_channel();
    tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            let tx = tx.clone();
            tokio::spawn(async move {
                let mut request = Vec::new();
                let mut buf = [0u8; 4096];
                while !request.windows(4).any(|w| w == b"\r\n\r\n") {
                    match socket.read(&mut buf).await {
                        Ok(0) | Err(_) => return,
                        Ok(n) => request.extend_from_slice(&buf[..n]),
                    }
                }
                let _ = tx.send(String::from_utf8_lossy(&request).into_owned());
                let _ = socket
                    .write_all(b"HTTP/1.1 401 Unauthorized\r\ncontent-length: 0\r\nconnection: close\r\n\r\n")
                    .await;
            });
        }
    });
    (url, rx)
}

#[tokio::test(flavor = "multi_thread")]
async fn late_keychain_probe_reloads_provider_and_mcp_credentials() {
    let keychain = Arc::new(MemorySecretStore::new());
    let (mcp_url, mut mcp_requests) = spawn_recording_endpoint().await;

    // A previous session saved a provider key and an MCP header in the keychain.
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("shale.db");
    let mut provider = ProviderConfig::for_kind(ProviderKind::OpenAiCompatible);
    provider.display_name = "Late Probe Provider".to_owned();
    provider.base_url = "http://127.0.0.1:9/v1".to_owned();
    provider.keychain_account = "provider:late-probe-401".to_owned();
    {
        let store = Store::open(&db_path, Arc::clone(&keychain) as Arc<dyn SecretStore>).unwrap();
        store.upsert_provider_config(&provider).unwrap();
        store
            .upsert_mcp_server(&McpServerConfig {
                id: "docs".to_owned(),
                name: "Docs".to_owned(),
                transport: McpTransport::Http {
                    url: format!("{mcp_url}?key=saved-mcp-query"),
                    headers: BTreeMap::from([(
                        "X-Docs-Token".to_owned(),
                        "saved-mcp-token".to_owned(),
                    )]),
                },
                enabled: true,
                tool_timeout_secs: None,
            })
            .unwrap();
        keychain
            .set(&provider.keychain_account, &SecretKey::new("sk-saved"))
            .unwrap();
        keychain
            .set(
                WebSearchBackend::Brave.keychain_account().unwrap(),
                &SecretKey::new("brave-saved"),
            )
            .unwrap();
    }

    // In this session the probe answers only after its timeout.
    let (answer, probe) = std_mpsc::channel::<()>();
    let probed_keychain = Arc::clone(&keychain);
    let deferred = DeferredSecretStore::from_probe_fn(Duration::from_millis(20), move || {
        probe.recv().expect("test answers the probe");
        Ok(probed_keychain as Arc<dyn SecretStore>)
    });
    let secrets = Arc::clone(&deferred) as Arc<dyn SecretStore>;
    let store = Arc::new(Store::open(&db_path, Arc::clone(&secrets)).unwrap());
    let (handle, mut events) = ShaleEngine::spawn_on(
        &tokio::runtime::Handle::current(),
        store,
        secrets,
        EngineConfig {
            auto_detect_local: false,
            ..EngineConfig::default()
        },
    );
    handle.follow_secret_store(&deferred);

    let is_configured = |event: &CoreEvent| match event {
        CoreEvent::ProvidersUpdated {
            configured_provider_ids,
            ..
        } => Some(configured_provider_ids.contains(&provider.id)),
        _ => None,
    };
    let is_unreadable = |event: &CoreEvent| match event {
        CoreEvent::ProviderKeysUnreadable { provider_ids } => {
            Some(provider_ids.contains(&provider.id))
        }
        _ => None,
    };
    let is_refused = |event: &CoreEvent| {
        matches!(event, CoreEvent::McpServersUpdated { servers, .. }
            if servers.iter().any(|(_, status)| matches!(status, McpServerStatus::Error(_))))
    };
    // The refusal of the server can come before or between the other events.
    let mut was_refused = false;
    let unreadable = recv_until(&mut events, |event| {
        was_refused |= is_refused(event);
        is_unreadable(event).is_some()
    })
    .await;
    assert_eq!(is_unreadable(&unreadable), Some(true), "not a missing key");
    let before = recv_until(&mut events, |event| {
        was_refused |= is_refused(event);
        is_configured(event).is_some()
    })
    .await;
    assert_eq!(is_configured(&before), Some(false));
    if !was_refused {
        recv_until(&mut events, is_refused).await;
    }
    assert!(
        mcp_requests.try_recv().is_err(),
        "nothing may be sent without the query"
    );

    answer.send(()).unwrap();

    recv_until(&mut events, |event| {
        matches!(
            event,
            CoreEvent::SecretStoreStatusChanged {
                volatile: false,
                reason: None
            }
        )
    })
    .await;
    recv_until(&mut events, |event| is_unreadable(event) == Some(false)).await;
    recv_until(&mut events, |event| is_configured(event) == Some(true)).await;
    recv_until(&mut events, |event| {
        matches!(
            event,
            CoreEvent::WebSearchKeysUpdated { configured, .. }
                if configured.contains(&WebSearchBackend::Brave)
        )
    })
    .await;
    tokio::time::timeout(TEST_DEADLINE, async {
        loop {
            let request = mcp_requests.recv().await.expect("endpoint is running");
            if request.contains("saved-mcp-token") {
                assert!(
                    request.starts_with("POST /mcp?key=saved-mcp-query HTTP/1.1"),
                    "{request}"
                );
                break;
            }
        }
    })
    .await
    .expect("the MCP server must reconnect with its saved credentials");

    handle.shutdown_and_wait().await;
}

/// Keychain that is there but locked, so that every read fails.
struct LockedKeychain;

impl SecretStore for LockedKeychain {
    fn get(&self, _account: &str) -> CoreResult<Option<SecretKey>> {
        Err(CoreError::SecretStoreUnavailable("locked".into()))
    }

    fn set(&self, _account: &str, _secret: &SecretKey) -> CoreResult<()> {
        Err(CoreError::SecretStoreUnavailable("locked".into()))
    }

    fn delete(&self, _account: &str) -> CoreResult<()> {
        Err(CoreError::SecretStoreUnavailable("locked".into()))
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_key_in_a_locked_keychain_is_reported_as_unreadable_and_not_as_missing() {
    let mut provider = ProviderConfig::for_kind(ProviderKind::OpenAiCompatible);
    provider.display_name = "Locked Provider".to_owned();
    provider.keychain_account = "provider:locked-427".to_owned();
    let empty = Arc::new(MemorySecretStore::new()) as Arc<dyn SecretStore>;
    let locked = Arc::new(LockedKeychain) as Arc<dyn SecretStore>;
    for (secrets, expected) in [(empty, false), (locked, true)] {
        let store = Arc::new(Store::open_in_memory(Arc::clone(&secrets)).unwrap());
        store.upsert_provider_config(&provider).unwrap();
        let (handle, mut events) = ShaleEngine::spawn_on(
            &tokio::runtime::Handle::current(),
            store,
            secrets,
            EngineConfig {
                auto_detect_local: false,
                ..EngineConfig::default()
            },
        );
        let event = recv_until(&mut events, |event| {
            matches!(event, CoreEvent::ProviderKeysUnreadable { .. })
        })
        .await;
        let CoreEvent::ProviderKeysUnreadable { provider_ids } = event else {
            unreachable!("recv_until matched the event");
        };
        assert_eq!(provider_ids.contains(&provider.id), expected);
        handle.shutdown_and_wait().await;
    }
}

/// Keychain that rejects every change while `rejecting` is set.
#[derive(Default)]
struct RejectingKeychain {
    inner: MemorySecretStore,
    rejecting: AtomicBool,
}

impl RejectingKeychain {
    fn check(&self) -> CoreResult<()> {
        if self.rejecting.load(Ordering::SeqCst) {
            return Err(CoreError::SecretStoreUnavailable("prompt dismissed".into()));
        }
        Ok(())
    }
}

impl SecretStore for RejectingKeychain {
    fn get(&self, account: &str) -> CoreResult<Option<SecretKey>> {
        self.inner.get(account)
    }

    fn set(&self, account: &str, secret: &SecretKey) -> CoreResult<()> {
        self.check()?;
        self.inner.set(account, secret)
    }

    fn delete(&self, account: &str) -> CoreResult<()> {
        self.check()?;
        self.inner.delete(account)
    }
}

/// The value of an MCP server that was added while the keychain was out of reach. The name of
/// its entry has an id after `account`.
fn value_added_without_keychain(keychain: &MemorySecretStore, account: &str) -> Option<String> {
    let accounts = keychain.accounts();
    let prefix = format!("{account}:");
    let mut found = accounts.iter().filter(|name| name.starts_with(&prefix));
    let entry = found.next()?;
    assert_eq!(found.next(), None, "{accounts:?}");
    let secret = keychain.get(entry).unwrap();
    secret.map(|secret| secret.expose().to_owned())
}

/// Next notification with one of `titles`.
async fn next_notification(
    events: &mut CoreEventReceiver,
    titles: &[&str],
) -> (NotificationLevel, String, String) {
    let event = recv_until(
        events,
        |event| matches!(event, CoreEvent::Notification { title, .. } if titles.contains(&title.as_str())),
    )
    .await;
    match event {
        CoreEvent::Notification {
            level,
            title,
            message,
        } => (level, title, message),
        _ => unreachable!("recv_until matched a notification"),
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn late_probe_failure_tells_the_user_the_real_reason() {
    let (answer, probe) = std_mpsc::channel::<()>();
    let deferred = DeferredSecretStore::from_probe_fn(Duration::from_millis(20), move || {
        probe.recv().expect("test answers the probe");
        Err(StoreError::SecretStore("prompt dismissed".into()))
    });
    assert!(deferred.wait_status().is_volatile());
    let secrets = Arc::clone(&deferred) as Arc<dyn SecretStore>;
    let store = Arc::new(Store::open_in_memory(Arc::clone(&secrets)).unwrap());
    let (handle, mut events) = ShaleEngine::spawn_on(
        &tokio::runtime::Handle::current(),
        store,
        secrets,
        EngineConfig {
            auto_detect_local: false,
            ..EngineConfig::default()
        },
    );
    handle.follow_secret_store(&deferred);
    answer.send(()).unwrap();

    let (level, _, message) = next_notification(&mut events, &["OS Keychain Unavailable"]).await;
    assert_eq!(level, NotificationLevel::Warning);
    assert!(message.contains("prompt dismissed"), "{message}");
    assert!(!message.contains("will switch"), "{message}");

    handle.shutdown_and_wait().await;
}

/// Saving again with the secret field left blank, as the warning about rejected
/// changes suggests, either writes the secret or reports a failure.
#[tokio::test(flavor = "multi_thread")]
async fn saving_again_reports_success_only_once_the_keychain_has_the_secret() {
    let keychain = Arc::new(RejectingKeychain::default());
    keychain.rejecting.store(true, Ordering::SeqCst);
    let (answer, probe) = std_mpsc::channel::<()>();
    let probed_keychain = Arc::clone(&keychain);
    let deferred = DeferredSecretStore::from_probe_fn(Duration::from_millis(20), move || {
        probe.recv().expect("test answers the probe");
        Ok(probed_keychain as Arc<dyn SecretStore>)
    });
    assert!(deferred.wait_status().is_volatile());

    let secrets = Arc::clone(&deferred) as Arc<dyn SecretStore>;
    let store = Arc::new(Store::open_in_memory(Arc::clone(&secrets)).unwrap());
    let mut provider = ProviderConfig::for_kind(ProviderKind::OpenAiCompatible);
    provider.display_name = "Rejected Provider".to_owned();
    provider.base_url = "http://127.0.0.1:9/v1".to_owned();
    provider.keychain_account = "provider:rejected-401".to_owned();
    let mut server = McpServerConfig {
        id: "docs".to_owned(),
        name: "Docs".to_owned(),
        transport: McpTransport::Http {
            url: "http://127.0.0.1:9/mcp".to_owned(),
            headers: BTreeMap::from([("X-Docs-Token".to_owned(), "typed-token".to_owned())]),
        },
        enabled: false,
        tool_timeout_secs: None,
    };
    // Entered while the keychain was still unavailable.
    store.upsert_provider_config(&provider).unwrap();
    secrets
        .set(&provider.keychain_account, &SecretKey::new("sk-typed"))
        .unwrap();
    store.upsert_mcp_server(&server).unwrap();
    server = server.redacted_for_ui();

    let (handle, mut events) = ShaleEngine::spawn_on(
        &tokio::runtime::Handle::current(),
        store,
        secrets,
        EngineConfig {
            auto_detect_local: false,
            ..EngineConfig::default()
        },
    );
    handle.follow_secret_store(&deferred);
    answer.send(()).unwrap();
    let (level, _, message) = next_notification(&mut events, &["OS Keychain Connected"]).await;
    assert_eq!(level, NotificationLevel::Warning);
    assert!(
        message.contains("mcp:docs:header:X-Docs-Token"),
        "{message}"
    );

    let mcp_titles = ["MCP Server Saved", "MCP Save Failed"];
    let provider_titles = ["Provider Saved", "Keychain Error"];
    let mcp_account = "mcp:docs:header:X-Docs-Token";
    for (rejecting, level) in [
        (true, NotificationLevel::Error),
        (false, NotificationLevel::Success),
    ] {
        keychain.rejecting.store(rejecting, Ordering::SeqCst);
        handle
            .send(AppCommand::SaveMcpServer {
                config: server.clone(),
            })
            .unwrap();
        let saved = next_notification(&mut events, &mcp_titles).await;
        assert_eq!(saved.0, level, "{saved:?}");
        handle
            .send(AppCommand::SaveProviderConfig {
                config: provider.clone(),
            })
            .unwrap();
        let saved = next_notification(&mut events, &provider_titles).await;
        assert_eq!(saved.0, level, "{saved:?}");
        assert!(!saved.2.contains("sk-typed"));

        let stored = keychain.get(&provider.keychain_account).unwrap();
        assert_eq!(
            stored.as_ref().map(SecretKey::expose),
            (!rejecting).then_some("sk-typed")
        );
        assert_eq!(
            value_added_without_keychain(&keychain.inner, mcp_account).as_deref(),
            (!rejecting).then_some("typed-token")
        );
    }

    handle.shutdown_and_wait().await;
}

fn mcp_server(url: &str, headers: &[(&str, &str)]) -> McpServerConfig {
    McpServerConfig {
        id: "docs".to_owned(),
        name: "Docs".to_owned(),
        transport: McpTransport::Http {
            url: url.to_owned(),
            headers: headers
                .iter()
                .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
                .collect(),
        },
        enabled: false,
        tool_timeout_secs: None,
    }
}

/// Issue #367: the save notice says "session only" exactly when a secret of the
/// server is held in memory, wherever in the form that secret was entered.
#[tokio::test(flavor = "multi_thread")]
async fn mcp_save_notice_says_when_a_secret_is_held_for_this_session_only() {
    let secrets = DeferredSecretStore::volatile("no keychain") as Arc<dyn SecretStore>;
    let store = Arc::new(Store::open_in_memory(Arc::clone(&secrets)).unwrap());
    let (handle, mut events) = ShaleEngine::spawn_on(
        &tokio::runtime::Handle::current(),
        store,
        secrets,
        EngineConfig {
            auto_detect_local: false,
            ..EngineConfig::default()
        },
    );

    let plain = "http://127.0.0.1:9/mcp";
    let saved = "MCP Server Saved";
    let session_only = "MCP Server Saved (Session Only)";
    for (case, config, expected) in [
        ("no secret", mcp_server(plain, &[]), saved),
        (
            "blank value that this session never held",
            mcp_server(plain, &[("X-Token", "")]),
            saved,
        ),
        (
            "typed header",
            mcp_server(plain, &[("X-Token", "typed-token")]),
            session_only,
        ),
        (
            "blank value that keeps the typed header",
            mcp_server(plain, &[("X-Token", "")]),
            session_only,
        ),
        ("header removed", mcp_server(plain, &[]), saved),
        (
            "secret in the URL",
            mcp_server("http://127.0.0.1:9/mcp?api_key=typed-query", &[]),
            session_only,
        ),
    ] {
        handle.send(AppCommand::SaveMcpServer { config }).unwrap();
        let (level, title, message) =
            next_notification(&mut events, &[saved, session_only, "MCP Save Failed"]).await;
        assert_eq!(title, expected, "{case}");
        assert_eq!(message.contains("lost on restart"), title == session_only);
        assert_eq!(level == NotificationLevel::Warning, title == session_only);
        assert!(!message.contains("typed-"), "{message}");
    }

    handle.shutdown_and_wait().await;
}

/// After a rejected save the settings list must show what is stored. Otherwise the
/// next edit offers to keep a secret that was never saved.
#[tokio::test(flavor = "multi_thread")]
async fn rejected_mcp_save_restores_the_stored_servers_and_asks_for_the_secret_again() {
    let keychain = Arc::new(RejectingKeychain::default());
    let secrets = Arc::clone(&keychain) as Arc<dyn SecretStore>;
    let store = Arc::new(Store::open_in_memory(Arc::clone(&secrets)).unwrap());
    let (handle, mut events) = ShaleEngine::spawn_on(
        &tokio::runtime::Handle::current(),
        store,
        secrets,
        EngineConfig {
            auto_detect_local: false,
            ..EngineConfig::default()
        },
    );

    // The stored server has no header yet.
    handle
        .send(AppCommand::SaveMcpServer {
            config: mcp_server("http://127.0.0.1:9/mcp", &[]),
        })
        .unwrap();
    next_notification(&mut events, &["MCP Server Saved"]).await;

    keychain.rejecting.store(true, Ordering::SeqCst);
    handle
        .send(AppCommand::SaveMcpServer {
            config: mcp_server("http://127.0.0.1:9/mcp", &[("X-Token", "typed-token")]),
        })
        .unwrap();
    let mut listed_servers = None;
    let failure = recv_until(&mut events, |event| {
        if let CoreEvent::McpServersUpdated { servers, .. } = event {
            listed_servers = Some(servers.clone());
        }
        matches!(event, CoreEvent::Notification { title, .. } if title == "MCP Save Failed")
    })
    .await;
    assert_eq!(
        listed_servers,
        Some(vec![(
            mcp_server("http://127.0.0.1:9/mcp", &[]),
            McpServerStatus::Disconnected
        )])
    );
    let CoreEvent::Notification { message, .. } = failure else {
        unreachable!("recv_until matched a notification");
    };
    assert!(message.contains("including any secret values"), "{message}");
    assert!(!message.contains("typed-token"), "{message}");

    handle.shutdown_and_wait().await;
}

/// Issue #367: a notice that calls a key "session only" must also say that the key
/// replaces the stored one if the keychain answers late, because it does.
#[tokio::test(flavor = "multi_thread")]
async fn session_only_notices_announce_that_a_late_keychain_gets_the_changes() {
    let account = "provider:late-replace-367";
    let mcp_account = "mcp:docs:header:X-Token";
    let keychain = Arc::new(MemorySecretStore::new());
    for account in [account, mcp_account] {
        keychain.set(account, &SecretKey::new("old")).unwrap();
    }
    let (answer, probe) = std_mpsc::channel::<()>();
    let probed_keychain = Arc::clone(&keychain);
    let deferred = DeferredSecretStore::from_probe_fn(Duration::from_millis(20), move || {
        probe.recv().expect("test answers the probe");
        Ok(probed_keychain as Arc<dyn SecretStore>)
    });
    let startup_warning = deferred.wait_status().warning_message().unwrap();
    assert!(
        startup_warning.contains("will replace what is stored there"),
        "{startup_warning}"
    );

    let secrets = Arc::clone(&deferred) as Arc<dyn SecretStore>;
    let store = Arc::new(Store::open_in_memory(Arc::clone(&secrets)).unwrap());
    let (handle, mut events) = ShaleEngine::spawn_on(
        &tokio::runtime::Handle::current(),
        store,
        secrets,
        EngineConfig {
            auto_detect_local: false,
            ..EngineConfig::default()
        },
    );
    handle.follow_secret_store(&deferred);

    let save_key = |key: &str| AppCommand::SaveApiKey {
        provider_id: None,
        provider: ProviderKind::OpenAi,
        account: account.to_owned(),
        api_key: SecretKey::new(key),
    };
    let key_titles = [
        "API Key Saved",
        "API Key Saved (Session Only)",
        "Keychain Error",
    ];
    handle.send(save_key("typed")).unwrap();
    let key_notice = next_notification(&mut events, &key_titles).await;
    handle
        .send(AppCommand::SaveMcpServer {
            config: mcp_server("http://127.0.0.1:9/mcp", &[("X-Token", "typed")]),
        })
        .unwrap();
    let mcp_notice = next_notification(
        &mut events,
        &["MCP Server Saved", "MCP Server Saved (Session Only)"],
    )
    .await;
    handle
        .send(AppCommand::SaveWebSearchKey {
            backend: WebSearchBackend::Brave,
            api_key: SecretKey::new("typed"),
        })
        .unwrap();
    let search_key_notice = next_notification(&mut events, &key_titles).await;
    // Search keys cannot be set through the environment.
    assert!(
        !search_key_notice.2.contains("environment variable"),
        "{}",
        search_key_notice.2
    );
    for (level, title, message) in [key_notice, mcp_notice, search_key_notice] {
        assert_eq!(level, NotificationLevel::Warning);
        assert!(title.ends_with("(Session Only)"), "{title}");
        assert!(message.contains("lost on restart"), "{message}");
        assert!(message.contains(late_keychain_note!()), "{message}");
        assert!(!message.contains("typed"), "{message}");
    }
    assert_eq!(keychain.get(account).unwrap().unwrap().expose(), "old");

    answer.send(()).unwrap();
    next_notification(&mut events, &["OS Keychain Connected"]).await;
    assert_eq!(keychain.get(account).unwrap().unwrap().expose(), "typed");
    assert_eq!(
        value_added_without_keychain(&keychain, mcp_account).as_deref(),
        Some("typed")
    );

    // From now on a save is persistent, and the notice says so.
    handle.send(save_key("typed again")).unwrap();
    let (level, title, _) = next_notification(&mut events, &key_titles).await;
    assert_eq!(
        (level, title.as_str()),
        (NotificationLevel::Success, "API Key Saved")
    );
    assert_eq!(
        keychain.get(account).unwrap().unwrap().expose(),
        "typed again"
    );

    handle.shutdown_and_wait().await;
}

/// Settings changes its lists before the keychain has answered, so a refusal must
/// bring back what is really stored.
#[tokio::test(flavor = "multi_thread")]
async fn refused_keychain_changes_send_the_stored_state_again() {
    let keychain = Arc::new(RejectingKeychain::default());
    let secrets = Arc::clone(&keychain) as Arc<dyn SecretStore>;
    let store = Arc::new(Store::open_in_memory(Arc::clone(&secrets)).unwrap());
    let mut provider = ProviderConfig::for_kind(ProviderKind::OpenAiCompatible);
    provider.display_name = "Refused Provider".to_owned();
    provider.base_url = "http://127.0.0.1:9/v1".to_owned();
    provider.keychain_account = "provider:refused-367".to_owned();
    store.upsert_provider_config(&provider).unwrap();
    let (handle, mut events) = ShaleEngine::spawn_on(
        &tokio::runtime::Handle::current(),
        store,
        secrets,
        EngineConfig {
            auto_detect_local: false,
            ..EngineConfig::default()
        },
    );
    let config = mcp_server("http://127.0.0.1:9/mcp", &[("X-Token", "saved-token")]);
    handle
        .send(AppCommand::SaveMcpServer {
            config: config.clone(),
        })
        .unwrap();
    next_notification(&mut events, &["MCP Server Saved"]).await;

    // A refused removal keeps the server listed.
    keychain.rejecting.store(true, Ordering::SeqCst);
    handle
        .send(AppCommand::DeleteMcpServer {
            server_id: config.id.clone(),
        })
        .unwrap();
    let mut listed = None;
    recv_until(&mut events, |event| {
        if let CoreEvent::McpServersUpdated { servers, .. } = event {
            listed = Some(
                servers
                    .iter()
                    .map(|(c, _)| c.id.clone())
                    .collect::<Vec<_>>(),
            );
        }
        matches!(event, CoreEvent::Notification { title, .. } if title == "MCP Delete Failed")
    })
    .await;
    assert_eq!(listed, Some(vec![config.id]));

    // A refused key does not leave the provider shown as configured.
    handle
        .send(AppCommand::SaveApiKey {
            provider_id: Some(provider.id),
            provider: provider.kind,
            account: provider.keychain_account.clone(),
            api_key: SecretKey::new("sk-refused"),
        })
        .unwrap();
    let mut configured = None;
    let failure = recv_until(&mut events, |event| {
        if let CoreEvent::ProvidersUpdated {
            configured_provider_ids,
            ..
        } = event
        {
            configured = Some(configured_provider_ids.contains(&provider.id));
        }
        matches!(event, CoreEvent::Notification { title, .. } if title == "Keychain Error")
    })
    .await;
    assert_eq!(configured, Some(false));
    let CoreEvent::Notification { message, .. } = failure else {
        unreachable!("recv_until matched a notification");
    };
    assert!(message.contains("Enter the key again"), "{message}");
    assert!(!message.contains("sk-refused"), "{message}");

    handle.shutdown_and_wait().await;
}

/// Keychain without a default keyring, whose user declines to create one.
#[derive(Default)]
struct DeclinedKeychain(MemorySecretStore);

impl SecretStore for DeclinedKeychain {
    fn get(&self, account: &str) -> CoreResult<Option<SecretKey>> {
        self.0.get(account)
    }

    fn set(&self, _account: &str, _secret: &SecretKey) -> CoreResult<()> {
        Err(CoreError::SecretStorageDeclined("prompt dismissed".into()))
    }

    fn delete(&self, account: &str) -> CoreResult<()> {
        self.0.delete(account)
    }
}

/// A secret that is only in memory must never be announced as simply "saved".
#[tokio::test(flavor = "multi_thread")]
async fn secrets_kept_for_the_session_are_announced_as_such() {
    let secrets = DeferredSecretStore::from_probe_fn(TEST_DEADLINE, || {
        Ok(Arc::new(DeclinedKeychain::default()) as Arc<dyn SecretStore>)
    }) as Arc<dyn SecretStore>;
    let store = Arc::new(Store::open_in_memory(Arc::clone(&secrets)).unwrap());
    let mut provider = ProviderConfig::for_kind(ProviderKind::OpenAiCompatible);
    provider.display_name = "Declined Provider".to_owned();
    provider.base_url = "http://127.0.0.1:9/v1".to_owned();
    provider.keychain_account = "provider:declined".to_owned();
    store.upsert_provider_config(&provider).unwrap();

    let (handle, mut events) = ShaleEngine::spawn_on(
        &tokio::runtime::Handle::current(),
        store,
        Arc::clone(&secrets),
        EngineConfig {
            auto_detect_local: false,
            ..EngineConfig::default()
        },
    );
    let commands = [
        (
            AppCommand::SaveApiKey {
                provider_id: Some(provider.id),
                provider: provider.kind,
                account: provider.keychain_account.clone(),
                api_key: SecretKey::new("sk-typed"),
            },
            ["API Key Saved", "API Key Saved (Session Only)"],
        ),
        (
            AppCommand::SaveProviderConfig {
                config: provider.clone(),
            },
            ["Provider Saved", "Provider Saved (Session Only)"],
        ),
        (
            AppCommand::SaveMcpServer {
                config: McpServerConfig {
                    id: "docs".to_owned(),
                    name: "Docs".to_owned(),
                    transport: McpTransport::Http {
                        url: "http://127.0.0.1:9/mcp".to_owned(),
                        headers: BTreeMap::from([(
                            "X-Docs-Token".to_owned(),
                            "typed-token".to_owned(),
                        )]),
                    },
                    enabled: false,
                    tool_timeout_secs: None,
                },
            },
            ["MCP Server Saved", "MCP Server Saved (Session Only)"],
        ),
    ];
    for (command, titles) in commands {
        handle.send(command).unwrap();
        let (level, title, message) = next_notification(&mut events, &titles).await;
        assert_eq!(
            (level, title.as_str()),
            (NotificationLevel::Warning, titles[1])
        );
        assert!(message.contains("lost on restart"), "{message}");
        assert!(!message.contains("typed"), "{message}");
        // The keychain is in use, so it is not called unavailable.
        assert!(message.contains("no default keyring"), "{message}");
        assert!(!message.contains("unavailable"), "{message}");
    }

    // A search key is announced and listed in the same way.
    let backend = shale_core::WebSearchBackend::Brave;
    handle
        .send(AppCommand::SaveWebSearchKey {
            backend,
            api_key: SecretKey::new("brave-typed"),
        })
        .unwrap();
    recv_until(&mut events, |event| {
        matches!(
            event,
            CoreEvent::WebSearchKeysUpdated { configured, session_only }
                if configured.contains(&backend) && session_only.contains(&backend)
        )
    })
    .await;
    let titles = ["API Key Saved", "API Key Saved (Session Only)"];
    let (_, title, message) = next_notification(&mut events, &titles).await;
    assert_eq!(title, titles[1]);
    assert!(message.contains("no default keyring"), "{message}");
    assert_eq!(
        secrets
            .get(&provider.keychain_account)
            .unwrap()
            .as_ref()
            .map(SecretKey::expose),
        Some("sk-typed")
    );

    handle.shutdown_and_wait().await;
}

/// Keychain without a default keyring. The prompt to create one stays open until
/// `answered` is set, and is declined while `accepting` is not.
struct PromptingKeychain {
    inner: MemorySecretStore,
    answered: AtomicBool,
    accepting: AtomicBool,
    prompts: AtomicUsize,
}

impl SecretStore for PromptingKeychain {
    fn get(&self, account: &str) -> CoreResult<Option<SecretKey>> {
        self.inner.get(account)
    }

    fn set(&self, account: &str, secret: &SecretKey) -> CoreResult<()> {
        self.prompts.fetch_add(1, Ordering::SeqCst);
        while !self.answered.load(Ordering::SeqCst) {
            std::thread::sleep(Duration::from_millis(2));
        }
        if !self.accepting.load(Ordering::SeqCst) {
            return Err(CoreError::SecretStorageDeclined("prompt dismissed".into()));
        }
        self.inner.set(account, secret)
    }

    fn delete(&self, account: &str) -> CoreResult<()> {
        self.inner.delete(account)
    }

    fn stores_new_secrets_without_prompt(&self) -> bool {
        self.accepting.load(Ordering::SeqCst)
    }
}

/// **Save** with a typed key sends the key and the settings as two commands. They
/// must not both ask to create a keyring, and Settings must learn where the key is.
#[tokio::test(flavor = "multi_thread")]
async fn typing_a_declined_key_again_asks_once_and_settings_learn_where_it_is() {
    let keychain = Arc::new(PromptingKeychain {
        inner: MemorySecretStore::new(),
        answered: AtomicBool::new(true),
        accepting: AtomicBool::new(false),
        prompts: AtomicUsize::new(0),
    });
    let probed = Arc::clone(&keychain);
    let secrets =
        DeferredSecretStore::from_probe_fn(
            TEST_DEADLINE,
            move || Ok(probed as Arc<dyn SecretStore>),
        ) as Arc<dyn SecretStore>;
    let store = Arc::new(Store::open_in_memory(Arc::clone(&secrets)).unwrap());
    let mut provider = ProviderConfig::for_kind(ProviderKind::OpenAiCompatible);
    provider.display_name = "Declined Provider".to_owned();
    provider.base_url = "http://127.0.0.1:9/v1".to_owned();
    provider.keychain_account = "provider:declined-again".to_owned();
    store.upsert_provider_config(&provider).unwrap();
    secrets
        .set(&provider.keychain_account, &SecretKey::new("sk-first"))
        .unwrap();
    assert_eq!(keychain.prompts.load(Ordering::SeqCst), 1);

    let (handle, mut events) = ShaleEngine::spawn_on(
        &tokio::runtime::Handle::current(),
        store,
        Arc::clone(&secrets),
        EngineConfig {
            auto_detect_local: false,
            ..EngineConfig::default()
        },
    );
    let lists_key_as_session_only = |event: &CoreEvent, expected: bool| {
        matches!(
            event,
            CoreEvent::ProvidersUpdated {
                configured_provider_ids,
                session_only_provider_ids,
                ..
            } if configured_provider_ids.contains(&provider.id)
                && session_only_provider_ids.contains(&provider.id) == expected
        )
    };

    keychain.answered.store(false, Ordering::SeqCst);
    handle
        .send(AppCommand::SaveApiKey {
            provider_id: Some(provider.id),
            provider: provider.kind,
            account: provider.keychain_account.clone(),
            api_key: SecretKey::new("sk-second"),
        })
        .unwrap();
    handle
        .send(AppCommand::SaveProviderConfig {
            config: provider.clone(),
        })
        .unwrap();
    // The settings are saved while the prompt for the key is still open.
    recv_until(&mut events, |event| lists_key_as_session_only(event, true)).await;
    let (level, _, _) = next_notification(&mut events, &["Provider Saved"]).await;
    assert_eq!(level, NotificationLevel::Success);
    keychain.answered.store(true, Ordering::SeqCst);
    next_notification(&mut events, &["API Key Saved (Session Only)"]).await;
    assert_eq!(keychain.prompts.load(Ordering::SeqCst), 2);

    // Agreeing to a keyring for an MCP secret also saves the provider key.
    keychain.accepting.store(true, Ordering::SeqCst);
    handle
        .send(AppCommand::SaveMcpServer {
            config: McpServerConfig {
                id: "docs".to_owned(),
                name: "Docs".to_owned(),
                transport: McpTransport::Http {
                    url: "http://127.0.0.1:9/mcp".to_owned(),
                    headers: BTreeMap::from([(
                        "X-Docs-Token".to_owned(),
                        "typed-token".to_owned(),
                    )]),
                },
                enabled: false,
                tool_timeout_secs: None,
            },
        })
        .unwrap();
    recv_until(&mut events, |event| lists_key_as_session_only(event, false)).await;
    assert_eq!(
        keychain
            .get(&provider.keychain_account)
            .unwrap()
            .as_ref()
            .map(SecretKey::expose),
        Some("sk-second")
    );

    handle.shutdown_and_wait().await;
}

/// Deleting an MCP server can also save a declined provider key, so Settings must
/// learn that the key is in the keychain now.
#[tokio::test(flavor = "multi_thread")]
async fn deleting_an_mcp_server_updates_where_a_declined_provider_key_is() {
    let keychain = Arc::new(PromptingKeychain {
        inner: MemorySecretStore::new(),
        answered: AtomicBool::new(true),
        accepting: AtomicBool::new(false),
        prompts: AtomicUsize::new(0),
    });
    let probed = Arc::clone(&keychain);
    let secrets =
        DeferredSecretStore::from_probe_fn(
            TEST_DEADLINE,
            move || Ok(probed as Arc<dyn SecretStore>),
        ) as Arc<dyn SecretStore>;
    let store = Arc::new(Store::open_in_memory(Arc::clone(&secrets)).unwrap());
    let mut provider = ProviderConfig::for_kind(ProviderKind::OpenAiCompatible);
    provider.base_url = "http://127.0.0.1:9/v1".to_owned();
    provider.keychain_account = "provider:declined-delete".to_owned();
    store.upsert_provider_config(&provider).unwrap();
    store
        .upsert_mcp_server(&McpServerConfig {
            id: "docs".to_owned(),
            name: "Docs".to_owned(),
            transport: McpTransport::Http {
                url: "http://127.0.0.1:9/mcp".to_owned(),
                headers: BTreeMap::from([("X-Docs-Token".to_owned(), "typed-token".to_owned())]),
            },
            enabled: false,
            tool_timeout_secs: None,
        })
        .unwrap();

    let (handle, mut events) = ShaleEngine::spawn_on(
        &tokio::runtime::Handle::current(),
        store,
        Arc::clone(&secrets),
        EngineConfig {
            auto_detect_local: false,
            ..EngineConfig::default()
        },
    );
    let lists_key_as_session_only = |event: &CoreEvent, expected: bool| {
        matches!(
            event,
            CoreEvent::ProvidersUpdated {
                configured_provider_ids,
                session_only_provider_ids,
                ..
            } if configured_provider_ids.contains(&provider.id)
                && session_only_provider_ids.contains(&provider.id) == expected
        )
    };
    handle
        .send(AppCommand::SaveApiKey {
            provider_id: Some(provider.id),
            provider: provider.kind,
            account: provider.keychain_account.clone(),
            api_key: SecretKey::new("sk-typed"),
        })
        .unwrap();
    recv_until(&mut events, |event| lists_key_as_session_only(event, true)).await;

    keychain.accepting.store(true, Ordering::SeqCst);
    handle
        .send(AppCommand::DeleteMcpServer {
            server_id: "docs".to_owned(),
        })
        .unwrap();
    recv_until(&mut events, |event| lists_key_as_session_only(event, false)).await;
    assert_eq!(
        keychain
            .get(&provider.keychain_account)
            .unwrap()
            .as_ref()
            .map(SecretKey::expose),
        Some("sk-typed")
    );

    handle.shutdown_and_wait().await;
}
