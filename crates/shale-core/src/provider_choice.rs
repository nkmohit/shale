//! The one rule that decides which provider card a request goes to.
//!
//! A card can point at this machine, at a server on the local network or at a hosted service.
//! Two cards can share a [`ProviderKind`], so the kind alone does not say where a prompt ends
//! up. Every request therefore names its card by [`ProviderId`]. Without a usable ID the rule
//! accepts a card only if no other card can be meant. It never prefers the first or last one,
//! because that could send a chat that ran on a local model to a hosted service.

use std::net::IpAddr;

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::ids::ProviderId;
use crate::provider::{ProviderConfig, ProviderKind};

/// Where an endpoint sends a prompt.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EndpointClass {
    /// This machine or a private network.
    Local,
    /// Anything else, including URLs that are not plainly local.
    Hosted,
}

/// Why no provider card was chosen. The text is shown to the user.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum ProviderChoiceError {
    /// Several cards of this kind could be meant, or the model belongs to none of them.
    #[error(
        "Shale cannot tell which {} provider this model belongs to, so nothing was sent. Choose the model again in the model picker. If it is not listed under a provider, add or refresh that provider in Settings → Providers.",
        .0.display_name()
    )]
    Unclear(ProviderKind),
    /// The selection was never linked to a card ([`ProviderId::UNRESOLVED`]).
    #[error(
        "No {} provider is chosen for this model, so nothing was sent. If a scan found its server, open Settings → Providers, click Discover local models and then Install next to the server. Then choose the model again.",
        .0.display_name()
    )]
    NotSetUp(ProviderKind),
    /// The request names a card that was deleted or that has another kind.
    #[error(
        "The {} provider chosen for this model was removed or changed, so nothing was sent. Choose a model again in the model picker, or add the provider again in Settings → Providers.",
        .0.display_name()
    )]
    Unavailable(ProviderKind),
    /// The "Local Private" preset is active, but the card points to a hosted service.
    #[error(
        "The Local Private preset only uses this computer and your local network, but the {} provider points to another address, so nothing was sent. Change its address in Settings → Providers, or choose another preset.",
        .0.display_name()
    )]
    NotLocal(ProviderKind),
    /// The chat ran on this computer or the local network, and the user has not chosen a hosted
    /// model for it.
    #[error(
        "This chat ran on this computer or your local network, but the {} provider is hosted, so nothing was sent. To send the whole chat there, choose the model again in the model picker.",
        .0.display_name()
    )]
    WouldLeaveDevice(ProviderKind),
    /// The stored cards have not arrived yet, so nobody can tell where the request would go.
    #[error("Your providers are still loading, so nothing was sent. Try again in a moment.")]
    StillLoading,
    /// No card of this kind exists.
    #[error(
        "No {} provider is set up, so nothing was sent. Add one in Settings → Providers.",
        .0.display_name()
    )]
    NoCard(ProviderKind),
}

/// Resolves the card for a request.
///
/// - An ID that names a card of the right kind always wins.
/// - Without an ID, the only card of that kind is used (settings and messages saved before
///   cards had IDs), if it [accepts requests that do not name it]. Older versions also saved
///   models of scanned local servers without an ID, so a hosted card must not take them.
/// - An ID that names no card is refused: the card was removed, or the ID is
///   [`ProviderId::UNRESOLVED`]. Another card must not take over without a word.
/// - An ID of a card of another kind was left behind by another model. The only card of a
///   built-in kind may then stand in, unless that could move a local chat to a hosted service.
///
/// [accepts requests that do not name it]: ProviderConfig::accepts_unnamed_requests
///
/// # Errors
/// Returns [`ProviderChoiceError`] when it is unclear which card is meant. Nothing may be sent
/// in that case.
pub fn resolve_provider_card(
    cards: &[ProviderConfig],
    provider_id: Option<ProviderId>,
    kind: ProviderKind,
) -> Result<&ProviderConfig, ProviderChoiceError> {
    if provider_id == Some(ProviderId::UNRESOLVED) {
        return Err(ProviderChoiceError::NotSetUp(kind));
    }
    let named = provider_id.and_then(|id| cards.iter().find(|c| c.id == id));
    if let Some(card) = named
        && card.kind == kind
    {
        return Ok(card);
    }
    if !cards.iter().any(|c| c.kind == kind) {
        return Err(ProviderChoiceError::NoCard(kind));
    }
    // Custom endpoints share nothing but the protocol, so the kind says nothing about them.
    if provider_id.is_some() && (named.is_none() || kind == ProviderKind::OpenAiCompatible) {
        return Err(ProviderChoiceError::Unavailable(kind));
    }
    let card = only_card_of_kind(cards, kind).ok_or(ProviderChoiceError::Unclear(kind))?;
    if card.accepts_unnamed_requests() {
        Ok(card)
    } else if provider_id.is_some() {
        Err(ProviderChoiceError::Unavailable(kind))
    } else {
        Err(ProviderChoiceError::Unclear(kind))
    }
}

