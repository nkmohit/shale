//! What a reply costs, decided when it is made and stored with it.
//!
//! The model name alone does not say what a reply costs. `DeepSeek-R1-Distill-Qwen-7B` is free on
//! a llama.cpp server on this computer, while a gateway such as LiteLLM on the same computer may
//! forward the request to a paid API. Shale therefore shows $0 only for a server it recognises as
//! a local runtime, uses the price the user has set for any other server on this computer or the
//! private network, and otherwise says that the cost is unknown.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::ids::ProviderId;
use crate::provider::{
    ModelPricing, ProviderConfig, ProviderKind, TokenUsage, pricing_for_model_at,
};
use crate::provider_choice::EndpointClass;

/// Keychain accounts of the OpenAI-compatible presets that run models themselves. A test in
/// `shale-providers` keeps this list equal to the local presets.
pub const LOCAL_RUNTIME_ACCOUNTS: [&str; 6] = [
    "provider:llamacpp",
    "provider:vllm",
    "provider:jan",
    "provider:localai",
    "provider:mlx-lm",
    "provider:koboldcpp",
];

/// Keychain account of the LiteLLM preset, a gateway without prices of its own.
const LITELLM_ACCOUNT: &str = "provider:litellm";

/// Port that LiteLLM uses by default. No local runtime uses it by default.
const LITELLM_DEFAULT_PORT: u16 = 4000;

/// Highest price per million tokens that the user can set, in USD. It is far above any published
/// price, so a higher number is a typing error.
const MAX_USER_PRICE_USD: f64 = 100_000.0;

/// Price of a reply, fixed when the request was sent and never recalculated.
///
/// Replies without one, including all replies of older versions, are priced by model name.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReplyPricing {
    /// Nobody told Shale what the server charges.
    Unknown,
    /// These rates apply. They are zero for a local runtime.
    Rates(ModelPricing),
}

impl ReplyPricing {
    /// Returns the cost in USD of `usage`, the sum of `request_count` requests, or `None` if it
    /// is unknown. Prefers a valid provider-billed cost reported on `usage`.
    #[must_use]
    pub fn cost_usd(&self, usage: &TokenUsage, request_count: u64) -> Option<f64> {
        if let Some(cost) = usage.billed_cost_usd() {
            return Some(cost);
        }
        match self {
            Self::Unknown => None,
            Self::Rates(rates) => Some(rates.estimate_turn_cost_usd(usage, request_count))
                .filter(|usd| usd.is_finite() && *usd >= 0.0),
        }
    }

    /// Whether the reply costs nothing.
    #[must_use]
    pub fn is_free(&self) -> bool {
        *self == Self::Rates(ModelPricing::free())
    }
}

/// Cost of a stored reply: its provider-billed cost when reported, else its own
/// [`ReplyPricing`], or by model name if it has none.
#[must_use]
pub fn reply_cost_usd(
    pricing: Option<ReplyPricing>,
    provider: ProviderKind,
    model_id: &str,
    usage: &TokenUsage,
    request_count: u64,
    created_at: DateTime<Utc>,
) -> Option<f64> {
    if let Some(cost) = usage.billed_cost_usd() {
        return Some(cost);
    }
    match pricing {
        Some(pricing) => pricing.cost_usd(usage, request_count),
        None => pricing_for_model_at(provider, model_id, created_at)
            .map(|rates| rates.estimate_turn_cost_usd(usage, request_count)),
    }
}

/// Tells the user that a total misses `requests` requests of unknown cost, if there are any.
#[must_use]
pub fn unknown_cost_note(requests: u64) -> Option<String> {
    match requests {
        0 => None,
        1 => Some("The cost of 1 request is unknown and not included.".to_owned()),
        n => Some(format!(
            "The cost of {n} requests is unknown and not included."
        )),
    }
}

/// Price that the user has set for the models of one provider card.
///
/// It belongs to the address it was entered for. If the card is pointed at another server, the
/// price no longer applies, so a $0 set for a server at home cannot hide the cost of a paid API.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProviderPrice {
    pub provider_id: ProviderId,
    pub base_url: String,
    pub rates: ModelPricing,
}

