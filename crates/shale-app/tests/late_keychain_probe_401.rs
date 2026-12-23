//! Regression test for Issue #401: when the OS keychain probe answers after its
//! timeout, the engine announces the new backend and reloads the provider and
//! MCP credentials that looked missing until then.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, mpsc as std_mpsc};
use std::time::Duration;

use shale_app::{EngineConfig, ShaleEngine};
use shale_core::{
    AppCommand, CoreError, CoreEvent, CoreResult, McpServerConfig, McpTransport, NotificationLevel,
    ProviderConfig, ProviderKind, SecretKey, SecretStore,
};
use shale_store::secrets::DeferredSecretStore;
use shale_store::{MemorySecretStore, Store, StoreError};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::TcpListener;
use tokio::sync::mpsc;

const TEST_DEADLINE: Duration = Duration::from_secs(20);

async fn recv_until(
    rx: &mut mpsc::UnboundedReceiver<CoreEvent>,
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
    let before = recv_until(&mut events, |event| is_configured(event).is_some()).await;
    assert_eq!(is_configured(&before), Some(false));
    let first_request = tokio::time::timeout(TEST_DEADLINE, mcp_requests.recv())
        .await
        .unwrap()
        .unwrap();
    assert!(!first_request.contains("saved-mcp-token"));
    assert!(
        first_request.starts_with("POST /mcp HTTP/1.1"),
        "the marker of an unreadable query must not be sent: {first_request}"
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
    recv_until(&mut events, |event| is_configured(event) == Some(true)).await;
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

/// Next notification with one of `titles`.
async fn next_notification(
    events: &mut mpsc::UnboundedReceiver<CoreEvent>,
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

        for (account, typed) in [
            (mcp_account, "typed-token"),
            (provider.keychain_account.as_str(), "sk-typed"),
        ] {
            let stored = keychain.get(account).unwrap();
            assert_eq!(
                stored.as_ref().map(SecretKey::expose),
                (!rejecting).then_some(typed),
                "{account}"
            );
        }
    }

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
    }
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
