//! OAuth 2.1 sign-in against an in-process mock authorization server (#473).
//!
//! The "browser" is an HTTP client that follows the authorization redirect to
//! Shale's loopback listener. No test opens a real browser or leaves loopback.

#![allow(clippy::expect_used, clippy::unwrap_used)]

mod support;

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::json;
use shale_core::{
    CoreError, CoreResult, McpAuthStatus, McpOAuthIndex, McpOAuthIndexStore, McpServerStatus,
    SecretKey, SecretStore, ToolCallRecord,
};
use shale_mcp::{BrowserLauncher, McpError, McpManager, OAuthOptions};
use support::http_server::{TestHttpServer, locked};
use support::{StdioFixture, eventually, http_config};

const SERVER: &str = "remote";

#[derive(Default)]
struct TestSecrets(Mutex<BTreeMap<String, SecretKey>>);

impl TestSecrets {
    fn accounts(&self) -> Vec<String> {
        locked(&self.0).keys().cloned().collect()
    }

    /// Everything stored, for checks on what a record contains.
    fn dump(&self) -> String {
        locked(&self.0).values().map(|v| v.expose()).collect()
    }
}

impl SecretStore for TestSecrets {
    fn get(&self, account: &str) -> CoreResult<Option<SecretKey>> {
        Ok(locked(&self.0).get(account).cloned())
    }
    fn set(&self, account: &str, secret: &SecretKey) -> CoreResult<()> {
        locked(&self.0).insert(account.to_owned(), secret.clone());
        Ok(())
    }
    fn delete(&self, account: &str) -> CoreResult<()> {
        locked(&self.0).remove(account);
        Ok(())
    }
}

/// Stands in for the settings table of the app.
#[derive(Default)]
struct TestIndex(Mutex<BTreeMap<String, McpOAuthIndex>>);

impl McpOAuthIndexStore for TestIndex {
    fn load_mcp_oauth_index(&self, server_id: &str) -> CoreResult<McpOAuthIndex> {
        Ok(locked(&self.0).get(server_id).cloned().unwrap_or_default())
    }
    fn save_mcp_oauth_index(&self, server_id: &str, index: &McpOAuthIndex) -> CoreResult<()> {
        locked(&self.0).insert(server_id.to_owned(), index.clone());
        Ok(())
    }
}

struct Fixture {
    server: TestHttpServer,
    secrets: Arc<TestSecrets>,
    index: Arc<TestIndex>,
    manager: McpManager,
    _sandbox: StdioFixture,
}

fn manager_with(
    secrets: &Arc<TestSecrets>,
    index: &Arc<TestIndex>,
    options: OAuthOptions,
) -> McpManager {
    McpManager::with_oauth(Vec::new(), secrets.clone(), index.clone(), options)
}

fn test_options() -> OAuthOptions {
    OAuthOptions {
        client_metadata_url: None,
        sign_in_timeout: Duration::from_secs(20),
        ..OAuthOptions::default()
    }
}

impl Fixture {
    async fn new() -> Self {
        Self::with_options(test_options()).await
    }

    async fn with_options(options: OAuthOptions) -> Self {
        let sandbox = StdioFixture::new();
        let server = TestHttpServer::start_oauth(sandbox.root.clone()).await;
        let secrets = Arc::new(TestSecrets::default());
        let index = Arc::new(TestIndex::default());
        let manager = manager_with(&secrets, &index, options);
        manager
            .upsert_server(http_config(SERVER, &server.url(), BTreeMap::new()))
            .await;
        Self {
            server,
            secrets,
            index,
            manager,
            _sandbox: sandbox,
        }
    }

    async fn sign_in(&self) -> Result<(), McpError> {
        let finished = self.manager.sign_in(SERVER, browser()).await?;
        assert!(finished, "sign-in was cancelled");
        Ok(())
    }

