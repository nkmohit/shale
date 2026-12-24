//! Sign-in to servers that use OAuth.

use std::sync::Arc;

use shale_core::{McpServerAuth, McpServerConfig, McpTransport};

use crate::error::{McpError, McpResult};
use crate::oauth::{self, BrowserLauncher, OAuthSession};

use super::McpManager;

impl McpManager {
    /// Session for the new definition of a server. The old one is kept if it is
    /// for the same URL, because two sessions would use up each other's refresh
    /// token. Otherwise it has finished writing when this returns.
    pub(super) async fn replace_auth_session(
        &self,
        config: &McpServerConfig,
        existed: bool,
    ) -> Option<Arc<OAuthSession>> {
        let auth = self.oauth_session(config);
        if let Ok(previous) = self.auth_session(&config.id) {
            if auth
                .as_ref()
                .is_some_and(|auth| auth.has_same_server(&previous))
            {
                previous.restart().await;
                return Some(previous);
            }
            previous.close().await;
        }
        if existed
            && auth.is_none()
            && let Some(context) = &self.inner.oauth
        {
            // The server no longer signs in with OAuth, so nothing would ever
            // read its old tokens again. If this fails, the index still names
            // them, and deleting the server tries once more.
            let (secrets, index) = (Arc::clone(&context.secrets), Arc::clone(&context.index));
            if let Err(err) = oauth::forget_server(secrets, index, &config.id).await {
                tracing::warn!(server_id = %config.id, error = %err, "could not delete MCP OAuth credentials");
            }
        }
        auth
    }

    /// Builds the OAuth session for a server that can use one: HTTP without an
    /// `Authorization` header of its own.
    fn oauth_session(&self, config: &McpServerConfig) -> Option<Arc<OAuthSession>> {
        let context = self.inner.oauth.as_ref()?;
        let McpTransport::Http { url, headers } = &config.transport else {
            return None;
        };
        if headers
            .keys()
            .any(|name| name.trim().eq_ignore_ascii_case("authorization"))
        {
            return None;
        }
        let inner = Arc::downgrade(&self.inner);
        // An invalid URL is reported by `connect`, which validates it as well.
        OAuthSession::new(
            &config.id,
            url,
            Arc::clone(&context.secrets),
            Arc::clone(&context.index),
            context.options.clone(),
            Box::new(move || {
                if let Some(inner) = inner.upgrade() {
                    inner.bump();
                }
            }),
        )
        .ok()
    }

    /// Signs a server out and deletes all its OAuth credentials, also those that
    /// the OS keychain cannot show yet. Waits for a refresh in progress, which
    /// would otherwise store new tokens afterwards.
    ///
    /// # Errors
    /// Fails if a credential could not be deleted. It can then be tried again.
    pub async fn forget_sign_in(&self, server_id: &str) -> McpResult<()> {
        if let Ok(session) = self.auth_session(server_id) {
            return session.forget().await;
        }
        let Some(context) = &self.inner.oauth else {
            return Ok(());
        };
        let (secrets, index) = (Arc::clone(&context.secrets), Arc::clone(&context.index));
        oauth::forget_server(secrets, index, server_id).await
    }

    /// Looks for a stored sign-in again after the OS keychain became readable.
    /// Returns whether one was found, so that connecting again can help.
    pub async fn reload_sign_in(&self, server_id: &str) -> bool {
        match self.auth_session(server_id) {
            Ok(session) => session.reload().await,
            Err(_) => false,
        }
    }

    pub(super) fn auth_session(&self, server_id: &str) -> McpResult<Arc<OAuthSession>> {
        self.inner
            .servers()
            .iter()
            .find(|s| s.config.id == server_id)
            .and_then(|s| s.auth.clone())
            .ok_or_else(|| {
                McpError::InvalidConfig(format!("server `{server_id}` does not support sign-in"))
            })
    }

    /// Signs in to a remote server through the browser that `launcher` opens,
    /// and stores the tokens. Does not connect (call [`Self::connect`]).
    /// Returns `false` if the user cancelled or started over.
    ///
    /// # Errors
    /// Returns [`McpError::Auth`] when discovery, registration, or validation of
    /// the authorization response fails.
    pub async fn sign_in(&self, server_id: &str, launcher: BrowserLauncher) -> McpResult<bool> {
        self.auth_session(server_id)?.sign_in(launcher).await
    }

    /// Cancels a sign-in in progress; otherwise deletes the server's tokens and
    /// disconnects it. Returns `true` if the server was signed out.
    pub async fn sign_out(&self, server_id: &str) -> McpResult<bool> {
        let session = self.auth_session(server_id)?;
        if session.cancel_sign_in() {
            return Ok(false);
        }
        self.disconnect(server_id).await;
        session.sign_out().await?;
        Ok(true)
    }

    /// Sets or clears the OAuth client ID the user registered for a server.
    pub async fn set_oauth_client_id(
        &self,
        server_id: &str,
        client_id: Option<String>,
    ) -> McpResult<()> {
        self.auth_session(server_id)?.set_client_id(client_id).await
    }

    /// Sign-in state of every server that can use OAuth.
    #[must_use]
    pub fn auth_states(&self) -> Vec<McpServerAuth> {
        self.inner
            .servers()
            .iter()
            .filter_map(|s| s.auth.as_ref().map(|auth| auth.auth()))
            .collect()
    }
}
