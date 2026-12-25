use super::helpers::*;
use super::*;
use shale_core::{ProviderId, ToolRefusal};

#[gpui_kit::test]
fn cost_period_filter_7d_30d_all_updates_displayed_metrics(cx: &mut TestAppContext) {
    // Realistic database summaries corresponding to seeded messages at 2d ($2.50),
    // 15d (+$5.00 = $7.50), and 60d (+$10.00 = $17.50) ago — deliberately NOT
    // 0.29× or 1.75× multiples of 30d.
    let summary_for = |requests: u64, input_tokens: u64, cost_usd: f64| {
        CostSummary::from_breakdowns(vec![ModelCostBreakdown {
            provider_kind: ProviderKind::OpenAi,
            model_id: "gpt-5.4".into(),
            request_count: requests,
            unpriced_requests: 0,
            usage: TokenUsage {
                input_tokens,
                output_tokens: 0,
                reasoning_tokens: 0,
                cached_tokens: 0,
                cache_creation_tokens: 0,
                provider_cost_usd: None,
            },
            cost_usd,
        }])
    };
    let s_7d = summary_for(1, 1_000_000, 2.50);
    let s_30d = summary_for(2, 3_000_000, 7.50);
    let s_all = summary_for(3, 7_000_000, 17.50);

    let mut state = demo_showcase_state();
    state.mode = AppMode::Settings;
    state.settings_tab = SettingsTab::UsageCost;
    state.apply_core_event(CoreEvent::CostSummaryUpdated {
        period: CostPeriod::Last30Days,
        summary: s_30d.clone(),
        monthly_summary: Some(s_30d.clone()),
    });
    let (handle, view, commands) = mount_window(cx, state);

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        assert_eq!(view.read(cx).state().cost_period, CostPeriod::Last30Days);
        assert!(
            (view
                .read(cx)
                .state()
                .displayed_cost_summary()
                .total_cost_usd
                - 7.50)
                .abs()
                < 1e-9
        );
        assert!((view.read(cx).state().monthly_cost_summary().total_cost_usd - 7.50).abs() < 1e-9);
        let label_30d = window
            .find("cost-total-value")
            .label()
            .expect("30d label")
            .to_owned();
        assert!(
            label_30d.contains("$7.50"),
            "expected $7.50, got {label_30d}"
        );

        // Click 7d: must NOT show fabricated 0.29 * 7.50 = $2.18 before backend reply.
        window.click("cost-period-7d", cx);
        assert_eq!(view.read(cx).state().cost_period, CostPeriod::Last7Days);
        assert!(
            (view
                .read(cx)
                .state()
                .displayed_cost_summary()
                .total_cost_usd
                - 0.0)
                .abs()
                < 1e-9
        );
        // Sidebar "This month" meter must stay pinned to $7.50.
        assert!((view.read(cx).state().monthly_cost_summary().total_cost_usd - 7.50).abs() < 1e-9);

        // Backend responds with real 7d summary ($2.50) + monthly ($7.50).
        view.update(cx, |v, cx| {
            v.apply_core_event(
                CoreEvent::CostSummaryUpdated {
                    period: CostPeriod::Last7Days,
                    summary: s_7d.clone(),
                    monthly_summary: Some(s_30d.clone()),
                },
                window,
                cx,
            );
        });
        window.render_frame(cx);
        assert!(
            (view
                .read(cx)
                .state()
                .displayed_cost_summary()
                .total_cost_usd
                - 2.50)
                .abs()
                < 1e-9
        );
        assert!((view.read(cx).state().monthly_cost_summary().total_cost_usd - 7.50).abs() < 1e-9);
        let label_7d = window
            .find("cost-total-value")
            .label()
            .expect("7d label")
            .to_owned();
        assert!(label_7d.contains("$2.50"), "expected $2.50, got {label_7d}");

        // Click All: must NOT show fabricated 1.75 * 7.50 = $13.13 before backend reply.
        window.click("cost-period-All", cx);
        assert_eq!(view.read(cx).state().cost_period, CostPeriod::AllTime);
        assert!(
            (view
                .read(cx)
                .state()
                .displayed_cost_summary()
                .total_cost_usd
                - 0.0)
                .abs()
                < 1e-9
        );
        assert!((view.read(cx).state().monthly_cost_summary().total_cost_usd - 7.50).abs() < 1e-9);

        // Backend responds with real All-time summary ($17.50) + monthly ($7.50).
        view.update(cx, |v, cx| {
            v.apply_core_event(
                CoreEvent::CostSummaryUpdated {
                    period: CostPeriod::AllTime,
                    summary: s_all.clone(),
                    monthly_summary: Some(s_30d.clone()),
                },
                window,
                cx,
            );
        });
        window.render_frame(cx);
        assert!(
            (view
                .read(cx)
                .state()
                .displayed_cost_summary()
                .total_cost_usd
                - 17.50)
                .abs()
                < 1e-9
        );
        assert!((view.read(cx).state().monthly_cost_summary().total_cost_usd - 7.50).abs() < 1e-9);
        let label_all = window
            .find("cost-total-value")
            .label()
            .expect("All label")
            .to_owned();
        assert!(
            label_all.contains("$17.50"),
            "expected $17.50, got {label_all}"
        );

        // Click 30d again: immediately shows cached real 30d total ($7.50).
        window.click("cost-period-30d", cx);
        window.render_frame(cx);
        assert_eq!(view.read(cx).state().cost_period, CostPeriod::Last30Days);
        assert!(
            (view
                .read(cx)
                .state()
                .displayed_cost_summary()
                .total_cost_usd
                - 7.50)
                .abs()
                < 1e-9
        );
        assert!((view.read(cx).state().monthly_cost_summary().total_cost_usd - 7.50).abs() < 1e-9);
    })
    .unwrap();

    let cmds = commands.lock().unwrap();
    let requested_periods: Vec<CostPeriod> = cmds
        .iter()
        .filter_map(|c| match c {
            AppCommand::RequestCostSummary { period } => Some(*period),
            _ => None,
        })
        .collect();
    assert_eq!(
        requested_periods,
        vec![
            CostPeriod::Last7Days,
            CostPeriod::AllTime,
            CostPeriod::Last30Days
        ]
    );
}

