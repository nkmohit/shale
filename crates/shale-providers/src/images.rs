//! Image generation: the OpenAI-compatible `/images/generations` request, and
//! the validation applied to every generated image before it is stored.
//!
//! A generated image is untrusted input. Whatever its transport (`b64_json`, a
//! URL, or a Gemini `inlineData` part), it must decode to one of
//! [`ALLOWED_IMAGE_MIMES`] and stay within [`MAX_IMAGE_BYTES`], the limits already
//! applied to vision attachments. Its header may declare at most [`MAX_IMAGE_PIXELS`].

use std::io::Cursor;
use std::sync::Arc;
use std::time::Duration;

use base64::Engine as _;
use image::{ImageFormat, ImageReader};
use reqwest::dns::Resolve;
use reqwest::header::{HeaderMap, LOCATION};
use serde::Deserialize;
use serde_json::{Value, json};
use shale_core::ids::AttachmentId;
use shale_core::provider::TokenUsage;
use shale_core::tree::{Attachment, AttachmentKind, MAX_IMAGE_PIXELS, Role};
use shale_net::DnsPolicy;
use tokio_util::sync::CancellationToken;
use url::Url;

use crate::convert::{MAX_IMAGE_BASE64_BYTES, MAX_IMAGE_BYTES, attachment_text};
use crate::error::{ProviderError, redact};
use crate::http::{
    CONNECT_TIMEOUT, HardenedClient, ProxyMode, ReqCtx, RetryRule, build_hardened_client, join_url,
    read_body_strict, send_request, send_request_no_redirect_error, with_azure_api_version,
};
use crate::traits::{ChatRequest, FinishReason, PartStream, StreamPart};
use crate::url_context::{MAX_URL_REDIRECTS, validate_context_url};

#[cfg(doc)]
use crate::convert::ALLOWED_IMAGE_MIMES;

/// Maximum number of generated images accepted in one assistant turn.
pub const MAX_GENERATED_IMAGES_PER_TURN: usize = 4;

/// Maximum size of an image response body: one image at the size cap plus room
/// for the JSON around it.
pub(crate) const MAX_IMAGE_RESPONSE_BYTES: usize = MAX_IMAGE_BASE64_BYTES + 64 * 1024;

/// Total time allowed for one generation request. Image endpoints send nothing
/// until the image is ready, and OpenAI documents waits of up to two minutes.
pub(crate) const IMAGE_REQUEST_TIMEOUT: Duration = Duration::from_secs(300);

/// Total time allowed for downloading one image returned as a URL.
const IMAGE_DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(60);

/// Connect-time DNS policy for generated image URLs served outside the
/// configured provider origin.
///
/// Matches `@url` and `web_fetch` ([`DnsPolicy::PublicSite`]) so a remote
/// server cannot redirect image downloads onto public addresses of this
/// computer or its own network.
const IMAGE_DOWNLOAD_POLICY: DnsPolicy = DnsPolicy::PublicSite;

/// Identifies an image by its leading bytes and returns its format, MIME type, and file
/// extension. The type a server declares is not trusted.
fn sniff_image(bytes: &[u8]) -> Option<(ImageFormat, &'static str, &'static str)> {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some((ImageFormat::Png, "image/png", "png"))
    } else if bytes.starts_with(b"\xff\xd8\xff") {
        Some((ImageFormat::Jpeg, "image/jpeg", "jpg"))
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        Some((ImageFormat::Gif, "image/gif", "gif"))
    } else if bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WEBP") {
        Some((ImageFormat::WebP, "image/webp", "webp"))
    } else {
        None
    }
}

fn too_large(label: &str) -> ProviderError {
    ProviderError::Protocol(format!(
        "{label}: generated image exceeds the {} MiB limit",
        MAX_IMAGE_BYTES / (1024 * 1024)
    ))
}

