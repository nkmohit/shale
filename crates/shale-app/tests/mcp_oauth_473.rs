//! Engine-level OAuth sign-in for remote MCP servers (#473), against the mock
//! authorization server from `shale-mcp`. No real browser is opened.

#[path = "../../shale-mcp/tests/support/http_server.rs"]
mod http_server;
#[path = "../../shale-mcp/tests/support/tools.rs"]
mod tools;

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use http_server::TestHttpServer;
use shale_app::{BrowserOpener, EngineConfig, ShaleEngine};
use shale_core::{
    AppCommand, CoreEvent, McpAuthStatus, McpServerConfig, McpServerStatus, McpTransport,
};
use shale_store::{MemorySecretStore, Store};
use tokio::sync::mpsc::UnboundedReceiver;

async fn wait_for(
    rx: &mut UnboundedReceiver<CoreEvent>,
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
    let visitor = runtime.clone();
    let config = EngineConfig {
        auto_detect_local: false,
        browser_opener: BrowserOpener::new(move |url| {
            let url = url.to_owned();
            visitor.spawn(async move {
                let client = reqwest::Client::builder().no_proxy().build().unwrap();
                client.get(url).send().await
            });
            Ok(())
        }),
        ..EngineConfig::default()
    };
    let (handle, mut rx) = ShaleEngine::spawn_on(&runtime, store, secrets.clone(), config);

    handle
        .send(AppCommand::SaveMcpServer {
            config: McpServerConfig {
                id: "remote".into(),
                name: "Remote".into(),
                transport: McpTransport::Http {
                    url: server.url(),
                    headers: BTreeMap::new(),
                },
                enabled: true,
                tool_timeout_secs: None,
            },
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
        let bytes = std::fs::read(entry.unwrap().path()).unwrap();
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