impl ProviderPrice {
    /// Whether the price was set for the server that `card` points to.
    #[must_use]
    pub fn applies_to(&self, card: &ProviderConfig) -> bool {
        fn trimmed(url: &str) -> &str {
            url.trim().trim_end_matches('/')
        }
        self.provider_id == card.id
            && trimmed(&self.base_url).eq_ignore_ascii_case(trimmed(&card.base_url))
    }

    /// Whether all rates are usable amounts.
    #[must_use]
    pub fn is_valid(&self) -> bool {
        [
            Some(self.rates.input_per_million_usd),
            Some(self.rates.output_per_million_usd),
            self.rates.cached_input_per_million_usd,
            self.rates.cache_write_input_per_million_usd,
        ]
        .into_iter()
        .flatten()
        .all(|usd| (0.0..=MAX_USER_PRICE_USD).contains(&usd))
    }
}

impl ProviderConfig {
    /// Decides what a reply of `model_id` on this card costs, given the prices the user has set.
    ///
    /// Returns `None` if the usual price of the model applies, as for every hosted provider.
    #[must_use]
    pub fn reply_pricing(&self, model_id: &str, prices: &[ProviderPrice]) -> Option<ReplyPricing> {
        if !self.accepts_user_price() {
            return None;
        }
        if let Some(price) = prices.iter().find(|p| p.applies_to(self) && p.is_valid()) {
            return Some(ReplyPricing::Rates(price.rates));
        }
        let is_local = self.endpoint_class() == EndpointClass::Local;
        if is_local && self.is_local_runtime() && !is_hosted_only_model(model_id) {
            return Some(ReplyPricing::Rates(ModelPricing::free()));
        }
        // A hosted OpenAI-compatible API is priced by model name. Everything else here is a server
        // that may forward requests to a paid API, or a local runtime at a hosted address.
        let has_usual_price = self.kind == ProviderKind::OpenAiCompatible
            && !is_local
            && self.keychain_account != LITELLM_ACCOUNT;
        (!has_usual_price).then_some(ReplyPricing::Unknown)
    }

    /// Whether the user can set a price for this card. The other kinds have published prices.
    #[must_use]
    pub fn accepts_user_price(&self) -> bool {
        self.kind.is_local() || self.kind == ProviderKind::OpenAiCompatible
    }

    /// Whether the card was set up for software that runs models itself.
    ///
    /// The address is no proof: llama.cpp and a relay can both listen on `127.0.0.1:8080`. The
    /// port of LiteLLM does count against it, for every kind of card: LiteLLM answers the
    /// requests that Shale sends to Ollama and LM Studio too.
    fn is_local_runtime(&self) -> bool {
        (self.kind.is_local() || LOCAL_RUNTIME_ACCOUNTS.contains(&self.keychain_account.as_str()))
            && port_of(self.effective_base_url()) != Some(LITELLM_DEFAULT_PORT)
    }
}

fn port_of(url: &str) -> Option<u16> {
    let (_, rest) = url.trim().split_once("://")?;
    let authority = rest.split(['/', '\\', '?', '#']).next()?;
    let (_, port) = authority.rsplit_once(':')?;
    port.parse().ok()
}

/// Whether the model exists only as a paid service, so that a server which offers it on this
/// computer must be forwarding the request.
///
/// Ollama marks models that run on its own servers with a `cloud` tag. Gateways also list names
/// with a prefix, such as `ft:gpt-4o:acme` or `us.anthropic.claude-opus-5-5`.
fn is_hosted_only_model(model_id: &str) -> bool {
    let id = model_id.trim().to_ascii_lowercase();
    let name = id.rsplit('/').next().unwrap_or_default();
    if name
        .split_once(':')
        .is_some_and(|(_, tag)| tag == "cloud" || tag.ends_with("-cloud"))
    {
        return true;
    }
    name.split([':', '.']).any(is_hosted_only_name)
}

fn is_hosted_only_name(name: &str) -> bool {
    let is_numbered_gpt = name
        .strip_prefix("gpt-")
        .is_some_and(|rest| rest.starts_with(|c: char| ('3'..='9').contains(&c)));
    let is_o_series = ["o1", "o3", "o4"]
        .iter()
        .filter_map(|prefix| name.strip_prefix(prefix))
        .any(|rest| rest.is_empty() || rest.starts_with('-'));
    is_numbered_gpt
        || is_o_series
        || ["claude-", "gemini-", "chatgpt-"]
            .iter()
            .any(|prefix| name.starts_with(prefix))
}

