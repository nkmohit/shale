//! SSRF-hardened `@url` context fetcher with 512 KiB streaming cap and HTML-to-text extraction.
//!
//! Enforces:
//! - Scheme allowlist (`https://` and `http://` only; rejects `file://`, `ftp://`, `data:`, etc.)
//! - No embedded userinfo (`user:pass@host`)
//! - Strict [`DnsPolicy::PublicOnly`] on both URL host literals and connect-time DNS resolution
//!   (blocks loopback `127.0.0.0/8`/`::1`, cloud metadata `169.254.169.254`, RFC 1918, ULA, CGNAT)
//! - Manual redirect validation (every redirect target re-checked against SSRF rules)
//! - Bounded chunked body reading capped at [`MAX_URL_CONTEXT_BYTES`] (512 KiB)

use std::net::IpAddr;
use std::time::Duration;

use futures::StreamExt as _;
use reqwest::header::{CONTENT_TYPE, LOCATION};
use url::{Host, Url};

use crate::http::{
    CONNECT_TIMEOUT, DnsPolicy, HardenedClient, HttpSendError, ProxyMode, build_hardened_client,
    is_blocked_host,
};

/// Maximum response body bytes read for an `@url` context attachment (512 KiB).
pub const MAX_URL_CONTEXT_BYTES: usize = 512 * 1024;

/// Total request timeout for `@url` context fetches.
pub const URL_CONTEXT_TIMEOUT: Duration = Duration::from_secs(15);

/// Maximum HTTP redirects followed while re-validating every hop against SSRF rules.
pub const MAX_URL_REDIRECTS: usize = 5;

/// Extracted plain-text context fetched from a public web URL.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FetchedUrlContext {
    /// Final validated URL after any redirects.
    pub url: String,
    /// Short display label for the attachment chip (e.g. `example.com/docs`).
    pub label: String,
    /// Clean plain-text / Markdown body (HTML stripped if applicable).
    pub content: String,
    /// Raw UTF-8 byte length of `content`.
    pub size_bytes: u64,
    /// `true` if the upstream response exceeded [`MAX_URL_CONTEXT_BYTES`] and was truncated.
    pub truncated: bool,
}

/// Validates that `raw` is a safe, public HTTP(S) URL suitable for `@url` context ingestion.
///
/// Rejects:
/// - Non-HTTP(S) schemes (`file://`, `ftp://`, `data:`, `javascript:`, etc.)
/// - Control characters or embedded credentials (`user:pass@`)
/// - Loopback, private LAN, link-local / IMDS (`169.254.169.254`), and special-use IPs
/// - Cloud metadata and local-only hostnames (`localhost`, `*.localhost`, `*.local`, `*.lan`,
///   `*.internal`, `metadata.goog`, `instance-data`, single-label hostnames)
pub fn validate_context_url(raw: &str) -> Result<Url, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("URL must not be empty".into());
    }
    if trimmed.bytes().any(|b| b < 0x20 || b == 0x7f) {
        return Err("URL contains invalid control characters".into());
    }
    if let Some((_, rest)) = trimmed.split_once("://") {
        let authority = rest.split(['/', '?', '#']).next().unwrap_or(rest);
        if authority.contains('@') {
            return Err("URLs with embedded credentials (user:pass@) are not allowed".into());
        }
    }

    let parsed = Url::parse(trimmed).map_err(|err| format!("Invalid URL: {err}"))?;
    match parsed.scheme() {
        "https" | "http" => {}
        other => {
            return Err(format!(
                "Unsupported URL scheme `{other}://`; only https:// and http:// are allowed"
            ));
        }
    }

    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err("URLs with embedded credentials are not allowed".into());
    }

    let Some(host) = parsed.host() else {
        return Err("URL must include a host".into());
    };

    if is_blocked_host(&parsed) {
        return Err(format!(
            "Blocked private, loopback, or metadata host: {host}"
        ));
    }

    match host {
        Host::Ipv4(v4) => {
            if !DnsPolicy::PublicOnly.allows(IpAddr::V4(v4)) {
                return Err(format!(
                    "Blocked private, loopback, or metadata IP address: {v4}"
                ));
            }
        }
        Host::Ipv6(v6) => {
            if !DnsPolicy::PublicOnly.allows(IpAddr::V6(v6)) {
                return Err(format!(
                    "Blocked private, loopback, or metadata IP address: {v6}"
                ));
            }
        }
        Host::Domain(domain) => {
            let lower = domain.trim_end_matches('.').to_ascii_lowercase();
            if lower.is_empty()
                || !lower.contains('.')
                || lower == "localhost"
                || lower.ends_with(".localhost")
                || lower.ends_with(".local")
                || lower.ends_with(".lan")
                || lower.ends_with(".internal")
                || lower.ends_with(".home.arpa")
            {
                return Err(format!("Blocked local or internal hostname: {domain}"));
            }
            if let Ok(ip) = lower.parse::<IpAddr>()
                && !DnsPolicy::PublicOnly.allows(ip)
            {
                return Err(format!(
                    "Blocked private, loopback, or metadata IP address: {ip}"
                ));
            }
        }
    }

    Ok(parsed)
}

