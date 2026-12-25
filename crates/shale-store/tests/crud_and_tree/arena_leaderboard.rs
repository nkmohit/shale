use super::*;
use shale_core::ARENA_INITIAL_ELO;

fn make_col(
    provider: ProviderKind,
    model_id: &str,
    status: MessageStatus,
    ttft_ms: Option<u64>,
    cost_usd: Option<f64>,
) -> ArenaColumn {
    let mut col = ArenaColumn::new(provider, model_id, ModelParams::default());
    col.status = status;
    col.content = "Response text".into();
    col.latency = ttft_ms.map(|ms| ResponseLatency {
        ttft_ms: ms,
        total_ms: ms + 1_000,
        tokens_per_sec: 40.0,
    });
    col.cost_usd = cost_usd;
    col
}

fn save_session(
    store: &Store,
    prompt: &str,
    created_at: chrono::DateTime<Utc>,
    columns: Vec<ArenaColumn>,
    winner: Option<usize>,
) -> ArenaSession {
    let mut session = ArenaSession::new(prompt, columns).unwrap();
    session.created_at = created_at;
    session.winner = winner;
    store.save_arena_session(&session).unwrap();
    session
}

#[test]
fn leaderboard_empty_and_unvoted_only_sessions_stay_empty() {
    let store = mem_store();
    let empty = store.arena_leaderboard().unwrap();
    assert_eq!(empty.total_voted_sessions, 0);
    assert_eq!(empty.unvoted_sessions, 0);
    assert_eq!(empty.skipped_sessions, 0);
    assert!(empty.standings.is_empty());
    assert!(empty.head_to_head.is_empty());

    let base = Utc.with_ymd_and_hms(2026, 6, 1, 12, 0, 0).unwrap();
    save_session(
        &store,
        "Unvoted 1",
        base,
        vec![
            make_col(
                ProviderKind::OpenAi,
                "gpt-4.1",
                MessageStatus::Complete,
                Some(120),
                Some(0.01),
            ),
            make_col(
                ProviderKind::Anthropic,
                "claude-sonnet-4",
                MessageStatus::Complete,
                Some(200),
                Some(0.02),
            ),
        ],
        None,
    );
    save_session(
        &store,
        "Unvoted 2",
        base + Duration::minutes(1),
        vec![
            make_col(
                ProviderKind::OpenAi,
                "gpt-4.1",
                MessageStatus::Complete,
                Some(500),
                Some(0.05),
            ),
            make_col(
                ProviderKind::Google,
                "gemini-2.5-pro",
                MessageStatus::Complete,
                Some(300),
                Some(0.03),
            ),
        ],
        None,
    );

    let lb = store.arena_leaderboard().unwrap();
    assert_eq!(lb.total_voted_sessions, 0);
    assert_eq!(lb.unvoted_sessions, 2);
    assert_eq!(lb.skipped_sessions, 0);
    assert!(lb.standings.is_empty());
    assert!(lb.head_to_head.is_empty());
}

