use std::sync::Arc;
use std::time::Duration;

use futures::StreamExt as _;
use shale_core::{
    AutoTitleMode, ConversationId, CoreEvent, DEFAULT_ANTHROPIC_FAST_MODEL_ID,
    DEFAULT_GOOGLE_FAST_MODEL_ID, DEFAULT_OPENAI_FAST_MODEL_ID, FALLBACK_CONVERSATION_TITLE,
    Message, ModelParams, NotificationLevel, ProviderId, ProviderKind, ReasoningEffort, Role,
    truncate_conversation_title,
};
use shale_providers::{ChatRequest, PromptReuse};

use super::*;

pub(super) fn derive_conversation_title(content: &str) -> Option<String> {
    let mut in_fence = false;
    let mut first_line = None;
    for raw in content.lines() {
        let trimmed = raw.trim();
        if trimmed.starts_with("```") {
            in_fence = !in_fence;
            continue;
        }
        if in_fence || trimmed.is_empty() {
            continue;
        }
        first_line = Some(trimmed);
        break;
    }
    let first_line = first_line?;
    let mut cleaned = first_line
        .trim_start_matches('#')
        .trim_start_matches('>')
        .trim_start()
        .trim_start_matches("- ")
        .trim_start_matches("* ")
        .trim_start_matches("+ ")
        .trim()
        .replace('`', "");
    cleaned = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    let trimmed = cleaned
        .trim_matches(['"', '\'', '*', '_'])
        .trim_end_matches(['.', '?', '!', ':', ';'])
        .trim();
    if trimmed.is_empty() {
        return None;
    }
    Some(truncate_conversation_title(trimmed))
}

/// Resolves a fast/cheap utility model ID when `AutoTitleMode::FastModel` is active.
pub(super) fn resolve_fast_utility_model(
    provider: ProviderKind,
    fallback_model_id: &str,
) -> String {
    match provider {
        ProviderKind::Anthropic => DEFAULT_ANTHROPIC_FAST_MODEL_ID.to_owned(),
        ProviderKind::OpenAi => DEFAULT_OPENAI_FAST_MODEL_ID.to_owned(),
        ProviderKind::Google => DEFAULT_GOOGLE_FAST_MODEL_ID.to_owned(),
        ProviderKind::OpenRouter
        | ProviderKind::Ollama
        | ProviderKind::LmStudio
        | ProviderKind::OpenAiCompatible => fallback_model_id.to_owned(),
    }
}

/// Output cap for a title request. The title itself needs only a few tokens.
const TITLE_MAX_TOKENS: u32 = 24;

/// Output cap for a title request to a fast utility model. These models reason by
/// default and their reasoning counts against the cap, so [`TITLE_MAX_TOKENS`] could
/// be used up before any title text. Unused headroom is not billed.
const FAST_MODEL_TITLE_MAX_TOKENS: u32 = 1_024;

/// Request parameters for a title request to the model picked for `mode`.
pub(super) fn title_request_params(mode: AutoTitleMode, provider: ProviderKind) -> ModelParams {
    let (max_tokens, reasoning_effort) = match (mode, provider) {
        (AutoTitleMode::FastModel, ProviderKind::Anthropic | ProviderKind::OpenAi) => {
            (FAST_MODEL_TITLE_MAX_TOKENS, Some(ReasoningEffort::Low))
        }
        // Gemini Flash-Lite defaults to `minimal` thinking, which is below `Low`.
        (AutoTitleMode::FastModel, ProviderKind::Google) => (FAST_MODEL_TITLE_MAX_TOKENS, None),
        // Every other case titles with the user's active model.
        _ => (TITLE_MAX_TOKENS, None),
    };
    ModelParams {
        temperature: Some(0.2),
        max_tokens: Some(max_tokens),
        reasoning_effort,
        ..ModelParams::default()
    }
}

/// Sanitizes an LLM-returned conversation title: takes the first non-empty line,
/// strips surrounding quotes/markdown formatting, and caps the length like every other
/// derived title.
pub(super) fn sanitize_llm_title(raw: &str) -> Option<String> {
    let line = raw.lines().map(str::trim).find(|l| !l.is_empty())?;
    let stripped = line
        .trim_start_matches('#')
        .trim()
        .trim_matches(|c| matches!(c, '"' | '\'' | '`' | '*' | '_' | ':'))
        .trim();
    if stripped.is_empty() {
        return None;
    }
    Some(truncate_conversation_title(stripped))
}

