//! Persistence of OAuth credentials.
//!
//! Secrets live only in the [`SecretStore`]:
//!
//! * `mcp:<server>:oauth:tokens:<issuer>`: access and refresh token.
//! * `mcp:<server>:oauth:client:<issuer>`: dynamic client registration.
//!
//! Which of them exist is recorded in the secret-free [`McpOAuthIndex`], outside
//! the secret store. An entry that is absent and one that the OS keychain cannot
//! show yet look the same, so nothing here depends on the difference: names come
//! from the index, and an entry is never read to decide what to delete.
//!
//! Tokens and registrations are keyed by issuer so that credentials from one
//! authorization server are never presented to another. All calls block on OS
//! IPC or disk I/O and must run on a blocking thread.

use std::sync::Arc;

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use shale_core::{CoreResult, McpOAuthIndex, McpOAuthIndexStore, SecretKey, SecretStore};

use super::net::NetworkReach;

/// How the client authenticates to the token endpoint.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum ClientAuthMethod {
    None,
    ClientSecretPost,
    ClientSecretBasic,
}

/// OAuth client identity together with its token-endpoint authentication.
#[derive(Debug, Clone)]
pub(super) struct ClientIdentity {
    pub(super) client_id: String,
    pub(super) secret: Option<SecretKey>,
    pub(super) auth_method: ClientAuthMethod,
}

/// A dynamic registration, bound to the loopback port it was made for.
#[derive(Debug, Clone)]
pub(super) struct RegisteredClient {
    pub(super) identity: ClientIdentity,
    pub(super) redirect_port: u16,
    /// Unix seconds after which `identity.secret` is no longer valid.
    pub(super) secret_expires_at: Option<i64>,
}

/// Tokens plus everything needed to use and refresh them safely.
#[derive(Debug, Clone)]
pub(crate) struct TokenSet {
    /// Canonical MCP server URL the tokens were obtained for.
    pub(super) server_url: String,
    pub(super) issuer: String,
    pub(super) resource: String,
    pub(super) token_endpoint: String,
    /// Where the server was when it asked for this sign-in. Refreshing sends
    /// Shale no further than that.
    pub(super) reach: NetworkReach,
    pub(super) client: ClientIdentity,
    pub(crate) access_token: SecretKey,
    pub(super) refresh_token: Option<SecretKey>,
    /// Unix seconds.
    pub(super) expires_at: Option<i64>,
    /// Union of requested and granted scopes.
    pub(super) scopes: Vec<String>,
    pub(super) account: Option<String>,
}

// `SecretKey` is deliberately not serializable, so records cross into JSON
// through these private mirrors and leave as one `SecretKey`.
#[derive(Serialize, Deserialize)]
struct ClientWire {
    client_id: String,
    secret: Option<String>,
    auth_method: ClientAuthMethod,
    #[serde(default)]
    redirect_port: u16,
    #[serde(default)]
    secret_expires_at: Option<i64>,
}

#[derive(Serialize, Deserialize)]
struct TokenWire {
    server_url: String,
    issuer: String,
    resource: String,
    token_endpoint: String,
    #[serde(default)]
    reach: NetworkReach,
    client: ClientWire,
    access_token: String,
    refresh_token: Option<String>,
    expires_at: Option<i64>,
    scopes: Vec<String>,
    account: Option<String>,
}

fn exposed(secret: &Option<SecretKey>) -> Option<String> {
    secret.as_ref().map(|s| s.expose().to_owned())
}

impl ClientWire {
    fn from_identity(identity: &ClientIdentity) -> Self {
        Self {
            client_id: identity.client_id.clone(),
            secret: exposed(&identity.secret),
            auth_method: identity.auth_method,
            redirect_port: 0,
            secret_expires_at: None,
        }
    }

    fn into_identity(self) -> ClientIdentity {
        ClientIdentity {
            client_id: self.client_id,
            secret: self.secret.map(SecretKey::new),
            auth_method: self.auth_method,
        }
    }
}

#[derive(Clone)]
pub(super) struct CredentialStore {
    secrets: Arc<dyn SecretStore>,
    index: Arc<dyn McpOAuthIndexStore>,
    server_id: String,
}

impl CredentialStore {
    pub(super) fn new(
        secrets: Arc<dyn SecretStore>,
        index: Arc<dyn McpOAuthIndexStore>,
        server_id: &str,
    ) -> Self {
        Self {
            secrets,
            index,
            server_id: server_id.to_owned(),
        }
    }

    fn token_account(&self, issuer: &str) -> String {
        format!("mcp:{}:oauth:tokens:{issuer}", self.server_id)
    }

    fn client_account(&self, issuer: &str) -> String {
        format!("mcp:{}:oauth:client:{issuer}", self.server_id)
    }

    pub(super) fn index(&self) -> CoreResult<McpOAuthIndex> {
        self.index.load_mcp_oauth_index(&self.server_id)
    }

