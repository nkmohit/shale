//! Tests of notifications.

use shale_core::{AppCommand, CoreEvent, MessageId, ModelInfo, NotificationLevel, ProviderKind};

use super::super::ShaleUiState;
use super::super::notifications::{
    TOAST_ERROR_DURATION_MS, TOAST_INFO_DURATION_MS, TOAST_PROGRESS_DURATION_MS,
    TOAST_WARNING_DURATION_MS,
};

#[test]
fn a_failed_plain_copy_shows_one_message_and_no_success() {
    let mut state = ShaleUiState::default();
    let message_id = MessageId::new();
    state.set_plain_copy_result(message_id, true);
    assert_eq!(state.copied_plain_message_id, Some(message_id));
    assert!(state.notifications.is_empty());

    state.set_plain_copy_result(message_id, false);
    assert_eq!(state.copied_plain_message_id, None);
    assert_eq!(state.copied_message_id, None);
    let titles: Vec<_> = state
        .notifications
        .iter()
        .map(|t| t.title.as_str())
        .collect();
    assert_eq!(titles, ["Copied as Markdown"]);
}

#[test]
fn toast_auto_dismiss_durations_and_hover_pause() {
    let mut state = ShaleUiState::default();
    state.push_notification(NotificationLevel::Success, "Saved", "Settings saved");
    state.push_notification(NotificationLevel::Warning, "Rate limit", "Slow down");
    state.push_notification(NotificationLevel::Error, "Stream error", "HTTP 503");

    assert_eq!(state.notifications.len(), 3);
    let success_id = state.notifications[0].id;
    assert_eq!(
        state.notifications[0].remaining_ms,
        Some(TOAST_INFO_DURATION_MS)
    );
    assert_eq!(
        state.notifications[1].remaining_ms,
        Some(TOAST_WARNING_DURATION_MS)
    );
    assert_eq!(
        state.notifications[2].remaining_ms,
        Some(TOAST_ERROR_DURATION_MS)
    );

    // Pause the Success toast (simulating pointer hover).
    assert!(state.set_notification_paused(success_id, true));
    assert!(!state.advance_notification_timers(4_000));
    // Success was paused so it remains with full 4_000ms; Warning & Error ticked down.
    assert_eq!(state.notifications.len(), 3);
    assert_eq!(state.notifications[0].remaining_ms, Some(4_000));
    assert_eq!(state.notifications[1].remaining_ms, Some(4_000));
    assert_eq!(state.notifications[2].remaining_ms, Some(11_000));

    // Unpause Success and advance 4_000ms -> both Success and Warning expire; Error remains.
    assert!(state.set_notification_paused(success_id, false));
    assert!(state.advance_notification_timers(4_000));
    assert_eq!(state.notifications.len(), 1);
    assert_eq!(state.notifications[0].title, "Stream error");
    assert_eq!(state.notifications[0].remaining_ms, Some(7_000));

    // Advance remaining 7_000ms -> Error expires and stack is empty.
    assert!(state.advance_notification_timers(7_000));
    assert!(state.notifications.is_empty());
    assert!(!state.has_expiring_notifications());
}

