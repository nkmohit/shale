//! Engine-level OAuth sign-in for remote MCP servers (#473), against the mock
//! authorization server from `shale-mcp`. No real browser is opened.

#![allow(clippy::expect_used, clippy::unwrap_used)]

#[path = "../../shale-mcp/tests/support/http_server.rs"]
mod http_server;
#[path = "../../shale-mcp/tests/support/tools.rs"]
mod tools;

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use http_server::TestHttpServer;
use shale_app::{BrowserOpener, EngineConfig, ShaleEngine};
use shale_core::{
    AppCommand, CoreEvent, McpAuthStatus, McpOAuthIndex, McpOAuthIndexStore, McpServerConfig,
    McpServerStatus, McpTransport, SecretStore,
};
use shale_store::secrets::DeferredSecretStore;
use shale_store::{MemorySecretStore, Store};

async fn wait_for(
    rx: &mut shale_app::CoreEventReceiver,
    mut found: impl FnMut(&CoreEvent) -> bool,
) {
    tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            let event = rx.recv().await.expect("engine stopped");
            let shown = format!("{event:?}");
            assert!(!shown.contains("access-token"), "token in event: {shown}");
            assert!(!shown.contains("refresh-token"), "token in event: {shown}");
            if found(&event) {
                return;
            }
        }
    })
    .await
    .expect("expected event did not arrive");
}

fn auth_is(event: &CoreEvent, matches: impl Fn(&McpAuthStatus) -> bool) -> bool {
    matches!(event, CoreEvent::McpAuthUpdated { servers }
        if servers.iter().any(|s| s.status.as_ref().is_some_and(&matches)))
}

#[tokio::test(flavor = "multi_thread")]
async fn sign_in_command_connects_and_tokens_stay_out_of_sqlite() {
    let dir = tempfile::tempdir().unwrap();
    let server = TestHttpServer::start_oauth(dir.path().to_path_buf()).await;
    let database = dir.path().join("shale.db");
    let secrets = Arc::new(MemorySecretStore::new());
    let store = Arc::new(Store::open(&database, secrets.clone()).unwrap());
    let runtime = tokio::runtime::Handle::current();
    let config = config_with_browser();
    let (handle, mut rx) = ShaleEngine::spawn_on(&runtime, store, secrets.clone(), config);

    handle
        .send(AppCommand::SaveMcpServer {
            config: remote_server(server.url()),
        })
        .unwrap();
    wait_for(&mut rx, |event| {
        auth_is(event, |s| *s == McpAuthStatus::SignInRequired)
    })
    .await;

    handle
        .send(AppCommand::SignInMcpServer {
            server_id: "remote".into(),
        })
        .unwrap();
    wait_for(&mut rx, |event| {
        matches!(event, CoreEvent::McpServersUpdated { servers, .. }
            if matches!(servers[..], [(_, McpServerStatus::Connected { .. })]))
    })
    .await;
    let has_tokens = |secrets: &MemorySecretStore| {
        secrets
            .accounts()
            .iter()
            .any(|account| account.starts_with("mcp:remote:oauth:tokens:"))
    };
    assert!(has_tokens(&secrets));
    for entry in std::fs::read_dir(dir.path()).unwrap() {
        let path = entry.unwrap().path();
        // The lock file is always empty, and Windows refuses to read it while the engine runs.
        if path
            .extension()
            .is_some_and(|extension| extension == "lock")
        {
            continue;
        }
        let bytes = std::fs::read(path).unwrap();
        for needle in [&b"access-token"[..], b"refresh-token", b"dcr-client"] {
            assert!(!bytes.windows(needle.len()).any(|w| w == needle));
        }
    }

    handle
        .send(AppCommand::SignOutMcpServer {
            server_id: "remote".into(),
        })
        .unwrap();
    wait_for(&mut rx, |event| {
        auth_is(event, |s| *s == McpAuthStatus::SignInRequired)
    })
    .await;
    assert!(!has_tokens(&secrets));

    handle
        .send(AppCommand::DeleteMcpServer {
            server_id: "remote".into(),
        })
        .unwrap();
    wait_for(
        &mut rx,
        |event| matches!(event, CoreEvent::McpServersUpdated { servers, .. } if servers.is_empty()),
    )
    .await;
    assert_eq!(secrets.accounts(), Vec::<String>::new());
    handle.shutdown_and_wait().await;
}

fn remote_server(url: String) -> McpServerConfig {
    McpServerConfig {
        id: "remote".into(),
        name: "Remote".into(),
        transport: McpTransport::Http {
            url,
            headers: BTreeMap::new(),
        },
        enabled: true,
        tool_timeout_secs: None,
    }
}

/// Config whose browser signs in by itself, without leaving loopback.
fn config_with_browser() -> EngineConfig {
    let runtime = tokio::runtime::Handle::current();
    EngineConfig {
        auto_detect_local: false,
        browser_opener: BrowserOpener::new(move |url| {
            let url = url.to_owned();
            runtime.spawn(async move {
                let client = reqwest::Client::builder().no_proxy().build().unwrap();
                client.get(url).send().await
            });
            Ok(())
        }),
        ..EngineConfig::default()
    }
}

