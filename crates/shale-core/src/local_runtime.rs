//! Context size and residency rules for models served from the user's own computer.

use serde::{Deserialize, Serialize};

use crate::provider::ProviderKind;

/// Context size assumed for a local model until the user or the server names one.
///
/// It is only shown and used for budgets, never sent to a server.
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
    /// Context size to request, or `None` to let the server choose.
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

/// Where a model runs, which decides whether its context size and residency can be chosen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModelHost {
    /// An Ollama server that the user runs, on this computer or another one.
    Ollama,
    /// Ollama's hosted service, reached directly or through a `cloud` model.
    OllamaCloud,
    /// Anything else, including LM Studio.
    Other,
}

impl ModelHost {
    #[must_use]
    pub fn of(kind: ProviderKind, base_url: &str, model_id: &str) -> Self {
        if kind != ProviderKind::Ollama {
            Self::Other
        } else if is_hosted_ollama(base_url) || is_ollama_cloud_model(model_id) {
            Self::OllamaCloud
        } else {
            Self::Ollama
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
    /// The context size to ask for, or `None` to let the server decide.
    ///
    /// Only a size that the user chose is ever sent. Any other number would replace the
    /// server's own configuration, turn off Ollama's fallback to a smaller context when
    /// memory runs out, and reload a model that another program is using.
    #[must_use]
    pub fn requested(self, host: ModelHost, settings: OllamaSettings) -> Option<u32> {
        let chosen = settings
            .context_tokens
            .filter(|_| host == ModelHost::Ollama)?;
        Some(self.model_max.map_or(chosen, |max| chosen.min(max)))
    }

    /// The best known context window of this model, for the gauge and the budgets.
    ///
    /// Until the server has reported a size this is a careful guess. A wrong guess cuts
    /// nothing, because it is never sent.
    #[must_use]
    pub fn window(self, host: ModelHost, settings: OllamaSettings) -> u32 {
        if host == ModelHost::OllamaCloud {
            // Cloud models always run at their maximum and use no local memory.
            return self.model_max.unwrap_or(DEFAULT_LOCAL_CONTEXT_TOKENS);
        }
        let size = self
            .requested(host, settings)
            .or(self.server_size)
            .unwrap_or(DEFAULT_LOCAL_CONTEXT_TOKENS);
        self.model_max.map_or(size, |max| size.min(max))
    }
}

/// A model that a local server holds in memory.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LoadedModel {
    pub name: String,
    /// Context size it was loaded with. Ollama reports it since v0.11.0.
    pub context_length: Option<u32>,
    /// Memory used in total and on the GPU, in bytes.
    pub size: u64,
    pub size_vram: u64,
}

impl LoadedModel {
    /// Whether the model is split between GPU and CPU, which makes it much slower.
    #[must_use]
    pub const fn is_partly_on_cpu(&self) -> bool {
        self.size_vram > 0 && self.size_vram < self.size
    }
}

/// Whether an Ollama model runs on ollama.com instead of the user's own server
/// (`gpt-oss:120b-cloud`, `glm-5:cloud`).
#[must_use]
pub fn is_ollama_cloud_model(model_id: &str) -> bool {
    model_id.rsplit_once(':').is_some_and(|(_, tag)| {
        let tag = tag.to_ascii_lowercase();
        tag == "cloud" || tag.ends_with("-cloud")
    })
}

/// Whether `base_url` is Ollama's hosted service.
///
/// Only its own domain counts. Many people reach their own server through a public
/// name, and there the context size and residency matter as much as on this computer.
#[must_use]
pub fn is_hosted_ollama(base_url: &str) -> bool {
    let address = server_address(base_url);
    let host = address
        .rsplit_once(':')
        .map_or(address.as_str(), |(host, _)| host);
    host == "ollama.com" || host.ends_with(".ollama.com")
}

/// Host and port of `base_url` in one spelling, to tell whether two URLs name the same
/// server. All names of this computer become `localhost`; the path is ignored.
#[must_use]
pub fn server_address(base_url: &str) -> String {
    let url = base_url.trim().to_ascii_lowercase();
    let (scheme, rest) = url.split_once("://").unwrap_or(("http", &url));
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    let authority = authority
        .rsplit_once('@')
        .map_or(authority, |(_, host)| host);
    let default_port = if scheme == "https" { "443" } else { "80" };
    // The colons inside `[::1]` do not start a port.
    let (host, port) = match authority.rsplit_once(':') {
        Some((host, port)) if !port.contains(']') => (host, port),
        _ => (authority, default_port),
    };
    let host = match host.trim_end_matches('.') {
        "127.0.0.1" | "[::1]" | "0.0.0.0" => "localhost",
        host => host,
    };
    format!("{host}:{port}")
}

/// One spelling for the names of an Ollama model. A missing tag means `latest`.
#[must_use]
pub fn ollama_model_key(name: &str) -> String {
    let name = name.trim().to_ascii_lowercase();
    match name.strip_suffix(":latest") {
        Some(bare) => bare.to_owned(),
        None => name,
    }
}

/// Whether two names mean the same Ollama model.
#[must_use]
pub fn same_ollama_model(a: &str, b: &str) -> bool {
    ollama_model_key(a) == ollama_model_key(b)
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
        let window = |served: ServedContext, settings| served.window(ModelHost::Ollama, settings);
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
    fn only_a_size_that_the_user_chose_is_requested() {
        let configured = ServedContext {
            server_size: Some(32_768),
            ..LARGE
        };
        let requested =
            |served: ServedContext, settings| served.requested(ModelHost::Ollama, settings);
        for served in [ServedContext::default(), LARGE, configured] {
            assert_eq!(requested(served, OllamaSettings::default()), None);
        }
        assert_eq!(requested(LARGE, choose(16_384)), Some(16_384));
        assert_eq!(requested(LARGE, choose(262_144)), Some(131_072));
    }

    #[test]
    fn ollama_choice_does_not_apply_to_lm_studio_or_cloud_models() {
        let own = "http://localhost:11434";
        let lm_studio = ModelHost::of(ProviderKind::LmStudio, "http://localhost:1234/v1", "qwen");
        assert_eq!(
            LARGE.window(lm_studio, choose(65_536)),
            DEFAULT_LOCAL_CONTEXT_TOKENS
        );
        // The hosted service lists plain names such as `gpt-oss:120b`.
        for (base_url, model) in [
            (own, "gpt-oss:120b-cloud"),
            (own, "glm-5:cloud"),
            (own, "gpt-oss:Cloud"),
            ("https://ollama.com", "gpt-oss:120b"),
            ("https://api.ollama.com/v1", "gpt-oss:120b"),
        ] {
            let host = ModelHost::of(ProviderKind::Ollama, base_url, model);
            assert_eq!(host, ModelHost::OllamaCloud, "{base_url} {model}");
            assert_eq!(LARGE.window(host, choose(4_096)), 131_072);
            assert_eq!(LARGE.requested(host, choose(4_096)), None);
        }
        for (base_url, model) in [
            (own, "cloud"),
            (own, "llama3.2:latest"),
            ("https://ollama.example.com", "llama3.2"),
            ("https://notollama.com", "llama3.2"),
        ] {
            let host = ModelHost::of(ProviderKind::Ollama, base_url, model);
            assert_eq!(host, ModelHost::Ollama, "{base_url} {model}");
        }
    }

    #[test]
    fn server_address_ignores_spelling_but_not_host_or_port() {
        for same in [
            "http://localhost:11434",
            "http://127.0.0.1:11434/",
            "HTTP://LocalHost:11434/v1",
            "http://[::1]:11434",
        ] {
            assert_eq!(server_address(same), "localhost:11434", "{same}");
        }
        assert_eq!(server_address("https://box.lan"), "box.lan:443");
        assert_eq!(server_address("http://[fe80::1]"), "[fe80::1]:80");
        assert_ne!(
            server_address("http://localhost:11435"),
            server_address("http://localhost:11434")
        );
    }

    #[test]
    fn a_missing_tag_means_latest() {
        assert!(same_ollama_model("llama3.2:latest", "llama3.2"));
        assert!(!same_ollama_model("llama3.2:1b", "llama3.2"));
    }
}
