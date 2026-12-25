//! Tests of the Arena.

use std::sync::Arc;

use shale_core::{
    ArenaColumn, ArenaSession, ArenaSessionSummary, CoreEvent, DiscoveredRuntimeSummary,
    MAX_ARENA_COLUMNS, MessageStatus, ModelParams, ProviderKind, WindowId,
};

use super::super::ShaleUiState;
use super::super::arena::MIN_ARENA_COLUMNS;
use super::super::types::AppMode;

use super::{code_reviewer_preset, sample_model, window_state};

#[test]
fn arena_default_targets_use_configured_and_local_providers_not_four_hardcoded() {
    let mut state = ShaleUiState::default();
    // Fresh unconfigured install: 2 default catalog slots, not 4 hardcoded providers.
    assert_eq!(state.arena_slots.len(), MIN_ARENA_COLUMNS);

    // Configure only Anthropic + online local Ollama.
    let anthropic_id = state
        .providers
        .iter()
        .find(|p| p.kind == ProviderKind::Anthropic)
        .map(|p| p.id)
        .expect("Anthropic provider");
    let providers = state.providers.clone();
    let _ = state.apply_core_event(CoreEvent::ProvidersUpdated {
        providers,
        configured_keys: vec![ProviderKind::Anthropic],
        configured_provider_ids: vec![anthropic_id],
        session_only_provider_ids: Vec::new(),
    });
    let _ = state.apply_core_event(CoreEvent::LocalRuntimesDiscovered {
        runtimes: vec![DiscoveredRuntimeSummary {
            preset_id: "ollama".into(),
            display_name: "Ollama".into(),
            kind: ProviderKind::Ollama,
            base_url: "http://127.0.0.1:11434".into(),
            online: true,
            models: vec![sample_model("qwen2.5-coder:32b", ProviderKind::Ollama)],
            detected_server: Some("Ollama".into()),
        }],
    });

    let targets = state.resolved_arena_targets();
    assert_eq!(targets.len(), 2);
    assert_eq!(targets[0].provider_kind, ProviderKind::Anthropic);
    assert_eq!(targets[1].provider_kind, ProviderKind::Ollama);
    assert_eq!(targets[1].model_id, "qwen2.5-coder:32b");

    // With only 1 configured cloud provider (no online local runtimes), both default slots
    // come from that configured provider rather than targeting unconfigured providers.
    let _ = state.apply_core_event(CoreEvent::LocalRuntimesDiscovered {
        runtimes: Vec::new(),
    });
    let single_provider_targets = state.resolved_arena_targets();
    assert_eq!(single_provider_targets.len(), MIN_ARENA_COLUMNS);
    assert!(
        single_provider_targets
            .iter()
            .all(|t| t.provider_kind == ProviderKind::Anthropic),
        "expected all default Arena targets to use configured Anthropic, got {single_provider_targets:?}"
    );
}

#[test]
fn resolved_arena_targets_carry_active_preset_prompt_and_params() {
    let mut state = ShaleUiState::loaded();
    let preset = code_reviewer_preset();

    // Slots already exist when the preset is selected, so the change must still reach them.
    assert!(!state.arena_slots.is_empty());
    state.apply_preset(&preset);
    assert!(state.add_arena_slot());
    let targets = state.resolved_arena_targets();
    assert_eq!(targets.len(), 3);
    for target in &targets {
        assert_eq!(
            target.params.system_prompt.as_deref(),
            Some(preset.system_prompt.as_str())
        );
        assert_eq!(target.params.temperature, preset.default_params.temperature);
        assert_eq!(
            target.params.reasoning_effort,
            preset.default_params.reasoning_effort
        );
    }
    assert!(
        state
            .arena_params_label(0, &targets[0].params)
            .starts_with("Code Reviewer · ")
    );

    // After a restart only the preset id may be restored; its prompt still applies.
    state.model_params.system_prompt = None;
    assert_eq!(
        state.resolved_arena_targets()[0]
            .params
            .system_prompt
            .as_deref(),
        Some(preset.system_prompt.as_str())
    );
}

#[test]
fn completed_arena_session_reruns_with_the_newly_selected_preset() {
    let mut state = ShaleUiState::loaded();
    let columns = state
        .resolved_arena_targets()
        .into_iter()
        .map(|t| ArenaColumn::new(t.provider_kind, t.model_id, t.params))
        .collect();
    let mut session = ArenaSession::new("Who are you?", columns).expect("valid session");
    for col in &mut session.columns {
        col.status = MessageStatus::Complete;
    }
    state.apply_core_event(CoreEvent::ArenaStarted {
        window_id: state.window_id,
        session: Box::new(session),
    });

    let preset = code_reviewer_preset();
    state.apply_preset(&preset);
    for target in state.resolved_arena_targets() {
        assert_eq!(
            target.params.system_prompt.as_deref(),
            Some(preset.system_prompt.as_str())
        );
    }
}

