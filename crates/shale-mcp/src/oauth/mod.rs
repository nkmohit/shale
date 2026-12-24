//! OAuth 2.1 sign-in for remote MCP servers (MCP Authorization, 2026-07-28).
//!
//! An [`OAuthSession`] belongs to one HTTP server without a configured
//! `Authorization` header. The transport asks it for a bearer token, reports
//! `401` and `403 insufficient_scope` answers to it, and retries once when a
//! refresh produced a new token. Signing in is always started by the user: a
//! server can make the "Sign in" button appear, never a browser window.
//!
//! Every URL used here comes from the server, so all of them go through
//! [`net::OAuthHttp`], limited by where the server was when it refused a request
//! ([`NetworkReach`]). Tokens live in memory as [`SecretKey`] and at rest only
//! in the [`SecretStore`].
//!
//! The OS keychain may answer only after the session has started. Until then no
//! stored sign-in can be read, and [`OAuthSession::reload`] picks it up later.

mod challenge;
mod discovery;
mod loopback;
mod net;
mod storage;

use std::fmt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use reqwest::dns::Resolve;
use reqwest::header::HeaderValue;
use reqwest::{Response, Url};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use shale_core::mcp::strip_redacted_query;
use shale_core::{
    CoreResult, McpAuthStatus, McpOAuthIndexStore, McpServerAuth, SecretKey, SecretStore,
};
use shale_net::SystemDnsResolver;
use tokio::sync::Notify;

pub(crate) use storage::TokenSet;

use crate::error::{McpError, McpResult};
use crate::http::validate_endpoint_url;
use challenge::{BearerChallenge, merge_scopes, parse_scopes};
use discovery::{AuthorizationServer, ProtectedResource};
use loopback::{ExpectedResponse, LoopbackListener};
use net::{BasicAuth, NetworkReach, OAuthHttp};
use storage::{ClientAuthMethod, ClientIdentity, CredentialStore, RegisteredClient};

/// Loopback port tried first with a client the user registered by hand, because
/// providers want its redirect URI in advance. Every other sign-in, and this one
/// when the port is taken, listens on a random free port.
pub const DEFAULT_CALLBACK_PORT: u16 = 47_391;
/// How long a sign-in waits for the browser before giving up.
pub const DEFAULT_SIGN_IN_TIMEOUT: Duration = Duration::from_secs(300);
/// Tokens this close to expiry are refreshed before use.
const EXPIRY_MARGIN_SECS: i64 = 60;
const MAX_CLIENT_ID_BYTES: usize = 1_024;
const MAX_ACCOUNT_CHARS: usize = 80;

/// Opens an authorization URL in the user's browser. Runs on a blocking thread.
pub type BrowserLauncher = Arc<dyn Fn(&str) -> std::io::Result<()> + Send + Sync>;

/// Settings shared by every OAuth-capable server of a manager.
#[derive(Debug, Clone)]
pub struct OAuthOptions {
    /// HTTPS URL of Shale's hosted Client ID Metadata Document. `None` skips
    /// that registration method, because an authorization server would try to
    /// fetch the document and fail.
    pub client_metadata_url: Option<String>,
    /// Preferred loopback redirect port for clients registered by hand.
    pub callback_port: u16,
    pub sign_in_timeout: Duration,
}

impl Default for OAuthOptions {
    fn default() -> Self {
        Self {
            client_metadata_url: option_env!("SHALE_OAUTH_CLIENT_METADATA_URL")
                .filter(|url| !url.is_empty())
                .map(str::to_owned),
            callback_port: DEFAULT_CALLBACK_PORT,
            sign_in_timeout: DEFAULT_SIGN_IN_TIMEOUT,
        }
    }
}

/// Reduces a server-supplied OAuth error code to something safe to display.
fn safe_error_code(raw: &str) -> String {
    let code: String = raw
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
        .take(64)
        .collect();
    if code.is_empty() {
        "unspecified error".into()
    } else {
        code
    }
}

fn random_token() -> String {
    // Two v4 UUIDs carry 244 bits from the OS generator. The 64 hex digits are
    // also a valid RFC 7636 code verifier.
    format!(
        "{}{}",
        uuid::Uuid::new_v4().simple(),
        uuid::Uuid::new_v4().simple()
    )
}

fn pkce_challenge(verifier: &str) -> String {
    URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()))
}

fn now() -> i64 {
    chrono::Utc::now().timestamp()
}

async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> CoreResult<T> + Send + 'static,
) -> McpResult<T> {
    match tokio::task::spawn_blocking(work).await {
        Ok(result) => result.map_err(|err| McpError::Auth(format!("credential store: {err}"))),
        Err(_) => Err(McpError::Auth("credential store task failed".into())),
    }
}

#[derive(Deserialize)]
struct TokenResponse {
    access_token: String,
    token_type: String,
    #[serde(default)]
    expires_in: Option<Value>,
    #[serde(default)]
    refresh_token: Option<String>,
    #[serde(default)]
    scope: Option<String>,
    #[serde(default)]
    id_token: Option<String>,
}

/// Why the token endpoint did not issue a token.
enum TokenError {
    /// The authorization server no longer accepts the grant or client. Nothing
    /// less may end a sign-in: a firewall page is a `4xx` answer too.
    Rejected(String),
    Failed(McpError),
}

impl From<TokenError> for McpError {
    fn from(err: TokenError) -> Self {
        match err {
            TokenError::Rejected(code) => Self::Auth(format!(
                "the authorization server refused the request ({code})"
            )),
            TokenError::Failed(err) => err,
        }
    }
}

