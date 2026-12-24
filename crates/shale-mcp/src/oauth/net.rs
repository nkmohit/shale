//! SSRF-guarded HTTP for OAuth endpoints.
//!
//! The MCP server chooses every URL fetched here, so they are held to a
//! stricter policy than the endpoint the user typed in: on top of the shared
//! blocked ranges, a server on the public internet cannot point Shale at a
//! loopback or private address, and a server on a private network cannot point
//! it at loopback. [`OAuthHttp::check_url`] applies this to IP addresses in URLs
//! and the shared connect-time guard to the addresses that names resolve to.

use std::net::IpAddr;
use std::sync::Arc;
use std::time::Duration;

use futures::StreamExt;
use reqwest::dns::Resolve;
use reqwest::header::{ACCEPT, AUTHORIZATION, HeaderValue};
use reqwest::{Client, RequestBuilder, StatusCode, Url};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use shale_net::{
    DnsPolicy, DnsProxyGuard, is_loopback_host, is_loopback_ip, is_on_own_network, is_private_ip,
};

use crate::error::{McpError, McpResult};
use crate::http::{build_guarded_client, validate_endpoint_url};

const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_BODY_BYTES: usize = 256 * 1024;

/// Where the MCP server itself lives, which bounds where it may send Shale.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum NetworkReach {
    Loopback,
    Private,
    /// The strictest rule, so it also applies when the place is unknown.
    #[default]
    Public,
}

impl NetworkReach {
    /// Places the server at `url`. `peer` is the address that sent its answer,
    /// or `None` if that is unknown or the address of a proxy.
    ///
    /// The name is never looked up again for this. Whoever controls it could
    /// answer that lookup with a private address and lift the rule.
    pub(crate) fn of_server(url: &Url, peer: Option<IpAddr>) -> Self {
        if is_loopback_host(url) {
            Self::Loopback
        } else if ip_literal(url)
            .or(peer)
            .is_some_and(|ip| is_private_ip(ip) || (!is_loopback_ip(ip) && is_on_own_network(ip)))
        {
            Self::Private
        } else {
            Self::Public
        }
    }

    fn permits(self, ip: IpAddr) -> bool {
        match self {
            Self::Loopback => true,
            Self::Private => !is_loopback_ip(ip),
            Self::Public => DnsPolicy::PublicSite.allows(ip),
        }
    }

    /// Rule for the addresses that the host of `url` resolves to.
    fn dns_policy(self, url: &Url) -> DnsPolicy {
        if is_loopback_host(url) {
            DnsPolicy::LoopbackOnly
        } else if self == Self::Public {
            DnsPolicy::PublicSite
        } else {
            DnsPolicy::PrivateOrPublic
        }
    }
}

fn ip_literal(url: &Url) -> Option<IpAddr> {
    url.host_str()?
        .trim_start_matches('[')
        .trim_end_matches(']')
        .parse()
        .ok()
}

/// Client credentials presented to the token endpoint in a header.
pub(super) struct BasicAuth<'a> {
    pub(super) user: &'a str,
    pub(super) password: &'a str,
}

pub(super) struct OAuthHttp {
    resolver: Arc<dyn Resolve>,
    reach: NetworkReach,
    /// Proxy used instead of the configured one, for tests.
    explicit_proxy: Option<String>,
}

impl OAuthHttp {
    /// `reach` bounds where every request of this instance may go.
    pub(super) fn new(reach: NetworkReach, resolver: Arc<dyn Resolve>) -> Self {
        Self {
            resolver,
            reach,
            explicit_proxy: None,
        }
    }