#[test]
fn leaderboard_aggregates_multiple_sessions_excludes_unvoted_and_removes_deleted() {
    let store = mem_store();
    let base = Utc.with_ymd_and_hms(2026, 6, 1, 12, 0, 0).unwrap();

    // Session 1: OpenAI beats Anthropic.
    let s1 = save_session(
        &store,
        "S1",
        base,
        vec![
            make_col(
                ProviderKind::OpenAi,
                "gpt-4.1",
                MessageStatus::Complete,
                Some(100),
                Some(0.01),
            ),
            make_col(
                ProviderKind::Anthropic,
                "claude-sonnet-4",
                MessageStatus::Complete,
                Some(200),
                Some(0.02),
            ),
        ],
        Some(0),
    );
    // Session 2: 3-way where OpenAI beats Anthropic and Google.
    let s2 = save_session(
        &store,
        "S2",
        base + Duration::minutes(1),
        vec![
            make_col(
                ProviderKind::OpenAi,
                "gpt-4.1",
                MessageStatus::Complete,
                Some(300),
                Some(0.03),
            ),
            make_col(
                ProviderKind::Anthropic,
                "claude-sonnet-4",
                MessageStatus::Complete,
                Some(400),
                Some(0.04),
            ),
            make_col(
                ProviderKind::Google,
                "gemini-2.5-pro",
                MessageStatus::Complete,
                Some(150),
                Some(0.005),
            ),
        ],
        Some(0),
    );
    // Session 3: Unvoted (must not affect standings or averages).
    save_session(
        &store,
        "Unvoted",
        base + Duration::minutes(2),
        vec![
            make_col(
                ProviderKind::OpenAi,
                "gpt-4.1",
                MessageStatus::Complete,
                Some(9_999),
                Some(9.99),
            ),
            make_col(
                ProviderKind::Google,
                "gemini-2.5-pro",
                MessageStatus::Complete,
                Some(9_999),
                Some(9.99),
            ),
        ],
        None,
    );

    let lb = store.arena_leaderboard().unwrap();
    assert_eq!(lb.total_voted_sessions, 2);
    assert_eq!(lb.unvoted_sessions, 1);
    assert_eq!(lb.skipped_sessions, 0);
    assert_eq!(lb.standings.len(), 3);

    let top = &lb.standings[0];
    assert_eq!(top.provider_kind, ProviderKind::OpenAi);
    assert_eq!(top.model_id, "gpt-4.1");
    assert_eq!((top.wins, top.losses, top.matchups), (2, 0, 2));
    assert!((top.win_rate - 1.0).abs() < 1e-12);
    assert!(top.elo > ARENA_INITIAL_ELO);
    assert_eq!(top.avg_ttft_ms, Some(200.0));
    assert!((top.avg_cost_usd.unwrap() - 0.02).abs() < 1e-12);

    let claude = lb
        .standings
        .iter()
        .find(|s| s.model_id == "claude-sonnet-4")
        .unwrap();
    assert_eq!((claude.wins, claude.losses, claude.matchups), (0, 2, 2));
    assert_eq!(claude.avg_ttft_ms, Some(300.0));
    assert!((claude.avg_cost_usd.unwrap() - 0.03).abs() < 1e-12);

    let gemini = lb
        .standings
        .iter()
        .find(|s| s.model_id == "gemini-2.5-pro")
        .unwrap();
    assert_eq!((gemini.wins, gemini.losses, gemini.matchups), (0, 1, 1));
    assert_eq!(gemini.avg_ttft_ms, Some(150.0));

    // Head-to-head: OpenAI vs Anthropic appears twice, OpenAI vs Google once.
    assert_eq!(lb.head_to_head.len(), 2);
    assert_eq!(lb.head_to_head[0].provider_a, ProviderKind::OpenAi);
    assert_eq!(lb.head_to_head[0].provider_b, ProviderKind::Anthropic);
    assert_eq!(
        (lb.head_to_head[0].wins_a, lb.head_to_head[0].wins_b),
        (2, 0)
    );
    assert_eq!(lb.head_to_head[1].provider_b, ProviderKind::Google);
    assert_eq!(
        (lb.head_to_head[1].wins_a, lb.head_to_head[1].wins_b),
        (1, 0)
    );

    // Deleting session 2 removes Google completely and updates OpenAI / Anthropic stats.
    assert!(store.delete_arena_session(s2.id).unwrap());
    let after_del = store.arena_leaderboard().unwrap();
    assert_eq!(after_del.total_voted_sessions, 1);
    assert_eq!(after_del.unvoted_sessions, 1);
    assert_eq!(after_del.standings.len(), 2);
    assert_eq!(after_del.standings[0].avg_ttft_ms, Some(100.0));
    assert_eq!(after_del.head_to_head.len(), 1);
    assert_eq!(after_del.head_to_head[0].total(), 1);

    // Deleting session 1 returns to empty standings.
    assert!(store.delete_arena_session(s1.id).unwrap());
    let cleared = store.arena_leaderboard().unwrap();
    assert_eq!(cleared.total_voted_sessions, 0);
    assert_eq!(cleared.unvoted_sessions, 1);
    assert!(cleared.standings.is_empty());
}