    /// Connects anonymously (which must fail), signs in, and connects again.
    async fn signed_in_and_connected(&self) {
        let err = self.manager.connect(SERVER).await.unwrap_err();
        assert!(matches!(err, McpError::Unauthorized), "{err:?}");
        self.sign_in().await.unwrap();
        self.manager.connect(SERVER).await.unwrap();
    }

    fn status(&self) -> Option<McpAuthStatus> {
        self.manager.auth_states()[0].status.clone()
    }

    async fn call(&self, tool: &str) -> ToolCallRecord {
        let id = self
            .manager
            .request_approval(ToolCallRecord::pending(
                SERVER,
                tool,
                json!({"path": "hello.txt"}),
            ))
            .unwrap();
        self.manager.approve(id).unwrap();
        self.manager
            .await_and_execute(id, Duration::from_secs(10))
            .await
            .unwrap()
    }
}

/// Visits the authorization URL the way a browser would.
fn browser() -> BrowserLauncher {
    let runtime = tokio::runtime::Handle::current();
    Arc::new(move |url: &str| {
        let url = url.to_owned();
        runtime.spawn(async move {
            reqwest::Client::builder()
                .no_proxy()
                .build()
                .unwrap()
                .get(url)
                .send()
                .await
        });
        Ok(())
    })
}

/// A browser the user never finishes with, which counts how often it opened.
fn idle_browser() -> (BrowserLauncher, Arc<AtomicUsize>) {
    let opened = Arc::new(AtomicUsize::new(0));
    let count = Arc::clone(&opened);
    let launcher: BrowserLauncher = Arc::new(move |_| {
        count.fetch_add(1, Ordering::SeqCst);
        Ok(())
    });
    (launcher, opened)
}

#[tokio::test]
async fn unauthorized_server_connects_after_discovery_registration_and_pkce() {
    let fx = Fixture::new().await;
    *locked(&fx.server.oauth().challenge_scope) = Some("files:read".into());
    assert_eq!(fx.status(), None, "nothing is known before the first 401");

    let err = fx.manager.connect(SERVER).await.unwrap_err();
    assert!(matches!(err, McpError::Unauthorized), "{err:?}");
    assert_eq!(fx.status(), Some(McpAuthStatus::SignInRequired));

    fx.sign_in().await.unwrap();
    fx.manager.connect(SERVER).await.unwrap();
    assert!(matches!(
        fx.manager.status(SERVER),
        Some(McpServerStatus::Connected { .. })
    ));
    assert_eq!(
        fx.status(),
        Some(McpAuthStatus::SignedIn {
            account: None,
            issuer: fx.server.issuer(),
            needs_reauthorization: false,
        })
    );
    assert!(!fx.call("read_file").await.output.unwrap().is_error);

    let oauth = fx.server.oauth();
    let registration = locked(&oauth.registrations)[0].clone();
    assert_eq!(registration["application_type"], "native");
    assert_eq!(registration["token_endpoint_auth_method"], "none");
    let request = locked(&oauth.authorize_requests)[0].clone();
    assert_eq!(request["resource"], fx.server.url());
    assert_eq!(request["scope"], "files:read");
    assert_eq!(request["code_challenge_method"], "S256");
    assert_eq!(request["client_id"], "dcr-client-1");
    assert_eq!(registration["redirect_uris"][0], request["redirect_uri"]);
    assert!(request["redirect_uri"].starts_with("http://127.0.0.1:"));
    let exchange = locked(&oauth.token_requests)[0].clone();
    assert_eq!(exchange["resource"], fx.server.url());

    // Tokens are filed by issuer, and debug output does not reveal them.
    let token_account = format!("mcp:{SERVER}:oauth:tokens:{}", fx.server.issuer());
    assert!(fx.secrets.accounts().contains(&token_account));
    assert!(!format!("{:?}", fx.manager).contains("access-token"));

    // A restart finds the tokens in the keychain and needs no browser.
    let restarted = manager_with(&fx.secrets, &fx.index, test_options());
    restarted
        .upsert_server(http_config(SERVER, &fx.server.url(), BTreeMap::new()))
        .await;
    restarted.connect(SERVER).await.unwrap();

    fx.manager.remove_server(SERVER).await;
    assert_eq!(fx.secrets.accounts(), Vec::<String>::new());
}