async fn request_token(
    http: &OAuthHttp,
    endpoint: &Url,
    client: &ClientIdentity,
    mut form: Vec<(&str, &str)>,
) -> Result<TokenResponse, TokenError> {
    let mut basic = None;
    let secret = client.secret.as_ref().map(SecretKey::expose);
    match (client.auth_method, secret) {
        (ClientAuthMethod::ClientSecretBasic, Some(password)) => {
            basic = Some(BasicAuth {
                user: &client.client_id,
                password,
            });
        }
        (ClientAuthMethod::ClientSecretPost, Some(secret)) => {
            form.push(("client_id", &client.client_id));
            form.push(("client_secret", secret));
        }
        _ => form.push(("client_id", &client.client_id)),
    }
    let (status, body) = http
        .post_form(endpoint, &form, basic)
        .await
        .map_err(TokenError::Failed)?;
    if !status.is_success() {
        let code = error_code(&body);
        let is_final = matches!(
            code.as_str(),
            "invalid_grant" | "invalid_client" | "unauthorized_client"
        );
        return Err(if status.is_client_error() && is_final {
            TokenError::Rejected(code)
        } else {
            TokenError::Failed(McpError::Auth(format!(
                "the token endpoint answered HTTP {} ({code})",
                status.as_u16()
            )))
        });
    }
    let invalid = |reason: &str| {
        TokenError::Failed(McpError::Auth(format!("invalid token response: {reason}")))
    };
    let response: TokenResponse =
        serde_json::from_slice(&body).map_err(|_| invalid("not a token document"))?;
    if !response.token_type.eq_ignore_ascii_case("bearer") {
        return Err(invalid("token type is not Bearer"));
    }
    let printable =
        |token: &str| !token.is_empty() && token.bytes().all(|b| (0x21..=0x7e).contains(&b));
    if !printable(&response.access_token) {
        return Err(invalid("access token is empty or malformed"));
    }
    Ok(response)
}

fn error_code(body: &[u8]) -> String {
    let code = serde_json::from_slice::<Value>(body)
        .ok()
        .and_then(|v| v.get("error").and_then(Value::as_str).map(safe_error_code));
    code.unwrap_or_else(|| "no error code".into())
}

impl TokenResponse {
    /// Absolute expiry. Some servers send the lifetime as a string.
    fn expires_at(&self) -> Option<i64> {
        let value = self.expires_in.as_ref()?;
        let seconds = value
            .as_i64()
            .or_else(|| value.as_f64().map(|s| s as i64))
            .or_else(|| value.as_str()?.parse().ok())?;
        Some(now().saturating_add(seconds.max(0)))
    }

    /// Display name from an ID token. The token came straight from the token
    /// endpoint, and the claim only labels the UI, so the signature is not
    /// checked (OpenID Connect Core §3.1.3.7, item 6).
    fn account(&self, issuer: &str) -> Option<String> {
        let payload = self.id_token.as_deref()?.split('.').nth(1)?;
        let claims: Value = serde_json::from_slice(&URL_SAFE_NO_PAD.decode(payload).ok()?).ok()?;
        if claims.get("iss").and_then(Value::as_str) != Some(issuer) {
            return None;
        }
        ["email", "preferred_username", "name"]
            .iter()
            .filter_map(|claim| claims.get(claim)?.as_str())
            .map(display_text)
            .find(|name| !name.is_empty())
    }
}

/// Drops control and bidirectional-override characters from a display name.
fn display_text(raw: &str) -> String {
    raw.chars()
        .filter(|c| {
            !c.is_control()
                && !matches!(c, '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
        })
        .take(MAX_ACCOUNT_CHARS)
        .collect::<String>()
        .trim()
        .to_owned()
}

#[derive(Default)]
struct TokenCache {
    loaded: bool,
    tokens: Option<Arc<TokenSet>>,
}

struct SignedIn {
    issuer: String,
    account: Option<String>,
}

/// A `401` or `403` answer, reduced to what signing in needs.
#[derive(Debug, Default)]
pub(crate) struct AuthRefusal {
    pub(crate) challenge: BearerChallenge,
    /// Where the server was that sent this answer.
    pub(crate) reach: NetworkReach,
}

impl AuthRefusal {
    pub(crate) fn new(response: &Response, server_url: &Url, is_proxied: bool) -> Self {
        // Behind a proxy the peer is the proxy, which says nothing about the server.
        let peer = response.remote_addr().filter(|_| !is_proxied);
        Self {
            challenge: BearerChallenge::from_headers(response.headers()).unwrap_or_default(),
            reach: NetworkReach::of_server(server_url, peer.map(|addr| addr.ip())),
        }
    }
}

/// A sign-in in progress.
struct Flow {
    id: u64,
    cancel: Arc<Notify>,
    /// See [`McpAuthStatus::SigningIn`].
    authorization_host: Option<String>,
}

#[derive(Default)]
struct SessionState {
    signed_in: Option<SignedIn>,
    /// The server rejected an anonymous request or our last token.
    sign_in_required: bool,
    /// The server asked for scopes the current token does not have.
    needs_more_scopes: bool,
    resource_metadata: Option<String>,
    /// Belongs to `resource_metadata`: both always come from the same answer,
    /// so a later answer from elsewhere cannot lift the limit for that URL.
    reach: Option<NetworkReach>,
    challenged_scopes: Vec<String>,
    client_id: Option<String>,
    flow: Option<Flow>,
    flow_counter: u64,
}

/// OAuth state of one remote MCP server.
pub(crate) struct OAuthSession {
    server_id: String,
    server_url: Url,
    store: CredentialStore,
    options: OAuthOptions,
    resolver: Arc<dyn Resolve>,
    state: Mutex<SessionState>,
    /// Held across a refresh, which makes refreshes single-flight. Refresh
    /// tokens rotate, so two concurrent refreshes would invalidate each other.
    ///
    /// Every change of the credential store is made under this lock too. Those
    /// that a tool call or a sign-in causes run in a task of their own, so that
    /// a dropped caller cannot release the lock while one is still being made.
    cache: tokio::sync::Mutex<TokenCache>,
    /// The server entry no longer uses this session, which must not write to
    /// the credential store again. Set under the `cache` lock.
    closed: AtomicBool,
    on_change: Box<dyn Fn() + Send + Sync>,
}

impl fmt::Debug for OAuthSession {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OAuthSession")
            .field("server_id", &self.server_id)
            .field("server_url", &self.server_url.as_str())
            .finish_non_exhaustive()
    }
}

