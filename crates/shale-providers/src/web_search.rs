//! Search backends behind the built-in `web_search` tool: SearXNG, Brave, Tavily, and Kagi.
//!
//! Requests use the same hardened HTTP clients as chat providers (URL
//! validation, connect-time DNS checks, no redirects, bounded JSON bodies).
//! API keys travel only in request headers.

use reqwest::header::{ACCEPT, AUTHORIZATION, HeaderMap, HeaderName, HeaderValue};
use serde_json::{Value, json};
use shale_core::provider::{ProviderKind, SecretKey};
use shale_core::web_search::{WebSearchBackend, WebSearchConfig, WebSearchResult};
use url::Url;

use crate::error::ProviderError;
use crate::html_text::strip_html_to_text;
use crate::http::{
    HardenedClient, HttpClientPool, ReqCtx, RetryRule, get_json, join_url, sensitive_header,
    validate_base_url,
};

/// Results returned when the model does not ask for a specific number.
pub const DEFAULT_WEB_SEARCH_RESULTS: usize = 5;

/// Most results one search may return.
pub const MAX_WEB_SEARCH_RESULTS: usize = 10;

const MAX_TITLE_CHARS: usize = 200;
const MAX_SNIPPET_CHARS: usize = 600;

/// Client for one configured search backend.
#[derive(Debug, Clone)]
pub struct WebSearchClient {
    backend: WebSearchBackend,
    base_url: String,
    api_key: Option<SecretKey>,
    http: HardenedClient,
}

impl WebSearchClient {
    /// Builds a client for `config.backend`.
    ///
    /// `base_url_override` replaces the backend's public API base URL (used by
    /// tests against a local mock server).
    ///
    /// # Errors
    /// Returns [`ProviderError::InvalidConfig`] when the SearXNG URL or the
    /// backend's API key is missing, or the URL fails validation.
    pub fn new(
        config: &WebSearchConfig,
        api_key: Option<SecretKey>,
        pool: &HttpClientPool,
        base_url_override: Option<&str>,
    ) -> Result<Self, ProviderError> {
        let backend = config.backend;
        let label = backend.label();
        let api_key = api_key.filter(|key| !key.is_empty());
        if backend.keychain_account().is_some() && api_key.is_none() {
            return Err(ProviderError::InvalidConfig(format!(
                "{label}: API key is not configured"
            )));
        }
        let raw_url = base_url_override.unwrap_or(match backend {
            WebSearchBackend::Searxng => config.searxng_url.trim(),
            WebSearchBackend::Brave => "https://api.search.brave.com/res/v1/web",
            WebSearchBackend::Tavily => "https://api.tavily.com",
            WebSearchBackend::Kagi => "https://kagi.com/api/v1",
        });
        if raw_url.is_empty() {
            return Err(ProviderError::InvalidConfig(format!(
                "{label}: instance URL is not configured"
            )));
        }
        // SearXNG is commonly self-hosted on the LAN, so it gets the same URL
        // rules as local inference servers. Backends that receive a key must
        // use HTTPS (or loopback).
        let url_rules = match backend {
            WebSearchBackend::Searxng => ProviderKind::Ollama,
            _ => ProviderKind::OpenAi,
        };
        let base = validate_base_url(url_rules, raw_url, api_key.is_some()).map_err(|err| {
            ProviderError::InvalidConfig(match err {
                ProviderError::InvalidConfig(message) => {
                    message.replacen(url_rules.display_name(), label, 1)
                }
                other => other.to_string(),
            })
        })?;
        let (_, http) = pool.get_or_build(base.bypass_proxy(), base.dns_policy(url_rules))?;
        Ok(Self {
            backend,
            base_url: base.url,
            api_key,
            http,
        })
    }

    /// Names the service that receives the queries. A SearXNG instance is shown with
    /// its host, because anyone can run one.
    #[must_use]
    pub fn destination(&self) -> String {
        let label = self.backend.label();
        let host = Url::parse(&self.base_url)
            .ok()
            .and_then(|url| url.host_str().map(str::to_owned));
        match (self.backend, host) {
            (WebSearchBackend::Searxng, Some(host)) => format!("{label} ({host})"),
            _ => label.to_owned(),
        }
    }