/// The hint is far wider than a small window when it is laid out on one line.
#[gpui_kit::test]
fn issue_447_reasoning_tooltip_wraps_inside_a_narrow_window(cx: &mut TestAppContext) {
    let mut state = demo_showcase_state();
    state.inspector_collapsed = false;
    state.inspector_user_pinned_open = true;
    let window_width = 900.;
    let (handle, _view, _) = mount_window_with_size(cx, state, size(px(window_width), px(600.)));

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        window.hover("inspector-reasoning-label", cx);
    })
    .unwrap();
    cx.executor()
        .advance_clock(std::time::Duration::from_secs(1));
    cx.run_until_parked();
    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        let bounds =
            assert_in_horizontal_bounds(window, "text-tooltip", 0., window_width, "900 px window");
        assert!(bounds.size.width <= px(320.5), "{bounds:?}");
        assert!(bounds.size.height > px(30.), "must wrap: {bounds:?}");
    })
    .unwrap();
}

#[gpui_kit::test]
fn inspector_knowledge_actions_and_reasoning_effort_emit_commands(cx: &mut TestAppContext) {
    let mut state = demo_showcase_state();
    state.inspector_collapsed = false;
    let (handle, view, commands) = mount_window(cx, state);

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        assert!(window.try_find("shale-inspector").is_some());

        // Reasoning effort change persists preferences
        window.click("effort-High", cx);
        assert_eq!(
            view.read(cx).state().model_params.reasoning_effort,
            Some(shale_core::ReasoningEffort::High)
        );

        // Inspector Local Knowledge Reindex and Remove emit typed commands
        window.click("inspector-knowledge-reindex-0", cx);
        window.click("inspector-knowledge-remove-0", cx);
        window.click("delete-confirm-accept", cx);
        assert!(view.read(cx).state().knowledge_folders.is_empty());
    })
    .unwrap();

    let cmds = commands.lock().unwrap();
    assert!(cmds.iter().any(|c| matches!(
        c,
        AppCommand::SavePreferences { preferences, .. }
        if preferences.model_params.reasoning_effort == Some(shale_core::ReasoningEffort::High)
    )));
    assert!(
        cmds.iter()
            .any(|c| matches!(c, AppCommand::ReindexKnowledgeFolder { .. }))
    );
    assert!(
        cmds.iter()
            .any(|c| matches!(c, AppCommand::RemoveKnowledgeFolder { .. }))
    );
}

