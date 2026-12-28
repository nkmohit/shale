//! Shared HTTP plumbing: hardened clients, base-URL validation, sensitive
//! headers, status/error mapping with bounded transient retries (`Retry-After`
//! and jittered exponential backoff), strict JSON body reading, and the generic
//! SSE → [`StreamPart`] driver with idle timeout, cancellation, and replay of
//! streams in which the server reports a transient error before any output.
//! Streaming requests also get a response-header deadline, since the idle
//! timeout only starts once headers have arrived.

mod body;
mod client;
mod http_date;
mod proxy;
mod request;
mod retry;
mod stream;
#[cfg(test)]
mod tests;
mod url;

use std::time::Duration;

pub(crate) use body::{read_body_capped, read_body_strict};
pub use client::HttpClientPool;
pub(crate) use client::{
    HardenedClient, HardenedRequest, HttpSendError, build_hardened_client, build_provider_clients,
    insert_openai_auth_header, sensitive_header, shared_local_network_discovery_client,
    shared_loopback_discovery_client,
};
pub(crate) use proxy::ProxyMode;
pub use proxy::{ProxySettings, honors_proxy_settings};
pub(crate) use request::{
    FallbackUrl, ReqCtx, get_json, send_request, send_request_no_redirect_error,
};
pub(crate) use retry::{RetryRule, retry_info_secs};
pub(crate) use stream::{
    Flow, ResponseBody, SseDecoder, StreamRequest, byte_stream, drive_body, drive_sse,
};
#[cfg(test)]
pub(crate) use url::DEFAULT_AZURE_OPENAI_API_VERSION;
pub(crate) use url::{
    BaseUrl, HostClass, classify_host, is_api_version_segment, is_local_address, join_url,
    validate_base_url, with_api_version, with_azure_api_version,
};
pub use url::{canonical_origin, is_local_network_url, is_loopback_base_url, is_same_origin};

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
/// Maximum number of automatic retries per request for transient failures: HTTP
/// `429`, `500`, `502`, `503`, `504` and `529`, connections dropped before a
/// response, and streams in which the server reports such an error before any
/// output.
pub const MAX_TRANSIENT_RETRIES: u32 = 3;
/// Base delay (milliseconds) for exponential backoff when `Retry-After` is absent.
const INITIAL_RETRY_BACKOFF_MS: u64 = 250;
/// Most bytes kept from a `200` response that has not produced an SSE event, used
/// to explain what the server sent instead of a stream.
const MAX_UNDECODED_BODY_BYTES: usize = 1024 * 1024;
/// Total timeout for non-streaming metadata requests (model listing, health).
pub const METADATA_TIMEOUT: Duration = Duration::from_secs(30);