    pub(super) fn save_index(&self, index: &McpOAuthIndex) -> CoreResult<()> {
        self.index.save_mcp_oauth_index(&self.server_id, index)
    }

    /// Tokens of the active issuer. Records that do not match the issuer or
    /// `server_url` they are filed under are ignored.
    pub(super) fn active_tokens(&self, server_url: &str) -> CoreResult<Option<TokenSet>> {
        let Some(issuer) = self.index()?.active_issuer else {
            return Ok(None);
        };
        let Some(wire) = self.read::<TokenWire>(&self.token_account(&issuer))? else {
            return Ok(None);
        };
        if wire.issuer != issuer || wire.server_url != server_url {
            return Ok(None);
        }
        Ok(Some(TokenSet {
            server_url: wire.server_url,
            issuer: wire.issuer,
            resource: wire.resource,
            token_endpoint: wire.token_endpoint,
            reach: wire.reach,
            client: wire.client.into_identity(),
            access_token: SecretKey::new(wire.access_token),
            refresh_token: wire.refresh_token.map(SecretKey::new),
            expires_at: wire.expires_at,
            scopes: wire.scopes,
            account: wire.account,
        }))
    }

    /// Stores tokens and makes their issuer the active one. The index names the
    /// issuer before its entry is written, so an interrupted write can never
    /// orphan one, and it becomes active only once the entry exists.
    pub(super) fn save_tokens(&self, tokens: &TokenSet) -> CoreResult<()> {
        let mut index = self.index()?;
        if !index.issuers.contains(&tokens.issuer) {
            index.issuers.push(tokens.issuer.clone());
            self.save_index(&index)?;
        }
        self.write(
            &self.token_account(&tokens.issuer),
            &TokenWire {
                server_url: tokens.server_url.clone(),
                issuer: tokens.issuer.clone(),
                resource: tokens.resource.clone(),
                token_endpoint: tokens.token_endpoint.clone(),
                reach: tokens.reach,
                client: ClientWire::from_identity(&tokens.client),
                access_token: tokens.access_token.expose().to_owned(),
                refresh_token: exposed(&tokens.refresh_token),
                expires_at: tokens.expires_at,
                scopes: tokens.scopes.clone(),
                account: tokens.account.clone(),
            },
        )?;
        if index.active_issuer.as_ref() != Some(&tokens.issuer) {
            index.active_issuer = Some(tokens.issuer.clone());
            self.save_index(&index)?;
        }
        Ok(())
    }

    pub(super) fn registered_client(&self, issuer: &str) -> CoreResult<Option<RegisteredClient>> {
        let wire: Option<ClientWire> = self.read(&self.client_account(issuer))?;
        Ok(wire.map(|wire| RegisteredClient {
            redirect_port: wire.redirect_port,
            secret_expires_at: wire.secret_expires_at,
            identity: wire.into_identity(),
        }))
    }

    /// Stores a registration. The issuer must already be in the index.
    pub(super) fn save_registered_client(
        &self,
        issuer: &str,
        client: &RegisteredClient,
    ) -> CoreResult<()> {
        let mut wire = ClientWire::from_identity(&client.identity);
        wire.redirect_port = client.redirect_port;
        wire.secret_expires_at = client.secret_expires_at;
        self.write(&self.client_account(issuer), &wire)
    }

    pub(super) fn delete_registered_client(&self, issuer: &str) -> CoreResult<()> {
        self.secrets.delete(&self.client_account(issuer))
    }

    /// Deletes every token but keeps client registrations for the next sign-in.
    pub(super) fn delete_tokens(&self) -> CoreResult<()> {
        let mut index = self.index()?;
        for issuer in &index.issuers {
            self.secrets.delete(&self.token_account(issuer))?;
        }
        if index.active_issuer.take().is_some() {
            self.save_index(&index)?;
        }
        Ok(())
    }

    /// Deletes everything stored for this server. The index goes last, so that a
    /// failed deletion can be repeated.
    pub(super) fn forget(&self) -> CoreResult<()> {
        for issuer in &self.index()?.issuers {
            self.secrets.delete(&self.token_account(issuer))?;
            self.secrets.delete(&self.client_account(issuer))?;
        }
        self.save_index(&McpOAuthIndex::default())
    }

    fn read<T: DeserializeOwned>(&self, account: &str) -> CoreResult<Option<T>> {
        let Some(json) = self.secrets.get(account)? else {
            return Ok(None);
        };
        // A damaged record means signing in again, not a broken server.
        Ok(serde_json::from_str(json.expose())
            .inspect_err(|_| tracing::warn!("ignoring unreadable MCP OAuth keychain record"))
            .ok())
    }