#[test]
fn arena_param_override_follows_its_column_and_can_be_reset() {
    let mut state = ShaleUiState::loaded();
    assert!(state.add_arena_slot());
    let custom = ModelParams {
        temperature: Some(1.5),
        system_prompt: Some("Answer as a pirate.".into()),
        ..ModelParams::default()
    };
    assert!(!state.set_arena_param_override(3, Some(custom.clone())));
    assert!(state.set_arena_param_override(1, Some(custom.clone())));
    let targets = state.resolved_arena_targets();
    assert_eq!(targets[1].params, custom);
    assert_eq!(targets[0].params, state.inherited_arena_params());
    assert_eq!(targets[2].params, state.inherited_arena_params());

    // Removing an earlier column shifts the override along with its model.
    let overridden_model = targets[1].model_id.clone();
    assert!(state.remove_arena_slot(0));
    let targets = state.resolved_arena_targets();
    assert_eq!(targets[0].model_id, overridden_model);
    assert_eq!(targets[0].params, custom);
    assert!(state.arena_param_override(1).is_none());

    assert!(state.set_arena_param_override(0, None));
    assert_eq!(
        state.resolved_arena_targets()[0].params,
        state.inherited_arena_params()
    );
}

#[test]
fn reopened_arena_session_keeps_its_params_and_deleting_it_keeps_the_columns() {
    let mut state = ShaleUiState {
        mode: AppMode::Arena,
        ..ShaleUiState::default()
    };
    let recorded = ModelParams {
        system_prompt: Some("Recorded prompt.".into()),
        ..ModelParams::default()
    };
    let mut session = ArenaSession::new(
        "Old question",
        vec![
            ArenaColumn::new(ProviderKind::OpenAi, "gpt-4.1", recorded.clone()),
            ArenaColumn::new(
                ProviderKind::Google,
                "gemini-2.5-pro",
                state.inherited_arena_params(),
            ),
        ],
    )
    .expect("valid session");
    for col in &mut session.columns {
        col.status = MessageStatus::Complete;
    }
    session.winner = Some(1);
    let id = session.id;

    // Another window asked for this one. An old request of this window is still open,
    // because the engine had refused it while the run was live.
    state.arena_history.pending_reopen = Some(id);
    state.apply_core_event(CoreEvent::ArenaSessionLoaded {
        window_id: WindowId::new(),
        session: Box::new(session.clone()),
        context_message_count: None,
    });
    assert!(state.arena_session.is_none());

    state.arena_history.open = true;
    state.arena_history.pending_reopen = Some(id);
    state.apply_core_event(CoreEvent::ArenaSessionsListed {
        window_id: state.window_id,
        sessions: vec![ArenaSessionSummary::new(&session, false)],
        has_more: false,
    });
    state.apply_core_event(CoreEvent::ArenaSessionLoaded {
        window_id: state.window_id,
        session: Box::new(session),
        context_message_count: None,
    });
    assert!(!state.arena_history.open);
    assert_eq!(state.arena_session.as_ref().unwrap().winner, Some(1));
    let targets = state.resolved_arena_targets();
    assert_eq!(targets[0].params, recorded);
    assert!(state.arena_param_override(1).is_none());

    state.apply_core_event(CoreEvent::ArenaSessionDeleted { session_id: id });
    assert!(state.arena_session.is_none());
    assert_eq!(state.arena_history.sessions.as_deref(), Some(&[][..]));
    assert_eq!(state.resolved_arena_targets(), targets);
}