    /// Validates a server-supplied URL before it is fetched or opened.
    pub(super) fn check_url(&self, raw: &str, what: &str) -> McpResult<Url> {
        let url = validate_endpoint_url(raw).map_err(|err| {
            let reason = match err {
                McpError::InvalidConfig(reason) => reason,
                other => other.to_string(),
            };
            McpError::Auth(format!("{what} was rejected: {reason}"))
        })?;
        let outside_reach = match ip_literal(&url) {
            Some(ip) => !self.reach.permits(ip),
            None => is_loopback_host(&url) && self.reach != NetworkReach::Loopback,
        };
        if outside_reach {
            return Err(McpError::Auth(format!(
                "{what} was rejected: it points to an internal network the MCP server is not part of"
            )));
        }
        if url.fragment().is_some() {
            return Err(McpError::Auth(format!(
                "{what} was rejected: it must not contain a fragment"
            )));
        }
        Ok(url)
    }

    async fn client(&self, url: &Url) -> McpResult<(Client, DnsProxyGuard)> {
        let (url, policy) = (url.clone(), self.reach.dns_policy(url));
        let (resolver, proxy) = (Arc::clone(&self.resolver), self.explicit_proxy.clone());
        // Reads the OS proxy settings and certificate store, which block.
        tokio::task::spawn_blocking(move || {
            build_guarded_client(&url, policy, resolver, proxy.as_deref(), false)
        })
        .await
        .map_err(|err| McpError::Http(format!("client setup failed: {err}")))?
    }

    async fn send(
        &self,
        url: &Url,
        build: impl FnOnce(&Client) -> RequestBuilder,
    ) -> McpResult<(StatusCode, Vec<u8>)> {
        let (client, guard) = self.client(url).await?;
        guard
            .preflight(url, REQUEST_TIMEOUT)
            .await
            .map_err(|err| McpError::Http(err.to_string()))?;
        let response = build(&client)
            .timeout(REQUEST_TIMEOUT)
            .header(ACCEPT, "application/json")
            .send()
            .await?;
        let status = response.status();
        let mut body = Vec::new();
        let mut stream = response.bytes_stream();
        while let Some(chunk) = stream.next().await {
            let chunk = chunk?;
            if body.len() + chunk.len() > MAX_BODY_BYTES {
                return Err(McpError::ResponseTooLarge(MAX_BODY_BYTES));
            }
            body.extend_from_slice(&chunk);
        }
        Ok((status, body))
    }

    /// Fetches a JSON document. Returns `None` for a non-`200` answer so callers
    /// can try the next well-known location.
    pub(super) async fn get_json<T: DeserializeOwned>(
        &self,
        url: &Url,
        what: &str,
    ) -> McpResult<Option<T>> {
        let (status, body) = self.send(url, |client| client.get(url.clone())).await?;
        if status != StatusCode::OK {
            return Ok(None);
        }
        serde_json::from_slice(&body)
            .map(Some)
            .map_err(|_| McpError::Auth(format!("{what} is not a valid JSON document")))
    }

    pub(super) async fn post_json(
        &self,
        url: &Url,
        body: &serde_json::Value,
    ) -> McpResult<(StatusCode, Vec<u8>)> {
        self.send(url, |client| client.post(url.clone()).json(body))
            .await
    }

    pub(super) async fn post_form(
        &self,
        url: &Url,
        form: &[(&str, &str)],
        basic: Option<BasicAuth<'_>>,
    ) -> McpResult<(StatusCode, Vec<u8>)> {
        self.send(url, |client| {
            let request = client.post(url.clone()).form(form);
            match basic {
                Some(auth) => {
                    // RFC 6749 §2.3.1 form-encodes both parts before Base64.
                    let encode = |raw: &str| -> String {
                        url::form_urlencoded::byte_serialize(raw.as_bytes()).collect()
                    };
                    let mut header = basic_header(&encode(auth.user), &encode(auth.password));
                    header.set_sensitive(true);
                    request.header(AUTHORIZATION, header)
                }
                None => request,
            }
        })
        .await
    }
}

fn basic_header(user: &str, password: &str) -> HeaderValue {
    use base64::Engine as _;
    let encoded = base64::engine::general_purpose::STANDARD.encode(format!("{user}:{password}"));
    HeaderValue::from_str(&format!("Basic {encoded}"))
        .unwrap_or_else(|_| HeaderValue::from_static("Basic"))
}

