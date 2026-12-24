use std::fs;
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use shale_core::{ConversationId, MessageStatus, ModelInfo, ProviderKind};
use shale_providers::{
    ChatRequest, FinishReason, LlmProvider, PartStream, ProviderError, StreamPart,
};
use shale_ui::ShaleUiState;
use tempfile::TempDir;
use tokio_util::sync::CancellationToken;

use crate::budgets::SOAK_MAX_UI_CITATIONS;
use crate::mock_server::{MOCK_ARENA_MODELS, expected_response_tokens};
use crate::seed::DEFAULT_SEED;

use super::SoakConfig;
use super::evaluate::{
    SoakMeasurements, evaluate_soak_budgets, linear_regression_slope, optional_file_len,
    optional_file_len_with, required_file_len,
};
use super::run::run_soak_with_provider;
use super::workloads::{
    ObservedStreamOutcome, SoakStreamParams, run_arena_soak_session, run_single_soak_stream,
};

/// Deterministic in-memory mock provider for testing cancellation sensitivity.
struct MockSoakProvider {
    seed: u64,
    honor_cancellation: bool,
}

impl MockSoakProvider {
    fn honoring_cancel(seed: u64) -> Self {
        Self {
            seed,
            honor_cancellation: true,
        }
    }

    fn ignoring_cancel(seed: u64) -> Self {
        Self {
            seed,
            honor_cancellation: false,
        }
    }
}

impl LlmProvider for MockSoakProvider {
    fn kind(&self) -> ProviderKind {
        ProviderKind::OpenAiCompatible
    }

    fn list_models<'life0, 'async_trait>(
        &'life0 self,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<ModelInfo>, ProviderError>> + Send + 'async_trait>>
    where
        'life0: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async { Ok(Vec::new()) })
    }

    fn stream_chat<'life0, 'async_trait>(
        &'life0 self,
        req: ChatRequest,
        cancel: CancellationToken,
    ) -> Pin<Box<dyn Future<Output = Result<PartStream, ProviderError>> + Send + 'async_trait>>
    where
        'life0: 'async_trait,
        Self: 'async_trait,
    {
        let seed = self.seed;
        let honor_cancellation = self.honor_cancellation;
        Box::pin(async move {
            if honor_cancellation && cancel.is_cancelled() {
                return Err(ProviderError::Cancelled);
            }
            let token_count = req
                .params
                .max_tokens
                .map_or(16, |v| usize::try_from(v).unwrap_or(16).max(2));
            let tokens = expected_response_tokens(&req.model, token_count, seed);
            let stream: PartStream = Box::pin(futures::stream::unfold(
                (tokens.into_iter(), false, false),
                move |(mut iter, mut finished, mut sent_any)| {
                    let cancel = cancel.clone();
                    async move {
                        if finished {
                            return None;
                        }
                        if honor_cancellation && cancel.is_cancelled() {
                            finished = true;
                            return Some((
                                Err(ProviderError::Cancelled),
                                (iter, finished, sent_any),
                            ));
                        }
                        if sent_any {
                            tokio::task::yield_now().await;
                            if honor_cancellation && cancel.is_cancelled() {
                                finished = true;
                                return Some((
                                    Err(ProviderError::Cancelled),
                                    (iter, finished, sent_any),
                                ));
                            }
                        }
                        if let Some(tok) = iter.next() {
                            sent_any = true;
                            Some((Ok(StreamPart::Text(tok)), (iter, finished, sent_any)))
                        } else {
                            finished = true;
                            Some((
                                Ok(StreamPart::Finish(FinishReason::Stop)),
                                (iter, finished, sent_any),
                            ))
                        }
                    }
                },
            ));
            Ok(stream)
        })
    }

    fn health_check<'life0, 'async_trait>(
        &'life0 self,
    ) -> Pin<Box<dyn Future<Output = Result<bool, ProviderError>> + Send + 'async_trait>>
    where
        'life0: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async { Ok(true) })
    }
}

#[test]
fn linear_regression_slope_handles_flat_rising_and_degenerate_series() {
    assert_eq!(linear_regression_slope(&[]), 0.0);
    assert_eq!(linear_regression_slope(&[(10.0, 50.0)]), 0.0);
    assert_eq!(linear_regression_slope(&[(10.0, 50.0), (10.0, 60.0)]), 0.0);

    let flat = vec![(50.0, 42.0), (100.0, 42.0), (200.0, 42.0)];
    assert!(linear_regression_slope(&flat).abs() < 1e-9);

    // +0.05 MiB per cycle => +5.0 MiB per 100 cycles.
    let rising = vec![(50.0, 40.0), (150.0, 45.0), (250.0, 50.0)];
    assert!((linear_regression_slope(&rising) * 100.0 - 5.0).abs() < 1e-6);
}

