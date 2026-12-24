use super::*;

#[test]
fn seed_exports_sqlite_fts5_portable_json_and_chatgpt_deterministically() {
    let dir = TempDir::new().expect("tempdir");
    let cfg = SeedConfig::custom(DEFAULT_SEED, 300, 30);

    let sqlite_path = dir.path().join("seed.sqlite");
    let json_a_path = dir.path().join("seed_a.json");
    let json_b_path = dir.path().join("seed_b.json");
    let chatgpt_a_path = dir.path().join("chatgpt_a.json");
    let chatgpt_b_path = dir.path().join("chatgpt_b.json");

    let (convs, msgs) = seed_sqlite_database(cfg, &sqlite_path).expect("seed sqlite");
    assert_eq!(convs, 10);
    assert_eq!(msgs, 300);

    // 1. Verify `shale_store::Store::open` opens the seeded DB seamlessly with real migrations.
    let store = Store::open(&sqlite_path, Arc::new(MemorySecretStore::new()))
        .expect("shale_store::Store::open must open seeded SQLite cleanly");
    assert_eq!(
        store.schema_version().expect("schema version"),
        shale_store::migrations::latest_version()
    );
    assert!(
        !store.list_folders().expect("list folders").is_empty(),
        "expected seeded folders in shale-store"
    );
    let listed_convs = store.list_conversations().expect("list conversations");
    assert_eq!(listed_convs.len(), 10);
    assert_eq!(store.count_messages().expect("count messages"), 300);

    let mut store_loaded_msgs = 0usize;
    let mut store_saw_branch = false;
    for summary in &listed_convs {
        let tree = store
            .load_tree(summary.id)
            .expect("Store::load_tree on seeded conversation");
        store_loaded_msgs += tree.len();
        if tree.subtree_map().iter().any(|n| n.sibling_count >= 2) {
            store_saw_branch = true;
        }
    }
    assert_eq!(store_loaded_msgs, 300);
    assert!(
        store_saw_branch,
        "expected Store::load_tree to preserve seeded sibling branches"
    );

    let (store_hits, _elapsed_ms) = store
        .search_messages("sqlite checkpoint*", 25)
        .expect("Store::search_messages");
    assert!(
        !store_hits.is_empty(),
        "expected Store::search_messages hits on seeded corpus"
    );
    assert!(
        store_hits.iter().any(|h| h.snippet.contains(SNIPPET_OPEN)),
        "expected shale-store <mark> highlight markers"
    );
    let (safe_store_hits, _) = store
        .search_messages("\"unclosed OR NEAR( foo:bar -baz *", 10)
        .expect("safe Store::search_messages query");
    let _ = safe_store_hits.len();
    drop(store);

    // 2. Verify SQLite WAL mode, row counts, and raw FTS5 search compatibility.
    let conn = open_configured_sqlite(&sqlite_path).expect("open sqlite");
    let journal_mode: String = conn
        .query_row("PRAGMA journal_mode;", [], |r| r.get(0))
        .expect("pragma journal_mode");
    assert_eq!(journal_mode.to_ascii_lowercase(), "wal");

    let fts_rows: i64 = conn
        .query_row("SELECT COUNT(*) FROM messages_fts;", [], |r| r.get(0))
        .expect("count fts rows");
    assert_eq!(fts_rows, 300);

    let hits = execute_fts5_search(&conn, "sqlite checkpoint*", 25).expect("fts5 search");
    assert!(!hits.is_empty(), "expected FTS5 hits on seeded corpus");
    assert!(
        hits.iter().any(|h| h.snippet.contains('[')),
        "expected highlighted snippet markers"
    );

    // Punctuation/operator torture query must never trigger an FTS5 syntax error.
    let safe_hits =
        execute_fts5_search(&conn, "\"unclosed OR NEAR( foo:bar -baz *", 10).expect("safe query");
    let _ = safe_hits.len();

    // 3. Verify byte-for-byte determinism across two separate exports.
    export_portable_json(cfg, &json_a_path).expect("export json a");
    export_portable_json(cfg, &json_b_path).expect("export json b");
    let raw_json_a = fs::read_to_string(&json_a_path).expect("read json a");
    let raw_json_b = fs::read_to_string(&json_b_path).expect("read json b");
    assert_eq!(raw_json_a, raw_json_b);

    let parsed_corpus: PortableSeedCorpus =
        serde_json::from_str(&raw_json_a).expect("parse portable corpus");
    assert_eq!(parsed_corpus.total_conversations, 10);
    assert_eq!(parsed_corpus.total_messages, 300);

    let mut saw_branching_tree = false;
    for seeded in parsed_corpus.conversations {
        let tree = seeded.into_tree().expect("valid ConversationTree");
        if tree.subtree_map().iter().any(|n| n.sibling_count >= 2) {
            saw_branching_tree = true;
        }
    }
    assert!(
        saw_branching_tree,
        "expected seeded corpus to include non-destructive sibling branches"
    );

    // 4. Verify ChatGPT export schema & determinism.
    export_chatgpt_json(cfg, &chatgpt_a_path).expect("export chatgpt a");
    export_chatgpt_json(cfg, &chatgpt_b_path).expect("export chatgpt b");
    let raw_cg_a = fs::read_to_string(&chatgpt_a_path).expect("read chatgpt a");
    let raw_cg_b = fs::read_to_string(&chatgpt_b_path).expect("read chatgpt b");
    assert_eq!(raw_cg_a, raw_cg_b);

    let cg_array: Vec<Value> = serde_json::from_str(&raw_cg_a).expect("parse chatgpt json");
    assert_eq!(cg_array.len(), 10);

    let mut saw_chatgpt_branch = false;
    for item in &cg_array {
        assert!(item.get("current_node").and_then(Value::as_str).is_some());
        let mapping = item
            .get("mapping")
            .and_then(Value::as_object)
            .expect("mapping object");
        // Verify presence of synthetic root node with `parent: null, message: null`.
        let root_count = mapping
            .values()
            .filter(|n| n.get("parent").is_some_and(Value::is_null))
            .count();
        assert_eq!(root_count, 1);

        if mapping.values().any(|n| {
            n.get("children")
                .and_then(Value::as_array)
                .is_some_and(|c| c.len() >= 2)
        }) {
            saw_chatgpt_branch = true;
        }
    }
    assert!(
        saw_chatgpt_branch,
        "ChatGPT export must preserve multi-child branch points"
    );
}

