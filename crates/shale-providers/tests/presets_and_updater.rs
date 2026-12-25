//! Integration tests for provider presets (Groq, DeepSeek, Together AI, Mistral)
//! and the pure-Rust FIPS 180-4 SHA-256 signed release update checker.
//!
//! All network tests run locally against ephemeral `127.0.0.1:0` `axum` servers
//! with zero external network access.

#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use axum::Router;
use axum::body::Body;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use bytes::Bytes;
use futures::StreamExt;
use serde_json::{Value, json};
use shale_core::ids::ConversationId;
use shale_core::provider::{ModelParams, ProviderKind, SecretKey, TokenUsage};
use shale_core::tree::Message;
use shale_providers::{
    ChatRequest, FinishReason, MAX_UPDATE_RESPONSE_BYTES, SemVer, Sha256, StreamPart,
    TARGET_LINUX_X86_64, TARGET_MACOS_ARM64, TARGET_WINDOWS_X86_64, UpdateChecker, UpdateError,
    UpdateStatus, build_provider, builtin_provider_presets, ct_eq, find_provider_preset,
    parse_sha256_sums, sha256, sha256_hex, verify_bytes_sha256, verify_file_sha256,
};
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;

#[path = "support/release_signer.rs"]
mod release_signer;
use release_signer::ReleaseSigner;

async fn spawn_mock(app: Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind loopback listener");
    let addr = listener.local_addr().expect("local_addr");
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    format!("http://{addr}")
}

fn sse_response(chunks: Vec<Bytes>) -> Response {
    let stream = futures::stream::iter(chunks.into_iter().map(Ok::<Bytes, std::io::Error>));
    Response::builder()
        .status(StatusCode::OK)
        .header("content-type", "text/event-stream")
        .body(Body::from_stream(stream))
        .expect("sse response")
}

// ---------------------------------------------------------------------------
// Provider presets catalog & OpenAI-compatible wire tests
// ---------------------------------------------------------------------------

#[test]
fn builtin_presets_cover_groq_deepseek_together_and_mistral_with_valid_metadata() {
    let presets = builtin_provider_presets();
    assert!(presets.len() >= 4);

    let expected_urls = [
        ("groq", "https://api.groq.com/openai/v1", "GROQ_API_KEY"),
        (
            "deepseek",
            "https://api.deepseek.com/v1",
            "DEEPSEEK_API_KEY",
        ),
        (
            "together",
            "https://api.together.xyz/v1",
            "TOGETHER_API_KEY",
        ),
        ("mistral", "https://api.mistral.ai/v1", "MISTRAL_API_KEY"),
    ];

    for (id, expected_url, expected_env) in expected_urls {
        let preset = find_provider_preset(id).expect("preset must exist");
        assert_eq!(preset.id, id);
        assert_eq!(preset.kind, ProviderKind::OpenAiCompatible);
        assert_eq!(preset.base_url, expected_url);
        assert_eq!(preset.api_key_env_hint, expected_env);
        assert_eq!(preset.keychain_account, format!("provider:{id}"));
        assert!(preset.docs_url.starts_with("https://"));
        assert!(!preset.description.is_empty());
        assert!(
            preset.validate().is_ok(),
            "preset `{id}` failed URL validation"
        );
        assert!(
            !preset.default_models.is_empty(),
            "preset `{id}` must have default models"
        );

        let sample_usage = TokenUsage {
            input_tokens: 1_000_000,
            output_tokens: 500_000,
            reasoning_tokens: 0,
            cached_tokens: 0,
            cache_creation_tokens: 0,
            provider_cost_usd: None,
        };
        for model in &preset.default_models {
            assert_eq!(model.provider_kind, ProviderKind::OpenAiCompatible);
            assert!(model.context_window > 0);
            assert!(model.max_output_tokens > 0);
            let pricing = model
                .pricing
                .expect("every preset model must have pricing populated");
            assert!(
                pricing.input_per_million_usd > 0.0 && pricing.output_per_million_usd > 0.0,
                "hosted model `{}` must have non-zero pricing",
                model.id
            );
            assert!(pricing.estimate_cost_usd(&sample_usage) > 0.0);
        }
    }

    assert!(
        find_provider_preset("GROQ").is_some(),
        "lookup ignores case"
    );
    assert!(find_provider_preset("together-ai").is_some());
    assert!(find_provider_preset("mistral_ai").is_some());
    assert!(find_provider_preset("unknown-provider").is_none());
}

