//! `shale-mcp` and `shale-providers` must block the same addresses (issue #422).
//!
//! Each address goes through both crates' public URL validation, so the test
//! fails if either transport stops using the shared `shale-net` blocklist.

#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::any::TypeId;
use std::collections::BTreeMap;
use std::net::IpAddr;

use shale_core::provider::{ProviderConfig, ProviderKind};
use shale_mcp::http::HttpTransport;
use shale_mcp::{McpError, TRANSPORT_EVENT_QUEUE_CAP, transport_event_channel};
use shale_providers::{ProviderError, build_provider};

/// First and last address of every blocked range.
const BLOCKED: &[&str] = &[
    "0.0.0.0",
    "0.255.255.255",
    "100.64.0.0",
    "100.127.255.255",
    "169.254.0.0",
    "169.254.169.254",
    "169.254.255.255",
    "224.0.0.0",
    "239.255.255.255",
    "240.0.0.0",
    "255.255.255.255",
    "::",
    "::2",
    "::169.254.169.254",
    "::ffff:0.0.0.0",
    "::ffff:100.64.0.1",
    "::ffff:169.254.169.254",
    "64:ff9b::",
    "64:ff9b::ffff:ffff",
    "64:ff9b:1::",
    "64:ff9b:1:ffff:ffff:ffff:ffff:ffff",
    "2001::",
    "2001:0:ffff:ffff:ffff:ffff:ffff:ffff",
    "2002::",
    "2002:ffff:ffff:ffff:ffff:ffff:ffff:ffff",
    "fd00:ec2::",
    "fd00:ec2::254",
    "fd00:ec2:ffff:ffff:ffff:ffff:ffff:ffff",
    "fe80::",
    "febf:ffff:ffff:ffff:ffff:ffff:ffff:ffff",
    "ff00::",
    "::ffff:0:0.0.0.0",
    "::ffff:0:255.255.255.255",
    "2606:4700::5efe:10.0.0.1",
    "2606:4700::200:5efe:10.0.0.1",
    "ffff:ffff:ffff:ffff:ffff:ffff:ffff:ffff",
];

/// Neighbours of the blocked ranges, plus loopback, private, and public hosts.
const ALLOWED: &[&str] = &[
    "1.0.0.0",
    "10.0.0.1",
    "100.63.255.255",
    "100.128.0.0",
    "127.0.0.1",
    "169.253.255.255",
    "169.255.0.0",
    "172.16.0.1",
    "192.168.1.1",
    "223.255.255.255",
    "::1",
    "::ffff:127.0.0.1",
    "::ffff:93.184.216.34",
    "64:ff9b::1:0:0",
    "64:ff9b:2::",
    "2001:1::",
    "2003::",
    "2606:4700:4700::1111",
    "fd00:ec1::1",
    "fd00:ec3::1",
    "fe7f::1",
    "fec0::1",
];

fn https_url(ip: IpAddr) -> String {
    match ip {
        IpAddr::V4(v4) => format!("https://{v4}/v1"),
        IpAddr::V6(v6) => format!("https://[{v6}]/v1"),
    }
}

fn mcp_blocks(url: &str) -> bool {
    let (events, _rx) = transport_event_channel(TRANSPORT_EVENT_QUEUE_CAP);
    match HttpTransport::new(url, &BTreeMap::new(), events) {
        Ok(_) => false,
        Err(McpError::InvalidConfig(msg)) if msg.contains("blocked") => true,
        Err(err) => panic!("unexpected MCP error for {url}: {err:?}"),
    }
}

fn provider_blocks(url: &str) -> bool {
    let mut config = ProviderConfig::for_kind(ProviderKind::OpenAiCompatible);
    config.base_url = url.to_owned();
    match build_provider(&config, None) {
        Ok(_) => false,
        Err(ProviderError::InvalidConfig(msg)) if msg.contains("blocked") => true,
        Err(err) => panic!("unexpected provider error for {url}: {err:?}"),
    }
}

#[test]
fn mcp_and_providers_block_an_identical_address_set() {
    for (addresses, blocked) in [(BLOCKED, true), (ALLOWED, false)] {
        for raw in addresses {
            let ip: IpAddr = raw.parse().expect("valid test address");
            let url = https_url(ip);
            assert_eq!(mcp_blocks(&url), blocked, "MCP transport for {raw}");
            assert_eq!(provider_blocks(&url), blocked, "provider client for {raw}");
            assert_eq!(shale_mcp::http::is_blocked_ip(ip), blocked, "{raw}");
            assert_eq!(shale_providers::is_blocked_ip(ip), blocked, "{raw}");
        }
    }
}

#[test]
fn mcp_and_providers_share_one_validating_resolver() {
    assert_eq!(
        TypeId::of::<shale_mcp::http::ValidatingDnsResolver>(),
        TypeId::of::<shale_providers::ValidatingDnsResolver>(),
    );
}
