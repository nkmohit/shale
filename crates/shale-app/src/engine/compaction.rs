use std::sync::Arc;
use std::time::Duration;

use shale_core::{
    ConversationId, CoreEvent, Message, MessageId, ModelParams, NotificationLevel,
    OUTSIDE_TEXT_SUMMARY_NOTE, ProviderId, ProviderKind, Role, build_compaction_prompt,
    clean_imported_messages, clean_outside_text, estimate_context_usage,
    origins_that_suspend_grants,
};

use super::titles::collect_provider_completion;
use super::*;

/// Deterministic offline fallback summary when a provider is unreachable during branch compaction.
pub(super) fn build_offline_compaction_summary(path: &[Message]) -> String {
    let mut decisions = Vec::new();
    let mut tasks = Vec::new();
    let mut references = Vec::new();

    for msg in path {
        let trimmed = msg.content.trim();
        if trimmed.is_empty() {
            continue;
        }
        let snippet: String = trimmed
            .lines()
            .map(str::trim)
            .find(|l| !l.is_empty())
            .unwrap_or("")
            .chars()
            .take(120)
            .collect();
        if snippet.is_empty() {
            continue;
        }
        match msg.role {
            Role::User => {
                if tasks.len() < 4 {
                    tasks.push(format!("- {snippet}"));
                }
            }
            Role::Assistant => {
                if decisions.len() < 4 {
                    decisions.push(format!("- {snippet}"));
                }
            }
            Role::System | Role::Tool => {}
        }
        for att in &msg.attachments {
            if references.len() < 6 {
                references.push(format!("- `{}`", att.redacted_name()));
            }
        }
    }

    let mut out = format!(
        "### Compacted Branch Summary ({} earlier messages preserved in Branch Map)\n\n",
        path.len()
    );
    out.push_str("## Key Decisions\n");
    if decisions.is_empty() {
        out.push_str("- Continuing from earlier conversation context.\n");
    } else {
        for item in decisions {
            out.push_str(&item);
            out.push('\n');
        }
    }
    out.push_str("\n## Open Tasks\n");
    if tasks.is_empty() {
        out.push_str("- Ready for next follow-up.\n");
    } else {
        for item in tasks {
            out.push_str(&item);
            out.push('\n');
        }
    }
    out.push_str("\n## Code/File References\n");
    if references.is_empty() {
        out.push_str("- No attached files.\n");
    } else {
        for item in references {
            out.push_str(&item);
            out.push('\n');
        }
    }
    out
}