#[test]
fn self_rss_probe_returns_nonzero_on_current_platform() {
    let rss_kb = read_self_rss_kb().expect("read_self_rss_kb must succeed on this OS");
    assert!(rss_kb > 0, "expected non-zero self RSS, got {rss_kb} KiB");
}

#[test]
fn branching_tree_10k_verifies_depth_1000_sibling_switch() {
    let fixture =
        generate_single_branching_tree(DEFAULT_SEED, 10_000, 1_000).expect("10k tree fixture");
    assert_eq!(fixture.messages.len(), 10_000);
    assert_eq!(fixture.pivot_depth, 1_000);

    let mut tree = ConversationTree::from_messages(fixture.conversation, fixture.messages)
        .expect("reconstruct 10k tree");
    assert_eq!(tree.len(), 10_000);

    let path_to_pivot = tree.active_path(fixture.pivot_primary_id);
    assert_eq!(path_to_pivot.len(), 1_001);

    // A busy CI machine can only slow a run down, so the fastest of five runs counts.
    let mut fastest_switch = Duration::MAX;
    for _ in 0..5 {
        let started_at = Instant::now();
        let alt_leaf = tree
            .switch_sibling(fixture.pivot_primary_id, 1)
            .expect("switch to alt sibling at depth 1000");
        fastest_switch = fastest_switch.min(started_at.elapsed());
        assert_ne!(alt_leaf, fixture.pivot_primary_id);

        let restored_leaf = tree
            .switch_sibling(fixture.pivot_alt_sibling_id, -1)
            .expect("switch back to primary branch");
        assert_ne!(restored_leaf, alt_leaf);
    }
    assert!(
        fastest_switch < Duration::from_millis(5),
        "depth-1000 switch_sibling took {fastest_switch:?}"
    );
}

