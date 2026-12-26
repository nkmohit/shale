//! Plain-language summaries, technical-detail disclosure copy, and recovery
//! actions for classified provider/stream errors across Chat, Arena, and Quick Ask.

use gpui_kit::SharedString;
use shale_core::{ProviderKind, StreamErrorKind, UiLocale};

use crate::i18n::{FluentValue, Translate as _};

/// Contextual recovery action offered on a failed response banner.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ErrorAction {
    /// Open Settings → Providers focused on the failing provider card.
    OpenProviderSettings { missing_key: bool },
    /// Trigger local runtime discovery (`AppCommand::DiscoverLocalRuntimes`).
    RescanLocalServers,
    /// Re-send the failed request / regenerate the failed turn.
    Retry,
    /// Run branch compaction (`CompactActiveBranch`).
    CompactBranch,
    /// Open the model picker to switch to another model.
    SwitchModel,
}

impl ErrorAction {
    /// Localized button label for this recovery action.
    #[must_use]
    pub(crate) fn label(self, language: UiLocale) -> SharedString {
        match self {
            Self::OpenProviderSettings { missing_key: true } => {
                language.t("err-action-add-api-key")
            }
            Self::OpenProviderSettings { missing_key: false } => {
                language.t("err-action-open-settings")
            }
            Self::RescanLocalServers => language.t("err-action-rescan-local"),
            Self::Retry => language.t("err-action-retry"),
            Self::CompactBranch => language.t("err-action-compact-branch"),
            Self::SwitchModel => language.t("err-action-switch-model"),
        }
    }
}

/// Resolved presentation model for a failed reply banner.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ErrorPresentation {
    /// Text shown in the primary banner body.
    ///
    /// For classified errors (`error_kind` present), this is a concise,
    /// localized plain-language summary. For legacy untagged rows
    /// (`error_kind == None`), this preserves the stored error text verbatim.
    pub(crate) headline: SharedString,
    /// Scrubbed technical detail text shown inside the expandable disclosure,
    /// or `None` when the headline already displays the full raw text.
    pub(crate) details: Option<SharedString>,
    /// Ordered contextual recovery actions for this failure class.
    pub(crate) actions: Vec<ErrorAction>,
    /// Resolved provider kind used when deep-linking to Settings.
    pub(crate) target_provider: ProviderKind,
}

/// Context for building an [`ErrorPresentation`].
pub(crate) struct ErrorContext<'a> {
    pub(crate) raw_error: &'a str,
    pub(crate) stored_kind: Option<&'a StreamErrorKind>,
    pub(crate) provider: ProviderKind,
    pub(crate) model_label: Option<&'a str>,
    pub(crate) allow_compact: bool,
    pub(crate) allow_settings: bool,
    pub(crate) language: UiLocale,
}

/// Builds the localized banner summary, optional expandable details, and
/// contextual recovery actions for a failed reply.
#[must_use]
pub(crate) fn error_presentation(ctx: ErrorContext<'_>) -> ErrorPresentation {
    let language = ctx.language;
    let trimmed_raw = ctx.raw_error.trim();
    let effective_kind = ctx.stored_kind.cloned().unwrap_or_else(|| {
        StreamErrorKind::classify_legacy_message(trimmed_raw, Some(ctx.provider))
    });
    let target_provider = match &effective_kind {
        StreamErrorKind::Auth {
            provider: Some(p), ..
        } => *p,
        _ => ctx.provider,
    };
    let provider_name = target_provider.display_name();
    let fallback_model = language.t("err-model-fallback");
    let model_name = ctx
        .model_label
        .map(str::trim)
        .filter(|m| !m.is_empty())
        .unwrap_or(fallback_model.as_ref());

    let (headline, details) = if ctx.stored_kind.is_some() {
        let summary = headline_for_kind(
            &effective_kind,
            target_provider,
            provider_name,
            model_name,
            language,
        );
        let details = (!trimmed_raw.is_empty()).then(|| SharedString::from(trimmed_raw.to_owned()));
        (summary, details)
    } else {
        let fallback = if trimmed_raw.is_empty() {
            headline_for_kind(
                &effective_kind,
                target_provider,
                provider_name,
                model_name,
                language,
            )
        } else {
            SharedString::from(trimmed_raw.to_owned())
        };
        (fallback, None)
    };

    let actions = actions_for_kind(&effective_kind, ctx.allow_compact, ctx.allow_settings);
    ErrorPresentation {
        headline,
        details,
        actions,
        target_provider,
    }
}

