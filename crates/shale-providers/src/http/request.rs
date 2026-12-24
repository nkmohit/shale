//! Sends requests with retries, and falls back to a second URL form.

use std::sync::Arc;
use std::sync::atomic::{AtomicU8, Ordering};
use std::time::Duration;

use reqwest::header::CONTENT_TYPE;
use shale_core::provider::SecretKey;
use tokio_util::sync::CancellationToken;

use crate::error::{ProviderError, from_reqwest, status_error};

use super::body::{parse_json_body, read_error_body_capped};
use super::client::{HardenedRequest, HttpSendError};
use super::retry::{
    RetryRule, body_retry_delay, duration_to_ceil_secs, is_retryable_transport_error,
    retry_after_duration, says_images_unsupported, take_retry, wait_before_retry,
};
use super::{ERROR_BODY_TIMEOUT, MAX_ERROR_BODY_BYTES};

/// Request context used for error labelling and scrubbing.
pub(crate) struct ReqCtx<'a> {
    pub label: &'a str,
    pub secret: Option<&'a SecretKey>,
    pub retry: RetryRule,
}

/// Sends a request, mapping non-success statuses to scrubbed errors.
///
/// Retries transient HTTP statuses (`429`, `500`, `502`, `503`, `504`, `529`)
/// and connections dropped before a response until `attempts` reaches
/// [`MAX_TRANSIENT_RETRIES`]. Honours `Retry-After` / `retry-after-ms`, or the
/// `RetryInfo` delay in a `429`/`503` body, when at most
/// [`MAX_AUTO_RETRY_WAIT_SECS`], otherwise applies bounded exponential backoff
/// with jitter. Both error-body reads and retry sleeps respect `cancel`.
/// [`ReqCtx::retry`] can narrow this down.
///
/// `attempts` counts retries already used. Callers that send the same request
/// more than once pass the same counter so the limit covers all of them.
///
/// `header_timeout` bounds each attempt from the start of the send until the
/// response headers arrive, and expiry is not retried. Streaming clients have
/// no total timeout, so callers must pass `Some` for them: a server that
/// accepts the connection and never answers would otherwise hang the turn.
/// `None` is for metadata requests (model lists, health checks, embeddings),
/// whose clients already carry a total timeout. Their connect timeouts are not
/// retried either: they often delay something else, and Ollama tries two URLs.
pub(crate) async fn send_request<F>(
    make: F,
    ctx: &ReqCtx<'_>,
    cancel: &CancellationToken,
    attempts: &mut u32,
    header_timeout: Option<Duration>,
) -> Result<reqwest::Response, ProviderError>
where
    F: Fn() -> HardenedRequest,
{
    send_request_inner(make, ctx, cancel, attempts, header_timeout, false).await
}

/// Like [`send_request`], but returns a 3xx response instead of an error so the
/// caller can validate its `Location` before following it. Requests must carry a
/// total timeout.
pub(crate) async fn send_request_no_redirect_error<F>(
    make: F,
    ctx: &ReqCtx<'_>,
    cancel: &CancellationToken,
) -> Result<reqwest::Response, ProviderError>
where
    F: Fn() -> HardenedRequest,
{
    send_request_inner(make, ctx, cancel, &mut 0, None, true).await
}