#[tokio::test]
async fn well_known_metadata_and_advertised_scopes_are_the_fallback() {
    let fx = Fixture::new().await;
    let oauth = fx.server.oauth();
    oauth.hide_resource_metadata.store(true, Ordering::SeqCst);
    *locked(&oauth.server_metadata) = json!({"scopes_supported": ["offline_access"]});
    fx.signed_in_and_connected().await;
    assert_eq!(
        locked(&oauth.authorize_requests)[0]["scope"],
        "mcp:basic offline_access"
    );
}

#[tokio::test]
async fn expired_and_revoked_tokens_are_refreshed_without_a_browser() {
    let fx = Fixture::new().await;
    let oauth = fx.server.oauth();
    // Already inside the refresh margin, so the next use refreshes first.
    oauth.expires_in.store(5, Ordering::SeqCst);
    fx.manager.connect(SERVER).await.unwrap_err();
    fx.sign_in().await.unwrap();
    oauth.expires_in.store(3600, Ordering::SeqCst);
    fx.manager.connect(SERVER).await.unwrap();
    assert_eq!(
        oauth.token_grants(),
        ["authorization_code", "refresh_token"]
    );
    assert_eq!(
        locked(&oauth.token_requests)[1]["resource"],
        fx.server.url()
    );

    // Concurrent 401s share one refresh, because refresh tokens rotate.
    oauth.revoke_access_tokens();
    let (a, b, c) = tokio::join!(
        fx.call("read_file"),
        fx.call("read_file"),
        fx.call("read_file")
    );
    for record in [a, b, c] {
        let output = record.output.unwrap();
        assert!(!output.is_error, "{}", output.content);
    }
    assert_eq!(oauth.token_grants().len(), 3);
    assert_eq!(locked(&oauth.authorize_requests).len(), 1);

    // The rotated refresh token replaced the first one at rest.
    let stored = fx.secrets.dump();
    assert!(!stored.contains("refresh-token-1\""), "{stored}");
}

#[tokio::test]
async fn rejected_refresh_token_asks_for_sign_in_and_deletes_the_tokens() {
    let fx = Fixture::new().await;
    fx.signed_in_and_connected().await;
    let oauth = fx.server.oauth();
    oauth.reject_refresh.store(true, Ordering::SeqCst);
    oauth.revoke_access_tokens();

    let output = fx.call("read_file").await.output.unwrap();
    assert!(output.is_error);
    assert_eq!(fx.status(), Some(McpAuthStatus::SignInRequired));
    assert!(!fx.secrets.dump().contains("access-token"));
}

#[tokio::test]
async fn mismatched_or_missing_issuer_is_rejected_before_the_code_is_sent() {
    let fx = Fixture::new().await;
    let oauth = fx.server.oauth();
    fx.manager.connect(SERVER).await.unwrap_err();

    *locked(&oauth.response_issuer) = Some("https://attacker.example".into());
    let err = fx.sign_in().await.unwrap_err();
    assert!(err.to_string().contains("different issuer"), "{err}");

    oauth.omit_response_issuer.store(true, Ordering::SeqCst);
    let err = fx.sign_in().await.unwrap_err();
    assert!(
        err.to_string().contains("does not name its issuer"),
        "{err}"
    );

    assert_eq!(oauth.token_grants(), Vec::<String>::new());
    assert_eq!(fx.status(), Some(McpAuthStatus::SignInRequired));

    // Without the RFC 9207 flag, a missing `iss` is allowed.
    *locked(&oauth.server_metadata) =
        json!({"authorization_response_iss_parameter_supported": null});
    fx.sign_in().await.unwrap();
}