/// Fetches a public URL using an SSRF-hardened [`HardenedClient`] (`DnsPolicy::PublicOnly`,
/// `DnsProxyGuard` preflight when system HTTP proxies are active, manual redirect validation,
/// and 512 KiB streaming cap) and returns clean plain text.
pub async fn fetch_url_context(raw_url: &str) -> Result<FetchedUrlContext, String> {
    let initial_url = validate_context_url(raw_url)?;
    let client = build_hardened_client(
        ProxyMode::system(),
        Some(URL_CONTEXT_TIMEOUT),
        CONNECT_TIMEOUT,
        DnsPolicy::PublicOnly,
        None,
    )
    .map_err(|err| format!("Failed to build HTTP client: {err}"))?;

    fetch_with_client(&client, initial_url).await
}

async fn fetch_with_client(
    client: &HardenedClient,
    mut current_url: Url,
) -> Result<FetchedUrlContext, String> {
    for _hop in 0..=MAX_URL_REDIRECTS {
        let resp = client
            .get(current_url.clone())
            .header("user-agent", "Shale-Context/1.0")
            .send()
            .await
            .map_err(|err| match err {
                HttpSendError::Preflight(preflight) => {
                    format!("Blocked by SSRF DNS policy: {preflight}")
                }
                HttpSendError::Transport(transport) => {
                    describe_transport_error("Failed to fetch", &current_url, transport)
                }
            })?;

        let status = resp.status();
        if status.is_redirection() {
            let Some(loc) = resp.headers().get(LOCATION).and_then(|v| v.to_str().ok()) else {
                return Err(format!("Redirect ({status}) missing Location header"));
            };
            let next = current_url
                .join(loc)
                .map_err(|err| format!("Invalid redirect target: {err}"))?;
            current_url = validate_context_url(next.as_str())?;
            continue;
        }

        if !status.is_success() {
            return Err(format!("HTTP error {status} fetching URL"));
        }

        return read_bounded_response(&current_url, resp, MAX_URL_CONTEXT_BYTES).await;
    }

    Err(format!("Too many redirects (exceeded {MAX_URL_REDIRECTS})"))
}

/// Describes a failed transfer and names only the scheme and host of `url`.
///
/// `reqwest` appends the full address to its message. After a redirect that can
/// be a signed link, whose path or query is a credential.
fn describe_transport_error(action: &str, url: &Url, err: reqwest::Error) -> String {
    let origin = shale_core::web_origin(url.as_str()).unwrap_or_else(|| "the page".into());
    format!("{action} {origin}: {}", err.without_url())
}

