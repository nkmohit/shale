//! Reusable assistant presets and built-in defaults.

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::ids::{PresetId, ProviderId};
use crate::provider::{
    DEFAULT_LOCAL_MODEL_ID, DEFAULT_OPENAI_MODEL_ID, ModelParams, ProviderConfig, ProviderKind,
    ReasoningEffort,
};

/// The exact provider instance and address a preset was saved for.
///
/// Several instances can share a [`ProviderKind`], for example a local server and a
/// hosted service that both speak the OpenAI protocol. The address is kept as well,
/// because an instance can later be pointed somewhere else.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PresetInstance {
    pub provider_id: ProviderId,
    pub base_url: String,
}

impl PresetInstance {
    /// Records `config` as it is configured now.
    #[must_use]
    pub fn of(config: &ProviderConfig) -> Self {
        Self {
            provider_id: config.id,
            base_url: config.base_url.clone(),
        }
    }

    /// Returns whether `config` is the recorded instance, still at the recorded address.
    #[must_use]
    pub fn matches(&self, config: &ProviderConfig) -> bool {
        let address = |url: &str| url.trim().trim_end_matches('/').to_owned();
        self.provider_id == config.id && address(&self.base_url) == address(&config.base_url)
    }
}

/// The built-in "Local Private" preset. It promises that nothing leaves the local network.
pub const LOCAL_PRIVATE_PRESET_ID: PresetId =
    PresetId::from_uuid(Uuid::from_u128(0x54a1_e000_0000_7000_8000_0000_0002_0005));

/// Reusable assistant profile binding a system prompt, default model/parameters,
/// enabled MCP servers, and optional quick-switch hotkey slot (`1..=9`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AssistantPreset {
    pub id: PresetId,
    pub name: String,
    pub description: String,
    pub icon: String,
    pub system_prompt: String,
    pub default_provider: Option<ProviderKind>,
    /// Instance of [`Self::default_provider`] to use. `None` for built-in presets and
    /// for presets saved before instances were recorded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_instance: Option<PresetInstance>,
    pub default_model: Option<String>,
    pub default_params: ModelParams,
    /// IDs of the MCP servers whose tools requests may use. Empty means no restriction: every
    /// enabled server. See [`Self::allows_mcp_server`].
    #[serde(default)]
    pub enabled_mcp_servers: Vec<String>,
    /// Ordered backup targets `(provider card ID, model ID)` tried when a request fails
    /// before any output is emitted. Empty disables automatic fallback.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub fallback: Vec<(ProviderId, String)>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hotkey_slot: Option<u8>,
}

impl AssistantPreset {
    /// Returns whether this is a preset that ships with Shale, still naming the same provider
    /// and model.
    ///
    /// Such a preset means the provider in general. A preset that a user saved or edited was
    /// meant for one certain card, even if it did not record which.
    #[must_use]
    pub fn is_unchanged_builtin(&self) -> bool {
        builtin_presets().iter().any(|builtin| {
            builtin.id == self.id
                && builtin.default_provider == self.default_provider
                && builtin.default_model == self.default_model
        })
    }
}

impl AssistantPreset {
    /// Whether the preset promises that requests stay on this computer or the local network.
    /// Copies of "Local Private" keep the promise in [`ModelParams::local_only`].
    ///
    /// The promise ends once the user edits the preset to a provider that is always hosted. No
    /// card of such a provider could keep it, so every message would be refused.
    #[must_use]
    pub fn stays_local(&self) -> bool {
        let promises_local = self.id == LOCAL_PRIVATE_PRESET_ID || self.default_params.local_only;
        promises_local
            && self
                .default_provider
                .is_none_or(|p| p.is_local() || p == ProviderKind::OpenAiCompatible)
    }
}

impl AssistantPreset {
    /// The system prompt this preset applies, or `None` if it has none.
    #[must_use]
    pub fn effective_prompt(&self) -> Option<&str> {
        let prompt = self.default_params.system_prompt.as_deref();
        Some(prompt.unwrap_or(&self.system_prompt)).filter(|text| !text.trim().is_empty())
    }
}

impl AssistantPreset {
    /// Whether this preset runs on a local provider, like the built-in "Local
    /// Private". While it is active, speech and message text must not go to a
    /// hosted audio service either.
    #[must_use]
    pub fn is_local_only(&self) -> bool {
        self.default_provider.is_some_and(|kind| kind.is_local())
    }

    /// Returns whether requests made with this preset may use tools of `server_id`.
    ///
    /// Binding no server leaves the preset unrestricted. A bound server that was removed
    /// still counts as a binding, so its removal never opens up the others.
    #[must_use]
    pub fn allows_mcp_server(&self, server_id: &str) -> bool {
        self.enabled_mcp_servers.is_empty()
            || self.enabled_mcp_servers.iter().any(|id| id == server_id)
    }

    /// Parameters that selecting this preset applies, including its system prompt.
    #[must_use]
    pub fn applied_params(&self) -> ModelParams {
        let mut params = self.default_params.clone();
        if params.system_prompt.is_none() && !self.system_prompt.is_empty() {
            params.system_prompt = Some(self.system_prompt.clone());
        }
        params.local_only = self.stays_local();
        params
    }
}