#[test]
fn leaderboard_skips_failed_invalid_corrupt_and_self_play_sessions() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("leaderboard.db");
    let store = Store::open(&db_path, Arc::new(MemorySecretStore::new())).unwrap();
    let base = Utc.with_ymd_and_hms(2026, 6, 1, 12, 0, 0).unwrap();

    // Failed only opponent -> skipped.
    save_session(
        &store,
        "Only opponent errored",
        base,
        vec![
            make_col(
                ProviderKind::OpenAi,
                "gpt-4.1",
                MessageStatus::Complete,
                Some(100),
                Some(0.01),
            ),
            make_col(
                ProviderKind::Anthropic,
                "claude-sonnet-4",
                MessageStatus::Error("timeout".into()),
                Some(999),
                Some(0.5),
            ),
        ],
        Some(0),
    );
    // Errored winner -> skipped.
    save_session(
        &store,
        "Winner errored",
        base + Duration::minutes(1),
        vec![
            make_col(
                ProviderKind::OpenAi,
                "gpt-4.1",
                MessageStatus::Error("500".into()),
                None,
                None,
            ),
            make_col(
                ProviderKind::Anthropic,
                "claude-sonnet-4",
                MessageStatus::Complete,
                Some(200),
                Some(0.02),
            ),
        ],
        Some(0),
    );
    // Out-of-bounds winner -> skipped.
    save_session(
        &store,
        "OOB winner",
        base + Duration::minutes(2),
        vec![
            make_col(
                ProviderKind::OpenAi,
                "gpt-4.1",
                MessageStatus::Complete,
                Some(100),
                Some(0.01),
            ),
            make_col(
                ProviderKind::Anthropic,
                "claude-sonnet-4",
                MessageStatus::Complete,
                Some(200),
                Some(0.02),
            ),
        ],
        Some(9),
    );
    // Self-play duplicate model -> skipped.
    save_session(
        &store,
        "Self play",
        base + Duration::minutes(3),
        vec![
            make_col(
                ProviderKind::OpenAi,
                "gpt-4.1",
                MessageStatus::Complete,
                Some(100),
                Some(0.01),
            ),
            make_col(
                ProviderKind::OpenAi,
                "gpt-4.1",
                MessageStatus::Complete,
                Some(150),
                Some(0.02),
            ),
        ],
        Some(0),
    );
    // Corrupt JSON row inserted directly into SQLite -> counted as skipped without failing query.
    let conn = Connection::open(&db_path).unwrap();
    conn.execute(
        "INSERT INTO arena_sessions (id, prompt, columns_json, winner, created_at)
         VALUES (?1, ?2, ?3, ?4, ?5)",
        rusqlite::params![
            "not-a-valid-uuid",
            "corrupt",
            "{broken",
            0_i64,
            base.timestamp_micros(),
        ],
    )
    .unwrap();
    drop(conn);
    // Valid 3-way session where 1 opponent cancelled and 1 opponent completed -> only the 2
    // complete models are counted.
    save_session(
        &store,
        "Partial failure 3-way",
        base + Duration::minutes(4),
        vec![
            make_col(
                ProviderKind::OpenAi,
                "gpt-4.1",
                MessageStatus::Complete,
                Some(100),
                Some(0.01),
            ),
            make_col(
                ProviderKind::Anthropic,
                "claude-sonnet-4",
                MessageStatus::Complete,
                Some(200),
                Some(0.02),
            ),
            make_col(
                ProviderKind::Google,
                "gemini-2.5-pro",
                MessageStatus::Cancelled,
                Some(500),
                Some(0.5),
            ),
        ],
        Some(0),
    );

    let lb = store.arena_leaderboard().unwrap();
    assert_eq!(lb.total_voted_sessions, 1);
    assert_eq!(lb.unvoted_sessions, 0);
    assert_eq!(lb.skipped_sessions, 5);
    assert_eq!(lb.standings.len(), 2);
    assert!(lb.standings.iter().all(|s| s.model_id != "gemini-2.5-pro"));
}