/// Returns the card of `kind` if there is exactly one that can receive requests.
///
/// Cards without a URL, such as the untouched OpenAI-compatible one, do not count unless there
/// is nothing else. [`ProviderConfig::enabled`] is ignored on purpose: Settings has no switch
/// for it, and the built-in OpenAI-compatible card stays `false` even after the user has given
/// it the URL of a local server.
#[must_use]
pub fn only_card_of_kind(cards: &[ProviderConfig], kind: ProviderKind) -> Option<&ProviderConfig> {
    let of_kind = || cards.iter().filter(move |c| c.kind == kind);
    if of_kind().any(ProviderConfig::has_endpoint) {
        only(of_kind().filter(|c| c.has_endpoint()))
    } else {
        only(of_kind())
    }
}

fn only<T>(mut items: impl Iterator<Item = T>) -> Option<T> {
    let first = items.next()?;
    items.next().is_none().then_some(first)
}

impl ProviderKind {
    /// Whether models of this kind can run on this computer: Ollama, LM Studio and
    /// OpenAI-compatible servers.
    #[must_use]
    pub fn can_run_locally(self) -> bool {
        self.is_local() || self == Self::OpenAiCompatible
    }
}

impl ProviderConfig {
    /// The URL requests go to: the configured one, or the default of the kind if it is blank.
    #[must_use]
    pub fn effective_base_url(&self) -> &str {
        match self.base_url.trim() {
            "" => self.kind.default_base_url(),
            url => url,
        }
    }

    /// Whether the card has any URL to send requests to.
    #[must_use]
    pub fn has_endpoint(&self) -> bool {
        !self.effective_base_url().is_empty()
    }

    /// Whether prompts sent to this card stay on this machine or the local network.
    #[must_use]
    pub fn endpoint_class(&self) -> EndpointClass {
        endpoint_class(self.effective_base_url())
    }

    /// Whether the card may receive a request that does not name it by ID.
    ///
    /// Ollama, LM Studio and OpenAI-compatible models can run on this computer. Without an ID
    /// nobody knows whether such a model did, so a hosted card must be named.
    #[must_use]
    pub fn accepts_unnamed_requests(&self) -> bool {
        !self.kind.can_run_locally() || self.endpoint_class() == EndpointClass::Local
    }
}

/// Classifies an endpoint URL.
///
/// Host names follow the rules in `shale-providers`: `localhost`, `.local`, `.lan` and names
/// without a dot are local. Whatever is not plainly local counts as hosted. That includes
/// malformed URLs such as `https:/api.example.com`: URL parsers accept them and reach the public
/// host, while a naive reading would take `https` for a host name without a dot.
#[must_use]
pub fn endpoint_class(url: &str) -> EndpointClass {
    if url_names_local_host(url) {
        EndpointClass::Local
    } else {
        EndpointClass::Hosted
    }
}

fn url_names_local_host(url: &str) -> bool {
    let url = url.trim().to_ascii_lowercase();
    let Some((_, rest)) = url.split_once("://") else {
        return false;
    };
    let authority = rest.split(['/', '\\', '?', '#']).next().unwrap_or_default();
    let host_port = authority.rsplit('@').next().unwrap_or_default();
    let host = match host_port.strip_prefix('[') {
        Some(v6) => v6.split(']').next().unwrap_or_default(),
        None => host_port.split(':').next().unwrap_or_default(),
    };
    match host.parse::<IpAddr>() {
        Ok(IpAddr::V4(ip)) => ip.is_loopback() || ip.is_private(),
        Ok(IpAddr::V6(ip)) => {
            ip.is_loopback()
                || ip.is_unique_local()
                || ip
                    .to_ipv4_mapped()
                    .is_some_and(|v4| v4.is_loopback() || v4.is_private())
        }
        Err(_) => is_local_host_name(host.strip_suffix('.').unwrap_or(host)),
    }
}