/// Returns the deterministic built-in assistant presets shipped with Shale.
#[must_use]
pub fn builtin_presets() -> Vec<AssistantPreset> {
    vec![
        AssistantPreset {
            id: PresetId::from_uuid(Uuid::from_u128(0x54a1_e000_0000_7000_8000_0000_0002_0001)),
            name: "General Assistant".into(),
            description: "Balanced, clear, and direct helper for everyday research and writing."
                .into(),
            icon: "sparkles".into(),
            system_prompt: "You are a clear, accurate, and thoughtful assistant. Answer directly, structure complex explanations cleanly with Markdown, and state uncertainty honestly."
                .into(),
            default_provider: None,
            default_instance: None,
            default_model: None,
            default_params: ModelParams {
                temperature: Some(0.7),
                ..ModelParams::default()
            },
            enabled_mcp_servers: Vec::new(),
            fallback: Vec::new(),
            hotkey_slot: Some(1),
        },
        AssistantPreset {
            id: PresetId::from_uuid(Uuid::from_u128(0x54a1_e000_0000_7000_8000_0000_0002_0002)),
            name: "Rust & Systems Engineer".into(),
            description: "Idiomatic Rust, ownership, async concurrency, and low-level performance."
                .into(),
            icon: "terminal".into(),
            system_prompt: "You are a principal Rust and systems software engineer. Prefer idiomatic, safe, zero-cost abstractions, cite exact complexity and memory implications, avoid unnecessary allocations, and write compiling, well-typed code."
                .into(),
            default_provider: Some(ProviderKind::Anthropic),
            default_instance: None,
            default_model: Some("claude-sonnet-5-5".into()),
            default_params: ModelParams {
                temperature: Some(0.2),
                reasoning_effort: Some(ReasoningEffort::Medium),
                ..ModelParams::default()
            },
            enabled_mcp_servers: Vec::new(),
            fallback: Vec::new(),
            hotkey_slot: Some(2),
        },
        AssistantPreset {
            id: PresetId::from_uuid(Uuid::from_u128(0x54a1_e000_0000_7000_8000_0000_0002_0003)),
            name: "Code Reviewer".into(),
            description: "Deep correctness, security, concurrency, and maintainability review."
                .into(),
            icon: "search-code".into(),
            system_prompt: "You are a meticulous senior code reviewer. Prioritize bugs, race conditions, security vulnerabilities, error handling gaps, and API design issues over stylistic nitpicks. Provide concrete, minimal fixes."
                .into(),
            default_provider: Some(ProviderKind::OpenAi),
            default_instance: None,
            default_model: Some(DEFAULT_OPENAI_MODEL_ID.into()),
            default_params: ModelParams {
                temperature: Some(0.1),
                ..ModelParams::default()
            },
            enabled_mcp_servers: Vec::new(),
            fallback: Vec::new(),
            hotkey_slot: Some(3),
        },
        AssistantPreset {
            id: PresetId::from_uuid(Uuid::from_u128(0x54a1_e000_0000_7000_8000_0000_0002_0004)),
            name: "Concise Technical Writer".into(),
            description: "Crisp documentation, RFCs, READMEs, and architectural explanations."
                .into(),
            icon: "pen-line".into(),
            system_prompt: "You are a technical writer. Produce concise, scannable prose with active voice, concrete examples, and zero filler. Favor tables, bullet lists, and clear headings."
                .into(),
            default_provider: None,
            default_instance: None,
            default_model: None,
            default_params: ModelParams {
                temperature: Some(0.4),
                ..ModelParams::default()
            },
            enabled_mcp_servers: Vec::new(),
            fallback: Vec::new(),
            hotkey_slot: Some(4),
        },
        AssistantPreset {
            id: LOCAL_PRIVATE_PRESET_ID,
            name: "Local Private".into(),
            description: "Uses a local Ollama model. Web search, @url links, and MCP servers can still go online."
                .into(),
            icon: "shield".into(),
            system_prompt: "You are a fast assistant running on a local model. Keep answers concise, practical, and directly actionable."
                .into(),
            default_provider: Some(ProviderKind::Ollama),
            default_instance: None,
            default_model: Some(DEFAULT_LOCAL_MODEL_ID.into()),
            default_params: ModelParams {
                temperature: Some(0.5),
                ..ModelParams::default()
            },
            enabled_mcp_servers: Vec::new(),
            fallback: Vec::new(),
            hotkey_slot: Some(5),
        },
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_private_and_its_copies_stay_local_until_they_get_a_hosted_provider() {
        let builtin = builtin_presets()
            .into_iter()
            .find(|p| p.id == LOCAL_PRIVATE_PRESET_ID)
            .expect("Local Private");
        let mut copy = builtin.clone();
        copy.id = PresetId::new();
        assert!(!copy.stays_local(), "only the ID marks the built-in preset");
        copy.default_params.local_only = true;

        for mut preset in [builtin, copy] {
            assert!(preset.stays_local());
            preset.default_provider = None;
            assert!(preset.stays_local());
            for &kind in ProviderKind::ALL {
                preset.default_provider = Some(kind);
                let can_be_local = matches!(
                    kind,
                    ProviderKind::Ollama | ProviderKind::LmStudio | ProviderKind::OpenAiCompatible
                );
                assert_eq!(preset.stays_local(), can_be_local, "{kind:?}");
            }
        }
    }

    #[test]
    fn fallback_defaults_empty_and_roundtrips() {
        let mut preset = builtin_presets().remove(0);
        let mut value = serde_json::to_value(&preset).expect("serialize preset");
        value.as_object_mut().expect("object").remove("fallback");
        let loaded: AssistantPreset = serde_json::from_value(value).expect("deserialize legacy");
        assert!(loaded.fallback.is_empty());

        let backup_id = ProviderId::new();
        preset.fallback = vec![(backup_id, "gpt-4.1".into())];
        let json = serde_json::to_string(&preset).expect("serialize with fallback");
        let roundtripped: AssistantPreset = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(roundtripped.fallback, vec![(backup_id, "gpt-4.1".into())]);
    }
}