#[gpui_kit::test]
fn composer_explains_why_mcp_tools_are_not_sent(cx: &mut TestAppContext) {
    const CHIP: &str = "composer-tools-not-sent-chip";
    const INSPECTOR_NOTICE: &str = "inspector-tools-not-sent";
    let mut state = demo_showcase_state();
    state.inspector_collapsed = false;
    let active_model = state.active_model_id.clone();
    let tool_count = state.connected_mcp_tool_count();
    let provider_id = ProviderId::new();
    let lacks_tools = format!(
        "This model can't use tools; {tool_count} MCP tools are not sent. \
         If you updated the model, refresh the provider's models in Settings."
    );
    let (handle, view, commands) = mount_window(cx, state);

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        assert!(window.try_find(CHIP).is_none());

        // The toggle keeps the servers connected and only affects the request.
        window.click("inspector-send-tools-switch", cx);
        window.render_frame(cx);
        assert!(window.find(CHIP).visible());
        assert_eq!(
            view.read(cx).state().unsent_mcp_tools_notice(),
            Some(format!(
                "Tools are off; {tool_count} MCP tools are not sent"
            ))
        );
        assert_eq!(view.read(cx).state().connected_mcp_tool_count(), tool_count);
        window.click("inspector-send-tools-switch", cx);
        window.render_frame(cx);
        assert!(window.try_find(CHIP).is_none());

        view.update(cx, |view, cx| {
            for model in &mut view.state_mut().models {
                if model.id == active_model {
                    model.supports_tools = false;
                }
            }
            cx.notify();
        });
        window.render_frame(cx);
        assert!(window.find(CHIP).visible());
        assert_eq!(
            view.read(cx).state().unsent_mcp_tools_notice(),
            Some(lacks_tools.clone())
        );

        // After a refusal the model may be in no loaded list, for example after a restart.
        view.update(cx, |view, cx| {
            let state = view.state_mut();
            state.active_provider = ProviderKind::Ollama;
            state.active_provider_id = Some(provider_id);
            state.active_model_id = "unlisted-model".into();
            cx.notify();
        });
        window.render_frame(cx);
        assert!(window.try_find(CHIP).is_none());
        for (refused_by, shown) in [(ProviderId::new(), false), (provider_id, true)] {
            view.update(cx, |view, cx| {
                let _ = view
                    .state_mut()
                    .apply_core_event(CoreEvent::ToolRefusalsUpdated {
                        refusals: vec![ToolRefusal {
                            provider_id: refused_by,
                            provider: ProviderKind::Ollama,
                            model_id: "unlisted-model".into(),
                        }],
                    });
                cx.notify();
            });
            window.render_frame(cx);
            assert_eq!(window.try_find(CHIP).is_some(), shown);
            assert_eq!(window.try_find(INSPECTOR_NOTICE).is_some(), shown);
        }
        assert_eq!(
            view.read(cx).state().unsent_mcp_tools_notice(),
            Some(lacks_tools)
        );
    })
    .unwrap();

    let saved: Vec<bool> = commands
        .lock()
        .unwrap()
        .iter()
        .filter_map(|command| match command {
            AppCommand::SavePreferences { preferences, .. } => {
                Some(preferences.model_params.tools_enabled)
            }
            _ => None,
        })
        .collect();
    assert_eq!(saved, [false, true]);
}

#[gpui_kit::test]
fn issue_122_inspector_session_usage_prices_per_turn_across_model_switches(
    cx: &mut TestAppContext,
) {
    let mut state = shale_ui::ShaleUiState::default();
    state.inspector_collapsed = false;
    state.active_provider = ProviderKind::Anthropic;
    state.active_model_id = "claude-sonnet-4-6".into();

    // Build a multi-model conversation: Anthropic Sonnet + OpenAI GPT-4.1 + Ollama local.
    let conv = shale_core::Conversation::new("Multi-model session");
    let conv_id = conv.id;
    let mut tree = shale_core::ConversationTree::new(conv);

    let u1 = tree
        .insert_message(Message::user(conv_id, None, "First turn"))
        .unwrap();
    let sonnet_usage = shale_core::TokenUsage {
        input_tokens: 100_000,
        output_tokens: 20_000,
        reasoning_tokens: 0,
        cached_tokens: 0,
        cache_creation_tokens: 0,
        provider_cost_usd: None,
    };
    let mut a1 = Message::assistant(
        conv_id,
        Some(u1),
        ProviderKind::Anthropic,
        "claude-sonnet-4-6",
        "Sonnet reply",
        MessageStatus::Complete,
    );
    a1.usage = Some(sonnet_usage);
    let a1_id = tree.insert_message(a1).unwrap();

    let u2 = tree
        .insert_message(Message::user(conv_id, Some(a1_id), "Second turn"))
        .unwrap();
    let gpt_usage = shale_core::TokenUsage {
        input_tokens: 100_000,
        output_tokens: 50_000,
        reasoning_tokens: 0,
        cached_tokens: 0,
        cache_creation_tokens: 0,
        provider_cost_usd: None,
    };
    let mut a2 = Message::assistant(
        conv_id,
        Some(u2),
        ProviderKind::OpenAi,
        "gpt-4.1",
        "GPT-4.1 reply",
        MessageStatus::Complete,
    );
    a2.usage = Some(gpt_usage);
    let a2_id = tree.insert_message(a2).unwrap();

    let u3 = tree
        .insert_message(Message::user(conv_id, Some(a2_id), "Local turn"))
        .unwrap();
    let local_usage = shale_core::TokenUsage {
        input_tokens: 80_000,
        output_tokens: 15_000,
        reasoning_tokens: 0,
        cached_tokens: 0,
        cache_creation_tokens: 0,
        provider_cost_usd: None,
    };
    let mut a3 = Message::assistant(
        conv_id,
        Some(u3),
        ProviderKind::Ollama,
        "qwen4:35b-a3b",
        "Local reply",
        MessageStatus::Complete,
    );
    a3.usage = Some(local_usage);
    tree.insert_message(a3).unwrap();

    let expected_cost = shale_core::estimate_cost_for_model(
        ProviderKind::Anthropic,
        "claude-sonnet-4-6",
        &sonnet_usage,
    )
    .unwrap()
        + shale_core::estimate_cost_for_model(ProviderKind::OpenAi, "gpt-4.1", &gpt_usage).unwrap();
    let expected_aria = format!(
        "Session cost {}",
        shale_ui::theme::format_usd(expected_cost)
    );

    state.active_tree = Some(tree);
    state.inspector_collapsed = false;

    let (handle, view, _commands) = mount_window(cx, state);

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        assert!(window.try_find("shale-inspector").is_some());

        // Initial render with Anthropic selected shows the true per-turn summed cost.
        assert_eq!(
            window.find("inspector-session-cost").label(),
            Some(expected_aria.as_str())
        );

        // Switching models through the composer model picker popover must leave historical
        // session cost unchanged on every switch.
        let initial_model = view.read(cx).state().active_model_id.clone();
        let search_input = view.read(cx).model_picker_input().clone();
        let mut saw_different_model = false;
        for query in ["gpt-4.1", "gemini", "claude"] {
            window.click("composer-model-picker", cx);
            window.render_frame(cx);
            assert!(window.try_find("model-picker-popover").is_some());
            search_input.update(cx, |s, cx| s.set_value(query, window, cx));
            window.render_frame(cx);
            window.press("enter", cx);
            window.render_frame(cx);
            if view.read(cx).state().active_model_id != initial_model {
                saw_different_model = true;
            }
            assert_eq!(
                window.find("inspector-session-cost").label(),
                Some(expected_aria.as_str()),
                "switching active model to {} must not alter historical session cost",
                view.read(cx).state().active_model_id
            );
        }
        assert!(
            saw_different_model,
            "selecting from composer-model-picker should switch the active model"
        );

        // Explicitly switching the active composer model to a local Ollama model must
        // NOT collapse historical Sonnet + GPT-4.1 session cost to $0.00.
        view.update(cx, |v, cx| {
            v.state_mut().active_provider = ProviderKind::Ollama;
            v.state_mut().active_model_id = "qwen4:35b-a3b".into();
            cx.notify();
        });
        window.render_frame(cx);
        assert_eq!(
            window.find("inspector-session-cost").label(),
            Some(expected_aria.as_str())
        );
    })
    .unwrap();
}

