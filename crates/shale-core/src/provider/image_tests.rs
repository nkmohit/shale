use super::ProviderKind;

use super::catalog::builtin_model_catalog;
use super::pricing::{estimate_cost_with_images, is_image_generation_model, next_image_price_usd};
use super::usage::TokenUsage;

#[test]
fn a_price_is_named_before_sending_only_when_the_provider_publishes_it() {
    let price = |provider, model: &str| next_image_price_usd(provider, model);
    assert_eq!(
        price(ProviderKind::Google, "gemini-nano-banana-3"),
        Some(0.0336)
    );
    assert_eq!(
        price(ProviderKind::Google, "gemini-3-pro-image"),
        Some(0.134)
    );
    assert_eq!(price(ProviderKind::Ollama, "flux"), Some(0.0));
    // Newer models must not inherit the price of an older one.
    assert_eq!(price(ProviderKind::Google, "gemini-nano-banana-3.5"), None);
    assert_eq!(price(ProviderKind::Google, "gemini-nano-banana-4"), None);
    // Token-billed, shut down, or resold.
    assert_eq!(price(ProviderKind::OpenAi, "gpt-image-2.6-flare"), None);
    assert_eq!(price(ProviderKind::OpenAi, "dall-e-3"), None);
    assert_eq!(
        price(ProviderKind::OpenRouter, "google/gemini-3-pro-image"),
        None
    );
}

#[test]
fn image_families_are_recognized_and_chat_models_are_not() {
    for id in [
        "gpt-image-1",
        "openai/gpt-image-2.5-flare",
        "dall-e-3",
        "black-forest-labs/FLUX.1-schnell",
        "stabilityai/stable-diffusion-xl-base-1.0",
        "gemini-2.5-flash-image",
        "gemini-nano-banana-3",
    ] {
        assert!(is_image_generation_model(id), "{id}");
    }
    for id in ["gpt-6.2-sol", "gemini-4-neon", "claude-opus-5-5", "llava"] {
        assert!(!is_image_generation_model(id), "{id}");
    }
    assert!(
        builtin_model_catalog()
            .iter()
            .filter(|m| m.supports_image_output)
            .all(|m| matches!(m.provider_kind, ProviderKind::OpenAi | ProviderKind::Google))
    );
}

#[test]
fn images_are_priced_per_image_or_by_reported_tokens() {
    let none = TokenUsage::default();
    let cost = |model: &str, usage: &TokenUsage, images| {
        estimate_cost_with_images(ProviderKind::OpenAi, model, usage, images)
    };
    assert_eq!(cost("dall-e-3", &none, 2), Some(0.08));

    // gpt-image bills output tokens; without a usage report the price is unknown.
    let tokens = TokenUsage {
        input_tokens: 1_000,
        output_tokens: 1_000,
        ..none
    };
    let gpt = cost("gpt-image-1", &tokens, 1).expect("token price");
    assert!((gpt - 0.045).abs() < 1e-12, "{gpt}");
    assert_eq!(cost("gpt-image-1", &none, 1), None);

    // The image's own output tokens are not billed again on top of its price.
    let gemini = TokenUsage {
        input_tokens: 1_000,
        output_tokens: 1_390,
        reasoning_tokens: 100,
        ..none
    };
    let pro = estimate_cost_with_images(ProviderKind::Google, "gemini-3-pro-image", &gemini, 1)
        .expect("image price");
    assert!((pro - (0.134 + 0.002 + 0.0012)).abs() < 1e-12, "{pro}");

    // An image model that is not in either table must not borrow a chat price.
    assert_eq!(cost("openai/gpt-5-image", &tokens, 1), None);
    assert_eq!(
        estimate_cost_with_images(ProviderKind::Ollama, "flux", &none, 1),
        Some(0.0)
    );
}
