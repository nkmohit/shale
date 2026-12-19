//! Shared HTTP plumbing: hardened clients, base-URL validation, sensitive
//! headers, status/error mapping with bounded transient retries (`Retry-After`
//! and jittered exponential backoff), strict JSON body reading, and the generic
//! SSE → [`StreamPart`] driver with idle timeout and cancellation.

mod client;
mod dns;
mod retry;
#[cfg(test)]
mod tests;

use std::time::Duration;

pub use client::HttpClientPool;
pub use dns::{DnsPolicy, ValidatingDnsResolver, is_blocked_ip, is_loopback_ip, is_private_ip};

pub(crate) use client::{
    HardenedClient, HttpSendError, ProxyMode, build_hardened_client, build_provider_clients,
    sensitive_header, shared_local_network_discovery_client, shared_loopback_discovery_client,
};
pub(crate) use dns::{BaseUrl, HostClass, is_blocked_host, validate_base_url};
pub(crate) use retry::{
    Flow, ReqCtx, SseDecoder, byte_stream, drive_sse, get_json, read_body_capped, send_request,
};

/// TCP/TLS connect timeout for streaming clients.
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// Maximum time without receiving any bytes before a stream is aborted.
pub const DEFAULT_IDLE_TIMEOUT: Duration = Duration::from_secs(60);
/// Maximum bytes of an error response body that are read.
pub const MAX_ERROR_BODY_BYTES: usize = 64 * 1024;
/// Maximum time spent reading a non-success response body before aborting it.
pub const ERROR_BODY_TIMEOUT: Duration = Duration::from_secs(5);
/// Maximum bytes of a non-streaming JSON response (model lists).
pub const MAX_JSON_BODY_BYTES: usize = 16 * 1024 * 1024;
/// Longest `Retry-After` wait honoured automatically before surfacing the error.
pub const MAX_AUTO_RETRY_WAIT_SECS: u64 = 10;
/// Upper bound applied to parsed `Retry-After` values (24 hours).
pub const MAX_RETRY_AFTER_SECS: u64 = 86_400;
/// Maximum number of automatic retries for transient HTTP errors (`429`, `500`, `502`, `503`, `504`, `529`).
pub const MAX_TRANSIENT_RETRIES: u32 = 3;
/// Base delay (milliseconds) for exponential backoff when `Retry-After` is absent.
const INITIAL_RETRY_BACKOFF_MS: u64 = 250;
/// Total timeout for non-streaming metadata requests (model listing, health).
pub const METADATA_TIMEOUT: Duration = Duration::from_secs(30);

/// Joins a base URL and a path segment with exactly one `/`.
pub(crate) fn join_url(base: &str, path: &str) -> String {
    format!(
        "{}/{}",
        base.trim_end_matches('/'),
        path.trim_start_matches('/')
    )
}