#[test]
fn arena_slot_add_remove_and_model_selection_enforce_bounds() {
    let mut state = ShaleUiState::loaded();
    let anthropic_id = state
        .providers
        .iter()
        .find(|p| p.kind == ProviderKind::Anthropic)
        .map(|p| p.id)
        .expect("Anthropic provider");
    let google_id = state
        .providers
        .iter()
        .find(|p| p.kind == ProviderKind::Google)
        .map(|p| p.id)
        .expect("Google provider");
    let providers = state.providers.clone();
    let _ = state.apply_core_event(CoreEvent::ProvidersUpdated {
        providers,
        configured_keys: vec![ProviderKind::Anthropic, ProviderKind::Google],
        configured_provider_ids: vec![anthropic_id, google_id],
        session_only_provider_ids: Vec::new(),
    });

    assert_eq!(state.arena_slots.len(), 2);
    // Cannot remove below MIN_ARENA_COLUMNS (2).
    assert!(!state.remove_arena_slot(0));
    assert_eq!(state.arena_slots.len(), 2);

    // Add up to MAX_ARENA_COLUMNS (4); added models should come from configured providers,
    // not hardcoded `o4-mini`.
    assert!(state.add_arena_slot());
    assert_eq!(state.arena_slots.len(), 3);
    assert_ne!(state.arena_slots[2].model_id, "o4-mini");
    assert!(matches!(
        state.arena_slots[2].provider_kind,
        ProviderKind::Anthropic | ProviderKind::Google
    ));

    assert!(state.add_arena_slot());
    assert_eq!(state.arena_slots.len(), MAX_ARENA_COLUMNS);
    // Cannot exceed MAX_ARENA_COLUMNS.
    assert!(!state.add_arena_slot());
    assert_eq!(state.arena_slots.len(), MAX_ARENA_COLUMNS);

    // Selecting a model for slot 1 updates arena_slots and resolved_arena_targets.
    assert!(state.set_arena_slot_model(1, Some(google_id), ProviderKind::Google, "gemini-2.5-pro"));
    let targets = state.resolved_arena_targets();
    assert_eq!(targets[1].provider_kind, ProviderKind::Google);
    assert_eq!(targets[1].model_id, "gemini-2.5-pro");

    // Removing a column shrinks back down to 2, then stops at MIN_ARENA_COLUMNS.
    assert!(state.remove_arena_slot(3));
    assert!(state.remove_arena_slot(2));
    assert_eq!(state.arena_slots.len(), MIN_ARENA_COLUMNS);
    assert!(!state.remove_arena_slot(1));
}

#[test]
fn arena_slot_mutations_are_blocked_while_streaming_and_reset_completed_session_cleanly() {
    let mut state = ShaleUiState::loaded();
    let columns = vec![
        ArenaColumn::new(
            ProviderKind::Anthropic,
            "claude-sonnet-4-20250514",
            ModelParams::default(),
        ),
        ArenaColumn::new(ProviderKind::OpenAi, "gpt-4.1", ModelParams::default()),
        ArenaColumn::new(
            ProviderKind::Google,
            "gemini-2.5-pro",
            ModelParams::default(),
        ),
    ];
    let mut session =
        ArenaSession::new("Compare Rust vs Go", columns).expect("valid arena session");
    session.columns[0].status = MessageStatus::Streaming;
    session.columns[1].status = MessageStatus::Streaming;
    session.columns[2].status = MessageStatus::Pending;
    let session_id = session.id;
    let _ = state.apply_core_event(CoreEvent::ArenaStarted {
        window_id: state.window_id,
        session: Box::new(session),
    });
    assert!(state.is_arena_streaming());

    // While streaming, removing, adding, or changing column models must be rejected so
    // backend ArenaDelta / ArenaColumnFinished column indices never shift.
    assert!(!state.remove_arena_slot(0));
    assert!(!state.add_arena_slot());
    assert!(!state.set_arena_slot_model(
        1,
        None,
        ProviderKind::Anthropic,
        "claude-opus-4-20250514"
    ));
    assert_eq!(
        state.arena_session.as_ref().unwrap().columns.len(),
        3,
        "streaming session column count must remain unchanged"
    );

    // Backend deltas for indices 0, 1, 2 still land on the original columns.
    let _ = state.apply_core_event(CoreEvent::ArenaDelta {
        session_id,
        column_index: 0,
        text_delta: "Anthropic delta".into(),
        reasoning_delta: None,
    });
    let _ = state.apply_core_event(CoreEvent::ArenaDelta {
        session_id,
        column_index: 1,
        text_delta: "OpenAI delta".into(),
        reasoning_delta: None,
    });
    let _ = state.apply_core_event(CoreEvent::ArenaDelta {
        session_id,
        column_index: 2,
        text_delta: "Google delta".into(),
        reasoning_delta: None,
    });
    for idx in 0..3 {
        let _ = state.apply_core_event(CoreEvent::ArenaColumnFinished {
            session_id,
            column_index: idx,
            status: MessageStatus::Complete,
            usage: None,
            latency: None,
            cost_usd: None,
            pricing: None,
            error_kind: None,
        });
    }
    assert!(!state.is_arena_streaming());
    let sess = state.arena_session.as_ref().expect("completed session");
    assert_eq!(sess.columns[0].content, "Anthropic delta");
    assert_eq!(sess.columns[1].content, "OpenAI delta");
    assert_eq!(sess.columns[2].content, "Google delta");

    // Once completed, removing column 0 clears arena_session (so PickArenaWinner can never
    // fire with shifted indices against the old backend session) while preserving the
    // remaining 2 slots [OpenAI, Google] ready for the next Run.
    assert!(state.remove_arena_slot(0));
    assert!(
        state.arena_session.is_none(),
        "removing a column from a completed session must reset arena_session"
    );
    let remaining = state.resolved_arena_targets();
    assert_eq!(remaining.len(), 2);
    assert_eq!(remaining[0].model_id, "gpt-4.1");
    assert_eq!(remaining[1].model_id, "gemini-2.5-pro");
}