/// Issue #657: days, provider subtotals, unknown cost, the text form, and the CSV button.
#[gpui_kit::test]
fn usage_by_day_shows_chart_table_subtotals_and_unknown_cost(cx: &mut TestAppContext) {
    use shale_core::usage_by_day::{DailyUsageRow, UsageByDay, UsageTotals};

    let row = |date: &str, provider_kind, model_id: &str, cost_usd| DailyUsageRow {
        date: date.parse().unwrap(),
        provider_kind,
        model_id: model_id.into(),
        totals: UsageTotals::of_requests(
            2,
            TokenUsage {
                input_tokens: 500,
                ..TokenUsage::default()
            },
            cost_usd,
        ),
    };
    let rows = [
        row("2026-12-22", ProviderKind::OpenAi, "gpt-5.4", Some(2.5)),
        row("2026-12-23", ProviderKind::Anthropic, "unlisted", None),
        row("2026-12-24", ProviderKind::OpenAi, "gpt-4o", Some(1.0)),
    ];
    let usage = UsageByDay::from_rows(&rows, None, "2026-12-24".parse().unwrap());
    let mut state = demo_showcase_state();
    state.mode = AppMode::Settings;
    state.settings_tab = SettingsTab::UsageCost;
    state.apply_core_event(CoreEvent::CostSummaryUpdated {
        period: CostPeriod::Last30Days,
        summary: CostSummary::from_daily_rows(&rows),
        monthly_summary: None,
    });
    state.apply_core_event(CoreEvent::UsageByDayUpdated {
        period: CostPeriod::Last30Days,
        usage,
    });
    let (handle, view, commands) = mount_window(cx, state);

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        macro_rules! label {
            ($id:expr) => {
                window.find($id).label().expect($id).to_owned()
            };
        }
        let total = label!("cost-total-value");
        assert!(total.contains("≥ $3.50"), "{total}");
        // Four of the six requests have a price.
        assert!(label!("cost-avg-value").contains("$0.88"));
        let chart = label!("usage-chart");
        assert!(chart.contains("at least $3.50"), "{chart}");
        assert!(chart.contains("Highest: Tue, Dec 22, 2026"), "{chart}");
        assert!(window.try_find("usage-unknown-cost-note").is_some());

        let openai = label!("usage-provider-OpenAI");
        assert!(openai.contains("$3.50, 4 requests, 2 models"), "{openai}");
        let anthropic = label!("usage-provider-Anthropic");
        assert!(anthropic.contains("Unknown"), "{anthropic}");

        assert!(window.try_find("usage-table").is_none());
        window.click("usage-table-toggle", cx);
        window.render_frame(cx);
        assert_eq!(
            label!("usage-row-2026-12-23"),
            "Wed, Dec 23, 2026: unknown cost, 2 requests, 500 tokens. Anthropic unknown cost."
        );
        window.click("usage-export-csv", cx);
        window.click("usage-table-toggle", cx);
        window.render_frame(cx);
        assert!(window.try_find("usage-table").is_none());

        // Provider rows hide and show their models.
        assert!(window.try_find("usage-model-OpenAI-gpt-4o").is_some());
        view.update(cx, |v, cx| {
            v.state_mut()
                .collapsed_usage_providers
                .insert(ProviderKind::OpenAi);
            cx.notify();
        });
        window.render_frame(cx);
        assert!(window.try_find("usage-model-OpenAI-gpt-4o").is_none());
        assert!(window.try_find("usage-model-Anthropic-unlisted").is_some());
    })
    .unwrap();

    assert!(commands.lock().unwrap().iter().any(|command| matches!(
        command,
        AppCommand::ExportUsageCsv {
            period: CostPeriod::Last30Days
        }
    )));
}