async fn send_request_inner<F>(
    make: F,
    ctx: &ReqCtx<'_>,
    cancel: &CancellationToken,
    attempts: &mut u32,
    header_timeout: Option<Duration>,
    accept_redirects: bool,
) -> Result<reqwest::Response, ProviderError>
where
    F: Fn() -> HardenedRequest,
{
    loop {
        let send = make().send();
        let fut = async {
            match header_timeout {
                Some(limit) => tokio::time::timeout(limit, send).await.map_err(|_| {
                    ProviderError::Network(format!(
                        "{}: no response headers within {}s. If the server needs longer, raise \
                         \"Wait for a model server to respond\" in Settings → General.",
                        ctx.label,
                        limit.as_secs()
                    ))
                }),
                None => Ok(send.await),
            }
        };
        let resp = tokio::select! {
            biased;
            () = cancel.cancelled() => return Err(ProviderError::Cancelled),
            result = fut => match result? {
                Ok(resp) => resp,
                Err(HttpSendError::Preflight(err)) => {
                    return Err(ProviderError::Network(format!("{}: {err}", ctx.label)));
                }
                Err(HttpSendError::Transport(err)) => {
                    // A lost connection does not tell whether the server started.
                    let retry = (ctx.retry == RetryRule::Transient
                        && is_retryable_transport_error(&err, header_timeout.is_some()))
                        .then(|| take_retry(attempts, None))
                        .flatten();
                    let err = from_reqwest(err, ctx.label, ctx.secret);
                    let Some(wait) = retry else {
                        return Err(err);
                    };
                    tracing::debug!(
                        provider = ctx.label,
                        error = %err,
                        attempt = *attempts,
                        wait_ms = wait.as_millis(),
                        "retrying request after a dropped connection"
                    );
                    wait_before_retry(wait, cancel).await?;
                    continue;
                }
            },
        };
        let status = resp.status();
        if status.is_success() || (accept_redirects && status.is_redirection()) {
            return Ok(resp);
        }
        let status_code = status.as_u16();
        let mut retry_after = retry_after_duration(resp.headers());
        let mut unread = Some(resp);
        let mut body = String::new();
        // Gemini states its wait in the body of these two statuses. llama.cpp answers images
        // that the model cannot read with 500, and asking again gives the same answer. Other
        // errors are retried without waiting for a body that may be slow to arrive.
        let may_state_wait = retry_after.is_none() && matches!(status_code, 429 | 503);
        if (may_state_wait || status_code == 500)
            && let Some(resp) = unread.take()
        {
            body = read_error_body_capped(resp, MAX_ERROR_BODY_BYTES, ERROR_BODY_TIMEOUT, cancel)
                .await?;
            if may_state_wait {
                retry_after = body_retry_delay(&body);
            }
        }

        if ctx.retry.allows(status_code, retry_after.is_some())
            && !(status_code == 500 && says_images_unsupported(&body))
            && let Some(wait) = take_retry(attempts, retry_after)
        {
            drop(unread);
            tracing::debug!(
                provider = ctx.label,
                status = status_code,
                attempt = *attempts,
                wait_ms = wait.as_millis(),
                "retrying transient HTTP error"
            );
            wait_before_retry(wait, cancel).await?;
            continue;
        }

        if let Some(resp) = unread {
            body = read_error_body_capped(resp, MAX_ERROR_BODY_BYTES, ERROR_BODY_TIMEOUT, cancel)
                .await?;
        }
        return Err(status_error(
            ctx.label,
            status_code,
            &body,
            retry_after.map(duration_to_ceil_secs),
            ctx.secret,
        ));
    }
}

/// Performs a GET and strictly reads and parses a capped JSON body, with status
/// mapping and network-error propagation.
pub(crate) async fn get_json<F>(
    make: F,
    ctx: &ReqCtx<'_>,
) -> Result<serde_json::Value, ProviderError>
where
    F: Fn() -> HardenedRequest,
{
    let cancel = CancellationToken::new();
    let resp = send_request(make, ctx, &cancel, &mut 0, None).await?;
    parse_json_body(resp, ctx).await
}

/// No form of a [`FallbackUrl`] is known to work yet.
const FORM_UNKNOWN: u8 = 0;
/// The preferred form answered.
const FORM_PREFERRED: u8 = 1;
/// Only the form the user typed answered.
const FORM_AS_TYPED: u8 = 2;

/// A URL that Shale completed (for example with `/v1`), plus the form the user
/// typed for servers that do not use the completed one.
///
/// Requests go to the preferred form first. Only if that answers 404 is the
/// typed form tried, once. The form that worked is remembered, so later requests
/// go straight to it. A 404 carries no part of an answer, and both forms must
/// come from the same validated base URL, so the second request cannot repeat
/// output or send the key to another host.
#[derive(Debug, Clone)]
pub(crate) struct FallbackUrl {
    pub(super) preferred: String,
    pub(super) as_typed: Option<String>,
    pub(super) answered: Arc<AtomicU8>,
}