#[test]
fn soak_config_validation_rejects_invalid_ranges() {
    let mut cfg = SoakConfig::default();
    assert!(cfg.validate().is_ok());

    cfg.warmup_cycles = cfg.cycles;
    assert!(cfg.validate().is_err());

    cfg.warmup_cycles = 0;
    assert!(cfg.validate().is_err());

    cfg.warmup_cycles = 10;
    cfg.max_rss_growth_mib = -1.0;
    assert!(cfg.validate().is_err());

    cfg.max_rss_growth_mib = 15.0;
    cfg.max_wal_mib = 0.0;
    assert!(cfg.validate().is_err());
}

#[test]
fn evaluate_soak_budgets_flags_rss_wal_tokens_cancellations_and_cache_violations() {
    let cfg = SoakConfig::default();
    let ok = evaluate_soak_budgets(
        &cfg,
        SoakMeasurements {
            rss_growth_mib: 2.5,
            rss_growth_pct: 4.0,
            peak_wal_mib: 1.2,
            final_wal_mib: 0.0,
            dropped_tokens: 0,
            missed_cancellations: 0,
            final_ui_citations_cached: SOAK_MAX_UI_CITATIONS,
        },
    );
    assert!(ok.passed);
    assert!(ok.cancellations_honored);
    assert!(ok.failure_reasons.is_empty());

    let bad = evaluate_soak_budgets(
        &cfg,
        SoakMeasurements {
            rss_growth_mib: 22.0,
            rss_growth_pct: 40.0,
            peak_wal_mib: 20.0,
            final_wal_mib: 18.0,
            dropped_tokens: 3,
            missed_cancellations: 2,
            final_ui_citations_cached: SOAK_MAX_UI_CITATIONS + 1,
        },
    );
    assert!(!bad.passed);
    assert!(!bad.rss_within_budget);
    assert!(!bad.wal_within_budget);
    assert!(!bad.zero_dropped_tokens);
    assert!(!bad.cancellations_honored);
    assert!(!bad.caches_bounded);
    assert_eq!(bad.failure_reasons.len(), 5);
}

#[test]
fn optional_file_len_returns_zero_for_not_found_and_length_for_existing_file() {
    let dir = TempDir::new().expect("temp dir");
    let missing_wal = dir.path().join("shale_soak.sqlite-wal");
    assert_eq!(
        optional_file_len(&missing_wal).expect("NotFound WAL must return 0"),
        0
    );

    let present_wal = dir.path().join("present.sqlite-wal");
    let payload = b"wal-header-and-frames";
    fs::write(&present_wal, payload).expect("write WAL fixture");
    assert_eq!(
        optional_file_len(&present_wal).expect("existing WAL length"),
        payload.len() as u64
    );
    assert_eq!(
        required_file_len(&present_wal).expect("existing DB length"),
        payload.len() as u64
    );
}

#[test]
fn optional_file_len_surfaces_metadata_failures_with_path_and_error() {
    let wal_path = PathBuf::from("/var/lib/shale/protected.sqlite-wal");
    let err = optional_file_len_with(&wal_path, |_| {
        Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "simulated permission denied reading WAL metadata",
        ))
    })
    .expect_err("non-NotFound metadata failure must not be treated as zero");
    let rendered = format!("{err:#}");
    assert!(
        rendered.contains("protected.sqlite-wal"),
        "error should include WAL path, got: {rendered}"
    );
    assert!(
        rendered.contains("simulated permission denied reading WAL metadata"),
        "error should include underlying I/O cause, got: {rendered}"
    );

    let dir = TempDir::new().expect("temp dir");
    let missing_db = dir.path().join("missing.sqlite");
    let db_err = required_file_len(&missing_db)
        .expect_err("missing main DB file must fail required_file_len");
    assert!(format!("{db_err:#}").contains("missing.sqlite"));

    #[cfg(unix)]
    {
        // Traversing through a regular file triggers ENOTDIR (not NotFound) even under root.
        let regular_file = dir.path().join("not_a_directory");
        fs::write(&regular_file, b"x").expect("write regular file");
        let impossible_wal = regular_file.join("shale.sqlite-wal");
        let real_err = optional_file_len(&impossible_wal)
            .expect_err("ENOTDIR metadata error must surface instead of returning 0");
        assert!(format!("{real_err:#}").contains("shale.sqlite-wal"));
    }
}