/// Review of #881: every window has its own period, so one that has no chart must ask for it,
/// and a failed query must end in a message with a way to try again.
#[gpui_kit::test]
fn usage_page_asks_for_a_missing_chart_and_offers_a_retry_after_a_failure(cx: &mut TestAppContext) {
    use shale_core::usage_by_day::UsageByDay;

    let mut state = demo_showcase_state();
    state.mode = AppMode::Chat;
    state.settings_tab = SettingsTab::UsageCost;
    state.usage_charts.clear();
    let (handle, view, commands) = mount_window(cx, state);
    let requested = || -> Vec<CostPeriod> {
        let commands = commands.lock().unwrap();
        let periods = commands.iter().filter_map(|command| match command {
            AppCommand::RequestCostSummary { period } => Some(*period),
            _ => None,
        });
        periods.collect()
    };
    let days = |period| CoreEvent::UsageByDayUpdated {
        period,
        usage: UsageByDay::from_rows(&[], None, "2026-12-24".parse().unwrap()),
    };

    cx.update_window(handle.into(), |_, window, cx| {
        macro_rules! apply {
            ($event:expr) => {
                view.update(cx, |v, cx| v.apply_core_event($event, window, cx));
                window.render_frame(cx);
            };
        }
        window.render_frame(cx);
        assert!(requested().is_empty(), "the page is not open");

        // Opening the page asks once, not on every frame.
        view.update(cx, |v, cx| {
            v.state_mut().mode = AppMode::Settings;
            cx.notify();
        });
        window.render_frame(cx);
        window.render_frame(cx);
        assert_eq!(requested(), [CostPeriod::Last30Days]);

        // The answer for another window is not the one this window waits for.
        apply!(days(CostPeriod::Last7Days));
        assert_eq!(requested().len(), 2);

        apply!(CoreEvent::UsageByDayFailed {
            period: CostPeriod::Last30Days
        });
        assert!(window.try_find("usage-failure").is_some());
        apply!(days(CostPeriod::Last7Days));
        assert_eq!(requested().len(), 2, "a failure must not repeat by itself");

        window.click("usage-retry", cx);
        window.render_frame(cx);
        assert_eq!(requested().len(), 3);
        assert!(window.try_find("usage-failure").is_none());

        // The page stays quiet once its chart is there, whatever other windows ask for.
        apply!(days(CostPeriod::Last30Days));
        apply!(days(CostPeriod::AllTime));
        assert_eq!(requested(), [CostPeriod::Last30Days; 3]);

        // Totals of another window's period leave the chart of the month alone.
        apply!(days(CostPeriod::ThisMonth));
        apply!(CoreEvent::CostSummaryUpdated {
            period: CostPeriod::Last7Days,
            summary: CostSummary::default(),
            monthly_summary: Some(CostSummary::default()),
        });
        let charts = &view.read(cx).state().usage_charts;
        assert!(charts.contains_key(&CostPeriod::ThisMonth));
    })
    .unwrap();
}

/// Review of #881: in the smallest window, one line had no room for the providers, so their
/// text broke after every character.
#[gpui_kit::test]
fn usage_table_rows_stay_short_in_the_smallest_window(cx: &mut TestAppContext) {
    use shale_core::usage_by_day::{DailyUsageRow, UsageByDay, UsageTotals};

    let rows: Vec<DailyUsageRow> = [ProviderKind::OpenAi, ProviderKind::Anthropic]
        .into_iter()
        .map(|provider_kind| DailyUsageRow {
            date: "2026-12-24".parse().unwrap(),
            provider_kind,
            model_id: "model".into(),
            totals: UsageTotals::of_requests(2, TokenUsage::default(), Some(2.5)),
        })
        .collect();
    let mut state = demo_showcase_state();
    state.mode = AppMode::Settings;
    state.settings_tab = SettingsTab::UsageCost;
    state.sidebar_collapsed = false;
    state.usage_table_open = true;
    state.apply_core_event(CoreEvent::UsageByDayUpdated {
        period: CostPeriod::Last30Days,
        usage: UsageByDay::from_rows(&rows, None, "2026-12-24".parse().unwrap()),
    });
    let (handle, _view, _commands) = mount_window_with_size(
        cx,
        state,
        gpui_kit::size(gpui_kit::px(900.), gpui_kit::px(600.)),
    );
    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        let row = window.find("usage-row-2026-12-24").bounds();
        // Two lines of text, or three if the second one wraps.
        assert!(row.size.height < gpui_kit::px(80.), "{row:?}");
    })
    .unwrap();
}