    fn write<T: Serialize>(&self, account: &str, value: &T) -> CoreResult<()> {
        let json = SecretKey::new(serde_json::to_string(value).map_err(|_| {
            shale_core::CoreError::SecretStoreUnavailable("could not encode credentials".into())
        })?);
        self.secrets.set(account, &json)
    }
}

#[cfg(test)]
pub(super) mod tests {
    use std::collections::BTreeMap;
    use std::sync::Mutex;

    use super::*;

    #[derive(Default)]
    pub(crate) struct MapStore(Mutex<BTreeMap<String, SecretKey>>);

    #[derive(Default)]
    pub(crate) struct MapIndex(Mutex<BTreeMap<String, McpOAuthIndex>>);

    impl McpOAuthIndexStore for MapIndex {
        fn load_mcp_oauth_index(&self, server_id: &str) -> CoreResult<McpOAuthIndex> {
            Ok(self
                .0
                .lock()
                .unwrap()
                .get(server_id)
                .cloned()
                .unwrap_or_default())
        }
        fn save_mcp_oauth_index(&self, server_id: &str, index: &McpOAuthIndex) -> CoreResult<()> {
            self.0
                .lock()
                .unwrap()
                .insert(server_id.to_owned(), index.clone());
            Ok(())
        }
    }

    impl SecretStore for MapStore {
        fn get(&self, account: &str) -> CoreResult<Option<SecretKey>> {
            Ok(self.0.lock().unwrap().get(account).cloned())
        }
        fn set(&self, account: &str, secret: &SecretKey) -> CoreResult<()> {
            self.0
                .lock()
                .unwrap()
                .insert(account.to_owned(), secret.clone());
            Ok(())
        }
        fn delete(&self, account: &str) -> CoreResult<()> {
            self.0.lock().unwrap().remove(account);
            Ok(())
        }
    }

    fn tokens(issuer: &str, access: &str) -> TokenSet {
        TokenSet {
            server_url: "https://mcp.example.com/mcp".into(),
            issuer: issuer.into(),
            resource: "https://mcp.example.com/mcp".into(),
            token_endpoint: format!("{issuer}/token"),
            reach: NetworkReach::Private,
            client: ClientIdentity {
                client_id: "client".into(),
                secret: None,
                auth_method: ClientAuthMethod::None,
            },
            access_token: SecretKey::new(access),
            refresh_token: Some(SecretKey::new("refresh")),
            expires_at: Some(10),
            scopes: vec!["a".into()],
            account: None,
        }
    }

    #[test]
    fn tokens_are_scoped_to_their_issuer_and_server_url() {
        let secrets = Arc::new(MapStore::default());
        let store = CredentialStore::new(secrets.clone(), Arc::new(MapIndex::default()), "srv");
        store
            .save_tokens(&tokens("https://a.example", "one"))
            .unwrap();
        store
            .save_tokens(&tokens("https://b.example", "two"))
            .unwrap();
        let active = store
            .active_tokens("https://mcp.example.com/mcp")
            .unwrap()
            .unwrap();
        assert_eq!(active.issuer, "https://b.example");
        assert_eq!(active.access_token.expose(), "two");
        assert_eq!(active.reach, NetworkReach::Private);
        assert!(
            store
                .active_tokens("https://other.example.com/mcp")
                .unwrap()
                .is_none()
        );

        store.forget().unwrap();
        assert!(secrets.0.lock().unwrap().is_empty());
    }

    #[test]
    fn deletion_names_every_entry_even_while_none_can_be_read() {
        /// A keychain that cannot show its entries yet but records deletions.
        #[derive(Default)]
        struct Unreadable(MapStore);
        impl SecretStore for Unreadable {
            fn get(&self, _: &str) -> CoreResult<Option<SecretKey>> {
                Ok(None)
            }
            fn set(&self, account: &str, secret: &SecretKey) -> CoreResult<()> {
                self.0.set(account, secret)
            }
            fn delete(&self, account: &str) -> CoreResult<()> {
                self.0.delete(account)
            }
        }

        let secrets = Arc::new(Unreadable::default());
        let index = Arc::new(MapIndex::default());
        let store = CredentialStore::new(secrets.clone(), index.clone(), "srv");
        for issuer in ["https://a.example", "https://b.example"] {
            let tokens = tokens(issuer, "one");
            store.save_tokens(&tokens).unwrap();
            store
                .save_registered_client(
                    issuer,
                    &RegisteredClient {
                        identity: tokens.client,
                        redirect_port: 1,
                        secret_expires_at: None,
                    },
                )
                .unwrap();
        }
        let stored = |secrets: &Unreadable| secrets.0.0.lock().unwrap().len();
        assert_eq!(stored(&secrets), 4);
        store.forget().unwrap();
        assert_eq!(stored(&secrets), 0);
        assert_eq!(
            index.load_mcp_oauth_index("srv").unwrap(),
            McpOAuthIndex::default()
        );
    }
}