    /// Runs one search. Most backends charge for each one, so it is sent again only if the
    /// service says that it did not run.
    ///
    /// Returns at most `max_results` (capped at
    /// [`MAX_WEB_SEARCH_RESULTS`]) HTTP(S) results.
    ///
    /// # Errors
    /// Returns [`ProviderError`] on transport, HTTP status, or payload errors.
    pub async fn search(
        &self,
        query: &str,
        max_results: usize,
    ) -> Result<Vec<WebSearchResult>, ProviderError> {
        let limit = max_results.clamp(1, MAX_WEB_SEARCH_RESULTS);
        let headers = self.headers()?;
        let ctx = ReqCtx {
            label: self.backend.label(),
            secret: self.api_key.as_ref(),
            retry: RetryRule::Transient,
        };
        let endpoint = join_url(&self.base_url, "search");

        let response = match self.backend {
            WebSearchBackend::Searxng | WebSearchBackend::Brave => {
                let mut url = Url::parse(&endpoint).map_err(|err| {
                    ProviderError::InvalidConfig(format!("{}: {err}", self.backend.label()))
                })?;
                {
                    let mut params = url.query_pairs_mut();
                    params.append_pair("q", query);
                    if self.backend == WebSearchBackend::Searxng {
                        params.append_pair("format", "json");
                    } else {
                        params.append_pair("count", &limit.to_string());
                    }
                }
                get_json_billed(|| self.http.get(url.clone()).headers(headers.clone()), &ctx).await
            }
            WebSearchBackend::Tavily | WebSearchBackend::Kagi => {
                let limit_field = if self.backend == WebSearchBackend::Tavily {
                    "max_results"
                } else {
                    "limit"
                };
                let body = json!({ "query": query, limit_field: limit });
                get_json_billed(
                    || {
                        self.http
                            .post(&endpoint)
                            .headers(headers.clone())
                            .json(&body)
                    },
                    &ctx,
                )
                .await
            }
        };

        let payload = response.map_err(|err| match err {
            // Stock SearXNG only enables HTML output and answers 403 to `format=json`.
            ProviderError::Auth { .. } | ProviderError::Http { status: 403, .. }
                if self.backend == WebSearchBackend::Searxng =>
            {
                ProviderError::InvalidConfig(
                    "SearXNG refused the request; add `json` to `search.formats` in its settings.yml"
                        .into(),
                )
            }
            other => other,
        })?;
        parse_results(self.backend, &payload, limit)
    }

    fn headers(&self) -> Result<HeaderMap, ProviderError> {
        let mut headers = HeaderMap::new();
        headers.insert(ACCEPT, HeaderValue::from_static("application/json"));
        if let Some(key) = &self.api_key {
            let label = self.backend.label();
            match self.backend {
                WebSearchBackend::Searxng => {}
                WebSearchBackend::Brave => {
                    headers.insert(
                        HeaderName::from_static("x-subscription-token"),
                        sensitive_header("", key, label)?,
                    );
                }
                WebSearchBackend::Tavily | WebSearchBackend::Kagi => {
                    headers.insert(AUTHORIZATION, sensitive_header("Bearer ", key, label)?);
                }
            }
        }
        Ok(headers)
    }
}