/// Clears the in-progress marker when a sign-in ends for any reason, including
/// being dropped at shutdown.
struct FlowGuard<'a> {
    session: &'a OAuthSession,
    id: u64,
}

impl Drop for FlowGuard<'_> {
    fn drop(&mut self) {
        {
            let mut state = self.session.state();
            if state.flow.as_ref().is_some_and(|flow| flow.id == self.id) {
                state.flow = None;
            }
        }
        (self.session.on_change)();
    }
}

impl OAuthSession {
    pub(crate) fn new(
        server_id: &str,
        raw_url: &str,
        secrets: Arc<dyn SecretStore>,
        index: Arc<dyn McpOAuthIndexStore>,
        options: OAuthOptions,
        on_change: Box<dyn Fn() + Send + Sync>,
    ) -> McpResult<Arc<Self>> {
        // A saved query that could not be read arrives as a redaction marker.
        let raw_url = strip_redacted_query(raw_url.trim()).unwrap_or(raw_url);
        Ok(Arc::new(Self {
            server_id: server_id.to_owned(),
            server_url: discovery::canonical_server_url(&validate_endpoint_url(raw_url)?),
            store: CredentialStore::new(secrets, index, server_id),
            options,
            resolver: Arc::new(SystemDnsResolver),
            state: Mutex::new(SessionState::default()),
            cache: tokio::sync::Mutex::new(TokenCache::default()),
            closed: AtomicBool::new(false),
            on_change,
        }))
    }

