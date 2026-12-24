use std::sync::Arc;
use std::time::Duration;

use futures::StreamExt as _;
use shale_core::{
    AutoTitleMode, ConversationId, CoreEvent, FALLBACK_CONVERSATION_TITLE, Message, ModelParams,
    NotificationLevel, ProviderId, ProviderKind, Role, truncate_conversation_title,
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
        ProviderKind::Anthropic => "claude-haiku-4-5-20251001".to_owned(),
        ProviderKind::OpenAi => "gpt-4.1-mini".to_owned(),
        ProviderKind::Google => "gemini-2.5-flash".to_owned(),
        ProviderKind::OpenRouter
        | ProviderKind::Ollama
        | ProviderKind::LmStudio
        | ProviderKind::OpenAiCompatible => fallback_model_id.to_owned(),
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

/// Whether `title` is still the default or the immediate heuristic title, so that a refined
/// one may replace it. Pre-named and forked conversations keep their title.
fn is_automatic_title(title: &str, first_user_content: &str) -> bool {
    let title = title.trim();
    title.is_empty()
        || title.eq_ignore_ascii_case("new chat")
        || title.eq_ignore_ascii_case(FALLBACK_CONVERSATION_TITLE)
        || derive_conversation_title(first_user_content).as_deref() == Some(title)
        || title == shale_core::generate_auto_title(first_user_content)
}

/// Stores a title refined by a model if the title is still `replaced_title`. A name the user
/// gave while the model was answering always wins.
pub(super) async fn store_refined_title(
    state: &Arc<EngineState>,
    conversation_id: ConversationId,
    replaced_title: String,
    refined_title: String,
) {
    if state.is_conversation_deleted(conversation_id) || state.is_manually_renamed(conversation_id)
    {
        return;
    }
    let store = Arc::clone(&state.store);
    match tokio::task::spawn_blocking(move || {
        if !store.replace_conversation_title(conversation_id, &replaced_title, &refined_title)? {
            return Ok(None);
        }
        store.get_conversation(conversation_id).map(Some)
    })
    .await
    {
        Ok(Ok(Some(conversation))) => {
            if !state.is_conversation_deleted(conversation_id) {
                state.update_cached_conversation(&conversation);
                state.emit(CoreEvent::ConversationUpdated { conversation });
                state
                    .emit_conversation_summary_updated(conversation_id)
                    .await;
            }
        }
        Ok(Ok(None)) => {
            tracing::debug!("background auto-title dropped: the title changed meanwhile");
        }
        Ok(Err(err)) => {
            tracing::debug!(error = %err, "background auto-title persistence skipped");
        }
        Err(err) => {
            tracing::debug!(error = %err, "background auto-title blocking task failed");
        }
    }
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

    let cached_title = state
        .cached_tree_clone(conversation_id)
        .map(|tree| tree.conversation().title.clone());
    if cached_title
        .as_deref()
        .is_some_and(|title| !is_automatic_title(title, &first_user_content))
    {
        return;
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

        // The title that the refined one may replace, as it was before the model was asked.
        let replaced_title = match cached_title {
            Some(title) => title,
            None => {
                let store = Arc::clone(&state.store);
                match tokio::task::spawn_blocking(move || store.get_conversation(conversation_id))
                    .await
                {
                    Ok(Ok(conv)) if is_automatic_title(&conv.title, &first_user_content) => {
                        conv.title
                    }
                    _ => return,
                }
            }
        };

        let user_snippet: String = first_user_content.chars().take(600).collect();
        let assistant_snippet: String = first_assistant_content.chars().take(400).collect();
        let prompt = format!(
            "Generate a concise 3 to 6 word title for this conversation. \
             Return ONLY the plain title with no quotes, markdown, or trailing punctuation.\n\n\
             User: {user_snippet}\n\nAssistant: {assistant_snippet}"
        );
        let params = ModelParams {
            temperature: Some(0.2),
            max_tokens: Some(24),
            ..ModelParams::default()
        };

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

        // Renames run on the same lane, so one is either finished here or comes later and wins.
        // The conditional write also covers changes made outside the lane.
        let lane_state = Arc::clone(&state);
        state.enqueue_conversation_task(conversation_id, async move {
            store_refined_title(&lane_state, conversation_id, replaced_title, refined_title).await;
        });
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
    let params = ModelParams {
        temperature: Some(0.2),
        max_tokens: Some(24),
        ..ModelParams::default()
    };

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
