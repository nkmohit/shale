//! Reads response bodies with a limit on size and time.

use std::time::Duration;

use tokio_util::sync::CancellationToken;

use crate::error::{ProviderError, from_reqwest, redact};

use super::MAX_JSON_BODY_BYTES;
use super::request::ReqCtx;

/// Reads at most `limit` bytes of a response body as lossy UTF-8 (best-effort).
pub(crate) async fn read_body_capped(mut resp: reqwest::Response, limit: usize) -> String {
    let mut buf: Vec<u8> = Vec::new();
    while let Ok(Some(chunk)) = resp.chunk().await {
        let room = limit.saturating_sub(buf.len());
        buf.extend_from_slice(&chunk[..chunk.len().min(room)]);
        if buf.len() >= limit {
            break;
        }
    }
    String::from_utf8_lossy(&buf).into_owned()
}

/// Reads at most `limit` bytes of an error response body as lossy UTF-8,
/// respecting `cancel` and an overall `timeout` deadline so a stalled error
/// response can never hang the request.
pub(super) async fn read_error_body_capped(
    mut resp: reqwest::Response,
    limit: usize,
    timeout: Duration,
    cancel: &CancellationToken,
) -> Result<String, ProviderError> {
    if limit == 0 {
        return if cancel.is_cancelled() {
            Err(ProviderError::Cancelled)
        } else {
            Ok(String::new())
        };
    }
    let deadline = tokio::time::Instant::now() + timeout;
    let mut buf: Vec<u8> = Vec::new();
    loop {
        let chunk = tokio::select! {
            biased;
            () = cancel.cancelled() => return Err(ProviderError::Cancelled),
            res = tokio::time::timeout_at(deadline, resp.chunk()) => match res {
                Ok(Ok(Some(bytes))) => bytes,
                Ok(Ok(None)) | Ok(Err(_)) | Err(_) => break,
            },
        };
        let room = limit.saturating_sub(buf.len());
        buf.extend_from_slice(&chunk[..chunk.len().min(room)]);
        if buf.len() >= limit {
            break;
        }
    }
    Ok(String::from_utf8_lossy(&buf).into_owned())
}

/// Reads a response body strictly up to `limit` bytes.
///
/// Mid-body transport errors propagate as [`ProviderError::Network`] via
/// [`from_reqwest`]. Responses exceeding `limit` fail with an explicit
/// [`ProviderError::Protocol`] size-limit error instead of truncating.
pub(crate) async fn read_body_strict(
    mut resp: reqwest::Response,
    limit: usize,
    ctx: &ReqCtx<'_>,
) -> Result<Vec<u8>, ProviderError> {
    if let Some(len) = resp.content_length()
        && len > limit as u64
    {
        return Err(ProviderError::Protocol(format!(
            "{}: response body exceeds {limit} byte limit",
            ctx.label
        )));
    }
    let mut buf: Vec<u8> = Vec::new();
    while let Some(chunk) = resp
        .chunk()
        .await
        .map_err(|e| from_reqwest(e, ctx.label, ctx.secret))?
    {
        if buf.len().saturating_add(chunk.len()) > limit {
            return Err(ProviderError::Protocol(format!(
                "{}: response body exceeds {limit} byte limit",
                ctx.label
            )));
        }
        buf.extend_from_slice(&chunk);
    }
    Ok(buf)
}

pub(super) async fn parse_json_body(
    resp: reqwest::Response,
    ctx: &ReqCtx<'_>,
) -> Result<serde_json::Value, ProviderError> {
    let body = read_body_strict(resp, MAX_JSON_BODY_BYTES, ctx).await?;
    serde_json::from_slice(&body).map_err(|e| {
        ProviderError::Protocol(format!(
            "{}: invalid JSON in response ({})",
            ctx.label,
            redact(&e.to_string(), ctx.secret)
        ))
    })
}