    fn state(&self) -> MutexGuard<'_, SessionState> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn update(&self, change: impl FnOnce(&mut SessionState)) {
        change(&mut self.state());
        (self.on_change)();
    }

    /// Secret-free snapshot for the UI.
    pub(crate) fn auth(&self) -> McpServerAuth {
        let state = self.state();
        let status = if let Some(flow) = &state.flow {
            Some(McpAuthStatus::SigningIn {
                authorization_host: flow.authorization_host.clone(),
            })
        } else if let Some(signed_in) = &state.signed_in {
            Some(McpAuthStatus::SignedIn {
                account: signed_in.account.clone(),
                issuer: signed_in.issuer.clone(),
                needs_reauthorization: state.needs_more_scopes,
            })
        } else {
            state
                .sign_in_required
                .then_some(McpAuthStatus::SignInRequired)
        };
        McpServerAuth {
            server_id: self.server_id.clone(),
            status,
            client_id: state.client_id.clone(),
        }
    }

    // ---- lifecycle ---------------------------------------------------------

    /// Whether both sessions sign in to the same server.
    pub(crate) fn has_same_server(&self, other: &Self) -> bool {
        self.server_url == other.server_url
    }

    /// Starts over for a reconfigured server at the same URL. Tokens in memory
    /// stay, because they may be newer than the stored ones.
    pub(crate) async fn restart(&self) {
        self.cancel_sign_in();
        let mut cache = self.cache.lock().await;
        cache.loaded = cache.tokens.is_some();
        self.update(|state| {
            state.sign_in_required = false;
            state.needs_more_scopes = false;
            state.resource_metadata = None;
            state.reach = None;
            state.challenged_scopes.clear();
        });
    }

    /// Looks for a stored sign-in again after the OS keychain became readable.
    /// Returns whether one was found that this session did not have.
    pub(crate) async fn reload(&self) -> bool {
        let mut cache = self.cache.lock().await;
        if cache.tokens.is_some() || self.closed.load(Ordering::Acquire) {
            return false;
        }
        cache.loaded = false;
        if let Err(err) = self.load(&mut cache).await {
            tracing::warn!(server_id = %self.server_id, error = %err, "could not read stored MCP tokens");
        }
        cache.tokens.is_some()
    }

    /// Ends this session for good, after a refresh or sign-in that is being
    /// stored has finished. Stored credentials stay.
    pub(crate) async fn close(&self) {
        self.cancel_sign_in();
        let mut cache = self.cache.lock().await;
        self.closed.store(true, Ordering::Release);
        cache.loaded = true;
        cache.tokens = None;
    }

    /// Signs out and deletes everything stored for this server.
    pub(crate) async fn forget(&self) -> McpResult<()> {
        self.cancel_sign_in();
        let mut cache = self.cache.lock().await;
        let store = self.store.clone();
        blocking(move || store.forget()).await?;
        cache.loaded = true;
        self.set_tokens(&mut cache, None);
        self.update(|state| state.client_id = None);
        Ok(())
    }

    // ---- bearer tokens for the transport -----------------------------------

    async fn load(&self, cache: &mut TokenCache) -> McpResult<()> {
        if cache.loaded {
            return Ok(());
        }
        let store = self.store.clone();
        let server_url = self.server_url.to_string();
        let (tokens, client_id) =
            blocking(move || Ok((store.active_tokens(&server_url)?, store.index()?.client_id)))
                .await?;
        cache.loaded = true;
        self.update(|state| state.client_id = client_id);
        self.set_tokens(cache, tokens);
        Ok(())
    }

    fn set_tokens(&self, cache: &mut TokenCache, tokens: Option<TokenSet>) {
        self.update(|state| {
            state.signed_in = tokens.as_ref().map(|tokens| SignedIn {
                issuer: tokens.issuer.clone(),
                account: tokens.account.clone(),
            });
            if tokens.is_some() {
                state.sign_in_required = false;
            }
        });
        cache.tokens = tokens.map(Arc::new);
    }

    /// Current token, refreshed first when it is about to expire.
    pub(crate) async fn bearer(self: &Arc<Self>) -> McpResult<Option<Arc<TokenSet>>> {
        let tokens = {
            let mut cache = self.cache.lock().await;
            if let Err(err) = self.load(&mut cache).await {
                // Most servers need no token, so an unreadable keychain must not
                // stop them. One that does need it answers 401 as usual.
                tracing::warn!(server_id = %self.server_id, error = %err, "could not read stored MCP tokens");
            }
            cache.tokens.clone()
        };
        let Some(tokens) = tokens else {
            return Ok(None);
        };
        let Some(expires_at) = tokens.expires_at else {
            return Ok(Some(tokens));
        };
        if now() + EXPIRY_MARGIN_SECS < expires_at || tokens.refresh_token.is_none() {
            return Ok(Some(tokens));
        }
        match self.refresh(&tokens).await {
            // Still valid for a moment: a flaky token endpoint is not fatal yet.
            Err(_) if now() < expires_at => Ok(Some(tokens)),
            other => other,
        }
    }

    /// The token already in memory, without waiting for a load or refresh.
    pub(crate) fn cached_bearer(&self) -> Option<Arc<TokenSet>> {
        self.cache.try_lock().ok()?.tokens.clone()
    }

    /// Handles a `401` for a request sent with `used`. Returns a different
    /// token when the request is worth one retry.
    pub(crate) async fn recover(
        self: &Arc<Self>,
        used: Option<&Arc<TokenSet>>,
        refusal: AuthRefusal,
    ) -> McpResult<Option<Arc<TokenSet>>> {
        {
            let mut state = self.state();
            state.resource_metadata = refusal.challenge.resource_metadata;
            state.reach = Some(refusal.reach);
            state.challenged_scopes = refusal.challenge.scopes;
        }
        let fresh = match used {
            Some(used) => self.refresh(used).await?,
            // Another request may have signed in while this one was in flight.
            None => self.cache.lock().await.tokens.clone(),
        };
        if fresh.is_none() {
            self.update(|state| state.sign_in_required = true);
        }
        Ok(fresh)
    }

    /// Handles the refusal of a `GET` for an event stream. Returns whether there is
    /// another token to repeat it with.
    ///
    /// Unlike [`Self::recover`] this never asks for a sign-in on its own: some servers
    /// offer no `GET` and answer it with `401`, whatever the token. The next `POST`
    /// decides whether a token without a refresh token is still good.
    pub(crate) async fn recover_stream(
        self: &Arc<Self>,
        used: Option<&Arc<TokenSet>>,
        refusal: AuthRefusal,
    ) -> McpResult<bool> {
        let current = self.cache.lock().await.tokens.clone();
        let is_replaced = match (used, &current) {
            (Some(used), Some(current)) => !Arc::ptr_eq(used, current),
            (None, current) => current.is_some(),
            (Some(_), None) => false,
        };
        if is_replaced {
            return Ok(true);
        }
        if used.is_none_or(|used| used.refresh_token.is_none()) {
            return Ok(false);
        }
        Ok(self.recover(used, refusal).await?.is_some())
    }

    /// Drops `rejected` after the server refused it even though it was fresh.
    pub(crate) async fn reject(self: &Arc<Self>, rejected: &Arc<TokenSet>) {
        let (session, rejected) = (Arc::clone(self), Arc::clone(rejected));
        let discarded = tokio::spawn(async move {
            let mut cache = session.cache.lock().await;
            let is_current = |current: &Arc<TokenSet>| Arc::ptr_eq(current, &rejected);
            if cache.tokens.as_ref().is_some_and(is_current) {
                session.discard_tokens(&mut cache).await;
            }
        });
        if discarded.await.is_err() {
            tracing::warn!(server_id = %self.server_id, "discarding a rejected MCP token failed");
        }
    }

    async fn discard_tokens(&self, cache: &mut TokenCache) {
        let store = self.store.clone();
        if let Err(err) = blocking(move || store.delete_tokens()).await {
            tracing::warn!(server_id = %self.server_id, error = %err, "could not delete rejected MCP tokens");
        }
        self.set_tokens(cache, None);
        self.update(|state| state.sign_in_required = true);
    }

    /// Replaces `stale` with a refreshed token. Returns the current token if
    /// another request already did, and `None` once signing in is needed.
    async fn refresh(self: &Arc<Self>, stale: &Arc<TokenSet>) -> McpResult<Option<Arc<TokenSet>>> {
        let session = Arc::clone(self);
        let stale = Arc::clone(stale);
        // Detached from the caller: if a timeout or Stop dropped this half way,
        // a rotated refresh token would be lost and the user signed out.
        tokio::spawn(async move { session.refresh_now(&stale).await })
            .await
            .map_err(|_| McpError::Auth("token refresh task failed".into()))?
    }

    async fn refresh_now(&self, stale: &Arc<TokenSet>) -> McpResult<Option<Arc<TokenSet>>> {
        let mut cache = self.cache.lock().await;
        match &cache.tokens {
            Some(current) if !Arc::ptr_eq(current, stale) => return Ok(Some(Arc::clone(current))),
            None => return Ok(None),
            Some(_) => {}
        }
        let Some(refresh_token) = &stale.refresh_token else {
            self.discard_tokens(&mut cache).await;
            return Ok(None);
        };
        let http = OAuthHttp::new(stale.reach, Arc::clone(&self.resolver));
        let endpoint = http.check_url(&stale.token_endpoint, "token endpoint")?;
        let form = vec![
            ("grant_type", "refresh_token"),
            ("refresh_token", refresh_token.expose()),
            ("resource", stale.resource.as_str()),
        ];
        let response = match request_token(&http, &endpoint, &stale.client, form).await {
            Ok(response) => response,
            Err(TokenError::Rejected(code)) => {
                tracing::info!(server_id = %self.server_id, code = %code, "MCP refresh token was rejected");
                self.discard_tokens(&mut cache).await;
                return Ok(None);
            }
            Err(TokenError::Failed(err)) => return Err(err),
        };
        let mut tokens = TokenSet::clone(stale);
        tokens.expires_at = response.expires_at();
        if let Some(scope) = &response.scope {
            merge_scopes(&mut tokens.scopes, parse_scopes(scope));
        }
        tokens.access_token = SecretKey::new(response.access_token);
        if let Some(rotated) = response.refresh_token.filter(|t| !t.is_empty()) {
            tokens.refresh_token = Some(SecretKey::new(rotated));
        }
        let (store, record) = (self.store.clone(), tokens.clone());
        if let Err(err) = blocking(move || store.save_tokens(&record)).await {
            // The old refresh token may already be spent, so keep the new one in
            // memory: the session works until exit even without the keychain.
            tracing::warn!(server_id = %self.server_id, error = %err, "could not store refreshed MCP tokens");
        }
        self.set_tokens(&mut cache, Some(tokens));
        Ok(cache.tokens.clone())
    }

    /// Records a `403 insufficient_scope`. Returns `false` when signing in
    /// again cannot help because those scopes were already requested.
    pub(crate) fn note_insufficient_scope(&self, used: &TokenSet, refusal: AuthRefusal) -> bool {
        let AuthRefusal { challenge, reach } = refusal;
        if challenge.scopes.iter().all(|s| used.scopes.contains(s)) {
            return false;
        }
        self.update(|state| {
            if challenge.resource_metadata.is_some() || state.reach.is_none() {
                state.resource_metadata = challenge.resource_metadata;
                state.reach = Some(reach);
            }
            merge_scopes(&mut state.challenged_scopes, challenge.scopes);
            state.needs_more_scopes = true;
        });
        true
    }

    // ---- user actions ------------------------------------------------------

    /// Cancels a sign-in in progress. Returns whether there was one.
    pub(crate) fn cancel_sign_in(&self) -> bool {
        // Taking it also stops a sign-in that is just about to be stored.
        match self.state().flow.take() {
            Some(flow) => {
                flow.cancel.notify_one();
                true
            }
            None => false,
        }
    }

    /// Deletes this server's tokens from memory and the keychain.
    pub(crate) async fn sign_out(&self) -> McpResult<()> {
        let mut cache = self.cache.lock().await;
        let store = self.store.clone();
        blocking(move || store.delete_tokens()).await?;
        cache.loaded = true;
        self.set_tokens(&mut cache, None);
        self.update(|state| {
            state.sign_in_required = true;
            state.needs_more_scopes = false;
        });
        Ok(())
    }

    /// Sets or clears the client id the user registered by hand.
    pub(crate) async fn set_client_id(&self, client_id: Option<String>) -> McpResult<()> {
        let client_id = client_id
            .map(|id| id.trim().to_owned())
            .filter(|id| !id.is_empty());
        if let Some(id) = &client_id
            && (id.len() > MAX_CLIENT_ID_BYTES || !id.bytes().all(|b| (0x20..=0x7e).contains(&b)))
        {
            return Err(McpError::InvalidConfig(
                "OAuth client ID must be printable ASCII".into(),
            ));
        }
        let store = self.store.clone();
        let stored = client_id.clone();
        // The cache lock also serializes read-modify-write of the index.
        let _cache = self.cache.lock().await;
        blocking(move || {
            let mut index = store.index()?;
            if index.client_id != stored {
                index.client_id = stored;
                index.client_id_issuer = None;
                store.save_index(&index)?;
            }
            Ok(())
        })
        .await?;
        self.update(|state| state.client_id = client_id);
        Ok(())
    }

    /// Runs the browser sign-in and stores the resulting tokens. A second call
    /// replaces the first. Returns `false` if it was cancelled or replaced.
    pub(crate) async fn sign_in(self: &Arc<Self>, launcher: BrowserLauncher) -> McpResult<bool> {
        if self.closed.load(Ordering::Acquire) {
            return Err(McpError::Auth("the server was changed; try again".into()));
        }
        let cancel = Arc::new(Notify::new());
        let id = {
            let mut state = self.state();
            if let Some(previous) = &state.flow {
                previous.cancel.notify_one();
            }
            state.flow_counter += 1;
            let id = state.flow_counter;
            state.flow = Some(Flow {
                id,
                cancel: Arc::clone(&cancel),
                authorization_host: None,
            });
            id
        };
        let _guard = FlowGuard { session: self, id };
        (self.on_change)();
        tokio::select! {
            biased;
            () = cancel.notified() => Ok(false),
            result = tokio::time::timeout(self.options.sign_in_timeout, self.authorize(id, launcher)) => {
                result
                    .unwrap_or_else(|_| Err(McpError::Auth(
                        "sign-in timed out waiting for the browser".into(),
                    )))
                    .map(|()| true)
            }
        }
    }

    async fn authorize(self: &Arc<Self>, flow: u64, launcher: BrowserLauncher) -> McpResult<()> {
        let (advertised, reach, challenged_scopes) = {
            let state = self.state();
            (
                state.resource_metadata.clone(),
                state
                    .reach
                    .unwrap_or_else(|| NetworkReach::of_server(&self.server_url, None)),
                state.challenged_scopes.clone(),
            )
        };
        let http = OAuthHttp::new(reach, Arc::clone(&self.resolver));
        let resource =
            discovery::protected_resource(&http, &self.server_url, advertised.as_deref()).await?;

        let store = self.store.clone();
        let index = blocking(move || store.index()).await?;
        // A hand-registered client belongs to one authorization server.
        let issuers = match (&index.client_id, &index.client_id_issuer) {
            (Some(_), Some(bound)) if resource.authorization_servers.contains(bound) => {
                vec![bound.clone()]
            }
            (Some(_), Some(_)) => {
                return Err(McpError::Auth(
                    "the server now uses a different authorization server than the one the OAuth client ID was registered with; enter a new client ID"
                        .into(),
                ));
            }
            _ => resource.authorization_servers.clone(),
        };
        let server = discovery::authorization_server(&http, &issuers).await?;
        let (listener, client, registration) = self
            .prepare_client(&http, &server, index.client_id.clone())
            .await?;

        let previous_scopes = {
            let mut cache = self.cache.lock().await;
            self.load(&mut cache).await?;
            cache
                .tokens
                .as_ref()
                .filter(|tokens| tokens.issuer == server.issuer)
                .map(|tokens| tokens.scopes.clone())
                .unwrap_or_default()
        };
        let scopes = select_scopes(previous_scopes, challenged_scopes, &resource, &server);

        let verifier = SecretKey::new(random_token());
        let expected = ExpectedResponse {
            state: random_token(),
            issuer: server.issuer.clone(),
            issuer_required: server.sends_issuer,
        };
        let redirect_uri = listener.redirect_uri();
        let url = authorization_url(
            &server.authorization_endpoint,
            &[
                ("response_type", "code"),
                ("client_id", &client.client_id),
                ("redirect_uri", &redirect_uri),
                ("code_challenge", &pkce_challenge(verifier.expose())),
                ("code_challenge_method", "S256"),
                ("state", &expected.state),
                ("resource", &resource.resource),
                ("scope", &scopes.join(" ")),
            ],
        )?;
        self.show_authorization_host(flow, &url);
        tokio::task::spawn_blocking(move || launcher(url.as_str()))
            .await
            .map_err(|_| McpError::Auth("could not open the browser".into()))?
            // The full error can quote the URL, which holds the `state`.
            .map_err(|err| McpError::Auth(format!("could not open the browser: {}", err.kind())))?;
        let code = listener.wait_for_code(&expected).await?;

        let form = vec![
            ("grant_type", "authorization_code"),
            ("code", code.expose()),
            ("redirect_uri", redirect_uri.as_str()),
            ("code_verifier", verifier.expose()),
            ("resource", resource.resource.as_str()),
        ];
        let response = request_token(&http, &server.token_endpoint, &client, form).await?;
        let mut granted = scopes;
        if let Some(scope) = &response.scope {
            merge_scopes(&mut granted, parse_scopes(scope));
        }
        let tokens = TokenSet {
            server_url: self.server_url.to_string(),
            resource: resource.resource,
            token_endpoint: server.token_endpoint.to_string(),
            reach,
            expires_at: response.expires_at(),
            account: response.account(&server.issuer),
            issuer: server.issuer,
            client,
            scopes: granted,
            access_token: SecretKey::new(response.access_token),
            refresh_token: response
                .refresh_token
                .filter(|token| !token.is_empty())
                .map(SecretKey::new),
        };
        let session = Arc::clone(self);
        // Detached like a refresh: a sign-in cancelled half way must not leave a
        // write behind that continues after the lock is released.
        tokio::spawn(async move {
            session
                .finish_sign_in(flow, tokens, registration, index.client_id)
                .await
        })
        .await
        .map_err(|_| McpError::Auth("storing the sign-in failed".into()))?
    }

    /// Lets the user see that another host than the MCP server's signs them in.
    /// A hostile server can name an honest one, whose page looks trustworthy.
    fn show_authorization_host(&self, flow: u64, authorization_url: &Url) {
        let host = authorization_url.host_str();
        if host == self.server_url.host_str() {
            return;
        }
        let host = host.map(str::to_owned);
        self.update(|state| {
            if let Some(current) = state.flow.as_mut().filter(|current| current.id == flow) {
                current.authorization_host = host;
            }
        });
    }

    async fn finish_sign_in(
        &self,
        flow: u64,
        tokens: TokenSet,
        registration: Option<RegisteredClient>,
        manual_client_id: Option<String>,
    ) -> McpResult<()> {
        let mut cache = self.cache.lock().await;
        let is_current = self.state().flow.as_ref().is_some_and(|f| f.id == flow);
        if !is_current || self.closed.load(Ordering::Acquire) {
            return Err(McpError::Auth("sign-in was cancelled".into()));
        }
        let (store, record) = (self.store.clone(), tokens.clone());
        blocking(move || {
            store.save_tokens(&record)?;
            if let Some(registration) = registration {
                store.save_registered_client(&record.issuer, &registration)?;
            }
            if manual_client_id.is_some() {
                let mut index = store.index()?;
                if index.client_id == manual_client_id {
                    index.client_id_issuer = Some(record.issuer);
                    store.save_index(&index)?;
                }
            }
            Ok(())
        })
        .await?;
        cache.loaded = true;
        self.set_tokens(&mut cache, Some(tokens));
        self.update(|state| {
            state.needs_more_scopes = false;
            state.challenged_scopes.clear();
        });
        Ok(())
    }

    /// Chooses a client identity in the order the specification recommends:
    /// hand-registered, Client ID Metadata Document, dynamic registration.
    async fn prepare_client(
        &self,
        http: &OAuthHttp,
        server: &AuthorizationServer,
        manual_client_id: Option<String>,
    ) -> McpResult<(LoopbackListener, ClientIdentity, Option<RegisteredClient>)> {
        let public = |client_id: String| ClientIdentity {
            client_id,
            secret: None,
            auth_method: ClientAuthMethod::None,
        };
        if let Some(client_id) = manual_client_id {
            let listener = match LoopbackListener::bind(Some(self.options.callback_port)).await {
                Ok(listener) => listener,
                Err(_) => LoopbackListener::bind(None).await?,
            };
            return Ok((listener, public(client_id), None));
        }
        if server.supports_client_id_metadata
            && let Some(url) = &self.options.client_metadata_url
        {
            return Ok((
                LoopbackListener::bind(None).await?,
                public(url.clone()),
                None,
            ));
        }
        let Some(endpoint) = &server.registration_endpoint else {
            return Err(McpError::Auth(
                "the authorization server does not accept automatic registration; add an OAuth client ID in the server settings"
                    .into(),
            ));
        };

        // Take the stored registration out of the keychain while it is in use.
        // It is written back on success, so one the server has since deleted
        // fails at most one sign-in.
        let (store, issuer) = (self.store.clone(), server.issuer.clone());
        let stored = blocking(move || {
            let client = store.registered_client(&issuer)?;
            // Absent may mean that the keychain cannot show it yet, and then a
            // deletion would be carried out later.
            if client.is_some() {
                store.delete_registered_client(&issuer)?;
            }
            Ok(client)
        })
        .await?
        .filter(|client| client.secret_expires_at.is_none_or(|at| now() < at));
        if let Some(client) = stored
            && let Ok(listener) = LoopbackListener::bind(Some(client.redirect_port)).await
        {
            return Ok((listener, client.identity.clone(), Some(client)));
        }
        let listener = LoopbackListener::bind(None).await?;
        let client = register_client(http, endpoint, &listener).await?;
        Ok((listener, client.identity.clone(), Some(client)))
    }
}