#[tokio::test]
async fn single_stream_and_arena_report_observed_outcomes_when_cancellation_is_ignored() {
    let seed = DEFAULT_SEED;
    let ignoring: Arc<dyn LlmProvider> = Arc::new(MockSoakProvider::ignoring_cancel(seed));
    let honoring: Arc<dyn LlmProvider> = Arc::new(MockSoakProvider::honoring_cancel(seed));

    let mut ui_state = ShaleUiState::default();
    let ignored_single = run_single_soak_stream(
        Arc::clone(&ignoring),
        &mut ui_state,
        SoakStreamParams {
            conv_id: ConversationId::new(),
            message_id: shale_core::MessageId::new(),
            model_id: MOCK_ARENA_MODELS[0].0,
            max_tokens: 12,
            coalesce_window: Duration::ZERO,
            cancel_mid_stream: true,
        },
    )
    .await
    .expect("ignoring single stream should return observed outcome");
    assert_eq!(
        ignored_single.terminal_outcome,
        ObservedStreamOutcome::Completed,
        "stream that finished normally must report Completed, not Cancelled"
    );

    let ignored_arena =
        run_arena_soak_session(ignoring, 12, Duration::ZERO, seed, true, &mut ui_state)
            .await
            .expect("ignoring arena session should return observed outcomes");
    assert_eq!(ignored_arena.cancelled_columns, 0);
    assert_eq!(ignored_arena.completed_columns, MOCK_ARENA_MODELS.len());
    assert_eq!(ignored_arena.missed_cancellations, MOCK_ARENA_MODELS.len());
    assert!(
        ignored_arena
            .session
            .columns
            .iter()
            .all(|c| c.status == MessageStatus::Complete),
        "Arena columns that completed normally must not be stamped Cancelled"
    );

    let honored_single = run_single_soak_stream(
        Arc::clone(&honoring),
        &mut ui_state,
        SoakStreamParams {
            conv_id: ConversationId::new(),
            message_id: shale_core::MessageId::new(),
            model_id: MOCK_ARENA_MODELS[0].0,
            max_tokens: 12,
            coalesce_window: Duration::ZERO,
            cancel_mid_stream: true,
        },
    )
    .await
    .expect("honoring single stream should cancel cleanly");
    assert_eq!(
        honored_single.terminal_outcome,
        ObservedStreamOutcome::Cancelled
    );

    let honored_arena =
        run_arena_soak_session(honoring, 12, Duration::ZERO, seed, true, &mut ui_state)
            .await
            .expect("honoring arena session should cancel cleanly");
    assert_eq!(honored_arena.cancelled_columns, MOCK_ARENA_MODELS.len());
    assert_eq!(honored_arena.completed_columns, 0);
    assert_eq!(honored_arena.missed_cancellations, 0);
    assert!(
        honored_arena
            .session
            .columns
            .iter()
            .all(|c| c.status == MessageStatus::Cancelled)
    );
}

#[tokio::test]
async fn soak_gate_fails_when_provider_ignores_cancellation() {
    let mut cfg = SoakConfig::smoke(20, 5);
    cfg.tokens_per_stream = 12;
    cfg.knowledge_docs = 8;

    let ignoring: Arc<dyn LlmProvider> = Arc::new(MockSoakProvider::ignoring_cancel(cfg.seed));
    let failed_report = run_soak_with_provider(&cfg, ignoring, None)
        .await
        .expect("soak run with ignoring provider should produce a failing report");

    assert!(
        !failed_report.evaluation.cancellations_honored,
        "ignoring cancellation must fail cancellations_honored"
    );
    assert!(
        !failed_report.evaluation.passed,
        "normal finish on required cancellation cycles must fail the soak gate"
    );
    assert_eq!(
        failed_report.workload.cancelled_streams, 0,
        "cancelled_streams must not increment when streams finish normally"
    );
    assert_eq!(
        failed_report.workload.arena_cancellations, 0,
        "arena_cancellations must not increment when Arena columns finish normally"
    );
    // 20 cycles with cancel_interval=3 => 6 single-stream cancels (3,6,9,12,15,18)
    // + cycle 20 Arena cancel (4 columns) = 10 missed cancellations.
    assert_eq!(failed_report.workload.missed_cancellations, 10);
    assert!(
        failed_report
            .evaluation
            .failure_reasons
            .iter()
            .any(|r| r.contains("cancellation")),
        "failure_reasons should explain missed cancellations: {:?}",
        failed_report.evaluation.failure_reasons
    );

    let honoring: Arc<dyn LlmProvider> = Arc::new(MockSoakProvider::honoring_cancel(cfg.seed));
    let passing_report = run_soak_with_provider(&cfg, honoring, None)
        .await
        .expect("soak run with honoring provider should succeed");

    assert!(passing_report.evaluation.cancellations_honored);
    assert_eq!(passing_report.workload.missed_cancellations, 0);
    assert_eq!(passing_report.workload.cancelled_streams, 6);
    assert_eq!(passing_report.workload.arena_cancellations, 1);
    assert_eq!(passing_report.workload.dropped_tokens, 0);
}