fn is_local_host_name(host: &str) -> bool {
    // URL parsers decode escapes such as `%2e` and drop tabs, so accept plain characters only.
    if !host
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
    {
        return false;
    }
    if host.contains('.') {
        return [".localhost", ".local", ".lan"]
            .iter()
            .any(|suffix| host.ends_with(suffix));
    }
    // `134744072` and `0x8080808` are other spellings of the public address 8.8.8.8.
    !host.is_empty() && !host.chars().all(|c| c.is_ascii_digit()) && !host.starts_with("0x")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn card(kind: ProviderKind, base_url: &str) -> ProviderConfig {
        ProviderConfig {
            base_url: base_url.to_owned(),
            ..ProviderConfig::for_kind(kind)
        }
    }

    const COMPATIBLE: ProviderKind = ProviderKind::OpenAiCompatible;
    const LOCAL_URL: &str = "http://127.0.0.1:8000/v1";
    const HOSTED_URL: &str = "https://api.example.com/v1";

    #[test]
    fn a_chat_that_may_have_run_locally_asks_before_it_moves_to_a_hosted_card() {
        let local = card(COMPATIBLE, LOCAL_URL);
        let hosted = card(COMPATIBLE, HOSTED_URL);
        let binding = |provider_id, endpoint, chosen_by_user| crate::tree::ModelBinding {
            provider_id,
            provider: COMPATIBLE,
            model_id: "m".into(),
            endpoint,
            scanned_url: None,
            chosen_by_user,
        };
        let ran_local = Some(EndpointClass::Local);
        let ran_hosted = Some(EndpointClass::Hosted);
        for (bound, may_move) in [
            (binding(Some(local.id), ran_local, false), false),
            (binding(Some(local.id), ran_local, true), false),
            (binding(None, None, false), false),
            (binding(Some(ProviderId::UNRESOLVED), None, true), false),
            // The address of the card was edited since.
            (binding(Some(hosted.id), ran_local, false), false),
            (binding(Some(hosted.id), ran_local, true), true),
            (binding(Some(hosted.id), ran_hosted, false), true),
        ] {
            assert_eq!(bound.may_continue_on(&hosted), may_move, "{bound:?}");
            assert!(bound.may_continue_on(&local), "{bound:?}");
        }
    }

    #[test]
    fn two_cards_of_a_kind_are_told_apart_only_by_id_in_either_order() {
        let local = card(COMPATIBLE, LOCAL_URL);
        // `enabled` must not tip the balance: the hosted card is the only enabled one.
        let hosted = ProviderConfig {
            enabled: true,
            ..card(COMPATIBLE, HOSTED_URL)
        };
        for cards in [
            vec![local.clone(), hosted.clone()],
            vec![hosted.clone(), local.clone()],
        ] {
            for wanted in [&local, &hosted] {
                assert_eq!(
                    resolve_provider_card(&cards, Some(wanted.id), COMPATIBLE),
                    Ok(wanted)
                );
            }
            for (id, reason) in [
                (None, ProviderChoiceError::Unclear(COMPATIBLE)),
                (
                    Some(ProviderId::new()),
                    ProviderChoiceError::Unavailable(COMPATIBLE),
                ),
            ] {
                assert_eq!(resolve_provider_card(&cards, id, COMPATIBLE), Err(reason));
            }
        }
    }

    #[test]
    fn missing_id_still_finds_the_only_card() {
        // The untouched OpenAI-compatible card has no URL and cannot be meant.
        let mut cards = ProviderConfig::default_configs();
        let local = card(COMPATIBLE, LOCAL_URL);
        cards.push(local.clone());
        assert_eq!(resolve_provider_card(&cards, None, COMPATIBLE), Ok(&local));
        for &kind in ProviderKind::ALL.iter().filter(|k| **k != COMPATIBLE) {
            let found = resolve_provider_card(&cards, None, kind).expect("only card");
            assert_eq!(found.kind, kind);
        }
        assert_eq!(
            resolve_provider_card(&[], None, COMPATIBLE),
            Err(ProviderChoiceError::NoCard(COMPATIBLE))
        );
    }

    #[test]
    fn missing_id_never_leads_to_a_hosted_card_if_the_model_can_be_local() {
        for kind in [COMPATIBLE, ProviderKind::Ollama, ProviderKind::LmStudio] {
            let hosted = card(kind, HOSTED_URL);
            let cards = [hosted.clone()];
            assert_eq!(
                resolve_provider_card(&cards, None, kind),
                Err(ProviderChoiceError::Unclear(kind))
            );
            assert_eq!(
                resolve_provider_card(&cards, Some(hosted.id), kind),
                Ok(&hosted)
            );
        }
    }

    #[test]
    fn removed_or_undecided_card_is_never_replaced() {
        for kind in ProviderKind::ALL.iter().copied() {
            // The only card that is left, local or hosted.
            for url in ["http://127.0.0.1:4000/v1", HOSTED_URL] {
                let cards = [card(kind, url)];
                assert_eq!(
                    resolve_provider_card(&cards, Some(ProviderId::new()), kind),
                    Err(ProviderChoiceError::Unavailable(kind))
                );
                assert_eq!(
                    resolve_provider_card(&cards, Some(ProviderId::UNRESOLVED), kind),
                    Err(ProviderChoiceError::NotSetUp(kind))
                );
            }
            assert_eq!(
                resolve_provider_card(&[], Some(ProviderId::UNRESOLVED), kind),
                Err(ProviderChoiceError::NotSetUp(kind))
            );
        }
    }

    #[test]
    fn id_of_another_kind_never_leads_to_a_hosted_card_of_a_local_kind() {
        let hosted = card(COMPATIBLE, HOSTED_URL);
        let anthropic = card(ProviderKind::Anthropic, "");
        let cards = [hosted.clone(), anthropic.clone()];
        assert_eq!(
            resolve_provider_card(&cards, Some(anthropic.id), COMPATIBLE),
            Err(ProviderChoiceError::Unavailable(COMPATIBLE))
        );
        // Anthropic is always hosted, so its only card is a safe reading.
        assert_eq!(
            resolve_provider_card(&cards, Some(hosted.id), ProviderKind::Anthropic),
            Ok(&anthropic)
        );

        let ollama = card(ProviderKind::Ollama, "");
        assert_eq!(
            resolve_provider_card(
                &[hosted.clone(), ollama.clone()],
                Some(hosted.id),
                ProviderKind::Ollama
            ),
            Ok(&ollama)
        );
        let remote_ollama = card(ProviderKind::Ollama, "https://ollama.example.com");
        assert_eq!(
            resolve_provider_card(
                &[remote_ollama, hosted.clone()],
                Some(hosted.id),
                ProviderKind::Ollama
            ),
            Err(ProviderChoiceError::Unavailable(ProviderKind::Ollama))
        );
    }

    #[test]
    fn only_plainly_local_urls_count_as_local() {
        for url in [
            "http://localhost:11434",
            "http://LOCALHOST:1234/v1/",
            "http://127.0.0.1:8000/v1",
            "http://[::1]:8000/v1",
            "https://192.168.1.20/v1",
            "https://[fd00::1]/v1",
            "https://gpu-box/v1",
            "https://gpu.lan/v1",
            "https://studio.local./v1",
        ] {
            assert_eq!(endpoint_class(url), EndpointClass::Local, "{url}");
        }
        for url in [
            "",
            "https:/api.example.com/v1",
            "https:api.example.com/v1",
            "https:///api.example.com/v1",
            "https:\\\\api.example.com",
            "localhost:8000",
            "https://api.example.com/v1",
            "https://localhost@api.example.com/v1",
            "https://api.example.com#.local",
            "https://localhost.example.com",
            "https://8.8.8.8/v1",
            "https://[2606:4700::1111]/v1",
            "https://134744072/v1",
            "https://0x8080808/v1",
            "https://api%2eexample%2ecom/v1",
        ] {
            assert_eq!(endpoint_class(url), EndpointClass::Hosted, "{url}");
        }
    }
}