async fn read_bounded_response(
    url: &Url,
    resp: reqwest::Response,
    max_bytes: usize,
) -> Result<FetchedUrlContext, String> {
    let content_type = resp
        .headers()
        .get(CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_ascii_lowercase();

    // Reject obvious binary payloads early via Content-Type.
    if !content_type.is_empty()
        && !content_type.starts_with("text/")
        && !content_type.contains("json")
        && !content_type.contains("xml")
        && !content_type.contains("javascript")
        && !content_type.contains("yaml")
        && !content_type.contains("toml")
    {
        return Err(format!(
            "Unsupported content type `{content_type}` for @url context"
        ));
    }

    let mut raw_bytes = Vec::with_capacity(max_bytes.min(64 * 1024));
    let mut truncated = false;
    let mut stream = resp.bytes_stream();

    while let Some(chunk_res) = stream.next().await {
        let chunk = chunk_res.map_err(|err| {
            describe_transport_error("Error reading response body from", url, err)
        })?;
        let remaining = max_bytes.saturating_sub(raw_bytes.len());
        if chunk.len() > remaining {
            if let Some(slice) = chunk.get(..remaining) {
                raw_bytes.extend_from_slice(slice);
            }
            truncated = true;
            break;
        }
        raw_bytes.extend_from_slice(&chunk);
    }

    if raw_bytes.contains(&0) {
        return Err("Fetched URL returned binary content".into());
    }

    let raw_text = String::from_utf8_lossy(&raw_bytes).into_owned();
    let is_html = content_type.contains("html")
        || raw_text.trim_start().get(..15).is_some_and(|head| {
            let lower = head.to_ascii_lowercase();
            lower.starts_with("<!doctype html") || lower.starts_with("<html")
        });

    let mut content = if is_html {
        strip_html_to_text(&raw_text)
    } else {
        raw_text.trim().to_owned()
    };

    if content.is_empty() {
        return Err("Fetched URL contained no readable text".into());
    }

    if truncated {
        content.push_str("\n\n[Truncated at 512 KiB limit]");
    }

    let size_bytes = content.len() as u64;
    let label = build_url_label(url);

    Ok(FetchedUrlContext {
        url: url.to_string(),
        label,
        content,
        size_bytes,
        truncated,
    })
}

fn build_url_label(url: &Url) -> String {
    let host = url.host_str().unwrap_or("web");
    let path = url.path().trim_end_matches('/');
    if path.is_empty() || path == "/" {
        host.to_owned()
    } else {
        let combined = format!("{host}{path}");
        if combined.chars().count() > 42 {
            let prefix: String = combined.chars().take(41).collect();
            format!("{prefix}…")
        } else {
            combined
        }
    }
}

/// Converts an HTML document into clean, readable plain text by stripping scripts,
/// styles, comments, and markup tags while preserving paragraph boundaries.
#[must_use]
pub fn strip_html_to_text(html: &str) -> String {
    let bytes = html.as_bytes();
    let mut out = String::with_capacity(html.len().min(64 * 1024));
    let mut i = 0usize;
    let mut skip_tag: Option<&'static str> = None;

    while i < bytes.len() {
        if let Some(end_tag) = skip_tag {
            if let Some(rest) = html.get(i..)
                && let Some(found) = find_ascii_case_insensitive(rest, end_tag)
            {
                i += found + end_tag.len();
                skip_tag = None;
                continue;
            }
            break;
        }

        if bytes[i] == b'<' {
            // HTML comment: <!-- ... -->
            if html.get(i..).is_some_and(|s| s.starts_with("<!--")) {
                if let Some(end) = html.get(i + 4..).and_then(|s| s.find("-->")) {
                    i += 4 + end + 3;
                    continue;
                }
                break;
            }

            if let Some(close_rel) = html.get(i + 1..).and_then(|s| s.find('>')) {
                let tag_inner = html.get(i + 1..i + 1 + close_rel).unwrap_or("").trim();
                let tag_name = tag_inner
                    .trim_start_matches('/')
                    .split(|c: char| c.is_whitespace() || c == '/')
                    .next()
                    .unwrap_or("")
                    .to_ascii_lowercase();
                let is_closing = tag_inner.starts_with('/');
                let is_self_closing = tag_inner.ends_with('/');

                if !is_closing && !is_self_closing {
                    skip_tag = match tag_name.as_str() {
                        "script" => Some("</script>"),
                        "style" => Some("</style>"),
                        "noscript" => Some("</noscript>"),
                        "svg" => Some("</svg>"),
                        _ => None,
                    };
                }

                if matches!(
                    tag_name.as_str(),
                    "p" | "div"
                        | "br"
                        | "li"
                        | "tr"
                        | "h1"
                        | "h2"
                        | "h3"
                        | "h4"
                        | "h5"
                        | "h6"
                        | "pre"
                        | "section"
                        | "article"
                        | "blockquote"
                ) && !out.ends_with('\n')
                {
                    out.push('\n');
                }

                i += close_rel + 2;
                continue;
            }
        }

        if let Some(ch) = html.get(i..).and_then(|s| s.chars().next()) {
            out.push(ch);
            i += ch.len_utf8();
        } else {
            break;
        }
    }

    let decoded = decode_html_entities(&out);
    normalize_whitespace(&decoded)
}

fn find_ascii_case_insensitive(haystack: &str, needle: &str) -> Option<usize> {
    let h = haystack.as_bytes();
    let n = needle.as_bytes();
    if n.is_empty() || h.len() < n.len() {
        return None;
    }
    h.windows(n.len()).position(|w| w.eq_ignore_ascii_case(n))
}

fn decode_html_entities(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        let after = &rest[amp..];
        if let Some(semi) = after.find(';')
            && semi <= 10
        {
            let entity = &after[1..semi];
            let replacement = match entity {
                "amp" => Some("&".to_owned()),
                "lt" => Some("<".to_owned()),
                "gt" => Some(">".to_owned()),
                "quot" => Some("\"".to_owned()),
                "apos" | "#39" | "#x27" | "#X27" => Some("'".to_owned()),
                "nbsp" => Some(" ".to_owned()),
                _ if entity.starts_with('#') => decode_numeric_entity(&entity[1..]),
                _ => None,
            };
            if let Some(rep) = replacement {
                out.push_str(&rep);
                rest = &after[semi + 1..];
                continue;
            }
        }
        out.push('&');
        rest = &after[1..];
    }
    out.push_str(rest);
    out
}