#[test]
fn arena_text_cache_reuses_arc_buffers_across_reads_and_single_column_deltas() {
    let mut state = ShaleUiState::loaded();
    let cols = vec![
        ArenaColumn::new(ProviderKind::OpenAi, "gpt-4.1", ModelParams::default()),
        ArenaColumn::new(
            ProviderKind::Anthropic,
            "claude-sonnet-4-20250514",
            ModelParams::default(),
        ),
        ArenaColumn::new(
            ProviderKind::Google,
            "gemini-2.5-pro",
            ModelParams::default(),
        ),
        ArenaColumn::new(ProviderKind::Ollama, "llama3.3", ModelParams::default()),
    ];
    let session = ArenaSession::new("Compare sorting algorithms", cols).expect("valid arena");
    let session_id = session.id;
    state.apply_core_event(CoreEvent::ArenaStarted {
        window_id: state.window_id,
        session: Box::new(session),
    });

    let prompt_a = state.arena_prompt_shared().expect("prompt cached");
    let col_a: Vec<Arc<str>> = (0..4)
        .map(|i| state.arena_column_content_shared(i).expect("col cached"))
        .collect();
    let model_a: Vec<Arc<str>> = (0..4)
        .map(|i| state.arena_column_model_id_shared(i).expect("model cached"))
        .collect();

    assert_eq!(state.arena_prompt_cache_allocations(), 1);
    assert_eq!(state.arena_content_cache_allocations(), 4);

    // Second read with no mutations reuses exact same Arc<str> allocations.
    let prompt_b = state.arena_prompt_shared().expect("prompt reused");
    assert!(Arc::ptr_eq(&prompt_a, &prompt_b));
    for (i, prev) in col_a.iter().enumerate() {
        let next = state.arena_column_content_shared(i).expect("col reused");
        assert!(Arc::ptr_eq(prev, &next), "column {i} must reuse Arc<str>");
    }
    assert_eq!(state.arena_prompt_cache_allocations(), 1);
    assert_eq!(state.arena_content_cache_allocations(), 4);

    // Delta on column 1 only allocates a new buffer for column 1; columns 0, 2, 3 & prompt reuse Arcs.
    state.apply_core_event(CoreEvent::ArenaDelta {
        session_id,
        column_index: 1,
        text_delta: "Merge sort is O(n log n).".into(),
        reasoning_delta: None,
    });

    let prompt_c = state.arena_prompt_shared().expect("prompt still reused");
    assert!(Arc::ptr_eq(&prompt_a, &prompt_c));
    assert_eq!(state.arena_prompt_cache_allocations(), 1);

    let col1_updated = state.arena_column_content_shared(1).expect("col 1 updated");
    assert_eq!(col1_updated.as_ref(), "Merge sort is O(n log n).");
    assert!(!Arc::ptr_eq(&col_a[1], &col1_updated));
    assert_eq!(state.arena_content_cache_allocations(), 5);

    for i in [0, 2, 3] {
        let unchanged = state
            .arena_column_content_shared(i)
            .expect("unchanged col reused");
        assert!(
            Arc::ptr_eq(&col_a[i], &unchanged),
            "unrelated column {i} must not reallocate on column 1 delta"
        );
    }
    assert_eq!(state.arena_content_cache_allocations(), 5);

    // Reasoning-only delta (empty text_delta) must not reallocate column content.
    state.apply_core_event(CoreEvent::ArenaDelta {
        session_id,
        column_index: 1,
        text_delta: String::new(),
        reasoning_delta: Some("thinking...".into()),
    });
    let col1_same = state
        .arena_column_content_shared(1)
        .expect("col 1 unchanged");
    assert!(Arc::ptr_eq(&col1_updated, &col1_same));
    assert_eq!(state.arena_content_cache_allocations(), 5);

    // Finishing columns & picking winner must not reallocate any column text.
    for i in 0..4 {
        state.apply_core_event(CoreEvent::ArenaColumnFinished {
            session_id,
            column_index: i,
            usage: None,
            latency: None,
            cost_usd: None,
            pricing: None,
            status: MessageStatus::Complete,
            error_kind: None,
        });
    }
    state.apply_core_event(CoreEvent::ArenaWinnerPicked {
        session_id,
        column_index: 1,
        blind: false,
    });
    assert!(Arc::ptr_eq(
        &col1_updated,
        &state.arena_column_content_shared(1).expect("col 1")
    ));
    assert_eq!(state.arena_content_cache_allocations(), 5);

    // Restarting column 2 with another model refreshes only column 2's cached model_id.
    state.apply_core_event(CoreEvent::ArenaColumnRestarted {
        session_id,
        column_index: 2,
        column: Box::new(ArenaColumn::new(
            ProviderKind::OpenAi,
            "o3-mini",
            ModelParams::default(),
        )),
    });
    assert_eq!(
        state
            .arena_column_model_id_shared(2)
            .expect("updated model")
            .as_ref(),
        "o3-mini"
    );
    assert!(Arc::ptr_eq(
        &model_a[0],
        &state.arena_column_model_id_shared(0).expect("col 0 model")
    ));

    // Starting a new ArenaSession resets the cache cleanly.
    let next_session = ArenaSession::new(
        "Second prompt",
        vec![
            ArenaColumn::new(ProviderKind::OpenAi, "gpt-4.1", ModelParams::default()),
            ArenaColumn::new(
                ProviderKind::Google,
                "gemini-2.5-pro",
                ModelParams::default(),
            ),
        ],
    )
    .expect("valid second arena");
    state.apply_core_event(CoreEvent::ArenaStarted {
        window_id: state.window_id,
        session: Box::new(next_session),
    });
    assert_eq!(
        state.arena_prompt_shared().expect("new prompt").as_ref(),
        "Second prompt"
    );
    assert_eq!(state.arena_prompt_cache_allocations(), 2);
}

