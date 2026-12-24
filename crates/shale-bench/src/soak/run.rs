//! The soak loop over all workloads.

use std::collections::VecDeque;
use std::fs;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use shale_core::{
    ArenaSessionId, ConversationId, CoreEvent, KnowledgeCitation, Message, MessageStatus,
    ProviderKind,
};
use shale_providers::LlmProvider;
use shale_store::secrets::checkpoint_store_wal;
use shale_store::{MemorySecretStore, Store};
use shale_ui::ShaleUiState;
use tempfile::TempDir;

use crate::hardware::HardwareInfo;
use crate::knowledge::{DEFAULT_KNOWLEDGE_BENCH_QUERIES, generate_knowledge_corpus};
use crate::mock_server::{MOCK_ARENA_MODELS, MockServerHandle, expected_response_tokens};
use crate::seed::{DEFAULT_FTS5_BENCH_QUERIES, DeterministicRng};

use super::evaluate::{
    SampleParams, SoakMeasurements, bytes_to_mib, capture_sample, evaluate_soak_budgets,
    linear_regression_slope, optional_file_len, sidecar_path,
};
use super::workloads::{
    ObservedStreamOutcome, SoakStreamParams, create_seeded_branching_conversation,
    run_arena_soak_session, run_single_soak_stream,
};
use super::{MIB, SoakConfig, SoakReport, SoakWorkloadStats};