#[cfg(test)]
mod tests {
    use std::io;
    use std::net::SocketAddr;
    use std::str::FromStr as _;

    use reqwest::dns::{Addrs, Name, Resolving};
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    use tokio::net::TcpListener;

    use super::*;

    /// Answers from a fixed table of names.
    struct TableResolver(&'static [(&'static str, &'static str)]);

    impl Resolve for TableResolver {
        fn resolve(&self, name: Name) -> Resolving {
            let found = self.0.iter().find(|(host, _)| *host == name.as_str());
            let addr = found.map(|(_, ip)| SocketAddr::new(ip.parse().unwrap(), 0));
            Box::pin(async move {
                let addr = addr.ok_or_else(|| io::Error::other("unknown test name"))?;
                Ok(Box::new(std::iter::once(addr)) as Addrs)
            })
        }
    }

    fn url(raw: &str) -> Url {
        Url::parse(raw).unwrap()
    }

    fn http(reach: NetworkReach) -> OAuthHttp {
        OAuthHttp::new(reach, Arc::new(TableResolver(&[])))
    }

    #[test]
    fn the_place_of_a_server_comes_from_the_address_that_answered() {
        let ip = |raw: &str| Some(raw.parse::<IpAddr>().unwrap());
        for (server, peer, expected) in [
            ("http://127.0.0.1:9/mcp", None, NetworkReach::Loopback),
            ("http://localhost:9/mcp", None, NetworkReach::Loopback),
            ("https://10.0.0.1/mcp", None, NetworkReach::Private),
            ("https://[fd12::1]/mcp", None, NetworkReach::Private),
            (
                "https://93.184.216.34/mcp",
                ip("10.0.0.1"),
                NetworkReach::Public,
            ),
            (
                "https://mcp.corp.example/mcp",
                ip("10.0.0.1"),
                NetworkReach::Private,
            ),
            (
                "https://mcp.example.com/mcp",
                ip("93.184.216.34"),
                NetworkReach::Public,
            ),
            // Unknown, for example behind a proxy.
            ("https://mcp.corp.example/mcp", None, NetworkReach::Public),
            // A name never earns loopback access from the address behind it.
            (
                "https://mcp.example.com/mcp",
                ip("127.0.0.1"),
                NetworkReach::Public,
            ),
        ] {
            assert_eq!(
                NetworkReach::of_server(&url(server), peer),
                expected,
                "{server}"
            );
        }
    }

    #[test]
    fn server_supplied_urls_cannot_reach_a_more_internal_network() {
        let public = http(NetworkReach::Public);
        for blocked in [
            "https://127.0.0.1/x",
            "https://localhost/x",
            "https://10.0.0.5/x",
            "https://[fd12::1]/x",
            "https://[::ffff:192.168.1.1]/x",
            "https://169.254.169.254/latest/meta-data",
            "https://metadata.google.internal/x",
            "https://100.100.100.200/x",
            "http://auth.example.com/x",
            "http://127.0.0.1/x",
            "file:///etc/passwd",
            "javascript:alert(1)",
            "https://user:pw@auth.example.com/x",
            "https://auth.example.com/x#frag",
        ] {
            assert!(
                matches!(
                    public.check_url(blocked, "test URL"),
                    Err(McpError::Auth(_))
                ),
                "{blocked}"
            );
        }
        assert!(public.check_url("https://auth.example.com/x", "u").is_ok());

        let private = http(NetworkReach::Private);
        assert!(private.check_url("https://10.0.0.5/x", "u").is_ok());
        assert!(private.check_url("https://127.0.0.1/x", "u").is_err());
        assert!(private.check_url("https://169.254.169.254/x", "u").is_err());

        let loopback = http(NetworkReach::Loopback);
        assert!(loopback.check_url("http://127.0.0.1:10/x", "u").is_ok());
        assert!(
            loopback
                .check_url("https://169.254.169.254/x", "u")
                .is_err()
        );
    }

    #[tokio::test]
    async fn dns_answers_on_an_internal_network_are_refused_at_connect_time() {
        const NAMES: &[(&str, &str)] = &[
            ("lan.example.com", "192.168.1.10"),
            ("rebound.example.com", "127.0.0.1"),
            ("metadata.example.com", "169.254.169.254"),
        ];
        for (reach, host) in [
            (NetworkReach::Public, "lan.example.com"),
            (NetworkReach::Public, "rebound.example.com"),
            (NetworkReach::Public, "metadata.example.com"),
            (NetworkReach::Private, "rebound.example.com"),
            (NetworkReach::Private, "metadata.example.com"),
            (NetworkReach::Loopback, "rebound.example.com"),
        ] {
            let http = OAuthHttp::new(reach, Arc::new(TableResolver(NAMES)));
            let target = http
                .check_url(&format!("https://{host}/meta"), "u")
                .unwrap();
            let guard = DnsProxyGuard::new(
                Arc::clone(&http.resolver),
                reach.dns_policy(&target),
                shale_net::ProxyCheck::Never,
            );
            let name = Name::from_str(host).unwrap();
            assert!(
                guard.resolver_for(&target).resolve(name).await.is_err(),
                "{reach:?} {host}"
            );
            // The same guard backs the real client, so the request fails too.
            let fetched = http
                .get_json::<serde_json::Value>(&target, "metadata")
                .await;
            assert!(matches!(fetched, Err(McpError::Http(_))), "{fetched:?}");
        }
        assert_eq!(
            NetworkReach::Private.dns_policy(&url("https://auth.corp.example/x")),
            DnsPolicy::PrivateOrPublic
        );
    }

    /// The proxy is named, and its name resolves to an address that the policy
    /// for a public server refuses. Only the proxy itself may use it.
    #[tokio::test]
    async fn sign_in_works_through_a_proxy_given_by_name() {
        const NAMES: &[(&str, &str)] = &[
            ("proxy.corp.example", "127.0.0.1"),
            ("auth.example.com", "93.184.216.34"),
            ("lan.example.com", "192.168.1.10"),
        ];
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let (seen_tx, mut seen) = tokio::sync::mpsc::unbounded_channel();
        let proxy = tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let mut head = vec![0u8; 1024];
                let n = stream.read(&mut head).await.unwrap_or(0);
                let _ = seen_tx.send(String::from_utf8_lossy(&head[..n]).into_owned());
                let _ = stream
                    .write_all(b"HTTP/1.1 502 Bad Gateway\r\ncontent-length: 0\r\n\r\n")
                    .await;
            }
        });

        let mut http = OAuthHttp::new(NetworkReach::Public, Arc::new(TableResolver(NAMES)));
        http.explicit_proxy = Some(format!("http://proxy.corp.example:{port}"));

        // A target on the local network is refused before the proxy hears of it.
        for refused in ["https://lan.example.com/r", "https://proxy.corp.example/r"] {
            let target = http.check_url(refused, "u").unwrap();
            let sent = http.post_json(&target, &serde_json::json!({})).await;
            assert!(
                matches!(sent, Err(McpError::Http(_))),
                "{refused}: {sent:?}"
            );
        }
        assert!(
            seen.try_recv().is_err(),
            "a refused target reached the proxy"
        );

        let target = http.check_url("https://auth.example.com/t", "u").unwrap();
        let sent = http
            .post_form(&target, &[("refresh_token", "secret-value")], None)
            .await;
        assert!(sent.is_err(), "the test proxy refuses to connect");
        let request = seen.recv().await.unwrap();
        assert!(
            request.starts_with("CONNECT auth.example.com:443 "),
            "{request}"
        );
        assert!(!request.contains("secret-value"));
        proxy.abort();
    }
}