#[test]
fn import_progress_updates_one_toast_and_never_removes_an_error() {
    let notify = |state: &mut ShaleUiState, level, title: &str, message: &str| {
        let _ = state.apply_core_event(CoreEvent::Notification {
            level,
            title: title.to_owned(),
            message: message.to_owned(),
        });
    };
    let titles = |state: &ShaleUiState| -> Vec<String> {
        state
            .notifications
            .iter()
            .map(|t| t.title.clone())
            .collect()
    };
    let progress = "Importing ChatGPT Export";
    let mut state = ShaleUiState::default();
    notify(&mut state, NotificationLevel::Error, "Stream error", "503");
    for count in 1..=5 {
        let message = format!("Imported {count}");
        notify(&mut state, NotificationLevel::Info, progress, &message);
    }
    assert_eq!(titles(&state), ["Stream error", progress]);
    assert_eq!(state.notifications[1].message, "Imported 5");

    // The result replaces the progress and stays as long as any other error.
    notify(&mut state, NotificationLevel::Error, "Import Failed", "x");
    assert_eq!(titles(&state), ["Stream error", "Import Failed"]);
    assert_eq!(state.notifications[1].key, None);
    assert_eq!(
        state.notifications[1].remaining_ms,
        Some(TOAST_ERROR_DURATION_MS)
    );

    // With a full stack, progress takes the place of a plain notice only.
    notify(&mut state, NotificationLevel::Success, "Saved", "ok");
    notify(&mut state, NotificationLevel::Info, progress, "Imported 1");
    assert_eq!(titles(&state), ["Stream error", "Import Failed", progress]);
    let _ = state.dismiss_notification(state.notifications[2].id);
    notify(&mut state, NotificationLevel::Warning, "Budget", "80%");
    notify(&mut state, NotificationLevel::Info, progress, "Imported 2");
    assert_eq!(titles(&state), ["Stream error", "Import Failed", "Budget"]);
}

#[test]
fn startup_notices_stay_until_dismissed_and_report_the_dismissal() {
    let mut state = ShaleUiState::default();
    state.push_startup_notice(
        Some("legacy-database:old.db"),
        NotificationLevel::Warning,
        "Older Database Found",
        "old.db",
    );
    state.push_startup_notice(None, NotificationLevel::Info, "Database Moved", "new.db");
    // Neither time nor a burst of other toasts may remove them.
    for index in 0..5 {
        state.push_notification(NotificationLevel::Error, "Stream error", index.to_string());
    }
    assert_eq!(state.notifications.len(), 3);
    assert!(state.advance_notification_timers(u64::MAX));
    let ids: Vec<u64> = state.notifications.iter().map(|toast| toast.id).collect();
    assert_eq!(ids.len(), 2);

    assert!(matches!(
        state.dismiss_notification(ids[0]),
        Some(AppCommand::AcknowledgeStartupNotice { id }) if id == "legacy-database:old.db"
    ));
    assert!(state.dismiss_notification(ids[1]).is_none());
    assert!(state.notifications.is_empty());
}

#[test]
fn toast_coalescing_deduplicates_identical_toasts_and_increments_count() {
    let mut state = ShaleUiState::default();
    for _ in 0..4 {
        state.push_notification(
            NotificationLevel::Error,
            "Stream error",
            "API key is not configured",
        );
    }
    assert_eq!(state.notifications.len(), 1);
    assert_eq!(state.notifications[0].count, 4);
    assert_eq!(
        state.notifications[0].remaining_ms,
        Some(TOAST_ERROR_DURATION_MS)
    );

    // Distinct messages remain separate toasts.
    state.push_notification(NotificationLevel::Error, "Stream error", "HTTP 502");
    assert_eq!(state.notifications.len(), 2);
    assert_eq!(state.notifications[0].count, 4);
    assert_eq!(state.notifications[1].count, 1);

    // Coalescing a paused toast moves it to the end and resets paused = false.
    let first_id = state.notifications[0].id;
    assert!(state.set_notification_paused(first_id, true));
    assert!(state.notifications[0].paused);
    state.push_notification(
        NotificationLevel::Error,
        "Stream error",
        "API key is not configured",
    );
    assert_eq!(state.notifications.len(), 2);
    assert_eq!(state.notifications[1].id, first_id);
    assert_eq!(state.notifications[1].count, 5);
    assert!(
        !state.notifications[1].paused,
        "coalescing must reset paused so a reordered toast never stays stuck"
    );
}