/// Runs a lightweight non-streaming text collection against a resolved provider client
/// (used for background auto-titling and branch compaction).
pub(super) async fn collect_provider_completion(
    state: &Arc<EngineState>,
    provider_id: Option<ProviderId>,
    provider: ProviderKind,
    model_id: &str,
    prompt: String,
    params: ModelParams,
    timeout: Duration,
) -> Option<String> {
    let (_cfg, client) = state
        .resolve_provider_client(provider_id, provider)
        .await
        .ok()?;
    let cancel = state.shutdown.child_token();
    let synthetic_conv = ConversationId::new();
    let user_msg = Message::user(synthetic_conv, None, prompt);
    let chat_req = ChatRequest::new(model_id.to_owned(), vec![user_msg], params)
        .with_prompt_reuse(PromptReuse::OneOff);

    let fut = async {
        let mut part_stream = client.stream_chat(chat_req, cancel.clone()).await.ok()?;
        let mut collected = String::new();
        while let Some(item) = part_stream.next().await {
            if cancel.is_cancelled() {
                return None;
            }
            if let Ok(shale_providers::StreamPart::Text(delta)) = item {
                collected.push_str(&delta);
            }
        }
        Some(collected)
    };

    tokio::time::timeout(timeout, fut).await.ok().flatten()
}

/// Spawns a fire-and-forget background task to refine a new conversation's title
/// after its first completed assistant turn. Never blocks streaming and never
/// overwrites titles manually set via [`AppCommand::RenameConversation`].
pub(super) fn maybe_spawn_background_auto_title(
    state: Arc<EngineState>,
    conversation_id: ConversationId,
    provider_id: Option<ProviderId>,
    provider: ProviderKind,
    model_id: String,
    first_user_content: String,
    first_assistant_content: String,
) {
    let mode = state.current_preferences().auto_title_mode;
    if mode == AutoTitleMode::Off || state.is_manually_renamed(conversation_id) {
        return;
    }

    // Prompts that are already trivially concise (<= 3 words and <= 32 chars) do not
    // need an extra background LLM round-trip on top of the cleaned heuristic title.
    let trimmed_prompt = first_user_content.trim();
    if trimmed_prompt.split_whitespace().count() <= 3 && trimmed_prompt.chars().count() <= 32 {
        return;
    }

    // Only refine conversations whose current title is still default or matches the
    // immediate heuristic title; never overwrite pre-named or forked conversations.
    if let Some(tree) = state.cached_tree_clone(conversation_id) {
        let current = tree.conversation().title.trim();
        let heuristic = derive_conversation_title(&first_user_content);
        let core_auto_title = shale_core::generate_auto_title(&first_user_content);
        let is_auto_eligible = current.is_empty()
            || current.eq_ignore_ascii_case("new chat")
            || current.eq_ignore_ascii_case(FALLBACK_CONVERSATION_TITLE)
            || heuristic.as_deref() == Some(current)
            || current == core_auto_title;
        if !is_auto_eligible {
            return;
        }
    }

    let target_model = match mode {
        AutoTitleMode::Off => return,
        AutoTitleMode::ActiveModel => model_id,
        AutoTitleMode::FastModel => resolve_fast_utility_model(provider, &model_id),
    };

    tokio::spawn(async move {
        // Brief non-blocking settle delay so the UI finishes rendering StreamFinished
        // and any immediate rename/delete/shutdown cancels before issuing an HTTP call.
        tokio::select! {
            _ = state.shutdown.cancelled() => return,
            _ = tokio::time::sleep(Duration::from_millis(120)) => {}
        }
        if state.shutdown.is_cancelled()
            || state.is_conversation_deleted(conversation_id)
            || state.is_manually_renamed(conversation_id)
        {
            return;
        }

        let user_snippet: String = first_user_content.chars().take(600).collect();
        let assistant_snippet: String = first_assistant_content.chars().take(400).collect();
        let prompt = format!(
            "Generate a concise 3 to 6 word title for this conversation. \
             Return ONLY the plain title with no quotes, markdown, or trailing punctuation.\n\n\
             User: {user_snippet}\n\nAssistant: {assistant_snippet}"
        );
        let params = title_request_params(mode, provider);

        let Some(raw) = collect_provider_completion(
            &state,
            provider_id,
            provider,
            &target_model,
            prompt,
            params,
            Duration::from_secs(12),
        )
        .await
        else {
            return;
        };

        let Some(refined_title) = sanitize_llm_title(&raw) else {
            return;
        };

        if state.shutdown.is_cancelled()
            || state.is_conversation_deleted(conversation_id)
            || state.is_manually_renamed(conversation_id)
        {
            return;
        }

        let store = Arc::clone(&state.store);
        let title_for_db = refined_title.clone();
        match tokio::task::spawn_blocking(move || {
            store.rename_conversation(conversation_id, &title_for_db)?;
            store.get_conversation(conversation_id)
        })
        .await
        {
            Ok(Ok(conversation)) => {
                if !state.is_manually_renamed(conversation_id)
                    && !state.is_conversation_deleted(conversation_id)
                {
                    state.update_cached_conversation(&conversation);
                    state.emit(CoreEvent::ConversationUpdated { conversation });
                    state
                        .emit_conversation_summary_updated(conversation_id)
                        .await;
                }
            }
            Ok(Err(err)) => {
                tracing::debug!(error = %err, "background auto-title persistence skipped");
            }
            Err(err) => {
                tracing::debug!(error = %err, "background auto-title blocking task failed");
            }
        }
    });
}