fn two_column_session(prompt: &str) -> ArenaSession {
    let column = ArenaColumn::new(ProviderKind::OpenAi, "gpt-4.1", ModelParams::default());
    ArenaSession::new(prompt, vec![column.clone(), column]).expect("valid session")
}

#[test]
fn arena_run_of_another_window_changes_nothing_here() {
    let mut state = window_state();
    let own = two_column_session("window A prompt");
    state.apply_core_event(CoreEvent::ArenaStarted {
        window_id: state.window_id,
        session: Box::new(own.clone()),
    });
    assert_eq!(state.mode, AppMode::Arena);
    state.mode = AppMode::Chat;
    let slots = state.arena_slots.clone();

    let other = ArenaSession::new(
        "window B prompt",
        vec![ArenaColumn::new(
            ProviderKind::Google,
            "gemini-2.5-pro",
            ModelParams::default(),
        )],
    )
    .expect("valid session");
    state.apply_core_event(CoreEvent::ArenaStarted {
        window_id: WindowId::new(),
        session: Box::new(other),
    });
    assert_eq!(state.mode, AppMode::Chat);
    assert_eq!(state.arena_session.as_ref().map(|s| s.id), Some(own.id));
    assert_eq!(state.arena_slots, slots);
}

#[test]
fn arena_history_ignores_replies_to_other_windows_and_unlocks_ended_runs() {
    let mut state = window_state();
    let session = two_column_session("Still running elsewhere");
    let id = session.id;
    let listed = |window_id, sessions| CoreEvent::ArenaSessionsListed {
        window_id,
        sessions,
        has_more: false,
    };
    state.apply_core_event(listed(
        state.window_id,
        vec![ArenaSessionSummary::new(&session, true)],
    ));

    // Another window lists fewer runs, or fails to.
    state.apply_core_event(listed(WindowId::new(), Vec::new()));
    state.apply_core_event(CoreEvent::ArenaSessionsListFailed {
        window_id: WindowId::new(),
    });
    assert!(!state.arena_history.load_failed);
    let running = |state: &ShaleUiState| {
        let sessions = state.arena_history.sessions.as_ref().expect("list kept");
        sessions[0].is_running
    };

    // One finished column does not end the run.
    state.apply_core_event(CoreEvent::ArenaColumnFinished {
        session_id: id,
        column_index: 0,
        usage: None,
        latency: None,
        cost_usd: None,
        pricing: None,
        status: MessageStatus::Complete,
        error_kind: None,
    });
    assert!(running(&state));
    state.apply_core_event(CoreEvent::ArenaRunEnded { session_id: id });
    assert!(!running(&state));
}