fn headline_for_kind(
    kind: &StreamErrorKind,
    provider: ProviderKind,
    provider_name: &str,
    model_name: &str,
    language: UiLocale,
) -> SharedString {
    let provider_arg = ("provider", FluentValue::from(provider_name));
    match kind {
        StreamErrorKind::Auth { missing_key, .. } => {
            if *missing_key {
                language.t_with("err-auth-missing", &[provider_arg])
            } else {
                language.t_with("err-auth-invalid", &[provider_arg])
            }
        }
        StreamErrorKind::RateLimited {
            retry_after_secs: Some(secs),
        } => language.t_with(
            "err-rate-limited-wait",
            &[provider_arg, ("seconds", FluentValue::from(*secs))],
        ),
        StreamErrorKind::RateLimited {
            retry_after_secs: None,
        } => language.t_with("err-rate-limited", &[provider_arg]),
        StreamErrorKind::ContextTooLong => {
            language.t_with("err-context-too-long", &[("model", model_name.into())])
        }
        StreamErrorKind::ModelNotFound => language.t_with(
            "err-model-not-found",
            &[provider_arg, ("model", model_name.into())],
        ),
        StreamErrorKind::Unreachable {
            base_url: Some(url),
            is_local: true,
        } => {
            let key = if provider == ProviderKind::Ollama {
                "err-unreachable-local-ollama"
            } else {
                "err-unreachable-local"
            };
            language.t_with(key, &[provider_arg, ("url", url.as_str().into())])
        }
        StreamErrorKind::Unreachable {
            base_url: Some(url),
            is_local: false,
        } => language.t_with(
            "err-unreachable-remote",
            &[provider_arg, ("url", url.as_str().into())],
        ),
        StreamErrorKind::Unreachable { base_url: None, .. } => {
            language.t_with("err-unreachable-generic", &[provider_arg])
        }
        StreamErrorKind::ContentFilter => language.t_with("err-content-filter", &[provider_arg]),
        StreamErrorKind::Overloaded {
            retry_after_secs: Some(secs),
        } => language.t_with(
            "err-overloaded-wait",
            &[provider_arg, ("seconds", FluentValue::from(*secs))],
        ),
        StreamErrorKind::Overloaded {
            retry_after_secs: None,
        } => language.t_with("err-overloaded", &[provider_arg]),
        StreamErrorKind::ProviderRejected => {
            language.t_with("err-provider-rejected", &[provider_arg])
        }
        StreamErrorKind::Interrupted => language.t_with("err-interrupted", &[provider_arg]),
        StreamErrorKind::Other => language.t_with("err-other", &[provider_arg]),
    }
}

fn actions_for_kind(
    kind: &StreamErrorKind,
    allow_compact: bool,
    allow_settings: bool,
) -> Vec<ErrorAction> {
    let mut actions = Vec::new();
    match kind {
        StreamErrorKind::Auth { missing_key, .. } => {
            if allow_settings {
                actions.push(ErrorAction::OpenProviderSettings {
                    missing_key: *missing_key,
                });
            }
            actions.push(ErrorAction::SwitchModel);
        }
        StreamErrorKind::RateLimited { .. } | StreamErrorKind::Overloaded { .. } => {
            actions.push(ErrorAction::Retry);
            actions.push(ErrorAction::SwitchModel);
        }
        StreamErrorKind::ContextTooLong => {
            if allow_compact {
                actions.push(ErrorAction::CompactBranch);
            }
            actions.push(ErrorAction::SwitchModel);
        }
        StreamErrorKind::ModelNotFound => {
            actions.push(ErrorAction::SwitchModel);
            if allow_settings {
                actions.push(ErrorAction::OpenProviderSettings { missing_key: false });
            }
        }
        StreamErrorKind::Unreachable { is_local: true, .. } => {
            actions.push(ErrorAction::RescanLocalServers);
            actions.push(ErrorAction::Retry);
            if allow_settings {
                actions.push(ErrorAction::OpenProviderSettings { missing_key: false });
            }
        }
        StreamErrorKind::Unreachable {
            is_local: false, ..
        }
        | StreamErrorKind::ProviderRejected
        | StreamErrorKind::Other => {
            actions.push(ErrorAction::Retry);
            if allow_settings {
                actions.push(ErrorAction::OpenProviderSettings { missing_key: false });
            }
        }
        StreamErrorKind::ContentFilter => {
            actions.push(ErrorAction::SwitchModel);
        }
        StreamErrorKind::Interrupted => {
            actions.push(ErrorAction::Retry);
        }
    }
    actions
}