#[test]
fn leaderboard_keeps_same_model_id_distinct_per_provider_and_deduplicates_in_session() {
    let store = mem_store();
    let base = Utc.with_ymd_and_hms(2026, 6, 1, 12, 0, 0).unwrap();

    // Same model_id across OpenAI and OpenRouter must be separate entries; duplicate OpenRouter
    // column in the same session counts as only 1 loss/matchup.
    save_session(
        &store,
        "Cross provider",
        base,
        vec![
            make_col(
                ProviderKind::OpenAi,
                "gpt-4o",
                MessageStatus::Complete,
                Some(100),
                Some(0.01),
            ),
            make_col(
                ProviderKind::OpenRouter,
                "gpt-4o",
                MessageStatus::Complete,
                Some(150),
                Some(0.02),
            ),
            make_col(
                ProviderKind::OpenRouter,
                "gpt-4o",
                MessageStatus::Complete,
                Some(250),
                Some(0.04),
            ),
        ],
        Some(0),
    );

    let lb = store.arena_leaderboard().unwrap();
    assert_eq!(lb.total_voted_sessions, 1);
    assert_eq!(lb.standings.len(), 2);
    assert_eq!(lb.standings[0].provider_kind, ProviderKind::OpenAi);
    assert_eq!(lb.standings[0].wins, 1);
    assert_eq!(lb.standings[1].provider_kind, ProviderKind::OpenRouter);
    assert_eq!(
        (
            lb.standings[1].wins,
            lb.standings[1].losses,
            lb.standings[1].matchups
        ),
        (0, 1, 1)
    );
    assert_eq!(lb.standings[1].avg_ttft_ms, Some(200.0));
    assert!((lb.standings[1].avg_cost_usd.unwrap() - 0.03).abs() < 1e-12);
    assert_eq!(lb.head_to_head.len(), 1);
    assert_eq!(lb.head_to_head[0].total(), 1);
}

#[test]
fn leaderboard_tie_breaking_is_deterministic() {
    let store = mem_store();
    let base = Utc.with_ymd_and_hms(2026, 6, 1, 12, 0, 0).unwrap();
    // Three losing models share identical Elo, 0 wins, 1 loss, 1 matchup; sort must follow
    // (provider_kind, model_id) consistently.
    save_session(
        &store,
        "Tie test",
        base,
        vec![
            make_col(
                ProviderKind::OpenAi,
                "winner",
                MessageStatus::Complete,
                None,
                None,
            ),
            make_col(
                ProviderKind::Google,
                "z-model",
                MessageStatus::Complete,
                None,
                None,
            ),
            make_col(
                ProviderKind::OpenAi,
                "b-model",
                MessageStatus::Complete,
                None,
                None,
            ),
            make_col(
                ProviderKind::OpenAi,
                "a-model",
                MessageStatus::Complete,
                None,
                None,
            ),
        ],
        Some(0),
    );
    let lb = store.arena_leaderboard().unwrap();
    let order: Vec<(ProviderKind, &str)> = lb
        .standings
        .iter()
        .map(|s| (s.provider_kind, s.model_id.as_str()))
        .collect();
    assert_eq!(
        order,
        vec![
            (ProviderKind::OpenAi, "winner"),
            (ProviderKind::OpenAi, "a-model"),
            (ProviderKind::OpenAi, "b-model"),
            (ProviderKind::Google, "z-model"),
        ]
    );
}