fn decode_numeric_entity(spec: &str) -> Option<String> {
    let code = if let Some(hex) = spec.strip_prefix('x').or_else(|| spec.strip_prefix('X')) {
        u32::from_str_radix(hex, 16).ok()?
    } else {
        spec.parse::<u32>().ok()?
    };
    char::from_u32(code).map(|c| c.to_string())
}

fn normalize_whitespace(input: &str) -> String {
    let mut lines: Vec<String> = Vec::new();
    let mut blank_run = 0usize;

    for raw_line in input.lines() {
        let collapsed: String = raw_line.split_whitespace().collect::<Vec<_>>().join(" ");
        if collapsed.is_empty() {
            blank_run += 1;
            if blank_run <= 1 && !lines.is_empty() {
                lines.push(String::new());
            }
        } else {
            blank_run = 0;
            lines.push(collapsed);
        }
    }

    while lines.last().is_some_and(String::is_empty) {
        lines.pop();
    }

    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use axum::{Router, routing::get};
    use tokio::net::TcpListener;

    use super::*;

    #[test]
    fn ssrf_guard_rejects_loopback_metadata_file_and_userinfo_urls() {
        let blocked = [
            "http://127.0.0.1/secret",
            "https://127.0.0.1:8080/api",
            "http://[::1]/",
            "http://localhost:11434/api/tags",
            "http://169.254.169.254/latest/meta-data/",
            "http://10.0.0.5/internal",
            "http://172.16.0.1/",
            "http://192.168.1.1/admin",
            "file:///etc/passwd",
            "ftp://example.com/file.txt",
            "https://user:pass@example.com/docs",
            "https://token@example.com/docs",
            "http://service.internal/health",
            "http://metadata.goog/computeMetadata/v1/",
            "http://metadata.google.internal/computeMetadata/v1/",
            "http://instance-data/latest/meta-data/",
            "http://router.lan/admin",
            "http://intranet/secret",
            "",
        ];

        for raw in blocked {
            let res = validate_context_url(raw);
            assert!(res.is_err(), "expected SSRF guard to reject `{raw}`");
        }
    }

    #[test]
    fn ssrf_guard_accepts_public_https_and_http_urls() {
        let ok = validate_context_url("https://example.com/docs/intro").expect("valid https");
        assert_eq!(ok.host_str(), Some("example.com"));

        let ok_http = validate_context_url("http://93.184.216.34/page").expect("valid public ip");
        assert_eq!(ok_http.scheme(), "http");
    }

    #[test]
    fn html_stripping_removes_scripts_styles_and_tags() {
        let html = r#"<!DOCTYPE html>
        <html>
          <head>
            <title>Guide</title>
            <style>body { color: red; }</style>
            <script>alert("xss")</script>
          </head>
          <body>
            <!-- hidden comment -->
            <svg width="16" height="16" />
            <h1>Shale &amp; GPUI</h1>
            <svg viewBox="0 0 10 10"><path d="M0 0" /></svg>
            <p>Fast &lt;native&gt; chat client.</p>
          </body>
        </html>"#;

        let text = strip_html_to_text(html);
        assert!(text.contains("Shale & GPUI"), "got: {text}");
        assert!(text.contains("Fast <native> chat client."), "got: {text}");
        assert!(!text.contains("alert"), "script leaked: {text}");
        assert!(!text.contains("color: red"), "style leaked: {text}");
        assert!(!text.contains("hidden comment"), "comment leaked: {text}");
    }

    #[tokio::test]
    async fn redirect_to_private_or_metadata_ip_is_blocked() {
        let app = Router::new()
            .route(
                "/to-imds",
                get(|| async {
                    (
                        axum::http::StatusCode::FOUND,
                        [(LOCATION, "http://169.254.169.254/latest/meta-data/")],
                    )
                }),
            )
            .route(
                "/to-private",
                get(|| async {
                    (
                        axum::http::StatusCode::MOVED_PERMANENTLY,
                        [(LOCATION, "http://10.0.0.42/internal")],
                    )
                }),
            )
            .route(
                "/to-metadata-host",
                get(|| async {
                    (
                        axum::http::StatusCode::FOUND,
                        [(LOCATION, "http://metadata.goog/computeMetadata/v1/")],
                    )
                }),
            );
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let client = build_hardened_client(
            ProxyMode::direct(),
            Some(URL_CONTEXT_TIMEOUT),
            CONNECT_TIMEOUT,
            DnsPolicy::LoopbackOnly,
            None,
        )
        .expect("hardened client");

        for path in ["/to-imds", "/to-private", "/to-metadata-host"] {
            let url = Url::parse(&format!("http://{addr}{path}")).expect("url");
            let err = fetch_with_client(&client, url)
                .await
                .expect_err("redirect to private/metadata target must be rejected");
            assert!(
                err.contains("Blocked"),
                "expected SSRF block error for {path}, got: {err}"
            );
        }

        server.abort();
    }

    #[tokio::test]
    async fn proxied_client_preflight_blocks_hostname_resolving_to_private_ip() {
        use reqwest::dns::{Addrs, Name, Resolve, Resolving};
        use std::net::{Ipv4Addr, SocketAddr};
        use std::sync::Arc;

        struct PrivateIpResolver;
        impl Resolve for PrivateIpResolver {
            fn resolve(&self, _name: Name) -> Resolving {
                Box::pin(async move {
                    let addrs = vec![SocketAddr::from((Ipv4Addr::new(10, 0, 0, 8), 0))];
                    Ok(Box::new(addrs.into_iter()) as Addrs)
                })
            }
        }

        let client = build_hardened_client(
            ProxyMode::explicit("http://127.0.0.1:1").expect("proxy"),
            Some(URL_CONTEXT_TIMEOUT),
            CONNECT_TIMEOUT,
            DnsPolicy::PublicOnly,
            Some(Arc::new(PrivateIpResolver)),
        )
        .expect("hardened proxy client");

        let url = validate_context_url("https://public.example.com/docs").expect("valid host");
        let err = fetch_with_client(&client, url)
            .await
            .expect_err("proxied hostname resolving to RFC 1918 must be blocked at preflight");
        assert!(
            err.contains("Blocked by SSRF DNS policy"),
            "expected preflight SSRF rejection, got: {err}"
        );
    }

    #[tokio::test]
    async fn transport_errors_name_only_the_host() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let client = build_hardened_client(
            ProxyMode::direct(),
            Some(URL_CONTEXT_TIMEOUT),
            CONNECT_TIMEOUT,
            DnsPolicy::LoopbackOnly,
            None,
        )
        .expect("hardened client");

        // The server drops the first connection without a reply, and the second
        // one in the middle of the body.
        let replies: [(&[u8], &str); 2] = [
            (b"", "Failed to fetch"),
            (
                b"HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: 100\r\n\r\npartial",
                "Error reading response body",
            ),
        ];
        for (reply, action) in replies {
            let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
            let addr = listener.local_addr().expect("addr");
            let server = tokio::spawn(async move {
                // The client may retry a connection that closed without a reply.
                while let Ok((mut stream, _)) = listener.accept().await {
                    let mut request = [0u8; 4096];
                    let _ = stream.read(&mut request).await;
                    let _ = stream.write_all(reply).await;
                    let _ = stream.shutdown().await;
                }
            });

            let url =
                Url::parse(&format!("http://{addr}/s/p4th-s3cr3t?sig=qu3ry-s3cr3t")).expect("url");
            let err = fetch_with_client(&client, url)
                .await
                .expect_err("a dropped connection must fail");
            assert!(err.starts_with(action), "got: {err}");
            assert!(err.contains(&format!("http://{addr}: ")), "got: {err}");
            assert!(!err.contains("s3cr3t") && !err.contains('?'), "got: {err}");

            server.abort();
        }
    }

    #[tokio::test]
    async fn bounded_response_reader_enforces_512kb_cap() {
        let oversized = "A".repeat(MAX_URL_CONTEXT_BYTES + 64 * 1024);
        let app = Router::new().route(
            "/big",
            get(move || {
                let body = oversized.clone();
                async move { ([(CONTENT_TYPE, "text/plain")], body) }
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let url = Url::parse(&format!("http://{addr}/big")).expect("url");
        let resp = reqwest::Client::new()
            .get(url.clone())
            .send()
            .await
            .expect("send");
        let fetched = read_bounded_response(&url, resp, MAX_URL_CONTEXT_BYTES)
            .await
            .expect("bounded read");

        assert!(fetched.truncated);
        assert!(fetched.content.contains("[Truncated at 512 KiB limit]"));
        assert!(fetched.content.len() <= MAX_URL_CONTEXT_BYTES + 64);

        server.abort();
    }
}