#[test]
fn changing_completed_arena_column_model_resets_session_instead_of_relabeling() {
    let mut state = ShaleUiState::loaded();
    let openai_id = state
        .providers
        .iter()
        .find(|p| p.kind == ProviderKind::OpenAi)
        .map(|p| p.id)
        .expect("OpenAI provider");
    let anthropic_id = state
        .providers
        .iter()
        .find(|p| p.kind == ProviderKind::Anthropic)
        .map(|p| p.id)
        .expect("Anthropic provider");
    let mut second_openai = state
        .providers
        .iter()
        .find(|p| p.id == openai_id)
        .expect("OpenAI card")
        .clone();
    second_openai.id = shale_core::ProviderId::new();
    second_openai.display_name = "OpenAI Secondary".into();
    let second_openai_id = second_openai.id;
    let mut providers = state.providers.clone();
    providers.push(second_openai);
    state.apply_core_event(CoreEvent::ProvidersUpdated {
        providers,
        configured_keys: vec![ProviderKind::Anthropic, ProviderKind::OpenAi],
        configured_provider_ids: vec![anthropic_id, openai_id, second_openai_id],
        session_only_provider_ids: Vec::new(),
    });

    let completed_session = |winner: Option<usize>| {
        let mut col0 = ArenaColumn::new(
            ProviderKind::Anthropic,
            "claude-sonnet-4-20250514",
            ModelParams::default(),
        );
        col0.provider_id = Some(anthropic_id);
        col0.content = "ORIGINAL ANSWER 0".into();
        col0.status = MessageStatus::Complete;

        let mut col1 = ArenaColumn::new(ProviderKind::OpenAi, "gpt-4.1", ModelParams::default());
        col1.provider_id = Some(openai_id);
        col1.content = "ORIGINAL ANSWER 1".into();
        col1.status = MessageStatus::Complete;

        let mut session = ArenaSession::new("Compare", vec![col0, col1]).expect("valid session");
        session.winner = winner;
        session
    };

    // Re-selecting the exact same resolved model and provider keeps the completed session intact.
    let session = completed_session(Some(0));
    state.apply_core_event(CoreEvent::ArenaStarted {
        window_id: state.window_id,
        session: Box::new(session),
    });
    assert!(state.set_arena_slot_model(
        0,
        Some(anthropic_id),
        ProviderKind::Anthropic,
        "claude-sonnet-4-20250514"
    ));
    let kept = state.arena_session.as_ref().expect("session kept on no-op");
    assert_eq!(kept.columns[0].content, "ORIGINAL ANSWER 0");
    assert_eq!(kept.winner, Some(0));

    // Picking a different model clears arena_session and keeps all slots ready for the next Run.
    state.pending_arena_over_budget_confirm = true;
    state.pending_arena_retry_column = Some(0);
    assert!(state.set_arena_slot_model(0, Some(openai_id), ProviderKind::OpenAi, "gpt-4.1"));
    assert!(state.arena_session.is_none());
    assert!(!state.pending_arena_over_budget_confirm);
    assert_eq!(state.pending_arena_retry_column, None);
    let next = state.resolved_arena_targets();
    assert_eq!(next.len(), 2);
    assert_eq!(next[0].provider_id, Some(openai_id));
    assert_eq!(next[0].provider_kind, ProviderKind::OpenAi);
    assert_eq!(next[0].model_id, "gpt-4.1");
    assert_eq!(next[1].provider_id, Some(openai_id));
    assert_eq!(next[1].model_id, "gpt-4.1");

    // Switching only the provider card with the same model ID also clears arena_session.
    state.apply_core_event(CoreEvent::ArenaStarted {
        window_id: state.window_id,
        session: Box::new(completed_session(Some(1))),
    });
    assert!(state.set_arena_slot_model(1, Some(second_openai_id), ProviderKind::OpenAi, "gpt-4.1"));
    assert!(state.arena_session.is_none());
    assert_eq!(state.arena_slots[1].provider_id, Some(second_openai_id));
    assert_eq!(state.arena_slots[1].model_id, "gpt-4.1");

    // cycle_arena_column_model obeys the same streaming guard and completed-session reset.
    let mut streaming = completed_session(None);
    streaming.columns[0].status = MessageStatus::Streaming;
    state.apply_core_event(CoreEvent::ArenaStarted {
        window_id: state.window_id,
        session: Box::new(streaming),
    });
    state.models = vec![
        sample_model("claude-sonnet-4-20250514", ProviderKind::Anthropic),
        sample_model("gpt-4.1", ProviderKind::OpenAi),
    ];
    state.cycle_arena_column_model(0);
    assert_eq!(
        state.arena_session.as_ref().unwrap().columns[0].model_id,
        "claude-sonnet-4-20250514"
    );

    state.apply_core_event(CoreEvent::ArenaStarted {
        window_id: state.window_id,
        session: Box::new(completed_session(Some(0))),
    });
    state.cycle_arena_column_model(0);
    assert!(state.arena_session.is_none());
    assert_eq!(state.arena_slots[0].model_id, "gpt-4.1");
}