/// Signs in once with a keychain that answers in time, then ends that session.
async fn sign_in_once(server: &TestHttpServer, database: &Path, keychain: &Arc<MemorySecretStore>) {
    let store = Arc::new(Store::open(database, keychain.clone()).unwrap());
    let runtime = tokio::runtime::Handle::current();
    let (handle, mut rx) =
        ShaleEngine::spawn_on(&runtime, store, keychain.clone(), config_with_browser());
    handle
        .send(AppCommand::SaveMcpServer {
            config: remote_server(server.url()),
        })
        .unwrap();
    wait_for(&mut rx, |event| {
        auth_is(event, |s| *s == McpAuthStatus::SignInRequired)
    })
    .await;
    handle
        .send(AppCommand::SignInMcpServer {
            server_id: "remote".into(),
        })
        .unwrap();
    wait_for(&mut rx, is_connected).await;
    handle.shutdown_and_wait().await;
    assert_eq!(keychain.accounts().len(), 2, "{:?}", keychain.accounts());
}

fn is_connected(event: &CoreEvent) -> bool {
    matches!(event, CoreEvent::McpServersUpdated { servers, .. }
        if matches!(servers[..], [(_, McpServerStatus::Connected { .. })]))
}

/// A keychain that answers only after its timeout, when the sender is used.
fn late_keychain(
    keychain: &Arc<MemorySecretStore>,
) -> (std::sync::mpsc::Sender<()>, Arc<DeferredSecretStore>) {
    let (answer, probe) = std::sync::mpsc::channel::<()>();
    let keychain = Arc::clone(keychain);
    let deferred = DeferredSecretStore::from_probe_fn(Duration::from_millis(20), move || {
        probe.recv().expect("test answers the probe");
        Ok(keychain as Arc<dyn SecretStore>)
    });
    (answer, deferred)
}

#[tokio::test(flavor = "multi_thread")]
async fn late_keychain_brings_a_stored_sign_in_back() {
    let dir = tempfile::tempdir().unwrap();
    let server = TestHttpServer::start_oauth(dir.path().to_path_buf()).await;
    let database = dir.path().join("shale.db");
    let keychain = Arc::new(MemorySecretStore::new());
    sign_in_once(&server, &database, &keychain).await;

    let (answer, deferred) = late_keychain(&keychain);
    let store = Arc::new(Store::open(&database, deferred.clone()).unwrap());
    let runtime = tokio::runtime::Handle::current();
    let (handle, mut rx) =
        ShaleEngine::spawn_on(&runtime, store, deferred.clone(), config_with_browser());
    handle.follow_secret_store(&deferred);
    wait_for(&mut rx, |event| {
        auth_is(event, |s| *s == McpAuthStatus::SignInRequired)
    })
    .await;

    answer.send(()).unwrap();
    wait_for(&mut rx, is_connected).await;
    assert_eq!(
        http_server::locked(&server.oauth().authorize_requests).len(),
        1,
        "nobody had to sign in again"
    );
    handle.shutdown_and_wait().await;
    assert_eq!(keychain.accounts().len(), 2, "{:?}", keychain.accounts());
}

#[tokio::test(flavor = "multi_thread")]
async fn server_deleted_before_a_late_keychain_answers_leaves_nothing_in_it() {
    let dir = tempfile::tempdir().unwrap();
    let server = TestHttpServer::start_oauth(dir.path().to_path_buf()).await;
    let database = dir.path().join("shale.db");
    let keychain = Arc::new(MemorySecretStore::new());
    sign_in_once(&server, &database, &keychain).await;

    let (answer, deferred) = late_keychain(&keychain);
    let store = Arc::new(Store::open(&database, deferred.clone()).unwrap());
    let runtime = tokio::runtime::Handle::current();
    let (handle, mut rx) = ShaleEngine::spawn_on(
        &runtime,
        Arc::clone(&store),
        deferred.clone(),
        config_with_browser(),
    );
    handle.follow_secret_store(&deferred);
    wait_for(&mut rx, |event| {
        auth_is(event, |s| *s == McpAuthStatus::SignInRequired)
    })
    .await;
    // Saving the client ID must not forget which entries exist.
    handle
        .send(AppCommand::SetMcpOAuthClientId {
            server_id: "remote".into(),
            client_id: Some("my-client".into()),
        })
        .unwrap();
    handle
        .send(AppCommand::DeleteMcpServer {
            server_id: "remote".into(),
        })
        .unwrap();
    wait_for(
        &mut rx,
        |event| matches!(event, CoreEvent::McpServersUpdated { servers, .. } if servers.is_empty()),
    )
    .await;
    assert_eq!(
        store.load_mcp_oauth_index("remote").unwrap(),
        McpOAuthIndex::default()
    );
    assert_eq!(keychain.accounts().len(), 2, "not reachable yet");

    answer.send(()).unwrap();
    wait_for(
        &mut rx,
        |event| matches!(event, CoreEvent::SecretStoreStatusChanged { volatile, .. } if !volatile),
    )
    .await;
    assert_eq!(keychain.accounts(), Vec::<String>::new());
    handle.shutdown_and_wait().await;
}