#[gpui_kit::test]
fn inspector_per_message_selection_request_tab_copy_and_legacy_fallback(cx: &mut TestAppContext) {
    use chrono::Utc;
    use serde_json::json;
    use shale_core::{
        Conversation, ConversationTree, Message, MessageRequestSnapshot, MessageStatus,
        ModelParams, RequestMessageSnapshot, RequestRoundSnapshot, RequestToolSnapshot,
        ResponseLatency, Role,
    };

    let conv = Conversation::new("Inspector QA");
    let conv_id = conv.id;
    let mut tree = ConversationTree::new(conv);
    let u1 = tree
        .insert_message(Message::user(conv_id, None, "First question"))
        .unwrap();
    let mut m1 = Message::assistant(
        conv_id,
        Some(u1),
        ProviderKind::OpenAi,
        "gpt-5.4",
        "First reply",
        MessageStatus::Complete,
    );
    m1.usage = Some(TokenUsage {
        input_tokens: 120,
        output_tokens: 40,
        reasoning_tokens: 0,
        cached_tokens: 20,
        cache_creation_tokens: 0,
        provider_cost_usd: Some(0.0125),
    });
    m1.latency = Some(ResponseLatency::from_metrics(150, 950, 40));
    let m1_id = tree.insert_message(m1).unwrap();

    let u2 = tree
        .insert_message(Message::user(conv_id, Some(m1_id), "Second question"))
        .unwrap();
    let mut m2 = Message::assistant(
        conv_id,
        Some(u2),
        ProviderKind::Anthropic,
        "claude-sonnet-4-6",
        "Second reply",
        MessageStatus::Complete,
    );
    m2.usage = Some(TokenUsage {
        input_tokens: 500,
        output_tokens: 100,
        reasoning_tokens: 0,
        cached_tokens: 100,
        cache_creation_tokens: 0,
        provider_cost_usd: Some(0.05),
    });
    m2.latency = Some(ResponseLatency::from_metrics(300, 2100, 100));
    let m2_id = tree.insert_message(m2).unwrap();

    let mut state = demo_showcase_state();
    state.inspector_collapsed = false;
    state.inspector_user_pinned_open = true;
    state.apply_core_event(CoreEvent::ConversationLoaded {
        tree: Box::new(tree),
    });
    let (handle, view, commands) = mount_window(cx, state);

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        // Switch to the Message tab; defaults to the latest assistant message (m2: $0.05, 300 ms TTFT, 2.10 s total).
        window.click("inspector-tab-message", cx);
        window.render_frame(cx);
        let latest_cost = window
            .find("inspector-selected-cost")
            .label()
            .unwrap()
            .to_owned();
        assert!(latest_cost.contains("$0.05"), "{latest_cost}");
        assert!(
            window
                .find("inspector-selected-ttft")
                .label()
                .unwrap()
                .contains("300 ms")
        );
        assert!(
            window
                .find("inspector-selected-latency")
                .label()
                .unwrap()
                .contains("2.10 s")
        );

        // Selecting the earlier message updates Inspector metrics to m1 ($0.01, 150 ms, 950 ms).
        window.click("msg-telemetry-1", cx);
        window.render_frame(cx);
        assert_eq!(view.read(cx).state().inspected_message_id, Some(m1_id));
        let m1_cost = window
            .find("inspector-selected-cost")
            .label()
            .unwrap()
            .to_owned();
        assert!(m1_cost.contains("$0.01"), "{m1_cost}");
        assert!(
            window
                .find("inspector-selected-ttft")
                .label()
                .unwrap()
                .contains("150 ms")
        );
        assert!(
            window
                .find("inspector-selected-latency")
                .label()
                .unwrap()
                .contains("950 ms")
        );

        // Switching to Request tab emits LoadMessageRequest and shows loading state.
        window.click("inspector-tab-request", cx);
        window.render_frame(cx);
        assert!(window.try_find("inspector-request-loading").is_some());

        // Deliver a snapshot containing a raw secret; UI and Copy must redact it.
        let snapshot = MessageRequestSnapshot {
            provider: ProviderKind::OpenAi,
            model: "gpt-5.4".into(),
            params: ModelParams {
                temperature: Some(0.4),
                system_prompt: Some("You are terse. sk-proj-abcdefghijklmnop1234".into()),
                ..ModelParams::default()
            },
            system_prompt: Some("You are terse. sk-proj-abcdefghijklmnop1234".into()),
            native_web_search: false,
            supports_vision: true,
            image_output: Some(false),
            discovered_max_output_tokens: Some(4096),
            num_ctx: None,
            tools_rejected: false,
            captured_at: Utc::now(),
            rounds: vec![RequestRoundSnapshot {
                round_index: 0,
                messages: vec![RequestMessageSnapshot {
                    role: Role::User,
                    content: "RAG context + Authorization: Bearer my-live-token-888".into(),
                    reasoning: None,
                    attachments: Vec::new(),
                    tool_calls: Vec::new(),
                    truncated: false,
                }],
                omitted_messages: 0,
                tools: vec![RequestToolSnapshot {
                    wire_name: "docs__lookup".into(),
                    server_id: "docs".into(),
                    name: "lookup".into(),
                    description: "Search docs".into(),
                    input_schema: json!({"type": "object", "properties": {"q": {"type": "string"}}}),
                    truncated: false,
                }],
                omitted_tools: 0,
                replay_state_entries: 0,
                truncated: false,
            }],
            omitted_rounds: 0,
            truncated: false,
        };
        let win_id = view.read(cx).state().window_id;
        let seq_m1 = view.read(cx).state().inspected_request_seq;
        // Stale reply with an outdated request_seq must be ignored.
        view.update(cx, |v, cx| {
            v.apply_core_event(
                CoreEvent::MessageRequestLoaded {
                    window_id: win_id,
                    request_seq: seq_m1.wrapping_sub(1),
                    conversation_id: conv_id,
                    message_id: m1_id,
                    snapshot: None,
                },
                window,
                cx,
            );
        });
        window.render_frame(cx);
        assert!(window.try_find("inspector-request-loading").is_some());

        view.update(cx, |v, cx| {
            v.apply_core_event(
                CoreEvent::MessageRequestLoaded {
                    window_id: win_id,
                    request_seq: seq_m1,
                    conversation_id: conv_id,
                    message_id: m1_id,
                    snapshot: Some(Box::new(snapshot)),
                },
                window,
                cx,
            );
        });
        window.render_frame(cx);
        assert!(window.try_find("inspector-request-params").is_some());
        assert!(window.try_find("inspector-request-system-prompt").is_some());
        assert!(window.try_find("inspector-request-messages").is_some());
        assert!(window.try_find("inspector-request-tools").is_some());

        // Formatted view state must store a freshly sanitized snapshot (defense-in-depth).
        let stored_snap = view
            .read(cx)
            .state()
            .inspected_request_state
            .loaded_for(m1_id)
            .flatten()
            .expect("loaded snapshot");
        let formatted_sys = stored_snap.system_prompt.as_deref().unwrap_or("");
        assert!(!formatted_sys.contains("sk-proj-abcdefghijklmnop1234"));
        assert!(formatted_sys.contains("[REDACTED"));
        let formatted_msg = &stored_snap.rounds[0].messages[0].content;
        assert!(!formatted_msg.contains("my-live-token-888"));
        assert!(formatted_msg.contains("[REDACTED"));

        // Toggle JSON mode and copy redacted payload to clipboard.
        window.click("inspector-request-mode-json", cx);
        window.render_frame(cx);
        assert!(window.try_find("inspector-request-raw-json").is_some());
        window.click("inspector-request-copy-btn", cx);
        window.render_frame(cx);
        let copied = cx
            .read_from_clipboard()
            .and_then(|item| item.text())
            .expect("copied request json");
        assert!(copied.contains("docs__lookup"), "{copied}");
        assert!(!copied.contains("sk-proj-abcdefghijklmnop1234"), "{copied}");
        assert!(!copied.contains("my-live-token-888"), "{copied}");
        assert!(copied.contains("[REDACTED"), "{copied}");

        // Follow latest returns to m2, which falls back gracefully when snapshot is None.
        window.click("inspector-request-follow-latest-btn", cx);
        window.render_frame(cx);
        assert_eq!(view.read(cx).state().effective_inspected_message_id(), Some(m2_id));
        let seq_m2 = view.read(cx).state().inspected_request_seq;
        view.update(cx, |v, cx| {
            v.apply_core_event(
                CoreEvent::MessageRequestLoaded {
                    window_id: win_id,
                    request_seq: seq_m2,
                    conversation_id: conv_id,
                    message_id: m2_id,
                    snapshot: None,
                },
                window,
                cx,
            );
        });
        window.render_frame(cx);
        assert!(window.try_find("inspector-request-unavailable").is_some());

        // Verify msg-telemetry-1 keeps Button role instead of being overwritten by Label.
        assert_eq!(
            window.find("msg-telemetry-1").role(),
            Some(gpui_kit::Role::Button)
        );

        // Keyboard ArrowRight wraps from Request tab to Overview tab.
        tab_to("inspector-tab-request", window, cx);
        window.press("right", cx);
        window.render_frame(cx);
        assert_eq!(
            view.read(cx).state().inspector_tab,
            shale_ui::state::InspectorTab::Overview
        );
        assert_eq!(window.find("inspector-tab-overview").focused(), Some(true));

        // Deleting m2 drops its loaded slot and refreshes to m1.
        view.update(cx, |v, cx| {
            v.apply_core_event(
                CoreEvent::MessageDeleted {
                    conversation_id: conv_id,
                    message_id: m2_id,
                    active_leaf: Some(m1_id),
                },
                window,
                cx,
            );
        });
        window.render_frame(cx);
        assert_eq!(
            view.read(cx).state().inspected_request_state.message_id(),
            None
        );
        assert_eq!(
            view.read(cx).state().effective_inspected_message_id(),
            Some(m1_id)
        );
    })
    .unwrap();

    let cmds = commands.lock().unwrap();
    let loaded_ids: Vec<shale_core::MessageId> = cmds
        .iter()
        .filter_map(|c| match c {
            AppCommand::LoadMessageRequest { message_id, .. } => Some(*message_id),
            _ => None,
        })
        .collect();
    assert_eq!(loaded_ids, vec![m1_id, m2_id]);
}