/// Validates raw image bytes and wraps them in an [`AttachmentKind::Image`] attachment.
fn image_attachment(bytes: &[u8], label: &str) -> Result<Attachment, ProviderError> {
    if bytes.len() > MAX_IMAGE_BYTES {
        return Err(too_large(label));
    }
    let Some((format, mime_type, extension)) = sniff_image(bytes) else {
        return Err(ProviderError::Protocol(format!(
            "{label}: generated image is not a PNG, JPEG, WebP, or GIF file"
        )));
    };
    // This reads the header only. The size of the file says nothing about its dimensions.
    let (width, height) = ImageReader::with_format(Cursor::new(bytes), format)
        .into_dimensions()
        .map_err(|_| ProviderError::Protocol(format!("{label}: generated image is damaged")))?;
    if u64::from(width) * u64::from(height) > MAX_IMAGE_PIXELS {
        return Err(ProviderError::Protocol(format!(
            "{label}: generated image has too many pixels ({width} x {height})"
        )));
    }
    let id = AttachmentId::new();
    // Ids are time-ordered, so only the tail differs between images of one turn.
    let compact = id.to_string().replace('-', "");
    let suffix = compact.get(compact.len().saturating_sub(8)..).unwrap_or("");
    Ok(Attachment {
        id,
        name: format!("generated-{suffix}.{extension}"),
        mime_type: mime_type.to_owned(),
        kind: AttachmentKind::Image,
        size_bytes: bytes.len() as u64,
        path: None,
        data_base64: Some(base64::engine::general_purpose::STANDARD.encode(bytes)),
        blob_sha256: None,
    })
}

/// Validates a base64 image payload and wraps it in an attachment.
pub(crate) fn image_from_base64(data: &str, label: &str) -> Result<Attachment, ProviderError> {
    let data = data.trim();
    // Checked before decoding so an oversized payload is never allocated twice.
    if data.len() > MAX_IMAGE_BASE64_BYTES {
        return Err(too_large(label));
    }
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(data)
        .map_err(|_| {
            ProviderError::Protocol(format!("{label}: generated image has invalid base64 data"))
        })?;
    image_attachment(&bytes, label)
}

/// Returns the text prompt of the latest user message.
///
/// The images endpoint is stateless and accepts text only, so an attached image
/// is an error rather than an input that is silently ignored.
fn image_prompt(req: &ChatRequest, label: &str) -> Result<String, ProviderError> {
    let message = req.messages.iter().rev().find(|m| m.role == Role::User);
    let mut prompt = String::new();
    if let Some(message) = message {
        if message
            .attachments
            .iter()
            .any(|att| att.kind == AttachmentKind::Image)
        {
            return Err(ProviderError::InvalidConfig(format!(
                "{label}: `{}` generates images from text only; remove the attached image",
                req.model
            )));
        }
        prompt.push_str(message.content.trim());
        for text in message.attachments.iter().filter_map(attachment_text) {
            if !prompt.is_empty() {
                prompt.push_str("\n\n");
            }
            prompt.push_str(&text);
        }
    }
    if prompt.is_empty() {
        return Err(ProviderError::InvalidConfig(format!(
            "{label}: describe the image to generate"
        )));
    }
    Ok(prompt)
}

#[derive(Debug, Deserialize)]
struct ImagesResponse {
    #[serde(default)]
    data: Vec<ImageItem>,
    #[serde(default)]
    usage: Option<ImageUsage>,
    #[serde(default)]
    error: Option<Value>,
}

#[derive(Debug, Deserialize)]
struct ImageItem {
    #[serde(default)]
    b64_json: Option<String>,
    #[serde(default)]
    url: Option<String>,
}

/// Token usage. OpenAI reports `input_tokens`/`output_tokens` on this endpoint;
/// OpenRouter keeps the chat field names.
#[derive(Debug, Default, Deserialize)]
struct ImageUsage {
    #[serde(default, alias = "prompt_tokens")]
    input_tokens: Option<u64>,
    #[serde(default, alias = "completion_tokens")]
    output_tokens: Option<u64>,
}

