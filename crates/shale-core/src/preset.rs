//! Reusable assistant presets and built-in defaults.

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::ids::PresetId;
use crate::provider::{
    DEFAULT_LOCAL_MODEL_ID, DEFAULT_OPENAI_MODEL_ID, ModelParams, ProviderKind, ReasoningEffort,
};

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
    pub default_model: Option<String>,
    pub default_params: ModelParams,
    /// IDs of the MCP servers whose tools requests may use. Empty means no restriction: every
    /// enabled server. See [`Self::allows_mcp_server`].
    #[serde(default)]
    pub enabled_mcp_servers: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hotkey_slot: Option<u8>,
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
            default_model: None,
            default_params: ModelParams {
                temperature: Some(0.7),
                ..ModelParams::default()
            },
            enabled_mcp_servers: Vec::new(),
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
            default_model: Some("claude-sonnet-5-5".into()),
            default_params: ModelParams {
                temperature: Some(0.2),
                reasoning_effort: Some(ReasoningEffort::Medium),
                ..ModelParams::default()
            },
            enabled_mcp_servers: Vec::new(),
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
            default_model: Some(DEFAULT_OPENAI_MODEL_ID.into()),
            default_params: ModelParams {
                temperature: Some(0.1),
                ..ModelParams::default()
            },
            enabled_mcp_servers: Vec::new(),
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
            default_model: None,
            default_params: ModelParams {
                temperature: Some(0.4),
                ..ModelParams::default()
            },
            enabled_mcp_servers: Vec::new(),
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
            default_model: Some(DEFAULT_LOCAL_MODEL_ID.into()),
            default_params: ModelParams {
                temperature: Some(0.5),
                ..ModelParams::default()
            },
            enabled_mcp_servers: Vec::new(),
            hotkey_slot: Some(5),
        },
    ]
}