#[cfg(test)]
mod tests {
    use super::*;

    const COMPATIBLE: ProviderKind = ProviderKind::OpenAiCompatible;
    const FREE: Option<ReplyPricing> = Some(ReplyPricing::Rates(ModelPricing::free()));
    const UNKNOWN: Option<ReplyPricing> = Some(ReplyPricing::Unknown);
    /// Matches hosted DeepSeek R1 in the price table.
    const MODEL: &str = "DeepSeek-R1-Distill-Qwen-7B";

    fn card(kind: ProviderKind, base_url: &str, account: &str) -> ProviderConfig {
        ProviderConfig {
            base_url: base_url.to_owned(),
            keychain_account: account.to_owned(),
            ..ProviderConfig::for_kind(kind)
        }
    }

    #[test]
    fn long_prompt_rates_follow_the_average_prompt_of_a_turn() {
        let mut rates = ModelPricing::new(1.0, 0.0);
        rates.long_context = Some(crate::provider::LongContextPricing {
            above_prompt_tokens: 200_000,
            input_per_million_usd: 2.0,
            output_per_million_usd: 0.0,
            cached_input_per_million_usd: None,
            cache_write_input_per_million_usd: None,
        });
        let usage = TokenUsage {
            input_tokens: 300_000,
            ..TokenUsage::default()
        };
        let cost = |requests| {
            ReplyPricing::Rates(rates)
                .cost_usd(&usage, requests)
                .unwrap()
        };
        assert!((cost(2) - 0.3).abs() < 1e-9);
        assert!((cost(1) - 0.6).abs() < 1e-9);
    }

    #[test]
    fn only_a_recognised_local_runtime_on_a_private_address_is_free() {
        let custom = COMPATIBLE.default_keychain_account();
        let ollama = ProviderKind::Ollama.default_keychain_account();
        let lm_studio = ProviderKind::LmStudio.default_keychain_account();
        for (kind, base_url, account, expected) in [
            (
                COMPATIBLE,
                "http://127.0.0.1:8000/v1",
                "provider:vllm",
                FREE,
            ),
            (
                COMPATIBLE,
                "http://localhost:9999/v1",
                "provider:llamacpp",
                FREE,
            ),
            (
                COMPATIBLE,
                "https://192.168.1.20:8000/v1",
                "provider:vllm",
                FREE,
            ),
            (ProviderKind::Ollama, "", ollama, FREE),
            // A runtime card that was pointed at something else.
            (
                COMPATIBLE,
                "http://127.0.0.1:4000/v1",
                "provider:vllm",
                UNKNOWN,
            ),
            (
                COMPATIBLE,
                "https://openrouter.ai/api/v1",
                "provider:vllm",
                None,
            ),
            (ProviderKind::Ollama, "https://ollama.com", ollama, UNKNOWN),
            // LiteLLM answers the requests of these cards too.
            (
                ProviderKind::Ollama,
                "http://localhost:4000",
                ollama,
                UNKNOWN,
            ),
            (
                ProviderKind::LmStudio,
                "http://127.0.0.1:4000/v1",
                lm_studio,
                UNKNOWN,
            ),
            (
                ProviderKind::LmStudio,
                "http://127.0.0.1:1234/v1",
                lm_studio,
                FREE,
            ),
            // Any other server on this computer or network may forward to a paid API.
            (COMPATIBLE, "http://127.0.0.1:8000/v1", custom, UNKNOWN),
            (COMPATIBLE, "https://192.168.1.20:4000/v1", custom, UNKNOWN),
            (
                COMPATIBLE,
                "http://127.0.0.1:8787/v1",
                "provider:groq",
                UNKNOWN,
            ),
            (
                COMPATIBLE,
                "https://llm.example.com/v1",
                LITELLM_ACCOUNT,
                UNKNOWN,
            ),
            // Hosted providers keep the price of the model.
            (
                COMPATIBLE,
                "https://api.groq.com/openai/v1",
                "provider:groq",
                None,
            ),
            (COMPATIBLE, "https://llm.example.com/v1", custom, None),
            (
                ProviderKind::OpenAi,
                "http://127.0.0.1:8787/v1",
                "provider:openai",
                None,
            ),
        ] {
            assert_eq!(
                card(kind, base_url, account).reply_pricing(MODEL, &[]),
                expected,
                "{kind:?} {base_url} {account}"
            );
        }
    }

