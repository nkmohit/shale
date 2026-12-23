//! Built-in web search configuration, result type, and reserved tool identifiers.

use serde::{Deserialize, Serialize};

/// Reserved server id under which the built-in web tools are offered.
///
/// The approval gate, `Always allow` grants, and tool-call records all scope
/// tools by server id, so the built-in tools need one that no MCP server can use.
pub const BUILTIN_WEB_SERVER_ID: &str = "shale_web";

/// Name of the built-in search tool.
pub const WEB_SEARCH_TOOL: &str = "web_search";

/// Name of the built-in page fetch tool.
pub const WEB_FETCH_TOOL: &str = "web_fetch";

/// Search service queried by the built-in `web_search` tool.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WebSearchBackend {
    /// Self-hosted SearXNG instance (no API key).
    #[default]
    Searxng,
    Brave,
    Tavily,
    Kagi,
}

impl WebSearchBackend {
    /// Every supported backend, in settings display order.
    pub const ALL: &'static [Self] = &[Self::Searxng, Self::Brave, Self::Tavily, Self::Kagi];

    /// Human-readable name.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Searxng => "SearXNG",
            Self::Brave => "Brave",
            Self::Tavily => "Tavily",
            Self::Kagi => "Kagi",
        }
    }

    /// Keychain account holding this backend's API key, or `None` when the
    /// backend does not use one.
    #[must_use]
    pub const fn keychain_account(self) -> Option<&'static str> {
        match self {
            Self::Searxng => None,
            Self::Brave => Some("web-search:brave"),
            Self::Tavily => Some("web-search:tavily"),
            Self::Kagi => Some("web-search:kagi"),
        }
    }
}

/// Persisted web search preferences. API keys are never stored here.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct WebSearchConfig {
    /// Whether web tools are offered to the model. Off by default.
    pub enabled: bool,
    /// Service used by the built-in `web_search` tool.
    pub backend: WebSearchBackend,
    /// Base URL of the SearXNG instance (for example `http://127.0.0.1:8888`).
    pub searxng_url: String,
    /// Use the model provider's own server-side search when it has one. Off by
    /// default: the provider bills each search and runs it without asking.
    pub prefer_native: bool,
}

impl WebSearchConfig {
    /// Trims the SearXNG URL and strips control characters from it.
    pub fn sanitize(&mut self) {
        self.searxng_url = self
            .searxng_url
            .trim()
            .chars()
            .filter(|c| !c.is_control())
            .collect();
    }
}

/// One web page returned by a search backend or cited by a provider.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WebSearchResult {
    pub title: String,
    pub url: String,
    pub snippet: String,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::AppPreferences;

    #[test]
    fn web_search_is_off_by_default_and_for_older_preferences() {
        assert!(!AppPreferences::default().web_search.enabled);
        let older: AppPreferences = serde_json::from_str(r#"{"is_dark":true}"#).unwrap();
        assert_eq!(older.web_search, WebSearchConfig::default());
        // Turning web search on must not opt into billed, unapproved searches.
        let enabled: AppPreferences =
            serde_json::from_str(r#"{"web_search":{"enabled":true}}"#).unwrap();
        assert!(enabled.web_search.enabled && !enabled.web_search.prefer_native);
    }

    #[test]
    fn keyed_backends_use_distinct_keychain_accounts() {
        let accounts: std::collections::HashSet<_> = WebSearchBackend::ALL
            .iter()
            .filter_map(|b| b.keychain_account())
            .collect();
        assert_eq!(accounts.len(), 3);
        assert_eq!(WebSearchBackend::Searxng.keychain_account(), None);
    }
}