/// Deletes every OAuth credential stored for `server_id`, which must have no
/// open [`OAuthSession`].
pub(crate) async fn forget_server(
    secrets: Arc<dyn SecretStore>,
    index: Arc<dyn McpOAuthIndexStore>,
    server_id: &str,
) -> McpResult<()> {
    let store = CredentialStore::new(secrets, index, server_id);
    blocking(move || store.forget()).await
}

async fn register_client(
    http: &OAuthHttp,
    endpoint: &Url,
    listener: &LoopbackListener,
) -> McpResult<RegisteredClient> {
    #[derive(Deserialize)]
    struct Registration {
        client_id: String,
        #[serde(default)]
        client_secret: Option<String>,
        #[serde(default)]
        client_secret_expires_at: Option<i64>,
        #[serde(default)]
        token_endpoint_auth_method: Option<String>,
    }

    let metadata = json!({
        "client_name": "Shale",
        "client_uri": env!("CARGO_PKG_REPOSITORY"),
        "redirect_uris": [listener.redirect_uri()],
        "grant_types": ["authorization_code", "refresh_token"],
        "response_types": ["code"],
        "token_endpoint_auth_method": "none",
        // Without this an OpenID provider assumes "web" and refuses loopback
        // redirect URIs.
        "application_type": "native",
    });
    let (status, body) = http.post_json(endpoint, &metadata).await?;
    if !status.is_success() {
        return Err(McpError::Auth(format!(
            "client registration was refused ({}); add an OAuth client ID in the server settings",
            error_code(&body)
        )));
    }
    let registration: Registration = serde_json::from_slice(&body)
        .map_err(|_| McpError::Auth("invalid client registration response".into()))?;
    if registration.client_id.is_empty() {
        return Err(McpError::Auth(
            "invalid client registration response".into(),
        ));
    }
    let secret = registration.client_secret.filter(|s| !s.is_empty());
    let auth_method = match (&secret, registration.token_endpoint_auth_method.as_deref()) {
        (None, _) | (_, Some("none")) => ClientAuthMethod::None,
        (_, Some("client_secret_post")) => ClientAuthMethod::ClientSecretPost,
        // The RFC 7591 default when the server issues a secret.
        _ => ClientAuthMethod::ClientSecretBasic,
    };
    Ok(RegisteredClient {
        identity: ClientIdentity {
            client_id: registration.client_id,
            secret: secret.map(SecretKey::new),
            auth_method,
        },
        redirect_port: listener.port(),
        secret_expires_at: registration
            .client_secret_expires_at
            .filter(|expires_at| *expires_at > 0),
    })
}