#[test]
fn refresh_models_progress_toast_resolves_on_models_updated_and_on_error() {
    let mut state = ShaleUiState::default();
    let provider_cfg = state
        .providers
        .iter()
        .find(|p| p.kind == ProviderKind::OpenAi)
        .cloned()
        .expect("default providers include OpenAI");

    // Startup ModelsUpdated without an active refresh toast must NOT push a toast.
    let _ = state.apply_core_event(CoreEvent::ModelsUpdated {
        provider_id: Some(provider_cfg.id),
        provider: ProviderKind::OpenAi,
        models: Vec::new(),
    });
    assert!(state.notifications.is_empty());

    // Clicking Models pushes a keyed progress toast.
    let key = ShaleUiState::refresh_models_toast_key(provider_cfg.id);
    state.upsert_keyed_notification(
        key.clone(),
        NotificationLevel::Info,
        "Refreshing models",
        format!("Querying {} catalog", provider_cfg.display_name),
        Some(TOAST_PROGRESS_DURATION_MS),
    );
    assert_eq!(state.notifications.len(), 1);
    assert_eq!(state.notifications[0].title, "Refreshing models");

    // ModelsUpdated replaces the progress toast in place with a Success toast.
    let sample_models: Vec<ModelInfo> = (0..4)
        .map(|idx| ModelInfo {
            id: format!("model-{idx}"),
            display_name: format!("Model {idx}"),
            provider_kind: ProviderKind::OpenAi,
            context_window: 128_000,
            max_output_tokens: 4_096,
            supports_vision: Some(false),
            supports_tools: true,
            supports_reasoning: false,
            supports_image_output: false,
            pricing: None,
        })
        .collect();
    let _ = state.apply_core_event(CoreEvent::ModelsUpdated {
        provider_id: Some(provider_cfg.id),
        provider: ProviderKind::OpenAi,
        models: sample_models,
    });
    assert_eq!(state.notifications.len(), 1);
    assert_eq!(state.notifications[0].level, NotificationLevel::Success);
    assert_eq!(state.notifications[0].title, "Models refreshed");
    assert!(state.notifications[0].message.contains("4 models"));
    assert_eq!(state.notifications[0].key, None);
    assert_eq!(
        state.notifications[0].remaining_ms,
        Some(TOAST_INFO_DURATION_MS)
    );

    // Now test refresh failure replacing the progress toast cleanly.
    state.notifications.clear();
    state.upsert_keyed_notification(
        key,
        NotificationLevel::Info,
        "Refreshing models",
        format!("Querying {} catalog", provider_cfg.display_name),
        Some(TOAST_PROGRESS_DURATION_MS),
    );
    let _ = state.apply_core_event(CoreEvent::Notification {
        level: NotificationLevel::Warning,
        title: format!("{} Model Refresh Failed", provider_cfg.display_name),
        message: "HTTP 401 Unauthorized".into(),
    });
    assert_eq!(state.notifications.len(), 1);
    assert_eq!(state.notifications[0].level, NotificationLevel::Warning);
    assert_eq!(
        state.notifications[0].title,
        format!("{} Model Refresh Failed", provider_cfg.display_name)
    );
    assert_eq!(state.notifications[0].key, None);
}

#[test]
fn schema_changed_underneath_sets_restart_flag_and_keeps_sticky_error_toast() {
    let mut state = ShaleUiState::default();
    assert_eq!(state.schema_updated_restart_required, None);

    let _ = state.apply_core_event(CoreEvent::SchemaChangedUnderneath {
        found: 26,
        supported: 25,
    });
    assert_eq!(state.schema_updated_restart_required, Some((26, 25)));
    assert_eq!(state.notifications.len(), 1);
    assert_eq!(state.notifications[0].level, NotificationLevel::Error);
    assert_eq!(
        state.notifications[0].message,
        "Shale was updated, restart to continue."
    );
    assert_eq!(state.notifications[0].remaining_ms, None);

    for i in 0..5 {
        state.push_notification(NotificationLevel::Info, format!("Notice {i}"), "ok");
    }
    assert!(
        state
            .notifications
            .iter()
            .any(|t| t.message == "Shale was updated, restart to continue."),
        "sticky schema-updated toast must not be evicted by newer notifications"
    );
}