#[tokio::test]
async fn untrustworthy_metadata_never_opens_the_browser() {
    let fx = Fixture::new().await;
    let oauth = fx.server.oauth();
    fx.manager.connect(SERVER).await.unwrap_err();
    let (launcher, opened) = idle_browser();

    for (overrides, expected) in [
        (
            json!({"resource": "https://other.example/mcp"}),
            "different resource",
        ),
        // Named by the server itself, so it must describe this server only.
        (
            json!({"resource": format!("{}/", fx.server.issuer())}),
            "different resource",
        ),
        (
            json!({"authorization_servers": []}),
            "no authorization server",
        ),
        (
            json!({"authorization_servers": ["https://169.254.169.254"]}),
            "blocked",
        ),
        (
            json!({"authorization_servers": ["http://auth.example"]}),
            "plain http://",
        ),
    ] {
        *locked(&oauth.resource_metadata) = overrides;
        let err = fx
            .manager
            .sign_in(SERVER, launcher.clone())
            .await
            .unwrap_err();
        assert!(err.to_string().contains(expected), "{expected}: {err}");
    }
    *locked(&oauth.resource_metadata) = json!({});

    for (overrides, expected) in [
        (
            json!({"issuer": "https://honest.example"}),
            "different issuer",
        ),
        (json!({"code_challenge_methods_supported": null}), "PKCE"),
        (
            json!({"code_challenge_methods_supported": ["plain"]}),
            "PKCE",
        ),
        (
            json!({"token_endpoint": "http://169.254.169.254/token"}),
            "token endpoint was rejected",
        ),
        (
            json!({"authorization_endpoint": "file:///etc/passwd"}),
            "authorization endpoint was rejected",
        ),
        (
            json!({"registration_endpoint": "https://metadata.google.internal/r"}),
            "registration endpoint was rejected",
        ),
        (json!({"registration_endpoint": null}), "OAuth client ID"),
    ] {
        *locked(&oauth.server_metadata) = overrides;
        let err = fx
            .manager
            .sign_in(SERVER, launcher.clone())
            .await
            .unwrap_err();
        assert!(err.to_string().contains(expected), "{expected}: {err}");
    }
    assert_eq!(opened.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn insufficient_scope_keeps_the_connection_and_requests_the_union() {
    let fx = Fixture::new().await;
    let oauth = fx.server.oauth();
    *locked(&oauth.tool_scope) = Some("files:write".into());
    fx.signed_in_and_connected().await;

    let output = fx.call("read_file").await.output.unwrap();
    assert!(output.is_error);
    assert!(output.content.contains("files:write"), "{}", output.content);
    assert!(matches!(
        fx.manager.status(SERVER),
        Some(McpServerStatus::Connected { .. })
    ));
    assert!(matches!(
        fx.status(),
        Some(McpAuthStatus::SignedIn {
            needs_reauthorization: true,
            ..
        })
    ));
    assert_eq!(
        locked(&oauth.authorize_requests).len(),
        1,
        "no surprise browser"
    );

    fx.sign_in().await.unwrap();
    assert_eq!(
        locked(&oauth.authorize_requests)[1]["scope"],
        "mcp:basic files:write"
    );
    assert!(!fx.call("read_file").await.output.unwrap().is_error);
}

#[tokio::test]
async fn client_identity_prefers_manual_id_then_metadata_document() {
    let metadata_url = "https://shale.example/oauth/client-metadata.json";
    let fx = Fixture::with_options(OAuthOptions {
        client_metadata_url: Some(metadata_url.into()),
        ..test_options()
    })
    .await;
    let oauth = fx.server.oauth();
    fx.manager.connect(SERVER).await.unwrap_err();

    // Not advertised: fall back to dynamic registration.
    fx.sign_in().await.unwrap();
    *locked(&oauth.server_metadata) = json!({"client_id_metadata_document_supported": true});
    fx.sign_in().await.unwrap();
    fx.manager
        .set_oauth_client_id(SERVER, Some(" manual-id ".into()))
        .await
        .unwrap();
    fx.sign_in().await.unwrap();
    let ids: Vec<String> = locked(&oauth.authorize_requests)
        .iter()
        .map(|request| request["client_id"].clone())
        .collect();
    assert_eq!(ids, ["dcr-client-1", metadata_url, "manual-id"]);
    assert_eq!(locked(&oauth.registrations).len(), 1);
    assert_eq!(
        fx.manager.auth_states()[0].client_id.as_deref(),
        Some("manual-id")
    );

    // The manual ID is now bound to this issuer and is not sent to another.
    *locked(&oauth.resource_metadata) =
        json!({"authorization_servers": ["https://other-as.example"]});
    let err = fx.sign_in().await.unwrap_err();
    assert!(
        err.to_string().contains("different authorization server"),
        "{err}"
    );
}

#[tokio::test]
async fn sign_in_can_be_cancelled_and_sign_out_removes_tokens() {
    let fx = Fixture::new().await;
    fx.manager.connect(SERVER).await.unwrap_err();
    let (launcher, opened) = idle_browser();
    let manager = fx.manager.clone();
    let pending = tokio::spawn(async move { manager.sign_in(SERVER, launcher).await });
    assert!(
        eventually(Duration::from_secs(5), || opened.load(Ordering::SeqCst)
            == 1)
        .await
    );
    assert_eq!(
        fx.status(),
        Some(McpAuthStatus::SigningIn {
            authorization_host: None
        })
    );
    assert!(!fx.manager.sign_out(SERVER).await.unwrap(), "only cancels");
    assert!(!pending.await.unwrap().unwrap(), "reported as cancelled");
    assert_eq!(fx.status(), Some(McpAuthStatus::SignInRequired));

    fx.sign_in().await.unwrap();
    fx.manager.connect(SERVER).await.unwrap();
    assert!(fx.manager.sign_out(SERVER).await.unwrap());
    assert_eq!(
        fx.manager.status(SERVER),
        Some(McpServerStatus::Disconnected)
    );
    assert_eq!(fx.status(), Some(McpAuthStatus::SignInRequired));
    assert!(!fx.secrets.dump().contains("access-token"));
    fx.manager.connect(SERVER).await.unwrap_err();
}

#[tokio::test]
async fn tokens_never_follow_a_server_to_a_new_url_or_replace_a_configured_header() {
    let fx = Fixture::new().await;
    fx.signed_in_and_connected().await;

    // Same server entry, now pointing somewhere else.
    let other = TestHttpServer::start_oauth(fx.server.state.root.clone()).await;
    fx.manager
        .upsert_server(http_config(SERVER, &other.url(), BTreeMap::new()))
        .await;
    fx.manager.connect(SERVER).await.unwrap_err();
    assert!(
        locked(&other.oauth().bearer_headers)
            .iter()
            .all(Option::is_none)
    );

    // A configured header wins, and the unused OAuth credentials are deleted.
    let headers = BTreeMap::from([("Authorization".to_owned(), "Bearer mine".to_owned())]);
    fx.manager
        .upsert_server(http_config(SERVER, &other.url(), headers))
        .await;
    fx.manager.connect(SERVER).await.unwrap_err();
    assert_eq!(
        locked(&other.oauth().bearer_headers)
            .last()
            .unwrap()
            .as_deref(),
        Some("Bearer mine")
    );
    assert!(fx.manager.auth_states().is_empty());
    assert_eq!(fx.secrets.accounts(), Vec::<String>::new());
}

#[tokio::test]
async fn unreadable_keychain_does_not_stop_servers_that_need_no_token() {
    struct BrokenSecrets;
    impl SecretStore for BrokenSecrets {
        fn get(&self, _: &str) -> CoreResult<Option<SecretKey>> {
            Err(CoreError::SecretStoreUnavailable("locked".into()))
        }
        fn set(&self, _: &str, _: &SecretKey) -> CoreResult<()> {
            Err(CoreError::SecretStoreUnavailable("locked".into()))
        }
        fn delete(&self, _: &str) -> CoreResult<()> {
            Err(CoreError::SecretStoreUnavailable("locked".into()))
        }
    }

    let sandbox = StdioFixture::new();
    let server = TestHttpServer::start(sandbox.root.clone(), None).await;
    let manager = McpManager::with_oauth(
        Vec::new(),
        Arc::new(BrokenSecrets),
        Arc::new(TestIndex::default()),
        test_options(),
    );
    manager
        .upsert_server(http_config(SERVER, &server.url(), BTreeMap::new()))
        .await;
    manager.connect(SERVER).await.unwrap();
}

#[tokio::test]
async fn an_unrelated_token_endpoint_error_keeps_the_sign_in() {
    let fx = Fixture::new().await;
    fx.signed_in_and_connected().await;
    let oauth = fx.server.oauth();
    oauth.revoke_access_tokens();
    for status in [403, 404, 503] {
        oauth.token_outage.store(status, Ordering::SeqCst);
        let output = fx.call("read_file").await.output.unwrap();
        assert!(output.is_error, "{status}");
        assert!(output.content.contains(&status.to_string()), "{output:?}");
        assert!(
            matches!(fx.status(), Some(McpAuthStatus::SignedIn { .. })),
            "{status}"
        );
        assert!(fx.secrets.dump().contains("refresh-token"), "{status}");
    }
    // The connection survived too, so the next call simply works again.
    oauth.token_outage.store(0, Ordering::SeqCst);
    let output = fx.call("read_file").await.output.unwrap();
    assert!(!output.is_error, "{}", output.content);
}

#[tokio::test]
async fn deleting_a_server_during_a_refresh_leaves_no_credentials() {
    let fx = Fixture::new().await;
    fx.signed_in_and_connected().await;
    let oauth = fx.server.oauth();
    oauth.revoke_access_tokens();
    oauth.refresh_delay_ms.store(500, Ordering::SeqCst);
    let id = fx
        .manager
        .request_approval(ToolCallRecord::pending(SERVER, "read_file", json!({})))
        .unwrap();
    fx.manager.approve(id).unwrap();
    let manager = fx.manager.clone();
    let call =
        tokio::spawn(async move { manager.await_and_execute(id, Duration::from_secs(10)).await });
    assert!(
        eventually(Duration::from_secs(5), || oauth.token_grants().len() == 2).await,
        "the refresh is waiting for its answer"
    );

    fx.manager.remove_server(SERVER).await;
    let _ = call.await.unwrap();
    assert_eq!(fx.secrets.accounts(), Vec::<String>::new());
    assert_eq!(
        fx.index.load_mcp_oauth_index(SERVER).unwrap(),
        McpOAuthIndex::default()
    );
}

#[tokio::test]
async fn another_authorization_host_is_shown_before_the_browser_opens() {
    let fx = Fixture::new().await;
    fx.manager.connect(SERVER).await.unwrap_err();
    let elsewhere = fx.server.issuer().replace("127.0.0.1", "localhost");
    *locked(&fx.server.oauth().server_metadata) =
        json!({"authorization_endpoint": format!("{elsewhere}/authorize")});
    let seen = Arc::new(Mutex::new(None));
    let (manager, at_launch) = (fx.manager.clone(), Arc::clone(&seen));
    let launcher: BrowserLauncher = Arc::new(move |_| {
        *locked(&at_launch) = manager.auth_states()[0].status.clone();
        Err(std::io::Error::other("test ends here"))
    });
    fx.manager.sign_in(SERVER, launcher).await.unwrap_err();
    assert_eq!(
        *locked(&seen),
        Some(McpAuthStatus::SigningIn {
            authorization_host: Some("localhost".into()),
        })
    );
}

#[tokio::test]
async fn event_streams_carry_the_token_and_renew_it() {
    let fx = Fixture::new().await;
    let state = &fx.server.state;
    state.offer_server_stream.store(true, Ordering::SeqCst);
    fx.signed_in_and_connected().await;
    let opened = || {
        state
            .log_lines()
            .iter()
            .filter(|line| line.starts_with("GET "))
            .count()
    };
    let wait = Duration::from_secs(10);
    assert!(eventually(wait, || opened() == 1).await, "stream opened");

    // The reply arrives on a resuming `GET`, which needs the token as well.
    let output = fx.call("drop_stream").await.output.unwrap();
    assert!(!output.is_error, "{}", output.content);

    // The next `GET` for the server stream is refused once and then renewed.
    let before = opened();
    fx.server.oauth().revoke_access_tokens();
    fx.server.end_server_stream();
    assert!(
        eventually(wait, || opened() > before).await,
        "stream reopened"
    );
    assert_eq!(
        fx.server.oauth().token_grants(),
        ["authorization_code", "refresh_token"]
    );
    fx.server.add_tool("added_later");
    fx.server.send_on_server_stream(
        "data: {\"jsonrpc\":\"2.0\",\"method\":\"notifications/tools/list_changed\"}\n\n",
    );
    assert!(
        eventually(wait, || fx
            .manager
            .tools()
            .iter()
            .any(|tool| tool.name == "added_later"))
        .await
    );
}

/// Some servers offer no `GET` and answer it with `401`, whatever the token.
#[tokio::test]
async fn a_refused_event_stream_keeps_a_token_that_cannot_be_renewed() {
    let fx = Fixture::new().await;
    let state = &fx.server.state;
    state.advertise_list_changed.store(true, Ordering::SeqCst);
    state.get_status.store(401, Ordering::SeqCst);
    fx.server
        .oauth()
        .omit_refresh_token
        .store(true, Ordering::SeqCst);
    fx.signed_in_and_connected().await;
    refused_stream_is_followed_by_a_tool_refresh(state).await;

    let output = fx.call("read_file").await.output.unwrap();
    assert!(!output.is_error, "{}", output.content);
    assert!(
        matches!(fx.status(), Some(McpAuthStatus::SignedIn { .. })),
        "{:?}",
        fx.status()
    );
    assert_eq!(fx.server.oauth().token_grants(), ["authorization_code"]);
}

#[tokio::test]
async fn a_refused_event_stream_asks_for_no_sign_in_if_the_server_needs_none() {
    let sandbox = StdioFixture::new();
    let server = TestHttpServer::start(sandbox.root.clone(), None).await;
    server
        .state
        .advertise_list_changed
        .store(true, Ordering::SeqCst);
    server.state.get_status.store(401, Ordering::SeqCst);
    let manager = manager_with(
        &Arc::new(TestSecrets::default()),
        &Arc::new(TestIndex::default()),
        test_options(),
    );
    manager
        .upsert_server(http_config(SERVER, &server.url(), BTreeMap::new()))
        .await;
    manager.connect(SERVER).await.unwrap();
    refused_stream_is_followed_by_a_tool_refresh(&server.state).await;
    assert!(
        manager.auth_states().iter().all(|s| s.status.is_none()),
        "a sign-in was offered"
    );
}

/// Waits until the client has dealt with the refused `GET` and read the tools again.
async fn refused_stream_is_followed_by_a_tool_refresh(state: &support::http_server::ServerState) {
    let count = |part: &str| {
        let lines = state.log_lines();
        lines.iter().filter(|line| line.contains(part)).count()
    };
    assert!(
        eventually(Duration::from_secs(10), || {
            count("GET") >= 1 && count("tools/list") >= 2
        })
        .await,
        "log: {:?}",
        state.log_lines()
    );
}