    #[test]
    fn paid_models_on_a_local_card_are_not_free() {
        let vllm = card(COMPATIBLE, "http://127.0.0.1:8000/v1", "provider:vllm");
        for model in [
            "gpt-6.2-sol",
            "openai/gpt-4o",
            "o3",
            "o4-mini",
            "claude-opus-5-5",
            "gemini-4-hydrogen",
            "glm-5:cloud",
            "gpt-oss:120b-cloud",
            "ft:gpt-4o:acme::abc123",
            "ft:o4-mini:acme::abc123",
            "us.anthropic.claude-opus-5-5-v1:0",
            "bedrock/anthropic.claude-haiku-5-5",
        ] {
            assert_eq!(vllm.reply_pricing(model, &[]), UNKNOWN, "{model}");
        }
        for model in [
            "gpt-oss-120b",
            "gpt-oss:120b",
            "gpt-2",
            "gemma-4-27b",
            "qwen4:35b-a3b",
            "Llama-3.3-70B-Instruct.Q4_K_M.gguf",
            "o1js",
            "default",
        ] {
            assert_eq!(vllm.reply_pricing(model, &[]), FREE, "{model}");
        }
    }

    #[test]
    fn a_user_price_applies_only_to_the_address_it_was_set_for() {
        let mut gateway = card(COMPATIBLE, "http://127.0.0.1:4000/v1", LITELLM_ACCOUNT);
        let rates = ModelPricing::new(1.0, 2.0);
        let price = ProviderPrice {
            provider_id: gateway.id,
            base_url: "http://127.0.0.1:4000/v1/".into(),
            rates,
        };
        let prices = [price.clone()];
        assert_eq!(
            gateway.reply_pricing("gpt-6.2-sol", &prices),
            Some(ReplyPricing::Rates(rates))
        );

        gateway.base_url = "https://openrouter.ai/api/v1".into();
        gateway.keychain_account = "provider:vllm".into();
        assert_eq!(gateway.reply_pricing("gpt-6.2-sol", &prices), None);

        for (input, is_valid) in [
            (0.0, true),
            (MAX_USER_PRICE_USD, true),
            (MAX_USER_PRICE_USD + 1.0, false),
            (1e300, false),
            (-1.0, false),
            (f64::NAN, false),
        ] {
            let price = ProviderPrice {
                rates: ModelPricing::new(input, 2.0),
                ..price.clone()
            };
            assert_eq!(price.is_valid(), is_valid, "{input}");
        }
    }

    #[test]
    fn stored_pricing_wins_over_the_model_name() {
        let usage = TokenUsage {
            input_tokens: 1_000_000,
            output_tokens: 1_000_000,
            ..TokenUsage::default()
        };
        let cost = |pricing| reply_cost_usd(pricing, COMPATIBLE, MODEL, &usage, 1, Utc::now());
        assert_eq!(cost(FREE), Some(0.0));
        assert_eq!(cost(UNKNOWN), None);
        assert_eq!(
            cost(Some(ReplyPricing::Rates(ModelPricing::new(1.0, 2.0)))),
            Some(3.0)
        );
        assert!(cost(None).is_some_and(|usd| usd > 0.0));

        // The stored form must stay readable.
        for (pricing, json) in [
            (UNKNOWN, r#""unknown""#),
            (
                FREE,
                r#"{"rates":{"input_per_million_usd":0.0,"output_per_million_usd":0.0}}"#,
            ),
        ] {
            assert_eq!(serde_json::to_string(&pricing).unwrap(), json);
            let parsed: Option<ReplyPricing> = serde_json::from_str(json).unwrap();
            assert_eq!(parsed, pricing);
        }
    }
}