#[test]
fn arena_blind_mode_shuffles_deterministically_and_tracks_reveal_lifecycle() {
    use crate::state::{blind_model_label, shuffled_arena_order};

    assert_eq!(blind_model_label(0), "Model A");
    assert_eq!(blind_model_label(1), "Model B");
    assert_eq!(blind_model_label(2), "Model C");
    assert_eq!(blind_model_label(3), "Model D");

    // Across 24 distinct sessions, shuffled_arena_order must always be a valid permutation
    // and must actually permute away from identity.
    let mut saw_non_identity = false;
    for _ in 0..24 {
        let id = shale_core::ArenaSessionId::new();
        let order = shuffled_arena_order(id, 4);
        assert_eq!(order.len(), 4);
        let mut sorted = order.clone();
        sorted.sort_unstable();
        assert_eq!(sorted, vec![0, 1, 2, 3]);
        assert_eq!(order, shuffled_arena_order(id, 4));
        if order != vec![0, 1, 2, 3] {
            saw_non_identity = true;
        }
    }
    assert!(
        saw_non_identity,
        "expected blind display shuffle to permute column order across session IDs"
    );

    let mut state = ShaleUiState::default();
    assert!(!state.arena_blind_mode);
    assert!(!state.is_arena_blind_hidden());

    state.toggle_arena_blind_mode();
    assert!(state.arena_blind_mode);
    // Pre-session slots are not hidden.
    assert!(!state.is_arena_blind_hidden());

    let cols = vec![
        ArenaColumn::new(ProviderKind::Anthropic, "claude-a", ModelParams::default()),
        ArenaColumn::new(ProviderKind::OpenAi, "gpt-b", ModelParams::default()),
        ArenaColumn::new(ProviderKind::Google, "gemini-c", ModelParams::default()),
        ArenaColumn::new(ProviderKind::Ollama, "llama-d", ModelParams::default()),
    ];
    let session = ArenaSession::new("Compare four models", cols).unwrap();
    let session_id = session.id;
    state.apply_core_event(CoreEvent::ArenaStarted {
        window_id: state.window_id,
        session: Box::new(session),
    });
    assert!(state.is_arena_blind_hidden());
    let order = state.arena_display_order();
    assert_eq!(order, shuffled_arena_order(session_id, 4));
    for (display_pos, &col_idx) in order.iter().enumerate() {
        assert_eq!(state.arena_display_position(col_idx), Some(display_pos));
    }

    // Explicit Reveal un-hides without changing display order or setting a winner.
    state.reveal_arena_blind_models();
    assert!(!state.is_arena_blind_hidden());
    assert_eq!(state.arena_display_order(), order);

    // Toggling off restores natural order; toggling back on re-hides and re-shuffles.
    state.toggle_arena_blind_mode();
    assert!(!state.arena_blind_mode);
    assert_eq!(state.arena_display_order(), vec![0, 1, 2, 3]);
    state.toggle_arena_blind_mode();
    assert!(state.is_arena_blind_hidden());
    assert_eq!(state.arena_display_order(), order);

    // Picking a blind winner reveals identities and keeps the shuffled order in place.
    state.apply_core_event(CoreEvent::ArenaWinnerPicked {
        session_id,
        column_index: 2,
        blind: true,
    });
    assert!(!state.is_arena_blind_hidden());
    assert!(state.arena_session.as_ref().unwrap().winner_blind);
    assert_eq!(state.arena_display_order(), order);

    // Deleting the session resets blind session state.
    state.apply_core_event(CoreEvent::ArenaSessionDeleted { session_id });
    assert!(!state.is_arena_blind_hidden());
    assert!(state.arena_display_order().is_empty());
}

#[test]
fn arena_blind_mode_stays_revealed_if_winning_column_errors_or_restarts() {
    let mut state = ShaleUiState {
        arena_blind_mode: true,
        ..Default::default()
    };

    let cols = vec![
        ArenaColumn::new(ProviderKind::Anthropic, "claude-a", ModelParams::default()),
        ArenaColumn::new(ProviderKind::OpenAi, "gpt-b", ModelParams::default()),
    ];
    let session = ArenaSession::new("Prompt", cols).unwrap();
    let session_id = session.id;
    state.apply_core_event(CoreEvent::ArenaStarted {
        window_id: state.window_id,
        session: Box::new(session),
    });
    state.apply_core_event(CoreEvent::ArenaWinnerPicked {
        session_id,
        column_index: 0,
        blind: true,
    });
    assert!(!state.is_arena_blind_hidden());

    let mut restarted =
        ArenaColumn::new(ProviderKind::Anthropic, "claude-a", ModelParams::default());
    restarted.status = MessageStatus::Streaming;
    state.apply_core_event(CoreEvent::ArenaColumnRestarted {
        session_id,
        column_index: 0,
        column: Box::new(restarted),
    });
    let sess = state.arena_session.as_ref().unwrap();
    assert_eq!(sess.winner, None);
    assert!(!sess.winner_blind);
    assert!(!state.is_arena_blind_hidden());
}

