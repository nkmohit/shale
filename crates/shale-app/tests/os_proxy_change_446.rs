//! Regression test for issue #446: a proxy change in the OS network settings
//! reaches a provider that was already used, without a restart.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use shale_app::{EngineConfig, EngineHandle, ShaleEngine};
use shale_core::{AppCommand, CoreEvent, ProviderConfig, ProviderKind, SecretKey, SecretStore};
use shale_net::{OsProxySettings, install_os_proxy_reader};
use shale_store::{MemorySecretStore, Store};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;

/// Set in the re-executed test process, which has no proxy variables.
const CHILD_ENV: &str = "SHALE_TEST_OS_PROXY_CHANGE";
const API_KEY: &str = "sk-os-proxy-secret";
const WAIT: Duration = Duration::from_secs(10);

/// Stands in for the OS network settings. The real ones are never read.
static OS_PROXY: Mutex<Option<OsProxySettings>> = Mutex::new(None);

fn set_os_proxy(proxy: &RecordingProxy) {
    let settings = OsProxySettings::new(None, Some(&proxy.address), [""; 0], false);
    *OS_PROXY.lock().expect("OS proxy") = Some(settings.expect("usable proxy"));
}

/// Refuses every request with `502` and records what the client sent.
struct RecordingProxy {
    address: String,
    heads: Arc<Mutex<Vec<String>>>,
}

impl RecordingProxy {
    async fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind proxy");
        let address = listener.local_addr().expect("proxy addr").to_string();
        let heads = Arc::new(Mutex::new(Vec::new()));
        let recorded = Arc::clone(&heads);
        tokio::spawn(async move {
            while let Ok((socket, _)) = listener.accept().await {
                let mut socket = BufReader::new(socket);
                let mut head = String::new();
                while socket.read_line(&mut head).await.is_ok_and(|read| read > 2) {}
                recorded.lock().expect("heads").push(head);
                let _ = socket
                    .write_all(b"HTTP/1.1 502 Bad Gateway\r\ncontent-length: 0\r\n\r\n")
                    .await;
            }
        });
        Self { address, heads }
    }

    fn requests(&self) -> usize {
        self.heads.lock().expect("heads").len()
    }

    async fn wait_for_more_than(&self, requests: usize) {
        tokio::time::timeout(WAIT, async {
            while self.requests() <= requests {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the request did not reach the current OS proxy");
    }
}

fn refresh_models(handle: &EngineHandle, config: &ProviderConfig) {
    handle
        .send(AppCommand::RefreshModels {
            provider_id: Some(config.id),
            provider: config.kind,
        })
        .expect("send RefreshModels");
}

#[tokio::test]
async fn a_used_provider_follows_a_changed_os_proxy() {
    let mut child = tokio::process::Command::new(std::env::current_exe().expect("test binary"));
    child
        .args(["--exact", "changed_os_proxy_child", "--nocapture"])
        .env(CHILD_ENV, "1")
        .kill_on_drop(true);
    // Any of these would take precedence over the OS settings.
    for name in ["http_proxy", "https_proxy", "all_proxy", "no_proxy"] {
        child.env_remove(name).env_remove(name.to_uppercase());
    }
    child.env_remove("REQUEST_METHOD");
    let output = child.output().await.expect("run child");
    assert!(
        output.status.success(),
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

/// Child-process body; does nothing in a normal test run.
#[tokio::test]
async fn changed_os_proxy_child() {
    if std::env::var_os(CHILD_ENV).is_none() {
        return;
    }
    let first = RecordingProxy::start().await;
    let second = RecordingProxy::start().await;
    set_os_proxy(&first);
    assert!(install_os_proxy_reader(|| OS_PROXY
        .lock()
        .expect("OS proxy")
        .clone()));

    let secrets: Arc<dyn SecretStore> = Arc::new(MemorySecretStore::new());
    let store = Arc::new(Store::open_in_memory(Arc::clone(&secrets)).expect("open store"));
    // A public address, so no name is looked up. Only the fake proxies are
    // dialed, and they never forward anything.
    let mut config = ProviderConfig::for_kind(ProviderKind::OpenAiCompatible);
    config.base_url = "https://93.184.216.34/v1".to_owned();
    store.upsert_provider_config(&config).expect("save config");
    secrets
        .set(&config.keychain_account, &SecretKey::new(API_KEY))
        .expect("save key");
    let (handle, mut events) = ShaleEngine::spawn_on(
        &tokio::runtime::Handle::current(),
        store,
        secrets,
        EngineConfig {
            auto_detect_local: false,
            ..EngineConfig::default()
        },
    );
    tokio::time::timeout(WAIT, async {
        while !matches!(
            events.recv().await,
            Some(CoreEvent::ProvidersUpdated { .. })
        ) {}
    })
    .await
    .expect("bootstrap");

    refresh_models(&handle, &config);
    first.wait_for_more_than(0).await;
    assert_eq!(second.requests(), 0);

    set_os_proxy(&second);
    refresh_models(&handle, &config);
    second.wait_for_more_than(0).await;

    let (old, new) = (first.requests(), second.requests());
    refresh_models(&handle, &config);
    second.wait_for_more_than(new).await;
    assert_eq!(first.requests(), old, "the old proxy is still in use");

    for proxy in [&first, &second] {
        for head in proxy.heads.lock().expect("heads").iter() {
            assert!(head.starts_with("CONNECT 93.184.216.34:443 "), "{head}");
            assert!(!head.contains(API_KEY), "the key was sent to the proxy");
        }
    }
    handle.shutdown();
}