/// The first model of a preset is its default: the Zed importer picks it when a config
/// names no model. A change here should be a deliberate, re-verified choice.
#[test]
fn every_preset_lists_its_documented_default_model_first() {
    let expected = [
        ("groq", "openai/gpt-oss-120b"),
        ("deepseek", "deepseek-flash"),
        ("together", "moonshotai/Kimi-K3.1-Pro"),
        ("mistral", "mistral-large-latest"),
        ("perplexity", "sonar-pro"),
        ("xai", "grok-3"),
        ("fireworks", "accounts/fireworks/models/deepseek-r1"),
        ("cerebras", "gpt-oss-120b"),
        ("sambanova", "Meta-Llama-3.3-70B-Instruct"),
        ("cohere", "command-a-03-2025"),
        ("github-models", "gpt-4o"),
        ("huggingface", "Qwen/Qwen2.5-72B-Instruct"),
        ("nvidia-nim", "meta/llama-3.3-70b-instruct"),
        ("hyperbolic", "deepseek-ai/DeepSeek-R1"),
        ("nebius", "deepseek-ai/DeepSeek-R1"),
        ("siliconflow", "deepseek-ai/DeepSeek-V3"),
        ("novita", "deepseek/deepseek-r1"),
        ("litellm", "gpt-6.2-sol"),
        ("azure-openai", "gpt-6.3-astra"),
        ("vercel-ai-gateway", "openai/gpt-6.2-sol"),
        ("cloudflare-ai-gateway", "openai/gpt-6.2-sol"),
        ("ollama", "qwen4:35b-a3b"),
        ("lm-studio", "qwen2.5-coder-14b-instruct"),
        ("llamacpp", "default"),
        ("vllm", "meta-llama/Llama-3.3-70B-Instruct"),
        ("jan", "llama3.2-3b-instruct"),
        ("localai", "llama-3.2-3b-instruct"),
        ("mlx-lm", "mlx-community/Qwen2.5-Coder-14B-Instruct-4bit"),
        ("koboldcpp", "koboldcpp-local"),
    ];
    let presets = builtin_provider_presets();
    let actual: Vec<(&str, &str)> = presets
        .iter()
        .map(|p| (p.id.as_str(), p.default_models[0].id.as_str()))
        .collect();
    assert_eq!(actual, expected);
}