pub(super) async fn handle_regenerate_title(
    state: &Arc<EngineState>,
    conversation_id: ConversationId,
    provider_id: Option<ProviderId>,
    provider: ProviderKind,
    model_id: String,
) {
    state.flush_dirty_active_streams().await;
    let cached = state.cached_tree_clone(conversation_id);
    let store = Arc::clone(&state.store);

    let extracted = match tokio::task::spawn_blocking(move || {
        let tree = match cached {
            Some(tree) => tree,
            None => store.load_tree(conversation_id)?,
        };
        let path: Vec<&Message> = tree
            .conversation()
            .active_leaf
            .map(|leaf| tree.active_path(leaf))
            .unwrap_or_default();
        let first_user = path
            .iter()
            .find(|m| m.role == Role::User)
            .map(|m| m.content.clone())
            .or_else(|| {
                tree.all_messages()
                    .find(|m| m.role == Role::User)
                    .map(|m| m.content.clone())
            });
        let first_assistant = path
            .iter()
            .find(|m| m.role == Role::Assistant && !m.content.trim().is_empty())
            .map(|m| m.content.clone());
        Ok::<_, shale_store::StoreError>((first_user, first_assistant))
    })
    .await
    {
        Ok(Ok(pair)) => pair,
        Ok(Err(err)) => {
            state.notify(
                NotificationLevel::Error,
                "Regenerate Title Failed",
                format!("{err}"),
            );
            return;
        }
        Err(err) => {
            tracing::error!(error = %err, "regenerate title load panicked");
            return;
        }
    };

    let Some(first_user) = extracted.0 else {
        state.notify(
            NotificationLevel::Info,
            "Nothing to Title",
            "Send a message first before regenerating the conversation title.",
        );
        return;
    };

    let mode = state.current_preferences().auto_title_mode;
    let target_model = match mode {
        AutoTitleMode::FastModel => resolve_fast_utility_model(provider, &model_id),
        AutoTitleMode::Off | AutoTitleMode::ActiveModel => model_id,
    };

    let user_snippet: String = first_user.chars().take(600).collect();
    let assistant_snippet: String = extracted
        .1
        .as_deref()
        .unwrap_or("")
        .chars()
        .take(400)
        .collect();
    let prompt = format!(
        "Generate a concise 3 to 6 word title for this conversation. \
         Return ONLY the plain title with no quotes, markdown, or trailing punctuation.\n\n\
         User: {user_snippet}\n\nAssistant: {assistant_snippet}"
    );
    let params = title_request_params(mode, provider);

    let new_title = collect_provider_completion(
        state,
        provider_id,
        provider,
        &target_model,
        prompt,
        params,
        Duration::from_secs(12),
    )
    .await
    .and_then(|raw| sanitize_llm_title(&raw))
    .or_else(|| derive_conversation_title(&first_user))
    .unwrap_or_else(|| FALLBACK_CONVERSATION_TITLE.to_owned());

    let store = Arc::clone(&state.store);
    let title_for_db = new_title.clone();
    match tokio::task::spawn_blocking(move || {
        store.rename_conversation(conversation_id, &title_for_db)?;
        store.get_conversation(conversation_id)
    })
    .await
    {
        Ok(Ok(conversation)) => {
            state.update_cached_conversation(&conversation);
            state.emit(CoreEvent::ConversationUpdated { conversation });
            state
                .emit_conversation_summary_updated(conversation_id)
                .await;
            state.notify(
                NotificationLevel::Success,
                "Title Updated",
                format!("Renamed conversation to \"{new_title}\"."),
            );
        }
        Ok(Err(err)) => {
            state.notify(
                NotificationLevel::Error,
                "Regenerate Title Failed",
                format!("{err}"),
            );
        }
        Err(err) => tracing::error!(error = %err, "regenerate title persist panicked"),
    }
}

#[cfg(test)]
mod title_tests {
    use super::*;

    #[test]
    fn derived_and_llm_titles_keep_whole_graphemes_and_share_one_shape() {
        for cluster in ["👨\u{200d}👩\u{200d}👧\u{200d}👦", "🇯🇵", "e\u{301}"] {
            let long = cluster.repeat(80);
            let expected = Some(format!("{}…", cluster.repeat(51)));
            assert_eq!(derive_conversation_title(&long), expected);
            assert_eq!(sanitize_llm_title(&long), expected);
        }
        assert_eq!(
            sanitize_llm_title("\"Short title\"").as_deref(),
            Some("Short title")
        );
    }
}
