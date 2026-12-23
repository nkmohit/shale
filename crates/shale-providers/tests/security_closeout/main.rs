//! Security closeout regression tests for `shale-providers`:
//! - Issue #51: expanded SSRF CIDR matrix + connect-time DNS-rebinding defense
//!   in `http.rs` and `updater.rs` (preserving loopback only for local/mock clients)
//! - Issue #53: Gemini 3 fallback tool-result prompt-injection framing & XML escaping
//! - Issue #55 (Gemini): `sanitize_openapi_schema` / `sanitize_node` depth cap
//!   surviving 500-deep nested schemas without stack overflow

#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::collections::HashMap;

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

use std::sync::Arc;

use std::sync::atomic::{AtomicUsize, Ordering};

use std::time::Duration;

use axum::Router;

use axum::body::Body;

use axum::http::StatusCode;

use axum::response::Response;

use axum::routing::{get, post};

use bytes::Bytes;

use futures::StreamExt;

use reqwest::dns::{Addrs, Name, Resolve, Resolving};

use serde_json::{Value, json};

use shale_core::ids::ConversationId;

use shale_core::mcp::{ToolApprovalState, ToolCallOutput, ToolCallRecord};

use shale_core::provider::{ModelParams, ProviderConfig, ProviderKind, SecretKey};

use shale_core::tree::{Message, MessageStatus};

use shale_providers::updater::{
    UpdateChecker, UpdateError, UpdateStatus, validate_asset_redirect_url,
};

use shale_providers::{
    AnthropicProvider, ChatRequest, DnsPolicy, GeminiProvider, LlmProvider, MAX_SCHEMA_DEPTH,
    OpenAiProvider, ProviderError, StreamPart, ValidatingDnsResolver, build_provider,
    detect_local_servers_at, format_fallback_tool_result, is_blocked_ip, is_loopback_ip,
    is_private_ip, sanitize_openapi_schema,
};

use tokio::net::TcpListener;

use tokio::sync::Mutex;

use tokio_util::sync::CancellationToken;

mod proxy_and_replay_isolation;
mod ssrf_and_dns_rebinding;

struct StaticResolver {
    ips: Vec<IpAddr>,
    calls: Arc<AtomicUsize>,
}

impl StaticResolver {
    fn pair(ips: Vec<IpAddr>) -> (Arc<dyn Resolve>, Arc<AtomicUsize>) {
        let calls = Arc::new(AtomicUsize::new(0));
        let resolver = Arc::new(Self {
            ips,
            calls: Arc::clone(&calls),
        });
        (resolver, calls)
    }
}

impl Resolve for StaticResolver {
    fn resolve(&self, _name: Name) -> Resolving {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let addrs: Vec<SocketAddr> = self
            .ips
            .iter()
            .copied()
            .map(|ip| SocketAddr::new(ip, 0))
            .collect();
        Box::pin(async move { Ok(Box::new(addrs.into_iter()) as Addrs) })
    }
}

fn cfg(kind: ProviderKind, base_url: impl Into<String>) -> ProviderConfig {
    let mut c = ProviderConfig::for_kind(kind);
    c.base_url = base_url.into();
    c
}

fn sse_response(chunks: Vec<Bytes>) -> Response {
    let stream = futures::stream::iter(chunks.into_iter().map(Ok::<Bytes, std::io::Error>));
    Response::builder()
        .status(StatusCode::OK)
        .header("content-type", "text/event-stream")
        .body(Body::from_stream(stream))
        .expect("sse response")
}

async fn spawn_mock_listener(app: Router) -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind loopback");
    let port = listener.local_addr().expect("local addr").port();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    port
}

/// Spawns a raw loopback TCP listener that counts every accepted connection so
/// DNS-rebinding tests prove zero sockets were ever opened to `127.0.0.1`.
async fn spawn_connection_canary() -> (u16, Arc<AtomicUsize>, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind canary loopback listener");
    let port = listener.local_addr().expect("local addr").port();
    let accepted = Arc::new(AtomicUsize::new(0));
    let accepted_task = Arc::clone(&accepted);
    let handle = tokio::spawn(async move {
        while let Ok((_sock, _peer)) = listener.accept().await {
            accepted_task.fetch_add(1, Ordering::SeqCst);
        }
    });
    (port, accepted, handle)
}
