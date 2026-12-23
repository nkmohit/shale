//! Keychain persistence for OAuth credentials.
//!
//! Everything lives in the [`SecretStore`]; nothing here reaches SQLite:
//!
//! * `mcp:<server>:oauth:index`: which issuers have entries, which one is
//!   active, and the optional pre-registered client id.
//! * `mcp:<server>:oauth:tokens:<issuer>`: access and refresh token.
//! * `mcp:<server>:oauth:client:<issuer>`: dynamic client registration.
//!
//! Tokens and registrations are keyed by issuer so that credentials from one
//! authorization server are never presented to another. All calls block on OS
//! IPC and must run on a blocking thread.

use std::sync::Arc;

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use shale_core::{CoreResult, SecretKey, SecretStore};

/// Windows Credential Manager caps a value at 2560 bytes of UTF-16, less than
/// many JWT access tokens, so longer records are split across entries there.
const MAX_ENTRY_BYTES: usize = if cfg!(windows) { 1_200 } else { usize::MAX };
const SPLIT_PREFIX: &str = "split:";
/// Bounds how many entries a corrupt header can make this module touch.
const MAX_PARTS: usize = 256;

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
    pub(super) client: ClientIdentity,
    pub(crate) access_token: SecretKey,
    pub(super) refresh_token: Option<SecretKey>,
    /// Unix seconds.
    pub(super) expires_at: Option<i64>,
    /// Union of requested and granted scopes.
    pub(super) scopes: Vec<String>,
    pub(super) account: Option<String>,
}

/// Non-token bookkeeping for one MCP server.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct CredentialIndex {
    #[serde(default)]
    pub(super) active_issuer: Option<String>,
    #[serde(default)]
    pub(super) issuers: Vec<String>,
    /// Client id the user registered by hand.
    #[serde(default)]
    pub(super) client_id: Option<String>,
    /// Issuer `client_id` was first used with. It is never sent to another one.
    #[serde(default)]
    pub(super) client_id_issuer: Option<String>,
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
    prefix: String,
    max_entry_bytes: usize,
}

impl CredentialStore {
    pub(super) fn new(secrets: Arc<dyn SecretStore>, server_id: &str) -> Self {
        Self {
            secrets,
            prefix: format!("mcp:{server_id}:oauth"),
            max_entry_bytes: MAX_ENTRY_BYTES,
        }
    }

    fn index_account(&self) -> String {
        format!("{}:index", self.prefix)
    }

    fn token_account(&self, issuer: &str) -> String {
        format!("{}:tokens:{issuer}", self.prefix)
    }

    fn client_account(&self, issuer: &str) -> String {
        format!("{}:client:{issuer}", self.prefix)
    }

    pub(super) fn index(&self) -> CoreResult<CredentialIndex> {
        Ok(self.read(&self.index_account())?.unwrap_or_default())
    }

