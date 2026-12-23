//! Context size and residency rules for models served from the user's own computer.

use serde::{Deserialize, Serialize};

use crate::provider::ProviderKind;

/// Context size used for a local model when neither the user nor the server names one.
///
/// Memory use grows with the context size, so this stays small enough for ordinary
/// computers. Models that support more are not opened at their maximum unasked.
pub const DEFAULT_LOCAL_CONTEXT_TOKENS: u32 = 8_192;

/// Smallest accepted [`OllamaSettings::context_tokens`].
pub const MIN_OLLAMA_CONTEXT_TOKENS: u32 = 2_048;
/// Largest accepted [`OllamaSettings::context_tokens`].
pub const MAX_OLLAMA_CONTEXT_TOKENS: u32 = 1_048_576;
/// Longest accepted [`KeepLoaded::Minutes`] (one week).
pub const MAX_KEEP_LOADED_MINUTES: u32 = 7 * 24 * 60;

/// How long Ollama keeps a model in memory after a request.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum KeepLoaded {
    /// The server decides (`OLLAMA_KEEP_ALIVE`, normally 5 minutes).
    #[default]
    ServerDefault,
    Minutes(u32),
    Forever,
    /// Free the memory as soon as the whole reply, including its tool calls and the
    /// automatic chat title, is done.
    UnloadAfterReply,
}

/// User choices for one Ollama provider card.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct OllamaSettings {
    /// Context size to request, or `None` for the server's own size.
    pub context_tokens: Option<u32>,
    pub keep_loaded: KeepLoaded,
}

impl OllamaSettings {
    /// Clamps saved values to the ranges that Shale accepts.
    pub fn sanitize(&mut self) {
        self.context_tokens = self
            .context_tokens
            .map(|n| n.clamp(MIN_OLLAMA_CONTEXT_TOKENS, MAX_OLLAMA_CONTEXT_TOKENS));
        if let KeepLoaded::Minutes(minutes) = &mut self.keep_loaded {
            *minutes = (*minutes).clamp(1, MAX_KEEP_LOADED_MINUTES);
        }
    }
}

/// What a local server reports about the context of one model.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ServedContext {
    /// Largest context the model supports.
    pub model_max: Option<u32>,
    /// Context the server uses without being asked: set in the server or model
    /// configuration, or that of the copy that is loaded now.
    pub server_size: Option<u32>,
}

impl ServedContext {
    /// The context window a request to this model runs with.
    ///
    /// Both the `num_ctx` sent to Ollama and the window shown to the user come from
    /// here, so that they cannot differ. `settings` apply to Ollama only.
    #[must_use]
    pub fn window(self, kind: ProviderKind, model_id: &str, settings: OllamaSettings) -> u32 {
        if kind == ProviderKind::Ollama && is_ollama_cloud_model(model_id) {
            // Cloud models always run at their maximum and use no local memory.
            return self.model_max.unwrap_or(DEFAULT_LOCAL_CONTEXT_TOKENS);
        }
        let chosen = (kind == ProviderKind::Ollama)
            .then_some(settings.context_tokens)
            .flatten();
        let size = chosen
            .or(self.server_size)
            .unwrap_or(DEFAULT_LOCAL_CONTEXT_TOKENS);
        self.model_max.map_or(size, |max| size.min(max))
    }
}

/// Whether an Ollama model runs on ollama.com instead of this computer
/// (`gpt-oss:120b-cloud`, `glm-5:cloud`).
#[must_use]
pub fn is_ollama_cloud_model(model_id: &str) -> bool {
    model_id
        .rsplit_once(':')
        .is_some_and(|(_, tag)| tag == "cloud" || tag.ends_with("-cloud"))
}

#[cfg(test)]
mod tests {
    use super::*;

    const LARGE: ServedContext = ServedContext {
        model_max: Some(131_072),
        server_size: None,
    };

    fn choose(tokens: u32) -> OllamaSettings {
        OllamaSettings {
            context_tokens: Some(tokens),
            ..OllamaSettings::default()
        }
    }

    #[test]
    fn window_prefers_the_user_then_the_server_then_a_careful_default() {
        let window = |served: ServedContext, settings| {
            served.window(ProviderKind::Ollama, "llama3.2", settings)
        };
        let auto = OllamaSettings::default();
        assert_eq!(window(LARGE, auto), DEFAULT_LOCAL_CONTEXT_TOKENS);
        let configured = ServedContext {
            server_size: Some(32_768),
            ..LARGE
        };
        assert_eq!(window(configured, auto), 32_768);
        assert_eq!(window(configured, choose(131_072)), 131_072);
        // Never more than the model supports, and never the model maximum unasked.
        assert_eq!(window(configured, choose(262_144)), 131_072);
        assert_eq!(window(ServedContext::default(), choose(16_384)), 16_384);
    }

    #[test]
    fn ollama_choice_does_not_apply_to_lm_studio_or_cloud_models() {
        assert_eq!(
            LARGE.window(ProviderKind::LmStudio, "qwen", choose(65_536)),
            DEFAULT_LOCAL_CONTEXT_TOKENS
        );
        assert_eq!(
            LARGE.window(ProviderKind::Ollama, "gpt-oss:120b-cloud", choose(4_096)),
            131_072
        );
        assert!(is_ollama_cloud_model("glm-5:cloud"));
        assert!(!is_ollama_cloud_model("cloud"));
        assert!(!is_ollama_cloud_model("llama3.2:latest"));
    }
}