#[tokio::test]
async fn mock_sse_server_lists_4_models_and_streams_4way_arena_with_zero_drops() {
    let server = spawn_mock_server(MockServerConfig::ephemeral(80.0, 15, 60))
        .await
        .expect("spawn mock server");
    let base_url = server.base_url_v1();

    let client = reqwest::Client::builder()
        .no_proxy()
        .build()
        .expect("reqwest client");

    // 1. Verify `GET /v1/models` returns 4 distinct Arena models.
    let models_json: Value = client
        .get(format!("{base_url}/models"))
        .send()
        .await
        .expect("GET /v1/models")
        .json()
        .await
        .expect("decode models JSON");
    let data = models_json
        .get("data")
        .and_then(Value::as_array)
        .expect("models data array");
    assert_eq!(data.len(), 4);

    // 2. Verify non-streaming `POST /v1/chat/completions` (`stream: false`).
    let non_stream: Value = client
        .post(format!("{base_url}/chat/completions"))
        .json(&serde_json::json!({
            "model": "shale-mock-alpha",
            "stream": false,
            "max_tokens": 25,
            "messages": [{"role": "user", "content": "Hello"}]
        }))
        .send()
        .await
        .expect("POST non-stream")
        .json()
        .await
        .expect("decode completion");
    assert_eq!(non_stream["usage"]["completion_tokens"].as_u64(), Some(25));

    // 3. Verify 4-way concurrent Arena SSE streaming at realistic 80 tok/s through
    //    `shale-providers`' real 8 ms coalescer and `shale-core::markdown` block splitter.
    let model_ids: Vec<&str> = MOCK_ARENA_MODELS.iter().map(|&(id, ..)| id).collect();
    let arena = consume_arena_streams(
        &base_url,
        &model_ids,
        60,
        Duration::from_millis(8),
        DEFAULT_SEED,
    )
    .await
    .expect("4-way arena stream");

    assert_eq!(arena.columns.len(), 4);
    assert_eq!(arena.expected_total_tokens, 240);
    assert_eq!(arena.total_tokens_received, 240);
    assert_eq!(arena.dropped_tokens, 0);
    assert!(arena.exact_content_match);
    assert!(arena.total_markdown_blocks_parsed > 0);
    assert!(
        arena.flush_cpu_stats_ms.p95 < 2.0,
        "flush CPU p95 was {:.3} ms",
        arena.flush_cpu_stats_ms.p95
    );

    for col in &arena.columns {
        assert!(col.saw_done_sentinel);
        assert!(
            col.coalesced_flushes < col.token_chunks_received,
            "expected genuine 8ms coalescing at 80 tok/s (< {} flushes), got {}",
            col.token_chunks_received,
            col.coalesced_flushes
        );
        assert!(
            col.markdown_blocks_parsed > 0,
            "expected incremental Markdown blocks parsed per column"
        );
        assert!(col.content.contains("```rust"));
        assert!(col.content.contains("| Metric "));
        assert!(col.content.contains("µs"));
        assert_eq!(col.usage.map(|u| u.output_tokens), Some(60));
    }

    assert!(server.requests_served() >= 5);
    server.shutdown().await;
}

#[tokio::test]
async fn mock_server_supports_reasoning_tool_calls_and_fault_injection() {
    // 1. Reasoning deltas + incremental tool_calls parsed by real `OpenAiProvider`.
    let mut rich_cfg = MockServerConfig::ephemeral(240.0, 5, 24);
    rich_cfg.emit_reasoning = true;
    rich_cfg.emit_tool_calls = true;
    let rich_server = spawn_mock_server(rich_cfg)
        .await
        .expect("spawn rich mock server");

    let arena = consume_arena_streams(
        &rich_server.base_url_v1(),
        &["shale-mock-gamma"],
        24,
        Duration::from_millis(8),
        DEFAULT_SEED,
    )
    .await
    .expect("consume reasoning + tool_calls stream");
    assert_eq!(arena.columns.len(), 1);
    let col = &arena.columns[0];
    assert!(
        col.reasoning_content
            .as_deref()
            .is_some_and(|r| r.contains("8 ms frame coalescer")),
        "expected streamed reasoning_content deltas"
    );
    assert_eq!(col.tool_calls_received, 1);
    assert!(col.saw_done_sentinel);
    rich_server.shutdown().await;

    // 2. HTTP 429 fault injection -> `ProviderError::RateLimit`.
    let mut cfg_429 = MockServerConfig::ephemeral(240.0, 0, 10);
    cfg_429.fault_injection = MockFaultInjection::Http429;
    let srv_429 = spawn_mock_server(cfg_429).await.expect("spawn 429 server");
    let err_429 = stream_once_expect_err(&srv_429.base_url_v1()).await;
    assert!(
        matches!(err_429, ProviderError::RateLimit { .. }),
        "expected RateLimit error, got {err_429:?}"
    );
    srv_429.shutdown().await;

    // 3. HTTP 500 fault injection -> `ProviderError::Http { status: 500, .. }`.
    let mut cfg_500 = MockServerConfig::ephemeral(240.0, 0, 10);
    cfg_500.fault_injection = MockFaultInjection::Http500;
    let srv_500 = spawn_mock_server(cfg_500).await.expect("spawn 500 server");
    let err_500 = stream_once_expect_err(&srv_500.base_url_v1()).await;
    assert!(
        matches!(err_500, ProviderError::Http { status: 500, .. }),
        "expected HTTP 500 error, got {err_500:?}"
    );
    srv_500.shutdown().await;

    // 4. Mid-stream truncation -> `ProviderError::Truncated`.
    let mut cfg_trunc = MockServerConfig::ephemeral(240.0, 0, 30);
    cfg_trunc.fault_injection = MockFaultInjection::TruncateAfter { after_tokens: 5 };
    let srv_trunc = spawn_mock_server(cfg_trunc)
        .await
        .expect("spawn truncation server");
    let err_trunc = stream_once_expect_err(&srv_trunc.base_url_v1()).await;
    assert!(
        matches!(err_trunc, ProviderError::Truncated(_)),
        "expected Truncated error, got {err_trunc:?}"
    );
    srv_trunc.shutdown().await;
}