fn parse_results(
    backend: WebSearchBackend,
    payload: &Value,
    limit: usize,
) -> Result<Vec<WebSearchResult>, ProviderError> {
    let (list_path, snippet_field) = match backend {
        WebSearchBackend::Searxng | WebSearchBackend::Tavily => ("/results", "content"),
        WebSearchBackend::Brave => ("/web/results", "description"),
        WebSearchBackend::Kagi => ("/data/search", "snippet"),
    };
    let Some(items) = payload.pointer(list_path) else {
        // Brave and Kagi leave the section out when nothing matched.
        return if payload.is_object() {
            Ok(Vec::new())
        } else {
            Err(ProviderError::Protocol(format!(
                "{}: unexpected search response",
                backend.label()
            )))
        };
    };
    let text = |item: &Value, field: &str, max_chars: usize| -> String {
        let raw = item.get(field).and_then(Value::as_str).unwrap_or_default();
        // Brave and Kagi mark matches with HTML tags and entities.
        let plain = match backend {
            WebSearchBackend::Brave | WebSearchBackend::Kagi => strip_html_to_text(raw),
            WebSearchBackend::Searxng | WebSearchBackend::Tavily => raw.to_owned(),
        };
        let one_line = plain.split_whitespace().collect::<Vec<_>>().join(" ");
        one_line.chars().take(max_chars).collect()
    };
    Ok(items
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|item| {
            let url = Url::parse(item.get("url")?.as_str()?).ok()?;
            if !matches!(url.scheme(), "http" | "https") {
                return None;
            }
            let title = text(item, "title", MAX_TITLE_CHARS);
            Some(WebSearchResult {
                title: if title.is_empty() {
                    url.host_str().unwrap_or("web").to_owned()
                } else {
                    title
                },
                url: url.to_string(),
                snippet: text(item, snippet_field, MAX_SNIPPET_CHARS),
            })
        })
        .take(limit)
        .collect())
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use axum::Router;
    use axum::extract::Request;
    use axum::http::StatusCode;
    use axum::response::IntoResponse as _;

    use super::*;

    const KEY: &str = "test-search-key-000";

    type Seen = Arc<Mutex<Vec<(String, HeaderMap, String)>>>;

    async fn mock_backend(status: StatusCode, reply: Value) -> (String, Seen) {
        let seen: Seen = Arc::default();
        let log = Arc::clone(&seen);
        let app = Router::new().fallback(move |req: Request| {
            let log = Arc::clone(&log);
            let reply = reply.clone();
            async move {
                let (parts, body) = req.into_parts();
                let body = axum::body::to_bytes(body, 64 * 1024).await.unwrap();
                log.lock().unwrap().push((
                    format!("{} {}", parts.method, parts.uri),
                    parts.headers,
                    String::from_utf8(body.to_vec()).unwrap(),
                ));
                (status, axum::Json(reply)).into_response()
            }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await });
        (format!("http://{addr}"), seen)
    }

    fn client(backend: WebSearchBackend, url: &str) -> WebSearchClient {
        let config = WebSearchConfig {
            backend,
            ..WebSearchConfig::default()
        };
        let key = backend.keychain_account().map(|_| SecretKey::new(KEY));
        WebSearchClient::new(&config, key, &HttpClientPool::new(), Some(url)).unwrap()
    }

    #[tokio::test]
    async fn each_backend_sends_its_wire_format_and_parses_results() {
        let hit = |snippet_field: &str| {
            json!([
                { "title": "Rust &amp; <strong>GPUI</strong>", "url": "https://example.com/a",
                  snippet_field: "First hit" },
                { "title": "Bad scheme", "url": "javascript:alert(1)", snippet_field: "x" },
                { "title": "Second", "url": "https://example.com/b", snippet_field: "Second hit" },
                { "title": "Third", "url": "https://example.com/c", snippet_field: "Third hit" },
            ])
        };
        let cases = [
            (
                WebSearchBackend::Searxng,
                json!({ "results": hit("content") }),
                "GET /search?q=rust+ui&format=json",
                None,
            ),
            (
                WebSearchBackend::Brave,
                json!({ "web": { "results": hit("description") } }),
                "GET /search?q=rust+ui&count=2",
                Some(("x-subscription-token", KEY.to_owned())),
            ),
            (
                WebSearchBackend::Tavily,
                json!({ "results": hit("content") }),
                "POST /search",
                Some(("authorization", format!("Bearer {KEY}"))),
            ),
            (
                WebSearchBackend::Kagi,
                json!({ "data": { "search": hit("snippet") } }),
                "POST /search",
                Some(("authorization", format!("Bearer {KEY}"))),
            ),
        ];
        for (backend, reply, expected_request, expected_auth) in cases {
            let (url, seen) = mock_backend(StatusCode::OK, reply).await;
            let results = client(backend, &url).search("rust ui", 2).await.unwrap();

            let urls: Vec<_> = results.iter().map(|r| r.url.as_str()).collect();
            assert_eq!(
                urls,
                ["https://example.com/a", "https://example.com/b"],
                "{backend:?}"
            );
            assert_eq!(results[0].snippet, "First hit");
            if matches!(backend, WebSearchBackend::Brave | WebSearchBackend::Kagi) {
                assert_eq!(results[0].title, "Rust & GPUI");
            }

            let seen = seen.lock().unwrap();
            let (request, headers, body) = &seen[0];
            assert_eq!(request, expected_request);
            if let Some((name, value)) = expected_auth {
                assert_eq!(headers[name], value.as_str());
            }
            if request.starts_with("POST") {
                let body: Value = serde_json::from_str(body).unwrap();
                assert_eq!(body["query"], "rust ui");
            }
        }
    }

    #[tokio::test]
    async fn search_that_may_have_run_is_not_sent_again() {
        for status in [500, 502, 503, 504, 529] {
            let status = StatusCode::from_u16(status).unwrap();
            for backend in [WebSearchBackend::Brave, WebSearchBackend::Tavily] {
                let (url, seen) = mock_backend(status, json!({})).await;
                client(backend, &url).search("q", 1).await.unwrap_err();
                assert_eq!(seen.lock().unwrap().len(), 1, "{backend:?} {status}");
            }
        }
    }

    #[tokio::test]
    async fn search_without_an_answer_is_not_sent_again() {
        use tokio::io::AsyncReadExt as _;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let requests = Arc::new(Mutex::new(0));
        let counter = Arc::clone(&requests);
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let _ = stream.read(&mut [0; 4096]).await;
                *counter.lock().unwrap() += 1;
            }
        });
        client(WebSearchBackend::Brave, &url)
            .search("q", 1)
            .await
            .unwrap_err();
        assert_eq!(*requests.lock().unwrap(), 1);
    }

    #[tokio::test]
    async fn search_that_did_not_run_is_sent_again() {
        for status in [
            StatusCode::TOO_MANY_REQUESTS,
            StatusCode::SERVICE_UNAVAILABLE,
        ] {
            let requests = Arc::new(Mutex::new(0));
            let counter = Arc::clone(&requests);
            let app = Router::new().fallback(move || {
                let mut requests = counter.lock().unwrap();
                *requests += 1;
                let reply = if *requests == 1 {
                    (status, [("retry-after", "0")]).into_response()
                } else {
                    axum::Json(json!({})).into_response()
                };
                async move { reply }
            });
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = format!("http://{}", listener.local_addr().unwrap());
            tokio::spawn(async move { axum::serve(listener, app).await });

            client(WebSearchBackend::Brave, &url)
                .search("q", 1)
                .await
                .unwrap();
            assert_eq!(*requests.lock().unwrap(), 2, "{status}");
        }
    }

    #[tokio::test]
    async fn api_key_is_redacted_from_debug_and_upstream_errors() {
        let (url, _) = mock_backend(
            StatusCode::BAD_REQUEST,
            json!({ "error": format!("bad token {KEY}") }),
        )
        .await;
        let client = client(WebSearchBackend::Brave, &url);
        assert!(!format!("{client:?}").contains(KEY));
        let err = client.search("q", 1).await.unwrap_err();
        assert!(!format!("{err} {err:?}").contains(KEY), "{err}");
    }

    #[tokio::test]
    async fn searxng_without_json_output_explains_the_fix() {
        let (url, _) = mock_backend(StatusCode::FORBIDDEN, json!({})).await;
        let err = client(WebSearchBackend::Searxng, &url)
            .search("q", 1)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("search.formats"), "{err}");
    }

    #[test]
    fn missing_or_unsafe_configuration_is_rejected() {
        let pool = HttpClientPool::new();
        let build = |backend, url: &str| {
            let config = WebSearchConfig {
                backend,
                searxng_url: url.into(),
                ..WebSearchConfig::default()
            };
            WebSearchClient::new(&config, None, &pool, None)
        };
        for backend in [
            WebSearchBackend::Brave,
            WebSearchBackend::Tavily,
            WebSearchBackend::Kagi,
        ] {
            let err = build(backend, "").unwrap_err().to_string();
            assert!(err.contains("API key is not configured"), "{err}");
        }
        for url in [
            "",
            "ftp://example.com",
            "http://169.254.169.254",
            "http://search.example.com",
        ] {
            let err = build(WebSearchBackend::Searxng, url).unwrap_err();
            assert!(err.to_string().contains("SearXNG"), "{url}: {err}");
        }
        for url in ["http://127.0.0.1:8888", "http://192.168.1.20:8888"] {
            assert!(build(WebSearchBackend::Searxng, url).is_ok(), "{url}");
        }
    }
}