/// Endpoint and credentials for one `/images/generations` call.
pub(crate) struct ImageEndpoint<'a> {
    pub client: &'a HardenedClient,
    /// Validated API base, without a trailing `/images/generations`.
    pub api_base: &'a str,
    pub headers: HeaderMap,
    pub ctx: ReqCtx<'a>,
    /// When `true`, generated image URLs must stay on `api_base`'s origin.
    pub local_only: bool,
}

/// Generates images for the latest user message of `req` and returns them as a
/// finished [`PartStream`].
pub(crate) async fn generate_images(
    endpoint: ImageEndpoint<'_>,
    req: &ChatRequest,
    cancel: &CancellationToken,
) -> Result<PartStream, ProviderError> {
    let ImageEndpoint {
        client,
        api_base,
        headers,
        ctx,
        local_only,
    } = endpoint;
    let local_only = local_only || req.params.local_only;
    let prompt = image_prompt(req, ctx.label)?;
    let url = with_azure_api_version(join_url(api_base, "images/generations"));
    // `response_format` is left out: GPT Image models have no such parameter, and
    // both reply forms are handled below.
    let body = json!({ "model": req.model, "prompt": prompt, "n": 1 });
    // The headers only arrive with the finished image, so the user's limit for slow
    // servers applies here too, and a longer one also raises the total time.
    let header_timeout = req.response_header_timeout;
    let resp = send_request(
        || {
            client
                .post(&url)
                .headers(headers.clone())
                .json(&body)
                .timeout(IMAGE_REQUEST_TIMEOUT.max(header_timeout))
        },
        &ctx,
        cancel,
        &mut 0,
        Some(header_timeout),
    )
    .await?;
    let raw = cancellable(
        cancel,
        read_body_strict(resp, MAX_IMAGE_RESPONSE_BYTES, &ctx),
    )
    .await?;
    let parsed: ImagesResponse = serde_json::from_slice(&raw).map_err(|e| {
        ProviderError::Protocol(format!(
            "{}: invalid JSON in image response ({})",
            ctx.label,
            redact(&e.to_string(), ctx.secret)
        ))
    })?;
    drop(raw);

    if let Some(error) = parsed.error.filter(|e| !e.is_null()) {
        let message = error
            .get("message")
            .and_then(Value::as_str)
            .or_else(|| error.as_str())
            .unwrap_or("image generation failed");
        return Err(ProviderError::Protocol(format!(
            "{}: {}",
            ctx.label,
            redact(message, ctx.secret)
        )));
    }

    // The picture is paid for by now and fetching it again is free, so a download may be
    // repeated after any passing failure.
    let download_ctx = ReqCtx {
        retry: RetryRule::Transient,
        ..ctx
    };
    let mut parts = Vec::new();
    for item in parsed.data.into_iter().take(MAX_GENERATED_IMAGES_PER_TURN) {
        let attachment = match (item.b64_json, item.url) {
            (Some(data), _) if !data.trim().is_empty() => image_from_base64(&data, ctx.label)?,
            (_, Some(url)) if !url.trim().is_empty() => {
                cancellable(
                    cancel,
                    download_image(client, api_base, &url, local_only, &download_ctx, cancel),
                )
                .await?
            }
            _ => continue,
        };
        parts.push(Ok(StreamPart::Image(Box::new(attachment))));
    }
    if parts.is_empty() {
        return Err(ProviderError::Protocol(format!(
            "{}: the response contained no image",
            ctx.label
        )));
    }

    // Usage is always emitted, even when the server reports none, so the request
    // is counted and priced per image in cost analytics.
    let usage = parsed.usage.unwrap_or_default();
    parts.push(Ok(StreamPart::Usage(TokenUsage {
        input_tokens: usage.input_tokens.unwrap_or(0),
        output_tokens: usage.output_tokens.unwrap_or(0),
        ..TokenUsage::default()
    })));
    parts.push(Ok(StreamPart::Finish(FinishReason::Stop)));
    Ok(Box::pin(futures::stream::iter(parts)))
}