pub(super) async fn handle_compact_branch(
    state: &Arc<EngineState>,
    conversation_id: ConversationId,
    pivot_message_id: Option<MessageId>,
    provider_id: Option<ProviderId>,
    provider: ProviderKind,
    model_id: String,
    params: ModelParams,
) {
    if state.shutdown.is_cancelled() || state.is_conversation_deleted(conversation_id) {
        if !state.shutdown.is_cancelled() {
            state.emit(CoreEvent::BranchCompactionFailed {
                conversation_id,
                reason: "Conversation was deleted before compaction started.".into(),
            });
        }
        return;
    }

    state.flush_dirty_active_streams().await;
    let cached = state.cached_tree_clone(conversation_id);
    let store = Arc::clone(&state.store);
    let state_for_overlay = Arc::clone(state);

    let mut snapshot = match tokio::task::spawn_blocking(move || {
        let mut tree = match cached {
            Some(tree) => tree,
            None => store.load_tree(conversation_id)?,
        };
        state_for_overlay.overlay_live_stream_onto_tree(conversation_id, &mut tree);
        let pivot = pivot_message_id.or(tree.conversation().active_leaf);
        let path: Vec<Message> = pivot
            .map(|leaf| tree.active_path(leaf).into_iter().cloned().collect())
            .unwrap_or_default();
        Ok::<_, shale_store::StoreError>(path)
    })
    .await
    {
        Ok(Ok(path)) => path,
        Ok(Err(err)) => {
            let reason = format!("{err}");
            state.emit(CoreEvent::BranchCompactionFailed {
                conversation_id,
                reason: reason.clone(),
            });
            state.notify(NotificationLevel::Error, "Compaction Failed", reason);
            return;
        }
        Err(err) => {
            tracing::error!(error = %err, "compact branch load panicked");
            state.emit(CoreEvent::BranchCompactionFailed {
                conversation_id,
                reason: "Compaction worker task failed while loading branch.".into(),
            });
            return;
        }
    };

    if snapshot.is_empty() {
        let reason = "The active branch has no messages to summarize.".to_owned();
        state.emit(CoreEvent::BranchCompactionFailed {
            conversation_id,
            reason: reason.clone(),
        });
        state.notify(NotificationLevel::Info, "Nothing to Compact", reason);
        return;
    }

    let path_refs: Vec<&Message> = snapshot.iter().collect();
    let tokens_before = estimate_context_usage(&path_refs, 0).used_tokens;
    let compacted_count = snapshot.len();
    // The summary becomes a system message, so nothing hidden may reach it.
    clean_imported_messages(&mut snapshot);
    let path_refs: Vec<&Message> = snapshot.iter().collect();
    let compaction_prompt = build_compaction_prompt(&path_refs);

    let summary_params = ModelParams {
        temperature: Some(0.2),
        max_tokens: Some(params.max_tokens.unwrap_or(1024).min(1024)),
        ..ModelParams::default()
    };

    let summary_text = collect_provider_completion(
        state,
        provider_id,
        provider,
        &model_id,
        compaction_prompt,
        summary_params,
        Duration::from_secs(30),
    )
    .await
    .map(|s| s.trim().to_owned())
    .filter(|s| !s.is_empty())
    .unwrap_or_else(|| build_offline_compaction_summary(&snapshot));
    let summary_text = clean_outside_text(&summary_text);
    let outside_origins = origins_that_suspend_grants(&snapshot);
    let summary_text = if outside_origins.is_empty() {
        summary_text
    } else {
        format!("{summary_text}\n\n{OUTSIDE_TEXT_SUMMARY_NOTE}")
    };

    // Guard against conversation deletion or app shutdown while the provider summary was in flight.
    if state.shutdown.is_cancelled() || state.is_conversation_deleted(conversation_id) {
        if !state.shutdown.is_cancelled() {
            state.emit(CoreEvent::BranchCompactionFailed {
                conversation_id,
                reason: "Conversation was deleted while compaction was in progress.".into(),
            });
        }
        return;
    }

    // Insert the compacted summary as a fresh sibling root `Role::System` message (`parent_id: None`)
    // so 100% of original messages remain untouched and recoverable in the Branch Map, while
    // every provider (Anthropic, Gemini, OpenAI, etc.) preserves the summary via `system_text`
    // rather than dropping leading assistant turns before the first user turn.
    let stamp = state.tree_cache_stamp(conversation_id);
    let cached = state.cached_tree_clone(conversation_id);
    let store = Arc::clone(&state.store);

    match tokio::task::spawn_blocking(move || {
        let mut tree = match cached {
            Some(tree) => tree,
            None => store.load_tree(conversation_id)?,
        };
        let mut summary_msg = Message::system(conversation_id, None, summary_text);
        summary_msg.outside_origins = Some(outside_origins);
        let summary_id = tree.insert_message(summary_msg.clone())?;
        store.insert_message(&summary_msg)?;
        store.set_active_leaf(conversation_id, Some(summary_id))?;
        let new_path = tree.active_path(summary_id);
        let tokens_after = estimate_context_usage(&new_path, 0).used_tokens;
        Ok::<_, shale_store::StoreError>((tree, summary_msg, summary_id, tokens_after))
    })
    .await
    {
        Ok(Ok((tree, summary_msg, summary_message_id, tokens_after))) => {
            if state.shutdown.is_cancelled() || state.is_conversation_deleted(conversation_id) {
                return;
            }
            let updated_conv = tree.conversation().clone();
            state.cache_loaded_tree_if_fresh(tree, stamp);
            // Use conversation-scoped incremental events instead of `ConversationLoaded` so
            // navigating to another conversation while compaction was in flight is not hijacked.
            state.emit(CoreEvent::MessageAdded {
                conversation_id,
                message: Box::new(summary_msg),
            });
            state.emit(CoreEvent::ConversationUpdated {
                conversation: updated_conv,
            });
            state.emit(CoreEvent::BranchCompacted {
                conversation_id,
                summary_message_id,
                compacted_count,
                tokens_before,
                tokens_after,
            });
            state
                .emit_conversation_summary_updated(conversation_id)
                .await;
            state.notify(
                NotificationLevel::Success,
                "Branch Compacted",
                format!(
                    "Summarized {compacted_count} messages ({tokens_before} -> {tokens_after} est. tokens). Original branch preserved in Branch Map."
                ),
            );
        }
        Ok(Err(err)) => {
            let reason = format!("{err}");
            state.emit(CoreEvent::BranchCompactionFailed {
                conversation_id,
                reason: reason.clone(),
            });
            state.notify(NotificationLevel::Error, "Compaction Failed", reason);
        }
        Err(err) => {
            tracing::error!(error = %err, "compact branch persist panicked");
            state.emit(CoreEvent::BranchCompactionFailed {
                conversation_id,
                reason: "Compaction worker task failed while saving summary.".into(),
            });
        }
    }
}
