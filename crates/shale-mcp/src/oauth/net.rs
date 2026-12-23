//! SSRF-guarded HTTP for OAuth endpoints.
//!
//! The MCP server chooses every URL fetched here, so they are held to a
//! stricter policy than the endpoint the user typed in: on top of the shared
//! blocked ranges, a server on the public internet cannot point Shale at a
//! loopback or private address, and a server on a private network cannot point
//! it at loopback.

use std::io;
use std::net::{IpAddr, SocketAddr};
use std::str::FromStr;
use std::sync::Arc;
use std::time::Duration;

use futures::StreamExt;
use reqwest::dns::{Addrs, Name, Resolve, Resolving};
use reqwest::header::{ACCEPT, AUTHORIZATION, HeaderValue};
use reqwest::{Client, RequestBuilder, StatusCode, Url};
use serde::de::DeserializeOwned;

use crate::error::{McpError, McpResult};
use crate::http::{build_guarded_client, is_loopback_host, is_loopback_ip, validate_endpoint_url};
use crate::proxy_dns::DnsProxyGuard;

const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_BODY_BYTES: usize = 256 * 1024;

/// Where the MCP server itself lives, which bounds where it may send Shale.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NetworkReach {
    Loopback,
    Private,
    Public,
}

fn is_private_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => v4.is_private(),
        IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(v4) => v4.is_private(),
            // Unique local addresses, fc00::/7.
            None => (v6.segments()[0] & 0xfe00) == 0xfc00,
        },
    }
}

impl NetworkReach {
    fn of(ip: IpAddr) -> Self {
        if is_loopback_ip(ip) {
            Self::Loopback
        } else if is_private_ip(ip) {
            Self::Private
        } else {
            Self::Public
        }
    }

    fn permits(self, ip: IpAddr) -> bool {
        match self {
            Self::Loopback => true,
            Self::Private => Self::of(ip) != Self::Loopback,
            Self::Public => Self::of(ip) == Self::Public,
        }
    }
}

/// Rejects DNS answers outside `reach`. [`build_guarded_client`] wraps this in
/// the shared validating resolver, so both policies see the dialed addresses.
struct ReachResolver {
    inner: Arc<dyn Resolve>,
    reach: NetworkReach,
}

impl Resolve for ReachResolver {
    fn resolve(&self, name: Name) -> Resolving {
        let inner = Arc::clone(&self.inner);
        let reach = self.reach;
        Box::pin(async move {
            let addrs: Vec<SocketAddr> = inner.resolve(name).await?.collect();
            if let Some(addr) = addrs.iter().find(|addr| !reach.permits(addr.ip())) {
                return Err(Box::new(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    format!(
                        "resolved IP `{}` is on an internal network the MCP server is not part of",
                        addr.ip()
                    ),
                ))
                    as Box<dyn std::error::Error + Send + Sync>);
            }
            Ok(Box::new(addrs.into_iter()) as Addrs)
        })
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
}

impl OAuthHttp {
    /// Determines how far `server_url` may send Shale. A name that does not
    /// resolve gets the strictest policy.
    pub(super) async fn for_server(server_url: &Url, resolver: Arc<dyn Resolve>) -> Self {
        let reach = if is_loopback_host(server_url) {
            NetworkReach::Loopback
        } else if let Some(ip) = ip_literal(server_url) {
            NetworkReach::of(ip)
        } else {
            let lookup = async {
                let name = Name::from_str(server_url.host_str()?).ok()?;
                let mut addrs = resolver.resolve(name).await.ok()?.peekable();
                addrs.peek()?;
                // One public answer is enough to treat the server as public.
                addrs
                    .all(|addr| is_private_ip(addr.ip()))
                    .then_some(NetworkReach::Private)
            };
            tokio::time::timeout(REQUEST_TIMEOUT, lookup)
                .await
                .ok()
                .flatten()
                .unwrap_or(NetworkReach::Public)
        };
        Self { resolver, reach }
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

    fn client(&self, url: &Url) -> McpResult<(Client, DnsProxyGuard)> {
        let resolver = Arc::new(ReachResolver {
            inner: Arc::clone(&self.resolver),
            reach: self.reach,
        });
        build_guarded_client(url, resolver, None, false)
    }

    async fn send(
        &self,
        url: &Url,
        build: impl FnOnce(&Client) -> RequestBuilder,
    ) -> McpResult<(StatusCode, Vec<u8>)> {
        let (client, guard) = self.client(url)?;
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
    use super::*;

    struct FixedResolver(&'static str);

    impl Resolve for FixedResolver {
        fn resolve(&self, _name: Name) -> Resolving {
            let addr = SocketAddr::new(self.0.parse().unwrap(), 0);
            Box::pin(async move { Ok(Box::new(std::iter::once(addr)) as Addrs) })
        }
    }

    async fn http_for(server: &str, server_ip: &'static str) -> OAuthHttp {
        OAuthHttp::for_server(
            &Url::parse(server).unwrap(),
            Arc::new(FixedResolver(server_ip)),
        )
        .await
    }

    #[tokio::test]
    async fn server_supplied_urls_cannot_reach_a_more_internal_network() {
        let public = http_for("https://mcp.example.com/mcp", "93.184.216.34").await;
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

        let private = http_for("https://mcp.corp.example/mcp", "10.1.2.3").await;
        assert!(private.check_url("https://10.0.0.5/x", "u").is_ok());
        assert!(private.check_url("https://127.0.0.1/x", "u").is_err());
        assert!(private.check_url("https://169.254.169.254/x", "u").is_err());

        let loopback = http_for("http://127.0.0.1:9/mcp", "93.184.216.34").await;
        assert!(loopback.check_url("http://127.0.0.1:10/x", "u").is_ok());
        assert!(
            loopback
                .check_url("https://169.254.169.254/x", "u")
                .is_err()
        );
    }

    #[tokio::test]
    async fn dns_answers_on_an_internal_network_are_refused_at_connect_time() {
        let mut http = http_for("https://mcp.example.com/mcp", "93.184.216.34").await;
        http.resolver = Arc::new(FixedResolver("192.168.1.10"));
        let resolver = ReachResolver {
            inner: Arc::clone(&http.resolver),
            reach: http.reach,
        };
        let refused = resolver
            .resolve(Name::from_str("auth.example.com").unwrap())
            .await;
        assert!(refused.is_err());

        // The same resolver backs the real client, so the request fails too.
        let url = http
            .check_url("https://auth.example.com/meta", "u")
            .unwrap();
        let fetched = http.get_json::<serde_json::Value>(&url, "metadata").await;
        assert!(matches!(fetched, Err(McpError::Http(_))), "{fetched:?}");
    }
}