impl FallbackUrl {
    pub(crate) fn new(preferred: String, as_typed: &str) -> Self {
        let as_typed = as_typed.trim_end_matches('/');
        Self {
            as_typed: (as_typed != preferred).then(|| as_typed.to_owned()),
            preferred,
            answered: Arc::new(AtomicU8::new(FORM_UNKNOWN)),
        }
    }

    /// The same two forms with their own memory. A gateway can serve one
    /// endpoint with a version and another without, so chat and the model list
    /// must not decide for each other.
    pub(crate) fn for_other_endpoint(&self) -> Self {
        Self {
            preferred: self.preferred.clone(),
            as_typed: self.as_typed.clone(),
            answered: Arc::new(AtomicU8::new(FORM_UNKNOWN)),
        }
    }

    /// The form that requests currently go to first.
    pub(crate) fn current(&self) -> &str {
        match &self.as_typed {
            Some(typed) if self.answered.load(Ordering::Relaxed) == FORM_AS_TYPED => typed,
            _ => &self.preferred,
        }
    }

    /// Like [`send_request`]; `make` builds the request for the given form.
    pub(crate) async fn send_request<F>(
        &self,
        make: F,
        ctx: &ReqCtx<'_>,
        cancel: &CancellationToken,
        attempts: &mut u32,
        header_timeout: Option<Duration>,
    ) -> Result<reqwest::Response, ProviderError>
    where
        F: Fn(&str) -> HardenedRequest,
    {
        let Some(as_typed) = &self.as_typed else {
            return send_request(
                || make(&self.preferred),
                ctx,
                cancel,
                attempts,
                header_timeout,
            )
            .await;
        };
        let known_form = self.answered.load(Ordering::Relaxed);
        let first = if known_form == FORM_AS_TYPED {
            as_typed
        } else {
            &self.preferred
        };
        let not_found =
            match send_request(|| make(first), ctx, cancel, attempts, header_timeout).await {
                Ok(resp) => {
                    if known_form == FORM_UNKNOWN {
                        self.answered.store(FORM_PREFERRED, Ordering::Relaxed);
                    }
                    return Ok(resp);
                }
                Err(err) if !is_route_missing(&err, &[404]) => return Err(err),
                Err(err) => err,
            };
        if known_form != FORM_UNKNOWN {
            // Usually an unknown model. The server may also have been replaced,
            // so let the next request find the right form again.
            self.answered.store(FORM_UNKNOWN, Ordering::Relaxed);
            return Err(not_found);
        }

        tracing::debug!(
            provider = ctx.label,
            "completed base URL answered 404; trying the base URL as typed"
        );
        match send_request(|| make(as_typed), ctx, cancel, attempts, header_timeout).await {
            // A web app that serves its page for every path is not the API.
            Ok(resp) if is_html(&resp) => Err(not_found),
            Ok(resp) => {
                self.answered.store(FORM_AS_TYPED, Ordering::Relaxed);
                Ok(resp)
            }
            // Neither form exists, so report the one that was expected to.
            Err(err) if is_route_missing(&err, &[404, 405]) => Err(not_found),
            // The typed form exists and explains what is wrong. Callers also
            // need its 400 errors to drop parameters that the server rejects.
            Err(err) => Err(err),
        }
    }

    /// Like [`get_json`]; `make` builds the request for the given form.
    pub(crate) async fn get_json<F>(
        &self,
        make: F,
        ctx: &ReqCtx<'_>,
    ) -> Result<serde_json::Value, ProviderError>
    where
        F: Fn(&str) -> HardenedRequest,
    {
        let resp = self
            .send_request(make, ctx, &CancellationToken::new(), &mut 0, None)
            .await?;
        parse_json_body(resp, ctx).await
    }
}

fn is_route_missing(err: &ProviderError, statuses: &[u16]) -> bool {
    matches!(err, ProviderError::Http { status, .. } if statuses.contains(status))
}

fn is_html(resp: &reqwest::Response) -> bool {
    resp.headers()
        .get(CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.trim().to_ascii_lowercase().starts_with("text/html"))
}