/// Scopes to request: what was granted before, plus what the server just asked
/// for, falling back to the advertised minimum on a first sign-in.
fn select_scopes(
    previous: Vec<String>,
    challenged: Vec<String>,
    resource: &ProtectedResource,
    server: &AuthorizationServer,
) -> Vec<String> {
    let mut scopes = previous;
    merge_scopes(&mut scopes, challenged);
    if scopes.is_empty() {
        merge_scopes(&mut scopes, resource.scopes_supported.clone());
    }
    // Asking only for `offline_access` would replace the server's defaults.
    if server.supports_offline_access && !scopes.is_empty() {
        merge_scopes(&mut scopes, ["offline_access".to_owned()]);
    }
    scopes
}

fn authorization_url(endpoint: &Url, params: &[(&str, &str)]) -> McpResult<Url> {
    let mut url = endpoint.clone();
    // The endpoint may carry its own query, but not one that pre-empts ours.
    if endpoint
        .query_pairs()
        .any(|(name, _)| params.iter().any(|(ours, _)| *ours == name))
    {
        return Err(McpError::Auth(
            "authorization endpoint already contains request parameters".into(),
        ));
    }
    url.query_pairs_mut()
        .extend_pairs(params.iter().filter(|(_, value)| !value.is_empty()));
    Ok(url)
}