#[gpui_kit::test]
fn branch_switch_and_select_branch_node_refresh_request_tab(cx: &mut TestAppContext) {
    use shale_core::{Conversation, ConversationTree, Message, MessageStatus};

    let conv = Conversation::new("Branch Request Refresh");
    let conv_id = conv.id;
    let mut tree = ConversationTree::new(conv);
    let u1 = tree
        .insert_message(Message::user(conv_id, None, "First prompt"))
        .unwrap();
    let m1_id = tree
        .insert_message(Message::assistant(
            conv_id,
            Some(u1),
            ProviderKind::OpenAi,
            "gpt-5.4",
            "First reply",
            MessageStatus::Complete,
        ))
        .unwrap();
    let u2 = tree
        .edit_and_branch(u1, "Edited prompt".into(), Vec::new())
        .unwrap();
    let m2_id = tree
        .insert_message(Message::assistant(
            conv_id,
            Some(u2),
            ProviderKind::OpenAi,
            "gpt-5.4",
            "Second reply",
            MessageStatus::Complete,
        ))
        .unwrap();

    let mut state = demo_showcase_state();
    state.inspector_collapsed = false;
    state.inspector_user_pinned_open = true;
    state.apply_core_event(CoreEvent::ConversationLoaded {
        tree: Box::new(tree),
    });
    let m2_row = state
        .cached_branch_map()
        .0
        .iter()
        .position(|row| row.message_id == m2_id)
        .expect("m2 in branch map");
    let (handle, view, commands) = mount_window(cx, state);

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        assert_eq!(
            view.read(cx).state().effective_inspected_message_id(),
            Some(m2_id)
        );

        // Open the Request tab on branch 2 (m2) and move to a non-zero round.
        window.click("inspector-tab-request", cx);
        window.render_frame(cx);
        view.update(cx, |v, cx| {
            v.state.inspected_request_round = 1;
            cx.notify();
        });

        // Switch to branch 1 (m1) via branch-prev (switch_branch): must rebuild once,
        // reset round to 0, and request m1's snapshot immediately.
        let rebuilds_before_prev = view.read(cx).state().active_path_cache_rebuilds();
        window.click("branch-prev", cx);
        window.render_frame(cx);
        assert_eq!(
            view.read(cx).state().active_path_cache_rebuilds(),
            rebuilds_before_prev + 1
        );
        assert_eq!(
            view.read(cx).state().effective_inspected_message_id(),
            Some(m1_id)
        );
        assert_eq!(view.read(cx).state().inspected_request_round, 0);

        // Move to a non-zero round on m1, switch back to Overview to click branch-map-node
        // (select_branch_node), and verify single rebuild, round reset, and Request refresh.
        view.update(cx, |v, cx| {
            v.state.inspected_request_round = 2;
            cx.notify();
        });
        window.click("inspector-tab-overview", cx);
        window.render_frame(cx);
        window.scroll(
            "shale-inspector",
            gpui_kit::ScrollDelta::Pixels(gpui_kit::point(gpui_kit::px(0.), gpui_kit::px(-5_000.))),
            cx,
        );
        let rebuilds_before_select = view.read(cx).state().active_path_cache_rebuilds();
        window.click(("branch-map-node", m2_row), cx);
        window.render_frame(cx);
        assert_eq!(
            view.read(cx).state().active_path_cache_rebuilds(),
            rebuilds_before_select + 1
        );
        assert_eq!(
            view.read(cx).state().effective_inspected_message_id(),
            Some(m2_id)
        );
        assert_eq!(view.read(cx).state().inspected_request_round, 0);
        window.click("inspector-tab-request", cx);
        window.render_frame(cx);
    })
    .unwrap();

    let cmds = commands.lock().unwrap();
    let loaded_ids: Vec<shale_core::MessageId> = cmds
        .iter()
        .filter_map(|c| match c {
            AppCommand::LoadMessageRequest { message_id, .. } => Some(*message_id),
            _ => None,
        })
        .collect();
    assert_eq!(loaded_ids, vec![m2_id, m1_id, m2_id]);
}