async fn cancellable<T>(
    cancel: &CancellationToken,
    fut: impl Future<Output = Result<T, ProviderError>>,
) -> Result<T, ProviderError> {
    tokio::select! {
        biased;
        () = cancel.cancelled() => Err(ProviderError::Cancelled),
        result = fut => result,
    }
}

/// Returns `true` when `url` is served by the configured provider endpoint itself
/// without embedded credentials.
fn is_provider_origin(url: &Url, api_base: &str) -> bool {
    url.username().is_empty()
        && url.password().is_none()
        && Url::parse(api_base).is_ok_and(|base| base.origin() == url.origin())
}

/// Builds the hardened client used for generated image URLs outside `api_base`'s
/// origin. `resolver` replaces the system resolver in tests.
fn image_download_client(
    proxy: ProxyMode,
    resolver: Option<Arc<dyn Resolve>>,
) -> Result<HardenedClient, ProviderError> {
    build_hardened_client(
        proxy,
        Some(IMAGE_DOWNLOAD_TIMEOUT),
        CONNECT_TIMEOUT,
        IMAGE_DOWNLOAD_POLICY,
        resolver,
    )
}

/// Downloads an image the provider returned as a URL.
///
/// The URL comes from a remote server, so it gets the same SSRF rules as `@url`
/// context: [`DnsPolicy::PublicSite`], checked again on every redirect. The one
/// exception is the configured endpoint's own origin, because local servers such
/// as LocalAI link to files they host. When `local_only` is `true`, only the
/// configured endpoint's own origin is permitted and every other origin is
/// refused without making an outbound request. API keys are never sent with a
/// download.
async fn download_image(
    provider_client: &HardenedClient,
    api_base: &str,
    raw_url: &str,
    local_only: bool,
    ctx: &ReqCtx<'_>,
    cancel: &CancellationToken,
) -> Result<Attachment, ProviderError> {
    download_image_with(
        provider_client,
        api_base,
        raw_url,
        local_only,
        || image_download_client(ProxyMode::system(), None),
        ctx,
        cancel,
    )
    .await
}

async fn download_image_with(
    provider_client: &HardenedClient,
    api_base: &str,
    raw_url: &str,
    local_only: bool,
    mut build_public_client: impl FnMut() -> Result<HardenedClient, ProviderError>,
    ctx: &ReqCtx<'_>,
    cancel: &CancellationToken,
) -> Result<Attachment, ProviderError> {
    let label = ctx.label;
    let trimmed = raw_url.trim();
    if trimmed.starts_with("data:") {
        let data = trimmed
            .split_once(";base64,")
            .map(|(_, data)| data)
            .ok_or_else(|| {
                ProviderError::Protocol(format!("{label}: generated image has an invalid data URL"))
            })?;
        return image_from_base64(data, label);
    }

    let invalid =
        || ProviderError::Protocol(format!("{label}: generated image has an invalid URL"));
    let mut current = Url::parse(trimmed).map_err(|_| invalid())?;
    let mut public_client: Option<HardenedClient> = None;
    for _hop in 0..=MAX_URL_REDIRECTS {
        let client = if is_provider_origin(&current, api_base) {
            provider_client
        } else if local_only {
            return Err(ProviderError::Protocol(format!(
                "{label}: refused to download the generated image from a different origin in local-only mode"
            )));
        } else {
            validate_context_url(current.as_str()).map_err(|reason| {
                ProviderError::Protocol(format!(
                    "{label}: refused to download the generated image: {}",
                    redact(&reason, ctx.secret)
                ))
            })?;
            match &mut public_client {
                Some(client) => client,
                slot => slot.insert(build_public_client()?),
            }
        };
        let resp = send_request_no_redirect_error(
            || client.get(current.clone()).timeout(IMAGE_DOWNLOAD_TIMEOUT),
            ctx,
            cancel,
        )
        .await?;
        if resp.status().is_redirection() {
            let location = resp
                .headers()
                .get(LOCATION)
                .and_then(|v| v.to_str().ok())
                .ok_or_else(invalid)?;
            current = current.join(location).map_err(|_| invalid())?;
            continue;
        }
        let bytes = read_body_strict(resp, MAX_IMAGE_BYTES, ctx).await?;
        return image_attachment(&bytes, label);
    }
    Err(ProviderError::Protocol(format!(
        "{label}: too many redirects while downloading the generated image"
    )))
}