pub(super) async fn run_soak_with_provider(
    config: &SoakConfig,
    provider: Arc<dyn LlmProvider>,
    mock_server: Option<&MockServerHandle>,
) -> Result<SoakReport> {
    config.validate()?;

    let hardware = HardwareInfo::detect();
    let run_start = Instant::now();
    let mut rng = DeterministicRng::new(config.seed ^ 0x50A4_C0DE_0304);

    let temp_dir = TempDir::new().context("failed to create temp directory for soak benchmark")?;
    let db_path = temp_dir.path().join("shale_soak.sqlite");
    let wal_path = sidecar_path(&db_path, "-wal");
    let kb_dir = temp_dir.path().join("knowledge");

    let secrets = Arc::new(MemorySecretStore::new());
    let store =
        Arc::new(Store::open(&db_path, secrets).with_context(|| {
            format!("failed to open soak SQLite store at {}", db_path.display())
        })?);

    // 1. Seed deterministic local knowledge corpus for periodic RAG queries & incremental re-indexing.
    let _corpus_summary = generate_knowledge_corpus(&kb_dir, config.seed, config.knowledge_docs)?;
    let rotating_doc_path = kb_dir.join("soak_rotating_attachment.md");
    fs::write(
        &rotating_doc_path,
        "# Rotating Soak Attachment\n\nInitial WAL checkpoint and memory stability baseline.\n",
    )
    .context("failed to seed rotating soak attachment document")?;
    let kb_folder = store
        .add_knowledge_folder("soak-knowledge", &kb_dir)
        .context("failed to register soak knowledge folder")?;
    let _initial_index = store
        .index_knowledge_folder(&kb_folder.id)
        .context("failed to index soak knowledge folder")?;

    // 2. Seed an initial rolling pool of conversations with existing branches.
    let pool_size = config.active_conversation_pool.max(4);
    let mut conv_pool: VecDeque<ConversationId> = VecDeque::with_capacity(pool_size + 2);
    for idx in 0..pool_size {
        let conv_id = create_seeded_branching_conversation(&store, idx)?;
        conv_pool.push_back(conv_id);
    }
    let mut arena_pool: VecDeque<ArenaSessionId> = VecDeque::with_capacity(16);

    let mut ui_state = ShaleUiState::default();
    let initial_summaries = store.list_conversations()?;
    ui_state.apply_core_event(CoreEvent::ConversationsLoaded {
        conversations: initial_summaries,
        folders: Vec::new(),
    });

    // Initial WAL checkpoint before cycle 0 baseline sample.
    let _ = checkpoint_store_wal(&store)?;
    let mut workload = SoakWorkloadStats {
        wal_checkpoints: 1,
        ..SoakWorkloadStats::default()
    };

    let sample_interval = config.sample_interval.max(1);
    let arena_interval = config.arena_interval.max(1);
    let rag_interval = config.rag_interval.max(1);
    let checkpoint_interval = config.checkpoint_interval.max(1);
    let cancel_interval = config.cancel_interval.max(2);
    let coalesce_window = Duration::from_millis(4);

    let mut trajectory = Vec::with_capacity((config.cycles / sample_interval) + 4);
    let mut peak_wal_bytes = optional_file_len(&wal_path)?;
    let mut window_peak_wal_bytes = peak_wal_bytes;

    trajectory.push(capture_sample(
        &store,
        &ui_state,
        SampleParams {
            cycle: 0,
            elapsed: run_start.elapsed(),
            db_path: &db_path,
            wal_path: &wal_path,
            peak_wal_since_prev_bytes: window_peak_wal_bytes,
            is_warmup_anchor: false,
        },
    )?);
    window_peak_wal_bytes = 0;

    let mut warmup_rss_bytes: Option<u64> = None;
    let mut peak_post_warmup_rss_bytes: u64 = 0;

    // 3. Main soak loop.
    for cycle in 1..=config.cycles {
        // A. Conversation switching + UI cache exercise.
        let conv_idx = (cycle - 1) % conv_pool.len();
        let conv_id = conv_pool[conv_idx];
        let mut tree = store
            .load_tree(conv_id)
            .with_context(|| format!("soak cycle {cycle}: failed to load tree {conv_id}"))?;
        ui_state.apply_core_event(CoreEvent::ConversationLoaded {
            tree: Box::new(tree.clone()),
        });
        let _ = ui_state.sidebar_display_rows();
        let _ = ui_state.cached_branch_map();
        let _ = ui_state.active_path_node(0);
        let _ = ui_state.active_path_usage_and_cost();
        workload.conversation_switches += 1;

        // B. Branch creation (alternating trunk continuation vs sibling fork).
        let active_path = tree
            .conversation()
            .active_leaf
            .map(|leaf| tree.active_path(leaf))
            .unwrap_or_default();
        let create_sibling_branch = cycle % 2 == 0 && active_path.len() >= 2;
        let user_parent = if create_sibling_branch {
            // Branch off an existing parent node to create a sibling fork.
            let pivot_pos = active_path.len().saturating_sub(2);
            active_path[pivot_pos].parent_id
        } else {
            tree.conversation().active_leaf
        };

        let user_msg = Message::user(
            conv_id,
            user_parent,
            format!(
                "Soak cycle {cycle}: analyze SQLite WAL checkpointing and SSE cancellation safety (seed={}).",
                rng.next_u64() & 0xFFFF
            ),
        );
        let user_id = user_msg.id;
        store.insert_message(&user_msg)?;
        tree.insert_message(user_msg.clone())?;
        ui_state.apply_core_event(CoreEvent::MessageAdded {
            conversation_id: conv_id,
            message: Box::new(user_msg),
        });
        if create_sibling_branch {
            workload.branch_creations += 1;
        }

        let model_id = MOCK_ARENA_MODELS[cycle % MOCK_ARENA_MODELS.len()].0;
        let mut assistant_msg = Message::assistant(
            conv_id,
            Some(user_id),
            ProviderKind::OpenAiCompatible,
            model_id,
            "",
            MessageStatus::Streaming,
        );
        let assistant_id = assistant_msg.id;
        store.insert_message(&assistant_msg)?;
        tree.insert_message(assistant_msg.clone())?;
        ui_state.apply_core_event(CoreEvent::MessageAdded {
            conversation_id: conv_id,
            message: Box::new(assistant_msg.clone()),
        });

        // C. Mock SSE completion OR mid-stream cancellation.
        let is_cancel_cycle = cycle % cancel_interval == 0;
        let stream_coalesce_window = if is_cancel_cycle {
            // Flush the first delta immediately on cancellation cycles so cancellation
            // always fires mid-stream without racing a coalescing timer against short streams.
            Duration::ZERO
        } else {
            coalesce_window
        };
        let stream_outcome = run_single_soak_stream(
            Arc::clone(&provider),
            &mut ui_state,
            SoakStreamParams {
                conv_id,
                message_id: assistant_id,
                model_id,
                max_tokens: config.tokens_per_stream,
                coalesce_window: stream_coalesce_window,
                cancel_mid_stream: is_cancel_cycle,
            },
        )
        .await
        .with_context(|| format!("soak cycle {cycle}: SSE stream failed"))?;

        workload.total_tokens_streamed += stream_outcome.raw_tokens;
        workload.total_coalesced_flushes += stream_outcome.coalesced_flushes;
        workload.total_markdown_blocks_parsed += stream_outcome.markdown_blocks_parsed;

        assistant_msg.content = stream_outcome.content;
        assistant_msg.reasoning = stream_outcome.reasoning;
        match stream_outcome.terminal_outcome {
            ObservedStreamOutcome::Cancelled => {
                workload.cancelled_streams += 1;
                assistant_msg.status = MessageStatus::Cancelled;
            }
            ObservedStreamOutcome::Completed => {
                workload.completed_streams += 1;
                assistant_msg.status = MessageStatus::Complete;
                assistant_msg.usage = stream_outcome.usage;
                assistant_msg.latency = stream_outcome.latency;
                if is_cancel_cycle {
                    // Required cancellation cycle completed normally instead of cancelling.
                    workload.missed_cancellations += 1;
                } else {
                    let expected_text: String =
                        expected_response_tokens(model_id, config.tokens_per_stream, config.seed)
                            .concat();
                    if stream_outcome.raw_tokens < config.tokens_per_stream {
                        workload.dropped_tokens +=
                            config.tokens_per_stream - stream_outcome.raw_tokens;
                    }
                    if assistant_msg.content != expected_text {
                        workload.dropped_tokens += 1;
                    }
                }
            }
            ObservedStreamOutcome::Truncated => {
                assistant_msg.status = MessageStatus::Error(
                    "soak stream ended without Finished or Cancelled terminal event".to_owned(),
                );
                if is_cancel_cycle {
                    workload.missed_cancellations += 1;
                } else {
                    workload.dropped_tokens += 1;
                }
            }
        }

        store.update_message_content(
            assistant_id,
            &assistant_msg.content,
            assistant_msg.reasoning.as_deref(),
        )?;
        store.update_message_status(assistant_id, &assistant_msg.status)?;
        store.set_active_leaf(conv_id, Some(assistant_id))?;
        ui_state.apply_core_event(CoreEvent::StreamFinished {
            conversation_id: conv_id,
            message_id: assistant_id,
            usage: assistant_msg.usage,
            latency: assistant_msg.latency,
            pricing: assistant_msg.pricing,
            status: assistant_msg.status.clone(),
        });

        // Exercise sibling branch switching if the newly created node has siblings.
        let (sib_idx, sib_total, _) = tree.siblings(user_id);
        if sib_total > 1 {
            let delta = if sib_idx + 1 < sib_total { 1 } else { -1 };
            let switched_leaf = tree.switch_sibling(user_id, delta)?;
            store.set_active_leaf(conv_id, Some(switched_leaf))?;
            ui_state.apply_core_event(CoreEvent::ConversationUpdated {
                conversation: tree.conversation().clone(),
            });
            let _ = ui_state.cached_branch_map();
            workload.branch_switches += 1;
        }

        // D. Periodic 4-column Arena run (including periodic 4-way mid-stream cancellation).
        if cycle % arena_interval == 0 {
            let arena_run_idx = cycle / arena_interval;
            let cancel_arena = arena_run_idx.is_multiple_of(4);
            let arena_coalesce_window = if cancel_arena {
                Duration::ZERO
            } else {
                coalesce_window
            };
            let arena_outcome = run_arena_soak_session(
                Arc::clone(&provider),
                config.tokens_per_stream,
                arena_coalesce_window,
                config.seed,
                cancel_arena,
                &mut ui_state,
            )
            .await
            .with_context(|| format!("soak cycle {cycle}: 4-column Arena run failed"))?;

            workload.total_tokens_streamed += arena_outcome.total_raw_tokens;
            workload.total_coalesced_flushes += arena_outcome.total_flushes;
            workload.total_markdown_blocks_parsed += arena_outcome.total_markdown_blocks;
            workload.dropped_tokens += arena_outcome.dropped_tokens;
            workload.missed_cancellations += arena_outcome.missed_cancellations;

            if cancel_arena {
                if arena_outcome.cancelled_columns == MOCK_ARENA_MODELS.len()
                    && arena_outcome.missed_cancellations == 0
                {
                    workload.arena_cancellations += 1;
                }
            } else {
                if arena_outcome.completed_columns == MOCK_ARENA_MODELS.len() {
                    workload.arena_runs += 1;
                }
                store.save_arena_session(&arena_outcome.session)?;
                arena_pool.push_back(arena_outcome.session.id);
                // Keep a rolling window of stored Arena sessions so DB size stays steady-state.
                while arena_pool.len() > 8 {
                    if let Some(old_arena_id) = arena_pool.pop_front() {
                        let _ = store.delete_arena_session(old_arena_id)?;
                    }
                }
            }
        }

        // E. Periodic local RAG query, incremental attachment re-index, citation UI event & FTS5 query.
        if cycle % rag_interval == 0 {
            let q_idx = (cycle / rag_interval) % DEFAULT_KNOWLEDGE_BENCH_QUERIES.len();
            let rag_query = DEFAULT_KNOWLEDGE_BENCH_QUERIES[q_idx];
            let res = store
                .query_knowledge(None, rag_query, 6)
                .with_context(|| format!("soak cycle {cycle}: query_knowledge failed"))?;
            workload.rag_queries += 1;
            if !res.passages.is_empty() {
                workload.rag_queries_with_hits += 1;
            }
            let citations: Vec<KnowledgeCitation> = res
                .passages
                .into_iter()
                .map(|p| KnowledgeCitation {
                    citation_index: p.citation_index,
                    folder_id: p.folder_id,
                    folder_name: kb_folder.name.clone(),
                    relative_path: p.relative_path,
                    start_line: p.start_line,
                    end_line: p.end_line,
                    excerpt: p.excerpt,
                    score: p.score,
                    file_hash: Some(p.content_hash),
                    ..KnowledgeCitation::default()
                })
                .collect();
            ui_state.apply_core_event(CoreEvent::KnowledgeCitationsLoaded {
                conversation_id: conv_id,
                message_id: assistant_id,
                citations,
            });

            // Every other RAG cycle, update the rotating attachment file and re-index incrementally.
            if (cycle / rag_interval).is_multiple_of(2) {
                let doc_body = format!(
                    "# Rotating Soak Attachment (cycle {cycle})\n\n\
                     SQLite WAL checkpoint verification and FTS5 porter unicode61 hybrid search \
                     metrics recorded at cycle {cycle} with deterministic token stream verification.\n"
                );
                fs::write(&rotating_doc_path, doc_body)
                    .context("failed updating rotating soak attachment")?;
                let _stats = store.index_knowledge_folder(&kb_folder.id)?;
                workload.rag_reindexes += 1;
            }

            let fts_query = DEFAULT_FTS5_BENCH_QUERIES
                [(cycle / rag_interval) % DEFAULT_FTS5_BENCH_QUERIES.len()];
            let (hits, _) = store.search_messages(fts_query, 20)?;
            std::hint::black_box(hits.len());
            workload.fts_queries += 1;
        }

        // F. Rolling conversation rotation so SQLite reuses freed pages rather than growing unboundedly.
        if cycle % 4 == 0 {
            let fresh_id = create_seeded_branching_conversation(&store, pool_size + cycle)?;
            conv_pool.push_back(fresh_id);
            if conv_pool.len() > pool_size
                && let Some(evicted_id) = conv_pool.pop_front()
            {
                let _ = store.delete_conversation(evicted_id)?;
                ui_state.apply_core_event(CoreEvent::ConversationDeleted {
                    conversation_id: evicted_id,
                });
                workload.conversations_rotated += 1;
            }
            let summaries = store.list_conversations()?;
            ui_state.apply_core_event(CoreEvent::ConversationsLoaded {
                conversations: summaries,
                folders: Vec::new(),
            });
        }

        // Sample pre-checkpoint WAL size so peak WAL pressure is faithfully captured.
        let pre_wal_bytes = optional_file_len(&wal_path)?;
        peak_wal_bytes = peak_wal_bytes.max(pre_wal_bytes);
        window_peak_wal_bytes = window_peak_wal_bytes.max(pre_wal_bytes);

        // G. Periodic WAL checkpointing (also anchored right at warmup and final cycles).
        let is_warmup = cycle == config.warmup_cycles;
        let is_final = cycle == config.cycles;
        if is_warmup || is_final || cycle % checkpoint_interval == 0 {
            let cp = checkpoint_store_wal(&store)?;
            workload.wal_checkpoints += 1;
            if cp.busy != 0 {
                workload.wal_checkpoint_busy_count += 1;
            }
        }

        // Sample RSS & WAL trajectory at warmup, final, and every `sample_interval` cycles.
        if is_warmup || is_final || cycle % sample_interval == 0 {
            let sample = capture_sample(
                &store,
                &ui_state,
                SampleParams {
                    cycle,
                    elapsed: run_start.elapsed(),
                    db_path: &db_path,
                    wal_path: &wal_path,
                    peak_wal_since_prev_bytes: window_peak_wal_bytes,
                    is_warmup_anchor: is_warmup,
                },
            )?;
            window_peak_wal_bytes = 0;

            if is_warmup {
                warmup_rss_bytes = Some(sample.rss_bytes);
                peak_post_warmup_rss_bytes = sample.rss_bytes;
            } else if cycle > config.warmup_cycles {
                peak_post_warmup_rss_bytes = peak_post_warmup_rss_bytes.max(sample.rss_bytes);
            }

            trajectory.push(sample);
        }
    }

    workload.mock_requests_served = mock_server.map_or(0, MockServerHandle::requests_served);

    let elapsed_ms = run_start.elapsed().as_secs_f64() * 1_000.0;
    let final_sample = trajectory
        .last()
        .context("soak trajectory unexpectedly empty")?;
    let warmup_rss = warmup_rss_bytes.unwrap_or(final_sample.rss_bytes);
    let final_rss = final_sample.rss_bytes;
    let peak_post_warmup_rss = peak_post_warmup_rss_bytes.max(final_rss);

    let warmup_rss_mib = bytes_to_mib(warmup_rss);
    let final_rss_mib = bytes_to_mib(final_rss);
    let peak_post_warmup_rss_mib = bytes_to_mib(peak_post_warmup_rss);
    let rss_growth_bytes = (final_rss as i128 - warmup_rss as i128)
        .clamp(i128::from(i64::MIN), i128::from(i64::MAX)) as i64;
    let rss_growth_mib = (rss_growth_bytes as f64) / MIB;
    let rss_growth_pct = if warmup_rss > 0 {
        (rss_growth_bytes as f64 / warmup_rss as f64) * 100.0
    } else {
        0.0
    };

    let post_warmup_points: Vec<(f64, f64)> = trajectory
        .iter()
        .filter(|s| s.cycle >= config.warmup_cycles)
        .map(|s| (s.cycle as f64, s.rss_mib))
        .collect();
    let rss_slope_mib_per_100_cycles = linear_regression_slope(&post_warmup_points) * 100.0;

    let peak_wal_mib = bytes_to_mib(peak_wal_bytes);
    let final_wal_bytes = final_sample.wal_bytes;
    let final_wal_mib = bytes_to_mib(final_wal_bytes);
    let final_db_bytes = final_sample.db_bytes;
    let final_db_mib = bytes_to_mib(final_db_bytes);
    let final_ui_citations_cached = ui_state.message_citations.len();

    let evaluation = evaluate_soak_budgets(
        config,
        SoakMeasurements {
            rss_growth_mib,
            rss_growth_pct,
            peak_wal_mib,
            final_wal_mib,
            dropped_tokens: workload.dropped_tokens,
            missed_cancellations: workload.missed_cancellations,
            final_ui_citations_cached,
        },
    );

    Ok(SoakReport {
        hardware,
        config: config.clone(),
        elapsed_ms,
        warmup_rss_bytes: warmup_rss,
        warmup_rss_mib,
        final_rss_bytes: final_rss,
        final_rss_mib,
        peak_post_warmup_rss_bytes: peak_post_warmup_rss,
        peak_post_warmup_rss_mib,
        rss_growth_bytes,
        rss_growth_mib,
        rss_growth_pct,
        rss_slope_mib_per_100_cycles,
        peak_wal_bytes,
        peak_wal_mib,
        final_wal_bytes,
        final_wal_mib,
        final_db_bytes,
        final_db_mib,
        final_ui_citations_cached,
        workload,
        evaluation,
        trajectory,
    })
}