/// Pins limits, capabilities, and prices to the provider pages checked on 2026-12-23.
#[test]
fn refreshed_presets_match_published_limits_and_prices() {
    // (id, context, max output, vision, input, output, cached input)
    type Row = (&'static str, u32, u32, bool, f64, f64, Option<f64>);
    let expected: [(&str, &[Row]); 5] = [
        (
            "groq",
            &[
                (
                    "openai/gpt-oss-120b",
                    131_072,
                    65_536,
                    false,
                    0.33,
                    0.71,
                    Some(0.17),
                ),
                (
                    "openai/gpt-oss-20b",
                    131_072,
                    65_536,
                    false,
                    0.17,
                    0.36,
                    Some(0.09),
                ),
            ],
        ),
        (
            "deepseek",
            &[
                (
                    "deepseek-flash",
                    1_000_000,
                    384_000,
                    true,
                    0.30,
                    1.20,
                    Some(0.006),
                ),
                (
                    "deepseek-v4-pro",
                    1_000_000,
                    384_000,
                    false,
                    1.32,
                    3.96,
                    Some(0.044),
                ),
            ],
        ),
        (
            "together",
            &[
                (
                    "moonshotai/Kimi-K3.1-Pro",
                    1_048_576,
                    16_384,
                    true,
                    2.00,
                    10.00,
                    Some(0.20),
                ),
                (
                    "zai-org/GLM-5.3",
                    1_048_575,
                    16_384,
                    false,
                    1.26,
                    3.96,
                    Some(0.234),
                ),
                (
                    "deepseek-ai/DeepSeek-V4.1-Flash-1017",
                    1_000_000,
                    16_384,
                    false,
                    0.30,
                    1.20,
                    Some(0.006),
                ),
                ("Qwen/Qwen3.5-9B", 262_144, 16_384, true, 0.17, 0.25, None),
            ],
        ),
        (
            "mistral",
            &[
                (
                    "mistral-large-latest",
                    1_000_000,
                    16_384,
                    true,
                    0.70,
                    2.10,
                    Some(0.07),
                ),
                (
                    "mistral-small-latest",
                    256_000,
                    16_384,
                    true,
                    0.15,
                    0.60,
                    None,
                ),
            ],
        ),
        (
            "cerebras",
            &[
                ("gpt-oss-120b", 131_072, 40_960, false, 0.35, 0.75, None),
                ("qwen-3.8-27b", 131_072, 40_960, true, 0.99, 1.49, None),
            ],
        ),
    ];

    for (preset_id, rows) in expected {
        let preset = find_provider_preset(preset_id).expect("preset must exist");
        let actual: Vec<Row> = rows
            .iter()
            .map(|row| {
                let model = preset
                    .find_model(row.0)
                    .unwrap_or_else(|| panic!("{preset_id} misses {}", row.0));
                assert!(model.supports_tools, "{} supports tools", row.0);
                assert!(model.supports_reasoning, "{} supports reasoning", row.0);
                let pricing = model.pricing.expect("published price");
                (
                    row.0,
                    model.context_window,
                    model.max_output_tokens,
                    model.supports_vision == Some(true),
                    pricing.input_per_million_usd,
                    pricing.output_per_million_usd,
                    pricing.cached_input_per_million_usd,
                )
            })
            .collect();
        assert_eq!(actual, rows, "{preset_id}");
        // No other model is listed, so a retired id cannot linger in the picker.
        assert_eq!(preset.default_models.len(), rows.len(), "{preset_id}");
    }
}

#[test]
fn preset_to_provider_config_excludes_secrets_and_builds_openai_provider() {
    for preset in builtin_provider_presets() {
        let cfg = preset.to_provider_config();
        assert_eq!(cfg.kind, preset.kind);
        assert!(matches!(
            cfg.kind,
            ProviderKind::OpenAiCompatible | ProviderKind::Ollama | ProviderKind::LmStudio
        ));
        assert_eq!(cfg.display_name, preset.display_name);
        assert_eq!(cfg.base_url, preset.base_url);
        assert_eq!(cfg.keychain_account, preset.keychain_account);
        assert!(cfg.enabled);

        // Config serialization must never carry API keys, only keychain account references.
        let json = serde_json::to_string(&cfg).expect("serialize ProviderConfig");
        assert!(json.contains(&preset.keychain_account));
        assert!(!json.contains("api_key"));
        assert!(!json.contains("secret"));

        let provider = build_provider(
            &cfg,
            Some(SecretKey::new(format!("sk-test-{}-key", preset.id))),
        )
        .expect("build_provider must succeed for every built-in preset");
        assert_eq!(provider.kind(), preset.kind);
    }
}

#[tokio::test]
async fn all_presets_stream_cleanly_through_openai_compatible_sse_transport() {
    let seen_requests: Arc<Mutex<Vec<(String, String)>>> = Arc::new(Mutex::new(Vec::new()));
    let seen_srv = Arc::clone(&seen_requests);

    let app = Router::new().route(
        "/v1/chat/completions",
        post(move |headers: HeaderMap, body: String| {
            let seen_srv = Arc::clone(&seen_srv);
            async move {
                let auth = headers
                    .get("authorization")
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("")
                    .to_owned();
                let parsed: Value = serde_json::from_str(&body).expect("valid request json");
                let model = parsed["model"].as_str().unwrap_or("").to_owned();
                seen_srv.lock().await.push((auth, model.clone()));

                let sse = if model == "deepseek-flash" {
                    concat!(
                        "data: {\"id\":\"cmpl_r1\",\"choices\":[{\"index\":0,\"delta\":{\"reasoning_content\":\"Step 1. \"}}]}\n\n",
                        "data: {\"id\":\"cmpl_r1\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"Final answer.\"}}]}\n\n",
                        "data: {\"id\":\"cmpl_r1\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
                        "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":20,\"completion_tokens\":12}}\n\n",
                        "data: [DONE]\n\n"
                    )
                } else {
                    concat!(
                        "data: {\"id\":\"cmpl_1\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"Hello from preset!\"}}]}\n\n",
                        "data: {\"id\":\"cmpl_1\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
                        "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":15,\"completion_tokens\":8}}\n\n",
                        "data: [DONE]\n\n"
                    )
                };
                sse_response(vec![Bytes::from(sse)])
            }
        }),
    );

    let base = spawn_mock(app).await;
    let presets = builtin_provider_presets();

    for preset in &presets {
        let mut cfg = preset.to_provider_config();
        cfg.base_url = format!("{base}/v1");

        let api_key = format!("sk-preset-{}", preset.id);
        let provider = build_provider(&cfg, Some(SecretKey::new(api_key.clone())))
            .expect("build provider for local mock");

        let model_id = preset.default_models[0].id.clone();

        let req = ChatRequest::new(
            model_id.clone(),
            vec![Message::user(ConversationId::new(), None, "ping")],
            ModelParams::default(),
        );

        let mut stream = provider
            .stream_chat(req, CancellationToken::new())
            .await
            .expect("stream_chat starts cleanly");

        let mut text = String::new();
        let mut reasoning = String::new();
        let mut finish = None;
        let mut usage = None;

        while let Some(item) = stream.next().await {
            match item.expect("clean stream part") {
                StreamPart::Text(t) => text.push_str(&t),
                StreamPart::Reasoning(r) => reasoning.push_str(&r),
                StreamPart::Usage(u) => usage = Some(u),
                StreamPart::Finish(f) => finish = Some(f),
                _ => {}
            }
        }

        assert_eq!(finish, Some(FinishReason::Stop));
        assert!(usage.is_some());
        if preset.id == "deepseek" {
            assert_eq!(reasoning, "Step 1. ");
            assert_eq!(text, "Final answer.");
        } else {
            assert_eq!(text, "Hello from preset!");
        }
    }

    let recorded = seen_requests.lock().await;
    assert_eq!(recorded.len(), presets.len());
    assert_eq!(
        recorded[0],
        (
            "Bearer sk-preset-groq".to_owned(),
            "openai/gpt-oss-120b".to_owned()
        )
    );
    assert_eq!(
        recorded[1],
        (
            "Bearer sk-preset-deepseek".to_owned(),
            "deepseek-flash".to_owned()
        )
    );
    assert_eq!(
        recorded[2],
        (
            "Bearer sk-preset-together".to_owned(),
            "moonshotai/Kimi-K3.1-Pro".to_owned()
        )
    );
    assert_eq!(
        recorded[3],
        (
            "Bearer sk-preset-mistral".to_owned(),
            "mistral-large-latest".to_owned()
        )
    );
}

// ---------------------------------------------------------------------------
// FIPS 180-4 SHA-256, ct_eq, SHA256SUMS.txt, and file verification tests
// ---------------------------------------------------------------------------

#[test]
fn sha256_matches_official_nist_fips_180_4_test_vectors() {
    // NIST FIPS 180-4 / CAVP standard SHA-256 test vectors.
    assert_eq!(
        sha256_hex(b""),
        "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
    );
    assert_eq!(
        sha256_hex(b"abc"),
        "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
    );
    assert_eq!(
        sha256_hex(b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"),
        "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
    );

    // 1,000,000 repetitions of 'a' (multi-block NIST vector).
    let million_a = vec![b'a'; 1_000_000];
    assert_eq!(
        sha256_hex(&million_a),
        "cdc76e5c9914fb9281a1c7e284d73e67f1809a48a497200e046d39ccc7112cd0"
    );

    // Streaming updates across odd chunk boundaries must match one-shot digest.
    let payload = b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq";
    let mut streaming = Sha256::new();
    for chunk in payload.chunks(5) {
        streaming.update(chunk);
    }
    assert_eq!(streaming.finalize(), sha256(payload));
}

#[test]
fn constant_time_eq_and_bytes_and_file_verification() {
    let digest = sha256(b"shale release payload");
    let mut flipped_start = digest;
    flipped_start[0] ^= 0x01;
    let mut flipped_end = digest;
    flipped_end[31] ^= 0x80;

    assert!(ct_eq(&digest, &digest));
    assert!(!ct_eq(&digest, &flipped_start));
    assert!(!ct_eq(&digest, &flipped_end));
    assert!(!ct_eq(&digest, &digest[..31]));

    let hex = sha256_hex(b"shale release payload");
    assert!(verify_bytes_sha256(b"shale release payload", &hex).is_ok());
    assert!(verify_bytes_sha256(b"shale release payload", &hex.to_ascii_uppercase()).is_ok());

    let mismatch = verify_bytes_sha256(b"shale release payloaD", &hex);
    assert!(matches!(
        mismatch,
        Err(UpdateError::ChecksumMismatch { .. })
    ));

    assert!(matches!(
        verify_bytes_sha256(b"abc", "deadbeef"),
        Err(UpdateError::InvalidChecksumFormat(_))
    ));
    assert!(matches!(
        verify_bytes_sha256(
            b"abc",
            "zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzz"
        ),
        Err(UpdateError::InvalidChecksumFormat(_))
    ));

    // File streaming verification (> 64 KiB to cover multi-chunk reads).
    let file_bytes: Vec<u8> = (0..140_000u32).map(|i| (i % 251) as u8).collect();
    let expected_file_hex = sha256_hex(&file_bytes);
    let temp_path = std::env::temp_dir().join(format!(
        "shale-updater-test-{}-{}.bin",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("system clock")
            .as_nanos()
    ));
    std::fs::write(&temp_path, &file_bytes).expect("write temp artifact");

    assert!(verify_file_sha256(&temp_path, &expected_file_hex).is_ok());

    let mut tampered = file_bytes;
    tampered[70_000] ^= 0xff;
    std::fs::write(&temp_path, &tampered).expect("write tampered artifact");
    assert!(matches!(
        verify_file_sha256(&temp_path, &expected_file_hex),
        Err(UpdateError::ChecksumMismatch { .. })
    ));

    let _ = std::fs::remove_file(&temp_path);
    assert!(matches!(
        verify_file_sha256(&temp_path, &expected_file_hex),
        Err(UpdateError::Io(_))
    ));
}

#[test]
fn parse_sha256_sums_supports_text_and_binary_modes_and_rejects_malformed_lines() {
    let h1 = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";
    let h2 = "E3B0C44298FC1C149AFBF4C8996FB92427AE41E4649B934CA495991B7852B855";
    let h3 = "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1";

    let manifest = format!(
        "# Shale release checksums\n\
         \n\
         {h1}  shale-v0.2.0-x86_64-unknown-linux-gnu.tar.gz\n\
         {h2} *shale-v0.2.0-aarch64-apple-darwin.tar.gz\n\
         {h3}  ./shale-v0.2.0-x86_64-pc-windows-msvc.zip\n\
         deadbeef  too-short.tar.gz\n\
         {h1}a  65-hex-chars.tar.gz\n\
         zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzz  non-hex.tar.gz\n\
         {h1}  ../traversal.tar.gz\n\
         {h1}  nested/path.tar.gz\n\
         {h1}  \n"
    );

    let parsed = parse_sha256_sums(&manifest);
    assert_eq!(parsed.len(), 3);
    assert_eq!(
        parsed
            .get("shale-v0.2.0-x86_64-unknown-linux-gnu.tar.gz")
            .map(String::as_str),
        Some(h1)
    );
    assert_eq!(
        parsed
            .get("shale-v0.2.0-aarch64-apple-darwin.tar.gz")
            .map(String::as_str),
        Some("e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855")
    );
    assert_eq!(
        parsed
            .get("shale-v0.2.0-x86_64-pc-windows-msvc.zip")
            .map(String::as_str),
        Some(h3)
    );
}

// ---------------------------------------------------------------------------
// SemVer 2.0.0 parsing & ordering tests
// ---------------------------------------------------------------------------

#[test]
fn semver_ordering_and_parsing_edge_cases() {
    let ordered = [
        "v0.1.0",
        "v0.1.1",
        "v0.2.0-alpha.1",
        "v0.2.0-beta.1",
        "v0.2.0-beta.2",
        "v0.2.0-beta.10",
        "v0.2.0",
        "v1.0.0",
    ]
    .map(|tag| SemVer::parse_tag(tag).expect("valid semver"));

    for pair in ordered.windows(2) {
        assert!(pair[0] < pair[1], "expected {} < {}", pair[0], pair[1]);
    }

    // Build metadata is ignored for precedence and equality.
    assert_eq!(
        SemVer::parse_tag("v0.2.0+20261213").expect("with build"),
        SemVer::parse_tag("0.2.0").expect("plain")
    );

    // Invalid tags rejected cleanly.
    for bad in [
        "",
        "v",
        "0.1",
        "1.2.3.4",
        "01.0.0",
        "1.02.0",
        "v1.0.0-",
        "v1.0.0+",
        "v1.0.0-alpha..1",
        "not-a-version",
    ] {
        assert!(
            matches!(SemVer::parse_tag(bad), Err(UpdateError::InvalidVersion(_))),
            "expected InvalidVersion for `{bad}`"
        );
    }
}

// ---------------------------------------------------------------------------
// Local axum mock GitHub Releases server & SSRF / security tests
// ---------------------------------------------------------------------------

#[tokio::test]
async fn updater_handles_up_to_date_downgrade_prevention_and_draft_releases() {
    let app = Router::new()
        .route(
            "/stable/latest",
            get(|| async {
                axum::Json(json!({
                    "tag_name": "v0.2.0",
                    "html_url": "https://github.com/nkmohit/shale/releases/tag/v0.2.0",
                    "body": "Release notes",
                    "draft": false,
                    "assets": []
                }))
            }),
        )
        .route(
            "/draft/latest",
            get(|| async {
                axum::Json(json!({
                    "tag_name": "v9.9.9",
                    "html_url": "https://github.com/nkmohit/shale/releases/tag/v9.9.9",
                    "body": "Unpublished draft",
                    "draft": true,
                    "assets": []
                }))
            }),
        );

    let base = spawn_mock(app).await;

    let checker =
        UpdateChecker::with_endpoint(format!("{base}/stable/latest")).expect("loopback checker");
    assert_eq!(
        checker
            .check_latest_release("0.2.0")
            .await
            .expect("same version"),
        UpdateStatus::UpToDate
    );
    // Never downgrade when installed version is newer than latest tag.
    assert_eq!(
        checker
            .check_latest_release("0.3.0")
            .await
            .expect("newer local version"),
        UpdateStatus::UpToDate
    );

    let draft_checker =
        UpdateChecker::with_endpoint(format!("{base}/draft/latest")).expect("draft checker");
    assert_eq!(
        draft_checker
            .check_latest_release("0.1.0")
            .await
            .expect("draft ignored"),
        UpdateStatus::UpToDate
    );
}

#[tokio::test]
async fn updater_detects_update_matches_platform_assets_and_verifies_sha256sums() {
    let mac_bytes = b"mock-shale-macos-arm64-archive-v0.2.0".to_vec();
    let linux_bytes = b"mock-shale-linux-x86_64-archive-v0.2.0".to_vec();
    let win_bytes = b"mock-shale-windows-x86_64-archive-v0.2.0".to_vec();

    let mac_hex = sha256_hex(&mac_bytes);
    let linux_hex = sha256_hex(&linux_bytes);
    let win_hex = sha256_hex(&win_bytes);

    let sums_body = format!(
        "{mac_hex}  shale-v0.2.0-{TARGET_MACOS_ARM64}.tar.gz\n\
         {linux_hex}  shale-v0.2.0-{TARGET_LINUX_X86_64}.tar.gz\n\
         {win_hex} *shale-v0.2.0-{TARGET_WINDOWS_X86_64}.zip\n"
    );
    let signer = ReleaseSigner::new();
    let signature = signer.sign(&sums_body, "v0.2.0");

    let base_holder: Arc<Mutex<String>> = Arc::new(Mutex::new(String::new()));
    let base_for_handler = Arc::clone(&base_holder);
    let sums_for_handler = sums_body.clone();

    let app = Router::new()
        .route(
            "/releases/latest",
            get(move || {
                let base_for_handler = Arc::clone(&base_for_handler);
                async move {
                    let base = base_for_handler.lock().await.clone();
                    axum::Json(json!({
                        "tag_name": "v0.2.0",
                        "html_url": format!("{base}/releases/tag/v0.2.0"),
                        "body": "## Highlights\n- Provider presets\n- Signed updates",
                        "draft": false,
                        "assets": [
                            {
                                "name": format!("shale-v0.2.0-{TARGET_MACOS_ARM64}.tar.gz.sha256"),
                                "browser_download_url": format!("{base}/dl/mac.sha256")
                            },
                            {
                                "name": format!("shale-v0.2.0-{TARGET_MACOS_ARM64}.tar.gz"),
                                "browser_download_url": format!("{base}/dl/shale-v0.2.0-{TARGET_MACOS_ARM64}.tar.gz")
                            },
                            {
                                "name": format!("shale-v0.2.0-{TARGET_LINUX_X86_64}.tar.gz"),
                                "browser_download_url": format!("{base}/dl/shale-v0.2.0-{TARGET_LINUX_X86_64}.tar.gz")
                            },
                            {
                                "name": format!("shale-v0.2.0-{TARGET_WINDOWS_X86_64}.zip"),
                                "browser_download_url": format!("{base}/dl/shale-v0.2.0-{TARGET_WINDOWS_X86_64}.zip")
                            },
                            {
                                "name": "SHA256SUMS.txt",
                                "browser_download_url": format!("{base}/dl/SHA256SUMS.txt")
                            },
                            {
                                "name": "SHA256SUMS.txt.minisig",
                                "browser_download_url": format!("{base}/dl/SHA256SUMS.txt.minisig")
                            }
                        ]
                    }))
                }
            }),
        )
        .route(
            "/dl/SHA256SUMS.txt.minisig",
            get(move || {
                let body = signature.clone();
                async move { body }
            }),
        )
        .route(
            "/dl/SHA256SUMS.txt",
            get(move || {
                let sums = sums_for_handler.clone();
                async move { sums }
            }),
        );

    let base = spawn_mock(app).await;
    *base_holder.lock().await = base.clone();

    let cases = [
        (
            TARGET_MACOS_ARM64,
            format!("shale-v0.2.0-{TARGET_MACOS_ARM64}.tar.gz"),
            mac_bytes,
            mac_hex,
        ),
        (
            TARGET_LINUX_X86_64,
            format!("shale-v0.2.0-{TARGET_LINUX_X86_64}.tar.gz"),
            linux_bytes,
            linux_hex,
        ),
        (
            TARGET_WINDOWS_X86_64,
            format!("shale-v0.2.0-{TARGET_WINDOWS_X86_64}.zip"),
            win_bytes,
            win_hex,
        ),
    ];

    for (target, expected_asset, valid_bytes, expected_hex) in cases {
        let checker = UpdateChecker::with_endpoint(format!("{base}/releases/latest"))
            .expect("checker")
            .with_release_public_key(&signer.public_key())
            .expect("release key")
            .with_target(target);
        let status = checker
            .check_latest_release("0.1.0")
            .await
            .expect("update check succeeds");

        let UpdateStatus::UpdateAvailable(info) = status else {
            panic!("expected UpdateAvailable for {target}");
        };
        assert_eq!(info.version, SemVer::parse_tag("0.2.0").expect("0.2.0"));
        assert_eq!(info.tag, "v0.2.0");
        assert!(info.release_notes.contains("Signed updates"));
        assert_eq!(info.asset_name.as_deref(), Some(expected_asset.as_str()));
        assert_eq!(
            info.asset_url.as_deref(),
            Some(format!("{base}/dl/{expected_asset}").as_str())
        );
        assert_eq!(info.expected_sha256.as_deref(), Some(expected_hex.as_str()));

        // Matching archive bytes verify cleanly; tampered bytes are rejected.
        let digest = info.expected_sha256.as_deref().expect("sha256 present");
        assert!(verify_bytes_sha256(&valid_bytes, digest).is_ok());

        let mut tampered = valid_bytes;
        tampered[0] ^= 0x01;
        assert!(matches!(
            verify_bytes_sha256(&tampered, digest),
            Err(UpdateError::ChecksumMismatch { .. })
        ));
    }
}

#[tokio::test]
async fn updater_rejects_http_errors_redirects_oversized_bodies_and_malformed_json() {
    let redirect_target_hits = Arc::new(AtomicUsize::new(0));
    let redirect_hits_srv = Arc::clone(&redirect_target_hits);

    let app = Router::new()
        .route(
            "/err500",
            get(|| async { (StatusCode::INTERNAL_SERVER_ERROR, "upstream failure") }),
        )
        .route(
            "/redirect",
            get(|| async {
                Response::builder()
                    .status(StatusCode::FOUND)
                    .header("location", "/redirect-target")
                    .body(Body::empty())
                    .expect("redirect response")
            }),
        )
        .route(
            "/redirect-target",
            get(move || {
                let hits = Arc::clone(&redirect_hits_srv);
                async move {
                    hits.fetch_add(1, Ordering::SeqCst);
                    "should never be reached"
                }
            }),
        )
        .route(
            "/oversized",
            get(|| async {
                let big = vec![b'x'; MAX_UPDATE_RESPONSE_BYTES + 1024];
                (StatusCode::OK, big).into_response()
            }),
        )
        .route("/bad-json", get(|| async { "{not-json" }));

    let base = spawn_mock(app).await;

    let err_500 = UpdateChecker::with_endpoint(format!("{base}/err500"))
        .expect("checker")
        .check_latest_release("0.1.0")
        .await;
    assert!(matches!(
        err_500,
        Err(UpdateError::Http { status: 500, .. })
    ));

    let err_redir = UpdateChecker::with_endpoint(format!("{base}/redirect"))
        .expect("checker")
        .check_latest_release("0.1.0")
        .await;
    assert!(matches!(
        err_redir,
        Err(UpdateError::Http { status: 302, .. })
    ));
    assert_eq!(
        redirect_target_hits.load(Ordering::SeqCst),
        0,
        "redirects must never be followed"
    );

    let err_big = UpdateChecker::with_endpoint(format!("{base}/oversized"))
        .expect("checker")
        .check_latest_release("0.1.0")
        .await;
    assert!(matches!(
        err_big,
        Err(UpdateError::ResponseTooLarge {
            limit_bytes
        }) if limit_bytes == MAX_UPDATE_RESPONSE_BYTES
    ));

    let err_json = UpdateChecker::with_endpoint(format!("{base}/bad-json"))
        .expect("checker")
        .check_latest_release("0.1.0")
        .await;
    assert!(matches!(err_json, Err(UpdateError::InvalidPayload(_))));
}

#[tokio::test]
async fn updater_enforces_https_only_and_ssrf_guards_on_endpoints_and_payload_urls() {
    // Default GitHub HTTPS endpoint constructs cleanly.
    assert!(UpdateChecker::new().is_ok());

    // Reject plain HTTP on remote hosts, private IPs, metadata endpoints, credentials, and bad schemes.
    let blocked_endpoints = [
        "http://api.github.com/repos/nkmohit/shale/releases/latest",
        "http://example.com/releases/latest",
        "ftp://api.github.com/releases/latest",
        "file:///etc/passwd",
        "https://user:pass@api.github.com/releases/latest",
        "https://169.254.169.254/latest/meta-data",
        "https://metadata.google.internal/computeMetadata/v1/",
        "https://10.0.0.1/releases/latest",
        "https://192.168.1.5/releases/latest",
        "https://[fe80::1]/releases/latest",
        "http://0.0.0.0:8080/releases/latest",
        "https://printer.local/releases/latest",
        "https://api.github.com/releases\n/latest",
    ];
    for url in blocked_endpoints {
        assert!(
            matches!(
                UpdateChecker::with_endpoint(url),
                Err(UpdateError::InvalidUrl(_))
            ),
            "expected InvalidUrl for `{url}`"
        );
    }

    // Even when a mock server serves JSON, an insecure remote asset or SSRF checksums URL must be rejected.
    let app = Router::new()
        .route(
            "/insecure-asset",
            get(|| async {
                axum::Json(json!({
                    "tag_name": "v0.2.0",
                    "html_url": "https://github.com/nkmohit/shale/releases/tag/v0.2.0",
                    "body": "notes",
                    "assets": [
                        {
                            "name": format!("shale-v0.2.0-{TARGET_LINUX_X86_64}.tar.gz"),
                            "browser_download_url": "http://downloads.example.com/shale.tar.gz"
                        }
                    ]
                }))
            }),
        )
        .route(
            "/ssrf-sums",
            get(|| async {
                axum::Json(json!({
                    "tag_name": "v0.2.0",
                    "html_url": "https://github.com/nkmohit/shale/releases/tag/v0.2.0",
                    "body": "notes",
                    "assets": [
                        {
                            "name": "SHA256SUMS.txt",
                            "browser_download_url": "https://169.254.169.254/latest/meta-data"
                        }
                    ]
                }))
            }),
        );

    let base = spawn_mock(app).await;

    let insecure_asset_res = UpdateChecker::with_endpoint(format!("{base}/insecure-asset"))
        .expect("checker")
        .with_target(TARGET_LINUX_X86_64)
        .check_latest_release("0.1.0")
        .await;
    assert!(matches!(
        insecure_asset_res,
        Err(UpdateError::InvalidUrl(_))
    ));

    let ssrf_sums_res = UpdateChecker::with_endpoint(format!("{base}/ssrf-sums"))
        .expect("checker")
        .with_target(TARGET_LINUX_X86_64)
        .check_latest_release("0.1.0")
        .await;
    assert!(matches!(ssrf_sums_res, Err(UpdateError::InvalidUrl(_))));
}