#[test]
fn arena_leave_question_redacts_identities_in_blind_mode() {
    use crate::state::{PendingArenaLeave, blind_model_label, shuffled_arena_order};
    use shale_core::{AppCommand, ArenaTarget, ConversationId, MessageId};

    let targets = vec![
        ArenaTarget {
            provider_id: None,
            provider_kind: ProviderKind::Anthropic,
            model_id: "claude-sonnet-4-20250514".into(),
            params: ModelParams::default(),
        },
        ArenaTarget {
            provider_id: None,
            provider_kind: ProviderKind::OpenAi,
            model_id: "gpt-4.1".into(),
            params: ModelParams::default(),
        },
        ArenaTarget {
            provider_id: None,
            provider_kind: ProviderKind::Google,
            model_id: "gemini-2.5-pro".into(),
            params: ModelParams::default(),
        },
    ];
    let cols: Vec<ArenaColumn> = targets
        .iter()
        .map(|t| ArenaColumn::new(t.provider_kind, t.model_id.clone(), t.params.clone()))
        .collect();
    let (session, order) = (0..64)
        .find_map(|_| {
            let s = ArenaSession::new("Local chat continuation", cols.clone()).unwrap();
            let ord = shuffled_arena_order(s.id, 3);
            (ord != vec![0, 1, 2]).then_some((s, ord))
        })
        .expect("should find a non-identity shuffled session order");
    let session_id = session.id;
    let retried_display_pos = 2;
    let retried_col = order[retried_display_pos];

    let mut state = ShaleUiState {
        arena_blind_mode: true,
        ..Default::default()
    };
    state.apply_core_event(CoreEvent::ArenaStarted {
        window_id: state.window_id,
        session: Box::new(session),
    });

    let retry_pending = PendingArenaLeave {
        command: AppCommand::RetryArenaColumn {
            window_id: state.window_id,
            session_id,
            column_index: retried_col,
            target: targets[retried_col].clone(),
            may_leave_device: false,
        },
        columns: vec![retried_col],
        slots: targets.clone(),
    };
    let blind_retry_q = state.arena_leave_question(&retry_pending);
    assert!(
        blind_retry_q.contains(&blind_model_label(retried_display_pos)),
        "expected blind label in {blind_retry_q:?}"
    );
    let lower = blind_retry_q.to_ascii_lowercase();
    for leak in [
        "anthropic",
        "claude",
        "openai",
        "gpt",
        "google",
        "gemini",
        "column ",
    ] {
        assert!(
            !lower.contains(leak),
            "blind retry leave question leaked {leak:?}: {blind_retry_q:?}"
        );
    }

    let run_pending = PendingArenaLeave {
        command: AppCommand::RunArenaFromConversation {
            window_id: state.window_id,
            conversation_id: ConversationId::new(),
            leaf_id: MessageId::new(),
            prompt: "Follow up".into(),
            targets: targets.clone(),
            use_knowledge: false,
            may_leave_device: Vec::new(),
        },
        columns: vec![0, 1],
        slots: targets,
    };
    let blind_run_q = state.arena_leave_question(&run_pending);
    assert!(
        blind_run_q.contains("2 hosted models"),
        "expected generic hosted count in {blind_run_q:?}"
    );
    let run_lower = blind_run_q.to_ascii_lowercase();
    for leak in [
        "anthropic",
        "claude",
        "openai",
        "gpt",
        "google",
        "gemini",
        "column ",
    ] {
        assert!(
            !run_lower.contains(leak),
            "blind run leave question leaked {leak:?}: {blind_run_q:?}"
        );
    }

    // After revealing, the real column index, model ID, and provider name are shown again.
    state.reveal_arena_blind_models();
    let revealed_q = state.arena_leave_question(&retry_pending);
    assert!(revealed_q.contains(&format!("column {}", retried_col + 1)));
    assert!(revealed_q.contains(targets_model_id(retried_col)));
}

fn targets_model_id(idx: usize) -> &'static str {
    match idx {
        0 => "claude-sonnet-4-20250514",
        1 => "gpt-4.1",
        _ => "gemini-2.5-pro",
    }
}