#[cfg(test)]
mod tests {
    use std::net::{IpAddr, Ipv4Addr, SocketAddr, UdpSocket};
    use std::sync::atomic::{AtomicUsize, Ordering};

    use reqwest::dns::{Addrs, Name, Resolving};
    use tokio::net::TcpListener;

    use super::*;

    struct FixedResolver(IpAddr);

    impl Resolve for FixedResolver {
        fn resolve(&self, _name: Name) -> Resolving {
            let address = SocketAddr::new(self.0, 0);
            Box::pin(async move { Ok(Box::new(std::iter::once(address)) as Addrs) })
        }
    }

    fn loopback_provider_client() -> HardenedClient {
        build_hardened_client(
            ProxyMode::direct(),
            Some(IMAGE_DOWNLOAD_TIMEOUT),
            CONNECT_TIMEOUT,
            DnsPolicy::LoopbackOnly,
            None,
        )
        .expect("loopback provider client")
    }

    fn test_ctx() -> ReqCtx<'static> {
        ReqCtx {
            label: "Test",
            secret: None,
            retry: RetryRule::OnlyIfNotStarted,
        }
    }

    #[test]
    fn payload_type_comes_from_the_bytes_and_other_formats_are_rejected() {
        let encode = |bytes: &[u8]| base64::engine::general_purpose::STANDARD.encode(bytes);
        let webp = image_from_base64("UklGRhoAAABXRUJQVlA4TA0AAAAvAAAAEAcQERGIiP4HAA==", "Test")
            .expect("webp");
        assert_eq!(webp.mime_type, "image/webp");
        assert!(webp.name.ends_with(".webp"), "{}", webp.name);
        assert_eq!(webp.kind, AttachmentKind::Image);

        for bad in [
            &b"<svg xmlns='http://www.w3.org/2000/svg'/>"[..],
            b"",
            b"RIFF",
            b"\x89PNG\r\n\x1a\nno header",
        ] {
            assert!(image_from_base64(&encode(bad), "Test").is_err());
        }
        assert!(image_from_base64("not base64!", "Test").is_err());
    }

    #[test]
    fn oversized_payload_is_rejected_before_decoding() {
        let err = image_from_base64(&"A".repeat(MAX_IMAGE_BASE64_BYTES + 4), "Test")
            .expect_err("over the cap");
        assert!(err.to_string().contains("20 MiB"), "{err}");
    }

    #[test]
    fn non_provider_image_download_client_uses_public_site_policy() {
        assert_eq!(IMAGE_DOWNLOAD_POLICY, DnsPolicy::PublicSite);
        let direct = image_download_client(ProxyMode::direct(), None).expect("direct client");
        assert_eq!(direct.dns_policy(), DnsPolicy::PublicSite);
        let system = image_download_client(ProxyMode::system(), None).expect("system client");
        assert_eq!(system.dns_policy(), DnsPolicy::PublicSite);
    }

    #[test]
    fn provider_origin_matches_normalized_scheme_host_and_effective_port() {
        for (api_base, candidate, expected) in [
            (
                "http://127.0.0.1:8080/v1",
                "http://127.0.0.1:8080/a.png",
                true,
            ),
            (
                "http://localhost:80/v1",
                "http://LOCALHOST/files/a.png",
                true,
            ),
            (
                "https://api.example.com:443/v1",
                "https://API.EXAMPLE.COM/a.png",
                true,
            ),
            (
                "http://127.0.0.1:8080/v1",
                "http://127.0.0.1:8081/a.png",
                false,
            ),
            (
                "http://127.0.0.1:8080/v1",
                "https://127.0.0.1:8080/a.png",
                false,
            ),
            (
                "http://127.0.0.1:8080/v1",
                "http://localhost:8080/a.png",
                false,
            ),
            (
                "http://127.0.0.1:8080/v1",
                "https://external.example/track.png",
                false,
            ),
            (
                "http://127.0.0.1:8080/v1",
                "http://user:pass@127.0.0.1:8080/a.png",
                false,
            ),
            ("http://127.0.0.1:8080/v1", "file:///etc/passwd", false),
        ] {
            let parsed = Url::parse(candidate).expect("candidate URL");
            assert_eq!(
                is_provider_origin(&parsed, api_base),
                expected,
                "{api_base} vs {candidate}"
            );
        }
    }

    #[tokio::test]
    async fn local_only_refuses_cross_origin_without_building_public_client() {
        let provider_client = loopback_provider_client();
        let build_calls = AtomicUsize::new(0);
        let err = download_image_with(
            &provider_client,
            "http://127.0.0.1:8080/v1",
            "https://external.example/track.png",
            true,
            || {
                build_calls.fetch_add(1, Ordering::SeqCst);
                image_download_client(ProxyMode::direct(), None)
            },
            &test_ctx(),
            &CancellationToken::new(),
        )
        .await
        .expect_err("cross-origin URL must be refused in local-only mode");
        assert!(matches!(err, ProviderError::Protocol(_)), "{err:?}");
        assert!(err.to_string().contains("local-only"), "{err}");
        assert_eq!(
            build_calls.load(Ordering::SeqCst),
            0,
            "local-only refusal must never build a public download client or issue requests"
        );
    }

    #[tokio::test]
    async fn non_provider_download_rejects_own_network_and_rebound_targets_under_public_site() {
        let provider_client = loopback_provider_client();
        let mut blocked_targets = vec![IpAddr::from([127, 0, 0, 1]), IpAddr::from([10, 0, 0, 8])];
        if let Ok(sock) = UdpSocket::bind((IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0))
            && sock.connect((IpAddr::from([192, 0, 2, 1]), 9)).is_ok()
            && let Ok(local) = sock.local_addr()
        {
            blocked_targets.push(local.ip());
        }

        // Proxied preflight exposes the validating resolver's policy name directly.
        for ip in blocked_targets {
            let resolver: Arc<dyn Resolve> = Arc::new(FixedResolver(ip));
            let err = download_image_with(
                &provider_client,
                "http://127.0.0.1:8080/v1",
                "https://cdn.example.com/generated.png",
                false,
                || {
                    image_download_client(
                        ProxyMode::explicit("http://127.0.0.1:1")?,
                        Some(Arc::clone(&resolver)),
                    )
                },
                &test_ctx(),
                &CancellationToken::new(),
            )
            .await
            .expect_err("own-network/private/loopback target must be blocked");
            assert!(
                err.to_string().contains("PublicSite"),
                "expected PublicSite rejection for {ip}, got: {err}"
            );
        }

        // Direct connect-time DNS validation prevents contacting a bound local listener.
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let port = listener.local_addr().expect("addr").port();
        let resolver: Arc<dyn Resolve> = Arc::new(FixedResolver(IpAddr::from([127, 0, 0, 1])));
        let err = download_image_with(
            &provider_client,
            "http://127.0.0.1:8080/v1",
            &format!("http://rebind.example.com:{port}/generated.png"),
            false,
            || image_download_client(ProxyMode::direct(), Some(Arc::clone(&resolver))),
            &test_ctx(),
            &CancellationToken::new(),
        )
        .await
        .expect_err("rebound host resolving to loopback must be refused");
        assert!(matches!(err, ProviderError::Network(_)), "{err:?}");
        let accepted = tokio::time::timeout(Duration::from_millis(100), listener.accept()).await;
        assert!(accepted.is_err(), "local listener must never be contacted");
    }
}
