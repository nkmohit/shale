//! Regression tests for Issue #52 (stdio/HTTP transport lifecycle & hardening)
//! and the `shale-mcp` halves of Issues #51 (SSRF, DNS validation, HTTPS, headers)
//! and #55 (tools/list pagination/caps and strict JSON-RPC framing).

#![allow(clippy::expect_used, clippy::unwrap_used)]

#[path = "../support/mod.rs"]
mod support;

use std::collections::BTreeMap;

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

use std::sync::Arc;

use std::sync::atomic::{AtomicUsize, Ordering};

use std::time::{Duration, Instant};

use async_trait::async_trait;

use axum::Router;

use axum::body::Body;

use axum::extract::State;

use axum::http::{HeaderValue, StatusCode, header};

use axum::response::Response;

use axum::routing::post;

use reqwest::dns::{Addrs, Name, Resolve, Resolving};

use serde_json::{Value, json};

use shale_core::{McpServerConfig, McpServerStatus, McpTransport, ToolCallRecord};

use shale_mcp::client::{
    MAX_TOOL_DESCRIPTION_BYTES, MAX_TOOL_SCHEMA_BYTES, MAX_TOOLS, MAX_TOTAL_TOOL_METADATA_BYTES,
};

use shale_mcp::http::{
    DnsPolicy, HttpTransport, MAX_SERVER_REQUESTS_PER_RESPONSE, ValidatingDnsResolver,
    is_blocked_ip,
};

use shale_mcp::jsonrpc;

use shale_mcp::stdio::StdioTransport;

use shale_mcp::{
    ClientOptions, MAX_MESSAGE_BYTES, McpClient, McpError, McpManager, McpResult,
    TRANSPORT_EVENT_QUEUE_CAP, Transport, TransportEvent, transport_event_channel,
};

use support::eventually;

use tokio::net::TcpListener;

mod client_protocol;
mod http_ssrf;
mod stdio;

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

struct StaticResolver {
    addrs: Vec<SocketAddr>,
    calls: Arc<AtomicUsize>,
}

impl StaticResolver {
    fn new(ips: Vec<IpAddr>) -> (Arc<Self>, Arc<AtomicUsize>) {
        let calls = Arc::new(AtomicUsize::new(0));
        let addrs = ips.into_iter().map(|ip| SocketAddr::new(ip, 0)).collect();
        (
            Arc::new(Self {
                addrs,
                calls: Arc::clone(&calls),
            }),
            calls,
        )
    }
}

impl Resolve for StaticResolver {
    fn resolve(&self, _name: Name) -> Resolving {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let addrs = self.addrs.clone();
        Box::pin(async move { Ok(Box::new(addrs.into_iter()) as Addrs) })
    }
}