    pub(super) fn save_index(&self, index: &CredentialIndex) -> CoreResult<()> {
        self.write(&self.index_account(), index)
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
            client: wire.client.into_identity(),
            access_token: SecretKey::new(wire.access_token),
            refresh_token: wire.refresh_token.map(SecretKey::new),
            expires_at: wire.expires_at,
            scopes: wire.scopes,
            account: wire.account,
        }))
    }

    /// Stores tokens and makes their issuer the active one. The index is
    /// written first so an interrupted write can never orphan a token entry.
    pub(super) fn save_tokens(&self, tokens: &TokenSet) -> CoreResult<()> {
        let mut index = self.index()?;
        let listed = index.issuers.contains(&tokens.issuer);
        if !listed || index.active_issuer.as_ref() != Some(&tokens.issuer) {
            if !listed {
                index.issuers.push(tokens.issuer.clone());
            }
            index.active_issuer = Some(tokens.issuer.clone());
            self.save_index(&index)?;
        }
        self.write(
            &self.token_account(&tokens.issuer),
            &TokenWire {
                server_url: tokens.server_url.clone(),
                issuer: tokens.issuer.clone(),
                resource: tokens.resource.clone(),
                token_endpoint: tokens.token_endpoint.clone(),
                client: ClientWire::from_identity(&tokens.client),
                access_token: tokens.access_token.expose().to_owned(),
                refresh_token: exposed(&tokens.refresh_token),
                expires_at: tokens.expires_at,
                scopes: tokens.scopes.clone(),
                account: tokens.account.clone(),
            },
        )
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
        self.delete(&self.client_account(issuer))
    }

    /// Deletes every token but keeps client registrations for the next sign-in.
    pub(super) fn delete_tokens(&self) -> CoreResult<()> {
        let mut index = self.index()?;
        for issuer in &index.issuers {
            self.delete(&self.token_account(issuer))?;
        }
        if index.active_issuer.take().is_some() {
            self.save_index(&index)?;
        }
        Ok(())
    }

    /// Deletes everything stored for this server.
    pub(super) fn forget(&self) -> CoreResult<()> {
        for issuer in &self.index()?.issuers {
            self.delete(&self.token_account(issuer))?;
            self.delete(&self.client_account(issuer))?;
        }
        self.delete(&self.index_account())
    }

    fn part_account(account: &str, part: usize) -> String {
        format!("{account}#{part}")
    }

    /// Number of continuation entries behind a header value.
    fn part_count(head: &str) -> usize {
        head.strip_prefix(SPLIT_PREFIX)
            .and_then(|n| n.parse().ok())
            .filter(|n| *n <= MAX_PARTS)
            .unwrap_or(0)
    }

    fn read<T: DeserializeOwned>(&self, account: &str) -> CoreResult<Option<T>> {
        let Some(head) = self.secrets.get(account)? else {
            return Ok(None);
        };
        let parts = Self::part_count(head.expose());
        let parsed = if parts == 0 {
            serde_json::from_str(head.expose())
        } else {
            let mut joined = String::new();
            for part in 0..parts {
                if let Some(piece) = self.secrets.get(&Self::part_account(account, part))? {
                    joined.push_str(piece.expose());
                }
            }
            serde_json::from_str(SecretKey::new(joined).expose())
        };
        // A damaged record means signing in again, not a broken server.
        Ok(parsed
            .inspect_err(|_| tracing::warn!("ignoring unreadable MCP OAuth keychain record"))
            .ok())
    }

    fn write<T: Serialize>(&self, account: &str, value: &T) -> CoreResult<()> {
        let json = SecretKey::new(serde_json::to_string(value).map_err(|_| {
            shale_core::CoreError::SecretStoreUnavailable("could not encode credentials".into())
        })?);
        let previous_parts = self
            .secrets
            .get(account)?
            .map_or(0, |head| Self::part_count(head.expose()));
        let mut written = 0;
        if json.len() <= self.max_entry_bytes {
            self.secrets.set(account, &json)?;
        } else {
            let mut rest = json.expose();
            while !rest.is_empty() {
                let mut cut = rest.len().min(self.max_entry_bytes);
                while !rest.is_char_boundary(cut) {
                    cut -= 1;
                }
                let (piece, tail) = rest.split_at(cut);
                self.secrets.set(
                    &Self::part_account(account, written),
                    &SecretKey::new(piece),
                )?;
                rest = tail;
                written += 1;
            }
            self.secrets
                .set(account, &SecretKey::new(format!("{SPLIT_PREFIX}{written}")))?;
        }
        for part in written..previous_parts {
            self.secrets.delete(&Self::part_account(account, part))?;
        }
        Ok(())
    }

    fn delete(&self, account: &str) -> CoreResult<()> {
        let parts = self
            .secrets
            .get(account)?
            .map_or(0, |head| Self::part_count(head.expose()));
        for part in 0..parts {
            self.secrets.delete(&Self::part_account(account, part))?;
        }
        self.secrets.delete(account)
    }
}

#[cfg(test)]
pub(super) mod tests {
    use std::collections::BTreeMap;
    use std::sync::Mutex;

    use super::*;

    #[derive(Default)]
    pub(crate) struct MapStore(pub(crate) Mutex<BTreeMap<String, SecretKey>>);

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
            client: ClientIdentity {
                client_id: "client".into(),
                secret: None,
                auth_method: ClientAuthMethod::None,
            },
            access_token: SecretKey::new(access),
            refresh_token: Some(SecretKey::new("refresh-é")),
            expires_at: Some(10),
            scopes: vec!["a".into()],
            account: None,
        }
    }

    #[test]
    fn tokens_are_scoped_to_their_issuer_and_server_url() {
        let secrets = Arc::new(MapStore::default());
        let store = CredentialStore::new(secrets.clone(), "srv");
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
    fn long_records_are_split_rejoined_and_fully_deleted() {
        let secrets = Arc::new(MapStore::default());
        let mut store = CredentialStore::new(secrets.clone(), "srv");
        store.max_entry_bytes = 64;
        let long = "x".repeat(1_000);
        store
            .save_tokens(&tokens("https://a.example", &long))
            .unwrap();
        assert!(secrets.0.lock().unwrap().values().all(|v| v.len() <= 64));
        let load = |store: &CredentialStore| {
            store
                .active_tokens("https://mcp.example.com/mcp")
                .unwrap()
                .unwrap()
        };
        let loaded = load(&store);
        assert_eq!(loaded.access_token.expose(), long);
        assert_eq!(loaded.refresh_token.unwrap().expose(), "refresh-é");

        // A shorter record leaves no stale continuation behind.
        store
            .save_tokens(&tokens("https://a.example", "short"))
            .unwrap();
        assert_eq!(load(&store).access_token.expose(), "short");
        store.forget().unwrap();
        assert!(secrets.0.lock().unwrap().is_empty());
    }
}