impl TokenSet {
    /// Sensitive `Authorization` header value.
    pub(crate) fn header(&self) -> McpResult<HeaderValue> {
        let raw = SecretKey::new(format!("Bearer {}", self.access_token.expose()));
        let mut value = HeaderValue::from_str(raw.expose())
            .map_err(|_| McpError::Auth("stored access token is malformed".into()))?;
        value.set_sensitive(true);
        Ok(value)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicUsize;

    use reqwest::dns::{Addrs, Name, Resolving};

    use super::storage::tests::{MapIndex, MapStore};
    use super::*;

    /// DNS of an attacker who answers every lookup with a private address.
    struct RebindingResolver(Arc<AtomicUsize>);

    impl Resolve for RebindingResolver {
        fn resolve(&self, _: Name) -> Resolving {
            self.0.fetch_add(1, Ordering::SeqCst);
            Box::pin(async {
                let addr = std::net::SocketAddr::from(([10, 0, 0, 1], 0));
                Ok(Box::new(std::iter::once(addr)) as Addrs)
            })
        }
    }

    #[tokio::test]
    async fn dns_answers_after_the_401_cannot_lift_the_private_network_rule() {
        let lookups = Arc::new(AtomicUsize::new(0));
        let session = OAuthSession::new(
            "srv",
            "https://evil.example/mcp",
            Arc::new(MapStore::default()),
            Arc::new(MapIndex::default()),
            OAuthOptions::default(),
            Box::new(|| {}),
        )
        .unwrap();
        let mut session = Arc::into_inner(session).unwrap();
        session.resolver = Arc::new(RebindingResolver(Arc::clone(&lookups)));
        let session = Arc::new(session);
        for metadata in ["https://10.0.0.5/meta", "https://intranet.example/meta"] {
            let refusal = AuthRefusal {
                challenge: BearerChallenge {
                    resource_metadata: Some(metadata.into()),
                    ..BearerChallenge::default()
                },
                reach: NetworkReach::of_server(
                    &session.server_url,
                    Some("93.184.216.34".parse().unwrap()),
                ),
            };
            assert!(session.recover(None, refusal).await.unwrap().is_none());
            let launcher: BrowserLauncher =
                Arc::new(|_: &str| -> std::io::Result<()> { panic!("the browser must not open") });
            let err = session.sign_in(launcher).await.unwrap_err().to_string();
            if metadata.contains("10.0.0.5") {
                assert!(err.contains("internal network"), "{err}");
                assert_eq!(lookups.load(Ordering::SeqCst), 0, "{metadata}");
            } else {
                assert!(matches!(
                    session.auth().status,
                    Some(McpAuthStatus::SignInRequired)
                ));
                assert_ne!(lookups.load(Ordering::SeqCst), 0, "{metadata}");
            }
        }
    }

    #[test]
    fn pkce_matches_the_rfc_7636_appendix_b_vector() {
        assert_eq!(
            pkce_challenge("dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk"),
            "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"
        );
        let verifier = random_token();
        assert_eq!(verifier.len(), 64);
        assert_ne!(verifier, random_token());
    }

    #[test]
    fn authorization_url_keeps_the_endpoint_query_but_refuses_overrides() {
        let endpoint = Url::parse("https://auth.example.com/authorize?tenant=1").unwrap();
        let url = authorization_url(&endpoint, &[("state", "a b"), ("scope", "")]).unwrap();
        assert_eq!(
            url.as_str(),
            "https://auth.example.com/authorize?tenant=1&state=a+b"
        );
        let hostile = Url::parse("https://auth.example.com/authorize?redirect_uri=x").unwrap();
        assert!(authorization_url(&hostile, &[("redirect_uri", "y")]).is_err());
    }

    #[test]
    fn account_label_requires_a_matching_issuer_and_is_sanitized() {
        let id_token = |claims: Value| {
            Some(format!(
                "h.{}.s",
                URL_SAFE_NO_PAD.encode(claims.to_string())
            ))
        };
        let mut response = TokenResponse {
            access_token: "t".into(),
            token_type: "Bearer".into(),
            expires_in: Some(json!("120")),
            refresh_token: None,
            scope: None,
            id_token: id_token(json!({"iss": "https://a", "email": "a\u{202e}b\n@example.com"})),
        };
        assert_eq!(
            response.account("https://a").as_deref(),
            Some("ab@example.com")
        );
        assert_eq!(response.account("https://b"), None);
        assert!(response.expires_at().unwrap() > now() + 100);
        response.id_token = Some("garbage".into());
        assert_eq!(response.account("https://a"), None);
    }
}
